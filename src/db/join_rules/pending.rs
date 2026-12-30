use rusqlite::{Connection, OptionalExtension, Row, params};

use super::enforcement::{SelectedJoinRuleBan, active_raid_at, join_rule_exempt};
use super::{Db, DbError, JoinRuleBan};
use crate::db::feedback_receipts::{self, Receipt, Source};

const SWEEP_BATCH: i64 = 32;
const SELECT_PENDING_BAN: &str = "SELECT p.rule_id,p.chat_id,p.user_id,p.requested_at,q.attempts,
    q.retry_at,q.gate_restore IS NOT NULL,coalesce(q.join_event_at,q.requested_at),coalesce(q.join_update_id,0)
    FROM join_rule_pending_bans q JOIN join_rule_pending_candidates p USING(chat_id,user_id)";

#[derive(Clone, Copy)]
pub(crate) struct PendingJoinRuleBan {
    pub ban: JoinRuleBan,
    pub attempts: i64,
    pub retry_at: i64,
    pub owns_mute: bool,
    pub event_at: i64,
    pub update_id: i64,
}

pub(super) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS join_rule_pending_bans (
             chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL,
             rule_id INTEGER NOT NULL REFERENCES join_rules(id),
             requested_at INTEGER NOT NULL, observed_at INTEGER NOT NULL,
             siblings TEXT NOT NULL, raid_id INTEGER, raid_key TEXT,
             attempts INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL,
             join_update_id INTEGER,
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
    if !crate::db::migrate::has_column(conn, "join_rule_pending_bans", "join_update_id")? {
        conn.execute_batch("ALTER TABLE join_rule_pending_bans ADD COLUMN join_update_id INTEGER")?;
    }
    conn.execute_batch(feedback_receipts::SCHEMA)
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
    conn.execute_batch(
        "DELETE FROM join_rule_pending_bans AS q WHERE NOT EXISTS (
            SELECT 1 FROM join_rule_pending_candidates p WHERE (p.chat_id,p.user_id)=(q.chat_id,q.user_id))",
    )?;
    if conn
        .execute(
            "DELETE FROM learner_feedback_receipts WHERE at<=?1",
            [now.saturating_sub(crate::db::learner_features::RETENTION)],
        )
        .is_err()
    {
        tracing::warn!("could not prune pending join feedback");
    }
    if conn
        .execute(
            "DELETE FROM learner_feedback_restores AS r WHERE NOT EXISTS (
            SELECT 1 FROM permission_actions a WHERE a.id=r.action_id AND a.status='pending' AND a.created_at>?1)",
            [now.saturating_sub(crate::db::learner_features::RETENTION)],
        )
        .is_err()
    {
        tracing::warn!("could not prune pending review permission bindings");
    }
    Ok(())
}

pub(super) fn current_pending_ban(conn: &Connection, chat: i64, user: i64) -> rusqlite::Result<Option<JoinRuleBan>> {
    Ok(pending_ban(conn, chat, user)?.map(|pending| pending.ban))
}

pub(super) fn pending_ban(conn: &Connection, chat: i64, user: i64) -> rusqlite::Result<Option<PendingJoinRuleBan>> {
    if !pending_ready(conn)? {
        return Ok(None);
    }
    conn.query_row(
        &format!("{SELECT_PENDING_BAN} WHERE (p.chat_id,p.user_id)=(?1,?2)"),
        params![chat, user],
        PendingJoinRuleBan::from_row,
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
    through: Option<i64>,
) -> rusqlite::Result<bool> {
    if !pending_ready(conn)? {
        return Ok(false);
    }
    Ok(conn.execute(
        "DELETE FROM join_rule_pending_bans WHERE (chat_id,user_id)=(?1,?2)
         AND (?3 IS NULL OR join_event_at IS NOT NULL OR requested_at<=?3)",
        params![chat, user, through],
    )? != 0)
}

pub(super) fn queue_pending_ban_restore(
    conn: &Connection,
    ban: JoinRuleBan,
    now: i64,
) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "INSERT INTO permission_actions(chat_id,user_id,kind,payload,due_at,created_at)
         SELECT chat_id,user_id,'join_rule_restore',gate_restore,?5,?5 FROM join_rule_pending_bans
         WHERE (chat_id,user_id,rule_id,requested_at)=(?1,?2,?3,?4) AND gate_restore IS NOT NULL RETURNING id",
        params![ban.chat, ban.user, ban.rule_id, ban.banned_at, now],
        |row| row.get(0),
    )
    .optional()
}

impl PendingJoinRuleBan {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let rule_id = row.get(0)?;
        Ok(Self {
            ban: JoinRuleBan {
                rule_id,
                chat: row.get(1)?,
                user: row.get(2)?,
                banned_at: row.get(3)?,
            },
            attempts: row.get(4)?,
            retry_at: row.get(5)?,
            owns_mute: row.get(6)?,
            event_at: row.get(7)?,
            update_id: row.get(8)?,
        })
    }
}

impl Db {
    pub(crate) async fn begin_join_rule_ban(
        &self,
        selection: &SelectedJoinRuleBan,
        settings: std::sync::Arc<crate::config::Settings>,
        (chat, user): (i64, i64),
        now: i64,
        join_event: (i64, i64),
        restore: Option<&str>,
    ) -> Result<Option<JoinRuleBan>, DbError> {
        let (join_event_at, join_update_id) = join_event;
        let rule_id = selection.rule_id;
        let observed_at = selection.observed_at;
        let siblings = serde_json::json!(selection.siblings).to_string();
        let gate_restore = restore.unwrap_or("null").to_owned();
        self.call(move |conn| {
            if !pending_ready(conn)? {
                return Ok(None);
            }
            // Serialize the final veto and support checks with intent creation. A
            // release or evidence reversal during the live lookup must win.
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if join_rule_exempt(&tx, chat, user, now)?
                || !super::eligible_emoji_ban(&tx, &settings, rule_id, chat, user, now)?
            {
                return Ok(None);
            }
            let (raid_id, raid_key) = active_raid_at(&tx, chat, now)?.unzip();
            let inserted = tx.execute(
                "INSERT INTO join_rule_pending_bans
                     (chat_id,user_id,rule_id,requested_at,observed_at,siblings,raid_id,raid_key,retry_at,gate_restore,
                      join_event_at,join_update_id)
                 SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?4,?9,?10,?11 FROM join_rules WHERE id=?3 AND state='active'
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
                    join_event_at,
                    join_update_id
                ],
            )?;
            tx.commit()?;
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
        update_id: Option<i64>,
        keep_restore: bool,
    ) -> Result<Option<String>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            if !pending_ready(&tx)? {
                return Ok(None);
            }
            // A NULL update ID makes equal-date events tie, preserving the legacy date-only ordering.
            let retired: Option<(i64, i64, Option<String>)> = tx
                .query_row(
                    "SELECT q.rule_id,q.requested_at,CASE WHEN ?5 AND p.chat_id IS NOT NULL THEN q.gate_restore END
                 FROM join_rule_pending_bans q LEFT JOIN join_rule_pending_candidates p USING (chat_id,user_id)
                 WHERE (q.chat_id,q.user_id)=(?1,?2)
                 AND (coalesce(q.join_event_at,q.requested_at),coalesce(q.join_update_id,?4))<(?3,?4)",
                    params![chat, user, joined_at, update_id, keep_restore],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((rule, at, restore)) = retired else {
                return Ok(None);
            };
            if crate::db::migrate::has_column(&tx, "join_rule_appeals", "banned_at")? {
                tx.execute(
                    "DELETE FROM join_rule_appeals WHERE (rule_id,chat_id,user_id,banned_at)=(?1,?2,?3,?4)",
                    params![rule, chat, user, at],
                )?;
            }
            remove_member_pending_bans(&tx, chat, user, None)?;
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

    pub(crate) async fn disown_pending_gate_mute(&self, chat: i64, user: i64, at: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            if pending_ready(conn)? {
                conn.execute(
                    "UPDATE join_rule_pending_bans SET gate_restore=NULL
                     WHERE (chat_id,user_id)=(?1,?2) AND coalesce(join_event_at,requested_at)<=?3 AND gate_restore IS NOT NULL",
                    params![chat, user, at],
                )?;
            }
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
                "{SELECT_PENDING_BAN}
                 WHERE q.retry_at BETWEEN 0 AND ?1 ORDER BY q.retry_at,p.chat_id,p.user_id LIMIT ?2"
            ))?
            .query_map(params![now, SWEEP_BATCH], PendingJoinRuleBan::from_row)?
            .collect()
        })
        .await
    }

    pub(crate) async fn pending_review(&self, chat: i64, user: i64) -> Result<Option<PendingJoinRuleBan>, DbError> {
        self.call(move |conn| pending_ban(conn, chat, user)).await
    }

    pub(crate) async fn set_review_delivery(&self, ban: JoinRuleBan, retry_at: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "UPDATE join_rule_pending_bans SET retry_at=?5, attempts=attempts+(?5>=0 AND attempts<?6)
                 WHERE (chat_id,user_id,rule_id,requested_at)=(?1,?2,?3,?4)",
                params![ban.chat, ban.user, ban.rule_id, ban.banned_at, retry_at, i64::MAX],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn record_review_ban(
        &self,
        ban: JoinRuleBan,
        actor: i64,
        at: i64,
        feedback_update: Option<i64>,
    ) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let receipt = feedback_update
                .filter(|_| actor > 0 && actor != ban.user && !matches!(actor, 1_087_968_824 | 136_817_688 | 777_000))
                .and_then(|update| Receipt::pending(&tx, ban, at, Source::CardBan(update)));
            crate::db::members::store_ban(&tx, ban.chat, ban.user, "", None, at, Some(actor))?;
            remove_pending_ban(&tx, ban)?;
            tx.commit()?;
            if let Some(receipt) = receipt {
                receipt.record(conn);
            }
            Ok(())
        })
        .await
    }
}
