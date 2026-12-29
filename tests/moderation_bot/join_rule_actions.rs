use rusqlite::{Connection, params};

use super::learner::{admin_command, wait_for};
use super::*;

pub(super) const SECOND_SOURCE: i64 = -100_456;

pub(super) async fn fixture(mode: &str, join_mode: &str) -> (tempfile::TempDir, Fixture, Connection) {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("join-rule-actions.db");
    let allowed_chats = format!("{CHAT},{SECOND_SOURCE},{CARD_CHAT}");
    let fixture = Fixture::open_at(
        mode,
        true,
        &[
            ("LEARNER_MODE", "on"),
            ("JOIN_RULES", join_mode),
            ("ALLOWED_CHAT_IDS", allowed_chats.as_str()),
        ],
        &path,
    )
    .await;
    (dir, fixture, Connection::open(path).unwrap())
}

pub(super) fn seed_rule(conn: &Connection, state: &str, cutoff: i64) -> i64 {
    let count: i64 = conn
        .query_row("SELECT count(*) FROM join_rules", [], |row| row.get(0))
        .unwrap();
    let traits = [
        "latin_name+no_username+premium",
        "latin_name+new_account+premium",
        "latin_name+no_username+new_account",
        "new_account+no_username+premium",
    ][usize::try_from(count).unwrap()];
    conn.execute(
        "INSERT INTO join_rules(traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
         VALUES (?1,?2,'moderator_removal',?3,?4,?4,?4,'{}')",
        params![traits, cutoff, state, NOW],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn seed_hit(conn: &Connection, rule: i64, user: i64, action: &str) {
    conn.execute(
        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES (?1,?2,?3,?4,?5,?5)",
        params![rule, CHAT, user, action, NOW],
    )
    .unwrap();
}

pub(super) fn state(conn: &Connection, rule: i64) -> String {
    conn.query_row("SELECT state FROM join_rules WHERE id=?", [rule], |row| row.get(0))
        .unwrap()
}

pub(super) async fn native_change(fixture: &Fixture, actor: i64, account: i64, before: &str, after: &str) {
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT),"from":user(actor),"date":NOW,
                "old_chat_member":{"status":before,"user":user(account),"is_member":true},
                "new_chat_member":{"status":after,"user":user(account),"is_member":true}
            }),
        )
        .await;
}

#[tokio::test]
async fn join_rule_actions_render_in_learned_and_digest_and_follow_learner_admin() {
    let (_dir, mut fixture, conn) = fixture("shadow", "auto").await;
    let rule = seed_rule(&conn, "shadow", SENDER);
    let (bot, worker) = fixture.bot.clone().launch_learner_for_lab("http://127.0.0.1:1");
    fixture.bot = bot;
    fixture.api.restrict_revoked.lock().unwrap().insert(CENTER_ADMIN);

    fixture
        .dispatch("message", admin_command(301, CENTER_ADMIN, "/learned"))
        .await;
    let list_id = fixture.last_sent_id();
    let list = fixture.card();
    let approve = format!("jr:a:{rule}");
    let disable = format!("jr:d:{rule}");
    let row = json!([
        {"callback_data":approve,"text":format!("#{rule} ✅ 提前啟用")},
        {"callback_data":disable,"text":format!("#{rule} ⛔ 停用")},
        {"callback_data":format!("jb:{rule}"),"text":format!("#{rule} 🔓 解封近 24 小時的封鎖")},
    ]);
    assert_eq!(list["reply_markup"]["inline_keyboard"][0], row);

    fixture
        .dispatch("message", admin_command(302, CENTER_ADMIN, "/digest"))
        .await;
    let digest = wait_for(|| {
        fixture
            .calls("sendMessage")
            .into_iter()
            .find(|body| body["reply_parameters"]["message_id"] == 302)
    })
    .await;
    assert!(digest["text"].as_str().unwrap().contains(&format!("入群規則 #{rule}")));
    assert_eq!(digest["reply_markup"]["inline_keyboard"], json!([row]));

    fixture
        .dispatch("callback_query", callback(&approve, ADMIN, CARD_CHAT, list_id))
        .await;
    assert_eq!(state(&conn, rule), "shadow");
    fixture
        .dispatch("callback_query", callback(&approve, CENTER_ADMIN, CARD_CHAT, list_id))
        .await;
    assert_eq!(state(&conn, rule), "active");
    assert_eq!(
        fixture.calls("answerCallbackQuery").last().unwrap()["text"],
        format!("✅ 入群規則 #{rule} 已由管理員提前啟用。")
    );
    fixture
        .dispatch("callback_query", callback(&disable, CENTER_ADMIN, CARD_CHAT, list_id))
        .await;
    assert_eq!(state(&conn, rule), "disabled");
    worker.unwrap().abort();
}

#[tokio::test]
async fn join_rule_actions_approval_refuses_current_control_matches_and_shadow_mode() {
    for join_mode in ["auto", "shadow"] {
        let (_dir, fixture, conn) = fixture("shadow", join_mode).await;
        let rule = seed_rule(&conn, "shadow", SENDER);
        if join_mode == "auto" {
            conn.execute(
                "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,profile_sampled_at,
                    join_is_premium,join_name_script,join_has_username,expires_at,updated_at)
                 VALUES (?1,?2,1,?3,?3,1,'latin_only',0,?4,?3)",
                params![CHAT, SENDER, NOW, NOW + 600],
            )
            .unwrap();
        }
        let data = format!("jr:a:{rule}");
        fixture
            .dispatch("callback_query", callback(&data, CENTER_ADMIN, CARD_CHAT, 501))
            .await;
        assert_eq!(state(&conn, rule), "shadow");
        assert_eq!(
            fixture.calls("answerCallbackQuery").last().unwrap()["text"],
            format!("入群規則 #{rule} 目前命中對照組成員，無法啟用。")
        );
    }
}

#[tokio::test]
async fn join_rule_actions_notice_requires_exact_hit_and_fresh_source_rights() {
    let (_dir, fixture, conn) = fixture("off", "off").await;
    let rule = seed_rule(&conn, "active", SENDER);
    let shadow = seed_rule(&conn, "shadow", SENDER + 1);
    let disabled = seed_rule(&conn, "disabled", SENDER + 2);
    for (id, action) in [(rule, "ban"), (shadow, "shadow"), (disabled, "shadow")] {
        seed_hit(&conn, id, SENDER, action);
    }
    fixture
        .db
        .record_ban(CHAT, SENDER, "Test", None, NOW, None)
        .await
        .unwrap();
    fixture.api.banned.lock().unwrap().insert(SENDER);
    let valid = format!("ju:{rule}:{CHAT}:{SENDER}");
    let wrong_source = -1002345678901;
    fixture.api.chat_admins.lock().unwrap().insert((wrong_source, ADMIN));
    fixture.api.restrict_revoked.lock().unwrap().insert(ADMIN);
    fixture
        .dispatch("callback_query", callback(&valid, ADMIN, CARD_CHAT, 501))
        .await;
    fixture.api.restrict_revoked.lock().unwrap().remove(&ADMIN);
    for (data, actor, chat) in [
        (valid.clone(), CENTER_ADMIN, CARD_CHAT),
        (valid.clone(), ADMIN, CHAT),
        (format!("ju:{rule}:{wrong_source}:{SENDER}"), ADMIN, CARD_CHAT),
        (format!("ju:{shadow}:{CHAT}:{SENDER}"), ADMIN, CARD_CHAT),
        (format!("ju:{rule}:{CHAT}:51"), ADMIN, CARD_CHAT),
        (format!("{valid}:forged"), ADMIN, CARD_CHAT),
    ] {
        fixture
            .dispatch("callback_query", callback(&data, actor, chat, 501))
            .await;
    }
    assert!(fixture.calls("answerCallbackQuery").iter().all(|body| {
        body["text"] == "只有能封鎖成員的管理員可以操作。" && body["show_alert"] == true
    }));
    assert!(fixture.calls("unbanChatMember").is_empty());
    assert!(fixture.calls("editMessageText").is_empty());

    fixture
        .dispatch("callback_query", callback(&valid, ADMIN, CARD_CHAT, 501))
        .await;
    let releases = fixture.calls("unbanChatMember");
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0]["chat_id"], CHAT);
    assert_eq!(releases[0]["user_id"], SENDER);
    assert_eq!(releases[0]["only_if_banned"], true);
    assert_eq!(state(&conn, rule), "suspended");
    assert_eq!(state(&conn, shadow), "suspended");
    assert_eq!(state(&conn, disabled), "disabled");
    assert_eq!(
        conn.query_row(
            "SELECT until FROM join_rule_exemptions WHERE (rule_id,chat_id,user_id)=(?,?,?)",
            params![rule, CHAT, SENDER],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        NOW + 86_400
    );
    let edit = fixture.calls("editMessageText").pop().unwrap();
    assert_eq!(edit["chat_id"], CARD_CHAT);
    assert_eq!(edit["message_id"], 501);
    assert_eq!(edit["reply_markup"]["inline_keyboard"], json!([]));
    assert!(
        edit["text"]
            .as_str()
            .unwrap()
            .contains(&format!("入群規則 #{rule} 已暫停。"))
    );
}

#[tokio::test]
async fn join_rule_actions_stale_notice_cannot_release_a_later_native_ban() {
    let (_dir, fixture, conn) = fixture("off", "auto").await;
    let rule = seed_rule(&conn, "active", SENDER);
    seed_hit(&conn, rule, SENDER, "ban");
    fixture
        .db
        .record_ban(CHAT, SENDER, "Test", None, NOW, None)
        .await
        .unwrap();
    native_change(&fixture, ADMIN, SENDER, "kicked", "left").await;

    fixture.api.banned.lock().unwrap().insert(SENDER);
    native_change(&fixture, ADMIN, SENDER, "left", "kicked").await;
    let old_button = format!("ju:{rule}:{CHAT}:{SENDER}");
    fixture
        .dispatch("callback_query", callback(&old_button, ADMIN, CARD_CHAT, 501))
        .await;

    assert_eq!(state(&conn, rule), "suspended");
    assert!(fixture.calls("unbanChatMember").is_empty());
    assert!(fixture.api.banned.lock().unwrap().contains(&SENDER));
    assert!(fixture.calls("editMessageText").is_empty());
}

#[tokio::test]
async fn join_rule_actions_command_picker_and_native_unban_suspend_rules() {
    let (_dir, fixture, conn) = fixture("off", "shadow").await;
    let command = seed_rule(&conn, "active", SENDER);
    let picker = seed_rule(&conn, "shadow", SENDER + 1);
    let native = seed_rule(&conn, "shadow", SENDER + 2);
    for (rule, target, action) in [
        (command, SENDER, "ban"),
        (picker, SENDER + 1, "shadow"),
        (native, SENDER + 2, "shadow"),
    ] {
        seed_hit(&conn, rule, target, action);
    }
    for target in [SENDER, SENDER + 1] {
        fixture
            .db
            .record_ban(CHAT, target, "Test", None, NOW, (target != SENDER).then_some(ADMIN))
            .await
            .unwrap();
        fixture.api.banned.lock().unwrap().insert(target);
    }
    fixture.dispatch("message", message(301, ADMIN, "/unban 50")).await;
    fixture.dispatch("message", message(302, ADMIN, "/unban")).await;
    let body = fixture.card();
    let button = Fixture::stamped_button(&body, "ub", [CHAT, SENDER + 1]);
    fixture
        .dispatch("callback_query", callback(&button, ADMIN, CHAT, fixture.last_sent_id()))
        .await;
    native_change(&fixture, 1087968824, SENDER + 2, "kicked", "left").await;
    assert_eq!(state(&conn, native), "shadow");
    native_change(&fixture, ADMIN, SENDER + 2, "kicked", "left").await;
    assert_eq!(fixture.calls("unbanChatMember").len(), 2);
    for rule in [command, picker, native] {
        assert_eq!(state(&conn, rule), "suspended");
    }
}

#[tokio::test]
async fn join_rule_actions_native_admin_release_and_moderation_decisions_suspend_but_proof_does_not() {
    let (_dir, fixture, conn) = fixture("enforce", "shadow").await;
    let release = seed_rule(&conn, "shadow", SENDER);
    let proof = seed_rule(&conn, "shadow", SENDER + 1);
    let legit = seed_rule(&conn, "shadow", SENDER + 2);
    let undo = seed_rule(&conn, "shadow", SENDER + 3);
    for (rule, target) in [(release, 50), (proof, 51), (legit, 52), (undo, 53)] {
        seed_hit(&conn, rule, target, "shadow");
    }
    fixture.api.restrict_revoked.lock().unwrap().insert(ADMIN);
    native_change(&fixture, ADMIN, SENDER, "restricted", "member").await;
    assert_eq!(state(&conn, release), "shadow");
    fixture.api.restrict_revoked.lock().unwrap().remove(&ADMIN);
    for account in [SENDER, SENDER + 1] {
        native_change(&fixture, account, account, "left", "member").await;
    }
    native_change(&fixture, ADMIN, SENDER, "restricted", "member").await;
    let session = fixture.db.active_session(CHAT, SENDER + 1).await.unwrap().unwrap();
    assert!(fixture.verifier.finalize_pass(&session, None, None).await.unwrap());

    fixture.dispatch("message", message(303, SENDER + 2, OFFER)).await;
    let action = Fixture::callback_data(&fixture.card(), ":legit");
    let case = fixture.case_for(&action).await;
    fixture
        .dispatch(
            "callback_query",
            callback(&action, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(fixture.case_for(&action).await.state, "legit");

    fixture.seed_confirmed().await;
    fixture.dispatch("message", message(304, SENDER + 3, OFFER)).await;
    let action = Fixture::callback_data(&fixture.card(), ":undo");
    let case = fixture.case_for(&action).await;
    fixture
        .dispatch(
            "callback_query",
            callback(&action, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(fixture.case_for(&action).await.state, "undone");

    assert_eq!(state(&conn, proof), "shadow");
    for rule in [release, legit, undo] {
        assert_eq!(state(&conn, rule), "suspended");
    }
}
