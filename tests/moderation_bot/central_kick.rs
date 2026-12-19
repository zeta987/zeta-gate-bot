use super::*;
use rusqlite::{Connection, params};

fn command(id: i64, text: &str) -> Value {
    let mut post = learner::admin_command(id, ADMIN, text);
    post["entities"] = json!([{"type":"bot_command","offset":0,"length":5}]);
    post
}

fn original_card(id: i64, markup: &Value) -> Value {
    // Deliberately misleading visible content. Authorization and targets must
    // come from the stored chat/message binding, never the card's prose.
    json!({
        "message_id":id, "date":NOW, "chat":group(CARD_CHAT), "from":user(BOT),
        "text":format!("來源群組 Example Group（{CHANNEL}）\n1. Alice（88）"),
        "reply_markup":markup
    })
}

fn assert_bans(f: &Fixture, expected: &[i64]) {
    let calls = f.calls("banChatMember");
    let targets: Vec<_> = calls
        .iter()
        .map(|body| {
            assert_eq!(body["chat_id"], CHAT);
            assert!(body["until_date"].is_null());
            body["user_id"].as_i64().unwrap()
        })
        .collect();
    assert_eq!(targets, expected);
    assert!(f.calls("banChatSenderChat").is_empty());
}

async fn single_card() -> (Fixture, Value, String) {
    let f = Fixture::open("confirmed", true).await;
    f.enable_review_owner(ADMIN);
    f.db.record_join(CHAT, SENDER, NOW - 120, "join", None, "Alice")
        .await
        .unwrap();
    f.dispatch("message", message(101, SENDER, OFFER)).await;
    let sent = f.card();
    let action = Fixture::callback_data(&sent, ":confirm");
    let case = f.case_for(&action).await;
    assert_eq!(case.state, "open");
    let card = original_card(case.card_message_id.unwrap(), &sent["reply_markup"]);
    (f, card, action)
}

#[tokio::test]
async fn a_review_reply_uses_the_bound_source_and_author_even_if_the_visible_body_disagrees() {
    let (f, mut card, action) = single_card().await;
    let id = card["message_id"].as_i64().unwrap();
    // A rich card can arrive without a text field. The HQ card ID also exists
    // as a different person's post in the source and is never a deletion anchor.
    let misleading = card.as_object_mut().unwrap().remove("text").unwrap();
    card["rich_message"] = json!({"blocks":[{"type":"paragraph","text":misleading}]});
    f.db.index_message(CHAT, id, 88, NOW, false).await.unwrap();
    f.db.index_message(CHAT, 101_001, 88, NOW, false).await.unwrap();
    f.db.index_message(CHANNEL, 101, SENDER, NOW, false).await.unwrap();
    let kick = reply_to(command(101_001, "/kick"), card.clone());
    f.dispatch("message", kick.clone()).await;
    assert_bans(&f, &[SENDER]);
    let case = f.case_for(&action).await;
    assert_eq!((case.state.as_str(), case.decided_by), ("confirmed", Some(ADMIN)));
    assert_eq!(f.calls("deleteMessages"), [json!({"chat_id":CHAT,"message_ids":[101]})]);
    assert_eq!(f.db.user_messages(CHAT, 88, NOW, 5).await.unwrap().len(), 2);
    assert_eq!(f.db.user_messages(CHANNEL, SENDER, NOW, 5).await.unwrap(), [101]);
    f.api.banned.lock().unwrap().remove(&SENDER);
    f.db.remove_ban(CHAT, SENDER).await.unwrap();
    f.dispatch("message", kick).await;
    f.dispatch("message", reply_to(command(101_002, "/kick"), card)).await;
    f.dispatch("callback_query", callback(&action, ADMIN, CARD_CHAT, id))
        .await;
    assert_bans(&f, &[SENDER]);
}

#[tokio::test]
async fn forged_foreign_rebound_and_stale_single_cards_cannot_authorize_a_kick() {
    for scenario in [
        "copied", "sender", "forward", "foreign", "rebound", "rejoined", "approved", "decided", "role", "bot",
    ] {
        let (f, mut card, action) = single_card().await;
        let case = f.case_for(&action).await;
        let id = case.card_message_id.unwrap();
        match scenario {
            "copied" => card["message_id"] = json!(id + 1),
            "sender" => card["from"] = user(88),
            "forward" => card["forward_origin"] = json!({"type":"user","sender_user":user(BOT),"date":NOW}),
            "foreign" => card["chat"] = group(CHANNEL),
            "rebound" => f.db.set_case_card(case.id, CARD_CHAT, id + 1).await.unwrap(),
            "rejoined" => {
                f.db.record_leave(CHAT, SENDER).await.unwrap();
                f.db.record_join(CHAT, SENDER, NOW + 1, "join", None, "Alice")
                    .await
                    .unwrap();
                f.clock.advance(Duration::from_secs(1));
            }
            "approved" => f.db.approve_member(CHAT, SENDER).await.unwrap(),
            "decided" => {
                assert!(f.db.claim_case(case.id, "open", "legit", ADMIN, NOW).await.unwrap());
            }
            "role" => {
                f.api.restrict_revoked.lock().unwrap().insert(ADMIN);
            }
            "bot" => {
                f.api.restrict_revoked.lock().unwrap().insert(BOT);
            }
            _ => unreachable!(),
        }
        f.dispatch("message", reply_to(command(101_001, "/kick"), card)).await;
        assert_bans(&f, &[]);
        assert!(f.calls("deleteMessages").is_empty(), "{scenario}");
        assert_eq!(
            f.case_for(&action).await.state,
            if scenario == "decided" { "legit" } else { "open" }
        );
    }
}

#[tokio::test]
async fn explicit_ids_only_purge_the_targets_recent_source_posts_and_replay_is_inert() {
    let f = Fixture::open("enforce", true).await;
    f.enable_review_owner(ADMIN);
    f.db.record_seen(CHAT, SENDER, None, "Alice", NOW).await.unwrap();
    for (chat, mid, author, date) in [
        (CHAT, 61, SENDER, NOW - 10),
        (CHAT, 62, SENDER, NOW - 48 * 3600 - 1),
        (CHAT, 301, 89, NOW),
        (CHANNEL, 61, SENDER, NOW),
        (CARD_CHAT, 61, SENDER, NOW),
    ] {
        f.db.index_message(chat, mid, author, date, false).await.unwrap();
    }
    let kick = command(301, &format!("/kick {CHAT} {SENDER}"));
    f.dispatch("message", kick.clone()).await;
    assert_bans(&f, &[SENDER]);
    assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_some());
    assert_eq!(f.calls("deleteMessages"), [json!({"chat_id":CHAT,"message_ids":[61]})]);
    assert!(f.calls("deleteMessage").iter().all(|call| call["chat_id"] == CARD_CHAT));
    for chat in [CHANNEL, CARD_CHAT] {
        assert_eq!(f.db.user_messages(chat, SENDER, NOW - 1, 5).await.unwrap(), [61]);
    }
    // Simulate a legitimate release, so the live kicked state cannot mask replay.
    f.api.banned.lock().unwrap().remove(&SENDER);
    f.db.remove_ban(CHAT, SENDER).await.unwrap();
    f.dispatch("message", kick).await;
    assert_bans(&f, &[SENDER]);
}

#[tokio::test]
async fn explicit_kick_requires_a_fresh_private_original_and_live_owner_actor_and_bot_rights() {
    for reason in [
        "owner",
        "source_admin",
        "bot",
        "public",
        "forwarded",
        "edited",
        "anonymous",
        "stale",
        "unknown_source",
        "wrong_chat",
        "admin_target",
        "left",
    ] {
        let f = Fixture::open("enforce", true).await;
        f.enable_review_owner(ADMIN);
        f.db.record_seen(CHAT, SENDER, None, "Alice", NOW).await.unwrap();
        let mut request = command(301, &format!("/kick {CHAT} {SENDER}"));
        let mut kind = "message";
        match reason {
            "owner" => f.enable_review_owner(CENTER_ADMIN),
            "source_admin" => {
                f.api.restrict_revoked.lock().unwrap().insert(ADMIN);
            }
            "bot" => {
                f.api.restrict_revoked.lock().unwrap().insert(BOT);
            }
            "public" => request["chat"]["username"] = json!("public_fixture_admins"),
            "forwarded" => request["forward_origin"] = json!({"type":"user","date":NOW,"sender_user":user(70)}),
            "edited" => {
                request["edit_date"] = json!(NOW);
                kind = "edited_message";
            }
            "anonymous" => request["sender_chat"] = group(CARD_CHAT),
            "stale" => request["date"] = json!(NOW - 61),
            "unknown_source" => request["text"] = json!(format!("/kick {CHANNEL} {SENDER}")),
            "wrong_chat" => request["chat"] = group(CHANNEL),
            "admin_target" => {
                f.api.admins.lock().unwrap().insert(SENDER);
            }
            "left" => {
                f.api.left.lock().unwrap().insert(SENDER);
            }
            _ => unreachable!(),
        }
        f.dispatch(kind, request).await;
        assert_bans(&f, &[]);
        assert!(f.calls("deleteMessages").is_empty(), "{reason}");
        assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_none(), "{reason}");
    }
}

#[tokio::test]
async fn ordinary_sweep_reply_uses_bound_positions_and_leaves_other_members_actionable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sweep.db");
    let f = Fixture::open_at("enforce", true, &[], &path).await;
    let (card, id) = sweep::ready_sweep(&f, &path, &[51, 52, 53], None).await;
    f.enable_review_owner(ADMIN);
    let reply = original_card(id, &card["reply_markup"]);
    let kick = reply_to(command(101_001, "/kick 1 2"), reply.clone());
    f.dispatch("message", kick.clone()).await;
    assert_bans(&f, &[51, 52]);
    let updated = f.calls("editMessageText").pop().unwrap();
    assert_eq!(updated["chat_id"], CARD_CHAT);
    assert_eq!(updated["message_id"], id);
    let body = updated["text"].as_str().unwrap();
    assert_eq!(body.matches("已處置").count(), 2);
    assert!(body.contains("待審"));
    assert!(body.contains("回覆此卡 /kick 3 "));
    let remaining = Fixture::callback_data(&updated, ":t2,1");
    assert!(remaining.starts_with("sw:"));
    f.dispatch("message", kick).await;
    f.dispatch("message", reply_to(command(101_002, "/kick 1"), reply.clone()))
        .await;
    assert_bans(&f, &[51, 52]);
    f.dispatch(
        "message",
        reply_to(command(101_003, "/kick 3"), original_card(id, &updated["reply_markup"])),
    )
    .await;
    assert_bans(&f, &[51, 52, 53]);
}

async fn nominated_card() -> (tempfile::TempDir, Fixture, Connection, Value) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nominated.db");
    let f = Fixture::open_at("confirmed", true, &[], &path).await;
    f.enable_review_owner(ADMIN);
    let db = Connection::open(path).unwrap();
    db.execute(
        "INSERT INTO member_sweeps(source_chat_id,actor_id,card_chat_id,card_message_id,created_at,expires_at)
         VALUES(?,?,?,201,?,?)",
        [CHAT, ADMIN, CARD_CHAT, NOW, i64::MAX],
    )
    .unwrap();
    let id = db.last_insert_rowid();
    // The nomination ordinal is intentionally distinct from both position and user ID.
    for (position, ordinal, user) in [(0, 1, 61), (1, 4, 62), (2, 3, 63)] {
        f.db.record_seen(CHAT, user, None, "Alice", NOW).await.unwrap();
        db.execute(
            "INSERT INTO member_sweep_entries(sweep_id,position,user_id,name,generation,score,reasons)
             VALUES(?,?,?,'Alice',0,0,0)",
            params![id, position, user],
        )
        .unwrap();
        db.execute(
            "INSERT INTO member_sweep_nominations(sweep_id,user_id,tier,ordinal) VALUES(?,?,'A',?)",
            params![id, user, ordinal],
        )
        .unwrap();
    }
    let card = original_card(
        201,
        &json!({"inline_keyboard":[[{"text":"全選","callback_data":format!("sw:{id}:0:n:all")}]]}),
    );
    (dir, f, db, card)
}

fn outcomes(db: &Connection) -> Vec<Option<String>> {
    db.prepare("SELECT result FROM member_sweep_entries ORDER BY position")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn nominated_reply_uses_ordinals_and_reserves_uncertain_results_without_closing_other_rows() {
    let (_dir, f, db, card) = nominated_card().await;
    f.api.wire.push_result("banChatMember", Ok(json!(true)));
    f.api
        .wire
        .push_result("banChatMember", Err(TgError::new(503, "unconfirmed result")));
    let kick = reply_to(command(301, "/kick A1 A3"), card.clone());
    f.dispatch("message", kick.clone()).await;
    assert_bans(&f, &[61, 63]);
    assert_eq!(
        outcomes(&db),
        [Some("succeeded".into()), None, Some("uncertain".into())]
    );
    assert!(f.db.ban_record(CHAT, 61).await.unwrap().is_some());
    assert!(f.db.ban_record(CHAT, 63).await.unwrap().is_none());
    f.dispatch("message", kick).await;
    f.dispatch("message", reply_to(command(302, "/kick A3"), card.clone()))
        .await;
    assert_bans(&f, &[61, 63]);
    f.dispatch("message", reply_to(command(303, "/kick A4"), card)).await;
    assert_bans(&f, &[61, 63, 62]);
    assert_eq!(
        outcomes(&db),
        [
            Some("succeeded".into()),
            Some("succeeded".into()),
            Some("uncertain".into())
        ]
    );
}

#[tokio::test]
async fn sweep_reply_rejects_the_entire_selection_if_any_label_or_membership_is_invalid() {
    for invalid in [
        "/kick A1 A2",
        "/kick B1",
        "/kick 1 3",
        "/kick A1 A1",
        "/kick A01",
        "/kick A1 A3",
    ] {
        let (_dir, f, db, card) = nominated_card().await;
        if invalid == "/kick A1 A3" {
            f.db.record_leave(CHAT, 63).await.unwrap();
            f.db.record_join(CHAT, 63, NOW + 1, "join", None, "Alice")
                .await
                .unwrap();
            f.clock.advance(Duration::from_secs(1));
        }
        f.dispatch("message", reply_to(command(301, invalid), card)).await;
        assert_bans(&f, &[]);
        assert_eq!(outcomes(&db)[0], None, "{invalid}");
    }
}

#[tokio::test]
async fn each_reserved_member_requires_fresh_source_rights_even_after_the_first_ban() {
    let (_dir, f, db, card) = nominated_card().await;
    let (started, waiting) = tokio::sync::oneshot::channel();
    let (resume, paused) = tokio::sync::oneshot::channel();
    *f.api.pause_ban.lock().unwrap() = Some((started, paused));
    let revoke = async {
        waiting.await.unwrap();
        f.api.restrict_revoked.lock().unwrap().insert(ADMIN);
        resume.send(()).unwrap();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            f.dispatch("message", reply_to(command(301, "/kick A1 A3"), card)),
            revoke
        );
    })
    .await
    .unwrap();
    assert_bans(&f, &[61]);
    assert_eq!(outcomes(&db), [Some("succeeded".into()), None, Some("skipped".into())]);
}
