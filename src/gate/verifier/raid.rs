use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use tokio::sync::RwLock;

use super::{
    AsyncMutex, ButtonAction, DbError, InlineKeyboardMarkup, SendMessageOptions, Session, Verifier, button,
    prompt_delivered_in_time, prompt_options, safe, texts,
};
use crate::config::Settings;
use crate::db::Raid;

const FIVE_MINUTES: i64 = 300;
const RAID_REMOVAL_SECONDS: i64 = 60;
const RAID_SUMMARY_RULE_LIMIT: usize = 10;
const RAID_INTERIM_SUMMARY_INTERVAL: i64 = 86_400;

#[derive(Default)]
pub(super) struct RaidChat {
    // A member lock, when needed, precedes settlement. The joins lock never spans Telegram calls.
    pub(super) settlement: RwLock<()>,
    /// Gated joins and resolved gate outcomes of the last few minutes.
    pub(super) joins: AsyncMutex<RaidActivity>,
    // A sweep holds a settlement read guard before taking this lock.
    interim_summary: AsyncMutex<()>,
}

#[derive(Default)]
pub(super) struct RaidActivity {
    /// Gated joins as `(at, user_id)`.
    joins: VecDeque<(i64, i64)>,
    /// Resolved direct sessions as `(decided_at, passed)`.
    outcomes: VecDeque<(i64, bool)>,
    /// Wait for new evidence after closing a raid, while retaining the lookback for future triggers.
    sweep_armed: bool,
}

impl RaidActivity {
    pub(super) fn record_outcome(&mut self, session: &Session, now: i64, passed: bool) {
        if !session.raid_removal_pending() && prompt_delivered_in_time(session) {
            self.outcomes.push_back((now, passed));
            if !passed {
                self.sweep_armed = true;
            }
        }
    }

    fn prune(&mut self, now: i64, settings: &Settings) {
        prune_joins(&mut self.joins, now);
        let since = now.saturating_sub(FIVE_MINUTES.saturating_add(settings.verify_timeout));
        self.outcomes.retain(|&(at, _)| at > since && at <= now);
    }

    fn trigger(&mut self, now: i64, settings: &Settings) -> Option<(&'static str, usize)> {
        self.prune(now, settings);
        let minute = distinct_joiners(&self.joins, now.saturating_sub(60));
        let five_minutes = distinct_joiners(&self.joins, now.saturating_sub(FIVE_MINUTES));
        let passed = self.outcomes.iter().filter(|&&(_, passed)| passed).count();
        join_trigger(minute, five_minutes, self.outcomes.len(), passed, settings)
    }

    fn sweep_trigger(&mut self, now: i64, settings: &Settings) -> Option<(&'static str, usize)> {
        self.prune(now, settings);
        let five_minutes = distinct_joiners(&self.joins, now.saturating_sub(FIVE_MINUTES));
        let passed = self.outcomes.iter().filter(|&&(_, passed)| passed).count();
        five_minute_trigger(five_minutes, self.outcomes.len(), passed, settings)
    }
}

fn five_minute_trigger(
    five_minutes: usize,
    resolved: usize,
    passed: usize,
    settings: &Settings,
) -> Option<(&'static str, usize)> {
    (five_minutes >= settings.raid_joins_per_5_minutes
        && resolved >= settings.raid_min_resolved_outcomes
        && (passed as u128) * 100 <= (resolved as u128) * u128::from(settings.raid_max_pass_percent))
    .then_some(("five_minutes", five_minutes))
}

fn join_trigger(
    minute: usize,
    five_minutes: usize,
    resolved: usize,
    passed: usize,
    settings: &Settings,
) -> Option<(&'static str, usize)> {
    if minute >= settings.raid_joins_per_minute {
        Some(("minute", minute))
    } else {
        five_minute_trigger(five_minutes, resolved, passed, settings)
    }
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

fn raid_can_remove(session: &Session, raid: &Raid) -> bool {
    session.kind == "direct"
        && session.active()
        // Eligible existing sessions can share the raid's first second.
        && (session.created_at <= raid.started_at || session.raid_removal_pending())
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
        let activity = state.joins.lock().await;
        if let Some(raid) = self.db.active_raid(chat).await? {
            return self.db.hold_raid(raid.id).await;
        }
        let raid = self
            .db
            .open_raid(chat, self.clock.unix_seconds(), "manual", None)
            .await?;
        drop(activity);
        self.announce_raid_start(&raid, None).await
    }

    pub async fn raid_off(&self, chat: i64) -> Result<bool, DbError> {
        let state = self.raid_chat(chat);
        let settlement = state.settlement.write().await;
        let mut activity = state.joins.lock().await;
        let Some(raid) = self.db.active_raid(chat).await? else {
            return Ok(false);
        };
        let ended = self.db.close_raid(&raid, self.clock.unix_seconds(), false).await?;
        if ended.is_some() {
            activity.sweep_armed = false;
        }
        drop(activity);
        drop(settlement);
        if let Some(raid) = ended {
            self.announce_raid_end(&raid).await;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) async fn admit_raid_join(
        &self,
        state: &RaidChat,
        chat: i64,
        user: i64,
    ) -> Result<(Option<Raid>, Option<usize>), DbError> {
        let mut activity = state.joins.lock().await;
        let now = self.clock.unix_seconds();
        prune_joins(&mut activity.joins, now);
        activity.joins.push_back((now, user));
        activity.sweep_armed = true;
        let (raid, threshold) = if let Some(raid) = self.db.active_raid(chat).await? {
            self.db.record_raid_join(raid.id, chat, user, now).await?;
            (raid, None)
        } else {
            let Some((trigger, count)) = activity.trigger(now, &self.settings) else {
                return Ok((None, None));
            };
            (self.db.open_raid(chat, now, trigger, Some(user)).await?, Some(count))
        };
        Ok((Some(raid), threshold))
    }

    pub(super) async fn attach_new_raid(&self, raid: &mut Option<Raid>, chat: i64, user: i64) -> Result<(), DbError> {
        if raid.is_none()
            && let Some(active) = self.db.active_raid(chat).await?
        {
            self.db
                .record_raid_join(active.id, chat, user, self.clock.unix_seconds())
                .await?;
            *raid = Some(active);
        }
        Ok(())
    }

    pub(super) async fn start_rate_limited_raid(&self, chat: i64, user: i64) -> Result<(), DbError> {
        let state = self.raid_chat(chat);
        let _settlement = state.settlement.read().await;
        let mut activity = state.joins.lock().await;
        let now = self.clock.unix_seconds();
        prune_joins(&mut activity.joins, now);
        if distinct_joiners(&activity.joins, now.saturating_sub(60))
            < self.settings.raid_rate_limit_min_joins_per_minute
            || self.db.active_raid(chat).await?.is_some()
        {
            return Ok(());
        }
        let raid = self.db.open_raid(chat, now, "rate_limit", Some(user)).await?;
        drop(activity);
        self.announce_raid_start(&raid, None).await
    }

    pub(super) async fn ban_raid_joiner(
        &self,
        raid: &Raid,
        user: i64,
        session: Option<(&Session, i64)>,
    ) -> Result<bool, DbError> {
        let until = self.clock.unix_seconds().saturating_add(RAID_REMOVAL_SECONDS);
        match self.bot.ban_chat_member(raid.chat_id, user, Some(until)).await {
            Ok(true) => {
                self.db.record_raid_removal(raid, user, session).await?;
                return Ok(true);
            }
            Ok(false) => tracing::warn!(chat_id = raid.chat_id, user_id = user, "Telegram declined raid removal"),
            Err(error) => tracing::warn!(chat_id = raid.chat_id, user_id = user, %error, "raid removal failed"),
        }
        Ok(false)
    }

    pub(super) async fn remove_raid_session(&self, raid: &Raid, session: &Session) -> Result<(), DbError> {
        let now = self.clock.unix_seconds();
        if self
            .ban_raid_joiner(raid, session.user_id, Some((session, now)))
            .await?
        {
            self.delete_prompt(session).await;
        } else if !session.raid_removal_pending() {
            self.db.mark_raid_removal_pending(session).await?;
        }
        Ok(())
    }

    async fn send_raid_notice(&self, raid: &Raid) -> Result<(), DbError> {
        let Some(attempt) = self.db.claim_raid_notice(raid.id, self.clock.unix_seconds()).await? else {
            return Ok(());
        };
        let (message, retry_at) = match self
            .bot
            .send_message(
                raid.chat_id,
                &texts::raid_notice_in(self.settings.group_language_for(raid.chat_id)),
                SendMessageOptions::default(),
            )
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

    pub(super) async fn announce_raid_start(&self, raid: &Raid, threshold: Option<usize>) -> Result<(), DbError> {
        let (notice, ()) = tokio::join!(
            self.send_raid_notice(raid),
            self.announce_raid_start_admin(raid, threshold)
        );
        notice
    }

    pub(super) async fn announce_raid_start_admin(&self, raid: &Raid, threshold: Option<usize>) {
        if let Some(chat) = self.settings.admin_chat_id.filter(|&chat| chat != 0) {
            let text = texts::raid_start_card(raid.chat_id, &raid.trigger, threshold);
            safe(
                self.bot.send_message(chat, &text, SendMessageOptions::default()),
                "raid start card",
            )
            .await;
        }
    }

    async fn announce_raid_end(&self, raid: &Raid) {
        if let Some(message) = raid.notice_message_id {
            safe(self.bot.delete_message(raid.chat_id, message), "delete raid notice").await;
        }
        self.send_raid_summary(raid).await;
    }

    async fn send_raid_summary(&self, raid: &Raid) -> bool {
        let Some(chat) = self.settings.admin_chat_id.filter(|&chat| chat != 0) else {
            return false;
        };
        let mut text = if let Some(ended_at) = raid.ended_at {
            texts::raid_end_card(
                raid.chat_id,
                ended_at.saturating_sub(raid.started_at),
                raid.joins,
                raid.silent_removals,
                raid.rule_bans,
            )
        } else {
            texts::raid_interim_card(raid, self.clock.unix_seconds())
        };
        let mut markup = InlineKeyboardMarkup {
            inline_keyboard: Vec::new(),
        };
        if raid.rule_bans > 0 {
            match self.db.raid_rule_bans(raid.id, RAID_SUMMARY_RULE_LIMIT).await {
                Ok((rules, omitted)) => {
                    texts::append_raid_rule_bans(&mut text, &rules, omitted);
                    for rule in rules {
                        markup.inline_keyboard.push(vec![button(
                            &texts::raid_rule_bulk_unban_button(rule.rule_id),
                            ButtonAction::CallbackData(format!("jb:{}:{}:{}", rule.rule_id, raid.id, raid.started_at)),
                        )]);
                    }
                }
                Err(error) => {
                    tracing::warn!(raid_id = raid.id, %error, "could not list rules in raid summary");
                    if raid.ended_at.is_none() {
                        return false;
                    }
                }
            }
        }
        let options = if markup.inline_keyboard.is_empty() {
            SendMessageOptions::default()
        } else {
            prompt_options(&markup)
        };
        match self.bot.send_message(chat, &text, options).await {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(raid_id = raid.id, %error, "raid summary failed");
                false
            }
        }
    }

    async fn send_due_raid_interim_summary(&self, raid: &Raid, state: &RaidChat) -> Result<(), DbError> {
        let cutoff = self.clock.unix_seconds().saturating_sub(RAID_INTERIM_SUMMARY_INTERVAL);
        if !raid.manual || raid.rule_bans == 0 || raid.started_at > cutoff {
            return Ok(());
        }
        let Ok(_summary) = state.interim_summary.try_lock() else {
            return Ok(());
        };
        if let Some(current) = self.db.due_raid_interim_summary(raid, cutoff).await?
            && self.send_raid_summary(&current).await
        {
            self.db
                .record_raid_interim_summary(&current, self.clock.unix_seconds())
                .await?;
        }
        Ok(())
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
                    && !self
                        .db
                        .has_pending_join_rule_ban(candidate.chat_id, candidate.user_id)
                        .await?
                {
                    self.remove_raid_session(&raid, &session).await?;
                }
            }
            if !raid.manual
                && self.clock.unix_seconds().saturating_sub(raid.started_at) >= self.settings.raid_min_seconds
            {
                let settlement = state.settlement.write().await;
                let mut activity = state.joins.lock().await;
                let now = self.clock.unix_seconds();
                prune_joins(&mut activity.joins, now);
                let five_minutes = distinct_joiners(&activity.joins, now.saturating_sub(FIVE_MINUTES));
                if five_minutes < self.settings.raid_end_below_joins_per_5_minutes
                    && let Some(ended) = self.db.close_raid(&raid, now, true).await?
                {
                    activity.sweep_armed = false;
                    drop(activity);
                    drop(settlement);
                    self.announce_raid_end(&ended).await;
                    continue;
                }
            }
            let _settlement = state.settlement.read().await;
            self.send_raid_notice(&raid).await?;
            self.send_due_raid_interim_summary(&raid, &state).await?;
        }
        Ok(())
    }

    pub(super) async fn sweep_raid_triggers(&self) -> Result<(), DbError> {
        let states: Vec<_> = self
            .raids
            .lock()
            .expect("raid chat map poisoned")
            .iter()
            .map(|(&chat, state)| (chat, Arc::clone(state)))
            .collect();
        for (chat, state) in states {
            let _settlement = state.settlement.read().await;
            let mut activity = state.joins.lock().await;
            let now = self.clock.unix_seconds();
            let Some((trigger, count)) = activity
                .sweep_trigger(now, &self.settings)
                .filter(|_| activity.sweep_armed)
            else {
                continue;
            };
            if self.db.active_raid(chat).await?.is_some() {
                continue;
            }
            let raid = self.db.open_raid(chat, now, trigger, None).await?;
            drop(activity);
            self.announce_raid_start(&raid, Some(count)).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{RaidActivity, Settings, VecDeque, distinct_joiners, join_trigger, prune_joins};

    fn settings() -> Settings {
        Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("CAP_ADMIN_KEY", "replace-me"),
        ])
        .unwrap()
    }

    #[test]
    fn join_trigger_checks_minimums_and_exact_pass_ratio() {
        let mut settings = settings();
        for (minute, five_minutes, resolved, passed, expected) in [
            (10, 10, 0, 0, Some(("minute", 10))),
            (10, 15, 10, 2, Some(("minute", 10))),
            (9, 14, 10, 0, None),
            (9, 15, 9, 0, None),
            (9, 15, 10, 2, Some(("five_minutes", 15))),
            (9, 15, 10, 3, None),
        ] {
            assert_eq!(
                join_trigger(minute, five_minutes, resolved, passed, &settings),
                expected
            );
        }
        settings.raid_min_resolved_outcomes = 9;
        settings.raid_max_pass_percent = 22;
        assert_eq!(join_trigger(9, 15, 9, 2, &settings), None);
        settings.raid_max_pass_percent = 0;
        assert_eq!(join_trigger(9, 15, 9, 0, &settings), Some(("five_minutes", 15)));
        settings.raid_max_pass_percent = 100;
        assert_eq!(join_trigger(9, 15, 9, 9, &settings), Some(("five_minutes", 15)));
    }

    #[test]
    fn outcome_window_excludes_its_lower_boundary_and_uses_verify_timeout() {
        let mut settings = settings();
        settings.verify_timeout = 45;
        let mut activity = RaidActivity {
            joins: (42..57).map(|id| (900, id)).collect(),
            outcomes: VecDeque::from([(655, false), (656, false)]),
            ..Default::default()
        };
        settings.raid_min_resolved_outcomes = 2;
        assert_eq!(activity.trigger(999, &settings), Some(("five_minutes", 15)));
        assert_eq!(activity.trigger(1000, &settings), None);
        assert_eq!(activity.outcomes, [(656, false)]);
    }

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

    #[test]
    fn sweep_trigger_evaluates_only_five_minute_outcomes_and_pass_never_arms_sweep() {
        let mut settings = settings();
        settings.raid_joins_per_minute = 3;
        settings.raid_joins_per_5_minutes = 5;
        settings.raid_min_resolved_outcomes = 2;
        settings.raid_max_pass_percent = 50;

        let mut activity = RaidActivity {
            joins: (1_000_001..=1_000_003).map(|id| (1_000, id)).collect(),
            outcomes: VecDeque::from([(990, false)]),
            sweep_armed: true,
        };
        assert_eq!(activity.trigger(1_000, &settings), Some(("minute", 3)));
        assert_eq!(activity.sweep_trigger(1_000, &settings), None);

        let session = super::Session {
            sid: "fixture-sid".to_owned(),
            kind: "direct".to_owned(),
            chat_id: -1001234567890,
            chat_title: "Example Group".to_owned(),
            user_id: 1_000_001,
            user_name: "Example".to_owned(),
            query_id: None,
            user_chat_id: None,
            prompt_message_id: Some(10),
            prompt_at: Some(980),
            status: "pending".to_owned(),
            created_at: 980,
            expires_at: 1_040,
            page_token_hash: None,
            page_ip: None,
            page_ua: None,
            challenges: 0,
            attempts: 0,
            review_requested: 0,
            decided_at: None,
            reason: None,
            flags: None,
            restore_perms: None,
        };
        activity.sweep_armed = false;
        activity.record_outcome(&session, 1_000, true);
        assert!(!activity.sweep_armed);
        assert_eq!(activity.outcomes.len(), 2);

        activity.record_outcome(&session, 1_000, false);
        assert!(activity.sweep_armed);
        assert_eq!(activity.outcomes.len(), 3);
    }
}
