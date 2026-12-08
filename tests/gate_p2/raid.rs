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
                .is_some_and(|text| text.contains("A flood of new accounts is joining"))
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
async fn default_rolling_join_thresholds_activate_only_the_affected_group() {
    for (batches, gap, limit, trigger) in [(1, 0, 10, "minute"), (5, 60, 15, "five_minutes")] {
        let fx = Fixture::new().await;
        let per_batch = limit / batches;
        let mut id = 100;
        for batch in 0..batches {
            if batch != 0 {
                fx.clock.advance(Duration::from_secs(gap));
            }
            for _ in 0..per_batch {
                assert!(fx.verifier.active_raids().await.unwrap().is_empty());
                join(&fx, CHAT_ID, id).await;
                id += 1;
            }
            join(&fx, SECOND_CHAT, id).await;
        }
        let raids = fx.verifier.active_raids().await.unwrap();
        assert_eq!(raids.len(), 1);
        assert_eq!(raids[0].chat_id, CHAT_ID);
        assert!(!raids[0].manual);
        assert_eq!(raids[0].trigger, trigger);
        assert_eq!(raids[0].started_at, fx.clock.unix_seconds());
        assert_eq!(prompt_count(&fx, CHAT_ID), limit - 1);
        assert_eq!(prompt_count(&fx, SECOND_CHAT), batches);
        assert!(calls(&fx, "banChatMember", SECOND_CHAT).is_empty());
        assert_removal(&fx, id - 1).await;
        join(&fx, CHAT_ID, id + 1).await;
        assert_removal(&fx, id + 1).await;
        assert_eq!(prompt_count(&fx, CHAT_ID), limit - 1);
        assert_eq!(notices(&fx).len(), 1);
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
    join(&fx, CHAT_ID, 120).await;
    assert_eq!(
        calls(&fx, "sendMessage", ADMIN_CHAT).last().unwrap()["text"],
        format!("🚨 群組 <code>{CHAT_ID}</code> 進入突襲模式：1 分鐘內 21 人加入")
    );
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
    let mut fx = Fixture::new().await;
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
                .contains("A flood of new accounts is joining")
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
