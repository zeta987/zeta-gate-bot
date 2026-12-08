use std::sync::Arc;

use crate::config::{JoinRulesMode, ModerationMode};
use crate::db::join_rules::{
    JoinRuleBan, JoinRuleBanSource, JoinSnapshot, LiveJoinRule, LiveJoinRuleState, PendingJoinRuleBan,
};
use crate::db::{PermissionAction, PermissionActionResult, Raid};
use crate::join_rules::{derive_traits, is_holdout};
use crate::learner::Trigger;
use crate::learner_features::{self, Identity};
use crate::tg::TgError;
use tokio::sync::mpsc;

use super::{
    ButtonAction, DbError, InlineKeyboardMarkup, ProfileQueue, User, Verifier, button, prompt_options, texts, user_name,
};

const PENDING_RETRY_SECONDS: i64 = 60;

#[derive(Clone, Copy)]
pub(crate) struct JoinObservation<'a> {
    pub at: i64,
    pub queue: Option<&'a ProfileQueue>,
    pub learner: Option<&'a mpsc::Sender<Trigger>>,
}

pub(super) enum JoinRuleOutcome {
    Continue,
    Banned(i64),
    RolledBack,
    RollbackFailed(i64),
    Unknown,
}

pub(super) struct JoinRuleGate<'a> {
    pub sid: &'a str,
    pub wait_for_profile: bool,
    pub restricted: &'a mut Option<Result<bool, TgError>>,
    pub restore: Option<&'a str>,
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

    fn join_rule_enforcement_destination(&self, chat: i64) -> Option<i64> {
        self.join_rule_notice_destination(chat).filter(|_| {
            self.settings.chat_allowed(chat)
                && self.settings.join_rule_learning()
                && self.settings.join_rules == JoinRulesMode::Auto
                && matches!(
                    self.settings.moderation_mode_for(chat),
                    ModerationMode::Enforce | ModerationMode::Confirmed
                )
        })
    }

    fn join_rule_enforcement_admin(&self, chat: i64, observation: JoinObservation<'_>) -> Option<i64> {
        self.join_rule_enforcement_destination(chat)
            .filter(|_| observation.learner.is_some_and(|sender| !sender.is_closed()))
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
        gate: JoinRuleGate<'_>,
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
        let wait_for_profile = gate.wait_for_profile && self.join_rule_enforcement_admin(chat, observation).is_some();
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
                .select_join_rule_ban(key, &matching, gate.sid, chat, user.id, observed_at)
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
            if gate.restricted.is_none() {
                // A lost ban response can leave a present member without a gate session.
                let result = self
                    .bot
                    .restrict_chat_member(chat, user.id, &super::NO_PERMISSIONS, None)
                    .await;
                if !matches!(result, Ok(true)) {
                    tracing::warn!(
                        id,
                        chat_id = chat,
                        user_id = user.id,
                        ?result,
                        "could not mute joiner before rule ban"
                    );
                    return JoinRuleOutcome::Continue;
                }
                *gate.restricted = Some(result);
            }
            let intent = match self
                .db
                .begin_join_rule_ban(
                    &selection,
                    chat,
                    user.id,
                    self.clock.unix_seconds(),
                    observation.at,
                    gate.restore,
                )
                .await
            {
                Ok(Some(intent)) => intent,
                Ok(None) => {
                    return match self.db.has_pending_join_rule_ban(chat, user.id).await {
                        Ok(false) => JoinRuleOutcome::Continue,
                        Ok(true) | Err(_) => JoinRuleOutcome::Unknown,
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
                    return self.refused_join_rule_ban(intent, JoinRuleOutcome::Continue).await;
                }
                Err(error) => {
                    tracing::warn!(id, chat_id = chat, user_id = user.id, %error, "join rule ban failed");
                    if !ambiguous_ban_error(&error) {
                        return self.refused_join_rule_ban(intent, JoinRuleOutcome::Continue).await;
                    }
                    match self.pending_join_rule_ban_status(intent).await {
                        Ok(Some(true)) => {}
                        Ok(Some(false)) => {
                            return self.refused_join_rule_ban(intent, JoinRuleOutcome::Continue).await;
                        }
                        Ok(None) | Err(_) => return JoinRuleOutcome::Unknown,
                    }
                }
            }
            // A raid can open while the profile or Telegram response is pending. Settlement
            // is still held by the join handler, so an active raid cannot close mid-accounting.
            let applied_at = self.clock.unix_seconds().max(intent.banned_at);
            let result = {
                let raid_chat = self.raid_chat(chat);
                let _joins = raid_chat.joins.lock().await;
                if let Err(error) = self.attach_new_raid(raid, chat, user.id).await {
                    tracing::warn!(id, chat_id = chat, user_id = user.id, %error, "could not attach join rule ban to raid");
                }
                let record = || {
                    self.db.record_join_rule_ban(
                        &selection,
                        intent,
                        user,
                        applied_at,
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
                        Ok(true) => self.refused_join_rule_ban(intent, JoinRuleOutcome::RolledBack).await,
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
                            if ambiguous_ban_error(&error) {
                                JoinRuleOutcome::Unknown
                            } else {
                                JoinRuleOutcome::RollbackFailed(id)
                            }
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

    async fn refused_join_rule_ban(&self, ban: JoinRuleBan, outcome: JoinRuleOutcome) -> JoinRuleOutcome {
        if let Err(error) = self.db.discard_pending_join_rule_ban(ban).await {
            tracing::warn!(rule_id = ban.rule_id, chat_id = ban.chat, user_id = ban.user, %error,
                "could not clear pending join rule ban");
            return JoinRuleOutcome::Unknown;
        }
        outcome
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
        before_rate_limited_reban: Option<&PendingJoinRuleBan>,
    ) -> Result<(), DbError> {
        let retry_at = self
            .clock
            .unix_seconds()
            .saturating_add(delay.max(PENDING_RETRY_SECONDS));
        let exhausted = self
            .db
            .retry_pending_join_rule_ban(ban, retry_at, before_rate_limited_reban)
            .await?;
        tracing::warn!(rule_id = ban.rule_id, chat_id = ban.chat, user_id = ban.user, %reason, exhausted,
            "pending join rule ban could not be reconciled");
        if exhausted && let Some(destination) = self.join_rule_notice_destination(ban.chat) {
            let text = texts::join_rule_recovery_exhausted(ban.rule_id, ban.chat, ban.user);
            let markup = InlineKeyboardMarkup {
                inline_keyboard: vec![vec![button(
                    texts::JOIN_RULE_UNBAN_BUTTON,
                    ButtonAction::CallbackData(format!("ju:{}:{}:{}", ban.rule_id, ban.chat, ban.user)),
                )]],
            };
            super::safe(
                self.bot.send_message(destination, &text, prompt_options(&markup)),
                "alert pending join ban",
            )
            .await;
        }
        Ok(())
    }

    async fn record_recovered_join_rule_ban(&self, pending: &PendingJoinRuleBan, user: &User) -> Result<(), DbError> {
        let ban = pending.ban;
        let reason = self
            .db
            .recover_pending_join_rule_ban(
                pending,
                user,
                self.clock.unix_seconds(),
                self.settings.join_rule_raid_ban_ceiling,
                self.join_rule_notice_destination(ban.chat).is_some(),
            )
            .await?;
        if let Some(reason) = reason {
            self.announce_join_rule_suspensions(&[ban.rule_id], &reason).await;
        }
        Ok(())
    }

    async fn recover_present_joiner(
        &self,
        pending: &PendingJoinRuleBan,
        member: &crate::tg::types::ChatMember,
    ) -> Result<(), DbError> {
        let ban = pending.ban;
        let now = self.clock.unix_seconds();
        if pending.reban_at.is_none()
            && let Some(admin) = self.join_rule_enforcement_destination(ban.chat)
            && !self
                .db
                .filter_active_join_rules(vec![ban.rule_id], ban.chat, ban.user, now)
                .await?
                .is_empty()
            && !is_holdout(&self.db.join_rule_holdout_key(admin, now).await?, ban.chat, ban.user)
        {
            if let Some(reason) = self
                .db
                .check_raid_ban_ceiling(ban.rule_id, ban.chat, now, self.settings.join_rule_raid_ban_ceiling)
                .await?
            {
                self.announce_join_rule_suspensions(&[ban.rule_id], &reason).await;
            } else if let Some(claimed) = self.db.claim_pending_rule_reban(ban, now).await? {
                // The durable claim prevents a second Telegram write after a lost response or a restart.
                match self.bot.ban_chat_member(ban.chat, ban.user, None).await {
                    Ok(true) => return self.record_recovered_join_rule_ban(&claimed, &member.user).await,
                    Ok(false) => {}
                    Err(error) if (400..500).contains(&error.code) && error.code != 429 => {}
                    Err(error) => {
                        // A 429 did not apply the ban, so a later sweep may safely try again.
                        let before_rate_limited_reban = (error.code == 429).then_some(pending);
                        return self
                            .defer_pending_ban(ban, retry_delay_from_telegram(&error), error, before_rate_limited_reban)
                            .await;
                    }
                }
            } else {
                return Ok(());
            }
        }
        self.db.discard_pending_join_rule_ban(ban).await?;
        if let Some(destination) = self.join_rule_notice_destination(ban.chat) {
            let mention = texts::mention(ban.user, &user_name(&member.user));
            let text = texts::join_rule_recovery_dismissed(
                ban.rule_id,
                ban.chat,
                &mention,
                super::is_verification_mute(member),
            );
            super::safe(
                self.bot.send_message(destination, &text, Default::default()),
                "alert unresolved joiner",
            )
            .await;
        }
        Ok(())
    }

    pub(super) async fn apply_join_rule_restore(
        &self,
        action: &PermissionAction,
        now: i64,
    ) -> Result<PermissionActionResult, DbError> {
        use PermissionActionResult::{Cancelled, Deferred, Retry, Succeeded};
        if self
            .db
            .has_pending_join_rule_ban(action.chat_id, action.user_id)
            .await?
            || self.db.active_session(action.chat_id, action.user_id).await?.is_some()
        {
            return Ok(Cancelled);
        }
        let retry = || Retry {
            due_at: self
                .clock
                .unix_seconds()
                .saturating_add(super::retry_delay(action.attempts).unwrap_or(3_600)),
        };
        let member = match self.bot.get_chat_member(action.chat_id, action.user_id).await {
            Ok(member) if member.user.id == action.user_id => member,
            _ => return Ok(retry()),
        };
        if !member.is_member || !super::is_verification_mute(&member) {
            return Ok(Cancelled);
        }
        if let Some((due_at, _)) = self.db.moderation_mute(action.chat_id, action.user_id).await?
            && due_at > now
        {
            return Ok(Deferred { due_at });
        }
        let (permissions, until) =
            super::restriction_after(Some(&action.payload), now).unwrap_or((super::ALL_PERMISSIONS, None));
        if let Some(due_at) = until.filter(|at| (1..super::TELEGRAM_MIN_UNTIL_SECS).contains(&at.saturating_sub(now))) {
            return Ok(Deferred { due_at });
        }
        Ok(
            match self
                .bot
                .restrict_chat_member(action.chat_id, action.user_id, &permissions, until)
                .await
            {
                Ok(true) => Succeeded,
                Ok(false) | Err(_) => retry(),
            },
        )
    }

    pub(super) async fn sweep_pending_join_rule_bans(&self) -> Result<(), DbError> {
        for pending in self.db.due_pending_join_rule_bans(self.clock.unix_seconds()).await? {
            let ban = pending.ban;
            let Some(_member) = self.try_user_lock(ban.chat, ban.user) else {
                continue;
            };
            let raid_chat = self.raid_chat(ban.chat);
            let _settlement = raid_chat.settlement.read().await;
            let _rule = self.join_rule_ban_lock(ban.rule_id).await;
            if self.db.join_rule_ban_source(ban).await? != JoinRuleBanSource::Pending {
                self.db.discard_pending_join_rule_ban(ban).await?;
                continue;
            }
            let member = match self.bot.get_chat_member(ban.chat, ban.user).await {
                Ok(member) if member.user.id == ban.user => member,
                Ok(_) => {
                    self.defer_pending_ban(ban, 0, "Telegram returned a different member", None)
                        .await?;
                    continue;
                }
                Err(error) => {
                    self.defer_pending_ban(ban, retry_delay_from_telegram(&error), error, None)
                        .await?;
                    continue;
                }
            };
            let result = match member.status.as_str() {
                "kicked" if member.until_date == Some(0) => {
                    self.record_recovered_join_rule_ban(&pending, &member.user).await
                }
                "kicked" if member.until_date.is_none() => {
                    self.defer_pending_ban(ban, 0, "Telegram omitted the ban expiry", None)
                        .await
                }
                "member" => self.recover_present_joiner(&pending, &member).await,
                "restricted" if member.is_member => self.recover_present_joiner(&pending, &member).await,
                _ => self.db.discard_pending_join_rule_ban(ban).await,
            };
            if let Err(error) = result {
                self.defer_pending_ban(ban, 0, error, None).await?;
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

fn ambiguous_ban_error(error: &TgError) -> bool {
    error.code == 0 || (500..600).contains(&error.code)
}

fn retry_delay_from_telegram(error: &TgError) -> i64 {
    error
        .retry_after
        .and_then(|seconds| i64::try_from(seconds).ok())
        .unwrap_or(0)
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
