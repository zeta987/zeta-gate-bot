use rusqlite::{Connection, params};
use zeta_gate::locale::Locale;

use super::join_rule_actions::{SECOND_SOURCE, fixture, seed_rule, state};
use super::learner::admin_command;
use super::*;

async fn rule_ban(fixture: &Fixture, conn: &Connection, rule: i64, chat: i64, user: i64, at: i64) {
    conn.execute(
        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(?1,?2,?3,'ban',?4,?4)",
        params![rule, chat, user, at],
    )
    .unwrap();
    fixture.db.record_ban(chat, user, "Test", None, at, None).await.unwrap();
    fixture.api.banned.lock().unwrap().insert(user);
}

fn pm(id: i64, account: i64, body: &str) -> Value {
    json!({"message_id":id,"date":NOW,"chat":{"id":account,"type":"private"},"from":user(account),"text":body})
}

#[tokio::test]
async fn join_rule_bulk_unban_distinguishes_unknown_rights_and_caches_them_for_one_click() {
    for code in [0, 400, 429] {
        let (_dir, fixture, conn) = fixture("enforce", "auto").await;
        fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
        let rule = seed_rule(&conn, "active", SENDER);
        for (chat, target, at) in [
            (CHAT, SENDER, NOW - 1),
            (CHAT, SENDER + 1, NOW),
            (SECOND_SOURCE, SENDER + 2, NOW),
        ] {
            rule_ban(&fixture, &conn, rule, chat, target, at).await;
        }
        // The first lookup authenticates the admin chat. The error is for the first source lookup.
        fixture.api.wire.push_result("getChatMember", Ok(json!(null)));
        fixture
            .api
            .wire
            .push_result("getChatMember", Err(TgError::new(code, "lookup failed")));
        let button = format!("jb:{rule}");
        fixture
            .dispatch("callback_query", callback(&button, CENTER_ADMIN, CARD_CHAT, 501))
            .await;

        assert!(fixture.calls("unbanChatMember").is_empty());
        assert_eq!(
            fixture.calls("sendMessage").last().unwrap()["text"],
            format!(
                "🔓 已解除入群規則 #{rule} 近 24 小時的 0 筆封鎖（1 筆另有管理員封鎖或你無權解除，維持不變）。另有 2 筆暫時無法確認權限，未解除，請稍後再試。"
            )
        );
        let rights_queries = |chat| {
            fixture
                .calls("getChatMember")
                .iter()
                .filter(|body| body["chat_id"] == chat && body["user_id"] == CENTER_ADMIN)
                .count()
        };
        assert_eq!(rights_queries(CHAT), 1);
        assert_eq!(rights_queries(SECOND_SOURCE), 1);

        fixture
            .dispatch("callback_query", callback(&button, CENTER_ADMIN, CARD_CHAT, 501))
            .await;
        assert_eq!(rights_queries(CHAT), 2);
        assert_eq!(rights_queries(SECOND_SOURCE), 2);
        let releases = fixture.calls("unbanChatMember");
        assert_eq!(releases.len(), 2);
        assert!(releases.iter().all(|body| body["chat_id"] == CHAT));
        assert!(fixture.api.banned.lock().unwrap().contains(&(SENDER + 2)));
    }
}

#[tokio::test]
async fn join_rule_private_start_appeals_only_when_bare_and_reuses_the_existing_claim() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let rule = seed_rule(&conn, "active", SENDER);
    rule_ban(&fixture, &conn, rule, CHAT, SENDER, NOW).await;
    let catalog = texts::group(Locale::ZhTw);

    for (id, account, text, expected) in [
        (301, SENDER + 1, "/start", catalog.help_private),
        (302, SENDER, "/start example", catalog.help_private),
        (303, SENDER, "/start v_invalid", catalog.link_invalid),
        (304, SENDER, "/start", catalog.appeal_received),
        (305, SENDER, "/start", catalog.appeal_repeat),
        (306, SENDER, "Please review", catalog.appeal_repeat),
    ] {
        fixture.dispatch("message", pm(id, account, text)).await;
        if expected == catalog.help_private {
            let reply = fixture.calls("sendRichMessage").pop().unwrap();
            assert_eq!(reply["chat_id"], account);
            assert_eq!(reply["rich_message"]["markdown"], expected);
            assert!(reply.get("reply_markup").is_none());
        } else {
            let reply = fixture.calls("sendMessage").pop().unwrap();
            assert_eq!(reply["chat_id"], account);
            assert_eq!(reply["text"], expected);
        }
    }
    assert_eq!(fixture.calls("sendRichMessage").len(), 2);

    let cards = fixture
        .calls("sendMessage")
        .into_iter()
        .filter(|body| body["chat_id"] == CARD_CHAT)
        .collect::<Vec<_>>();
    assert_eq!(cards.len(), 1);
    let data = cards[0]["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap();
    assert!(data.starts_with("jp:"));
    assert!(data.len() <= 64);
    fixture
        .dispatch("callback_query", callback(data, ADMIN, CARD_CHAT, 501))
        .await;
    assert_eq!(fixture.calls("unbanChatMember")[0]["user_id"], SENDER);
}

#[tokio::test]
async fn join_rule_reobserve_requires_admin_and_excludes_same_second_hits_and_early_approval() {
    let (_dir, mut fixture, conn) = fixture("enforce", "auto").await;
    let rule = seed_rule(&conn, "suspended", SENDER);
    let other_rule = seed_rule(&conn, "disabled", SENDER + 1);
    for account in 100..110 {
        conn.execute(
            "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at)
             VALUES(?1,?2,?3,'shadow',?4,?4)",
            params![rule, CHAT, account, NOW],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO join_rule_activation_checks(rule_id,shadow_age,hits,removed,controls,matching_controls)
         VALUES (?1,300000,10,5,30,0)",
        [rule],
    )
    .unwrap();
    let (bot, worker) = fixture.bot.clone().launch_learner_for_lab("http://127.0.0.1:1");
    fixture.bot = bot;

    fixture
        .dispatch("message", admin_command(301, CENTER_ADMIN, "/learned"))
        .await;
    let worker = worker.unwrap();
    worker.abort();
    let _ = worker.await;
    let list_id = fixture.last_sent_id();
    let reobserve = format!("jr:s:{rule}");
    let list = fixture.card();
    let rows = &list["reply_markup"]["inline_keyboard"];
    assert_eq!(
        rows[0],
        json!([
            {"callback_data":format!("jr:d:{other_rule}"),"text":format!("#{other_rule} ⛔ 停用")},
            {"callback_data":format!("jb:{other_rule}"),"text":format!("#{other_rule} 🔓 解封近 24 小時的封鎖")},
        ])
    );
    assert_eq!(
        rows[1],
        json!([
            {"callback_data":reobserve,"text":format!("#{rule} 🔄 重新觀察")},
            {"callback_data":format!("jr:d:{rule}"),"text":format!("#{rule} ⛔ 停用")},
            {"callback_data":format!("jb:{rule}"),"text":format!("#{rule} 🔓 解封近 24 小時的封鎖")},
        ])
    );
    fixture
        .dispatch("callback_query", callback(&reobserve, ADMIN, CARD_CHAT, list_id))
        .await;
    assert_eq!(state(&conn, rule), "suspended");

    fixture
        .dispatch("callback_query", callback(&reobserve, CENTER_ADMIN, CARD_CHAT, list_id))
        .await;
    assert_eq!(state(&conn, rule), "shadow");
    assert_eq!(
        fixture.calls("answerCallbackQuery").last().unwrap()["text"],
        format!("🔄 入群規則 #{rule} 已回到影子模式重新觀察。")
    );
    let window = || {
        conn.query_row(
            "SELECT created_at,shadow_since,(SELECT count(*) FROM join_rule_activation_checks WHERE rule_id=?1)
         FROM join_rules WHERE id=?1",
            [rule],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
        )
        .unwrap()
    };
    assert_eq!(window(), (NOW, NOW, 0));

    let approve = format!("jr:a:{rule}");
    fixture
        .dispatch("callback_query", callback(&approve, CENTER_ADMIN, CARD_CHAT, list_id))
        .await;
    assert_eq!(state(&conn, rule), "shadow");
    fixture
        .dispatch("message", admin_command(302, CENTER_ADMIN, "/learned"))
        .await;
    assert!(!fixture.card()["reply_markup"].to_string().contains(&approve));

    fixture.clock.advance(Duration::from_secs(72 * 3600));
    fixture
        .dispatch("callback_query", callback(&reobserve, CENTER_ADMIN, CARD_CHAT, list_id))
        .await;
    assert_eq!(window(), (NOW, NOW, 0));
    // Disabling an unrelated rule triggers the same lifecycle calculation that runs on the schedule.
    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jr:d:{other_rule}"), CENTER_ADMIN, CARD_CHAT, list_id),
        )
        .await;
    let diagnostics = conn
        .query_row(
            "SELECT shadow_age,hits FROM join_rule_activation_checks WHERE rule_id=?1",
            [rule],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap();
    assert_eq!(diagnostics, (72 * 3600, 0));
    assert_eq!(state(&conn, rule), "shadow");
}
