use std::collections::{HashMap, hash_map::Entry};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

use crate::config::ModerationMode;
use crate::db::join_rules::{JoinRuleBan, JoinRuleBanSource};
use crate::db::{BanRecord, DbError};
use crate::learner_features::Event;
use crate::tg::types::{
    ButtonAction, CallbackQuery, Chat, ChatMember, InlineKeyboardButton, InlineKeyboardMarkup, Message,
};

use super::commands::{REPLY_TTL, accessible_callback_message, callback_button};
use super::dispatch::{Dispatcher, HandlerResult};
use super::join::membership;
use super::targets::{Mention, actor_link, first_mention, full_name, is_anonymous_admin, lookup_handle, numeric_id};
use super::texts;

const BAN_PICKER_LIMIT: i64 = 10;

pub(super) fn join_rule_appeal_unban_data(rule: i64, chat: i64, user: i64, banned_at: i64) -> String {
    format!("jp:{}", Dispatcher::join_rule_stamp([rule, chat, user, banned_at]))
}

fn join_rule_unban_target(data: &str, prefix: &str) -> Option<(i64, i64, i64, Option<i64>, i64)> {
    let payload = data.strip_prefix(prefix)?;
    let review = prefix.starts_with("jx:");
    let (rule, chat, user, stamp, update_id) = if review || (prefix == "jp:" && !payload.contains(':')) {
        let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
        let ([rule, chat, user, stamp, rest @ ..], []) = bytes.as_chunks::<8>() else {
            return None;
        };
        let update_id = match (review, rest) {
            (false, []) => 0,
            (true, [id]) => i64::from_be_bytes(*id),
            _ => return None,
        };
        (
            i64::from_be_bytes(*rule),
            i64::from_be_bytes(*chat),
            i64::from_be_bytes(*user),
            Some(i64::from_be_bytes(*stamp)),
            update_id,
        )
    } else {
        let mut parts = payload.split(':');
        let rule = parts.next()?.parse().ok()?;
        let chat = parts.next()?.parse().ok()?;
        let user = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        (rule, chat, user, None, 0)
    };
    (rule > 0 && chat < 0 && user > 0 && update_id >= 0 && (!review || stamp.is_some_and(|at| at > 0)))
        .then_some((rule, chat, user, stamp, update_id))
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
        if is_anonymous_admin(message) {
            if !self.require_anonymous_moderation_rights(message).await {
                return Ok(());
            }
        } else {
            let mut allowed = false;
            if let Some(user) = message.from.as_ref().filter(|user| user.id > 0 && !user.is_bot) {
                allowed = self.verifier.can_moderate(chat_id, user.id).await;
            }
            if !allowed {
                let locale = self.settings.group_language_for(chat_id);
                self.reply_temp(message, texts::group(locale).permission_denied, REPLY_TTL)
                    .await;
                return Ok(());
            }
        }

        let query = args.trim();
        let (user_id, unknown) = match first_mention(message) {
            Some(Mention::User(user)) => (Some(user.id), query),
            Some(Mention::Handle(handle)) => (lookup_handle(&self.bot, &self.db, chat_id, handle).await?, handle),
            None if query.is_empty() => {
                let rows = self.db.recent_bans(chat_id, BAN_PICKER_LIMIT).await?;
                if rows.is_empty() {
                    self.reply_temp(message, texts::UNBAN_LIST_EMPTY, REPLY_TTL).await;
                } else {
                    self.unban_picker(message, &rows, texts::UNBAN_LIST_TITLE).await;
                }
                return Ok(());
            }
            None => {
                if let Some(id) = query.split_whitespace().next().and_then(numeric_id) {
                    (Some(id), query)
                } else {
                    let rows = self.db.find_bans(chat_id, query, BAN_PICKER_LIMIT).await?;
                    if rows.len() > 1 {
                        self.unban_picker(message, &rows, texts::UNBAN_PICK).await;
                        return Ok(());
                    }
                    (rows.first().map(|row| row.user_id), query)
                }
            }
        };
        let Some(user_id) = user_id.filter(|&id| id != 0) else {
            self.reply_temp(message, &texts::unban_unknown(unknown), REPLY_TTL)
                .await;
            return Ok(());
        };
        let result = self.unban(&message.chat, user_id, &actor_link(message)).await?;
        self.reply_temp(message, &result, 15).await;
        Ok(())
    }

    pub(super) async fn on_unban_button(&self, query: &CallbackQuery, data: &str) -> HandlerResult {
        let target = data
            .strip_prefix("ub:")
            .and_then(|id| id.trim().parse::<i64>().ok())
            .filter(|&id| id != 0);
        let (Some(target), Some(message)) = (target, accessible_callback_message(query)) else {
            self.bot.answer_callback_query(&query.id, None, false).await?;
            return Ok(());
        };
        if query.from.id <= 0 || query.from.is_bot || !self.verifier.can_moderate(message.chat.id, query.from.id).await
        {
            self.bot
                .answer_callback_query(&query.id, Some(texts::ADMIN_ONLY_COMMAND), true)
                .await?;
            return Ok(());
        }
        self.bot.answer_callback_query(&query.id, None, false).await?;
        let actor = texts::mention(query.from.id, &full_name(&query.from));
        let result = self.unban(&message.chat, target, &actor).await?;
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
        let Some((rule_id, chat_id, user_id, card_banned_at, update_id)) = join_rule_unban_target(data, prefix) else {
            return self.reject_join_rule_unban(query).await;
        };
        if query.from.id <= 0 || query.from.is_bot || !self.settings.chat_allowed(chat_id) {
            return self.reject_join_rule_unban(query).await;
        }
        let review = prefix.starts_with("jx:");
        let same_chat = review && chat_id == message.chat.id;
        let actor = texts::mention(query.from.id, &full_name(&query.from));
        let guard = self.verifier.user_lock(chat_id, user_id).await;
        if same_chat || !self.has_current_moderation_rights(chat_id, query.from.id).await {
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
            let (failure, name) = if ban {
                (self.ban_from_join_review(row.ban, query.from.id).await, String::new())
            } else {
                let (status, name) = self.release_ban(chat_id, user_id, true, Some(row.owns_mute)).await?;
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
        let Some(ban) = self.db.join_rule_ban(rule_id, chat_id, user_id).await? else {
            return self.reject_join_rule_unban(query).await;
        };
        let source = self.db.join_rule_ban_source(ban).await?;
        let owned = matches!(source, JoinRuleBanSource::Rule | JoinRuleBanSource::Pending);
        if !owned {
            return self.reject_join_rule_unban(query).await;
        }
        if prefix == "jp:" && !self.db.has_join_rule_appeal(ban, card_banned_at).await? {
            return self.join_rule_callback(query, texts::LEARNER_STALE).await;
        }
        let (status, name) = self
            .release_ban(chat_id, user_id, source == JoinRuleBanSource::Pending, None)
            .await?;
        drop(guard);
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

    async fn ban_from_join_review(&self, ban: JoinRuleBan, actor: i64) -> Option<&'static str> {
        match self.bot.ban_chat_member(ban.chat, ban.user, None).await {
            Ok(true) => {
                let result = self.db.record_review_ban(ban, actor, self.clock.unix_seconds()).await;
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
                    .release_ban(ban.chat, ban.user, source == JoinRuleBanSource::Pending, None)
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

    async fn unban_picker(&self, message: &Message, rows: &[BanRecord], title: &str) {
        let rows = rows
            .iter()
            .map(|row| {
                let id = row.user_id.to_string();
                let name = row.name.as_deref().filter(|name| !name.is_empty()).unwrap_or(&id);
                let label = texts::unban_picker_label(name, row.username.as_deref());
                vec![callback_button(label, format!("ub:{}", row.user_id))]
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

    async fn unban(&self, chat: &Chat, user_id: i64, actor: &str) -> Result<String, DbError> {
        let chat_id = chat.id;
        let guard = self.verifier.user_lock(chat_id, user_id).await;
        let (status, name) = self.release_ban(chat_id, user_id, false, None).await?;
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
        review_owns_mute: Option<bool>,
    ) -> Result<(UnbanStatus, String), DbError> {
        let ban = self.db.ban_record(chat_id, user_id).await?;
        // Return plain text so the command and identity cards each escape the name once.
        let has_record = ban.is_some();
        let mut name = ban.and_then(|ban| ban.name).unwrap_or_default();
        let (banned, verification_mute) = if user_id < 0 {
            (true, false)
        } else if let Some(member) = self.release_target_member(chat_id, user_id).await {
            if pending_rule && name.is_empty() {
                name = full_name(&member.user);
            }
            let banned = member.status == "kicked";
            let verification_mute = member.is_member && crate::gate::permissions::is_verification_mute(&member);
            let foreign = review_owns_mute.is_some_and(|owns| !owns || !verification_mute);
            if (pending_rule && banned && member.until_date != Some(0))
                || (foreign && member.is_member && member.status == "restricted")
            {
                return Ok((UnbanStatus::Failed, name));
            }
            (banned, verification_mute)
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
            self.settle_unban(chat_id, user_id, verification_mute).await?;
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
        self.settle_unban(chat_id, user_id, false).await?;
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

    async fn release_target_member(&self, chat_id: i64, user_id: i64) -> Option<ChatMember> {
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

    async fn settle_unban(&self, chat: i64, user: i64, restore: bool) -> Result<(), DbError> {
        let now = self.clock.unix_seconds();
        let reason = texts::JOIN_RULE_UNBAN_REASON;
        if user > 0
            && let Some(suspended) = self.db.finish_join_rule_unban(chat, user, now, reason, restore).await?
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

enum UnbanStatus {
    Released,
    AlreadyReleased,
    Failed,
}
