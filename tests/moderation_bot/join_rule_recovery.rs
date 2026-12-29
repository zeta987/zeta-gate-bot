use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{Connection, OptionalExtension, params};

use super::join_rule_actions::{SECOND_SOURCE, fixture, native_change, seed_rule, state};
use super::learner::admin_command;
use super::*;

const DAY: i64 = 86_400;

async fn rule_ban(fixture: &Fixture, conn: &Connection, rule: i64, chat: i64, user: i64, first_at: i64, last_at: i64) {
    conn.execute(
        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(?1,?2,?3,'ban',?4,?5)
         ON CONFLICT(rule_id,chat_id,user_id,action) DO UPDATE SET last_at=excluded.last_at",
        params![rule, chat, user, first_at, last_at],
    )
    .unwrap();
    fixture
        .db
        .record_ban(chat, user, "Test", None, last_at, None)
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

fn legacy_appeal_button(rule: i64, chat: i64, user: i64, at: i64) -> String {
    let fields = [rule, chat, user, at].map(i64::to_be_bytes);
    format!("jp:{}", URL_SAFE_NO_PAD.encode(fields.as_flattened()))
}

#[tokio::test]
async fn join_rule_native_unban_uses_event_time_to_identify_the_ban() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let now = NOW + 600;
    fixture.clock.advance(Duration::from_secs(600));
    fixture.api.restrict_revoked.lock().unwrap().insert(ADMIN);
    let mut third_party_bot = user(SENDER + 9);
    third_party_bot["is_bot"] = json!(true);
    let anonymous_admin = user(1087968824);
    assert_eq!(anonymous_admin["is_bot"], true);
    for (offset, actor, event_at, suspend, clear_ban) in [
        (0, third_party_bot, NOW - 60, false, false),
        (1, anonymous_admin, now + 120, true, true),
        (2, user(ADMIN), 0, false, false),
        (3, user(BOT), now, false, false),
    ] {
        let account = SENDER + offset;
        let rule = seed_rule(&conn, "active", account);
        rule_ban(&fixture, &conn, rule, CHAT, account, NOW, NOW).await;
        if clear_ban {
            assert!(fixture.api.banned.lock().unwrap().remove(&account));
        }
        fixture
            .dispatch(
                "chat_member",
                json!({
                    "chat":group(CHAT),"from":actor,"date":event_at,
                    "old_chat_member":{"status":"kicked","user":user(account)},
                    "new_chat_member":{"status":"left","user":user(account)},
                }),
            )
            .await;

        assert_eq!(state(&conn, rule), if suspend { "suspended" } else { "active" });
        assert_eq!(
            conn.query_row("SELECT state_changed_at FROM join_rules WHERE id=?", [rule], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            if suspend { now } else { NOW }
        );
        assert_eq!(fixture.db.ban_record(CHAT, account).await.unwrap().is_none(), clear_ban);
        assert_eq!(exemption(&conn, rule, account), clear_ban.then_some(now + DAY));
    }
    assert_eq!(
        fixture.calls("getChatMember").len(),
        1,
        "only the unverified human's rights are checked"
    );
    assert!(fixture.calls("unbanChatMember").is_empty());
}

#[tokio::test]
async fn join_rule_native_unban_ignores_the_member_and_unrelated_temporary_bans() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let now = NOW + 600;
    fixture.clock.advance(Duration::from_secs(600));
    let mut third_party_bot = user(SENDER + 9);
    third_party_bot["is_bot"] = json!(true);
    for (offset, actor, old_until) in [
        // A member never lifts their own ban.
        (0, None, None),
        (1, None, Some(now - 30)),
        // An expired temporary ban is not the rule's permanent ban being lifted.
        (2, Some(third_party_bot.clone()), Some(now - 30)),
        // Lifting an unexpired temporary ban also cannot lift a permanent rule ban.
        (3, Some(third_party_bot), Some(now + 30)),
    ] {
        let account = SENDER + offset;
        let rule = seed_rule(&conn, "active", account);
        rule_ban(&fixture, &conn, rule, CHAT, account, NOW, NOW).await;
        let mut old = json!({"status":"kicked","user":user(account)});
        if let Some(until) = old_until {
            old["until_date"] = json!(until);
        }
        fixture
            .dispatch(
                "chat_member",
                json!({
                    "chat":group(CHAT),"from":actor.unwrap_or_else(|| user(account)),"date":now,
                    "old_chat_member":old,
                    "new_chat_member":{"status":"member","user":user(account)},
                }),
            )
            .await;

        assert_eq!(
            state(&conn, rule),
            "active",
            "case {offset} must not count as a human release"
        );
        assert_eq!(
            exemption(&conn, rule, account),
            None,
            "case {offset} must not exempt the member"
        );
    }
}

#[tokio::test]
async fn join_rule_notice_can_release_a_disabled_rules_ban_after_100_days() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let rule = seed_rule(&conn, "disabled", SENDER);
    conn.execute(
        "UPDATE join_rules SET traits='latin_words+shared_avatar',evidence_group='<unknown-source>' WHERE id=?",
        [rule],
    )
    .unwrap();
    rule_ban(&fixture, &conn, rule, CHAT, SENDER, NOW, NOW).await;
    fixture.db.note_chat(CHAT, "Example <Group>", NOW).await.unwrap();
    conn.execute(
        "UPDATE bans SET name='Alice & Bob' WHERE chat_id=? AND user_id=?",
        params![CHAT, SENDER],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO join_rule_ban_notices(rule_id,chat_id,user_id,banned_at,retry_at) VALUES (?1,?2,?3,?4,?4)",
        params![rule, CHAT, SENDER, NOW],
    )
    .unwrap();
    fixture.verifier.sweep_once().await.unwrap();
    let notice = fixture.card();
    let notice_id = fixture.last_sent_id();
    // This legacy ban has no explicit join_rule_id, so only a source moderator can use its notice.
    let button = notice["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap();
    assert_eq!(button, format!("ju:{rule}:{CHAT}:{SENDER}"));
    let identity = format!(
        "群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Example &lt;Group&gt;</a> <code>{CHAT}</code>\n對象 {} <code>{SENDER}</code>",
        texts::mention(SENDER, "Alice & Bob")
    );
    let text = notice["text"].as_str().unwrap();
    assert!(text.contains(&identity));
    assert!(text.contains("驗證前同時符合：姓名由多個英文單字組成＋大頭貼與至少兩筆被踢紀錄相同"));
    assert!(text.contains("規則學習來源：不詳"));
    assert!(!text.contains("unknown-source"));
    assert!(text.contains("/learned"));

    let provenance_counts = || {
        conn.query_row(
            "SELECT (SELECT count(*) FROM join_rule_hits), (SELECT count(*) FROM join_rule_ban_notices)",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap()
    };
    let now = NOW + 100 * DAY;
    fixture.clock.advance(Duration::from_secs(100 * DAY as u64));
    fixture.db.prune(now).await.unwrap();
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(fixture.calls("sendMessage").len(), 1);
    assert_eq!(provenance_counts(), (1, 1));

    fixture
        .dispatch("callback_query", callback(button, ADMIN, CARD_CHAT, notice_id))
        .await;
    assert_eq!(fixture.calls("unbanChatMember").len(), 1);
    assert_eq!(fixture.calls("editMessageText")[0]["message_id"], notice_id);
    assert!(
        fixture.calls("editMessageText")[0]["text"]
            .as_str()
            .unwrap()
            .contains(&identity)
    );
    assert_eq!(exemption(&conn, rule, SENDER), Some(now + DAY));
    assert_eq!(state(&conn, rule), "disabled");
    fixture.db.prune(now).await.unwrap();
    assert_eq!(provenance_counts(), (0, 0));
}

#[tokio::test]
async fn learned_bulk_unban_uses_the_latest_ban_for_its_24_hour_window() {
    let (_dir, mut fixture, conn) = fixture("enforce", "auto").await;
    let rule = seed_rule(&conn, "active", SENDER);
    let repeated = SENDER;
    let stale = SENDER + 1;
    rule_ban(&fixture, &conn, rule, CHAT, repeated, NOW - DAY - 10, NOW - 1).await;
    rule_ban(&fixture, &conn, rule, CHAT, stale, NOW - DAY - 10, NOW - DAY - 1).await;
    fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
    fixture.start_join_rule_learner();
    fixture
        .dispatch("message", admin_command(501, CENTER_ADMIN, "/learned"))
        .await;
    let data = format!("jb:{rule}");
    let card = fixture.card();
    assert_eq!(Fixture::callback_data(&card, &data), data);
    fixture
        .dispatch(
            "callback_query",
            callback(&data, CENTER_ADMIN, CARD_CHAT, fixture.last_sent_id()),
        )
        .await;

    let releases = fixture.calls("unbanChatMember");
    assert_eq!(
        releases.len(),
        1,
        "a recent reban is recoverable even when its first ban is older than 24 hours"
    );
    assert_eq!(releases[0]["user_id"], repeated);
    assert_eq!(*fixture.api.banned.lock().unwrap(), HashSet::from([stale]));
}

#[tokio::test]
async fn join_rule_bulk_unban_keeps_independent_bans_and_respects_the_24_hour_window() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
    let rule = seed_rule(&conn, "active", SENDER);
    let boundary = SENDER;
    let old = SENDER + 1;
    let kicked = SENDER + 2;
    let moderation = SENDER + 3;
    let native = SENDER + 4;
    let no_longer_banned = SENDER + 5;
    for (user, first_at, last_at) in [
        (boundary, NOW - DAY, NOW - DAY),
        (old, NOW - DAY - 2, NOW - DAY - 1),
        (kicked, NOW, NOW),
        (moderation, NOW - 50, NOW),
        (native, NOW, NOW),
        (no_longer_banned, NOW, NOW),
    ] {
        rule_ban(&fixture, &conn, rule, CHAT, user, first_at, last_at).await;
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
        format!("🔓 已解除入群規則 #{rule} 近 24 小時的 1 筆封鎖（3 筆另有管理員封鎖或你無權解除，維持不變）。")
    );
}

#[tokio::test]
async fn join_rule_bulk_unban_uses_explicit_ownership_when_two_hits_share_a_timestamp() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
    let first = seed_rule(&conn, "active", SENDER);
    let owner = seed_rule(&conn, "active", SENDER);
    for rule in [first, owner] {
        rule_ban(&fixture, &conn, rule, CHAT, SENDER, NOW, NOW).await;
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
async fn join_rule_bulk_unban_keeps_live_bans_in_sources_the_actor_cannot_moderate() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    fixture
        .api
        .chat_admins
        .lock()
        .unwrap()
        .extend([(CHAT, CENTER_ADMIN), (SECOND_SOURCE, CENTER_ADMIN)]);
    assert!(fixture.verifier.can_moderate(SECOND_SOURCE, CENTER_ADMIN).await);
    fixture
        .api
        .chat_admins
        .lock()
        .unwrap()
        .remove(&(SECOND_SOURCE, CENTER_ADMIN));
    let rule = seed_rule(&conn, "active", SENDER);
    let denied = SENDER + 1;
    let independent = SENDER + 2;
    let stale = SENDER + 3;
    let missing = SENDER + 4;
    for (chat, user) in [
        (CHAT, SENDER),
        (SECOND_SOURCE, denied),
        (SECOND_SOURCE, independent),
        (SECOND_SOURCE, stale),
        (SECOND_SOURCE, missing),
    ] {
        rule_ban(&fixture, &conn, rule, chat, user, NOW, NOW).await;
    }
    fixture
        .db
        .record_ban(SECOND_SOURCE, independent, "Test", None, NOW, Some(ADMIN))
        .await
        .unwrap();
    fixture.api.banned.lock().unwrap().remove(&stale);
    fixture.db.remove_ban(SECOND_SOURCE, missing).await.unwrap();

    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jb:{rule}"), CENTER_ADMIN, CARD_CHAT, 502),
        )
        .await;

    let released = fixture.calls("unbanChatMember");
    assert_eq!(released.len(), 1);
    assert_eq!(released[0]["chat_id"], CHAT);
    assert_eq!(released[0]["user_id"], SENDER);
    assert_eq!(
        *fixture.api.banned.lock().unwrap(),
        HashSet::from([denied, independent, missing])
    );
    assert_eq!(state(&conn, rule), "suspended");
    assert_eq!(
        fixture.calls("sendMessage").last().unwrap()["text"],
        format!("🔓 已解除入群規則 #{rule} 近 24 小時的 1 筆封鎖（2 筆另有管理員封鎖或你無權解除，維持不變）。")
    );
}

async fn current_rule_ban(fixture: &Fixture, conn: &Connection, rule: i64) {
    rule_ban(fixture, conn, rule, CHAT, SENDER, NOW, NOW).await;
    fixture.api.banned_until.lock().unwrap().insert(SENDER, Some(0));
    conn.execute(
        "UPDATE bans SET join_rule_id=? WHERE chat_id=? AND user_id=?",
        params![rule, CHAT, SENDER],
    )
    .unwrap();
}

async fn individual_rule_card(fixture: &Fixture, conn: &Connection, rule: i64, appeal: bool) -> (String, i64) {
    current_rule_ban(fixture, conn, rule).await;
    if appeal {
        fixture.dispatch("message", pm(310, SENDER, "Appeal")).await;
        (
            Fixture::stamped_button(&fixture.card(), "jp", [rule, CHAT, SENDER, NOW]),
            fixture.last_sent_id() - 1,
        )
    } else {
        conn.execute(
            "INSERT INTO join_rule_ban_notices(rule_id,chat_id,user_id,banned_at,retry_at) VALUES (?1,?2,?3,?4,?4)",
            params![rule, CHAT, SENDER, NOW],
        )
        .unwrap();
        fixture.verifier.sweep_once().await.unwrap();
        (
            Fixture::stamped_button(&fixture.card(), "ju", [rule, CHAT, SENDER]),
            fixture.last_sent_id(),
        )
    }
}

#[tokio::test]
async fn review_owner_cannot_release_a_same_second_reban_by_the_same_rule() {
    for appeal in [false, true] {
        let (_dir, fixture, conn) = fixture("enforce", "auto").await;
        let rule = seed_rule(&conn, "active", SENDER);
        let (button, id) = individual_rule_card(&fixture, &conn, rule, appeal).await;
        fixture.enable_review_owner(CENTER_ADMIN);
        let stamp = || {
            conn.query_row(
                "SELECT unban_stamp FROM bans WHERE (chat_id,user_id,banned_at,join_rule_id)=(?1,?2,?3,?4)",
                params![CHAT, SENDER, NOW, rule],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        let previous = stamp();
        current_rule_ban(&fixture, &conn, rule).await;
        assert_ne!(previous, stamp());
        fixture
            .dispatch("callback_query", callback(&button, CENTER_ADMIN, CARD_CHAT, id))
            .await;
        assert!(fixture.calls("unbanChatMember").is_empty());
        assert!(fixture.api.banned.lock().unwrap().contains(&SENDER));
        assert_eq!(state(&conn, rule), "active");
        assert_eq!(exemption(&conn, rule, SENDER), None);
    }
}

#[tokio::test]
async fn observed_release_or_temporary_ban_retires_only_the_individual_rule_button() {
    for appeal in [false, true] {
        for temporary in [false, true] {
            let (_dir, fixture, conn) = fixture("enforce", "auto").await;
            let rule = seed_rule(&conn, "active", SENDER);
            let (button, id) = individual_rule_card(&fixture, &conn, rule, appeal).await;
            fixture.enable_review_owner(CENTER_ADMIN);
            let click = || fixture.dispatch("callback_query", callback(&button, CENTER_ADMIN, CARD_CHAT, id));
            let record = fixture.db.ban_record(CHAT, SENDER).await.unwrap().unwrap();
            let stamp = || {
                conn.query_row(
                    "SELECT unban_stamp FROM bans WHERE chat_id=? AND user_id=? AND join_rule_id=?",
                    params![CHAT, SENDER, rule],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .unwrap()
            };
            assert!(stamp().is_some());
            if temporary {
                fixture.api.banned_until.lock().unwrap().insert(SENDER, Some(NOW + 600));
            } else {
                assert!(fixture.api.banned.lock().unwrap().remove(&SENDER));
            }
            click().await;
            assert_eq!(stamp(), None);
            // A later permanent ban can arrive without a corresponding local update.
            fixture.api.banned.lock().unwrap().insert(SENDER);
            fixture.api.banned_until.lock().unwrap().insert(SENDER, Some(0));
            click().await;
            assert!(fixture.calls("unbanChatMember").is_empty());
            assert!(fixture.calls("editMessageText").is_empty());
            assert!(fixture.api.banned.lock().unwrap().contains(&SENDER));
            assert_eq!(fixture.db.ban_record(CHAT, SENDER).await.unwrap(), Some(record));
            assert_eq!(state(&conn, rule), "active");
            assert_eq!(exemption(&conn, rule, SENDER), None);
            let appeals: i64 = conn
                .query_row(
                    "SELECT count(*) FROM join_rule_appeals WHERE rule_id=? AND chat_id=? AND user_id=?",
                    params![rule, CHAT, SENDER],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(appeals, i64::from(appeal));
        }
    }
}

#[tokio::test]
async fn review_owner_can_release_only_a_current_individual_rule_ban() {
    for appeal in [false, true] {
        let (_dir, fixture, conn) = fixture("enforce", "auto").await;
        let rule = seed_rule(&conn, "active", SENDER);
        let (button, id) = individual_rule_card(&fixture, &conn, rule, appeal).await;
        fixture.enable_review_owner(CENTER_ADMIN);
        let click = || fixture.dispatch("callback_query", callback(&button, CENTER_ADMIN, CARD_CHAT, id));
        fixture
            .dispatch("callback_query", callback(&button, CENTER_ADMIN, CHAT, id))
            .await;
        let legacy = if appeal {
            legacy_appeal_button(rule, CHAT, SENDER, NOW)
        } else {
            format!("ju:{rule}:{CHAT}:{SENDER}")
        };
        fixture
            .dispatch("callback_query", callback(&legacy, CENTER_ADMIN, CARD_CHAT, id))
            .await;
        assert!(fixture.calls("unbanChatMember").is_empty());
        fixture.api.restrict_revoked.lock().unwrap().insert(BOT);
        click().await;
        fixture.api.restrict_revoked.lock().unwrap().remove(&BOT);
        assert!(fixture.calls("unbanChatMember").is_empty());
        assert!(fixture.calls("editMessageText").is_empty());
        assert_eq!(state(&conn, rule), "active");
        assert_eq!(exemption(&conn, rule, SENDER), None);
        assert!(fixture.db.ban_record(CHAT, SENDER).await.unwrap().is_some());
        click().await;
        assert_eq!(
            fixture.calls("unbanChatMember"),
            [json!({"chat_id":CHAT,"user_id":SENDER,"only_if_banned":true})]
        );
        assert_eq!(state(&conn, rule), "suspended");
        assert_eq!(exemption(&conn, rule, SENDER), Some(NOW + DAY));
        assert_eq!(fixture.calls("editMessageText")[0]["message_id"], id);
        assert!(
            fixture
                .calls("getChatAdministrators")
                .iter()
                .any(|body| body["chat_id"] == CARD_CHAT)
        );
        assert!(
            fixture
                .calls("getChatMember")
                .contains(&json!({"chat_id":CHAT,"user_id":BOT}))
        );
    }
}

#[tokio::test]
async fn review_ownership_does_not_grant_bulk_release_in_the_source_group() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let rule = seed_rule(&conn, "active", SENDER);
    rule_ban(&fixture, &conn, rule, CHAT, SENDER, NOW, NOW).await;
    fixture.enable_review_owner(CENTER_ADMIN);
    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jb:{rule}"), CENTER_ADMIN, CARD_CHAT, 501),
        )
        .await;
    assert!(
        fixture
            .calls("getChatMember")
            .contains(&json!({"chat_id":CHAT,"user_id":CENTER_ADMIN}))
    );
    assert!(fixture.calls("unbanChatMember").is_empty());
    assert!(fixture.api.banned.lock().unwrap().contains(&SENDER));
    assert_eq!(exemption(&conn, rule, SENDER), None);
}

#[tokio::test]
async fn join_rule_notice_and_appeal_unban_require_rights_in_each_source() {
    for prefix in ["ju", "jp"] {
        let (_dir, fixture, conn) = fixture("enforce", "auto").await;
        fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
        let rule = seed_rule(&conn, "active", SENDER);
        let denied = SENDER + 1;
        for (chat, user) in [(CHAT, SENDER), (SECOND_SOURCE, denied)] {
            rule_ban(&fixture, &conn, rule, chat, user, NOW, NOW).await;
            if prefix == "jp" {
                conn.execute(
                    "INSERT INTO join_rule_appeals(rule_id,chat_id,user_id,at) VALUES (?1,?2,?3,?4)",
                    params![rule, chat, user, NOW],
                )
                .unwrap();
            }
        }

        let blocked = format!("{prefix}:{rule}:{SECOND_SOURCE}:{denied}");
        fixture
            .dispatch("callback_query", callback(&blocked, CENTER_ADMIN, CARD_CHAT, 501))
            .await;
        let answers = fixture.calls("answerCallbackQuery");
        assert_eq!(answers[0]["text"], texts::ADMIN_ONLY_COMMAND, "{prefix}");
        assert_eq!(answers[0]["show_alert"], true, "{prefix}");
        assert!(fixture.calls("unbanChatMember").is_empty(), "{prefix}");

        let allowed = format!("{prefix}:{rule}:{CHAT}:{SENDER}");
        fixture
            .dispatch("callback_query", callback(&allowed, CENTER_ADMIN, CARD_CHAT, 502))
            .await;
        let released = fixture.calls("unbanChatMember");
        assert_eq!(released.len(), 1, "{prefix}");
        assert_eq!(released[0]["chat_id"], CHAT, "{prefix}");
        assert_eq!(released[0]["user_id"], SENDER, "{prefix}");
        assert_eq!(*fixture.api.banned.lock().unwrap(), HashSet::from([denied]), "{prefix}");
    }
}

#[tokio::test]
async fn join_rule_command_unban_exempts_the_rule_until_24_hours_and_prunes() {
    let (_dir, mut fixture, conn) = fixture("enforce", "auto").await;
    fixture.start_join_rule_learner();
    let account = SENDER + 1;
    let rule = seed_rule(&conn, "active", account);
    rule_ban(&fixture, &conn, rule, CHAT, account, NOW, NOW).await;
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
async fn join_rule_unban_buttons_suspend_both_matching_enforcing_rules_and_exempt_the_member() {
    for action in ["ju", "jp", "jb"] {
        let (_dir, mut fixture, conn) = fixture("enforce", "auto").await;
        let winner = seed_rule(&conn, "active", SENDER);
        let sibling = seed_rule(&conn, "active", SENDER);
        fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
        let _learner = fixture.start_join_rule_learner();

        let mut premium = user(SENDER);
        premium["is_premium"] = json!(true);
        let join = |at| {
            json!({
                "chat":group(CHAT),"from":premium,"date":at,
                "old_chat_member":{"status":"left","user":premium},
                "new_chat_member":{"status":"member","user":premium},
            })
        };
        fixture.dispatch("chat_member", join(NOW)).await;
        assert_eq!(fixture.calls("banChatMember").len(), 1, "{action}");
        let hits = conn
            .prepare("SELECT rule_id,action FROM join_rule_hits WHERE user_id=?1 ORDER BY rule_id,action")
            .unwrap()
            .query_map([SENDER], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(hits, [(winner, "ban".into()), (sibling, "shadow".into())]);

        let (data, actor, card_id) = match action {
            "ju" => (
                Fixture::stamped_button(&fixture.card(), "ju", [winner, CHAT, SENDER]),
                ADMIN,
                fixture.last_sent_id(),
            ),
            "jp" => {
                fixture.dispatch("message", pm(310, SENDER, "Appeal")).await;
                (
                    Fixture::stamped_button(&fixture.card(), "jp", [winner, CHAT, SENDER, NOW]),
                    ADMIN,
                    fixture.last_sent_id() - 1,
                )
            }
            "jb" => (format!("jb:{winner}"), CENTER_ADMIN, fixture.last_sent_id()),
            _ => unreachable!(),
        };
        fixture
            .dispatch("callback_query", callback(&data, actor, CARD_CHAT, card_id))
            .await;
        assert_eq!(fixture.calls("unbanChatMember").len(), 1, "{action}");
        for rule in [winner, sibling] {
            assert_eq!(state(&conn, rule), "suspended", "{action}");
            conn.execute("UPDATE join_rules SET state='active' WHERE id=?1", [rule])
                .unwrap();
        }
        assert_eq!(exemption(&conn, winner, SENDER), Some(NOW + DAY));
        assert_eq!(exemption(&conn, sibling, SENDER), None);

        fixture.clock.advance(Duration::from_secs((DAY - 1) as u64));
        fixture.dispatch("chat_member", join(NOW + DAY - 1)).await;
        assert_eq!(fixture.calls("banChatMember").len(), 1, "{action}");
        assert!(
            fixture.db.active_session(CHAT, SENDER).await.unwrap().is_some(),
            "{action}"
        );
    }
}

#[tokio::test]
async fn join_rule_appeal_card_deduplicates_and_unbans_only_its_current_rule() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let rule = seed_rule(&conn, "active", SENDER);
    let former = SENDER + 1;
    let expired = SENDER + 2;
    let never_banned = SENDER + 3;
    for (user, at) in [(SENDER, NOW), (former, NOW), (expired, NOW - 30 * DAY - 1)] {
        rule_ban(&fixture, &conn, rule, CHAT, user, at, at).await;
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
    fixture.db.note_chat(CHAT, "Example & Group", NOW).await.unwrap();
    dm["from"]["first_name"] = json!("Alice");
    dm["from"]["last_name"] = json!("<Example>");
    dm["from"]["language_code"] = json!("ja");
    fixture.dispatch("message", dm).await;
    fixture
        .dispatch("message", pm(307, SENDER, "Second private fixture body"))
        .await;
    let messages = fixture.calls("sendMessage");
    assert_eq!(messages.len(), 3);
    let card = &messages[0];
    let button = Fixture::stamped_button(card, "jp", [rule, CHAT, SENDER, NOW]);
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
    assert!(card["text"].as_str().unwrap().contains(&format!(
        "群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Example &amp; Group</a> <code>{CHAT}</code>\n對象 {} <code>{SENDER}</code>\n條件：",
        texts::mention(SENDER, "Alice <Example>")
    )));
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
    let edit = fixture.calls("editMessageText").pop().unwrap();
    assert_eq!(edit["message_id"], card_id);
    assert!(edit["text"].as_str().unwrap().contains(&format!(
        "群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Example &amp; Group</a> <code>{CHAT}</code>\n對象 {} <code>{SENDER}</code>",
        texts::mention(SENDER, "Test")
    )));
    let no_card_but_quota_remains: (i64, i64) = conn
        .query_row(
            "SELECT (SELECT count(*) FROM join_rule_appeals),(SELECT at FROM join_rule_appeal_rate WHERE user_id=?1)",
            [SENDER],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(no_card_but_quota_remains, (0, NOW));
    let sent = fixture.calls("sendMessage").len();
    fixture.dispatch("message", pm(308, SENDER, pitch)).await;
    assert_eq!(fixture.calls("sendMessage").len(), sent);
}

#[tokio::test]
async fn join_rule_appeal_rate_limit_spans_distinct_rules_for_the_account() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let first = seed_rule(&conn, "active", SENDER);
    let second = seed_rule(&conn, "active", SENDER + 1);
    rule_ban(&fixture, &conn, first, CHAT, SENDER, NOW, NOW).await;
    fixture.dispatch("message", pm(301, SENDER, "First")).await;
    fixture.clock.advance(Duration::from_secs((DAY - 1) as u64));
    rule_ban(&fixture, &conn, second, CHAT, SENDER, NOW + DAY - 1, NOW + DAY - 1).await;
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

#[tokio::test]
async fn one_rule_can_receive_appeals_in_two_groups_and_again_after_release() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    fixture.api.chat_admins.lock().unwrap().insert((SECOND_SOURCE, ADMIN));
    let rule = seed_rule(&conn, "active", SENDER);
    rule_ban(&fixture, &conn, rule, CHAT, SENDER, NOW, NOW).await;
    rule_ban(&fixture, &conn, rule, SECOND_SOURCE, SENDER, NOW - 1, NOW - 1).await;
    let cards = || {
        fixture
            .calls("sendMessage")
            .into_iter()
            .filter_map(|body| {
                body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                    .as_str()
                    .filter(|data| data.starts_with("jp:"))
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
    };

    fixture.dispatch("message", pm(401, SENDER, "First")).await;
    let first = Fixture::stamped_button(&fixture.card(), "jp", [rule, CHAT, SENDER, NOW]);
    assert_eq!(cards().as_slice(), std::slice::from_ref(&first));
    let first_card = fixture.last_sent_id() - 1;
    fixture.clock.advance(Duration::from_secs((DAY - 1) as u64));
    fixture.dispatch("message", pm(402, SENDER, "Too soon")).await;
    assert_eq!(cards().as_slice(), std::slice::from_ref(&first));

    fixture.clock.advance(Duration::from_secs(1));
    fixture.dispatch("message", pm(403, SENDER, "Second group")).await;
    let second = Fixture::stamped_button(&fixture.card(), "jp", [rule, SECOND_SOURCE, SENDER, NOW - 1]);
    assert_eq!(cards(), [first.clone(), second.clone()]);
    let second_card = fixture.last_sent_id() - 1;
    assert_eq!(
        conn.query_row("SELECT count(*) FROM join_rule_appeals", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        2
    );
    fixture
        .dispatch("callback_query", callback(&first, ADMIN, CARD_CHAT, first_card))
        .await;
    // The Telegram fixture stores bans by user ID, so restore the second group's ban.
    fixture.api.banned.lock().unwrap().insert(SENDER);
    fixture
        .dispatch("callback_query", callback(&second, ADMIN, CARD_CHAT, second_card))
        .await;
    assert_eq!(fixture.calls("unbanChatMember").len(), 2);

    fixture.clock.advance(Duration::from_secs(DAY as u64));
    let later = NOW + 2 * DAY;
    rule_ban(&fixture, &conn, rule, CHAT, SENDER, later, later).await;
    fixture.dispatch("message", pm(404, SENDER, "Later ban")).await;
    let fresh = Fixture::stamped_button(&fixture.card(), "jp", [rule, CHAT, SENDER, later]);
    assert_eq!(cards(), [first.clone(), second, fresh.clone()]);
    let fresh_card = fixture.last_sent_id() - 1;

    fixture
        .dispatch("callback_query", callback(&first, ADMIN, CARD_CHAT, first_card))
        .await;
    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jp:{rule}:{CHAT}:{SENDER}"), ADMIN, CARD_CHAT, first_card),
        )
        .await;
    assert_eq!(fixture.calls("unbanChatMember").len(), 2);
    fixture
        .dispatch("callback_query", callback(&fresh, ADMIN, CARD_CHAT, fresh_card))
        .await;
    assert_eq!(fixture.calls("unbanChatMember").len(), 3);
}
