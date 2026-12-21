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

async fn managed_hq() -> Fixture {
    let f = Fixture::open_with(
        "enforce",
        true,
        &[
            ("ALLOWED_CHAT_IDS", "-100123,-100321,-100999,-100111,-100222"),
            ("MODERATION_MODE_OVERRIDES", "-100111:off,-100222:shadow"),
            ("PROFILE_ATTRIBUTION_TEST_CHAT_ID", "-100222"),
        ],
    )
    .await;
    f.enable_review_owner(ADMIN);
    // Local authority in HQ must not allow a bare numeric target to fall
    // through to the local kick handler when source selection fails.
    f.api
        .chat_admins
        .lock()
        .unwrap()
        .extend([(CARD_CHAT, ADMIN), (CARD_CHAT, BOT), (CHANNEL, ADMIN), (CHANNEL, BOT)]);
    for (id, title) in [(CHAT, "Example <Main>"), (CHANNEL, "Example & Peer")] {
        f.api
            .chat_overrides
            .lock()
            .unwrap()
            .insert(id, json!({"id":id,"type":"supergroup","title":title}));
    }
    f
}

fn member_status(f: &Fixture, chat: i64, status: &str) {
    f.api.member_overrides.lock().unwrap().insert(
        (chat, SENDER),
        Ok(json!({"status":status,"user":user(SENDER),"is_member":false})),
    );
}

fn choice_text(f: &Fixture) -> String {
    let replies = f.calls("sendMessage");
    assert!(!replies.is_empty());
    replies
        .iter()
        .map(|body| {
            assert_eq!(body["chat_id"], CARD_CHAT);
            assert!(body["reply_markup"].is_null());
            body["text"].as_str().unwrap()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn single_id_bans_only_the_unique_live_source_and_never_replays() {
    for absent in ["left", "kicked", "restricted"] {
        let f = managed_hq().await;
        member_status(&f, CHANNEL, absent);
        // Local observations in the other group may be stale.
        f.db.record_seen(CHANNEL, SENDER, None, "Alice", NOW).await.unwrap();
        f.db.index_message(CHAT, 41, SENDER, NOW, false).await.unwrap();
        f.db.index_message(CHANNEL, 41, SENDER, NOW, false).await.unwrap();
        let kick = command(301, "/kick 50");
        f.dispatch("message", kick.clone()).await;
        assert_bans(&f, &[SENDER]);
        assert_eq!(f.calls("deleteMessages"), [json!({"chat_id":CHAT,"message_ids":[41]})]);
        let searched: HashSet<_> = f
            .calls("getChatMember")
            .iter()
            .filter(|call| call["user_id"] == SENDER)
            .map(|call| call["chat_id"].as_i64().unwrap())
            .collect();
        assert_eq!(searched, HashSet::from([CHAT, CHANNEL]));
        assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_some());
        assert!(f.db.ban_record(CARD_CHAT, SENDER).await.unwrap().is_none());
        f.api.banned.lock().unwrap().remove(&SENDER);
        f.db.remove_ban(CHAT, SENDER).await.unwrap();
        f.dispatch("message", kick).await;
        assert_bans(&f, &[SENDER]);
    }
}

#[tokio::test]
async fn single_id_rechecks_uniqueness_after_waiting_for_the_member_lock() {
    // Either a target joining or the actor gaining rights can create a second match.
    for absent in [SENDER, ADMIN] {
        let f = managed_hq().await;
        f.api
            .member_overrides
            .lock()
            .unwrap()
            .insert((CHANNEL, absent), Ok(json!({"status":"left","user":user(absent)})));
        let held = f.verifier.user_lock(CHAT, SENDER).await;
        // This fixture has no other lock users. A new strong reference means the
        // command has selected the unique source and queued on this exact member.
        let lock = tokio::sync::OwnedMutexGuard::mutex(&held);
        let before = Arc::strong_count(lock);
        let kick = f.dispatch("message", command(301, "/kick 50"));
        tokio::pin!(kick);
        tokio::select! {
            () = &mut kick => panic!("single-ID command did not wait for the member lock"),
            () = learner::wait_for(|| (Arc::strong_count(lock) > before).then_some(())) => {}
        }
        let peer_lookups = || {
            f.calls("getChatMember")
                .iter()
                .filter(|body| body["chat_id"] == CHANNEL && body["user_id"] == SENDER)
                .count()
        };
        let initial = usize::from(absent == SENDER);
        assert_eq!(peer_lookups(), initial);
        f.api.member_overrides.lock().unwrap().remove(&(CHANNEL, absent));
        drop(held);
        kick.await;
        assert!(peer_lookups() > initial);
        assert_bans(&f, &[]);
        assert!(f.calls("deleteMessages").is_empty());
    }
}

#[tokio::test]
async fn single_id_rejects_a_numeric_text_mention_before_looking_up_either_account() {
    let f = managed_hq().await;
    member_status(&f, CHANNEL, "left");
    let mut request = command(301, "/kick 50");
    request["entities"].as_array_mut().unwrap().push(json!({
        "type":"text_mention", "offset":6, "length":2, "user":user(77)
    }));
    f.dispatch("message", request).await;
    assert!(
        f.calls("getChatMember")
            .iter()
            .all(|call| call["user_id"] != SENDER && call["user_id"] != 77)
    );
    assert_bans(&f, &[]);
    assert!(f.calls("deleteMessages").is_empty());
}

#[tokio::test]
async fn single_id_lists_each_confirmed_group_and_only_a_new_explicit_command_acts() {
    let f = managed_hq().await;
    let request = command(301, "/kick 50");
    f.dispatch("message", request.clone()).await;
    assert_bans(&f, &[]);
    let choices = choice_text(&f);
    for (chat, escaped) in [(CHAT, "Example &lt;Main&gt;"), (CHANNEL, "Example &amp; Peer")] {
        assert!(
            choices.contains(&format!("<code>{escaped}</code>\n<code>/kick {chat} {SENDER}</code>")),
            "{choices}"
        );
    }
    assert_eq!(choices.matches("<code>/kick ").count(), 2);
    // A redelivery after membership changes must not silently turn a choice into a ban.
    member_status(&f, CHAT, "left");
    f.dispatch("message", request).await;
    assert_bans(&f, &[]);
    f.dispatch("message", command(302, &format!("/kick {CHANNEL} {SENDER}")))
        .await;
    assert_eq!(f.calls("banChatMember"), [json!({"chat_id":CHANNEL,"user_id":SENDER})]);
}

#[tokio::test]
async fn single_id_skips_sources_where_the_bot_or_actor_explicitly_lacks_ban_rights() {
    for id in [BOT, ADMIN] {
        for status in ["member", "administrator"] {
            let f = managed_hq().await;
            // The target is present in both groups, but only CHAT can be acted on.
            let mut role = json!({"status":status,"user":user(id)});
            if status == "administrator" {
                role["can_restrict_members"] = json!(false);
            }
            f.api.member_overrides.lock().unwrap().insert((CHANNEL, id), Ok(role));
            f.db.index_message(CHANNEL, 41, SENDER, NOW, false).await.unwrap();
            f.dispatch("message", command(301, "/kick 50")).await;
            let lookups = f.calls("getChatMember");
            assert!(lookups.contains(&json!({"chat_id":CHANNEL,"user_id":id})));
            assert!(
                !lookups
                    .iter()
                    .any(|call| call["chat_id"] == CHANNEL && call["user_id"] == SENDER)
            );
            assert_bans(&f, &[SENDER]);
            assert!(f.calls("deleteMessages").is_empty());
            assert!(f.db.ban_record(CHANNEL, SENDER).await.unwrap().is_none());
        }
    }
}

#[tokio::test]
async fn denied_explicit_source_never_falls_back_and_no_authorized_source_never_bans() {
    let f = managed_hq().await;
    f.api.chat_admins.lock().unwrap().remove(&(CHANNEL, ADMIN));
    f.dispatch("message", command(301, &format!("/kick {CHANNEL} {SENDER}")))
        .await;
    assert_bans(&f, &[]);
    f.api.chat_admins.lock().unwrap().remove(&(CHAT, BOT));
    let request = command(302, "/kick 50");
    f.dispatch("message", request.clone()).await;
    assert!(f.calls("getChatMember").iter().all(|call| call["user_id"] != SENDER));
    let choices = choice_text(&f);
    assert!(choices.contains("查無") && !choices.contains("未完成"), "{choices}");
    assert!(!choices.contains("Example") && !choices.contains("/kick "), "{choices}");
    // Restoring rights must not turn the same update into a fresh command.
    f.api.chat_admins.lock().unwrap().insert((CHAT, BOT));
    f.dispatch("message", request).await;
    assert_bans(&f, &[]);
    assert!(f.calls("deleteMessages").is_empty());
}

#[tokio::test]
async fn single_id_distinguishes_zero_memberships_from_partial_results_and_never_guesses() {
    for scenario in [
        "absent",
        "error",
        "wrong_user",
        "unknown_status",
        "actor_missing_rights",
        "bot_missing_rights",
        "actor_malformed_rights",
        "actor_lookup_error",
        "bot_lookup_error",
    ] {
        let f = managed_hq().await;
        match scenario {
            "absent" => {
                member_status(&f, CHAT, "left");
                member_status(&f, CHANNEL, "kicked");
            }
            "error" => {
                f.api
                    .member_overrides
                    .lock()
                    .unwrap()
                    .insert((CHANNEL, SENDER), Err(TgError::new(503, "fixture")));
            }
            "wrong_user" => {
                f.api
                    .member_overrides
                    .lock()
                    .unwrap()
                    .insert((CHANNEL, SENDER), Ok(json!({"status":"left","user":user(77)})));
            }
            "unknown_status" => member_status(&f, CHANNEL, "unexpected"),
            "actor_missing_rights" | "bot_missing_rights" | "actor_malformed_rights" => {
                let id = if scenario == "bot_missing_rights" { BOT } else { ADMIN };
                let mut role = json!({"status":"administrator","user":user(id)});
                if scenario == "actor_malformed_rights" {
                    role["can_restrict_members"] = json!("false");
                }
                f.api.member_overrides.lock().unwrap().insert((CHANNEL, id), Ok(role));
            }
            "actor_lookup_error" | "bot_lookup_error" => {
                let id = if scenario == "bot_lookup_error" { BOT } else { ADMIN };
                f.api
                    .member_overrides
                    .lock()
                    .unwrap()
                    .insert((CHANNEL, id), Err(TgError::new(503, "membership unavailable")));
            }
            _ => unreachable!(),
        }
        f.dispatch("message", command(301, "/kick 50")).await;
        assert_bans(&f, &[]);
        assert!(f.calls("deleteMessages").is_empty());
        let choices = choice_text(&f);
        if scenario == "absent" {
            assert!(choices.contains("查無") && !choices.contains("/kick "), "{choices}");
        } else {
            assert!(
                choices.contains("未完成") && choices.contains("Example &lt;Main&gt;"),
                "{scenario}: {choices}"
            );
            assert!(choices.contains(&format!("<code>/kick {CHAT} {SENDER}</code>")));
            assert!(
                !choices.contains("Peer") && !choices.contains(&CHANNEL.to_string()),
                "{choices}"
            );
        }
    }
}

#[tokio::test]
async fn single_id_does_not_disclose_sources_to_a_nonowner_or_act_on_a_reply() {
    let f = managed_hq().await;
    f.enable_review_owner(CENTER_ADMIN);
    f.dispatch("message", command(301, "/kick 50")).await;
    assert!(f.calls("getChatMember").iter().all(|call| call["user_id"] != SENDER));
    assert!(!choice_text(&f).contains("Example"));
    f.enable_review_owner(ADMIN);
    member_status(&f, CHANNEL, "left");
    f.dispatch(
        "message",
        reply_to(command(302, "/kick 50"), original_card(100, &Value::Null)),
    )
    .await;
    assert_bans(&f, &[]);
}

#[tokio::test]
async fn single_id_updates_only_the_matching_pending_sweep_entry() {
    let (_dir, f, db, card) = nominated_card().await;
    f.dispatch("message", command(301, "/kick 61")).await;
    assert_bans(&f, &[61]);
    assert_eq!(outcomes(&db), [Some("succeeded".into()), None, None]);
    let edit = learner::wait_for(|| {
        f.calls("editMessageText")
            .into_iter()
            .find(|edit| edit["message_id"] == card["message_id"])
    })
    .await;
    assert_eq!(edit["chat_id"], CARD_CHAT);
    assert_eq!(edit["message_id"], card["message_id"]);
    let text = edit["text"].as_str().unwrap();
    assert!(text.contains("A1. Alice（61） · 已處置"), "{text}");
    assert_eq!(text.matches("待審").count(), 2);
    assert!(!edit["reply_markup"].to_string().contains(":t0,"));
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
