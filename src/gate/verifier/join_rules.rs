use std::sync::Arc;

use crate::config::{JoinRulesMode, ModerationMode};
use crate::db::Raid;
use crate::db::join_rules::{JoinSnapshot, LiveJoinRule, LiveJoinRuleState};
use crate::join_rules::derive_traits;
use crate::learner_features::{self, Identity};

use super::{
    ButtonAction, DbError, InlineKeyboardMarkup, ProfileQueue, RaidChat, User, Verifier, button, prompt_options, texts,
};

pub(crate) struct JoinObservation<'a> {
    pub at: i64,
    pub queue: Option<&'a ProfileQueue>,
}

impl Verifier {
    async fn eligible_join_rules(&self, chat: i64, user: i64) -> Result<Arc<[LiveJoinRule]>, DbError> {
        if self.settings.join_rules == JoinRulesMode::Off {
            return Ok(Arc::from([]));
        }
        let rules = self.db.live_join_rules().await?;
        if !rules.is_empty() && self.db.join_rule_exempt(chat, user, self.clock.unix_seconds()).await? {
            return Ok(Arc::from([]));
        }
        Ok(rules)
    }

    pub(super) async fn apply_join_rules(
        &self,
        chat: i64,
        user: &User,
        observation: JoinObservation<'_>,
        raid_chat: &RaidChat,
        raid: &mut Option<Raid>,
    ) -> Option<i64> {
        let rules = self.eligible_join_rules(chat, user.id).await.unwrap_or_else(|error| {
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
        let wait_for_profile = observation.queue.is_some()
            && can_enforce
            && rules
                .iter()
                .any(|rule| active(rule) && rule.rule.needs_profile() && identity_matches(rule))
            && !rules
                .iter()
                .any(|rule| active(rule) && !rule.rule.needs_profile() && identity_matches(rule));
        let profile = self
            .observe_direct_gate(chat, user, observation, raid.is_some(), wait_for_profile)
            .await;
        let mut shadows = Vec::new();
        let mut enforcing = Vec::new();
        for rule in rules.iter() {
            let needs_profile = rule.rule.needs_profile();
            let matches = if needs_profile {
                profile.as_ref().is_some_and(|(snapshot, _)| {
                    rule.rule.matches(&snapshot.traits(user.id, rule.rule.cutoff)) == Some(true)
                })
            } else {
                identity_matches(rule)
            };
            if matches {
                let timely = !needs_profile || profile.as_ref().is_some_and(|(_, timely)| *timely);
                if active(rule) && timely {
                    enforcing.push(rule.id);
                } else {
                    shadows.push(rule.id);
                }
            }
        }
        let now = self.clock.unix_seconds();
        if let Err(error) = self.db.record_join_rule_hits(shadows, chat, user.id, now).await {
            tracing::warn!(chat_id = chat, user_id = user.id, %error, "could not record join rule shadow hits");
        }
        for id in enforcing {
            // Ticket #11 adds the holdout, spike breaker and temporary bulk-unban exemption here.
            match self
                .db
                .join_rule_active(id, chat, user.id, self.clock.unix_seconds())
                .await
            {
                Ok(true) => {}
                Ok(false) => continue,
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
            let _joins = raid_chat.joins.lock().await;
            if let Err(error) = self.attach_new_raid(raid, chat, user.id).await {
                tracing::warn!(id, chat_id = chat, user_id = user.id, %error, "could not attach join rule ban to raid");
            }
            let result = self
                .db
                .record_join_rule_ban(
                    id,
                    chat,
                    user,
                    self.clock.unix_seconds(),
                    raid.as_ref().map(|raid| raid.id),
                    self.join_rule_notice_destination(chat).is_some(),
                )
                .await;
            if let Err(error) = result {
                tracing::error!(id, chat_id = chat, user_id = user.id, %error, "could not record accepted join rule ban");
            }
            return Some(id);
        }
        None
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
            inline_keyboard: vec![vec![button(
                texts::JOIN_RULE_UNBAN_BUTTON,
                ButtonAction::CallbackData(format!("ju:{rule}:{chat}:{user}")),
            )]],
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
