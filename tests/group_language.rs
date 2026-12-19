#![cfg(feature = "lab")]

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{Value, json};
use tempfile::TempDir;
use zeta_gate::bot::{Dispatcher, texts};
use zeta_gate::clock::TestClock;
use zeta_gate::config::Settings;
use zeta_gate::db::Db;
use zeta_gate::gate::capd::{CapClient, CapConfig};
use zeta_gate::gate::policy::{DAY, fail_ban_seconds};
use zeta_gate::gate::verifier::Verifier;
use zeta_gate::locale::Locale;
use zeta_gate::tg::testing::FakeTelegram;
use zeta_gate::tg::update::Update;
use zeta_gate::tg::{Bot, TelegramApi, TgError};

const CHAT_ZH_CN: i64 = -1001234567890;
const CHAT_DEFAULT: i64 = -1001234567891;
const CHAT_EN: i64 = -1002345678901;
const ADMIN_CHAT: i64 = -1003456789012;
const CHAT_JA: i64 = -1009876543210;

const BOT_ID: i64 = 42;
const ADMIN: i64 = 1_000_001;
const VETERAN: i64 = 1_000_002;
const NEWCOMER: i64 = 1_000_003;
const TARGET: i64 = 1_000_004;

const NOW: i64 = 1_700_000_000;
const BOT_TOKEN: &str = "123456:replace-me";
const CAP_ADMIN_KEY: &str = "replace-me-with-a-long-random-key";
const PUBLIC_BASE_URL: &str = "https://gate.example.com";

#[derive(Default)]
struct TestTelegram {
    transport: FakeTelegram,
    statuses: Mutex<HashMap<(i64, i64), &'static str>>,
}

impl TelegramApi for TestTelegram {
    fn call_raw<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
        Box::pin(async move {
            let chat_id = body["chat_id"].as_i64();
            let user_id = body["user_id"].as_i64();
            let result = self.transport.call_raw(method, body).await?;
            if let ("getChatMember", Some(chat_id), Some(user_id)) = (method, chat_id, user_id) {
                let status = self
                    .statuses
                    .lock()
                    .unwrap()
                    .get(&(chat_id, user_id))
                    .copied()
                    .unwrap_or("member");
                return Ok(chat_member(user_id, status));
            }
            Ok(result)
        })
    }
}

struct Harness {
    _temp_dir: TempDir,
    dispatcher: Dispatcher,
    verifier: Arc<Verifier>,
    db: Db,
    settings: Arc<Settings>,
    clock: Arc<TestClock>,
    api: Arc<TestTelegram>,
    next_id: i64,
}

impl Harness {
    async fn new(extra_env: &[(&str, &str)], chats: &[i64]) -> Self {
        let temp_dir = tempfile::tempdir().unwrap();
        let db_path = temp_dir.path().join("gate.db");
        let db_path_str = db_path.to_str().unwrap().to_owned();
        let allowed = chats.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let settings = Arc::new(
            Settings::from_pairs(
                [
                    ("BOT_TOKEN", BOT_TOKEN),
                    ("CAP_ADMIN_KEY", CAP_ADMIN_KEY),
                    ("PUBLIC_BASE_URL", PUBLIC_BASE_URL),
                    ("DB_PATH", db_path_str.as_str()),
                    ("ALLOWED_CHAT_IDS", allowed.as_str()),
                ]
                .into_iter()
                .chain(extra_env.iter().copied()),
            )
            .unwrap(),
        );
        let db = Db::open(&db_path).await.unwrap();
        let api = Arc::new(TestTelegram::default());
        {
            let mut statuses = api.statuses.lock().unwrap();
            for &chat_id in chats {
                statuses.insert((chat_id, ADMIN), "administrator");
            }
            statuses.insert((ADMIN_CHAT, ADMIN), "administrator");
        }
        let bot = Bot::new(api.clone(), BOT_ID, "example_gate_bot");
        let clock = Arc::new(TestClock::new(UNIX_EPOCH + Duration::from_secs(NOW as u64)));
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
        let dispatcher = Dispatcher::new(verifier.clone(), bot, db.clone(), settings.clone(), clock.clone());
        for &chat_id in chats {
            db.record_join(
                chat_id,
                VETERAN,
                NOW - 100 * DAY,
                "join",
                Some("veteran_user"),
                "veteran_user",
            )
            .await
            .unwrap();
            db.record_join(
                chat_id,
                TARGET,
                NOW - 2 * DAY,
                "join",
                Some("example_seller"),
                "example_seller",
            )
            .await
            .unwrap();
        }
        Self {
            _temp_dir: temp_dir,
            dispatcher,
            verifier,
            db,
            settings,
            clock,
            api,
            next_id: 100,
        }
    }

    async fn shutdown(self) {
        self.verifier.cancel_background().await;
        self.db.close().await.unwrap();
    }

    fn message(&mut self, chat_id: i64, sender: i64, text: &str) -> Value {
        self.next_id += 1;
        let mut offset = 0;
        let mut entities = Vec::new();
        for part in text.split(' ') {
            if (offset == 0 && part.starts_with('/')) || (part.starts_with('@') && part.len() > 1) {
                let kind = if offset == 0 { "bot_command" } else { "mention" };
                entities.push(json!({
                    "type": kind,
                    "offset": offset,
                    "length": part.encode_utf16().count(),
                }));
            }
            offset += part.encode_utf16().count() + 1;
        }
        json!({
            "message_id": self.next_id,
            "date": NOW,
            "chat": group_chat(chat_id),
            "from": user_json(sender),
            "text": text,
            "entities": entities,
        })
    }

    async fn dispatch(&mut self, kind: &str, event: Value) {
        self.next_id += 1;
        self.dispatcher
            .dispatch(Update::from_raw(json!({"update_id": self.next_id, (kind): event})))
            .await;
    }

    async fn join(&mut self, chat_id: i64, user_id: i64) {
        self.dispatch(
            "chat_member",
            json!({
                "chat": group_chat(chat_id),
                "from": user_json(user_id),
                "date": NOW,
                "old_chat_member": chat_member(user_id, "left"),
                "new_chat_member": chat_member(user_id, "member"),
            }),
        )
        .await;
    }

    async fn send(&mut self, chat_id: i64, actor: i64, text: &str) -> Value {
        let message = self.message(chat_id, actor, text);
        self.dispatch("message", message.clone()).await;
        message
    }

    async fn reply(&mut self, chat_id: i64, actor: i64, text: &str, target: Value) -> Value {
        let mut message = self.message(chat_id, actor, text);
        message["reply_to_message"] = target;
        self.dispatch("message", message.clone()).await;
        message
    }

    async fn callback(&mut self, actor: i64, data: &str, message: Value) {
        self.next_id += 1;
        let id = self.next_id.to_string();
        self.dispatch(
            "callback_query",
            json!({
                "id": id,
                "from": user_json(actor),
                "chat_instance": "example-instance",
                "data": data,
                "message": message,
            }),
        )
        .await;
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        self.api
            .transport
            .calls()
            .into_iter()
            .filter_map(|(name, body)| (name == method).then_some(body))
            .collect()
    }

    fn sends_to(&self, chat_id: i64) -> Vec<Value> {
        self.calls("sendMessage")
            .into_iter()
            .filter(|body| body["chat_id"].as_i64() == Some(chat_id))
            .collect()
    }

    fn last_send_to(&self, chat_id: i64) -> Value {
        self.sends_to(chat_id).pop().unwrap()
    }

    fn last_edit_in(&self, chat_id: i64) -> Value {
        self.calls("editMessageText")
            .into_iter()
            .rfind(|body| body["chat_id"].as_i64() == Some(chat_id))
            .unwrap()
    }

    fn last_callback_answer(&self) -> Value {
        self.calls("answerCallbackQuery").pop().unwrap()
    }
}

fn group_chat(id: i64) -> Value {
    json!({"id": id, "type": "supergroup", "title": "Example Group"})
}

fn user_json(id: i64) -> Value {
    let (name, username) = match id {
        BOT_ID => ("Example Gate", Some("example_gate_bot")),
        ADMIN => ("Example Admin", None),
        VETERAN => ("veteran_user", Some("veteran_user")),
        NEWCOMER => ("alice", Some("alice")),
        TARGET => ("example_seller", Some("example_seller")),
        _ => ("alice", None),
    };
    json!({
        "id": id,
        "is_bot": id == BOT_ID,
        "first_name": name,
        "username": username,
    })
}

fn chat_member(id: i64, status: &str) -> Value {
    json!({
        "status": status,
        "user": user_json(id),
        "is_member": matches!(status, "member" | "administrator" | "creator" | "restricted"),
        "can_restrict_members": status == "administrator",
    })
}

fn button_texts(message: &Value) -> Vec<Vec<String>> {
    message["reply_markup"]["inline_keyboard"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            row.as_array()
                .unwrap()
                .iter()
                .map(|button| button["text"].as_str().unwrap().to_owned())
                .collect()
        })
        .collect()
}

fn required_pairs() -> [(&'static str, &'static str); 3] {
    [
        ("BOT_TOKEN", BOT_TOKEN),
        ("CAP_ADMIN_KEY", CAP_ADMIN_KEY),
        ("PUBLIC_BASE_URL", PUBLIC_BASE_URL),
    ]
}

#[tokio::test]
async fn zh_cn_and_ja_overridden_groups_use_group_language_across_gate_timeout_and_kick() {
    let mut h = Harness::new(
        &[("GROUP_LANGUAGE_OVERRIDES", "-1001234567890:zh-CN,-1009876543210:ja")],
        &[CHAT_ZH_CN, CHAT_DEFAULT, CHAT_JA],
    )
    .await;
    let verify_timeout = h.settings.verify_timeout;
    let newcomer_mention = texts::mention(NEWCOMER, "alice");
    let target_mention = texts::mention(TARGET, "example_seller");

    for (chat_id, locale) in [(CHAT_ZH_CN, Locale::ZhCn), (CHAT_JA, Locale::Ja)] {
        let catalog = texts::group(locale);

        // 1. Join prompt uses the group's language; verify button is localized while admin buttons stay zh-TW.
        h.join(chat_id, NEWCOMER).await;
        let prompt = h.last_send_to(chat_id);
        let expected_prompt = texts::join_prompt_for(locale, Locale::En, &newcomer_mention, verify_timeout);
        assert_eq!(prompt["text"].as_str().unwrap(), expected_prompt);
        assert_ne!(
            expected_prompt,
            texts::join_prompt_for(Locale::ZhTw, Locale::En, &newcomer_mention, verify_timeout)
        );
        assert_eq!(
            button_texts(&prompt),
            vec![
                vec![texts::btn_verify_for(locale, Locale::En)],
                vec![texts::BTN_ADMIN_PASS.to_owned(), texts::BTN_ADMIN_KICK.to_owned()],
            ]
        );

        // 2. Advancing past verify_timeout and running sweep_once emits the timeout notice in the group's language.
        h.clock.advance(Duration::from_secs(verify_timeout as u64 + 1));
        assert_eq!(h.verifier.sweep_once().await.unwrap(), 1);
        let expired = h.last_send_to(chat_id);
        let expected_expired = texts::expired_notice_in(locale, &newcomer_mention, fail_ban_seconds(0));
        assert_eq!(expired["text"].as_str().unwrap(), expected_expired);
        assert_ne!(
            expected_expired,
            texts::expired_notice(&newcomer_mention, fail_ban_seconds(0))
        );

        // 3. /kick replies and confirmation controls use the group's language.
        h.send(chat_id, VETERAN, "/kick").await;
        assert_eq!(
            h.last_send_to(chat_id)["text"].as_str().unwrap(),
            catalog.kick_need_reply
        );

        let own_post = h.send(chat_id, VETERAN, "hello").await;
        h.reply(chat_id, VETERAN, "/kick", own_post).await;
        assert_eq!(h.last_send_to(chat_id)["text"].as_str().unwrap(), catalog.kick_self);

        let target_post = h.send(chat_id, TARGET, "hello").await;
        let kick_cmd = h.reply(chat_id, VETERAN, "/kick", target_post).await;
        let confirm = h.last_send_to(chat_id);
        assert_eq!(
            confirm["text"].as_str().unwrap(),
            texts::kick_confirm_in(locale, &target_mention)
        );
        assert_eq!(
            button_texts(&confirm),
            vec![vec![
                catalog.btn_kick_confirm.to_owned(),
                catalog.btn_kick_cancel.to_owned(),
            ]]
        );

        let cancel_data = confirm["reply_markup"]["inline_keyboard"][0][1]["callback_data"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut confirm_message = h.message(chat_id, BOT_ID, confirm["text"].as_str().unwrap());
        confirm_message["reply_to_message"] = kick_cmd;
        h.callback(VETERAN, &cancel_data, confirm_message).await;
        assert_eq!(
            h.last_edit_in(chat_id)["text"].as_str().unwrap(),
            catalog.kick_cancelled
        );
    }

    h.shutdown().await;
}

#[tokio::test]
async fn unoverridden_group_is_byte_for_byte_identical_to_zh_tw() {
    let mut h = Harness::new(
        &[("GROUP_LANGUAGE_OVERRIDES", "-1001234567890:zh-CN,-1009876543210:ja")],
        &[CHAT_ZH_CN, CHAT_DEFAULT, CHAT_JA],
    )
    .await;
    let verify_timeout = h.settings.verify_timeout;
    let newcomer_mention = texts::mention(NEWCOMER, "alice");
    let target_mention = texts::mention(TARGET, "example_seller");

    h.join(CHAT_DEFAULT, NEWCOMER).await;
    let prompt = h.last_send_to(CHAT_DEFAULT);
    assert_eq!(
        prompt["text"].as_str().unwrap().as_bytes(),
        texts::join_prompt_for(Locale::ZhTw, Locale::En, &newcomer_mention, verify_timeout).as_bytes()
    );
    assert_eq!(
        button_texts(&prompt),
        vec![
            vec![texts::btn_verify_for(Locale::ZhTw, Locale::En)],
            vec![texts::BTN_ADMIN_PASS.to_owned(), texts::BTN_ADMIN_KICK.to_owned()],
        ]
    );

    h.clock.advance(Duration::from_secs(verify_timeout as u64 + 1));
    assert_eq!(h.verifier.sweep_once().await.unwrap(), 1);
    let expired = h.last_send_to(CHAT_DEFAULT);
    assert_eq!(
        expired["text"].as_str().unwrap().as_bytes(),
        texts::expired_notice(&newcomer_mention, fail_ban_seconds(0)).as_bytes()
    );

    h.send(CHAT_DEFAULT, VETERAN, "/kick").await;
    assert_eq!(
        h.last_send_to(CHAT_DEFAULT)["text"].as_str().unwrap().as_bytes(),
        texts::KICK_NEED_REPLY.as_bytes()
    );

    let own_post = h.send(CHAT_DEFAULT, VETERAN, "hello").await;
    h.reply(CHAT_DEFAULT, VETERAN, "/kick", own_post).await;
    assert_eq!(
        h.last_send_to(CHAT_DEFAULT)["text"].as_str().unwrap().as_bytes(),
        texts::KICK_SELF.as_bytes()
    );

    let target_post = h.send(CHAT_DEFAULT, TARGET, "hello").await;
    h.reply(CHAT_DEFAULT, VETERAN, "/kick", target_post).await;
    let confirm = h.last_send_to(CHAT_DEFAULT);
    assert_eq!(
        confirm["text"].as_str().unwrap().as_bytes(),
        texts::kick_confirm(&target_mention).as_bytes()
    );
    assert_eq!(
        button_texts(&confirm),
        vec![vec![
            texts::BTN_KICK_CONFIRM.to_owned(),
            texts::BTN_KICK_CANCEL.to_owned(),
        ]]
    );

    h.shutdown().await;
}

#[tokio::test]
async fn global_group_language_applies_to_unoverridden_groups_while_override_wins() {
    for (global_tag, global_locale, override_tag, override_locale) in [
        ("en", Locale::En, "ru", Locale::Ru),
        ("ru", Locale::Ru, "en", Locale::En),
    ] {
        let override_spec = format!("{CHAT_EN}:{override_tag}");
        let mut h = Harness::new(
            &[
                ("GROUP_LANGUAGE", global_tag),
                ("GROUP_LANGUAGE_OVERRIDES", override_spec.as_str()),
            ],
            &[CHAT_DEFAULT, CHAT_EN],
        )
        .await;
        let verify_timeout = h.settings.verify_timeout;
        let newcomer_mention = texts::mention(NEWCOMER, "alice");

        for (chat_id, expected_locale) in [(CHAT_DEFAULT, global_locale), (CHAT_EN, override_locale)] {
            let catalog = texts::group(expected_locale);

            h.join(chat_id, NEWCOMER).await;
            let prompt = h.last_send_to(chat_id);
            assert_eq!(
                prompt["text"].as_str().unwrap(),
                texts::join_prompt_for(expected_locale, Locale::En, &newcomer_mention, verify_timeout)
            );
            assert_eq!(
                button_texts(&prompt),
                vec![
                    vec![texts::btn_verify_for(expected_locale, Locale::En)],
                    vec![texts::BTN_ADMIN_PASS.to_owned(), texts::BTN_ADMIN_KICK.to_owned()],
                ]
            );

            h.clock.advance(Duration::from_secs(verify_timeout as u64 + 1));
            assert_eq!(h.verifier.sweep_once().await.unwrap(), 1);
            assert_eq!(
                h.last_send_to(chat_id)["text"].as_str().unwrap(),
                texts::expired_notice_in(expected_locale, &newcomer_mention, fail_ban_seconds(0))
            );

            h.send(chat_id, VETERAN, "/kick").await;
            assert_eq!(
                h.last_send_to(chat_id)["text"].as_str().unwrap(),
                catalog.kick_need_reply
            );
        }

        h.shutdown().await;
    }
}

#[tokio::test]
async fn rich_group_help_uses_the_override_or_the_configured_default() {
    let mut h = Harness::new(
        &[
            ("GROUP_LANGUAGE", "en"),
            ("GROUP_LANGUAGE_OVERRIDES", "-1009876543210:ja"),
        ],
        &[CHAT_DEFAULT, CHAT_JA],
    )
    .await;
    for (chat, locale) in [(CHAT_DEFAULT, Locale::En), (CHAT_JA, Locale::Ja)] {
        let command = h.send(chat, VETERAN, "/help").await;
        let reply = h.calls("sendRichMessage").pop().unwrap();
        assert_eq!(reply["chat_id"], chat);
        assert_eq!(reply["reply_parameters"]["message_id"], command["message_id"]);
        assert!(reply.get("reply_markup").is_none());
        assert_eq!(reply["rich_message"]["markdown"], texts::group(locale).help_group);
        assert_eq!(reply["rich_message"]["skip_entity_detection"], true);
    }
    h.shutdown().await;
}

#[tokio::test]
async fn admin_actions_and_admin_chat_cards_stay_zh_tw_for_non_zh_tw_groups() {
    let admin_chat = ADMIN_CHAT.to_string();
    let mut h = Harness::new(
        &[
            ("GROUP_LANGUAGE", "ja"),
            ("GROUP_LANGUAGE_OVERRIDES", "-1001234567890:en"),
            ("MODERATION_MODE", "shadow"),
            ("ADMIN_CHAT_ID", admin_chat.as_str()),
        ],
        &[CHAT_ZH_CN],
    )
    .await;

    // Gate admin approval: callback answer stays zh-TW while the group notice uses the group's locale (en).
    h.join(CHAT_ZH_CN, NEWCOMER).await;
    let prompt = h.last_send_to(CHAT_ZH_CN);
    let pass_data = prompt["reply_markup"]["inline_keyboard"][1][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_owned();
    let prompt_msg = h.message(CHAT_ZH_CN, BOT_ID, prompt["text"].as_str().unwrap());

    h.callback(VETERAN, &pass_data, prompt_msg.clone()).await;
    assert_eq!(
        h.last_callback_answer()["text"].as_str().unwrap(),
        texts::group(Locale::En).admin_only
    );

    h.callback(ADMIN, &pass_data, prompt_msg).await;
    assert_eq!(h.last_callback_answer()["text"].as_str().unwrap(), texts::DONE);
    assert_eq!(
        h.last_send_to(CHAT_ZH_CN)["text"].as_str().unwrap(),
        texts::admin_passed_notice_in(
            Locale::En,
            &texts::mention(ADMIN, "Example Admin"),
            &texts::mention(NEWCOMER, "alice"),
        )
    );

    // Moderation card sent to ADMIN_CHAT for a message from the English-configured group stays zh-TW.
    let spam_offer = "出售 AI 大額官key，可跑付，有量來談，私聊我\n@example_seller t.me/example_seller";
    h.send(CHAT_ZH_CN, TARGET, spam_offer).await;
    let card = h
        .calls("sendRichMessage")
        .into_iter()
        .rfind(|body| body["chat_id"] == ADMIN_CHAT)
        .expect("expected a rich moderation card in the separate admin chat");
    let card_text = card["rich_message"]["markdown"].as_str().unwrap();
    assert!(
        card_text.contains("🛡️ 廣告審核（影子模式）"),
        "expected zh-TW shadow header in admin card, got: {card_text}"
    );
    assert_eq!(
        button_texts(&card),
        vec![
            vec!["🔨 確認廣告".to_owned(), "✅ 誤判放行".to_owned()],
            vec!["🗑 只刪除".to_owned(), "🔇 禁言 1 天".to_owned()],
        ]
    );

    h.shutdown().await;
}

#[test]
fn invalid_group_language_fails_startup_configuration() {
    for bad in ["zh", "zh_CN", "zh_TW", "en-US", "fr", "jp"] {
        let error = Settings::from_pairs(required_pairs().into_iter().chain([("GROUP_LANGUAGE", bad)]))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("GROUP_LANGUAGE"),
            "error for GROUP_LANGUAGE={bad:?} should mention GROUP_LANGUAGE: {error}"
        );
        assert!(
            error.contains(Locale::ACCEPTED_TAGS),
            "error for GROUP_LANGUAGE={bad:?} should list accepted tags ({}): {error}",
            Locale::ACCEPTED_TAGS
        );
    }
}

#[test]
fn invalid_group_language_overrides_fail_startup_configuration() {
    for bad in [
        "-1001234567890:fr",
        "-1001234567890:zh_CN",
        "-1001234567890:en-US",
        "-1001234567890:zh-CN,-1009876543210:jp",
    ] {
        let error = Settings::from_pairs(required_pairs().into_iter().chain([("GROUP_LANGUAGE_OVERRIDES", bad)]))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("GROUP_LANGUAGE_OVERRIDES"),
            "error for invalid tag {bad:?} should mention GROUP_LANGUAGE_OVERRIDES: {error}"
        );
        assert!(
            error.contains(Locale::ACCEPTED_TAGS),
            "error for invalid tag {bad:?} should list accepted tags ({}): {error}",
            Locale::ACCEPTED_TAGS
        );
    }

    let duplicate = Settings::from_pairs(
        required_pairs()
            .into_iter()
            .chain([("GROUP_LANGUAGE_OVERRIDES", "-1001234567890:en,-1001234567890:ja")]),
    )
    .unwrap_err()
    .to_string();
    assert!(
        duplicate.contains("GROUP_LANGUAGE_OVERRIDES"),
        "duplicate override error should mention GROUP_LANGUAGE_OVERRIDES: {duplicate}"
    );
    assert!(
        duplicate.contains("unique chat IDs"),
        "duplicate override error should explain duplicate chat IDs: {duplicate}"
    );

    for malformed in [
        "-1001234567890",
        "-1001234567890:en,",
        "not_a_chat_id:ja",
        ":en",
        "-1001234567890:",
    ] {
        let error = Settings::from_pairs(
            required_pairs()
                .into_iter()
                .chain([("GROUP_LANGUAGE_OVERRIDES", malformed)]),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("GROUP_LANGUAGE_OVERRIDES"),
            "error for malformed override {malformed:?} should mention GROUP_LANGUAGE_OVERRIDES: {error}"
        );
    }
}
