mod central;

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use tokio::sync::OwnedMutexGuard;
use tokio::time::Instant;

use crate::config::ModerationMode;
use crate::db::registry::RegistrySignal;
use crate::db::{DbError, KickPrompt};
use crate::gate::policy::{InitiatorCheck, TargetVerdict, check_initiator, check_target};
use crate::learner_features::Event;
use crate::tg::TgError;
use crate::tg::types::{
    ButtonAction, CallbackQuery, Chat, ChatMember, InlineKeyboardButton, InlineKeyboardMarkup, Message,
    SendMessageOptions, User,
};

use super::dispatch::{Dispatcher, HandlerError, HandlerResult};
use super::join::membership;
use super::kick_picker;
use super::probe::ordinary_probe_member;
use super::targets::{self, KickTarget, full_name, is_anonymous_admin, member_user};
use super::texts;
use super::unban::owner_command_actor;

pub(super) const REPLY_TTL: u64 = 30;
const KICK_PROMPT_TTL: i64 = 180;

pub(super) enum CentralKick {
    /// No ban was sent. The original card can remain available for review.
    Rejected,
    /// Telegram did not confirm the ban. Never resubmit it automatically.
    Uncertain,
    Banned(usize),
}

pub(super) fn central_fresh(message: &Message, now: i64) -> bool {
    message.date > 0 && (-5..=60).contains(&now.saturating_sub(message.date))
}

pub(super) struct CommandThrottle {
    limit: usize,
    window: Duration,
    hits: HashMap<(i64, i64), Vec<Instant>>,
}

impl Default for CommandThrottle {
    fn default() -> Self {
        Self {
            limit: 5,
            window: Duration::from_secs(60),
            hits: HashMap::new(),
        }
    }
}

impl CommandThrottle {
    pub(super) fn allow(&mut self, message: &Message) -> bool {
        let sender = message
            .sender_chat
            .as_ref()
            .map(|chat| chat.id)
            .or_else(|| message.from.as_ref().map(|user| user.id))
            .unwrap_or_default();
        let now = Instant::now();
        let window = self.window;
        let recent = |hit: Instant| now.saturating_duration_since(hit) < window;
        let hits = self.hits.entry((message.chat.id, sender)).or_default();
        hits.retain(|&hit| recent(hit));
        if hits.len() >= self.limit {
            return false;
        }
        hits.push(now);
        if self.hits.len() > 20_000 {
            self.hits.retain(|_, hits| hits.last().is_some_and(|&hit| recent(hit)));
        }
        true
    }
}

pub(super) fn accessible_callback_message(query: &CallbackQuery) -> Option<&Message> {
    query
        .message
        .as_deref()
        .filter(|message| message.date != 0 && message.chat.id != 0 && message.message_id != 0)
}

impl Dispatcher {
    pub(super) async fn require_anonymous_moderation_rights(&self, message: &Message) -> bool {
        if self.verifier.can_moderate_anonymously(message.chat.id).await {
            return true;
        }
        self.reply_temp(message, texts::ANONYMOUS_MODERATION_DENIED, REPLY_TTL)
            .await;
        false
    }

    pub(super) async fn has_current_moderation_rights(&self, chat_id: i64, actor_id: i64) -> bool {
        self.current_moderation_rights(chat_id, actor_id).await.unwrap_or(false)
    }

    pub(super) async fn current_moderation_rights(&self, chat_id: i64, actor_id: i64) -> Result<bool, TgError> {
        let member = self.bot.get_chat_member(chat_id, actor_id).await?;
        Ok(member.user.id == actor_id
            && (member.status == "creator" || (member.status == "administrator" && member.can_restrict_members)))
    }

    pub(super) async fn cmd_raid(&self, message: &Message, args: &str) -> HandlerResult {
        if message.edit_date.is_some() {
            return Ok(());
        }
        let chat_id = message.chat.id;
        let admin_chat = self.settings.admin_chat_id == Some(chat_id);
        let mut authorized = false;
        if message.sender_chat.is_none()
            && let Some(actor) = message.from.as_ref().filter(|user| user.id > 0 && !user.is_bot)
        {
            authorized = if admin_chat {
                self.learner_admin(chat_id, actor.id).await
            } else {
                self.verifier.can_moderate(chat_id, actor.id).await
            };
        }
        let args: Vec<_> = args.split_whitespace().collect();
        let text = match (authorized, admin_chat, args.as_slice()) {
            (false, true, _) if is_anonymous_admin(message) => texts::LEARNER_ANONYMOUS.into(),
            (false, true, _) => texts::ADMIN_ONLY_COMMAND.into(),
            (false, false, _) => texts::PERMISSION_DENIED.into(),
            (true, _, ["status"]) => {
                let now = self.clock.unix_seconds();
                let mut raids = self.verifier.active_raids().await?;
                if admin_chat {
                    raids.retain(|raid| self.settings.chat_allowed(raid.chat_id));
                    if raids.is_empty() {
                        texts::RAID_NONE.into()
                    } else {
                        raids
                            .iter()
                            .map(|raid| texts::raid_status(raid, now, true))
                            .collect::<Vec<_>>()
                            .join("\n")
                    }
                } else {
                    raids.iter().find(|raid| raid.chat_id == chat_id).map_or_else(
                        || texts::RAID_INACTIVE.into(),
                        |raid| texts::raid_status(raid, now, false),
                    )
                }
            }
            (true, false, [action @ ("on" | "off")]) => self.set_raid(chat_id, action).await?.into(),
            (true, true, [action @ ("on" | "off"), target]) => {
                if let Some(target) = targets::numeric_id(target).filter(|id| *id < 0 && *id != chat_id)
                    && self.settings.chat_allowed(target)
                    && self
                        .bot
                        .get_chat(target)
                        .await
                        .is_ok_and(|chat| chat.id == target && chat.kind == "supergroup")
                    && self.bot.get_chat_member(target, self.bot.id).await.is_ok_and(|member| {
                        member.user.id == self.bot.id && matches!(member.status.as_str(), "creator" | "administrator")
                    })
                {
                    self.set_raid(target, action).await?.into()
                } else {
                    texts::RAID_USAGE.into()
                }
            }
            _ => texts::RAID_USAGE.into(),
        };
        if admin_chat {
            self.send_to_message(message, &text, None, true).await?;
        } else {
            self.reply_temp(message, &text, REPLY_TTL).await;
        }
        Ok(())
    }

    async fn set_raid(&self, chat_id: i64, action: &str) -> Result<&'static str, DbError> {
        if action == "on" {
            self.verifier.raid_on(chat_id).await?;
            Ok(texts::RAID_ON)
        } else if self.verifier.raid_off(chat_id).await? {
            Ok(texts::RAID_OFF)
        } else {
            Ok(texts::RAID_ALREADY_OFF)
        }
    }

    pub(super) async fn cmd_kick(&self, message: &Message, args: &str) -> HandlerResult {
        if !self.command_allowed(message) {
            return Ok(());
        }
        let chat_id = message.chat.id;
        let locale = self.settings.group_language_for(chat_id);
        let catalog = texts::group(locale);
        let anonymous = is_anonymous_admin(message);
        if anonymous && !self.require_anonymous_moderation_rights(message).await {
            return Ok(());
        }
        let actor = if anonymous {
            None
        } else {
            message.from.as_ref().filter(|user| user.id > 0)
        };
        if actor.is_none() && !anonymous {
            return Ok(());
        }
        let target = match targets::resolve_kick_target(message, args, &self.bot, &self.db, locale).await? {
            KickTarget::UnknownHandle(handle) => return self.offer_kick_picker(message, &handle).await,
            KickTarget::Unresolved(text) => {
                self.reply_temp(message, &text, REPLY_TTL).await;
                return Ok(());
            }
            target => target,
        };

        let actor_admin = anonymous
            || if let Some(actor) = actor {
                self.has_current_moderation_rights(chat_id, actor.id).await
            } else {
                false
            };
        let (target, anchor, handle) = match target {
            KickTarget::User { user, anchor, handle } => (user, anchor, handle),
            KickTarget::Channel { id, title, anchor } => {
                if actor_admin {
                    let (learning_actor, learning_signal) = actor.map_or((0, RegistrySignal::Member), |actor| {
                        (actor.id, RegistrySignal::AdminConfirmation)
                    });
                    self.ban_channel(message, id, title.as_deref(), anchor, learning_actor, learning_signal)
                        .await?;
                } else {
                    self.reply_temp(message, catalog.kick_channel_admin_only, REPLY_TTL)
                        .await;
                }
                return Ok(());
            }
            KickTarget::AnonymousPost => {
                self.reply_temp(message, catalog.kick_target_admin, REPLY_TTL).await;
                return Ok(());
            }
            KickTarget::Unresolved(_) | KickTarget::UnknownHandle(_) => {
                unreachable!("unresolved targets are handled above")
            }
        };

        // Plain text and public links are new command forms. Keep Telegram
        // mentions, selected users, replies and numeric IDs on their existing paths.
        let plain_handle = handle.as_deref().filter(|_| targets::first_mention(message).is_none());
        let problem = if plain_handle.is_some_and(|name| !self.kick_picker_source(message, name)) {
            Some(catalog.kick_unknown_target)
        } else if actor.is_some_and(|actor| actor.id == target.id) {
            Some(catalog.kick_self)
        } else if target.id == self.bot.id {
            Some(catalog.kick_bot_self)
        } else {
            None
        };
        if let Some(problem) = problem {
            self.reply_temp(message, problem, REPLY_TTL).await;
            return Ok(());
        }
        if actor_admin {
            let guard = self.verifier.user_lock(chat_id, target.id).await;
            let member = match self.bot.get_chat_member(chat_id, target.id).await {
                Ok(member) if member.user.id == target.id && membership(&member).is_some() => member,
                _ => {
                    drop(guard);
                    self.reply_temp(message, catalog.kick_failed, REPLY_TTL).await;
                    return Ok(());
                }
            };
            if matches!(member.status.as_str(), "creator" | "administrator") {
                drop(guard);
                self.reply_temp(message, catalog.kick_target_admin, REPLY_TTL).await;
                return Ok(());
            }
            let target = if let Some(expected) = handle.as_deref() {
                if (plain_handle.is_some()
                    && (!central_fresh(message, self.clock.unix_seconds())
                        || !ordinary_probe_member(&member, target.id)))
                    || !member
                        .user
                        .username
                        .as_deref()
                        .is_some_and(|name| name.eq_ignore_ascii_case(expected))
                {
                    drop(guard);
                    self.reply_temp(message, catalog.kick_failed, REPLY_TTL).await;
                    return Ok(());
                }
                &member.user
            } else {
                &target
            };
            self.finish_admin_kick(message, target, anchor, &member, guard).await?;
        } else if let Some(actor) = actor {
            if self.verifier.is_admin(chat_id, target.id).await {
                self.reply_temp(message, catalog.kick_target_admin, REPLY_TTL).await;
                return Ok(());
            }
            let target_link = texts::mention(target.id, &full_name(&target));
            self.create_kick_prompt(message, actor.id, target.id, anchor, &target_link)
                .await?;
        }
        Ok(())
    }

    pub(super) fn kick_picker_source(&self, message: &Message, handle: &str) -> bool {
        let chat = message.chat.id;
        message.chat.kind == "supergroup"
            && chat < 0
            && self.settings.chat_allowed(chat)
            && self.settings.admin_chat_id != Some(chat)
            && !self.settings.is_profile_attribution_test_chat(chat)
            && owner_command_actor(message).is_some_and(|actor| actor != self.bot.id)
            && message.message_id > 0
            && message.text.is_some()
            && message.caption.is_none()
            && [
                "reply_to_message",
                "external_reply",
                "reply_to_story",
                "quote",
                "rich_message",
            ]
            .iter()
            .all(|key| message.raw[*key].is_null())
            && matches!(targets::command(message, &self.bot.username), Some(("kick", args))
                if targets::kick_handle(args).is_some_and(|name| name.eq_ignore_ascii_case(handle)))
    }

    pub(super) async fn confirm_picked_kick(
        &self,
        original: &Message,
        handle: &str,
        user_id: i64,
    ) -> Result<bool, HandlerError> {
        let chat = original.chat.id;
        let Some(actor) = owner_command_actor(original) else {
            return Ok(false);
        };
        if user_id <= 0 || user_id == actor || user_id == self.bot.id {
            return Ok(false);
        }
        let guard = self.verifier.user_lock(chat, user_id).await;
        if !self.kick_picker_source(original, handle) {
            return Ok(false);
        }
        let (true, Ok((bot, _))) = tokio::join!(
            self.picker_moderator(chat, actor),
            self.bot.probe_kick_member(chat, self.bot.id),
        ) else {
            return Ok(false);
        };
        if bot.user.id != self.bot.id || !bot.user.is_bot || bot.status != "administrator" || !bot.can_restrict_members
        {
            return Ok(false);
        }
        let Ok((member, _)) = self.bot.probe_kick_member(chat, user_id).await else {
            return Ok(false);
        };
        if !(-5..kick_picker::TTL).contains(&self.clock.unix_seconds().saturating_sub(original.date))
            || !ordinary_probe_member(&member, user_id)
            || !member
                .user
                .username
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(handle))
        {
            return Ok(false);
        }
        self.finish_admin_kick(original, &member.user, None, &member, guard)
            .await
    }

    async fn finish_admin_kick(
        &self,
        message: &Message,
        target: &User,
        anchor: Option<i64>,
        member: &ChatMember,
        guard: OwnedMutexGuard<()>,
    ) -> Result<bool, HandlerError> {
        let chat_id = message.chat.id;
        let locale = self.settings.group_language_for(chat_id);
        let anonymous = is_anonymous_admin(message);
        let actor = message.from.as_ref().filter(|_| !anonymous);
        let (learning_actor, learning_signal) = actor.map_or((0, RegistrySignal::Member), |actor| {
            (actor.id, RegistrySignal::AdminConfirmation)
        });
        let target_link = texts::mention(target.id, &full_name(target));
        let human_moderator = anonymous || actor.is_some_and(|actor| !actor.is_bot && actor.id != self.bot.id);
        let present = (membership(member) == Some(true)).then_some(member);
        let admin_kick = human_moderator && present.is_some_and(|member| !member.user.is_bot);
        let automatic_teaching = !anonymous
            && !target.is_bot
            && !member.user.is_bot
            && crate::kick_history::enabled(&self.settings, chat_id);
        // An explicit reply identifies what the moderator judged even if the sender left.
        let epoch = if human_moderator && (anchor.is_some() || present.is_some()) && !automatic_teaching {
            self.kick_epoch(chat_id, target.id).await
        } else {
            None
        };
        let banned = if admin_kick
            && message.chat.kind == "supergroup"
            && message.sender_chat.is_none()
            && actor.is_some_and(|actor| actor.raw["is_bot"] == false)
            && !target.is_bot
            && let Some(member) = present.filter(|member| member.user.raw["is_bot"] == false)
        {
            let reply = targets::explicit_reply(message).filter(|reply| Some(reply.message_id) == anchor);
            self.ban_and_collect_removal(&message.chat, target, learning_actor, &member.user, message.date, reply)
                .await?
        } else {
            // Zero attributes an anonymous moderator's ban without a user identity.
            let banned = self
                .ban_member_and_freeze(chat_id, target, Some(learning_actor), admin_kick)
                .await?;
            if banned && automatic_teaching {
                let reason = if present.is_none() {
                    "target_not_present"
                } else if !self.can_collect_removal(chat_id, message.date) {
                    "stale_event"
                } else {
                    "unverified_participants"
                };
                tracing::info!(kind = "command", reason, "kick teaching skipped");
            }
            banned
        };
        if !banned {
            drop(guard);
            self.reply_temp(message, texts::group(locale).kick_failed, REPLY_TTL)
                .await;
            return Ok(false);
        }
        let purge = self.messages_to_purge(chat_id, target.id, anchor).await?;
        self.db.clear_failures(chat_id, target.id).await?;
        // A moderator can reverse the ban while Telegram is deleting old messages.
        drop(guard);
        let deleted = self.delete_purge_messages(chat_id, &purge).await?;
        if let Some(epoch) = epoch {
            let _guard = self.verifier.user_lock(chat_id, target.id).await;
            if self.kick_epoch(chat_id, target.id).await == Some(epoch)
                && self.db.ban_record(chat_id, target.id).await?.is_some()
            {
                self.learn_admin_kick(message, target.id, anchor, learning_actor, learning_signal, Some(epoch))
                    .await;
            }
        }
        self.reply_temp(message, &texts::admin_ban_done_in(locale, &target_link, deleted), 10)
            .await;
        tracing::info!(chat_id, user_id = target.id, deleted, "administrator kick");
        Ok(true)
    }

    async fn create_kick_prompt(
        &self,
        message: &Message,
        actor_id: i64,
        target_id: i64,
        anchor: Option<i64>,
        target_link: &str,
    ) -> HandlerResult {
        let chat_id = message.chat.id;
        let locale = self.settings.group_language_for(chat_id);
        let now = self.clock.unix_seconds();
        let initiator = match self
            .kick_eligibility(chat_id, actor_id, target_id, now, target_link)
            .await?
        {
            Ok(initiator) => initiator,
            Err(problem) => {
                self.reply_temp(message, &problem, REPLY_TTL).await;
                return Ok(());
            }
        };
        let mut random = [0_u8; 9];
        getrandom::fill(&mut random).map_err(|_| HandlerError::Random)?;
        let id = URL_SAFE_NO_PAD.encode(random);
        let remaining = self
            .db
            .reserve_cooldown(chat_id, actor_id, initiator.cooldown, now)
            .await?;
        if remaining != 0 {
            self.reply_temp(message, &texts::kick_cooldown_in(locale, remaining), REPLY_TTL)
                .await;
            return Ok(());
        }
        let prompt = KickPrompt {
            id,
            chat_id,
            actor_id,
            target_id,
            target_message_id: anchor.unwrap_or_default(),
            cooldown_until: now.saturating_add(initiator.cooldown),
            created_at: now,
            state: "pending".to_owned(),
        };
        let catalog = texts::group(locale);
        let markup = InlineKeyboardMarkup {
            inline_keyboard: vec![vec![
                callback_button(catalog.btn_kick_confirm, format!("k:c:{}", prompt.id)),
                callback_button(catalog.btn_kick_cancel, format!("k:x:{}", prompt.id)),
            ]],
        };
        if let Err(error) = self.db.create_kick_prompt(&prompt).await {
            self.clear_prompt_cooldown(&prompt).await?;
            return Err(error.into());
        }
        if let Err(error) = self
            .send_to_message(
                message,
                &texts::kick_confirm_in(locale, target_link),
                Some(&markup),
                true,
            )
            .await
        {
            tracing::warn!(chat_id, code = error.code, "kick confirmation could not be sent");
            self.db.take_kick_prompt(&prompt.id, chat_id, actor_id).await?;
            self.clear_prompt_cooldown(&prompt).await?;
        }
        Ok(())
    }

    async fn kick_eligibility(
        &self,
        chat_id: i64,
        actor_id: i64,
        target_id: i64,
        now: i64,
        target_link: &str,
    ) -> Result<Result<InitiatorCheck, String>, DbError> {
        let locale = self.settings.group_language_for(chat_id);
        let actor_member = self.bot.get_chat_member(chat_id, actor_id).await;
        let present = actor_member.is_ok_and(|member| membership(&member) == Some(true));
        if !present {
            return Ok(Err(texts::group(locale).kick_not_member.to_owned()));
        }
        let actor_join = self
            .db
            .get_member(chat_id, actor_id)
            .await?
            .and_then(|member| member.joined_at);
        let initiator = check_initiator(
            actor_join,
            now,
            self.settings.kick_min_days,
            self.settings.legacy_initiator_allowed,
        );
        if !initiator.allowed {
            return Ok(Err(texts::kick_need_days_in(
                locale,
                self.settings.kick_min_days,
                initiator.days.unwrap_or_default(),
            )));
        }
        let target_join = self
            .db
            .get_member(chat_id, target_id)
            .await?
            .and_then(|member| member.joined_at);
        let target = check_target(target_join, now, self.settings.kick_target_max_days);
        Ok(match target.verdict {
            TargetVerdict::Ok => Ok(initiator),
            TargetVerdict::Unknown => Err(texts::group(locale).kick_target_unknown_tenure.to_owned()),
            TargetVerdict::TooOld => Err(texts::kick_target_too_old_in(
                locale,
                target_link,
                target.days.unwrap_or_default(),
                self.settings.kick_target_max_days,
            )),
        })
    }

    pub(super) async fn on_kick_button(&self, query: &CallbackQuery, data: &str) -> HandlerResult {
        let parts = data.strip_prefix("k:").and_then(|rest| rest.split_once(':'));
        let (Some((action @ ("c" | "x"), prompt_id)), Some(message)) = (parts, accessible_callback_message(query))
        else {
            self.bot.answer_callback_query(&query.id, None, false).await?;
            return Ok(());
        };
        if prompt_id.contains(':') || query.from.id <= 0 {
            self.bot.answer_callback_query(&query.id, None, false).await?;
            return Ok(());
        }
        let chat_id = message.chat.id;
        let locale = self.settings.group_language_for(chat_id);
        let catalog = texts::group(locale);
        let Some(prompt) = self.db.take_kick_prompt(prompt_id, chat_id, query.from.id).await? else {
            let owner = self.db.kick_prompt_owner(prompt_id).await?;
            let text = if owner.is_some_and(|owner| owner != query.from.id) {
                catalog.kick_not_yours
            } else {
                catalog.kick_stale
            };
            self.bot.answer_callback_query(&query.id, Some(text), true).await?;
            return Ok(());
        };
        self.bot.answer_callback_query(&query.id, None, false).await?;
        let command_id = message
            .reply_to_message
            .as_ref()
            .map(|reply| reply.message_id)
            .filter(|&id| id != 0);
        if action == "x" {
            self.clear_prompt_cooldown(&prompt).await?;
            self.edit_and_expire_prompt(message, catalog.kick_cancelled, command_id, 5)
                .await;
            return Ok(());
        }

        let now = self.clock.unix_seconds();
        if now.saturating_sub(prompt.created_at) > KICK_PROMPT_TTL {
            self.edit_and_expire_prompt(message, catalog.kick_expired, command_id, 10)
                .await;
            return Ok(());
        }
        let guard = self.verifier.user_lock(chat_id, prompt.target_id).await;
        let target = member_user(&self.bot, chat_id, prompt.target_id).await;
        let target_link = texts::mention(target.id, &full_name(&target));
        let problem = if self.verifier.is_admin(chat_id, prompt.target_id).await {
            Some(catalog.kick_target_admin.to_owned())
        } else {
            self.kick_eligibility(chat_id, prompt.actor_id, prompt.target_id, now, &target_link)
                .await?
                .err()
        };
        if let Some(problem) = problem {
            self.clear_prompt_cooldown(&prompt).await?;
            let _ = self
                .bot
                .edit_message_text(chat_id, message.message_id, &problem, None)
                .await;
            return Ok(());
        }
        let anchor = (prompt.target_message_id != 0).then_some(prompt.target_message_id);
        let deleted = self
            .ban_and_purge(chat_id, &target, anchor, Some(prompt.actor_id), false)
            .await?;
        drop(guard);
        let actor = texts::mention(query.from.id, &full_name(&query.from));
        if let Some(command_id) = command_id {
            self.verifier.delete_later(chat_id, vec![command_id], 0);
        }
        if let Some(deleted) = deleted {
            self.learn_moderation_kick(chat_id, target.id, anchor, prompt.actor_id, RegistrySignal::Member)
                .await;
            self.bot
                .edit_message_text(
                    chat_id,
                    message.message_id,
                    &texts::kick_done_in(locale, &actor, &target_link, deleted),
                    None,
                )
                .await?;
            let title = message.chat.title.as_deref().unwrap_or_default();
            self.notify_dm(prompt.target_id, &texts::kicked_dm(&actor, title), None)
                .await;
            tracing::info!(
                chat_id,
                actor_id = prompt.actor_id,
                user_id = prompt.target_id,
                deleted,
                "member kick completed"
            );
        } else {
            self.clear_prompt_cooldown(&prompt).await?;
            self.bot
                .edit_message_text(
                    chat_id,
                    message.message_id,
                    &texts::kick_partial_in(locale, &actor, &target_link),
                    None,
                )
                .await?;
        }
        Ok(())
    }

    async fn clear_prompt_cooldown(&self, prompt: &KickPrompt) -> Result<(), DbError> {
        self.db
            .clear_cooldown(prompt.chat_id, prompt.actor_id, Some(prompt.cooldown_until))
            .await
    }

    async fn edit_and_expire_prompt(&self, message: &Message, text: &str, command_id: Option<i64>, delay: u64) {
        let _ = self
            .bot
            .edit_message_text(message.chat.id, message.message_id, text, None)
            .await;
        let mut ids = vec![message.message_id];
        ids.extend(command_id);
        self.verifier.delete_later(message.chat.id, ids, delay);
    }

    pub(super) async fn ban_and_purge(
        &self,
        chat_id: i64,
        target: &User,
        anchor: Option<i64>,
        actor_id: Option<i64>,
        admin_kick: bool,
    ) -> Result<Option<usize>, DbError> {
        if !self
            .ban_member_and_freeze(chat_id, target, actor_id, admin_kick)
            .await?
        {
            return Ok(None);
        }
        Ok(Some(self.purge_banned_member(chat_id, target.id, anchor).await?))
    }

    // A named moderator and an ordinary member have both been verified under the
    // member lock. Only an explicit reply in the source group can be evidence.
    async fn ban_and_collect_removal(
        &self,
        source: &Chat,
        target: &User,
        actor: i64,
        member: &User,
        at: i64,
        reply: Option<&Message>,
    ) -> Result<bool, DbError> {
        let requested_at = self.clock.unix_seconds();
        if !self.ban_member_and_freeze(source.id, target, Some(actor), true).await? {
            return Ok(false);
        }
        if self.can_collect_removal(source.id, at) {
            self.collect_removal(
                source,
                member,
                at,
                super::kick_teaching::Removal::Command { requested_at },
                reply,
            )
            .await;
        } else if crate::kick_history::enabled(&self.settings, source.id) {
            tracing::info!(kind = "command", reason = "stale_event", "kick teaching skipped");
        }
        Ok(true)
    }

    async fn ban_member_and_freeze(
        &self,
        chat_id: i64,
        target: &User,
        actor_id: Option<i64>,
        admin_kick: bool,
    ) -> Result<bool, DbError> {
        let Some(banned_at) = self.ban_member(chat_id, target, actor_id).await? else {
            return Ok(false);
        };
        if !target.is_bot {
            let event = if admin_kick {
                Event::Outcome("admin_kick")
            } else {
                Event::Action { freeze: true }
            };
            self.capture_feature(chat_id, target.id, banned_at, event).await;
        }
        Ok(true)
    }

    pub(super) async fn ban_member(
        &self,
        chat_id: i64,
        target: &User,
        actor_id: Option<i64>,
    ) -> Result<Option<i64>, DbError> {
        let result = if actor_id == Some(self.bot.id) && self.settings.llm_ban_enabled_for(chat_id) {
            self.bot.ban_and_revoke(chat_id, target.id).await
        } else {
            self.bot.ban_chat_member(chat_id, target.id, None).await
        };
        match result {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(error) => {
                tracing::warn!(chat_id, user_id = target.id, code = error.code, "member ban failed");
                return Ok(None);
            }
        }
        let banned_at = self.clock.unix_seconds();
        self.record_member_ban(chat_id, target, actor_id, banned_at).await?;
        Ok(Some(banned_at))
    }

    pub(super) async fn record_member_ban(
        &self,
        chat_id: i64,
        target: &User,
        actor_id: Option<i64>,
        banned_at: i64,
    ) -> Result<(), DbError> {
        self.db
            .record_ban(
                chat_id,
                target.id,
                &full_name(target),
                target.username.as_deref(),
                banned_at,
                actor_id,
            )
            .await
    }

    pub(super) async fn purge_banned_member(
        &self,
        chat_id: i64,
        user_id: i64,
        anchor: Option<i64>,
    ) -> Result<usize, DbError> {
        let deleted = self.purge_messages(chat_id, user_id, anchor).await?;
        self.db.clear_failures(chat_id, user_id).await?;
        Ok(deleted)
    }

    async fn ban_channel(
        &self,
        message: &Message,
        channel_id: i64,
        title: Option<&str>,
        anchor: Option<i64>,
        actor_id: i64,
        signal: RegistrySignal,
    ) -> HandlerResult {
        let chat_id = message.chat.id;
        let locale = self.settings.group_language_for(chat_id);
        let epoch = if signal == RegistrySignal::AdminConfirmation
            && targets::explicit_reply(message).is_some_and(|reply| Some(reply.message_id) == anchor)
        {
            Some(self.kick_epoch(chat_id, channel_id).await.unwrap_or(-1))
        } else {
            None
        };
        if self
            .ban_sender_and_purge(chat_id, channel_id, title, anchor, None)
            .await?
            .is_none()
        {
            self.reply_temp(message, texts::group(locale).kick_failed, REPLY_TTL)
                .await;
            return Ok(());
        }
        self.learn_admin_kick(message, channel_id, anchor, actor_id, signal, epoch)
            .await;
        let id_text = channel_id.to_string();
        let label = title.filter(|title| !title.is_empty()).unwrap_or(&id_text);
        self.reply_temp(message, &texts::channel_banned_in(locale, label), REPLY_TTL)
            .await;
        Ok(())
    }

    pub(super) async fn ban_sender_and_purge(
        &self,
        chat_id: i64,
        channel_id: i64,
        title: Option<&str>,
        anchor: Option<i64>,
        actor_id: Option<i64>,
    ) -> Result<Option<usize>, DbError> {
        match self.bot.ban_chat_sender_chat(chat_id, channel_id).await {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(error) => {
                tracing::warn!(chat_id, channel_id, code = error.code, "sender chat ban failed");
                return Ok(None);
            }
        }
        let id_text = channel_id.to_string();
        let label = title.filter(|title| !title.is_empty()).unwrap_or(&id_text);
        self.db
            .record_ban(chat_id, channel_id, label, None, self.clock.unix_seconds(), actor_id)
            .await?;
        Ok(Some(self.purge_messages(chat_id, channel_id, anchor).await?))
    }

    pub(super) async fn learn_moderation_kick(
        &self,
        chat_id: i64,
        user_id: i64,
        anchor: Option<i64>,
        actor_id: i64,
        signal: RegistrySignal,
    ) {
        if self.settings.moderation_mode_for(chat_id) != ModerationMode::Off
            && let Err(error) = self
                .moderation
                .learn_kick(chat_id, user_id, anchor, actor_id, signal, self.clock.unix_seconds())
                .await
        {
            tracing::warn!(chat_id, user_id, %error, "could not record moderation learning from kick");
        }
    }

    async fn kick_epoch(&self, chat_id: i64, user_id: i64) -> Option<i64> {
        match self.db.learner_unban_epoch(chat_id, user_id).await {
            Ok(epoch) => Some(epoch),
            Err(error) => {
                tracing::warn!(chat_id, user_id, %error, "could not read unban epoch for admin kick");
                None
            }
        }
    }

    async fn learn_admin_kick(
        &self,
        message: &Message,
        target: i64,
        anchor: Option<i64>,
        actor: i64,
        signal: RegistrySignal,
        unban_epoch: Option<i64>,
    ) {
        let chat_id = message.chat.id;
        let anchor = anchor.map(|id| crate::moderation::KickReply {
            id,
            message: targets::explicit_reply(message).filter(|reply| reply.message_id == id),
            unban_epoch,
        });
        if let Err(error) = self
            .moderation
            .learn_kick_with_reply(chat_id, target, anchor, actor, signal, self.clock.unix_seconds())
            .await
        {
            tracing::warn!(chat_id,user_id=target,%error,"could not record moderation learning from kick");
        }
    }

    async fn purge_messages(&self, chat_id: i64, user_id: i64, anchor: Option<i64>) -> Result<usize, DbError> {
        let ids = self.messages_to_purge(chat_id, user_id, anchor).await?;
        self.delete_purge_messages(chat_id, &ids).await
    }

    async fn messages_to_purge(&self, chat_id: i64, user_id: i64, anchor: Option<i64>) -> Result<Vec<i64>, DbError> {
        let since = self.clock.unix_seconds().saturating_sub(48 * 3_600);
        let mut ids = self
            .db
            .user_messages(chat_id, user_id, since, 200)
            .await?
            .into_iter()
            .collect::<BTreeSet<_>>();
        ids.extend(anchor);
        Ok(ids.into_iter().collect())
    }

    async fn delete_purge_messages(&self, chat_id: i64, ids: &[i64]) -> Result<usize, DbError> {
        let mut deleted = 0;
        for chunk in ids.chunks(100) {
            match self.bot.delete_messages(chat_id, chunk).await {
                Ok(_) => deleted += chunk.len(),
                Err(error) => {
                    tracing::warn!(
                        chat_id,
                        code = error.code,
                        "bulk delete failed, trying messages individually"
                    );
                    for &message_id in chunk {
                        if self.bot.delete_message(chat_id, message_id).await.is_ok() {
                            deleted += 1;
                        }
                    }
                }
            }
        }
        self.db.forget_messages(chat_id, ids).await?;
        Ok(deleted)
    }

    pub(super) async fn notify_dm(&self, user_id: i64, text: &str, markup: Option<&InlineKeyboardMarkup>) {
        let options = SendMessageOptions {
            reply_markup: markup,
            ..SendMessageOptions::default()
        };
        if let Err(error) = self.bot.send_message(user_id, text, options).await {
            tracing::info!(user_id, code = error.code, "could not deliver Telegram direct message");
        }
    }
}

pub(super) fn callback_button(text: impl Into<String>, callback_data: String) -> InlineKeyboardButton {
    InlineKeyboardButton {
        text: text.into(),
        action: ButtonAction::CallbackData(callback_data),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn command_throttle_limits_one_member() {
        let mut throttle = CommandThrottle {
            limit: 2,
            ..CommandThrottle::default()
        };
        let message = Message::from_raw(json!({"chat":{"id":-10},"from":{"id":42}}));
        assert!(throttle.allow(&message));
        assert!(throttle.allow(&message));
        assert!(!throttle.allow(&message));
        assert!(throttle.allow(&Message::from_raw(json!({"chat":{"id":-10},"from":{"id":43}}))));
    }
}
