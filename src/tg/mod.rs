//! Thin Telegram Bot API client over raw JSON, update parsing and authored-text extraction.

pub mod extract;
pub mod http;
pub mod media;
pub mod poll;
mod rich;
#[cfg(any(test, feature = "lab"))]
pub mod testing;
pub mod types;
pub mod update;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use types::{
    BotCommand, BotCommandScope, BotSettings, Chat, ChatAdministrator, ChatMember, ChatPermissions,
    InlineKeyboardMarkup, JoinRequestResult, Message, SendMessageOptions, User, UserProfilePhotos,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Telegram API error {code}: {description}")]
pub struct TgError {
    /// The Bot API error code or HTTP status. Local transport errors use zero.
    pub code: i32,
    pub description: String,
    pub retry_after: Option<u64>,
    pub migrate_to_chat_id: Option<i64>,
}

impl TgError {
    pub fn new(code: i32, description: impl Into<String>) -> Self {
        Self {
            code,
            description: description.into(),
            retry_after: None,
            migrate_to_chat_id: None,
        }
    }
}

// A timeout or an ambiguous transport failure may already have delivered the
// message. Change formats only after Telegram explicitly rejects the rich request.
pub(crate) fn rich_format_rejected(error: &TgError) -> bool {
    let reason = error.description.to_ascii_lowercase().replace('_', " ");
    match error.code {
        404 => reason.contains("method not found"),
        400 => {
            reason.contains("can't parse entities")
                || reason.contains("can't parse markdown")
                || reason.contains("rich message")
                    && [
                        "invalid",
                        "unsupported",
                        "not supported",
                        "can't parse",
                        "cannot parse",
                        "failed to parse",
                        "malformed",
                        "too long",
                    ]
                    .iter()
                    .any(|s| reason.contains(s))
        }
        _ => false,
    }
}

pub(crate) const MAX_SWEEP_HTML_BYTES: usize = 10 * 1024 * 1024;

type AvatarDownload<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>, TgError>> + Send + 'a>>;

pub trait TelegramApi: Send + Sync + 'static {
    /// Upload a generated report once. Never fall back to sending the HTML as a JSON field.
    fn upload_sweep_html(
        &self,
        _chat: i64,
        _html: String,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + '_>> {
        Box::pin(async { Err(TgError::new(0, "sweep uploads unsupported")) })
    }

    /// Read a Telegram file, or refuse if this transport does not support bounded downloads.
    fn download_file<'a>(&'a self, _path: &'a str) -> Pin<Box<dyn Future<Output = Option<Vec<u8>>> + Send + 'a>> {
        Box::pin(async { None })
    }

    /// In-memory transports can reuse their file queue. HTTP enforces the smaller cap while streaming.
    fn download_avatar<'a>(&'a self, path: &'a str) -> AvatarDownload<'a> {
        Box::pin(async move {
            self.download_file(path)
                .await
                .filter(|bytes| bytes.len() <= media::MAX_AVATAR_BYTES)
                .ok_or_else(|| TgError::new(0, "Telegram avatar unavailable"))
        })
    }

    fn call_raw<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>>;

    fn call_once<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
        self.call_raw(method, body)
    }

    fn call_once_dated<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<DatedTelegramResponse, TgError>> + Send + 'a>> {
        Box::pin(async move {
            let value = self.call_once(method, body).await?;
            Ok(DatedTelegramResponse {
                value,
                server_date: None,
            })
        })
    }
}

/// The authenticated date attached to this response by the transport, when available.
pub struct DatedTelegramResponse {
    pub value: Value,
    pub server_date: Option<SystemTime>,
}

#[derive(Clone)]
pub struct Bot {
    api: Arc<dyn TelegramApi>,
    pub id: i64,
    pub username: String,
}

impl Bot {
    pub fn new(api: Arc<dyn TelegramApi>, id: i64, username: impl Into<String>) -> Self {
        Self {
            api,
            id,
            username: username.into(),
        }
    }

    async fn call<T: DeserializeOwned>(&self, method: &str, body: Value) -> Result<T, TgError> {
        serde_json::from_value(self.api.call_raw(method, body).await?)
            .map_err(|_| TgError::new(0, format!("unexpected result from {method}")))
    }

    pub(crate) async fn profile_chat(&self, user: i64) -> Result<Chat, TgError> {
        self.profile_call("getChat", json!({"chat_id": user})).await
    }

    pub(crate) async fn profile_photos(&self, user: i64) -> Result<UserProfilePhotos, TgError> {
        self.profile_call("getUserProfilePhotos", json!({"user_id": user, "limit": 1}))
            .await
    }

    /// Fetch fallback glyphs for precisely the custom stickers on one rule page.
    pub(crate) async fn status_icons(&self, ids: &[&str]) -> std::collections::HashMap<String, String> {
        let mut icons = std::collections::HashMap::new();
        let Ok(stickers) = self
            .profile_call::<Vec<Value>>("getCustomEmojiStickers", json!({"custom_emoji_ids": ids}))
            .await
        else {
            return icons;
        };
        // The API may omit stickers or return them in a different order.
        for sticker in stickers {
            if sticker["type"] == "custom_emoji"
                && let Some(id) = sticker["custom_emoji_id"].as_str()
                && ids.contains(&id)
                && let Some(emoji) = sticker["emoji"].as_str()
                && !emoji.trim().is_empty()
                && !emoji.chars().any(char::is_control)
                && emoji.encode_utf16().count() <= 32
            {
                icons.insert(id.to_owned(), emoji.to_owned());
            }
        }
        icons
    }

    /// Return siblings only when both Telegram lookups agree on the taught emoji and its set.
    pub(crate) async fn status_pack(&self, emoji: &str) -> Vec<String> {
        #[derive(serde::Deserialize)]
        struct Sticker {
            r#type: String,
            custom_emoji_id: String,
            set_name: String,
        }
        #[derive(serde::Deserialize)]
        struct StickerSet {
            name: String,
            sticker_type: String,
            stickers: Vec<Sticker>,
        }

        if !crate::status::valid_id(emoji) {
            return vec![];
        }
        let Ok([source]) = self
            .profile_call::<[Sticker; 1]>("getCustomEmojiStickers", json!({"custom_emoji_ids": [emoji]}))
            .await
        else {
            return vec![];
        };
        let name = source.set_name;
        if source.r#type != "custom_emoji"
            || source.custom_emoji_id != emoji
            || name.len() > 64
            || !name.starts_with(|c: char| c.is_ascii_alphabetic())
            || name.contains("__")
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return vec![];
        }
        let Ok(set) = self
            .profile_call::<StickerSet>("getStickerSet", json!({"name": name}))
            .await
        else {
            return vec![];
        };
        if set.name != name || set.sticker_type != "custom_emoji" || set.stickers.len() > 200 {
            return vec![];
        }
        let mut ids = std::collections::BTreeSet::new();
        for sticker in set.stickers {
            if sticker.r#type != "custom_emoji"
                || sticker.set_name != name
                || !crate::status::valid_id(&sticker.custom_emoji_id)
            {
                return vec![];
            }
            ids.insert(sticker.custom_emoji_id);
        }
        if !ids.remove(emoji) {
            return vec![];
        }
        ids.into_iter().collect()
    }

    async fn profile_call<T: DeserializeOwned>(&self, method: &str, body: Value) -> Result<T, TgError> {
        serde_json::from_value(self.api.call_once(method, body).await?)
            .map_err(|_| TgError::new(0, "invalid profile response"))
    }

    pub(crate) async fn send_sweep_html(&self, chat: i64, html: String) -> Result<(), TgError> {
        if html.len() > MAX_SWEEP_HTML_BYTES {
            return Err(TgError::new(0, "sweep report too large"));
        }
        let message = self.api.upload_sweep_html(chat, html).await?;
        if message["chat"]["id"].as_i64() != Some(chat) {
            return Err(TgError::new(0, "unexpected chat in sendDocument result"));
        }
        Ok(())
    }

    pub async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        options: SendMessageOptions<'_>,
    ) -> Result<Message, TgError> {
        self.send_text(chat_id, text, options, Some("HTML"), false, Vec::new())
            .await
    }

    pub(crate) async fn send_user_picker(
        &self,
        chat: i64,
        text: &str,
        label: &str,
        request_id: i32,
    ) -> Result<Message, TgError> {
        self.call(
            "sendMessage",
            json!({
                "chat_id": chat, "text": text, "parse_mode": "HTML",
                "reply_markup": {
                    "keyboard": [[{
                        "text": label,
                        "request_users": {"request_id": request_id, "user_is_bot": false, "max_quantity": 1}
                    }]],
                    "resize_keyboard": true, "one_time_keyboard": true
                }
            }),
        )
        .await
    }

    pub(crate) async fn remove_user_picker(&self, chat: i64, text: &str) -> Result<Message, TgError> {
        self.call(
            "sendMessage",
            json!({"chat_id": chat, "text": text, "parse_mode": "HTML", "reply_markup": {"remove_keyboard": true}}),
        )
        .await
    }

    pub(crate) async fn send_rich_message(
        &self,
        chat_id: i64,
        markdown: &str,
        options: SendMessageOptions<'_>,
    ) -> Result<Message, TgError> {
        let mut body = json!(options);
        body["chat_id"] = json!(chat_id);
        body["rich_message"] = json!({"markdown":markdown, "skip_entity_detection":true});
        self.call("sendRichMessage", body).await
    }

    pub(crate) async fn edit_rich_message(
        &self,
        chat_id: i64,
        message_id: i64,
        markdown: &str,
        markup: &InlineKeyboardMarkup,
    ) -> Result<Message, TgError> {
        self.call(
            "editMessageText",
            json!({
                "chat_id": chat_id,
                "message_id": message_id,
                "rich_message": {"markdown":markdown, "skip_entity_detection":true},
                "reply_markup": markup,
            }),
        )
        .await
    }

    pub(crate) async fn clear_message_keyboard(&self, chat_id: i64, message_id: i64) -> Result<(), TgError> {
        self.call::<Value>(
            "editMessageReplyMarkup",
            json!({
                "chat_id": chat_id,
                "message_id": message_id,
                "reply_markup": InlineKeyboardMarkup::default(),
            }),
        )
        .await
        .map(|_| ())
    }

    pub(crate) async fn send_plain_message(
        &self,
        chat_id: i64,
        text: &str,
        options: SendMessageOptions<'_>,
    ) -> Result<Message, TgError> {
        self.send_plain_card(chat_id, text, options, None, false).await
    }

    pub(crate) async fn send_plain_card(
        &self,
        chat_id: i64,
        text: &str,
        options: SendMessageOptions<'_>,
        entities: impl IntoIterator<Item = Value>,
        silent: bool,
    ) -> Result<Message, TgError> {
        self.send_text(chat_id, text, options, None, silent, entities.into_iter().collect())
            .await
    }

    async fn send_text(
        &self,
        chat_id: i64,
        text: &str,
        options: SendMessageOptions<'_>,
        parse_mode: Option<&str>,
        silent: bool,
        entities: Vec<Value>,
    ) -> Result<Message, TgError> {
        let mut body = json!({
            "chat_id": chat_id,
            "text": text,
            "link_preview_options": {"is_disabled": true}
        });
        if let Some(mode) = parse_mode {
            body["parse_mode"] = json!(mode);
        } else if !entities.is_empty() {
            body["entities"] = Value::Array(entities);
        }
        if silent {
            body["disable_notification"] = json!(true);
        }
        if let Some(thread_id) = options.message_thread_id {
            body["message_thread_id"] = json!(thread_id);
        }
        if let Some(markup) = options.reply_markup {
            body["reply_markup"] = json!(markup);
        }
        if let Some(parameters) = options.reply_parameters {
            body["reply_parameters"] = json!(parameters);
        }
        self.submit_text("sendMessage", body).await
    }

    pub async fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        reply_markup: Option<&InlineKeyboardMarkup>,
    ) -> Result<Message, TgError> {
        self.edit_text(chat_id, message_id, text, reply_markup, true, Vec::new())
            .await
    }

    pub(crate) async fn edit_plain_message(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        reply_markup: &InlineKeyboardMarkup,
    ) -> Result<(), TgError> {
        self.edit_plain_card(chat_id, message_id, text, reply_markup, None)
            .await
    }

    pub(crate) async fn edit_plain_card(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        reply_markup: &InlineKeyboardMarkup,
        entities: impl IntoIterator<Item = Value>,
    ) -> Result<(), TgError> {
        match self
            .edit_text(
                chat_id,
                message_id,
                text,
                Some(reply_markup),
                false,
                entities.into_iter().collect(),
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if error.code == 400 && error.description.contains("message is not modified") => Ok(()),
            Err(error) => Err(error),
        }
    }

    async fn edit_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        reply_markup: Option<&InlineKeyboardMarkup>,
        html: bool,
        entities: Vec<Value>,
    ) -> Result<Message, TgError> {
        let mut body = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
            "link_preview_options": {"is_disabled": true}
        });
        if html {
            body["parse_mode"] = json!("HTML");
        } else if !entities.is_empty() {
            body["entities"] = Value::Array(entities);
        }
        if let Some(markup) = reply_markup {
            body["reply_markup"] = json!(markup);
        }
        self.submit_text("editMessageText", body).await
    }

    /// Telegram may reject an ID mention outside the user's chat. Preserve the
    /// keyboard and ordinary links, and never retry an ambiguous delivery.
    async fn submit_text(&self, method: &str, mut body: Value) -> Result<Message, TgError> {
        let id_link = |entity: &Value| {
            entity["type"] == "text_link"
                && entity["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("tg://user?id="))
        };
        if !body["entities"]
            .as_array()
            .is_some_and(|items| items.iter().any(id_link))
        {
            return self.call(method, body).await;
        }
        match self.call(method, body.clone()).await {
            Err(error) if error.code == 400 && error.migrate_to_chat_id.is_none() && error.retry_after.is_none() => {
                let description = error.description.trim().to_ascii_lowercase().replace('_', " ");
                let reason = description.strip_prefix("bad request: ").unwrap_or(&description);
                if !matches!(
                    reason,
                    "user not found" | "user missing" | "user id invalid" | "entity mention user invalid"
                ) && !reason.starts_with("can't parse entities")
                    && !reason.starts_with("cannot parse entities")
                {
                    return Err(error);
                }
                let links = body["entities"].as_array_mut().expect("checked card entities");
                links.retain(|entity| !id_link(entity));
                if links.is_empty() {
                    body.as_object_mut().expect("text request").remove("entities");
                }
                self.call(method, body).await
            }
            result => result,
        }
    }

    pub async fn delete_message(&self, chat_id: i64, message_id: i64) -> Result<bool, TgError> {
        self.call("deleteMessage", json!({"chat_id": chat_id, "message_id": message_id}))
            .await
    }

    pub(crate) async fn probe_empty_reaction(&self, chat_id: i64, message_id: i64) -> Result<bool, TgError> {
        self.call(
            "setMessageReaction",
            json!({"chat_id": chat_id, "message_id": message_id, "reaction": []}),
        )
        .await
    }

    pub(crate) async fn probe_copy_message(
        &self,
        destination: i64,
        source: i64,
        message_id: i64,
    ) -> Result<i64, TgError> {
        #[derive(serde::Deserialize)]
        struct MessageId {
            message_id: i64,
        }
        let copy: MessageId = self
            .call(
                "copyMessage",
                json!({
                    "chat_id": destination,
                    "from_chat_id": source,
                    "message_id": message_id,
                    "disable_notification": true,
                    "protect_content": true,
                }),
            )
            .await?;
        Ok(copy.message_id)
    }

    pub async fn delete_messages(&self, chat_id: i64, message_ids: &[i64]) -> Result<bool, TgError> {
        self.call(
            "deleteMessages",
            json!({"chat_id": chat_id, "message_ids": message_ids}),
        )
        .await
    }

    pub async fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: Option<&str>,
        show_alert: bool,
    ) -> Result<bool, TgError> {
        let mut body = json!({"callback_query_id": callback_query_id, "show_alert": show_alert});
        if let Some(text) = text {
            body["text"] = json!(text);
        }
        self.call("answerCallbackQuery", body).await
    }

    pub async fn restrict_chat_member(
        &self,
        chat_id: i64,
        user_id: i64,
        permissions: &ChatPermissions,
        until_date: Option<i64>,
    ) -> Result<bool, TgError> {
        let mut body = json!({
            "chat_id": chat_id,
            "user_id": user_id,
            "permissions": permissions,
            "use_independent_chat_permissions": true
        });
        if let Some(until_date) = until_date {
            body["until_date"] = json!(until_date);
        }
        self.call("restrictChatMember", body).await
    }

    pub async fn ban_chat_member(&self, chat_id: i64, user_id: i64, until_date: Option<i64>) -> Result<bool, TgError> {
        let mut body = json!({"chat_id": chat_id, "user_id": user_id});
        if let Some(until_date) = until_date {
            body["until_date"] = json!(until_date);
        }
        self.call("banChatMember", body).await
    }

    pub(crate) async fn ban_and_revoke(&self, chat_id: i64, user_id: i64) -> Result<bool, TgError> {
        let body = json!({"chat_id": chat_id, "user_id": user_id, "revoke_messages": true});
        self.api
            .call_once("banChatMember", body)
            .await?
            .as_bool()
            .ok_or_else(|| TgError::new(0, "unexpected result from banChatMember"))
    }

    pub async fn unban_chat_member(&self, chat_id: i64, user_id: i64, only_if_banned: bool) -> Result<bool, TgError> {
        self.call(
            "unbanChatMember",
            json!({"chat_id": chat_id, "user_id": user_id, "only_if_banned": only_if_banned}),
        )
        .await
    }

    pub async fn ban_chat_sender_chat(&self, chat_id: i64, sender_chat_id: i64) -> Result<bool, TgError> {
        self.call(
            "banChatSenderChat",
            json!({"chat_id": chat_id, "sender_chat_id": sender_chat_id}),
        )
        .await
    }

    pub async fn unban_chat_sender_chat(&self, chat_id: i64, sender_chat_id: i64) -> Result<bool, TgError> {
        self.call(
            "unbanChatSenderChat",
            json!({"chat_id": chat_id, "sender_chat_id": sender_chat_id}),
        )
        .await
    }

    pub async fn get_chat_member(&self, chat_id: i64, user_id: i64) -> Result<ChatMember, TgError> {
        self.call("getChatMember", json!({"chat_id": chat_id, "user_id": user_id}))
            .await
    }

    pub(crate) async fn probe_kick_member(
        &self,
        chat_id: i64,
        user_id: i64,
    ) -> Result<(ChatMember, Option<SystemTime>), TgError> {
        let response = self
            .api
            .call_once_dated("getChatMember", json!({"chat_id": chat_id, "user_id": user_id}))
            .await?;
        let member = serde_json::from_value(response.value)
            .map_err(|_| TgError::new(0, "unexpected result from getChatMember"))?;
        Ok((member, response.server_date))
    }

    pub(crate) async fn get_chat_administrators(&self, chat_id: i64) -> Result<Vec<ChatAdministrator>, TgError> {
        self.call(
            "getChatAdministrators",
            json!({"chat_id": chat_id, "return_bots": true}),
        )
        .await
    }

    // Keep identities out of the cached anonymous-admin roster. Here a missing
    // is_bot must fail decoding rather than defaulting to a human account.
    pub(crate) async fn get_chat_owner(&self, chat_id: i64) -> Result<Option<i64>, TgError> {
        #[derive(serde::Deserialize)]
        struct Owner {
            id: i64,
            is_bot: bool,
        }

        #[derive(serde::Deserialize)]
        #[serde(tag = "status", rename_all = "snake_case")]
        enum Admin {
            Creator { user: Owner },
            Administrator,
        }

        let admins: Vec<Admin> = self
            .call(
                "getChatAdministrators",
                json!({"chat_id": chat_id, "return_bots": true}),
            )
            .await?;
        let mut owners = admins.into_iter().filter_map(|admin| match admin {
            Admin::Creator { user } => Some(user),
            Admin::Administrator => None,
        });
        Ok(match (owners.next(), owners.next()) {
            (Some(owner), None) if owner.id > 0 && !owner.is_bot => Some(owner.id),
            _ => None,
        })
    }

    pub async fn get_chat(&self, chat_id: i64) -> Result<Chat, TgError> {
        self.call("getChat", json!({"chat_id": chat_id})).await
    }

    pub(crate) async fn public_chat_once(&self, handle: &str) -> Result<Chat, TgError> {
        self.profile_call("getChat", json!({"chat_id": format!("@{handle}")}))
            .await
    }

    pub async fn get_user_profile_photos(&self, user_id: i64, limit: Option<u8>) -> Result<UserProfilePhotos, TgError> {
        let mut body = json!({"user_id": user_id});
        if let Some(limit) = limit {
            body["limit"] = json!(limit);
        }
        self.call("getUserProfilePhotos", body).await
    }

    pub async fn get_user_personal_chat_messages(&self, user_id: i64, limit: u8) -> Result<Vec<Message>, TgError> {
        self.call(
            "getUserPersonalChatMessages",
            json!({"user_id": user_id, "limit": limit}),
        )
        .await
    }

    pub async fn approve_chat_join_request(&self, chat_id: i64, user_id: i64) -> Result<bool, TgError> {
        self.call(
            "approveChatJoinRequest",
            json!({"chat_id": chat_id, "user_id": user_id}),
        )
        .await
    }

    pub async fn decline_chat_join_request(&self, chat_id: i64, user_id: i64) -> Result<bool, TgError> {
        self.call(
            "declineChatJoinRequest",
            json!({"chat_id": chat_id, "user_id": user_id}),
        )
        .await
    }

    pub async fn send_chat_join_request_web_app(&self, query_id: &str, url: &str) -> Result<bool, TgError> {
        self.call(
            "sendChatJoinRequestWebApp",
            json!({"chat_join_request_query_id": query_id, "web_app_url": url}),
        )
        .await
    }

    pub async fn answer_chat_join_request_query(
        &self,
        query_id: &str,
        result: JoinRequestResult,
    ) -> Result<bool, TgError> {
        self.call(
            "answerChatJoinRequestQuery",
            json!({"chat_join_request_query_id": query_id, "result": result}),
        )
        .await
    }

    pub async fn set_my_commands(&self, commands: &[BotCommand<'_>], scope: BotCommandScope) -> Result<bool, TgError> {
        self.call("setMyCommands", json!({"commands": commands, "scope": scope}))
            .await
    }

    pub async fn set_my_settings(&self, settings: &BotSettings) -> Result<bool, TgError> {
        self.call("setMySettings", json!(settings)).await
    }

    pub async fn set_my_description(&self, description: &str, language_code: Option<&str>) -> Result<bool, TgError> {
        let mut body = json!({"description": description});
        if let Some(language_code) = language_code {
            body["language_code"] = json!(language_code);
        }
        self.call("setMyDescription", body).await
    }

    pub async fn leave_chat(&self, chat_id: i64) -> Result<bool, TgError> {
        self.call("leaveChat", json!({"chat_id": chat_id})).await
    }

    pub async fn get_me(&self) -> Result<User, TgError> {
        self.call("getMe", json!({})).await
    }

    pub async fn get_updates(&self, offset: i64, timeout: u64) -> Result<Vec<Value>, TgError> {
        self.call(
            "getUpdates",
            json!({"offset": offset, "timeout": timeout, "allowed_updates": update::ALLOWED_UPDATES}),
        )
        .await
    }
}

#[cfg(test)]
mod card_entity_tests {
    use super::testing::FakeTelegram;
    use super::*;

    fn links() -> Vec<Value> {
        vec![
            json!({"type":"text_link","offset":0,"length":1,"url":"https://t.me/example_group"}),
            json!({"type":"text_link","offset":2,"length":1,"url":"tg://user?id=42"}),
            json!({"type":"text_link","offset":4,"length":1,"url":"https://t.me/example_user?profile"}),
        ]
    }

    #[tokio::test]
    async fn rejected_mentions_drop_only_id_links_on_send_and_edit() {
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 1, "test");
        let markup = InlineKeyboardMarkup::default();
        api.push_result("sendMessage", Err(TgError::new(400, "Bad Request: USER_MISSING")));
        bot.send_plain_card(
            -100111,
            "G A B",
            SendMessageOptions {
                reply_markup: Some(&markup),
                ..Default::default()
            },
            links(),
            false,
        )
        .await
        .unwrap();
        api.push_result(
            "editMessageText",
            Err(TgError::new(400, "Bad Request: can't parse entities: invalid mention")),
        );
        bot.edit_plain_card(-100111, 1, "G A B", &markup, links())
            .await
            .unwrap();
        let calls = api.calls();
        assert_eq!(calls.len(), 4);
        for pair in calls.as_chunks::<2>().0 {
            assert_eq!(pair[0].0, pair[1].0);
            assert_eq!(pair[0].1["entities"], json!(links()));
            let mut expected = pair[0].1.clone();
            expected["entities"].as_array_mut().unwrap().remove(1);
            assert_eq!(pair[1].1, expected);
        }
    }

    #[tokio::test]
    async fn preserve_single_entity_and_never_retry_uncertain_or_unrelated_errors() {
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 1, "test");
        let group = links().remove(0);
        bot.send_plain_card(-100111, "G", SendMessageOptions::default(), Some(group.clone()), false)
            .await
            .unwrap();
        assert_eq!(api.calls()[0].1["entities"], json!([group]));
        for (code, reason) in [
            (0, "timeout"),
            (503, "user missing"),
            (400, "chat not found"),
            (429, "user not found"),
        ] {
            api.push_result("sendMessage", Err(TgError::new(code, reason)));
            assert!(
                bot.send_plain_card(-100111, "G A B", SendMessageOptions::default(), links(), false)
                    .await
                    .is_err()
            );
        }
        api.push_result("sendMessage", Err(TgError::new(400, "can't parse entities")));
        assert!(
            bot.send_plain_card(-100111, "G", SendMessageOptions::default(), Some(group), false)
                .await
                .is_err()
        );
        assert_eq!(api.calls().len(), 6);
    }
}

#[cfg(test)]
mod status_pack_tests {
    use super::testing::FakeTelegram;
    use super::*;

    fn sticker(id: &str) -> Value {
        json!({"type":"custom_emoji", "custom_emoji_id":id, "set_name":"Example_pack"})
    }

    #[tokio::test]
    async fn returns_unique_siblings_only() {
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 1, "test");
        api.push_result("getCustomEmojiStickers", Ok(json!([sticker("42")])));
        api.push_result("getStickerSet", Ok(json!({
            "name":"Example_pack", "sticker_type":"custom_emoji", "stickers":[sticker("43"), sticker("42"), sticker("43")]
        })));
        assert_eq!(bot.status_pack("42").await, ["43"]);
        assert_eq!(
            api.calls(),
            [
                ("getCustomEmojiStickers".to_owned(), json!({"custom_emoji_ids":["42"]})),
                ("getStickerSet".to_owned(), json!({"name":"Example_pack"})),
            ]
        );
    }

    #[tokio::test]
    async fn rejects_bad_sources_before_requesting_a_set() {
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 1, "test");
        assert!(bot.status_pack("invalid").await.is_empty());
        for source in [
            json!([{"type":"custom_emoji", "custom_emoji_id":"42"}]),
            json!([{"type":"custom_emoji", "custom_emoji_id":"42", "set_name":"../bad"}]),
            json!([sticker("43")]),
            json!([sticker("42"), sticker("43")]),
        ] {
            api.push_result("getCustomEmojiStickers", Ok(source));
            assert!(bot.status_pack("42").await.is_empty());
        }
        assert_eq!(api.calls().len(), 4);
    }

    #[tokio::test]
    async fn rejects_unverified_sets_and_api_errors() {
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 1, "test");
        let mut foreign = sticker("44");
        foreign["set_name"] = json!("Other");
        for result in [
            Ok(json!({"name":"Other", "sticker_type":"custom_emoji", "stickers":[sticker("42"), sticker("43")]})),
            Ok(json!({"name":"Example_pack", "sticker_type":"custom_emoji", "stickers":[sticker("43")]})),
            Ok(
                json!({"name":"Example_pack", "sticker_type":"custom_emoji", "stickers":[sticker("42"), sticker("43"), foreign]}),
            ),
            Ok(
                json!({"name":"Example_pack", "sticker_type":"custom_emoji", "stickers":[sticker("42"), sticker("bad")]}),
            ),
            Err(TgError::new(429, "busy")),
        ] {
            api.push_result("getCustomEmojiStickers", Ok(json!([sticker("42")])));
            api.push_result("getStickerSet", result);
            assert!(bot.status_pack("42").await.is_empty());
        }
    }
}
