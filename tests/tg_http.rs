use std::time::Duration;

use serde_json::json;
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeta_gate::tg::{
    Bot, TelegramApi,
    http::HttpTelegram,
    types::{
        ButtonAction, ChatPermissions, InlineKeyboardButton, InlineKeyboardMarkup, ReplyParameters, SendMessageOptions,
    },
};

fn telegram(server: &MockServer) -> HttpTelegram {
    HttpTelegram::with_base_url(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        "test",
        &server.uri(),
    )
}

#[tokio::test]
async fn avatar_stream_is_capped_without_content_length() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let limit = 256 * 1024;
    for size in [limit, limit + 1] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = HttpTelegram::with_base_url(
            reqwest::Client::new(),
            "test",
            &format!("http://{}", listener.local_addr().unwrap()),
        );
        let serve = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(stream.read(&mut [0; 1024]).await.unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            stream.write_all(&vec![0; size]).await.unwrap();
            // join! keeps this socket open until the client rejects the first byte over the cap.
            (size > limit).then_some(stream)
        };
        let request = async { tokio::join!(api.download_avatar("photos/example.jpg"), serve) };
        let (body, _) = tokio::time::timeout(Duration::from_secs(10), request).await.unwrap();
        assert_eq!(body.ok().map(|bytes| bytes.len()), (size == limit).then_some(limit));
    }
}

#[tokio::test]
async fn avatar_transport_refuses_redirects_and_preserves_rate_limits_without_echoing_errors() {
    let redirect = ResponseTemplate::new(307).insert_header("Location", "/unexpected");
    let limited = ResponseTemplate::new(429)
        .insert_header("Retry-After", "7")
        .set_body_string("bottest/example.jpg");
    for (response, status, retry_after) in [(limited, 429, Some(7)), (redirect, 307, None)] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/file/bottest/photos/example.jpg"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let http = telegram(&server);
        assert!(http.download_avatar("../example.jpg").await.is_err());
        let error = http.download_avatar("photos/example.jpg").await.unwrap_err();
        assert_eq!((error.code, error.retry_after), (status, retry_after));
        assert!(!error.to_string().contains("bottest"));
        assert!(!error.to_string().contains("example.jpg"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn uploads_html_as_one_multipart_document() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/bottest/sendDocument"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok":true, "result":{"message_id":1,"chat":{"id":-10}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let html = "<p>巡查 &amp; example</p>";
    let result = telegram(&server).upload_sweep_html(-10, html.to_owned()).await.unwrap();
    assert_eq!(result["chat"]["id"], -10);
    let requests = server.received_requests().await.unwrap();
    let request = &requests[0];
    let boundary = request.headers["content-type"]
        .to_str()
        .unwrap()
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    let body = std::str::from_utf8(&request.body).unwrap();
    assert!(body.contains("name=\"chat_id\"\r\n\r\n-10\r\n"));
    assert!(body.contains("name=\"document\"; filename=\"sweep.html\""));
    assert!(body.to_ascii_lowercase().contains("content-type: text/html\r\n"));
    assert!(body.contains(&format!("\r\n\r\n{html}\r\n--{boundary}--")));
}

#[tokio::test]
async fn sweep_uploads_never_redirect_retry_or_echo_the_report() {
    let redirect = ResponseTemplate::new(307).insert_header("Location", "/unexpected");
    let limited = ResponseTemplate::new(429).set_body_json(json!({
        "ok":false, "error_code":429, "description":"<p>example</p>", "parameters":{"retry_after":0}
    }));
    for (response, status) in [(limited, 429), (redirect, 307)] {
        let server = MockServer::start().await;
        Mock::given(path("/bottest/sendDocument"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let http = telegram(&server);
        let error = http
            .upload_sweep_html(-10, "<p>example</p>".to_owned())
            .await
            .unwrap_err();
        assert_eq!(error.code, status);
        assert!(!error.to_string().contains("example"));
        assert!(!error.to_string().contains("bottest"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn oversized_sweep_upload_never_reaches_the_server() {
    let server = MockServer::start().await;
    let http = telegram(&server);
    let error = http
        .upload_sweep_html(-10, "x".repeat(10 * 1024 * 1024 + 1))
        .await
        .unwrap_err();
    assert_eq!(error.code, 0);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn retries_a_rate_limited_read_and_maps_the_successful_result() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/bottest/getMe"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "ok":false, "error_code":429, "description":"limited", "parameters":{"retry_after":0}
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/bottest/getMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok":true,"result":{"id":50,"is_bot":true,"first_name":"Gate","username":"ExampleBot"}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let bot = Bot::new(std::sync::Arc::new(telegram(&server)), 0, "");
    let me = bot.get_me().await.unwrap();
    assert_eq!(me.id, 50);
    assert_eq!(me.username.as_deref(), Some("ExampleBot"));
    assert_eq!(me.raw["is_bot"], true);
}

#[tokio::test]
async fn stops_retrying_after_three_read_retries() {
    let server = MockServer::start().await;
    Mock::given(path("/bottest/getChat"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "ok":false,"error_code":429,"description":"limited","parameters":{"retry_after":0}
        })))
        .expect(4)
        .mount(&server)
        .await;
    let error = telegram(&server)
        .call_raw("getChat", json!({"chat_id":1}))
        .await
        .unwrap_err();
    assert_eq!(error.code, 429);
    assert_eq!(error.retry_after, Some(0));
}

#[tokio::test]
async fn returns_a_long_retry_after_without_sleeping_or_retrying() {
    let server = MockServer::start().await;
    Mock::given(path("/bottest/getChat"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "ok":false, "error_code":429, "description":"limited", "parameters":{"retry_after":31}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let http = telegram(&server);
    let error = tokio::time::timeout(Duration::from_secs(5), http.call_raw("getChat", json!({"chat_id":1})))
        .await
        .expect("a retry hint over 30 seconds must return without waiting")
        .unwrap_err();
    assert_eq!(error.code, 429);
    assert_eq!(error.retry_after, Some(31));
}

#[tokio::test]
async fn mutation_preserves_rate_limit_and_migration_without_retrying() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/bottest/sendMessage"))
        .and(body_json(json!({
            "chat_id":-10,"text":"<b>gate</b>","parse_mode":"HTML",
            "link_preview_options":{"is_disabled":true}
        })))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "ok":false,"error_code":429,"description":"slow down",
            "parameters":{"retry_after":2,"migrate_to_chat_id":-1001234567890_i64}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let bot = Bot::new(std::sync::Arc::new(telegram(&server)), 0, "");
    let error = bot
        .send_message(-10, "<b>gate</b>", SendMessageOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.code, 429);
    assert_eq!(error.description, "slow down");
    assert_eq!(error.retry_after, Some(2));
    assert_eq!(error.migrate_to_chat_id, Some(-1001234567890));
}

#[tokio::test]
async fn non_json_failure_has_status_and_redacts_the_endpoint() {
    let server = MockServer::start().await;
    Mock::given(path("/bottest/getChat"))
        .respond_with(ResponseTemplate::new(502).set_body_string("bottest upstream failure"))
        .expect(1)
        .mount(&server)
        .await;
    let error = telegram(&server)
        .call_raw("getChat", json!({"chat_id":1}))
        .await
        .unwrap_err();
    assert_eq!(error.code, 502);
    assert!(!error.to_string().contains("bottest"));
}

#[tokio::test]
async fn sends_the_reply_parameters_and_web_app_button() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/bottest/sendMessage"))
        .and(body_json(json!({
            "chat_id": 10, "text": "Gate", "parse_mode": "HTML", "message_thread_id": 80,
            "link_preview_options": {"is_disabled": true},
            "reply_parameters": {"message_id": 91, "allow_sending_without_reply": true},
            "reply_markup": {"inline_keyboard": [[
                {"text":"Open","web_app":{"url":"https://example.com/verify"}}
            ]]}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok":true,"result":{"message_id":92,"date":1,"chat":{"id":10,"type":"private"}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let bot = Bot::new(std::sync::Arc::new(telegram(&server)), 0, "");
    let markup = InlineKeyboardMarkup {
        inline_keyboard: vec![vec![InlineKeyboardButton {
            text: "Open".to_owned(),
            action: ButtonAction::WebApp {
                url: "https://example.com/verify".to_owned(),
            },
        }]],
    };
    let message = bot
        .send_message(
            10,
            "Gate",
            SendMessageOptions {
                message_thread_id: Some(80),
                reply_markup: Some(&markup),
                reply_parameters: Some(ReplyParameters {
                    message_id: 91,
                    allow_sending_without_reply: Some(true),
                }),
            },
        )
        .await
        .unwrap();
    assert_eq!(message.message_id, 92);
}

#[tokio::test]
async fn sets_independent_permissions_without_implying_media_access() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/bottest/restrictChatMember"))
        .and(body_json(json!({
            "chat_id": -10, "user_id": 123, "until_date": 1700000000,
            "use_independent_chat_permissions": true,
            "permissions": {
                "can_send_messages":true,"can_send_audios":false,"can_send_documents":false,
                "can_send_photos":true,"can_send_videos":false,"can_send_video_notes":false,
                "can_send_voice_notes":false,"can_send_polls":false,"can_send_other_messages":false,
                "can_add_web_page_previews":false,"can_react_to_messages":false,
                "can_edit_tag":false,"can_change_info":false,"can_invite_users":false,
                "can_pin_messages":false,"can_manage_topics":false
            }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true})))
        .expect(1)
        .mount(&server)
        .await;
    let bot = Bot::new(std::sync::Arc::new(telegram(&server)), 0, "");
    let permissions = ChatPermissions {
        can_send_messages: true,
        can_send_photos: true,
        ..ChatPermissions::default()
    };
    assert!(
        bot.restrict_chat_member(-10, 123, &permissions, Some(1700000000))
            .await
            .unwrap()
    );
}
