use rusqlite::{Connection, OptionalExtension, Row, params, types::Type};

use super::enforcement::{SelectedJoinRuleBan, active_raid_at};
use super::{Db, DbError, JoinRuleBan};
use crate::learner_features::DAY;

const MAX_ATTEMPTS: i64 = 6;
const EXHAUSTED_RETENTION: i64 = 30 * DAY;
const SWEEP_BATCH: i64 = 32;
const PENDING_BAN_COLUMNS: &str = "rule_id,chat_id,user_id,requested_at,observed_at,siblings,raid_id,raid_key,reban_at";

pub(crate) struct PendingJoinRuleBan {
    pub ban: JoinRuleBan,
    pub(super) selection: SelectedJoinRuleBan,
    pub(super) raid_id: Option<i64>,
    pub(super) raid_key: Option<String>,
    pub reban_at: Option<i64>,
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
    if !crate::db::migrate::has_column(conn, "join_rule_pending_bans", "gate_restore")? {
        // Move earlier versions' paired sessions out of the verification gate.
        // SQL NULL means no bot mute. The string "null" means restore the group defaults.
        conn.execute_batch(
            "ALTER TABLE join_rule_pending_bans ADD COLUMN gate_restore TEXT;
             UPDATE join_rule_pending_bans AS p SET gate_restore=(
                 SELECT coalesce(s.restore_perms,'null') FROM sessions s
                 WHERE (s.chat_id,s.user_id)=(p.chat_id,p.user_id) AND s.kind='direct'
                     AND s.status IN ('pending','review') ORDER BY s.created_at DESC,s.rowid DESC LIMIT 1
             );
             UPDATE sessions AS s SET status='cancelled',decided_at=unixepoch(),reason='pending_join_rule_ban'
             WHERE s.kind='direct' AND s.status IN ('pending','review') AND EXISTS (
                 SELECT 1 FROM join_rule_pending_bans p WHERE (p.chat_id,p.user_id)=(s.chat_id,s.user_id)
             );",
        )?;
    }
    if !crate::db::migrate::has_column(conn, "join_rule_pending_bans", "reban_at")? {
        conn.execute_batch("ALTER TABLE join_rule_pending_bans ADD COLUMN reban_at INTEGER")?;
    }
    if !crate::db::migrate::has_column(conn, "join_rule_pending_bans", "join_event_at")? {
        conn.execute_batch("ALTER TABLE join_rule_pending_bans ADD COLUMN join_event_at INTEGER")?;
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
    let cutoff = now.saturating_sub(EXHAUSTED_RETENTION);
    conn.execute(
        "DELETE FROM join_rule_pending_bans WHERE attempts>=?1 AND requested_at<?2",
        params![MAX_ATTEMPTS, cutoff],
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

pub(super) fn queue_pending_ban_restore(conn: &Connection, ban: JoinRuleBan, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO permission_actions(chat_id,user_id,kind,payload,due_at,created_at)
         SELECT chat_id,user_id,'join_rule_restore',gate_restore,?5,?5 FROM join_rule_pending_bans
         WHERE (chat_id,user_id,rule_id,requested_at)=(?1,?2,?3,?4) AND gate_restore IS NOT NULL",
        params![ban.chat, ban.user, ban.rule_id, ban.banned_at, now],
    )?;
    Ok(())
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
            reban_at: row.get(8)?,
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
        join_event_at: i64,
        restore: Option<&str>,
    ) -> Result<Option<JoinRuleBan>, DbError> {
        let rule_id = selection.rule_id;
        let observed_at = selection.observed_at;
        let siblings = serde_json::json!(selection.siblings).to_string();
        let gate_restore = restore.unwrap_or("null").to_owned();
        self.call(move |conn| {
            let (raid_id, raid_key) = active_raid_at(conn, chat, now)?.unzip();
            let inserted = conn.execute(
                "INSERT INTO join_rule_pending_bans
                     (chat_id,user_id,rule_id,requested_at,observed_at,siblings,raid_id,raid_key,retry_at,gate_restore,join_event_at)
                 SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?4,?9,?10 FROM join_rules WHERE id=?3 AND state='active'
                     AND state_changed_at<=?5
                 ON CONFLICT(chat_id,user_id) DO NOTHING",
                params![
                    chat,
                    user,
                    rule_id,
                    now,
                    observed_at,
                    siblings,
                    raid_id,
                    raid_key,
                    gate_restore,
                    join_event_at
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

    pub(crate) async fn claim_pending_rule_reban(
        &self,
        ban: JoinRuleBan,
        now: i64,
    ) -> Result<Option<PendingJoinRuleBan>, DbError> {
        self.call(move |conn| {
            let (raid, key) = active_raid_at(conn, ban.chat, now)?.unzip();
            conn.query_row(
                &format!(
                    "UPDATE join_rule_pending_bans SET reban_at=?5,raid_id=?6,raid_key=?7
                 WHERE (chat_id,user_id,rule_id,requested_at)=(?1,?2,?3,?4) AND reban_at IS NULL
                 RETURNING {PENDING_BAN_COLUMNS}"
                ),
                params![ban.chat, ban.user, ban.rule_id, ban.banned_at, now, raid, key],
                PendingJoinRuleBan::from_row,
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn discard_pending_bans_before_join(
        &self,
        chat: i64,
        user: i64,
        joined_at: i64,
        keep_restore: bool,
    ) -> Result<Option<String>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            if !pending_ready(&tx)? {
                return Ok(None);
            }
            // Compare Telegram dates for duplicate detection. Legacy intents only have local request times.
            let restore = if keep_restore {
                tx.query_row(
                    "SELECT q.gate_restore FROM join_rule_pending_candidates p
                     JOIN join_rule_pending_bans q USING(chat_id,user_id)
                     WHERE (p.chat_id,p.user_id)=(?1,?2) AND coalesce(q.join_event_at,q.requested_at)<?3",
                    [chat, user, joined_at],
                    |row| row.get(0),
                )
                .optional()?
                .flatten()
            } else {
                None
            };
            tx.execute(
                "DELETE FROM join_rule_pending_bans WHERE (chat_id,user_id)=(?1,?2)
                 AND coalesce(join_event_at,requested_at)<?3",
                [chat, user, joined_at],
            )?;
            tx.commit()?;
            Ok(restore)
        })
        .await
    }

    pub(crate) async fn queued_join_rule_restore(&self, chat: i64, user: i64) -> Result<Option<String>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT payload FROM permission_actions WHERE (chat_id,user_id)=(?1,?2)
                 AND kind='join_rule_restore' AND status='pending' ORDER BY id DESC LIMIT 1",
                [chat, user],
                |row| row.get(0),
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn discard_pending_bans_after_leave(&self, chat: i64, user: i64, at: i64) -> Result<(), DbError> {
        self.call(move |conn| remove_member_pending_bans(conn, chat, user, at).map(|_| ()))
            .await
    }

    pub(crate) async fn disown_pending_gate_mute(&self, chat: i64, user: i64, at: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            if pending_ready(conn)? {
                conn.execute(
                    "UPDATE join_rule_pending_bans SET gate_restore=NULL
                     WHERE (chat_id,user_id)=(?1,?2) AND requested_at<=?3 AND gate_restore IS NOT NULL",
                    params![chat, user, at],
                )?;
            }
            Ok(())
        })
        .await
    }

    pub(crate) async fn remember_pending_gate_mute(
        &self,
        chat: i64,
        user: i64,
        restore: Option<&str>,
    ) -> Result<(), DbError> {
        let restore = restore.unwrap_or("null").to_owned();
        self.call(move |conn| {
            conn.execute(
                "UPDATE join_rule_pending_bans SET gate_restore=?3
                 WHERE (chat_id,user_id)=(?1,?2) AND gate_restore IS NULL",
                params![chat, user, restore],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn due_pending_join_rule_bans(&self, now: i64) -> Result<Vec<PendingJoinRuleBan>, DbError> {
        self.call(move |conn| {
            if !pending_ready(conn)? {
                return Ok(Vec::new());
            }
            conn.prepare_cached(&format!(
                "SELECT {PENDING_BAN_COLUMNS} FROM join_rule_pending_bans
                 WHERE retry_at<=?1 AND attempts<?2 ORDER BY retry_at,chat_id,user_id LIMIT ?3"
            ))?
            .query_map(params![now, MAX_ATTEMPTS, SWEEP_BATCH], PendingJoinRuleBan::from_row)?
            .collect()
        })
        .await
    }

    pub(crate) async fn retry_pending_join_rule_ban(
        &self,
        ban: JoinRuleBan,
        retry_at: i64,
        before_rate_limited_reban: Option<&PendingJoinRuleBan>,
    ) -> Result<bool, DbError> {
        let reset_claim = before_rate_limited_reban.is_some();
        let raid_id = before_rate_limited_reban.and_then(|pending| pending.raid_id);
        let raid_key = before_rate_limited_reban.and_then(|pending| pending.raid_key.clone());
        self.call(move |conn| {
            let attempts = conn
                .query_row(
                    "UPDATE join_rule_pending_bans SET attempts=attempts+1,retry_at=?5,
                     reban_at=CASE WHEN ?7 THEN NULL ELSE reban_at END,
                     raid_id=CASE WHEN ?7 THEN ?8 ELSE raid_id END,
                     raid_key=CASE WHEN ?7 THEN ?9 ELSE raid_key END
                 WHERE (chat_id,user_id,rule_id,requested_at)=(?1,?2,?3,?4) AND attempts<?6 RETURNING attempts",
                    params![
                        ban.chat,
                        ban.user,
                        ban.rule_id,
                        ban.banned_at,
                        retry_at,
                        MAX_ATTEMPTS,
                        reset_claim,
                        raid_id,
                        raid_key,
                    ],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            Ok(attempts == Some(MAX_ATTEMPTS))
        })
        .await
    }
}
