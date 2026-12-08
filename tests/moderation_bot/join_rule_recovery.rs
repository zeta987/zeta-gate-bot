use rusqlite::{Connection, OptionalExtension, params};

use super::join_rule_actions::{fixture, native_change, seed_rule, state};
use super::*;

const DAY: i64 = 86_400;

async fn rule_ban(fixture: &Fixture, conn: &Connection, rule: i64, user: i64, first_at: i64, last_at: i64) {
    conn.execute(
        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(?1,?2,?3,'ban',?4,?5)",
        params![rule, CHAT, user, first_at, last_at],
    )
    .unwrap();
    fixture
        .db
        .record_ban(CHAT, user, "Test", None, last_at, None)
        .await
        .unwrap();
    fixture.api.banned.lock().unwrap().insert(user);
}

fn exemption(conn: &Connection, rule: i64, user: i64) -> Option<i64> {
    conn.query_row(
        "SELECT until FROM join_rule_exemptions WHERE (rule_id,chat_id,user_id)=(?,?,?)",
        params![rule, CHAT, user],
        |row| row.get(0),
    )
    .optional()
    .unwrap()
}

fn pm(id: i64, account: i64, body: &str) -> Value {
    json!({"message_id":id,"date":NOW,"chat":{"id":account,"type":"private"},"from":user(account),"text":body})
}

#[tokio::test]
async fn join_rule_bulk_unban_keeps_independent_bans_and_respects_first_hit_window() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let rule = seed_rule(&conn, "active", SENDER);
    let boundary = SENDER;
    let old = SENDER + 1;
    let kicked = SENDER + 2;
    let moderation = SENDER + 3;
    let native = SENDER + 4;
    let no_longer_banned = SENDER + 5;
    for (user, first_at, last_at) in [
        (boundary, NOW - DAY, NOW - DAY),
        (old, NOW - DAY - 1, NOW - 5),
        (kicked, NOW, NOW),
        (moderation, NOW - 50, NOW),
        (native, NOW, NOW),
        (no_longer_banned, NOW, NOW),
    ] {
        rule_ban(&fixture, &conn, rule, user, first_at, last_at).await;
    }
    fixture
        .dispatch("message", message(501, ADMIN, &format!("/kick {kicked}")))
        .await;
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert_eq!(
        conn.query_row(
            "SELECT by_id FROM bans WHERE (chat_id,user_id)=(?,?)",
            [CHAT, kicked],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        ADMIN
    );
    for user in [moderation, no_longer_banned] {
        conn.execute(
            "INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at,decided_at)
             VALUES(?1,?2,800,0,8.0,'[]','ban','confirmed',?3,?4)",
            params![CHAT, user, NOW - 60, NOW],
        )
        .unwrap();
    }
    assert!(fixture.api.banned.lock().unwrap().remove(&no_longer_banned));
    fixture.db.remove_ban(CHAT, no_longer_banned).await.unwrap();
    native_change(&fixture, ADMIN, native, "left", "kicked").await;

    let button = format!("jb:{rule}");
    fixture
        .dispatch("callback_query", callback(&button, ADMIN, CARD_CHAT, 502))
        .await;
    assert!(fixture.calls("unbanChatMember").is_empty());
    fixture
        .dispatch("callback_query", callback(&button, CENTER_ADMIN, CARD_CHAT, 502))
        .await;
    let released = fixture.calls("unbanChatMember");
    assert_eq!(released.len(), 1);
    assert_eq!(released[0]["user_id"], boundary);
    assert_eq!(released[0]["only_if_banned"], true);
    assert_eq!(
        *fixture.api.banned.lock().unwrap(),
        HashSet::from([old, kicked, moderation, native])
    );
    assert_eq!(state(&conn, rule), "suspended");
    assert_eq!(
        conn.query_row("SELECT suspension_reason FROM join_rules WHERE id=?", [rule], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "管理員解除了它的封鎖"
    );
    assert_eq!(exemption(&conn, rule, boundary), Some(NOW + DAY));
    for user in [old, kicked, moderation, native, no_longer_banned] {
        assert_eq!(exemption(&conn, rule, user), None);
    }
    assert_eq!(
        fixture.calls("sendMessage").last().unwrap()["text"],
        format!("🔓 已解除入群規則 #{rule} 近 24 小時的 1 筆封鎖（3 筆另有管理員封鎖，維持不變）。")
    );
}

#[tokio::test]
async fn join_rule_bulk_unban_uses_explicit_ownership_when_two_hits_share_a_timestamp() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let first = seed_rule(&conn, "active", SENDER);
    let owner = seed_rule(&conn, "active", SENDER);
    for rule in [first, owner] {
        rule_ban(&fixture, &conn, rule, SENDER, NOW, NOW).await;
    }
    conn.execute(
        "UPDATE bans SET join_rule_id=? WHERE (chat_id,user_id)=(?,?)",
        params![owner, CHAT, SENDER],
    )
    .unwrap();

    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jb:{first}"), CENTER_ADMIN, CARD_CHAT, 502),
        )
        .await;
    assert!(fixture.calls("unbanChatMember").is_empty());
    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jb:{owner}"), CENTER_ADMIN, CARD_CHAT, 502),
        )
        .await;
    assert_eq!(fixture.calls("unbanChatMember").len(), 1);
    assert_eq!(exemption(&conn, first, SENDER), None);
    assert_eq!(exemption(&conn, owner, SENDER), Some(NOW + DAY));
}

#[tokio::test]
async fn join_rule_command_unban_exempts_the_rule_until_24_hours_and_prunes() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let account = SENDER + 1;
    let rule = seed_rule(&conn, "active", account);
    rule_ban(&fixture, &conn, rule, account, NOW, NOW).await;
    fixture
        .dispatch("message", message(501, ADMIN, &format!("/unban {account}")))
        .await;
    assert_eq!(state(&conn, rule), "suspended");
    assert_eq!(exemption(&conn, rule, account), Some(NOW + DAY));
    assert!(!fixture.db.member_meta(CHAT, account).await.unwrap().approved);
    conn.execute("UPDATE join_rules SET state='active' WHERE id=?", [rule])
        .unwrap();

    let mut premium = user(account);
    premium["is_premium"] = json!(true);
    let join = |at| {
        json!({
            "chat":group(CHAT),"from":premium,"date":at,
            "old_chat_member":{"status":"left","user":premium},
            "new_chat_member":{"status":"member","user":premium},
        })
    };
    fixture.clock.advance(Duration::from_secs((DAY - 1) as u64));
    fixture.dispatch("chat_member", join(NOW + DAY - 1)).await;
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.db.active_session(CHAT, account).await.unwrap().is_some());
    native_change(&fixture, account, account, "member", "left").await;

    fixture.clock.advance(Duration::from_secs(1));
    fixture.dispatch("chat_member", join(NOW + DAY)).await;
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert_eq!(fixture.calls("banChatMember")[0]["user_id"], account);
    fixture.db.prune(NOW + DAY).await.unwrap();
    assert_eq!(exemption(&conn, rule, account), None);
}

#[tokio::test]
async fn join_rule_appeal_card_deduplicates_and_unbans_only_its_current_rule() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let rule = seed_rule(&conn, "active", SENDER);
    let former = SENDER + 1;
    let expired = SENDER + 2;
    let never_banned = SENDER + 3;
    for (user, at) in [(SENDER, NOW), (former, NOW), (expired, NOW - 30 * DAY - 1)] {
        rule_ban(&fixture, &conn, rule, user, at, at).await;
    }
    assert!(fixture.api.banned.lock().unwrap().remove(&former));
    let pitch = "Private fixture body";
    for (id, user, text) in [
        (301, former, pitch),
        (302, expired, pitch),
        (303, never_banned, pitch),
        (304, SENDER, "/unban"),
        (305, SENDER, "/start@another_fixture_bot"),
    ] {
        fixture.dispatch("message", pm(id, user, text)).await;
    }
    assert!(fixture.calls("sendMessage").is_empty());
    assert!(
        fixture
            .calls("getChatMember")
            .iter()
            .all(|call| call["user_id"] == former)
    );

    let mut dm = pm(306, SENDER, pitch);
    dm["from"]["language_code"] = json!("ja");
    fixture.dispatch("message", dm).await;
    fixture
        .dispatch("message", pm(307, SENDER, "Second private fixture body"))
        .await;
    let messages = fixture.calls("sendMessage");
    assert_eq!(messages.len(), 3);
    let card = &messages[0];
    let button = format!("jp:{rule}:{CHAT}:{SENDER}");
    assert_eq!(card["chat_id"], CARD_CHAT);
    assert_eq!(
        card["reply_markup"]["inline_keyboard"][0][0],
        json!({"text":"🔓 解除封鎖","callback_data":button})
    );
    assert!(
        card["text"]
            .as_str()
            .unwrap()
            .starts_with(&format!("📨 入群規則 #{rule} 封鎖的帳號提出申訴\n"))
    );
    assert!(
        card["text"]
            .as_str()
            .unwrap()
            .contains(&format!("｜群組 <code>{CHAT}</code>\n條件："))
    );
    assert!(
        !messages
            .iter()
            .any(|body| body.to_string().contains("private fixture body") || body.to_string().contains(pitch))
    );
    assert_eq!(messages[1]["chat_id"], SENDER);
    assert!(
        messages[1]["text"]
            .as_str()
            .unwrap()
            .starts_with("📨 申し立てを受け付けました。")
    );
    assert_eq!(messages[2]["chat_id"], SENDER);
    assert_eq!(messages[2]["text"], "你的申訴已經送出了，請耐心等候管理員處理。");
    let rows = conn
        .query_row("SELECT rule_id,chat_id,user_id,at FROM join_rule_appeals", [], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .unwrap();
    assert_eq!(rows, (rule, CHAT, SENDER, NOW));

    let card_id = fixture.last_sent_id() - 2;
    fixture
        .dispatch("callback_query", callback(&button, CENTER_ADMIN, CARD_CHAT, card_id))
        .await;
    assert!(fixture.calls("unbanChatMember").is_empty());
    fixture
        .dispatch("callback_query", callback(&button, ADMIN, CARD_CHAT, card_id))
        .await;
    assert_eq!(fixture.calls("unbanChatMember").len(), 1);
    assert_eq!(state(&conn, rule), "suspended");
    assert_eq!(exemption(&conn, rule, SENDER), Some(NOW + DAY));
    let sent = fixture.calls("sendMessage").len();
    fixture.dispatch("message", pm(308, SENDER, pitch)).await;
    assert_eq!(fixture.calls("sendMessage").len(), sent);
}

#[tokio::test]
async fn join_rule_appeal_rate_limit_spans_distinct_rules_for_the_account() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let first = seed_rule(&conn, "active", SENDER);
    let second = seed_rule(&conn, "active", SENDER + 1);
    rule_ban(&fixture, &conn, first, SENDER, NOW, NOW).await;
    fixture.dispatch("message", pm(301, SENDER, "First")).await;
    fixture.clock.advance(Duration::from_secs((DAY - 1) as u64));
    rule_ban(&fixture, &conn, second, SENDER, NOW + DAY - 1, NOW + DAY - 1).await;
    fixture.dispatch("message", pm(302, SENDER, "Second")).await;
    assert_eq!(
        conn.query_row("SELECT count(*) FROM join_rule_appeals", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );

    fixture.clock.advance(Duration::from_secs(1));
    fixture.dispatch("message", pm(303, SENDER, "Third")).await;
    let messages = fixture.calls("sendMessage");
    assert_eq!(messages.iter().filter(|body| body["chat_id"] == CARD_CHAT).count(), 2);
    assert_eq!(
        conn.query_row("SELECT at FROM join_rule_appeals WHERE rule_id=?", [second], |row| row
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        NOW + DAY
    );
}
