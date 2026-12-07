use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use tokio::sync::RwLock;

use super::{AsyncMutex, DbError, SendMessageOptions, Session, Verifier, safe, texts, transition_at};
use crate::db::Raid;

const FIVE_MINUTES: i64 = 300;
const RAID_REMOVAL_SECONDS: i64 = 60;

#[derive(Default)]
pub(super) struct RaidChat {
    // A member lock, when needed, precedes these locks. Only settlement spans Telegram calls.
    pub(super) settlement: RwLock<()>,
    /// Gated joins as `(at, user_id)`, newest last, kept for the last five minutes.
    pub(super) joins: AsyncMutex<VecDeque<(i64, i64)>>,
}

fn prune_joins(joins: &mut VecDeque<(i64, i64)>, now: i64) {
    joins.retain(|&(at, _)| at > now.saturating_sub(FIVE_MINUTES) && at <= now);
}

/// Distinct accounts that joined after `since`. One account leaving and rejoining cannot fill a window by itself.
fn distinct_joiners(joins: &VecDeque<(i64, i64)>, since: i64) -> usize {
    joins
        .iter()
        .filter(|&&(at, _)| at > since)
        .map(|&(_, user)| user)
        .collect::<HashSet<_>>()
        .len()
}

pub(super) fn raid_can_remove(session: &Session, raid: &Raid) -> bool {
    session.kind == "direct"
        && session.active()
        // New direct sessions stop at raid activation. Eligible existing sessions can share its second.
        && session.created_at <= raid.started_at
        && session.user_chat_id.is_none()
        && session.page_token_hash.is_none()
}

impl Verifier {
    pub(super) async fn waits_for_raid_removal(&self, session: &Session) -> Result<bool, DbError> {
        Ok(session.kind == "direct"
            && self
                .db
                .active_raid(session.chat_id)
                .await?
                .is_some_and(|raid| raid_can_remove(session, &raid)))
    }

    pub(super) fn raid_chat(&self, chat: i64) -> Arc<RaidChat> {
        Arc::clone(
            self.raids
                .lock()
                .expect("raid chat map poisoned")
                .entry(chat)
                .or_default(),
        )
    }

    pub async fn active_raids(&self) -> Result<Vec<Raid>, DbError> {
        self.db.active_raids().await
    }

    pub async fn raid_on(&self, chat: i64) -> Result<(), DbError> {
        let state = self.raid_chat(chat);
        let _settlement = state.settlement.read().await;
        let joins = state.joins.lock().await;
        if let Some(raid) = self.db.active_raid(chat).await? {
            return self.db.hold_raid(raid.id).await;
        }
        let raid = self
            .db
            .open_raid(chat, self.clock.unix_seconds(), "manual", None)
            .await?;
        drop(joins);
        self.announce_raid_start(&raid, None).await
    }

    pub async fn raid_off(&self, chat: i64) -> Result<bool, DbError> {
        let state = self.raid_chat(chat);
        let settlement = state.settlement.write().await;
        let joins = state.joins.lock().await;
        let Some(raid) = self.db.active_raid(chat).await? else {
            return Ok(false);
        };
        let ended = self.db.close_raid(&raid, self.clock.unix_seconds(), false).await?;
        drop(joins);
        drop(settlement);
        if let Some(raid) = ended {
            self.announce_raid_end(&raid).await;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) async fn admit_raid_join(&self, chat: i64, user: i64) -> Result<bool, DbError> {
        let state = self.raid_chat(chat);
        let _settlement = state.settlement.read().await;
        let mut joins = state.joins.lock().await;
        let now = self.clock.unix_seconds();
        prune_joins(&mut joins, now);
        joins.push_back((now, user));
        let (raid, threshold) = if let Some(raid) = self.db.active_raid(chat).await? {
            self.db.record_raid_join(raid.id, chat, user, now).await?;
            (raid, None)
        } else {
            let minute = distinct_joiners(&joins, now.saturating_sub(60));
            let five_minutes = distinct_joiners(&joins, now.saturating_sub(FIVE_MINUTES));
            let (trigger, count) = if minute >= self.settings.raid_joins_per_minute {
                ("minute", minute)
            } else if five_minutes >= self.settings.raid_joins_per_5_minutes {
                ("five_minutes", five_minutes)
            } else {
                return Ok(false);
            };
            (self.db.open_raid(chat, now, trigger, Some(user)).await?, Some(count))
        };
        drop(joins);
        // The previous membership episode must not release the new one through a queued action.
        let remove = async {
            self.cancel_pending_permissions(chat, user, i64::MAX).await?;
            if let Some(old) = self
                .db
                .active_session(chat, user)
                .await?
                .filter(|session| session.kind == "direct")
                && self
                    .db
                    .transition(&old.sid, transition_at("cancelled", now, "rejoined"))
                    .await?
            {
                self.delete_prompt(&old).await;
            }
            self.ban_raid_joiner(&raid, user, None).await
        };
        if threshold.is_some() {
            let (removal, announcement) = tokio::join!(remove, self.announce_raid_start(&raid, threshold));
            removal?;
            announcement?;
        } else {
            remove.await?;
        }
        Ok(true)
    }

    pub(super) async fn start_rate_limited_raid(&self, chat: i64, user: i64) -> Result<(), DbError> {
        let state = self.raid_chat(chat);
        let _settlement = state.settlement.read().await;
        let joins = state.joins.lock().await;
        if self.db.active_raid(chat).await?.is_some() {
            return Ok(());
        }
        let raid = self
            .db
            .open_raid(chat, self.clock.unix_seconds(), "rate_limit", Some(user))
            .await?;
        drop(joins);
        self.announce_raid_start(&raid, None).await
    }

    pub(super) async fn ban_raid_joiner(
        &self,
        raid: &Raid,
        user: i64,
        in_flight_at: Option<i64>,
    ) -> Result<(), DbError> {
        let until = self.clock.unix_seconds().saturating_add(RAID_REMOVAL_SECONDS);
        match self.bot.ban_chat_member(raid.chat_id, user, Some(until)).await {
            Ok(true) => self.db.record_raid_removal(raid, user, in_flight_at).await?,
            Ok(false) => tracing::warn!(chat_id = raid.chat_id, user_id = user, "Telegram declined raid removal"),
            Err(error) => tracing::warn!(chat_id = raid.chat_id, user_id = user, %error, "raid removal failed"),
        }
        Ok(())
    }

    pub(super) async fn remove_raid_session(&self, raid: &Raid, session: &Session) -> Result<(), DbError> {
        let now = self.clock.unix_seconds();
        if self.db.cancel_raid_session(raid, session, now).await? {
            let (removal, ()) = tokio::join!(
                self.ban_raid_joiner(raid, session.user_id, Some(now)),
                self.delete_prompt(session)
            );
            removal?;
        }
        Ok(())
    }

    async fn send_raid_notice(&self, raid: &Raid) -> Result<(), DbError> {
        let Some(attempt) = self.db.claim_raid_notice(raid.id, self.clock.unix_seconds()).await? else {
            return Ok(());
        };
        let (message, retry_at) = match self
            .bot
            .send_message(raid.chat_id, &texts::raid_notice(), SendMessageOptions::default())
            .await
        {
            Ok(message) => (Some(message.message_id), None),
            Err(error) => {
                tracing::warn!(chat_id = raid.chat_id, %error, "raid notice failed");
                let retry_at = (attempt == 1).then(|| {
                    let seconds = i64::try_from(error.retry_after.unwrap_or(0)).unwrap_or(i64::MAX);
                    self.clock.unix_seconds().saturating_add(seconds)
                });
                (None, retry_at)
            }
        };
        self.db.finish_raid_notice(raid.id, message, retry_at).await
    }

    async fn announce_raid_start(&self, raid: &Raid, threshold: Option<usize>) -> Result<(), DbError> {
        let admin = async {
            if let Some(chat) = self.settings.admin_chat_id.filter(|&chat| chat != 0) {
                let text = texts::raid_start_card(raid.chat_id, &raid.trigger, threshold);
                safe(
                    self.bot.send_message(chat, &text, SendMessageOptions::default()),
                    "raid start card",
                )
                .await;
            }
        };
        let (notice, ()) = tokio::join!(self.send_raid_notice(raid), admin);
        notice
    }

    async fn announce_raid_end(&self, raid: &Raid) {
        if let Some(message) = raid.notice_message_id {
            safe(self.bot.delete_message(raid.chat_id, message), "delete raid notice").await;
        }
        if let Some(chat) = self.settings.admin_chat_id.filter(|&chat| chat != 0) {
            let duration = raid.ended_at.unwrap_or(raid.started_at).saturating_sub(raid.started_at);
            let text = texts::raid_end_card(raid.chat_id, duration, raid.joins, raid.silent_removals, raid.rule_bans);
            safe(
                self.bot.send_message(chat, &text, SendMessageOptions::default()),
                "raid end card",
            )
            .await;
        }
    }

    pub(super) async fn sweep_raids(&self) -> Result<(), DbError> {
        for raid in self.active_raids().await? {
            let state = self.raid_chat(raid.chat_id);
            for candidate in self.db.raid_direct_sessions(&raid).await? {
                let Some(_member) = self.try_user_lock(raid.chat_id, candidate.user_id) else {
                    continue;
                };
                let _settlement = state.settlement.read().await;
                if self
                    .db
                    .active_raid(raid.chat_id)
                    .await?
                    .is_none_or(|active| active.id != raid.id)
                {
                    break;
                }
                if let Some(session) = self
                    .db
                    .get_session(&candidate.sid)
                    .await?
                    .filter(|session| raid_can_remove(session, &raid))
                {
                    self.remove_raid_session(&raid, &session).await?;
                }
            }
            if !raid.manual
                && self.clock.unix_seconds().saturating_sub(raid.started_at) >= self.settings.raid_min_seconds
            {
                let settlement = state.settlement.write().await;
                let mut joins = state.joins.lock().await;
                let now = self.clock.unix_seconds();
                prune_joins(&mut joins, now);
                let five_minutes = distinct_joiners(&joins, now.saturating_sub(FIVE_MINUTES));
                if five_minutes < self.settings.raid_end_below_joins_per_5_minutes
                    && let Some(ended) = self.db.close_raid(&raid, now, true).await?
                {
                    drop(joins);
                    drop(settlement);
                    self.announce_raid_end(&ended).await;
                    continue;
                }
            }
            let _settlement = state.settlement.read().await;
            self.send_raid_notice(&raid).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{VecDeque, distinct_joiners, prune_joins};

    #[test]
    fn one_account_rejoining_counts_once_per_window() {
        let mut joins = VecDeque::new();
        for at in 1_000..1_010 {
            joins.push_back((at, 1_000_001));
        }
        joins.push_back((1_009, 1_000_002));
        prune_joins(&mut joins, 1_010);
        assert_eq!(distinct_joiners(&joins, 1_010 - 60), 2);
        assert_eq!(distinct_joiners(&joins, 1_005), 2);
        assert_eq!(distinct_joiners(&joins, 1_009), 0);
        prune_joins(&mut joins, 1_400);
        assert!(joins.is_empty());
    }
}
