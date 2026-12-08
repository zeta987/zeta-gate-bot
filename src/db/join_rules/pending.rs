use rusqlite::{Connection, OptionalExtension, Row, params, types::Type};

use super::enforcement::{SelectedJoinRuleBan, active_raid_at};
use super::{Db, DbError, JoinRuleBan};
use crate::learner_features::DAY;

const MAX_ATTEMPTS: i64 = 6;
const EXHAUSTED_RETENTION: i64 = 30 * DAY;
const SWEEP_BATCH: i64 = 32;

pub(crate) struct PendingJoinRuleBan {
    pub ban: JoinRuleBan,
    pub(super) selection: SelectedJoinRuleBan,
    pub(super) raid_id: Option<i64>,
    pub(super) raid_key: Option<String>,
}

pub(super) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS join_rule_pending_bans (
             chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL,
             rule_id INTEGER NOT NULL REFERENCES join_rules(id),
             requested_at INTEGER NOT NULL, observed_at INTEGER NOT NULL,
             siblings TEXT NOT NULL, raid_id INTEGER, raid_key TEXT,
             attempts INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL,
             PRIMARY KEY(chat_id,user_id)
         );
         CREATE INDEX IF NOT EXISTS join_rule_pending_bans_due ON join_rule_pending_bans(retry_at);
         CREATE INDEX IF NOT EXISTS join_rule_pending_bans_rule ON join_rule_pending_bans(rule_id,requested_at);
         CREATE INDEX IF NOT EXISTS join_rule_pending_bans_user ON join_rule_pending_bans(user_id);
         CREATE VIEW IF NOT EXISTS join_rule_pending_candidates AS
             SELECT p.chat_id,p.user_id,p.rule_id,p.requested_at FROM join_rule_pending_bans p
             WHERE NOT EXISTS (
                 SELECT 1 FROM bans b WHERE (b.chat_id,b.user_id)=(p.chat_id,p.user_id)
                   AND b.banned_at>=p.requested_at
             ) AND NOT EXISTS (
                 SELECT 1 FROM cases c WHERE (c.chat_id,c.user_id)=(p.chat_id,p.user_id)
                   AND c.state IN ('banned','learned_ban','confirmed')
                   AND coalesce(c.decided_at,c.created_at)>=p.requested_at
             );",
    )?;
    if !crate::db::migrate::has_column(conn, "join_rule_pending_bans", "raid_key")? {
        conn.execute_batch(
            "ALTER TABLE join_rule_pending_bans ADD COLUMN raid_key TEXT;
             UPDATE join_rule_pending_bans AS p SET raid_key=(
                 SELECT r.id || ':' || r.started_at FROM gate_raids r WHERE (r.id,r.chat_id)=(p.raid_id,p.chat_id)
                 AND r.started_at<=p.requested_at AND (r.ended_at IS NULL OR r.ended_at>=p.requested_at)
             ) WHERE raid_id IS NOT NULL;",
        )?;
    }
    Ok(())
}

pub(super) fn pending_ready(conn: &Connection) -> rusqlite::Result<bool> {
    // The learner migration is optional for the core gate.
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='join_rule_pending_bans')",
        [],
        |row| row.get(0),
    )
}

pub(super) fn prune(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM join_rule_pending_bans WHERE attempts>=?1 AND requested_at<?2",
        params![MAX_ATTEMPTS, now.saturating_sub(EXHAUSTED_RETENTION)],
    )?;
    Ok(())
}

pub(super) fn current_pending_ban(conn: &Connection, chat: i64, user: i64) -> rusqlite::Result<Option<JoinRuleBan>> {
    if !pending_ready(conn)? {
        return Ok(None);
    }
    conn.query_row(
        "SELECT rule_id,requested_at FROM join_rule_pending_candidates WHERE (chat_id,user_id)=(?1,?2)",
        params![chat, user],
        |row| {
            Ok(JoinRuleBan {
                rule_id: row.get(0)?,
                banned_at: row.get(1)?,
                chat,
                user,
            })
        },
    )
    .optional()
}

pub(super) fn remove_pending_ban(conn: &Connection, ban: JoinRuleBan) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM join_rule_pending_bans WHERE (chat_id,user_id,rule_id,requested_at)=(?1,?2,?3,?4)",
        params![ban.chat, ban.user, ban.rule_id, ban.banned_at],
    )?;
    Ok(())
}

pub(in crate::db) fn remove_member_pending_bans(
    conn: &Connection,
    chat: i64,
    user: i64,
    through: i64,
) -> rusqlite::Result<bool> {
    if !pending_ready(conn)? {
        return Ok(false);
    }
    Ok(conn.execute(
        "DELETE FROM join_rule_pending_bans WHERE (chat_id,user_id)=(?1,?2) AND requested_at<=?3",
        params![chat, user, through],
    )? != 0)
}

impl PendingJoinRuleBan {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let rule_id = row.get(0)?;
        let siblings = serde_json::from_str(&row.get::<_, String>(5)?)
            .map_err(|error| rusqlite::Error::FromSqlConversionFailure(5, Type::Text, Box::new(error)))?;
        Ok(Self {
            ban: JoinRuleBan {
                rule_id,
                chat: row.get(1)?,
                user: row.get(2)?,
                banned_at: row.get(3)?,
            },
            selection: SelectedJoinRuleBan {
                rule_id,
                observed_at: row.get(4)?,
                siblings,
            },
            raid_id: row.get(6)?,
            raid_key: row.get(7)?,
        })
    }
}

impl Db {
    pub(crate) async fn begin_join_rule_ban(
        &self,
        selection: &SelectedJoinRuleBan,
        chat: i64,
        user: i64,
        now: i64,
    ) -> Result<Option<JoinRuleBan>, DbError> {
        let rule_id = selection.rule_id;
        let observed_at = selection.observed_at;
        let siblings = serde_json::json!(selection.siblings).to_string();
        self.call(move |conn| {
            let (raid_id, raid_key) = active_raid_at(conn, chat, now)?.unzip();
            let inserted = conn.execute(
                "INSERT INTO join_rule_pending_bans
                     (chat_id,user_id,rule_id,requested_at,observed_at,siblings,raid_id,raid_key,retry_at)
                 SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?4 FROM join_rules WHERE id=?3 AND state='active'
                     AND state_changed_at<=?5
                 ON CONFLICT(chat_id,user_id) DO UPDATE SET
                     rule_id=excluded.rule_id, requested_at=excluded.requested_at, observed_at=excluded.observed_at,
                     siblings=excluded.siblings, raid_id=excluded.raid_id, raid_key=excluded.raid_key,
                     attempts=0, retry_at=excluded.retry_at
                 WHERE join_rule_pending_bans.attempts>=?9",
                params![
                    chat,
                    user,
                    rule_id,
                    now,
                    observed_at,
                    siblings,
                    raid_id,
                    raid_key,
                    MAX_ATTEMPTS
                ],
            )?;
            Ok((inserted != 0).then_some(JoinRuleBan {
                rule_id,
                chat,
                user,
                banned_at: now,
            }))
        })
        .await
    }

    pub(crate) async fn has_pending_join_rule_ban(&self, chat: i64, user: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            if !pending_ready(conn)? {
                return Ok(false);
            }
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM join_rule_pending_bans WHERE (chat_id,user_id)=(?1,?2))",
                params![chat, user],
                |row| row.get(0),
            )
        })
        .await
    }

    pub(crate) async fn discard_pending_join_rule_ban(&self, ban: JoinRuleBan) -> Result<(), DbError> {
        self.call(move |conn| remove_pending_ban(conn, ban)).await
    }

    pub(crate) async fn discard_pending_bans_before_join(
        &self,
        chat: i64,
        user: i64,
        joined_at: i64,
    ) -> Result<(), DbError> {
        self.call(move |conn| {
            remove_member_pending_bans(conn, chat, user, joined_at.saturating_sub(1))?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn due_pending_join_rule_bans(&self, now: i64) -> Result<Vec<PendingJoinRuleBan>, DbError> {
        self.call(move |conn| {
            if !pending_ready(conn)? {
                return Ok(Vec::new());
            }
            conn.prepare_cached(
                "SELECT rule_id,chat_id,user_id,requested_at,observed_at,siblings,raid_id,raid_key FROM join_rule_pending_bans
                 WHERE attempts<?1 AND retry_at<=?2 ORDER BY retry_at,chat_id,user_id LIMIT ?3",
            )?
            .query_map(params![MAX_ATTEMPTS, now, SWEEP_BATCH], PendingJoinRuleBan::from_row)?
            .collect()
        })
        .await
    }

    pub(crate) async fn retry_pending_join_rule_ban(&self, ban: JoinRuleBan, retry_at: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            let attempts = conn
                .query_row(
                    "UPDATE join_rule_pending_bans SET attempts=attempts+1,retry_at=?5
                 WHERE (chat_id,user_id,rule_id,requested_at)=(?1,?2,?3,?4) RETURNING attempts",
                    params![ban.chat, ban.user, ban.rule_id, ban.banned_at, retry_at],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            Ok(attempts.is_some_and(|attempts| attempts >= MAX_ATTEMPTS))
        })
        .await
    }
}
