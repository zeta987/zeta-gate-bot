//! Source-group permissions and negative evidence for local review suggestions.

use rusqlite::Connection;

use super::{Db, DbError};
use crate::learner_features::DAY;

impl Db {
    pub(crate) async fn feedback_paused(&self) -> Result<bool, DbError> {
        self.call(|conn| conn.query_row("SELECT paused FROM learner_state WHERE id=1", [], |row| row.get(0)))
            .await
    }

    pub(crate) async fn feedback_chats(&self, now: i64) -> Result<Vec<i64>, DbError> {
        self.call(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT DISTINCT chat_id FROM learner_member_features WHERE chat_id<0 AND expires_at>?1
                 UNION SELECT chat_id FROM learner_examples WHERE chat_id<0 AND created_at BETWEEN ?2 AND ?1
                 ORDER BY chat_id",
            )?;
            stmt.query_map([now, now.saturating_sub(30 * DAY)], |row| row.get(0))?
                .collect()
        })
        .await
    }

    /// An automatic Cap pass lets a member post. A moderator clearance also protects them
    /// from these additional reviews. The gate separately applies all prior-pass exemptions.
    pub(crate) async fn feedback_protected(&self, chat: i64, user: i64, now: i64) -> Result<bool, DbError> {
        self.call(move |conn| protected(conn, chat, user, now)).await
    }
}

pub(super) fn protected(conn: &Connection, chat: i64, user: i64, now: i64) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT coalesce((SELECT paused FROM learner_state WHERE id=1),1)
                 OR EXISTS(SELECT 1 FROM member_meta WHERE chat_id=?1 AND user_id=?2
                            AND (approved OR join_rule_veteran OR clean_msgs>=3))
                 OR EXISTS(SELECT 1 FROM members WHERE chat_id=?1 AND user_id=?2 AND joined_at<=?3)
                 OR EXISTS(SELECT 1 FROM join_rule_exemptions WHERE chat_id=?1 AND user_id=?2 AND until>?4)
                 OR EXISTS(SELECT 1 FROM sessions WHERE chat_id=?1 AND user_id=?2
                            AND status IN ('passed','admitted') AND reason GLOB 'admin*:*')
                 OR EXISTS(SELECT 1 FROM learner_feedback_receipts WHERE chat_id=?1 AND user_id=?2
                            AND removed=0 AND at>=?3)
                 OR EXISTS(SELECT 1 FROM learner_reviews WHERE chat_id=?1 AND user_id=?2 AND state='not_ad')
                 OR EXISTS(SELECT 1 FROM cases WHERE chat_id=?1 AND user_id=?2
                            AND state IN ('legit','undone','deleted_legit'))
                 OR EXISTS(SELECT 1 FROM learner_examples WHERE chat_id=?1 AND user_id=?2
                            AND label=-1 AND created_at>=?3)
                 OR EXISTS(SELECT 1 FROM learner_unbans WHERE chat_id=?1 AND user_id=?2 AND updated_at>=?3)
                 OR EXISTS(SELECT 1 FROM learner_feature_reversals WHERE chat_id=?1 AND user_id=?2 AND at>=?3)",
    )?
    .query_row([chat, user, now.saturating_sub(30 * DAY), now], |row| row.get(0))
}
