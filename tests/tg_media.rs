use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeta_gate::tg::{
    Bot, TelegramApi,
    http::HttpTelegram,
    media::{DownloadError, MediaRef},
};

const MAX_BYTES: usize = 8 * 1024 * 1024;

fn telegram(url: &str) -> HttpTelegram {
    HttpTelegram::with_base_url(reqwest::Client::builder().no_proxy().build().unwrap(), "test", url)
}

fn photo() -> MediaRef {
    MediaRef::from_message(&json!({"photo":[
        {"file_id":"big","file_unique_id":"photo","width":1280,"height":720},
        {"file_id":"huge","file_unique_id":"over","width":3000,"height":2000,"file_size":MAX_BYTES + 1},
        {"file_id":"small","file_unique_id":"thumb","width":90,"height":60}
    ]}))
    .unwrap()
}

fn metadata() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "ok":true, "result":{"file_unique_id":"photo","file_path":"photos/file_1.jpg"}
    }))
}

#[tokio::test]
async fn downloads_largest_eligible_photo_by_id_and_relative_path() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/bottest/getFile"))
        .and(body_json(json!({"file_id":"big"})))
        .respond_with(metadata())
        .expect(1)
        .mount(&server)
        .await;
    let bytes = b"\xff\xd8\xff\xe0";
    Mock::given(method("GET"))
        .and(path("/file/bottest/photos/file_1.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(bytes.to_vec(), "application/octet-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let bot = Bot::new(Arc::new(telegram(&server.uri())), 1, "test");
    let media = photo();
    assert_eq!(media.identity(), "photo");
    assert_eq!(media.mime_type(), "image/jpeg");
    assert_eq!(media.download(&bot).await, Ok(bytes.to_vec()));
}

#[tokio::test]
async fn neither_request_follows_redirects_and_get_file_does_not_retry() {
    let redirect = ResponseTemplate::new(307).insert_header("Location", "/unexpected");
    let limited = ResponseTemplate::new(429).set_body_json(json!({
        "ok":false,"error_code":429,"description":"limited","parameters":{"retry_after":0}
    }));
    for (meta, expected_gets) in [(limited, 0), (redirect.clone(), 0), (metadata(), 1)] {
        let server = MockServer::start().await;
        Mock::given(path("/unexpected"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(path("/bottest/getFile"))
            .respond_with(meta)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/file/bottest/photos/file_1.jpg"))
            .respond_with(redirect.clone())
            .expect(expected_gets)
            .mount(&server)
            .await;
        let bot = Bot::new(Arc::new(telegram(&server.uri())), 1, "test");
        assert_eq!(photo().download(&bot).await, Err(DownloadError::Unavailable));
    }
}

#[tokio::test]
async fn file_transport_rejects_unsafe_paths_partial_responses_and_oversized_bodies() {
    let server = MockServer::start().await;
    let api = telegram(&server.uri());
    Mock::given(path("/file/bottest/bad"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    assert!(api.download_file("photos/../bad").await.is_none());
    for (name, response) in [
        ("partial", ResponseTemplate::new(206).set_body_string("partial")),
        (
            "large",
            ResponseTemplate::new(200).set_body_raw(vec![0; MAX_BYTES + 1], "application/octet-stream"),
        ),
    ] {
        Mock::given(path(format!("/file/bottest/{name}")))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        assert!(api.download_file(name).await.is_none());
    }
}

#[tokio::test]
async fn actual_bytes_are_bounded_even_without_a_content_length() {
    for size in [MAX_BYTES, MAX_BYTES + 1] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = telegram(&format!("http://{}", listener.local_addr().unwrap()));
        let serve = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(stream.read(&mut [0; 1024]).await.unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            stream.write_all(&vec![0; size]).await.unwrap();
        };
        let request = async { tokio::join!(api.download_file("photos/file.jpg"), serve) };
        let (body, ()) = tokio::time::timeout(Duration::from_secs(10), request).await.unwrap();
        assert_eq!(body.map(|bytes| bytes.len()), (size == MAX_BYTES).then_some(size));
    }
}
