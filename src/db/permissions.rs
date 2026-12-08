use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use super::join_rules::settle_pass_join_rules;
use super::sessions::{encode_flags, remember_direct_pass};
use super::{Db, DbError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionAction {
    pub id: i64,
    pub chat_id: i64,
    pub user_id: i64,
    pub kind: String,
    pub payload: String,
    pub due_at: i64,
    pub attempts: i64,
    pub created_at: i64,
}

impl PermissionAction {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            chat_id: row.get("chat_id")?,
            user_id: row.get("user_id")?,
            kind: row.get("kind")?,
            payload: row.get("payload")?,
            due_at: row.get("due_at")?,
            attempts: row.get("attempts")?,
            created_at: row.get("created_at")?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionActionResult {
    Succeeded,
    Retry { due_at: i64 },
    Deferred { due_at: i64 },
    Failed,
    Cancelled,
}

fn cancel_member_actions(conn: &Connection, chat_id: i64, user_id: i64, through: i64) -> rusqlite::Result<Vec<String>> {
    conn.prepare(
        "UPDATE permission_actions SET status='cancelled' \
         WHERE chat_id=? AND user_id=? AND status='pending' AND created_at<=? \
         RETURNING CASE WHEN json_valid(payload) THEN json_extract(payload,'$.sid') END",
    )?
    .query_map(params![chat_id, user_id, through], |row| {
        row.get::<_, Option<String>>(0)
    })?
    .filter_map(Result::transpose)
    .collect()
}

fn queue_moderation_expiry_restore(conn: &Connection, chat_id: i64, user_id: i64, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO permission_actions(chat_id,user_id,kind,payload,due_at,created_at) \
         SELECT chat_id,user_id,'moderation_expiry_restore', \
                json_object('muted_until',until_date,'restore',restore,'after_unban',json('false')),until_date,?3 \
         FROM moderation_mutes AS mute WHERE chat_id=?1 AND user_id=?2 AND until_date>?3 \
           AND CASE WHEN json_valid(restore) THEN COALESCE(NULLIF(CAST(json_extract(restore,'$.until') AS INTEGER),0), \
                 9223372036854775807)>until_date ELSE 0 END \
           AND NOT EXISTS (SELECT 1 FROM permission_actions WHERE chat_id=mute.chat_id AND user_id=mute.user_id \
                           AND kind='moderation_expiry_restore' AND status='pending')",
        params![chat_id, user_id, now],
    )?;
    Ok(())
}

impl Db {
    pub(crate) async fn moderation_mute(
        &self,
        chat_id: i64,
        user_id: i64,
    ) -> Result<Option<(i64, Option<String>)>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT until_date,restore FROM moderation_mutes WHERE chat_id=? AND user_id=?",
                [chat_id, user_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn record_moderation_mute(
        &self,
        chat_id: i64,
        user_id: i64,
        case_id: i64,
        now: i64,
        until: i64,
        restore: Option<String>,
    ) -> Result<Vec<String>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let cancelled = cancel_member_actions(&tx, chat_id, user_id, i64::MAX)?;
            tx.execute(
                "INSERT INTO moderation_mutes(chat_id,user_id,case_id,applied_at,until_date,restore) VALUES(?,?,?,?,?,?) \
                 ON CONFLICT(chat_id,user_id) DO UPDATE SET case_id=excluded.case_id,applied_at=excluded.applied_at, \
                 until_date=excluded.until_date,restore=excluded.restore",
                params![chat_id, user_id, case_id, now, until, restore],
            )?;
            queue_moderation_expiry_restore(&tx, chat_id, user_id, now)?;
            tx.commit()?;
            Ok(cancelled)
        })
        .await
    }

    pub(crate) async fn enqueue_moderation_restore(
        &self,
        chat_id: i64,
        user_id: i64,
        case_id: Option<i64>,
        now: i64,
    ) -> Result<Option<i64>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let id = tx.query_row(
                "INSERT INTO permission_actions(chat_id,user_id,kind,payload,due_at,created_at) \
                 SELECT chat_id,user_id,'moderation_restore', \
                        json_object('muted_until',until_date,'restore',restore, \
                                    'after_unban',json(IIF(?3 IS NULL,'true','false'))),?4,?4 \
                 FROM moderation_mutes WHERE chat_id=?1 AND user_id=?2 AND (?3 IS NULL OR case_id=?3) AND until_date>?4 \
                   AND NOT EXISTS (SELECT 1 FROM sessions WHERE chat_id=?1 AND user_id=?2 AND status IN ('pending','review')) \
                 RETURNING id",
                params![chat_id, user_id, case_id, now],
                |row| row.get(0),
            ).optional()?;
            if id.is_some() {
                tx.execute(
                    "UPDATE permission_actions SET status='cancelled' \
                     WHERE chat_id=? AND user_id=? AND kind='moderation_expiry_restore' AND status='pending'",
                    params![chat_id, user_id],
                )?;
                tx.execute("DELETE FROM moderation_mutes WHERE chat_id=? AND user_id=?", [chat_id, user_id])?;
            }
            tx.commit()?;
            Ok(id)
        })
        .await
    }

    pub(crate) async fn forget_moderation_mute(&self, chat_id: i64, user_id: i64, through: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "DELETE FROM moderation_mutes WHERE chat_id=? AND user_id=? AND applied_at<=?",
                params![chat_id, user_id, through],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn verification_action_unapplied(
        &self,
        chat_id: i64,
        user_id: i64,
        sid: &str,
    ) -> Result<bool, DbError> {
        let sid = sid.to_owned();
        self.call(move |conn| {
            conn.query_row(
                "SELECT COALESCE((SELECT status<>'succeeded' AND attempts>0 \
                 FROM permission_actions WHERE chat_id=?1 AND user_id=?2 \
                 AND kind IN ('lift','probation','restore','moderation_hold','raid_lift','raid_moderation_hold') \
                 AND CASE WHEN json_valid(payload) THEN json_extract(payload,'$.sid') END=?3 \
                 ORDER BY id DESC LIMIT 1),0)",
                params![chat_id, user_id, sid],
                |row| row.get(0),
            )
        })
        .await
    }

    /// Commit a direct pass only when its permission action can be queued in the same transaction.
    pub async fn pass_and_enqueue_permission(
        &self,
        sid: &str,
        now: i64,
        reason: &str,
        flags: Option<&[String]>,
        kind: &str,
        payload: &str,
    ) -> Result<Option<i64>, DbError> {
        Ok(self
            .pass_and_enqueue_permission_with_holdouts(sid, now, reason, flags, kind, payload)
            .await?
            .0)
    }

    pub(crate) async fn pass_and_enqueue_permission_with_holdouts(
        &self,
        sid: &str,
        now: i64,
        reason: &str,
        flags: Option<&[String]>,
        kind: &str,
        payload: &str,
    ) -> Result<(Option<i64>, Vec<i64>), DbError> {
        let sid = sid.to_owned();
        let human_at = reason.starts_with("admin:").then_some(now);
        let reason = reason.to_owned();
        let flags = flags.map(encode_flags).transpose()?;
        let kind = kind.to_owned();
        let payload = payload.to_owned();
        self.change_join_rules(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let member = tx
                .query_one(
                    "UPDATE sessions SET status='passed', decided_at=?, reason=?, flags=coalesce(?, flags) \
                     WHERE sid=? AND kind='direct' AND status IN ('pending','review') RETURNING chat_id, user_id",
                    params![now, reason, flags, sid],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()?;
            let Some((chat_id, user_id)) = member else {
                return Ok((None, Vec::new()));
            };
            remember_direct_pass(&tx, &sid)?;
            let reviews = settle_pass_join_rules(&tx, &sid, None, human_at)?;
            let action_id = tx.query_one(
                "INSERT INTO permission_actions (chat_id, user_id, kind, payload, due_at, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5) RETURNING id",
                params![chat_id, user_id, kind, payload, now],
                |row| row.get(0),
            )?;
            if kind == "moderation_hold" {
                queue_moderation_expiry_restore(&tx, chat_id, user_id, now)?;
            }
            tx.execute("DELETE FROM failures WHERE chat_id=? AND user_id=?", [chat_id, user_id])?;
            super::gate::clear_gate_strikes(&tx, chat_id, user_id)?;
            tx.commit()?;
            Ok((Some(action_id), reviews))
        })
        .await
    }

    pub(crate) async fn enqueue_permission_action(
        &self,
        chat_id: i64,
        user_id: i64,
        kind: &str,
        payload: &str,
        now: i64,
    ) -> Result<i64, DbError> {
        let kind = kind.to_owned();
        let payload = payload.to_owned();
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let action_id = tx.query_one(
                "INSERT INTO permission_actions (chat_id, user_id, kind, payload, due_at, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5) RETURNING id",
                params![chat_id, user_id, kind, payload, now],
                |row| row.get(0),
            )?;
            if kind == "raid_moderation_hold" {
                queue_moderation_expiry_restore(&tx, chat_id, user_id, now)?;
            }
            tx.commit()?;
            Ok(action_id)
        })
        .await
    }

    pub async fn pending_permission_action(&self, id: i64, now: i64) -> Result<Option<PermissionAction>, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT id, chat_id, user_id, kind, payload, due_at, attempts, created_at \
                 FROM permission_actions WHERE id=? AND status='pending' AND due_at<=?",
                [id, now],
                PermissionAction::from_row,
            )
            .optional()
        })
        .await
    }

    pub async fn due_permission_actions(&self, now: i64) -> Result<Vec<PermissionAction>, DbError> {
        self.call(move |conn| {
            conn.prepare(
                "SELECT id, chat_id, user_id, kind, payload, due_at, attempts, created_at \
                 FROM permission_actions WHERE status='pending' AND due_at<=? ORDER BY due_at, id",
            )?
            .query_map([now], PermissionAction::from_row)?
            .collect()
        })
        .await
    }

    /// Store the outcome only while the action remains pending at the expected attempt count.
    pub async fn finish_permission_action(
        &self,
        id: i64,
        expected_attempts: i64,
        outcome: PermissionActionResult,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            let (status, increment, due_at) = match outcome {
                PermissionActionResult::Succeeded => ("succeeded", 1, None),
                PermissionActionResult::Retry { due_at } => ("pending", 1, Some(due_at)),
                PermissionActionResult::Deferred { due_at } => ("pending", 0, Some(due_at)),
                PermissionActionResult::Failed => ("failed", 1, None),
                PermissionActionResult::Cancelled => ("cancelled", 0, None),
            };
            let changed = conn.execute(
                "UPDATE permission_actions SET status=?, attempts=attempts+?, due_at=coalesce(?, due_at) \
                 WHERE id=? AND attempts=? AND status='pending'",
                params![status, increment, due_at, id, expected_attempts],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    /// Cancel existing work for a member through the timestamp of a newer Telegram admin change.
    pub async fn cancel_pending_permissions(
        &self,
        chat_id: i64,
        user_id: i64,
        through: i64,
    ) -> Result<Vec<String>, DbError> {
        self.call(move |conn| cancel_member_actions(conn, chat_id, user_id, through))
            .await
    }
}
