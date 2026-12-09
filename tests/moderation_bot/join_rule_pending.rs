use rusqlite::Connection;
use zeta_gate::clock::Clock;

use super::join_rule_actions::{native_change, seed_rule, state};
use super::*;

const ACCOUNT: i64 = 1_000_001;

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
    join_at(fixture, fixture.clock.unix_seconds()).await;
}

async fn join_at(fixture: &Fixture, date: i64) {
    let mut account = user(ACCOUNT);
    account["first_name"] = json!("alice");
    account["is_premium"] = json!(true);
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT),"from":account,"date":date,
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
    interrupt_in_flight_ban_at(fixture, fixture.clock.unix_seconds()).await;
}

async fn interrupt_in_flight_ban_at(fixture: &Fixture, date: i64) {
    let (started, _release) = pause_ban(fixture);
    // Cancel the join while the Telegram response is outstanding.
    tokio::select! {
        () = join_at(fixture, date) => panic!("the join finished before the permanent ban request"),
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
async fn sweep_retries_a_rate_limited_permanent_ban_after_retry_after() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    fixture.api.wire.push_result(
        "banChatMember",
        Err(TgError {
            retry_after: Some(120),
            ..TgError::new(429, "fixture flood limit")
        }),
    );

    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(pending_count(&conn), 1, "a 429 must retain the pending ban");
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert_eq!(member_checks(&fixture), 1);
    assert!(fixture.api.restrictions.lock().unwrap().contains_key(&ACCOUNT));
    assert!(fixture.calls("sendMessage").is_empty());

    fixture.clock.advance(Duration::from_secs(119));
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert_eq!(member_checks(&fixture), 1);

    fixture.clock.advance(Duration::from_secs(1));
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(fixture.calls("banChatMember").len(), 2);
    assert_eq!(member_checks(&fixture), 2);
    assert_eq!(pending_count(&conn), 0);
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_some());
    assert_eq!(restore_actions(&conn), 0);
}

#[tokio::test]
async fn sweep_dismisses_only_definite_permanent_ban_refusals() {
    for (result, deferred) in [
        (Ok(json!(false)), false),
        (Err(TgError::new(403, "fixture ban denied")), false),
        (Err(TgError::new(302, "fixture unexpected result")), true),
    ] {
        let (_dir, fixture, conn, _) = setup().await;
        interrupt_in_flight_ban(&fixture).await;
        fixture.api.wire.push_result("banChatMember", result);
        fixture.verifier.sweep_once().await.unwrap();
        assert_eq!(
            pending_count(&conn),
            i64::from(deferred),
            "only a definite refusal may discard the pending ban on this sweep"
        );
        assert_eq!(fixture.calls("sendMessage").len(), usize::from(!deferred));
        assert_eq!(restore_actions(&conn), 0);
        assert!(fixture.api.restrictions.lock().unwrap().contains_key(&ACCOUNT));
    }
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
async fn raid_rule_ban_with_unknown_outcome_leaves_the_joiner_muted() {
    let (_dir, fixture, conn, _) = setup().await;
    fixture.verifier.raid_on(CHAT).await.unwrap();
    fixture
        .api
        .wire
        .push_result("banChatMember", Err(TgError::new(503, "fixture ban response lost")));
    fixture
        .api
        .wire
        .push_result("getChatMember", Err(TgError::new(0, "fixture status lost")));
    join(&fixture).await;

    assert_eq!(pending_count(&conn), 1);
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
    let calls = fixture.api.wire.calls();
    let writes: Vec<_> = calls
        .iter()
        .filter(|(method, body)| {
            matches!(method.as_str(), "restrictChatMember" | "banChatMember") && body["user_id"] == ACCOUNT
        })
        .map(|(method, _)| method.as_str())
        .collect();
    assert_eq!(
        writes,
        ["restrictChatMember", "banChatMember"],
        "the raid joiner must be muted before the only ban attempt"
    );
    assert_eq!(
        fixture.api.restrictions.lock().unwrap()[&ACCOUNT]["permissions"]["can_send_messages"],
        false
    );
}

fn restore_actions(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM permission_actions WHERE (chat_id,user_id)=(?1,?2) AND kind='join_rule_restore'",
        [CHAT, ACCOUNT],
        |row| row.get(0),
    )
    .unwrap()
}

#[tokio::test]
async fn suspended_rule_leaves_present_joiner_muted_and_alerts_admins_once() {
    let (_dir, fixture, conn, rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    conn.execute("UPDATE join_rules SET state='suspended' WHERE id=?1", [rule])
        .unwrap();

    fixture.verifier.sweep_once().await.unwrap();
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(pending_count(&conn), 0);
    assert_eq!(
        restore_actions(&conn),
        0,
        "the sweep must never queue a verification unmute"
    );
    assert_eq!(
        fixture.calls("restrictChatMember").len(),
        1,
        "only the initial mute is allowed"
    );
    assert!(fixture.api.restrictions.lock().unwrap().contains_key(&ACCOUNT));

    let messages = fixture.calls("sendMessage");
    let alerts: Vec<_> = messages.iter().filter(|body| body["chat_id"] == CARD_CHAT).collect();
    assert_eq!(alerts.len(), 1);
    let text = alerts[0]["text"].as_str().unwrap();
    assert!(text.contains(&format!("tg://user?id={ACCOUNT}")));
    assert!(text.contains(&CHAT.to_string()));
    assert!(text.contains("仍處於驗證禁言") && text.contains("請在 Telegram"));
}

#[tokio::test]
async fn a_restricted_rejoin_carries_prior_permissions_into_the_gate_without_queuing_restore() {
    let (_dir, fixture, conn, rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    conn.execute("UPDATE join_rules SET state='suspended' WHERE id=?1", [rule])
        .unwrap();
    fixture.clock.advance(Duration::from_secs(1));
    let account = user(ACCOUNT);
    let mut restricted = fixture.api.restrictions.lock().unwrap()[&ACCOUNT]["permissions"].clone();
    restricted["status"] = json!("restricted");
    restricted["is_member"] = json!(true);
    restricted["until_date"] = json!(0);
    restricted["user"] = account.clone();
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT),"from":account,"date":fixture.clock.unix_seconds(),
                "old_chat_member":{"status":"left","user":account},
                "new_chat_member":restricted
            }),
        )
        .await;

    let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
    assert!(
        session.restore_perms.is_none(),
        "the gate must restore the original group defaults on pass"
    );
    assert_eq!(pending_count(&conn), 0);
    assert_eq!(
        restore_actions(&conn),
        0,
        "a new join must not queue a verification unmute"
    );
}

#[tokio::test]
async fn admin_release_controls_still_queue_the_pending_verification_mute_restore() {
    for action in ["/unban", "ju", "jb", "jp", "native unban"] {
        let (_dir, fixture, conn, rule) = setup().await;
        interrupt_in_flight_ban(&fixture).await;
        fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
        fixture.clock.advance(Duration::from_secs(1));

        match action {
            "/unban" => {
                fixture
                    .dispatch("message", message(501, ADMIN, &format!("/unban {ACCOUNT}")))
                    .await
            }
            "ju" => {
                fixture
                    .dispatch(
                        "callback_query",
                        callback(&format!("ju:{rule}:{CHAT}:{ACCOUNT}"), ADMIN, CARD_CHAT, 501),
                    )
                    .await
            }
            "jb" => {
                fixture
                    .dispatch(
                        "callback_query",
                        callback(&format!("jb:{rule}"), CENTER_ADMIN, CARD_CHAT, 501),
                    )
                    .await
            }
            "jp" => {
                // Telegram initially reports a ban for the appeal. By the time
                // an admin acts, it reports the original verification mute.
                fixture.api.banned.lock().unwrap().insert(ACCOUNT);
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
                            .filter(|data| data.starts_with("jp:"))
                            .map(|data| (index, data))
                    })
                    .expect("the pending ban must be appealable");
                fixture.api.banned.lock().unwrap().remove(&ACCOUNT);
                fixture
                    .dispatch(
                        "callback_query",
                        callback(button, ADMIN, CARD_CHAT, FIXTURE_SENT_ID_BASE + index as i64 + 1),
                    )
                    .await;
            }
            "native unban" => native_change(&fixture, ADMIN, ACCOUNT, "kicked", "left").await,
            _ => unreachable!(),
        }

        assert_eq!(pending_count(&conn), 0, "{action}");
        assert_eq!(
            restore_actions(&conn),
            1,
            "{action} must queue the bot mute's restoration"
        );
        fixture.verifier.sweep_once().await.unwrap();
        assert!(
            !fixture.api.restrictions.lock().unwrap().contains_key(&ACCOUNT),
            "{action}"
        );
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
        if action == "/unban" {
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
async fn service_first_unknown_rule_ban_survives_its_native_twin() {
    let (_dir, fixture, conn, _rule) = setup().await;
    lose_ban_response(&fixture);
    fixture.api.wire.push_result(
        "getChatMember",
        Err(TgError::new(0, "fixture service-time membership unavailable")),
    );
    fixture.api.wire.push_result(
        "getChatMember",
        Err(TgError::new(0, "fixture membership response lost")),
    );
    let mut account = user(ACCOUNT);
    account["first_name"] = json!("alice");
    account["is_premium"] = json!(true);
    fixture
        .dispatch(
            "message",
            json!({"chat": group(CHAT), "from": account, "date": NOW, "message_id": 501, "new_chat_members": [account]}),
        )
        .await;
    assert_eq!(pending_count(&conn), 1);
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());

    join_at(&fixture, NOW + 1).await;
    assert_eq!(pending_count(&conn), 1);
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert_eq!(fixture.calls("restrictChatMember").len(), 1);
    let joins: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM member_joins WHERE chat_id=? AND user_id=?",
            [CHAT, ACCOUNT],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(joins, 1);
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
    assert_eq!(
        restore_actions(&conn),
        0,
        "pruning must never queue a verification unmute"
    );
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(
        fixture.calls("restrictChatMember").len(),
        1,
        "only the initial mute is allowed"
    );
    assert!(fixture.api.restrictions.lock().unwrap().contains_key(&ACCOUNT));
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

async fn assert_replay_keeps_pending_without_writes(fixture: &Fixture, conn: &Connection, date: i64) {
    join_at(fixture, date).await;
    assert_eq!(pending_count(conn), 1, "a replay must keep the original pending intent");
    assert_eq!(
        fixture.calls("restrictChatMember").len(),
        0,
        "a replay must not mute this member"
    );
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.calls("sendMessage").is_empty());
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
}

#[tokio::test]
async fn replay_of_pending_join_does_not_mute_a_kicked_member() {
    let (dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let fixture = reopen(&dir, true).await;
    assert_replay_keeps_pending_without_writes(&fixture, &conn, NOW).await;
}

#[tokio::test]
async fn replay_of_pending_join_does_not_mute_when_membership_lookup_fails() {
    let (dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let fixture = reopen(&dir, false).await;
    fixture
        .api
        .wire
        .push_result("getChatMember", Err(TgError::new(0, "fixture lookup failed")));
    assert_replay_keeps_pending_without_writes(&fixture, &conn, NOW).await;
}

#[tokio::test]
async fn replay_of_pending_join_survives_a_telegram_clock_ahead_of_the_bot() {
    let (dir, fixture, conn, _) = setup().await;
    let date = NOW + 120;
    interrupt_in_flight_ban_at(&fixture, date).await;
    drop(fixture);
    let fixture = reopen(&dir, true).await;
    assert_replay_keeps_pending_without_writes(&fixture, &conn, date).await;
}

#[tokio::test]
async fn unban_clears_a_pending_intent_when_the_telegram_clock_is_ahead() {
    let (dir, fixture, conn, rule) = setup().await;
    interrupt_in_flight_ban_at(&fixture, NOW + 120).await;
    drop(fixture);
    let fixture = reopen(&dir, true).await;
    fixture
        .dispatch("message", message(501, ADMIN, &format!("/unban {ACCOUNT}")))
        .await;
    assert_released(&fixture, &conn, rule);

    fixture.verifier.sweep_once().await.unwrap();
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn rejoin_with_a_pending_ban_mutes_the_member_and_saves_prior_permissions() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    conn.execute("UPDATE join_rule_pending_bans SET gate_restore=NULL", [])
        .unwrap();
    fixture.api.restrictions.lock().unwrap().insert(
        ACCOUNT,
        json!({
            "permissions":{"can_send_messages":true,"can_send_photos":false},
            "until_date":NOW + 600
        }),
    );

    // The join event is no newer than the intent. The member had a separate
    // restriction before the bot took ownership of the verification mute.
    let account = user(ACCOUNT);
    let mut event = json!({
        "chat":group(CHAT),"from":account,"date":NOW,
        "old_chat_member":{"status":"left","user":account},
        "new_chat_member":{"status":"restricted","is_member":true,"user":account,
            "until_date": NOW + 300, "can_send_messages":true, "can_send_photos":false}
    });
    fixture.dispatch("chat_member", event.clone()).await;
    assert_eq!(
        fixture.calls("restrictChatMember").len(),
        2,
        "a rejoin with no verification mute needs a new restriction before returning"
    );
    assert_eq!(
        fixture.api.restrictions.lock().unwrap()[&ACCOUNT]["permissions"]["can_send_messages"],
        false
    );
    assert_eq!(pending_count(&conn), 1);
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.calls("sendMessage").is_empty());

    let mut muted = fixture.api.restrictions.lock().unwrap()[&ACCOUNT]["permissions"].clone();
    muted["status"] = json!("restricted");
    muted["is_member"] = json!(true);
    muted["until_date"] = json!(0);
    muted["user"] = account;
    event["new_chat_member"] = muted;
    fixture.dispatch("chat_member", event).await;
    assert_eq!(
        fixture.calls("restrictChatMember").len(),
        2,
        "a muted rejoiner needs no restriction"
    );

    fixture
        .dispatch("message", message(501, ADMIN, &format!("/unban {ACCOUNT}")))
        .await;
    assert_eq!(restore_actions(&conn), 1);
    fixture.verifier.sweep_once().await.unwrap();
    let restored = &fixture.api.restrictions.lock().unwrap()[&ACCOUNT];
    assert_eq!(restored["permissions"]["can_send_messages"], true);
    assert_eq!(restored["permissions"]["can_send_photos"], false);
    assert_eq!(restored["until_date"], NOW + 600);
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
    let (button, card_id) = appeal_card(&fixture).await;
    fixture
        .dispatch("callback_query", callback(&button, ADMIN, CARD_CHAT, card_id))
        .await;
    assert_released(&fixture, &conn, rule);
}

async fn appeal_card(fixture: &Fixture) -> (String, i64) {
    fixture
        .dispatch(
            "message",
            json!({
                "message_id":501,"date":fixture.clock.unix_seconds(),"chat":{"id":ACCOUNT,"type":"private"},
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
    (button.to_owned(), card_id)
}

fn simulate_reban_claim(conn: &Connection, at: i64) {
    assert_eq!(
        conn.execute(
            "UPDATE join_rule_pending_bans SET reban_at=?3 WHERE (chat_id,user_id)=(?1,?2) AND reban_at IS NULL",
            [CHAT, ACCOUNT, at],
        )
        .unwrap(),
        1
    );
}

fn assert_recovered_release(fixture: &Fixture, conn: &Connection, rule: i64) {
    assert_released(fixture, conn, rule);
    assert_eq!(
        restore_actions(conn),
        1,
        "releasing the recovered ban must queue the saved permission restore"
    );
    let restore: (String, String) = conn.query_row(
        "SELECT status,payload FROM permission_actions WHERE (chat_id,user_id)=(?1,?2) AND kind='join_rule_restore'",
        [CHAT, ACCOUNT],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(restore, ("pending".into(), "null".into()));
}

async fn release_recovered_ban_from_appeal(claim_first: bool) {
    let (dir, fixture, conn, rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let fixture = reopen(&dir, true).await;
    let delay = Duration::from_secs(60);
    if claim_first {
        fixture.clock.advance(delay);
        simulate_reban_claim(&conn, fixture.clock.unix_seconds());
    }
    let (button, card_id) = appeal_card(&fixture).await;
    if !claim_first {
        fixture.clock.advance(delay);
        simulate_reban_claim(&conn, fixture.clock.unix_seconds());
    }
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(pending_count(&conn), 0);
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_some());
    fixture
        .dispatch("callback_query", callback(&button, ADMIN, CARD_CHAT, card_id))
        .await;
    assert_recovered_release(&fixture, &conn, rule);
}

#[tokio::test]
async fn appeal_after_reban_claim_releases_the_recovered_ban() {
    release_recovered_ban_from_appeal(true).await;
}

#[tokio::test]
async fn appeal_before_reban_claim_releases_the_recovered_ban() {
    release_recovered_ban_from_appeal(false).await;
}

#[tokio::test]
async fn bulk_unban_keeps_a_candidate_recovered_after_preparation() {
    let (dir, fixture, conn, rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let fixture = reopen(&dir, false).await;
    fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
    let (entered, prepared) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    *fixture.api.pause_send.lock().unwrap() = Some((entered, wait));
    let ((), ()) = tokio::join!(
        fixture.dispatch(
            "callback_query",
            callback(&format!("jb:{rule}"), CENTER_ADMIN, CARD_CHAT, 501)
        ),
        async {
            tokio::time::timeout(Duration::from_secs(5), prepared)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(state(&conn, rule), "suspended");
            // The suspension notice pauses the callback after candidate selection and before its release loop.
            fixture.clock.advance(Duration::from_secs(60));
            simulate_reban_claim(&conn, fixture.clock.unix_seconds());
            fixture.api.banned.lock().unwrap().insert(ACCOUNT);
            fixture.verifier.sweep_once().await.unwrap();
            assert_eq!(pending_count(&conn), 0);
            assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_some());
            resume.send(()).unwrap();
        }
    );
    assert_recovered_release(&fixture, &conn, rule);
}

#[tokio::test]
async fn bulk_unban_includes_a_recent_reban_of_a_stale_intent() {
    let (dir, fixture, conn, rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let fixture = reopen(&dir, false).await;
    fixture.clock.advance(Duration::from_secs(86_401));
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(
        fixture.calls("banChatMember").len(),
        1,
        "the sweep must re-ban the present member"
    );
    assert_eq!(pending_count(&conn), 0);
    fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jb:{rule}"), CENTER_ADMIN, CARD_CHAT, 501),
        )
        .await;
    assert_recovered_release(&fixture, &conn, rule);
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
    let old_rule = seed_rule(&conn, "suspended", 1_000_002);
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
    fixture.clock.advance(Duration::from_secs(31 * 86_400));
    fixture.verifier.sweep_once().await.unwrap();
    fixture.db.prune(fixture.clock.unix_seconds()).await.unwrap();
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(member_checks(&fixture), 6);
    assert_eq!(pending_count(&conn), 0);
    let messages = fixture.calls("sendMessage");
    let alerts: Vec<_> = messages.iter().filter(|body| body["chat_id"] == CARD_CHAT).collect();
    assert_eq!(
        alerts.len(),
        1,
        "exhausting lookups and later pruning must send one administrator alert"
    );
    let text = alerts[0]["text"].as_str().unwrap();
    assert!(text.contains(&format!("tg://user?id={ACCOUNT}")));
    assert!(text.contains(&CHAT.to_string()));
    assert!(text.contains("仍處於驗證禁言") && text.contains("請在 Telegram"));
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
