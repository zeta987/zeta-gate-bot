use crate::config::ModerationMode;
use crate::db::join_rules::NativeHoldoutRelease;
use crate::db::registry::RegistrySignal;
use crate::gate::verifier::{JoinObservation, normalize_language_code};
use crate::learner_features::{self, Event};
use crate::tg::types::{CallbackQuery, ChatJoinRequest, ChatMember, ChatMemberUpdated, Message, SendMessageOptions};

use super::dispatch::{Dispatcher, HandlerResult, is_group};
use super::{targets, texts};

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
    pub(super) async fn on_chat_member(&self, event: &ChatMemberUpdated, update_id: Option<i64>) -> HandlerResult {
        let chat = &event.chat;
        let new = &event.new_chat_member;
        let user = &new.user;
        if !is_group(chat) || !self.settings.chat_allowed(chat.id) || chat.id == 0 || user.id <= 0 {
            return Ok(());
        }
        let was_admin = matches!(event.old_chat_member.status.as_str(), "creator" | "administrator");
        let (Some(was_in), Some(now_in)) = (membership(&event.old_chat_member), membership(new)) else {
            return Ok(());
        };
        let _guard = self.verifier.user_lock(chat.id, user.id).await;
        if self.settings.probe_delete_enabled_for(chat.id)
            && (was_in != now_in || crate::gate::permissions::permission_changed(&event.old_chat_member, new))
        {
            self.db.retire_member_probes(chat.id, user.id).await?;
        }
        self.verifier.observe_permission_change(event).await?;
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
                .on_member_changed_with_holdout_reviews(chat.id, new, by_user, native_release)
                .await?
        } else {
            false
        };
        if human_release && !handled {
            let reason = texts::JOIN_RULE_LEGIT_REASON;
            if let Some(suspended) = self
                .db
                .release_pending_gate_mute(chat.id, user.id, event.date, reason)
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
        if (native_ban || human_removal)
            && let Some(actor) = by_user.filter(|&actor| actor != self.bot.id && actor != user.id)
            && self.has_current_moderation_rights(chat.id, actor).await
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
            if native_ban && !event.from.is_bot && !was_admin {
                self.learn_moderation_kick(chat.id, user.id, None, actor, RegistrySignal::AdminVote)
                    .await;
            }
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
                if new.status == "left" && event.date > 0 && old.user.id == user.id {
                    self.db
                        .discard_pending_bans_after_leave(chat.id, user.id, event.date)
                        .await?;
                }
                self.verifier.cancel_for_departure(chat.id, user.id).await?;
                let voluntary = event.from.id == user.id
                    && matches!(event.old_chat_member.status.as_str(), "member" | "restricted")
                    && new.status == "left";
                if voluntary && chat.kind == "supergroup" && !user.is_bot {
                    self.db.record_voluntary_departure(chat.id, user.id, event.date).await?;
                    self.moderate_departure(chat.id, user.id, event.date).await?;
                }
            }
            return Ok(());
        }
        if !now_in {
            return Ok(());
        }
        let superseded_restore = if event.date > 0 && event.old_chat_member.user.id == user.id {
            self.db
                .discard_pending_bans_before_join(
                    chat.id,
                    user.id,
                    event.date,
                    new.is_member && crate::gate::permissions::is_verification_mute(new),
                )
                .await?
        } else {
            None
        };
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
            queue: self.moderation.profile_queue.as_deref(),
            learner: self.learner.as_ref(),
        });
        self.verifier
            .start_direct_with_outcome(chat, user, Some(new), member_language, observation, superseded_restore)
            .await?;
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
            self.send_to_message(message, texts::group(locale).help_private, None, false)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn on_prompt_button(&self, query: &CallbackQuery, data: &str) -> HandlerResult {
        let mut parts = data.splitn(3, ':').skip(1);
        let action = parts.next();
        let sid = parts.next();
        if let (Some("p" | "k"), Some(sid)) = (action, sid) {
            let text = self
                .verifier
                .admin_action(sid, &query.from, action == Some("p"))
                .await?;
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
