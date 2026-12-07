//! Parse each update independently and preserve its unrecognised data.

use serde_json::Value;

use super::types::{CallbackQuery, ChatJoinRequest, ChatMemberUpdated, Message};

pub const ALLOWED_UPDATES: [&str; 6] = [
    "message",
    "edited_message",
    "callback_query",
    "chat_member",
    "my_chat_member",
    "chat_join_request",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub update_id: Option<i64>,
    pub kind: UpdateKind,
    pub raw: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum UpdateKind {
    Message(Box<Message>),
    EditedMessage(Box<Message>),
    CallbackQuery(Box<CallbackQuery>),
    ChatMember(Box<ChatMemberUpdated>),
    MyChatMember(Box<ChatMemberUpdated>),
    ChatJoinRequest(Box<ChatJoinRequest>),
    Other,
}

impl Update {
    pub fn from_raw(raw: Value) -> Self {
        let update_id = raw["update_id"].as_i64();
        let kind = ALLOWED_UPDATES
            .iter()
            .find_map(|&name| {
                let payload = raw.get(name).filter(|payload| !payload.is_null())?.clone();
                let kind = match name {
                    "message" => UpdateKind::Message(Box::new(Message::from_raw(payload))),
                    "edited_message" => UpdateKind::EditedMessage(Box::new(Message::from_raw(payload))),
                    "callback_query" => UpdateKind::CallbackQuery(Box::new(CallbackQuery::from_raw(payload))),
                    "chat_member" => UpdateKind::ChatMember(Box::new(ChatMemberUpdated::from_raw(payload))),
                    "my_chat_member" => UpdateKind::MyChatMember(Box::new(ChatMemberUpdated::from_raw(payload))),
                    "chat_join_request" => UpdateKind::ChatJoinRequest(Box::new(ChatJoinRequest::from_raw(payload))),
                    _ => return None,
                };
                Some(kind)
            })
            .unwrap_or(UpdateKind::Other);
        Self { update_id, kind, raw }
    }
}
