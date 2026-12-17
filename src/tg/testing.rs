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
        "sendMessage" => json!({"message_id": 1, "chat": {"id": body["chat_id"]}}),
        "editMessageText" => {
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
