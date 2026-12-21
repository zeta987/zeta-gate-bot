#![cfg(feature = "lab")]

#[path = "gate_p2/delayed_delete.rs"]
mod delayed_delete;
#[path = "gate_p2/raid.rs"]
mod raid;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use tokio::sync::Notify;
use wiremock::matchers::{body_json, method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeta_gate::bot::{Dispatcher, texts};
use zeta_gate::clock::{Clock, TestClock};
use zeta_gate::config::Settings;
use zeta_gate::db::moderation::Case;
use zeta_gate::db::{Db, NewSession, Session};
use zeta_gate::gate::capd::{CapClient, CapConfig};
use zeta_gate::gate::permissions::{ALL_PERMISSIONS, permissions_after_pass, restriction_snapshot};
use zeta_gate::gate::verifier::{Verifier, VerifierError, digest};
use zeta_gate::model::ClientEnv;
use zeta_gate::tg::testing::FakeTelegram;
use zeta_gate::tg::types::{Chat, ChatJoinRequest, ChatMember, User};
use zeta_gate::tg::update::Update;
use zeta_gate::tg::{Bot, TelegramApi, TgError};

const CHAT_ID: i64 = -1001234567890;
const USER_ID: i64 = 42;
const BOT_ID: i64 = 91;
const NOW: u64 = 1_700_000_000;
const TOKEN: &str = "123456:example-token";
const SIGNED_USER: &str = concat!(
    "user=%7B%22id%22%3A+42%7D&auth_date=1700000000",
    "&hash=57e62a1aa39f7dd932be18fd37ac2668da222ff1f7809b4dbed98837e8c0b328",
);

struct Fixture {
    db: Db,
    fake: Arc<FakeTelegram>,
    verifier: Arc<Verifier>,
    settings: Arc<Settings>,
    cap: Arc<CapClient>,
    clock: Arc<TestClock>,
    chat: Chat,
    user: User,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_db(Db::open(":memory:").await.unwrap(), "http://127.0.0.1:1", "log")
    }

    fn with_db(db: Db, cap_url: &str, attest_mode: &str) -> Self {
        Self::with_options(db, cap_url, attest_mode, &[])
    }

    fn with_options(db: Db, cap_url: &str, attest_mode: &str, options: &[(&str, &str)]) -> Self {
        let settings = Arc::new(
            Settings::from_pairs(
                [
                    ("BOT_TOKEN", TOKEN),
                    ("PUBLIC_BASE_URL", "https://gate.example.test"),
                    ("CAP_ADMIN_KEY", "example-key"),
                    ("CAP_INTERNAL_URL", cap_url),
                    ("ATTEST_MODE", attest_mode),
                ]
                .into_iter()
                .chain(options.iter().copied()),
            )
            .unwrap(),
        );
        let cap = Arc::new(
            CapClient::new(
                reqwest::Client::new(),
                CapConfig {
                    base_url: settings.cap_internal_url.clone(),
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
        let fake = Arc::new(FakeTelegram::default());
        let clock = Arc::new(TestClock::new(UNIX_EPOCH + Duration::from_secs(NOW)));
        let verifier = Arc::new(Verifier::new(
            Bot::new(fake.clone(), BOT_ID, "gatebot"),
            db.clone(),
            cap.clone(),
            settings.clone(),
            clock.clone(),
        ));
        Self {
            db,
            fake,
            verifier,
            settings,
            cap,
            clock,
            chat: Chat::from_raw(json!({"id":CHAT_ID,"type":"supergroup","title":"Example"})),
            user: User::from_raw(json!({"id":USER_ID,"first_name":"Example"})),
        }
    }

    async fn direct(&self, member: Option<&ChatMember>) -> Session {
        self.verifier
            .start_direct(&self.chat, &self.user, member)
            .await
            .unwrap();
        self.active().await
    }

    async fn active(&self) -> Session {
        self.db.active_session(CHAT_ID, USER_ID).await.unwrap().unwrap()
    }

    fn last_call(&self, name: &str) -> Value {
        self.fake
            .calls()
            .into_iter()
            .rev()
            .find(|(method, _)| method == name)
            .unwrap()
            .1
    }

    fn request(&self, query_id: Option<&str>) -> ChatJoinRequest {
        ChatJoinRequest::from_raw(
            json!({"chat":self.chat.raw,"from":self.user.raw,"user_chat_id":USER_ID,"date":NOW,"query_id":query_id}),
        )
    }

    fn dispatcher(&self) -> Dispatcher {
        Dispatcher::new(
            self.verifier.clone(),
            Bot::new(self.fake.clone(), BOT_ID, "gatebot"),
            self.db.clone(),
            self.settings.clone(),
            self.clock.clone(),
        )
    }

    fn replace_telegram(&mut self, api: Arc<dyn TelegramApi>) {
        self.verifier = Arc::new(Verifier::new(
            Bot::new(api, BOT_ID, "gatebot"),
            self.db.clone(),
            self.cap.clone(),
            self.settings.clone(),
            self.clock.clone(),
        ));
    }

    async fn change_permissions(&self, actor: i64, date: u64, new: ChatMember) {
        self.dispatch_membership(actor, date, member("restricted"), new).await;
    }

    async fn dispatch_membership(&self, actor: i64, date: u64, old: ChatMember, new: ChatMember) {
        self.dispatcher()
            .dispatch(Update::from_raw(json!({
                "update_id":date,
                "chat_member":{
                    "chat":self.chat.raw, "from":{"id":actor}, "date":date,
                    "old_chat_member":old.raw,
                    "new_chat_member":new.raw
                }
            })))
            .await;
    }

    async fn apply_card_mute(&self, target: &ChatMember) {
        let id = self
            .db
            .create_case(&Case {
                id: 0,
                chat_id: CHAT_ID,
                user_id: USER_ID,
                message_id: 99,
                revision: 1,
                score: 4.0,
                reasons: vec![],
                action: "review".into(),
                state: "open".into(),
                card_chat_id: Some(CHAT_ID),
                card_message_id: Some(100),
                created_at: NOW as i64,
                decided_by: None,
                decided_at: None,
            })
            .await
            .unwrap();
        self.fake.push_result(
            "getChatMember",
            Ok(json!({
                "status":"administrator","can_restrict_members":true,"user":{"id":7}
            })),
        );
        self.fake.push_result("getChatMember", Ok(target.raw.clone()));
        self.dispatcher()
            .dispatch(Update::from_raw(json!({
                "update_id":1, "callback_query":{
                    "id":"fixture", "from":{"id":7}, "data":format!("mc:{id}:mute"),
                    "message":{"date":NOW,"message_id":100,"chat":self.chat.raw,"text":"Moderation review"}
                }
            })))
            .await;
        assert_eq!(self.db.get_case(id).await.unwrap().unwrap().state, "manual_mute");
    }
}

async fn moderation_fixture() -> Fixture {
    Fixture::with_options(
        Db::open(":memory:").await.unwrap(),
        "http://127.0.0.1:1",
        "log",
        &[("MODERATION_MODE", "shadow")],
    )
}

async fn mock_cap() -> MockServer {
    let server = MockServer::start().await;
    for (verb, route, body) in [
        ("GET", "/health", json!({})),
        (
            "POST",
            "/auth/login",
            json!({"success":true,"session_token":"session-token","hashed_token":"hash"}),
        ),
        (
            "GET",
            "/server/keys",
            json!([{"name":"zeta-gate","siteKey":"example-site"}]),
        ),
        (
            "GET",
            "/server/keys/example-site/secret",
            json!({"secretKey":"example-secret"}),
        ),
        ("PUT", "/server/keys/example-site/config", json!({})),
        ("POST", "/server/logout", json!({})),
    ] {
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    Mock::given(method("PUT"))
        .and(path_regex("^/server/settings/(headers|assets|analytics)$"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    server
}

async fn mock_siteverify(server: &MockServer, token: &str, report: Value) {
    Mock::given(method("POST"))
        .and(path("/example-site/siteverify"))
        .and(body_json(json!({"secret":"example-secret","response":token})))
        .respond_with(ResponseTemplate::new(200).set_body_json(report))
        .expect(1)
        .mount(server)
        .await;
}

async fn timeout_fixture(server: &MockServer) -> (Fixture, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let db = Db::open(directory.path().join("gate.db")).await.unwrap();
    let fx = Fixture::with_options(db, &server.uri(), "log", &[("VERIFY_TIMEOUT", "45")]);
    fx.verifier.bootstrap_cap().await.unwrap();
    assert_eq!(timeout_sweep_tick(&fx).await, 0);
    (fx, directory)
}

fn timeout_evidence(directory: &tempfile::TempDir, session: &Session) -> (i64, Option<i64>) {
    rusqlite::Connection::open(directory.path().join("gate.db"))
        .unwrap()
        .query_row(
            "SELECT (SELECT count(*) FROM gate_strikes WHERE sid=sessions.sid), unstarted_timeout_at
             FROM sessions WHERE sid=?1",
            [&session.sid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

async fn timeout_sweep_tick(fx: &Fixture) -> usize {
    fx.verifier.probe_cap_health().await;
    fx.verifier.sweep_once().await.unwrap()
}

async fn sweep_until(fx: &Fixture, at: i64) -> usize {
    let mut expired = 0;
    while fx.clock.unix_seconds() < at {
        let delay = (at - fx.clock.unix_seconds()).min(5) as u64;
        fx.clock.advance(Duration::from_secs(delay));
        expired += timeout_sweep_tick(fx).await;
    }
    expired
}

fn assert_normal_timeout(fx: &Fixture, session: &Session) {
    assert_eq!(
        fx.last_call("banChatMember"),
        json!({"chat_id":session.chat_id,"user_id":USER_ID,"until_date":fx.clock.unix_seconds() + 60})
    );
    let notice = fx
        .fake
        .calls()
        .into_iter()
        .rev()
        .find(|(method, body)| method == "sendMessage" && body["chat_id"] == session.chat_id)
        .unwrap()
        .1;
    assert_eq!(
        notice["text"],
        texts::expired_notice(&texts::mention(USER_ID, &session.user_name), 60)
    );
}

async fn dispatch_start(fx: &Fixture, session: &Session) {
    fx.dispatcher()
        .dispatch(Update::from_raw(json!({"update_id":4,"message":{
            "message_id":22,"date":fx.clock.unix_seconds(),"chat":{"id":USER_ID,"type":"private"},
            "from":fx.user.raw,"text":format!("/start v_{}", session.sid),
        }})))
        .await;
}

#[tokio::test]
async fn healthy_unstarted_timeout_strikes_and_second_same_group_bans_until_unban() {
    let server = mock_cap().await;
    let (fx, directory) = timeout_fixture(&server).await;
    let first = fx.direct(None).await;
    assert_eq!(first.prompt_at, Some(NOW as i64));
    assert_eq!(sweep_until(&fx, first.expires_at).await, 1);
    assert_eq!(timeout_evidence(&directory, &first), (1, Some(first.expires_at)));
    assert_normal_timeout(&fx, &first);
    assert!(fx.db.ban_record(CHAT_ID, USER_ID).await.unwrap().is_none());

    fx.clock.advance(Duration::from_secs(61));
    timeout_sweep_tick(&fx).await;
    let second = fx.direct(None).await;
    assert_eq!(sweep_until(&fx, second.expires_at).await, 1);
    assert_eq!(timeout_evidence(&directory, &second), (1, Some(second.expires_at)));
    assert_eq!(
        fx.last_call("banChatMember"),
        json!({"chat_id":CHAT_ID,"user_id":USER_ID})
    );
    let notice = fx.last_call("sendMessage");
    assert_eq!(notice["chat_id"], CHAT_ID);
    let user_mention = texts::mention(USER_ID, &second.user_name);
    assert_eq!(
        notice["text"],
        format!("⌛ {user_mention} 再次逾時未開始驗證，已移出群組並永久封鎖。")
    );
    let ban = fx.db.ban_record(CHAT_ID, USER_ID).await.unwrap().unwrap();
    assert_eq!(ban.banned_at, second.expires_at);

    fx.fake.push_result("getChatMember", Ok(gate_moderator()));
    fx.fake.push_result("getChatMember", Ok(member("kicked").raw));
    fx.dispatcher()
        .dispatch(Update::from_raw(json!({"update_id":5,"message":{
            "date":fx.clock.unix_seconds(),"chat":fx.chat.raw,"from":{"id":GATE_MODERATOR_ID,"first_name":"alice"},
            "message_id":23,"text":format!("/unban {USER_ID}"),
        }})))
        .await;
    assert_eq!(
        fx.last_call("unbanChatMember"),
        json!({"chat_id":CHAT_ID,"user_id":USER_ID,"only_if_banned":true})
    );
    assert!(fx.db.ban_record(CHAT_ID, USER_ID).await.unwrap().is_none());
    assert_eq!(timeout_evidence(&directory, &first), (0, None));
    assert_eq!(timeout_evidence(&directory, &second), (0, None));

    fx.clock.advance(Duration::from_secs(1));
    fx.dispatch_membership(
        USER_ID,
        fx.clock.unix_seconds() as u64,
        member("left"),
        member("member"),
    )
    .await;
    let rejoined = fx.active().await;
    assert_eq!(sweep_until(&fx, rejoined.expires_at).await, 1);
    assert_normal_timeout(&fx, &rejoined);
    assert_eq!(timeout_evidence(&directory, &rejoined), (1, Some(rejoined.expires_at)));
}

#[tokio::test]
async fn timeout_strikes_are_scoped_to_group_and_seven_day_window() {
    let server = mock_cap().await;
    let (fx, directory) = timeout_fixture(&server).await;
    let first = fx.direct(None).await;
    assert_eq!(sweep_until(&fx, first.expires_at).await, 1);
    assert_eq!(timeout_evidence(&directory, &first), (1, Some(first.expires_at)));

    let other_chat = Chat::from_raw(json!({"id":-1001234567891i64,"type":"supergroup","title":"Example Group"}));
    fx.verifier.start_direct(&other_chat, &fx.user, None).await.unwrap();
    let other = fx.db.active_session(other_chat.id, USER_ID).await.unwrap().unwrap();
    assert_eq!(sweep_until(&fx, other.expires_at).await, 1);
    assert_normal_timeout(&fx, &other);
    assert_eq!(timeout_evidence(&directory, &other), (1, Some(other.expires_at)));

    fx.clock.advance(Duration::from_secs(7 * 86400));
    timeout_sweep_tick(&fx).await;
    let after_window = fx.direct(None).await;
    assert_eq!(sweep_until(&fx, after_window.expires_at).await, 1);
    assert_normal_timeout(&fx, &after_window);
    assert_eq!(
        timeout_evidence(&directory, &after_window),
        (1, Some(after_window.expires_at))
    );
}

#[tokio::test]
async fn refused_second_strike_ban_keeps_evidence_without_claiming_success() {
    let server = mock_cap().await;
    let (fx, directory) = timeout_fixture(&server).await;
    let first = fx.direct(None).await;
    assert_eq!(sweep_until(&fx, first.expires_at).await, 1);
    assert_eq!(timeout_evidence(&directory, &first), (1, Some(first.expires_at)));
    fx.clock.advance(Duration::from_secs(61));
    timeout_sweep_tick(&fx).await;
    let second = fx.direct(None).await;
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    let before = fx.fake.calls().len();
    assert_eq!(sweep_until(&fx, second.expires_at).await, 1);
    assert_eq!(
        fx.last_call("banChatMember"),
        json!({"chat_id":CHAT_ID,"user_id":USER_ID})
    );
    assert_eq!(timeout_evidence(&directory, &second), (1, Some(second.expires_at)));
    assert!(fx.db.ban_record(CHAT_ID, USER_ID).await.unwrap().is_none());
    let notice = texts::second_strike_notice(&texts::mention(USER_ID, &second.user_name));
    assert!(
        !fx.fake.calls()[before..]
            .iter()
            .any(|(method, body)| { method == "sendMessage" && body["text"] == notice })
    );
}

#[tokio::test]
async fn restart_in_same_second_does_not_inherit_healthy_verification_window() {
    let server = mock_cap().await;
    let (mut fx, directory) = timeout_fixture(&server).await;
    let session = fx.direct(None).await;
    assert_eq!(session.prompt_at, Some(NOW as i64));
    assert_eq!(session.created_at, fx.clock.unix_seconds());
    fx.verifier = Arc::new(Verifier::new(
        Bot::new(fx.fake.clone(), BOT_ID, "gatebot"),
        fx.db.clone(),
        fx.cap.clone(),
        fx.settings.clone(),
        fx.clock.clone(),
    ));
    fx.verifier.bootstrap_cap().await.unwrap();
    assert_eq!(sweep_until(&fx, session.expires_at).await, 1);
    assert_normal_timeout(&fx, &session);
    assert_eq!(timeout_evidence(&directory, &session), (0, None));
}

#[tokio::test]
async fn opening_bot_conversation_or_page_before_timeout_has_no_strike() {
    let server = mock_cap().await;
    for opens_page in [false, true] {
        let (fx, directory) = timeout_fixture(&server).await;
        let session = fx.direct(None).await;
        fx.clock.advance(Duration::from_secs(1));
        if opens_page {
            let page = fx
                .verifier
                .open_page(&session.sid, SIGNED_USER, "192.0.2.1", "fixture", None)
                .await
                .unwrap();
            assert!(page["pt"].is_string());
        } else {
            dispatch_start(&fx, &session).await;
            let reply = fx.last_call("sendMessage");
            assert_eq!(reply["chat_id"], USER_ID);
            assert!(reply["reply_markup"]["inline_keyboard"][0][0]["web_app"]["url"].is_string());
        }
        assert_eq!(sweep_until(&fx, session.expires_at).await, 1);
        assert_normal_timeout(&fx, &session);
        assert_eq!(timeout_evidence(&directory, &session), (0, None));
    }
}

struct DelayedPrompt {
    fake: Arc<FakeTelegram>,
    clock: Arc<TestClock>,
}

impl TelegramApi for DelayedPrompt {
    fn call_raw<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
        Box::pin(async move {
            let result = self.fake.call_raw(method, body).await;
            if method == "sendMessage" {
                self.clock.advance(Duration::from_secs(6));
            }
            result
        })
    }
}

#[tokio::test]
async fn missing_or_late_prompt_does_not_strike() {
    let server = mock_cap().await;
    for delivered_late in [false, true] {
        let (mut fx, directory) = timeout_fixture(&server).await;
        let session = if delivered_late {
            fx.replace_telegram(Arc::new(DelayedPrompt {
                fake: fx.fake.clone(),
                clock: fx.clock.clone(),
            }));
            fx.verifier.bootstrap_cap().await.unwrap();
            assert_eq!(timeout_sweep_tick(&fx).await, 0);
            let session = fx.direct(None).await;
            assert!(session.prompt_message_id.is_some());
            assert_eq!(session.prompt_at, Some(NOW as i64 + 6));
            session
        } else {
            fx.fake
                .push_result("sendMessage", Err(TgError::new(403, "fixture denies prompt")));
            let session = fx.direct(None).await;
            assert_eq!(session.prompt_message_id, None);
            assert_eq!(session.prompt_at, None);
            session
        };
        assert_eq!(sweep_until(&fx, session.expires_at).await, 1);
        assert_eq!(fx.last_call("banChatMember")["until_date"], session.expires_at + 60);
        assert_eq!(timeout_evidence(&directory, &session), (0, None));
    }
}

#[tokio::test]
async fn recovery_after_cap_outage_inside_the_window_does_not_restore_strike_eligibility() {
    let server = mock_cap().await;
    let (fx, directory) = timeout_fixture(&server).await;
    let session = fx.direct(None).await;
    let outage = Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .expect(1..)
        .mount_as_scoped(&server)
        .await;
    assert_eq!(sweep_until(&fx, session.created_at + 20).await, 0);
    drop(outage);
    assert_eq!(sweep_until(&fx, session.expires_at).await, 1);
    assert_normal_timeout(&fx, &session);
    assert_eq!(timeout_evidence(&directory, &session), (0, None));
}

struct SlowScan {
    fake: Arc<FakeTelegram>,
    entered: Notify,
    resume: Notify,
}

impl TelegramApi for SlowScan {
    fn call_raw<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
        Box::pin(async move {
            if method == "getChat" && body["chat_id"] == USER_ID {
                self.entered.notify_one();
                self.resume.notified().await;
            }
            self.fake.call_raw(method, body).await
        })
    }
}

#[tokio::test]
async fn profile_scan_that_outlasts_deadline_preserves_in_window_start() {
    let server = mock_cap().await;
    let (mut fx, directory) = timeout_fixture(&server).await;
    let scan = Arc::new(SlowScan {
        fake: fx.fake.clone(),
        entered: Notify::new(),
        resume: Notify::new(),
    });
    fx.verifier = Arc::new(Verifier::new(
        Bot::new(scan.clone(), BOT_ID, "gatebot"),
        fx.db.clone(),
        fx.cap.clone(),
        fx.settings.clone(),
        fx.clock.clone(),
    ));
    fx.verifier.bootstrap_cap().await.unwrap();
    let session = fx.direct(None).await;
    assert_eq!(sweep_until(&fx, session.expires_at - 5).await, 0);
    let ((), ()) = tokio::join!(dispatch_start(&fx, &session), async {
        tokio::time::timeout(Duration::from_secs(3), scan.entered.notified())
            .await
            .unwrap();
        fx.clock.advance(Duration::from_secs(6));
        scan.resume.notify_one();
    });
    assert_eq!(fx.last_call("sendMessage")["text"], texts::LINK_INVALID);
    assert_eq!(timeout_sweep_tick(&fx).await, 1);
    assert_normal_timeout(&fx, &session);
    assert_eq!(timeout_evidence(&directory, &session), (0, None));
}

fn member(status: &str) -> ChatMember {
    ChatMember::from_raw(json!({"status":status,"user":{"id":USER_ID},"is_member":true}))
}

fn restriction(until_date: i64) -> ChatMember {
    ChatMember::from_raw(
        json!({"status":"restricted","user":{"id":USER_ID},"is_member":true,"can_send_messages":true,"until_date":until_date}),
    )
}

#[test]
fn permission_snapshot_round_trip_and_full_expired_lift() {
    let snap = restriction_snapshot(&restriction(0)).unwrap();
    let (restored, until) = permissions_after_pass(Some(&snap), NOW as i64);
    assert!(restored.can_send_messages);
    assert!(!restored.can_send_photos);
    assert_eq!(until, None);
    assert_eq!(restriction_snapshot(&member("member")), None);
    let snap = restriction_snapshot(&restriction(NOW as i64 - 10)).unwrap();
    assert_eq!(permissions_after_pass(Some(&snap), NOW as i64), (ALL_PERMISSIONS, None));
    assert_eq!(permissions_after_pass(None, NOW as i64), (ALL_PERMISSIONS, None));
    assert!(
        serde_json::to_value(ALL_PERMISSIONS)
            .unwrap()
            .as_object()
            .unwrap()
            .values()
            .all(|flag| flag == true)
    );
}

#[tokio::test]
async fn admin_unmute_finishes_verification_but_bot_updates_are_ignored() {
    let fx = Fixture::new().await;
    let session = fx.direct(None).await;
    fx.verifier
        .on_member_changed(CHAT_ID, &member("member"), Some(BOT_ID), false)
        .await
        .unwrap();
    assert_eq!(fx.active().await.sid, session.sid);
    fx.verifier
        .on_member_changed(CHAT_ID, &member("member"), Some(7), true)
        .await
        .unwrap();
    let finished = fx.db.get_session(&session.sid).await.unwrap().unwrap();
    assert_eq!(finished.status, "passed");
    assert_eq!(finished.reason.as_deref(), Some("admin_ui:7"));
    fx.clock.advance(Duration::from_secs(301));
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 0);
}

async fn learning_fixture() -> (Fixture, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let db = Db::open(directory.path().join("gate.db")).await.unwrap();
    let options = [
        ("MODERATION_MODE", "shadow"),
        ("LEARNER_MODE", "on"),
        ("ADMIN_CHAT_ID", "-5000"),
        ("OPENAI_API_KEY", "fixture-key"),
    ];
    (
        Fixture::with_options(db, "http://127.0.0.1:1", "log", &options),
        directory,
    )
}

fn learned_outcome(directory: &tempfile::TempDir) -> Option<String> {
    rusqlite::Connection::open(directory.path().join("gate.db"))
        .unwrap()
        .query_row(
            "SELECT outcome FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 AND outcome!='none'",
            [CHAT_ID, USER_ID],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
}

fn moderator() -> Value {
    json!({"status":"administrator","can_restrict_members":true,"user":{"id":7}})
}

const GATE_MODERATOR_ID: i64 = 1_000_001;

fn gate_moderator() -> Value {
    json!({"status":"administrator","can_restrict_members":true,"user":{"id":GATE_MODERATOR_ID}})
}

async fn press_gate_remove(fx: &Fixture, session: &Session) {
    fx.dispatcher()
        .dispatch(Update::from_raw(json!({
            "update_id":2,"callback_query":{
                "id":"gate-remove","from":{"id":GATE_MODERATOR_ID,"first_name":"alice"},
                "data":format!("g:k:{}", session.sid),
            }
        })))
        .await;
}

#[tokio::test]
async fn gate_remove_permanently_bans_until_unban_then_rejoin_starts_fresh() {
    let directory = tempfile::tempdir().unwrap();
    let db = Db::open(directory.path().join("gate.db")).await.unwrap();
    let fx = Fixture::with_options(db, "http://127.0.0.1:1", "log", &[("LEARNER_MODE", "off")]);
    let joined = ChatMember::from_raw(json!({"status":"member","user":{
        "id":USER_ID,"first_name":"example_seller","username":"example_seller",
    }}));
    fx.db.add_failure(CHAT_ID, USER_ID, NOW as i64 - 1).await.unwrap();
    fx.dispatch_membership(USER_ID, NOW, member("left"), joined.clone())
        .await;
    let initial = fx.active().await;
    fx.fake.push_result("getChatMember", Ok(gate_moderator()));
    fx.fake.push_result("getChatMember", Ok(joined.raw.clone()));
    press_gate_remove(&fx, &initial).await;

    let calls = fx.fake.calls();
    let bans: Vec<_> = calls
        .iter()
        .filter_map(|(method, body)| (method == "banChatMember").then_some(body))
        .collect();
    assert_eq!(bans, [&json!({"chat_id":CHAT_ID,"user_id":USER_ID})]);
    assert!(!calls.iter().any(|(method, _)| method == "unbanChatMember"));
    let notice = fx.last_call("sendMessage");
    let admin_mention = format!(r#"<a href="tg://user?id={GATE_MODERATOR_ID}">alice</a>"#);
    let user_mention = format!(r#"<a href="tg://user?id={USER_ID}">example_seller</a>"#);
    assert_eq!(notice["chat_id"], CHAT_ID);
    assert_eq!(
        notice["text"],
        format!("❎ {admin_mention} 已將 {user_mention} 移出群組並永久封鎖。")
    );
    let ban = fx.db.ban_record(CHAT_ID, USER_ID).await.unwrap().unwrap();
    assert_eq!(ban.username.as_deref(), Some("example_seller"));
    assert!(fx.db.active_session(CHAT_ID, USER_ID).await.unwrap().is_none());
    assert_eq!(fx.db.failures_since(CHAT_ID, USER_ID, 0).await.unwrap(), 2);

    fx.fake.push_result("getChatMember", Ok(gate_moderator()));
    fx.fake.push_result("getChatMember", Ok(member("kicked").raw));
    fx.dispatcher()
        .dispatch(Update::from_raw(json!({"update_id":3,"message":{
            "date":NOW,"chat":fx.chat.raw,"from":{"id":GATE_MODERATOR_ID,"first_name":"alice"},"message_id":21,
            "text":format!("/unban {USER_ID}"),
        }})))
        .await;
    assert_eq!(
        fx.last_call("unbanChatMember"),
        json!({"chat_id":CHAT_ID,"user_id":USER_ID,"only_if_banned":true})
    );
    assert!(fx.db.ban_record(CHAT_ID, USER_ID).await.unwrap().is_none());
    assert_eq!(fx.db.failures_since(CHAT_ID, USER_ID, 0).await.unwrap(), 0);

    let rejoin_at = NOW + 1;
    fx.clock.advance(Duration::from_secs(1));
    fx.dispatch_membership(USER_ID, rejoin_at, member("left"), joined).await;
    let rejoined = fx.active().await;
    assert_ne!(rejoined.sid, initial.sid);
    let prompt = fx.last_call("sendMessage");
    assert_eq!(prompt["chat_id"], CHAT_ID);
    let remove = format!("g:k:{}", rejoined.sid);
    assert!(
        prompt["reply_markup"]["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| row.as_array().unwrap())
            .any(|button| button["callback_data"] == remove)
    );

    let elapsed = fx.settings.verify_timeout as u64 + 1;
    fx.clock.advance(Duration::from_secs(elapsed));
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);
    assert_eq!(fx.last_call("banChatMember")["until_date"], rejoin_at + elapsed + 60);
    fx.verifier.cancel_background().await;
}

#[tokio::test]
async fn direct_gate_timeout_bans_for_sixty_seconds_on_first_failure() {
    let fx = Fixture::new().await;
    let session = fx.direct(None).await;
    assert!(session.prompt_message_id.is_some());
    let elapsed = fx.settings.verify_timeout as u64 + 1;
    fx.clock.advance(Duration::from_secs(elapsed));

    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);
    assert_eq!(
        fx.last_call("banChatMember"),
        json!({"chat_id":CHAT_ID,"user_id":USER_ID,"until_date":NOW + elapsed + 60})
    );
    assert!(fx.db.ban_record(CHAT_ID, USER_ID).await.unwrap().is_none());
    fx.verifier.cancel_background().await;
}

#[tokio::test]
async fn direct_gate_rejection_bans_for_sixty_seconds_on_first_failure() {
    let server = mock_cap().await;
    let fx = Fixture::with_db(Db::open(":memory:").await.unwrap(), &server.uri(), "log");
    fx.cap.bootstrap().await.unwrap();
    let session = fx.direct(None).await;
    let token = "rejected-fixture";
    let bucket = "192.0.2.4";
    mock_siteverify(
        &server,
        token,
        json!({"success":true,"behavior":{"verdict":"no_interaction"}}),
    )
    .await;
    let page = fx
        .verifier
        .open_page(&session.sid, SIGNED_USER, bucket, "fixture", None)
        .await
        .unwrap();
    fx.db
        .bind(&digest(token), "token", &session.sid, NOW as i64)
        .await
        .unwrap();

    let outcome = fx
        .verifier
        .complete(page["pt"].as_str().unwrap(), token, bucket)
        .await
        .unwrap();
    assert_eq!(outcome["status"], "failed");
    assert_eq!(
        fx.last_call("banChatMember"),
        json!({"chat_id":CHAT_ID,"user_id":USER_ID,"until_date":NOW + 60})
    );
    assert!(fx.db.ban_record(CHAT_ID, USER_ID).await.unwrap().is_none());
    fx.verifier.cancel_background().await;
}

#[tokio::test]
async fn gate_admin_decline_keeps_the_first_join_request_cooldown() {
    let fx = Fixture::new().await;
    let dispatcher = fx.dispatcher();
    let mut request = fx.request(None).raw;
    dispatcher
        .dispatch(Update::from_raw(json!({"update_id":1,"chat_join_request":request})))
        .await;
    let initial = fx.active().await;
    fx.fake.push_result("getChatMember", Ok(gate_moderator()));
    press_gate_remove(&fx, &initial).await;
    let decline = json!({"chat_id":CHAT_ID,"user_id":USER_ID});
    assert_eq!(fx.last_call("declineChatJoinRequest"), decline);
    assert_eq!(fx.db.failures_since(CHAT_ID, USER_ID, 0).await.unwrap(), 1);

    fx.clock.advance(Duration::from_secs(59));
    request["date"] = json!(NOW + 59);
    dispatcher
        .dispatch(Update::from_raw(json!({"update_id":3,"chat_join_request":request})))
        .await;
    assert!(fx.db.active_session(CHAT_ID, USER_ID).await.unwrap().is_none());

    fx.clock.advance(Duration::from_secs(2));
    request["date"] = json!(NOW + 61);
    dispatcher
        .dispatch(Update::from_raw(json!({"update_id":4,"chat_join_request":request})))
        .await;
    assert_ne!(fx.active().await.sid, initial.sid);
    let calls = fx.fake.calls();
    let declines: Vec<_> = calls
        .iter()
        .filter_map(|(method, body)| (method == "declineChatJoinRequest").then_some(body))
        .collect();
    assert_eq!(declines, [&decline, &decline]);
    assert!(!calls.iter().any(|(method, _)| method == "banChatMember"));
    assert!(fx.db.ban_record(CHAT_ID, USER_ID).await.unwrap().is_none());
}

#[tokio::test]
async fn gate_callback_learns_only_a_completed_moderator_kick() {
    for (case, expected, attempts) in [
        ("completed", Some("admin_kick"), 1),
        ("telegram_false", None, 1),
        ("telegram_error", None, 1),
        ("absent", None, 1),
        ("unauthorized", None, 0),
        ("bot_actor", None, 0),
        ("request_decline", None, 0),
        ("timeout", None, 1),
    ] {
        let (fx, directory) = learning_fixture().await;
        let session = if case == "request_decline" {
            fx.verifier.start_join_request(&fx.request(None)).await.unwrap();
            fx.active().await
        } else {
            fx.direct(None).await
        };
        if case != "unauthorized" {
            fx.fake.push_result("getChatMember", Ok(moderator()));
        }
        if case == "absent" {
            fx.fake.push_result("getChatMember", Ok(member("left").raw));
        }
        if case == "telegram_false" {
            fx.fake.push_result("banChatMember", Ok(json!(false)));
        } else if case == "telegram_error" {
            fx.fake
                .push_result("banChatMember", Err(TgError::new(400, "fixture banned denied")));
        }
        if case == "timeout" {
            fx.clock
                .advance(Duration::from_secs(fx.settings.verify_timeout as u64 + 1));
            assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);
        } else {
            let query = json!({
                "from":{"id":7,"is_bot":case == "bot_actor"},"id":"gate-button","data":format!("g:k:{}", session.sid),
            });
            let dispatcher = fx.dispatcher();
            for id in 1..=2 {
                dispatcher
                    .dispatch(Update::from_raw(json!({"update_id":id,"callback_query":query})))
                    .await;
            }
        }
        assert_eq!(learned_outcome(&directory).as_deref(), expected, "{case}");
        assert_eq!(
            fx.fake
                .calls()
                .iter()
                .filter(|(name, _)| name == "banChatMember")
                .count(),
            attempts,
            "{case}"
        );
    }
}

#[tokio::test]
async fn native_member_removal_learns_only_when_a_human_moderator_removed_a_member() {
    for (old, new, actor, expected) in [
        ("member", "left", json!({"id":7}), Some("admin_kick")),
        ("restricted", "kicked", json!({"id":7}), Some("admin_ban")),
        ("member", "left", json!({"id":USER_ID}), None),
        ("member", "left", json!({"id":BOT_ID,"is_bot":true}), None),
        ("member", "kicked", json!({"id":7,"is_bot":true}), None),
        ("member", "left", json!({"id":8}), None),
        ("left", "kicked", json!({"id":7}), None),
        ("administrator", "kicked", json!({"id":7}), Some("admin_ban")),
        ("creator", "kicked", json!({"id":7}), Some("admin_ban")),
    ] {
        let (fx, directory) = learning_fixture().await;
        if actor["id"] == 7 {
            fx.fake.push_result("getChatMember", Ok(moderator()));
        }
        fx.dispatcher()
            .dispatch(Update::from_raw(json!({"update_id":1,"chat_member":{
                "date":NOW,"chat":fx.chat.raw,"from":actor,
                "old_chat_member":{"status":old,"is_member":true,"user":fx.user.raw},
                "new_chat_member":member(new).raw,
            }})))
            .await;
        assert_eq!(
            learned_outcome(&directory).as_deref(),
            expected,
            "{old} → {new}, actor {actor}"
        );
        if matches!(old, "administrator" | "creator") {
            let sql = rusqlite::Connection::open(directory.path().join("gate.db")).unwrap();
            assert!(
                sql.query_row(
                    "SELECT is_admin FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
                    [CHAT_ID, USER_ID],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap()
            );
        }
    }
}

#[tokio::test]
async fn only_attributable_human_admin_admission_marks_the_member_verified() {
    for (actor, authorized, via_join_request, verified) in [
        (7, true, false, true),
        (7, true, true, true),
        (7, false, true, false),
        (USER_ID, false, false, false),
        (USER_ID, false, true, false),
        (BOT_ID, false, true, false),
    ] {
        let (fx, directory) = learning_fixture().await;
        if actor == 7 {
            let mut moderator = moderator();
            moderator["can_invite_users"] = json!(authorized);
            fx.fake.push_result("getChatMember", Ok(moderator.clone()));
            if !via_join_request {
                fx.fake.push_result("getChatMember", Ok(moderator));
            }
        }
        fx.dispatcher()
            .dispatch(Update::from_raw(json!({"update_id":1,"chat_member":{
                "date":NOW,"chat":fx.chat.raw,"from":{"id":actor,"is_bot":actor==BOT_ID},
                "old_chat_member":member("left").raw,"new_chat_member":member("member").raw,
                "via_join_request":via_join_request,
            }})))
            .await;
        let captured: bool = rusqlite::Connection::open(directory.path().join("gate.db"))
            .unwrap()
            .query_row(
                "SELECT verified FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
                [CHAT_ID, USER_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            captured, verified,
            "actor {actor}, invited {authorized}, request {via_join_request}"
        );
    }
}

#[tokio::test]
async fn authorized_kick_commands_learn_without_a_text_reply() {
    for case in [
        "id",
        "username",
        "renamed",
        "anonymous",
        "absent",
        "kicked",
        "api_false",
        "member_vote",
        "lookup_error",
        "mismatched",
        "unknown_status",
    ] {
        let (fx, directory) = learning_fixture().await;
        let mut command = json!({
            "date":NOW,"chat":fx.chat.raw,"from":{"id":7},"message_id":21,"text":format!("/kick {USER_ID}"),
        });
        let handle = "sample_member";
        if matches!(case, "username" | "renamed") {
            fx.db
                .record_join(CHAT_ID, USER_ID, NOW as i64 - 1, "join", Some(handle), "Example")
                .await
                .unwrap();
            let mut target = member("member").raw;
            target["user"]["username"] = json!(handle);
            fx.fake.push_result("getChatMember", Ok(target.clone()));
            fx.fake.push_result("getChatMember", Ok(target));
            command["text"] = json!(format!("/kick @{handle}"));
            command["entities"] = json!([{"type":"mention","offset":6,"length":handle.len()+1}]);
        } else {
            fx.fake.push_result("getChatMember", Ok(member("member").raw));
        }
        if case == "anonymous" {
            command["sender_chat"] = fx.chat.raw.clone();
            fx.fake.push_result(
                "getChatAdministrators",
                Ok(json!([{"status":"creator","is_anonymous":true}])),
            );
        } else if case != "member_vote" {
            fx.fake.push_result("getChatMember", Ok(moderator()));
        }
        match case {
            "username" | "renamed" => {
                let mut target = member("member").raw;
                target["user"]["username"] = json!(if case == "renamed" { "example_seller" } else { handle });
                fx.fake.push_result("getChatMember", Ok(target));
            }
            "absent" => fx.fake.push_result("getChatMember", Ok(member("left").raw)),
            "kicked" => fx.fake.push_result("getChatMember", Ok(member("kicked").raw)),
            "api_false" => fx.fake.push_result("banChatMember", Ok(json!(false))),
            "lookup_error" => fx
                .fake
                .push_result("getChatMember", Err(TgError::new(403, "fixture denies lookup"))),
            "mismatched" => fx
                .fake
                .push_result("getChatMember", Ok(json!({"status":"member","user":{"id":7}}))),
            "unknown_status" => fx.fake.push_result("getChatMember", Ok(member("unknown").raw)),
            "member_vote" => {
                fx.db
                    .record_join(CHAT_ID, 7, NOW as i64 - 40 * 86_400, "join", None, "Veteran")
                    .await
                    .unwrap();
                fx.db
                    .record_join(CHAT_ID, USER_ID, NOW as i64 - 1, "join", None, "Example")
                    .await
                    .unwrap();
            }
            _ => {}
        }
        let dispatcher = fx.dispatcher();
        dispatcher
            .dispatch(Update::from_raw(json!({"update_id":1,"message":command})))
            .await;
        if case == "member_vote" {
            let prompt = fx.last_call("sendMessage");
            let data = prompt["reply_markup"]["inline_keyboard"][0][0]["callback_data"].clone();
            assert!(data.as_str().is_some_and(|data| data.starts_with("k:c:")));
            dispatcher
                .dispatch(Update::from_raw(json!({"update_id":2,"callback_query":{
                    "id":"member-kick","from":{"id":7},"data":data,
                    "message":{"date":NOW,"message_id":22,"chat":fx.chat.raw},
                }})))
                .await;
        }
        assert_eq!(
            learned_outcome(&directory).as_deref(),
            matches!(case, "id" | "username" | "anonymous").then_some("admin_kick"),
            "{case}"
        );
        if matches!(case, "lookup_error" | "mismatched" | "unknown_status" | "renamed") {
            assert!(
                fx.fake.calls().iter().all(|(name, _)| name != "banChatMember"),
                "{case}"
            );
        } else {
            assert_eq!(fx.last_call("banChatMember")["user_id"], USER_ID, "{case}");
        }
    }
}

#[tokio::test]
async fn unban_preserves_evidence_without_authoritative_success() {
    for case in ["lookup_error", "unknown", "mismatched", "write_error", "write_false"] {
        let (fx, directory) = learning_fixture().await;
        let now = NOW as i64;
        fx.db
            .record_ban(CHAT_ID, USER_ID, "Example", None, now - 1, Some(7))
            .await
            .unwrap();
        fx.db.add_failure(CHAT_ID, USER_ID, now - 1).await.unwrap();
        assert_eq!(fx.db.reserve_cooldown(CHAT_ID, USER_ID, 60, now).await.unwrap(), 0);
        let sql = rusqlite::Connection::open(directory.path().join("gate.db")).unwrap();
        sql.execute(
            "INSERT INTO body_edit_bans(case_id,chat_id,user_id,fingerprint_id,created_at) VALUES(1,?1,?2,1,?3)",
            rusqlite::params![CHAT_ID, USER_ID, now - 1],
        )
        .unwrap();
        sql.execute(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,outcome,outcome_at,updated_at,expires_at)
             VALUES(?1,?2,1,'admin_kick',?3,?3,?4)",
            rusqlite::params![CHAT_ID, USER_ID, now - 1, now + 60],
        )
        .unwrap();
        fx.fake.push_result("getChatMember", Ok(moderator()));
        let writes = case.starts_with("write_");
        let target = match case {
            "lookup_error" => Err(TgError::new(503, "fixture lookup unavailable")),
            "unknown" => Ok(member("unknown").raw),
            "mismatched" => Ok(json!({"status":"member","user":{"id":7}})),
            _ => Ok(member("kicked").raw),
        };
        fx.fake.push_result("getChatMember", target);
        match case {
            "write_error" => fx
                .fake
                .push_result("unbanChatMember", Err(TgError::new(503, "fixture write unavailable"))),
            "write_false" => fx.fake.push_result("unbanChatMember", Ok(json!(false))),
            _ => {}
        }
        fx.dispatcher()
            .dispatch(Update::from_raw(json!({"update_id":1,"message":{
                "date":NOW,"chat":fx.chat.raw,"from":{"id":7},"message_id":21,
                "text":format!("/unban {USER_ID}"),
            }})))
            .await;
        let failed = zeta_gate::bot::texts::unban_failed(&zeta_gate::bot::texts::mention(USER_ID, "Example"));
        assert_eq!(fx.last_call("sendMessage")["text"], failed, "{case}");
        assert_eq!(
            fx.fake.calls().iter().any(|(name, _)| name == "unbanChatMember"),
            writes,
            "{case}"
        );
        assert!(fx.db.ban_record(CHAT_ID, USER_ID).await.unwrap().is_some(), "{case}");
        assert_eq!(fx.db.failures_since(CHAT_ID, USER_ID, 0).await.unwrap(), 1, "{case}");
        assert_eq!(
            fx.db.reserve_cooldown(CHAT_ID, USER_ID, 60, now).await.unwrap(),
            60,
            "{case}"
        );
        let evidence = sql
            .query_row(
                "SELECT (SELECT undone_at FROM body_edit_bans WHERE case_id=1),
                        (SELECT reversed_at FROM learner_member_features WHERE chat_id=?1 AND user_id=?2),
                        (SELECT count(*) FROM learner_feature_reversals WHERE chat_id=?1 AND user_id=?2),
                        (SELECT count(*) FROM learner_unbans WHERE chat_id=?1 AND user_id=?2)",
                rusqlite::params![CHAT_ID, USER_ID],
                |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(evidence, (None, None, 0, 0), "{case}");
    }
}

#[tokio::test]
async fn missing_prompt_leaves_the_mute_and_timeout_does_not_charge() {
    let fx = Fixture::new().await;
    fx.fake
        .push_result("sendMessage", Err(TgError::new(403, "fixture denies prompt")));
    let session = fx.direct(None).await;
    assert_eq!(session.prompt_message_id, None);
    assert_eq!(
        fx.last_call("restrictChatMember")["permissions"]["can_send_messages"],
        false
    );
    fx.clock.advance(Duration::from_secs(301));
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);
    assert_eq!(fx.last_call("banChatMember")["until_date"], NOW + 301 + 60);
    assert_eq!(fx.db.failures_since(CHAT_ID, USER_ID, 0).await.unwrap(), 0);
}

#[tokio::test]
async fn restores_admin_permissions_after_pass_and_respects_an_edit_during_verification() {
    let fx = Fixture::new().await;
    let first = fx.direct(Some(&restriction(0))).await;
    assert_eq!(
        fx.last_call("restrictChatMember")["use_independent_chat_permissions"],
        true
    );
    assert!(fx.verifier.finalize_pass(&first, None, None).await.unwrap());
    let lift = fx.last_call("restrictChatMember");
    assert_eq!(lift["permissions"]["can_send_messages"], true);
    assert_eq!(lift["permissions"]["can_send_photos"], false);
    assert_eq!(lift["use_independent_chat_permissions"], true);

    let second = fx.direct(None).await;
    let until = NOW as i64 + 120;
    fx.verifier
        .on_member_changed(CHAT_ID, &restriction(until), Some(7), false)
        .await
        .unwrap();
    assert!(fx.verifier.finalize_pass(&second, None, None).await.unwrap());
    let lift = fx.last_call("restrictChatMember");
    assert_eq!(lift["permissions"]["can_send_photos"], false);
    assert_eq!(lift["until_date"], until);
}

#[tokio::test]
async fn rejoin_does_not_keep_the_bots_own_mute_and_departure_charges_a_failure() {
    let fx = Fixture::new().await;
    fx.direct(None).await;
    fx.verifier.cancel_for_departure(CHAT_ID, USER_ID).await.unwrap();
    let own_mute = member("restricted");
    let second = fx.direct(Some(&own_mute)).await;
    assert_eq!(second.restore_perms, None);
    assert_eq!(
        fx.verifier
            .finalize_fail(&second, "example", None, false, None)
            .await
            .unwrap(),
        600
    );
    let third = fx.direct(Some(&member("member"))).await;
    assert!(fx.verifier.finalize_pass(&third, None, None).await.unwrap());
    assert_eq!(
        fx.last_call("restrictChatMember")["permissions"]["can_send_photos"],
        true
    );
}

#[tokio::test]
async fn rejoin_restores_an_admin_mute_after_timeout_or_a_new_admin_restriction() {
    let fx = Fixture::new().await;
    let first = fx.direct(Some(&restriction(0))).await;
    fx.verifier
        .finalize_fail(&first, "timeout", None, true, None)
        .await
        .unwrap();
    let second = fx.direct(Some(&member("member"))).await;
    assert!(fx.verifier.finalize_pass(&second, None, None).await.unwrap());
    assert_eq!(
        fx.last_call("restrictChatMember")["permissions"]["can_send_photos"],
        false
    );

    let third = fx.direct(None).await;
    fx.verifier
        .finalize_fail(&third, "example", None, false, None)
        .await
        .unwrap();
    let fourth = fx.direct(Some(&restriction(0))).await;
    assert!(fx.verifier.finalize_pass(&fourth, None, None).await.unwrap());
    assert_eq!(
        fx.last_call("restrictChatMember")["permissions"]["can_send_photos"],
        false
    );
}

#[tokio::test]
async fn permission_retry_survives_restart_and_notifies_only_after_success() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("gate.db");
    let fx = Fixture::with_options(
        Db::open(&path).await.unwrap(),
        "http://127.0.0.1:1",
        "log",
        &[("PROBATION_ALLOW_PHOTOS", "false")],
    );
    let session = fx.direct(None).await;
    fx.db.set_user_chat(&session.sid, USER_ID).await.unwrap();
    fx.fake
        .push_result("restrictChatMember", Err(TgError::new(500, "fixture transient fault")));
    assert!(fx.verifier.finalize_pass(&session, None, None).await.unwrap());
    assert_eq!(
        fx.fake.calls().iter().filter(|(name, _)| name == "sendMessage").count(),
        1
    );
    let first = fx.last_call("restrictChatMember");
    assert_eq!(first["until_date"], NOW + 86_400);
    assert_eq!(first["permissions"]["can_send_messages"], true);
    assert_eq!(first["permissions"]["can_send_photos"], false);
    assert_eq!(first["permissions"]["can_add_web_page_previews"], false);
    assert_eq!(first["use_independent_chat_permissions"], true);
    assert!(fx.db.due_permission_actions(NOW as i64 + 29).await.unwrap().is_empty());
    assert_eq!(
        fx.db.due_permission_actions(NOW as i64 + 30).await.unwrap()[0].attempts,
        1
    );
    fx.db.clone().close().await.unwrap();
    drop(fx);

    // Restart with the default photo setting. The queued action retains the
    // original permissions and original deadline.
    let restarted = Fixture::with_db(Db::open(&path).await.unwrap(), "http://127.0.0.1:1", "log");
    restarted.clock.advance(Duration::from_secs(29));
    restarted.verifier.sweep_once().await.unwrap();
    assert!(restarted.fake.calls().is_empty());
    restarted.clock.advance(Duration::from_secs(1));
    restarted.verifier.sweep_once().await.unwrap();
    restarted.verifier.sweep_once().await.unwrap();
    assert_eq!(restarted.last_call("restrictChatMember"), first);
    let calls = restarted.fake.calls();
    assert_eq!(
        calls.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
        ["restrictChatMember", "deleteMessage", "sendMessage", "sendMessage"]
    );
    assert_eq!(calls[2].1["chat_id"], CHAT_ID);
    assert_eq!(calls[3].1["chat_id"], USER_ID);
    assert!(restarted.db.due_permission_actions(i64::MAX).await.unwrap().is_empty());
    restarted.verifier.cancel_background().await;
}

#[tokio::test]
async fn exhausted_permission_backoff_only_sends_lift_failed() {
    let fx = Fixture::new().await;
    let session = fx.direct(None).await;
    fx.db.set_user_chat(&session.sid, USER_ID).await.unwrap();
    for _ in 0..5 {
        fx.fake.push_result("restrictChatMember", Ok(json!(false)));
    }
    assert!(fx.verifier.finalize_pass(&session, None, None).await.unwrap());
    for (index, delay) in [30, 120, 600, 1800].into_iter().enumerate() {
        fx.clock.advance(Duration::from_secs(delay - 1));
        fx.verifier.sweep_once().await.unwrap();
        assert_eq!(
            fx.fake
                .calls()
                .iter()
                .filter(|(name, _)| name == "restrictChatMember")
                .count(),
            index + 2
        );
        assert_eq!(
            fx.fake.calls().iter().filter(|(name, _)| name == "sendMessage").count(),
            1
        );
        fx.clock.advance(Duration::from_secs(1));
        fx.verifier.sweep_once().await.unwrap();
    }
    fx.verifier.sweep_once().await.unwrap();
    assert!(fx.db.due_permission_actions(i64::MAX).await.unwrap().is_empty());
    let messages: Vec<_> = fx
        .fake
        .calls()
        .into_iter()
        .filter_map(|(name, body)| (name == "sendMessage").then_some(body))
        .collect();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1]["chat_id"], CHAT_ID);
    let user = zeta_gate::bot::texts::mention(USER_ID, "Example");
    assert_eq!(messages[1]["text"], zeta_gate::bot::texts::lift_failed(&user));
    fx.verifier.cancel_background().await;
}

#[tokio::test]
async fn newer_external_permission_change_cancels_retry_and_own_or_older_events_do_not() {
    let fx = Fixture::new().await;
    let session = fx.direct(None).await;
    fx.fake
        .push_result("restrictChatMember", Err(TgError::new(500, "fixture")));
    assert!(fx.verifier.finalize_pass(&session, None, None).await.unwrap());
    for (actor, date, pending) in [(7, NOW - 1, true), (BOT_ID, NOW + 1, true), (7, NOW + 2, false)] {
        fx.change_permissions(actor, date, restriction(NOW as i64 + 120)).await;
        assert_eq!(
            !fx.db.due_permission_actions(i64::MAX).await.unwrap().is_empty(),
            pending
        );
    }
    let before = fx.fake.calls();
    fx.clock.advance(Duration::from_secs(31));
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(fx.fake.calls(), before);
}

#[tokio::test]
async fn cancelled_pass_removes_verification_prompt() {
    let fx = Fixture::new().await;
    let session = fx.direct(None).await;
    let prompt = session.prompt_message_id.unwrap();
    fx.fake
        .push_result("restrictChatMember", Err(TgError::new(500, "fixture")));
    assert!(fx.verifier.finalize_pass(&session, None, None).await.unwrap());
    assert!(fx.fake.calls().iter().all(|(method, _)| method != "deleteMessage"));
    fx.change_permissions(7, NOW + 1, restriction(NOW as i64 + 120)).await;
    assert_eq!(
        fx.last_call("deleteMessage"),
        json!({"chat_id":CHAT_ID,"message_id":prompt})
    );
    assert!(fx.db.due_permission_actions(i64::MAX).await.unwrap().is_empty());
}

#[tokio::test]
async fn next_verification_preserves_original_restore_after_unapplied_pass() {
    let fx = Fixture::new().await;
    let original = restriction(NOW as i64 + 600);
    let prior = fx.direct(Some(&original)).await;
    fx.fake
        .push_result("restrictChatMember", Err(TgError::new(500, "fixture")));
    assert!(fx.verifier.finalize_pass(&prior, None, None).await.unwrap());
    let next = fx.direct(Some(&member("restricted"))).await;
    assert_eq!(next.restore_perms, restriction_snapshot(&original));
    assert!(fx.verifier.finalize_pass(&next, None, None).await.unwrap());
    assert_eq!(
        fx.last_call("restrictChatMember")["permissions"]["can_send_messages"],
        true
    );
    assert_eq!(fx.last_call("restrictChatMember")["until_date"], NOW + 600);
    fx.verifier.cancel_background().await;
}

#[tokio::test]
async fn unattempted_pass_does_not_claim_an_existing_restriction() {
    let fx = Fixture::new().await;
    let original = restriction(NOW as i64 + 3_600);
    let prior = fx.direct(Some(&original)).await;
    let action = json!({"sid":prior.sid,"permissions":ALL_PERMISSIONS,"until_date":null,"admin":null});
    assert!(
        fx.db
            .pass_and_enqueue_permission(&prior.sid, NOW as i64, "fixture", None, "lift", &action.to_string())
            .await
            .unwrap()
            .is_some()
    );
    let current = member("restricted");
    let next = fx.direct(Some(&current)).await;
    assert_eq!(next.restore_perms, restriction_snapshot(&current));
}

#[tokio::test]
async fn moderation_mute_cancels_pending_lift_and_preserves_the_prior_snapshot() {
    let fx = moderation_fixture().await;
    let original = restriction(NOW as i64 + 3_600);
    let prior = fx.direct(Some(&original)).await;
    fx.fake
        .push_result("restrictChatMember", Err(TgError::new(500, "fixture")));
    assert!(fx.verifier.finalize_pass(&prior, None, None).await.unwrap());
    assert_eq!(fx.db.due_permission_actions(i64::MAX).await.unwrap().len(), 1);
    fx.apply_card_mute(&member("restricted")).await;
    assert!(fx.db.due_permission_actions(i64::MAX).await.unwrap().is_empty());
    let next = fx.direct(Some(&member("member"))).await;
    assert_eq!(next.restore_perms, restriction_snapshot(&original));
}

#[tokio::test]
async fn queued_pass_cannot_release_an_active_moderation_mute() {
    let fx = moderation_fixture().await;
    fx.apply_card_mute(&member("member")).await;
    let sid = "persisted-pass";
    fx.db
        .create_session(NewSession {
            sid,
            kind: "direct",
            chat_id: CHAT_ID,
            chat_title: "Example",
            user_id: USER_ID,
            user_name: "Example",
            now: NOW as i64,
            expires_at: NOW as i64 + 30,
            query_id: None,
            user_chat_id: None,
            restore_perms: None,
        })
        .await
        .unwrap();
    let action = json!({"sid":sid,"permissions":ALL_PERMISSIONS,"until_date":null,"admin":null});
    assert!(
        fx.db
            .pass_and_enqueue_permission(sid, NOW as i64, "fixture", None, "lift", &action.to_string())
            .await
            .unwrap()
            .is_some()
    );
    let before = fx
        .fake
        .calls()
        .iter()
        .filter(|(name, _)| name == "restrictChatMember")
        .count();
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(
        fx.fake
            .calls()
            .iter()
            .filter(|(name, _)| name == "restrictChatMember")
            .count(),
        before
    );
    assert!(fx.db.due_permission_actions(i64::MAX).await.unwrap().is_empty());
    fx.verifier.cancel_background().await;
}

#[tokio::test]
async fn rejoin_reapplies_moderation_mute_and_restores_baseline_at_expiry() {
    let fx = moderation_fixture().await;
    let original_until = NOW + 36 * 3_600;
    let original = restriction(original_until as i64);
    fx.apply_card_mute(&original).await;
    let mute_until = fx.last_call("restrictChatMember")["until_date"].as_u64().unwrap();
    assert_eq!(mute_until, NOW + 86_400);
    fx.clock.advance(Duration::from_secs(120));
    fx.dispatch_membership(USER_ID, NOW + 120, member("restricted"), member("left"))
        .await;
    fx.dispatch_membership(USER_ID, NOW + 120, member("left"), member("member"))
        .await;
    let next = fx.active().await;
    assert_eq!(next.restore_perms, restriction_snapshot(&original));
    assert!(fx.verifier.finalize_pass(&next, None, None).await.unwrap());
    let reapplied = fx.last_call("restrictChatMember");
    assert_eq!(reapplied["permissions"]["can_send_messages"], false);
    assert_eq!(reapplied["until_date"], mute_until);
    fx.clock.set(UNIX_EPOCH + Duration::from_secs(mute_until));
    fx.verifier.sweep_once().await.unwrap();
    let restored = fx.last_call("restrictChatMember");
    assert_eq!(restored["permissions"]["can_send_messages"], true);
    assert_eq!(restored["until_date"], original_until);
    fx.verifier.cancel_background().await;
}

#[tokio::test]
async fn rejoin_restores_permissions_at_expiry_after_mute_reapplication_fails() {
    let fx = moderation_fixture().await;
    fx.apply_card_mute(&member("member")).await;
    let mute_until = fx.last_call("restrictChatMember")["until_date"].as_u64().unwrap();
    let resumed = fx.direct(Some(&member("member"))).await;
    for _ in 0..5 {
        fx.fake
            .push_result("restrictChatMember", Err(TgError::new(500, "fixture")));
    }
    assert!(fx.verifier.finalize_pass(&resumed, None, None).await.unwrap());
    for delay in [30, 120, 600, 1800] {
        fx.clock.advance(Duration::from_secs(delay));
        fx.verifier.sweep_once().await.unwrap();
    }
    let queued = fx.db.due_permission_actions(i64::MAX).await.unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].due_at, mute_until as i64);
    fx.clock.set(UNIX_EPOCH + Duration::from_secs(mute_until));
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(
        fx.last_call("restrictChatMember")["permissions"],
        serde_json::to_value(ALL_PERMISSIONS).unwrap()
    );
    assert!(fx.db.due_permission_actions(i64::MAX).await.unwrap().is_empty());
    fx.verifier.cancel_background().await;
}

#[tokio::test]
async fn short_admin_mute_is_preserved_until_its_intended_expiry() {
    let fx = Fixture::new().await;
    let session = fx.direct(None).await;
    let until = NOW + 20;
    let admin_mute = ChatMember::from_raw(json!({
        "status":"restricted", "user":{"id":USER_ID}, "is_member":true, "until_date":until
    }));
    fx.change_permissions(7, NOW, admin_mute).await;
    let before = fx.fake.calls();
    assert!(fx.verifier.finalize_pass(&session, None, None).await.unwrap());
    assert_eq!(fx.fake.calls(), before);
    let action = fx.db.due_permission_actions(i64::MAX).await.unwrap().pop().unwrap();
    assert_eq!(action.kind, "restore");
    assert_eq!(action.due_at, until as i64);
    assert_eq!(action.attempts, 0);
    fx.clock.advance(Duration::from_secs(20));
    fx.verifier.sweep_once().await.unwrap();
    let request = fx.last_call("restrictChatMember");
    assert_eq!(request["permissions"], serde_json::to_value(ALL_PERMISSIONS).unwrap());
    assert_eq!(request["until_date"], Value::Null);
    fx.verifier.cancel_background().await;
}

#[tokio::test]
async fn zero_probation_uses_plain_lift_and_disabled_account_scan_skips_profile_calls() {
    let fx = Fixture::with_options(
        Db::open(":memory:").await.unwrap(),
        "http://127.0.0.1:1",
        "log",
        &[("PROBATION_SECONDS", "0"), ("ACCOUNT_SCAN", "false")],
    );
    let session = fx.direct(None).await;
    assert!(
        fx.verifier
            .private_start(&session.sid, &fx.user, USER_ID)
            .await
            .unwrap()
            .1
            .is_some()
    );
    assert!(fx.fake.calls().iter().all(|(name, _)| name != "getChat"));
    assert!(fx.verifier.finalize_pass(&session, None, None).await.unwrap());
    let request = fx.last_call("restrictChatMember");
    assert_eq!(request["permissions"], serde_json::to_value(ALL_PERMISSIONS).unwrap());
    assert_eq!(request["until_date"], Value::Null);
    fx.verifier.cancel_background().await;
}

#[tokio::test]
async fn account_scan_runs_for_the_owner_and_a_stored_flag_overrides_automatic_pass() {
    let server = mock_cap().await;
    let fx = Fixture::with_db(Db::open(":memory:").await.unwrap(), &server.uri(), "log");
    fx.cap.bootstrap().await.unwrap();
    let session = fx.direct(None).await;
    let other = User::from_raw(json!({"id": USER_ID + 1, "first_name":"Other"}));
    assert!(
        fx.verifier
            .private_start(&session.sid, &other, other.id)
            .await
            .unwrap()
            .1
            .is_none()
    );
    assert!(fx.fake.calls().iter().all(|(name, _)| name != "getChat"));
    fx.fake.push_result(
        "getChat",
        Ok(json!({"id":USER_ID,"bio":"Example",
        "personal_chat":{"id":-1000000123456i64,"title":"Example Channel","username":"example_channel"}})),
    );
    fx.fake.push_result("getUserPersonalChatMessages", Ok(json!([])));
    assert!(
        fx.verifier
            .private_start(&session.sid, &fx.user, USER_ID)
            .await
            .unwrap()
            .1
            .is_some()
    );
    assert_eq!(fx.last_call("getChat"), json!({"chat_id":USER_ID}));
    assert_eq!(
        fx.last_call("getUserPersonalChatMessages"),
        json!({"user_id":USER_ID,"limit":5})
    );
    assert!(fx.db.account_flag(&session.sid).await.unwrap().is_none());

    // The production registry is intentionally neutral until the moderation
    // slice lands. A stored hit exercises the production review decision.
    fx.db
        .set_account_flag(&session.sid, "confirmed_destination")
        .await
        .unwrap();
    let page = fx
        .verifier
        .open_page(&session.sid, SIGNED_USER, "192.0.2.1", "fixture", None)
        .await
        .unwrap();
    let proof = "fixture-proof";
    fx.db
        .bind(&digest(proof), "token", &session.sid, NOW as i64)
        .await
        .unwrap();
    mock_siteverify(&server, proof, json!({"success":true})).await;
    let verdict = fx
        .verifier
        .complete(page["pt"].as_str().unwrap(), proof, "192.0.2.1")
        .await
        .unwrap();
    assert_eq!(verdict["status"], "review");
    assert_eq!(
        fx.db
            .get_session(&session.sid)
            .await
            .unwrap()
            .unwrap()
            .reason
            .as_deref(),
        Some("account_flag")
    );
    assert!(fx.db.due_permission_actions(i64::MAX).await.unwrap().is_empty());
    assert_eq!(
        fx.last_call("restrictChatMember")["permissions"]["can_send_messages"],
        false
    );
}

#[tokio::test]
async fn complete_reports_gone_after_an_admin_already_ended_verification() {
    let fx = Fixture::new().await;
    let session = fx.direct(None).await;
    fx.db
        .set_page_token(&session.sid, &digest("fixture-page"), "192.0.2.1", "example")
        .await
        .unwrap();
    fx.db
        .bind(&digest("fixture-result"), "token", &session.sid, NOW as i64)
        .await
        .unwrap();
    fx.verifier
        .finalize_fail(&session, "admin:7", None, false, None)
        .await
        .unwrap();
    let result = fx
        .verifier
        .complete("fixture-page", "fixture-result", "192.0.2.1")
        .await;
    assert!(matches!(result, Err(VerifierError::Web(error)) if error.status == 410 && error.code == "gone"));
}

#[tokio::test]
async fn failure_purges_group_posts_of_the_pending_member() {
    let fx = Fixture::new().await;
    let session = fx.direct(None).await;
    fx.db
        .index_message(CHAT_ID, 501, USER_ID, NOW as i64, false)
        .await
        .unwrap();
    fx.db
        .index_message(CHAT_ID, 502, USER_ID + 1, NOW as i64, false)
        .await
        .unwrap();
    fx.verifier
        .finalize_fail(&session, "example", None, false, None)
        .await
        .unwrap();
    assert_eq!(fx.last_call("deleteMessages")["message_ids"], json!([501]));
    assert!(fx.db.user_messages(CHAT_ID, USER_ID, 0, 100).await.unwrap().is_empty());
    assert_eq!(fx.db.user_messages(CHAT_ID, USER_ID + 1, 0, 100).await.unwrap(), [502]);
}

#[tokio::test]
async fn manual_admission_closes_a_pending_join_request() {
    let fx = Fixture::new().await;
    fx.verifier.start_join_request(&fx.request(None)).await.unwrap();
    let session = fx.active().await;
    fx.verifier.close_request_sessions(CHAT_ID, USER_ID).await.unwrap();
    assert_eq!(
        fx.db.get_session(&session.sid).await.unwrap().unwrap().status,
        "admitted"
    );
    assert!(
        !fx.fake
            .calls()
            .iter()
            .any(|(method, _)| method == "approveChatJoinRequest")
    );
}

#[tokio::test]
async fn classic_approval_sends_the_private_notice_before_approving() {
    let fx = Fixture::new().await;
    fx.verifier.start_join_request(&fx.request(None)).await.unwrap();
    let session = fx.active().await;
    assert!(fx.verifier.finalize_pass(&session, None, None).await.unwrap());
    let calls: Vec<_> = fx.fake.calls().into_iter().map(|(method, _)| method).collect();
    assert_eq!(calls, ["sendMessage", "sendMessage", "approveChatJoinRequest"]);
}

#[tokio::test]
async fn guard_web_app_failure_queues_the_request_for_admins() {
    let fx = Fixture::new().await;
    fx.fake.push_result(
        "sendChatJoinRequestWebApp",
        Err(TgError::new(403, "fixture guard launch denied")),
    );
    fx.verifier
        .start_join_request(&fx.request(Some("fixture-query")))
        .await
        .unwrap();
    let last = fx.db.last_session(CHAT_ID, USER_ID).await.unwrap().unwrap();
    assert_eq!(last.status, "handed_off");
    assert_eq!(last.reason.as_deref(), Some("guard_webapp_failed"));
    let answer = fx.last_call("answerChatJoinRequestQuery");
    assert_eq!(answer["chat_join_request_query_id"], "fixture-query");
    assert_eq!(answer["result"], "queue");
}

#[tokio::test]
async fn completion_ignores_legacy_ip_counts_and_leaves_them_readable() {
    let server = mock_cap().await;
    mock_siteverify(&server, "fixture-result", json!({"success":true})).await;
    let fx = Fixture::with_db(Db::open(":memory:").await.unwrap(), &server.uri(), "log");
    fx.cap.bootstrap().await.unwrap();
    for user_id in 600..605 {
        fx.db.note_ip_user("192.0.2.1", user_id, NOW as i64).await.unwrap();
    }
    let session = fx.direct(None).await;
    let page = fx
        .verifier
        .open_page(&session.sid, SIGNED_USER, "192.0.2.1", "example", None)
        .await
        .unwrap();
    fx.db
        .bind(&digest("fixture-result"), "token", &session.sid, NOW as i64)
        .await
        .unwrap();
    let result = fx
        .verifier
        .complete(page["pt"].as_str().unwrap(), "fixture-result", "198.51.100.1")
        .await
        .unwrap();
    assert_eq!(result["status"], "passed");
    assert_eq!(fx.db.ip_user_count("192.0.2.1", 0).await.unwrap(), 5);
    assert_eq!(fx.db.ip_user_count("198.51.100.1", 0).await.unwrap(), 0);
}

#[tokio::test]
async fn verifier_uses_default_marker_policy_for_siteverify() {
    let server = mock_cap().await;
    let fx = Fixture::with_db(Db::open(":memory:").await.unwrap(), &server.uri(), "log");
    fx.cap.bootstrap().await.unwrap();
    for (index, (report, status, reason)) in [
        (
            json!({"success":true,"riskFlags":["bh_untrusted_activation"],"behavior":{"verdict":"automated"}}),
            "failed",
            "risk:bh_untrusted_activation,behavior:automated",
        ),
        (
            json!({"success":true,"behavior":{"verdict":"no_interaction"}}),
            "failed",
            "risk:behavior:no_interaction",
        ),
        (
            json!({"success":true,"riskFlags":["injected_globals"]}),
            "passed",
            "cap_ok",
        ),
        (
            json!({"success":true,"riskFlags":["bh_touch_geometry"]}),
            "passed",
            "cap_ok",
        ),
        (
            json!({"success":true,"behavior":{"verdict":"suspicious"}}),
            "passed",
            "cap_ok",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let token = format!("marker-fixture-{index}");
        mock_siteverify(&server, &token, report.clone()).await;
        let session = fx.direct(None).await;
        let bucket = "192.0.2.4";
        let page = fx
            .verifier
            .open_page(&session.sid, SIGNED_USER, bucket, "fixture", None)
            .await
            .unwrap();
        fx.db
            .bind(&digest(&token), "token", &session.sid, NOW as i64)
            .await
            .unwrap();
        let outcome = fx
            .verifier
            .complete(page["pt"].as_str().unwrap(), &token, bucket)
            .await
            .unwrap();
        assert_eq!(outcome["status"], status, "report {report}");
        let result = fx.db.get_session(&session.sid).await.unwrap().unwrap();
        assert_eq!(result.reason.as_deref(), Some(reason));
        let flags: Vec<String> = serde_json::from_str(result.flags.as_deref().unwrap()).unwrap();
        assert!(!flags.is_empty());
    }
}

#[tokio::test]
async fn opened_page_can_request_help_once_without_extending_the_deadline() {
    let server = mock_cap().await;
    let fx = Fixture::with_db(Db::open(":memory:").await.unwrap(), &server.uri(), "log");
    fx.cap.bootstrap().await.unwrap();
    let session = fx.direct(None).await;
    let admin_buttons = fx.last_call("sendMessage")["reply_markup"]["inline_keyboard"][1].clone();
    let before_open = fx.verifier.request_review("unknown-page").await;
    assert!(matches!(before_open, Err(VerifierError::Web(error)) if error.code == "gone"));
    let page = fx
        .verifier
        .open_page(&session.sid, SIGNED_USER, "192.0.2.5", "fixture", None)
        .await
        .unwrap();
    let token = page["pt"].as_str().unwrap();
    assert_eq!(fx.verifier.request_review(token).await.unwrap()["status"], "review");
    assert_eq!(
        fx.verifier.request_review(token).await.unwrap(),
        json!({"status":"review"})
    );
    let reviewed = fx.active().await;
    assert_eq!(reviewed.review_requested, 1);
    assert_eq!(reviewed.expires_at, session.expires_at);
    assert_eq!(reviewed.attempts, 0);
    let calls = fx.fake.calls();
    assert_eq!(
        calls.iter().filter(|(method, _)| method == "editMessageText").count(),
        1
    );
    assert_eq!(
        fx.last_call("editMessageText")["reply_markup"]["inline_keyboard"],
        json!([admin_buttons])
    );
    fx.clock
        .set(UNIX_EPOCH + Duration::from_secs(session.expires_at as u64));
    assert!(
        matches!(fx.verifier.request_review(token).await, Err(VerifierError::Web(error)) if error.code == "expired")
    );
}

#[tokio::test]
async fn automatic_review_survives_the_verification_deadline() {
    let server = mock_cap().await;
    let fx = Fixture::with_db(Db::open(":memory:").await.unwrap(), &server.uri(), "log");
    fx.cap.bootstrap().await.unwrap();
    let session = fx.direct(None).await;
    let token = "review-fixture";
    let bucket = "192.0.2.5";
    mock_siteverify(&server, token, json!({"success":true})).await;
    let page = fx
        .verifier
        .open_page(&session.sid, SIGNED_USER, bucket, "fixture", None)
        .await
        .unwrap();
    fx.db
        .set_account_flag(&session.sid, "confirmed_destination")
        .await
        .unwrap();
    fx.db
        .bind(&digest(token), "token", &session.sid, NOW as i64)
        .await
        .unwrap();
    assert_eq!(
        fx.verifier
            .complete(page["pt"].as_str().unwrap(), token, bucket)
            .await
            .unwrap()["status"],
        "review"
    );
    fx.clock
        .set(UNIX_EPOCH + Duration::from_secs(session.expires_at as u64 + 1));
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 0);
    assert_eq!(fx.active().await.expires_at, NOW as i64 + fx.settings.review_timeout);
    fx.clock
        .set(UNIX_EPOCH + Duration::from_secs(NOW + fx.settings.review_timeout as u64));
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);
    fx.verifier.cancel_background().await;
}

#[tokio::test]
async fn cap_verdict_logs_attestation_without_user_agents() {
    use std::io::{self, Write};
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let server = mock_cap().await;
    let fx = Fixture::with_db(Db::open(":memory:").await.unwrap(), &server.uri(), "log");
    fx.cap.bootstrap().await.unwrap();
    let session = fx.direct(None).await;
    let token = "attestation-fixture";
    let bucket = "192.0.2.8";
    mock_siteverify(&server, token, json!({"success":true})).await;
    let env = serde_json::from_value(json!({
        "platform":"fixture-platform","ua":"attestation-private-agent",
        "bridge":{"proxy":true,"external_notify":false,"webkit":true},
        "theme_rt_ms":27,"viewport_rt_ms":41
    }))
    .unwrap();
    let page = fx
        .verifier
        .open_page(&session.sid, SIGNED_USER, bucket, "http-private-agent", Some(env))
        .await
        .unwrap();
    fx.db
        .bind(&digest(token), "token", &session.sid, NOW as i64)
        .await
        .unwrap();
    let logs = LogBuffer::default();
    let buffer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || buffer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    fx.verifier
        .complete(page["pt"].as_str().unwrap(), token, bucket)
        .await
        .unwrap();
    let captured = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let verdict = captured
        .lines()
        .find(|line| line.contains("cap verdict") && line.contains(&session.sid[..6]))
        .expect("the fixture's Cap verdict was logged");
    for field in [
        "fixture-platform",
        "proxy: true",
        "webkit: true",
        "theme_rt_ms=27",
        "viewport_rt_ms=41",
    ] {
        assert!(verdict.contains(field), "{verdict}");
    }
    assert!(!verdict.contains("private-agent"), "{verdict}");
    fx.verifier.cancel_background().await;
}

#[tokio::test]
async fn open_page_persists_bounded_attestation_only_in_log_mode() {
    let server = mock_cap().await;
    let temp = tempfile::tempdir().unwrap();
    for mode in ["log", "off"] {
        let db_path = temp.path().join(format!("{mode}.db"));
        let fx = Fixture::with_db(Db::open(&db_path).await.unwrap(), &server.uri(), mode);
        fx.cap.bootstrap().await.unwrap();
        let session = fx.direct(None).await;
        let env = ClientEnv {
            platform: Some("明".repeat(250)),
            ..ClientEnv::default()
        };
        let page = fx
            .verifier
            .open_page(&session.sid, SIGNED_USER, "192.0.2.1", "example", Some(env))
            .await
            .unwrap();
        assert_eq!(
            fx.verifier
                .session_for_page(page["pt"].as_str().unwrap())
                .await
                .unwrap()
                .sid,
            session.sid
        );
        let read = rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        use rusqlite::OptionalExtension;
        let stored: Option<String> = read
            .query_row("SELECT env FROM session_meta WHERE sid=?", [&session.sid], |row| {
                row.get(0)
            })
            .optional()
            .unwrap();
        if mode == "log" {
            let actual: Value = serde_json::from_str(stored.as_deref().unwrap()).unwrap();
            assert_eq!(actual["platform"], "明".repeat(200));
        } else {
            assert!(stored.is_none());
        }
    }
}

#[tokio::test]
async fn membership_lock_serializes_only_the_same_member() {
    let fx = Fixture::new().await;
    let held = fx.verifier.user_lock(CHAT_ID, USER_ID).await;
    assert!(
        tokio::time::timeout(Duration::ZERO, fx.verifier.user_lock(CHAT_ID, USER_ID))
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::ZERO, fx.verifier.user_lock(CHAT_ID, USER_ID + 1))
            .await
            .is_ok()
    );
    drop(held);
    assert!(
        tokio::time::timeout(Duration::ZERO, fx.verifier.user_lock(CHAT_ID, USER_ID))
            .await
            .is_ok()
    );
}
