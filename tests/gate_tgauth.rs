use std::time::{Duration, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use serde_json::json;
use sha2::Sha256;
use zeta_gate::gate::tgauth::{InitDataError, validate_init_data};

const TOKEN: &str = "123456:TEST-token";
const NOW: u64 = 1_700_000_000;

fn signed(fields: &[(&str, &str)]) -> String {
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

const TELEGRAM_USER: &str = r#"{"id":42,"first_name":"小明","last_name":"林","username":"ming"}"#;

#[test]
fn accepts_vector_from_python_signer() {
    let raw = concat!(
        "user=%7B%22id%22%3A+42%2C+%22first_name%22%3A+%22%E5%B0%8F+%E6%98%8E%22%7D",
        "&auth_date=1700000000&signature=A%2BB&blank=",
        "&hash=639c859de929c50c7464038e21eb4741655659cce1f40e17f0990a2323c8ce0b",
    );
    let data = validate_init_data(TOKEN, raw, 300, UNIX_EPOCH + Duration::from_secs(NOW)).unwrap();
    assert_eq!(data.first_name, "小 明");
    assert_eq!(data.raw_fields["signature"], "A+B");
    assert_eq!(data.raw_fields["blank"], "");
    assert_eq!(data.chat_join_request_query_id, None);
}

#[test]
fn validates_signed_user_and_optional_join_request() {
    let chat = json!({"id": -100123, "type": "supergroup"}).to_string();
    let raw = signed(&[
        ("user", TELEGRAM_USER),
        ("auth_date", "1700000000"),
        ("chat_join_request_query_id", "q-1"),
        ("chat", &chat),
    ]);
    let data = validate_init_data(TOKEN, &raw, 300, UNIX_EPOCH + Duration::from_secs(NOW)).unwrap();
    assert_eq!(data.user_id, 42);
    assert_eq!(data.username.as_deref(), Some("ming"));
    assert_eq!(data.full_name(), "小明 林");
    assert_eq!(data.chat_id, Some(-100123));
    assert_eq!(data.chat_join_request_query_id.as_deref(), Some("q-1"));
    assert_eq!(data.raw_fields["chat"], chat);
    assert!(!data.raw_fields.contains_key("hash"));
}

#[test]
fn rejects_wrong_token_tampering_and_duplicates_after_decoding() {
    let now = UNIX_EPOCH + Duration::from_secs(NOW);
    let raw = signed(&[
        ("user", TELEGRAM_USER),
        ("auth_date", "1700000000"),
        ("signature", "A+B"),
        ("blank", ""),
    ]);
    assert_eq!(
        validate_init_data("999:other", &raw, 300, now),
        Err(InitDataError::BadSignature)
    );
    let tampered = raw.replace("signature=A%2BB", "signature=A%2BC");
    assert_ne!(tampered, raw);
    assert_eq!(
        validate_init_data(TOKEN, &tampered, 300, now),
        Err(InitDataError::BadSignature)
    );
    for duplicate in ["%75ser=", "h%61sh="] {
        assert_eq!(
            validate_init_data(TOKEN, &format!("{raw}&{duplicate}"), 300, now),
            Err(InitDataError::DuplicateField)
        );
    }
}

#[test]
fn rejects_missing_hash_empty_malformed_and_oversized_input() {
    let now = UNIX_EPOCH + Duration::from_secs(NOW);
    assert_eq!(
        validate_init_data(TOKEN, "auth_date=1&user=%7B%7D", 300, now),
        Err(InitDataError::HashMissing)
    );
    for raw in ["", &"a".repeat(8193)] {
        assert_eq!(
            validate_init_data(TOKEN, raw, 300, now),
            Err(InitDataError::EmptyOrOversized)
        );
    }
    for raw in ["auth_date=1&bare", "auth_date=1&&hash=", "auth_date=1&"] {
        assert_eq!(validate_init_data(TOKEN, raw, 300, now), Err(InitDataError::Malformed));
    }
    assert_eq!(
        validate_init_data(TOKEN, &format!("user={}", "明".repeat(8187)), 300, now),
        Err(InitDataError::HashMissing)
    );
}

#[test]
fn preserves_exact_age_and_future_skew_boundaries() {
    let raw = signed(&[("user", TELEGRAM_USER), ("auth_date", "1700000000")]);
    let signed_at = UNIX_EPOCH + Duration::from_secs(NOW);
    let millis = Duration::from_millis(1);
    let max_age = Duration::from_secs(300);
    let skew = Duration::from_secs(60);
    assert!(validate_init_data(TOKEN, &raw, 300, signed_at + max_age).is_ok());
    assert!(validate_init_data(TOKEN, &raw, 300, signed_at - skew).is_ok());
    assert_eq!(
        validate_init_data(TOKEN, &raw, 300, signed_at + max_age + millis),
        Err(InitDataError::Expired)
    );
    assert_eq!(
        validate_init_data(TOKEN, &raw, 300, signed_at - skew - millis),
        Err(InitDataError::Future)
    );
}

#[test]
fn handles_authenticated_decimal_values_and_rejects_invalid_shapes() {
    let now = UNIX_EPOCH + Duration::from_secs(NOW);
    let raw = signed(&[("user", r#"{"id":"４_２"}"#), ("auth_date", "+１_７００_０００_０００")]);
    assert_eq!(validate_init_data(TOKEN, &raw, 300, now).unwrap().user_id, 42);
    for (fields, expected) in [
        (&[("user", TELEGRAM_USER)][..], InitDataError::AuthDateMissing),
        (
            &[("auth_date", "1700000000"), ("user", "[]")],
            InitDataError::UserMissing,
        ),
        (
            &[("auth_date", "1700000000"), ("user", r#"{"id":1.5}"#)],
            InitDataError::UserMissing,
        ),
        (
            &[("auth_date", "1700000000"), ("user", TELEGRAM_USER), ("chat", "null")],
            InitDataError::ChatMalformed,
        ),
    ] {
        assert_eq!(validate_init_data(TOKEN, &signed(fields), 300, now), Err(expected));
    }
}
