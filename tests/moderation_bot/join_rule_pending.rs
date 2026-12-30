use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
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
    dispatch_join(fixture, date, 1, ACCOUNT, false).await;
}

async fn dispatch_join(fixture: &Fixture, date: i64, update: i64, actor: i64, via_request: bool) {
    dispatch_update(fixture, update, "chat_member", join_payload(date, actor, via_request)).await;
}

fn join_payload(date: i64, actor: i64, via_request: bool) -> Value {
    let mut account = user(ACCOUNT);
    account["first_name"] = json!("alice");
    account["is_premium"] = json!(true);
    json!({
        "chat":group(CHAT),"from":user(actor),"date":date,"via_join_request":via_request,
        "old_chat_member":{"status":"left","user":account},"new_chat_member":{"status":"member","user":account}
    })
}

async fn dispatch_update(fixture: &Fixture, update_id: i64, kind: &str, payload: Value) {
    fixture
        .bot
        .dispatch(Update::from_raw(json!({"update_id":update_id,(kind):payload})))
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

fn review_cards(fixture: &Fixture) -> Vec<Value> {
    fixture
        .calls("sendMessage")
        .into_iter()
        .filter(|body| {
            body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                .as_str()
                .is_some_and(|data| data.starts_with("jx:"))
        })
        .collect()
}

#[tokio::test]
async fn review_card_ambiguous_ban_keeps_the_mute_and_only_retries_delivery() {
    for result in [
        Err(TgError::new(503, "fixture server failure")),
        Err(TgError::new(0, "fixture transport failure")),
        Err(TgError::new(408, "fixture timeout")),
        Err(TgError::new(302, "fixture redirect")),
        Err(TgError {
            retry_after: Some(120),
            ..TgError::new(429, "fixture flood limit")
        }),
        Ok(json!("malformed result")),
    ] {
        let (_dir, fixture, conn, _) = setup().await;
        fixture.api.wire.push_result("banChatMember", result.clone());
        join(&fixture).await;
        for _ in 0..3 {
            fixture.clock.advance(Duration::from_secs(120));
            fixture.verifier.sweep_once().await.unwrap();
        }

        assert_eq!(fixture.calls("banChatMember").len(), 1, "{result:?}");
        let cards = review_cards(&fixture);
        assert_eq!(cards.len(), 1, "{result:?}");
        assert_eq!(cards[0]["chat_id"], CARD_CHAT);
        assert_eq!(member_checks(&fixture), 0);
        assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
        assert!(!fixture.calls("sendMessage").iter().any(|body| body["chat_id"] == CHAT));
        assert_eq!(fixture.calls("restrictChatMember").len(), 1);
        assert!(fixture.calls("unbanChatMember").is_empty());
        assert_eq!(pending_count(&conn), 1);
    }
}

#[tokio::test]
async fn review_card_restart_after_intent_commit_delivers_without_enforcement() {
    let (dir, fixture, conn, rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    fixture.db.note_chat(CHAT, "Example & Group", NOW).await.unwrap();
    assert_eq!(pending_count(&conn), 1);
    drop(fixture);

    let restarted = reopen(&dir, false).await;
    restarted.verifier.sweep_once().await.unwrap();
    assert_eq!(review_cards(&restarted).len(), 1);
    assert_eq!(
        review_cards(&restarted)[0]["text"],
        format!(
            "入群規則封鎖待處理\n群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Example &amp; Group</a> <code>{CHAT}</code>\n對象 {} <code>{ACCOUNT}</code>\n規則 #<code>{rule}</code>\n請確認是否永久封鎖或放行。",
            texts::mention(ACCOUNT, "alice")
        )
    );
    assert!(restarted.calls("banChatMember").is_empty());
    assert_eq!(member_checks(&restarted), 0);
    assert_eq!(pending_count(&conn), 1);
}

#[tokio::test]
async fn pending_review_missing_name_checks_only_for_display_and_never_repeats_the_ban() {
    for unavailable in [false, true] {
        let (_dir, fixture, conn, _) = setup().await;
        interrupt_in_flight_ban(&fixture).await;
        conn.execute(
            "UPDATE members SET full_name='',username=NULL WHERE chat_id=? AND user_id=?",
            [CHAT, ACCOUNT],
        )
        .unwrap();
        fixture.db.note_chat(CHAT, "Example Group", NOW).await.unwrap();
        assert_eq!(member_checks(&fixture), 0);
        if unavailable {
            fixture
                .api
                .wire
                .push_result("getChatMember", Err(TgError::new(403, "display lookup refused")));
        }
        let (card, _) = deliver_review(&fixture).await;
        let name = if unavailable { "未知成員" } else { "Test" };
        assert!(card["text"].as_str().unwrap().contains(&format!(
            "群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Example Group</a> <code>{CHAT}</code>\n對象 {} <code>{ACCOUNT}</code>",
            texts::mention(ACCOUNT, name)
        )));
        assert_eq!(member_checks(&fixture), 1);
        assert!(fixture.calls("banChatMember").is_empty());
        assert!(fixture.calls("unbanChatMember").is_empty());
        assert_eq!(pending_count(&conn), 1);
        assert_eq!(pending_delivery(&conn).0, -1);
    }
}

fn pending_delivery(conn: &Connection) -> (i64, i64) {
    conn.query_row(
        "SELECT retry_at,attempts FROM join_rule_pending_bans WHERE (chat_id,user_id)=(?1,?2)",
        [CHAT, ACCOUNT],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

fn review_button(card: &Value, action: &str) -> String {
    let prefix = format!("jx:{action}:");
    let data = card["reply_markup"]["inline_keyboard"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row.as_array().unwrap())
        .find_map(|button| {
            button["callback_data"]
                .as_str()
                .filter(|data| data.starts_with(&prefix))
        })
        .expect("card should have both decisions");
    assert_eq!(data.len(), 59, "five i64 fields in the unpadded review stamp");
    data.to_owned()
}

async fn click(fixture: &Fixture, update: i64, data: &str, actor: i64, chat: i64, id: i64) {
    let mut query = callback(data, actor, chat, id);
    query["id"] = json!(format!("fixture-callback-{update}"));
    dispatch_update(fixture, update, "callback_query", query).await;
}

async fn deliver_review(fixture: &Fixture) -> (Value, i64) {
    fixture.verifier.sweep_once().await.unwrap();
    let card = review_cards(fixture)
        .pop()
        .expect("a pending intent owes an admin review card");
    (card, fixture.last_sent_id())
}

fn assert_stale(fixture: &Fixture, prior_edits: usize) {
    let answers = fixture.calls("answerCallbackQuery");
    assert_eq!(answers.last().unwrap()["text"], "已處理");
    assert_eq!(answers.last().unwrap()["show_alert"], false);
    assert_eq!(fixture.calls("editMessageText").len(), prior_edits);
    assert!(fixture.calls("editMessageReplyMarkup").is_empty());
}

fn assert_card_edited(fixture: &Fixture, id: i64, text: &str) {
    let edits = fixture.calls("editMessageText");
    let [edit] = edits.as_slice() else {
        panic!("expected one card edit");
    };
    assert_eq!(edit["chat_id"], CARD_CHAT);
    assert_eq!(edit["message_id"], id);
    assert!(edit["text"].as_str().unwrap().contains(text));
    assert!(
        edit["reply_markup"]["inline_keyboard"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
}

#[tokio::test]
async fn review_card_send_failures_back_off_and_stay_owed_until_acknowledged() {
    for (error, delay) in [
        (Some(TgError::new(403, "fixture delivery denied")), 60),
        (
            Some(TgError {
                retry_after: Some(125),
                ..TgError::new(429, "fixture delivery flood limit")
            }),
            125,
        ),
        (None, 60),
    ] {
        let (dir, fixture, conn, _) = setup().await;
        interrupt_in_flight_ban(&fixture).await;
        drop(fixture);
        let path = dir.path().join("pending-rule-bans.db");
        let first = Fixture::open_at("enforce", error.is_some(), &[], &path).await;
        if let Some(error) = error {
            first.api.wire.push_result("sendMessage", Err(error));
        }
        first.verifier.sweep_once().await.unwrap();
        assert_eq!(pending_delivery(&conn), (NOW + delay, 1));
        assert!(first.calls("banChatMember").is_empty());
        drop(first);

        let corrected = reopen(&dir, false).await;
        corrected.clock.advance(Duration::from_secs(delay as u64 - 1));
        corrected.verifier.sweep_once().await.unwrap();
        assert!(review_cards(&corrected).is_empty());
        corrected.clock.advance(Duration::from_secs(1));
        let (card, _) = deliver_review(&corrected).await;
        assert_eq!(card["chat_id"], CARD_CHAT);
        assert_eq!(pending_delivery(&conn).0, -1);
    }
}

#[tokio::test]
async fn review_card_delivery_backoff_caps_at_one_hour_without_exhaustion() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    for delay in [60, 120, 240, 480, 960, 1_920, 3_600, 3_600] {
        fixture
            .api
            .wire
            .push_result("sendMessage", Err(TgError::new(403, "fixture delivery denied")));
        fixture.verifier.sweep_once().await.unwrap();
        assert_eq!(pending_delivery(&conn).0, fixture.clock.unix_seconds() + delay);
        fixture.clock.advance(Duration::from_secs(delay as u64));
    }
    assert_eq!(pending_count(&conn), 1);
    deliver_review(&fixture).await;
    assert_eq!(pending_delivery(&conn).0, -1);
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn review_card_delivery_batch_skips_superseded_rows() {
    let (_dir, fixture, mut conn, rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    let tx = conn.transaction().unwrap();
    for chat in [-1001234567890_i64, -1001234567891, -1002345678901, -1003456789012] {
        for user in 1_000_001..=1_000_008 {
            tx.execute(
                "INSERT INTO join_rule_pending_bans (chat_id,user_id,rule_id,requested_at,observed_at,siblings,retry_at)
                 VALUES (?1,?2,?3,?4,?4,'[]',?4)",
                [chat, user, rule, NOW - 1],
            ).unwrap();
            tx.execute(
                "INSERT INTO bans (chat_id,user_id,banned_at,by_id) VALUES (?1,?2,?3,?4)",
                [chat, user, NOW, ADMIN],
            )
            .unwrap();
        }
    }
    tx.commit().unwrap();
    deliver_review(&fixture).await;
    assert_eq!(review_cards(&fixture).len(), 1);
    assert_eq!(pending_delivery(&conn).0, -1);

    fixture.db.prune(NOW).await.unwrap();
    let remaining: i64 = conn
        .query_row("SELECT count(*) FROM join_rule_pending_bans", [], |row| row.get(0))
        .unwrap();
    assert_eq!(remaining, 1);
}

#[tokio::test]
async fn review_card_lost_delivery_marker_can_create_two_copies_with_one_decision() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    conn.execute_batch(
        "CREATE TRIGGER lose_delivery_marker BEFORE UPDATE OF retry_at ON join_rule_pending_bans
         WHEN NEW.retry_at=-1 BEGIN SELECT RAISE(ABORT, 'fixture lost delivery marker'); END;",
    )
    .unwrap();
    let _ = fixture.verifier.sweep_once().await;
    assert_eq!(review_cards(&fixture).len(), 1);
    assert!(pending_delivery(&conn).0 >= 0);
    let first_id = fixture.last_sent_id();
    conn.execute_batch("DROP TRIGGER lose_delivery_marker").unwrap();
    fixture.clock.advance(Duration::from_secs(3_601));
    let (card, second_id) = deliver_review(&fixture).await;
    let data = review_button(&card, "b");
    let cards = review_cards(&fixture);
    assert_eq!(cards.len(), 2);
    assert_eq!(review_button(&cards[0], "b"), data);
    click(&fixture, 2, &data, ADMIN, CARD_CHAT, first_id).await;
    click(&fixture, 3, &data, ADMIN, CARD_CHAT, second_id).await;
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert_eq!(pending_count(&conn), 0);
    assert_card_edited(&fixture, first_id, "已永久封鎖");
    assert_stale(&fixture, 1);
}

fn rule_ban_counters(conn: &Connection) -> (i64, i64, i64) {
    conn.query_row(
        "SELECT (SELECT count(*) FROM join_rule_hits),
                (SELECT coalesce(sum(bans),0) FROM join_rule_raid_counts),
                (SELECT coalesce(sum(rule_bans),0) FROM gate_raids)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

#[tokio::test]
async fn review_card_human_ban_consumes_row_without_rule_attribution() {
    let (_dir, fixture, conn, _) = setup().await;
    fixture.verifier.raid_on(CHAT).await.unwrap();
    interrupt_in_flight_ban(&fixture).await;
    fixture.db.note_chat(CHAT, "Example Group", NOW).await.unwrap();
    let before = rule_ban_counters(&conn);
    let (card, id) = deliver_review(&fixture).await;
    let data = review_button(&card, "b");
    click(&fixture, 2, &data, ADMIN, CARD_CHAT, id).await;
    assert_eq!(
        fixture.calls("banChatMember"),
        [json!({"chat_id":CHAT,"user_id":ACCOUNT})]
    );
    assert_eq!(pending_count(&conn), 0);
    let attribution: (Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT by_id,join_rule_id FROM bans WHERE (chat_id,user_id)=(?1,?2)",
            [CHAT, ACCOUNT],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(attribution, (Some(ADMIN), None));
    assert_eq!(rule_ban_counters(&conn), before);
    assert_card_edited(&fixture, id, "已永久封鎖");
    let edited = fixture.calls("editMessageText").pop().unwrap();
    assert!(edited["text"].as_str().unwrap().contains(&format!(
        "群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Example Group</a> <code>{CHAT}</code>\n對象 {} <code>{ACCOUNT}</code>",
        texts::mention(ACCOUNT, "alice")
    )));
}

#[tokio::test]
async fn review_card_concurrent_release_does_not_reverse_a_successful_ban() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    let (card, id) = deliver_review(&fixture).await;
    let ban = review_button(&card, "b");
    let release = review_button(&card, "r");
    let (started, resume) = pause_ban(&fixture);
    tokio::join!(click(&fixture, 2, &ban, ADMIN, CARD_CHAT, id), async {
        tokio::time::timeout(Duration::from_secs(5), started)
            .await
            .unwrap()
            .unwrap();
        let release = click(&fixture, 3, &release, ADMIN, CARD_CHAT, id);
        tokio::pin!(release);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut release)
                .await
                .is_err()
        );
        assert_eq!(
            fixture.calls("getChatMember"),
            [json!({"chat_id":CHAT,"user_id":ADMIN})],
            "the second decision must wait before checking live rights"
        );
        resume.send(()).unwrap();
        release.await;
    });
    assert_eq!(pending_count(&conn), 0);
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert!(fixture.calls("unbanChatMember").is_empty());
    assert_card_edited(&fixture, id, "已永久封鎖");
    assert_stale(&fixture, 1);
}

#[tokio::test]
async fn review_card_human_ban_failure_keeps_both_decisions_without_auto_retry() {
    for (result, feedback) in [
        (Ok(json!(false)), "Telegram 未接受封鎖"),
        (Err(TgError::new(403, "fixture ban denied")), "Telegram 未接受封鎖"),
        (
            Err(TgError::new(0, "fixture lost ban response")),
            "無法確認封鎖是否生效",
        ),
    ] {
        let (_dir, fixture, conn, _) = setup().await;
        interrupt_in_flight_ban(&fixture).await;
        let (card, id) = deliver_review(&fixture).await;
        let data = review_button(&card, "b");
        assert!(review_button(&card, "r").starts_with("jx:r:"));
        fixture.api.wire.push_result("banChatMember", result);
        click(&fixture, 2, &data, ADMIN, CARD_CHAT, id).await;
        fixture.clock.advance(Duration::from_secs(3_601));
        fixture.verifier.sweep_once().await.unwrap();
        assert_eq!(fixture.calls("banChatMember").len(), 1);
        assert_eq!(pending_count(&conn), 1);
        assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());
        assert!(
            fixture.calls("answerCallbackQuery").last().unwrap()["text"]
                .as_str()
                .unwrap()
                .contains(feedback)
        );
        assert!(fixture.calls("editMessageText").is_empty());
        assert!(fixture.calls("editMessageReplyMarkup").is_empty());
        click(&fixture, 3, &data, ADMIN, CARD_CHAT, id).await;
        assert_eq!(
            fixture.calls("banChatMember").len(),
            2,
            "an admin can choose to try again"
        );
        assert_eq!(pending_count(&conn), 0);
    }
}

#[tokio::test]
async fn review_card_reports_accepted_ban_if_local_settlement_fails() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    let (card, id) = deliver_review(&fixture).await;
    conn.execute_batch(
        "CREATE TRIGGER reject_human_ban BEFORE INSERT ON bans
         BEGIN SELECT RAISE(ABORT, 'fixture cannot record ban'); END;",
    )
    .unwrap();
    click(&fixture, 2, &review_button(&card, "b"), ADMIN, CARD_CHAT, id).await;
    let answers = fixture.calls("answerCallbackQuery");
    let text = answers.last().unwrap()["text"].as_str().unwrap();
    assert!(text.contains("Telegram 已接受封鎖，但本機記錄失敗") && text.contains("/unban"));
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert!(fixture.api.banned.lock().unwrap().contains(&ACCOUNT));
    assert_eq!(pending_count(&conn), 1);
    assert!(fixture.calls("editMessageText").is_empty());
}

fn seed_pending_siblings(conn: &Connection) -> (i64, i64) {
    let sibling = seed_rule(conn, "shadow", ACCOUNT);
    let reobserved = seed_rule(conn, "shadow", ACCOUNT);
    conn.execute("UPDATE join_rules SET owner_reobserved=1 WHERE id=?1", [reobserved])
        .unwrap();
    conn.execute(
        "UPDATE join_rule_pending_bans SET siblings=?1 WHERE (chat_id,user_id)=(?2,?3)",
        rusqlite::params![json!([sibling, reobserved]).to_string(), CHAT, ACCOUNT],
    )
    .unwrap();
    (sibling, reobserved)
}

#[tokio::test]
async fn review_card_release_settles_the_mute_or_permanent_ban_and_current_rules() {
    for kicked in [false, true] {
        let (_dir, fixture, conn, rule) = setup().await;
        interrupt_in_flight_ban(&fixture).await;
        let (sibling, reobserved) = seed_pending_siblings(&conn);
        fixture.db.note_chat(CHAT, "Example Group", NOW).await.unwrap();
        if kicked {
            fixture.api.banned.lock().unwrap().insert(ACCOUNT);
            fixture.api.banned_until.lock().unwrap().insert(ACCOUNT, Some(0));
        }
        let (card, id) = deliver_review(&fixture).await;
        fixture.clock.advance(Duration::from_secs(60));
        click(&fixture, 2, &review_button(&card, "r"), ADMIN, CARD_CHAT, id).await;
        let release_at = || {
            conn.query_row(
                "SELECT max(at) FROM learner_feedback_receipts WHERE chat_id=?1 AND user_id=?2 AND removed=0",
                [CHAT, ACCOUNT],
                |row| row.get::<_, Option<i64>>(0),
            )
            .unwrap()
        };
        assert_eq!(release_at(), None);
        assert_eq!(pending_count(&conn), 0);
        assert_eq!(state(&conn, rule), "suspended");
        assert_eq!(state(&conn, sibling), "suspended");
        assert_eq!(state(&conn, reobserved), "shadow");
        let until: i64 = conn
            .query_row(
                "SELECT until FROM join_rule_exemptions WHERE (rule_id,chat_id,user_id)=(?1,?2,?3)",
                [rule, CHAT, ACCOUNT],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(until, NOW + 60 + 86_400);
        assert_card_edited(&fixture, id, "已放行此成員，並給予 24 小時豁免");
        let edited = fixture.calls("editMessageText").pop().unwrap();
        assert!(edited["text"].as_str().unwrap().contains(&format!(
            "群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Example Group</a> <code>{CHAT}</code>\n對象 {} <code>{ACCOUNT}</code>",
            texts::mention(ACCOUNT, "Test")
        )));
        if kicked {
            assert_released(&fixture, &conn, rule);
        } else {
            assert!(fixture.calls("unbanChatMember").is_empty());
            assert_eq!(restore_actions(&conn), 1);
            fixture.api.wire.push_result("restrictChatMember", Ok(json!(false)));
            fixture.verifier.sweep_once().await.unwrap();
            assert_eq!(release_at(), None);
            fixture.clock.advance(Duration::from_secs(30));
            fixture.verifier.sweep_once().await.unwrap();
            assert_eq!(release_at(), Some(NOW + 90));
            assert!(!fixture.api.restrictions.lock().unwrap().contains_key(&ACCOUNT));
        }
    }
}

#[tokio::test]
async fn review_card_release_leaves_an_unknown_or_temporary_kick_untouched() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    fixture.api.banned.lock().unwrap().insert(ACCOUNT);
    let (card, id) = deliver_review(&fixture).await;
    let data = review_button(&card, "r");
    for (i, expiry) in [None, Some(NOW + 300)].into_iter().enumerate() {
        fixture.api.banned_until.lock().unwrap().insert(ACCOUNT, expiry);
        click(&fixture, i as i64 + 2, &data, ADMIN, CARD_CHAT, id).await;
        assert!(fixture.calls("unbanChatMember").is_empty());
        assert_eq!(pending_count(&conn), 1);
        assert!(fixture.calls("editMessageText").is_empty());
        assert!(
            fixture.calls("answerCallbackQuery").last().unwrap()["text"]
                .as_str()
                .unwrap()
                .contains("無法完成放行")
        );
    }
}

#[tokio::test]
async fn review_card_release_leaves_foreign_restrictions_untouched() {
    for verification_shaped in [true, false] {
        let (_dir, fixture, conn, _) = setup().await;
        interrupt_in_flight_ban(&fixture).await;
        if verification_shaped {
            // The mute looks like ours, but ownership was disowned by an intervening change.
            conn.execute("UPDATE join_rule_pending_bans SET gate_restore=NULL", [])
                .unwrap();
        } else {
            fixture.api.restrictions.lock().unwrap().insert(
                ACCOUNT,
                json!({
                    "permissions":{"can_send_messages":true,"can_send_photos":false},
                    "until_date":NOW + 900
                }),
            );
        }
        let (card, id) = deliver_review(&fixture).await;
        click(&fixture, 2, &review_button(&card, "r"), ADMIN, CARD_CHAT, id).await;
        assert_eq!(pending_count(&conn), 1);
        assert_eq!(restore_actions(&conn), 0);
        assert_eq!(fixture.calls("restrictChatMember").len(), 1);
        assert!(fixture.calls("unbanChatMember").is_empty());
        assert!(fixture.calls("editMessageText").is_empty());
    }
}

#[tokio::test]
async fn review_ownership_does_not_authorize_either_pending_join_decision() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    let (card, id) = deliver_review(&fixture).await;
    fixture.enable_review_owner(CENTER_ADMIN);
    for (update, action) in [(2, "b"), (3, "r")] {
        click(
            &fixture,
            update,
            &review_button(&card, action),
            CENTER_ADMIN,
            CARD_CHAT,
            id,
        )
        .await;
        assert_eq!(
            fixture.calls("answerCallbackQuery").last().unwrap()["text"],
            texts::ADMIN_ONLY_COMMAND
        );
        assert_eq!(pending_count(&conn), 1);
    }
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.calls("unbanChatMember").is_empty());
    assert!(fixture.calls("editMessageText").is_empty());
    assert_eq!(fixture.calls("restrictChatMember").len(), 1);
}

#[tokio::test]
async fn review_card_rejects_unauthorized_or_malformed_clicks() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    let (card, id) = deliver_review(&fixture).await;
    let data = review_button(&card, "b");
    for (i, (data, actor, chat)) in [
        (data.as_str(), ADMIN, CHAT),
        (data.as_str(), BOT, CARD_CHAT),
        (data.as_str(), CENTER_ADMIN, CARD_CHAT),
        ("jx:b:malformed", ADMIN, CARD_CHAT),
    ]
    .into_iter()
    .enumerate()
    {
        click(&fixture, i as i64 + 2, data, actor, chat, id).await;
    }
    assert_eq!(pending_count(&conn), 1);
    assert!(fixture.calls("editMessageText").is_empty());
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.calls("unbanChatMember").is_empty());
    assert_eq!(fixture.calls("restrictChatMember").len(), 1);
    click(&fixture, 6, &data, ADMIN, CARD_CHAT, id).await;
    assert_eq!(pending_count(&conn), 0);
    assert_eq!(fixture.calls("banChatMember").len(), 1);
}

async fn member_change(fixture: &Fixture, update: i64, date: i64, actor: i64, old: &str, new: &str) {
    dispatch_update(
        fixture,
        update,
        "chat_member",
        json!({
            "chat":group(CHAT),"from":user(actor),"date":date,
            "old_chat_member":{"status":old,"user":user(ACCOUNT),"is_member":true,"until_date":0},
            "new_chat_member":{"status":new,"user":user(ACCOUNT),"is_member":new == "member"}
        }),
    )
    .await;
}

#[tokio::test]
async fn review_card_click_after_release_group_kick_or_native_release_is_stale() {
    for decision in ["release", "kick", "native"] {
        let (_dir, fixture, conn, _) = setup().await;
        interrupt_in_flight_ban(&fixture).await;
        let (card, id) = deliver_review(&fixture).await;
        fixture.clock.advance(Duration::from_secs(1));
        match decision {
            "release" => click(&fixture, 2, &review_button(&card, "r"), ADMIN, CARD_CHAT, id).await,
            "kick" => dispatch_update(&fixture, 2, "message", message(501, ADMIN, &format!("/kick {ACCOUNT}"))).await,
            "native" => member_change(&fixture, 2, NOW + 1, ADMIN, "restricted", "member").await,
            _ => unreachable!(),
        }
        assert_eq!(pending_count(&conn), 0, "{decision}");
        let before = fixture.api.wire.calls().len();
        let edits = fixture.calls("editMessageText").len();
        click(&fixture, 3, &review_button(&card, "b"), ADMIN, CARD_CHAT, id).await;
        assert_stale(&fixture, edits);
        assert_eq!(
            fixture.api.wire.calls()[before..]
                .iter()
                .filter(|(method, _)| {
                    matches!(
                        method.as_str(),
                        "banChatMember" | "unbanChatMember" | "restrictChatMember"
                    )
                })
                .count(),
            0,
            "{decision}"
        );
    }
}

#[tokio::test]
async fn review_card_a_processed_newer_join_invalidates_the_old_card_before_exemptions() {
    for (actor, via_request, needs_gate) in [(ACCOUNT, false, true), (ADMIN, false, false), (ACCOUNT, true, false)] {
        let (_dir, fixture, conn, rule) = setup().await;
        interrupt_in_flight_ban(&fixture).await;
        let (card, id) = deliver_review(&fixture).await;
        conn.execute("UPDATE join_rules SET state='suspended' WHERE id=?1", [rule])
            .unwrap();
        fixture.api.restrictions.lock().unwrap().remove(&ACCOUNT);
        fixture.clock.advance(Duration::from_secs(1));
        dispatch_join(&fixture, NOW + 1, 2, actor, via_request).await;
        assert_eq!(pending_count(&conn), 0);
        assert_eq!(
            fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some(),
            needs_gate
        );
        click(&fixture, 3, &review_button(&card, "b"), ADMIN, CARD_CHAT, id).await;
        assert_stale(&fixture, 0);
        assert!(fixture.calls("banChatMember").is_empty());
    }
}

#[tokio::test]
async fn review_card_a_replacement_join_in_the_same_local_second_has_a_new_stamp() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    let (old, id) = deliver_review(&fixture).await;
    fixture.api.wire.push_result(
        "banChatMember",
        Err(TgError::new(503, "fixture lost replacement ban response")),
    );
    dispatch_join(&fixture, NOW + 1, 2, ACCOUNT, false).await;
    assert_eq!(fixture.clock.unix_seconds(), NOW);
    assert_eq!(pending_count(&conn), 1);
    let (new, _) = deliver_review(&fixture).await;
    let old_button = review_button(&old, "b");
    assert_ne!(old_button, review_button(&new, "b"));
    click(&fixture, 3, &old_button, ADMIN, CARD_CHAT, id).await;
    assert_stale(&fixture, 0);
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert_eq!(pending_count(&conn), 1);
}

#[tokio::test]
async fn review_card_pending_direct_join_replays_make_no_telegram_calls() {
    let (dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    let fixture = reopen(&dir, false).await;
    join_at(&fixture, NOW).await;
    dispatch_join(&fixture, NOW - 1, 2, ACCOUNT, false).await;
    dispatch_join(&fixture, NOW - 1, 3, ADMIN, false).await;
    assert_eq!(pending_count(&conn), 1);
    assert!(fixture.api.wire.calls().is_empty());
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
}

#[tokio::test]
async fn fix_round_same_second_rejoin_retires_review_but_replays_do_not() {
    let (_dir, fixture, conn, rule) = setup().await;
    fixture
        .api
        .wire
        .push_result("banChatMember", Err(TgError::new(503, "fixture lost ban response")));
    dispatch_join(&fixture, NOW, 10, ACCOUNT, false).await;
    let (card, id) = deliver_review(&fixture).await;
    let old_button = review_button(&card, "b");

    member_change(&fixture, 11, NOW, ACCOUNT, "restricted", "left").await;
    fixture.api.restrictions.lock().unwrap().remove(&ACCOUNT);
    let before = fixture.api.wire.calls().len();
    dispatch_join(&fixture, NOW, 10, ACCOUNT, false).await;
    assert_eq!(fixture.api.wire.calls().len(), before, "the same update is read-only");
    dispatch_join(&fixture, NOW, 9, ACCOUNT, false).await;
    assert_eq!(
        fixture.api.wire.calls().len(),
        before,
        "an older same-second update is read-only"
    );
    assert_eq!(pending_count(&conn), 1);

    conn.execute("UPDATE join_rules SET state='suspended' WHERE id=?1", [rule])
        .unwrap();
    dispatch_join(&fixture, NOW, 12, ACCOUNT, false).await;
    assert!(
        fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some(),
        "a newer same-second join must enter the gate"
    );
    assert_eq!(pending_count(&conn), 0);
    assert!(fixture.api.restrictions.lock().unwrap().contains_key(&ACCOUNT));

    click(&fixture, 13, &old_button, ADMIN, CARD_CHAT, id).await;
    assert_stale(&fixture, 0);
    assert_eq!(fixture.calls("banChatMember").len(), 1);
}

#[tokio::test]
async fn fix_round_pending_join_replay_preserves_permission_actions() {
    let (_dir, fixture, conn, rule) = setup().await;
    fixture
        .api
        .wire
        .push_result("banChatMember", Err(TgError::new(503, "fixture lost ban response")));
    dispatch_join(&fixture, NOW, 10, ACCOUNT, false).await;
    member_change(&fixture, 11, NOW, ACCOUNT, "restricted", "left").await;
    conn.execute(
        "INSERT INTO permission_actions(chat_id,user_id,kind,payload,due_at,created_at)
         VALUES (?1,?2,'join_rule_restore','null',?3+60,?3)",
        [CHAT, ACCOUNT, NOW],
    )
    .unwrap();
    let status = || {
        conn.query_row("SELECT status FROM permission_actions", [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
    };
    for id in [10, 9] {
        dispatch_join(&fixture, NOW, id, ACCOUNT, false).await;
        assert_eq!(status(), "pending", "replay {id} must not cancel queued permissions");
    }
    conn.execute("UPDATE join_rules SET state='suspended' WHERE id=?1", [rule])
        .unwrap();
    dispatch_join(&fixture, NOW, 12, ACCOUNT, false).await;
    assert_eq!(status(), "cancelled", "the newer join still retires the old action");
}

#[tokio::test]
async fn fix_round_admin_invite_cannot_let_the_old_card_ban_a_replacement() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    let (old, id) = deliver_review(&fixture).await;
    let old_button = review_button(&old, "b");
    dispatch_join(&fixture, NOW + 1, 2, ADMIN, false).await;
    assert_eq!(pending_count(&conn), 0, "the invite must leave no replacement row");

    fixture.api.wire.push_result(
        "banChatMember",
        Err(TgError::new(503, "fixture lost replacement ban response")),
    );
    dispatch_join(&fixture, NOW + 2, 3, ACCOUNT, false).await;
    assert_eq!(fixture.clock.unix_seconds(), NOW);
    assert_eq!(pending_count(&conn), 1);
    let before = fixture.calls("banChatMember").len();
    click(&fixture, 4, &old_button, ADMIN, CARD_CHAT, id).await;
    assert_eq!(
        fixture.calls("banChatMember").len(),
        before,
        "the old card must never send another ban"
    );
    assert_stale(&fixture, 0);
    assert_eq!(pending_count(&conn), 1);
}

#[tokio::test]
async fn fix_round_replacement_ban_records_the_real_local_time() {
    for raid in [false, true] {
        let (_dir, fixture, conn, _) = setup().await;
        if raid {
            fixture.verifier.raid_on(CHAT).await.unwrap();
        }
        interrupt_in_flight_ban(&fixture).await;
        dispatch_join(&fixture, NOW + 1, 2, ACCOUNT, false).await;
        assert_eq!(pending_count(&conn), 0);
        assert_eq!(fixture.clock.unix_seconds(), NOW);
        let times: (Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT last_non_raid_ban_at,last_raid_ban_at FROM join_rule_hits WHERE action='ban'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            times,
            if raid { (None, Some(NOW)) } else { (Some(NOW), None) },
            "raid={raid}"
        );
    }
}

#[tokio::test]
async fn fix_round_missing_update_id_still_gates_without_automatic_rule_enforcement() {
    let (_dir, fixture, conn, _) = setup().await;
    fixture
        .bot
        .dispatch(Update::from_raw(
            json!({"chat_member": join_payload(NOW, ACCOUNT, false)}),
        ))
        .await;
    assert!(fixture.calls("banChatMember").is_empty());
    assert_eq!(pending_count(&conn), 0);
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some());
}

#[tokio::test]
async fn fix_round_review_stamp_carries_the_update_id_or_legacy_zero() {
    for legacy in [false, true] {
        let (_dir, fixture, conn, rule) = setup().await;
        if legacy {
            conn.execute(
                "INSERT INTO join_rule_pending_bans(chat_id,user_id,rule_id,requested_at,observed_at,siblings,retry_at,join_event_at)
                 VALUES (?1,?2,?3,?4,?4,'[]',?4,?4)",
                [CHAT, ACCOUNT, rule, NOW],
            )
            .unwrap();
            dispatch_join(&fixture, NOW, 17, ACCOUNT, false).await;
            assert!(
                fixture.api.wire.calls().is_empty(),
                "a legacy row uses strict-date ordering"
            );
            assert_eq!(pending_count(&conn), 1);
        } else {
            fixture
                .api
                .wire
                .push_result("banChatMember", Err(TgError::new(503, "fixture lost ban response")));
            dispatch_join(&fixture, NOW, 17, ACCOUNT, false).await;
        }
        let (card, _) = deliver_review(&fixture).await;
        let data = review_button(&card, "b");
        let fields = [rule, CHAT, ACCOUNT, NOW, if legacy { 0 } else { 17 }];
        assert_eq!(data.len(), 59);
        assert_eq!(
            URL_SAFE_NO_PAD.decode(&data[5..]).unwrap(),
            fields.map(i64::to_be_bytes).as_flattened()
        );
    }
}

#[tokio::test]
async fn fix_round_delivery_requires_acknowledgment_in_the_destination_chat() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    let mut delivery_states = Vec::new();
    for (response, advance) in [
        (json!({}), 60),
        (json!({"chat":{"id":CHAT}}), 120),
        (json!({"chat":{"id":CARD_CHAT}}), 0),
    ] {
        fixture.api.wire.push_result("sendMessage", Ok(response));
        fixture.verifier.sweep_once().await.unwrap();
        delivery_states.push(pending_delivery(&conn));
        fixture.clock.advance(Duration::from_secs(advance));
    }
    assert_eq!(delivery_states, [(NOW + 60, 1), (NOW + 180, 2), (-1, 2)]);
    assert_eq!(review_cards(&fixture).len(), 3);
}

#[tokio::test]
async fn fix_round_group_unban_retires_an_independently_masked_review() {
    let (_dir, fixture, conn, rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    conn.execute("UPDATE join_rules SET shadow_since=?2 WHERE id=?1", [rule, NOW - 60])
        .unwrap();
    conn.execute(
        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(?1,?2,?3,'shadow',?4,?4)",
        [rule, CHAT, ACCOUNT, NOW - 25],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO bans(chat_id,user_id,banned_at,by_id) VALUES(?1,?2,?3,?4)",
        [CHAT, ACCOUNT, NOW, ADMIN],
    )
    .unwrap();
    fixture.api.banned.lock().unwrap().insert(ACCOUNT);
    fixture.clock.set(UNIX_EPOCH + Duration::from_secs((NOW - 20) as u64));
    dispatch_update(
        &fixture,
        2,
        "message",
        message(501, ADMIN, &format!("/unban {ACCOUNT}")),
    )
    .await;
    assert_eq!(fixture.calls("unbanChatMember").len(), 1);
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());
    let after_release = pending_count(&conn);
    fixture.clock.advance(Duration::from_secs(30));
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(
        (after_release, review_cards(&fixture).len()),
        (0, 0),
        "removing the independent ban must not revive the review"
    );
    assert_eq!(
        state(&conn, rule),
        "active",
        "ordinary release must not suspend the matching rule"
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM join_rule_exemptions", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn final_turn_core_migration_preserves_legacy_intent_when_learner_migration_fails() {
    let (dir, fixture, conn, rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    drop(fixture);
    conn.execute_batch(
        "ALTER TABLE join_rule_pending_bans DROP COLUMN join_update_id;
         CREATE TRIGGER fail_learner_migration BEFORE INSERT ON learner_state
         BEGIN SELECT RAISE(ABORT, 'fixture rejects learner migration'); END;",
    )
    .unwrap();
    let failure = conn
        .execute("INSERT OR IGNORE INTO learner_state(id) VALUES(1)", [])
        .unwrap_err();
    assert!(failure.to_string().contains("fixture rejects learner migration"));
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0)).unwrap();

    for _ in 0..2 {
        let db = Db::open(dir.path().join("pending-rule-bans.db")).await.unwrap();
        let columns: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('join_rule_pending_bans') WHERE name='join_update_id'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(columns, 1, "core migration must add the column before learner fails");
        let intent: (i64, i64, Option<i64>) = conn
            .query_row(
                "SELECT rule_id,requested_at,join_update_id FROM join_rule_pending_bans WHERE (chat_id,user_id)=(?1,?2)",
                [CHAT, ACCOUNT],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(intent, (rule, NOW, None));
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            version
        );
        db.close().await.unwrap();
    }
}

#[tokio::test]
async fn final_turn_missing_pending_table_still_allows_direct_gate() {
    let (_dir, fixture, conn, _) = setup().await;
    conn.execute_batch("DROP VIEW join_rule_pending_candidates; DROP TABLE join_rule_pending_bans;")
        .unwrap();

    dispatch_join(&fixture, NOW, 1, ACCOUNT, false).await;

    assert!(fixture.calls("banChatMember").is_empty());
    assert_eq!(pending_count(&conn), 0);
    assert!(
        fixture.api.restrictions.lock().unwrap().contains_key(&ACCOUNT),
        "the direct join must still be muted"
    );
    let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
    assert!(
        session.prompt_message_id.is_some(),
        "the direct join must still receive its gate prompt"
    );
    assert!(fixture.calls("sendMessage").iter().any(|body| body["chat_id"] == CHAT));
}

#[tokio::test]
async fn final_turn_raid_ban_keeps_attribution_when_acceptance_clock_steps_back() {
    let (_dir, fixture, conn, rule) = setup().await;
    fixture.verifier.raid_on(CHAT).await.unwrap();
    let (raid_id, started_at): (i64, i64) = conn
        .query_row(
            "SELECT id,started_at FROM gate_raids WHERE chat_id=?1 AND ended_at IS NULL",
            [CHAT],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(started_at, NOW);
    let messages_before_ban = fixture.calls("sendMessage").len();
    let (started, release) = pause_ban(&fixture);
    tokio::join!(join(&fixture), async {
        tokio::time::timeout(Duration::from_secs(5), started)
            .await
            .expect("the join never reached the permanent ban request")
            .unwrap();
        let requested_at: i64 = conn
            .query_row(
                "SELECT requested_at FROM join_rule_pending_bans WHERE (chat_id,user_id)=(?1,?2)",
                [CHAT, ACCOUNT],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(requested_at, NOW);
        fixture.clock.set(UNIX_EPOCH + Duration::from_secs((NOW - 1) as u64));
        release.send(()).unwrap();
    });
    assert_eq!(fixture.clock.unix_seconds(), NOW - 1);
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_some());
    let attribution: (Option<i64>, Option<i64>, Option<String>) = conn
        .query_row(
            "SELECT last_non_raid_ban_at,last_raid_ban_at,last_ban_raid_key FROM join_rule_hits WHERE action='ban'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(attribution, (None, Some(NOW), Some(format!("{raid_id}:{NOW}"))));
    let raid_bans: (i64, i64) = conn
        .query_row(
            "SELECT c.bans,r.rule_bans FROM join_rule_raid_counts c JOIN gate_raids r ON r.id=c.raid_id
             WHERE (c.raid_id,c.rule_id)=(?1,?2)",
            [raid_id, rule],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(raid_bans, (1, 1));
    assert_eq!(fixture.calls("sendMessage").len(), messages_before_ban);
    let notices: i64 = conn
        .query_row("SELECT count(*) FROM join_rule_ban_notices", [], |row| row.get(0))
        .unwrap();
    assert_eq!(notices, 0);
}

#[tokio::test]
async fn last_fix_round_replacement_retires_the_old_appeal() {
    let (_dir, fixture, conn, rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    fixture.api.banned.lock().unwrap().insert(ACCOUNT);
    let (old_appeal, message_id) = appeal_card(&fixture).await;
    fixture.api.banned.lock().unwrap().remove(&ACCOUNT);

    fixture
        .api
        .wire
        .push_result("banChatMember", Err(TgError::new(503, "fixture lost response")));
    dispatch_join(&fixture, NOW + 1, 3, ACCOUNT, false).await;
    let identity = || {
        conn.query_row(
            "SELECT rule_id,requested_at,join_update_id FROM join_rule_pending_bans WHERE (chat_id,user_id)=(?1,?2)",
            [CHAT, ACCOUNT],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
        )
        .unwrap()
    };
    assert_eq!(
        identity(),
        (rule, NOW, 3),
        "the new join must replace the row in the same local second"
    );

    fixture.api.banned.lock().unwrap().insert(ACCOUNT);
    let edits = fixture.calls("editMessageText").len();
    let restrictions = fixture.calls("restrictChatMember").len();
    click(&fixture, 4, &old_appeal, ADMIN, CARD_CHAT, message_id).await;
    assert!(
        fixture.calls("unbanChatMember").is_empty(),
        "the old appeal must not release the replacement"
    );
    assert_eq!(fixture.calls("restrictChatMember").len(), restrictions);
    assert_eq!(fixture.calls("editMessageText").len(), edits);
    assert_eq!(
        fixture.calls("answerCallbackQuery").last().unwrap()["text"],
        "這個按鈕已失效。"
    );
    assert_eq!(identity(), (rule, NOW, 3));
}

#[tokio::test]
async fn last_fix_round_recorded_rule_release_clears_masked_pending_row() {
    let (_dir, fixture, conn, pending_rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    let recorded_rule = seed_rule(&conn, "active", 1_000_002);
    conn.execute(
        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(?1,?2,?3,'ban',?4,?4)",
        [recorded_rule, CHAT, ACCOUNT, NOW],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO bans(chat_id,user_id,banned_at,join_rule_id) VALUES(?1,?2,?3,?4)",
        [CHAT, ACCOUNT, NOW, recorded_rule],
    )
    .unwrap();
    fixture.api.banned.lock().unwrap().insert(ACCOUNT);
    fixture.clock.set(UNIX_EPOCH + Duration::from_secs((NOW - 1) as u64));
    dispatch_update(
        &fixture,
        2,
        "message",
        message(501, ADMIN, &format!("/unban {ACCOUNT}")),
    )
    .await;

    assert_eq!(fixture.calls("unbanChatMember").len(), 1);
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());
    let rows = pending_count(&conn);
    fixture.clock.advance(Duration::from_secs(2));
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(
        (rows, review_cards(&fixture).len()),
        (0, 0),
        "the release must not revive the masked pending row"
    );
    assert_eq!(state(&conn, pending_rule), "active");
    assert_eq!(state(&conn, recorded_rule), "suspended");
    let exemptions = conn
        .prepare("SELECT rule_id FROM join_rule_exemptions")
        .unwrap()
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(exemptions, [recorded_rule]);
    let suspensions = fixture
        .calls("sendMessage")
        .iter()
        .filter(|body| body["chat_id"] == CARD_CHAT && body["text"].as_str().is_some_and(|text| text.contains("暫停")))
        .count();
    assert_eq!(suspensions, 1);
}

#[tokio::test]
async fn last_fix_round_zero_message_id_does_not_acknowledge_delivery() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    fixture
        .api
        .wire
        .push_result("sendMessage", Ok(json!({"chat":{"id":CARD_CHAT},"message_id":0})));
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(
        pending_delivery(&conn),
        (NOW + 60, 1),
        "a zero message ID leaves delivery owed"
    );

    fixture.clock.advance(Duration::from_secs(60));
    fixture
        .api
        .wire
        .push_result("sendMessage", Ok(json!({"chat":{"id":CARD_CHAT},"message_id":42})));
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(pending_delivery(&conn), (-1, 1));
    assert_eq!(review_cards(&fixture).len(), 2);
}

#[tokio::test]
async fn review_card_is_not_owed_after_a_known_ban_and_failed_rollback() {
    let (_dir, fixture, conn, _) = setup().await;
    accept_unrecordable_ban(&fixture, &conn).await;
    assert!(
        !fixture.calls("sendMessage").is_empty(),
        "the rollback alert must already have been sent"
    );
    let before = fixture.api.wire.calls().len();
    fixture.verifier.sweep_once().await.unwrap();
    assert!(review_cards(&fixture).is_empty());
    assert_eq!(pending_delivery(&conn).0, -1);
    assert_eq!(fixture.api.wire.calls().len(), before);
}

#[tokio::test]
async fn review_card_release_consumes_the_intent_and_queues_restore_if_clock_moves_back() {
    let (_dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    let (card, id) = deliver_review(&fixture).await;
    fixture.clock.set(UNIX_EPOCH + Duration::from_secs((NOW - 20) as u64));
    click(&fixture, 2, &review_button(&card, "r"), ADMIN, CARD_CHAT, id).await;
    assert_eq!(pending_count(&conn), 0);
    assert_eq!(restore_actions(&conn), 1);
}

#[tokio::test]
async fn native_pending_release_suspends_current_pending_siblings() {
    for old in ["kicked", "restricted"] {
        let (_dir, fixture, conn, rule) = setup().await;
        interrupt_in_flight_ban(&fixture).await;
        let (sibling, reobserved) = seed_pending_siblings(&conn);
        let new = if old == "kicked" { "left" } else { "member" };
        member_change(&fixture, 2, NOW + 1, ADMIN, old, new).await;
        assert_eq!(pending_count(&conn), 0);
        assert_eq!(state(&conn, rule), "suspended");
        assert_eq!(state(&conn, sibling), "suspended");
        assert_eq!(state(&conn, reobserved), "shadow");
    }
}

#[tokio::test]
async fn review_card_remains_actionable_after_a_departure_and_thirty_one_days() {
    let (_dir, fixture, conn, rule) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    conn.execute("UPDATE join_rule_pending_bans SET attempts=6", [])
        .unwrap();
    let (card, id) = deliver_review(&fixture).await;
    fixture.api.restrictions.lock().unwrap().remove(&ACCOUNT);
    fixture.api.left.lock().unwrap().insert(ACCOUNT);
    member_change(&fixture, 2, NOW + 1, ACCOUNT, "restricted", "left").await;
    assert_eq!(pending_count(&conn), 1);
    conn.execute("UPDATE join_rules SET state='suspended' WHERE id=?1", [rule])
        .unwrap();
    fixture.clock.advance(Duration::from_secs(31 * 86_400));
    fixture.db.prune(fixture.clock.unix_seconds()).await.unwrap();
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(pending_count(&conn), 1);
    assert_eq!(review_cards(&fixture).len(), 1);
    click(&fixture, 3, &review_button(&card, "r"), ADMIN, CARD_CHAT, id).await;
    assert_card_edited(&fixture, id, "已放行此成員");
    assert!(fixture.calls("unbanChatMember").is_empty());
    assert_eq!(pending_count(&conn), 0);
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
        Err(TgError::new(403, "fixture bot lacks ban rights")),
    ] {
        let (_dir, fixture, conn, _rule) = setup().await;
        fixture.api.wire.push_result("banChatMember", refusal);
        join(&fixture).await;
        fixture.verifier.sweep_once().await.unwrap();

        assert_eq!(fixture.calls("banChatMember").len(), 1);
        assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());
        let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
        assert!(session.prompt_message_id.is_some());
        assert_eq!(pending_count(&conn), 0);
        assert!(review_cards(&fixture).is_empty());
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
    let mut restricted_away = restricted.clone();
    restricted_away["is_member"] = json!(false);
    dispatch_update(
        &fixture,
        2,
        "chat_member",
        json!({
            "chat":group(CHAT),"from":account,"date":NOW + 1,
            "old_chat_member":restricted,"new_chat_member":restricted_away
        }),
    )
    .await;
    assert_eq!(pending_count(&conn), 1);
    fixture.clock.advance(Duration::from_secs(1));
    dispatch_update(
        &fixture,
        3,
        "chat_member",
        json!({
            "chat":group(CHAT),"from":account,"date":NOW + 2,
            "old_chat_member":restricted_away,"new_chat_member":restricted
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
async fn service_first_join_gets_the_gate_not_a_rule_ban() {
    let (_dir, fixture, conn, rule) = setup().await;
    fixture.api.wire.push_result(
        "getChatMember",
        Err(TgError::new(0, "fixture service-time membership unavailable")),
    );
    let mut account = user(ACCOUNT);
    account["first_name"] = json!("alice");
    account["is_premium"] = json!(true);
    dispatch_update(
        &fixture,
        10,
        "message",
        json!({"chat": group(CHAT), "from": account, "date": NOW, "message_id": 501, "new_chat_members": [account]}),
    )
    .await;
    assert!(fixture.calls("banChatMember").is_empty());
    assert_eq!(pending_count(&conn), 0);
    let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
    assert_eq!(session.kind, "direct");
    assert_eq!(fixture.calls("restrictChatMember").len(), 1);

    dispatch_join(&fixture, NOW + 1, 11, ACCOUNT, false).await;
    assert!(fixture.calls("banChatMember").is_empty());
    assert_eq!(pending_count(&conn), 0);
    assert_eq!(fixture.calls("restrictChatMember").len(), 1);
    assert_eq!(
        fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap().sid,
        session.sid
    );
    let joins: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM member_joins WHERE chat_id=? AND user_id=?",
            [CHAT, ACCOUNT],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(joins, 1);
    let hits: (i64, i64) = conn
        .query_row(
            "SELECT count(*), count(*) FILTER (WHERE action='shadow')
             FROM join_rule_hits WHERE rule_id=? AND chat_id=? AND user_id=?",
            [rule, CHAT, ACCOUNT],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(hits, (1, 1));
}

#[tokio::test]
async fn native_first_unknown_rule_ban_survives_its_service_twin() {
    assert_native_first_review_survives_service_twin(NOW).await;
}

#[tokio::test]
async fn native_first_unknown_rule_ban_survives_its_service_twin_with_date_skew() {
    assert_native_first_review_survives_service_twin(NOW + 3).await;
}

async fn assert_native_first_review_survives_service_twin(service_date: i64) {
    let (_dir, fixture, conn, _) = setup().await;
    *fixture.api.apply_ban_before_error.lock().unwrap() = Some(ACCOUNT);
    fixture
        .api
        .wire
        .push_result("banChatMember", Err(TgError::new(0, "fixture lost the ban response")));
    dispatch_join(&fixture, NOW, 10, ACCOUNT, false).await;
    assert_eq!(pending_count(&conn), 1);

    member_change(&fixture, 11, NOW, BOT, "member", "kicked").await;
    let member = fixture.db.get_member(CHAT, ACCOUNT).await.unwrap().unwrap();
    assert_eq!(member.source.as_deref(), Some("left"));
    let checks = member_checks(&fixture);
    fixture.api.wire.push_result(
        "getChatMember",
        Err(TgError::new(0, "fixture service-time membership unavailable")),
    );
    let mut account = user(ACCOUNT);
    account["first_name"] = json!("alice");
    account["is_premium"] = json!(true);
    dispatch_update(
        &fixture,
        12,
        "message",
        json!({"chat": group(CHAT), "from": account, "date": service_date, "message_id": 501, "new_chat_members": [account]}),
    )
    .await;
    assert!(member_checks(&fixture) > checks);
    fixture.verifier.sweep_once().await.unwrap();

    assert_eq!(
        fixture.calls("banChatMember").len(),
        1,
        "the service twin must not re-ban"
    );
    assert_eq!(pending_count(&conn), 1);
    assert_eq!(review_cards(&fixture).len(), 1);
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
}

#[tokio::test]
async fn replay_of_pending_join_survives_a_telegram_clock_ahead_of_the_bot() {
    let (dir, fixture, conn, _) = setup().await;
    let date = NOW + 120;
    interrupt_in_flight_ban_at(&fixture, date).await;
    drop(fixture);
    let fixture = reopen(&dir, true).await;
    join_at(&fixture, date).await;
    assert!(fixture.api.wire.calls().is_empty());
    assert_eq!(pending_count(&conn), 1);
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
}

#[tokio::test]
async fn legacy_reban_stamp_decodes_as_an_open_decision_after_restart() {
    let (dir, fixture, conn, _) = setup().await;
    interrupt_in_flight_ban(&fixture).await;
    conn.execute(
        "UPDATE join_rule_pending_bans SET reban_at=?1,join_update_id=NULL WHERE (chat_id,user_id)=(?2,?3)",
        rusqlite::params![NOW + 5, CHAT, ACCOUNT],
    )
    .unwrap();
    drop(fixture);
    let fixture = reopen(&dir, true).await;
    let (card, id) = deliver_review(&fixture).await;
    assert!(fixture.calls("getChatMember").is_empty());
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());
    assert_eq!(pending_count(&conn), 1);
    click(&fixture, 2, &review_button(&card, "r"), ADMIN, CARD_CHAT, id).await;
    assert!(fixture.calls("banChatMember").is_empty());
    assert_eq!(fixture.calls("unbanChatMember").len(), 1);
    assert_eq!(pending_count(&conn), 0);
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
