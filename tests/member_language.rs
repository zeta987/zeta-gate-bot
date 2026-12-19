#![cfg(feature = "lab")]

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use rusqlite::Connection;
use rusqlite::types::ValueRef;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeta_gate::bot::{Dispatcher, texts};
use zeta_gate::clock::{Clock, TestClock};
use zeta_gate::config::Settings;
use zeta_gate::db::Db;
use zeta_gate::gate::capd::{CapClient, CapConfig};
use zeta_gate::gate::verifier::Verifier;
use zeta_gate::locale::Locale;
use zeta_gate::tg::testing::FakeTelegram;
use zeta_gate::tg::update::Update;
use zeta_gate::tg::{Bot, TelegramApi, TgError};

const CHAT_ZH_TW: i64 = -1001234567890;
const CHAT_ZH_CN: i64 = -1001234567891;
const CHAT_EN: i64 = -1002345678901;
const ADMIN_CHAT: i64 = -1003456789012;
const CHAT_JA: i64 = -1009876543210;
const CHAT_RU: i64 = -1000000123456;

const BOT_ID: i64 = 42;
const ADMIN: i64 = 1_000_001;
const MEMBER_A: i64 = 1_000_002;
const MEMBER_B: i64 = 1_000_003;
const MEMBER_C: i64 = 1_000_004;
const MEMBER_D: i64 = 1_000_005;
const MEMBER_E: i64 = 1_000_006;
const MEMBER_F: i64 = 1_000_007;
const ACTOR_NON_ADMIN: i64 = 1_000_008;
const BOT_JOINER: i64 = 1_000_009;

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
                return Ok(chat_member(user_id, status, None, false));
            }
            Ok(result)
        })
    }
}

struct Harness {
    _temp_dir: TempDir,
    db_path: PathBuf,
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
        Self {
            _temp_dir: temp_dir,
            db_path,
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

    async fn dispatch(&mut self, kind: &str, event: Value) {
        self.next_id += 1;
        self.dispatcher
            .dispatch(Update::from_raw(json!({"update_id": self.next_id, (kind): event})))
            .await;
    }

    async fn join_with_lang(&mut self, chat_id: i64, user_id: i64, lang: Option<&str>) {
        self.join_raw(chat_id, user_id, lang, user_id, lang, "left", "member", false)
            .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn join_raw(
        &mut self,
        chat_id: i64,
        actor_id: i64,
        actor_lang: Option<&str>,
        user_id: i64,
        user_lang: Option<&str>,
        old_status: &str,
        new_status: &str,
        user_is_bot: bool,
    ) {
        self.dispatch(
            "chat_member",
            json!({
                "chat": group_chat(chat_id),
                "from": user_json(actor_id, actor_lang, false),
                "date": self.clock.unix_seconds(),
                "old_chat_member": chat_member(user_id, old_status, user_lang, user_is_bot),
                "new_chat_member": chat_member(user_id, new_status, user_lang, user_is_bot),
            }),
        )
        .await;
    }

    fn make_message(&mut self, chat: Value, sender: i64, lang: Option<&str>, text: &str) -> Value {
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
            "date": self.clock.unix_seconds(),
            "chat": chat,
            "from": user_json(sender, lang, false),
            "text": text,
            "entities": entities,
        })
    }

    async fn send_group(&mut self, chat_id: i64, sender: i64, text: &str) -> Value {
        let message = self.make_message(group_chat(chat_id), sender, None, text);
        self.dispatch("message", message.clone()).await;
        message
    }

    async fn reply_group(&mut self, chat_id: i64, sender: i64, text: &str, target: Value) -> Value {
        let mut message = self.make_message(group_chat(chat_id), sender, None, text);
        message["reply_to_message"] = target;
        self.dispatch("message", message.clone()).await;
        message
    }

    async fn send_private(&mut self, sender: i64, lang: Option<&str>, text: &str) -> Value {
        let private_chat = json!({"id": sender, "type": "private"});
        let message = self.make_message(private_chat, sender, lang, text);
        self.dispatch("message", message.clone()).await;
        message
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
}

fn group_chat(id: i64) -> Value {
    json!({"id": id, "type": "supergroup", "title": "Example Group"})
}

fn user_json(id: i64, lang: Option<&str>, is_bot: bool) -> Value {
    let mut obj = json!({
        "id": id,
        "is_bot": is_bot || id == BOT_ID,
        "first_name": "alice",
    });
    if let Some(code) = lang {
        obj["language_code"] = json!(code);
    }
    obj
}

fn chat_member(id: i64, status: &str, lang: Option<&str>, is_bot: bool) -> Value {
    json!({
        "status": status,
        "user": user_json(id, lang, is_bot),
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

fn admin_row() -> Vec<String> {
    vec![texts::BTN_ADMIN_PASS.to_owned(), texts::BTN_ADMIN_KICK.to_owned()]
}

async fn wait_for<T>(mut read: impl FnMut() -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(value) = read() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for async learner output")
}

#[tokio::test]
async fn zh_tw_group_renders_member_language_sections_and_bilingual_buttons() {
    let mut h = Harness::new(&[("GROUP_LANGUAGE", "zh-TW")], &[CHAT_ZH_TW]).await;
    let timeout = h.settings.verify_timeout;

    // 1. Japanese joiner -> zh-TW (with mention) + blank line + ja (without mention); bilingual verify button.
    h.join_with_lang(CHAT_ZH_TW, MEMBER_A, Some("ja")).await;
    let prompt = h.last_send_to(CHAT_ZH_TW);
    let mention_a = texts::mention(MEMBER_A, "alice");
    let text = prompt["text"].as_str().unwrap();
    assert_eq!(
        text,
        texts::join_prompt_for(Locale::ZhTw, Locale::Ja, &mention_a, timeout)
    );
    let sections: Vec<&str> = text.split("\n\n").collect();
    assert_eq!(sections.len(), 2);
    assert!(sections[0].contains(&mention_a));
    assert!(!sections[1].contains(&mention_a));
    assert_eq!(sections[1], texts::join_prompt_extra_in(Locale::Ja, timeout));
    assert_eq!(
        button_texts(&prompt),
        vec![vec!["🛡️ 開始驗證 / 認証を始める".to_owned()], admin_row()]
    );

    // 2. Russian joiner -> zh-TW + ru; bilingual verify button.
    h.join_with_lang(CHAT_ZH_TW, MEMBER_B, Some("ru")).await;
    let prompt = h.last_send_to(CHAT_ZH_TW);
    let mention_b = texts::mention(MEMBER_B, "alice");
    assert_eq!(
        prompt["text"].as_str().unwrap(),
        texts::join_prompt_for(Locale::ZhTw, Locale::Ru, &mention_b, timeout)
    );
    assert_eq!(
        button_texts(&prompt),
        vec![vec!["🛡️ 開始驗證 / Начать проверку".to_owned()], admin_row()]
    );

    // 3. Unknown (None) and unsupported ("fr") joiners -> zh-TW + en; bilingual verify button.
    for (uid, lang) in [(MEMBER_C, None), (MEMBER_D, Some("fr")), (MEMBER_E, Some("   "))] {
        h.join_with_lang(CHAT_ZH_TW, uid, lang).await;
        let prompt = h.last_send_to(CHAT_ZH_TW);
        let mention = texts::mention(uid, "alice");
        assert_eq!(
            prompt["text"].as_str().unwrap(),
            texts::join_prompt_for(Locale::ZhTw, Locale::En, &mention, timeout),
            "unexpected prompt for lang={lang:?}"
        );
        assert_eq!(
            button_texts(&prompt),
            vec![vec!["🛡️ 開始驗證 / Start verification".to_owned()], admin_row()],
            "unexpected buttons for lang={lang:?}"
        );
    }

    // 4. zh-Hant joiner -> single zh-TW section and monolingual button (no " / ").
    h.join_with_lang(CHAT_ZH_TW, MEMBER_F, Some("zh-Hant")).await;
    let prompt = h.last_send_to(CHAT_ZH_TW);
    let mention_f = texts::mention(MEMBER_F, "alice");
    let text = prompt["text"].as_str().unwrap();
    assert_eq!(text, texts::join_prompt_in(Locale::ZhTw, &mention_f, timeout));
    assert!(!text.contains("\n\n"));
    let buttons = button_texts(&prompt);
    assert_eq!(buttons, vec![vec!["🛡️ 開始驗證".to_owned()], admin_row()]);
    assert!(!buttons[0][0].contains(" / "));

    h.shutdown().await;
}

#[tokio::test]
async fn en_and_zh_cn_groups_keep_single_section_when_member_language_matches() {
    let overrides = format!("{CHAT_EN}:en,{CHAT_ZH_CN}:zh-CN");
    let mut h = Harness::new(
        &[("GROUP_LANGUAGE_OVERRIDES", overrides.as_str())],
        &[CHAT_EN, CHAT_ZH_CN],
    )
    .await;
    let timeout = h.settings.verify_timeout;

    // Unknown (None) joiner in an en group -> single en section, monolingual button.
    h.join_with_lang(CHAT_EN, MEMBER_A, None).await;
    let prompt = h.last_send_to(CHAT_EN);
    let mention_a = texts::mention(MEMBER_A, "alice");
    let text = prompt["text"].as_str().unwrap();
    assert_eq!(text, texts::join_prompt_in(Locale::En, &mention_a, timeout));
    assert!(!text.contains("\n\n"));
    assert_eq!(
        button_texts(&prompt),
        vec![vec!["🛡️ Start verification".to_owned()], admin_row()]
    );

    // Bare "zh" joiner in a zh-CN group -> single zh-CN section, monolingual button.
    h.join_with_lang(CHAT_ZH_CN, MEMBER_B, Some("zh")).await;
    let prompt = h.last_send_to(CHAT_ZH_CN);
    let mention_b = texts::mention(MEMBER_B, "alice");
    let text = prompt["text"].as_str().unwrap();
    assert_eq!(text, texts::join_prompt_in(Locale::ZhCn, &mention_b, timeout));
    assert!(!text.contains("\n\n"));
    assert_eq!(button_texts(&prompt), vec![vec!["🛡️ 开始验证".to_owned()], admin_row()]);

    h.shutdown().await;
}

#[tokio::test]
async fn chat_member_language_fallback_uses_from_only_when_same_user() {
    let mut h = Harness::new(&[("GROUP_LANGUAGE", "zh-TW")], &[CHAT_ZH_TW]).await;
    let timeout = h.settings.verify_timeout;

    // new_chat_member.user.language_code = None, from.id == user.id with from.language_code = Some("ja") -> uses ja.
    h.join_raw(
        CHAT_ZH_TW,
        MEMBER_A,
        Some("ja"),
        MEMBER_A,
        None,
        "left",
        "member",
        false,
    )
    .await;
    let prompt = h.last_send_to(CHAT_ZH_TW);
    let mention_a = texts::mention(MEMBER_A, "alice");
    assert_eq!(
        prompt["text"].as_str().unwrap(),
        texts::join_prompt_for(Locale::ZhTw, Locale::Ja, &mention_a, timeout)
    );
    assert_eq!(
        button_texts(&prompt),
        vec![vec!["🛡️ 開始驗證 / 認証を始める".to_owned()], admin_row()]
    );

    // from.id != user.id (different non-admin actor with ja), new_chat_member.user.language_code = None -> does NOT borrow ja; falls back to en.
    h.join_raw(
        CHAT_ZH_TW,
        ACTOR_NON_ADMIN,
        Some("ja"),
        MEMBER_B,
        None,
        "left",
        "member",
        false,
    )
    .await;
    let prompt = h.last_send_to(CHAT_ZH_TW);
    let mention_b = texts::mention(MEMBER_B, "alice");
    assert_eq!(
        prompt["text"].as_str().unwrap(),
        texts::join_prompt_for(Locale::ZhTw, Locale::En, &mention_b, timeout)
    );
    assert_eq!(
        button_texts(&prompt),
        vec![vec!["🛡️ 開始驗證 / Start verification".to_owned()], admin_row()]
    );

    h.shutdown().await;
}

#[tokio::test]
async fn private_replies_use_message_language_or_configured_fallback() {
    let overrides = format!("{CHAT_JA}:ja,{CHAT_RU}:ru");
    let mut h = Harness::new(
        &[
            ("GROUP_LANGUAGE", "zh-CN"),
            ("GROUP_LANGUAGE_OVERRIDES", overrides.as_str()),
            ("ACCOUNT_SCAN", "false"),
        ],
        &[CHAT_JA, CHAT_RU],
    )
    .await;
    let timeout = h.settings.verify_timeout;

    // 1. /start v_<token> with private language_code: Some("ja") in a ru group -> private_verify and BTN_OPEN_APP in ja.
    h.join_with_lang(CHAT_RU, MEMBER_A, None).await;
    let sess_a = h.db.active_session(CHAT_RU, MEMBER_A).await.unwrap().unwrap();
    h.send_private(MEMBER_A, Some("ja"), &format!("/start v_{}", sess_a.sid))
        .await;
    let reply = h.last_send_to(MEMBER_A);
    assert_eq!(
        reply["text"].as_str().unwrap(),
        texts::private_verify_in(Locale::Ja, "Example Group", timeout)
    );
    assert_eq!(
        button_texts(&reply),
        vec![vec![texts::group(Locale::Ja).btn_open_app.to_owned()]]
    );

    // 2. /start v_<token> with language_code: None in a ja group -> falls back to ja group default.
    h.join_with_lang(CHAT_JA, MEMBER_B, Some("en")).await;
    let sess_b = h.db.active_session(CHAT_JA, MEMBER_B).await.unwrap().unwrap();
    h.send_private(MEMBER_B, None, &format!("/start v_{}", sess_b.sid))
        .await;
    let reply = h.last_send_to(MEMBER_B);
    assert_eq!(
        reply["text"].as_str().unwrap(),
        texts::private_verify_in(Locale::Ja, "Example Group", timeout)
    );
    assert_eq!(
        button_texts(&reply),
        vec![vec![texts::group(Locale::Ja).btn_open_app.to_owned()]]
    );

    // 3. LINK_NOT_YOURS: uses clicking user's language_code if present, else session's group default (ja).
    h.send_private(MEMBER_C, Some("ru"), &format!("/start v_{}", sess_b.sid))
        .await;
    assert_eq!(
        h.last_send_to(MEMBER_C)["text"].as_str().unwrap(),
        texts::group(Locale::Ru).link_not_yours
    );
    h.send_private(MEMBER_C, None, &format!("/start v_{}", sess_b.sid))
        .await;
    assert_eq!(
        h.last_send_to(MEMBER_C)["text"].as_str().unwrap(),
        texts::group(Locale::Ja).link_not_yours
    );

    // 4. private_passed uses session's group default (ja), even though MEMBER_B joined with "en" or could DM in another lang.
    let refreshed_b = h.db.get_session(&sess_b.sid).await.unwrap().unwrap();
    assert!(h.verifier.finalize_pass(&refreshed_b, None, None).await.unwrap());
    assert_eq!(
        h.last_send_to(MEMBER_B)["text"].as_str().unwrap(),
        texts::private_passed_in(Locale::Ja, "Example Group")
    );

    // 5. ALREADY_PASSED: uses user's language_code if present, else session's group default (ja).
    h.send_private(MEMBER_B, Some("en"), &format!("/start v_{}", sess_b.sid))
        .await;
    assert_eq!(
        h.last_send_to(MEMBER_B)["text"].as_str().unwrap(),
        texts::group(Locale::En).already_passed
    );
    h.send_private(MEMBER_B, None, &format!("/start v_{}", sess_b.sid))
        .await;
    assert_eq!(
        h.last_send_to(MEMBER_B)["text"].as_str().unwrap(),
        texts::group(Locale::Ja).already_passed
    );

    // 6. private_failed uses session's group default (ru), even though MEMBER_A sent /start in ja.
    let refreshed_a = h.db.get_session(&sess_a.sid).await.unwrap().unwrap();
    let ban = h
        .verifier
        .finalize_fail(&refreshed_a, "cap_failed", None, false, None)
        .await
        .unwrap();
    assert_eq!(
        h.last_send_to(MEMBER_A)["text"].as_str().unwrap(),
        texts::private_failed_in(Locale::Ru, "Example Group", ban)
    );

    // 7. LINK_INVALID: uses user's language_code if present, else global GROUP_LANGUAGE (zh-CN).
    h.send_private(MEMBER_D, Some("ru"), "/start v_nonexistent_token").await;
    assert_eq!(
        h.last_send_to(MEMBER_D)["text"].as_str().unwrap(),
        texts::group(Locale::Ru).link_invalid
    );
    h.send_private(MEMBER_D, None, "/start v_nonexistent_token").await;
    assert_eq!(
        h.last_send_to(MEMBER_D)["text"].as_str().unwrap(),
        texts::group(Locale::ZhCn).link_invalid
    );

    // 8. Private /help and bare /start: uses user's language_code if present, else global GROUP_LANGUAGE (zh-CN).
    for (lang, command, locale) in [
        (Some("ja"), "/help", Locale::Ja),
        (None, "/help", Locale::ZhCn),
        (Some("en"), "/start", Locale::En),
        (None, "/start", Locale::ZhCn),
    ] {
        let before = h.calls("sendRichMessage").len();
        h.send_private(MEMBER_D, lang, command).await;
        let replies = h.calls("sendRichMessage");
        assert_eq!(replies.len(), before + 1);
        let reply = &replies[before];
        assert_eq!(reply["chat_id"], MEMBER_D);
        assert_eq!(reply["rich_message"]["markdown"], texts::group(locale).help_private);
        assert_eq!(reply["rich_message"]["skip_entity_detection"], true);
        assert!(reply.get("reply_parameters").is_none() && reply.get("reply_markup").is_none());
    }

    h.shutdown().await;
}

#[tokio::test]
async fn digest_reports_in_memory_join_language_counter_after_first_line() {
    let admin_chat = ADMIN_CHAT.to_string();
    let mut h = Harness::new(
        &[
            ("MODERATION_MODE", "shadow"),
            ("ADMIN_CHAT_ID", admin_chat.as_str()),
            ("LEARNER_MODE", "on"),
            ("OPENAI_API_KEY", CAP_ADMIN_KEY),
        ],
        &[CHAT_ZH_TW, ADMIN_CHAT],
    )
    .await;

    let server = MockServer::start().await;
    let proposal_text = json!({
        "summary_zh_tw": "測試摘要",
        "proposals": [{
            "kind": "term",
            "category": "sell",
            "term": "星際限定補給",
            "tokens": null,
            "max_gap": null,
            "supporting_refs": ["ex01"],
            "rationale_zh_tw": "測試提案"
        }]
    })
    .to_string();
    let mock_body = json!({
        "status": "completed",
        "output": [{"type": "message", "content": [{"type": "output_text", "text": proposal_text}]}]
    });
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(mock_body))
        .expect(1)
        .mount(&server)
        .await;

    let conn = Connection::open(&h.db_path).unwrap();
    let (dispatcher, task) = h.dispatcher.clone().launch_learner_for_lab(&server.uri());
    h.dispatcher = dispatcher;
    let task = task.unwrap();

    // Wait for the initial scheduled learner run on startup to complete.
    wait_for(|| {
        let done: i64 = conn
            .query_row("SELECT COUNT(*) FROM learner_runs WHERE state='complete'", [], |row| {
                row.get(0)
            })
            .unwrap();
        (done >= 1).then_some(())
    })
    .await;

    // Gated joins: 2 with non-empty language_code, 2 without (None + whitespace-only) => 2/4.
    h.join_with_lang(CHAT_ZH_TW, MEMBER_A, Some("ja")).await;
    h.join_with_lang(CHAT_ZH_TW, MEMBER_B, Some("ru")).await;
    h.join_with_lang(CHAT_ZH_TW, MEMBER_C, None).await;
    h.join_with_lang(CHAT_ZH_TW, MEMBER_D, Some("   ")).await;

    // Non-gated events that must NOT increment the counter:
    // - bot join
    h.join_raw(
        CHAT_ZH_TW,
        BOT_JOINER,
        Some("en"),
        BOT_JOINER,
        Some("en"),
        "left",
        "member",
        true,
    )
    .await;
    // - admin join
    h.join_raw(
        CHAT_ZH_TW,
        ADMIN,
        Some("zh-TW"),
        ADMIN,
        Some("zh-TW"),
        "left",
        "administrator",
        false,
    )
    .await;
    // - departure (member -> left)
    h.join_raw(
        CHAT_ZH_TW,
        MEMBER_E,
        Some("en"),
        MEMBER_E,
        Some("en"),
        "member",
        "left",
        false,
    )
    .await;

    // Seed 3 positive learner examples from 3 distinct non-pending senders so /digest produces a full digest card.
    for (idx, sender) in [MEMBER_E, MEMBER_F, ACTOR_NON_ADMIN].into_iter().enumerate() {
        let post = h
            .send_group(CHAT_ZH_TW, sender, &format!("星際限定補給 樣本 {}", idx + 1))
            .await;
        h.reply_group(CHAT_ZH_TW, ADMIN, "/kick", post).await;
    }

    let cmd = h.send_group(ADMIN_CHAT, ADMIN, "/digest").await;
    let cmd_id = cmd["message_id"].as_i64().unwrap();
    let diagnostic = wait_for(|| {
        h.calls("sendMessage").into_iter().find(|body| {
            body["reply_parameters"]["message_id"] == cmd_id
                && body["text"].as_str().is_some_and(|t| t.contains("學習診斷"))
        })
    })
    .await;

    let expected_line = "入群更新附帶語言：2/4（自啟動以來）";
    let digest_msg = h.sends_to(ADMIN_CHAT).into_iter().find(|body| {
        body["text"]
            .as_str()
            .is_some_and(|t| t.starts_with("📝 廣告模式學習摘要"))
    });

    let digest_card = digest_msg.expect("expected /digest to post a digest summary card");
    let digest_text = digest_card["text"].as_str().unwrap();
    let mut lines = digest_text.lines();
    let first_line = lines.next().unwrap_or_default();
    let second_line = lines.next().unwrap_or_default();
    assert_eq!(first_line, "📝 廣告模式學習摘要");
    assert_eq!(
        second_line, expected_line,
        "expected language counter right after digest's first line, got:\n{digest_text}"
    );

    // Ensure the diagnostic reply also carries the exact language counter right after its first line.
    let diag_text = diagnostic["text"].as_str().unwrap();
    let mut diag_lines = diag_text.lines();
    assert_eq!(diag_lines.next().unwrap_or_default(), "學習診斷");
    assert_eq!(
        diag_lines.next().unwrap_or_default(),
        expected_line,
        "expected language counter right after diagnostics' first line, got:\n{diag_text}"
    );

    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    h.shutdown().await;
}

#[tokio::test]
async fn member_language_codes_are_never_persisted_in_sqlite() {
    let mut h = Harness::new(&[("GROUP_LANGUAGE", "zh-TW")], &[CHAT_ZH_TW]).await;

    let distinctive = ["ja-JP", "ru-RU", "zh-Hant-HK", "fr-CA"];
    let users = [MEMBER_A, MEMBER_B, MEMBER_C, MEMBER_D];

    for (uid, code) in users.into_iter().zip(distinctive) {
        h.join_with_lang(CHAT_ZH_TW, uid, Some(code)).await;
        let session = h.db.active_session(CHAT_ZH_TW, uid).await.unwrap().unwrap();
        h.send_private(uid, Some(code), &format!("/start v_{}", session.sid))
            .await;
    }

    // Flush and close cleanly before scanning the SQLite file directly.
    let db_path = h.db_path.clone();
    h.verifier.cancel_background().await;
    h.db.close().await.unwrap();

    let conn = Connection::open(&db_path).unwrap();

    let sessions_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(sessions_count, distinctive.len() as i64);

    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(!tables.is_empty(), "expected SQLite schema tables");

    let forbidden: Vec<String> = distinctive.iter().map(|s| s.to_ascii_lowercase()).collect();

    for table in &tables {
        let escaped_table = table.replace('"', "\"\"");
        let mut pragma = conn
            .prepare(&format!("PRAGMA table_info(\"{escaped_table}\")"))
            .unwrap();
        let columns: Vec<String> = pragma
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();

        for col in &columns {
            let lower = col.to_ascii_lowercase();
            assert!(
                !lower.contains("lang") && !lower.contains("locale"),
                "table {table} has column {col:?} that appears to store language/locale"
            );
        }

        let mut stmt = conn.prepare(&format!("SELECT * FROM \"{escaped_table}\"")).unwrap();
        let col_count = stmt.column_count();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for (idx, col_name) in columns.iter().enumerate().take(col_count) {
                let cell_text = match row.get_ref(idx).unwrap() {
                    ValueRef::Null => None,
                    ValueRef::Integer(v) => Some(v.to_string()),
                    ValueRef::Real(v) => Some(v.to_string()),
                    ValueRef::Text(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
                    ValueRef::Blob(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
                };
                if let Some(val) = cell_text {
                    let lower = val.to_ascii_lowercase();
                    for needle in &forbidden {
                        assert!(
                            !lower.contains(needle),
                            "table {table} column {col_name} leaked language_code {needle:?} in value {val:?}",
                        );
                    }
                }
            }
        }
    }
}
