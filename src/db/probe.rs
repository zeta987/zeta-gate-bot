use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use super::{Db, DbError, moderation::REVISION_RETENTION};

const CHECK_DELAY: i64 = 90;
const MAX_OVERDUE: i64 = 15 * 60;
const UNKNOWN_JOIN_WINDOW: i64 = 120;
pub(crate) const PROBE_KICK_SECONDS: i64 = 60;

const MIGRATION: &str = r"
CREATE TABLE IF NOT EXISTS message_probes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    date INTEGER NOT NULL,
    joined_at INTEGER,
    created_at INTEGER NOT NULL,
    due_at INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN (
        'pending', 'checking', 'ready', 'sending', 'review', 'retired', 'kick_claimed', 'passed'
    )),
    outcome TEXT CHECK (outcome IN ('present', 'unavailable', 'indeterminate')),
    review_only INTEGER NOT NULL DEFAULT 0 CHECK (review_only IN (0, 1)),
    card_chat_id INTEGER,
    card_message_id INTEGER,
    claimed_at INTEGER,
    UNIQUE (chat_id, message_id)
);
CREATE INDEX IF NOT EXISTS ix_message_probes_due ON message_probes(state, due_at);
CREATE INDEX IF NOT EXISTS ix_message_probes_member ON message_probes(chat_id, user_id, state);

CREATE TABLE IF NOT EXISTS message_probe_copies (
    probe_id INTEGER NOT NULL REFERENCES message_probes(id),
    chat_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    PRIMARY KEY (probe_id, chat_id, message_id)
);
";

// Instrument this connection without adding triggers to the legacy on-disk schema.
const INVALIDATION_TRIGGERS: &str = r"
CREATE TEMP TRIGGER IF NOT EXISTS probe_later_message AFTER INSERT ON main.messages
BEGIN
    UPDATE message_probes SET state='retired'
    WHERE chat_id=NEW.chat_id AND user_id=NEW.user_id AND message_id<>NEW.message_id
      AND state IN ('pending','checking','ready','sending','review');
END;

CREATE TEMP TRIGGER IF NOT EXISTS probe_later_revision AFTER INSERT ON main.revisions
WHEN NEW.edit_date IS NOT NULL OR NEW.revision>1
BEGIN
    UPDATE message_probes SET state='retired'
    WHERE chat_id=NEW.chat_id AND message_id=NEW.message_id
      AND state IN ('pending','checking','ready','sending','review');
END;

CREATE TEMP TRIGGER IF NOT EXISTS probe_membership_change AFTER UPDATE OF joined_at, source ON main.members
WHEN NEW.joined_at IS NOT OLD.joined_at OR NEW.source IS NOT OLD.source
BEGIN
    UPDATE message_probes SET state='retired'
    WHERE chat_id=NEW.chat_id AND user_id=NEW.user_id
      AND state IN ('pending','checking','ready','sending','review');
END;

CREATE TEMP TRIGGER IF NOT EXISTS probe_later_join AFTER INSERT ON main.member_joins
BEGIN
    UPDATE message_probes SET state='retired'
    WHERE chat_id=NEW.chat_id AND user_id=NEW.user_id
      AND state IN ('pending','checking','ready','sending','review');
END;

CREATE TEMP TRIGGER IF NOT EXISTS probe_later_departure AFTER INSERT ON main.member_departures
BEGIN
    UPDATE message_probes SET state='retired'
    WHERE chat_id=NEW.chat_id AND user_id=NEW.user_id
      AND state IN ('pending','checking','ready','sending','review');
END;

CREATE TEMP TRIGGER IF NOT EXISTS probe_later_case AFTER INSERT ON main.cases
BEGIN
    UPDATE message_probes SET state='retired'
    WHERE chat_id=NEW.chat_id AND user_id=NEW.user_id
      AND state IN ('pending','checking','ready','sending','review');
END;
";

pub(super) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(MIGRATION)?;
    if !super::migrate::has_column(conn, "message_probes", "review_only")? {
        conn.execute_batch(
            "ALTER TABLE message_probes ADD COLUMN review_only INTEGER NOT NULL DEFAULT 0 CHECK (review_only IN (0, 1))",
        )?;
    }
    conn.execute_batch(INVALIDATION_TRIGGERS)?;
    // A previous process may have made the external request before losing its response.
    conn.execute(
        "UPDATE message_probes SET state='retired' WHERE state IN ('checking','sending')",
        [],
    )?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    Present,
    Unavailable,
    /// Weak evidence carries the legacy indeterminate tag so a rollback cannot authorize action.
    UnavailableForReview,
    Indeterminate,
}

impl ProbeOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Unavailable => "unavailable",
            Self::UnavailableForReview | Self::Indeterminate => "indeterminate",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeAction {
    Kick,
    Pass,
    AutoKick,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Probe {
    pub id: i64,
    pub chat_id: i64,
    pub user_id: i64,
    pub message_id: i64,
    pub due_at: i64,
    pub outcome: Option<ProbeOutcome>,
}

impl Probe {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let outcome = match row.get_ref("outcome")? {
            rusqlite::types::ValueRef::Text(b"present") => Some(ProbeOutcome::Present),
            rusqlite::types::ValueRef::Text(b"unavailable") => Some(ProbeOutcome::Unavailable),
            rusqlite::types::ValueRef::Text(b"indeterminate") if row.get::<_, bool>("review_only")? => {
                Some(ProbeOutcome::UnavailableForReview)
            }
            rusqlite::types::ValueRef::Text(b"indeterminate") => Some(ProbeOutcome::Indeterminate),
            _ => None,
        };
        Ok(Self {
            id: row.get("id")?,
            chat_id: row.get("chat_id")?,
            user_id: row.get("user_id")?,
            message_id: row.get("message_id")?,
            due_at: row.get("due_at")?,
            outcome,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeCopy {
    pub probe_id: i64,
    pub chat_id: i64,
    pub message_id: i64,
}

// A nullable join date differentiates a documented join from a recent first sighting.
// Both paths require that the complete known observation history is within retention.
fn eligible_join(
    conn: &Connection,
    chat_id: i64,
    user_id: i64,
    message_id: i64,
    date: i64,
    observed_at: i64,
) -> rusqlite::Result<Option<Option<i64>>> {
    conn.query_row(
        "SELECT m.joined_at FROM members m
         JOIN member_meta meta USING (chat_id,user_id)
         JOIN messages p USING (chat_id,user_id)
         JOIN revisions r USING (chat_id,message_id)
         WHERE m.chat_id=?1 AND m.user_id=?2 AND p.message_id=?3 AND p.date=?4
           AND r.user_id=m.user_id AND r.sender_chat_id IS NULL AND r.date=p.date
           AND r.revision=1 AND r.edit_date IS NULL AND r.non_tenured=1
           AND meta.approved=0 AND meta.first_seen BETWEEN ?6 AND ?5
           AND (meta.clean_msgs=0 OR (
               meta.clean_msgs=1 AND meta.last_clean_at=?5 AND r.dense_len>=20
               AND r.score<2 AND r.destinations='[]'
           ))
           AND (
               (m.source<>'left' AND m.joined_at BETWEEN ?6 AND p.date AND EXISTS (
                   SELECT 1 FROM member_joins j WHERE j.chat_id=m.chat_id AND j.user_id=m.user_id
                     AND j.joined_at=m.joined_at
               )) OR (m.source='seen' AND m.joined_at IS NULL AND meta.first_seen>=?7)
           )
           AND NOT EXISTS (
               SELECT 1 FROM member_joins j WHERE j.chat_id=m.chat_id AND j.user_id=m.user_id
                 AND j.joined_at IS NOT m.joined_at
           )
           AND NOT EXISTS (SELECT 1 FROM member_departures WHERE chat_id=m.chat_id AND user_id=m.user_id)
           AND NOT EXISTS (
               SELECT 1 FROM messages o WHERE o.chat_id=m.chat_id AND o.user_id=m.user_id
                 AND o.message_id<>p.message_id AND NOT EXISTS (
                     SELECT 1 FROM service_messages WHERE chat_id=o.chat_id AND message_id=o.message_id
                 )
           )
           AND NOT EXISTS (
               SELECT 1 FROM service_messages WHERE chat_id=p.chat_id AND message_id=p.message_id
           )
           AND NOT EXISTS (
               SELECT 1 FROM revisions o WHERE o.chat_id=r.chat_id AND COALESCE(o.sender_chat_id,o.user_id)=m.user_id
                 AND (o.message_id<>r.message_id OR o.revision<>1 OR o.edit_date IS NOT NULL)
           )
           AND NOT EXISTS (SELECT 1 FROM cases WHERE chat_id=m.chat_id AND user_id=m.user_id)
           AND NOT EXISTS (SELECT 1 FROM bans WHERE chat_id=m.chat_id AND user_id=m.user_id)
           AND NOT EXISTS (
               SELECT 1 FROM sessions WHERE chat_id=m.chat_id AND user_id=m.user_id
                 AND status IN ('pending','review')
           )",
        params![
            chat_id,
            user_id,
            message_id,
            date,
            observed_at,
            observed_at.saturating_sub(REVISION_RETENTION),
            date.saturating_sub(UNKNOWN_JOIN_WINDOW),
        ],
        |row| row.get(0),
    )
    .optional()
}

const RETIRE: &str = "UPDATE message_probes SET state='retired'
    WHERE state IN ('pending','checking','ready','sending','review')";

fn retire(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute(&format!("{RETIRE} AND id=?"), [id])?;
    Ok(())
}

fn expire(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        &format!("{RETIRE} AND ((state='review' AND date<?1) OR (state<>'review' AND due_at<?2))"),
        [now.saturating_sub(REVISION_RETENTION), now.saturating_sub(MAX_OVERDUE)],
    )?;
    Ok(())
}

fn transition(
    conn: &mut Connection,
    id: i64,
    now: i64,
    expected_state: &str,
    change: impl FnOnce(&Connection, &Probe) -> rusqlite::Result<bool>,
) -> rusqlite::Result<Option<Probe>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some((probe, date, joined_at, created_at)) = tx
        .query_row(
            "SELECT * FROM message_probes WHERE id=? AND state=?",
            params![id, expected_state],
            |row| {
                Ok((
                    Probe::from_row(row)?,
                    row.get("date")?,
                    row.get::<_, Option<i64>>("joined_at")?,
                    row.get("created_at")?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    if now < probe.due_at {
        return Ok(None);
    }
    let expired = if expected_state == "review" {
        // Once delivered, a moderator may decide while the original observation is still retained.
        date < now.saturating_sub(REVISION_RETENTION)
    } else {
        probe.due_at < now.saturating_sub(MAX_OVERDUE)
    };
    if expired
        || eligible_join(&tx, probe.chat_id, probe.user_id, probe.message_id, date, created_at)? != Some(joined_at)
    {
        retire(&tx, id)?;
        tx.commit()?;
        return Ok(None);
    }
    let changed = change(&tx, &probe)?;
    tx.commit()?;
    Ok(changed.then_some(probe))
}

pub(super) fn prune(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    expire(conn, now)?;
    conn.execute(
        "DELETE FROM message_probes WHERE due_at<? AND NOT EXISTS (
             SELECT 1 FROM message_probe_copies WHERE probe_id=message_probes.id
         )",
        [now.saturating_sub(super::moderation::CASE_RETENTION)],
    )?;
    Ok(())
}

impl Db {
    /// Enroll after persisting an eligible original observation and any credit for that message.
    pub(crate) async fn create_probe(
        &self,
        chat_id: i64,
        user_id: i64,
        message_id: i64,
        date: i64,
        now: i64,
    ) -> Result<Option<i64>, DbError> {
        let due_at = date.saturating_add(CHECK_DELAY);
        if date > now || due_at < now.saturating_sub(MAX_OVERDUE) {
            return Ok(None);
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let Some(joined_at) = eligible_join(&tx, chat_id, user_id, message_id, date, now)? else {
                return Ok(None);
            };
            let id = tx
                .query_row(
                    "INSERT INTO message_probes (chat_id,user_id,message_id,date,joined_at,created_at,due_at)
                     VALUES (?,?,?,?,?,?,?) ON CONFLICT (chat_id,message_id) DO NOTHING RETURNING id",
                    params![chat_id, user_id, message_id, date, joined_at, now, due_at],
                    |row| row.get(0),
                )
                .optional()?;
            tx.commit()?;
            Ok(id)
        })
        .await
    }

    pub(crate) async fn retire_probe(&self, id: i64) -> Result<(), DbError> {
        self.call(move |conn| retire(conn, id)).await
    }

    pub(crate) async fn retire_member_probes(&self, chat_id: i64, user_id: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(&format!("{RETIRE} AND chat_id=? AND user_id=?"), [chat_id, user_id])?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn probe(&self, id: i64) -> Result<Option<Probe>, DbError> {
        self.call(move |conn| {
            conn.query_row("SELECT * FROM message_probes WHERE id=?", [id], Probe::from_row)
                .optional()
        })
        .await
    }

    /// Outstanding checks and durable results awaiting a delivery or action.
    pub(crate) async fn due_probes(&self, now: i64) -> Result<Vec<Probe>, DbError> {
        self.call(move |conn| {
            expire(conn, now)?;
            conn.prepare(
                "SELECT * FROM message_probes WHERE state IN ('pending','ready') AND due_at<=?
                 ORDER BY due_at,id LIMIT 100",
            )?
            .query_map([now], Probe::from_row)?
            .collect()
        })
        .await
    }

    pub(crate) async fn claim_probe_check(&self, id: i64, now: i64) -> Result<Option<Probe>, DbError> {
        self.call(move |conn| {
            transition(conn, id, now, "pending", |conn, _| {
                conn.execute("UPDATE message_probes SET state='checking' WHERE id=?", [id])
                    .map(|count| count == 1)
            })
        })
        .await
    }

    pub(crate) async fn publish_probe_result(&self, id: i64, outcome: ProbeOutcome, now: i64) -> Result<bool, DbError> {
        let state = if outcome == ProbeOutcome::Indeterminate {
            "retired"
        } else {
            "ready"
        };
        self.call(move |conn| {
            transition(conn, id, now, "checking", |conn, _| {
                conn.execute(
                    "UPDATE message_probes SET state=?,outcome=?,review_only=? WHERE id=?",
                    params![
                        state,
                        outcome.as_str(),
                        outcome == ProbeOutcome::UnavailableForReview,
                        id
                    ],
                )
                .map(|count| count == 1)
            })
            .map(|probe| probe.is_some())
        })
        .await
    }

    pub(crate) async fn claim_probe_card(&self, id: i64, now: i64) -> Result<Option<Probe>, DbError> {
        self.call(move |conn| {
            transition(conn, id, now, "ready", |conn, _| {
                conn.execute("UPDATE message_probes SET state='sending' WHERE id=?", [id])
                    .map(|count| count == 1)
            })
        })
        .await
    }

    pub(crate) async fn finish_probe_card(&self, id: i64, card: Option<(i64, i64)>, now: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            transition(conn, id, now, "sending", |conn, _| match card {
                Some((chat, message)) => conn
                    .execute(
                        "UPDATE message_probes SET state='review',card_chat_id=?,card_message_id=? WHERE id=?",
                        [chat, message, id],
                    )
                    .map(|count| count == 1),
                None => {
                    retire(conn, id)?;
                    Ok(true)
                }
            })
            .map(|probe| probe.is_some())
        })
        .await
    }

    /// Call under the sender lock. The durable claim is terminal even if the Telegram call fails.
    pub(crate) async fn claim_probe_action(
        &self,
        id: i64,
        action: ProbeAction,
        card: Option<(i64, i64)>,
        now: i64,
    ) -> Result<Option<Probe>, DbError> {
        self.call(move |conn| match (action, card) {
            (ProbeAction::AutoKick, None) => transition(conn, id, now, "ready", |conn, _| {
                conn.execute(
                    "UPDATE message_probes SET state='kick_claimed',claimed_at=?
                     WHERE id=? AND outcome='unavailable' AND review_only=0",
                    [now, id],
                )
                .map(|count| count == 1)
            }),
            (ProbeAction::Pass | ProbeAction::Kick, Some((chat, message))) => {
                transition(conn, id, now, "review", |conn, _| {
                    let state = if action == ProbeAction::Pass {
                        "passed"
                    } else {
                        "kick_claimed"
                    };
                    conn.execute(
                        "UPDATE message_probes SET state=?1,claimed_at=?2 WHERE id=?3
                         AND card_chat_id=?4 AND card_message_id=?5
                         AND (outcome='present' OR (?1='kick_claimed' AND (
                             outcome='unavailable' OR (outcome='indeterminate' AND review_only=1)
                         )))",
                        params![state, now, id, chat, message],
                    )
                    .map(|count| count == 1)
                })
            }
            _ => Ok(None),
        })
        .await
    }

    pub(crate) async fn is_probe_kick(&self, chat_id: i64, user_id: i64, until_date: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM message_probes WHERE chat_id=? AND user_id=?
                 AND state='kick_claimed' AND claimed_at=?)",
                [chat_id, user_id, until_date.saturating_sub(PROBE_KICK_SECONDS)],
                |row| row.get(0),
            )
        })
        .await
    }

    pub(crate) async fn remember_probe_copy(&self, id: i64, chat_id: i64, message_id: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "INSERT INTO message_probe_copies VALUES (?,?,?) ON CONFLICT DO NOTHING",
                [id, chat_id, message_id],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn pending_probe_copies(&self) -> Result<Vec<ProbeCopy>, DbError> {
        self.call(move |conn| {
            conn.prepare("SELECT probe_id,chat_id,message_id FROM message_probe_copies ORDER BY probe_id")?
                .query_map([], |row| {
                    Ok(ProbeCopy {
                        probe_id: row.get(0)?,
                        chat_id: row.get(1)?,
                        message_id: row.get(2)?,
                    })
                })?
                .collect()
        })
        .await
    }

    pub(crate) async fn forget_probe_copy(&self, id: i64, chat_id: i64, message_id: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "DELETE FROM message_probe_copies WHERE probe_id=? AND chat_id=? AND message_id=?",
                [id, chat_id, message_id],
            )?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::moderation::Revision;

    const CHAT: i64 = -101;
    const ADMIN: i64 = -102;
    const DATE: i64 = 1_800_000_000;
    const DUE: i64 = DATE + CHECK_DELAY;

    async fn observed_post(db: &Db, user: i64, joined_at: Option<i64>, first_seen: i64) {
        match joined_at {
            Some(at) => db.record_join(CHAT, user, at, "join", None, "").await.unwrap(),
            None => db.record_seen(CHAT, user, None, "", first_seen).await.unwrap(),
        }
        db.observe_member(CHAT, user, first_seen).await.unwrap();
        db.index_message(CHAT, user, user, DATE, false).await.unwrap();
        assert!(db.save_revision(&revision(user)).await.unwrap());
    }

    fn revision(user: i64) -> Revision {
        Revision {
            chat_id: CHAT,
            message_id: user,
            revision: 1,
            user_id: Some(user),
            sender_chat_id: None,
            date: DATE,
            edit_date: None,
            digest: "digest".into(),
            dense_len: 20,
            destinations: Vec::new(),
            score: 1.0,
            reasons: Vec::new(),
            excerpt: None,
            snapshot: "{}".into(),
            lexicon: 0.0,
            non_tenured: true,
        }
    }

    async fn enroll(db: &Db, user: i64) -> i64 {
        observed_post(db, user, Some(DATE - 10), DATE - 10).await;
        db.create_probe(CHAT, user, user, DATE, DATE).await.unwrap().unwrap()
    }

    async fn create_case(db: &Db, user: i64) {
        db.call(move |conn| {
            conn.execute(
                "INSERT INTO cases (chat_id,user_id,message_id,revision,score,reasons,action,state,created_at)
                 VALUES (?1,?2,?2,1,5,'[]','review','open',?3)",
                params![CHAT, user, DATE],
            )
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn only_first_eligible_original_message_is_enrolled() {
        let db = Db::open(":memory:").await.unwrap();
        observed_post(&db, 1, Some(DATE - 10), DATE - 10).await;
        db.credit_clean_revision(CHAT, 1, 1, "digest", DATE).await.unwrap();
        assert!(db.create_probe(CHAT, 1, 1, DATE, DATE).await.unwrap().is_some());
        assert!(db.create_probe(CHAT, 1, 1, DATE, DATE).await.unwrap().is_none());

        observed_post(&db, 2, None, DATE - 120).await;
        assert!(db.create_probe(CHAT, 2, 2, DATE, DATE).await.unwrap().is_some());
        observed_post(&db, 3, None, DATE - 121).await;
        assert!(db.create_probe(CHAT, 3, 3, DATE, DATE).await.unwrap().is_none());

        observed_post(&db, 4, Some(DATE - 80), DATE - 80).await;
        db.index_message(CHAT, 400, 4, DATE - 60, false).await.unwrap();
        assert!(db.create_probe(CHAT, 4, 4, DATE, DATE).await.unwrap().is_none());

        observed_post(&db, 5, Some(DATE - 80), DATE - 80).await;
        db.credit_clean_message(CHAT, 5, DATE - 60).await.unwrap();
        assert!(db.create_probe(CHAT, 5, 5, DATE, DATE).await.unwrap().is_none());

        observed_post(&db, 6, Some(DATE - 80), DATE - 80).await;
        let mut edit = revision(6);
        edit.revision = 2;
        edit.edit_date = Some(DATE + 1);
        assert!(db.save_revision(&edit).await.unwrap());
        assert!(db.create_probe(CHAT, 6, 6, DATE, DATE + 1).await.unwrap().is_none());

        observed_post(&db, 7, None, DATE).await;
        db.record_leave(CHAT, 7).await.unwrap();
        assert!(db.create_probe(CHAT, 7, 7, DATE, DATE).await.unwrap().is_none());
        observed_post(&db, 8, None, DATE).await;
        db.approve_member(CHAT, 8).await.unwrap();
        assert!(db.create_probe(CHAT, 8, 8, DATE, DATE).await.unwrap().is_none());
        observed_post(&db, 9, Some(DATE - 10), DATE - 10).await;
        create_case(&db, 9).await;
        assert!(db.create_probe(CHAT, 9, 9, DATE, DATE).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn resumes_pending_ready_and_cleanup_but_not_uncertain_requests() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.sqlite");
        let db = Db::open(&path).await.unwrap();
        let pending = enroll(&db, 1).await;
        let ready = enroll(&db, 2).await;
        let checking = enroll(&db, 3).await;
        let sending = enroll(&db, 4).await;
        assert!(db.due_probes(DUE - 1).await.unwrap().is_empty());
        assert!(db.claim_probe_check(pending, DUE - 1).await.unwrap().is_none());
        for id in [ready, checking, sending] {
            assert!(db.claim_probe_check(id, DUE).await.unwrap().is_some());
        }
        for id in [ready, sending] {
            assert!(db.publish_probe_result(id, ProbeOutcome::Present, DUE).await.unwrap());
        }
        assert!(db.claim_probe_card(sending, DUE).await.unwrap().is_some());
        db.remember_probe_copy(checking, ADMIN, 800).await.unwrap();
        db.close().await.unwrap();

        let db = Db::open(&path).await.unwrap();
        assert!(
            !db.finish_probe_card(sending, Some((ADMIN, 803)), DUE + 1)
                .await
                .unwrap()
        );
        assert!(
            !db.publish_probe_result(checking, ProbeOutcome::Present, DUE + 1)
                .await
                .unwrap()
        );
        let due = db.due_probes(DUE + MAX_OVERDUE).await.unwrap();
        assert_eq!(due.iter().map(|probe| probe.id).collect::<Vec<_>>(), [pending, ready]);
        assert_eq!(due[1].outcome, Some(ProbeOutcome::Present));
        assert!(db.due_probes(DUE + MAX_OVERDUE + 1).await.unwrap().is_empty());
        assert_eq!(
            db.pending_probe_copies().await.unwrap(),
            [ProbeCopy {
                probe_id: checking,
                chat_id: ADMIN,
                message_id: 800,
            }]
        );
        db.forget_probe_copy(checking, ADMIN, 800).await.unwrap();
        assert!(db.pending_probe_copies().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn claims_can_only_be_used_once_by_the_bound_card_or_correct_automatic_action() {
        let db = Db::open(":memory:").await.unwrap();
        let present = enroll(&db, 1).await;
        let unavailable = enroll(&db, 2).await;
        let automatic = enroll(&db, 3).await;
        let ambiguous = enroll(&db, 4).await;
        for (id, outcome) in [
            (present, ProbeOutcome::Present),
            (unavailable, ProbeOutcome::Unavailable),
            (automatic, ProbeOutcome::Unavailable),
            (ambiguous, ProbeOutcome::Indeterminate),
        ] {
            assert!(db.claim_probe_check(id, DUE).await.unwrap().is_some());
            assert!(db.publish_probe_result(id, outcome, DUE).await.unwrap());
        }
        assert_eq!(db.due_probes(DUE).await.unwrap().len(), 3);
        assert!(
            db.claim_probe_action(present, ProbeAction::AutoKick, None, DUE)
                .await
                .unwrap()
                .is_none()
        );
        assert!(db.claim_probe_card(ambiguous, DUE).await.unwrap().is_none());

        for id in [present, unavailable] {
            assert!(db.claim_probe_card(id, DUE).await.unwrap().is_some());
            assert!(db.finish_probe_card(id, Some((ADMIN, id)), DUE).await.unwrap());
        }
        assert!(
            db.claim_probe_action(present, ProbeAction::Pass, Some((ADMIN, unavailable)), DUE)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.claim_probe_action(unavailable, ProbeAction::Pass, Some((ADMIN, unavailable)), DUE)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.claim_probe_action(present, ProbeAction::Pass, Some((ADMIN, present)), DUE)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db.claim_probe_action(present, ProbeAction::Kick, Some((ADMIN, present)), DUE)
                .await
                .unwrap()
                .is_none()
        );

        let (a, b) = tokio::join!(
            db.claim_probe_action(unavailable, ProbeAction::Kick, Some((ADMIN, unavailable)), DUE),
            db.claim_probe_action(unavailable, ProbeAction::Kick, Some((ADMIN, unavailable)), DUE),
        );
        assert_ne!(a.unwrap().is_some(), b.unwrap().is_some());
        assert!(
            db.claim_probe_action(automatic, ProbeAction::AutoKick, None, DUE)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db.claim_probe_action(automatic, ProbeAction::AutoKick, None, DUE)
                .await
                .unwrap()
                .is_none()
        );
        assert!(db.is_probe_kick(CHAT, 2, DUE + PROBE_KICK_SECONDS).await.unwrap());
        assert!(db.is_probe_kick(CHAT, 3, DUE + PROBE_KICK_SECONDS).await.unwrap());
        assert!(!db.is_probe_kick(CHAT, 2, DUE + PROBE_KICK_SECONDS + 1).await.unwrap());
        assert!(!db.is_probe_kick(CHAT, 1, DUE + PROBE_KICK_SECONDS).await.unwrap());
        assert_eq!(
            db.call(|conn| conn.query_row("SELECT count(*) FROM cases", [], |r| r.get::<_, i64>(0)))
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn review_only_outcome_remains_manual_after_restart_even_if_auto_kick_is_requested() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("review-only.sqlite");
        let db = Db::open(&path).await.unwrap();
        let id = enroll(&db, 1).await;
        assert!(db.claim_probe_check(id, DUE).await.unwrap().is_some());
        assert!(
            db.publish_probe_result(id, ProbeOutcome::UnavailableForReview, DUE)
                .await
                .unwrap()
        );
        let legacy_outcome: (String, bool) = db
            .call(move |conn| {
                conn.query_row(
                    "SELECT outcome, outcome IN ('present','unavailable') FROM message_probes WHERE id=?",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .await
            .unwrap();
        assert_eq!(legacy_outcome, ("indeterminate".to_owned(), false));
        assert!(
            db.claim_probe_action(id, ProbeAction::AutoKick, None, DUE)
                .await
                .unwrap()
                .is_none()
        );
        db.close().await.unwrap();

        let db = Db::open(&path).await.unwrap();
        let due = db.due_probes(DUE + 1).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, id);
        assert_eq!(due[0].outcome, Some(ProbeOutcome::UnavailableForReview));
        // A subsequent switch to automatic mode cannot reinterpret persisted weak evidence.
        assert!(
            db.claim_probe_action(id, ProbeAction::AutoKick, None, DUE + 1)
                .await
                .unwrap()
                .is_none()
        );
        assert!(db.claim_probe_card(id, DUE + 1).await.unwrap().is_some());
        let anchor = Some((ADMIN, id));
        assert!(db.finish_probe_card(id, anchor, DUE + 1).await.unwrap());
        assert!(
            db.claim_probe_action(id, ProbeAction::Pass, anchor, DUE + 1)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.claim_probe_action(id, ProbeAction::Kick, anchor, DUE + 1)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn adding_review_only_column_preserves_existing_strong_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-probe.sqlite");
        let db = Db::open(&path).await.unwrap();
        let id = enroll(&db, 1).await;
        assert!(db.claim_probe_check(id, DUE).await.unwrap().is_some());
        assert!(
            db.publish_probe_result(id, ProbeOutcome::Unavailable, DUE)
                .await
                .unwrap()
        );
        db.call(|conn| conn.execute_batch("ALTER TABLE message_probes DROP COLUMN review_only"))
            .await
            .unwrap();
        db.close().await.unwrap();

        let db = Db::open(&path).await.unwrap();
        let due = db.due_probes(DUE).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, id);
        assert_eq!(due[0].outcome, Some(ProbeOutcome::Unavailable));
        assert!(
            db.claim_probe_action(id, ProbeAction::AutoKick, None, DUE)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn an_issued_review_card_outlives_the_check_window_until_its_evidence_expires() {
        let db = Db::open(":memory:").await.unwrap();
        let actionable = enroll(&db, 1).await;
        let stale_callback = enroll(&db, 2).await;
        let stale_sweep = enroll(&db, 3).await;
        for id in [actionable, stale_callback, stale_sweep] {
            assert!(db.claim_probe_check(id, DUE).await.unwrap().is_some());
            assert!(db.publish_probe_result(id, ProbeOutcome::Present, DUE).await.unwrap());
            assert!(db.claim_probe_card(id, DUE).await.unwrap().is_some());
            assert!(db.finish_probe_card(id, Some((ADMIN, id)), DUE).await.unwrap());
        }

        let boundary = DATE + REVISION_RETENTION;
        assert!(boundary > DUE + MAX_OVERDUE);
        assert!(db.due_probes(boundary).await.unwrap().is_empty());
        assert!(
            db.claim_probe_action(actionable, ProbeAction::Kick, Some((ADMIN, actionable)), boundary)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db.claim_probe_action(
                stale_callback,
                ProbeAction::Kick,
                Some((ADMIN, stale_callback)),
                boundary + 1
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(db.due_probes(boundary + 1).await.unwrap().is_empty());
        let state: String = db
            .call(move |conn| {
                conn.query_row("SELECT state FROM message_probes WHERE id=?", [stale_sweep], |r| {
                    r.get(0)
                })
            })
            .await
            .unwrap();
        assert_eq!(state, "retired");
    }

    #[tokio::test]
    async fn later_observations_and_membership_events_invalidate_a_sent_card() {
        let db = Db::open(":memory:").await.unwrap();
        for user in 1..=6 {
            let id = enroll(&db, user).await;
            assert!(db.claim_probe_check(id, DUE).await.unwrap().is_some());
            assert!(db.publish_probe_result(id, ProbeOutcome::Present, DUE).await.unwrap());
            assert!(db.claim_probe_card(id, DUE).await.unwrap().is_some());
            assert!(db.finish_probe_card(id, Some((ADMIN, id)), DUE).await.unwrap());
            match user {
                1 => {
                    db.index_message(CHAT, 900, user, DATE + 30, false).await.unwrap();
                    db.forget_messages(CHAT, &[900]).await.unwrap();
                }
                2 => {
                    let mut edit = revision(user);
                    edit.revision = 2;
                    edit.edit_date = Some(DATE + 30);
                    assert!(db.save_revision(&edit).await.unwrap());
                }
                3 => db.record_leave(CHAT, user).await.unwrap(),
                4 => db.record_join(CHAT, user, DUE, "join", None, "").await.unwrap(),
                5 => db.approve_member(CHAT, user).await.unwrap(),
                _ => create_case(&db, user).await,
            }
            assert!(
                db.claim_probe_action(id, ProbeAction::Kick, Some((ADMIN, id)), DUE + 1)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }
}
