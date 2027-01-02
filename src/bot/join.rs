use std::collections::HashMap;
use std::time::Duration;

use tokio::time::Instant;

use crate::config::ModerationMode;
use crate::db::DbError;
use crate::db::join_rules::NativeHoldoutRelease;
use crate::db::registry::RegistrySignal;
use crate::gate::verifier::{DirectJoin, JoinObservation, ProfileChecks, normalize_language_code};
use crate::learner_features::{self, Event};
use crate::tg::types::{CallbackQuery, ChatJoinRequest, ChatMember, ChatMemberUpdated, Message, SendMessageOptions};

use super::dispatch::{Dispatcher, HandlerResult, is_group};
use super::{targets, texts};

const JOIN_SIGNAL_WINDOW_SECS: i64 = 5;
// First-seen uses the bot clock while the service message carries Telegram's date, so allow for skew.
const LONG_STANDING_MARGIN_SECS: i64 = 300;
const JOIN_ORIGIN_TTL: Duration = Duration::from_secs(86_400);
const MAX_JOIN_ORIGINS: usize = 50_000;

#[derive(Clone, Copy)]
pub(super) enum JoinSignal {
    ChatMember(Option<i64>),
    ServiceMessage,
}

#[derive(Clone)]
enum JoinOrigin {
    Service(i64, Option<String>),
    Native,
}

#[derive(Default)]
pub(super) struct JoinOrigins {
    members: HashMap<(i64, i64), (JoinOrigin, Instant)>,
}

impl JoinOrigins {
    fn remember(&mut self, key: (i64, i64), origin: JoinOrigin) {
        if self.members.len() >= MAX_JOIN_ORIGINS && !self.members.contains_key(&key) {
            self.members.retain(|_, (_, at)| at.elapsed() < JOIN_ORIGIN_TTL);
            if self.members.len() >= MAX_JOIN_ORIGINS {
                self.members.clear();
            }
        }
        self.members.insert(key, (origin, Instant::now()));
    }

    fn observe_native(&mut self, key: (i64, i64)) -> Option<JoinOrigin> {
        let previous = self
            .members
            .get(&key)
            .filter(|(_, at)| at.elapsed() < JOIN_ORIGIN_TTL)
            .map(|(origin, _)| origin.clone());
        // A service marker outlives its native twin so a redelivered twin is skipped too; a leave clears it.
        if let Some(JoinOrigin::Service(at, _)) = &previous {
            self.remember(key, JoinOrigin::Service(*at, None));
        } else {
            self.remember(key, JoinOrigin::Native);
        }
        previous
    }
}

fn same_join_date(first: i64, second: i64) -> bool {
    first.abs_diff(second) <= JOIN_SIGNAL_WINDOW_SECS as u64
}

pub(super) fn membership(member: &ChatMember) -> Option<bool> {
    match member.status.as_str() {
        "member" | "administrator" | "creator" => Some(true),
        "restricted" => Some(member.is_member),
        "left" | "kicked" => Some(false),
        _ => None,
    }
}

pub fn missing_rights(member: &ChatMember) -> Vec<&'static str> {
    texts::RIGHT_NAMES
        .iter()
        .filter_map(|&(right, label)| {
            let has_right = match right {
                "can_restrict_members" => member.can_restrict_members,
                "can_delete_messages" => member.can_delete_messages,
                "can_invite_users" => member.can_invite_users,
                _ => false,
            };
            (!has_right).then_some(label)
        })
        .collect()
}

impl Dispatcher {
    pub(super) async fn on_service_joins(&self, message: &Message) -> HandlerResult {
        if message.chat.kind != "supergroup" || !self.settings.chat_allowed(message.chat.id) {
            return Ok(());
        }
        for user in &message.new_chat_members {
            let event = ChatMemberUpdated {
                chat: message.chat.clone(),
                from: message.from.clone().unwrap_or_default(),
                date: message.date,
                old_chat_member: ChatMember {
                    user: user.clone(),
                    status: "left".into(),
                    ..ChatMember::default()
                },
                new_chat_member: ChatMember {
                    user: user.clone(),
                    status: "member".into(),
                    ..ChatMember::default()
                },
                ..ChatMemberUpdated::default()
            };
            self.on_chat_member(event, JoinSignal::ServiceMessage).await?;
        }
        Ok(())
    }

    // The caller holds the member lock through the live check and the join decision.
    async fn skip_service_join(&self, event: &ChatMemberUpdated) -> Result<bool, DbError> {
        let chat_id = event.chat.id;
        let user_id = event.new_chat_member.user.id;
        // Bots and members added by an admin never get a gate; the chat_member update alone handles them.
        if event.new_chat_member.user.is_bot
            || (event.from.id > 0 && event.from.id != user_id && self.verifier.is_admin(chat_id, event.from.id).await)
        {
            return Ok(true);
        }
        let since = event.date.saturating_sub(JOIN_SIGNAL_WINDOW_SECS);
        if let Some(member) = self.db.get_member(chat_id, user_id).await? {
            match member.source.as_deref() {
                Some("join") if member.joined_at.is_some_and(|at| at >= since) => return Ok(true),
                Some("seen")
                    if self
                        .db
                        .member_meta(chat_id, user_id)
                        .await?
                        .first_seen
                        .is_some_and(|at| at < event.date.saturating_sub(LONG_STANDING_MARGIN_SECS)) =>
                {
                    return Ok(true);
                }
                _ => {}
            }
        }
        Ok(self
            .db
            .active_session(chat_id, user_id)
            .await?
            .is_some_and(|s| s.kind == "direct")
            || self
                .db
                .has_join_request_for_episode(chat_id, user_id, JOIN_SIGNAL_WINDOW_SECS)
                .await?)
    }

    pub(super) async fn on_chat_member(&self, mut event: ChatMemberUpdated, signal: JoinSignal) -> HandlerResult {
        let chat = &event.chat;
        let user_id = event.new_chat_member.user.id;
        if !is_group(chat) || !self.settings.chat_allowed(chat.id) || chat.id == 0 || user_id <= 0 {
            return Ok(());
        }
        let _guard = self.verifier.user_lock(chat.id, user_id).await;
        let (from_service_message, update_id) = match signal {
            JoinSignal::ChatMember(update_id) => (false, update_id),
            JoinSignal::ServiceMessage => (true, None),
        };
        let mut verified_signal = true;
        if from_service_message {
            if self.skip_service_join(&event).await? {
                return Ok(());
            }
            match self.bot.get_chat_member(chat.id, user_id).await {
                Ok(mut live)
                    if live.user.id == user_id
                        && (live.status == "member" || (live.status == "restricted" && live.is_member)) =>
                {
                    live.user.is_bot |= event.new_chat_member.user.is_bot;
                    event.new_chat_member = live;
                }
                Ok(_) => return Ok(()),
                // Keep the synthetic member if Telegram cannot confirm the live status.
                Err(_) => verified_signal = false,
            }
        }
        let new = &event.new_chat_member;
        let user = &new.user;
        let was_admin = matches!(event.old_chat_member.status.as_str(), "creator" | "administrator");
        let (Some(was_in), Some(now_in)) = (membership(&event.old_chat_member), membership(new)) else {
            return Ok(());
        };
        let member_changed =
            was_in != now_in || crate::gate::permissions::permission_changed(&event.old_chat_member, new);
        let judge = self
            .moderation
            .judge
            .as_deref()
            .filter(|_| self.settings.llm_bio_enabled_for(chat.id));
        let bio = judge.is_some()
            || self.settings.bio_denylist_enabled_for(chat.id)
            || self.settings.llm_bio_enabled_for(chat.id) && self.settings.llm_ban_enabled_for(chat.id)
            || chat.kind == "supergroup"
                && !user.is_bot
                && member_changed
                && (crate::teaching::has_bio_rules(&self.db, &self.settings, chat.id).await
                    || crate::status::enabled(&self.db, &self.settings, chat.id, self.clock.unix_seconds())
                        .await
                        .unwrap_or(false));

        let direct = verified_signal
            && event.date > 0
            && !event.via_join_request
            && event.raw.get("via_join_request").is_none_or(|value| value == false)
            && new.status == "member"
            && event.old_chat_member.user.id == user.id
            && event.from.id == user.id
            && !user.is_bot
            && !event.from.is_bot
            && event.from.raw["is_bot"] == false
            && user.raw["is_bot"] == false;
        let (promo, wait_for_avatar) =
            if direct && !was_in && now_in && chat.kind == "supergroup" && self.verifier.name_review_enabled(chat.id) {
                let name = targets::full_name(user);
                let kind = learner_features::name::classify(&name);
                let promo = kind == "promo";
                let check = async {
                    if self.db.has_name_peer(chat.id, user.id, event.date, &name).await? {
                        return Ok(true);
                    }
                    let username = user.username.as_deref().is_some_and(|alias| !alias.is_empty());
                    self.db
                        .has_name_pattern(chat.id, user.id, event.date, kind, username)
                        .await
                };
                (
                    promo,
                    !promo
                        && check.await.unwrap_or_else(|error| {
                            tracing::warn!(%error, "could not check prior name removals");
                            false
                        }),
                )
            } else {
                (false, false)
            };
        let checks = ProfileChecks {
            bio,
            judge,
            name: promo || wait_for_avatar,
            feedback: direct
                && !was_in
                && now_in
                && chat.kind == "supergroup"
                && self.settings.learner_profile_signals
                && self.verifier.name_review_enabled(chat.id)
                && crate::feedback::enabled(&self.settings, chat.id),
            held_status: None,
        };
        let profile_enabled = bio || checks.name || checks.feedback;
        let mut check_profile = profile_enabled && direct;
        let previous = if profile_enabled && !was_in && now_in {
            self.db.get_member(chat.id, user.id).await?
        } else {
            None
        };
        let previous_join = previous.as_ref().and_then(|m| m.joined_at);
        if previous_join.is_some_and(|at| at > event.date) {
            return Ok(());
        }
        if !from_service_message && !was_in && now_in {
            let origin = self
                .join_origins
                .lock()
                .expect("join origins lock poisoned")
                .observe_native((chat.id, user.id));
            if let Some(JoinOrigin::Service(at, sid)) = &origin
                && same_join_date(*at, event.date)
            {
                // Only the native update can establish that this was not a join request.
                if check_profile
                    && previous_join == Some(*at)
                    && let Some(sid) = sid
                    && let Some(gate) = self.db.active_session(chat.id, user.id).await?
                    && gate.sid == *sid
                    && gate.status == "pending"
                    && gate.expires_at > self.clock.unix_seconds()
                    && self.db.active_raid(chat.id).await?.is_none()
                {
                    self.verifier
                        .apply_profile_gate(chat, user, *at, checks, gate.restore_perms.as_deref(), Some(&gate))
                        .await?;
                }
                return Ok(());
            }
            // A restart can lose the origin; use the active direct gate as a fallback.
            if origin.is_none()
                && self
                    .db
                    .active_session(chat.id, user.id)
                    .await?
                    .is_some_and(|session| session.kind == "direct")
                && self.db.get_member(chat.id, user.id).await?.is_some_and(|member| {
                    member.source.as_deref() == Some("join")
                        && member.joined_at.is_some_and(|at| same_join_date(at, event.date))
                })
            {
                return Ok(());
            }
        }
        if previous_join == Some(event.date) {
            check_profile = false;
            if previous.is_some_and(|m| m.source.as_deref() == Some("join")) {
                return Ok(());
            }
        }
        if profile_enabled && member_changed && self.verifier.observe_profile_event(&event, !was_in && now_in).await? {
            return Ok(());
        }
        // A replayed or older join leaves the pending review row alone.
        // A service twin carries no update ID, and its date can differ from the native join's by a few seconds.
        if !was_in
            && now_in
            && let Some(row) = self.db.pending_review(chat.id, user.id).await?
            && (event.date < row.event_at
                || from_service_message && same_join_date(row.event_at, event.date)
                || event.date == row.event_at && (row.update_id == 0 || update_id.unwrap_or_default() <= row.update_id))
        {
            return Ok(());
        }
        if !from_service_message && self.settings.probe_delete_enabled_for(chat.id) && member_changed {
            self.db.retire_member_probes(chat.id, user.id).await?;
        }
        self.verifier.observe_permission_change(&event).await?;
        if !user.is_bot {
            let probe_kick = was_in
                && !now_in
                && new.status == "kicked"
                && event.from.id == self.bot.id
                && new.until_date.is_some_and(|expiry| expiry > 0)
                && self
                    .db
                    .is_probe_kick(chat.id, user.id, new.until_date.unwrap_or_default())
                    .await?;
            if was_in && !now_in && !probe_kick {
                let (kind, detail) = match new.status.as_str() {
                    "kicked" if event.from.id == self.bot.id && new.until_date.unwrap_or_default() > 0 => {
                        ("kicked", "gate_temp_ban")
                    }
                    "kicked" if event.from.id == self.bot.id || event.from.is_bot => ("kicked", "bot_ban"),
                    "kicked" if event.from.id > 0 && event.from.id != user.id => ("kicked", "admin_ban"),
                    "kicked" => ("kicked", "unknown"),
                    _ if event.from.id == user.id => ("left", "voluntary"),
                    _ if event.from.id > 0 => ("left", "removed"),
                    _ => ("unknown", "unknown"),
                };
                self.capture_feature(
                    chat.id,
                    user.id,
                    event.date,
                    Event::Leave {
                        kind,
                        detail,
                        admin: was_admin,
                    },
                )
                .await;
            }
        }
        let old = &event.old_chat_member;
        let event_at = if event.date > 0 {
            event.date
        } else {
            self.clock.unix_seconds()
        };
        // A member cannot lift their own ban, and an expired temporary ban was never a rule's permanent ban.
        let native_unban = chat.kind == "supergroup"
            && old.user.id == user.id
            && event.from.id != self.bot.id
            && event.from.id != user.id
            && old.status == "kicked"
            && !old.until_date.is_some_and(|until| until > 0 && until <= event_at)
            && new.status != "kicked";
        let native_ban_change = chat.kind == "supergroup"
            && event.date > 0
            && old.user.id == user.id
            && new.status == "kicked"
            && (old.status != "kicked" || old.until_date != new.until_date);
        let human_actor =
            (event.from.id > 0 && event.from.id != self.bot.id && event.from.id != user.id && !event.from.is_bot)
                .then_some(event.from.id);
        // A native change can replace an automatic ban without creating another moderation case.
        if (native_unban || native_ban_change)
            && event.from.id != self.bot.id
            && event.from.id != user.id
            && event.date > 0
        {
            self.db.invalidate_unban_stamp(chat.id, user.id, event.date).await?;
        }
        if native_ban_change
            && let Err(error) = self
                .db
                .remember_native_member_ban(chat.id, user.id, human_actor, event.date)
                .await
        {
            tracing::warn!(chat_id = chat.id, user_id = user.id, %error, "could not remember native ban actor");
        }
        let kick = if native_unban
            && event.date > 0
            && let Some(actor) = human_actor
        {
            self.db
                .is_native_kick(chat.id, user.id, actor, event.date)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(chat_id = chat.id, user_id = user.id, %error, "could not recognize native kick");
                    false
                })
        } else {
            false
        };
        if !kick && !user.is_bot && human_actor.is_some() && old.status == "kicked" && new.status != "kicked" {
            self.capture_feature(chat.id, user.id, event.date, Event::Reverse { min_age: 5 })
                .await;
        }
        if native_unban && !kick {
            let now = self.clock.unix_seconds();
            if event.date > 0 {
                if event.from.id > 0 && !user.is_bot {
                    self.revoke_status_evidence(chat.id, user.id, event.date).await;
                }
                self.moderation
                    .record_native_learner_unban(chat.id, user.id, event.date)
                    .await;
            }
            let reason = texts::JOIN_RULE_UNBAN_REASON;
            // Telegram has already authorized the unban, including actions by other bots.
            let released_rule_ban = if old.until_date.is_some_and(|until| until > 0) {
                Ok(None)
            } else {
                self.db
                    .reconcile_native_join_rule_unban(chat.id, user.id, event.date, now, reason)
                    .await
            };
            match released_rule_ban {
                Ok(Some(ids)) => self.announce_join_rule_suspensions(ids, reason).await,
                Ok(None) => {
                    if !user.is_bot
                        && !event.from.is_bot
                        && event.from.id > 0
                        && event.from.id != user.id
                        && self.has_current_moderation_rights(chat.id, event.from.id).await
                    {
                        self.suspend_join_rules_for_human(chat.id, user.id, now, reason).await;
                    }
                }
                Err(error) => {
                    tracing::warn!(chat_id = chat.id, user_id = user.id, %error, "could not reconcile native join rule unban");
                }
            }
        } else if native_ban_change
            && event.from.id > 0
            && event.from.id != self.bot.id
            && event.from.id != user.id
            && let Err(error) = self
                .db
                .attribute_native_join_rule_reban(chat.id, user.id, event.date, event.from.id)
                .await
        {
            tracing::warn!(chat_id = chat.id, user_id = user.id, %error, "could not attribute native join rule reban");
        }
        let human_release = chat.kind == "supergroup"
            && event.date > 0
            && event.old_chat_member.user.id == user.id
            && !user.is_bot
            && !event.from.is_bot
            && event.from.id > 0
            && event.from.id != self.bot.id
            && event.from.id != user.id
            && was_in
            && now_in
            && old.status == "restricted"
            && matches!(new.status.as_str(), "member" | "administrator" | "creator")
            && self.has_current_moderation_rights(chat.id, event.from.id).await;
        let by_user = (event.from.id > 0).then_some(event.from.id);
        let handled = if was_in && now_in {
            let native_release = (event.date > 0).then_some(NativeHoldoutRelease {
                at: event.date,
                update_id,
                human: human_release,
            });
            self.verifier
                .on_member_changed_with_holdout_reviews(chat.id, new, by_user, human_release, native_release)
                .await?
        } else {
            false
        };
        if human_release && !handled {
            let reason = texts::JOIN_RULE_LEGIT_REASON;
            // Permission-change handling has already disowned the mute. Use the
            // actual prior Telegram permissions, never infer success from intent.
            let feedback_update = update_id.filter(|_| {
                !matches!(event.from.id, 1_087_968_824 | 136_817_688 | 777_000)
                    && event.from.raw["is_bot"] == false
                    && user.raw["is_bot"] == false
                    && old.user.raw["is_bot"] == false
                    && old.raw["can_send_messages"] == false
                    && old.until_date == Some(0)
                    && crate::gate::permissions::is_verification_mute(old)
                    && new.status == "member"
                    && learner_features::enabled(&self.settings, chat.id)
                    && !self.settings.is_profile_attribution_test_chat(chat.id)
            });
            if let Some(suspended) = self
                .db
                .release_pending_gate_mute(chat.id, user.id, event.date, reason, feedback_update)
                .await?
            {
                self.announce_join_rule_suspensions(suspended, reason).await;
            } else {
                self.suspend_join_rules_for_human(chat.id, user.id, event.date, reason)
                    .await;
            }
        }
        let removed_member = was_in && event.old_chat_member.user.id == user.id && event.date > 0;
        let native_ban = removed_member
            && chat.kind == "supergroup"
            && self.settings.moderation_mode_for(chat.id) != ModerationMode::Off
            && new.status == "kicked";
        let human_removal = removed_member
            && matches!(new.status.as_str(), "left" | "kicked")
            && !user.is_bot
            && !event.from.is_bot
            && learner_features::enabled(&self.settings, chat.id);
        let collect_removal = removed_member
            && !was_admin
            && chat.kind == "supergroup"
            && matches!(new.status.as_str(), "left" | "kicked")
            && human_actor.is_some()
            && event.from.raw["is_bot"] == false
            && old.user.raw["is_bot"] == false
            && user.raw["is_bot"] == false
            && self.can_collect_removal(chat.id, event.date);
        if (native_ban || human_removal || collect_removal)
            && let Some(actor) = by_user.filter(|&actor| actor != self.bot.id && actor != user.id)
            && if native_ban || human_removal {
                self.has_current_moderation_rights(chat.id, actor).await
            } else {
                tokio::time::timeout(
                    Duration::from_secs(1),
                    self.has_current_moderation_rights(chat.id, actor),
                )
                .await
                .unwrap_or(false)
            }
        {
            if human_removal {
                let outcome = if new.status == "kicked" {
                    "admin_ban"
                } else {
                    "admin_kick"
                };
                self.capture_feature(chat.id, user.id, event.date, Event::Outcome(outcome))
                    .await;
            } else if native_ban && !user.is_bot && event.from.is_bot {
                self.capture_feature(chat.id, user.id, event.date, Event::NativeBotBan)
                    .await;
            }
            if native_ban
                && !event.from.is_bot
                && !was_admin
                && (user.is_bot || !crate::kick_history::enabled(&self.settings, chat.id))
            {
                self.learn_moderation_kick(chat.id, user.id, None, actor, RegistrySignal::AdminVote)
                    .await;
            }
            if collect_removal {
                let removal = if new.status == "kicked" {
                    super::kick_teaching::Removal::NativeBan
                } else {
                    super::kick_teaching::Removal::NativeKick
                };
                self.collect_removal(chat, user, event.date, removal, None).await;
            }
        } else if collect_removal {
            tracing::info!(
                kind = "native",
                reason = "moderator_not_verified",
                "kick teaching skipped"
            );
        }
        if !collect_removal
            && human_actor.is_some()
            && new.status == "kicked"
            && !user.is_bot
            && crate::kick_history::enabled(&self.settings, chat.id)
        {
            let reason = if !was_in {
                "target_not_present"
            } else if !self.can_collect_removal(chat.id, event.date) {
                "stale_event"
            } else {
                "unverified_participants"
            };
            tracing::info!(kind = "native_ban", reason, "kick teaching skipped");
        }
        if was_in {
            if now_in {
                if !user.is_bot {
                    self.capture_feature(
                        chat.id,
                        user.id,
                        event.date,
                        Event::Role(matches!(new.status.as_str(), "administrator" | "creator")),
                    )
                    .await;
                }
            } else {
                self.db.record_leave(chat.id, user.id).await?;
                self.join_origins
                    .lock()
                    .expect("join origins lock poisoned")
                    .members
                    .remove(&(chat.id, user.id));
                if new.status == "left" && event.date > 0 && old.user.id == user.id {
                    self.db.disown_pending_gate_mute(chat.id, user.id, event.date).await?;
                }
                self.verifier.cancel_for_departure(chat.id, user.id).await?;
                let voluntary = event.from.id == user.id
                    && matches!(event.old_chat_member.status.as_str(), "member" | "restricted")
                    && new.status == "left";
                if voluntary && chat.kind == "supergroup" && !user.is_bot {
                    self.db.record_voluntary_departure(chat.id, user.id, event.date).await?;
                    self.moderate_departure(chat, user.id, event.date).await?;
                }
            }
            return Ok(());
        }
        if !now_in {
            return Ok(());
        }
        let update_id = update_id.filter(|&id| id > 0);
        let superseded_restore = if event.date > 0 && event.old_chat_member.user.id == user.id {
            self.db
                .discard_pending_bans_before_join(
                    chat.id,
                    user.id,
                    event.date,
                    update_id,
                    new.is_member && crate::gate::permissions::is_verification_mute(new),
                )
                .await?
        } else {
            None
        };
        if self.db.has_pending_join_rule_ban(chat.id, user.id).await? {
            return Ok(());
        }
        self.db
            .record_join(
                chat.id,
                user.id,
                event.date,
                "join",
                user.username.as_deref(),
                &targets::full_name(user),
            )
            .await?;
        self.record_first_seen(chat, user.id, self.clock.unix_seconds()).await;
        self.verifier.close_request_sessions(chat.id, user.id).await?;
        let capture_join = !user.is_bot && user.raw.is_object() && learner_features::enabled(&self.settings, chat.id);
        if capture_join {
            self.capture_feature(
                chat.id,
                user.id,
                event.date,
                Event::Join {
                    identity: user.into(),
                    admin: matches!(new.status.as_str(), "administrator" | "creator"),
                },
            )
            .await;
            if event.date > 0
                && event.old_chat_member.user.id == user.id
                && !event.from.is_bot
                && let Some(actor) = by_user.filter(|&actor| actor != self.bot.id && actor != user.id)
                && self.bot.get_chat_member(chat.id, actor).await.is_ok_and(|member| {
                    member.user.id == actor
                        && !member.user.is_bot
                        && (member.status == "creator" || (member.status == "administrator" && member.can_invite_users))
                })
            {
                self.capture_feature(chat.id, user.id, event.date, Event::Verified)
                    .await;
            }
        }

        if user.is_bot || matches!(new.status.as_str(), "administrator" | "creator") || event.via_join_request {
            tracing::debug!(
                chat_id = chat.id,
                user_id = user.id,
                "join does not require direct verification"
            );
            return Ok(());
        }
        if let Some(actor) = by_user
            && actor != user.id
            && self.verifier.is_admin(chat.id, actor).await
        {
            tracing::debug!(
                chat_id = chat.id,
                user_id = user.id,
                "member was added by an administrator"
            );
            return Ok(());
        }
        if chat.kind != "supergroup" {
            tracing::warn!(chat_id = chat.id, "members cannot be restricted in a basic group");
            return Ok(());
        }
        let member_language = normalize_language_code(user.language_code.as_deref()).or_else(|| {
            (event.from.id == user.id)
                .then(|| normalize_language_code(event.from.language_code.as_deref()))
                .flatten()
        });
        let observation = (event.date > 0).then_some(JoinObservation {
            at: event.date,
            update_id,
            profile: (check_profile && !from_service_message).then_some(checks),
            // Shape matches need this join's complete profile, even for a member with zero photos.
            wait_for_avatar: check_profile
                && (wait_for_avatar
                    || checks.feedback && learner_features::name::learned::has_shape(&targets::full_name(user))),
            queue: self.moderation.profile_queue.as_deref(),
            learner: self.learner.as_ref(),
        });
        let outcome = self
            .verifier
            .start_direct_with_outcome(chat, user, Some(new), member_language, observation, superseded_restore)
            .await?;
        if from_service_message && !matches!(outcome, DirectJoin::RestrictionFailed) {
            let sid = if let DirectJoin::Gate(sid) = outcome {
                tracing::info!(chat_id = chat.id, user_id = user.id, "join gated from service message");
                check_profile.then_some(sid)
            } else {
                None
            };
            self.join_origins
                .lock()
                .expect("join origins lock poisoned")
                .remember((chat.id, user.id), JoinOrigin::Service(event.date, sid));
        }
        Ok(())
    }

    pub(super) async fn on_join_request(&self, event: &ChatJoinRequest) -> HandlerResult {
        if event.chat.id != 0 && event.from.id > 0 && self.settings.chat_allowed(event.chat.id) {
            if event.date > 0
                && !event.from.is_bot
                && event.from.raw.is_object()
                && learner_features::enabled(&self.settings, event.chat.id)
            {
                let bio = match &event.bio {
                    Some(bio) => {
                        learner_features::request_bio(&self.db, event.chat.id, &event.from, event.date, bio).await
                    }
                    None => None,
                };
                self.capture_feature(
                    event.chat.id,
                    event.from.id,
                    event.date,
                    Event::Request {
                        identity: (&event.from).into(),
                        bio,
                    },
                )
                .await;
            }
            self.verifier.start_join_request(event).await?;
        }
        Ok(())
    }

    pub(super) async fn on_private_start(&self, message: &Message, args: &str) -> HandlerResult {
        if let (Some(sid), Some(user)) = (args.strip_prefix("v_"), &message.from) {
            let (text, markup) = self
                .verifier
                .private_start_at(sid, user, message.chat.id, message.date)
                .await?;
            self.send_to_message(message, &text, markup.as_ref(), false).await?;
        } else if !args.is_empty() || !self.on_join_rule_appeal(message).await? {
            let locale = self.private_fallback_locale(message);
            self.send_help(message, texts::group(locale).help_private).await?;
        }
        Ok(())
    }

    pub(super) async fn on_prompt_button(&self, query: &CallbackQuery, data: &str) -> HandlerResult {
        let mut parts = data.splitn(3, ':').skip(1);
        let action = parts.next();
        let sid = parts.next();
        if let (Some("p" | "k"), Some(sid)) = (action, sid) {
            let approve = action == Some("p");
            let text = if let Some(sid) = sid.strip_prefix("bio:") {
                self.verifier
                    .profile_review_action(sid, query, approve, |chat, user, at, source| async move {
                        if !self.can_collect_removal(chat, at) {
                            return;
                        }
                        let source = match source {
                            Some(source) => source,
                            None => {
                                let Ok(Ok(source)) =
                                    tokio::time::timeout(Duration::from_secs(2), self.bot.get_chat(chat)).await
                                else {
                                    return;
                                };
                                source
                            }
                        };
                        if source.id == chat && source.kind == "supergroup" {
                            self.collect_removal(
                                &source,
                                &user,
                                at,
                                super::kick_teaching::Removal::ProfileReview,
                                None,
                            )
                            .await;
                        }
                    })
                    .await?
            } else {
                self.verifier.admin_action(sid, &query.from, approve).await?
            };
            self.bot
                .answer_callback_query(&query.id, Some(text), text != texts::DONE)
                .await?;
        } else {
            self.bot.answer_callback_query(&query.id, None, false).await?;
        }
        Ok(())
    }

    pub(super) async fn on_service_message(&self, message: &Message) {
        if self.settings.delete_service_messages
            && let Err(error) = self.bot.delete_message(message.chat.id, message.message_id).await
        {
            tracing::debug!(
                chat_id = message.chat.id,
                code = error.code,
                "cannot delete service message"
            );
        }
    }

    pub(super) async fn on_my_chat_member(&self, event: &ChatMemberUpdated) -> HandlerResult {
        let chat = &event.chat;
        if !is_group(chat) || chat.id == 0 {
            return Ok(());
        }
        if !self.settings.chat_allowed(chat.id) {
            if membership(&event.new_chat_member) == Some(true) {
                tracing::warn!(chat_id = chat.id, "leaving non-allowed chat");
                let locale = self.settings.group_language_for(chat.id);
                let _ = self
                    .bot
                    .send_message(
                        chat.id,
                        texts::group(locale).not_allowed_chat,
                        SendMessageOptions::default(),
                    )
                    .await;
                self.bot.leave_chat(chat.id).await?;
            }
            return Ok(());
        }
        self.db
            .note_chat(
                chat.id,
                chat.title.as_deref().unwrap_or_default(),
                self.clock.unix_seconds(),
            )
            .await?;
        if event.new_chat_member.status == "administrator" && event.old_chat_member.status != "administrator" {
            let missing = missing_rights(&event.new_chat_member);
            let locale = self.settings.group_language_for(chat.id);
            let mut text = texts::group(locale).enabled.to_owned();
            if !missing.is_empty() {
                text.push_str("\n\n");
                text.push_str(&texts::missing_rights(&missing));
            }
            if chat.kind != "supergroup" {
                text.push_str("\n\n");
                text.push_str(texts::BASIC_GROUP);
            }
            self.bot
                .send_message(chat.id, &text, SendMessageOptions::default())
                .await?;
        }
        Ok(())
    }
}
