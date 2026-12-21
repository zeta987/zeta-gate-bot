//! A public deep link only identifies a request. Each transition also requires
//! the same moderator in their own private chat, and consumes the previous step.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::json;

use crate::tg::types::{ButtonAction, CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, Message};

use super::commands::{REPLY_TTL, accessible_callback_message, callback_button, central_fresh};
use super::dispatch::{Dispatcher, HandlerError, HandlerResult};
use super::probe::ordinary_probe_member;
use super::unban::{forwarded, owner_command_actor};
use super::{targets, texts};

pub(super) const TTL: i64 = 300;
const LIMIT: usize = 256;

pub(super) struct Picker {
    original: Message,
    actor: i64,
    handle: String,
    token: String,
    stage: Stage,
}

#[derive(PartialEq)]
enum Stage {
    Offered,
    Selecting(i32),
    Confirm { card: i64, user: i64 },
}

impl Picker {
    fn active(&self, now: i64) -> bool {
        (-5..TTL).contains(&now.saturating_sub(self.original.date))
    }
}

fn unmediated(message: &Message) -> bool {
    !forwarded(message)
        && [
            "sender_chat",
            "via_bot",
            "sender_business_bot",
            "business_connection_id",
            "edit_date",
            "external_reply",
            "reply_to_story",
            "quote",
        ]
        .iter()
        .all(|key| message.raw[*key].is_null())
}

impl Dispatcher {
    fn store_picker(&self, picker: Picker) -> bool {
        let mut entries = self.kick_pickers.lock().expect("kick pickers poisoned");
        let now = self.clock.unix_seconds();
        entries.retain(|p| p.active(now));
        if !picker.active(now)
            || entries.len() >= LIMIT
            || entries.iter().any(|p| {
                p.token == picker.token
                    || (p.actor == picker.actor && matches!(p.stage, Stage::Selecting(_)) && p.stage == picker.stage)
            })
        {
            return false;
        }
        entries.push(picker);
        true
    }

    fn take_picker(&self, actor: i64, matches: impl Fn(&Picker) -> bool) -> Option<Picker> {
        let mut entries = self.kick_pickers.lock().expect("kick pickers poisoned");
        let now = self.clock.unix_seconds();
        entries.retain(|p| p.active(now));
        let index = entries.iter().position(|p| p.actor == actor && matches(p))?;
        Some(entries.swap_remove(index))
    }

    pub(super) async fn picker_moderator(&self, chat: i64, actor: i64) -> bool {
        self.bot.probe_kick_member(chat, actor).await.is_ok_and(|(member, _)| {
            member.user.id == actor
                && member.user.raw["is_bot"] == false
                && (member.status == "creator" || member.status == "administrator" && member.can_restrict_members)
        })
    }

    pub(super) async fn offer_kick_picker(&self, message: &Message, handle: &str) -> HandlerResult {
        let chat = message.chat.id;
        let actor = message.from.as_ref().map_or(0, |user| user.id);
        if self.bot.username.is_empty()
            || !self.kick_picker_source(message, handle)
            || !central_fresh(message, self.clock.unix_seconds())
            || !self.picker_moderator(chat, actor).await
        {
            self.reply_temp(message, &texts::unban_unknown(&format!("@{handle}")), REPLY_TTL)
                .await;
            return Ok(());
        }
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).map_err(|_| HandlerError::Random)?;
        let token = URL_SAFE_NO_PAD.encode(random);
        let url = format!("https://t.me/{}?start=pick_{token}", self.bot.username);
        // Keep only what the normal kick path needs, including topic routing.
        let original = Message::from_raw(json!({
            "chat":{"id":chat, "type":message.chat.kind, "title":message.chat.title},
            "from":{"id":actor, "is_bot":false},
            "message_id":message.message_id, "date":message.date, "text":message.text,
            "is_topic_message":message.raw["is_topic_message"], "message_thread_id":message.raw["message_thread_id"]
        }));
        let picker = Picker {
            original,
            actor,
            handle: handle.to_owned(),
            token: token.clone(),
            stage: Stage::Offered,
        };
        if !self.store_picker(picker) {
            self.reply_temp(message, texts::PICK_INVALID, REPLY_TTL).await;
            return Ok(());
        }
        let markup = InlineKeyboardMarkup {
            inline_keyboard: vec![vec![InlineKeyboardButton {
                text: texts::PICK_OPEN.into(),
                action: ButtonAction::Url(url),
            }]],
        };
        match self
            .send_to_message(message, texts::PICK_OFFER, Some(&markup), true)
            .await
        {
            Ok(sent) => self
                .verifier
                .delete_later(chat, vec![message.message_id, sent.message_id], TTL as u64),
            Err(error) => {
                self.take_picker(actor, |p| p.token == token);
                return Err(error.into());
            }
        }
        Ok(())
    }

    pub(super) async fn start_kick_picker(&self, message: &Message, token: &str) -> HandlerResult {
        let actor = message.chat.id;
        if message.chat.kind != "private" || owner_command_actor(message) != Some(actor) || message.text.is_none() {
            return Ok(());
        }
        let Some(mut picker) = self.take_picker(actor, |p| p.token == token && p.stage == Stage::Offered) else {
            self.send_to_message(message, texts::PICK_INVALID, None, false).await?;
            return Ok(());
        };
        if !self.picker_moderator(picker.original.chat.id, actor).await {
            self.send_to_message(message, texts::PICK_INVALID, None, false).await?;
            return Ok(());
        }
        let mut random = [0_u8; 4];
        getrandom::fill(&mut random).map_err(|_| HandlerError::Random)?;
        let request = i32::from_be_bytes(random);
        let text = texts::pick_prompt(&picker.handle);
        picker.stage = Stage::Selecting(request);
        if request == 0 || !self.store_picker(picker) {
            self.send_to_message(message, texts::PICK_INVALID, None, false).await?;
            return Ok(());
        }
        if let Err(error) = self
            .bot
            .send_user_picker(actor, &text, texts::PICK_SELECT, request)
            .await
        {
            self.take_picker(actor, |p| p.token == token);
            return Err(error.into());
        }
        Ok(())
    }

    pub(super) async fn share_kick_user(&self, message: &Message) -> HandlerResult {
        let actor = message.chat.id;
        if message.chat.kind != "private"
            || actor <= 0
            || !message
                .from
                .as_ref()
                .is_some_and(|u| u.id == actor && u.raw["is_bot"] == false)
            || !unmediated(message)
        {
            return Ok(());
        }
        let shared = &message.raw["users_shared"];
        let request = shared["request_id"].as_i64().and_then(|v| i32::try_from(v).ok());
        let Some(mut picker) = request.and_then(|id| self.take_picker(actor, |p| p.stage == Stage::Selecting(id)))
        else {
            self.send_to_message(message, texts::PICK_INVALID, None, false).await?;
            return Ok(());
        };
        let chat = &picker.original.chat;
        let users = shared["users"].as_array().map(Vec::as_slice).unwrap_or_default();
        let target = if let [user] = users
            && let Some(id) = user["user_id"].as_i64()
            && id > 0
            && id != actor
            && id != self.bot.id
            && self.picker_moderator(chat.id, actor).await
            && let Ok((member, _)) = self.bot.probe_kick_member(chat.id, id).await
            && ordinary_probe_member(&member, id)
            && member
                .user
                .username
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(&picker.handle))
            && picker.active(self.clock.unix_seconds())
        {
            member.user
        } else {
            self.bot.remove_user_picker(actor, texts::PICK_INVALID).await?;
            return Ok(());
        };
        self.bot.remove_user_picker(actor, texts::PICK_REVIEW).await?;
        let preview = texts::pick_preview(
            chat.title.as_deref().unwrap_or_default(),
            chat.id,
            &targets::full_name(&target),
            &picker.handle,
            target.id,
        );
        let markup = InlineKeyboardMarkup {
            inline_keyboard: vec![vec![
                callback_button(texts::PICK_CONFIRM, format!("kp:yes:{}", picker.token)),
                callback_button(texts::BTN_KICK_CANCEL, format!("kp:no:{}", picker.token)),
            ]],
        };
        let sent = self.send_to_message(message, &preview, Some(&markup), false).await?;
        if sent.chat.id == actor && sent.message_id > 0 {
            picker.stage = Stage::Confirm {
                card: sent.message_id,
                user: target.id,
            };
            if !self.store_picker(picker) {
                self.bot
                    .edit_message_text(actor, sent.message_id, texts::PICK_INVALID, None)
                    .await?;
            }
        }
        Ok(())
    }

    pub(super) async fn on_pick_button(&self, query: &CallbackQuery, data: &str) -> HandlerResult {
        let actor = query.from.id;
        let parts = data.strip_prefix("kp:").and_then(|s| s.split_once(':'));
        let Some((
            confirm,
            picker @ Picker {
                stage: Stage::Confirm { card, user },
                ..
            },
        )) = accessible_callback_message(query).and_then(|message| {
            let (action @ ("yes" | "no"), token) = parts? else {
                return None;
            };
            if actor <= 0
                || query.from.raw["is_bot"] != false
                || message.chat.kind != "private"
                || message.chat.id != actor
                || !message
                    .from
                    .as_ref()
                    .is_some_and(|user| user.id == self.bot.id && user.is_bot)
                || !unmediated(message)
            {
                return None;
            }
            let picker = self.take_picker(actor, |p| {
                p.token == token && matches!(p.stage, Stage::Confirm {card, ..} if card == message.message_id)
            })?;
            Some((action == "yes", picker))
        })
        else {
            self.bot
                .answer_callback_query(&query.id, Some(texts::KICK_STALE), true)
                .await?;
            return Ok(());
        };
        let _ = self.bot.answer_callback_query(&query.id, None, false).await;
        let status = if confirm {
            texts::PICK_PROCESSING
        } else {
            texts::KICK_CANCELLED
        };
        self.bot.edit_message_text(actor, card, status, None).await?;
        if !confirm {
            return Ok(());
        }
        let result = if picker.active(self.clock.unix_seconds()) {
            self.confirm_picked_kick(&picker.original, &picker.handle, user).await
        } else {
            Ok(false)
        };
        let status = if matches!(result, Ok(true)) {
            texts::PICK_DONE
        } else {
            texts::PICK_UNCONFIRMED
        };
        self.bot.edit_message_text(actor, card, status, None).await?;
        result.map(|_| ())
    }
}
