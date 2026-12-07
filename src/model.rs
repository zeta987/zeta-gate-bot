//! Data shared across modules.

use serde::{Deserialize, Serialize};

/// One Bot API `MessageEntity`, with offsets kept in UTF-16 code units as Telegram sends them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TextEntity {
    /// Entity type as sent by Telegram (`mention`, `text_link`, `url`, `text_mention`, ...).
    /// Kept as a string so unknown future kinds survive.
    pub kind: String,
    /// Offset in UTF-16 code units.
    pub offset: usize,
    /// Length in UTF-16 code units.
    pub length: usize,
    /// Target of a `text_link`.
    pub url: Option<String>,
    /// User id of a `text_mention`.
    pub user_id: Option<i64>,
}

/// The text a sender wrote themself, plus surrounding content kept apart from it.
///
/// Produced by `tg::extract::authored` from the raw update JSON so that unknown
/// message shapes (new rich-message blocks) never hide text from the spam engine.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Authored {
    /// `text`, `caption`, flattened rich text or carrier text, in that order of preference.
    pub text: String,
    /// Entities that belong to `text`, in UTF-16 code units.
    pub entities: Vec<TextEntity>,
    /// The authored text was flattened from `rich_message` content.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_rich_message: bool,
    /// The message carries `rich_message` content, even if text or a caption takes precedence.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_rich_message: bool,
    /// Source of fallback text: `contact`, `poll` or `venue`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub carrier: Option<String>,
    /// Telegram user ID attached to a shared contact.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact_user_id: Option<i64>,
    /// Text the sender quoted from another message (`quote.text`). Never scored as authored.
    pub quote_text: Option<String>,
    /// Text of an `external_reply` preview. Never scored as authored.
    pub external_reply_text: Option<String>,
    /// The message is a forward (`forward_origin` present).
    pub forwarded: bool,
    /// Username of the inline bot the message was sent via, lowercased, without `@`.
    pub via_bot: Option<String>,
    /// URLs of inline keyboard buttons attached to the message.
    pub button_urls: Vec<String>,
    /// The message carries media (photo, video, document, sticker, ...).
    pub has_media: bool,
}

/// Client environment reported by the verification page (attestation, log-only).
///
/// Every field is optional; strings are truncated to 200 characters by the server.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ClientEnv {
    pub platform: Option<String>,
    pub version: Option<String>,
    pub ua: Option<String>,
    pub bridge: Option<ClientBridge>,
    pub iframe: Option<bool>,
    pub ancestor: Option<String>,
    pub theme_rt_ms: Option<u32>,
    pub viewport_rt_ms: Option<u32>,
    pub touch: Option<bool>,
    pub dpr: Option<f64>,
}

/// Which Telegram host bridges the page could see.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ClientBridge {
    /// `window.TelegramWebviewProxy.postEvent` is a function.
    pub proxy: bool,
    /// `window.external.notify` is a function.
    pub external_notify: bool,
    /// `window.webkit.messageHandlers` exists.
    pub webkit: bool,
}
