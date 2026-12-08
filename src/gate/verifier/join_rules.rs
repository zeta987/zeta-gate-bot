use std::sync::Arc;

use crate::config::{JoinRulesMode, ModerationMode};
use crate::db::Raid;
use crate::db::join_rules::{JoinSnapshot, LiveJoinRule, LiveJoinRuleState};
use crate::join_rules::{derive_traits, is_holdout};
use crate::learner_features::{self, Identity};

use super::{
    ButtonAction, DbError, InlineKeyboardMarkup, ProfileQueue, RaidChat, User, Verifier, button, prompt_options, texts,
};

#[derive(Clone, Copy)]
pub(crate) struct JoinObservation<'a> {
    pub at: i64,
    pub queue: Option<&'a ProfileQueue>,
}

impl Verifier {
    async fn eligible_join_rules(&self, chat: i64, user: i64, at: i64) -> Result<Arc<[LiveJoinRule]>, DbError> {
        if self.settings.join_rules == JoinRulesMode::Off {
            return Ok(Arc::from([]));
        }
        let rules = self.db.live_join_rules().await?;
        if !rules.is_empty() && self.db.join_rule_exempt(chat, user, at).await? {
            return Ok(Arc::from([]));
        }
        Ok(rules)
    }

    pub(super) async fn apply_join_rules(
        &self,
        chat: i64,
        user: &User,
        observation: JoinObservation<'_>,
        sid: &str,
        raid_chat: &RaidChat,
        raid: &mut Option<Raid>,
    ) -> Option<i64> {
        let rules = self
            .eligible_join_rules(chat, user.id, observation.at)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(chat_id = chat, user_id = user.id, %error, "could not load join rules");
                Arc::from([])
            });
        if rules.is_empty() {
            self.observe_direct_gate(chat, user, observation, raid.is_some(), false)
                .await;
            return None;
        }
        let can_enforce = self.settings.join_rules == JoinRulesMode::Auto
            && matches!(
                self.settings.moderation_mode_for(chat),
                ModerationMode::Enforce | ModerationMode::Confirmed
            );
        let identity = Identity::from(user).join_snapshot();
        let active = |rule: &LiveJoinRule| can_enforce && rule.state == LiveJoinRuleState::Active;
        let identity_matches = |rule: &LiveJoinRule| {
            rule.rule
                .identity_matches(&derive_traits(identity, None, user.id, rule.rule.cutoff))
        };
        let has_identity_match = rules
            .iter()
            .any(|rule| active(rule) && !rule.rule.needs_profile() && identity_matches(rule));
        let wait_for_profile = observation.queue.is_some()
            && rules.iter().any(|rule| {
                active(rule)
                    && rule.rule.needs_profile()
                    && identity_matches(rule)
                    && (!has_identity_match || is_holdout(rule.id, user.id))
            });
        let profile = self
            .observe_direct_gate(chat, user, observation, raid.is_some(), wait_for_profile)
            .await;
        let mut shadows = Vec::new();
        let mut matching = Vec::new();
        // A rule may have changed while the profile lookup was in flight.
        let rules = match self.db.live_join_rules().await {
            Ok(rules) => rules,
            Err(error) => {
                tracing::warn!(chat_id = chat, user_id = user.id, %error, "could not refresh join rules");
                return None;
            }
        };
        for rule in rules.iter() {
            let needs_profile = rule.rule.needs_profile();
            let (matches, timely) = if needs_profile {
                profile.as_ref().map_or((None, false), |(snapshot, timely)| {
                    (rule.rule.matches(&snapshot.traits(user.id, rule.rule.cutoff)), *timely)
                })
            } else {
                (Some(identity_matches(rule)), true)
            };
            if matches == Some(true) {
                if can_enforce && timely {
                    matching.push(rule.id);
                }
                if !active(rule) || !timely {
                    shadows.push(rule.id);
                }
            }
        }
        if let Err(error) = self
            .db
            .record_join_rule_hits(shadows, chat, user.id, observation.at)
            .await
        {
            tracing::warn!(chat_id = chat, user_id = user.id, %error, "could not record join rule shadow hits");
        }
        if matching.is_empty() {
            return None;
        }
        let select = || {
            self.db
                .select_join_rule_ban(&matching, sid, chat, user.id, observation.at)
        };
        let mut selected = match select().await {
            Ok(id) => id,
            Err(error) => {
                tracing::warn!(chat_id = chat, user_id = user.id, %error, "could not select an active join rule");
                return None;
            }
        };
        while let Some(id) = selected {
            let ban_guard = self.join_rule_ban_lock(id).await;
            match select().await {
                Ok(Some(rule)) if rule == id => {}
                Ok(current) => {
                    selected = current;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(id, chat_id = chat, user_id = user.id, %error, "could not recheck active join rule");
                    return None;
                }
            }
            match self.bot.ban_chat_member(chat, user.id, None).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!(id, chat_id = chat, user_id = user.id, "Telegram declined join rule ban");
                    return None;
                }
                Err(error) => {
                    tracing::warn!(id, chat_id = chat, user_id = user.id, %error, "join rule ban failed");
                    return None;
                }
            }
            // A raid can open while the profile or Telegram response is pending. Settlement
            // is still held by the join handler, so an active raid cannot close mid-accounting.
            let banned_at = self.clock.unix_seconds();
            let result = {
                let _joins = raid_chat.joins.lock().await;
                if let Err(error) = self.attach_new_raid(raid, chat, user.id).await {
                    tracing::warn!(id, chat_id = chat, user_id = user.id, %error, "could not attach join rule ban to raid");
                }
                self.db
                    .record_join_rule_ban(
                        id,
                        chat,
                        user,
                        banned_at,
                        raid.as_ref().map(|raid| raid.id),
                        self.join_rule_notice_destination(chat).is_some(),
                    )
                    .await
            };
            drop(ban_guard);
            match result {
                Ok(Some(reason)) => self.announce_join_rule_suspensions(&[id], &reason).await,
                Ok(None) => {}
                Err(error) => {
                    tracing::error!(id, chat_id = chat, user_id = user.id, %error, "could not record accepted join rule ban");
                }
            }
            return Some(id);
        }
        None
    }

    pub(super) async fn announce_join_rule_suspensions(&self, ids: &[i64], reason: &str) {
        if let Some(chat) = self.settings.admin_chat_id.filter(|&chat| chat != 0) {
            for &id in ids {
                let text = texts::join_rule_suspended(id, reason);
                if let Err(error) = self.bot.send_plain_message(chat, &text, Default::default()).await {
                    tracing::warn!(id, chat_id = chat, %error, "could not announce suspended join rule");
                }
            }
        }
    }

    async fn observe_direct_gate(
        &self,
        chat: i64,
        user: &User,
        observation: JoinObservation<'_>,
        raid: bool,
        priority: bool,
    ) -> Option<(JoinSnapshot, bool)> {
        if !user.raw.is_object() || !learner_features::enabled(&self.settings, chat) {
            return None;
        }
        let queue_at = observation.queue.map(|_| self.clock.unix_seconds());
        let request = if priority {
            self.db
                .record_direct_gate_with_priority(chat, user.id, observation.at, raid, queue_at, true)
                .await
        } else {
            self.db
                .record_direct_gate(chat, user.id, observation.at, raid, queue_at)
                .await
        };
        match (observation.queue, request) {
            (Some(queue), Ok(Some(request))) if priority => queue.wait_for_join(request).await,
            (Some(queue), Ok(Some(request))) => {
                queue.push(request);
                None
            }
            (_, Ok(_)) => None,
            (_, Err(error)) => {
                tracing::warn!(chat_id = chat, user_id = user.id, %error, "could not record direct gate profile lookup");
                None
            }
        }
    }

    fn join_rule_notice_destination(&self, source: i64) -> Option<i64> {
        self.settings.admin_chat_id.filter(|&chat| chat != 0 && chat != source)
    }

    pub(super) async fn send_join_rule_notice(&self, rule: i64, chat: i64, user: i64) -> Result<(), DbError> {
        let Some(destination) = self.join_rule_notice_destination(chat) else {
            return Ok(());
        };
        let Some(notice) = self
            .db
            .claim_join_rule_notice(rule, chat, user, self.clock.unix_seconds())
            .await?
        else {
            return Ok(());
        };
        let text = texts::join_rule_ban_notice(
            notice.rule_id,
            &texts::mention(notice.user, &notice.name),
            notice.chat,
            &notice.rule.label(),
        );
        let markup = InlineKeyboardMarkup {
            inline_keyboard: vec![vec![
                button(
                    texts::JOIN_RULE_UNBAN_BUTTON,
                    ButtonAction::CallbackData(format!("ju:{rule}:{chat}:{user}")),
                ),
                button(
                    texts::JOIN_RULE_BULK_UNBAN_BUTTON,
                    ButtonAction::CallbackData(format!("jb:{rule}")),
                ),
            ]],
        };
        let retry_at = match self.bot.send_message(destination, &text, prompt_options(&markup)).await {
            Ok(_) => None,
            Err(error) => {
                tracing::warn!(id = rule, chat_id = chat, user_id = user, %error, "join rule ban notice delivery failed");
                let delay = i64::try_from(error.retry_after.unwrap_or(1)).unwrap_or(i64::MAX);
                Some(self.clock.unix_seconds().saturating_add(delay))
            }
        };
        self.db.finish_join_rule_notice(&notice, retry_at).await
    }

    pub(super) async fn sweep_join_rule_notices(&self) -> Result<(), DbError> {
        for (rule, chat, user) in self.db.due_join_rule_notices(self.clock.unix_seconds()).await? {
            if let Err(error) = self.send_join_rule_notice(rule, chat, user).await {
                tracing::warn!(id = rule, chat_id = chat, user_id = user, %error, "could not process join rule ban notice");
            }
        }
        Ok(())
    }
}
