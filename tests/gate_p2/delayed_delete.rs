use super::*;

fn deletes(fx: &Fixture) -> Vec<Value> {
    fx.fake
        .calls()
        .into_iter()
        .filter_map(|(method, body)| (method == "deleteMessages").then_some(body))
        .collect()
}

async fn advance(seconds: u64) {
    // Poll newly spawned timers before moving the clock, then run the awakened tasks.
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::task::yield_now().await;
}

fn flood(seconds: u64) -> TgError {
    TgError {
        retry_after: Some(seconds),
        ..TgError::new(429, "fixture rate limit")
    }
}

#[tokio::test(start_paused = true)]
async fn second_strike_notice_waits_twenty_seconds_then_honors_retry_after() {
    // Keep the runtime runnable while the local Cap server and SQLite worker respond.
    // Otherwise Tokio can jump to the notice's deadline during the sweep itself.
    let setup = async {
        let server = mock_cap().await;
        let (fx, directory) = timeout_fixture(&server).await;
        let first = fx.direct(None).await;
        assert_eq!(sweep_until(&fx, first.expires_at).await, 1);
        fx.verifier.cancel_background().await;
        fx.clock.advance(Duration::from_secs(61));
        timeout_sweep_tick(&fx).await;
        let second = fx.direct(None).await;
        fx.fake
            .push_result("sendMessage", Ok(json!({"message_id":501,"chat":fx.chat.raw})));
        assert_eq!(sweep_until(&fx, second.expires_at).await, 1);
        assert!(
            fx.last_call("sendMessage")["text"]
                .as_str()
                .unwrap()
                .contains("永久封鎖")
        );
        (fx, directory)
    };
    let (fx, _directory) = tokio::select! {
        result = setup => result,
        () = async { loop { tokio::task::yield_now().await; } } => unreachable!(),
    };
    fx.fake.push_result("deleteMessages", Err(flood(5)));
    let notice = json!({"chat_id":CHAT_ID,"message_ids":[501]});
    advance(19).await;
    assert!(deletes(&fx).is_empty());
    advance(1).await;
    assert_eq!(deletes(&fx), std::slice::from_ref(&notice));
    advance(4).await;
    assert_eq!(deletes(&fx), std::slice::from_ref(&notice));
    advance(1).await;
    assert_eq!(deletes(&fx), [notice.clone(), notice.clone()]);
    advance(600).await;
    assert_eq!(deletes(&fx), [notice.clone(), notice]);
}

#[tokio::test(start_paused = true)]
async fn transient_errors_back_off_one_two_four_seconds_and_stop_after_three_retries() {
    for code in [0, 503, 429] {
        let fx = Fixture::new().await;
        for _ in 0..4 {
            fx.fake
                .push_result("deleteMessages", Err(TgError::new(code, "temporary")));
        }
        fx.verifier.delete_later(CHAT_ID, vec![11, 12], 1);
        for (seconds, count) in [(1, 1), (1, 2), (1, 2), (1, 3), (3, 3), (1, 4), (600, 4)] {
            advance(seconds).await;
            assert_eq!(
                deletes(&fx),
                vec![json!({"chat_id":CHAT_ID,"message_ids":[11,12]}); count],
                "code {code}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn competing_deletions_respect_an_extended_chat_cooldown() {
    let fx = Fixture::new().await;
    fx.fake.push_result("deleteMessages", Err(flood(5)));
    fx.fake.push_result("deleteMessages", Err(flood(7)));
    fx.verifier.delete_later(CHAT_ID, vec![11], 1);
    fx.verifier.delete_later(CHAT_ID, vec![12], 2);
    for (seconds, expected) in [(1, 1), (1, 1), (3, 1), (1, 2), (6, 2), (1, 4)] {
        advance(seconds).await;
        assert_eq!(deletes(&fx).len(), expected);
    }
    let calls = deletes(&fx);
    for id in [11, 12] {
        assert!(calls[2..].contains(&json!({"chat_id":CHAT_ID,"message_ids":[id]})));
    }
}

#[tokio::test(start_paused = true)]
async fn a_final_rate_limit_still_delays_the_next_batch_in_only_that_chat() {
    const OTHER: i64 = -1001234567891;
    let fx = Fixture::new().await;
    for error in [flood(1), flood(1), flood(1), flood(45)] {
        fx.fake.push_result("deleteMessages", Err(error));
    }
    fx.verifier.delete_later(CHAT_ID, vec![11], 1);
    fx.verifier.delete_later(OTHER, vec![13], 5);
    for _ in 0..4 {
        advance(1).await;
    }
    assert_eq!(deletes(&fx), vec![json!({"chat_id":CHAT_ID,"message_ids":[11]}); 4]);
    // The previous task has exited. Pruning idle entries must preserve its final cooldown.
    fx.verifier.delete_later(CHAT_ID, vec![12], 1);
    advance(1).await;
    assert_eq!(deletes(&fx).len(), 5);
    assert_eq!(
        fx.last_call("deleteMessages"),
        json!({"chat_id":OTHER,"message_ids":[13]})
    );
    advance(43).await;
    assert_eq!(deletes(&fx).len(), 5);
    advance(1).await;
    assert_eq!(deletes(&fx).len(), 6);
    assert_eq!(
        fx.last_call("deleteMessages"),
        json!({"chat_id":CHAT_ID,"message_ids":[12]})
    );
}

#[tokio::test(start_paused = true)]
async fn each_retry_uses_the_remaining_budget_from_the_original_deadline() {
    let fx = Fixture::new().await;
    fx.fake.push_result("deleteMessages", Err(flood(590)));
    fx.fake.push_result("deleteMessages", Err(flood(11)));
    fx.verifier.delete_later(CHAT_ID, vec![11], 20);
    advance(20).await;
    advance(589).await;
    assert_eq!(deletes(&fx).len(), 1);
    advance(1).await;
    assert_eq!(deletes(&fx).len(), 2);
    advance(11).await;
    assert_eq!(deletes(&fx).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn permanent_failures_and_unaffordable_delays_are_not_retried() {
    for result in [
        Err(TgError::new(400, "bad request")),
        Err(TgError::new(403, "forbidden")),
        Ok(json!(false)),
        Err(flood(u64::MAX)),
    ] {
        let fx = Fixture::new().await;
        fx.fake.push_result("deleteMessages", result);
        fx.verifier.delete_later(CHAT_ID, vec![11], 1);
        advance(1).await;
        advance(700).await;
        assert_eq!(deletes(&fx), [json!({"chat_id":CHAT_ID,"message_ids":[11]})]);
    }
}

#[tokio::test(start_paused = true)]
async fn empty_deletes_are_skipped_and_large_batches_split_at_one_hundred() {
    let fx = Fixture::new().await;
    fx.verifier.delete_later(CHAT_ID, vec![], 1);
    let ids: Vec<_> = (1..=101).collect();
    fx.verifier.delete_later(CHAT_ID, ids.clone(), 1);
    advance(1).await;
    let calls = deletes(&fx);
    assert_eq!(calls.len(), 2);
    for batch in ids.chunks(100) {
        assert!(calls.contains(&json!({"chat_id":CHAT_ID,"message_ids":batch})));
    }
}

#[tokio::test(start_paused = true)]
async fn cancelling_background_stops_a_pending_retry_and_a_scheduled_delete() {
    let fx = Fixture::new().await;
    fx.fake.push_result("deleteMessages", Err(flood(5)));
    fx.verifier.delete_later(CHAT_ID, vec![11], 1);
    fx.verifier.delete_later(CHAT_ID, vec![12], 2);
    advance(1).await;
    fx.verifier.cancel_background().await;
    advance(600).await;
    assert_eq!(deletes(&fx), [json!({"chat_id":CHAT_ID,"message_ids":[11]})]);
}
