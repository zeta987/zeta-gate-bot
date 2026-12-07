#![cfg(feature = "lab")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use tempfile::TempDir;
use tower::ServiceExt;
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeta_gate::bot::texts::WEB_REVIEW_BUSY;
use zeta_gate::clock::TestClock;
use zeta_gate::config::Settings;
use zeta_gate::db::Db;
use zeta_gate::gate::capd::{CapClient, CapConfig};
use zeta_gate::gate::verifier::{Verifier, digest};
use zeta_gate::tg::Bot;
use zeta_gate::tg::testing::FakeTelegram;
use zeta_gate::tg::types::{Chat, ChatJoinRequest, User};
use zeta_gate::web::router;

const TOKEN: &str = "123456:TEST-token";
const CHAT_ID: i64 = -100_777;
const USER_ID: i64 = 42;
const ADMIN_ID: i64 = 7;
const NOW: i64 = 1_700_000_000;
const CLIENT_IP: &str = "203.0.113.9";
const IPV6: &str = "2001:db8:1:2::5";

fn chat() -> Chat {
    Chat::from_raw(json!({"id": CHAT_ID, "type": "supergroup", "title": "測試群"}))
}

fn user(id: i64) -> User {
    User::from_raw(json!({"id": id, "is_bot": false, "first_name": "小明"}))
}

fn join_request(query: Option<&str>) -> ChatJoinRequest {
    ChatJoinRequest {
        chat: chat(),
        from: user(USER_ID),
        user_chat_id: USER_ID,
        date: NOW,
        query_id: query.map(str::to_owned),
        ..ChatJoinRequest::default()
    }
}

fn init_data(token: &str, user_id: i64, query: Option<&str>) -> String {
    let auth_date = NOW.to_string();
    let user = json!({"id": user_id, "first_name": "小明"}).to_string();
    let mut fields = vec![("auth_date", auth_date.as_str())];
    if let Some(query) = query {
        fields.push(("chat_join_request_query_id", query));
    }
    fields.push(("user", &user));
    let check = fields
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut key = Hmac::<Sha256>::new_from_slice(b"WebAppData").unwrap();
    key.update(token.as_bytes());
    let mut mac = Hmac::<Sha256>::new_from_slice(&key.finalize().into_bytes()).unwrap();
    mac.update(check.as_bytes());
    let hash = hex::encode(mac.finalize().into_bytes());
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .append_pair("hash", &hash)
        .finish()
}

async fn mock_cap(server: &MockServer, verdict: Value) {
    for (verb, route, response) in [
        ("GET", "/health", json!(null)),
        (
            "POST",
            "/auth/login",
            json!({"success": true, "session_token": "test", "hashed_token": "test-hash"}),
        ),
        ("PUT", "/server/settings/headers", json!(null)),
        ("PUT", "/server/settings/assets", json!(null)),
        ("PUT", "/server/settings/analytics", json!(null)),
        ("GET", "/server/keys", json!([])),
        (
            "POST",
            "/server/keys",
            json!({"siteKey": "test-site", "secretKey": "test-secret"}),
        ),
        ("PUT", "/server/keys/test-site/config", json!(null)),
        ("POST", "/server/logout", json!(null)),
        ("POST", "/test-site/siteverify", verdict),
    ] {
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .mount(server)
            .await;
    }
    let challenge_count = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/test-site/challenge"))
        .respond_with(move |_: &wiremock::Request| {
            let number = challenge_count.fetch_add(1, Ordering::Relaxed);
            ResponseTemplate::new(200)
                .set_body_json(json!({"token":format!("test-challenge-{number}"), "challenges": [], "expires":0}))
        })
        .mount(server)
        .await;
    let redeem_count = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/test-site/redeem"))
        .respond_with(move |_: &wiremock::Request| {
            let number = redeem_count.fetch_add(1, Ordering::Relaxed);
            ResponseTemplate::new(200)
                .set_body_json(json!({"success": true, "token":format!("test-site:{number}:proof"), "expires":0}))
        })
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/assets/widget.js"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("// test widget", "text/javascript; charset=utf-8"))
        .mount(server)
        .await;
}

struct Flow {
    _temp: TempDir,
    db_path: std::path::PathBuf,
    db: Db,
    bot: Arc<FakeTelegram>,
    cap: MockServer,
    verifier: Arc<Verifier>,
    clock: Arc<TestClock>,
    app: Router,
}

impl Flow {
    async fn new(verdict: Value, strict: bool) -> Self {
        Self::with_options(verdict, strict, &[]).await
    }

    async fn with_options(verdict: Value, strict: bool, options: &[(&str, &str)]) -> Self {
        let cfg = Arc::new(
            Settings::from_pairs(
                [
                    ("BOT_TOKEN", TOKEN),
                    ("CAP_ADMIN_KEY", "test-admin-key"),
                    ("PUBLIC_BASE_URL", "https://gate.example.com"),
                    ("ALLOWED_CHAT_IDS", "-100777"),
                    ("REQUIRE_CLOUDFLARE", if strict { "true" } else { "false" }),
                ]
                .into_iter()
                .chain(options.iter().copied()),
            )
            .unwrap(),
        );
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("gate.db");
        let db = Db::open(&db_path).await.unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let cap = MockServer::builder().listener(listener).start().await;
        mock_cap(&cap, verdict).await;
        let cap_client = Arc::new(
            CapClient::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                CapConfig {
                    base_url: cap.uri(),
                    admin_key: cfg.cap_admin_key.clone(),
                    key_name: cfg.cap_site_key_name.clone(),
                    public_origin: cfg.public_origin().to_owned(),
                    hashwx_difficulty: cfg.cap_hashwx_difficulty,
                    block_agents: cfg.cap_block_agents.clone(),
                    behavior: cfg.cap_behavior.clone(),
                    detect_automated_interactions: cfg.cap_detect_automated_interactions,
                },
            )
            .unwrap(),
        );
        cap_client.bootstrap().await.unwrap();
        let clock = Arc::new(TestClock::new(UNIX_EPOCH + Duration::from_secs(NOW as u64)));
        let bot = Arc::new(FakeTelegram::default());
        let verifier = Arc::new(Verifier::new(
            Bot::new(bot.clone(), 999, "gate_bot"),
            db.clone(),
            cap_client.clone(),
            cfg.clone(),
            clock.clone(),
        ));
        let app = router(cfg, verifier.clone(), cap_client, db.clone(), clock.clone());
        Self {
            _temp: temp,
            db_path,
            db,
            bot,
            cap,
            verifier,
            clock,
            app,
        }
    }

    async fn normal() -> Self {
        Self::new(json!({"success":true}), false).await
    }

    async fn request(&self, method: Method, path: &str, body: Body, ip: Option<&str>) -> Response {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .extension(ConnectInfo("127.0.0.1:4567".parse::<SocketAddr>().unwrap()));
        if let Some(ip) = ip {
            request = request
                .header("x-forwarded-for", "172.64.1.1")
                .header("cf-connecting-ip", ip);
        }
        self.app.clone().oneshot(request.body(body).unwrap()).await.unwrap()
    }

    async fn post(&self, path: &str, body: Value, ip: &str) -> (StatusCode, Value) {
        // Python accepts a JSON body regardless of the request Content-Type.
        let response = self
            .request(Method::POST, path, Body::from(body.to_string()), Some(ip))
            .await;
        let (parts, body) = response.into_parts();
        let bytes = to_bytes(body, usize::MAX).await.unwrap();
        let parsed = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "{path}: HTTP {}: {error}: {}",
                parts.status,
                String::from_utf8_lossy(&bytes)
            )
        });
        (parts.status, parsed)
    }

    async fn start(&self, user_id: i64) -> String {
        self.verifier.start_direct(&chat(), &user(user_id), None).await.unwrap();
        self.sid(user_id).await
    }

    async fn sid(&self, user_id: i64) -> String {
        self.db.active_session(CHAT_ID, user_id).await.unwrap().unwrap().sid
    }

    async fn open(&self, sid: &str, user_id: i64, query: Option<&str>, ip: &str) -> String {
        let (status, body) = self
            .post(
                "/api/session",
                json!({"sid":sid,"initData":init_data(TOKEN,user_id,query)}),
                ip,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["pt"].as_str().unwrap().to_owned()
    }

    async fn challenge(&self, pt: &str, ip: &str) -> (StatusCode, Value) {
        self.post(&format!("/cap/{pt}/challenge"), json!({}), ip).await
    }

    async fn challenge_token(&self, pt: &str, ip: &str) -> String {
        let (status, challenge) = self.challenge(pt, ip).await;
        assert_eq!(status, StatusCode::OK);
        challenge["token"].as_str().unwrap().to_owned()
    }

    async fn redeem(&self, pt: &str, challenge: &str, ip: &str) -> (StatusCode, Value) {
        self.post(
            &format!("/cap/{pt}/redeem"),
            json!({"token":challenge,"solutions":[]}),
            ip,
        )
        .await
    }

    async fn solve(&self, pt: &str, ip: &str) -> String {
        let challenge = self.challenge_token(pt, ip).await;
        let (status, redeem) = self.redeem(pt, &challenge, ip).await;
        assert_eq!(status, StatusCode::OK);
        redeem["token"].as_str().unwrap().to_owned()
    }

    async fn open_and_solve(&self, sid: &str, query: Option<&str>) -> (String, String) {
        let pt = self.open(sid, USER_ID, query, CLIENT_IP).await;
        let token = self.solve(&pt, CLIENT_IP).await;
        (pt, token)
    }

    async fn complete(&self, pt: &str, token: &str, ip: &str) -> (StatusCode, Value) {
        self.post("/api/complete", json!({"pt":pt,"token":token}), ip).await
    }

    fn last(&self, method: &str) -> Value {
        self.bot
            .calls()
            .into_iter()
            .rev()
            .find(|(name, _)| name == method)
            .unwrap()
            .1
    }

    async fn cap_requests(&self, path: &str) -> Vec<wiremock::Request> {
        self.cap
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.url.path() == path)
            .collect()
    }

    fn evidence(&self, sid: &str) -> Vec<(String, String)> {
        let db = rusqlite::Connection::open(&self.db_path).unwrap();
        db.prepare("SELECT stage, bucket FROM session_ips WHERE sid = ? ORDER BY rowid")
            .unwrap()
            .query_map([sid], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

#[tokio::test]
async fn learner_records_an_attributable_failure_once_and_skips_expired_tokens() {
    for (verdict, expected) in [
        (json!({"success":true,"riskFlags":["fixture_marker"]}), 1_i64),
        (json!({"success":false,"error":"Token expired"}), 0),
    ] {
        let flow = Flow::with_options(
            verdict,
            false,
            &[
                ("LEARNER_MODE", "on"),
                ("ADMIN_CHAT_ID", "-100888"),
                ("OPENAI_API_KEY", "fixture"),
                ("RISK_FAIL_PREFIXES", "fixture_marker"),
            ],
        )
        .await;
        let sid = flow.start(USER_ID).await;
        let (pt, token) = flow.open_and_solve(&sid, None).await;
        flow.complete(&pt, &token, CLIENT_IP).await;
        flow.complete(&pt, &token, CLIENT_IP).await;
        let db = rusqlite::Connection::open(&flow.db_path).unwrap();
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM verification_rejections WHERE sid=?",
                [&sid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, expected);
        if expected > 0 {
            let source: String = db
                .query_row("SELECT source FROM verification_rejections WHERE sid=?", [&sid], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(source, "gate_policy");
        }
    }
}

#[tokio::test]
async fn learner_counts_only_bound_explicit_redeem_rejections() {
    let flow = Flow::with_options(
        json!({"success":true}),
        false,
        &[
            ("LEARNER_MODE", "on"),
            ("ADMIN_CHAT_ID", "-100888"),
            ("OPENAI_API_KEY", "fixture"),
        ],
    )
    .await;
    let sid = flow.start(USER_ID).await;
    let pt = flow.open(&sid, USER_ID, None, CLIENT_IP).await;
    for (status, error) in [
        (403, "Invalid solution"),
        (500, "Invalid solution"),
        (403, "Challenge expired"),
    ] {
        let challenge = flow.challenge_token(&pt, CLIENT_IP).await;
        Mock::given(method("POST"))
            .and(path("/test-site/redeem"))
            .and(body_json(json!({"token":challenge,"solutions":[]})))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({"error":error})))
            .with_priority(1)
            .expect(1)
            .mount(&flow.cap)
            .await;
        assert_eq!(flow.redeem(&pt, &challenge, CLIENT_IP).await.0.as_u16(), status);
    }
    let db = rusqlite::Connection::open(&flow.db_path).unwrap();
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM verification_rejections WHERE sid=?",
            [&sid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn direct_join_pass() {
    let flow = Flow::normal().await;
    let sid = flow.start(USER_ID).await;
    let calls = flow.bot.calls();
    assert_eq!((&*calls[0].0, &*calls[1].0), ("restrictChatMember", "sendMessage"));
    assert_eq!(calls[0].1["permissions"]["can_send_messages"], false);
    assert_eq!(
        calls[1].1["reply_markup"]["inline_keyboard"][0][0]["url"],
        format!("https://t.me/gate_bot?start=v_{sid}")
    );

    let (_, markup) = flow
        .verifier
        .private_start(&sid, &user(USER_ID), USER_ID)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(markup.unwrap()).unwrap()["inline_keyboard"][0][0]["web_app"]["url"],
        format!("https://gate.example.com/v?sid={sid}")
    );

    let (pt, token) = flow.open_and_solve(&sid, None).await;
    let forwarded = flow.cap_requests("/test-site/redeem").await;
    assert_eq!(forwarded[0].headers["x-gate-client-ip"], CLIENT_IP);
    assert_eq!(flow.complete(&pt, &token, CLIENT_IP).await.1["status"], "passed");
    assert_eq!(
        flow.last("restrictChatMember")["permissions"]["can_send_messages"],
        true
    );
    assert_eq!(flow.db.get_session(&sid).await.unwrap().unwrap().status, "passed");
    assert_eq!(flow.complete(&pt, &token, CLIENT_IP).await.0, StatusCode::GONE);
    assert_eq!(flow.cap_requests("/test-site/siteverify").await.len(), 1);
}

#[tokio::test]
async fn link_is_bound_to_its_user() {
    let flow = Flow::normal().await;
    let sid = flow.start(USER_ID).await;
    let (_, markup) = flow.verifier.private_start(&sid, &user(99), 99).await.unwrap();
    assert!(markup.is_none());
    let (status, body) = flow
        .post(
            "/api/session",
            json!({"sid":sid,"initData":init_data(TOKEN,99,None)}),
            CLIENT_IP,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "not_yours");
}

#[tokio::test]
async fn forged_init_data_rejected() {
    let flow = Flow::normal().await;
    let sid = flow.start(USER_ID).await;
    let (status, body) = flow
        .post(
            "/api/session",
            json!({"sid":sid,"initData":init_data("999:other",USER_ID,None)}),
            CLIENT_IP,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "auth");
}

#[tokio::test]
async fn token_from_another_session_is_refused() {
    let flow = Flow::normal().await;
    let sid_a = flow.start(USER_ID).await;
    let sid_b = flow.start(43).await;
    let (pt_a, token_a) = flow.open_and_solve(&sid_a, None).await;
    let pt_b = flow.open(&sid_b, 43, None, CLIENT_IP).await;
    let (status, body) = flow.complete(&pt_b, &token_a, CLIENT_IP).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "unbound");
    assert!(flow.cap_requests("/test-site/siteverify").await.is_empty());

    let (_, challenge) = flow.challenge(&pt_a, CLIENT_IP).await;
    let (status, body) = flow
        .post(
            &format!("/cap/{pt_b}/redeem"),
            json!({"token":challenge["token"],"solutions":[]}),
            CLIENT_IP,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "unbound");
    assert_eq!(flow.cap_requests("/test-site/redeem").await.len(), 1);
}

#[tokio::test]
async fn token_minted_outside_proxy_is_refused() {
    let flow = Flow::normal().await;
    let sid = flow.start(USER_ID).await;
    let pt = flow.open(&sid, USER_ID, None, CLIENT_IP).await;
    let (status, body) = flow.complete(&pt, "test-site:unbound:proof", CLIENT_IP).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "unbound");
    assert!(flow.cap_requests("/test-site/siteverify").await.is_empty());
}

#[tokio::test]
async fn automation_flags_fail_and_kick() {
    let flow = Flow::new(json!({"success":true,"riskFlags":["cdp_console_trap"]}), false).await;
    let sid = flow.start(USER_ID).await;
    let (pt, token) = flow.open_and_solve(&sid, None).await;
    assert_eq!(flow.complete(&pt, &token, CLIENT_IP).await.1["status"], "failed");
    let ban = flow.last("banChatMember");
    assert_eq!(ban["user_id"], USER_ID);
    assert_eq!(ban["until_date"], NOW + 60);
    let session = flow.db.get_session(&sid).await.unwrap().unwrap();
    assert_eq!(session.status, "failed");
    assert!(session.flags.unwrap().contains("cdp_console_trap"));
}

#[tokio::test]
async fn repeat_failures_escalate() {
    let flow = Flow::normal().await;
    for expected in [60, 600, 3600] {
        let sid = flow.start(USER_ID).await;
        let session = flow.db.get_session(&sid).await.unwrap().unwrap();
        let ban = flow
            .verifier
            .finalize_fail(&session, "test", None, false, None)
            .await
            .unwrap();
        assert_eq!(ban, expected);
    }
}

#[tokio::test]
async fn timeout_sweeper_kicks() {
    let flow = Flow::normal().await;
    let sid = flow.start(USER_ID).await;
    flow.clock.advance(Duration::from_secs(301));
    assert_eq!(flow.verifier.sweep_once().await.unwrap(), 1);
    assert_eq!(flow.db.get_session(&sid).await.unwrap().unwrap().status, "expired");
    assert_eq!(flow.last("banChatMember")["user_id"], USER_ID);
    assert_eq!(flow.verifier.sweep_once().await.unwrap(), 0);
}

#[tokio::test]
async fn cap_proxy_only_prevents_another_sessions_strike_when_capd_is_unreachable() {
    const OTHER_USER_ID: i64 = 1_000_001;

    for upstream_status in [Some(StatusCode::OK), Some(StatusCode::SERVICE_UNAVAILABLE), None] {
        let mut flow = Flow::normal().await;
        if upstream_status.is_none() {
            // Close the probe's connection so the challenge must open a fresh one.
            Mock::given(method("GET"))
                .and(path("/health"))
                .respond_with(ResponseTemplate::new(200).insert_header("Connection", "close"))
                .with_priority(1)
                .expect(1)
                .mount(&flow.cap)
                .await;
        }
        flow.verifier.probe_cap_health().await;
        let sid = flow.start(USER_ID).await;
        let session = flow.db.get_session(&sid).await.unwrap().unwrap();
        assert!(session.prompt_message_id.is_some_and(|id| id != 0));
        assert_eq!(session.prompt_at, Some(NOW));

        flow.clock.advance(Duration::from_secs(5));
        let other_sid = flow.start(OTHER_USER_ID).await;
        let pt = flow.open(&other_sid, OTHER_USER_ID, None, CLIENT_IP).await;
        match upstream_status {
            Some(StatusCode::SERVICE_UNAVAILABLE) => {
                Mock::given(method("POST"))
                    .and(path("/test-site/challenge"))
                    .respond_with(ResponseTemplate::new(503).set_body_json(json!({})))
                    .with_priority(1)
                    .expect(1)
                    .mount(&flow.cap)
                    .await;
            }
            None => {
                let address = *flow.cap.address();
                drop(std::mem::replace(&mut flow.cap, MockServer::start().await));
                tokio::time::timeout(Duration::from_secs(5), async {
                    while tokio::net::TcpStream::connect(address).await.is_ok() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("the old capd listener should stop accepting connections");
            }
            _ => {}
        }
        let response = flow
            .request(
                Method::POST,
                &format!("/cap/{pt}/challenge"),
                Body::from("{}"),
                Some(CLIENT_IP),
            )
            .await;
        assert_eq!(
            response.status(),
            upstream_status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
        );

        let swept_at = session.expires_at + 1;
        flow.clock.set(UNIX_EPOCH + Duration::from_secs(swept_at as u64));
        // An additional probe could independently record the same outage.
        assert_eq!(flow.verifier.sweep_once().await.unwrap(), 1);
        assert_eq!(flow.db.get_session(&sid).await.unwrap().unwrap().status, "expired");
        assert_eq!(flow.sid(OTHER_USER_ID).await, other_sid);
        assert_eq!(
            flow.last("banChatMember"),
            json!({"chat_id":CHAT_ID,"user_id":USER_ID,"until_date":swept_at + 60})
        );

        let db = rusqlite::Connection::open(&flow.db_path).unwrap();
        let evidence: (i64, Option<i64>) = db
            .query_row(
                "SELECT (SELECT count(*) FROM gate_strikes WHERE sid=sessions.sid), unstarted_timeout_at
                 FROM sessions WHERE sid=?1",
                [&sid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let expected = if upstream_status.is_some() {
            (1, Some(swept_at))
        } else {
            (0, None)
        };
        assert_eq!(evidence, expected, "Cap upstream response: {upstream_status:?}");
    }
}

#[tokio::test]
async fn review_then_admin_pass() {
    let flow = Flow::normal().await;
    let sid = flow.start(USER_ID).await;
    let pt = flow.open(&sid, USER_ID, None, CLIENT_IP).await;
    assert_eq!(
        flow.post("/api/review", json!({"pt":pt}), CLIENT_IP).await.1["status"],
        "review"
    );
    assert_eq!(
        flow.last("editMessageText")["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
        format!("g:p:{sid}")
    );
    assert_ne!(
        flow.verifier.admin_action(&sid, &user(USER_ID), true).await.unwrap(),
        "已處理"
    );
    flow.bot.push_result(
        "getChatMember",
        Ok(json!({"status":"administrator", "can_restrict_members":true, "user":{"id":ADMIN_ID}})),
    );
    assert_eq!(
        flow.verifier.admin_action(&sid, &user(ADMIN_ID), true).await.unwrap(),
        "已處理"
    );
    assert_eq!(flow.db.get_session(&sid).await.unwrap().unwrap().status, "passed");
}

#[tokio::test]
async fn opens_without_redeems_do_not_count_toward_ip_review() {
    let flow = Flow::normal().await;
    for user_id in 500..505 {
        // Old installations still have this legacy rollback data.
        flow.db.note_ip_user(CLIENT_IP, user_id, NOW).await.unwrap();
        let sid = flow.start(user_id).await;
        let _ = flow.open(&sid, user_id, None, CLIENT_IP).await;
    }
    let sid = flow.start(USER_ID).await;
    let (pt, token) = flow.open_and_solve(&sid, None).await;
    assert_eq!(flow.complete(&pt, &token, CLIENT_IP).await.1["status"], "passed");
    assert_eq!(flow.db.ip_user_count(CLIENT_IP, NOW).await.unwrap(), 5);
}

#[tokio::test]
async fn fifth_distinct_bound_redeemer_on_one_ip_requires_review() {
    let flow = Flow::normal().await;
    for user_id in 500..505 {
        let sid = flow.start(user_id).await;
        let pt = flow.open(&sid, user_id, None, CLIENT_IP).await;
        if user_id == 500 {
            let _ = flow.solve(&pt, CLIENT_IP).await;
        }
        let token = flow.solve(&pt, CLIENT_IP).await;
        let expected = if user_id == 504 { "review" } else { "passed" };
        assert_eq!(flow.complete(&pt, &token, CLIENT_IP).await.1["status"], expected);
    }
}

#[tokio::test]
async fn guard_join_request_flow() {
    let flow = Flow::normal().await;
    flow.verifier
        .start_join_request(&join_request(Some("Q1")))
        .await
        .unwrap();
    assert_eq!(
        flow.last("sendChatJoinRequestWebApp")["chat_join_request_query_id"],
        "Q1"
    );
    let sid = flow.sid(USER_ID).await;
    let (status, body) = flow
        .post(
            "/api/session",
            json!({"sid":sid,"initData":init_data(TOKEN,USER_ID,Some("Q2"))}),
            CLIENT_IP,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "query");
    let (pt, token) = flow.open_and_solve(&sid, Some("Q1")).await;
    assert_eq!(flow.complete(&pt, &token, CLIENT_IP).await.1["status"], "passed");
    assert_eq!(
        flow.last("answerChatJoinRequestQuery"),
        json!({"chat_join_request_query_id":"Q1","result":"approve"})
    );
    assert!(
        !flow
            .bot
            .calls()
            .iter()
            .any(|(method, _)| method == "approveChatJoinRequest")
    );
}

#[tokio::test]
async fn classic_join_request_decline_on_timeout() {
    let flow = Flow::normal().await;
    let request = join_request(None);
    flow.verifier.start_join_request(&request).await.unwrap();
    assert_eq!(flow.last("sendMessage")["chat_id"], USER_ID);
    flow.clock.advance(Duration::from_secs(301));
    assert_eq!(flow.verifier.sweep_once().await.unwrap(), 1);
    assert_eq!(
        flow.last("declineChatJoinRequest"),
        json!({"chat_id":CHAT_ID,"user_id":USER_ID})
    );
    flow.verifier.start_join_request(&request).await.unwrap();
    assert_eq!(
        flow.bot
            .calls()
            .iter()
            .filter(|(method, _)| method == "declineChatJoinRequest")
            .count(),
        2
    );
    assert!(flow.db.active_session(CHAT_ID, USER_ID).await.unwrap().is_none());
}

#[tokio::test]
async fn require_cloudflare_blocks_direct_hits() {
    let flow = Flow::new(json!({"success":true}), true).await;
    let direct = Request::post("/api/session")
        .header("x-forwarded-for", "192.0.2.6")
        .extension(ConnectInfo("127.0.0.1:4567".parse::<SocketAddr>().unwrap()))
        .body(Body::from("{}"))
        .unwrap();
    let response = flow.app.clone().oneshot(direct).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    for (ip, edge) in [(None, "direct"), (Some(CLIENT_IP), "cloudflare")] {
        let health = flow.request(Method::GET, "/healthz", Body::empty(), ip).await;
        assert_eq!(health.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&to_bytes(health.into_body(), 512).await.unwrap()).unwrap();
        assert_eq!(body, json!({"ok":true,"cap":true,"edge":edge}));
    }
}

#[tokio::test]
async fn challenge_budget() {
    let flow = Flow::normal().await;
    let sid = flow.start(USER_ID).await;
    let pt = flow.open(&sid, USER_ID, None, CLIENT_IP).await;
    for index in 0..14 {
        let (status, body) = flow.challenge(&pt, CLIENT_IP).await;
        if index < 12 {
            assert_eq!(status, StatusCode::OK);
        } else {
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(body["error"], "challenges");
        }
    }
    assert_eq!(flow.cap_requests("/test-site/challenge").await.len(), 12);
}

#[tokio::test]
async fn bound_redeem_budget_counts_rejections_and_limits_concurrent_requests() {
    let flow = Flow::with_options(json!({"success":true}), false, &[("MAX_REDEEMS_PER_SESSION", "2")]).await;
    let sid = flow.start(USER_ID).await;
    let pt = flow.open(&sid, USER_ID, None, CLIENT_IP).await;
    let (status, body) = flow.redeem(&pt, "unbound-fixture", CLIENT_IP).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "unbound");
    assert!(flow.cap_requests("/test-site/redeem").await.is_empty());

    let invalid = flow.challenge_token(&pt, CLIENT_IP).await;
    Mock::given(method("POST"))
        .and(path("/test-site/redeem"))
        .and(body_json(json!({"token":invalid,"solutions":[]})))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({"success":false})))
        .with_priority(1)
        .expect(1)
        .mount(&flow.cap)
        .await;
    assert_eq!(
        flow.redeem(&pt, &invalid, CLIENT_IP).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let first = flow.challenge_token(&pt, CLIENT_IP).await;
    let second = flow.challenge_token(&pt, CLIENT_IP).await;
    let (one, two) = tokio::join!(
        flow.redeem(&pt, &first, CLIENT_IP),
        flow.redeem(&pt, &second, CLIENT_IP)
    );
    let (accepted, denied) = if one.0 == StatusCode::OK {
        (one, two)
    } else {
        (two, one)
    };
    assert_eq!(accepted.0, StatusCode::OK);
    assert_eq!(denied.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(denied.1["error"], "redeems");
    assert_eq!(flow.cap_requests("/test-site/redeem").await.len(), 2);
    assert_eq!(
        flow.evidence(&sid)
            .iter()
            .filter(|(stage, _)| stage == "redeem")
            .count(),
        2
    );
}

#[test]
fn digest_is_stable() {
    assert_eq!(digest("a"), digest("a"));
    assert_ne!(digest("a"), digest("b"));
}

#[tokio::test]
async fn state_endpoint_reports_review() {
    let flow = Flow::normal().await;
    let sid = flow.start(USER_ID).await;
    let pt = flow.open(&sid, USER_ID, None, CLIENT_IP).await;
    flow.post("/api/review", json!({"pt":pt}), CLIENT_IP).await;
    assert_eq!(
        flow.post("/api/state", json!({"pt":pt}), CLIENT_IP).await,
        (StatusCode::OK, json!({"status":"review","expiresIn":300}))
    );
    let (status, body) = flow.challenge(&pt, CLIENT_IP).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "state");
}

#[tokio::test]
async fn review_quota_is_reported_without_changing_the_pending_deadline() {
    let flow = Flow::with_options(
        json!({"success":true}),
        false,
        &[("REVIEW_CARDS_PER_CHAT_PER_10MIN", "1"), ("VERIFY_TIMEOUT", "1200")],
    )
    .await;
    let first_sid = flow.start(USER_ID).await;
    let first_pt = flow.open(&first_sid, USER_ID, None, CLIENT_IP).await;
    assert_eq!(
        flow.post("/api/review", json!({"pt":first_pt}), CLIENT_IP).await.0,
        StatusCode::OK
    );
    let second_sid = flow.start(USER_ID + 1).await;
    let second_pt = flow.open(&second_sid, USER_ID + 1, None, CLIENT_IP).await;
    let expiry = flow.db.get_session(&second_sid).await.unwrap().unwrap().expires_at;
    let (status, busy) = flow.post("/api/review", json!({"pt":second_pt}), CLIENT_IP).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(busy["error"], "review_busy");
    assert_eq!(busy["message"], WEB_REVIEW_BUSY);
    let pending = flow.db.get_session(&second_sid).await.unwrap().unwrap();
    assert_eq!((pending.status.as_str(), pending.expires_at), ("pending", expiry));
    assert_eq!(pending.review_requested, 0);

    flow.clock.advance(Duration::from_secs(601));
    let (status, allowed) = flow.post("/api/review", json!({"pt":second_pt}), "198.51.100.8").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(allowed["status"], "review");
    assert_eq!(
        flow.db.get_session(&second_sid).await.unwrap().unwrap().expires_at,
        expiry
    );
}

#[tokio::test]
async fn ipv6_client_reaches_capd_as_an_address() {
    let flow = Flow::normal().await;
    let sid = flow.start(USER_ID).await;
    let pt = flow.open(&sid, USER_ID, None, IPV6).await;
    assert_eq!(flow.challenge(&pt, IPV6).await.0, StatusCode::OK);
    let forwarded = flow.cap_requests("/test-site/challenge").await;
    assert_eq!(forwarded[0].headers["x-gate-client-ip"], IPV6);
    assert_eq!(
        flow.evidence(&sid),
        [
            ("open".to_owned(), "2001:db8:1:2::/64".to_owned()),
            ("challenge".to_owned(), "2001:db8:1:2::/64".to_owned()),
        ]
    );
    assert_eq!(flow.db.ip_user_count("2001:db8:1:2::/64", 0).await.unwrap(), 0);
}

#[tokio::test]
async fn completion_uses_bound_redeem_evidence_from_all_session_buckets() {
    let flow = Flow::normal().await;
    for user_id in 600..604 {
        let sid = flow.start(user_id).await;
        let pt = flow.open(&sid, user_id, None, CLIENT_IP).await;
        let _ = flow.solve(&pt, CLIENT_IP).await;
    }
    let sid = flow.start(USER_ID).await;
    let complete_ip = "198.51.100.7";
    let pt = flow.open(&sid, USER_ID, None, complete_ip).await;
    let token = flow.solve(&pt, CLIENT_IP).await;
    assert_eq!(flow.complete(&pt, &token, complete_ip).await.1["status"], "review");
    assert_eq!(
        flow.evidence(&sid),
        [
            ("open".to_owned(), complete_ip.to_owned()),
            ("challenge".to_owned(), CLIENT_IP.to_owned()),
            ("redeem".to_owned(), CLIENT_IP.to_owned()),
            ("complete".to_owned(), complete_ip.to_owned()),
        ]
    );
}

#[tokio::test]
async fn optional_attestation_is_truncated_and_malformed_attestation_is_ignored() {
    let flow = Flow::normal().await;
    let sid = flow.start(USER_ID).await;
    let valid = flow.post("/api/session", json!({"sid":sid,"initData":init_data(TOKEN,USER_ID,None),"env":{"ua":"測".repeat(201),"dpr":2.5,"touch":true,"bridge":{"proxy":true}}}), CLIENT_IP).await;
    assert_eq!(valid.0, StatusCode::OK);
    let read_env = |sid: &str| -> Option<Value> {
        use rusqlite::OptionalExtension;
        let sql = rusqlite::Connection::open(&flow.db_path).unwrap();
        sql.query_row("SELECT env FROM session_meta WHERE sid=?", [sid], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .unwrap()
        .map(|text| serde_json::from_str(&text).unwrap())
    };
    let attestation = read_env(&sid).unwrap();
    assert_eq!(attestation["ua"], "測".repeat(200));
    assert_eq!(attestation["dpr"], 2.5);
    assert_eq!(attestation["touch"], true);
    assert_eq!(
        attestation["bridge"],
        json!({"proxy":true,"external_notify":false,"webkit":false})
    );

    for (user_id, env) in [
        (43, json!({"touch":"invalid"})),
        (44, Value::Array(vec![Value::Null; 10])),
        (45, json!({"bridge":[true,false,true]})),
        (46, json!({"bridge":{"proxy":null}})),
    ] {
        let other = flow.start(user_id).await;
        let malformed = flow
            .post(
                "/api/session",
                json!({"sid":other,"initData":init_data(TOKEN,user_id,None),"env":env}),
                CLIENT_IP,
            )
            .await;
        assert_eq!(malformed.0, StatusCode::OK);
        assert_eq!(read_env(&other), None);
    }
}

#[tokio::test]
async fn serves_static_files_and_cap_assets_with_legacy_security_and_cache_headers() {
    let flow = Flow::normal().await;
    for (path, mime, cache) in [
        ("/", "text/plain", "no-store"),
        ("/v?sid=example", "text/html", "no-store"),
        ("/help", "text/html", "no-cache"),
        ("/static/verify.js", "javascript", "no-cache"),
        ("/static/verify.css", "text/css", "no-cache"),
        ("/cap-assets/widget.js", "text/javascript", "public, max-age=3600"),
    ] {
        let response = flow.request(Method::GET, path, Body::empty(), None).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let headers = response.headers();
        assert!(headers["content-type"].to_str().unwrap().contains(mime));
        assert_eq!(headers["cache-control"], cache);
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers["referrer-policy"], "no-referrer");
        assert_eq!(
            headers["permissions-policy"],
            "camera=(), microphone=(), geolocation=()"
        );
        assert!(!to_bytes(response.into_body(), 1024 * 1024).await.unwrap().is_empty());
    }
    let js = flow
        .request(Method::GET, "/static/verify.js", Body::empty(), None)
        .await;
    let etag = js.headers()["etag"].clone();
    let modified = js.headers()["last-modified"].clone();
    assert_eq!(js.headers()["accept-ranges"], "bytes");
    let full = to_bytes(js.into_body(), 1024 * 1024).await.unwrap();
    for (header, value, status) in [
        ("if-none-match", etag, StatusCode::NOT_MODIFIED),
        ("if-modified-since", modified, StatusCode::NOT_MODIFIED),
        (
            "if-match",
            "\"other\"".parse().unwrap(),
            StatusCode::PRECONDITION_FAILED,
        ),
        ("range", "bytes=1-3".parse().unwrap(), StatusCode::PARTIAL_CONTENT),
        (
            "range",
            "bytes=9999999-".parse().unwrap(),
            StatusCode::RANGE_NOT_SATISFIABLE,
        ),
    ] {
        let request = Request::builder()
            .uri("/static/verify.js")
            .header(header, value)
            .body(Body::empty())
            .unwrap();
        let response = flow.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status, "{header}");
        assert_eq!(response.headers()["cache-control"], "no-cache");
        match status {
            StatusCode::PARTIAL_CONTENT => {
                assert_eq!(response.headers()["content-range"], format!("bytes 1-3/{}", full.len()));
                assert_eq!(to_bytes(response.into_body(), 3).await.unwrap(), &full[1..4]);
            }
            StatusCode::RANGE_NOT_SATISFIABLE => {
                assert_eq!(response.headers()["content-range"], format!("bytes */{}", full.len()));
            }
            _ => assert!(to_bytes(response.into_body(), 0).await.unwrap().is_empty()),
        }
    }
    let unknown = flow
        .request(Method::GET, "/cap-assets/unknown.js", Body::empty(), None)
        .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    assert_eq!(unknown.headers()["cache-control"], "no-store");
    let no_route = flow.request(Method::GET, "/missing", Body::empty(), None).await;
    assert_eq!(no_route.status(), StatusCode::NOT_FOUND);
    assert_eq!(to_bytes(no_route.into_body(), 512).await.unwrap(), "404: Not Found");
    let wrong_method = flow.request(Method::GET, "/api/session", Body::empty(), None).await;
    assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(wrong_method.headers()["allow"], "POST");
    assert_eq!(
        flow.request(Method::GET, "/static/help.html", Body::empty(), None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn malformed_requests_do_not_consume_ip_or_global_quota() {
    let flow = Flow::normal().await;
    let sid = flow.start(USER_ID).await;
    let pt = flow.open(&sid, USER_ID, None, IPV6).await;
    let challenge_path = format!("/cap/{pt}/challenge");
    let redeem_path = format!("/cap/{pt}/redeem");
    let oversized = flow
        .request(
            Method::POST,
            "/api/session",
            Body::from(vec![b' '; 256 * 1024]),
            Some(IPV6),
        )
        .await;
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let invalid_cases = [
        ("/api/session", json!([1]), StatusCode::BAD_REQUEST, "bad_json"),
        (
            "/api/complete",
            json!({"pt":pt, "token":[]}),
            StatusCode::BAD_REQUEST,
            "token",
        ),
        ("/api/state", json!({"pt":"too-short"}), StatusCode::FORBIDDEN, "token"),
        (
            "/api/review",
            json!({"pt":"!".repeat(32)}),
            StatusCode::FORBIDDEN,
            "token",
        ),
        (&challenge_path, json!([]), StatusCode::BAD_REQUEST, "bad_json"),
        (&redeem_path, json!({"token":false}), StatusCode::FORBIDDEN, "unbound"),
        (
            &redeem_path,
            json!({"token":"test-challenge","solutions":{}}),
            StatusCode::BAD_REQUEST,
            "bad_json",
        ),
    ];
    // This exceeds each configured rate ceiling without advancing the limiter clock.
    tokio::time::pause();
    for (path, body, expected_status, code) in invalid_cases {
        for _ in 0..301 {
            let (status, reply) = flow.post(path, body.clone(), IPV6).await;
            assert_eq!(status, expected_status, "{path}: {reply}");
            assert_eq!(reply["error"], code, "{path}");
        }
    }
    tokio::time::resume();
    assert!(flow.cap_requests("/test-site/challenge").await.is_empty());
    assert!(flow.cap_requests("/test-site/redeem").await.is_empty());
    assert_eq!(flow.post("/api/session", json!({}), CLIENT_IP).await.1["error"], "sid");
    let (status, reply) = flow.post("/api/session", json!({"sid":sid,"initData":42}), IPV6).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(reply["error"], "auth");

    let same_bucket = "2001:db8:1:2::6";
    let new_pt = flow.open(&sid, USER_ID, None, same_bucket).await;
    assert_eq!(
        flow.post("/api/state", json!({"pt":new_pt}), same_bucket).await.0,
        StatusCode::OK
    );
    let response = flow
        .request(
            Method::POST,
            &format!("/cap/{new_pt}/challenge"),
            Body::empty(),
            Some(same_bucket),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    let challenge: Value = serde_json::from_slice(&bytes).unwrap();
    let (status, proof) = flow
        .redeem(&new_pt, challenge["token"].as_str().unwrap(), same_bucket)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        flow.complete(&new_pt, proof["token"].as_str().unwrap(), same_bucket)
            .await
            .1["status"],
        "passed"
    );

    let review_sid = flow.start(USER_ID + 1).await;
    let review_pt = flow.open(&review_sid, USER_ID + 1, None, same_bucket).await;
    assert_eq!(
        flow.post("/api/review", json!({"pt":review_pt}), same_bucket).await.1["status"],
        "review"
    );
}

#[tokio::test]
async fn ipv6_rate_uses_a_56_without_changing_64_bit_farm_buckets() {
    let flow = Flow::normal().await;
    let sid = flow.start(USER_ID).await;
    let first = "2001:db8:1:100::5";
    let same_56 = "2001:db8:1:1f0::6";
    let other_56 = "2001:db8:1:200::7";
    let pt = flow.open(&sid, USER_ID, None, first).await;
    for _ in 0..30 {
        assert_eq!(flow.post("/api/state", json!({"pt":pt}), first).await.0, StatusCode::OK);
    }
    let (status, body) = flow.post("/api/state", json!({"pt":pt}), same_56).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"], "rate");
    assert_eq!(
        flow.post("/api/state", json!({"pt":pt}), other_56).await.0,
        StatusCode::OK
    );
    assert_eq!(
        flow.evidence(&sid),
        [("open".to_owned(), "2001:db8:1:100::/64".to_owned())]
    );
}

#[tokio::test]
async fn complete_rate_follows_the_session_across_ips_and_page_token_rotation() {
    let flow = Flow::normal().await;
    let sid = flow.start(USER_ID).await;
    let pt = flow.open(&sid, USER_ID, None, CLIENT_IP).await;
    for index in 1..=20 {
        let ip = format!("198.51.100.{index}");
        let (status, reply) = flow.complete(&pt, "test-proof-without-binding", &ip).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(reply["error"], "unbound");
    }
    let mut next = flow.complete(&pt, "test-proof-without-binding", "198.51.100.21").await;
    assert_eq!(next.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(next.1["error"], "rate");

    let rotated_pt = flow.open(&sid, USER_ID, None, "198.51.100.22").await;
    assert_ne!(rotated_pt, pt);
    let proof = flow.solve(&rotated_pt, "198.51.100.22").await;
    next = flow.complete(&rotated_pt, &proof, "198.51.100.22").await;
    assert_eq!(next.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(next.1["error"], "rate");
    assert!(flow.cap_requests("/test-site/siteverify").await.is_empty());
    assert_eq!(
        flow.db.bound_sid(&digest(&proof), "token").await.unwrap().as_deref(),
        Some(sid.as_str())
    );

    let other_sid = flow.start(USER_ID + 1).await;
    let other_pt = flow.open(&other_sid, USER_ID + 1, None, "198.51.100.22").await;
    // The throttled first session must leave this IP's full 20-request quota.
    for _ in 0..19 {
        let (status, reply) = flow
            .complete(&other_pt, "test-proof-without-binding", "198.51.100.22")
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(reply["error"], "unbound");
    }
    let other_proof = flow.solve(&other_pt, "198.51.100.22").await;
    assert_eq!(
        flow.complete(&other_pt, &other_proof, "198.51.100.22").await.1["status"],
        "passed"
    );
}
