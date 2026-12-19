//! In-memory Telegram implementation for tests and the local lab.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use serde_json::{Value, json};

use super::{TelegramApi, TgError};

type CallResult = Result<Value, TgError>;

#[derive(Default)]
pub struct FakeTelegram {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    calls: Vec<(String, Value)>,
    results: HashMap<String, VecDeque<CallResult>>,
    downloads: VecDeque<Option<Vec<u8>>>,
}

impl FakeTelegram {
    pub fn push_download(&self, result: Option<Vec<u8>>) {
        self.state
            .lock()
            .expect("fake Telegram lock poisoned")
            .downloads
            .push_back(result);
    }

    pub fn push_result(&self, method: &str, result: Result<Value, TgError>) {
        self.state
            .lock()
            .expect("fake Telegram lock poisoned")
            .results
            .entry(method.to_owned())
            .or_default()
            .push_back(result);
    }

    pub fn calls(&self) -> Vec<(String, Value)> {
        self.state.lock().expect("fake Telegram lock poisoned").calls.clone()
    }
}

impl TelegramApi for FakeTelegram {
    fn download_file<'a>(&'a self, _path: &'a str) -> Pin<Box<dyn Future<Output = Option<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            self.state
                .lock()
                .expect("fake Telegram lock poisoned")
                .downloads
                .pop_front()
                .flatten()
        })
    }

    fn call_raw<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
        Box::pin(async move {
            let mut state = self.state.lock().expect("fake Telegram lock poisoned");
            let result = state
                .results
                .get_mut(method)
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(|| Ok(default_result(method, &body)));
            let recorded = if method.eq_ignore_ascii_case("getFile") {
                Value::Null
            } else {
                body
            };
            state.calls.push((method.to_owned(), recorded));
            result
        })
    }
}

fn default_result(method: &str, body: &Value) -> Value {
    match method {
        "sendMessage" | "sendRichMessage" => json!({"message_id": 1, "chat": {"id": body["chat_id"]}}),
        "editMessageText" | "editMessageReplyMarkup" => {
            json!({"message_id": body["message_id"], "chat": {"id": body["chat_id"]}})
        }
        "getChat" => json!({"id": body["chat_id"]}),
        "getChatMember" => json!({"status": "member", "user": {"id": body["user_id"]}}),
        "getMe" => json!({"id": 1, "is_bot": true, "first_name": "Lab", "username": "example_bot"}),
        "getUpdates" | "getUserPersonalChatMessages" => json!([]),
        "getUserProfilePhotos" => json!({"total_count": 0, "photos": []}),
        _ => json!(true),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::tg::Bot;

    #[tokio::test]
    async fn rich_cards_use_rich_payloads_and_keyboard_only_edits_keep_the_body() {
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 1, "test");
        let empty = crate::tg::types::InlineKeyboardMarkup::default();
        let sent = bot
            .send_rich_message(
                -10,
                "<p>Offer</p>",
                crate::tg::types::SendMessageOptions {
                    reply_markup: Some(&empty),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!((sent.chat.id, sent.message_id), (-10, 1));
        bot.edit_rich_message(-10, 1, "<p>Done</p>", &empty).await.unwrap();
        bot.clear_message_keyboard(-10, 1).await.unwrap();
        let keyboard = json!({"inline_keyboard":[]});
        assert_eq!(
            api.calls(),
            [
                (
                    "sendRichMessage".to_owned(),
                    json!({
                        "chat_id":-10, "rich_message":{"markdown":"<p>Offer</p>","skip_entity_detection":true},
                        "reply_markup":keyboard,
                    })
                ),
                (
                    "editMessageText".to_owned(),
                    json!({
                        "chat_id":-10,"message_id":1, "rich_message":{"markdown":"<p>Done</p>","skip_entity_detection":true},
                        "reply_markup":keyboard,
                    })
                ),
                (
                    "editMessageReplyMarkup".to_owned(),
                    json!({"chat_id":-10,"message_id":1,"reply_markup":keyboard})
                ),
            ]
        );
    }

    #[tokio::test]
    async fn rich_help_carries_the_reply_and_topic_without_a_keyboard() {
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 1, "test");
        let options = crate::tg::types::SendMessageOptions {
            message_thread_id: Some(30),
            reply_parameters: Some(crate::tg::types::ReplyParameters {
                message_id: 49,
                allow_sending_without_reply: None,
            }),
            ..Default::default()
        };
        bot.send_rich_message(-10, "<p>Help</p>", options).await.unwrap();
        assert_eq!(
            api.calls(),
            [(
                "sendRichMessage".to_owned(),
                json!({
                    "chat_id":-10, "message_thread_id":30, "reply_parameters":{"message_id":49},
                    "rich_message":{"markdown":"<p>Help</p>","skip_entity_detection":true},
                })
            )]
        );
    }

    #[tokio::test]
    async fn ban_and_revoke_requests_permanent_ban_without_changing_regular_bans() {
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 1, "test");
        assert!(bot.ban_and_revoke(-10, 42).await.unwrap());
        assert!(bot.ban_chat_member(-10, 42, Some(123)).await.unwrap());
        assert_eq!(
            api.calls(),
            [
                (
                    "banChatMember".to_owned(),
                    json!({"chat_id":-10,"user_id":42,"revoke_messages":true})
                ),
                (
                    "banChatMember".to_owned(),
                    json!({"chat_id":-10,"user_id":42,"until_date":123})
                ),
            ]
        );
    }
}
