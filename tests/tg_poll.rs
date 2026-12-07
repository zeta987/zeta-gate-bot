#![cfg(feature = "lab")]

use std::future::ready;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::sync::{Semaphore, mpsc, watch};
use zeta_gate::tg::{
    Bot, TgError,
    poll::{self, Poller},
    testing::FakeTelegram,
    update::{Update, UpdateKind},
};

#[tokio::test]
async fn poll_advances_past_unknown_and_malformed_updates() {
    let api = Arc::new(FakeTelegram::default());
    api.push_result(
        "getUpdates",
        Ok(json!([
            {"update_id":104,"future_update":{"value":true}},
            {"update_id":103,"message":{"message_id":17,"date":[],"text":"preserved"}},
            {"message":{"message_id":18,"text":"no usable update id"}},
            123
        ])),
    );
    let bot = Bot::new(api.clone(), 5, "ExampleBot");
    let mut poller = Poller::default();
    let mut seen = Vec::new();
    poller
        .poll_once(&bot, 30, |update| {
            seen.push(update);
            ready(())
        })
        .await
        .unwrap();
    poller.poll_once(&bot, 30, |_| ready(())).await.unwrap();
    assert_eq!(seen.len(), 4);
    assert!(matches!(seen[0].kind, UpdateKind::Other));
    let UpdateKind::Message(message) = &seen[1].kind else {
        panic!("expected retained message");
    };
    assert_eq!(message.text.as_deref(), Some("preserved"));
    assert_eq!(seen[2].update_id, None);
    let calls = api.calls();
    assert_eq!(
        calls[0],
        (
            "getUpdates".to_owned(),
            json!({
                "offset":0, "timeout":30, "allowed_updates":[
                    "message","edited_message","callback_query","chat_member","my_chat_member","chat_join_request"
                ]
            })
        )
    );
    assert_eq!(
        calls[1].1["offset"], 104,
        "use the last numeric ID, even in an unordered batch"
    );
}

#[tokio::test]
async fn poll_follows_a_lower_update_id_after_a_server_reset() {
    let api = Arc::new(FakeTelegram::default());
    api.push_result("getUpdates", Ok(json!([{"update_id":900}])));
    api.push_result(
        "getUpdates",
        Ok(json!([{"update_id":5},{"update_id":6},{"future_update":{}}])),
    );
    let bot = Bot::new(api.clone(), 5, "ExampleBot");
    let mut poller = Poller::default();
    for _ in 0..4 {
        poller.poll_once(&bot, 30, |_| ready(())).await.unwrap();
    }
    let offsets = api
        .calls()
        .into_iter()
        .map(|(_, body)| body["offset"].as_i64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(offsets, [0, 901, 7, 7]);
}

#[tokio::test(start_paused = true)]
async fn poll_uses_bounded_backoff_when_telegram_returns_a_long_retry_after() {
    let api = Arc::new(FakeTelegram::default());
    api.push_result(
        "getUpdates",
        Err(TgError {
            retry_after: Some(31),
            ..TgError::new(429, "limited")
        }),
    );
    api.push_result("getUpdates", Ok(json!([{"update_id":42}])));
    api.push_result("getUpdates", Err(TgError::new(503, "fixture has no more batches")));
    let bot = Bot::new(api, 5, "ExampleBot");
    let (stop, shutdown) = watch::channel(false);
    let (handled, mut events) = mpsc::unbounded_channel();
    let start = tokio::time::Instant::now();
    let running = tokio::spawn(async move {
        poll::run(&bot, 30, shutdown, move |update| {
            handled.send(update.update_id.unwrap()).unwrap();
            ready(())
        })
        .await;
    });
    let id = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("polling should recover by ordinary backoff")
        .unwrap();
    assert_eq!(id, 42);
    assert_eq!(start.elapsed(), Duration::from_secs(1));
    stop.send(true).unwrap();
    running.await.unwrap();
}

#[tokio::test]
async fn poll_fetches_a_join_while_ordinary_handlers_are_busy_and_drains_on_stop() {
    let api = Arc::new(FakeTelegram::default());
    let messages: Vec<_> = (1..=64)
        .map(|id| json!({"update_id":id,"message":{"message_id":id}}))
        .collect();
    api.push_result("getUpdates", Ok(json!(messages)));
    api.push_result("getUpdates", Ok(json!([{"update_id":65,"chat_join_request":{}}])));
    api.push_result("getUpdates", Err(TgError::new(503, "fixture has no more batches")));

    let (stop, shutdown) = watch::channel(false);
    let (started, mut events) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let worker_release = Arc::clone(&release);
    let bot = Bot::new(api.clone(), 5, "ExampleBot");
    let running = tokio::spawn(async move {
        poll::run(&bot, 10, shutdown, move |update: Update| {
            let release = Arc::clone(&worker_release);
            let started = started.clone();
            async move {
                let id = update.update_id.unwrap();
                started.send(id).unwrap();
                let _permit = release.acquire().await.unwrap();
            }
        })
        .await;
    });

    let active = tokio::time::timeout(Duration::from_secs(3), async {
        let mut ids = Vec::new();
        for _ in 0..64 {
            ids.push(events.recv().await.unwrap());
        }
        ids
    })
    .await
    .expect("join request should use the reserved handler slot");
    assert!(active.contains(&65));
    assert!(events.try_recv().is_err());
    let calls = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let calls = api.calls();
            if calls.len() >= 3 {
                break calls;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("polling must continue while handlers wait");
    assert_eq!(calls[1].1["offset"], 65);
    assert_eq!(calls[2].1["offset"], 66);

    stop.send(true).unwrap();
    release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(3), running)
        .await
        .unwrap()
        .unwrap();
    assert!(events.recv().await.is_some(), "the queued handler should drain");
    assert!(events.recv().await.is_none());
}
