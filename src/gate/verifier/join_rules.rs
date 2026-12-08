use std::sync::Arc;

use crate::config::{JoinRulesMode, ModerationMode};
use crate::db::Raid;
use crate::db::join_rules::{JoinRuleBan, JoinRuleBanSource, JoinSnapshot, LiveJoinRule, LiveJoinRuleState};
use crate::join_rules::{derive_traits, is_holdout};
use crate::learner::Trigger;
use crate::learner_features::{self, Identity};
use crate::tg::TgError;
use tokio::sync::mpsc;

use super::{
    ButtonAction, DbError, InlineKeyboardMarkup, ProfileQueue, User, Verifier, button, prompt_options, texts, user_name,
};

const RECOVERED_NOTICE_MAX_AGE: i64 = 300;
const PENDING_RETRY_SECONDS: i64 = 60;

#[derive(Clone, Copy)]
pub(crate) struct JoinObservation<'a> {
    pub at: i64,
    pub queue: Option<&'a ProfileQueue>,
    pub learner: Option<&'a mpsc::Sender<Trigger>>,
}

pub(super) enum JoinRuleOutcome {
    Continue,
    Pending,
    Banned(i64),
    RolledBack,
    RollbackFailed(i64),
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

    fn join_rule_enforcement_admin(&self, chat: i64, observation: JoinObservation<'_>) -> Option<i64> {
        self.join_rule_notice_destination(chat).filter(|_| {
            observation.learner.is_some_and(|sender| !sender.is_closed())
                && self.settings.join_rule_learning()
                && self.settings.join_rules == JoinRulesMode::Auto
                && matches!(
                    self.settings.moderation_mode_for(chat),
                    ModerationMode::Enforce | ModerationMode::Confirmed
                )
        })
    }

    pub(super) async fn waits_for_join_rule_profile(
        &self,
        chat: i64,
        user: &User,
        observation: JoinObservation<'_>,
    ) -> Result<bool, DbError> {
        let Some(admin_chat) = self.join_rule_enforcement_admin(chat, observation) else {
            return Ok(false);
        };
        if observation.queue.is_none() || !user.raw.is_object() || !learner_features::enabled(&self.settings, chat) {
            return Ok(false);
        }
        let rules = self.eligible_join_rules(chat, user.id, observation.at).await?;
        let identity = Identity::from(user).join_snapshot();
        let candidates: Vec<_> = rules
            .iter()
            .filter(|rule| {
                rule.state == LiveJoinRuleState::Active
                    && rule
                        .rule
                        .identity_matches(&derive_traits(identity, None, user.id, rule.rule.cutoff))
            })
            .collect();
        if !candidates.iter().any(|rule| rule.rule.needs_profile()) {
            return Ok(false);
        }
        let active = self
            .db
            .filter_active_join_rules(
                candidates.iter().map(|rule| rule.id).collect(),
                chat,
                user.id,
                observation.at,
            )
            .await?;
        if self.join_rule_enforcement_admin(chat, observation).is_none()
            || !candidates
                .iter()
                .any(|rule| rule.rule.needs_profile() && active.contains(&rule.id))
        {
            return Ok(false);
        }
        if candidates
            .iter()
            .any(|rule| !rule.rule.needs_profile() && active.contains(&rule.id))
        {
            let key = self.db.join_rule_holdout_key(admin_chat, observation.at).await?;
            return Ok(is_holdout(&key, chat, user.id));
        }
        Ok(true)
    }

    pub(super) async fn apply_join_rules(
        &self,
        chat: i64,
        user: &User,
        observation: JoinObservation<'_>,
        sid: &str,
        wait_for_profile: bool,
        raid: &mut Option<Raid>,
    ) -> JoinRuleOutcome {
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
            return JoinRuleOutcome::Continue;
        }
        let identity = Identity::from(user).join_snapshot();
        let identity_matches = |rule: &LiveJoinRule| {
            rule.rule
                .identity_matches(&derive_traits(identity, None, user.id, rule.rule.cutoff))
        };
        let wait_for_profile = wait_for_profile && self.join_rule_enforcement_admin(chat, observation).is_some();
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
                return JoinRuleOutcome::Continue;
            }
        };
        let admin_chat = self.join_rule_enforcement_admin(chat, observation);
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
                if admin_chat.is_some() && timely && rule.state == LiveJoinRuleState::Active {
                    matching.push(rule.id);
                } else {
                    shadows.push(rule.id);
                }
            }
        }
        self.record_join_rule_shadows(shadows, chat, user.id, observation.at)
            .await;
        let Some(admin_chat) = admin_chat.filter(|_| !matching.is_empty()) else {
            return JoinRuleOutcome::Continue;
        };
        let key = match self.db.join_rule_holdout_key(admin_chat, observation.at).await {
            Ok(key) => key,
            Err(error) => {
                tracing::warn!(%error, "could not load the join rule holdout key");
                self.record_join_rule_shadows(matching, chat, user.id, observation.at)
                    .await;
                return JoinRuleOutcome::Continue;
            }
        };
        // Keep sibling evidence at the join, even if the event clock leads the bot's clock.
        let observed_at = observation.at.min(self.clock.unix_seconds());
        let select = || {
            self.db
                .select_join_rule_ban(key, &matching, sid, chat, user.id, observed_at)
        };
        let mut selected = match select().await {
            Ok(id) => id,
            Err(error) => {
                tracing::warn!(chat_id = chat, user_id = user.id, %error, "could not select an active join rule");
                return JoinRuleOutcome::Continue;
            }
        };
        while let Some(candidate) = selected {
            let id = candidate.rule_id;
            let ban_guard = self.join_rule_ban_lock(id).await;
            let selection = match select().await {
                Ok(Some(rule)) if rule.rule_id == id => rule,
                Ok(current) => {
                    selected = current;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(id, chat_id = chat, user_id = user.id, %error, "could not recheck active join rule");
                    return JoinRuleOutcome::Continue;
                }
            };
            if self.join_rule_enforcement_admin(chat, observation).is_none() {
                self.record_join_rule_shadows(matching, chat, user.id, observation.at)
                    .await;
                return JoinRuleOutcome::Continue;
            }
            match self
                .db
                .check_raid_ban_ceiling(
                    id,
                    chat,
                    self.clock.unix_seconds(),
                    self.settings.join_rule_raid_ban_ceiling,
                )
                .await
            {
                Ok(Some(reason)) => {
                    drop(ban_guard);
                    self.announce_join_rule_suspensions(&[id], &reason).await;
                    return JoinRuleOutcome::Continue;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(id, chat_id = chat, %error, "could not check raid rule ban ceiling");
                    return JoinRuleOutcome::Continue;
                }
            }
            let intent = match self
                .db
                .begin_join_rule_ban(&selection, chat, user.id, self.clock.unix_seconds())
                .await
            {
                Ok(Some(intent)) => intent,
                Ok(None) => {
                    return if matches!(self.db.has_pending_join_rule_ban(chat, user.id).await, Ok(true)) {
                        JoinRuleOutcome::Pending
                    } else {
                        JoinRuleOutcome::Continue
                    };
                }
                Err(error) => {
                    tracing::warn!(id, chat_id = chat, %error, "could not record pending join rule ban");
                    return JoinRuleOutcome::Continue;
                }
            };
            match self.bot.ban_chat_member(chat, user.id, None).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!(id, chat_id = chat, user_id = user.id, "Telegram declined join rule ban");
                    self.discard_pending_ban(intent).await;
                    return JoinRuleOutcome::Continue;
                }
                Err(error) => {
                    tracing::warn!(id, chat_id = chat, user_id = user.id, %error, "join rule ban failed");
                    if (400..500).contains(&error.code) && error.code != 429 {
                        self.discard_pending_ban(intent).await;
                        return JoinRuleOutcome::Continue;
                    }
                    match self.pending_join_rule_ban_status(intent).await {
                        Ok(Some(true)) => {}
                        Ok(Some(false)) => {
                            self.discard_pending_ban(intent).await;
                            return JoinRuleOutcome::Continue;
                        }
                        Ok(None) | Err(_) => return JoinRuleOutcome::Pending,
                    }
                }
            }
            // A raid can open while the profile or Telegram response is pending. Settlement
            // is still held by the join handler, so an active raid cannot close mid-accounting.
            let banned_at = self.clock.unix_seconds().max(intent.banned_at);
            let result = {
                let raid_chat = self.raid_chat(chat);
                let _joins = raid_chat.joins.lock().await;
                if let Err(error) = self.attach_new_raid(raid, chat, user.id).await {
                    tracing::warn!(id, chat_id = chat, user_id = user.id, %error, "could not attach join rule ban to raid");
                }
                let record = || {
                    self.db.record_join_rule_ban(
                        &selection,
                        chat,
                        user,
                        banned_at,
                        self.settings.join_rule_raid_ban_ceiling,
                        self.join_rule_notice_destination(chat).is_some(),
                    )
                };
                let mut result = record().await;
                for _ in 0..3 {
                    if result.is_ok() {
                        break;
                    }
                    result = record().await;
                }
                result
            };
            let reason = match result {
                Ok(reason) => reason,
                Err(error) => {
                    tracing::error!(id, chat_id = chat, user_id = user.id, %error, "could not record accepted join rule ban after retries");
                    return match self.bot.unban_chat_member(chat, user.id, true).await {
                        Ok(true) => {
                            self.discard_pending_ban(intent).await;
                            JoinRuleOutcome::RolledBack
                        }
                        Ok(false) => {
                            tracing::error!(
                                id,
                                chat_id = chat,
                                user_id = user.id,
                                "Telegram declined join rule ban rollback"
                            );
                            JoinRuleOutcome::RollbackFailed(id)
                        }
                        Err(error) => {
                            tracing::error!(id, chat_id = chat, user_id = user.id, %error, "join rule ban rollback failed");
                            JoinRuleOutcome::RollbackFailed(id)
                        }
                    };
                }
            };
            drop(ban_guard);
            if let Some(reason) = reason {
                self.announce_join_rule_suspensions(&[id], &reason).await;
            }
            return JoinRuleOutcome::Banned(id);
        }
        JoinRuleOutcome::Continue
    }

    async fn discard_pending_ban(&self, ban: JoinRuleBan) {
        if let Err(error) = self.db.discard_pending_join_rule_ban(ban).await {
            tracing::warn!(rule_id = ban.rule_id, chat_id = ban.chat, user_id = ban.user, %error,
                "could not clear pending join rule ban");
        }
    }

    pub(crate) async fn pending_join_rule_ban_status(&self, ban: JoinRuleBan) -> Result<Option<bool>, TgError> {
        let member = self.bot.get_chat_member(ban.chat, ban.user).await?;
        Ok(pending_ban_status(&member, ban.user))
    }

    async fn defer_pending_ban(
        &self,
        ban: JoinRuleBan,
        delay: i64,
        reason: impl std::fmt::Display,
    ) -> Result<(), DbError> {
        let retry_at = self
            .clock
            .unix_seconds()
            .saturating_add(delay.max(PENDING_RETRY_SECONDS));
        let exhausted = self.db.retry_pending_join_rule_ban(ban, retry_at).await?;
        tracing::warn!(rule_id = ban.rule_id, chat_id = ban.chat, user_id = ban.user, %reason, exhausted,
            "pending join rule ban could not be reconciled");
        Ok(())
    }

    pub(super) async fn sweep_pending_join_rule_bans(&self) -> Result<(), DbError> {
        for pending in self.db.due_pending_join_rule_bans(self.clock.unix_seconds()).await? {
            let ban = pending.ban;
            let Some(_member) = self.try_user_lock(ban.chat, ban.user) else {
                continue;
            };
            let _rule = self.join_rule_ban_lock(ban.rule_id).await;
            if self.db.join_rule_ban_source(ban).await? != JoinRuleBanSource::Pending {
                self.db.discard_pending_join_rule_ban(ban).await?;
                continue;
            }
            let member = match self.bot.get_chat_member(ban.chat, ban.user).await {
                Ok(member) => member,
                Err(error) => {
                    let delay = error
                        .retry_after
                        .and_then(|seconds| i64::try_from(seconds).ok())
                        .unwrap_or(0);
                    self.defer_pending_ban(ban, delay, error).await?;
                    continue;
                }
            };
            match pending_ban_status(&member, ban.user) {
                Some(false) => self.db.discard_pending_join_rule_ban(ban).await?,
                None => {
                    self.defer_pending_ban(ban, 0, "unrecognized Telegram membership")
                        .await?
                }
                Some(true) => {
                    let now = self.clock.unix_seconds();
                    let has_notice = self.join_rule_notice_destination(ban.chat).is_some()
                        && now.saturating_sub(ban.banned_at) <= RECOVERED_NOTICE_MAX_AGE;
                    match self
                        .db
                        .recover_pending_join_rule_ban(
                            &pending,
                            &member.user,
                            now,
                            self.settings.join_rule_raid_ban_ceiling,
                            has_notice,
                        )
                        .await
                    {
                        Ok((reason, prompts)) => {
                            for prompt in prompts {
                                super::safe(
                                    self.bot.delete_message(ban.chat, prompt),
                                    "delete reconciled ban prompt",
                                )
                                .await;
                            }
                            if let Some(reason) = reason {
                                self.announce_join_rule_suspensions(&[ban.rule_id], &reason).await;
                            }
                        }
                        Err(error) => self.defer_pending_ban(ban, 0, error).await?,
                    }
                }
            }
        }
        Ok(())
    }

    async fn record_join_rule_shadows(&self, ids: Vec<i64>, chat: i64, user: i64, at: i64) {
        if let Err(error) = self.db.record_join_rule_hits(ids, chat, user, at).await {
            tracing::warn!(chat_id = chat, user_id = user, %error, "could not record join rule shadow hits");
        }
    }

    pub(super) async fn handle_join_rules_after_pass(&self, affected: &[i64], human: bool) {
        if human {
            self.announce_join_rule_suspensions(affected, texts::JOIN_RULE_LEGIT_REASON)
                .await;
        } else {
            self.announce_holdout_change(affected, texts::join_rule_holdout_review)
                .await;
        }
    }

    pub(super) async fn announce_holdout_change(&self, ids: &[i64], notice: impl Fn(i64) -> String) {
        if let Some(chat) = self.settings.admin_chat_id.filter(|&chat| chat != 0) {
            for &id in ids {
                if let Err(error) = self.bot.send_message(chat, &notice(id), Default::default()).await {
                    tracing::warn!(id, chat_id = chat, %error, "could not announce holdout review change");
                }
            }
        }
    }

    pub(super) async fn sweep_join_rule_holdout_reviews(&self) -> Result<(), DbError> {
        let changes = self
            .db
            .advance_holdout_reviews(self.settings.clone(), self.clock.unix_seconds())
            .await?;
        self.announce_holdout_change(&changes.resumed, texts::join_rule_holdout_resumed)
            .await;
        self.announce_holdout_change(&changes.suspended, |id| {
            texts::join_rule_suspended(id, texts::JOIN_RULE_HOLDOUT_REASON)
        })
        .await;
        Ok(())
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

    pub(super) async fn send_join_rule_rollback_alert(&self, rule: i64, chat: i64, user: &User) {
        if let Some(destination) = self.join_rule_notice_destination(chat) {
            let mention = texts::mention(user.id, &user_name(user));
            let text = texts::join_rule_rollback_failed(rule, chat, &mention, user.id);
            if let Err(error) = self.bot.send_message(destination, &text, Default::default()).await {
                tracing::warn!(rule, chat_id = chat, user_id = user.id, %error, "join rule rollback alert failed");
            }
        }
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

fn pending_ban_status(member: &crate::tg::types::ChatMember, user: i64) -> Option<bool> {
    if member.user.id != user {
        return None;
    }
    match member.status.as_str() {
        "kicked" => member.until_date.map(|until| until == 0),
        "creator" | "administrator" | "member" | "restricted" | "left" => Some(false),
        _ => None,
    }
}
