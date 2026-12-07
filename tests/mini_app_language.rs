use std::collections::{BTreeMap, BTreeSet};

use regex::Regex;
use serde_json::Value;

const I18N_JSON: &str = include_str!("../static/i18n.json");
const VERIFY_JS: &str = include_str!("../static/verify.js");
const VERIFY_HTML: &str = include_str!("../static/verify.html");
const HELP_HTML: &str = include_str!("../static/help.html");

const EXPECTED_LOCALES: [&str; 5] = ["zh-TW", "zh-CN", "en", "ja", "ru"];

fn is_cjk_or_fullwidth(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x3000..=0x303F   // CJK Symbols and Punctuation
        | 0x3040..=0x309F // Hiragana
        | 0x30A0..=0x30FF // Katakana
        | 0x31F0..=0x31FF // Katakana Phonetic Extensions
        | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0xFF00..=0xFFEF // Halfwidth and Fullwidth Forms
        | 0x20000..=0x2A6DF // CJK Unified Ideographs Extension B
        | 0x2A700..=0x2B73F // CJK Unified Ideographs Extension C
        | 0x2B740..=0x2B81F // CJK Unified Ideographs Extension D
        | 0x2B820..=0x2CEAF // CJK Unified Ideographs Extension E
        | 0x2CEB0..=0x2EBEF // CJK Unified Ideographs Extension F
        | 0x2F800..=0x2FA1F // CJK Compatibility Ideographs Supplement
        | 0x30000..=0x3134F // CJK Unified Ideographs Extension G
        | 0x31350..=0x323AF // CJK Unified Ideographs Extension H & I
    )
}

fn extract_placeholders(value: &str) -> BTreeSet<String> {
    let re = Regex::new(r"\{([a-zA-Z0-9_]+)\}").expect("valid placeholder regex");
    re.captures_iter(value).map(|cap| cap[1].to_owned()).collect()
}

#[test]
fn i18n_catalog_has_exact_locales_complete_keys_non_empty_values_and_placeholder_parity() {
    let parsed: Value = serde_json::from_str(I18N_JSON).expect("static/i18n.json must be valid JSON");
    let root = parsed.as_object().expect("static/i18n.json root must be a JSON object");

    let actual_locales: BTreeSet<&str> = root.keys().map(String::as_str).collect();
    let expected_locales: BTreeSet<&str> = EXPECTED_LOCALES.into_iter().collect();
    assert_eq!(
        actual_locales, expected_locales,
        "static/i18n.json must contain exactly the 5 supported locales"
    );

    let mut catalogs: BTreeMap<&str, BTreeMap<&str, &str>> = BTreeMap::new();
    for locale in EXPECTED_LOCALES {
        let entries = root
            .get(locale)
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("locale {locale} must map to a JSON object"));
        let mut table = BTreeMap::new();
        for (key, value) in entries {
            let text = value
                .as_str()
                .unwrap_or_else(|| panic!("{locale}.{key} must be a JSON string"));
            assert!(
                !text.trim().is_empty(),
                "{locale}.{key} must not be empty or whitespace-only"
            );
            table.insert(key.as_str(), text);
        }
        catalogs.insert(locale, table);
    }

    let baseline = &catalogs["zh-TW"];
    assert!(!baseline.is_empty(), "zh-TW catalog must not be empty");
    let baseline_keys: BTreeSet<&str> = baseline.keys().copied().collect();

    for locale in EXPECTED_LOCALES {
        let table = &catalogs[locale];
        let keys: BTreeSet<&str> = table.keys().copied().collect();
        assert_eq!(keys, baseline_keys, "locale {locale} key set does not match zh-TW");
        for (&key, &base_text) in baseline {
            let expected_ph = extract_placeholders(base_text);
            let actual_ph = extract_placeholders(table[key]);
            assert_eq!(
                actual_ph, expected_ph,
                "placeholder mismatch for {locale}.{key}: expected {expected_ph:?}, got {actual_ph:?}"
            );
        }
    }
}

#[test]
fn mini_app_static_sources_contain_no_cjk_characters_and_no_inner_html() {
    for (name, content) in [
        ("static/verify.js", VERIFY_JS),
        ("static/verify.html", VERIFY_HTML),
        ("static/help.html", HELP_HTML),
    ] {
        let offending: Vec<(usize, char)> = content
            .char_indices()
            .filter(|&(_, ch)| is_cjk_or_fullwidth(ch))
            .collect();
        assert!(
            offending.is_empty(),
            "{name} must not contain CJK/fullwidth characters, found: {offending:?}"
        );
        assert!(
            !content.to_ascii_lowercase().contains("innerhtml"),
            "{name} must not use innerHTML"
        );
    }
}

#[test]
fn mini_app_static_key_references_match_i18n_catalog_bijectively() {
    let parsed: Value = serde_json::from_str(I18N_JSON).expect("static/i18n.json must be valid JSON");
    let catalog_keys: BTreeSet<String> = parsed["zh-TW"]
        .as_object()
        .expect("zh-TW catalog object")
        .keys()
        .cloned()
        .collect();

    let js_key_re = Regex::new(r#"\bt\(\s*"([a-z0-9_]+)""#).expect("valid t() regex");
    let html_key_re = Regex::new(r#"data-i18n="([a-z0-9_]+)""#).expect("valid data-i18n regex");

    let mut referenced = BTreeSet::new();
    for source in [VERIFY_JS, VERIFY_HTML, HELP_HTML] {
        for cap in js_key_re.captures_iter(source) {
            referenced.insert(cap[1].to_owned());
        }
        for cap in html_key_re.captures_iter(source) {
            referenced.insert(cap[1].to_owned());
        }
    }

    assert!(
        !referenced.is_empty(),
        "expected key references in static Mini App files"
    );

    let missing: Vec<&String> = referenced.difference(&catalog_keys).collect();
    let unused: Vec<&String> = catalog_keys.difference(&referenced).collect();
    assert!(
        missing.is_empty(),
        "keys referenced in static files but missing from static/i18n.json: {missing:?}"
    );
    assert!(
        unused.is_empty(),
        "keys in static/i18n.json unreferenced by static files: {unused:?}"
    );
}

#[cfg(feature = "lab")]
mod web_seam {
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, UNIX_EPOCH};

    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::extract::ConnectInfo;
    use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH};
    use axum::http::{Method, Request, StatusCode};
    use axum::response::Response;
    use hmac::{Hmac, Mac};
    use serde_json::{Value, json};
    use sha2::Sha256;
    use tempfile::TempDir;
    use tower::ServiceExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zeta_gate::bot::texts;
    use zeta_gate::clock::TestClock;
    use zeta_gate::config::Settings;
    use zeta_gate::db::Db;
    use zeta_gate::gate::capd::{CapClient, CapConfig};
    use zeta_gate::gate::verifier::Verifier;
    use zeta_gate::locale::Locale;
    use zeta_gate::tg::Bot;
    use zeta_gate::tg::testing::FakeTelegram;
    use zeta_gate::tg::types::{Chat, User};
    use zeta_gate::web::router;

    const TOKEN: &str = "123456:replace-me";
    const CAP_ADMIN_KEY: &str = "replace-me-with-a-long-random-key";
    const PUBLIC_BASE_URL: &str = "https://gate.example.com";

    const CHAT_DEFAULT: i64 = -1001234567890;
    const CHAT_OVERRIDE_JA: i64 = -1009876543210;
    const CHAT_OVERRIDE_RU: i64 = -1000000123456;

    const USER_A: i64 = 1_000_001;
    const USER_B: i64 = 1_000_002;
    const NOW: i64 = 1_700_000_000;
    const CLIENT_IP: &str = "203.0.113.10";

    fn chat(id: i64, title: &str) -> Chat {
        Chat::from_raw(json!({"id": id, "type": "supergroup", "title": title}))
    }

    fn user(id: i64, first_name: &str) -> User {
        User::from_raw(json!({"id": id, "is_bot": false, "first_name": first_name}))
    }

    fn init_data(token: &str, user_id: i64, language_code: Option<&str>, query: Option<&str>) -> String {
        let auth_date = NOW.to_string();
        let mut user_obj = json!({"id": user_id, "first_name": "alice"});
        if let Some(code) = language_code {
            user_obj["language_code"] = Value::String(code.to_owned());
        }
        let user_json = user_obj.to_string();
        let mut fields = vec![("auth_date", auth_date.as_str())];
        if let Some(query) = query {
            fields.push(("chat_join_request_query_id", query));
        }
        fields.push(("user", &user_json));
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
                    .set_body_json(json!({"token": format!("test-challenge-{number}"), "challenges": [], "expires": 0}))
            })
            .mount(server)
            .await;
        let redeem_count = AtomicUsize::new(0);
        Mock::given(method("POST"))
            .and(path("/test-site/redeem"))
            .respond_with(move |_: &wiremock::Request| {
                let number = redeem_count.fetch_add(1, Ordering::Relaxed);
                ResponseTemplate::new(200)
                    .set_body_json(json!({"success": true, "token": format!("test-site:{number}:proof"), "expires": 0}))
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
        db_path: PathBuf,
        db: Db,
        bot: Arc<FakeTelegram>,
        _cap: MockServer,
        verifier: Arc<Verifier>,
        clock: Arc<TestClock>,
        app: Router,
    }

    impl Flow {
        async fn with_options(verdict: Value, options: &[(&str, &str)]) -> Self {
            let allowed = format!("{CHAT_DEFAULT},{CHAT_OVERRIDE_JA},{CHAT_OVERRIDE_RU}");
            let cfg = Arc::new(
                Settings::from_pairs(
                    [
                        ("BOT_TOKEN", TOKEN),
                        ("CAP_ADMIN_KEY", CAP_ADMIN_KEY),
                        ("PUBLIC_BASE_URL", PUBLIC_BASE_URL),
                        ("ALLOWED_CHAT_IDS", allowed.as_str()),
                        ("REQUIRE_CLOUDFLARE", "false"),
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
                Bot::new(bot.clone(), 42, "gate_bot"),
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
                _cap: cap,
                verifier,
                clock,
                app,
            }
        }

        async fn request_with_headers(
            &self,
            method: Method,
            path: &str,
            body: Body,
            ip: Option<&str>,
            headers: &[(&str, &str)],
        ) -> Response {
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .extension(ConnectInfo("127.0.0.1:4567".parse::<SocketAddr>().unwrap()));
            if let Some(ip) = ip {
                request = request
                    .header("x-forwarded-for", "172.64.1.1")
                    .header("cf-connecting-ip", ip);
            }
            for &(name, value) in headers {
                request = request.header(name, value);
            }
            self.app.clone().oneshot(request.body(body).unwrap()).await.unwrap()
        }

        async fn post_raw(
            &self,
            path: &str,
            raw_body: &str,
            ip: &str,
            lang_header: Option<&str>,
        ) -> (StatusCode, Value) {
            let mut headers = Vec::new();
            if let Some(lang) = lang_header {
                headers.push(("x-gate-lang", lang));
            }
            let response = self
                .request_with_headers(Method::POST, path, Body::from(raw_body.to_owned()), Some(ip), &headers)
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

        async fn post(&self, path: &str, body: Value, ip: &str, lang_header: Option<&str>) -> (StatusCode, Value) {
            self.post_raw(path, &body.to_string(), ip, lang_header).await
        }

        async fn start_in(&self, chat_id: i64, chat_title: &str, user_id: i64) -> String {
            self.verifier
                .start_direct(&chat(chat_id, chat_title), &user(user_id, "alice"), None)
                .await
                .unwrap();
            self.db.active_session(chat_id, user_id).await.unwrap().unwrap().sid
        }

        async fn open_session(
            &self,
            sid: &str,
            user_id: i64,
            init_lang: Option<&str>,
            lang_header: Option<&str>,
            ip: &str,
        ) -> (StatusCode, Value) {
            self.post(
                "/api/session",
                json!({"sid": sid, "initData": init_data(TOKEN, user_id, init_lang, None)}),
                ip,
                lang_header,
            )
            .await
        }

        async fn solve(&self, pt: &str, ip: &str, lang_header: Option<&str>) -> String {
            let (status, challenge) = self
                .post(&format!("/cap/{pt}/challenge"), json!({}), ip, lang_header)
                .await;
            assert_eq!(status, StatusCode::OK, "{challenge}");
            let challenge_token = challenge["token"].as_str().unwrap().to_owned();
            let (status, redeem) = self
                .post(
                    &format!("/cap/{pt}/redeem"),
                    json!({"token": challenge_token, "solutions": []}),
                    ip,
                    lang_header,
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{redeem}");
            redeem["token"].as_str().unwrap().to_owned()
        }
    }

    #[tokio::test]
    async fn init_data_language_maps_supported_locales_and_renders_api_messages() {
        let cases = [
            ("ja", Locale::Ja),
            ("ru", Locale::Ru),
            ("en", Locale::En),
            ("zh-Hans", Locale::ZhCn),
            ("zh-Hant", Locale::ZhTw),
        ];

        for (index, (init_lang, expected_locale)) in cases.into_iter().enumerate() {
            let ip = format!("203.0.113.{}", 20 + index);
            // Retry verdict lets us verify /api/complete localized message directly.
            let flow = Flow::with_options(
                json!({"success": false, "error": "Invalid solution"}),
                &[("GROUP_LANGUAGE", "zh-TW")],
            )
            .await;

            let sid = flow.start_in(CHAT_DEFAULT, "Example Group", USER_A).await;

            // 1. /api/session error with signed initData (wrong user) uses mapped locale without X-Gate-Lang.
            let (status, body) = flow.open_session(&sid, USER_B, Some(init_lang), None, &ip).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["error"], "not_yours");
            assert_eq!(
                body["message"],
                texts::group(expected_locale).web_not_yours,
                "wrong-user /api/session message for initData={init_lang}"
            );

            // 2. /api/session success returns canonical "lang" matching mapped locale.
            let (status, opened) = flow.open_session(&sid, USER_A, Some(init_lang), None, &ip).await;
            assert_eq!(status, StatusCode::OK, "{opened}");
            let returned_lang = opened["lang"].as_str().expect("open_page must return lang");
            assert_eq!(
                returned_lang,
                expected_locale.tag(),
                "open_page lang for initData={init_lang}"
            );
            let pt = opened["pt"].as_str().unwrap().to_owned();

            // 3. /api/complete with returned X-Gate-Lang renders retry message in mapped locale.
            let proof = flow.solve(&pt, &ip, Some(returned_lang)).await;
            let (status, body) = flow
                .post(
                    "/api/complete",
                    json!({"pt": pt, "token": proof}),
                    &ip,
                    Some(returned_lang),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["status"], "retry");
            assert_eq!(
                body["message"],
                texts::group(expected_locale).web_retry,
                "/api/complete retry message for {returned_lang}"
            );

            // 4. /api/review with returned X-Gate-Lang renders review message in mapped locale.
            let (status, body) = flow
                .post("/api/review", json!({"pt": pt}), &ip, Some(returned_lang))
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["status"], "review");
            assert_eq!(
                body["message"],
                texts::web_review_message_in(expected_locale, "direct"),
                "/api/review message for {returned_lang}"
            );

            // 5. /api/state after expiry with returned X-Gate-Lang renders expired message in mapped locale.
            flow.clock.advance(Duration::from_secs(301));
            let (status, body) = flow
                .post("/api/state", json!({"pt": pt}), &ip, Some(returned_lang))
                .await;
            assert_eq!(status, StatusCode::GONE, "{body}");
            assert_eq!(body["error"], "expired");
            assert_eq!(
                body["message"],
                texts::group(expected_locale).web_expired,
                "/api/state expired message for {returned_lang}"
            );
        }
    }

    #[tokio::test]
    async fn missing_or_unsupported_init_data_falls_back_to_group_override() {
        let overrides = format!("{CHAT_OVERRIDE_JA}:ja,{CHAT_OVERRIDE_RU}:ru");
        let flow = Flow::with_options(
            json!({"success": true}),
            &[
                ("GROUP_LANGUAGE", "zh-TW"),
                ("GROUP_LANGUAGE_OVERRIDES", overrides.as_str()),
            ],
        )
        .await;

        let group_cases = [
            (CHAT_OVERRIDE_JA, "Example JA Group", Locale::Ja),
            (CHAT_OVERRIDE_RU, "Example RU Group", Locale::Ru),
        ];

        for (group_idx, (chat_id, title, group_locale)) in group_cases.into_iter().enumerate() {
            for (lang_idx, init_lang) in [None, Some(""), Some("fr"), Some("ko"), Some("de")]
                .into_iter()
                .enumerate()
            {
                let user_id = USER_A + (group_idx * 10 + lang_idx) as i64;
                let ip = format!("203.0.113.{}", 40 + group_idx * 10 + lang_idx);
                let sid = flow.start_in(chat_id, title, user_id).await;

                // Missing/unsupported language_code in initData returns group's override locale.
                let (status, opened) = flow.open_session(&sid, user_id, init_lang, None, &ip).await;
                assert_eq!(status, StatusCode::OK, "{opened}");
                assert_eq!(
                    opened["lang"],
                    group_locale.tag(),
                    "open_page lang for chat={chat_id}, init_lang={init_lang:?}"
                );
                let pt = opened["pt"].as_str().unwrap().to_owned();

                // Wrong-user /api/session with same init_lang and no X-Gate-Lang uses group override.
                let (status, body) = flow.open_session(&sid, user_id + 100, init_lang, None, &ip).await;
                assert_eq!(status, StatusCode::FORBIDDEN);
                assert_eq!(body["error"], "not_yours");
                assert_eq!(body["message"], texts::group(group_locale).web_not_yours);

                // /api/complete without X-Gate-Lang falls back to group override.
                let (status, body) = flow
                    .post(
                        "/api/complete",
                        json!({"pt": pt, "token": "test-site:unbound:proof"}),
                        &ip,
                        None,
                    )
                    .await;
                assert_eq!(status, StatusCode::FORBIDDEN);
                assert_eq!(body["error"], "unbound");
                assert_eq!(body["message"], texts::group(group_locale).web_result_unbound);

                // /api/review without X-Gate-Lang falls back to group override.
                let (status, body) = flow.post("/api/review", json!({"pt": pt}), &ip, None).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(body["status"], "review");
                assert_eq!(body["message"], texts::web_review_message_in(group_locale, "direct"));

                // /cap/{pt}/challenge on non-pending session without X-Gate-Lang falls back to group override.
                let (status, body) = flow.post(&format!("/cap/{pt}/challenge"), json!({}), &ip, None).await;
                assert_eq!(status, StatusCode::CONFLICT);
                assert_eq!(body["error"], "state");
                assert_eq!(body["message"], texts::group(group_locale).web_waiting_admin);
            }
        }

        // /api/state expiry without X-Gate-Lang also falls back to group override.
        let sid = flow.start_in(CHAT_OVERRIDE_JA, "Example JA Group", USER_B + 50).await;
        let (status, opened) = flow.open_session(&sid, USER_B + 50, None, None, "203.0.113.99").await;
        assert_eq!(status, StatusCode::OK);
        let pt = opened["pt"].as_str().unwrap().to_owned();
        flow.clock.advance(Duration::from_secs(301));
        let (status, body) = flow.post("/api/state", json!({"pt": pt}), "203.0.113.99", None).await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(body["error"], "expired");
        assert_eq!(body["message"], texts::group(Locale::Ja).web_expired);
    }

    #[tokio::test]
    async fn valid_x_gate_lang_overrides_init_data_group_default_and_pre_session_errors() {
        let overrides = format!("{CHAT_OVERRIDE_JA}:ja");
        let flow = Flow::with_options(
            json!({"success": true, "riskFlags": ["cdp_console_trap"]}),
            &[
                ("GROUP_LANGUAGE", "zh-TW"),
                ("GROUP_LANGUAGE_OVERRIDES", overrides.as_str()),
            ],
        )
        .await;

        let sid = flow.start_in(CHAT_OVERRIDE_JA, "Example JA Group", USER_A).await;

        // /api/session: X-Gate-Lang: ZH-CN overrides both initData="en" and group override="ja".
        let (status, body) = flow
            .open_session(&sid, USER_B, Some("en"), Some("ZH-CN"), CLIENT_IP)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "not_yours");
        assert_eq!(body["message"], texts::group(Locale::ZhCn).web_not_yours);

        // Open session cleanly (initData="en", group="ja").
        let (status, opened) = flow.open_session(&sid, USER_A, Some("en"), Some("RU"), CLIENT_IP).await;
        assert_eq!(status, StatusCode::OK, "{opened}");
        assert_eq!(opened["lang"], "en");
        let pt = opened["pt"].as_str().unwrap().to_owned();

        // /cap/{pt}/redeem unbound challenge error uses X-Gate-Lang: ZH-CN.
        let (status, body) = flow
            .post(
                &format!("/cap/{pt}/redeem"),
                json!({"token": "unknown-challenge", "solutions": []}),
                CLIENT_IP,
                Some("ZH-CN"),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "unbound");
        assert_eq!(body["message"], texts::group(Locale::ZhCn).web_unbound);

        // /api/complete unbound token error uses X-Gate-Lang: RU.
        let (status, body) = flow
            .post(
                "/api/complete",
                json!({"pt": pt, "token": "test-site:unbound:proof"}),
                CLIENT_IP,
                Some("RU"),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "unbound");
        assert_eq!(body["message"], texts::group(Locale::Ru).web_result_unbound);

        // /api/complete failed verdict message uses X-Gate-Lang: ZH-CN.
        let proof = flow.solve(&pt, CLIENT_IP, Some("ZH-CN")).await;
        let (status, body) = flow
            .post(
                "/api/complete",
                json!({"pt": pt, "token": proof}),
                CLIENT_IP,
                Some("ZH-CN"),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "failed");
        assert_eq!(body["message"], texts::web_failed_in(Locale::ZhCn, 60));

        // /api/state on decided session uses X-Gate-Lang: EN.
        let (status, body) = flow.post("/api/state", json!({"pt": pt}), CLIENT_IP, Some("EN")).await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(body["error"], "gone");
        assert_eq!(body["message"], texts::group(Locale::En).web_gone);

        // /api/review on a fresh session uses X-Gate-Lang: RU (overriding group override "ja").
        let sid_review = flow.start_in(CHAT_OVERRIDE_JA, "Example JA Group", USER_B).await;
        let (status, opened_review) = flow
            .open_session(&sid_review, USER_B, Some("en"), None, "203.0.113.11")
            .await;
        assert_eq!(status, StatusCode::OK);
        let pt_review = opened_review["pt"].as_str().unwrap().to_owned();
        let (status, body) = flow
            .post("/api/review", json!({"pt": pt_review}), "203.0.113.11", Some("RU"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "review");
        assert_eq!(body["message"], texts::web_review_message_in(Locale::Ru, "direct"));

        // /cap/{pt}/challenge on review session uses X-Gate-Lang: JA.
        let (status, body) = flow
            .post(
                &format!("/cap/{pt_review}/challenge"),
                json!({}),
                "203.0.113.11",
                Some("JA"),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "state");
        assert_eq!(body["message"], texts::group(Locale::Ja).web_waiting_admin);

        // Pre-session errors: bad JSON, bad sid, bad page token, and rate limit all honor X-Gate-Lang.
        let (status, body) = flow
            .post_raw("/api/session", "{not json", "203.0.113.12", Some("JA"))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "bad_json");
        assert_eq!(body["message"], texts::group(Locale::Ja).web_bad_json);

        let (status, body) = flow
            .post(
                "/api/session",
                json!({"sid": "short", "initData": "x"}),
                "203.0.113.12",
                Some("ZH-CN"),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "sid");
        assert_eq!(body["message"], texts::group(Locale::ZhCn).web_sid);

        let (status, body) = flow
            .post("/api/state", json!({"pt": "bad-pt"}), "203.0.113.12", Some("RU"))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "token");
        assert_eq!(body["message"], texts::group(Locale::Ru).web_page_token);

        let (status, body) = flow
            .post("/cap/bad-pt/challenge", json!({}), "203.0.113.12", Some("EN"))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "token");
        assert_eq!(body["message"], texts::group(Locale::En).web_page_token);

        // Trigger /api/review IP rate limit (5/min) and check 6th request honors X-Gate-Lang: JA.
        let valid_syntax_pt = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        for _ in 0..5 {
            let (status, _) = flow
                .post("/api/review", json!({"pt": valid_syntax_pt}), "203.0.113.13", None)
                .await;
            assert_eq!(status, StatusCode::GONE);
        }
        let (status, body) = flow
            .post(
                "/api/review",
                json!({"pt": valid_syntax_pt}),
                "203.0.113.13",
                Some("JA"),
            )
            .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"], "rate");
        assert_eq!(body["message"], texts::group(Locale::Ja).web_rate);
    }

    #[tokio::test]
    async fn invalid_x_gate_lang_is_ignored_for_known_session_and_pre_session_errors() {
        // Distinct global (ru) vs group override (ja) so fallbacks are unmistakable.
        let overrides = format!("{CHAT_OVERRIDE_JA}:ja");
        let flow = Flow::with_options(
            json!({"success": true}),
            &[
                ("GROUP_LANGUAGE", "ru"),
                ("GROUP_LANGUAGE_OVERRIDES", overrides.as_str()),
            ],
        )
        .await;

        let invalid_headers = ["fr", "en-US", "zh_TW", ""];

        // Pre-session errors fall back to global GROUP_LANGUAGE (ru).
        for (idx, bad_lang) in invalid_headers.into_iter().enumerate() {
            let ip = format!("203.0.113.{}", 100 + idx);

            let (status, body) = flow.post_raw("/api/session", "not-json", &ip, Some(bad_lang)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["error"], "bad_json");
            assert_eq!(
                body["message"],
                texts::group(Locale::Ru).web_bad_json,
                "bad JSON with invalid X-Gate-Lang={bad_lang:?}"
            );

            let (status, body) = flow
                .post(
                    "/api/session",
                    json!({"sid": "invalid", "initData": "x"}),
                    &ip,
                    Some(bad_lang),
                )
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["error"], "sid");
            assert_eq!(
                body["message"],
                texts::group(Locale::Ru).web_sid,
                "bad sid with invalid X-Gate-Lang={bad_lang:?}"
            );

            let (status, body) = flow
                .post("/api/state", json!({"pt": "invalid"}), &ip, Some(bad_lang))
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["error"], "token");
            assert_eq!(
                body["message"],
                texts::group(Locale::Ru).web_page_token,
                "bad pt with invalid X-Gate-Lang={bad_lang:?}"
            );

            // Exhaust /api/review IP limit (5/min) and check 6th falls back to global GROUP_LANGUAGE (ru).
            let valid_syntax_pt = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
            for _ in 0..5 {
                let (status, _) = flow
                    .post("/api/review", json!({"pt": valid_syntax_pt}), &ip, None)
                    .await;
                assert_eq!(status, StatusCode::GONE);
            }
            let (status, body) = flow
                .post("/api/review", json!({"pt": valid_syntax_pt}), &ip, Some(bad_lang))
                .await;
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(body["error"], "rate");
            assert_eq!(
                body["message"],
                texts::group(Locale::Ru).web_rate,
                "rate limit with invalid X-Gate-Lang={bad_lang:?}"
            );
        }

        // Known-session errors fall back to the session's group override (ja), not global (ru).
        for (idx, bad_lang) in invalid_headers.into_iter().enumerate() {
            let user_id = USER_A + 200 + idx as i64;
            let ip = format!("203.0.113.{}", 120 + idx);
            let sid = flow.start_in(CHAT_OVERRIDE_JA, "Example JA Group", user_id).await;

            // Forged initData on known session falls back to group override (ja).
            let (status, body) = flow
                .post(
                    "/api/session",
                    json!({"sid": sid, "initData": init_data("999:wrong-token", user_id, Some("en"), None)}),
                    &ip,
                    Some(bad_lang),
                )
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["error"], "auth");
            assert_eq!(
                body["message"],
                texts::group(Locale::Ja).web_auth,
                "forged initData with invalid X-Gate-Lang={bad_lang:?}"
            );

            let (status, opened) = flow.open_session(&sid, user_id, None, Some(bad_lang), &ip).await;
            assert_eq!(status, StatusCode::OK, "{opened}");
            let pt = opened["pt"].as_str().unwrap().to_owned();

            // /api/complete unbound token falls back to group override (ja).
            let (status, body) = flow
                .post(
                    "/api/complete",
                    json!({"pt": pt, "token": "test-site:unbound:proof"}),
                    &ip,
                    Some(bad_lang),
                )
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["error"], "unbound");
            assert_eq!(
                body["message"],
                texts::group(Locale::Ja).web_result_unbound,
                "/api/complete with invalid X-Gate-Lang={bad_lang:?}"
            );

            // /cap/{pt}/redeem unbound challenge falls back to group override (ja).
            let (status, body) = flow
                .post(
                    &format!("/cap/{pt}/redeem"),
                    json!({"token": "unbound-challenge", "solutions": []}),
                    &ip,
                    Some(bad_lang),
                )
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["error"], "unbound");
            assert_eq!(
                body["message"],
                texts::group(Locale::Ja).web_unbound,
                "/cap/redeem with invalid X-Gate-Lang={bad_lang:?}"
            );

            // /api/review falls back to group override (ja).
            let (status, body) = flow.post("/api/review", json!({"pt": pt}), &ip, Some(bad_lang)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["message"], texts::web_review_message_in(Locale::Ja, "direct"));
        }
    }

    #[tokio::test]
    async fn successful_verification_outcome_is_identical_across_ja_and_zh_tw() {
        async fn run_flow(
            init_lang: &str,
            header_lang: &str,
        ) -> (Value, Value, (StatusCode, Value), String, Vec<(String, Value)>) {
            let flow = Flow::with_options(json!({"success": true}), &[("GROUP_LANGUAGE", "zh-TW")]).await;
            let sid = flow.start_in(CHAT_DEFAULT, "Example Group", USER_A).await;
            let (open_status, opened) = flow
                .open_session(&sid, USER_A, Some(init_lang), Some(header_lang), CLIENT_IP)
                .await;
            assert_eq!(open_status, StatusCode::OK, "{opened}");
            let pt = opened["pt"].as_str().unwrap().to_owned();

            let proof = flow.solve(&pt, CLIENT_IP, Some(header_lang)).await;
            let (complete_status, completed) = flow
                .post(
                    "/api/complete",
                    json!({"pt": pt, "token": proof}),
                    CLIENT_IP,
                    Some(header_lang),
                )
                .await;
            assert_eq!(complete_status, StatusCode::OK, "{completed}");
            assert_eq!(completed["status"], "passed");

            let post_pass = flow
                .post(
                    "/api/complete",
                    json!({"pt": pt, "token": proof}),
                    CLIENT_IP,
                    Some(header_lang),
                )
                .await;

            let session = flow.db.get_session(&sid).await.unwrap().unwrap();
            let db_summary = format!(
                "{}|{}|{}|{}|{:?}|{:?}",
                session.chat_id, session.user_id, session.kind, session.status, session.reason, session.flags
            );

            let restrict_calls: Vec<(String, Value)> = flow
                .bot
                .calls()
                .into_iter()
                .filter(|(name, _)| name == "restrictChatMember")
                .collect();

            (opened, completed, post_pass, db_summary, restrict_calls)
        }

        let (open_ja, complete_ja, post_ja, db_ja, tg_ja) = run_flow("ja", "ja").await;
        let (open_tw, complete_tw, post_tw, db_tw, tg_tw) = run_flow("zh-Hant", "zh-TW").await;

        assert_eq!(open_ja["lang"], "ja");
        assert_eq!(open_tw["lang"], "zh-TW");
        for field in ["chatTitle", "userName", "expiresIn", "status"] {
            assert_eq!(open_ja[field], open_tw[field], "open_page field {field} must match");
        }

        assert_eq!(complete_ja, complete_tw);
        assert_eq!(db_ja, db_tw);
        assert_eq!(tg_ja, tg_tw);
        assert!(
            tg_ja.len() >= 2,
            "expected initial mute and unmute/probation restrictChatMember calls"
        );
        assert_eq!(tg_ja.last().unwrap().1["permissions"]["can_send_messages"], true);

        // Subsequent completion attempt returns identical status/error code, differing only in localized message.
        assert_eq!(post_ja.0, StatusCode::GONE);
        assert_eq!(post_tw.0, StatusCode::GONE);
        assert_eq!(post_ja.1["error"], "gone");
        assert_eq!(post_tw.1["error"], "gone");
        assert_eq!(post_ja.1["message"], texts::group(Locale::Ja).web_gone);
        assert_eq!(post_tw.1["message"], texts::group(Locale::ZhTw).web_gone);
        assert_ne!(post_ja.1["message"], post_tw.1["message"]);
    }

    #[tokio::test]
    async fn static_i18n_json_is_served_with_expected_headers_and_etag() {
        let flow = Flow::with_options(json!({"success": true}), &[]).await;
        let response = flow
            .request_with_headers(Method::GET, "/static/i18n.json", Body::empty(), Some(CLIENT_IP), &[])
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(
            response.headers().get(CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("/static/i18n.json must include ETag")
            .to_owned();
        assert!(!etag.is_empty());

        let body = to_bytes(response.into_body(), 256 * 1024).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body).expect("served i18n.json must parse as JSON");
        assert!(parsed.get("ja").is_some() && parsed.get("zh-TW").is_some());

        // Conditional request with the returned ETag answers 304 Not Modified.
        let not_modified = flow
            .request_with_headers(
                Method::GET,
                "/static/i18n.json",
                Body::empty(),
                Some(CLIENT_IP),
                &[(IF_NONE_MATCH.as_str(), etag.as_str())],
            )
            .await;
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn language_code_and_lang_are_not_persisted_in_sqlite_sessions_schema() {
        let flow = Flow::with_options(json!({"success": true}), &[]).await;
        let sid = flow.start_in(CHAT_DEFAULT, "Example Group", USER_A).await;
        let (status, opened) = flow.open_session(&sid, USER_A, Some("ja"), Some("ru"), CLIENT_IP).await;
        assert_eq!(status, StatusCode::OK);
        let pt = opened["pt"].as_str().unwrap().to_owned();
        let proof = flow.solve(&pt, CLIENT_IP, Some("ru")).await;
        let (status, _) = flow
            .post(
                "/api/complete",
                json!({"pt": pt, "token": proof}),
                CLIENT_IP,
                Some("ru"),
            )
            .await;
        assert_eq!(status, StatusCode::OK);

        let conn = rusqlite::Connection::open(&flow.db_path).unwrap();
        let mut stmt = conn.prepare("PRAGMA table_info(sessions)").unwrap();
        let columns: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!columns.is_empty(), "sessions table must exist");
        for col in &columns {
            let lower = col.to_ascii_lowercase();
            assert!(
                !lower.contains("lang"),
                "sessions table must not persist language column, found {col:?} in {columns:?}"
            );
        }
    }
}
