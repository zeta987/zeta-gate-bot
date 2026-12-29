#![cfg(feature = "lab")]

#[path = "gate_account/name_learning.rs"]
mod name_learning;

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use zeta_gate::db::{CapSlot, ConfirmedDestinations, Db, NewSession, Transition};
use zeta_gate::gate::account::account_flag;
use zeta_gate::tg::testing::FakeTelegram;
use zeta_gate::tg::{Bot, TgError};

const CHAT_ID: i64 = -100_123;
const USER_ID: i64 = 42;
const NOW: i64 = 1_700_000_000;

#[derive(Default)]
struct Registry {
    match_value: &'static str,
    seen: Mutex<Vec<(i64, String)>>,
}

impl ConfirmedDestinations for Registry {
    async fn confirmed_destination(&self, chat_id: i64, value: &str) -> bool {
        self.seen.lock().unwrap().push((chat_id, value.to_owned()));
        chat_id == CHAT_ID && value == self.match_value
    }
}

fn bot(profile: Result<Value, TgError>) -> (Bot, Arc<FakeTelegram>) {
    let api = Arc::new(FakeTelegram::default());
    api.push_result("getChat", profile);
    (Bot::new(api.clone(), 999, "gate_bot"), api)
}

fn profile_with_channel() -> Value {
    json!({"id":USER_ID, "type":"private", "personal_chat":{"id":-100_456,"type":"channel"}})
}

#[tokio::test]
async fn matches_canonical_bio_title_and_channel_username_without_fetching_posts() {
    for (profile, expected) in [
        (
            json!({"id":USER_ID,"type":"private","bio":"https://Example.test/Offers?preview=1"}),
            "example.test/offers",
        ),
        (
            json!({"id":USER_ID,"type":"private","personal_chat":{"id":-100_456,"type":"channel","title":"Project @ProjectChannel"}}),
            "projectchannel",
        ),
        (
            json!({"id":USER_ID,"type":"private","personal_chat":{"id":-100_456,"type":"channel","username":"Listed_Channel"}}),
            "listed_channel",
        ),
    ] {
        let (bot, api) = bot(Ok(profile));
        let registry = Registry {
            match_value: expected,
            ..Default::default()
        };
        assert_eq!(
            account_flag(&bot, &registry, CHAT_ID, USER_ID).await,
            Some("confirmed_destination")
        );
        assert_eq!(*registry.seen.lock().unwrap(), [(CHAT_ID, expected.to_owned())]);
        assert_eq!(api.calls(), [("getChat".to_owned(), json!({"chat_id":USER_ID}))]);
    }
}

#[tokio::test]
async fn reads_a_personal_chat_text_link_using_telegram_entities() {
    let (bot, api) = bot(Ok(profile_with_channel()));
    api.push_result(
        "getUserPersonalChatMessages",
        Ok(json!([{
            "message_id":1, "text":"😀 Learn",
            "entities":[{"type":"text_link","offset":3,"length":5,"url":"https://example.test/Offer?source=profile"}]
        }])),
    );
    let registry = Registry {
        match_value: "example.test/offer",
        ..Default::default()
    };
    assert_eq!(
        account_flag(&bot, &registry, CHAT_ID, USER_ID).await,
        Some("confirmed_destination")
    );
    assert_eq!(
        *registry.seen.lock().unwrap(),
        [(CHAT_ID, "example.test/offer".to_owned())]
    );
    assert_eq!(
        api.calls(),
        [
            ("getChat".to_owned(), json!({"chat_id":USER_ID})),
            (
                "getUserPersonalChatMessages".to_owned(),
                json!({"user_id":USER_ID,"limit":5})
            ),
        ]
    );
}

#[tokio::test]
async fn reads_personal_caption_entities_and_caps_message_count() {
    let (bot, api) = bot(Ok(profile_with_channel()));
    let mut messages = (1..=5)
        .map(|id| json!({"message_id":id,"text":"Regular update"}))
        .collect::<Vec<_>>();
    messages.push(json!({"message_id":6,"text":"@ConfirmedChannel"}));
    api.push_result("getUserPersonalChatMessages", Ok(json!(messages)));
    let registry = Registry {
        match_value: "confirmedchannel",
        ..Default::default()
    };
    assert_eq!(account_flag(&bot, &registry, CHAT_ID, USER_ID).await, None);
    assert!(registry.seen.lock().unwrap().is_empty());
    let calls = api.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[1],
        (
            "getUserPersonalChatMessages".to_owned(),
            json!({"user_id":USER_ID,"limit":5})
        )
    );
    api.push_result("getChat", Ok(profile_with_channel()));
    api.push_result(
        "getUserPersonalChatMessages",
        Ok(json!([{
            "message_id":1,"caption":"About us",
            "caption_entities":[{"type":"text_link","offset":0,"length":8,"url":"https://t.me/ConfirmedChannel"}]
        }])),
    );
    assert_eq!(
        account_flag(&bot, &registry, CHAT_ID, USER_ID).await,
        Some("confirmed_destination")
    );
}

#[tokio::test]
async fn missing_fields_and_telegram_errors_remain_neutral() {
    let registry = Registry {
        match_value: "profileowner",
        ..Default::default()
    };
    for profile in [
        Ok(
            json!({"id":USER_ID,"type":"private","username":"ProfileOwner","personal_chat":"invalid",
            "birthdate":{"day":1,"month":1},"photo":{"small_file_id":"opaque"}}),
        ),
        Err(TgError::new(400, "getChat failed")),
    ] {
        let (bot, api) = bot(profile);
        assert_eq!(account_flag(&bot, &registry, CHAT_ID, USER_ID).await, None);
        assert_eq!(api.calls(), [("getChat".to_owned(), json!({"chat_id":USER_ID}))]);
    }
    let (bot, api) = bot(Ok(profile_with_channel()));
    api.push_result(
        "getUserPersonalChatMessages",
        Err(TgError::new(503, "messages unavailable")),
    );
    assert_eq!(account_flag(&bot, &registry, CHAT_ID, USER_ID).await, None);
    assert!(registry.seen.lock().unwrap().is_empty());
    assert_eq!(
        api.calls()
            .iter()
            .map(|(method, _)| method.as_str())
            .collect::<Vec<_>>(),
        ["getChat", "getUserPersonalChatMessages"]
    );
}

#[tokio::test]
async fn persists_a_flag_for_an_active_session_and_preserves_other_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("gate.db");
    let db = Db::open(&path).await.unwrap();
    const SID: &str = "fixture-session";
    for (sid, user_id) in [(SID, USER_ID), ("terminal", USER_ID + 1)] {
        db.create_session(NewSession {
            sid,
            kind: "direct",
            chat_id: CHAT_ID,
            chat_title: "Test",
            user_id,
            user_name: "Fixture",
            now: NOW,
            expires_at: NOW + 60,
            query_id: None,
            user_chat_id: None,
            restore_perms: None,
        })
        .await
        .unwrap();
    }
    assert!(!db.confirmed_destination(CHAT_ID, "example.test/offer").await);
    assert_eq!(db.account_flag(SID).await.unwrap(), None);
    assert!(
        db.open_page_with_env(SID, "page", "192.0.2.5", "", Some("{}".to_owned()), NOW)
            .await
            .unwrap()
    );
    db.bind("challenge", "challenge", SID, NOW).await.unwrap();
    assert_eq!(
        db.reserve_redeem(SID, "challenge", "192.0.2.5", NOW, 1).await.unwrap(),
        CapSlot::Allowed
    );

    db.set_account_flag(SID, "confirmed_destination").await.unwrap();
    assert_eq!(
        db.account_flag(SID).await.unwrap().as_deref(),
        Some("confirmed_destination")
    );
    let sql = rusqlite::Connection::open(&path).unwrap();
    let metadata: (String, i64) = sql
        .query_row("SELECT env, redeems FROM session_meta WHERE sid = ?", [SID], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(metadata, ("{}".to_owned(), 1));

    assert!(db.transition("terminal", Transition::to("passed")).await.unwrap());
    for sid in ["missing", "terminal"] {
        db.set_account_flag(sid, "confirmed_destination").await.unwrap();
        assert_eq!(db.account_flag(sid).await.unwrap(), None);
    }
}
