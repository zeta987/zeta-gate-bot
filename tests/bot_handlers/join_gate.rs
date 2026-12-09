use super::{CHAT, Duration, Harness, NOW, TgError, Value, json};
use zeta_gate::db::{Db, Session};

const JOINER: i64 = 1000001;
const MODERATOR: i64 = 1000002;
const ANOTHER_ADMIN_BOT: i64 = 1000003;
const ANONYMOUS: i64 = 1000004;
const BOT: i64 = 42;

fn person(id: i64) -> Value {
    json!({
        "id": id, "first_name": "alice",
        "is_bot": matches!(id, ANOTHER_ADMIN_BOT | ANONYMOUS | BOT)
    })
}

fn member(id: i64, status: &str) -> Value {
    json!({"status": status, "user": person(id), "is_member": true})
}

fn restriction(until: i64) -> Value {
    json!({
        "status": "restricted", "user": person(JOINER), "is_member": true,
        "until_date": until, "can_send_messages": false
    })
}

async fn member_change(h: &mut Harness, actor: i64, date: i64, old: Value, new: Value) {
    h.update(
        "chat_member",
        json!({
            "chat": super::chat(), "from": person(actor), "date": date,
            "old_chat_member": old, "new_chat_member": new
        }),
    )
    .await;
}

async fn native_join(h: &mut Harness, date: i64) {
    member_change(h, JOINER, date, member(JOINER, "left"), member(JOINER, "member")).await;
}

async fn join_request(h: &mut Harness) -> Session {
    h.update(
        "chat_join_request",
        json!({"chat": super::chat(), "from": person(JOINER), "user_chat_id": JOINER, "date": NOW - 2}),
    )
    .await;
    h.db.active_session(CHAT, JOINER).await.unwrap().unwrap()
}

async fn native_request_admission(h: &mut Harness, date: i64) {
    h.update(
        "chat_member",
        json!({
            "chat": super::chat(), "from": person(MODERATOR), "date": date, "via_join_request": true,
            "old_chat_member": member(JOINER, "left"), "new_chat_member": member(JOINER, "member")
        }),
    )
    .await;
}

async fn service_join(h: &mut Harness, actor: i64, id: i64, date: i64) {
    let mut notice = h.message(actor, "");
    notice["from"] = person(actor);
    notice["date"] = json!(date);
    notice["new_chat_members"] = json!([person(id)]);
    h.update("message", notice).await;
}

async fn lift(h: &mut Harness, actor: i64, old: Value) {
    member_change(h, actor, NOW, old, member(JOINER, "member")).await;
}

fn set_status(h: &Harness, id: i64, status: &'static str) {
    h.api.statuses.lock().unwrap().insert(id, status);
}

async fn button_pass(h: &mut Harness, sid: &str) {
    set_status(h, MODERATOR, "administrator");
    let prompt = h.message(BOT, "Verify");
    h.callback(MODERATOR, &format!("g:p:{sid}"), prompt).await;
}

async fn session(h: &Harness, sid: &str) -> Session {
    h.db.get_session(sid).await.unwrap().unwrap()
}

async fn active_direct(h: &Harness) -> Session {
    let active = h.db.active_session(CHAT, JOINER).await.unwrap().expect("active gate");
    assert_eq!(active.kind, "direct");
    active
}

fn assert_verification_mute(body: &Value) {
    assert_eq!(body["chat_id"], CHAT);
    assert_eq!(body["user_id"], JOINER);
    let permissions = body["permissions"].as_object().unwrap();
    assert_eq!(permissions["can_send_messages"], false);
    assert!(permissions.values().all(|value| value == false));
    assert!(body.get("until_date").is_none());
}

async fn assert_pending_and_remuted(h: &Harness, sid: &str) {
    let current = session(h, sid).await;
    assert_eq!(current.status, "pending");
    assert!(
        !current
            .reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("admin_ui:"))
    );
    let calls = h.calls("restrictChatMember");
    assert_eq!(calls.len(), 2);
    assert_verification_mute(&calls[1]);
}

#[tokio::test]
async fn another_admin_bot_lift_remutes_and_messages_are_deleted() {
    let mut h = Harness::new().await;
    set_status(&h, ANOTHER_ADMIN_BOT, "administrator");
    native_join(&mut h, NOW).await;
    let first = active_direct(&h).await;
    lift(&mut h, ANOTHER_ADMIN_BOT, restriction(0)).await;
    assert_pending_and_remuted(&h, &first.sid).await;

    let mut post = h.message(JOINER, "hello");
    post["from"] = person(JOINER);
    let id = post["message_id"].as_i64().unwrap();
    h.update("message", post).await;
    assert!(h.ids("deleteMessage", "message_id").contains(&id));
}

#[tokio::test]
async fn human_moderator_lift_passes_and_deletes_prompt() {
    let mut h = Harness::new().await;
    set_status(&h, MODERATOR, "administrator");
    native_join(&mut h, NOW).await;
    let first = active_direct(&h).await;
    lift(&mut h, MODERATOR, restriction(0)).await;
    let passed = session(&h, &first.sid).await;
    assert_eq!(passed.status, "passed");
    assert_eq!(passed.reason.unwrap(), format!("admin_ui:{MODERATOR}"));
    assert_eq!(h.calls("restrictChatMember").len(), 1);
    assert_eq!(h.ids("deleteMessage", "message_id"), [first.prompt_message_id.unwrap()]);
}

#[tokio::test]
async fn human_lift_without_current_rights_remutes() {
    let mut h = Harness::new().await;
    native_join(&mut h, NOW).await;
    let first = active_direct(&h).await;
    lift(&mut h, MODERATOR, restriction(0)).await;
    assert_pending_and_remuted(&h, &first.sid).await;
}

#[tokio::test]
async fn human_lift_with_failed_rights_lookup_remutes() {
    let mut h = Harness::new().await;
    set_status(&h, MODERATOR, "administrator");
    native_join(&mut h, NOW).await;
    let first = active_direct(&h).await;
    h.api
        .transport
        .push_result("getChatMember", Err(TgError::new(503, "unavailable")));
    lift(&mut h, MODERATOR, restriction(0)).await;
    assert_pending_and_remuted(&h, &first.sid).await;
}

#[tokio::test]
async fn another_admin_bot_mute_then_lift_restores_unrestricted_after_button_pass() {
    let mut h = Harness::with_config(Db::open(":memory:").await.unwrap(), &[("PROBATION_SECONDS", "0")]).await;
    native_join(&mut h, NOW).await;
    let first = active_direct(&h).await;
    let timed = restriction(NOW + 120);
    member_change(&mut h, ANOTHER_ADMIN_BOT, NOW, restriction(0), timed.clone()).await;
    assert!(session(&h, &first.sid).await.restore_perms.is_some());

    lift(&mut h, ANOTHER_ADMIN_BOT, timed).await;
    assert_pending_and_remuted(&h, &first.sid).await;
    assert!(session(&h, &first.sid).await.restore_perms.is_none());

    member_change(&mut h, BOT, NOW, member(JOINER, "member"), restriction(0)).await;
    assert_pending_and_remuted(&h, &first.sid).await;
    assert!(session(&h, &first.sid).await.restore_perms.is_none());

    button_pass(&mut h, &first.sid).await;
    assert_eq!(session(&h, &first.sid).await.status, "passed");
    let calls = h.calls("restrictChatMember");
    assert_eq!(calls.len(), 3);
    let restore = &calls[2];
    assert_eq!(restore["permissions"]["can_send_messages"], true);
    assert!(
        restore["permissions"]
            .as_object()
            .unwrap()
            .values()
            .all(|value| value == true)
    );
    assert!(restore.get("until_date").is_none());
}

#[tokio::test]
async fn a_redelivered_lift_leaves_the_live_moderator_restriction_in_place() {
    let mut h = Harness::new().await;
    native_join(&mut h, NOW).await;
    let first = active_direct(&h).await;
    let release = json!({
        "update_id": 501, "chat_member": {
            "chat": super::chat(), "from": person(ANOTHER_ADMIN_BOT), "date": NOW,
            "old_chat_member": restriction(0), "new_chat_member": member(JOINER, "member")
        }
    });
    h.dispatcher.dispatch(super::Update::from_raw(release.clone())).await;
    assert_pending_and_remuted(&h, &first.sid).await;

    set_status(&h, JOINER, "restricted");
    member_change(&mut h, MODERATOR, NOW + 1, restriction(0), restriction(NOW + 120)).await;
    let stored = session(&h, &first.sid).await;
    assert!(stored.restore_perms.is_some());
    h.dispatcher.dispatch(super::Update::from_raw(release)).await;
    assert_eq!(session(&h, &first.sid).await.restore_perms, stored.restore_perms);
    assert_eq!(h.calls("restrictChatMember").len(), 2);
}

#[tokio::test]
async fn lift_with_failed_live_lookup_remutes_and_keeps_the_restore_snapshot() {
    let mut h = Harness::new().await;
    native_join(&mut h, NOW).await;
    let first = active_direct(&h).await;
    let timed = restriction(NOW + 120);
    member_change(&mut h, ANOTHER_ADMIN_BOT, NOW, restriction(0), timed.clone()).await;
    let stored = session(&h, &first.sid).await;
    assert!(stored.restore_perms.is_some());
    h.api
        .transport
        .push_result("getChatMember", Err(TgError::new(503, "unavailable")));
    lift(&mut h, ANOTHER_ADMIN_BOT, timed).await;
    assert_pending_and_remuted(&h, &first.sid).await;
    assert_eq!(session(&h, &first.sid).await.restore_perms, stored.restore_perms);
}

#[tokio::test]
async fn anonymous_lift_keeps_gate_until_button_passes() {
    let mut h = Harness::new().await;
    native_join(&mut h, NOW).await;
    let first = active_direct(&h).await;
    lift(&mut h, ANONYMOUS, restriction(0)).await;
    assert_pending_and_remuted(&h, &first.sid).await;
    button_pass(&mut h, &first.sid).await;
    let passed = session(&h, &first.sid).await;
    assert_eq!(passed.status, "passed");
    assert_eq!(passed.reason.unwrap(), format!("admin:{MODERATOR}"));
}

#[tokio::test]
async fn bot_promotion_passes_without_remuting() {
    let mut h = Harness::new().await;
    native_join(&mut h, NOW).await;
    let first = active_direct(&h).await;
    member_change(
        &mut h,
        ANOTHER_ADMIN_BOT,
        NOW,
        restriction(0),
        member(JOINER, "administrator"),
    )
    .await;
    assert_eq!(session(&h, &first.sid).await.status, "passed");
    assert_eq!(h.calls("restrictChatMember").len(), 1);
}

async fn assert_service_gate(h: &Harness, date: i64) {
    let active = active_direct(h).await;
    assert_eq!(active.status, "pending");
    let mutes = h.calls("restrictChatMember");
    assert_eq!(mutes.len(), 1);
    assert_verification_mute(&mutes[0]);
    assert_eq!(h.calls("sendMessage").len(), 1);
    assert!(active.prompt_message_id.is_some());
    let tracked = h.db.get_member(CHAT, JOINER).await.unwrap().unwrap();
    assert_eq!(tracked.source.as_deref(), Some("join"));
    assert_eq!(tracked.joined_at, Some(date));
}

#[tokio::test]
async fn service_message_alone_starts_a_gate_at_telegram_date() {
    let mut h = Harness::new().await;
    service_join(&mut h, JOINER, JOINER, NOW - 60).await;
    assert_service_gate(&h, NOW - 60).await;
}

#[tokio::test]
async fn service_message_gates_even_when_the_live_lookup_fails() {
    let mut h = Harness::new().await;
    h.api
        .transport
        .push_result("getChatMember", Err(TgError::new(503, "unavailable")));
    service_join(&mut h, JOINER, JOINER, NOW).await;
    assert_service_gate(&h, NOW).await;
    assert!(h.ids("getChatMember", "user_id").contains(&JOINER));
}

async fn assert_join_twins(service_first: bool) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("gate.db");
    let mut h = Harness::with_config(Db::open(&path).await.unwrap(), &[]).await;
    if service_first {
        service_join(&mut h, JOINER, JOINER, NOW - 2).await;
    } else {
        native_join(&mut h, NOW - 2).await;
    }
    let first = active_direct(&h).await;
    if service_first {
        native_join(&mut h, NOW).await;
    } else {
        service_join(&mut h, JOINER, JOINER, NOW).await;
    }
    assert_service_gate(&h, NOW - 2).await;
    assert_eq!(active_direct(&h).await.sid, first.sid);
    let reader = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    for query in [
        "SELECT COUNT(*) FROM sessions WHERE chat_id=? AND user_id=?",
        "SELECT COUNT(*) FROM member_joins WHERE chat_id=? AND user_id=?",
    ] {
        let count: i64 = reader.query_row(query, [CHAT, JOINER], |row| row.get(0)).unwrap();
        assert_eq!(count, 1, "{query}");
    }
}

#[tokio::test]
async fn chat_member_then_service_message_is_one_join_episode() {
    assert_join_twins(false).await;
}

#[tokio::test]
async fn service_message_then_chat_member_is_one_join_episode() {
    assert_join_twins(true).await;
}

#[tokio::test]
async fn late_native_twin_does_not_regate_after_service_gate_passes() {
    for offset in [0, 1] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("gate.db");
        let mut h = Harness::with_config(Db::open(&path).await.unwrap(), &[]).await;
        service_join(&mut h, JOINER, JOINER, NOW).await;
        let first = active_direct(&h).await;
        button_pass(&mut h, &first.sid).await;
        assert_eq!(session(&h, &first.sid).await.status, "passed");
        let mutes_and_restores = h.calls("restrictChatMember").len();
        let sends = h.calls("sendMessage").len();

        native_join(&mut h, NOW + offset).await;
        assert!(h.db.active_session(CHAT, JOINER).await.unwrap().is_none());
        assert_eq!(h.calls("restrictChatMember").len(), mutes_and_restores);
        assert_eq!(h.calls("sendMessage").len(), sends);
        let reader = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        for table in ["sessions", "member_joins"] {
            let query = format!("SELECT COUNT(*) FROM {table} WHERE chat_id=? AND user_id=?");
            let count: i64 = reader.query_row(&query, [CHAT, JOINER], |row| row.get(0)).unwrap();
            assert_eq!(count, 1, "{table}, timestamp offset {offset}");
        }
    }
}

#[tokio::test]
async fn native_redelivery_with_an_active_native_gate_runs_the_join_tail() {
    let mut h = Harness::new().await;
    native_join(&mut h, NOW).await;
    let first = active_direct(&h).await;
    native_join(&mut h, NOW).await;
    assert_ne!(active_direct(&h).await.sid, first.sid);
    assert_eq!(session(&h, &first.sid).await.reason.as_deref(), Some("rejoined"));
    assert_eq!(h.calls("restrictChatMember").len(), 2);
    assert_eq!(h.calls("sendMessage").len(), 2);
}

#[tokio::test]
async fn native_join_can_gate_after_service_mute_is_refused() {
    let mut h = Harness::new().await;
    h.api.transport.push_result("restrictChatMember", Ok(json!(false)));
    service_join(&mut h, JOINER, JOINER, NOW).await;
    assert!(h.db.active_session(CHAT, JOINER).await.unwrap().is_none());
    native_join(&mut h, NOW + 1).await;
    assert_eq!(active_direct(&h).await.status, "pending");
    assert_eq!(h.calls("restrictChatMember").len(), 2);
    assert_eq!(h.calls("sendMessage").len(), 1);
}

#[tokio::test]
async fn late_service_message_does_not_regate_a_passed_join() {
    let mut h = Harness::new().await;
    native_join(&mut h, NOW - 2).await;
    let first = active_direct(&h).await;
    button_pass(&mut h, &first.sid).await;
    assert_eq!(session(&h, &first.sid).await.status, "passed");
    let mutes = h.calls("restrictChatMember").len();
    let prompts = h.calls("sendMessage").len();
    service_join(&mut h, JOINER, JOINER, NOW).await;
    assert!(h.db.active_session(CHAT, JOINER).await.unwrap().is_none());
    assert_eq!(h.calls("restrictChatMember").len(), mutes);
    assert_eq!(h.calls("sendMessage").len(), prompts);
}

#[tokio::test]
async fn longstanding_seen_member_is_not_gated_by_posts_or_service_messages() {
    let mut h = Harness::new().await;
    let mut post = h.message(JOINER, "hello");
    post["from"] = person(JOINER);
    h.update("message", post).await;
    // A later join notice must respect the member's existing first-seen record.
    service_join(&mut h, JOINER, JOINER, NOW + 600).await;
    let tracked = h.db.get_member(CHAT, JOINER).await.unwrap().unwrap();
    assert_eq!(tracked.source.as_deref(), Some("seen"));
    assert!(tracked.joined_at.is_none());
    assert!(h.calls("restrictChatMember").is_empty());
    assert!(h.db.active_session(CHAT, JOINER).await.unwrap().is_none());
}

#[tokio::test]
async fn newcomer_seen_minutes_before_the_service_date_is_still_gated() {
    let mut h = Harness::new().await;
    // The first post wins the race and is stamped by a bot clock that lags Telegram's date.
    let mut post = h.message(JOINER, "hello");
    post["from"] = person(JOINER);
    h.update("message", post).await;
    service_join(&mut h, JOINER, JOINER, NOW + 120).await;
    assert_service_gate(&h, NOW + 120).await;
}

#[tokio::test]
async fn admin_added_member_is_recorded_once_when_the_service_message_comes_first() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("gate.db");
    let mut h = Harness::with_config(Db::open(&path).await.unwrap(), &[]).await;
    set_status(&h, MODERATOR, "administrator");
    // The two Telegram dates for one join may differ by a second.
    service_join(&mut h, MODERATOR, JOINER, NOW - 1).await;
    member_change(&mut h, MODERATOR, NOW, member(JOINER, "left"), member(JOINER, "member")).await;
    assert!(h.db.active_session(CHAT, JOINER).await.unwrap().is_none());
    assert!(h.calls("restrictChatMember").is_empty());
    let reader = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let joins: i64 = reader
        .query_row(
            "SELECT COUNT(*) FROM member_joins WHERE chat_id=? AND user_id=?",
            [CHAT, JOINER],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(joins, 1);
}

#[tokio::test]
async fn service_message_after_recorded_leave_gates_the_rejoin() {
    let mut h = Harness::new().await;
    native_join(&mut h, NOW - 2).await;
    let first = active_direct(&h).await;
    button_pass(&mut h, &first.sid).await;
    member_change(
        &mut h,
        JOINER,
        NOW - 1,
        member(JOINER, "member"),
        member(JOINER, "left"),
    )
    .await;
    let tracked = h.db.get_member(CHAT, JOINER).await.unwrap().unwrap();
    assert_eq!(tracked.source.as_deref(), Some("left"));
    service_join(&mut h, JOINER, JOINER, NOW).await;
    assert_ne!(active_direct(&h).await.sid, first.sid);
    assert_eq!(
        h.db.get_member(CHAT, JOINER).await.unwrap().unwrap().joined_at,
        Some(NOW)
    );
}

#[tokio::test]
async fn service_message_respects_membership_and_adder_exemptions() {
    for (actor, joiner, status) in [
        (MODERATOR, JOINER, "member"),
        (ANOTHER_ADMIN_BOT, ANOTHER_ADMIN_BOT, "member"),
        (JOINER, JOINER, "administrator"),
        (JOINER, JOINER, "left"),
    ] {
        let mut h = Harness::new().await;
        set_status(&h, MODERATOR, "administrator");
        set_status(&h, joiner, status);
        service_join(&mut h, actor, joiner, NOW).await;
        assert!(h.db.active_session(CHAT, joiner).await.unwrap().is_none());
        assert!(h.calls("restrictChatMember").is_empty());
        assert!(h.calls("sendMessage").is_empty());
    }
}

#[tokio::test]
async fn service_message_respects_active_and_passed_join_requests_for_the_episode() {
    for passed in [false, true] {
        let mut h = Harness::new().await;
        let request = join_request(&mut h).await;
        assert_eq!(request.kind, "classic");
        if passed {
            button_pass(&mut h, &request.sid).await;
            assert_eq!(session(&h, &request.sid).await.status, "passed");
        }
        let prompts = h.calls("sendMessage").len();
        service_join(&mut h, JOINER, JOINER, NOW).await;
        assert_eq!(
            session(&h, &request.sid).await.status,
            if passed { "passed" } else { "pending" }
        );
        assert_eq!(h.db.last_session(CHAT, JOINER).await.unwrap().unwrap().sid, request.sid);
        assert!(h.calls("restrictChatMember").is_empty());
        assert_eq!(h.calls("sendMessage").len(), prompts);
    }
}

#[tokio::test]
async fn service_only_rejoin_after_a_passed_request_and_leave_is_gated() {
    let mut h = Harness::new().await;
    let request = join_request(&mut h).await;
    button_pass(&mut h, &request.sid).await;
    assert_eq!(session(&h, &request.sid).await.status, "passed");
    native_request_admission(&mut h, NOW).await;
    member_change(
        &mut h,
        JOINER,
        NOW + 1,
        member(JOINER, "member"),
        member(JOINER, "left"),
    )
    .await;
    assert_eq!(
        h.db.get_member(CHAT, JOINER).await.unwrap().unwrap().source.as_deref(),
        Some("left")
    );

    service_join(&mut h, JOINER, JOINER, NOW + 2).await;
    assert_eq!(active_direct(&h).await.status, "pending");
    assert_eq!(h.calls("restrictChatMember").len(), 1);
}

#[tokio::test]
async fn service_only_rejoin_after_an_unrecorded_request_admission_and_leave_is_gated() {
    let mut h = Harness::new().await;
    let request = join_request(&mut h).await;
    button_pass(&mut h, &request.sid).await;
    // The admission's chat_member update was lost; only the later voluntary leave arrives.
    member_change(
        &mut h,
        JOINER,
        NOW + 1,
        member(JOINER, "member"),
        member(JOINER, "left"),
    )
    .await;
    service_join(&mut h, JOINER, JOINER, NOW + 2).await;
    assert_eq!(active_direct(&h).await.status, "pending");
    assert_eq!(h.calls("restrictChatMember").len(), 1);
}

#[tokio::test]
async fn redelivered_native_twin_after_a_service_gate_is_skipped() {
    let mut h = Harness::new().await;
    service_join(&mut h, JOINER, JOINER, NOW).await;
    let first = active_direct(&h).await;
    native_join(&mut h, NOW + 1).await;
    native_join(&mut h, NOW + 1).await;
    assert_eq!(active_direct(&h).await.sid, first.sid);
    assert_eq!(h.calls("restrictChatMember").len(), 1);
    assert_eq!(h.calls("sendMessage").len(), 1);
}

#[tokio::test]
async fn former_member_admitted_by_request_is_exempt_when_the_service_message_comes_first() {
    let mut h = Harness::new().await;
    let mut post = h.message(JOINER, "hello");
    post["from"] = person(JOINER);
    h.update("message", post).await;
    member_change(
        &mut h,
        JOINER,
        NOW - 60,
        member(JOINER, "member"),
        member(JOINER, "left"),
    )
    .await;
    assert_eq!(
        h.db.get_member(CHAT, JOINER).await.unwrap().unwrap().source.as_deref(),
        Some("left")
    );
    let request = join_request(&mut h).await;
    button_pass(&mut h, &request.sid).await;
    assert_eq!(session(&h, &request.sid).await.status, "passed");
    let prompts = h.calls("sendMessage").len();

    service_join(&mut h, JOINER, JOINER, NOW).await;
    native_request_admission(&mut h, NOW + 1).await;
    assert!(h.db.active_session(CHAT, JOINER).await.unwrap().is_none());
    assert!(h.calls("restrictChatMember").is_empty());
    assert_eq!(h.calls("sendMessage").len(), prompts);
}

#[tokio::test]
async fn service_first_native_admission_after_the_request_deadline_is_exempt() {
    let mut h = Harness::new().await;
    let request = join_request(&mut h).await;
    let admitted_at = request.expires_at + 1;
    h.clock.advance(Duration::from_secs((admitted_at - NOW) as u64));
    set_status(&h, MODERATOR, "administrator");
    let prompts = h.calls("sendMessage").len();

    // The request deadline elapsed, but the sweeper has not yet declined the request.
    service_join(&mut h, JOINER, JOINER, admitted_at).await;
    native_request_admission(&mut h, admitted_at + 1).await;
    assert_eq!(session(&h, &request.sid).await.status, "admitted");
    assert!(h.db.active_session(CHAT, JOINER).await.unwrap().is_none());
    assert!(h.calls("restrictChatMember").is_empty());
    assert_eq!(h.calls("sendMessage").len(), prompts);
}

#[tokio::test]
async fn service_first_admission_after_an_old_pass_is_exempt_for_the_same_request() {
    let mut h = Harness::new().await;
    let request = join_request(&mut h).await;
    button_pass(&mut h, &request.sid).await;
    assert_eq!(session(&h, &request.sid).await.status, "passed");
    let admitted_at = request.expires_at + 1;
    h.clock.advance(Duration::from_secs((admitted_at - NOW) as u64));
    let prompts = h.calls("sendMessage").len();

    service_join(&mut h, JOINER, JOINER, admitted_at).await;
    native_request_admission(&mut h, admitted_at + 1).await;
    assert_eq!(h.db.last_session(CHAT, JOINER).await.unwrap().unwrap().sid, request.sid);
    assert!(h.db.active_session(CHAT, JOINER).await.unwrap().is_none());
    assert!(h.calls("restrictChatMember").is_empty());
    assert_eq!(h.calls("sendMessage").len(), prompts);
}
