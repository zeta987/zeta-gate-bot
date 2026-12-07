//! Validation of Telegram Mini App initData with the bot token.

use std::collections::{BTreeMap, btree_map::Entry};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;
use thiserror::Error;

use crate::config::parse_decimal_i64;

const MAX_INIT_DATA_CHARS: usize = 8192;
const DEFAULT_FUTURE_SKEW: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum InitDataError {
    #[error("empty or oversized initData")]
    EmptyOrOversized,
    #[error("malformed initData")]
    Malformed,
    #[error("duplicate initData field")]
    DuplicateField,
    #[error("hash missing")]
    HashMissing,
    #[error("bad signature")]
    BadSignature,
    #[error("auth_date missing")]
    AuthDateMissing,
    #[error("auth_date in the future")]
    Future,
    #[error("initData expired")]
    Expired,
    #[error("user missing")]
    UserMissing,
    #[error("chat malformed")]
    ChatMalformed,
}

#[derive(PartialEq, Eq)]
pub struct InitData {
    pub user_id: i64,
    pub first_name: String,
    pub last_name: String,
    pub username: Option<String>,
    pub language_code: Option<String>,
    pub auth_date: i64,
    pub chat_join_request_query_id: Option<String>,
    pub chat_id: Option<i64>,
    pub raw_fields: BTreeMap<String, String>,
}

impl fmt::Debug for InitData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InitData").finish_non_exhaustive()
    }
}

impl InitData {
    pub fn full_name(&self) -> String {
        match (self.first_name.is_empty(), self.last_name.is_empty()) {
            (true, _) => self.last_name.clone(),
            (_, true) => self.first_name.clone(),
            _ => format!("{} {}", self.first_name, self.last_name),
        }
    }
}

pub fn validate_init_data(
    bot_token: &str,
    init_data: &str,
    max_age: i64,
    now: SystemTime,
) -> Result<InitData, InitDataError> {
    validate_init_data_with_skew(bot_token, init_data, max_age, now, DEFAULT_FUTURE_SKEW)
}

pub fn validate_init_data_with_skew(
    bot_token: &str,
    init_data: &str,
    max_age: i64,
    now: SystemTime,
    max_future_skew: i64,
) -> Result<InitData, InitDataError> {
    if init_data.is_empty() || init_data.chars().take(MAX_INIT_DATA_CHARS + 1).count() > MAX_INIT_DATA_CHARS {
        return Err(InitDataError::EmptyOrOversized);
    }
    // Match parse_qsl(strict_parsing=True): each pair must have an equals sign.
    if init_data.split('&').any(|pair| !pair.contains('=')) {
        return Err(InitDataError::Malformed);
    }
    let mut fields = BTreeMap::new();
    for (key, value) in form_urlencoded::parse(init_data.as_bytes()).into_owned() {
        match fields.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(value);
            }
            Entry::Occupied(_) => return Err(InitDataError::DuplicateField),
        }
    }
    let received = fields
        .remove("hash")
        .filter(|value| !value.is_empty())
        .ok_or(InitDataError::HashMissing)?;
    if received.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Err(InitDataError::BadSignature);
    }
    let mut digest = [0u8; 32];
    hex::decode_to_slice(received, &mut digest).map_err(|_| InitDataError::BadSignature)?;
    let mut secret = Hmac::<Sha256>::new_from_slice(b"WebAppData").expect("HMAC accepts keys of any length");
    secret.update(bot_token.as_bytes());
    let mut mac =
        Hmac::<Sha256>::new_from_slice(&secret.finalize().into_bytes()).expect("HMAC accepts keys of any length");
    for (index, (key, value)) in fields.iter().enumerate() {
        if index != 0 {
            mac.update(b"\n");
        }
        mac.update(key.as_bytes());
        mac.update(b"=");
        mac.update(value.as_bytes());
    }
    mac.verify_slice(&digest).map_err(|_| InitDataError::BadSignature)?;

    let auth_date = fields
        .get("auth_date")
        .and_then(|value| parse_decimal_i64(value))
        .ok_or(InitDataError::AuthDateMissing)?;
    let now = match now.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    let nanos = |seconds: i64| i128::from(seconds) * 1_000_000_000;
    let age = now - nanos(auth_date);
    if age < -nanos(max_future_skew) {
        return Err(InitDataError::Future);
    }
    if age > nanos(max_age) {
        return Err(InitDataError::Expired);
    }

    let user: Value = fields
        .get("user")
        .and_then(|raw| serde_json::from_str(raw).ok())
        .ok_or(InitDataError::UserMissing)?;
    let user_id = telegram_id(&user["id"]).ok_or(InitDataError::UserMissing)?;
    let chat_id = fields
        .get("chat")
        .map(|raw| {
            let chat: Value = serde_json::from_str(raw).map_err(|_| InitDataError::ChatMalformed)?;
            telegram_id(&chat["id"]).ok_or(InitDataError::ChatMalformed)
        })
        .transpose()?;

    Ok(InitData {
        user_id,
        first_name: user["first_name"].as_str().unwrap_or_default().to_owned(),
        last_name: user["last_name"].as_str().unwrap_or_default().to_owned(),
        username: user["username"].as_str().map(str::to_owned),
        language_code: user["language_code"].as_str().map(str::to_owned),
        chat_join_request_query_id: fields
            .get("chat_join_request_query_id")
            .filter(|value| !value.is_empty())
            .cloned(),
        auth_date,
        chat_id,
        raw_fields: fields,
    })
}

fn telegram_id(id: &Value) -> Option<i64> {
    id.as_i64().or_else(|| id.as_str().and_then(parse_decimal_i64))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const TOKEN: &str = "123456:replace-me";
    const NOW: u64 = 1_700_000_000;

    fn sign(fields: &[(&str, &str)]) -> String {
        let mut sorted = fields.to_vec();
        sorted.sort_unstable_by_key(|&(key, _)| key);
        let check = sorted
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut secret = Hmac::<Sha256>::new_from_slice(b"WebAppData").unwrap();
        secret.update(TOKEN.as_bytes());
        let mut mac = Hmac::<Sha256>::new_from_slice(&secret.finalize().into_bytes()).unwrap();
        mac.update(check.as_bytes());
        let hash = hex::encode(mac.finalize().into_bytes());
        form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields.iter().copied())
            .append_pair("hash", &hash)
            .finish()
    }

    #[test]
    fn extracts_language_code_when_present_and_hides_fields_in_debug() {
        let now = UNIX_EPOCH + Duration::from_secs(NOW);
        for lang in ["ja", "zh-Hans", "zh-hant-HK", "en-US", "ru", ""] {
            let user = serde_json::json!({
                "id": 42,
                "first_name": "alice",
                "language_code": lang,
            })
            .to_string();
            let raw = sign(&[("user", &user), ("auth_date", "1700000000")]);
            let data = validate_init_data(TOKEN, &raw, 300, now).unwrap();
            assert_eq!(data.language_code.as_deref(), Some(lang));
            let debug = format!("{data:?}");
            assert!(!debug.contains("alice"), "Debug leaked first_name: {debug}");
            if !lang.is_empty() {
                assert!(!debug.contains(lang), "Debug leaked language_code: {debug}");
            }
        }
    }

    #[test]
    fn language_code_is_none_when_absent_or_non_string() {
        let now = UNIX_EPOCH + Duration::from_secs(NOW);
        let cases = [
            serde_json::json!({"id": 42, "first_name": "alice"}),
            serde_json::json!({"id": 42, "first_name": "alice", "language_code": null}),
            serde_json::json!({"id": 42, "first_name": "alice", "language_code": 123}),
            serde_json::json!({"id": 42, "first_name": "alice", "language_code": true}),
            serde_json::json!({"id": 42, "first_name": "alice", "language_code": ["en"]}),
            serde_json::json!({"id": 42, "first_name": "alice", "language_code": {"tag": "en"}}),
        ];
        for user in cases {
            let raw = sign(&[("user", &user.to_string()), ("auth_date", "1700000000")]);
            let data = validate_init_data(TOKEN, &raw, 300, now).unwrap();
            assert_eq!(data.language_code, None, "unexpected language_code for {user}");
        }
    }
}
