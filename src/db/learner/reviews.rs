use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use super::{Db, DbError, RETENTION, flagged_example, from_pattern, suspend};
use crate::db::moderation::Revision;

const REVIEW_WINDOW: i64 = 48 * 3600;
const PROCESSING_TIMEOUT: i64 = 10 * 60;
const HOUR: i64 = 3600;
const EXPIRED_TEXT: &str = "學習規則審查已逾期。";

pub(super) const V6: &str = "
ALTER TABLE learner_state ADD COLUMN review_send_after INTEGER NOT NULL DEFAULT 0;
ALTER TABLE learner_rules ADD COLUMN active_at INTEGER;
ALTER TABLE learner_rules ADD COLUMN last_confirmed_at INTEGER;
ALTER TABLE learner_rules ADD COLUMN shadow_blocked INTEGER NOT NULL DEFAULT 0;
ALTER TABLE learner_hits ADD COLUMN active INTEGER NOT NULL DEFAULT 0;
ALTER TABLE learner_hits ADD COLUMN trusted INTEGER NOT NULL DEFAULT 0;
ALTER TABLE learner_hits ADD COLUMN review_id INTEGER;
ALTER TABLE learner_examples ADD COLUMN kick_epoch INTEGER NOT NULL DEFAULT 0;
CREATE INDEX ix_learner_examples_negative_message ON learner_examples(chat_id,message_id) WHERE label=-1;
CREATE INDEX ix_learner_due_shadow ON learner_rules(shadow_until,id) WHERE state='shadow' AND shadow_blocked=0;
CREATE TABLE learner_reviews (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    last_hit_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    revision_date INTEGER NOT NULL,
    revision_digest TEXT NOT NULL,
    revision_data TEXT,
    rendered TEXT,
    state TEXT NOT NULL DEFAULT 'pending',
    processing_at INTEGER,
    version INTEGER NOT NULL DEFAULT 1,
    dirty INTEGER NOT NULL DEFAULT 1,
    card_chat_id INTEGER,
    card_message_id INTEGER,
    sent_at INTEGER,
    UNIQUE(chat_id,message_id,created_at)
);
CREATE UNIQUE INDEX ix_learner_pending_review ON learner_reviews(chat_id,message_id)
    WHERE state IN ('pending','processing');
CREATE INDEX ix_learner_card_window ON learner_reviews(chat_id,sent_at,last_hit_at);
CREATE INDEX ix_learner_review_outbox ON learner_reviews(id) WHERE dirty=1;
CREATE INDEX ix_learner_review_retention ON learner_reviews(last_hit_at);
CREATE TABLE learner_unbans (
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    epoch INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY(chat_id,user_id)
) WITHOUT ROWID;
CREATE INDEX ix_learner_unbans_retention ON learner_unbans(updated_at);
";

pub(super) const CONFIRM_CLAIMS: &str = "
ALTER TABLE learner_reviews ADD COLUMN confirm_id INTEGER;
CREATE INDEX ix_learner_review_sender ON learner_reviews(chat_id,user_id,state);
CREATE INDEX ix_learner_review_confirm ON learner_reviews(confirm_id) WHERE confirm_id IS NOT NULL;
";

pub(crate) struct ReviewDraft {
    pub(crate) revision: Revision,
    pub(crate) sender: i64,
    pub(crate) cap: i64,
}

pub(crate) enum ReviewClaim {
    AlreadyHandled,
    Claimed { revision: Box<Revision>, first_hit_at: i64 },
}

pub(crate) struct ReviewCard {
    pub(crate) id: i64,
    pub(crate) chat_id: i64,
    pub(crate) message_id: i64,
    pub(crate) version: i64,
    pub(crate) pending: bool,
    pub(crate) retained: bool,
    pub(crate) binding: Option<(i64, i64)>,
    pub(crate) rendered: String,
    pub(crate) user_id: i64,
}

fn card(row: &Row<'_>) -> rusqlite::Result<ReviewCard> {
    let chat: Option<i64> = row.get(4)?;
    let message: Option<i64> = row.get(5)?;
    let rendered: Option<String> = row.get(6)?;
    Ok(ReviewCard {
        id: row.get(0)?,
        chat_id: row.get(1)?,
        version: row.get(2)?,
        pending: rendered.is_some() && row.get::<_, bool>(3)?,
        retained: rendered.is_some(),
        binding: chat.zip(message),
        rendered: rendered.unwrap_or_else(|| EXPIRED_TEXT.to_owned()),
        user_id: row.get(7)?,
        message_id: row.get(8)?,
    })
}

fn encode(revision: &Revision) -> rusqlite::Result<String> {
    serde_json::to_string(revision).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

pub(super) fn upsert(conn: &Connection, draft: ReviewDraft, hits: &[i64], now: i64) -> rusqlite::Result<Option<i64>> {
    let rev = draft.revision;
    let (chat, message) = (rev.chat_id, rev.message_id);
    let since = now.saturating_sub(HOUR);
    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM learner_reviews WHERE chat_id=? AND message_id=? AND state='pending' AND last_hit_at>?",
            params![chat, message, now.saturating_sub(REVIEW_WINDOW)],
            |row| row.get(0),
        )
        .optional()?;
    if existing.is_none() {
        if draft.cap <= 0
            || conn.query_row(
                "SELECT count(*)>=?3 FROM learner_reviews WHERE chat_id=?1 AND
                (sent_at>?2 OR (sent_at IS NULL AND last_hit_at>?2 AND dirty=1 AND state='pending'))",
                params![chat, since, draft.cap],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(None);
        }
        conn.execute(
            "UPDATE learner_reviews SET state='expired',revision_data=NULL,rendered=NULL,
             dirty=(card_message_id IS NOT NULL),version=version+1
             WHERE chat_id=? AND message_id=? AND state='pending' AND last_hit_at<=?",
            params![chat, message, now.saturating_sub(REVIEW_WINDOW)],
        )?;
    }
    let mut get_rule = conn.prepare("SELECT pattern FROM learner_rules WHERE id=?")?;
    let rules = hits
        .iter()
        .take(12)
        .map(|id| get_rule.query_row([id], |row| Ok((*id, from_pattern(row, 0)?.display()))))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let rendered = crate::bot::texts::learner_review_card(
        chat,
        message,
        draft.sender,
        rev.excerpt.as_deref().unwrap_or_default(),
        &rules,
        hits.len(),
    );
    let data = encode(&rev)?;
    let date = rev.edit_date.unwrap_or(rev.date);
    conn.query_row(
        "INSERT INTO learner_reviews(chat_id,message_id,user_id,created_at,last_hit_at,
             revision,revision_date,revision_digest,revision_data,rendered)
         SELECT ?1,?2,?3,
             max(?4,coalesce((SELECT max(created_at)+1 FROM learner_reviews WHERE chat_id=?1 AND message_id=?2),?4)),
             ?4,?5,?6,?7,?8,?9
         WHERE NOT EXISTS (SELECT 1 FROM learner_reviews WHERE chat_id=?1 AND message_id=?2 AND state='processing')
         ON CONFLICT(chat_id,message_id) WHERE state IN ('pending','processing') DO UPDATE SET
             last_hit_at=excluded.last_hit_at,revision=excluded.revision,revision_date=excluded.revision_date,
             revision_digest=excluded.revision_digest,revision_data=excluded.revision_data,rendered=excluded.rendered,
             version=version+1,dirty=1
         WHERE learner_reviews.state='pending' AND
            (learner_reviews.revision_date,learner_reviews.revision,learner_reviews.revision_digest)
                <> (excluded.revision_date,excluded.revision,excluded.revision_digest)
         RETURNING id",
        params![
            chat,
            message,
            draft.sender,
            now,
            rev.revision,
            date,
            rev.digest,
            data,
            rendered
        ],
        |row| row.get(0),
    )
    .optional()
}

impl Db {
    pub(crate) async fn learner_review_target(
        &self,
        id: i64,
        binding: (i64, i64),
        confirm: bool,
    ) -> Result<Option<(i64, i64)>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT chat_id,user_id FROM learner_reviews WHERE id=?1 AND card_chat_id=?2 AND card_message_id=?3
                   AND ((state='pending' AND dirty=0) OR (?4 AND
                         (confirm_id IS NOT NULL OR state IN ('confirmed','already_handled'))))",
                params![id, binding.0, binding.1, confirm],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn learner_claim_review(
        &self,
        id: i64,
        now: i64,
        confirm: bool,
    ) -> Result<Option<ReviewClaim>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // The first hit can predate created_at when a second card for a message opens in the same second.
            let claimed: Option<(i64, i64, i64, String)> = tx
                .query_row(
                    "UPDATE learner_reviews AS v
                 SET state='processing',processing_at=?2,confirm_id=CASE WHEN ?4 THEN id END
                 WHERE id=?1 AND state='pending' AND dirty=0 AND last_hit_at>?3
                   AND NOT EXISTS (
                     SELECT 1 FROM revisions r WHERE r.chat_id=v.chat_id AND r.message_id=v.message_id
                      AND (COALESCE(r.edit_date,r.date),r.revision,r.digest)
                        <> (v.revision_date,v.revision,v.revision_digest)
                      AND r.revision=(SELECT max(head.revision) FROM revisions head
                                       WHERE head.chat_id=v.chat_id AND head.message_id=v.message_id)
                   )
                   AND (NOT ?4 OR NOT EXISTS (
                       SELECT 1 FROM learner_reviews p WHERE p.chat_id=v.chat_id AND p.user_id=v.user_id
                         AND p.state='processing' AND p.confirm_id IS NOT NULL
                   ))
                 RETURNING chat_id,user_id,min(created_at,last_hit_at,coalesce((
                     SELECT min(h.created_at) FROM learner_hits h WHERE h.chat_id=learner_reviews.chat_id
                       AND h.message_id=learner_reviews.message_id AND h.review_id=?1
                 ),created_at)),revision_data",
                    params![id, now, now.saturating_sub(REVIEW_WINDOW), confirm],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let Some((chat, user, first_hit_at, data)) = claimed else {
                let handled = confirm
                    && tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM learner_reviews WHERE id=? AND
                       (confirm_id IS NOT NULL OR state IN ('confirmed','already_handled')))",
                        [id],
                        |row| row.get::<_, bool>(0),
                    )?;
                return Ok(handled.then_some(ReviewClaim::AlreadyHandled));
            };
            let revision = serde_json::from_str(&data).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(error))
            })?;
            if confirm {
                tx.execute(
                    "UPDATE learner_reviews SET state='processing',processing_at=?2,confirm_id=?1
                     WHERE chat_id=?3 AND user_id=?4 AND state='pending'",
                    params![id, now, chat, user],
                )?;
            }
            tx.commit()?;
            Ok(Some(ReviewClaim::Claimed { revision, first_hit_at }))
        })
        .await
    }

    pub(crate) async fn learner_confirm_result(
        &self,
        id: i64,
        claimed_at: i64,
        result: &'static str,
        note: &'static str,
    ) -> Result<Vec<i64>, DbError> {
        self.call(move |conn| {
            if result == "pending" {
                conn.execute(
                    "UPDATE learner_reviews SET state='pending',processing_at=NULL,confirm_id=NULL
                     WHERE confirm_id=? AND processing_at=? AND state='processing'",
                    [id, claimed_at],
                )?;
                return Ok(Vec::new());
            }
            let mut stmt = conn.prepare(
                "UPDATE learner_reviews SET state=?3,processing_at=NULL,confirm_id=NULL,
                    rendered=rendered||char(10)||char(10)||?4,dirty=1,version=version+1
                 WHERE confirm_id=?1 AND processing_at=?2 AND state='processing' RETURNING id",
            )?;
            let mut ids = stmt
                .query_map(params![id, claimed_at, result, note], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ids.sort_unstable();
            Ok(ids)
        })
        .await
    }

    pub(crate) async fn learner_review_not_ad(
        &self,
        id: i64,
        user: i64,
        rev: &Revision,
        now: i64,
    ) -> Result<(), DbError> {
        let text = flagged_example(&rev.snapshot);
        let (chat, message) = (rev.chat_id, rev.message_id);
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let rules: Vec<i64> = {
                let mut stmt = tx.prepare(
                    "UPDATE learner_hits SET outcome=CASE WHEN rowid IN (
                        SELECT max(rowid) FROM learner_hits WHERE chat_id=?1 AND message_id=?2 GROUP BY rule_version
                     ) THEN -2 ELSE -1 END WHERE chat_id=?1 AND message_id=?2 RETURNING rule_version",
                )?;
                let mut rules = stmt
                    .query_map([chat, message], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rules.sort_unstable();
                rules.dedup();
                rules
            };
            let mut suspended = Vec::new();
            for rule in rules {
                if suspend(&tx, rule)? {
                    suspended.push(rule);
                }
            }
            if let Some(text) = text {
                tx.execute(
                    "INSERT INTO learner_examples(chat_id,user_id,message_id,source,label,created_at,text)
                     VALUES(?,?,?,'not_ad',-1,?,?)
                     ON CONFLICT(chat_id,message_id,user_id) WHERE case_id IS NULL DO UPDATE SET
                        source=excluded.source,label=-1,created_at=excluded.created_at,text=excluded.text",
                    params![chat, user, message, now, text],
                )?;
                tx.execute(
                    "UPDATE learner_state SET example_generation=example_generation+1 WHERE id=1",
                    [],
                )?;
            }
            let ids = suspended
                .iter()
                .take(64)
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join("、");
            let note = if ids.is_empty() {
                "已標記為非廣告。".to_owned()
            } else if suspended.len() > 64 {
                format!("已標記為非廣告，已暫停規則 {ids} 等 {} 條。", suspended.len())
            } else {
                format!("已標記為非廣告，已暫停規則 {ids}。")
            };
            finish(&tx, id, "not_ad", &note)?;
            tx.commit()
        })
        .await
    }

    pub(crate) async fn learner_next_card(
        &self,
        filter: Option<i64>,
        after: i64,
        now: i64,
        allow_new: bool,
    ) -> Result<Option<ReviewCard>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT id,chat_id,version,state='pending',card_chat_id,card_message_id,
                CASE WHEN state<>'expired' AND last_hit_at>?5 AND revision_data IS NOT NULL THEN rendered END,user_id,message_id
             FROM learner_reviews WHERE dirty=1 AND id>?1 AND (?2 IS NULL OR id=?2)
               AND (card_message_id IS NOT NULL OR (state='pending' AND last_hit_at>?5 AND ?3
                   AND rendered IS NOT NULL AND revision_data IS NOT NULL
                   AND (SELECT paused=0 FROM learner_state WHERE id=1)))
               AND state<>'processing' AND (SELECT review_send_after FROM learner_state WHERE id=1)<=?4
             ORDER BY id LIMIT 1",
                params![after, filter, allow_new, now, now.saturating_sub(REVIEW_WINDOW)],
                card,
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn learner_review_has_capacity(&self, chat: i64, now: i64, cap: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT count(*)<?3 FROM learner_reviews WHERE chat_id=?1 AND sent_at>?2",
                params![chat, now.saturating_sub(HOUR), cap],
                |row| row.get(0),
            )
        })
        .await
    }

    pub(crate) async fn learner_bind_card(
        &self,
        id: i64,
        version: i64,
        chat: i64,
        message: i64,
        now: i64,
    ) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE learner_reviews SET card_chat_id=?3,card_message_id=?4,sent_at=?5,dirty=(version<>?2)
                 WHERE id=?1 AND card_message_id IS NULL",
                params![id, version, chat, message, now],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn learner_card_synced(&self, id: i64, version: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE learner_reviews SET dirty=0 WHERE id=? AND version=?",
                [id, version],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn learner_backoff_cards(&self, until: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE learner_state SET review_send_after=max(review_send_after,?) WHERE id=1",
                [until],
            )?;
            Ok(())
        })
        .await
    }
}

fn finish(conn: &Connection, id: i64, state: &str, note: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE learner_reviews SET state=?2,processing_at=NULL,rendered=rendered||char(10)||char(10)||?3,
             dirty=1,version=version+1 WHERE id=?1 AND state='processing' AND confirm_id IS NULL",
        params![id, state, note],
    )?;
    Ok(())
}

pub(super) fn prune(conn: &mut Connection, now: i64) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE learner_reviews SET state='pending',processing_at=NULL,confirm_id=NULL
         WHERE state='processing' AND processing_at<=?",
        [now.saturating_sub(PROCESSING_TIMEOUT)],
    )?;
    tx.execute(
        "UPDATE learner_reviews SET state='expired',revision_data=NULL,rendered=NULL,
         dirty=(card_message_id IS NOT NULL),version=version+1
         WHERE state='pending' AND last_hit_at<=?",
        [now.saturating_sub(REVIEW_WINDOW)],
    )?;
    tx.execute(
        "UPDATE learner_reviews SET revision_data=NULL,rendered=NULL
         WHERE state NOT IN ('pending','processing','expired') AND revision_data IS NOT NULL AND last_hit_at<=?",
        [now.saturating_sub(REVIEW_WINDOW)],
    )?;
    tx.execute(
        "DELETE FROM learner_reviews WHERE last_hit_at<? AND state<>'processing'",
        [now.saturating_sub(RETENTION)],
    )?;
    tx.commit()
}
