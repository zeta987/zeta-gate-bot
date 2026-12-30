//! SQLite records for moderation observations, decisions and member history.

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::spam::{Destination, Reason, SharedHit};

use super::{Db, DbError};

const CLEAN_INTERVAL: i64 = 10 * 60;
const ACTIONABLE_WINDOW: i64 = 3600;
pub(crate) const REVISION_RETENTION: i64 = 48 * 3600;
const POST_LEAVE_WINDOW: i64 = 10;
pub(super) const CASE_RETENTION: i64 = 30 * 86400;

pub(super) const CARRIER_ONLY_CASE: &str =
    "EXISTS(SELECT 1 FROM json_each(c.reasons) AS r WHERE r.value->>'code' IN ('carrier_only','media_only'))";
pub(super) const PROFILE_POINTER_ONLY_CASE: &str = "(c.state='open' AND EXISTS(SELECT 1 FROM json_each(c.reasons) AS r
        WHERE r.value->>'code'='profile_pointer_review_only'))";
const OPEN_MANUAL_CASE: &str = "(c.state='open' AND EXISTS(SELECT 1 FROM json_each(c.reasons) AS r
        WHERE r.value->>'code' IN ('manual_blacklist','manual_teach','manual_similar')))";

// Only the card owns this marker. Pending local feedback is not an adverse
// observation, and malformed historical reasons cannot grant this exclusion.
pub(super) fn feedback_only_sql(alias: &str) -> String {
    format!(
        "(CASE WHEN {alias}.state='open' AND json_valid({alias}.reasons)
          THEN coalesce(json_extract({alias}.reasons,'$[0].code')='feedback_review_only',0)
          ELSE 0 END)"
    )
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Revision {
    pub chat_id: i64,
    pub message_id: i64,
    pub revision: i64,
    pub user_id: Option<i64>,
    pub sender_chat_id: Option<i64>,
    pub date: i64,
    pub edit_date: Option<i64>,
    pub digest: String,
    pub dense_len: usize,
    pub destinations: Vec<Destination>,
    pub score: f32,
    pub reasons: Vec<Reason>,
    pub excerpt: Option<String>,
    pub snapshot: String,
    pub lexicon: f32,
    pub non_tenured: bool,
}

impl Revision {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let dense_len_column = row.as_ref().column_index("dense_len")?;
        let stored_dense_len: i64 = row.get(dense_len_column)?;
        let dense_len = usize::try_from(stored_dense_len)
            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(dense_len_column, stored_dense_len))?;
        Ok(Self {
            chat_id: row.get("chat_id")?,
            message_id: row.get("message_id")?,
            revision: row.get("revision")?,
            user_id: row.get("user_id")?,
            sender_chat_id: row.get("sender_chat_id")?,
            date: row.get("date")?,
            edit_date: row.get("edit_date")?,
            digest: row.get("digest")?,
            dense_len,
            destinations: json_field(row, "destinations")?,
            score: row.get("score")?,
            reasons: json_field(row, "reasons")?,
            excerpt: row.get("excerpt")?,
            snapshot: row.get("snapshot")?,
            lexicon: row.get("lexicon")?,
            non_tenured: row.get("non_tenured")?,
        })
    }

    fn insert(&self, conn: &Connection) -> rusqlite::Result<bool> {
        let destinations = encode(&self.destinations)?;
        let reasons = encode(&self.reasons)?;
        let dense_len =
            i64::try_from(self.dense_len).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let changed = conn.execute(
            "INSERT INTO revisions (chat_id, message_id, revision, user_id, sender_chat_id, date, edit_date, digest, \
             dense_len, destinations, score, reasons, excerpt, snapshot, lexicon, non_tenured) \
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT (chat_id,message_id,revision) DO NOTHING",
            params![
                self.chat_id,
                self.message_id,
                self.revision,
                self.user_id,
                self.sender_chat_id,
                self.date,
                self.edit_date,
                self.digest,
                dense_len,
                destinations,
                self.score,
                reasons,
                self.excerpt,
                self.snapshot,
                self.lexicon,
                self.non_tenured,
            ],
        )?;
        if changed == 1 {
            conn.execute(
                "INSERT INTO case_revisions(case_id,superseded)
                 SELECT id,1 FROM cases WHERE chat_id=?1 AND message_id=?2 AND revision<?3
                 ON CONFLICT(case_id) DO UPDATE SET superseded=1 WHERE superseded=0",
                params![self.chat_id, self.message_id, self.revision],
            )?;
        }
        Ok(changed == 1)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MemberMeta {
    pub clean_msgs: u32,
    pub last_clean_at: Option<i64>,
    pub approved: bool,
    pub first_seen: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Case {
    pub id: i64,
    pub chat_id: i64,
    pub user_id: i64,
    pub message_id: i64,
    pub revision: i64,
    pub score: f32,
    pub reasons: Vec<Reason>,
    pub action: String,
    pub state: String,
    pub card_chat_id: Option<i64>,
    pub card_message_id: Option<i64>,
    pub created_at: i64,
    pub decided_by: Option<i64>,
    pub decided_at: Option<i64>,
}

impl Case {
    pub(crate) fn is_feedback_review(&self) -> bool {
        self.reasons
            .first()
            .is_some_and(|reason| reason.code == "feedback_review_only")
    }

    fn insert_with_revision(&self, conn: &Connection, data: &str) -> rusqlite::Result<i64> {
        let id = self.insert(conn)?;
        conn.execute(
            "INSERT INTO case_revisions(case_id,revision_data) VALUES(?,?)",
            params![id, data],
        )?;
        Ok(id)
    }

    pub(crate) fn is_manual_sample(&self) -> bool {
        self.reasons.first().is_some_and(|reason| {
            matches!(
                reason.code.as_str(),
                "manual_blacklist" | "manual_teach" | "manual_similar"
            )
        })
    }

    pub(crate) fn is_carrier_only(&self) -> bool {
        self.reasons
            .iter()
            .any(|reason| matches!(reason.code.as_str(), "carrier_only" | "media_only"))
    }

    pub(super) fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            chat_id: row.get("chat_id")?,
            user_id: row.get("user_id")?,
            message_id: row.get("message_id")?,
            revision: row.get("revision")?,
            score: row.get("score")?,
            reasons: json_field(row, "reasons")?,
            action: row.get("action")?,
            state: row.get("state")?,
            card_chat_id: row.get("card_chat_id")?,
            card_message_id: row.get("card_message_id")?,
            created_at: row.get("created_at")?,
            decided_by: row.get("decided_by")?,
            decided_at: row.get("decided_at")?,
        })
    }

    fn insert(&self, conn: &Connection) -> rusqlite::Result<i64> {
        let reasons = encode(&self.reasons)?;
        conn.query_one(
            "INSERT INTO cases (chat_id, user_id, message_id, revision, score, reasons, action, state, \
             card_chat_id, card_message_id, created_at, decided_by, decided_at) \
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?) RETURNING id",
            params![
                self.chat_id,
                self.user_id,
                self.message_id,
                self.revision,
                self.score,
                reasons,
                self.action,
                self.state,
                self.card_chat_id,
                self.card_message_id,
                self.created_at,
                self.decided_by,
                self.decided_at,
            ],
            |row| row.get(0),
        )
    }
}

fn encode(value: &impl Serialize) -> rusqlite::Result<String> {
    serde_json::to_string(value).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn json_field<T: DeserializeOwned>(row: &Row<'_>, name: &str) -> rusqlite::Result<T> {
    let column = row.as_ref().column_index(name)?;
    let value: String = row.get(column)?;
    serde_json::from_str(&value)
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(error)))
}

impl Db {
    pub async fn observation_history(&self, chat_id: i64, message_id: i64) -> Result<(Option<Revision>, i64), DbError> {
        self.call(move |conn| {
            let latest = latest_revision(conn, chat_id, message_id)?;
            let last_number = match &latest {
                Some(revision) => revision.revision,
                None => conn.query_row(
                    "SELECT COALESCE(MAX(revision),0) FROM cases WHERE chat_id=?1 AND message_id=?2",
                    [chat_id, message_id],
                    |row| row.get(0),
                )?,
            };
            Ok((latest, last_number))
        })
        .await
    }

    pub async fn latest_revision(&self, chat_id: i64, message_id: i64) -> Result<Option<Revision>, DbError> {
        self.call(move |conn| latest_revision(conn, chat_id, message_id)).await
    }

    pub(crate) async fn is_discussion_target(&self, chat_id: i64, message_id: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT CASE
                   WHEN EXISTS(SELECT 1 FROM cases AS c WHERE c.chat_id=?1 AND c.message_id=?2
                     AND NOT {CARRIER_ONLY_CASE} AND NOT {PROFILE_POINTER_ONLY_CASE} AND NOT {feedback}
                     AND NOT EXISTS(SELECT 1 FROM json_each(c.reasons) AS r
                       WHERE r.value->>'code' IN ('reply_discussion','active_member'))) THEN 1
                   WHEN EXISTS(SELECT 1 FROM cases AS c WHERE chat_id=?1 AND message_id=?2
                     AND NOT {CARRIER_ONLY_CASE} AND NOT {PROFILE_POINTER_ONLY_CASE} AND NOT {feedback}) THEN 0
                   ELSE EXISTS(SELECT 1 FROM revisions AS r WHERE chat_id=?1 AND message_id=?2
                     AND COALESCE(json_extract(r.snapshot,'$.carrier_context.score'),r.score)>=4.0)
                 END",
                    feedback = feedback_only_sql("c")
                ),
                [chat_id, message_id],
                |row| row.get(0),
            )
        })
        .await
    }

    pub async fn revision(&self, chat_id: i64, message_id: i64, revision: i64) -> Result<Option<Revision>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT * FROM revisions WHERE chat_id=? AND message_id=? AND revision=?",
                [chat_id, message_id, revision],
                Revision::from_row,
            )
            .optional()
        })
        .await
    }

    pub async fn case_revision(&self, case: &Case) -> Result<Option<Revision>, DbError> {
        let Case {
            id,
            chat_id,
            message_id,
            revision,
            ..
        } = *case;
        self.call(move |conn| retained_case_revision(conn, id, chat_id, message_id, revision))
            .await
    }

    pub async fn case_is_superseded(&self, case: &Case) -> Result<bool, DbError> {
        let Case {
            id,
            chat_id,
            message_id,
            revision,
            ..
        } = *case;
        self.call(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM case_revisions WHERE case_id=?1 AND superseded=1)
                 OR EXISTS(SELECT 1 FROM revisions WHERE chat_id=?2 AND message_id=?3 AND revision>?4)",
                params![id, chat_id, message_id, revision],
                |row| row.get(0),
            )
        })
        .await
    }

    // A feedback card must have its own archived evidence. The ordinary, often
    // clean revision is never a replacement for a missing or stale archive.
    pub(crate) async fn feedback_card_revision(&self, case: &Case, now: i64) -> Result<Option<Revision>, DbError> {
        if case.created_at <= 0 || case.created_at > now || now.saturating_sub(case.created_at) >= CASE_RETENTION {
            return Ok(None);
        }
        let case = case.clone();
        self.call(move |conn| {
            let Some(rev) = conn
                .query_row(
                    "SELECT a.revision_data FROM case_revisions a
                 WHERE a.case_id=?1 AND a.superseded=0 AND a.revision_data IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM members
                       WHERE chat_id=?2 AND user_id=?3 AND joined_at>?4)
                   AND NOT EXISTS (SELECT 1 FROM member_joins
                       WHERE chat_id=?2 AND user_id=?3 AND joined_at>?4)",
                    params![case.id, case.chat_id, case.user_id, case.created_at],
                    |r| json_field::<Revision>(r, "revision_data"),
                )
                .optional()?
            else {
                return Ok(None);
            };
            let at = rev.edit_date.unwrap_or(rev.date);
            if rev.chat_id != case.chat_id
                || rev.user_id != Some(case.user_id)
                || rev.sender_chat_id.is_some()
                || rev.message_id != case.message_id
                || rev.revision != case.revision
                || rev.reasons != case.reasons
                || rev.digest.is_empty()
                || rev.date <= 0
                || at < rev.date
                || at > case.created_at
            {
                return Ok(None);
            }
            let current = latest_revision(conn, case.chat_id, case.message_id)?;
            let same = current.as_ref().map_or_else(
                || now.saturating_sub(at) >= REVISION_RETENTION,
                |r| {
                    r.user_id == rev.user_id
                        && r.sender_chat_id.is_none()
                        && r.revision == rev.revision
                        && r.digest == rev.digest
                        && r.date == rev.date
                        && r.edit_date == rev.edit_date
                },
            );
            Ok(same.then_some(rev))
        })
        .await
    }

    pub async fn latest_user_revision(&self, chat_id: i64, user_id: i64) -> Result<Option<Revision>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT * FROM revisions WHERE chat_id=? AND COALESCE(sender_chat_id,user_id)=? \
                 ORDER BY COALESCE(edit_date,date) DESC, message_id DESC, revision DESC LIMIT 1",
                [chat_id, user_id],
                Revision::from_row,
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn has_other_case(&self, chat_id: i64, user_id: i64, message_id: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM cases AS c WHERE chat_id=? AND user_id=? AND message_id<>?
                     AND NOT {CARRIER_ONLY_CASE} AND NOT {PROFILE_POINTER_ONLY_CASE} AND NOT {OPEN_MANUAL_CASE}
                     AND NOT {feedback})",
                    feedback = feedback_only_sql("c")
                ),
                [chat_id, user_id, message_id],
                |row| row.get(0),
            )
        })
        .await
    }

    pub(crate) async fn has_other_authored_message_or_any_case(
        &self,
        chat_id: i64,
        user_id: i64,
        message_id: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT EXISTS(
                    SELECT 1 FROM messages m
                    WHERE m.chat_id=?1 AND m.user_id=?2 AND m.message_id<>?3
                      AND NOT EXISTS(SELECT 1 FROM service_messages s
                                     WHERE s.chat_id=m.chat_id AND s.message_id=m.message_id)
                 )
                     OR EXISTS(SELECT 1 FROM cases AS c WHERE chat_id=?1 AND user_id=?2
                         AND NOT {feedback} AND (c.message_id<>?3 OR NOT {PROFILE_POINTER_ONLY_CASE}))",
                    feedback = feedback_only_sql("c")
                ),
                [chat_id, user_id, message_id],
                |row| row.get(0),
            )
        })
        .await
    }

    pub(crate) async fn post_leave_observation(
        &self,
        chat_id: i64,
        user_id: i64,
        message_id: Option<i64>,
        left_at: Option<i64>,
    ) -> Result<Option<(Revision, i64)>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT r.*, d.left_at FROM member_departures d
                 JOIN messages m ON m.chat_id=d.chat_id AND m.user_id=d.user_id
                    AND m.date BETWEEN d.left_at-?5 AND d.left_at
                 JOIN revisions r ON r.chat_id=m.chat_id AND r.message_id=m.message_id
                    AND r.user_id=m.user_id AND r.date=m.date AND r.sender_chat_id IS NULL
                 WHERE d.chat_id=?1 AND d.user_id=?2 AND d.voluntary=1
                    AND (?3 IS NULL OR m.message_id=?3) AND (?4 IS NULL OR d.left_at=?4)
                    AND NOT EXISTS (SELECT 1 FROM service_messages s WHERE s.chat_id=m.chat_id
                                    AND s.message_id=m.message_id)
                    AND r.revision=(SELECT MAX(newer.revision) FROM revisions newer
                        WHERE newer.chat_id=r.chat_id AND newer.message_id=r.message_id)
                    AND NOT EXISTS (SELECT 1 FROM member_joins j WHERE j.chat_id=d.chat_id AND j.user_id=d.user_id
                        AND j.joined_at>m.date AND j.joined_at<=d.left_at)
                    AND NOT EXISTS (SELECT 1 FROM members j WHERE j.chat_id=d.chat_id AND j.user_id=d.user_id
                        AND j.joined_at>m.date AND j.joined_at<=d.left_at)
                 ORDER BY d.left_at,m.message_id LIMIT 1",
                params![chat_id, user_id, message_id, left_at, POST_LEAVE_WINDOW],
                |row| Ok((Revision::from_row(row)?, row.get("left_at")?)),
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn has_post_leave_ban(
        &self,
        chat_id: i64,
        user_id: i64,
        message_id: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM cases c WHERE chat_id=?1 AND user_id=?2 AND message_id=?3
                    AND state IN ('banned','undone') AND EXISTS (SELECT 1 FROM json_each(c.reasons)
                        WHERE value->>'code'='post_and_leave'))",
                [chat_id, user_id, message_id],
                |row| row.get(0),
            )
        })
        .await
    }

    pub(crate) async fn can_claim_post_leave(
        &self,
        revision: &Revision,
        new_case_id: Option<i64>,
        bot_id: Option<i64>,
    ) -> Result<bool, DbError> {
        let Some(user_id) = revision.user_id else {
            return Ok(false);
        };
        let (chat_id, message_id, revision) = (revision.chat_id, revision.message_id, revision.revision);
        self.call(move |conn| {
            Ok(post_leave_case(conn, chat_id, user_id, message_id, revision, new_case_id, bot_id)?.is_some())
        })
        .await
    }

    pub(crate) async fn claim_post_leave(
        &self,
        mut ban: Case,
        reason: Reason,
        new_case_id: Option<i64>,
        bot_id: Option<i64>,
    ) -> Result<Option<Case>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Message indexing happens before the sender lock, so recheck at the claim.
            let Some(current) = post_leave_case(
                &tx,
                ban.chat_id,
                ban.user_id,
                ban.message_id,
                ban.revision,
                new_case_id,
                bot_id,
            )?
            else {
                return Ok(None);
            };
            if let Some(mut case) = current {
                case.reasons.insert(0, reason);
                case.action = ban.action;
                if ban.state != "open" {
                    case.state = ban.state;
                }
                tx.execute(
                    "UPDATE cases SET action=?1,state=?2,reasons=?3 WHERE id=?4",
                    params![case.action, case.state, encode(&case.reasons)?, case.id],
                )?;
                ban = case;
            } else {
                ban.reasons.insert(0, reason);
                ban.id = ban.insert(&tx)?;
            }
            tx.commit()?;
            Ok(Some(ban))
        })
        .await
    }

    pub async fn save_revision(&self, revision: &Revision) -> Result<bool, DbError> {
        let revision = revision.clone();
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = revision.insert(&tx)?;
            tx.commit()?;
            Ok(changed)
        })
        .await
    }

    /// Record the observation once. The inner option contains the case ID when requested.
    pub async fn save_observation(
        &self,
        revision: &Revision,
        case: Option<&Case>,
    ) -> Result<Option<Option<i64>>, DbError> {
        self.save_observation_with_evidence(revision, case, None, &[]).await
    }

    pub(crate) async fn save_observation_with_evidence(
        &self,
        revision: &Revision,
        case: Option<&Case>,
        fingerprint: Option<i64>,
        shared_hits: &[SharedHit],
    ) -> Result<Option<Option<i64>>, DbError> {
        let revision = revision.clone();
        let case = case.cloned();
        let shared_hits = shared_hits.to_vec();
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !revision.insert(&tx)? {
                return Ok(None);
            }
            let case_id = if let Some(case) = case {
                let id = case.insert(&tx)?;
                super::registry::record_shared_hits(&tx, id, case.created_at, &shared_hits)?;
                if let Some(fingerprint) = fingerprint {
                    tx.execute(
                        "INSERT INTO body_edit_bans(case_id,chat_id,user_id,fingerprint_id,created_at)
                         SELECT ?1,?2,?3,?4,?5 WHERE EXISTS (SELECT 1 FROM body_fingerprints WHERE id=?4)",
                        params![id, case.chat_id, case.user_id, fingerprint, case.created_at],
                    )?;
                }
                Some(id)
            } else {
                None
            };
            tx.commit()?;
            Ok(Some(case_id))
        })
        .await
    }

    pub async fn member_meta(&self, chat_id: i64, user_id: i64) -> Result<MemberMeta, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT clean_msgs, last_clean_at, approved, first_seen FROM member_meta WHERE chat_id=? AND user_id=?",
                [chat_id, user_id],
                |row| {
                    Ok(MemberMeta {
                        clean_msgs: row.get(0)?,
                        last_clean_at: row.get(1)?,
                        approved: row.get(2)?,
                        first_seen: row.get(3)?,
                    })
                },
            )
            .optional()
            .map(Option::unwrap_or_default)
        })
        .await
    }

    /// Retain the earliest recorded observation even when events reach the database out of order.
    pub async fn observe_member(&self, chat_id: i64, user_id: i64, now: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO member_meta (chat_id,user_id,first_seen) VALUES (?,?,?) \
                 ON CONFLICT(chat_id,user_id) DO UPDATE SET first_seen=excluded.first_seen \
                 WHERE member_meta.first_seen IS NULL OR excluded.first_seen<member_meta.first_seen",
                [chat_id, user_id, now],
            )?;
            Ok(())
        })
        .await
    }

    /// Credit a substantive unedited message once per ten-minute window for this member.
    pub async fn credit_clean_message(&self, chat_id: i64, user_id: i64, now: i64) -> Result<bool, DbError> {
        self.credit_clean(chat_id, user_id, now, None).await
    }

    /// Skip a repost while a different earlier message has the same digest in retained history.
    pub async fn credit_clean_revision(
        &self,
        chat_id: i64,
        user_id: i64,
        message_id: i64,
        digest: &str,
        now: i64,
    ) -> Result<bool, DbError> {
        self.credit_clean(chat_id, user_id, now, Some((message_id, digest.to_owned())))
            .await
    }

    async fn credit_clean(
        &self,
        chat_id: i64,
        user_id: i64,
        now: i64,
        original: Option<(i64, String)>,
    ) -> Result<bool, DbError> {
        let (message_id, digest) = original.map_or((None, None), |(id, digest)| (Some(id), Some(digest)));
        self.call(move |conn| {
            let changed = conn.execute(
                "INSERT INTO member_meta (chat_id,user_id,clean_msgs,last_clean_at) SELECT ?1,?2,1,?3 \
                 WHERE ?4 IS NULL OR NOT EXISTS (SELECT 1 FROM revisions \
                   WHERE chat_id=?1 AND COALESCE(sender_chat_id,user_id)=?2 AND message_id<?4 AND digest=?5 \
                     AND COALESCE(edit_date,date) BETWEEN ?6 AND ?3) \
                 ON CONFLICT(chat_id,user_id) DO UPDATE SET clean_msgs=MIN(clean_msgs+1,4294967295), \
                 last_clean_at=excluded.last_clean_at WHERE last_clean_at IS NULL OR last_clean_at<=?7",
                params![
                    chat_id,
                    user_id,
                    now,
                    message_id,
                    digest,
                    now.saturating_sub(REVISION_RETENTION),
                    now.saturating_sub(CLEAN_INTERVAL)
                ],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    pub async fn approve_member(&self, chat_id: i64, user_id: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO member_meta (chat_id,user_id,approved) VALUES (?,?,1) \
                 ON CONFLICT(chat_id,user_id) DO UPDATE SET approved=1",
                [chat_id, user_id],
            )?;
            Ok(())
        })
        .await
    }

    /// Use the latest verification session for this chat and user.
    pub async fn member_account_flag(&self, chat_id: i64, user_id: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM session_meta WHERE account_flag IS NOT NULL AND sid=( \
                   SELECT sid FROM sessions WHERE chat_id=? AND user_id=? ORDER BY created_at DESC, rowid DESC LIMIT 1 \
                 ))",
                [chat_id, user_id],
                |row| row.get(0),
            )
        })
        .await
    }

    pub async fn recent_actionable(
        &self,
        chat_id: i64,
        user_id: i64,
        message_id: i64,
        now: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM cases AS c WHERE chat_id=? AND user_id=? AND message_id NOT IN(0,?)
                     AND created_at>=? AND created_at<=? AND action IN ('review','delete_mute','ban')
                     AND state IN ('open','banned','muted','confirmed','deleted')
                     AND NOT EXISTS(SELECT 1 FROM json_each(c.reasons) AS r
                       WHERE r.value->>'code' IN ('reply_discussion','active_member'))
                     AND NOT {CARRIER_ONLY_CASE} AND NOT {PROFILE_POINTER_ONLY_CASE} AND NOT {OPEN_MANUAL_CASE}
                     AND NOT {feedback})",
                    feedback = feedback_only_sql("c")
                ),
                [chat_id, user_id, message_id, now.saturating_sub(ACTIONABLE_WINDOW), now],
                |row| row.get(0),
            )
        })
        .await
    }

    pub async fn create_case(&self, case: &Case) -> Result<i64, DbError> {
        let case = case.clone();
        self.call(move |conn| case.insert(conn)).await
    }

    pub(crate) async fn create_case_with_revision(&self, case: &Case, rev: &Revision) -> Result<i64, DbError> {
        let case = case.clone();
        let revision_data = encode(rev)?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let id = case.insert_with_revision(&tx, &revision_data)?;
            tx.commit()?;
            Ok(id)
        })
        .await
    }

    pub(crate) async fn create_feedback_review(
        &self,
        case: Case,
        rev: &Revision,
    ) -> Result<Option<(i64, Case)>, DbError> {
        let revision_data = encode(rev)?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // This very message may have earned the third clean credit. Serialize
            // the final approval, pause and credit check with creating the card.
            if super::feedback_guard::protected(&tx, case.chat_id, case.user_id, case.created_at)? {
                return Ok(None);
            }
            let id = case.insert_with_revision(&tx, &revision_data)?;
            tx.commit()?;
            Ok(Some((id, case)))
        })
        .await
    }

    pub async fn get_case(&self, id: i64) -> Result<Option<Case>, DbError> {
        self.call(move |conn| {
            conn.query_row("SELECT * FROM cases WHERE id=?", [id], Case::from_row)
                .optional()
        })
        .await
    }

    pub async fn set_case_card(&self, id: i64, card_chat_id: i64, card_message_id: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE cases SET card_chat_id=?, card_message_id=? WHERE id=?",
                [card_chat_id, card_message_id, id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn claim_case(
        &self,
        id: i64,
        expected_state: &str,
        new_state: &str,
        decided_by: i64,
        now: i64,
    ) -> Result<bool, DbError> {
        let expected_state = expected_state.to_owned();
        let new_state = new_state.to_owned();
        self.call(move |conn| {
            let changed = conn.execute(
                "UPDATE cases SET state=?, decided_by=?, decided_at=? WHERE id=? AND state=?",
                params![new_state, decided_by, now, id, expected_state],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    pub async fn latest_ban_case(&self, chat_id: i64, user_id: i64) -> Result<Option<Case>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT * FROM cases WHERE chat_id=? AND user_id=? AND state IN ('banned','learned_ban','confirmed') \
                 ORDER BY COALESCE(decided_at,created_at) DESC, id DESC LIMIT 1",
                [chat_id, user_id],
                Case::from_row,
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn has_ban_case_after(
        &self,
        chat_id: i64,
        user_id: i64,
        first_hit_at: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM cases WHERE chat_id=? AND user_id=? AND created_at>?
                   AND state IN ('banned','learned_ban','confirmed'))",
                [chat_id, user_id, first_hit_at],
                |row| row.get(0),
            )
        })
        .await
    }
}

// The outer option indicates eligibility, and the inner option holds the case to promote.
fn post_leave_case(
    conn: &Connection,
    chat_id: i64,
    user_id: i64,
    message_id: i64,
    revision: i64,
    new_case_id: Option<i64>,
    bot_id: Option<i64>,
) -> rusqlite::Result<Option<Option<Case>>> {
    // Evaluate an independent departure against the original revision. Never
    // promote a feedback-only card or its archived copy into a ban.
    let feedback = feedback_only_sql("c");
    if conn.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM messages m WHERE chat_id=?1 AND user_id=?2 AND message_id<>?3
                AND NOT EXISTS (SELECT 1 FROM service_messages s WHERE s.chat_id=m.chat_id
                                AND s.message_id=m.message_id))
             OR EXISTS (SELECT 1 FROM cases c WHERE chat_id=?1 AND user_id=?2 AND NOT {feedback}
                AND (message_id<>?3 OR (decided_by IS NOT NULL AND decided_by IS NOT ?4)))
             OR ?5 IS NOT (SELECT MAX(revision) FROM revisions WHERE chat_id=?1 AND message_id=?3)"
        ),
        params![chat_id, user_id, message_id, bot_id, revision],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    let current = conn
        .query_row(
            &format!(
                "SELECT * FROM cases c WHERE chat_id=?1 AND user_id=?2 AND message_id=?3 AND NOT {feedback}
             ORDER BY revision DESC,id DESC LIMIT 1"
            ),
            params![chat_id, user_id, message_id],
            Case::from_row,
        )
        .optional()?;
    if let Some(case) = &current {
        if case.is_manual_sample() {
            return Ok(None);
        }
        let open = case.state == "open"
            && case.decided_by.is_none()
            && (matches!(case.action.as_str(), "review" | "delete_mute") || new_case_id == Some(case.id));
        let auto_delete_mute = matches!(case.state.as_str(), "open" | "muted")
            && case.action == "delete_mute"
            && case.decided_by.is_some()
            && case.decided_by == bot_id;
        if case.revision != revision || !(open || auto_delete_mute) {
            return Ok(None);
        }
    }
    Ok(Some(current))
}

fn latest_revision(conn: &Connection, chat_id: i64, message_id: i64) -> rusqlite::Result<Option<Revision>> {
    conn.query_row(
        "SELECT * FROM revisions WHERE chat_id=? AND message_id=? ORDER BY revision DESC LIMIT 1",
        [chat_id, message_id],
        Revision::from_row,
    )
    .optional()
}

pub(super) fn retained_case_revision(
    conn: &Connection,
    case_id: i64,
    chat_id: i64,
    message_id: i64,
    revision: i64,
) -> rusqlite::Result<Option<Revision>> {
    let archived = conn
        .query_row(
            "SELECT revision_data FROM case_revisions WHERE case_id=? AND revision_data IS NOT NULL",
            [case_id],
            |row| json_field(row, "revision_data"),
        )
        .optional()?;
    if archived.is_some() {
        return Ok(archived);
    }
    conn.query_row(
        "SELECT * FROM revisions WHERE chat_id=? AND message_id=? AND revision=?",
        [chat_id, message_id, revision],
        Revision::from_row,
    )
    .optional()
}

pub(super) fn adopt_case_revisions(conn: &Connection) -> rusqlite::Result<()> {
    let already_adopted = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='case_revisions' AND type='table')",
        [],
        |row| row.get(0),
    )?;
    if already_adopted {
        return Ok(());
    }
    conn.execute_batch(
        "CREATE TABLE case_revisions (
             case_id INTEGER PRIMARY KEY REFERENCES cases(id) ON DELETE CASCADE,
             revision_data TEXT,
             superseded INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX ix_cases_revision ON cases(chat_id,message_id,revision);
         INSERT INTO case_revisions(case_id,superseded)
         SELECT c.id,1 FROM cases c WHERE EXISTS (
             SELECT 1 FROM revisions r WHERE r.chat_id=c.chat_id AND r.message_id=c.message_id AND r.revision>c.revision
         );
         UPDATE revisions SET snapshot=json_object('categories',json('[]'),'allowlist',json((
             SELECT json_group_array(allowed.value) FROM json_each(revisions.snapshot,'$.allowlist') allowed
             WHERE EXISTS(SELECT 1 FROM json_each(revisions.destinations) d WHERE d.value->>'value'=allowed.value)
         ))), excerpt=NULL, reasons='[]'
         WHERE score<4 AND json_valid(snapshot) AND json_type(snapshot,'$.variants')='array' AND NOT EXISTS (
             SELECT 1 FROM json_each(revisions.reasons) r
             WHERE r.value->>'code' IN ('campaign','confirmed_dest','provisional_dest','fp_confirmed','fp_provisional')
         );",
    )
}

pub(super) fn prune(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM cases WHERE created_at<?",
        [now.saturating_sub(CASE_RETENTION)],
    )?;
    let revision_cutoff = now.saturating_sub(REVISION_RETENTION);
    conn.execute("DELETE FROM member_departures WHERE left_at<?", [revision_cutoff])?;
    conn.execute("DELETE FROM member_joins WHERE joined_at<?", [revision_cutoff])?;
    let mut stmt = conn.prepare(
        "SELECT c.id AS case_id, r.* FROM revisions r JOIN cases c USING(chat_id,message_id,revision)
         WHERE COALESCE(r.edit_date,r.date)<?1 AND json_type(r.snapshot,'$.variants')='array'",
    )?;
    let mut archive = conn.prepare(
        "INSERT INTO case_revisions(case_id,revision_data) VALUES(?1,?2)
         ON CONFLICT(case_id) DO UPDATE SET revision_data=excluded.revision_data
             WHERE case_revisions.revision_data IS NULL",
    )?;
    let mut rows = stmt.query([revision_cutoff])?;
    while let Some(row) = rows.next()? {
        let case_id: i64 = row.get("case_id")?;
        archive.execute(params![case_id, encode(&Revision::from_row(row)?)?])?;
    }
    conn.execute(
        "DELETE FROM revisions WHERE COALESCE(edit_date,date)<?",
        [revision_cutoff],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_open_case_with_the_primary_feedback_reason_is_excluded() {
        let conn = Connection::open_in_memory().unwrap();
        let sql = format!(
            "SELECT {} FROM (SELECT ?1 AS state,?2 AS reasons) c",
            feedback_only_sql("c")
        );
        let reason = r#"[{"code":"feedback_review_only"}]"#;
        for (state, reasons, expected) in [
            ("open", Some(reason), true),
            ("confirmed", Some(reason), false),
            (
                "open",
                Some(r#"[{"code":"lexicon"},{"code":"feedback_review_only"}]"#),
                false,
            ),
            ("open", Some("[]"), false),
            ("open", Some("invalid"), false),
            ("open", None, false),
        ] {
            let excluded: bool = conn.query_row(&sql, params![state, reasons], |r| r.get(0)).unwrap();
            assert_eq!(excluded, expected, "{state} {reasons:?}");
        }
    }
}
