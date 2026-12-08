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
    ] {
        let (_dir, fixture, conn, _rule) = setup().await;
        fixture.api.wire.push_result("banChatMember", refusal);
        join(&fixture).await;

        assert_eq!(fixture.calls("banChatMember").len(), 1);
        assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());
        let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
        assert!(session.prompt_message_id.is_some());
        assert_eq!(pending_count(&conn), 0);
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
async fn ambiguous_ban_survives_until_swept_then_gate_quietly_closes_and_ban_is_actionable() {
    for appeal in [false, true] {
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
        let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
        fixture
            .clock
            .advance(Duration::from_secs((session.expires_at - NOW) as u64));
        fixture.verifier.sweep_once().await.unwrap();
        assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_some());
        assert_eq!(pending_count(&conn), 0);
        assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
        assert_eq!(
            fixture.calls("banChatMember").len(),
            1,
            "gate timeout must not remove an already banned member"
        );
        assert!(
            fixture
                .calls("deleteMessage")
                .iter()
                .any(|body| body["message_id"].as_i64() == session.prompt_message_id)
        );

        fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
        if appeal {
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
        } else {
            fixture
                .dispatch(
                    "callback_query",
                    callback(&format!("jb:{rule}"), CENTER_ADMIN, CARD_CHAT, 501),
                )
                .await;
        }
        assert_released(&fixture, &conn, rule);
    }
}

#[tokio::test]
async fn gate_rejection_cannot_replace_a_permanent_ban_awaiting_confirmation() {
    let (_dir, fixture, conn, _rule) = setup().await;
    lose_ban_response(&fixture);
    fixture.api.wire.push_result(
        "getChatMember",
        Err(TgError::new(0, "fixture membership response lost")),
    );
    join(&fixture).await;
    let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();

    fixture
        .verifier
        .finalize_fail(&session, "rejected", None, false, None)
        .await
        .unwrap();

    assert_eq!(
        fixture.calls("banChatMember").len(),
        1,
        "gate rejection must not replace the pending rule ban"
    );
    assert_eq!(pending_count(&conn), 1);
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
    fixture.verifier.sweep_once().await.unwrap();
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_some());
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
async fn exhausted_pending_row_does_not_block_a_new_ban_intent() {
    let (_dir, fixture, conn, _rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    conn.execute("UPDATE join_rule_pending_bans SET attempts=6", [])
        .unwrap();
    join(&fixture).await;
    assert!(
        fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_some(),
        "an exhausted intent must not block a new ban for that group and account"
    );
    assert_eq!(pending_count(&conn), 0);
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
async fn first_sweep_drops_an_intent_for_a_member_telegram_did_not_ban() {
    let (dir, fixture, conn, _rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let fixture = reopen(&dir, false).await;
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
async fn recovering_an_old_ban_preserves_its_time_without_sending_a_late_notice() {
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
    assert!(fixture.calls("sendMessage").is_empty());
    assert_eq!(pending_count(&conn), 0);
}
