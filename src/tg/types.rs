//! Bot API fields used by the gate and moderation handlers.

use serde::{Deserialize, Deserializer, Serialize, de::Error};
use serde_json::Value;

use crate::model::TextEntity;

const MAX_WIRE_DEPTH: u8 = 32;

// Decode each field once so a malformed sibling cannot repeat a nested decode.
// The depth budget applies to typed Message/Chat paths; raw JSON stays intact.
macro_rules! wire_object {
    (
        $name:ident {
            $($field:ident: $ty:ty = $key:literal $(=> $decode:expr)?;)*
        }
    ) => {
        #[derive(Debug, Clone, Default, PartialEq)]
        pub struct $name {
            $(pub $field: $ty,)*
            pub raw: Value,
        }

        impl $name {
            pub fn from_raw(raw: Value) -> Self {
                Self::from_raw_at_depth(raw, 1)
            }

            fn from_raw_at_depth(raw: Value, _depth: u8) -> Self {
                Self {
                    $($field: wire_object!(@decode raw, _depth, $key, $ty $(=> $decode)?),)*
                    raw,
                }
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = Value::deserialize(deserializer)?;
                if !raw.is_object() {
                    return Err(D::Error::custom(concat!("expected Telegram ", stringify!($name), " object")));
                }
                Ok(Self::from_raw(raw))
            }
        }
    };
    (@decode $raw:ident, $depth:ident, $key:literal, $ty:ty => $decode:expr) => {
        ($decode)(&$raw[$key], $depth)
    };
    (@decode $raw:ident, $depth:ident, $key:literal, $ty:ty) => {
        $raw.get($key).and_then(|value| <$ty>::deserialize(value).ok()).unwrap_or_default()
    };
}

fn decode_nested<T>(raw: &Value, depth: u8, decode: fn(Value, u8) -> T) -> Option<T> {
    (depth < MAX_WIRE_DEPTH && raw.is_object()).then(|| decode(raw.clone(), depth + 1))
}

wire_object!(User {
    id: i64 = "id";
    is_bot: bool = "is_bot";
    is_premium: bool = "is_premium";
    first_name: String = "first_name";
    last_name: Option<String> = "last_name";
    username: Option<String> = "username";
    language_code: Option<String> = "language_code";
});

wire_object!(Chat {
    id: i64 = "id";
    kind: String = "type";
    title: Option<String> = "title";
    username: Option<String> = "username";
    invite_link: Option<String> = "invite_link";
    bio: Option<String> = "bio";
    personal_chat: Option<Box<Chat>> = "personal_chat" => |raw, depth| decode_nested(raw, depth, Chat::from_raw_at_depth).map(Box::new);
    permissions: Option<ChatPermissions> = "permissions";
});

wire_object!(Message {
    message_id: i64 = "message_id";
    date: i64 = "date";
    edit_date: Option<i64> = "edit_date";
    from: Option<User> = "from";
    chat: Chat = "chat" => |raw, depth| decode_nested(raw, depth, Chat::from_raw_at_depth).unwrap_or_default();
    sender_chat: Option<Chat> = "sender_chat" => |raw, depth| decode_nested(raw, depth, Chat::from_raw_at_depth);
    text: Option<String> = "text";
    caption: Option<String> = "caption";
    entities: Vec<TextEntity> = "entities" => |raw, _| parse_entities(raw);
    caption_entities: Vec<TextEntity> = "caption_entities" => |raw, _| parse_entities(raw);
    reply_to_message: Option<Box<Message>> = "reply_to_message" => |raw, depth| decode_nested(raw, depth, Message::from_raw_at_depth).map(Box::new);
    new_chat_members: Vec<User> = "new_chat_members";
    left_chat_member: Option<User> = "left_chat_member";
    is_automatic_forward: bool = "is_automatic_forward";
});

wire_object!(CallbackQuery {
    id: String = "id";
    from: User = "from";
    message: Option<Box<Message>> = "message";
    inline_message_id: Option<String> = "inline_message_id";
    data: Option<String> = "data";
});

impl Message {
    pub(crate) fn is_service(&self) -> bool {
        !self.new_chat_members.is_empty()
            || self.left_chat_member.is_some()
            || [
                "new_chat_title",
                "new_chat_photo",
                "delete_chat_photo",
                "group_chat_created",
                "supergroup_chat_created",
                "channel_chat_created",
                "message_auto_delete_timer_changed",
                "migrate_to_chat_id",
                "migrate_from_chat_id",
                "pinned_message",
                "successful_payment",
                "refunded_payment",
                "users_shared",
                "chat_shared",
                "write_access_allowed",
                "passport_data",
                "proximity_alert_triggered",
                "boost_added",
                "chat_background_set",
                "forum_topic_created",
                "forum_topic_edited",
                "forum_topic_closed",
                "forum_topic_reopened",
                "general_forum_topic_hidden",
                "general_forum_topic_unhidden",
                "giveaway_created",
                "giveaway_completed",
                "video_chat_scheduled",
                "video_chat_started",
                "video_chat_ended",
                "video_chat_participants_invited",
                "web_app_data",
                "direct_message_price_changed",
                "paid_message_price_changed",
                "checklist_tasks_done",
                "checklist_tasks_added",
                "suggested_post_approved",
                "suggested_post_approval_failed",
                "suggested_post_declined",
                "suggested_post_paid",
                "suggested_post_refunded",
            ]
            .iter()
            .any(|key| self.raw.get(key).is_some_and(|value| !value.is_null()))
    }
}

wire_object!(ChatMember {
    user: User = "user";
    status: String = "status";
    is_member: bool = "is_member";
    until_date: Option<i64> = "until_date";
    can_restrict_members: bool = "can_restrict_members";
    can_delete_messages: bool = "can_delete_messages";
    can_invite_users: bool = "can_invite_users";
});

impl ChatMember {
    pub fn permissions(&self) -> Option<ChatPermissions> {
        ChatPermissions::deserialize(&self.raw).ok()
    }
}

// The administrator roster requires explicit flags for anonymous command authorization.
#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum ChatAdministrator {
    Creator {
        is_anonymous: bool,
    },
    Administrator {
        is_anonymous: bool,
        can_restrict_members: bool,
    },
}

wire_object!(ChatMemberUpdated {
    chat: Chat = "chat";
    from: User = "from";
    date: i64 = "date";
    old_chat_member: ChatMember = "old_chat_member";
    new_chat_member: ChatMember = "new_chat_member";
    via_join_request: bool = "via_join_request";
});

wire_object!(ChatJoinRequest {
    chat: Chat = "chat";
    from: User = "from";
    user_chat_id: i64 = "user_chat_id";
    date: i64 = "date";
    bio: Option<String> = "bio";
    query_id: Option<String> = "query_id";
});

wire_object!(UserProfilePhotos {
    total_count: u64 = "total_count";
    photos: Vec<Vec<PhotoSize>> = "photos" => |raw, _| parse_photos(raw);
});

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PhotoSize {
    pub file_unique_id: String,
    pub width: u32,
    pub height: u32,
    pub file_size: Option<u64>,
}

fn parse_photos(raw: &Value) -> Vec<Vec<PhotoSize>> {
    raw.as_array()
        .into_iter()
        .flatten()
        .map(|photo| {
            photo
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|size| PhotoSize::deserialize(size).ok())
                .filter(|size| !size.file_unique_id.is_empty() && size.width > 0 && size.height > 0)
                .collect()
        })
        .collect()
}

pub(crate) fn parse_entities(raw: &Value) -> Vec<TextEntity> {
    raw.as_array()
        .into_iter()
        .flatten()
        .filter_map(|entity| {
            Some(TextEntity {
                kind: entity["type"].as_str()?.to_owned(),
                offset: usize::try_from(entity["offset"].as_u64()?).ok()?,
                length: usize::try_from(entity["length"].as_u64()?).ok()?,
                url: entity["url"].as_str().map(str::to_owned),
                user_id: entity["user"]["id"].as_i64(),
            })
        })
        .collect()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatPermissions {
    pub can_send_messages: bool,
    pub can_send_audios: bool,
    pub can_send_documents: bool,
    pub can_send_photos: bool,
    pub can_send_videos: bool,
    pub can_send_video_notes: bool,
    pub can_send_voice_notes: bool,
    pub can_send_polls: bool,
    pub can_send_other_messages: bool,
    pub can_add_web_page_previews: bool,
    pub can_react_to_messages: bool,
    pub can_edit_tag: bool,
    pub can_change_info: bool,
    pub can_invite_users: bool,
    pub can_pin_messages: bool,
    pub can_manage_topics: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SendMessageOptions<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_thread_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_markup: Option<&'a InlineKeyboardMarkup>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_parameters: Option<ReplyParameters>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplyParameters {
    pub message_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_sending_without_reply: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct InlineKeyboardMarkup {
    pub inline_keyboard: Vec<Vec<InlineKeyboardButton>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InlineKeyboardButton {
    pub text: String,
    #[serde(flatten)]
    pub action: ButtonAction,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ButtonAction {
    Url(String),
    CallbackData(String),
    WebApp { url: String },
}

#[derive(Debug, Clone, Serialize)]
pub struct BotCommand<'a> {
    pub command: &'a str,
    pub description: &'a str,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BotCommandScope {
    Default,
    AllPrivateChats,
    AllGroupChats,
    AllChatAdministrators,
    Chat { chat_id: i64 },
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinRequestResult {
    Approve,
    Decline,
    Queue,
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct BotSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_join_request_queries: Option<bool>,
}
