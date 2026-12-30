use std::collections::{HashMap, hash_map::Entry};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

use crate::config::ModerationMode;
use crate::db::join_rules::{JoinRuleBan, JoinRuleBanSource, PendingJoinRuleBan};
use crate::db::{BanRecord, DbError};
use crate::learner_features::Event;
use crate::tg::types::{
    ButtonAction, CallbackQuery, Chat, ChatMember, InlineKeyboardButton, InlineKeyboardMarkup, Message,
};

use super::commands::{REPLY_TTL, accessible_callback_message, callback_button};
use super::dispatch::{Dispatcher, HandlerResult, is_group};
use super::join::membership;
use super::targets::{Mention, actor_link, first_mention, full_name, is_anonymous_admin, lookup_handle, numeric_id};
use super::texts;

const BAN_PICKER_LIMIT: i64 = 10;

pub(super) fn forwarded(message: &Message) -> bool {
    message.is_automatic_forward
        || [
            "forward_origin",
            "forward_from",
            "forward_from_chat",
            "forward_from_message_id",
            "forward_sender_name",
            "forward_signature",
            "forward_date",
        ]
        .iter()
        .any(|key| !message.raw[*key].is_null())
}

pub(super) fn owner_command_actor(message: &Message) -> Option<i64> {
    let actor = message.from.as_ref()?;
    if actor.id <= 0
        || actor.raw["is_bot"].as_bool() != Some(false)
        || (message.chat.kind == "private" && message.chat.id != actor.id)
        || (is_group(&message.chat) && message.chat.id >= 0)
        || forwarded(message)
        || message.is_service()
        || [
            "sender_chat",
            "sender_business_bot",
            "business_connection_id",
            "via_bot",
            "edit_date",
        ]
        .iter()
        .any(|key| !message.raw[*key].is_null())
    {
        return None;
    }
    Some(actor.id)
}

fn decode_fields<const N: usize>(payload: &str) -> Option<[i64; N]> {
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let (fields, []) = bytes.as_chunks::<8>() else {
        return None;
    };
    let fields: [[u8; 8]; N] = fields.try_into().ok()?;
    Some(fields.map(i64::from_be_bytes))
}

fn picker_target(data: &str, chat_id: i64) -> Option<(i64, Option<i64>)> {
    let payload = data.strip_prefix("ub:")?;
    if let Some(encoded) = payload.strip_prefix("2:") {
        let [chat, user, stamp] = decode_fields::<3>(encoded)?;
        return (chat == chat_id && user != 0).then_some((user, Some(stamp)));
    }
    let user = payload.trim().parse().ok()?;
    (user != 0).then_some((user, None))
}

struct RuleAction {
    rule_id: i64,
    chat_id: i64,
    user_id: i64,
    card_banned_at: Option<i64>,
    update_id: i64,
    unban_stamp: Option<i64>,
}

fn join_rule_unban_target(data: &str, prefix: &str) -> Option<RuleAction> {
    let payload = data.strip_prefix(prefix)?;
    let review = prefix.starts_with("jx:");
    // A legacy rule numbered 2 has a second separator after its chat ID.
    let versioned = payload.strip_prefix("2:").filter(|rest| !rest.contains(':'));
    let (rule_id, chat_id, user_id, card_banned_at, update_id, unban_stamp) = match (prefix, versioned) {
        ("ju:", Some(encoded)) => {
            let [rule, chat, user, stamp] = decode_fields::<4>(encoded)?;
            (rule, chat, user, None, 0, Some(stamp))
        }
        ("jp:", Some(encoded)) => {
            let [rule, chat, user, at, stamp] = decode_fields::<5>(encoded)?;
            (rule, chat, user, Some(at), 0, Some(stamp))
        }
        ("jp:", None) if !payload.contains(':') => {
            let [rule, chat, user, at] = decode_fields::<4>(payload)?;
            (rule, chat, user, Some(at), 0, None)
        }
        _ if review => {
            let [rule, chat, user, at, update_id] = decode_fields::<5>(payload)?;
            (rule, chat, user, Some(at), update_id, None)
        }
        _ => {
            let mut parts = payload.split(':');
            let rule = parts.next()?.parse().ok()?;
            let chat = parts.next()?.parse().ok()?;
            let user = parts.next()?.parse().ok()?;
            if parts.next().is_some() {
                return None;
            }
            (rule, chat, user, None, 0, None)
        }
    };
    (rule_id > 0
        && chat_id < 0
        && user_id > 0
        && update_id >= 0
        && (!review || card_banned_at.is_some_and(|at| at > 0)))
    .then_some(RuleAction {
        rule_id,
        chat_id,
        user_id,
        card_banned_at,
        update_id,
        unban_stamp,
    })
}

fn join_rule_bulk_unban_target(data: &str) -> Option<(i64, Option<String>)> {
    fn positive_id(raw: &str) -> Option<i64> {
        raw.parse().ok().filter(|&id| id > 0)
    }

    let payload = data.strip_prefix("jb:")?;
    let Some((rule, scope)) = payload.split_once(':') else {
        return Some((positive_id(payload)?, None));
    };
    let (raid, started_at) = scope.split_once(':')?;
    let (raid, started_at) = (positive_id(raid)?, positive_id(started_at)?);
    Some((positive_id(rule)?, Some(format!("{raid}:{started_at}"))))
}

impl Dispatcher {
    pub(crate) fn join_rule_stamp<const N: usize>(fields: [i64; N]) -> String {
        URL_SAFE_NO_PAD.encode(fields.map(i64::to_be_bytes).as_flattened())
    }

    pub(super) async fn cmd_unban(&self, message: &Message, args: &str) -> HandlerResult {
        if !self.command_allowed(message) {
            return Ok(());
        }
        let chat_id = message.chat.id;
        let mut tokens = args.split_whitespace();
        let first = tokens.next().unwrap_or_default();
        let second = tokens.next();
        let local = is_group(&message.chat) && self.settings.chat_allowed(chat_id);
        let numeric = numeric_id(first);
        let channel = numeric.filter(|&id| id < 0);
        // Reserve group IDs and multi-argument numeric commands before resolving
        // mentions or names. A malformed group command must never unban a channel.
        if !local
            || (second.is_some() && (first.starts_with('-') || numeric.is_some()))
            || channel.is_some_and(|id| {
                id == chat_id || self.settings.admin_chat_id == Some(id) || self.settings.allowed_chat_ids.contains(&id)
            })
        {
            let Some(actor) = owner_command_actor(message) else {
                return Ok(());
            };
            let text = match (channel, second.and_then(numeric_id), tokens.next()) {
                (Some(chat), Some(user), None) if user > 0 => {
                    self.owner_unban(chat, user, actor, &actor_link(message), message.date)
                        .await?
                }
                _ if self.is_unban_owner(actor).await => texts::OWNER_UNBAN_USAGE,
                _ => return Ok(()),
            };
            self.send_to_message(message, text, None, false).await?;
            return Ok(());
        }

        let mention = first_mention(message);
        let mut owner_actor = None;
        if is_anonymous_admin(message) {
            if !self.require_anonymous_moderation_rights(message).await {
                return Ok(());
            }
        } else {
            let mut allowed = false;
            if message.sender_chat.is_none()
                && let Some(user) = message.from.as_ref().filter(|user| user.id > 0 && !user.is_bot)
            {
                allowed = self.verifier.can_moderate(chat_id, user.id).await;
            }
            if !allowed {
                if self.settings.admin_chat_id == Some(chat_id) {
                    if let Some(actor) = owner_command_actor(message)
                        && self.is_unban_owner(actor).await
                    {
                        self.send_to_message(message, texts::OWNER_UNBAN_USAGE, None, false)
                            .await?;
                    }
                    return Ok(());
                }
                // An explicit user needs no lookup before the locked authorization.
                // Authorize lists and searches before reading any member information.
                let direct = matches!(mention, Some(Mention::User(_)))
                    || (mention.is_none() && numeric.is_some_and(|id| id > 0));
                if channel.is_none()
                    && let Some(actor) = owner_command_actor(message)
                    && (direct || self.owner_can_unban(actor, chat_id).await)
                {
                    owner_actor = Some(actor);
                } else {
                    let locale = self.settings.group_language_for(chat_id);
                    self.reply_temp(message, texts::group(locale).permission_denied, REPLY_TTL)
                        .await;
                    return Ok(());
                }
            }
        }

        let query = args.trim();
        let (user_id, unknown) = match mention {
            Some(Mention::User(user)) => (Some(user.id), query),
            Some(Mention::Handle(handle)) => (lookup_handle(&self.bot, &self.db, chat_id, handle).await?, handle),
            None if query.is_empty() => {
                let rows = self.db.unban_choices(chat_id, None, BAN_PICKER_LIMIT).await?;
                if rows.is_empty() {
                    self.reply_temp(message, texts::UNBAN_LIST_EMPTY, REPLY_TTL).await;
                } else {
                    self.unban_picker(message, &rows, texts::UNBAN_LIST_TITLE).await;
                }
                return Ok(());
            }
            None => {
                if let Some(id) = numeric {
                    (Some(id), query)
                } else {
                    let rows = self.db.unban_choices(chat_id, Some(query), BAN_PICKER_LIMIT).await?;
                    if rows.len() > 1 {
                        self.unban_picker(message, &rows, texts::UNBAN_PICK).await;
                        return Ok(());
                    }
                    (rows.first().map(|(row, _)| row.user_id), query)
                }
            }
        };
        let Some(user_id) = user_id.filter(|&id| id != 0) else {
            self.reply_temp(message, &texts::unban_unknown(unknown), REPLY_TTL)
                .await;
            return Ok(());
        };
        let actor = actor_link(message);
        if let Some(id) = owner_actor {
            let result = self.owner_unban(chat_id, user_id, id, &actor, message.date).await?;
            self.reply_temp(message, result, 15).await;
        } else {
            let guard = self.verifier.user_lock(chat_id, user_id).await;
            let authority = match owner_command_actor(message) {
                Some(id) => UnbanAuthority::ModeratorCommand(id, message.date),
                None => UnbanAuthority::Moderator,
            };
            let result = self.unban(&message.chat, user_id, &actor, authority, guard).await?;
            self.reply_temp(message, &result, 15).await;
        }
        Ok(())
    }

    async fn owner_unban(
        &self,
        chat_id: i64,
        user_id: i64,
        actor_id: i64,
        actor: &str,
        at: i64,
    ) -> Result<&'static str, DbError> {
        if user_id <= 0 {
            return Ok(texts::OWNER_UNBAN_DENIED);
        }
        let guard = self.verifier.user_lock(chat_id, user_id).await;
        if !self.owner_can_unban(actor_id, chat_id).await {
            return Ok(texts::OWNER_UNBAN_DENIED);
        }
        let (status, _) = self
            .release_ban(chat_id, user_id, false, None, UnbanAuthority::OwnerCommand(at))
            .await?;
        drop(guard);
        Ok(match status {
            UnbanStatus::Failed => texts::OWNER_UNBAN_FAILED,
            UnbanStatus::AlreadyReleased => texts::OWNER_UNBAN_NOT_BANNED,
            UnbanStatus::Released => {
                self.notify_unban(chat_id, user_id, None, actor).await;
                texts::OWNER_UNBAN_DONE
            }
        })
    }

    // The caller has checked the actor and holds the member lock. Only local
    // moderators can use legacy buttons without a versioned ban.
    async fn unban_card_authority(
        &self,
        chat_id: i64,
        user_id: i64,
        owner_override: bool,
        stamp: Option<i64>,
    ) -> Result<Option<UnbanAuthority>, DbError> {
        if stamp.is_some() && self.db.ban_stamp(chat_id, user_id).await? != stamp {
            return Ok(None);
        }
        Ok(if owner_override {
            stamp.map(UnbanAuthority::OwnerCard)
        } else {
            Some(UnbanAuthority::Moderator)
        })
    }

    pub(super) async fn on_unban_button(&self, query: &CallbackQuery, data: &str) -> HandlerResult {
        let Some(message) = accessible_callback_message(query) else {
            self.bot.answer_callback_query(&query.id, None, false).await?;
            return Ok(());
        };
        let chat_id = message.chat.id;
        if query.from.id <= 0
            || query.from.is_bot
            || !is_group(&message.chat)
            || !self.settings.chat_allowed(chat_id)
            || forwarded(message)
        {
            return self.reject_join_rule_unban(query).await;
        }
        let Some((target, stamp)) = picker_target(data, chat_id) else {
            return self.join_rule_callback(query, texts::OWNER_UNBAN_STALE).await;
        };
        let actor = texts::mention(query.from.id, &full_name(&query.from));
        let guard = self.verifier.user_lock(chat_id, target).await;
        let owner_override = !self.verifier.can_moderate(chat_id, query.from.id).await;
        if owner_override
            && (target <= 0
                || query.from.raw["is_bot"].as_bool() != Some(false)
                || !self.owner_can_unban(query.from.id, chat_id).await)
        {
            return self.reject_join_rule_unban(query).await;
        }
        let Some(authority) = self
            .unban_card_authority(chat_id, target, owner_override, stamp)
            .await?
        else {
            return self.join_rule_callback(query, texts::OWNER_UNBAN_STALE).await;
        };
        self.bot.answer_callback_query(&query.id, None, false).await?;
        let result = self.unban(&message.chat, target, &actor, authority, guard).await?;
        let _ = self
            .bot
            .edit_message_text(message.chat.id, message.message_id, &result, None)
            .await;
        self.verifier
            .delete_later(message.chat.id, vec![message.message_id], 15);
        Ok(())
    }

    pub(super) async fn on_rule_member_action(&self, query: &CallbackQuery, data: &str, prefix: &str) -> HandlerResult {
        let Some(message) =
            accessible_callback_message(query).filter(|message| self.settings.admin_chat_id == Some(message.chat.id))
        else {
            return self.reject_join_rule_unban(query).await;
        };
        let Some(RuleAction {
            rule_id,
            chat_id,
            user_id,
            card_banned_at,
            update_id,
            unban_stamp,
        }) = join_rule_unban_target(data, prefix)
        else {
            return self.reject_join_rule_unban(query).await;
        };
        if query.from.id <= 0 || query.from.is_bot || !self.settings.chat_allowed(chat_id) {
            return self.reject_join_rule_unban(query).await;
        }
        let review = prefix.starts_with("jx:");
        if (review && chat_id == message.chat.id) || (!review && forwarded(message)) {
            return self.reject_join_rule_unban(query).await;
        }
        let actor = texts::mention(query.from.id, &full_name(&query.from));
        let guard = self.verifier.user_lock(chat_id, user_id).await;
        let owner_override = !self.has_current_moderation_rights(chat_id, query.from.id).await;
        if owner_override
            && (review
                || query.from.raw["is_bot"].as_bool() != Some(false)
                || !self.owner_can_unban(query.from.id, chat_id).await)
        {
            return self.reject_join_rule_unban(query).await;
        }
        if review {
            let pending = self.db.pending_review(chat_id, user_id).await?;
            let Some(row) = pending.filter(|p| {
                p.ban.rule_id == rule_id && card_banned_at == Some(p.ban.banned_at) && p.update_id == update_id
            }) else {
                self.bot
                    .answer_callback_query(&query.id, Some(texts::DONE), false)
                    .await?;
                return Ok(());
            };
            let ban = prefix == "jx:b:";
            let human = query.from.raw["is_bot"] == false
                && query.from.id != self.bot.id
                && query.from.id != user_id
                && !matches!(query.from.id, 1_087_968_824 | 136_817_688 | 777_000)
                && !forwarded(message)
                && crate::learner_features::enabled(&self.settings, chat_id)
                && !self.settings.is_profile_attribution_test_chat(chat_id);
            let (failure, name) = if ban {
                (
                    self.ban_from_join_review(row.ban, query.from.id, human.then_some(update_id))
                        .await,
                    String::new(),
                )
            } else {
                let (status, name) = self
                    .release_ban(chat_id, user_id, true, Some((row, human)), UnbanAuthority::Moderator)
                    .await?;
                (
                    matches!(status, UnbanStatus::Failed).then_some(texts::JOIN_REVIEW_RELEASE_FAILED),
                    name,
                )
            };
            drop(guard);
            if let Some(text) = failure {
                return self.join_rule_callback(query, text).await;
            }
            let clear = InlineKeyboardMarkup::default();
            let answer = self.bot.answer_callback_query(&query.id, None, false).await;
            let identity = texts::CardIdentity::resolve(&self.db, &self.bot, chat_id, "", user_id, &name).await;
            let text = texts::join_rule_review_decided(&identity, &actor, ban);
            self.bot
                .edit_message_text(message.chat.id, message.message_id, &text, Some(&clear))
                .await?;
            return answer.map(drop).map_err(Into::into);
        }
        let Some(authority) = self
            .unban_card_authority(chat_id, user_id, owner_override, unban_stamp)
            .await?
        else {
            return self.join_rule_callback(query, texts::OWNER_UNBAN_STALE).await;
        };
        let Some(ban) = self.db.join_rule_ban(rule_id, chat_id, user_id).await? else {
            return self.reject_join_rule_unban(query).await;
        };
        let source = self.db.join_rule_ban_source(ban).await?;
        // A versioned notice or appeal was issued for a recorded rule ban.
        // A later pending intent for the same member is a different action.
        if unban_stamp.is_some() && source != JoinRuleBanSource::Rule {
            return self.join_rule_callback(query, texts::OWNER_UNBAN_STALE).await;
        }
        let owned = matches!(source, JoinRuleBanSource::Rule | JoinRuleBanSource::Pending);
        if !owned {
            return self.reject_join_rule_unban(query).await;
        }
        if prefix == "jp:" && !self.db.has_join_rule_appeal(ban, card_banned_at).await? {
            return self.join_rule_callback(query, texts::LEARNER_STALE).await;
        }
        let (status, name) = self
            .release_ban(chat_id, user_id, source == JoinRuleBanSource::Pending, None, authority)
            .await?;
        drop(guard);
        if owner_override && matches!(status, UnbanStatus::AlreadyReleased) {
            return self.join_rule_callback(query, texts::OWNER_UNBAN_NOT_BANNED).await;
        }
        if matches!(status, UnbanStatus::Failed) {
            self.bot
                .answer_callback_query(&query.id, Some(texts::MOD_ACTION_FAILED), true)
                .await?;
            return Ok(());
        }
        let answer = self.bot.answer_callback_query(&query.id, None, false).await;
        let identity = texts::CardIdentity::resolve(&self.db, &self.bot, chat_id, "", user_id, &name).await;
        let edit = self
            .bot
            .edit_message_text(
                message.chat.id,
                message.message_id,
                &texts::join_rule_notice_unbanned(rule_id, &identity),
                Some(&InlineKeyboardMarkup::default()),
            )
            .await;
        if matches!(status, UnbanStatus::Released) {
            self.notify_unban(chat_id, user_id, None, &actor).await;
        }
        answer?;
        edit?;
        Ok(())
    }

    async fn ban_from_join_review(
        &self,
        ban: JoinRuleBan,
        actor: i64,
        feedback_update: Option<i64>,
    ) -> Option<&'static str> {
        match self.bot.ban_chat_member(ban.chat, ban.user, None).await {
            Ok(true) => {
                let result = self
                    .db
                    .record_review_ban(ban, actor, self.clock.unix_seconds(), feedback_update)
                    .await;
                result.err().map(|_| texts::JOIN_REVIEW_UNRECORDED)
            }
            Ok(false) => Some(texts::JOIN_REVIEW_DECLINED),
            Err(error) if matches!(error.code, 400 | 403 | 429) => Some(texts::JOIN_REVIEW_DECLINED),
            Err(_) => Some(texts::JOIN_REVIEW_UNKNOWN),
        }
    }

    pub(super) async fn on_join_rule_bulk_unban(&self, query: &CallbackQuery, data: &str) -> HandlerResult {
        let Some(message) = accessible_callback_message(query) else {
            return self.join_rule_callback(query, texts::LEARNER_STALE).await;
        };
        if self.settings.admin_chat_id != Some(message.chat.id)
            || query.from.id <= 0
            || query.from.is_bot
            || !self.learner_admin(message.chat.id, query.from.id).await
        {
            return self.reject_join_rule_unban(query).await;
        }
        let Some((rule, scope)) = join_rule_bulk_unban_target(data) else {
            return self.join_rule_callback(query, texts::LEARNER_STALE).await;
        };
        let guard = self.verifier.join_rule_ban_lock(rule).await;
        let now = self.clock.unix_seconds();
        let Some((candidates, suspended)) = self
            .db
            .prepare_join_rule_bulk_unban(rule, now, scope.as_deref(), texts::JOIN_RULE_UNBAN_REASON)
            .await?
        else {
            return self.join_rule_callback(query, texts::LEARNER_STALE).await;
        };
        drop(guard);
        if let Err(error) = self.bot.answer_callback_query(&query.id, None, false).await {
            tracing::debug!(rule, code = error.code, "could not acknowledge bulk unban callback");
        }
        if suspended {
            self.announce_join_rule_suspensions([rule], texts::JOIN_RULE_UNBAN_REASON)
                .await;
        }
        let (mut released, mut kept, mut rights_unavailable) = (0, 0, 0);
        let mut action_failed = false;
        let mut rights_by_chat = HashMap::new();
        for ban in candidates {
            if ban.chat >= 0 || ban.user <= 0 || !self.settings.chat_allowed(ban.chat) {
                continue;
            }
            let _guard = self.verifier.user_lock(ban.chat, ban.user).await;
            let source = self.db.join_rule_ban_source(ban).await?;
            let can_release = match source {
                JoinRuleBanSource::Rule | JoinRuleBanSource::Pending => {
                    let allowed = match rights_by_chat.entry(ban.chat) {
                        Entry::Occupied(entry) => *entry.get(),
                        Entry::Vacant(entry) => {
                            let allowed = match self.current_moderation_rights(ban.chat, query.from.id).await {
                                Ok(allowed) => Some(allowed),
                                Err(error) => {
                                    tracing::warn!(
                                        chat_id = ban.chat,
                                        code = error.code,
                                        "could not check bulk unban rights"
                                    );
                                    None
                                }
                            };
                            *entry.insert(allowed)
                        }
                    };
                    let Some(allowed) = allowed else {
                        rights_unavailable += 1;
                        continue;
                    };
                    allowed
                }
                JoinRuleBanSource::Independent => false,
                JoinRuleBanSource::Missing => continue,
            };
            if can_release {
                match self
                    .release_ban(
                        ban.chat,
                        ban.user,
                        source == JoinRuleBanSource::Pending,
                        None,
                        UnbanAuthority::Moderator,
                    )
                    .await?
                    .0
                {
                    UnbanStatus::Released => released += 1,
                    UnbanStatus::Failed => action_failed = true,
                    UnbanStatus::AlreadyReleased => {}
                }
            } else {
                match self.target_is_banned(ban.chat, ban.user).await {
                    Some(true) => kept += 1,
                    None => action_failed = true,
                    Some(false) => {}
                }
            }
        }
        self.send_to_message(
            message,
            &texts::join_rule_bulk_unban(rule, scope.is_some(), released, kept, rights_unavailable),
            None,
            false,
        )
        .await?;
        if action_failed {
            self.send_to_message(message, texts::MOD_ACTION_FAILED, None, false)
                .await?;
        }
        Ok(())
    }

    async fn reject_join_rule_unban(&self, query: &CallbackQuery) -> HandlerResult {
        self.bot
            .answer_callback_query(&query.id, Some(texts::ADMIN_ONLY_COMMAND), true)
            .await?;
        Ok(())
    }

    async fn unban_picker(&self, message: &Message, rows: &[(BanRecord, Option<i64>)], title: &str) {
        let rows = rows
            .iter()
            .map(|(row, stamp)| {
                let id = row.user_id.to_string();
                let name = row.name.as_deref().filter(|name| !name.is_empty()).unwrap_or(&id);
                let label = texts::unban_picker_label(name, row.username.as_deref());
                let data = match stamp {
                    Some(stamp) => format!("ub:2:{}", Self::join_rule_stamp([message.chat.id, row.user_id, *stamp])),
                    None => format!("ub:{}", row.user_id),
                };
                vec![callback_button(label, data)]
            })
            .collect();
        let markup = InlineKeyboardMarkup { inline_keyboard: rows };
        match self.send_to_message(message, title, Some(&markup), true).await {
            Ok(sent) => self
                .verifier
                .delete_later(message.chat.id, vec![message.message_id, sent.message_id], 300),
            Err(error) => tracing::warn!(
                chat_id = message.chat.id,
                code = error.code,
                "could not send unban picker"
            ),
        }
    }

    async fn unban(
        &self,
        chat: &Chat,
        user_id: i64,
        actor: &str,
        authority: UnbanAuthority,
        guard: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<String, DbError> {
        let chat_id = chat.id;
        let (status, name) = self.release_ban(chat_id, user_id, false, None, authority).await?;
        drop(guard);
        let label = if name.is_empty() {
            format!("<code>{user_id}</code>")
        } else {
            texts::mention(user_id, &name)
        };
        Ok(match status {
            UnbanStatus::Failed => texts::unban_failed(&label),
            UnbanStatus::AlreadyReleased => texts::unban_not_banned(&label),
            UnbanStatus::Released => {
                if user_id > 0 {
                    self.notify_unban(chat_id, user_id, chat.title.as_deref(), actor).await;
                }
                texts::unban_done(&label)
            }
        })
    }

    // Caller holds the per-member lock across authorization, Telegram and local state changes.
    async fn release_ban(
        &self,
        chat_id: i64,
        user_id: i64,
        pending_rule: bool,
        review: Option<(PendingJoinRuleBan, bool)>,
        authority: UnbanAuthority,
    ) -> Result<(UnbanStatus, String), DbError> {
        let ban = self.db.ban_record(chat_id, user_id).await?;
        // Return plain text so the command and identity cards each escape the name once.
        let has_record = ban.is_some();
        let mut name = ban.and_then(|ban| ban.name).unwrap_or_default();
        let (banned, verification_mute, feedback) = if user_id < 0 {
            (true, false, None)
        } else if let Some(member) = self.release_target_member(chat_id, user_id).await {
            if pending_rule && name.is_empty() {
                name = full_name(&member.user);
            }
            let banned = member.status == "kicked";
            match authority {
                UnbanAuthority::OwnerCard(stamp) => {
                    if !self.owner_card_ban_is_current(chat_id, user_id, stamp, &member).await? {
                        let status = if banned {
                            UnbanStatus::Failed
                        } else {
                            UnbanStatus::AlreadyReleased
                        };
                        return Ok((status, name));
                    }
                }
                UnbanAuthority::OwnerCommand(at) if !banned => {
                    self.db
                        .invalidate_unban_stamp(chat_id, user_id, self.clock.unix_seconds())
                        .await?;
                    self.retract_native_kick(chat_id, &member, None, at).await;
                    return Ok((UnbanStatus::AlreadyReleased, name));
                }
                UnbanAuthority::ModeratorCommand(actor, at) if !banned && !has_record => {
                    self.retract_native_kick(chat_id, &member, Some(actor), at).await;
                }
                UnbanAuthority::OwnerCommand(_) | UnbanAuthority::ModeratorCommand(..) | UnbanAuthority::Moderator => {}
            }
            let verification_mute = member.is_member && crate::gate::permissions::is_verification_mute(&member);
            let foreign = review.is_some_and(|(row, _)| !row.owns_mute || !verification_mute);
            if (pending_rule && banned && member.until_date != Some(0))
                || (foreign && member.is_member && member.status == "restricted")
            {
                return Ok((UnbanStatus::Failed, name));
            }
            let feedback = review
                .filter(|(row, human)| {
                    *human && row.owns_mute && verification_mute && member.user.raw["is_bot"] == false
                })
                .map(|(row, _)| (row.ban, row.update_id));
            (banned, verification_mute, feedback)
        } else {
            return Ok((UnbanStatus::Failed, name));
        };
        let track_moderation = banned
            && self.settings.moderation_mode_for(chat_id) != ModerationMode::Off
            && (user_id < 0 || !self.db.has_current_join_rule_ban(chat_id, user_id).await?);
        let reversed_case = if track_moderation {
            self.db.latest_ban_case(chat_id, user_id).await?
        } else {
            None
        };
        if banned && !self.unban_target(chat_id, user_id).await? {
            return Ok((UnbanStatus::Failed, name));
        }
        if !banned {
            self.settle_unban(chat_id, user_id, verification_mute, feedback).await?;
            // An unrelated /unban in a peer group must not erase pool-wide evidence.
            if has_record || pending_rule {
                self.revoke_status_evidence(chat_id, user_id, self.clock.unix_seconds())
                    .await;
            }
        }
        self.db
            .undo_user_registry_evidence(chat_id, user_id, self.clock.unix_seconds())
            .await?;
        if !banned {
            if has_record {
                self.relabel_unbanned_kicks(chat_id, user_id).await;
            }
            self.capture_feature(
                chat_id,
                user_id,
                self.clock.unix_seconds(),
                Event::Reverse { min_age: 0 },
            )
            .await;
            return Ok((UnbanStatus::AlreadyReleased, name));
        }
        if track_moderation
            && let Err(error) = self
                .moderation
                .unban_learn(chat_id, user_id, reversed_case.as_ref(), self.clock.unix_seconds())
                .await
        {
            tracing::warn!(chat_id, user_id, %error, "could not retract moderation learning from unban");
        }
        tracing::info!(chat_id, user_id, "unban completed");
        Ok((UnbanStatus::Released, name))
    }

    pub(super) async fn unban_target(&self, chat_id: i64, user_id: i64) -> Result<bool, DbError> {
        let result = if user_id < 0 {
            self.bot.unban_chat_sender_chat(chat_id, user_id).await
        } else {
            self.bot.unban_chat_member(chat_id, user_id, true).await
        };
        if let Err(error) = &result {
            tracing::warn!(chat_id, user_id, code = error.code, "unban failed");
        }
        if !matches!(result, Ok(true))
            && (user_id <= 0
                || !self.db.has_current_join_rule_ban(chat_id, user_id).await?
                || self.target_is_banned(chat_id, user_id).await != Some(false))
        {
            return Ok(false);
        }
        self.revoke_status_evidence(chat_id, user_id, self.clock.unix_seconds())
            .await;
        self.settle_unban(chat_id, user_id, false, None).await?;
        self.relabel_unbanned_kicks(chat_id, user_id).await;
        self.capture_feature(
            chat_id,
            user_id,
            self.clock.unix_seconds(),
            Event::Reverse { min_age: 0 },
        )
        .await;
        self.db.clear_failures(chat_id, user_id).await?;
        self.db.clear_gate_strikes(chat_id, user_id).await?;
        Ok(true)
    }

    pub(super) async fn target_is_banned(&self, chat_id: i64, user_id: i64) -> Option<bool> {
        self.release_target_member(chat_id, user_id)
            .await
            .map(|member| member.status == "kicked")
    }

    pub(super) async fn release_target_member(&self, chat_id: i64, user_id: i64) -> Option<ChatMember> {
        match self.bot.get_chat_member(chat_id, user_id).await {
            Ok(member) if member.user.id == user_id && membership(&member).is_some() => Some(member),
            Ok(_) => None,
            Err(error) => {
                tracing::warn!(chat_id, user_id, code = error.code, "could not verify ban status");
                None
            }
        }
    }

    pub(super) async fn verify_pending_rule_ban(&self, ban: crate::db::join_rules::JoinRuleBan) -> bool {
        match self.verifier.pending_join_rule_ban_status(ban).await {
            Ok(status) => status == Some(true),
            Err(error) => {
                tracing::warn!(chat_id = ban.chat, user_id = ban.user, %error, "could not verify pending join rule ban");
                false
            }
        }
    }

    // Native removals can end in "left" without a local ban. Only explicit
    // commands can retract those samples. The owner was authorized under the lock.
    async fn retract_native_kick(&self, chat: i64, member: &ChatMember, moderator: Option<i64>, at: i64) {
        let user = member.user.id;
        let now = self.clock.unix_seconds();
        if at <= 0
            || member.user.raw["is_bot"] != false
            || !self
                .db
                .has_kick_teaching(chat, user, now)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "could not check native kick evidence");
                    false
                })
        {
            return;
        }
        if let Some(actor) = moderator
            && !tokio::time::timeout(
                std::time::Duration::from_secs(3),
                self.has_current_moderation_rights(chat, actor),
            )
            .await
            .unwrap_or(false)
        {
            return;
        }
        self.revoke_status_evidence(chat, user, at.min(now)).await;
    }

    pub(super) async fn revoke_status_evidence(&self, chat: i64, user: i64, at: i64) {
        if let Err(error) = crate::status::revoke(&self.db, &self.settings, chat, user, at).await {
            tracing::warn!(%error, "could not retract status evidence");
        }
    }

    async fn settle_unban(
        &self,
        chat: i64,
        user: i64,
        restore: bool,
        feedback: Option<(JoinRuleBan, i64)>,
    ) -> Result<(), DbError> {
        let now = self.clock.unix_seconds();
        let reason = texts::JOIN_RULE_UNBAN_REASON;
        if user > 0
            && let Some(suspended) = self
                .db
                .finish_join_rule_unban(chat, user, now, reason, restore, feedback)
                .await?
        {
            self.announce_join_rule_suspensions(suspended, reason).await;
        } else {
            self.suspend_join_rules_for_human(chat, user, now, reason).await;
            self.db.remove_ban(chat, user).await?;
        }
        Ok(())
    }

    async fn relabel_unbanned_kicks(&self, chat_id: i64, user_id: i64) {
        let now = self.clock.unix_seconds();
        if let Err(error) = self.db.learner_relabel_kicks(chat_id, user_id, now).await {
            tracing::warn!(chat_id, user_id, %error, "could not retract learner kick examples from unban");
        }
    }

    async fn notify_unban(&self, chat_id: i64, user_id: i64, title: Option<&str>, actor: &str) {
        let chat = self.bot.get_chat(chat_id).await.ok();
        let markup = chat.as_ref().and_then(|chat| {
            let url = chat
                .username
                .as_ref()
                .filter(|name| !name.is_empty())
                .map(|name| format!("https://t.me/{name}"))
                .or_else(|| chat.invite_link.clone())?;
            Some(InlineKeyboardMarkup {
                inline_keyboard: vec![vec![InlineKeyboardButton {
                    text: texts::BTN_REJOIN.to_owned(),
                    action: ButtonAction::Url(url),
                }]],
            })
        });
        let title = title
            .or_else(|| chat.as_ref().and_then(|chat| chat.title.as_deref()))
            .unwrap_or_default();
        self.notify_dm(user_id, &texts::unban_dm(actor, title), markup.as_ref())
            .await;
    }
}

enum UnbanAuthority {
    Moderator,
    ModeratorCommand(i64, i64),
    OwnerCommand(i64),
    OwnerCard(i64),
}

enum UnbanStatus {
    Released,
    AlreadyReleased,
    Failed,
}
