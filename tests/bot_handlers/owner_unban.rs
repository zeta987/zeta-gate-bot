use super::*;
use zeta_gate::db::ConfirmedDestinations;
use zeta_gate::db::registry::RegistrySignal;

const HQ: i64 = -100999;
const OUTSIDE: i64 = -100321;
const PEER: i64 = -100222;
const OWNER: i64 = 51;
const NEXT: i64 = 52;
const COMMAND: &str = "/unban -100111 30";

async fn setup() -> Harness {
    setup_with_db(Db::open(":memory:").await.unwrap()).await
}

async fn setup_with_db(db: Db) -> Harness {
    let h = Harness::with_config(
        db,
        &[
            ("ADMIN_CHAT_ID", "-100999"),
            ("MODERATION_MODE", "shadow"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222"),
        ],
    )
    .await;
    h.api.statuses.lock().unwrap().insert(42, "administrator");
    for (id, title) in [
        (HQ, "Fixture HQ"),
        (CHAT, "Source Group"),
        (PEER, "Peer Group"),
        (OUTSIDE, "Other Group"),
    ] {
        h.api
            .chats
            .lock()
            .unwrap()
            .insert(id, json!({"id":id,"type":"supergroup","title":title}));
    }
    h
}

fn roster(h: &Harness, creator: i64) {
    h.api.transport.push_result(
        "getChatAdministrators",
        Ok(json!([member(creator, "creator"), admin(ADMIN, false, true)])),
    );
}

async fn request(h: &mut Harness, origin: i64, actor: i64, command: &str) {
    let mut post = h.message(actor, command);
    post["chat"] = if origin > 0 {
        json!({"id":origin,"type":"private","first_name":"Fixture"})
    } else {
        h.api.chats.lock().unwrap()[&origin].clone()
    };
    h.update("message", post).await;
}

fn assert_releases(h: &Harness, count: usize) {
    assert_eq!(
        h.calls("unbanChatMember"),
        vec![json!({"chat_id":CHAT,"user_id":NEWBIE,"only_if_banned":true}); count]
    );
    assert!(h.calls("unbanChatSenderChat").is_empty());
}

#[tokio::test]
async fn live_owner_can_release_only_the_named_target_from_any_origin() {
    for origin in [HQ, OWNER, OUTSIDE, CHAT] {
        let mut h = setup().await;
        roster(&h, OWNER);
        h.mark_banned(NEWBIE);
        for (chat, id) in [(CHAT, NEWBIE), (CHAT, OLDTIMER), (OUTSIDE, NEWBIE)] {
            h.db.record_ban(chat, id, "Private Name", None, NOW, Some(ADMIN))
                .await
                .unwrap();
        }
        request(&mut h, origin, OWNER, COMMAND).await;
        assert_releases(&h, 1);
        assert_eq!(h.ids("getChatAdministrators", "chat_id"), [HQ]);
        assert!(h.db.ban_record(CHAT, NEWBIE).await.unwrap().is_none());
        assert!(h.db.ban_record(CHAT, OLDTIMER).await.unwrap().is_some());
        assert!(h.db.ban_record(OUTSIDE, NEWBIE).await.unwrap().is_some());
        if origin == OUTSIDE {
            for reply in h.calls("sendMessage").iter().filter(|body| body["chat_id"] == OUTSIDE) {
                let body = reply.to_string();
                for private in ["Private Name", "廣告哥", "adguy", "Source Group", "tg://user"] {
                    assert!(!body.contains(private), "{body}");
                }
            }
        }
    }
}

#[tokio::test]
async fn ownership_is_rechecked_after_transfer_and_never_granted_to_admins() {
    let mut h = setup().await;
    h.mark_banned(NEWBIE);
    for (creator, actor, count) in [(OWNER, OWNER, 1), (NEXT, OWNER, 1), (NEXT, ADMIN, 1), (NEXT, NEXT, 2)] {
        roster(&h, creator);
        request(&mut h, HQ, actor, COMMAND).await;
        assert_releases(&h, count);
    }
    assert_eq!(h.ids("getChatAdministrators", "chat_id"), [HQ; 4]);
    roster(&h, NEXT);
    request(&mut h, CHAT, ADMIN, COMMAND).await;
    assert_releases(&h, 2);
}

#[tokio::test]
async fn ambiguous_or_unavailable_ownership_fails_closed() {
    for answer in [
        Ok(json!([admin(OWNER, false, true)])),
        Ok(json!([member(OWNER, "creator"), member(NEXT, "creator")])),
        Err(TgError::new(503, "fixture")),
    ] {
        let mut h = setup().await;
        h.api.transport.push_result("getChatAdministrators", answer);
        h.mark_banned(NEWBIE);
        request(&mut h, HQ, OWNER, COMMAND).await;
        assert_releases(&h, 0);
    }
}

#[tokio::test]
async fn explicitly_managed_headquarters_keeps_local_admin_unban() {
    let mut h = Harness::with_config(
        Db::open(":memory:").await.unwrap(),
        &[("ADMIN_CHAT_ID", "-100999"), ("ALLOWED_CHAT_IDS", "-100111,-100999")],
    )
    .await;
    h.mark_banned(NEWBIE);
    let mut post = h.message(ADMIN, "/unban 30");
    post["chat"] = json!({"id":HQ,"type":"supergroup","title":"Fixture HQ"});
    h.update("message", post).await;
    assert_eq!(
        h.calls("unbanChatMember"),
        [json!({"chat_id":HQ,"user_id":NEWBIE,"only_if_banned":true})]
    );
    assert!(h.calls("getChatAdministrators").is_empty());
}

#[tokio::test]
async fn owner_authority_covers_local_unban_and_picker_but_not_kick() {
    let mut h = setup().await;
    h.mark_banned(NEWBIE);
    roster(&h, OWNER);
    h.send(OWNER, "/unban 30").await;
    assert_eq!(h.ids("getChatAdministrators", "chat_id"), [HQ]);
    assert_releases(&h, 1);
    h.db.record_ban(CHAT, NEWBIE, "Fixture", None, NOW, Some(ADMIN))
        .await
        .unwrap();
    roster(&h, OWNER);
    h.send(OWNER, "/unban").await;
    assert_eq!(h.ids("getChatAdministrators", "chat_id"), [HQ; 2]);
    let (data, picker) = h.unban_picker();
    roster(&h, NEXT);
    h.callback(OWNER, &data, picker.clone()).await;
    assert_eq!(h.ids("getChatAdministrators", "chat_id"), [HQ; 3]);
    assert_releases(&h, 1);
    roster(&h, NEXT);
    h.callback(NEXT, &data, picker).await;
    assert_eq!(h.ids("getChatAdministrators", "chat_id"), [HQ; 4]);
    assert_releases(&h, 2);
    roster(&h, NEXT);
    h.send(NEXT, "/kick 40").await;
    assert!(h.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn owner_picker_rejects_forwarded_messages_different_groups_and_replaced_bans() {
    for scenario in ["forwarded", "other group", "replaced ban", "same second"] {
        let mut h = setup().await;
        h.mark_banned(NEWBIE);
        h.db.record_ban(CHAT, NEWBIE, "Fixture", None, NOW - 60, Some(ADMIN))
            .await
            .unwrap();
        roster(&h, OWNER);
        h.send(OWNER, "/unban").await;
        let (data, mut picker) = h.unban_picker();
        if scenario == "forwarded" {
            picker["forward_origin"] = json!({"type":"user","date":NOW,"sender_user":user(42)});
        } else if scenario == "other group" {
            h.db.record_ban(PEER, NEWBIE, "Fixture", None, NOW - 60, Some(ADMIN))
                .await
                .unwrap();
            picker["chat"] = h.api.chats.lock().unwrap()[&PEER].clone();
        } else {
            let at = if scenario == "same second" { NOW - 60 } else { NOW };
            h.db.record_ban(CHAT, NEWBIE, "Fixture", None, at, Some(ADMIN))
                .await
                .unwrap();
            h.send(ADMIN, "/unban").await;
            assert_ne!(h.unban_picker().0, data, "{scenario}");
        }
        roster(&h, OWNER);
        h.callback(OWNER, &data, picker).await;
        assert_releases(&h, 0);
        assert!(h.db.ban_record(CHAT, NEWBIE).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn unchanged_ban_keeps_its_picker_binding_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.db");
    let (data, picker) = {
        let mut h = setup_with_db(Db::open(&path).await.unwrap()).await;
        h.db.record_ban(CHAT, NEWBIE, "Fixture", None, NOW, Some(ADMIN))
            .await
            .unwrap();
        h.mark_banned(NEWBIE);
        h.send(ADMIN, "/unban").await;
        let original = h.unban_picker();
        h.db.close().await.unwrap();
        original
    };
    let mut h = setup_with_db(Db::open(&path).await.unwrap()).await;
    h.mark_banned(NEWBIE);
    h.send(ADMIN, "/unban").await;
    assert_eq!(h.unban_picker().0, data);
    roster(&h, OWNER);
    h.callback(OWNER, &data, picker).await;
    assert_releases(&h, 1);
    assert!(h.db.ban_record(CHAT, NEWBIE).await.unwrap().is_none());
    h.db.close().await.unwrap();
}

#[tokio::test]
async fn legacy_picker_requires_local_moderation_rights_even_for_the_owner() {
    let mut h = setup().await;
    h.mark_banned(NEWBIE);
    h.db.record_ban(CHAT, NEWBIE, "Fixture", None, NOW, Some(ADMIN))
        .await
        .unwrap();
    let mut legacy = h.message(42, "list");
    legacy["reply_markup"] = json!({"inline_keyboard":[[{"text":"Fixture","callback_data":"ub:30"}]]});
    roster(&h, OWNER);
    h.callback(OWNER, "ub:30", legacy.clone()).await;
    assert_releases(&h, 0);
    h.callback(ADMIN, "ub:30", legacy).await;
    assert_releases(&h, 1);
}

#[tokio::test]
async fn cross_group_requests_require_original_direct_commands() {
    for (kind, field, value) in [
        ("message", "sender_chat", chat()),
        (
            "message",
            "forward_origin",
            json!({"type":"user","date":NOW,"sender_user":user(OWNER)}),
        ),
        ("message", "via_bot", user(42)),
        ("edited_message", "edit_date", json!(NOW + 1)),
        ("message", "text", json!("/unban@other_bot -100111 30")),
    ] {
        let mut h = setup().await;
        roster(&h, OWNER);
        h.mark_banned(NEWBIE);
        let mut post = h.message(OWNER, COMMAND);
        post[field] = value;
        h.update(kind, post).await;
        assert_releases(&h, 0);
    }
}

#[tokio::test]
async fn invalid_targets_cannot_fall_through_to_a_local_channel_release() {
    for args in [
        "-100111",
        "-100111 0",
        "-100111 -30",
        "-100111 abc",
        "-100111 30 extra",
        "100111 30",
    ] {
        let mut h = setup().await;
        roster(&h, OWNER);
        h.mark_banned(NEWBIE);
        h.db.record_ban(CHAT, CHAT, "Channel", None, NOW, Some(ADMIN))
            .await
            .unwrap();
        h.send(ADMIN, &format!("/unban {args}")).await;
        assert_releases(&h, 0);
    }
    for target in [OUTSIDE, HQ] {
        let mut h = setup().await;
        roster(&h, OWNER);
        h.mark_banned(NEWBIE);
        h.send(OWNER, &format!("/unban {target} {NEWBIE}")).await;
        assert_releases(&h, 0);
    }
}

#[tokio::test]
async fn group_identity_and_bot_restriction_rights_are_both_required() {
    for (chat, field, value) in [
        (HQ, "id", json!(CHAT)),
        (HQ, "type", json!("private")),
        (CHAT, "id", json!(OUTSIDE)),
        (CHAT, "type", json!("channel")),
        (CHAT, "rights", Value::Null),
    ] {
        let mut h = setup().await;
        roster(&h, OWNER);
        h.mark_banned(NEWBIE);
        if field == "rights" {
            h.api.statuses.lock().unwrap().insert(42, "member");
        } else {
            h.api.chats.lock().unwrap().get_mut(&chat).unwrap()[field] = value;
        }
        request(&mut h, OWNER, OWNER, COMMAND).await;
        assert_releases(&h, 0);
    }
}

async fn seed_moderation_evidence(h: &mut Harness) {
    let post = h.message(NEWBIE, "出售官key @example_seller_bot");
    let id = post["message_id"].as_i64().unwrap();
    h.update("message", post).await;
    let cards = h.calls("sendRichMessage");
    assert_eq!(cards.len(), 1);
    let card = &cards[0];
    assert_eq!(card["chat_id"], HQ);
    assert!(card["rich_message"]["markdown"].is_string());
    let case = card["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .and_then(|data| data.strip_prefix("mc:"))
        .and_then(|data| data.strip_suffix(":confirm"))
        .expect("expected the moderation confirmation button")
        .parse()
        .unwrap();
    let revision = h.db.latest_revision(CHAT, id).await.unwrap().unwrap();
    h.db.learn_revision(
        case,
        &revision,
        ADMIN,
        RegistrySignal::AdminConfirmation,
        &Default::default(),
        NOW,
    )
    .await
    .unwrap();
    assert!(h.db.confirmed_destination(CHAT, "example_seller_bot").await);
}

#[tokio::test]
async fn no_active_ban_keeps_independent_moderation_evidence() {
    let mut h = setup().await;
    seed_moderation_evidence(&mut h).await;
    roster(&h, OWNER);
    let before = h.calls("getChatMember").len();
    request(&mut h, HQ, OWNER, COMMAND).await;
    assert!(
        h.calls("getChatMember")[before..]
            .iter()
            .any(|body| body["chat_id"] == CHAT && body["user_id"] == NEWBIE)
    );
    assert_releases(&h, 0);
    assert!(h.db.confirmed_destination(CHAT, "example_seller_bot").await);
}

#[tokio::test]
async fn observed_release_invalidates_owner_picker_even_after_an_unrecorded_reban() {
    for via_picker in [true, false] {
        let mut h = setup().await;
        seed_moderation_evidence(&mut h).await;
        for (chat, id, at) in [(CHAT, OLDTIMER, NOW - 60), (PEER, NEWBIE, NOW), (CHAT, NEWBIE, NOW)] {
            h.db.record_ban(chat, id, "Fixture", None, at, Some(ADMIN))
                .await
                .unwrap();
        }
        h.mark_banned(NEWBIE);
        h.send(ADMIN, "/unban").await;
        let (data, picker) = h.unban_picker();
        h.api.statuses.lock().unwrap().insert(NEWBIE, "member");
        let before = h.calls("getChatMember").len();
        roster(&h, OWNER);
        if via_picker {
            h.callback(OWNER, &data, picker.clone()).await;
        } else {
            request(&mut h, HQ, OWNER, COMMAND).await;
        }
        assert!(
            h.calls("getChatMember")[before..]
                .iter()
                .any(|body| body["chat_id"] == CHAT && body["user_id"] == NEWBIE)
        );
        assert_releases(&h, 0);
        // Telegram now reports a new permanent ban, but no membership update reached the bot.
        h.mark_banned(NEWBIE);
        roster(&h, OWNER);
        h.callback(OWNER, &data, picker).await;
        assert_releases(&h, 0);
        assert!(h.db.confirmed_destination(CHAT, "example_seller_bot").await);
        assert!(h.db.ban_record(CHAT, OLDTIMER).await.unwrap().is_some());
        assert!(h.db.ban_record(PEER, NEWBIE).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn owner_picker_requires_an_explicit_permanent_ban_but_direct_command_can_release_a_temporary_ban() {
    for until in [Some(NOW + 3600), None] {
        let mut h = setup().await;
        h.db.record_ban(CHAT, NEWBIE, "Fixture", None, NOW, Some(ADMIN))
            .await
            .unwrap();
        h.mark_banned(NEWBIE);
        h.send(ADMIN, "/unban").await;
        let (data, picker) = h.unban_picker();
        h.api.banned_until.lock().unwrap().insert(NEWBIE, until);
        roster(&h, OWNER);
        h.callback(OWNER, &data, picker).await;
        assert_releases(&h, 0);
        if until.is_some() {
            roster(&h, OWNER);
            request(&mut h, HQ, OWNER, COMMAND).await;
            assert_releases(&h, 1);
        }
    }
}
