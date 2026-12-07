#![cfg(feature = "lab")]
//! Smoke tests of the `zeta-gate-lab` binary: the real process, its `/lab/*` endpoints and the
//! real gate routes behind them, with wiremock standing in for capd.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::StatusCode;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LAB: &str = env!("CARGO_BIN_EXE_zeta-gate-lab");
const ADMIN_KEY: &str = "test-admin-key";
const SITE: &str = "test-site";
const STARTUP: Duration = Duration::from_secs(60);

fn lab_command(cap_url: &str, temp: &Path) -> Command {
    let mut command = Command::new(LAB);
    command
        .env_remove("BOT_TOKEN")
        .env("CAP_ADMIN_KEY", ADMIN_KEY)
        .env("CAP_INTERNAL_URL", cap_url)
        .env("RUST_LOG", "zeta_gate=info,zeta_gate_lab=info")
        // Keep the lab database inside the test's own temporary directory.
        .env("TMPDIR", temp)
        .env("TMP", temp)
        .env("TEMP", temp)
        .stdin(Stdio::null());
    command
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
            json!({"siteKey": SITE, "secretKey": "test-secret"}),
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
    for (route, kind) in [("/test-site/challenge", "challenge"), ("/test-site/redeem", "redeem")] {
        let count = AtomicUsize::new(0);
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(move |_: &wiremock::Request| {
                let number = count.fetch_add(1, Ordering::Relaxed);
                let body = if kind == "challenge" {
                    json!({"token": format!("test-challenge-{number}"), "challenges": [], "expires": 0})
                } else {
                    json!({"success": true, "token": format!("test-site:{number}:proof"), "expires": 0})
                };
                ResponseTemplate::new(200).set_body_json(body)
            })
            .mount(server)
            .await;
    }
}

async fn cap_server(verdict: Value) -> MockServer {
    let server = MockServer::start().await;
    mock_cap(&server, verdict).await;
    server
}

async fn cap_bodies(server: &MockServer, verb: &str, route: &str) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.method.as_str() == verb && request.url.path() == route)
        // Bodiless requests such as logout read as null.
        .map(|request| serde_json::from_slice(&request.body).unwrap_or(Value::Null))
        .collect()
}

fn automated_verdict() -> Value {
    json!({"success": true, "riskFlags": ["bh_untrusted_activation"], "behavior": {"verdict": "automated"}})
}

/// A running lab process, killed when dropped so that no child outlives a failed test.
struct Lab {
    child: Child,
    port: u16,
    http: reqwest::Client,
    stderr: Arc<Mutex<String>>,
    temp: TempDir,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Lab {
    fn start(cap: &MockServer, args: &[&str]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let mut child = lab_command(&cap.uri(), temp.path())
            .args(["--port", "0"])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = Arc::new(Mutex::new(String::new()));
        let mut pipe = child.stderr.take().unwrap();
        let sink = stderr.clone();
        std::thread::spawn(move || {
            let mut chunk = [0; 4096];
            while let Ok(read @ 1..) = pipe.read(&mut chunk) {
                sink.lock().unwrap().push_str(&String::from_utf8_lossy(&chunk[..read]));
            }
        });
        let (lines, ready) = mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = lines.send(line);
            }
        });
        let mut lab = Self {
            child,
            port: 0,
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            stderr,
            temp,
        };
        let line = ready
            .recv_timeout(STARTUP)
            .unwrap_or_else(|error| panic!("lab did not report readiness ({error}):\n{}", lab.logs()));
        lab.port = line
            .strip_prefix("LAB_READY port=")
            .and_then(|port| port.parse().ok())
            .unwrap_or_else(|| panic!("unexpected first stdout line {line:?}:\n{}", lab.logs()));
        lab
    }

    fn logs(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    async fn parse(response: reqwest::Response) -> (StatusCode, Value) {
        let status = response.status();
        let text = response.text().await.unwrap();
        let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, body)
    }

    async fn post_raw(&self, path: &str, body: &str) -> (StatusCode, Value) {
        let response = self
            .http
            .post(self.url(path))
            .header("content-type", "application/json")
            .body(body.to_owned())
            .send()
            .await
            .unwrap();
        Self::parse(response).await
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.post_raw(path, &body.to_string()).await
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        Self::parse(self.http.get(self.url(path)).send().await.unwrap()).await
    }

    async fn mint(&self, body: Value) -> Value {
        let (status, minted) = self.post("/lab/session", body).await;
        assert_eq!(status, StatusCode::OK, "{minted}\n{}", self.logs());
        minted
    }

    async fn result(&self, sid: &str) -> Value {
        let (status, result) = self.get(&format!("/lab/result?sid={sid}")).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        result
    }

    /// Open the page with the minted initData, solve through the same-origin Cap proxy and complete.
    async fn verify(&self, minted: &Value) -> Value {
        let (status, page) = self
            .post(
                "/api/session",
                json!({"sid": minted["sid"], "initData": minted["initData"]}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{page}\n{}", self.logs());
        let pt = page["pt"].as_str().unwrap();
        assert_eq!(page["chatTitle"], "攻擊實驗群");
        let (status, challenge) = self.post(&format!("/cap/{pt}/challenge"), json!({})).await;
        assert_eq!(status, StatusCode::OK, "{challenge}");
        let (status, redeem) = self
            .post(
                &format!("/cap/{pt}/redeem"),
                json!({"token": challenge["token"], "solutions": []}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{redeem}");
        let (status, completed) = self
            .post("/api/complete", json!({"pt": pt, "token": redeem["token"]}))
            .await;
        assert_eq!(status, StatusCode::OK, "{completed}\n{}", self.logs());
        completed
    }

    /// Call `/api/session` for one pending session and return every HTTP status in order.
    async fn page_opens(&self, minted: &Value, count: usize) -> Vec<StatusCode> {
        let mut statuses = Vec::with_capacity(count);
        for _ in 0..count {
            let body = json!({"sid": minted["sid"], "initData": minted["initData"]});
            statuses.push(self.post("/api/session", body).await.0);
        }
        statuses
    }
}

fn fields(init_data: &str) -> HashMap<String, String> {
    form_urlencoded::parse(init_data.as_bytes()).into_owned().collect()
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

#[test]
fn refuses_to_start_when_bot_token_is_set() {
    for token in ["123456:example-token", ""] {
        let temp = tempfile::tempdir().unwrap();
        let output = lab_command("http://127.0.0.1:9", temp.path())
            .env("BOT_TOKEN", token)
            .args(["--port", "0", "--open"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{stderr}");
        assert!(stderr.contains("BOT_TOKEN is set"), "{stderr}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("LAB_READY"));
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0, "nothing is created");
    }
}

#[test]
fn reports_usage_and_missing_configuration() {
    let temp = tempfile::tempdir().unwrap();
    let help = lab_command("http://127.0.0.1:9", temp.path())
        .arg("--help")
        .output()
        .unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).starts_with("Usage: zeta-gate-lab"));

    for args in [&["--bogus"][..], &["--port", "65536"], &["--open=yes"], &["--key-name"]] {
        let output = lab_command("http://127.0.0.1:9", temp.path())
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains("Usage:"), "{stderr}");
    }

    let output = lab_command("http://127.0.0.1:9", temp.path())
        .env_remove("CAP_ADMIN_KEY")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("CAP_ADMIN_KEY is required"), "{stderr}");
}

#[tokio::test]
async fn exits_without_leftovers_when_capd_rejects_the_admin_key() {
    let cap = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&cap)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"success": false})))
        .mount(&cap)
        .await;
    let temp = tempfile::tempdir().unwrap();
    let output = lab_command(&cap.uri(), temp.path())
        .args(["--port", "0", "--open"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("capd login failed (401 Unauthorized)"), "{stderr}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("LAB_READY"));
    assert_eq!(
        std::fs::read_dir(temp.path()).unwrap().count(),
        0,
        "no lab directory is left"
    );
}

#[tokio::test]
async fn production_mode_mints_sessions_the_real_gate_accepts() {
    let cap = cap_server(json!({"success": true})).await;
    let lab = Lab::start(&cap, &[]);

    // The lab key is created with the production key config and the lab origin.
    let created = cap_bodies(&cap, "POST", "/server/keys").await;
    assert_eq!(created.len(), 1);
    assert_eq!(created[0]["name"], "attack-lab-prod");
    assert_eq!(created[0]["corsOrigins"], json!([lab.url("")]));
    assert_eq!(cap_bodies(&cap, "PUT", "/server/keys/test-site/config").await.len(), 1);

    // An empty body falls back to a random user and the android platform.
    let (status, minted) = lab.post_raw("/lab/session", "").await;
    assert_eq!(status, StatusCode::OK, "{minted}");
    let random_user = minted["user_id"].as_i64().unwrap();
    assert!((10_000_000..110_000_000).contains(&random_user), "{random_user}");
    assert!(minted["url"].as_str().unwrap().contains("&tgWebAppPlatform=android&"));

    let minted = lab.mint(json!({"user_id": 4242, "platform": "tdesktop"})).await;
    let sid = minted["sid"].as_str().unwrap();
    let init_data = minted["initData"].as_str().unwrap();
    assert_eq!(sid.len(), 24);
    assert_eq!(minted["user_id"], 4242);
    let encoded: String = form_urlencoded::byte_serialize(init_data.as_bytes()).collect();
    assert_eq!(
        minted["url"],
        format!(
            "{}#tgWebAppData={encoded}&tgWebAppVersion=9.6&tgWebAppPlatform=tdesktop&tgWebAppThemeParams=%7B%7D",
            lab.url(&format!("/v?sid={sid}"))
        )
    );
    let signed = fields(init_data);
    let user: Value = serde_json::from_str(&signed["user"]).unwrap();
    assert_eq!(user, json!({"id": 4242, "first_name": "lab4242"}));
    assert!((unix_now() - signed["auth_date"].parse::<i64>().unwrap()).abs() < 60);
    assert!(signed["query_id"].starts_with("AA") && signed["query_id"].len() == 14);
    assert_eq!(signed["hash"].len(), 64);
    assert_eq!(
        lab.result(sid).await,
        json!({"status": "pending", "reason": null, "flags": [], "attempts": 0, "challenges": 0})
    );

    // The launch URL serves the real verification page (the fragment never leaves the browser).
    let page = lab.http.get(minted["url"].as_str().unwrap()).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    assert!(
        page.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );

    // The lab database lives in its own directory under the temp dir the lab was given.
    let dirs: Vec<_> = std::fs::read_dir(lab.temp.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    let name = dirs[0].file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("zeta-gate-lab-"), "{name}");
    assert!(dirs[0].join("lab.db").is_file());

    // The real gate accepts the minted initData and passes a clean Cap verdict.
    assert_eq!(lab.verify(&minted).await, json!({"status": "passed"}));
    assert_eq!(
        lab.result(sid).await,
        json!({"status": "passed", "reason": "cap_ok", "flags": [], "attempts": 1, "challenges": 1})
    );

    // The per-IP farm rule still applies: a fifth account on one IP within an hour goes to review.
    for user_id in 5001..=5003 {
        let minted = lab.mint(json!({"user_id": user_id})).await;
        assert_eq!(lab.verify(&minted).await["status"], "passed");
    }
    let fifth = lab.mint(json!({"user_id": "5004"})).await;
    assert_eq!(fifth["user_id"], 5004);
    assert_eq!(lab.verify(&fifth).await["status"], "review");
    let result = lab.result(fifth["sid"].as_str().unwrap()).await;
    assert_eq!(
        (&result["status"], &result["reason"]),
        (&json!("review"), &json!("ip_users:5"))
    );

    // And so do the gate's per-IP rate limits.
    let statuses = lab.page_opens(&lab.mint(json!({})).await, 21).await;
    assert_eq!(statuses[0], StatusCode::OK);
    assert_eq!(statuses.last(), Some(&StatusCode::TOO_MANY_REQUESTS));
    assert!(
        statuses
            .windows(2)
            .all(|pair| pair != [StatusCode::TOO_MANY_REQUESTS, StatusCode::OK])
    );

    for (body, message) in [
        ("[1]", "body must be a JSON object"),
        ("{", "body must be a JSON object"),
        (r#"{"user_id": -5}"#, "user_id must be a positive integer"),
        (r#"{"user_id": "abc"}"#, "user_id must be a positive integer"),
        (
            r#"{"platform": 5}"#,
            "platform must be a string of at most 64 characters",
        ),
    ] {
        assert_eq!(
            lab.post_raw("/lab/session", body).await,
            (StatusCode::BAD_REQUEST, json!({"error": message})),
            "{body}"
        );
    }
    for path in ["/lab/result?sid=missing", "/lab/result"] {
        assert_eq!(
            lab.get(path).await,
            (StatusCode::NOT_FOUND, json!({"error": "no such session"}))
        );
    }
}

#[tokio::test]
async fn open_mode_lifts_our_limits_and_raises_the_capd_limit() {
    let cap = cap_server(json!({"success": true})).await;
    let lab = Lab::start(&cap, &["--open"]);

    let created = cap_bodies(&cap, "POST", "/server/keys").await;
    assert_eq!(created[0]["name"], "attack-lab-open");
    // The second key config is the bootstrap config plus a high per-IP limit, field for field.
    let configs = cap_bodies(&cap, "PUT", "/server/keys/test-site/config").await;
    assert_eq!(configs.len(), 2, "{configs:?}");
    let mut expected = configs[0].clone();
    expected["ratelimitMax"] = json!(10_000);
    expected["ratelimitDuration"] = json!(5_000);
    assert_eq!(configs[1], expected);
    assert_eq!(cap_bodies(&cap, "POST", "/server/logout").await.len(), 2);

    // No farm rule: six accounts from one IP all pass.
    for user_id in 6001..=6006 {
        let minted = lab.mint(json!({"user_id": user_id})).await;
        assert_eq!(lab.verify(&minted).await, json!({"status": "passed"}), "{user_id}");
    }
    // No per-IP rate limit on page opens.
    let statuses = lab.page_opens(&lab.mint(json!({})).await, 30).await;
    assert!(statuses.iter().all(|status| *status == StatusCode::OK), "{statuses:?}");
}

#[tokio::test]
async fn legacy_markers_pass_what_the_current_markers_fail() {
    let cap = cap_server(automated_verdict()).await;
    let markers = json!(["bh_untrusted_activation", "behavior:automated"]);

    let current = Lab::start(&cap, &[]);
    let minted = current.mint(json!({"platform": "tdesktop"})).await;
    assert_eq!(current.verify(&minted).await["status"], "failed");
    let result = current.result(minted["sid"].as_str().unwrap()).await;
    assert_eq!(result["status"], "failed");
    assert_eq!(result["reason"], "risk:bh_untrusted_activation,behavior:automated");
    assert_eq!(result["flags"], markers);
    drop(current);

    let legacy = Lab::start(&cap, &["--legacy-markers", "--key-name=lab-legacy-test"]);
    let minted = legacy.mint(json!({"platform": "tdesktop"})).await;
    assert_eq!(legacy.verify(&minted).await, json!({"status": "passed"}));
    let result = legacy.result(minted["sid"].as_str().unwrap()).await;
    assert_eq!(result["reason"], "cap_ok");
    assert_eq!(result["flags"], markers);
    let names: Vec<_> = cap_bodies(&cap, "POST", "/server/keys")
        .await
        .into_iter()
        .map(|key| key["name"].clone())
        .collect();
    assert_eq!(names, [json!("attack-lab-prod"), json!("lab-legacy-test")]);
}
