use super::*;

async fn banned_card() -> (Fixture, String, i64) {
    let fixture = Fixture::open("confirmed", true).await;
    fixture.seed_confirmed().await;
    fixture.dispatch("message", message(101, SENDER, OFFER)).await;
    let case = fixture.assert_unguarded_ban(101).await;
    assert_eq!(fixture.api.banned_until.lock().unwrap().get(&SENDER), Some(&Some(0)));
    let action = Fixture::callback_data(&fixture.card(), ":undo");
    let stamp = action
        .strip_prefix(&format!("mc:{}:v2:", case.id))
        .and_then(|data| data.strip_suffix(":undo"))
        .and_then(|stamp| stamp.parse::<i64>().ok());
    assert!(stamp.is_some() && action.len() <= 64);
    (fixture, action, case.card_message_id.unwrap())
}

#[tokio::test]
async fn legacy_undo_is_only_for_a_source_moderator() {
    let (fixture, action, id) = banned_card().await;
    fixture.enable_review_owner(CENTER_ADMIN);
    let legacy = format!("mc:{}:undo", fixture.case_for(&action).await.id);
    fixture
        .dispatch("callback_query", callback(&legacy, CENTER_ADMIN, CARD_CHAT, id))
        .await;
    assert!(fixture.calls("unbanChatMember").is_empty());
    assert_eq!(fixture.case_for(&action).await.state, "banned");
    fixture
        .dispatch("callback_query", callback(&legacy, ADMIN, CARD_CHAT, id))
        .await;
    assert_eq!(fixture.calls("unbanChatMember").len(), 1);
    assert_eq!(fixture.case_for(&action).await.state, "undone");
}

#[tokio::test]
async fn owner_undo_cannot_release_a_same_second_replacement_without_a_new_case() {
    for replacement in [ADMIN, BOT] {
        let (fixture, action, id) = banned_card().await;
        fixture.enable_review_owner(CENTER_ADMIN);
        let case = fixture.case_for(&action).await;
        assert_eq!(
            fixture.db.ban_record(CHAT, SENDER).await.unwrap().unwrap().banned_at,
            NOW
        );
        fixture
            .db
            .record_ban(CHAT, SENDER, "Test", None, NOW, Some(replacement))
            .await
            .unwrap();
        assert_eq!(
            fixture.db.latest_ban_case(CHAT, SENDER).await.unwrap().unwrap().id,
            case.id
        );
        fixture
            .dispatch("callback_query", callback(&action, CENTER_ADMIN, CARD_CHAT, id))
            .await;
        assert!(fixture.calls("unbanChatMember").is_empty());
        assert!(fixture.api.banned.lock().unwrap().contains(&SENDER));
        assert_eq!(fixture.case_for(&action).await.state, "banned");
        assert!(!fixture.db.member_meta(CHAT, SENDER).await.unwrap().approved);
    }
}

#[tokio::test]
async fn owner_undo_cannot_release_a_native_reban_after_a_native_unban() {
    let (fixture, action, id) = banned_card().await;
    fixture.enable_review_owner(CENTER_ADMIN);
    assert!(fixture.api.banned.lock().unwrap().remove(&SENDER));
    join_rule_actions::native_change(&fixture, ADMIN, SENDER, "kicked", "left").await;
    fixture.api.banned.lock().unwrap().insert(SENDER);
    join_rule_actions::native_change(&fixture, ADMIN, SENDER, "left", "kicked").await;
    fixture
        .dispatch("callback_query", callback(&action, CENTER_ADMIN, CARD_CHAT, id))
        .await;
    assert!(fixture.calls("unbanChatMember").is_empty());
    assert!(fixture.api.banned.lock().unwrap().contains(&SENDER));
    assert_eq!(fixture.case_for(&action).await.state, "banned");
}

#[tokio::test]
async fn only_the_current_review_owner_can_undo_a_live_ban_without_source_rights() {
    let (fixture, action, id) = banned_card().await;
    fixture.enable_review_owner(CENTER_ADMIN);
    let click = || fixture.dispatch("callback_query", callback(&action, CENTER_ADMIN, CARD_CHAT, id));

    fixture.api.restrict_revoked.lock().unwrap().insert(BOT);
    click().await;
    fixture.api.restrict_revoked.lock().unwrap().remove(&BOT);
    *fixture.api.review_owner.lock().unwrap() = Some(9);
    click().await;
    assert_eq!(fixture.case_for(&action).await.state, "banned");
    assert!(fixture.calls("unbanChatMember").is_empty());

    *fixture.api.review_owner.lock().unwrap() = Some(CENTER_ADMIN);
    click().await;
    let case = fixture.case_for(&action).await;
    assert_eq!(case.state, "undone");
    assert_eq!(case.decided_by, Some(CENTER_ADMIN));
    assert_eq!(
        fixture.calls("unbanChatMember"),
        [json!({"chat_id":CHAT,"user_id":SENDER,"only_if_banned":true})]
    );
    assert!(fixture.db.member_meta(CHAT, SENDER).await.unwrap().approved);
    let rosters = fixture.calls("getChatAdministrators");
    assert_eq!(rosters.len(), 3);
    assert!(rosters.iter().all(|body| body["chat_id"] == CARD_CHAT));
    assert!(
        fixture
            .calls("getChatMember")
            .contains(&json!({"chat_id":CHAT,"user_id":BOT}))
    );
    click().await;
    assert_eq!(fixture.calls("unbanChatMember").len(), 1);
}

#[tokio::test]
async fn owner_undo_rejects_a_copied_or_superseded_card() {
    let (fixture, action, id) = banned_card().await;
    fixture.enable_review_owner(CENTER_ADMIN);
    for (chat, card_id) in [(CHAT, id), (CARD_CHAT, id + 1)] {
        fixture
            .dispatch("callback_query", callback(&action, CENTER_ADMIN, chat, card_id))
            .await;
    }
    // A legitimately bound card from an earlier review destination is not the current HQ.
    let case = fixture.case_for(&action).await;
    fixture.db.set_case_card(case.id, CHAT, id).await.unwrap();
    fixture
        .dispatch("callback_query", callback(&action, CENTER_ADMIN, CHAT, id))
        .await;
    fixture.db.set_case_card(case.id, CARD_CHAT, id).await.unwrap();
    assert!(fixture.calls("unbanChatMember").is_empty());
    assert_eq!(fixture.case_for(&action).await.state, "banned");

    let mut newer = fixture.case_for(&action).await;
    newer.message_id += 1;
    newer.card_message_id = Some(id + 1);
    newer.decided_at = Some(NOW + 1);
    fixture.db.create_case(&newer).await.unwrap();
    fixture
        .dispatch("callback_query", callback(&action, CENTER_ADMIN, CARD_CHAT, id))
        .await;
    assert_eq!(fixture.case_for(&action).await.state, "banned");
    assert!(fixture.calls("unbanChatMember").is_empty());
    assert!(fixture.calls("editMessageText").is_empty());
}

#[tokio::test]
async fn observed_release_or_temporary_ban_retires_owner_undo_without_retracting_learning() {
    for temporary in [false, true] {
        let (_dir, fixture, conn) = join_rule_actions::fixture("confirmed", "off").await;
        fixture.seed_confirmed().await;
        fixture
            .dispatch(
                "message",
                message(101, SENDER, &format!("{OFFER}\n@collateral_fixture")),
            )
            .await;
        let case = fixture.assert_unguarded_ban(101).await;
        let action = Fixture::callback_data(&fixture.card(), ":undo");
        let id = case.card_message_id.unwrap();
        let record = fixture.db.ban_record(CHAT, SENDER).await.unwrap().unwrap();
        let stamp = || {
            conn.query_row(
                "SELECT unban_stamp FROM bans WHERE chat_id=? AND user_id=? AND by_id=?",
                [CHAT, SENDER, BOT],
                |row| row.get::<_, Option<i64>>(0),
            )
            .unwrap()
        };
        let labels = || {
            conn.query_row(
                "SELECT count(*) FROM labels WHERE case_id=? AND retracted_at IS NULL",
                [case.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        let before = labels();
        assert!(before > 0);
        assert_eq!(action, format!("mc:{}:v2:{}:undo", case.id, stamp().unwrap()));
        fixture.enable_review_owner(CENTER_ADMIN);
        let click = || fixture.dispatch("callback_query", callback(&action, CENTER_ADMIN, CARD_CHAT, id));
        if temporary {
            fixture.api.banned_until.lock().unwrap().insert(SENDER, Some(NOW + 600));
        } else {
            assert!(fixture.api.banned.lock().unwrap().remove(&SENDER));
        }
        click().await;
        assert_eq!(stamp(), None);
        fixture.api.banned.lock().unwrap().insert(SENDER);
        fixture.api.banned_until.lock().unwrap().insert(SENDER, Some(0));
        click().await;
        assert!(fixture.calls("unbanChatMember").is_empty());
        assert!(fixture.calls("editMessageText").is_empty());
        assert!(fixture.api.banned.lock().unwrap().contains(&SENDER));
        assert_eq!(fixture.db.ban_record(CHAT, SENDER).await.unwrap(), Some(record));
        assert_eq!(fixture.case_for(&action).await, case);
        assert_eq!(labels(), before);
        assert!(!fixture.db.member_meta(CHAT, SENDER).await.unwrap().approved);
    }
}

#[tokio::test]
async fn owner_undo_requires_an_explicit_permanent_ban() {
    let (fixture, action, id) = banned_card().await;
    fixture.enable_review_owner(CENTER_ADMIN);
    fixture.api.banned_until.lock().unwrap().insert(SENDER, None);
    fixture
        .dispatch("callback_query", callback(&action, CENTER_ADMIN, CARD_CHAT, id))
        .await;
    assert!(fixture.calls("unbanChatMember").is_empty());
    assert_eq!(fixture.case_for(&action).await.state, "banned");
    assert!(!fixture.db.member_meta(CHAT, SENDER).await.unwrap().approved);
}

#[tokio::test]
async fn review_owner_cannot_undo_a_channel_ban() {
    let fixture = Fixture::open("confirmed", true).await;
    fixture.seed_confirmed().await;
    let mut post = message(101, 136_817_688, OFFER);
    post["sender_chat"] = json!({"id":CHANNEL, "type":"channel", "title":"Example Channel"});
    fixture.dispatch("message", post).await;
    let undo = Fixture::callback_data(&fixture.card(), ":undo");
    let channel = fixture.case_for(&undo).await;
    assert_eq!(channel.user_id, CHANNEL);
    assert_eq!(undo, format!("mc:{}:undo", channel.id));
    fixture.enable_review_owner(CENTER_ADMIN);
    fixture
        .dispatch(
            "callback_query",
            callback(&undo, CENTER_ADMIN, CARD_CHAT, channel.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(fixture.case_for(&undo).await.state, "banned");
    assert!(fixture.calls("unbanChatSenderChat").is_empty());
    assert!(fixture.calls("unbanChatMember").is_empty());
}

#[tokio::test]
async fn review_ownership_never_grants_other_moderation_actions() {
    let fixture = Fixture::open("shadow", true).await;
    fixture.enable_review_owner(CENTER_ADMIN);
    let mut post = message(101, SENDER, OFFER);
    post["chat"]["username"] = json!("example_group");
    fixture.dispatch("message", post).await;
    let card = fixture.card();
    assert!(card["text"].as_str().unwrap().contains(&format!(
        "群組 <a href=\"https://t.me/example_group\">Test</a> <code>{CHAT}</code>"
    )));
    for suffix in [":confirm", ":delete", ":legit", ":mute"] {
        let action = Fixture::callback_data(&card, suffix);
        let id = fixture.case_for(&action).await.card_message_id.unwrap();
        fixture
            .dispatch("callback_query", callback(&action, CENTER_ADMIN, CARD_CHAT, id))
            .await;
        assert_eq!(fixture.case_for(&action).await.state, "open", "{suffix}");
        assert_eq!(
            fixture.calls("answerCallbackQuery").last().unwrap()["text"],
            texts::ADMIN_ONLY_COMMAND
        );
    }
    for method in [
        "banChatMember",
        "deleteMessage",
        "restrictChatMember",
        "editMessageText",
    ] {
        assert!(fixture.calls(method).is_empty(), "{method}");
    }
}
