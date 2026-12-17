use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use serde_json::{Value, json};

use crate::clock::{Clock, TestClock};
use crate::config::Settings;
use crate::db::{Db, moderation::Revision};
use crate::gate::capd::{CapClient, CapConfig};
use crate::gate::verifier::Verifier;
use crate::tg::testing::FakeTelegram;
use crate::tg::{Bot, DatedTelegramResponse, TelegramApi};

use super::*;

const CHAT: i64 = -1001234567890;
const ADMIN_CHAT: i64 = -100999;
const SENDER: i64 = 83;
const ADMIN: i64 = 9;
const MESSAGE: i64 = 51;
const CARD: i64 = 1;
const COPY: i64 = 701;
const POSTED: i64 = 1_800_000_000;
const DUE: i64 = POSTED + 90;

#[tokio::test]
async fn qualifying_first_message_enrolls_through_dispatch_and_same_text_edit_retires_it() {
    let f = Fixture::open("verify", "review").await;
    let source = json!({
        "message_id": MESSAGE + 1, "date": POSTED, "chat": {"id": CHAT, "type": "supergroup"},
        "from": {"id": SENDER + 1, "is_bot": false, "first_name": "Fixture"},
        "text": "gpt现在多少钱 🌻🌙"
    });
    let update = |kind: &str| crate::tg::update::Update::from_raw(json!({(kind): source}));
    f.dispatcher.dispatch(update("message")).await;
    let due = f.dispatcher.db.due_probes(DUE).await.unwrap();
    assert!(due.iter().any(|p| p.message_id == MESSAGE + 1));
    f.dispatcher.dispatch(update("edited_message")).await;
    assert!(
        f.dispatcher
            .db
            .due_probes(DUE)
            .await
            .unwrap()
            .iter()
            .all(|p| p.message_id != MESSAGE + 1)
    );
}

struct Fixture {
    dispatcher: Dispatcher,
    clock: Arc<TestClock>,
    api: Arc<ProbeTelegram>,
    id: i64,
}

#[tokio::test]
async fn a_new_restriction_retires_a_pending_probe_before_its_check() {
    let f = Fixture::open("verify", "review").await;
    let user = json!({"id": SENDER, "is_bot": false, "first_name": "Fixture"});
    f.dispatcher
        .dispatch(crate::tg::update::Update::from_raw(json!({
            "chat_member": {
                "chat":{"id": CHAT, "type":"supergroup"}, "date":POSTED+1,
                "from":{"id": ADMIN, "is_bot":false, "first_name":"Moderator"},
                "old_chat_member":{"status":"member", "user":user},
                "new_chat_member":{"status":"restricted", "is_member":true, "user":user}
            }
        })))
        .await;
    assert!(f.dispatcher.db.due_probes(DUE).await.unwrap().is_empty());
}

#[derive(Default)]
struct ProbeTelegram {
    wire: FakeTelegram,
    dates: Mutex<VecDeque<(Option<SystemTime>, Duration)>>,
}

impl TelegramApi for ProbeTelegram {
    fn call_raw<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
        self.wire.call_raw(method, body)
    }

    fn call_once_dated<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<DatedTelegramResponse, TgError>> + Send + 'a>> {
        Box::pin(async move {
            let (server_date, delay) = self.dates.lock().unwrap().pop_front().unwrap_or_default();
            let value = self.wire.call_raw(method, body).await?;
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            Ok(DatedTelegramResponse { value, server_date })
        })
    }
}

impl Fixture {
    async fn open(method: &str, action: &str) -> Self {
        let settings = Arc::new(
            Settings::from_pairs([
                ("BOT_TOKEN", "42:TEST"),
                ("CAP_ADMIN_KEY", "test-admin-key"),
                ("PUBLIC_BASE_URL", "https://gate.example.test"),
                ("ALLOWED_CHAT_IDS", "-1001234567890"),
                ("ADMIN_CHAT_ID", "-100999"),
                ("PROBE_DELETE_CHAT_IDS", "-1001234567890"),
                ("PROBE_DELETE_METHOD", method),
                ("PROBE_DELETE_ACTION", action),
            ])
            .unwrap(),
        );
        let db = Db::open(":memory:").await.unwrap();
        let api = Arc::new(ProbeTelegram::default());
        let bot = Bot::new(api.clone(), 42, "fixture_gate_bot");
        let clock = Arc::new(TestClock::new(UNIX_EPOCH + Duration::from_secs(POSTED as u64)));
        let cap = Arc::new(
            CapClient::new(
                reqwest::Client::new(),
                CapConfig {
                    base_url: "http://127.0.0.1:1".to_owned(),
                    admin_key: settings.cap_admin_key.clone(),
                    key_name: settings.cap_site_key_name.clone(),
                    public_origin: settings.public_origin().to_owned(),
                    hashwx_difficulty: settings.cap_hashwx_difficulty,
                    block_agents: settings.cap_block_agents.clone(),
                    behavior: settings.cap_behavior.clone(),
                    detect_automated_interactions: settings.cap_detect_automated_interactions,
                },
            )
            .unwrap(),
        );
        let verifier = Arc::new(Verifier::new(
            bot.clone(),
            db.clone(),
            cap,
            settings.clone(),
            clock.clone(),
        ));
        db.note_chat(CHAT, "Example Group", POSTED).await.unwrap();
        db.record_seen(CHAT, SENDER, None, "Stored Name", POSTED).await.unwrap();
        db.observe_member(CHAT, SENDER, POSTED).await.unwrap();
        db.index_message(CHAT, MESSAGE, SENDER, POSTED, false).await.unwrap();
        db.save_revision(&Revision {
            chat_id: CHAT,
            message_id: MESSAGE,
            user_id: Some(SENDER),
            sender_chat_id: None,
            date: POSTED,
            edit_date: None,
            revision: 1,
            digest: "probe-test".to_owned(),
            score: 0.0,
            lexicon: 0.0,
            destinations: Vec::new(),
            reasons: Vec::new(),
            excerpt: None,
            dense_len: 8,
            snapshot: "{}".to_owned(),
            non_tenured: true,
        })
        .await
        .unwrap();
        let id = db
            .create_probe(CHAT, SENDER, MESSAGE, POSTED, POSTED)
            .await
            .unwrap()
            .unwrap();
        let dispatcher = Dispatcher::new(verifier, bot, db, settings, clock.clone());
        Self {
            dispatcher,
            clock,
            api,
            id,
        }
    }

    fn private_destination(&self) {
        self.result("getChat", json!({"id": ADMIN_CHAT, "type": "supergroup"}));
    }

    fn current_moderator(&self) {
        self.result(
            "getChatMember",
            json!({"user":{"id":ADMIN,"is_bot":false},"status":"creator"}),
        );
    }

    fn target(&self, status: &str, is_bot: bool) {
        self.result(
            "getChatMember",
            json!({"user":{"id":SENDER,"is_bot":is_bot,"first_name":"Alice","last_name":"Example"},"status":status}),
        );
    }

    fn dated_target(&self, date: Option<SystemTime>, delay: Duration) {
        self.target("member", false);
        self.api.dates.lock().unwrap().push_back((date, delay));
    }

    fn result(&self, method: &str, value: Value) {
        self.api.wire.push_result(method, Ok(value));
    }

    fn error(&self, method: &str, code: i32, description: &str) {
        self.api.wire.push_result(method, Err(TgError::new(code, description)));
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        self.api
            .wire
            .calls()
            .into_iter()
            .filter(|(name, _)| name == method)
            .map(|(_, body)| body)
            .collect()
    }

    fn make_due(&self) {
        self.clock.set(UNIX_EPOCH + Duration::from_secs(DUE as u64));
    }

    async fn outcome(&self) -> Option<ProbeOutcome> {
        self.dispatcher.db.probe(self.id).await.unwrap().unwrap().outcome
    }

    async fn click(&self, action: &str, actor: i64, card: i64) {
        let sent = self.calls("sendMessage");
        self.click_with_text(action, actor, card, sent[0]["text"].as_str().unwrap())
            .await;
    }

    async fn click_with_text(&self, action: &str, actor: i64, card: i64, text: &str) {
        let query = CallbackQuery::from_raw(json!({
            "id":"callback", "from":{"id":actor,"is_bot":false},
            "message":{"message_id":card,"chat":{"id":ADMIN_CHAT,"type":"supergroup"},"date":DUE,"text":text,
                "entities":[{"type":"text_link","offset":0,"length":2,"url":"https://example.org/other"}]},
        }));
        self.dispatcher
            .on_probe_button(&query, &format!("pd:{}:{action}", self.id))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn only_an_exact_legacy_probe_header_is_upgraded_on_pass() {
    for (chat, user, message) in [
        (CHAT, SENDER, MESSAGE),
        (CHAT - 1, SENDER, MESSAGE),
        (CHAT, SENDER + 1, MESSAGE),
        (CHAT, SENDER, MESSAGE * 10),
    ] {
        let f = Fixture::open("reaction", "review").await;
        f.make_due();
        f.private_destination();
        f.target("member", false);
        f.dispatcher.sweep_probes().await;
        f.current_moderator();
        f.private_destination();
        let header = "🔎 低優先審核｜首則產品提問仍在群組";
        let suffix = format!("https://t.me/c/1234567890/{MESSAGE}\n\n{KICK_NOTE}");
        let legacy = format!("{header}\n來源群組 {chat}\n成員 {user}\n訊息 {message}\n{suffix}");
        f.click_with_text("p", ADMIN, CARD, &legacy).await;
        let expected = if (chat, user, message) == (CHAT, SENDER, MESSAGE) {
            format!(
                "{header}\n來源群組 Example Group（{CHAT}）\n成員 Stored Name（{SENDER}）\n訊息 {MESSAGE}\n{suffix}"
            )
        } else {
            legacy
        };
        assert_eq!(f.calls("editMessageText")[0]["text"], format!("{expected}\n\n{PASSED}"));
        let edits = f.calls("editMessageText");
        if (chat, user, message) == (CHAT, SENDER, MESSAGE) {
            assert_eq!(
                edits[0]["entities"][0]["url"],
                format!("https://t.me/c/1234567890/{MESSAGE}")
            );
        } else {
            assert!(edits[0].get("entities").is_none());
        }
        assert!(f.calls("banChatMember").is_empty());
    }
}

#[tokio::test]
async fn surviving_source_copy_is_silent_protected_and_retried_for_cleanup() {
    let f = Fixture::open("copy", "review").await;
    f.dispatcher.sweep_probes().await;
    assert!(f.api.wire.calls().is_empty());

    f.make_due();
    f.private_destination();
    f.target("member", false);
    f.result("copyMessage", json!({"message_id":COPY}));
    f.error("deleteMessage", 500, "temporary copy cleanup failure");
    f.dispatcher.sweep_probes().await;
    assert_eq!(f.outcome().await, Some(ProbeOutcome::Present));
    assert_eq!(
        f.calls("copyMessage"),
        [json!({
            "chat_id": ADMIN_CHAT,
            "from_chat_id": CHAT,
            "message_id": MESSAGE,
            "disable_notification": true,
            "protect_content": true,
        })]
    );
    assert_eq!(
        f.calls("deleteMessage"),
        [json!({"chat_id":ADMIN_CHAT,"message_id":COPY})]
    );
    let cards = f.calls("sendMessage");
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["chat_id"], ADMIN_CHAT);
    assert_eq!(cards[0]["disable_notification"], true);
    let text = cards[0]["text"].as_str().unwrap();
    assert!(text.contains(&format!("來源群組 Example Group（{CHAT}）")));
    assert!(text.contains(&format!("成員 Alice Example（{SENDER}）")));
    assert!(text.contains(&format!("https://t.me/c/1234567890/{MESSAGE}")));
    assert!(cards[0].get("parse_mode").is_none());
    assert_eq!(
        cards[0]["entities"],
        json!([{
            "type":"text_link",
            "offset":"🔎 低優先審核｜首則產品提問仍在群組\n來源群組 ".encode_utf16().count(),
            "length":"Example Group".encode_utf16().count(),
            "url":format!("https://t.me/c/1234567890/{MESSAGE}")
        }])
    );
    assert_eq!(f.calls("getChatMember").len(), 1);
    let buttons = cards[0]["reply_markup"]["inline_keyboard"][0].as_array().unwrap();
    assert_eq!(buttons.len(), 2);
    assert_eq!(buttons[0]["text"], "Kick");
    assert_eq!(buttons[1]["text"], "✅ 正常放行");

    f.dispatcher.sweep_probes().await;
    assert_eq!(f.calls("deleteMessage").len(), 2);
    assert!(f.dispatcher.db.pending_probe_copies().await.unwrap().is_empty());

    f.current_moderator();
    f.private_destination();
    f.click("p", ADMIN, CARD).await;
    assert_eq!(f.calls("answerCallbackQuery")[0]["text"], PASSED);
    assert_eq!(f.calls("editMessageText")[0]["text"], format!("{text}\n\n{PASSED}"));
    assert_eq!(f.calls("editMessageText")[0]["entities"], cards[0]["entities"]);
    assert!(f.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn kicking_a_present_probe_drops_the_post_link_even_if_the_response_is_lost() {
    for confirmed in [true, false] {
        let f = Fixture::open("reaction", "review").await;
        f.make_due();
        f.private_destination();
        f.target("member", false);
        f.dispatcher.sweep_probes().await;
        let post = format!("https://t.me/c/1234567890/{MESSAGE}");
        assert_eq!(f.calls("sendMessage")[0]["entities"][0]["url"], post);
        f.current_moderator();
        f.private_destination();
        f.dated_target(Some(f.clock.now()), Duration::ZERO);
        if !confirmed {
            f.error("banChatMember", 0, "request timed out");
        }
        f.click("k", ADMIN, CARD).await;
        let edits = f.calls("editMessageText");
        assert_eq!(edits.len(), 1);
        assert_eq!(
            edits[0]["entities"][0]["url"],
            "https://web.telegram.org/k/#-1234567890"
        );
        let body = edits[0]["text"].as_str().unwrap();
        assert!(!body.contains(&post));
        assert!(body.contains(&format!("訊息 {MESSAGE}\n\n{KICK_NOTE}")));
        assert!(body.ends_with(if confirmed { KICKED } else { KICK_UNCONFIRMED }));
    }
}

#[tokio::test]
async fn unavailable_source_requires_bound_card_and_live_moderator_and_kicks_once() {
    let f = Fixture::open("reaction", "review").await;
    f.make_due();
    f.private_destination();
    f.target("member", false);
    f.error("setMessageReaction", 400, "Bad Request: message not found");
    f.dispatcher.sweep_probes().await;
    assert_eq!(f.outcome().await, Some(ProbeOutcome::Unavailable));
    assert_eq!(
        f.calls("setMessageReaction"),
        [json!({"chat_id":CHAT,"message_id":MESSAGE,"reaction":[]})]
    );
    assert!(f.calls("copyMessage").is_empty());
    let cards = f.calls("sendMessage");
    assert!(cards[0]["disable_notification"].is_null());
    assert_eq!(
        cards[0]["entities"][0]["url"],
        "https://web.telegram.org/k/#-1234567890"
    );
    let buttons = cards[0]["reply_markup"]["inline_keyboard"][0].as_array().unwrap();
    assert_eq!(buttons.len(), 1);
    assert_eq!(buttons[0]["text"], "Kick");

    f.click("k", ADMIN + 1, CARD).await;
    assert_eq!(f.calls("answerCallbackQuery")[0]["text"], texts::ADMIN_ONLY_COMMAND);

    for card in [CARD + 1, CARD, CARD] {
        f.current_moderator();
        f.private_destination();
        f.dated_target(Some(f.clock.now()), Duration::ZERO);
        f.click("k", ADMIN, card).await;
    }
    assert_eq!(
        f.calls("banChatMember"),
        [json!({"chat_id":CHAT,"user_id":SENDER,"until_date":DUE+60})]
    );
    assert!(f.calls("unbanChatMember").is_empty());
    assert_eq!(f.calls("editMessageText")[0]["entities"], cards[0]["entities"]);
    assert_eq!(
        f.calls("editMessageText")[0]["text"],
        format!("{}\n\n{KICKED}", cards[0]["text"].as_str().unwrap())
    );
    assert!(f.dispatcher.db.ban_record(CHAT, SENDER).await.unwrap().is_none());
    assert!(f.dispatcher.db.is_probe_kick(CHAT, SENDER, DUE + 60).await.unwrap());
}

#[tokio::test]
async fn unclear_or_disagreeing_probe_responses_never_create_a_review() {
    for (code, error_text, copied) in [
        (400, "Bad Request: message not found", true),
        (400, "Bad Request: unknown message error", false),
        (403, "Bad Request: message not found", false),
        (0, "Telegram request timed out", false),
    ] {
        let f = Fixture::open("verify", "review").await;
        f.make_due();
        f.private_destination();
        f.target("member", false);
        f.error("setMessageReaction", code, error_text);
        if copied {
            f.result("copyMessage", json!({"message_id":COPY}));
        }
        f.dispatcher.sweep_probes().await;
        assert_eq!(
            f.outcome().await,
            Some(ProbeOutcome::Indeterminate),
            "{code} {error_text}"
        );
        assert_eq!(f.calls("copyMessage").len(), usize::from(copied));
        assert!(f.calls("sendMessage").is_empty());
        assert!(f.calls("banChatMember").is_empty());
    }
}

#[tokio::test]
async fn reaction_empty_uses_one_protected_copy_to_check_a_retained_message() {
    for method in ["reaction", "verify"] {
        let f = Fixture::open(method, "review").await;
        f.make_due();
        f.private_destination();
        f.target("member", false);
        f.error("setMessageReaction", 400, "Bad Request: REACTION_EMPTY");
        f.result("copyMessage", json!({"message_id":COPY}));
        f.dispatcher.sweep_probes().await;
        assert_eq!(f.outcome().await, Some(ProbeOutcome::Present));
        assert_eq!(f.calls("setMessageReaction").len(), 1);
        assert_eq!(f.calls("copyMessage").len(), 1);
        assert_eq!(
            f.calls("deleteMessage"),
            [json!({"chat_id":ADMIN_CHAT,"message_id":COPY})]
        );
        let cards = f.calls("sendMessage");
        let buttons = cards[0]["reply_markup"]["inline_keyboard"][0].as_array().unwrap();
        assert_eq!(buttons.len(), 2);
        assert!(f.calls("banChatMember").is_empty());
    }
}

#[tokio::test]
async fn matching_invalid_ids_make_only_a_manual_kick_card_in_every_probe_mode() {
    for (method, action) in [("copy", "kick"), ("reaction", "kick"), ("verify", "review")] {
        let f = Fixture::open(method, action).await;
        f.make_due();
        f.private_destination();
        f.target("member", false);
        f.error("setMessageReaction", 400, "Bad Request: MESSAGE_ID_INVALID");
        f.error("copyMessage", 400, "Bad Request: MESSAGE_ID_INVALID");
        f.dispatcher.sweep_probes().await;
        assert_eq!(f.outcome().await, Some(ProbeOutcome::UnavailableForReview));
        assert_eq!(
            f.calls("setMessageReaction"),
            [json!({"chat_id":CHAT,"message_id":MESSAGE,"reaction":[]})]
        );
        let methods: Vec<_> = f
            .api
            .wire
            .calls()
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| matches!(name.as_str(), "setMessageReaction" | "copyMessage"))
            .collect();
        let expected = if method == "copy" {
            ["copyMessage", "setMessageReaction"]
        } else {
            ["setMessageReaction", "copyMessage"]
        };
        assert_eq!(methods, expected);
        let copies = f.calls("copyMessage");
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0]["from_chat_id"], CHAT);
        assert_eq!(copies[0]["message_id"], MESSAGE);
        assert_eq!(f.calls("getChatMember").len(), 1);
        assert!(f.calls("banChatMember").is_empty());

        let cards = f.calls("sendMessage");
        assert_eq!(cards.len(), 1);
        assert!(
            cards[0]["text"]
                .as_str()
                .unwrap()
                .contains("目前無法存取首則產品提問，原因未確認")
        );
        let buttons = cards[0]["reply_markup"]["inline_keyboard"][0].as_array().unwrap();
        assert_eq!(buttons.len(), 1);
        assert_eq!(buttons[0]["text"], "Kick");

        f.click("p", ADMIN, CARD).await;
        assert_eq!(f.calls("answerCallbackQuery")[0]["text"], STALE);
        f.current_moderator();
        f.private_destination();
        f.dated_target(Some(f.clock.now()), Duration::ZERO);
        f.click("k", ADMIN, CARD).await;
        assert_eq!(
            f.calls("banChatMember"),
            [json!({"chat_id":CHAT,"user_id":SENDER,"until_date":DUE+60})]
        );
    }
}

#[tokio::test]
async fn recovered_review_only_outcome_stays_manual_after_auto_kick_is_enabled() {
    let mut f = Fixture::open("reaction", "review").await;
    f.make_due();
    let db = &f.dispatcher.db;
    assert!(db.claim_probe_check(f.id, DUE).await.unwrap().is_some());
    assert!(
        db.publish_probe_result(f.id, ProbeOutcome::UnavailableForReview, DUE)
            .await
            .unwrap()
    );
    Arc::make_mut(&mut f.dispatcher.settings).probe_delete_action = ProbeDeleteAction::Kick;
    f.private_destination();
    f.dispatcher.sweep_probes().await;
    assert!(f.calls("getChatMember").is_empty());
    assert!(f.calls("banChatMember").is_empty());
    let cards = f.calls("sendMessage");
    assert_eq!(cards.len(), 1);
    assert!(
        cards[0]["text"]
            .as_str()
            .unwrap()
            .contains(&format!("成員 Stored Name（{SENDER}）"))
    );
    assert_eq!(cards[0]["reply_markup"]["inline_keyboard"][0][0]["text"], "Kick");
}

#[tokio::test]
async fn uncorroborated_invalid_ids_never_create_actions() {
    let invalid_id = TgError::new(400, "Bad Request: MESSAGE_ID_INVALID");
    let migrated_invalid_id = TgError {
        migrate_to_chat_id: Some(-100321),
        ..invalid_id.clone()
    };
    for (method, reaction, copy, copies) in [
        (
            "copy",
            Err(TgError::new(400, "Bad Request: REACTION_EMPTY")),
            Err(invalid_id.clone()),
            1,
        ),
        ("copy", Err(migrated_invalid_id.clone()), Err(invalid_id.clone()), 1),
        ("reaction", Err(invalid_id.clone()), Ok(json!({"message_id":COPY})), 1),
        (
            "reaction",
            Err(invalid_id.clone()),
            Err(TgError::new(403, "Bad Request: MESSAGE_ID_INVALID")),
            1,
        ),
        (
            "reaction",
            Err(invalid_id.clone()),
            Err(TgError::new(0, "Telegram request timed out")),
            1,
        ),
        ("reaction", Err(invalid_id.clone()), Err(migrated_invalid_id), 1),
        ("verify", Ok(json!(true)), Err(invalid_id.clone()), 1),
        (
            "verify",
            Err(TgError::new(400, "Bad Request: MESSAGE_ID_INVALID extra detail")),
            Err(invalid_id),
            0,
        ),
    ] {
        let action = if method == "verify" { "review" } else { "kick" };
        let f = Fixture::open(method, action).await;
        f.make_due();
        f.private_destination();
        f.target("member", false);
        f.api.wire.push_result("setMessageReaction", reaction);
        f.api.wire.push_result("copyMessage", copy);
        f.dispatcher.sweep_probes().await;
        assert_eq!(f.outcome().await, Some(ProbeOutcome::Indeterminate), "{method}");
        assert_eq!(f.calls("setMessageReaction").len(), 1);
        assert_eq!(f.calls("copyMessage").len(), copies);
        assert!(f.calls("sendMessage").is_empty());
        assert!(f.calls("banChatMember").is_empty());
    }
}

#[tokio::test]
async fn auto_kick_falls_back_to_copy_on_unavailable_reactions_and_never_retries_the_ban() {
    let f = Fixture::open("reaction", "kick").await;
    f.make_due();
    f.private_destination();
    f.target("member", false);
    f.error("setMessageReaction", 400, "Bad Request: REACTIONS_NOT_AVAILABLE");
    f.error("copyMessage", 400, "Bad Request: message to copy not found");
    f.dated_target(Some(f.clock.now()), Duration::ZERO);
    f.error("banChatMember", 0, "Telegram request timed out");
    f.dispatcher.sweep_probes().await;
    f.dispatcher.sweep_probes().await;
    assert_eq!(f.outcome().await, Some(ProbeOutcome::Unavailable));
    assert_eq!(f.calls("copyMessage").len(), 1);
    assert_eq!(f.calls("banChatMember").len(), 1);
    let cards = f.calls("sendMessage");
    assert_eq!(cards.len(), 1);
    assert!(cards[0]["reply_markup"].is_null());
    assert!(cards[0]["text"].as_str().unwrap().contains(KICK_UNCONFIRMED));
    assert!(cards[0]["text"].as_str().unwrap().contains(&format!(
        "來源群組 Example Group（{CHAT}）\n成員 Alice Example（{SENDER}）"
    )));
}

#[tokio::test]
async fn public_admin_destination_and_privileged_targets_are_ineligible() {
    let f = Fixture::open("copy", "review").await;
    f.make_due();
    f.result(
        "getChat",
        json!({"id":ADMIN_CHAT,"type":"supergroup","active_usernames":["PublicGroup"]}),
    );
    f.dispatcher.sweep_probes().await;
    assert!(f.calls("getChatMember").is_empty());
    assert!(f.calls("copyMessage").is_empty());
    assert!(f.calls("sendMessage").is_empty());

    for (status, is_bot) in [("administrator", false), ("member", true)] {
        let f = Fixture::open("reaction", "kick").await;
        f.make_due();
        f.private_destination();
        f.target("member", false);
        f.error("setMessageReaction", 400, "Bad Request: message not found");
        f.target(status, is_bot);
        f.dispatcher.sweep_probes().await;
        assert_eq!(f.calls("setMessageReaction").len(), 1);
        assert_eq!(f.calls("getChatMember").len(), 2);
        assert!(f.calls("banChatMember").is_empty());
    }
}

#[tokio::test]
async fn privileged_bots_and_failed_membership_reads_retire_before_accessing_source() {
    let ordinary_user = json!({"id":SENDER,"is_bot":false});
    for member in [
        Ok(json!({"user":ordinary_user,"status":"administrator"})),
        Ok(json!({"user":ordinary_user,"status":"creator"})),
        Ok(json!({"user":{"id":SENDER,"is_bot":true},"status":"member"})),
        Err(TgError::new(403, "Forbidden")),
    ] {
        let f = Fixture::open("verify", "review").await;
        f.make_due();
        f.private_destination();
        f.api.wire.push_result("getChatMember", member);
        f.dispatcher.sweep_probes().await;
        assert_eq!(f.calls("getChatMember"), [json!({"chat_id":CHAT,"user_id":SENDER})]);
        assert!(f.calls("setMessageReaction").is_empty());
        assert!(f.calls("copyMessage").is_empty());
        assert!(f.calls("sendMessage").is_empty());
        assert!(f.calls("banChatMember").is_empty());
        assert!(f.dispatcher.db.due_probes(DUE).await.unwrap().is_empty());
    }
}

#[test]
fn kick_clock_checks_five_second_skew_and_age_boundaries() {
    let now = UNIX_EPOCH + Duration::from_secs(DUE as u64);
    let limit = Duration::from_secs(5);
    let over_limit = limit + Duration::from_millis(1);
    assert_eq!(verified_kick_time(Some(now - limit), now, limit), Some(DUE));
    assert_eq!(verified_kick_time(Some(now + limit), now, limit), Some(DUE));
    assert_eq!(verified_kick_time(Some(now - over_limit), now, Duration::ZERO), None);
    assert_eq!(verified_kick_time(Some(now + over_limit), now, Duration::ZERO), None);
    assert_eq!(verified_kick_time(Some(now), now, over_limit), None);
    assert_eq!(verified_kick_time(None, now, Duration::ZERO), None);
}

#[tokio::test(start_paused = true)]
async fn unavailable_stale_skewed_or_slow_telegram_clock_never_sends_a_ban() {
    let now = UNIX_EPOCH + Duration::from_secs(DUE as u64);
    let too_long = Duration::from_secs(6);
    for (date, delay) in [
        (None, Duration::ZERO),
        (Some(now - too_long), Duration::ZERO),
        (Some(now + too_long), Duration::ZERO),
        (Some(now), too_long),
    ] {
        let f = Fixture::open("reaction", "kick").await;
        f.make_due();
        f.private_destination();
        f.target("member", false);
        f.error("setMessageReaction", 400, "Bad Request: message not found");
        f.dated_target(date, delay);
        f.dispatcher.sweep_probes().await;
        f.dispatcher.sweep_probes().await;
        assert!(f.calls("banChatMember").is_empty(), "date {date:?}, delay {delay:?}");
        assert!(!f.dispatcher.db.is_probe_kick(CHAT, SENDER, DUE + 60).await.unwrap());
        let cards = f.calls("sendMessage");
        assert_eq!(cards.len(), 1);
        assert!(cards[0]["text"].as_str().unwrap().contains(KICK_CLOCK_UNVERIFIED));
    }
}
