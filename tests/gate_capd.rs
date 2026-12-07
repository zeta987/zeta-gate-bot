use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use wiremock::matchers::{body_bytes, body_json, header, header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeta_gate::gate::capd::{CapClient, CapConfig, CapError};

const SITE_KEY: &str = "sk1";
const ADMIN: &str = "example-admin-key";
const EXISTING_SECRET: &str = "example-existing-secret";
const NEW_SECRET: &str = "example-new-secret";

fn client(server: &MockServer) -> CapClient {
    CapClient::new(
        reqwest::Client::new(),
        CapConfig {
            base_url: server.uri(),
            admin_key: ADMIN.into(),
            key_name: "zeta-gate".into(),
            public_origin: "https://gate.example.com".into(),
            hashwx_difficulty: 1_000_000,
            block_agents: "identified".into(),
            behavior: "report".into(),
            detect_automated_interactions: true,
        },
    )
    .unwrap()
}

fn desired_config() -> Value {
    json!({
        "name": "zeta-gate", "protocol": "hashwx", "hashwxDifficulty": 1_000_000,
        "instrumentation": true, "blockAutomatedBrowsers": true, "detectAutomatedInteractions": true,
        "blockAutomatedInteractions": false, "behavior": "report", "blockAgents": "identified",
        "allowVerifiedAgents": false, "corsOrigins": ["https://gate.example.com"]
    })
}

async fn mock_bootstrap(server: &MockServer, keys: Value, config_status: u16) {
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .and(body_json(json!({"admin_key": ADMIN})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"success":true,"session_token":"t","hashed_token":"h"})),
        )
        .expect(1)
        .mount(server)
        .await;
    let auth = format!("Bearer {}", STANDARD.encode(br#"{"token":"t","hash":"h"}"#));
    for (name, desired) in [
        ("headers", json!({"ipHeader": "X-Gate-Client-IP"})),
        ("assets", json!({"enabled":true,"widget":"0.1.65","wasm":"0.0.8"})),
        ("analytics", json!({"retentionDays":30,"anonymizeDays":7})),
    ] {
        Mock::given(method("PUT"))
            .and(path(format!("/server/settings/{name}")))
            .and(header("authorization", &auth))
            .and(body_json(desired))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/server/keys"))
        .and(header("authorization", &auth))
        .respond_with(ResponseTemplate::new(200).set_body_json(keys))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/server/keys/sk1/config"))
        .and(header("authorization", &auth))
        .and(body_json(desired_config()))
        .respond_with(ResponseTemplate::new(config_status))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/server/logout"))
        .and(header("authorization", &auth))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(server)
        .await;
}

async fn mock_existing_key(server: &MockServer, secret_status: u16, config_status: u16) {
    mock_bootstrap(server, json!([{"siteKey":SITE_KEY,"name":"zeta-gate"}]), config_status).await;
    let response = if secret_status == 409 {
        ResponseTemplate::new(409)
    } else {
        ResponseTemplate::new(secret_status).set_body_json(json!({"secretKey": EXISTING_SECRET}))
    };
    Mock::given(method("GET"))
        .and(path("/server/keys/sk1/secret"))
        .respond_with(response)
        .expect(1)
        .mount(server)
        .await;
}

async fn mock_verify(server: &MockServer, secret: &str, body: Value) {
    Mock::given(method("POST"))
        .and(path("/sk1/siteverify"))
        .and(body_json(json!({"secret":secret,"response":"example-proof"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn bootstrap_reuses_existing_credentials_and_applies_settings() {
    let server = MockServer::start().await;
    mock_existing_key(&server, 200, 200).await;
    mock_verify(
        &server,
        EXISTING_SECRET,
        json!({"success":true,"riskFlags":["behavior:suspicious"]}),
    )
    .await;
    Mock::given(path("/server/keys/sk1/rotate-secret"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let client = client(&server);
    assert!(!client.ready().await);
    assert!(matches!(
        client.siteverify("example-proof").await,
        Err(CapError::NotReady)
    ));
    client.bootstrap().await.unwrap();
    assert!(client.ready().await);
    assert_eq!(client.site_key().await.as_deref(), Some(SITE_KEY));
    assert_eq!(client.siteverify("example-proof").await.unwrap()["success"], true);
}

#[tokio::test]
async fn bootstrap_rotates_an_unreadable_secret_and_uses_the_replacement() {
    let server = MockServer::start().await;
    mock_existing_key(&server, 409, 200).await;
    Mock::given(method("POST"))
        .and(path("/server/keys/sk1/rotate-secret"))
        .and(header_exists("authorization"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"secretKey":NEW_SECRET})))
        .expect(1)
        .mount(&server)
        .await;
    mock_verify(&server, NEW_SECRET, json!(["unexpected JSON shape"])).await;
    let client = client(&server);
    client.bootstrap().await.unwrap();
    assert_eq!(
        client.siteverify("example-proof").await.unwrap(),
        json!({"success":false,"error":"bad response 200"})
    );
    Mock::given(method("POST"))
        .and(path("/sk1/siteverify"))
        .and(body_json(
            json!({"secret":NEW_SECRET,"response":"malformed-response-example"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(NEW_SECRET, "application/json"))
        .expect(1)
        .mount(&server)
        .await;
    let error = client.siteverify("malformed-response-example").await.unwrap_err();
    assert!(matches!(error, CapError::Malformed("siteverify")));
    assert!(!format!("{error:?}").contains(NEW_SECRET));
}

#[tokio::test]
async fn bootstrap_creates_a_missing_site_key() {
    let server = MockServer::start().await;
    mock_bootstrap(&server, json!([{"siteKey":"unrelated","name":"another-site"}]), 200).await;
    Mock::given(method("POST"))
        .and(path("/server/keys"))
        .and(header_exists("authorization"))
        .and(body_json(desired_config()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"siteKey":SITE_KEY,"secretKey":NEW_SECRET})))
        .expect(1)
        .mount(&server)
        .await;
    let client = client(&server);
    client.bootstrap().await.unwrap();
    assert!(client.ready().await);
}

#[tokio::test]
async fn config_failure_logs_out_and_leaves_the_client_unready() {
    let server = MockServer::start().await;
    mock_existing_key(&server, 200, 500).await;
    let client = client(&server);
    assert!(client.bootstrap().await.is_err());
    assert!(!client.ready().await);
}

#[tokio::test]
async fn proxy_passes_allowed_headers_body_status_and_trusted_client_ip() {
    let server = MockServer::start().await;
    mock_existing_key(&server, 200, 200).await;
    let client = client(&server);
    client.bootstrap().await.unwrap();
    let mut incoming = HeaderMap::new();
    for (key, value) in [
        ("user-agent", "test-agent"),
        ("signature-agent", "test-signal"),
        ("cookie", "private-cookie"),
        ("x-gate-client-ip", "192.0.2.8"),
    ] {
        incoming.insert(key, value.parse().unwrap());
    }
    for action in ["challenge", "redeem"] {
        let bytes = b"opaque request";
        let expected_content_type = if action == "redeem" {
            incoming.insert("content-type", "application/json".parse().unwrap());
            "application/json"
        } else {
            "application/octet-stream"
        };
        Mock::given(method("POST"))
            .and(path(format!("/sk1/{action}")))
            .and(header("user-agent", "test-agent"))
            .and(header("signature-agent", "test-signal"))
            .and(header("x-gate-client-ip", "2001:db8:1:2::5"))
            .and(header("content-type", expected_content_type))
            .and(body_bytes(bytes))
            .and(|req: &wiremock::Request| !req.headers.contains_key("cookie"))
            .respond_with(ResponseTemplate::new(418).set_body_raw("opaque response", "text/plain"))
            .expect(1)
            .mount(&server)
            .await;
        let result = client
            .forward(action, Bytes::from_static(bytes), &incoming, "2001:db8:1:2::5")
            .await
            .unwrap();
        assert_eq!(result.status, StatusCode::IM_A_TEAPOT);
        assert_eq!(result.content_type, "text/plain");
        assert_eq!(result.body.as_ref(), b"opaque response");
    }
    assert!(matches!(
        client.forward("siteverify", Bytes::new(), &incoming, "192.0.2.8").await,
        Err(CapError::InvalidAction)
    ));
}

#[tokio::test]
async fn caches_only_successful_allowlisted_assets() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/assets/widget.js"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("widget bytes", "text/javascript"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/assets/hashwx.wasm"))
        .respond_with(ResponseTemplate::new(503))
        .expect(2)
        .mount(&server)
        .await;
    let client = client(&server);
    for _ in 0..2 {
        let widget = client.asset("widget.js").await.unwrap();
        assert_eq!(widget.status, StatusCode::OK);
        assert_eq!(widget.content_type, "text/javascript");
        assert_eq!(widget.body.as_ref(), b"widget bytes");
        let wasm = client.asset("hashwx.wasm").await.unwrap();
        assert_eq!(wasm.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(wasm.content_type, "application/octet-stream");
    }
    let disallowed = client.asset("unlisted.js").await.unwrap();
    assert_eq!(disallowed.status, StatusCode::NOT_FOUND);
    assert_eq!(disallowed.body.as_ref(), b"not found");
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}
