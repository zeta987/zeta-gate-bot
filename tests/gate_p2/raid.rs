use tokio::sync::Barrier;

use super::*;

const SECOND_CHAT: i64 = -1001234567891;
const ADMIN_CHAT: i64 = -1002345678901;
const NOTICE_ID: i64 = 801;

fn group(id: i64) -> Chat {
    Chat::from_raw(json!({"id":id,"type":"supergroup","title":"Example Group"}))
}

fn user(id: i64) -> User {
    User::from_raw(json!({"id":id,"first_name":"Example"}))
}

async fn join(fx: &Fixture, chat: i64, id: i64) {
    let raw = user(id).raw;
    fx.dispatcher()
        .dispatch(Update::from_raw(json!({"update_id":id,"chat_member":{
            "chat":group(chat).raw, "from":raw, "date":fx.clock.unix_seconds(),
            "old_chat_member":{"status":"left","user":raw},
            "new_chat_member":{"status":"member","user":raw}
        }})))
        .await;
}

fn calls(fx: &Fixture, name: &str, chat: i64) -> Vec<Value> {
    fx.fake
        .calls()
        .into_iter()
        .filter_map(|(method, body)| (method == name && body["chat_id"] == chat).then_some(body))
        .collect()
}

fn is_gate_prompt(body: &Value) -> bool {
    body["reply_markup"]["inline_keyboard"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .any(|button| {
            button["callback_data"]
                .as_str()
                .is_some_and(|data| data.starts_with("g:"))
        })
}

fn prompt_count(fx: &Fixture, chat: i64) -> usize {
    calls(fx, "sendMessage", chat)
        .iter()
        .filter(|body| is_gate_prompt(body))
        .count()
}

fn notices(fx: &Fixture) -> Vec<Value> {
    calls(fx, "sendMessage", CHAT_ID)
        .into_iter()
        .filter(|body| {
            body["text"]
                .as_str()
                .is_some_and(|text| text.contains("A large number of accounts are joining at once"))
        })
        .collect()
}

fn deleted_notice(fx: &Fixture, message_id: i64) -> bool {
    calls(fx, "deleteMessage", CHAT_ID)
        .iter()
        .any(|body| body["message_id"] == message_id)
        || calls(fx, "deleteMessages", CHAT_ID).iter().any(|body| {
            body["message_ids"]
                .as_array()
                .is_some_and(|ids| ids.contains(&json!(message_id)))
        })
}

fn limited(retry_after: u64) -> TgError {
    TgError {
        retry_after: Some(retry_after),
        ..TgError::new(429, "fixture rate limit")
    }
}

async fn fixture(options: &[(&str, &str)]) -> Fixture {
    Fixture::with_options(
        Db::open(":memory:").await.unwrap(),
        "http://127.0.0.1:1",
        "log",
        options,
    )
}

async fn assert_removal(fx: &Fixture, id: i64) {
    assert!(calls(fx, "banChatMember", CHAT_ID).contains(&json!({
        "chat_id":CHAT_ID,"user_id":id,"until_date":fx.clock.unix_seconds() + 60
    })));
    assert!(fx.db.active_session(CHAT_ID, id).await.unwrap().is_none());
    assert!(fx.db.ban_record(CHAT_ID, id).await.unwrap().is_none());
    assert_eq!(fx.db.failures_since(CHAT_ID, id, NOW as i64 - 1).await.unwrap(), 0);
}

#[tokio::test]
async fn default_minute_threshold_activates_only_the_affected_group() {
    let fx = Fixture::new().await;
    for id in 100..110 {
        assert!(fx.verifier.active_raids().await.unwrap().is_empty());
        join(&fx, CHAT_ID, id).await;
    }
    join(&fx, SECOND_CHAT, 110).await;
    let raids = fx.verifier.active_raids().await.unwrap();
    assert_eq!(raids.len(), 1);
    assert_eq!(raids[0].chat_id, CHAT_ID);
    assert!(!raids[0].manual);
    assert_eq!(raids[0].trigger, "minute");
    assert_eq!(raids[0].started_at, fx.clock.unix_seconds());
    assert_eq!(prompt_count(&fx, CHAT_ID), 9);
    assert_eq!(prompt_count(&fx, SECOND_CHAT), 1);
    assert!(calls(&fx, "banChatMember", SECOND_CHAT).is_empty());
    assert_removal(&fx, 109).await;
    join(&fx, CHAT_ID, 110).await;
    assert_removal(&fx, 110).await;
    assert_eq!(prompt_count(&fx, CHAT_ID), 9);
    assert_eq!(notices(&fx).len(), 1);
}

async fn three_batches_of_five_joins(fx: &Fixture) {
    for batch in 0..3 {
        if batch > 0 {
            fx.clock.advance(Duration::from_secs(60));
        }
        for id in (100 + batch * 5)..(105 + batch * 5) {
            assert!(fx.verifier.active_raids().await.unwrap().is_empty());
            join(fx, CHAT_ID, id).await;
        }
    }
}

#[tokio::test]
async fn five_minute_trigger_requires_resolved_outcomes() {
    let fx = Fixture::new().await;
    three_batches_of_five_joins(&fx).await;
    assert_eq!(prompt_count(&fx, CHAT_ID), 15);
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 0);
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());
    assert!(notices(&fx).is_empty());
}

#[tokio::test]
async fn ten_healthy_timeouts_open_five_minute_raid_on_sweep() {
    let server = mock_cap().await;
    let admin_chat = ADMIN_CHAT.to_string();
    let fx = Fixture::with_options(
        Db::open(":memory:").await.unwrap(),
        &server.uri(),
        "log",
        &[("ADMIN_CHAT_ID", &admin_chat)],
    );
    fx.verifier.bootstrap_cap().await.unwrap();
    for batch in 0..2 {
        for id in (42 + batch * 5)..(47 + batch * 5) {
            join(&fx, CHAT_ID, id).await;
        }
        fx.clock.advance(Duration::from_secs(60));
    }
    let started = fx.db.active_session(CHAT_ID, 51).await.unwrap().unwrap();
    fx.db.set_user_chat(&started.sid, 51).await.unwrap();

    three_batches_of_five_joins(&fx).await;
    let in_flight = fx.db.active_session(CHAT_ID, 100).await.unwrap().unwrap();
    fx.clock.advance(Duration::from_secs(60));
    assert_eq!(timeout_sweep_tick(&fx).await, 5);
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());

    fx.clock.advance(Duration::from_secs(60));
    assert_eq!(timeout_sweep_tick(&fx).await, 5);
    let raid = fx.verifier.active_raids().await.unwrap().pop().unwrap();
    assert_eq!(raid.trigger, "five_minutes");
    assert_eq!(raid.started_at, fx.clock.unix_seconds());
    assert_eq!(notices(&fx).len(), 1);
    let admin_sends = calls(&fx, "sendMessage", ADMIN_CHAT);
    assert_eq!(admin_sends.len(), 1);
    assert_eq!(
        admin_sends[0]["text"],
        texts::raid_start_card(CHAT_ID, "five_minutes", Some(15))
    );
    assert!(fx.db.get_session(&in_flight.sid).await.unwrap().unwrap().active());
    assert_eq!(
        fx.db.get_session(&started.sid).await.unwrap().unwrap().status,
        "expired"
    );
    assert_eq!(calls(&fx, "banChatMember", CHAT_ID).len(), 10);

    fx.verifier.sweep_once().await.unwrap();
    let removed = fx.db.get_session(&in_flight.sid).await.unwrap().unwrap();
    assert_eq!(removed.status, "cancelled");
    assert_eq!(removed.reason.as_deref(), Some("raid"));
    assert_eq!(fx.verifier.active_raids().await.unwrap()[0].silent_removals, 15);
    assert_eq!(notices(&fx).len(), 1);
}

#[tokio::test]
async fn five_minute_trigger_checks_pass_ratio_on_join() {
    for (passes, expected) in [(2, true), (3, false)] {
        let fx = Fixture::new().await;
        for (index, id) in (42..52).enumerate() {
            if index == 5 {
                fx.clock.advance(Duration::from_secs(60));
            }
            join(&fx, CHAT_ID, id).await;
            let session = fx.db.active_session(CHAT_ID, id).await.unwrap().unwrap();
            if index == 0 {
                fx.verifier
                    .on_member_changed(CHAT_ID, &member("member"), Some(GATE_MODERATOR_ID), true)
                    .await
                    .unwrap();
                assert_eq!(fx.db.get_session(&session.sid).await.unwrap().unwrap().status, "passed");
            } else if index < passes {
                assert!(fx.verifier.finalize_pass(&session, None, None).await.unwrap());
            } else if index == passes {
                fx.fake.push_result("getChatMember", Ok(gate_moderator()));
                press_gate_remove(&fx, &session).await;
                assert_eq!(fx.db.get_session(&session.sid).await.unwrap().unwrap().status, "failed");
            } else {
                assert!(
                    fx.verifier
                        .finalize_fail(&session, "example", None, false, None)
                        .await
                        .unwrap()
                        > 0
                );
            }
        }

        fx.clock.advance(Duration::from_secs(300));
        three_batches_of_five_joins(&fx).await;
        let raids = fx.verifier.active_raids().await.unwrap();
        if expected {
            assert_eq!(raids[0].trigger, "five_minutes");
            assert_removal(&fx, 114).await;
        } else {
            assert!(raids.is_empty());
            assert_eq!(notices(&fx).len(), 0);
        }
    }
}

#[tokio::test]
async fn only_explicit_cap_rejections_count_as_failed_gate_outcomes() {
    for (status, error, activates) in [
        (200, "Invalid solution", true),
        (500, "Invalid solution", false),
        (200, "Token expired", false),
    ] {
        let server = mock_cap().await;
        let fx = Fixture::with_options(
            Db::open(":memory:").await.unwrap(),
            &server.uri(),
            "log",
            &[
                ("MAX_CAP_ATTEMPTS", "1"),
                ("RAID_JOINS_PER_5_MINUTES", "2"),
                ("RAID_MIN_RESOLVED_OUTCOMES", "1"),
            ],
        );
        fx.verifier.bootstrap_cap().await.unwrap();
        let session = fx.direct(None).await;
        Mock::given(method("POST"))
            .and(path("/example-site/siteverify"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({"success":false,"error":error})))
            .expect(1)
            .mount(&server)
            .await;
        let bucket = "192.0.2.4";
        let token = "example-token";
        let page = fx
            .verifier
            .open_page(&session.sid, SIGNED_USER, bucket, "example", None)
            .await
            .unwrap();
        fx.db
            .bind(&digest(token), "token", &session.sid, fx.clock.unix_seconds())
            .await
            .unwrap();
        let result = fx
            .verifier
            .complete(page["pt"].as_str().unwrap(), token, bucket)
            .await
            .unwrap();
        assert_eq!(result["status"], "failed");
        join(&fx, CHAT_ID, 43).await;
        let raids = fx.verifier.active_raids().await.unwrap();
        assert_eq!(
            raids.first().map(|raid| raid.trigger.as_str()),
            activates.then_some("five_minutes")
        );
    }
}

#[tokio::test]
async fn undelivered_late_and_cap_down_timeouts_do_not_resolve_for_raid() {
    for scenario in ["undelivered", "late", "cap_down"] {
        let server = mock_cap().await;
        let fx = Fixture::with_db(Db::open(":memory:").await.unwrap(), &server.uri(), "log");
        fx.verifier.bootstrap_cap().await.unwrap();
        for batch in 0..2 {
            for id in (42 + batch * 5)..(47 + batch * 5) {
                if scenario == "undelivered" {
                    fx.fake.push_result("sendMessage", Err(TgError::new(403, "example")));
                }
                join(&fx, CHAT_ID, id).await;
                let session = fx.db.active_session(CHAT_ID, id).await.unwrap().unwrap();
                if scenario == "late" {
                    fx.db
                        .set_delivered_prompt(&session.sid, session.prompt_message_id.unwrap(), session.created_at + 6)
                        .await
                        .unwrap();
                }
            }
            fx.clock.advance(Duration::from_secs(60));
        }
        if scenario == "cap_down" {
            let _outage = Mock::given(method("GET"))
                .and(path("/health"))
                .respond_with(ResponseTemplate::new(503))
                .with_priority(1)
                .expect(1..)
                .mount_as_scoped(&server)
                .await;
            fx.verifier.probe_cap_health().await;
        }

        three_batches_of_five_joins(&fx).await;
        fx.clock.advance(Duration::from_secs(120));
        assert_eq!(timeout_sweep_tick(&fx).await, 10, "{scenario}");
        assert!(fx.verifier.active_raids().await.unwrap().is_empty(), "{scenario}");
        assert!(notices(&fx).is_empty());
    }
}

#[tokio::test]
async fn one_account_rejoining_repeatedly_does_not_activate_raid_mode() {
    let fx = Fixture::new().await;
    let raw = user(1_000_001).raw;
    for update in 0..20 {
        fx.dispatcher()
            .dispatch(Update::from_raw(json!({"update_id":9_000 + update,"chat_member":{
                "chat":group(CHAT_ID).raw, "from":raw, "date":fx.clock.unix_seconds(),
                "old_chat_member":{"status":"left","user":raw},
                "new_chat_member":{"status":"member","user":raw}
            }})))
            .await;
        fx.clock.advance(Duration::from_secs(2));
    }
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());
    assert!(notices(&fx).is_empty());
    for id in 1_000_002..1_000_010 {
        join(&fx, CHAT_ID, id).await;
    }
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());
    join(&fx, CHAT_ID, 1_000_010).await;
    let raids = fx.verifier.active_raids().await.unwrap();
    assert_eq!(raids.len(), 1);
    assert_eq!(raids[0].trigger, "minute");
}

#[tokio::test]
async fn ordinary_day_peaking_at_three_per_minute_and_five_per_five_minutes_does_not_activate() {
    let fx = Fixture::new().await;
    let mut joins = 0;
    for cycle in (0..86_400).step_by(301) {
        for (elapsed, count) in [(cycle, 3), (cycle + 240, 2)] {
            if elapsed >= 86_400 {
                break;
            }
            fx.clock.set(UNIX_EPOCH + Duration::from_secs(NOW + elapsed));
            fx.verifier.sweep_once().await.unwrap();
            for _ in 0..count {
                join(&fx, CHAT_ID, 1000 + joins).await;
                joins += 1;
            }
        }
    }
    fx.clock.set(UNIX_EPOCH + Duration::from_secs(NOW + 86_400));
    fx.verifier.sweep_once().await.unwrap();
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());
    assert!(notices(&fx).is_empty());
    assert_eq!(prompt_count(&fx, CHAT_ID), joins as usize);
}

#[tokio::test]
async fn restarting_raid_after_manual_off_reports_the_exact_window_count() {
    let admin_chat = ADMIN_CHAT.to_string();
    let fx = fixture(&[("ADMIN_CHAT_ID", &admin_chat)]).await;
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    for id in 100..120 {
        join(&fx, CHAT_ID, id).await;
    }
    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());
    fx.verifier.sweep_once().await.unwrap();
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());
    join(&fx, CHAT_ID, 120).await;
    assert_eq!(
        calls(&fx, "sendMessage", ADMIN_CHAT).last().unwrap()["text"],
        format!("🚨 群組 <code>{CHAT_ID}</code> 進入突襲模式：1 分鐘內 21 人加入")
    );
}

#[tokio::test]
async fn lone_prompt_429_does_not_activate_raid_mode() {
    let fx = Fixture::new().await;
    for id in 42..46 {
        join(&fx, SECOND_CHAT, id).await;
    }
    fx.fake.push_result("sendMessage", Err(limited(60)));
    join(&fx, CHAT_ID, USER_ID).await;
    assert_eq!(prompt_count(&fx, CHAT_ID), 1);
    assert!(fx.active().await.prompt_message_id.is_none());
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());
}

#[tokio::test]
async fn prompt_429_at_five_recent_distinct_joiners_opens_raid_mode() {
    let fx = Fixture::new().await;
    join(&fx, CHAT_ID, 42).await;
    fx.clock.advance(Duration::from_secs(60));
    for id in [43, 44, 45, 46, 46] {
        join(&fx, CHAT_ID, id).await;
    }
    fx.fake.push_result("sendMessage", Err(limited(60)));
    join(&fx, CHAT_ID, 46).await;
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());

    fx.fake.push_result("sendMessage", Err(TgError::new(429, "example")));
    join(&fx, CHAT_ID, 47).await;
    let raids = fx.verifier.active_raids().await.unwrap();
    assert_eq!(raids.len(), 1);
    assert_eq!(raids[0].trigger, "rate_limit");
    assert_eq!(notices(&fx).len(), 1);
}

struct ConcurrentRateLimit {
    fake: Arc<FakeTelegram>,
    both_prompts: Barrier,
}

impl TelegramApi for ConcurrentRateLimit {
    fn call_raw<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
        Box::pin(async move {
            let affected_prompt = method == "sendMessage" && body["chat_id"] == CHAT_ID && is_gate_prompt(&body);
            let sent = self.fake.call_raw(method, body).await;
            if affected_prompt {
                self.both_prompts.wait().await;
                return Err(limited(60));
            }
            sent
        })
    }
}

#[tokio::test]
async fn concurrent_prompt_rate_limits_do_not_retry_or_duplicate_the_raid() {
    let mut fx = fixture(&[("RAID_RATE_LIMIT_MIN_JOINS_PER_MINUTE", "2")]).await;
    fx.replace_telegram(Arc::new(ConcurrentRateLimit {
        fake: fx.fake.clone(),
        both_prompts: Barrier::new(2),
    }));

    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(join(&fx, CHAT_ID, 42), join(&fx, CHAT_ID, 43));
    })
    .await
    .expect("both affected joins must finish without waiting for the prompt retry");
    join(&fx, SECOND_CHAT, 42).await;
    assert_eq!(prompt_count(&fx, CHAT_ID), 2);
    assert_eq!(prompt_count(&fx, SECOND_CHAT), 1);
    assert_eq!(notices(&fx).len(), 1);
    let raids = fx.verifier.active_raids().await.unwrap();
    assert_eq!(raids.len(), 1);
    assert_eq!(raids[0].trigger, "rate_limit");
    fx.verifier.sweep_once().await.unwrap();
    assert_removal(&fx, 42).await;
    assert_removal(&fx, 43).await;
}

#[tokio::test]
async fn raid_notice_has_one_deferred_attempt_and_is_deleted_on_end() {
    for retry_succeeds in [false, true] {
        let fx = Fixture::new().await;
        fx.fake.push_result("sendMessage", Err(limited(30)));
        fx.verifier.raid_on(CHAT_ID).await.unwrap();
        assert_eq!(notices(&fx).len(), 1);
        fx.clock.advance(Duration::from_secs(29));
        fx.verifier.sweep_once().await.unwrap();
        assert_eq!(notices(&fx).len(), 1);

        fx.fake.push_result(
            "sendMessage",
            if retry_succeeds {
                Ok(json!({"message_id":NOTICE_ID,"chat":{"id":CHAT_ID}}))
            } else {
                Err(limited(30))
            },
        );
        tokio::time::pause();
        fx.clock.advance(Duration::from_secs(1));
        fx.verifier.sweep_once().await.unwrap();
        let attempts = notices(&fx);
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0]["text"], attempts[1]["text"]);
        let notice = attempts[0]["text"].as_str().unwrap();
        assert!(notice.lines().next().unwrap().contains("偵測到大量帳號同時加入"));
        assert!(
            notice
                .lines()
                .nth(1)
                .unwrap()
                .contains("A large number of accounts are joining at once")
        );

        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::task::yield_now().await;
        fx.clock.advance(Duration::from_secs(61));
        fx.verifier.sweep_once().await.unwrap();
        assert_eq!(notices(&fx).len(), 2);
        assert!(!deleted_notice(&fx, NOTICE_ID));
        assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());
        assert_eq!(deleted_notice(&fx, NOTICE_ID), retry_succeeds);
        tokio::time::resume();
    }
}

#[tokio::test]
async fn activation_removes_unstarted_sessions_and_keeps_both_ways_of_starting() {
    let fx = Fixture::new().await;
    let unstarted = fx.direct(None).await;
    join(&fx, CHAT_ID, 43).await;
    let chat_started = fx.db.active_session(CHAT_ID, 43).await.unwrap().unwrap();
    fx.db.set_user_chat(&chat_started.sid, 43).await.unwrap();
    join(&fx, CHAT_ID, 44).await;
    let page_started = fx.db.active_session(CHAT_ID, 44).await.unwrap().unwrap();
    fx.db
        .set_page_token(&page_started.sid, &digest("example-page"), "192.0.2.1", "example")
        .await
        .unwrap();

    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    fx.verifier.sweep_once().await.unwrap();
    let removed = fx.db.get_session(&unstarted.sid).await.unwrap().unwrap();
    assert!(!removed.active());
    assert_eq!(removed.reason.as_deref(), Some("raid"));
    assert_removal(&fx, USER_ID).await;
    assert!(
        calls(&fx, "deleteMessage", CHAT_ID)
            .iter()
            .any(|body| body["message_id"].as_i64() == unstarted.prompt_message_id)
    );
    for session in [chat_started, page_started] {
        assert!(fx.db.get_session(&session.sid).await.unwrap().unwrap().active());
        assert!(fx.verifier.finalize_pass(&session, None, None).await.unwrap());
        assert_eq!(fx.db.get_session(&session.sid).await.unwrap().unwrap().status, "passed");
    }
    assert_eq!(calls(&fx, "banChatMember", CHAT_ID).len(), 1);
}

#[tokio::test]
async fn background_raid_removal_continues_during_a_blocked_cap_health_probe() {
    let server = MockServer::start().await;
    let probe = Arc::new(Notify::new());
    let observed = probe.clone();
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(move |_: &wiremock::Request| {
            observed.notify_one();
            ResponseTemplate::new(200).set_delay(Duration::from_secs(30))
        })
        .mount(&server)
        .await;
    let fx = Fixture::with_db(Db::open(":memory:").await.unwrap(), &server.uri(), "log");
    let session = fx.direct(None).await;
    let verifier = fx.verifier.clone();
    let sweeper = tokio::spawn(async move { verifier.run_sweeper(Duration::from_millis(10)).await });
    tokio::time::timeout(Duration::from_secs(5), probe.notified())
        .await
        .unwrap();
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    let removed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !calls(&fx, "banChatMember", CHAT_ID).is_empty() {
                break fx.db.get_session(&session.sid).await.unwrap().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    sweeper.abort();
    assert_eq!(
        removed.expect("raid removal must not wait for capd").reason.as_deref(),
        Some("raid")
    );
    assert_removal(&fx, USER_ID).await;
}

#[tokio::test]
async fn raid_suppresses_timeout_notices_only_while_active_and_blocks_strikes_after_overlap() {
    let server = mock_cap().await;
    let (fx, directory) = timeout_fixture(&server).await;
    let started = fx.direct(None).await;
    dispatch_start(&fx, &started).await;
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    let group_sends = calls(&fx, "sendMessage", CHAT_ID).len();
    assert_eq!(sweep_until(&fx, started.expires_at).await, 1);
    assert_eq!(calls(&fx, "sendMessage", CHAT_ID).len(), group_sends);
    assert_eq!(timeout_evidence(&directory, &started), (0, None));

    let overlap = fx.clock.unix_seconds();
    fx.clock.advance(Duration::from_secs(1));
    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());
    // Seed identical unstarted sessions with a delivered prompt. The affected one
    // was created during the raid and is still pending when it reaches its deadline.
    for (chat, sid) in [(CHAT_ID, "affected"), (SECOND_CHAT, "unaffected")] {
        fx.db
            .create_session(NewSession {
                sid,
                kind: "direct",
                chat_id: chat,
                chat_title: "Example Group",
                user_id: 43,
                user_name: "Example",
                now: overlap,
                expires_at: overlap + 45,
                query_id: None,
                user_chat_id: None,
                restore_perms: None,
            })
            .await
            .unwrap();
        fx.db.set_delivered_prompt(sid, 22, overlap).await.unwrap();
    }
    assert_eq!(sweep_until(&fx, overlap + 45).await, 2);
    let affected = fx.db.get_session("affected").await.unwrap().unwrap();
    let unaffected = fx.db.get_session("unaffected").await.unwrap().unwrap();
    assert_eq!(timeout_evidence(&directory, &affected), (0, None));
    assert_eq!(timeout_evidence(&directory, &unaffected), (1, Some(overlap + 45)));
    assert_eq!(
        calls(&fx, "sendMessage", CHAT_ID).last().unwrap()["text"],
        texts::expired_notice(&texts::mention(43, "Example"), 60)
    );
}

#[tokio::test]
async fn automatic_end_requires_duration_and_low_recent_activity_but_manual_mode_waits() {
    let fx = fixture(&[
        ("RAID_JOINS_PER_MINUTE", "2"),
        ("RAID_END_BELOW_JOINS_PER_5_MINUTES", "2"),
    ])
    .await;
    join(&fx, CHAT_ID, 42).await;
    join(&fx, CHAT_ID, 43).await;
    fx.clock.advance(Duration::from_secs(599));
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(fx.verifier.active_raids().await.unwrap().len(), 1);
    join(&fx, CHAT_ID, 44).await;
    join(&fx, CHAT_ID, 45).await;
    fx.clock.advance(Duration::from_secs(1));
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(fx.verifier.active_raids().await.unwrap().len(), 1);
    fx.clock.advance(Duration::from_secs(300));
    fx.verifier.sweep_once().await.unwrap();
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());

    join(&fx, CHAT_ID, 46).await;
    join(&fx, CHAT_ID, 47).await;
    let automatic = fx.verifier.active_raids().await.unwrap().pop().unwrap();
    fx.clock.advance(Duration::from_secs(1));
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    let manual = fx.verifier.active_raids().await.unwrap().pop().unwrap();
    assert!(manual.manual);
    assert_eq!(automatic.started_at, manual.started_at);
    fx.clock.advance(Duration::from_secs(600));
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(fx.verifier.active_raids().await.unwrap().len(), 1);
    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());
    join(&fx, CHAT_ID, 48).await;
    assert!(fx.db.active_session(CHAT_ID, 48).await.unwrap().is_some());
}

async fn dispatch_command(dispatcher: &Dispatcher, fx: &Fixture, chat: i64, id: i64, text: &str) {
    dispatcher
        .dispatch(Update::from_raw(json!({"update_id":id,"message":{
            "chat":group(chat).raw, "from":user(GATE_MODERATOR_ID).raw, "date":fx.clock.unix_seconds(),
            "message_id":id, "text":text
        }})))
        .await;
}

fn reply(fx: &Fixture, chat: i64, id: i64) -> Option<String> {
    calls(fx, "sendMessage", chat)
        .into_iter()
        .find(|body| body["reply_parameters"]["message_id"] == id)
        .map(|body| body["text"].as_str().unwrap().to_owned())
}

fn configure_admin_target(fx: &Fixture, chat: i64) {
    fx.fake.push_result("getChatMember", Ok(gate_moderator()));
    fx.fake.push_result("getChat", Ok(group(chat).raw));
    fx.fake.push_result(
        "getChatMember",
        Ok(json!({"status":"administrator","can_restrict_members":true,"user":{"id":BOT_ID,"is_bot":true}})),
    );
}

#[tokio::test]
async fn raid_commands_use_the_current_group_or_the_admin_chats_explicit_target() {
    let admin_chat = ADMIN_CHAT.to_string();
    let fx = fixture(&[("ADMIN_CHAT_ID", &admin_chat), ("MODERATION_MODE", "off")]).await;
    let dispatcher = fx.dispatcher();
    dispatch_command(&dispatcher, &fx, SECOND_CHAT, 21, "/raid on").await;
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());
    assert!(reply(&fx, SECOND_CHAT, 21).is_some());

    fx.fake.push_result("getChatMember", Ok(gate_moderator()));
    dispatch_command(&dispatcher, &fx, CHAT_ID, 22, "/raid on").await;
    let active = fx.verifier.active_raids().await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].chat_id, CHAT_ID);
    assert!(active[0].manual);

    configure_admin_target(&fx, SECOND_CHAT);
    dispatch_command(&dispatcher, &fx, ADMIN_CHAT, 23, &format!("/raid on {SECOND_CHAT}")).await;
    assert_eq!(fx.verifier.active_raids().await.unwrap().len(), 2);

    dispatch_command(&dispatcher, &fx, CHAT_ID, 24, "/raid status").await;
    let group_status = reply(&fx, CHAT_ID, 24).unwrap();
    assert!(group_status.contains("突襲模式開啟中（手動）"));
    assert!(!group_status.contains(&SECOND_CHAT.to_string()));

    fx.fake.push_result("getChatMember", Ok(gate_moderator()));
    dispatch_command(&dispatcher, &fx, ADMIN_CHAT, 25, "/raid status").await;
    let admin_status = reply(&fx, ADMIN_CHAT, 25).unwrap();
    assert!(admin_status.contains(&CHAT_ID.to_string()));
    assert!(admin_status.contains(&SECOND_CHAT.to_string()));

    configure_admin_target(&fx, SECOND_CHAT);
    dispatch_command(&dispatcher, &fx, ADMIN_CHAT, 26, &format!("/raid off {SECOND_CHAT}")).await;
    let active = fx.verifier.active_raids().await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].chat_id, CHAT_ID);

    dispatch_command(&dispatcher, &fx, CHAT_ID, 27, "/raid off").await;
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());
}

#[tokio::test]
async fn raid_menu_aliases_require_a_fresh_authorized_command_and_an_explicit_review_target() {
    let admin_chat = ADMIN_CHAT.to_string();
    let fx = fixture(&[("ADMIN_CHAT_ID", &admin_chat), ("MODERATION_MODE", "off")]).await;
    let dispatcher = fx.dispatcher();
    dispatch_command(&dispatcher, &fx, SECOND_CHAT, 31, "/raid_on").await;
    dispatch_command(&dispatcher, &fx, CHAT_ID, 32, "/raid_on@another_bot").await;
    dispatcher
        .dispatch(Update::from_raw(json!({"update_id":33,"edited_message":{
            "chat":group(CHAT_ID).raw, "from":user(GATE_MODERATOR_ID).raw, "date":fx.clock.unix_seconds(),
            "message_id":33, "text":"/raid_on"
        }})))
        .await;
    fx.fake.push_result("getChatMember", Ok(gate_moderator()));
    dispatch_command(&dispatcher, &fx, ADMIN_CHAT, 34, "/raid_on").await;
    assert!(reply(&fx, ADMIN_CHAT, 34).unwrap().contains("群組 ID"));
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());

    fx.fake.push_result("getChatMember", Ok(gate_moderator()));
    dispatch_command(&dispatcher, &fx, CHAT_ID, 35, "/raid_on@GATEBOT").await;
    dispatch_command(&dispatcher, &fx, CHAT_ID, 36, "/raid_status").await;
    assert!(reply(&fx, CHAT_ID, 36).unwrap().contains("突襲模式開啟中（手動）"));
    configure_admin_target(&fx, SECOND_CHAT);
    dispatch_command(
        &dispatcher,
        &fx,
        ADMIN_CHAT,
        37,
        &format!("/raid_on@gatebot {SECOND_CHAT}"),
    )
    .await;
    fx.fake.push_result("getChatMember", Ok(gate_moderator()));
    dispatch_command(&dispatcher, &fx, ADMIN_CHAT, 38, "/raid_off").await;
    assert_eq!(fx.verifier.active_raids().await.unwrap().len(), 2);

    configure_admin_target(&fx, SECOND_CHAT);
    dispatch_command(&dispatcher, &fx, ADMIN_CHAT, 39, &format!("/raid_off {SECOND_CHAT}")).await;
    assert_eq!(fx.verifier.active_raids().await.unwrap()[0].chat_id, CHAT_ID);
    dispatch_command(&dispatcher, &fx, CHAT_ID, 40, "/raid_off").await;
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());
}

#[tokio::test]
async fn active_raid_and_notice_survive_restart_and_end_card_reports_counters() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("gate.db");
    let admin_chat = ADMIN_CHAT.to_string();
    let options = [("ADMIN_CHAT_ID", admin_chat.as_str())];
    let fx = Fixture::with_options(Db::open(&path).await.unwrap(), "http://127.0.0.1:1", "log", &options);
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    let start = format!("🚨 群組 <code>{CHAT_ID}</code> 進入突襲模式：管理員手動開啟");
    assert_eq!(calls(&fx, "sendMessage", ADMIN_CHAT)[0]["text"], start);
    assert_eq!(notices(&fx).len(), 1);
    join(&fx, CHAT_ID, 42).await;
    let original = fx.verifier.active_raids().await.unwrap().pop().unwrap();
    assert_eq!(
        (original.joins, original.silent_removals, original.rule_bans),
        (1, 1, 0)
    );
    let notice_id = original.notice_message_id.unwrap();
    fx.db.clone().close().await.unwrap();
    drop(fx);

    let restarted = Fixture::with_options(Db::open(&path).await.unwrap(), "http://127.0.0.1:1", "log", &options);
    restarted.clock.advance(Duration::from_secs(60));
    let active = restarted.verifier.active_raids().await.unwrap().pop().unwrap();
    assert_eq!(
        (active.id, active.chat_id, active.started_at),
        (original.id, CHAT_ID, original.started_at)
    );
    assert!(active.manual);
    assert_eq!(active.notice_message_id, Some(notice_id));
    join(&restarted, CHAT_ID, 43).await;
    assert_removal(&restarted, 43).await;
    restarted.verifier.sweep_once().await.unwrap();
    assert_eq!(prompt_count(&restarted, CHAT_ID), 0);
    assert!(notices(&restarted).is_empty());
    assert!(restarted.verifier.raid_off(CHAT_ID).await.unwrap());
    assert!(deleted_notice(&restarted, notice_id));
    assert_eq!(
        calls(&restarted, "sendMessage", ADMIN_CHAT)[0]["text"],
        format!(
            "✅ 群組 <code>{CHAT_ID}</code> 結束突襲模式，持續 {}。\n加入 2 人｜靜默移出 2 人｜規則封鎖 0 人",
            texts::duration(60)
        )
    );
    assert!(restarted.verifier.active_raids().await.unwrap().is_empty());
}

#[tokio::test]
async fn digest_reports_raid_joiners_as_separate_evidence() {
    let admin_chat = ADMIN_CHAT.to_string();
    let admin_moderation_off = format!("{ADMIN_CHAT}:off");
    let fx = fixture(&[
        ("ADMIN_CHAT_ID", &admin_chat),
        ("MODERATION_MODE_OVERRIDES", &admin_moderation_off),
        ("LEARNER_MODE", "on"),
        ("OPENAI_API_KEY", "fixture-key"),
    ])
    .await;
    join(&fx, CHAT_ID, 42).await;
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    fx.verifier.sweep_once().await.unwrap();
    fx.clock.advance(Duration::from_secs(1));
    join(&fx, CHAT_ID, 43).await;

    let (dispatcher, task) = fx.dispatcher().launch_learner_for_lab("http://127.0.0.1:1");
    let task = task.unwrap();
    fx.fake.push_result("getChatMember", Ok(gate_moderator()));
    dispatch_command(&dispatcher, &fx, ADMIN_CHAT, 31, "/digest").await;
    let diagnostics = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(text) = reply(&fx, ADMIN_CHAT, 31) {
                break text;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(
        diagnostics.contains("管理員移出 0 人、反覆驗證失敗 0 人、逾時未開始驗證 0 人、突襲加入 2 人"),
        "{diagnostics}"
    );
}

fn assert_raid_mute(fx: &Fixture, id: i64) {
    assert_eq!(
        fx.last_call("restrictChatMember"),
        json!({
            "chat_id": CHAT_ID,
            "user_id": id,
            "permissions": zeta_gate::gate::permissions::NO_PERMISSIONS,
            "use_independent_chat_permissions": true,
        })
    );
}

async fn pending_raid_removal(fx: &Fixture, id: i64) -> Session {
    let pending = fx.db.active_session(CHAT_ID, id).await.unwrap().unwrap();
    assert_eq!(pending.kind, "direct");
    assert_eq!(pending.status, "pending");
    assert_eq!(pending.reason.as_deref(), Some("raid_removal_pending"));
    assert!(pending.user_chat_id.is_none());
    assert!(pending.page_token_hash.is_none());
    pending
}

#[tokio::test]
async fn refused_raid_join_is_muted_until_sweep_records_removal() {
    let fx = Fixture::new().await;
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    let raid = fx.verifier.active_raids().await.unwrap().pop().unwrap();
    fx.clock.advance(Duration::from_secs(1));
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    join(&fx, CHAT_ID, USER_ID).await;

    assert_raid_mute(&fx, USER_ID);
    let pending = pending_raid_removal(&fx, USER_ID).await;
    assert!(pending.created_at > raid.started_at);
    assert!(pending.prompt_message_id.is_none());
    assert_eq!(prompt_count(&fx, CHAT_ID), 0);
    assert_eq!(fx.verifier.active_raids().await.unwrap()[0].silent_removals, 0);
    assert_eq!(calls(&fx, "banChatMember", CHAT_ID).len(), 1);

    fx.clock.advance(Duration::from_secs(1));
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(calls(&fx, "banChatMember", CHAT_ID).len(), 2);
    assert_removal(&fx, USER_ID).await;
    let settled = fx.db.get_session(&pending.sid).await.unwrap().unwrap();
    assert_eq!(settled.status, "cancelled");
    assert_eq!(settled.reason.as_deref(), Some("raid"));
    assert_eq!(fx.verifier.active_raids().await.unwrap()[0].silent_removals, 1);
    assert_eq!(prompt_count(&fx, CHAT_ID), 0);
}

#[tokio::test]
async fn stage7_prompted_raid_removal_can_pass_after_raid_ends() {
    let server = mock_cap().await;
    let (fx, _dir) = timeout_fixture(&server).await;
    let session = fx.direct(None).await;
    assert!(session.prompt_message_id.is_some());
    fx.clock.advance(Duration::from_secs(1));
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(pending_raid_removal(&fx, USER_ID).await.sid, session.sid);
    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());
    Mock::given(method("POST"))
        .and(path("/example-site/siteverify"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"success":true})))
        .mount(&server)
        .await;
    let bucket = "192.0.2.4";
    let token = "example-raid-proof";
    let page = fx
        .verifier
        .open_page(&session.sid, SIGNED_USER, bucket, "example", None)
        .await
        .unwrap();
    fx.db
        .bind(&digest(token), "token", &session.sid, fx.clock.unix_seconds())
        .await
        .unwrap();
    let result = fx
        .verifier
        .complete(page["pt"].as_str().unwrap(), token, bucket)
        .await
        .unwrap();
    assert_eq!(
        result["status"], "passed",
        "a pre-raid verification can pass after raid removal was refused"
    );
}

#[tokio::test]
async fn refused_raid_sweep_keeps_preexisting_session_past_deadline_until_manual_end() {
    let server = mock_cap().await;
    let (fx, directory) = timeout_fixture(&server).await;
    let session = fx.direct(None).await;
    assert!(session.prompt_message_id.is_some());
    fx.clock.advance(Duration::from_secs(1));
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    fx.fake
        .push_result("banChatMember", Err(TgError::new(403, "fixture removal denied")));
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 0);
    assert_eq!(pending_raid_removal(&fx, USER_ID).await.sid, session.sid);
    assert_eq!(calls(&fx, "banChatMember", CHAT_ID).len(), 1);

    fx.clock
        .set(UNIX_EPOCH + Duration::from_secs(session.expires_at as u64 + 1));
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    timeout_sweep_tick(&fx).await;
    assert_eq!(pending_raid_removal(&fx, USER_ID).await.sid, session.sid);
    assert_eq!(calls(&fx, "banChatMember", CHAT_ID).len(), 2);
    assert_eq!(timeout_evidence(&directory, &session), (0, None));

    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);
    let settled = fx.db.get_session(&session.sid).await.unwrap().unwrap();
    assert_eq!(settled.status, "expired");
    assert_eq!(settled.reason.as_deref(), Some("timeout"));
    assert_eq!(timeout_evidence(&directory, &session), (0, None));
}

#[tokio::test]
async fn refused_raid_sweep_allows_expiry_after_automatic_end() {
    let server = mock_cap().await;
    let directory = tempfile::tempdir().unwrap();
    let fx = Fixture::with_options(
        Db::open(directory.path().join("gate.db")).await.unwrap(),
        &server.uri(),
        "log",
        &[("VERIFY_TIMEOUT", "45"), ("RAID_JOINS_PER_MINUTE", "2")],
    );
    fx.verifier.bootstrap_cap().await.unwrap();
    let session = fx.direct(None).await;
    fx.clock.advance(Duration::from_secs(1));
    join(&fx, CHAT_ID, USER_ID + 1).await;
    let raid = fx.verifier.active_raids().await.unwrap().pop().unwrap();
    assert!(!raid.manual);

    fx.fake.push_result("banChatMember", Ok(json!(false)));
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(pending_raid_removal(&fx, USER_ID).await.sid, session.sid);
    fx.clock
        .advance(Duration::from_secs(fx.settings.raid_min_seconds as u64));
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    assert_eq!(timeout_sweep_tick(&fx).await, 1);
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());
    let settled = fx.db.get_session(&session.sid).await.unwrap().unwrap();
    assert_eq!(settled.status, "expired");
    assert_eq!(settled.reason.as_deref(), Some("timeout"));
    assert_eq!(timeout_evidence(&directory, &session), (0, None));
}

#[tokio::test]
async fn refused_mute_still_persists_raid_removal() {
    let fx = Fixture::new().await;
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    fx.fake
        .push_result("banChatMember", Err(TgError::new(403, "fixture removal denied")));
    fx.fake.push_result("restrictChatMember", Ok(json!(false)));
    join(&fx, CHAT_ID, USER_ID).await;

    assert_raid_mute(&fx, USER_ID);
    assert!(pending_raid_removal(&fx, USER_ID).await.prompt_message_id.is_none());
    assert_eq!(prompt_count(&fx, CHAT_ID), 0);
    assert_eq!(fx.verifier.active_raids().await.unwrap()[0].silent_removals, 0);
}

#[tokio::test]
async fn refused_threshold_join_is_muted_and_announces_raid() {
    let admin_chat = ADMIN_CHAT.to_string();
    let fx = fixture(&[("ADMIN_CHAT_ID", &admin_chat), ("RAID_JOINS_PER_MINUTE", "2")]).await;
    join(&fx, CHAT_ID, USER_ID).await;
    assert!(fx.verifier.active_raids().await.unwrap().is_empty());
    let trigger = USER_ID + 1;
    fx.fake
        .push_result("banChatMember", Err(TgError::new(403, "fixture removal denied")));
    join(&fx, CHAT_ID, trigger).await;

    assert_raid_mute(&fx, trigger);
    assert!(pending_raid_removal(&fx, trigger).await.prompt_message_id.is_none());
    assert_eq!(prompt_count(&fx, CHAT_ID), 1);
    assert_eq!(notices(&fx).len(), 1);
    let admin_sends = calls(&fx, "sendMessage", ADMIN_CHAT);
    assert_eq!(admin_sends.len(), 1);
    assert_eq!(
        admin_sends[0]["text"],
        texts::raid_start_card(CHAT_ID, "minute", Some(2))
    );
}

#[tokio::test]
async fn pass_after_raid_off_does_not_reopen_from_stale_windows() {
    // Part A: stale minute window must not reopen on sweep after a pass.
    let fx = fixture(&[("RAID_JOINS_PER_MINUTE", "3"), ("RAID_JOINS_PER_5_MINUTES", "15")]).await;
    join(&fx, CHAT_ID, 1_000_001).await;
    let started = fx.db.active_session(CHAT_ID, 1_000_001).await.unwrap().unwrap();
    fx.db.set_user_chat(&started.sid, 1_000_001).await.unwrap();
    join(&fx, CHAT_ID, 1_000_002).await;
    join(&fx, CHAT_ID, 1_000_003).await;
    assert_eq!(fx.verifier.active_raids().await.unwrap()[0].trigger, "minute");
    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());

    assert!(fx.verifier.finalize_pass(&started, None, None).await.unwrap());
    fx.verifier.sweep_once().await.unwrap();
    assert!(
        fx.verifier.active_raids().await.unwrap().is_empty(),
        "a pass after /raid off must not reopen from stale minute joins"
    );

    // Part B: stale five-minute window must not reopen on sweep because a legitimate member passed.
    let fx = fixture(&[
        ("RAID_JOINS_PER_MINUTE", "10"),
        ("RAID_JOINS_PER_5_MINUTES", "3"),
        ("RAID_MIN_RESOLVED_OUTCOMES", "2"),
        ("RAID_MAX_PASS_PERCENT", "50"),
    ])
    .await;
    for id in 1_000_001..=1_000_003 {
        join(&fx, CHAT_ID, id).await;
    }
    let survivor = fx.db.active_session(CHAT_ID, 1_000_003).await.unwrap().unwrap();
    fx.db.set_user_chat(&survivor.sid, 1_000_003).await.unwrap();
    for id in [1_000_001, 1_000_002] {
        let session = fx.db.active_session(CHAT_ID, id).await.unwrap().unwrap();
        assert!(
            fx.verifier
                .finalize_fail(&session, "example", None, false, None)
                .await
                .unwrap()
                > 0
        );
    }
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(fx.verifier.active_raids().await.unwrap()[0].trigger, "five_minutes");
    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());

    assert!(fx.verifier.finalize_pass(&survivor, None, None).await.unwrap());
    fx.verifier.sweep_once().await.unwrap();
    assert!(
        fx.verifier.active_raids().await.unwrap().is_empty(),
        "a pass after /raid off must not reopen from the stale five-minute window"
    );
}

#[tokio::test]
async fn failure_after_raid_off_does_not_reopen_from_stale_minute_window_on_sweep() {
    let fx = fixture(&[
        ("RAID_JOINS_PER_MINUTE", "3"),
        ("RAID_JOINS_PER_5_MINUTES", "15"),
        ("RAID_MIN_RESOLVED_OUTCOMES", "10"),
    ])
    .await;
    join(&fx, CHAT_ID, 1_000_001).await;
    let started = fx.db.active_session(CHAT_ID, 1_000_001).await.unwrap().unwrap();
    fx.db.set_user_chat(&started.sid, 1_000_001).await.unwrap();
    join(&fx, CHAT_ID, 1_000_002).await;
    join(&fx, CHAT_ID, 1_000_003).await;
    assert_eq!(fx.verifier.active_raids().await.unwrap()[0].trigger, "minute");
    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());

    assert!(
        fx.verifier
            .finalize_fail(&started, "example", None, false, None)
            .await
            .unwrap()
            > 0
    );
    fx.verifier.sweep_once().await.unwrap();
    assert!(
        fx.verifier.active_raids().await.unwrap().is_empty(),
        "sweep must evaluate only the five-minute outcome trigger, never the minute trigger"
    );
}

#[tokio::test]
async fn refused_raid_pending_expiry_suppresses_group_notice_queues_restore_and_notifies_admin() {
    let admin_chat = ADMIN_CHAT.to_string();
    let fx = fixture(&[("ADMIN_CHAT_ID", &admin_chat), ("VERIFY_TIMEOUT", "45")]).await;
    fx.verifier.raid_on(CHAT_ID).await.unwrap();

    let prior = ChatMember::from_raw(json!({
        "status": "restricted",
        "user": {"id": 1_000_001, "first_name": "Example"},
        "is_member": true,
        "can_send_messages": true,
        "can_send_polls": true,
        "until_date": NOW as i64 + 3600,
    }));
    fx.fake
        .push_result("banChatMember", Err(TgError::new(403, "fixture removal denied")));
    fx.verifier
        .start_direct(&group(CHAT_ID), &user(1_000_001), Some(&prior))
        .await
        .unwrap();
    let pending = pending_raid_removal(&fx, 1_000_001).await;
    assert_eq!(pending.restore_perms, restriction_snapshot(&prior));

    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());
    let group_sends_before = calls(&fx, "sendMessage", CHAT_ID).len();
    let admin_sends_before = calls(&fx, "sendMessage", ADMIN_CHAT).len();

    fx.clock.advance(Duration::from_secs(46));
    fx.fake
        .push_result("banChatMember", Err(TgError::new(403, "fixture removal denied")));
    fx.fake.push_result(
        "restrictChatMember",
        Err(TgError::new(500, "fixture transient lift fault")),
    );
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);

    let settled = fx.db.get_session(&pending.sid).await.unwrap().unwrap();
    assert_eq!(settled.status, "expired");
    assert_eq!(
        calls(&fx, "sendMessage", CHAT_ID).len(),
        group_sends_before,
        "refused raid-pending expiry must not post a public group notice"
    );
    let admin_sends = calls(&fx, "sendMessage", ADMIN_CHAT);
    assert_eq!(
        admin_sends.len(),
        admin_sends_before + 1,
        "refused raid-pending expiry must send one admin-chat notice"
    );
    assert_eq!(
        admin_sends.last().unwrap()["text"],
        format!(
            "⚠️ 群組 <a href=\"https://web.telegram.org/k/#-1234567890\">Example Group</a> <code>{CHAT_ID}</code> 無法移出突襲期間待處理的 {} <code>1000001</code>，我已嘗試解除禁言，請管理員手動確認。",
            texts::mention(1_000_001, "Example")
        )
    );

    let queued = fx
        .db
        .due_permission_actions(fx.clock.unix_seconds() + 30)
        .await
        .unwrap();
    assert_eq!(
        queued.len(),
        1,
        "refused removal must enqueue mute lift in permission queue"
    );

    fx.clock.advance(Duration::from_secs(30));
    fx.verifier.sweep_once().await.unwrap();
    assert!(fx.db.due_permission_actions(i64::MAX).await.unwrap().is_empty());
    let lifted = fx.last_call("restrictChatMember");
    assert_eq!(lifted["user_id"], 1_000_001);
    assert_eq!(lifted["permissions"]["can_send_messages"], true);
    assert_eq!(lifted["permissions"]["can_send_polls"], true);
    assert_eq!(lifted["permissions"]["can_send_photos"], false);
    assert_eq!(lifted["until_date"], NOW as i64 + 3600);
    assert_eq!(
        calls(&fx, "sendMessage", CHAT_ID).len(),
        group_sends_before,
        "lifting a refused raid-pending mute must not announce a verification pass"
    );
    assert_eq!(calls(&fx, "sendMessage", ADMIN_CHAT).len(), admin_sends_before + 1);
}

#[tokio::test]
async fn refused_raid_pending_expiry_without_restore_lifts_all_and_exhausted_retries_stay_quiet_in_group() {
    let admin_chat = ADMIN_CHAT.to_string();
    let fx = fixture(&[("ADMIN_CHAT_ID", &admin_chat), ("VERIFY_TIMEOUT", "45")]).await;
    fx.verifier.raid_on(CHAT_ID).await.unwrap();

    // Member A: no restore_perms, lift succeeds immediately -> ALL_PERMISSIONS (no probation).
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    join(&fx, CHAT_ID, 1_000_001).await;
    // Member B: joins 1 second later so expiry order is deterministic; both ban and all 5 lift attempts fail.
    fx.clock.advance(Duration::from_secs(1));
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    join(&fx, CHAT_ID, 1_000_002).await;
    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());

    let group_sends_before = calls(&fx, "sendMessage", CHAT_ID).len();
    let admin_sends_before = calls(&fx, "sendMessage", ADMIN_CHAT).len();
    fx.clock.advance(Duration::from_secs(44));
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    fx.fake.push_result("restrictChatMember", Ok(json!(true)));
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);

    let lift_a = calls(&fx, "restrictChatMember", CHAT_ID)
        .into_iter()
        .rev()
        .find(|body| body["user_id"] == 1_000_001)
        .unwrap();
    assert_eq!(lift_a["permissions"], serde_json::to_value(ALL_PERMISSIONS).unwrap());
    assert!(lift_a.get("until_date").is_none());

    fx.clock.advance(Duration::from_secs(1));
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    for _ in 0..5 {
        fx.fake.push_result("restrictChatMember", Ok(json!(false)));
    }
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);

    for delay in [30_u64, 120, 600, 1800] {
        fx.clock.advance(Duration::from_secs(delay));
        fx.verifier.sweep_once().await.unwrap();
    }
    assert!(fx.db.due_permission_actions(i64::MAX).await.unwrap().is_empty());
    assert_eq!(calls(&fx, "sendMessage", CHAT_ID).len(), group_sends_before);
    assert_eq!(calls(&fx, "sendMessage", ADMIN_CHAT).len(), admin_sends_before + 2);
}

#[tokio::test]
async fn raid_pending_preexisting_expiry_uses_60s_removal_and_adds_no_failure() {
    let fx = fixture(&[("VERIFY_TIMEOUT", "45")]).await;
    fx.db.add_failure(CHAT_ID, USER_ID, NOW as i64 - 10).await.unwrap();
    let session = fx.direct(None).await;
    assert!(session.prompt_message_id.is_some());

    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(pending_raid_removal(&fx, USER_ID).await.sid, session.sid);
    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());

    fx.clock.advance(Duration::from_secs(46));
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);

    assert_eq!(
        fx.last_call("banChatMember"),
        json!({
            "chat_id": CHAT_ID,
            "user_id": USER_ID,
            "until_date": fx.clock.unix_seconds() + 60,
        })
    );
    assert_eq!(
        fx.db.failures_since(CHAT_ID, USER_ID, NOW as i64 - 20).await.unwrap(),
        1,
        "expiring a raid_removal_pending session must not add a failure"
    );
    assert_eq!(
        calls(&fx, "sendMessage", CHAT_ID).last().unwrap()["text"],
        texts::expired_notice(&texts::mention(USER_ID, &session.user_name), 60)
    );
}

#[tokio::test]
async fn raid_pending_departure_adds_no_failure() {
    let fx = Fixture::new().await;
    join(&fx, CHAT_ID, 1_000_002).await;
    let preexisting = fx.db.active_session(CHAT_ID, 1_000_002).await.unwrap().unwrap();
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(pending_raid_removal(&fx, 1_000_002).await.sid, preexisting.sid);

    fx.fake.push_result("banChatMember", Ok(json!(false)));
    join(&fx, CHAT_ID, 1_000_001).await;
    let during_raid = pending_raid_removal(&fx, 1_000_001).await;

    for id in [1_000_001, 1_000_002] {
        let raw = user(id).raw;
        fx.dispatcher()
            .dispatch(Update::from_raw(json!({"update_id": 500 + id, "chat_member": {
                "chat": group(CHAT_ID).raw, "from": raw, "date": fx.clock.unix_seconds(),
                "old_chat_member": {"status": "restricted", "is_member": true, "user": raw},
                "new_chat_member": {"status": "left", "user": raw},
            }})))
            .await;
    }

    for (id, sid) in [(1_000_001, during_raid.sid), (1_000_002, preexisting.sid)] {
        let cancelled = fx.db.get_session(&sid).await.unwrap().unwrap();
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(cancelled.reason.as_deref(), Some("left"));
        assert_eq!(
            fx.db.failures_since(CHAT_ID, id, NOW as i64 - 1).await.unwrap(),
            0,
            "leaving while raid_removal_pending must not add a failure for {id}"
        );
    }
    assert!(
        calls(&fx, "deleteMessage", CHAT_ID)
            .iter()
            .any(|body| body["message_id"].as_i64() == preexisting.prompt_message_id)
    );
}

#[tokio::test]
async fn starting_verification_after_raid_clears_raid_removal_pending_via_chat_and_page() {
    // Path A: opening the bot chat after raid ends clears raid_removal_pending so pass counts as a raid outcome.
    let fx = fixture(&[
        ("RAID_JOINS_PER_5_MINUTES", "3"),
        ("RAID_MIN_RESOLVED_OUTCOMES", "2"),
        ("RAID_MAX_PASS_PERCENT", "0"),
    ])
    .await;
    join(&fx, CHAT_ID, 1_000_001).await;
    let first = fx.db.active_session(CHAT_ID, 1_000_001).await.unwrap().unwrap();
    assert!(
        fx.verifier
            .finalize_fail(&first, "example", None, false, None)
            .await
            .unwrap()
            > 0
    );

    join(&fx, CHAT_ID, 1_000_002).await;
    let second = fx.db.active_session(CHAT_ID, 1_000_002).await.unwrap().unwrap();
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(pending_raid_removal(&fx, 1_000_002).await.sid, second.sid);

    let (during_raid_text, during_raid_markup) = fx
        .verifier
        .private_start(&second.sid, &user(1_000_002), 1_000_002)
        .await
        .unwrap();
    assert_eq!(during_raid_text, texts::LINK_INVALID);
    assert!(during_raid_markup.is_none());
    assert_eq!(pending_raid_removal(&fx, 1_000_002).await.sid, second.sid);

    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());
    let (_, markup) = fx
        .verifier
        .private_start(&second.sid, &user(1_000_002), 1_000_002)
        .await
        .unwrap();
    assert!(markup.is_some());
    let cleared = fx.db.get_session(&second.sid).await.unwrap().unwrap();
    assert_eq!(
        cleared.reason, None,
        "opening bot chat after raid must clear raid_removal_pending"
    );
    assert!(fx.verifier.finalize_pass(&cleared, None, None).await.unwrap());

    // A third joiner fails; if the second member's pass was counted, pass ratio is 1/3 > 0% so no raid opens.
    join(&fx, CHAT_ID, 1_000_003).await;
    let third = fx.db.active_session(CHAT_ID, 1_000_003).await.unwrap().unwrap();
    assert!(
        fx.verifier
            .finalize_fail(&third, "example", None, false, None)
            .await
            .unwrap()
            > 0
    );
    fx.verifier.sweep_once().await.unwrap();
    assert!(
        fx.verifier.active_raids().await.unwrap().is_empty(),
        "pass after clearing raid_removal_pending via bot chat must count toward raid pass ratio"
    );

    // Path B: opening the verification page after raid ends clears raid_removal_pending so rejection counts as a raid outcome.
    let server = mock_cap().await;
    let fx = Fixture::with_options(
        Db::open(":memory:").await.unwrap(),
        &server.uri(),
        "log",
        &[
            ("MAX_CAP_ATTEMPTS", "1"),
            ("RAID_JOINS_PER_5_MINUTES", "2"),
            ("RAID_MIN_RESOLVED_OUTCOMES", "1"),
            ("RAID_MAX_PASS_PERCENT", "0"),
        ],
    );
    fx.verifier.bootstrap_cap().await.unwrap();
    let session = fx.direct(None).await;
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(pending_raid_removal(&fx, USER_ID).await.sid, session.sid);

    let bucket = "192.0.2.4";
    assert!(
        fx.verifier
            .open_page(&session.sid, SIGNED_USER, bucket, "example", None)
            .await
            .is_err()
    );
    assert_eq!(pending_raid_removal(&fx, USER_ID).await.sid, session.sid);

    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());
    let page = fx
        .verifier
        .open_page(&session.sid, SIGNED_USER, bucket, "example", None)
        .await
        .unwrap();
    let cleared = fx.db.get_session(&session.sid).await.unwrap().unwrap();
    assert_eq!(
        cleared.reason, None,
        "opening verification page after raid must clear raid_removal_pending"
    );

    Mock::given(method("POST"))
        .and(path("/example-site/siteverify"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"success":false,"error":"Invalid solution"})))
        .expect(1)
        .mount(&server)
        .await;
    let token = "example-token";
    fx.db
        .bind(&digest(token), "token", &session.sid, fx.clock.unix_seconds())
        .await
        .unwrap();
    let result = fx
        .verifier
        .complete(page["pt"].as_str().unwrap(), token, bucket)
        .await
        .unwrap();
    assert_eq!(result["status"], "failed");
    assert_eq!(fx.db.failures_since(CHAT_ID, USER_ID, NOW as i64 - 1).await.unwrap(), 1);

    join(&fx, CHAT_ID, 1_000_004).await;
    let raids = fx.verifier.active_raids().await.unwrap();
    assert_eq!(
        raids.first().map(|raid| raid.trigger.as_str()),
        Some("five_minutes"),
        "explicit rejection after clearing raid_removal_pending via page must count as a raid outcome"
    );
}

#[tokio::test]
async fn refused_raid_pending_expiry_on_preexisting_prompt_deletes_prompt_lifts_mute_and_notifies_admin() {
    let admin_chat = ADMIN_CHAT.to_string();
    let fx = fixture(&[("ADMIN_CHAT_ID", &admin_chat), ("VERIFY_TIMEOUT", "45")]).await;
    let session = fx.direct(None).await;
    let prompt_id = session.prompt_message_id.unwrap();

    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    fx.verifier.sweep_once().await.unwrap();
    assert_eq!(pending_raid_removal(&fx, USER_ID).await.sid, session.sid);
    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());

    let group_sends_before = calls(&fx, "sendMessage", CHAT_ID).len();
    let admin_sends_before = calls(&fx, "sendMessage", ADMIN_CHAT).len();
    fx.clock.advance(Duration::from_secs(46));
    fx.fake
        .push_result("banChatMember", Err(TgError::new(403, "fixture removal denied")));
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);

    assert!(
        calls(&fx, "deleteMessage", CHAT_ID)
            .iter()
            .any(|body| body["message_id"] == prompt_id),
        "pre-raid prompt must be deleted on refused raid-pending expiry"
    );
    assert_eq!(calls(&fx, "sendMessage", CHAT_ID).len(), group_sends_before);
    let admin_sends = calls(&fx, "sendMessage", ADMIN_CHAT);
    assert_eq!(admin_sends.len(), admin_sends_before + 1);
    assert_eq!(
        admin_sends.last().unwrap()["text"],
        format!(
            "⚠️ 群組 <a href=\"https://web.telegram.org/k/#-1234567890\">{}</a> <code>{CHAT_ID}</code> 無法移出突襲期間待處理的 {} <code>{USER_ID}</code>，我已嘗試解除禁言，請管理員手動確認。",
            texts::escape(&session.chat_title),
            texts::mention(USER_ID, &session.user_name)
        )
    );
    let lifted = fx.last_call("restrictChatMember");
    assert_eq!(lifted["user_id"], USER_ID);
    assert_eq!(lifted["permissions"], serde_json::to_value(ALL_PERMISSIONS).unwrap());
    assert!(lifted.get("until_date").is_none());
    assert_eq!(fx.db.failures_since(CHAT_ID, USER_ID, NOW as i64 - 1).await.unwrap(), 0);
}

#[tokio::test]
async fn refused_raid_pending_expiry_preserves_active_moderation_hold() {
    let admin_chat = ADMIN_CHAT.to_string();
    let fx = fixture(&[
        ("ADMIN_CHAT_ID", &admin_chat),
        ("MODERATION_MODE", "shadow"),
        ("VERIFY_TIMEOUT", "45"),
    ])
    .await;
    let original_until = NOW + 36 * 3_600;
    let original = restriction(original_until as i64);
    fx.apply_card_mute(&original).await;
    let mute_until = fx.last_call("restrictChatMember")["until_date"].as_u64().unwrap();
    assert_eq!(mute_until, NOW + 86_400);

    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    fx.clock.advance(Duration::from_secs(10));
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    fx.verifier
        .start_direct(&group(CHAT_ID), &user(USER_ID), Some(&member("member")))
        .await
        .unwrap();
    assert_eq!(
        pending_raid_removal(&fx, USER_ID).await.restore_perms,
        restriction_snapshot(&original)
    );
    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());

    let group_sends_before = calls(&fx, "sendMessage", CHAT_ID).len();
    let admin_sends_before = calls(&fx, "sendMessage", ADMIN_CHAT).len();
    fx.clock.advance(Duration::from_secs(46));
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);

    let reapplied = fx.last_call("restrictChatMember");
    assert_eq!(reapplied["user_id"], USER_ID);
    assert_eq!(
        reapplied["permissions"],
        serde_json::to_value(zeta_gate::gate::permissions::NO_PERMISSIONS).unwrap()
    );
    assert_eq!(reapplied["until_date"], mute_until);
    assert_eq!(calls(&fx, "sendMessage", CHAT_ID).len(), group_sends_before);
    assert_eq!(calls(&fx, "sendMessage", ADMIN_CHAT).len(), admin_sends_before + 1);

    fx.clock.set(UNIX_EPOCH + Duration::from_secs(mute_until));
    fx.verifier.sweep_once().await.unwrap();
    let restored = fx.last_call("restrictChatMember");
    assert_eq!(restored["permissions"]["can_send_messages"], true);
    assert_eq!(restored["until_date"], original_until);
}

#[tokio::test]
async fn unapplied_raid_lift_preserves_restore_for_moderation_mute_and_tracks_admin_mute() {
    // Subcase 1: moderation mute while raid_lift is unapplied snapshots original restore_perms, not our verification mute.
    let fx = fixture(&[("MODERATION_MODE", "shadow"), ("VERIFY_TIMEOUT", "45")]).await;
    let original = restriction(NOW as i64 + 3_600);
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    fx.verifier
        .start_direct(&group(CHAT_ID), &user(USER_ID), Some(&original))
        .await
        .unwrap();
    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());
    fx.clock.advance(Duration::from_secs(46));
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    fx.fake.push_result(
        "restrictChatMember",
        Err(TgError::new(500, "fixture transient lift fault")),
    );
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);
    assert_eq!(fx.db.due_permission_actions(i64::MAX).await.unwrap().len(), 1);

    fx.apply_card_mute(&member("restricted")).await;
    assert!(fx.db.due_permission_actions(i64::MAX).await.unwrap().is_empty());
    let next = fx.direct(Some(&member("member"))).await;
    assert_eq!(next.restore_perms, restriction_snapshot(&original));

    // Subcase 2: admin permanent mute while raid_lift is unapplied is recorded on the expired session for a later rejoin.
    let fx = fixture(&[("VERIFY_TIMEOUT", "45")]).await;
    fx.verifier.raid_on(CHAT_ID).await.unwrap();
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    fx.verifier
        .start_direct(&group(CHAT_ID), &user(USER_ID), Some(&member("member")))
        .await
        .unwrap();
    assert!(fx.verifier.raid_off(CHAT_ID).await.unwrap());
    fx.clock.advance(Duration::from_secs(46));
    fx.fake.push_result("banChatMember", Ok(json!(false)));
    fx.fake.push_result(
        "restrictChatMember",
        Err(TgError::new(500, "fixture transient lift fault")),
    );
    assert_eq!(fx.verifier.sweep_once().await.unwrap(), 1);
    assert_eq!(fx.db.due_permission_actions(i64::MAX).await.unwrap().len(), 1);

    let admin_mute_at = fx.clock.unix_seconds() as u64 + 1;
    fx.dispatch_membership(7, admin_mute_at, member("member"), member("restricted"))
        .await;
    assert!(fx.db.due_permission_actions(i64::MAX).await.unwrap().is_empty());
    let rejoined = fx.direct(Some(&member("restricted"))).await;
    assert_eq!(rejoined.restore_perms, restriction_snapshot(&member("restricted")));
}
