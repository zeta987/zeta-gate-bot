use super::*;
use rusqlite::Connection;
use tempfile::TempDir;
use zeta_gate::db::moderation::Case;

async fn setup(mode: &str, scan: &str) -> (Harness, Connection, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.db");
    let h = Harness::with_config(
        Db::open(&path).await.unwrap(),
        &[
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222"),
            ("SHARED_CONFIRMATION_GROUPS", "-100111,-100222"),
            ("MODERATION_MODE", mode),
            ("ACCOUNT_SCAN", scan),
        ],
    )
    .await;
    h.api.chats.lock().unwrap().insert(
        NEWBIE,
        json!({"id":NEWBIE, "type":"private", "emoji_status_custom_emoji_id":"12345"}),
    );
    (h, Connection::open(path).unwrap(), dir)
}

fn change(actor: i64, old: &str, new: &str, at: i64) -> Value {
    json!({
        "chat":chat(), "from":user(actor), "date":at,
        "old_chat_member":member(NEWBIE, old), "new_chat_member":member(NEWBIE, new)
    })
}

fn evidence(conn: &Connection) -> i64 {
    conn.query_row("SELECT count(rule_id) FROM status_evidence", [], |row| row.get(0))
        .unwrap()
}

#[tokio::test]
async fn native_kick_keeps_evidence_until_an_actual_unban() {
    let (mut h, conn, _dir) = setup("confirmed", "true").await;
    let ban = change(ADMIN, "member", "kicked", NOW);
    h.update("chat_member", ban.clone()).await;
    assert_eq!(h.ids("getChat", "chat_id"), [NEWBIE]);
    assert_eq!(evidence(&conn), 1);
    h.clock.advance(Duration::from_secs(5));
    h.update("chat_member", change(ADMIN, "kicked", "left", NOW + 5)).await;
    assert_eq!(evidence(&conn), 1);
    h.clock.advance(Duration::from_secs(1));
    h.update("chat_member", change(ADMIN, "kicked", "left", NOW + 6)).await;
    assert_eq!(evidence(&conn), 0);
    h.update("chat_member", ban).await;
    assert_eq!(evidence(&conn), 0);
}

#[tokio::test]
async fn only_fresh_named_moderator_removals_fetch_a_profile() {
    let (mut h, conn, _dir) = setup("confirmed", "true").await;
    h.api.statuses.lock().unwrap().insert(ANON, "administrator");
    let mut unknown = change(ADMIN, "member", "kicked", NOW);
    unknown["from"]["is_bot"] = Value::Null;
    let mut mismatched = change(ADMIN, "member", "left", NOW);
    mismatched["old_chat_member"]["user"] = user(VETERAN);
    let mut bot_target = change(ADMIN, "member", "kicked", NOW);
    bot_target["new_chat_member"]["user"]["is_bot"] = json!(true);
    for event in [
        unknown,
        mismatched,
        bot_target,
        change(ADMIN, "member", "left", NOW - 61),
        change(ADMIN, "member", "kicked", NOW + 60),
        change(ADMIN, "administrator", "kicked", NOW),
        change(ADMIN, "kicked", "kicked", NOW),
        change(NEWBIE, "member", "left", NOW),
        change(VETERAN, "member", "kicked", NOW),
        change(42, "member", "kicked", NOW),
        change(ANON, "member", "kicked", NOW),
    ] {
        h.update("chat_member", event).await;
    }
    assert!(h.calls("getChat").is_empty());
    assert_eq!(evidence(&conn), 0);
    h.update("chat_member", change(ADMIN, "member", "left", NOW)).await;
    assert_eq!(h.ids("getChat", "chat_id"), [NEWBIE]);
    assert_eq!(evidence(&conn), 1);
}

#[tokio::test]
async fn off_unconfigured_or_scan_disabled_skips_status_lookups() {
    let mut h = Harness::new().await;
    h.update("chat_member", change(ADMIN, "member", "kicked", NOW)).await;
    assert!(h.calls("getChat").is_empty());
    for (mode, scan) in [("off", "true"), ("shadow", "true"), ("enforce", "false")] {
        let (mut h, conn, _dir) = setup(mode, scan).await;
        h.update("chat_member", change(ADMIN, "member", "kicked", NOW)).await;
        h.send(ADMIN, "/kick 30").await;
        assert!(h.calls("getChat").is_empty());
        assert_eq!(evidence(&conn), 0);
    }
}

#[tokio::test]
async fn only_successful_admin_kick_records_at_action_time_and_unban_retracts() {
    let (mut h, conn, _dir) = setup("enforce", "true").await;
    h.send(VETERAN, "/kick 30").await;
    h.api.transport.push_result("banChatMember", Ok(json!(false)));
    h.send(ADMIN, "/kick 30").await;
    assert!(h.calls("getChat").is_empty());
    assert_eq!(evidence(&conn), 0);
    h.clock.advance(Duration::from_secs(7));
    h.send(ADMIN, "/kick 30").await;
    assert_eq!(h.ids("getChat", "chat_id"), [NEWBIE]);
    assert_eq!(evidence(&conn), 1);
    let at: i64 = conn
        .query_row("SELECT at FROM status_evidence", [], |row| row.get(0))
        .unwrap();
    assert_eq!(at, NOW + 7);
    h.mark_banned(NEWBIE);
    h.api.transport.push_result("unbanChatMember", Ok(json!(false)));
    h.send(ADMIN, "/unban 30").await;
    assert_eq!(evidence(&conn), 1);
    h.send(ADMIN, "/unban 30").await;
    assert_eq!(evidence(&conn), 0);
}

#[tokio::test]
async fn command_replay_cannot_refresh_or_revive_status_without_a_judge() {
    let (mut h, conn, _dir) = setup("enforce", "true").await;
    let kick = h.message(ADMIN, "/kick 30");
    h.clock.advance(Duration::from_secs(7));
    h.update("message", kick.clone()).await;
    h.clock.advance(Duration::from_secs(2));
    h.update("message", kick.clone()).await;
    let at: i64 = conn
        .query_row("SELECT at FROM status_evidence", [], |row| row.get(0))
        .unwrap();
    assert_eq!(at, NOW + 7);

    h.mark_banned(NEWBIE);
    h.send(ADMIN, "/unban 30").await;
    assert_eq!(evidence(&conn), 0);
    h.api.statuses.lock().unwrap().insert(NEWBIE, "member");
    h.clock.advance(Duration::from_secs(1));
    h.update("message", kick).await;
    assert_eq!(h.calls("banChatMember").len(), 3);
    assert_eq!(evidence(&conn), 0);
}

#[tokio::test]
async fn a_command_predating_rejoin_cannot_learn_from_the_current_profile() {
    let (mut h, conn, _dir) = setup("confirmed", "true").await;
    let kick = h.message(ADMIN, "/kick 30");
    h.clock.advance(Duration::from_secs(10));
    h.db.record_join(CHAT, NEWBIE, NOW + 5, "join", None, "alice")
        .await
        .unwrap();
    h.update("message", kick).await;
    assert_eq!(h.ids("banChatMember", "user_id"), [NEWBIE]);
    assert!(h.calls("getChat").is_empty());
    assert_eq!(evidence(&conn), 0);
}

#[tokio::test]
async fn unrelated_peer_and_channel_unbans_leave_status_evidence_intact() {
    let (mut h, conn, _dir) = setup("confirmed", "true").await;
    h.send(ADMIN, "/kick 30").await;
    assert_eq!(evidence(&conn), 1);
    let mut peer = h.message(ADMIN, "/unban 30");
    peer["chat"]["id"] = json!(-100222);
    h.update("message", peer).await;
    assert!(
        h.calls("getChatMember")
            .iter()
            .any(|call| call["chat_id"] == -100222 && call["user_id"] == NEWBIE)
    );
    assert!(h.calls("unbanChatMember").is_empty());
    assert_eq!(evidence(&conn), 1);

    h.send(ADMIN, "/unban -100555").await;
    assert_eq!(h.ids("unbanChatSenderChat", "sender_chat_id"), [-100555]);
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM status_evidence", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1, "a channel cannot create a status evidence row");
    assert_eq!(evidence(&conn), 1);

    h.mark_banned(NEWBIE);
    h.send(ADMIN, "/unban 30").await;
    assert_eq!(h.ids("unbanChatMember", "user_id"), [NEWBIE]);
    assert_eq!(evidence(&conn), 0);
}

#[tokio::test]
async fn reconciling_an_existing_local_ban_retracts_evidence() {
    let (mut h, conn, _dir) = setup("confirmed", "true").await;
    h.send(ADMIN, "/kick 30").await;
    assert_eq!(evidence(&conn), 1);
    assert!(h.db.ban_record(CHAT, NEWBIE).await.unwrap().is_some());
    h.send(ADMIN, "/unban 30").await;
    assert!(h.calls("unbanChatMember").is_empty());
    assert!(h.db.ban_record(CHAT, NEWBIE).await.unwrap().is_none());
    assert_eq!(evidence(&conn), 0);
}

#[tokio::test]
async fn stale_and_anonymous_commands_still_ban_without_collecting() {
    let (mut h, conn, _dir) = setup("confirmed", "true").await;
    h.api
        .transport
        .push_result("getChatAdministrators", Ok(json!([admin(ADMIN, true, true)])));
    h.send_anonymously("/kick 30").await;
    h.clock.advance(Duration::from_secs(61));
    h.send(ADMIN, "/kick 30").await;
    assert_eq!(h.ids("banChatMember", "user_id"), [NEWBIE, NEWBIE]);
    assert!(h.calls("getChat").is_empty());
    assert_eq!(evidence(&conn), 0);
}

#[tokio::test]
async fn failed_status_lookup_preserves_a_successful_ban() {
    let (mut h, conn, _dir) = setup("enforce", "true").await;
    h.api
        .transport
        .push_result("getChat", Err(TgError::new(403, "unavailable")));
    h.send(ADMIN, "/kick 30").await;
    assert_eq!(h.ids("getChat", "chat_id"), [NEWBIE]);
    assert!(h.db.ban_record(CHAT, NEWBIE).await.unwrap().is_some());
    assert_eq!(evidence(&conn), 0);
}

#[tokio::test]
async fn only_a_completed_legit_decision_retracts_evidence() {
    let (mut h, conn, _dir) = setup("confirmed", "true").await;
    h.update("chat_member", change(ADMIN, "member", "left", NOW)).await;
    assert_eq!(evidence(&conn), 1);
    let card = h.message(42, "review");
    let case = Case {
        id: 0,
        chat_id: CHAT,
        user_id: NEWBIE,
        message_id: 10,
        revision: 1,
        score: 0.6,
        reasons: vec![],
        action: "review".into(),
        state: "open".into(),
        card_chat_id: Some(CHAT),
        card_message_id: card["message_id"].as_i64(),
        created_at: NOW,
        decided_by: None,
        decided_at: None,
    };
    let id = h.db.create_case(&case).await.unwrap();
    let data = format!("mc:{id}:legit");
    h.callback(VETERAN, &data, card.clone()).await;
    assert_eq!(evidence(&conn), 1);
    h.callback(ADMIN, &data, card).await;
    assert_eq!(h.db.get_case(id).await.unwrap().unwrap().state, "legit");
    assert_eq!(evidence(&conn), 0);
}
