//! Human decisions on an ambiguous join-rule attempt. Never create a rule hit or a gate pass.

use rusqlite::{Connection, OptionalExtension, params};

use super::join_rules::JoinRuleBan;
use super::{Db, DbError, PermissionAction};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS learner_feedback_receipts (
    chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, episode INTEGER NOT NULL,
    at INTEGER NOT NULL, removed INTEGER NOT NULL CHECK(removed IN (0,1)),
    PRIMARY KEY(chat_id,user_id,episode),
    FOREIGN KEY(chat_id,user_id,episode) REFERENCES learner_member_features(chat_id,user_id,episode) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS learner_feedback_receipts_age ON learner_feedback_receipts(at);
CREATE TABLE IF NOT EXISTS learner_feedback_restores (
    action_id INTEGER PRIMARY KEY REFERENCES permission_actions(id) ON DELETE CASCADE,
    chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, episode INTEGER NOT NULL,
    FOREIGN KEY(chat_id,user_id,episode) REFERENCES learner_member_features(chat_id,user_id,episode) ON DELETE CASCADE
);
";

pub(super) enum Source {
    CardBan(i64),
    CardRelease(i64),
    NativeRelease(i64),
}

pub(super) struct Receipt {
    chat: i64,
    user: i64,
    episode: i64,
    at: i64,
    removed: bool,
}

impl Receipt {
    // Resolve the original pending action before settlement consumes it. A callback
    // carries the join update ID, while a native release must be a later update.
    pub(super) fn pending(conn: &Connection, ban: JoinRuleBan, at: i64, source: Source) -> Option<Self> {
        let (update, from_card, removed) = match source {
            Source::CardBan(id) => (id, true, true),
            Source::CardRelease(id) => (id, true, false),
            Source::NativeRelease(id) => (id, false, false),
        };
        let JoinRuleBan {
            chat,
            user,
            rule_id,
            banned_at,
        } = ban;
        if chat >= 0
            || user <= 0
            || matches!(user, 1_087_968_824 | 136_817_688 | 777_000)
            || update <= 0
            || at < banned_at
        {
            return None;
        }
        let episode = conn.query_row(
            "SELECT f.episode
             FROM join_rule_pending_bans q JOIN join_rule_pending_candidates p USING(chat_id,user_id)
             JOIN learner_member_features f USING(chat_id,user_id)
             JOIN members m USING(chat_id,user_id)
             WHERE (q.chat_id,q.user_id,q.rule_id,q.requested_at)=(?1,?2,?3,?4)
               AND q.join_event_at BETWEEN 1 AND ?6 AND q.join_update_id>0
               AND CASE WHEN ?7 THEN q.join_update_id=?5 ELSE q.join_update_id<?5 END
               AND m.source='join' AND m.joined_at=q.join_event_at
               AND f.joined_at=q.join_event_at AND f.direct_gate_at=f.joined_at
               AND f.requested_at IS NULL AND f.is_admin=0 AND f.left_at IS NULL
               AND f.expires_at>?6 AND f.outcome='none' AND f.reversed_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM learner_member_features n
                   WHERE n.chat_id=?1 AND n.user_id=?2 AND n.episode<>f.episode
                     AND coalesce(n.joined_at,n.requested_at,n.first_post_at,n.updated_at)>=f.joined_at)
               AND NOT EXISTS (SELECT 1 FROM member_joins j WHERE j.chat_id=?1 AND j.user_id=?2 AND j.joined_at>f.joined_at)
               AND NOT EXISTS (SELECT 1 FROM member_departures d WHERE d.chat_id=?1 AND d.user_id=?2 AND d.left_at>=f.joined_at)",
            params![chat,user,rule_id,banned_at,update,at,from_card],
            |row| row.get(0),
        ).optional().unwrap_or_else(|_| {
            tracing::warn!("could not bind pending join feedback");
            None
        })?;
        Some(Self {
            chat,
            user,
            episode,
            at,
            removed,
        })
    }

    pub(super) fn bind_restore(self, conn: &Connection, id: i64) {
        if conn
            .execute(
                "INSERT INTO learner_feedback_restores(action_id,chat_id,user_id,episode)
             SELECT id,chat_id,user_id,?4 FROM permission_actions
             WHERE (id,chat_id,user_id,created_at)=(?1,?2,?3,?5) AND kind='join_rule_restore' AND status='pending'",
                params![id, self.chat, self.user, self.episode, self.at],
            )
            .is_err()
        {
            tracing::warn!("could not bind a pending review permission restore");
        }
    }

    // A failed optional migration or insert must never roll back the moderator's action.
    pub(super) fn record(self, conn: &Connection) {
        if conn
            .execute(
                "INSERT INTO learner_feedback_receipts(chat_id,user_id,episode,at,removed)
             VALUES(?1,?2,?3,?4,?5) ON CONFLICT(chat_id,user_id,episode) DO NOTHING",
                params![self.chat, self.user, self.episode, self.at, self.removed],
            )
            .is_err()
        {
            tracing::warn!("could not store pending join feedback");
        }
    }
}

impl Db {
    // Only called after both Telegram success and the pending-to-succeeded compare-and-set.
    // Keep the optional writes separate from the core settlement, even for RAISE(ROLLBACK).
    pub(crate) async fn confirm_review_restore(&self, action: &PermissionAction, at: i64) -> Result<(), DbError> {
        let (id, chat, user, created) = (action.id, action.chat_id, action.user_id, action.created_at);
        self.call(move |conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO learner_feedback_receipts(chat_id,user_id,episode,at,removed)
                 SELECT p.chat_id,p.user_id,p.episode,?5,0
                 FROM learner_feedback_restores p JOIN permission_actions a ON a.id=p.action_id
                 JOIN learner_member_features f ON (f.chat_id,f.user_id,f.episode)=(p.chat_id,p.user_id,p.episode)
                 JOIN members m ON (m.chat_id,m.user_id)=(p.chat_id,p.user_id)
                 WHERE (a.id,a.chat_id,a.user_id,a.created_at)=(?1,?2,?3,?4)
                   AND (p.chat_id,p.user_id)=(?2,?3) AND a.kind='join_rule_restore' AND a.status='succeeded'
                   AND a.created_at>?6 AND a.created_at BETWEEN f.joined_at AND ?5
                   AND f.joined_at=f.direct_gate_at AND f.expires_at>?5 AND f.left_at IS NULL AND f.is_admin=0
                   AND f.outcome='none' AND f.reversed_at IS NULL AND m.source='join' AND m.joined_at=f.joined_at
                   AND NOT EXISTS (SELECT 1 FROM learner_member_features n WHERE n.chat_id=?2 AND n.user_id=?3
                       AND n.episode<>f.episode AND coalesce(n.joined_at,n.requested_at,n.first_post_at,n.updated_at)>=f.joined_at)
                   AND NOT EXISTS (SELECT 1 FROM member_joins j WHERE j.chat_id=?2 AND j.user_id=?3 AND j.joined_at>f.joined_at)
                   AND NOT EXISTS (SELECT 1 FROM member_departures d WHERE d.chat_id=?2 AND d.user_id=?3 AND d.left_at>=f.joined_at)
                   AND NOT EXISTS (SELECT 1 FROM bans b WHERE b.chat_id=?2 AND b.user_id=?3)
                 ON CONFLICT(chat_id,user_id,episode) DO NOTHING",
                params![id,chat,user,created,at,at.saturating_sub(super::learner_features::RETENTION)],
            )?;
            tx.execute(
                "DELETE FROM learner_feedback_restores WHERE action_id=?1 AND EXISTS (
                    SELECT 1 FROM permission_actions WHERE id=?1 AND status='succeeded')",
                [id],
            )?;
            tx.commit()
        }).await
    }
}

#[cfg(test)]
mod tests;
