use rusqlite::Connection;
use zeta_gate::clock::Clock;

use super::join_rule_actions::{native_change, seed_rule, state};
use super::*;

const ACCOUNT: i64 = 8_000_000_001;

async fn open(path: &Path) -> Fixture {
    Fixture::open_at("enforce", true, &[("LEARNER_MODE", "on"), ("JOIN_RULES", "auto")], path).await
}

async fn setup() -> (tempfile::TempDir, Fixture, Connection, i64) {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("pending-rule-bans.db");
    let mut fixture = open(&path).await;
    let conn = Connection::open(path).unwrap();
    let rule = seed_rule(&conn, "active", ACCOUNT);
    fixture.start_join_rule_learner();
    (dir, fixture, conn, rule)
}

async fn reopen(dir: &tempfile::TempDir, banned: bool) -> Fixture {
    let fixture = open(&dir.path().join("pending-rule-bans.db")).await;
    if banned {
        fixture.api.banned.lock().unwrap().insert(ACCOUNT);
    }
    fixture
}

fn pending_count(conn: &Connection) -> i64 {
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type='table' AND name='join_rule_pending_bans')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    if !has_table {
        return 0;
    }
    conn.query_row(
        "SELECT count(*) FROM join_rule_pending_bans WHERE chat_id=? AND user_id=?",
        [CHAT, ACCOUNT],
        |row| row.get(0),
    )
    .unwrap()
}

async fn join(fixture: &Fixture) {
    let mut account = user(ACCOUNT);
    account["is_premium"] = json!(true);
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT),"from":account,"date":fixture.clock.unix_seconds(),
                "old_chat_member":{"status":"left","user":account},
                "new_chat_member":{"status":"member","user":account}
            }),
        )
        .await;
}

fn pause_ban(fixture: &Fixture) -> (tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *fixture.api.pause_ban.lock().unwrap() = Some((entered, resume));
    (started, release)
}

async fn interrupt_in_flight_ban(fixture: &Fixture) {
    let (started, _release) = pause_ban(fixture);
    // Cancel the join while the Telegram response is outstanding.
    tokio::select! {
        () = join(fixture) => panic!("the join finished before the permanent ban request"),
        reached = tokio::time::timeout(Duration::from_secs(5), started) => {
            reached.expect("the join never reached the permanent ban request").unwrap();
        }
    }
}

async fn accept_unrecordable_ban(fixture: &Fixture, conn: &Connection) {
    conn.execute_batch(
        "CREATE TRIGGER reject_rule_ban BEFORE INSERT ON bans
         BEGIN SELECT RAISE(ABORT, 'fixture cannot record ban'); END;",
    )
    .unwrap();
    fixture.api.wire.push_result("unbanChatMember", Ok(json!(false)));
    join(fixture).await;
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert_eq!(fixture.calls("unbanChatMember").len(), 1);
    assert!(fixture.api.banned.lock().unwrap().contains(&ACCOUNT));
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());
}

fn assert_released(fixture: &Fixture, conn: &Connection, rule: i64) {
    let calls = fixture.calls("unbanChatMember");
    let [call] = calls.as_slice() else {
        panic!("the pending join-rule ban must be released through the admin action");
    };
    assert_eq!(call["chat_id"], CHAT);
    assert_eq!(call["user_id"], ACCOUNT);
    assert_eq!(call["only_if_banned"], true);
    assert!(!fixture.api.banned.lock().unwrap().contains(&ACCOUNT));
    assert_eq!(state(conn, rule), "suspended");
    assert_eq!(pending_count(conn), 0);
}

fn member_checks(fixture: &Fixture) -> usize {
    fixture
        .calls("getChatMember")
        .iter()
        .filter(|body| body["chat_id"] == CHAT && body["user_id"] == ACCOUNT)
        .count()
}

#[tokio::test]
async fn accepted_ban_is_pending_before_telegram_and_cleared_on_completion() {
    let (_dir, fixture, conn, _rule) = setup().await;
    let (started, release) = pause_ban(&fixture);
    let (_, pending) = tokio::join!(join(&fixture), async {
        tokio::time::timeout(Duration::from_secs(5), started)
            .await
            .expect("the join never reached the permanent ban request")
            .unwrap();
        let pending = pending_count(&conn);
        release.send(()).unwrap();
        pending
    });

    assert_eq!(
        pending, 1,
        "the ban request must have a durable intent before Telegram responds"
    );
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_some());
    assert_eq!(pending_count(&conn), 0);
}

#[tokio::test]
async fn declined_ban_clears_intent_and_continues_verification() {
    for refusal in [
        Ok(json!(false)),
        Err(TgError::new(400, "fixture could not ban the member")),
        Err(TgError::new(429, "fixture Telegram refused by rate limit")),
    ] {
        let (_dir, fixture, conn, _rule) = setup().await;
        let is_rate_limited = matches!(&refusal, Err(error) if error.code == 429);
        fixture.api.wire.push_result("banChatMember", refusal);
        if is_rate_limited {
            fixture.api.wire.push_result(
                "getChatMember",
                Err(TgError::new(0, "a refused 429 should not look up status")),
            );
        }
        join(&fixture).await;

        assert_eq!(fixture.calls("banChatMember").len(), 1);
        assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());
        let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
        assert!(session.prompt_message_id.is_some());
        assert_eq!(pending_count(&conn), 0, "a refused 429 must discard the intent");
    }
}

#[tokio::test]
async fn stage7_unknown_join_leaves_only_the_intent_and_stops_writes() {
    for (raid, rollback) in [(false, false), (true, false), (true, true)] {
        let (_dir, fixture, conn, _) = setup().await;
        if raid {
            fixture.verifier.raid_on(CHAT).await.unwrap();
        }
        if rollback {
            conn.execute_batch(
                "CREATE TRIGGER reject_rule_ban BEFORE INSERT ON bans
                 BEGIN SELECT RAISE(ABORT, 'fixture missed recording'); END;",
            )
            .unwrap();
            fixture.api.wire.push_result(
                "unbanChatMember",
                Err(TgError::new(0, "fixture rollback response lost")),
            );
        } else {
            fixture
                .api
                .wire
                .push_result("banChatMember", Err(TgError::new(503, "fixture ban response lost")));
            fixture
                .api
                .wire
                .push_result("getChatMember", Err(TgError::new(0, "fixture status lost")));
        }
        let before = fixture.api.wire.calls().len();
        join(&fixture).await;
        let calls = fixture.api.wire.calls();
        let first_ban = calls[before..].iter().position(|(m, _)| m == "banChatMember").unwrap() + before;
        assert_eq!(pending_count(&conn), 1);
        assert!(
            fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none(),
            "unknown outcomes have no gate or raid session (raid={raid}, rollback={rollback})"
        );
        assert!(!calls[first_ban + 1..].iter().any(|(method, body)| {
            (method == "restrictChatMember" && body["user_id"] == ACCOUNT)
                || (method == "banChatMember" && body["user_id"] == ACCOUNT)
                || (method == "sendMessage" && body["chat_id"] == CHAT && body.get("reply_markup").is_some())
        }));
    }
}

#[tokio::test]
async fn stage7_pending_row_owns_member_actions_and_sweep() {
    for action in [
        "/unban",
        "ju",
        "jb",
        "jp",
        "native unban",
        "native release",
        "native ban",
        "/kick",
        "leave",
        "rejoin",
        "sweep banned",
        "sweep member",
        "sweep restricted",
        "sweep lost retry",
        "sweep released",
        "sweep left",
        "sweep other",
        "sweep failed",
    ] {
        let (_dir, fixture, conn, rule) = setup().await;
        interrupt_in_flight_ban(&fixture).await;
        assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
        assert_eq!(pending_count(&conn), 1);
        fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
        if matches!(action, "ju" | "jb" | "jp" | "sweep banned") {
            fixture.api.banned.lock().unwrap().insert(ACCOUNT);
        }
        if matches!(
            action,
            "sweep member" | "sweep left" | "sweep other" | "native release" | "native unban" | "leave"
        ) {
            fixture.api.restrictions.lock().unwrap().remove(&ACCOUNT);
        }
        if action == "sweep left" {
            fixture.api.left.lock().unwrap().insert(ACCOUNT);
        }
        if action == "sweep other" {
            fixture.api.admins.lock().unwrap().insert(ACCOUNT);
        }
        fixture.clock.advance(Duration::from_secs(1));
        let before = fixture.api.wire.calls().len();
        match action {
            "/unban" => {
                fixture
                    .dispatch("message", message(501, ADMIN, &format!("/unban {ACCOUNT}")))
                    .await;
            }
            "/kick" => {
                fixture
                    .dispatch("message", message(501, ADMIN, &format!("/kick {ACCOUNT}")))
                    .await
            }
            "ju" | "jb" => {
                let button = if action == "ju" {
                    format!("ju:{rule}:{CHAT}:{ACCOUNT}")
                } else {
                    format!("jb:{rule}")
                };
                fixture
                    .dispatch(
                        "callback_query",
                        callback(
                            &button,
                            if action == "jb" { CENTER_ADMIN } else { ADMIN },
                            CARD_CHAT,
                            501,
                        ),
                    )
                    .await;
            }
            "jp" => {
                fixture
                    .dispatch(
                        "message",
                        json!({"message_id":501,"date":NOW,"chat":{"id":ACCOUNT,"type":"private"},
                    "from":user(ACCOUNT),"text":"/start"}),
                    )
                    .await;
                let messages = fixture.calls("sendMessage");
                let (index, button) = messages
                    .iter()
                    .enumerate()
                    .find_map(|(index, body)| {
                        body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                            .as_str()
                            .filter(|text| text.starts_with("jp:"))
                            .map(|text| (index, text))
                    })
                    .expect("the outstanding ban is appealable");
                fixture
                    .dispatch(
                        "callback_query",
                        callback(button, ADMIN, CARD_CHAT, FIXTURE_SENT_ID_BASE + index as i64 + 1),
                    )
                    .await;
            }
            "native unban" => native_change(&fixture, ADMIN, ACCOUNT, "kicked", "left").await,
            "native release" => native_change(&fixture, ADMIN, ACCOUNT, "restricted", "member").await,
            "native ban" => {
                fixture.api.banned.lock().unwrap().insert(ACCOUNT);
                native_change(&fixture, ADMIN, ACCOUNT, "left", "kicked").await;
            }
            "leave" => native_change(&fixture, ACCOUNT, ACCOUNT, "member", "left").await,
            "rejoin" => {
                conn.execute("UPDATE join_rules SET state='suspended' WHERE id=?1", [rule])
                    .unwrap();
                join(&fixture).await;
            }
            _ => {
                if action == "sweep released" {
                    conn.execute("UPDATE join_rules SET state='suspended' WHERE id=?1", [rule])
                        .unwrap();
                }
                if action == "sweep failed" {
                    fixture
                        .api
                        .wire
                        .push_result("getChatMember", Err(TgError::new(0, "fixture status unavailable")));
                }
                if action == "sweep lost retry" {
                    fixture
                        .api
                        .wire
                        .push_result("banChatMember", Err(TgError::new(0, "fixture retry response lost")));
                }
                fixture.verifier.sweep_once().await.unwrap();
                if action == "sweep lost retry" {
                    assert_eq!(
                        pending_count(&conn),
                        1,
                        "a lost retry response still needs a status check"
                    );
                    fixture.clock.advance(Duration::from_secs(60));
                    fixture.verifier.sweep_once().await.unwrap();
                    assert_eq!(
                        fixture.calls("banChatMember").len(),
                        1,
                        "the durable intent permits only one extra permanent request"
                    );
                }
            }
        }
        assert_eq!(pending_count(&conn), i64::from(action == "sweep failed"), "{action}");
        assert_eq!(
            fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some(),
            action == "rejoin",
            "{action}"
        );
        let calls = fixture.api.wire.calls();
        assert!(
            !calls[before..]
                .iter()
                .any(|(method, body)| method == "banChatMember" && body.get("until_date").is_some()),
            "{action}"
        );
        if matches!(action, "/unban" | "sweep released" | "sweep lost retry") {
            let restored = calls[before..].iter().any(|(method, body)| {
                method == "restrictChatMember" && body["permissions"]["can_send_messages"] == true
            });
            let queued: i64 = conn
                .query_row(
                    "SELECT count(*) FROM permission_actions WHERE (chat_id,user_id)=(?1,?2) AND status='pending'",
                    [CHAT, ACCOUNT],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                restored || queued > 0,
                "{action}: the bot's prior mute needs an unmute or a durable action"
            );
        } else if action != "rejoin" {
            assert!(
                !calls[before..]
                    .iter()
                    .any(|(method, body)| method == "restrictChatMember" && body["user_id"] == ACCOUNT),
                "{action}"
            );
        }
        if matches!(action, "sweep banned" | "sweep member" | "sweep restricted") {
            assert!(
                fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_some(),
                "{action}: a confirmed eligible ban is recorded"
            );
        }
    }
}

fn lose_ban_response(fixture: &Fixture) {
    *fixture.api.apply_ban_before_error.lock().unwrap() = Some(ACCOUNT);
    fixture
        .api
        .wire
        .push_result("banChatMember", Err(TgError::new(0, "fixture lost the ban response")));
}

#[tokio::test]
async fn ambiguous_ban_can_be_confirmed_immediately_without_opening_the_gate() {
    let (_dir, fixture, conn, _rule) = setup().await;
    lose_ban_response(&fixture);
    join(&fixture).await;
    assert!(
        fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_some(),
        "a permanent ban confirmed after a lost response must be recorded"
    );
    assert_eq!(member_checks(&fixture), 1);
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
    assert_eq!(pending_count(&conn), 0);
}

#[tokio::test]
async fn ambiguous_ban_survives_without_a_session_and_sweep_makes_it_actionable() {
    for action in ["bulk", "appeal", "/unban"] {
        let (_dir, fixture, conn, rule) = setup().await;
        lose_ban_response(&fixture);
        fixture.api.wire.push_result(
            "getChatMember",
            Err(TgError::new(0, "fixture membership response lost")),
        );
        join(&fixture).await;
        assert_eq!(
            pending_count(&conn),
            1,
            "an ambiguous ban and unavailable membership must retain its intent"
        );
        assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
        fixture.clock.advance(Duration::from_secs(600));
        fixture.verifier.sweep_once().await.unwrap();
        assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_some());
        assert_eq!(pending_count(&conn), 0);
        assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
        assert_eq!(
            fixture.calls("banChatMember").len(),
            1,
            "gate timeout must not remove an already banned member"
        );
        fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
        if action == "appeal" {
            fixture
                .dispatch(
                    "message",
                    json!({
                        "message_id":501,"date":fixture.clock.unix_seconds(),"chat":{"id":ACCOUNT,"type":"private"},
                        "from":user(ACCOUNT),"text":"/start"
                    }),
                )
                .await;
            let messages = fixture.calls("sendMessage");
            let (index, button) = messages
                .iter()
                .enumerate()
                .find_map(|(index, body)| {
                    body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                        .as_str()
                        .filter(|data| data.starts_with("jp:"))
                        .map(|button| (index, button))
                })
                .expect("the reconciled ban must offer an appeal");
            fixture
                .dispatch(
                    "callback_query",
                    callback(button, ADMIN, CARD_CHAT, FIXTURE_SENT_ID_BASE + index as i64 + 1),
                )
                .await;
        } else if action == "bulk" {
            fixture
                .dispatch(
                    "callback_query",
                    callback(&format!("jb:{rule}"), CENTER_ADMIN, CARD_CHAT, 501),
                )
                .await;
        } else {
            fixture
                .dispatch("message", message(501, ADMIN, &format!("/unban {ACCOUNT}")))
                .await;
        }
        assert_released(&fixture, &conn, rule);
    }
}

#[tokio::test]
async fn exhausted_pending_bans_are_retained_for_thirty_days() {
    let (_dir, fixture, conn, _rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    conn.execute("UPDATE join_rule_pending_bans SET attempts=6", [])
        .unwrap();
    let day = 86_400;
    fixture.db.prune(NOW + 29 * day).await.unwrap();
    assert_eq!(pending_count(&conn), 1);
    fixture.db.prune(NOW + 31 * day).await.unwrap();
    assert_eq!(
        pending_count(&conn),
        0,
        "exhausted pending rows must be pruned after the retention window"
    );
}

#[tokio::test]
async fn same_second_duplicate_keeps_an_exhausted_pending_intent() {
    let (_dir, fixture, conn, _rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    conn.execute("UPDATE join_rule_pending_bans SET attempts=6", [])
        .unwrap();
    join(&fixture).await;
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());
    assert_eq!(pending_count(&conn), 1);
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
}

#[tokio::test]
async fn pending_ban_remains_eligible_for_bulk_unban_after_restart() {
    let (dir, fixture, conn, rule) = setup().await;
    accept_unrecordable_ban(&fixture, &conn).await;
    drop(fixture);
    let fixture = reopen(&dir, true).await;
    fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jb:{rule}"), CENTER_ADMIN, CARD_CHAT, 501),
        )
        .await;

    assert_released(&fixture, &conn, rule);
}

#[tokio::test]
async fn an_independent_reban_supersedes_a_pending_rule_ban_even_when_ban_writes_fail() {
    for native in [true, false] {
        let (dir, fixture, conn, rule) = setup().await;
        accept_unrecordable_ban(&fixture, &conn).await;
        drop(fixture);
        let fixture = reopen(&dir, true).await;
        if native {
            native_change(&fixture, ADMIN, ACCOUNT, "left", "kicked").await;
        } else {
            assert!(
                fixture
                    .db
                    .record_ban(CHAT, ACCOUNT, "Test", None, NOW, Some(ADMIN))
                    .await
                    .is_err()
            );
        }
        fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
        fixture
            .dispatch(
                "callback_query",
                callback(&format!("jb:{rule}"), CENTER_ADMIN, CARD_CHAT, 501),
            )
            .await;
        assert!(
            fixture.calls("unbanChatMember").is_empty(),
            "an independent reban must not be released through the superseded pending rule ban"
        );
        assert!(fixture.api.banned.lock().unwrap().contains(&ACCOUNT));
        assert_eq!(pending_count(&conn), 0);
    }
}

#[tokio::test]
async fn private_start_can_appeal_a_pending_ban_after_restart() {
    let (dir, fixture, conn, rule) = setup().await;
    accept_unrecordable_ban(&fixture, &conn).await;
    drop(fixture);
    let fixture = reopen(&dir, true).await;
    fixture
        .dispatch(
            "message",
            json!({
                "message_id":501,"date":NOW,"chat":{"id":ACCOUNT,"type":"private"},
                "from":user(ACCOUNT),"text":"/start"
            }),
        )
        .await;

    let sends = fixture.calls("sendMessage");
    let (index, button) = sends
        .iter()
        .enumerate()
        .filter(|(_, body)| body["chat_id"] == CARD_CHAT)
        .find_map(|(index, body)| {
            body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                .as_str()
                .filter(|data| data.starts_with("jp:"))
                .map(|button| (index, button))
        })
        .expect("a private /start must send an actionable pending-ban appeal to the admin chat");
    let card_id = FIXTURE_SENT_ID_BASE + i64::try_from(index).unwrap() + 1;
    fixture
        .dispatch("callback_query", callback(button, ADMIN, CARD_CHAT, card_id))
        .await;
    assert_released(&fixture, &conn, rule);
}

#[tokio::test]
async fn first_sweep_after_restart_completes_a_confirmed_ban() {
    let (dir, fixture, conn, _rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let fixture = reopen(&dir, true).await;
    fixture.verifier.sweep_once().await.unwrap();

    let record = fixture
        .db
        .ban_record(CHAT, ACCOUNT)
        .await
        .unwrap()
        .expect("the first sweep must record the confirmed Telegram ban");
    assert_eq!(record.banned_at, NOW);
    assert_eq!(member_checks(&fixture), 1);
    assert!(fixture.calls("banChatMember").is_empty());
    assert_eq!(pending_count(&conn), 0);
}

#[tokio::test]
async fn first_sweep_drops_an_intent_for_a_member_who_left() {
    let (dir, fixture, conn, _rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let fixture = reopen(&dir, false).await;
    fixture.api.left.lock().unwrap().insert(ACCOUNT);
    fixture.verifier.sweep_once().await.unwrap();

    assert_eq!(
        member_checks(&fixture),
        1,
        "the first sweep must check the outstanding Telegram request"
    );
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.calls("unbanChatMember").is_empty());
    assert_eq!(pending_count(&conn), 0);
}

#[tokio::test]
async fn failed_member_lookup_keeps_the_intent_for_a_later_sweep() {
    let (dir, fixture, conn, _rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let fixture = reopen(&dir, true).await;
    fixture.api.wire.push_result(
        "getChatMember",
        Err(TgError::new(400, "fixture membership lookup failed")),
    );

    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(
        pending_count(&conn),
        1,
        "a failed membership lookup must keep the pending intent"
    );
    assert_eq!(member_checks(&fixture), 1);
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());

    fixture.clock.advance(Duration::from_secs(60));
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(member_checks(&fixture), 2);
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_some());
    assert_eq!(pending_count(&conn), 0);
}

#[tokio::test]
async fn kicked_status_without_an_expiry_does_not_confirm_a_pending_permanent_ban() {
    let (dir, fixture, conn, rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let fixture = reopen(&dir, true).await;
    fixture.api.banned_until.lock().unwrap().insert(ACCOUNT, None);
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(
        pending_count(&conn),
        1,
        "a kicked status without an expiry must leave the pending ban unconfirmed"
    );
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());
    fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jb:{rule}"), CENTER_ADMIN, CARD_CHAT, 501),
        )
        .await;
    assert!(fixture.calls("unbanChatMember").is_empty());
    fixture
        .api
        .banned_until
        .lock()
        .unwrap()
        .insert(ACCOUNT, Some(NOW + 300));
    fixture.clock.advance(Duration::from_secs(60));
    fixture.verifier.sweep_once().await.unwrap();
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());
    assert_eq!(
        pending_count(&conn),
        0,
        "a confirmed temporary ban is outside the join-rule intent"
    );
}

#[tokio::test]
async fn a_fresh_join_can_supersede_an_intent_after_retries_are_exhausted() {
    let (dir, fixture, conn, _rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let mut fixture = reopen(&dir, false).await;
    for _ in 0..6 {
        fixture.api.wire.push_result(
            "getChatMember",
            Err(TgError::new(400, "fixture membership lookup failed")),
        );
        fixture.verifier.sweep_once().await.unwrap();
        fixture.clock.advance(Duration::from_secs(60));
    }
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(
        member_checks(&fixture),
        6,
        "automatic pending lookups must stop after six attempts"
    );
    assert_eq!(pending_count(&conn), 1);
    fixture.start_join_rule_learner();
    join(&fixture).await;
    assert_eq!(
        fixture.calls("banChatMember").len(),
        1,
        "an older exhausted intent must not prevent enforcement on a fresh join"
    );
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_some());
    assert_eq!(pending_count(&conn), 0);
}

#[tokio::test]
async fn an_older_rule_bulk_action_cannot_release_a_newer_pending_ban() {
    let (dir, fixture, conn, current_rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let fixture = reopen(&dir, true).await;
    let old_rule = seed_rule(&conn, "suspended", ACCOUNT - 1);
    conn.execute(
        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(?1,?2,?3,'ban',?4,?4)",
        rusqlite::params![old_rule, CHAT, ACCOUNT, NOW - 1],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO bans(chat_id,user_id,banned_at,join_rule_id) VALUES(?1,?2,?3,?4)",
        rusqlite::params![CHAT, ACCOUNT, NOW - 1, old_rule],
    )
    .unwrap();
    fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jb:{old_rule}"), CENTER_ADMIN, CARD_CHAT, 501),
        )
        .await;
    assert!(
        fixture.calls("unbanChatMember").is_empty(),
        "a previous rule must not release the account's newer pending ban"
    );
    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jb:{current_rule}"), CENTER_ADMIN, CARD_CHAT, 502),
        )
        .await;
    assert_released(&fixture, &conn, current_rule);
}

#[tokio::test]
async fn stage7_exhausted_status_lookups_alert_once() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    for _ in 0..6 {
        fixture
            .api
            .wire
            .push_result("getChatMember", Err(TgError::new(0, "fixture lookup failed")));
        fixture.verifier.sweep_once().await.unwrap();
        fixture.clock.advance(Duration::from_secs(60));
    }
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(member_checks(&fixture), 6);
    assert_eq!(pending_count(&conn), 1);
    let alerts = fixture
        .calls("sendMessage")
        .iter()
        .filter(|body| body["chat_id"] == CARD_CHAT)
        .count();
    assert_eq!(alerts, 1, "six failed status lookups must send one administrator alert");
}

#[tokio::test]
async fn stage7_recovering_an_old_ban_preserves_its_time_and_sends_notice() {
    let (dir, fixture, conn, _rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let fixture = reopen(&dir, true).await;
    fixture.clock.advance(Duration::from_secs(301));
    fixture.verifier.sweep_once().await.unwrap();

    let record = fixture
        .db
        .ban_record(CHAT, ACCOUNT)
        .await
        .unwrap()
        .expect("an older Telegram ban must still be recorded");
    assert_eq!(record.banned_at, NOW);
    assert!(
        fixture
            .calls("sendMessage")
            .iter()
            .any(|body| body["chat_id"] == CARD_CHAT),
        "late recovery must remain reachable through a new admin notice"
    );
    assert_eq!(pending_count(&conn), 0);
}
