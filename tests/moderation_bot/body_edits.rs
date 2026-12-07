use super::*;
use rusqlite::Connection;

const TEMPLATE: &str = "Priority allocation includes dedicated capacity and predictable delivery windows.\n+                        Reservations are available throughout the week with flexible renewal dates.";

async fn seed_template(fixture: &Fixture) {
    fixture.seed_confirmed().await;
    let sample = Message::from_raw(message(100, 81, &format!("{TEMPLATE}\n@fixture_deals_bot")));
    fixture
        .moderation
        .observe(&sample, "fixture_gate_bot", NOW)
        .await
        .unwrap();
    fixture
        .moderation
        .learn_kick(CHAT, 81, Some(100), ADMIN, RegistrySignal::AdminConfirmation, NOW)
        .await
        .unwrap();
}

async fn sleeper(fixture: &Fixture, mid: i64, sender: i64) {
    post_then_edit(fixture, mid, sender, TEMPLATE).await;
}

async fn post_then_edit(fixture: &Fixture, mid: i64, sender: i64, text: &str) {
    fixture.dispatch("message", message(mid, sender, "Hi there")).await;
    edit_post(fixture, mid, sender, text).await;
}

async fn edit_post(fixture: &Fixture, mid: i64, sender: i64, text: &str) {
    let mut edit = message(mid, sender, text);
    edit["edit_date"] = json!(NOW + 6);
    fixture.dispatch("edited_message", edit).await;
}

async fn leave(fixture: &Fixture, sender: i64, at: i64) {
    fixture.clock.set(UNIX_EPOCH + Duration::from_secs(at as u64));
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT), "from":user(sender), "date":at,
                "old_chat_member":{"status":"member","user":user(sender)},
                "new_chat_member":{"status":"left","user":user(sender)},
            }),
        )
        .await;
    fixture
        .dispatch(
            "message",
            json!({
                "message_id":110, "chat":group(CHAT), "from":user(sender), "date":at,
                "left_chat_member":user(sender),
            }),
        )
        .await;
}

async fn assert_body_review(fixture: &Fixture, mid: i64) -> zeta_gate::db::moderation::Case {
    let review = fixture
        .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
        .await;
    assert_eq!(
        (review.message_id, review.action.as_str(), review.state.as_str()),
        (mid, "review", "open")
    );
    assert!(review.reasons.iter().any(|r| r.code == "fp_confirmed"));
    assert!(review.reasons.iter().all(|r| r.code != "fp_confirmed_body"));
    review
}

#[tokio::test]
async fn first_message_edit_after_leaving_bans_in_confirmed_mode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("left-member.db");
    let fixture = Fixture::open_at("confirmed", true, &[], &path).await;
    seed_template(&fixture).await;
    fixture.dispatch("message", message(101, SENDER, "Hi there")).await;
    let member = fixture.db.get_member(CHAT, SENDER).await.unwrap().unwrap();
    assert_eq!(member.joined_at, None);
    let meta = fixture.db.member_meta(CHAT, SENDER).await.unwrap();
    assert_eq!(meta.first_seen, Some(NOW));
    leave(&fixture, SENDER, NOW + 1).await;
    let left = fixture.db.get_member(CHAT, SENDER).await.unwrap().unwrap();
    assert_eq!((left.source.as_deref(), left.joined_at), (Some("left"), None));
    assert_eq!(fixture.db.member_meta(CHAT, SENDER).await.unwrap(), meta);
    assert_eq!(
        fixture.db.user_messages(CHAT, SENDER, NOW, 10).await.unwrap(),
        [110, 101]
    );
    let conn = Connection::open(path).unwrap();
    let notice = conn
        .query_one(
            "SELECT message_id, date FROM service_messages WHERE chat_id=?",
            [CHAT],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap();
    assert_eq!(notice, (110, NOW + 1));

    fixture.clock.advance(Duration::from_secs(5));
    edit_post(&fixture, 101, SENDER, TEMPLATE).await;
    let ban = fixture.assert_unguarded_ban(101).await;
    assert!(ban.reasons.iter().any(|r| r.code == "fp_confirmed_body"));
}

#[tokio::test]
async fn body_edit_after_leaving_with_an_earlier_message_gets_review() {
    let fixture = Fixture::open("confirmed", true).await;
    seed_template(&fixture).await;
    fixture.seed_clean_credits(SENDER, 98, 1, 1).await;
    fixture.dispatch("message", message(101, SENDER, "Hi there")).await;
    leave(&fixture, SENDER, NOW + 1).await;
    let meta = fixture.db.member_meta(CHAT, SENDER).await.unwrap();
    assert_eq!((meta.first_seen, meta.clean_msgs), (Some(NOW - 3600), 1));
    assert_eq!(
        fixture.db.user_messages(CHAT, SENDER, NOW - 3600, 10).await.unwrap(),
        [110, 101, 98]
    );

    fixture.clock.advance(Duration::from_secs(5));
    edit_post(&fixture, 101, SENDER, TEMPLATE).await;
    assert_body_review(&fixture, 101).await;
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn body_edit_after_leaving_with_an_earlier_case_gets_review() {
    let fixture = Fixture::open("confirmed", true).await;
    seed_template(&fixture).await;
    let earlier = NOW - 2 * 3600;
    let mut post = message(98, SENDER, TEMPLATE);
    post["date"] = json!(earlier);
    let previous_case = fixture
        .moderation
        .observe(&Message::from_raw(post), "fixture_gate_bot", earlier)
        .await
        .unwrap()
        .unwrap()
        .case;
    fixture.dispatch("message", message(101, SENDER, "Hi there")).await;
    leave(&fixture, SENDER, NOW + 1).await;
    assert_eq!(
        fixture.db.get_case(previous_case.id).await.unwrap(),
        Some(previous_case)
    );
    assert_eq!(
        fixture.db.user_messages(CHAT, SENDER, earlier, 10).await.unwrap(),
        [110, 101]
    );

    fixture.clock.advance(Duration::from_secs(5));
    edit_post(&fixture, 101, SENDER, TEMPLATE).await;
    assert_body_review(&fixture, 101).await;
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn body_edit_with_old_first_seen_gets_review_even_after_rejoining() {
    for rejoin in [false, true] {
        let fixture = Fixture::open("confirmed", true).await;
        seed_template(&fixture).await;
        let first_seen = NOW - 49 * 3600;
        fixture
            .db
            .record_seen(CHAT, SENDER, None, "Sleeper", first_seen)
            .await
            .unwrap();
        fixture.db.observe_member(CHAT, SENDER, first_seen).await.unwrap();
        if rejoin {
            leave(&fixture, SENDER, NOW - 2).await;
            fixture.clock.set(UNIX_EPOCH + Duration::from_secs((NOW - 1) as u64));
            fixture
                .dispatch(
                    "chat_member",
                    json!({
                        "chat":group(CHAT), "from":user(SENDER), "date":NOW - 1, "via_join_request":true,
                        "old_chat_member":{"status":"left","user":user(SENDER)},
                        "new_chat_member":{"status":"member","user":user(SENDER)},
                    }),
                )
                .await;
            let member = fixture.db.get_member(CHAT, SENDER).await.unwrap().unwrap();
            assert_eq!(
                (member.source.as_deref(), member.joined_at),
                (Some("join"), Some(NOW - 1))
            );
            fixture.clock.advance(Duration::from_secs(1));
        }
        fixture.dispatch("message", message(101, SENDER, "Hi there")).await;
        assert_eq!(
            fixture.db.member_meta(CHAT, SENDER).await.unwrap().first_seen,
            Some(first_seen)
        );
        fixture.clock.advance(Duration::from_secs(6));
        edit_post(&fixture, 101, SENDER, TEMPLATE).await;
        assert_body_review(&fixture, 101).await;
        assert!(fixture.calls("banChatMember").is_empty());
    }
}

#[tokio::test]
async fn body_edit_after_backlogged_earlier_post_gets_review() {
    let fixture = Fixture::open("confirmed", true).await;
    seed_template(&fixture).await;
    fixture.clock.set(UNIX_EPOCH + Duration::from_secs((NOW - 1) as u64));
    let mut delayed = message(98, SENDER, "Earlier post");
    delayed["date"] = json!(NOW - 3600);
    fixture.dispatch("message", delayed).await;
    let meta = fixture.db.member_meta(CHAT, SENDER).await.unwrap();
    assert_eq!((meta.first_seen, meta.clean_msgs), (Some(NOW - 1), 0));

    fixture.clock.advance(Duration::from_secs(1));
    fixture.dispatch("message", message(101, SENDER, "Hi there")).await;
    fixture.clock.advance(Duration::from_secs(6));
    edit_post(&fixture, 101, SENDER, TEMPLATE).await;
    assert_body_review(&fixture, 101).await;
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn body_edit_after_failed_verification_purge_and_rejoin_gets_review() {
    let fixture = Fixture::open("confirmed", true).await;
    seed_template(&fixture).await;
    let first_seen = NOW - 600;
    fixture.clock.set(UNIX_EPOCH + Duration::from_secs(first_seen as u64));
    fixture
        .db
        .create_session(NewSession {
            sid: "failed-verification",
            kind: "direct",
            chat_id: CHAT,
            chat_title: "Test",
            user_id: SENDER,
            user_name: "Sleeper",
            now: first_seen,
            expires_at: first_seen + 300,
            query_id: None,
            user_chat_id: None,
            restore_perms: None,
        })
        .await
        .unwrap();
    let mut pending = message(98, SENDER, "Pending post");
    pending["date"] = json!(first_seen);
    fixture.dispatch("message", pending).await;
    let session = fixture.db.active_session(CHAT, SENDER).await.unwrap().unwrap();
    fixture
        .verifier
        .finalize_fail(&session, "fixture", None, false, None)
        .await
        .unwrap();
    assert_eq!(fixture.calls("deleteMessages")[0]["message_ids"], json!([98]));
    assert!(fixture.db.user_messages(CHAT, SENDER, 0, 10).await.unwrap().is_empty());

    // The temporary ban has expired by the time Telegram reports that they rejoined.
    fixture.api.banned.lock().unwrap().remove(&SENDER);
    fixture.clock.set(UNIX_EPOCH + Duration::from_secs(NOW as u64));
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT), "from":user(SENDER), "date":NOW, "via_join_request":true,
                "old_chat_member":{"status":"left","user":user(SENDER)},
                "new_chat_member":{"status":"member","user":user(SENDER)},
            }),
        )
        .await;
    assert_eq!(
        fixture.db.member_meta(CHAT, SENDER).await.unwrap().first_seen,
        Some(first_seen)
    );
    fixture.dispatch("message", message(101, SENDER, "Hi there")).await;
    fixture.clock.advance(Duration::from_secs(6));
    edit_post(&fixture, 101, SENDER, TEMPLATE).await;
    assert_body_review(&fixture, 101).await;
    assert_eq!(fixture.calls("banChatMember").len(), 1, "only the verification ban");
}

#[tokio::test]
async fn body_edit_of_unseen_original_post_gets_review() {
    let fixture = Fixture::open("confirmed", true).await;
    seed_template(&fixture).await;
    let mut first_edit = message(101, SENDER, "Hi there");
    first_edit["date"] = json!(NOW - 3600);
    first_edit["edit_date"] = json!(NOW - 3600 + 1);
    fixture.dispatch("edited_message", first_edit.clone()).await;
    let revision = fixture.db.latest_revision(CHAT, 101).await.unwrap().unwrap();
    assert_eq!((revision.revision, revision.edit_date), (1, Some(NOW - 3600 + 1)));

    first_edit["text"] = json!(TEMPLATE);
    first_edit["edit_date"] = json!(NOW - 3600 + 6);
    fixture.dispatch("edited_message", first_edit).await;
    assert_body_review(&fixture, 101).await;
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn body_edit_with_review_case_on_original_revision_gets_review() {
    let fixture = Fixture::open("confirmed", true).await;
    seed_template(&fixture).await;
    fixture.dispatch("message", message(101, SENDER, "Hi there")).await;
    let review = zeta_gate::db::moderation::Case {
        id: 0,
        chat_id: CHAT,
        user_id: SENDER,
        message_id: 101,
        revision: 1,
        score: 0.0,
        reasons: Vec::new(),
        action: "review".into(),
        state: "open".into(),
        card_chat_id: None,
        card_message_id: None,
        created_at: NOW,
        decided_by: None,
        decided_at: None,
    };
    fixture.db.create_case(&review).await.unwrap();
    fixture.clock.advance(Duration::from_secs(6));
    edit_post(&fixture, 101, SENDER, TEMPLATE).await;
    assert_body_review(&fixture, 101).await;
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn body_edit_with_future_first_seen_gets_review() {
    let fixture = Fixture::open("confirmed", true).await;
    seed_template(&fixture).await;
    fixture.clock.advance(Duration::from_secs(60));
    fixture.dispatch("message", message(101, SENDER, "Hi there")).await;
    fixture.clock.set(UNIX_EPOCH + Duration::from_secs((NOW + 6) as u64));
    assert_eq!(
        fixture.db.member_meta(CHAT, SENDER).await.unwrap().first_seen,
        Some(NOW + 60)
    );
    edit_post(&fixture, 101, SENDER, TEMPLATE).await;
    assert_body_review(&fixture, 101).await;
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn body_edit_with_text_and_rich_message_gets_review() {
    let fixture = Fixture::open("confirmed", true).await;
    seed_template(&fixture).await;
    fixture.dispatch("message", message(101, SENDER, "Hi there")).await;
    fixture.clock.advance(Duration::from_secs(6));
    let mut edit = message(101, SENDER, TEMPLATE);
    edit["edit_date"] = json!(NOW + 6);
    edit["rich_message"] = json!({"blocks":[{"type":"paragraph","text":"Additional content."}]});
    fixture.dispatch("edited_message", edit).await;
    assert_body_review(&fixture, 101).await;
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn kick_after_leaving_purges_the_departure_notice() {
    let fixture = Fixture::open("confirmed", true).await;
    fixture.dispatch("message", message(101, SENDER, "Hi there")).await;
    leave(&fixture, SENDER, NOW + 1).await;
    fixture
        .dispatch("message", message(102, ADMIN, &format!("/kick {SENDER}")))
        .await;
    assert_eq!(fixture.calls("banChatMember")[0]["user_id"], SENDER);
    assert_eq!(fixture.calls("deleteMessages")[0]["message_ids"], json!([101, 110]));
    assert!(fixture.db.user_messages(CHAT, SENDER, 0, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn body_edit_with_code_pre_or_rich_text_gets_review() {
    let fixture = Fixture::open("confirmed", true).await;
    seed_template(&fixture).await;
    for (mid, kind) in [(101, "code"), (102, "pre"), (103, "rich_message")] {
        let sender = SENDER + mid - 101;
        fixture.dispatch("message", message(mid, sender, "Hi there")).await;
        let mut edit = message(mid, sender, TEMPLATE);
        edit["edit_date"] = json!(NOW + 6);
        if kind == "rich_message" {
            edit.as_object_mut().unwrap().remove("text");
            edit["rich_message"] = json!({"blocks":[{"type":"paragraph","text":TEMPLATE}]});
        } else {
            edit["entities"] = json!([{"type":kind,"offset":0,"length":8}]);
        }
        fixture.dispatch("edited_message", edit).await;
        assert_body_review(&fixture, mid).await;
    }
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn body_edit_ban_is_enforced_in_confirmed_mode_and_reported_in_shadow_mode() {
    for (mode, enforce) in [("confirmed", true), ("shadow", false)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body-edits.db");
        let fixture = Fixture::open_at(mode, true, &[], &path).await;
        seed_template(&fixture).await;
        sleeper(&fixture, 101, SENDER).await;

        assert_eq!(fixture.calls("banChatMember").len(), usize::from(enforce), "{mode}");
        if enforce {
            assert_eq!(fixture.calls("banChatMember")[0]["user_id"], SENDER);
        }
        let conn = Connection::open(&path).unwrap();
        let (action, score, reasons, undone, state): (String, f32, String, Option<i64>, String) = conn
            .query_one(
                "SELECT c.action,c.score,c.reasons,b.undone_at,f.state
                 FROM body_edit_bans b JOIN cases c ON c.id=b.case_id
                 JOIN body_fingerprints f ON f.id=b.fingerprint_id
                 WHERE b.chat_id=? AND c.message_id=101",
                [CHAT],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            (action.as_str(), score, undone, state.as_str()),
            ("ban", 6.0, None, "confirmed")
        );
        assert!(reasons.contains("fp_confirmed_body"));
        assert!(
            fixture.card()["text"]
                .as_str()
                .unwrap()
                .contains("編輯成已確認的廣告本文")
        );
    }
}

#[tokio::test]
async fn body_edit_card_undo_and_unban_suspend_the_template_without_changing_scoring() {
    for via_card in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("undo-body.db");
        let fixture = Fixture::open_at("confirmed", true, &[], &path).await;
        seed_template(&fixture).await;
        sleeper(&fixture, 101, SENDER).await;
        let case = fixture.assert_unguarded_ban(101).await;
        let conn = Connection::open(&path).unwrap();
        let variants = conn
            .query_one(
                "SELECT COUNT(*) FROM body_fingerprints WHERE chat_id=? AND state='confirmed' AND length(grams)>=240",
                [CHAT],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        assert!(variants > 1, "exercise the omitted-line variants");

        if via_card {
            let undo = Fixture::callback_data(&fixture.card(), ":undo");
            fixture
                .dispatch(
                    "callback_query",
                    callback(&undo, ADMIN, CARD_CHAT, fixture.last_sent_id()),
                )
                .await;
        } else {
            fixture.dispatch("message", message(102, ADMIN, "/unban 50")).await;
        }
        assert_eq!(fixture.calls("unbanChatMember")[0]["user_id"], SENDER);
        assert_eq!(fixture.db.get_case(case.id).await.unwrap().unwrap().state, "undone");
        assert_eq!(
            conn.query_one(
                "SELECT undone_at FROM body_edit_bans WHERE case_id=?",
                [case.id],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            NOW
        );

        sleeper(&fixture, 103, SENDER + 1).await;
        let review = assert_body_review(&fixture, 103).await;
        assert_eq!(review.score, case.score);
        if via_card {
            for (index, line) in TEMPLATE.lines().enumerate() {
                let offset = index as i64;
                post_then_edit(&fixture, 104 + offset, SENDER + 2 + offset, line).await;
                assert_body_review(&fixture, 104 + offset).await;
            }
        }
        assert_eq!(fixture.calls("banChatMember").len(), 1);
    }
}

#[tokio::test]
async fn body_edit_card_undo_suspends_siblings_through_full_template() {
    assert_undo_reaches_siblings_through_full_template(true).await;
}

#[tokio::test]
async fn body_edit_unban_suspends_siblings_through_full_template() {
    assert_undo_reaches_siblings_through_full_template(false).await;
}

async fn assert_undo_reaches_siblings_through_full_template(via_card: bool) {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("three-line-template.db");
    let fixture = Fixture::open_at("confirmed", true, &[], &path).await;
    fixture.seed_confirmed().await;
    let first = "Moonlit canoes drift past granite cliffs";
    let middle = "Quartz pebbles mark the orchard gate";
    let last = "Wicker baskets";
    let full = format!("{first}\n{middle}\n{last}");
    let omit_first = format!("{middle}\n{last}");
    let omit_middle = format!("{first}\n{last}");
    let omit_last = format!("{first}\n{middle}");
    let unrelated = format!("{middle}. Moths gather beside the lantern while foxes hide under junipers.");
    for (mid, sender, body) in [(100, 81, &full), (101, 82, &unrelated)] {
        let sample = Message::from_raw(message(mid, sender, &format!("{body}\n@fixture_deals_bot")));
        fixture
            .moderation
            .observe(&sample, "fixture_gate_bot", NOW)
            .await
            .unwrap();
        fixture
            .moderation
            .learn_kick(CHAT, sender, Some(mid), ADMIN, RegistrySignal::AdminConfirmation, NOW)
            .await
            .unwrap();
    }

    let conn = Connection::open(&path).unwrap();
    let prepare = |text: &str| {
        spam::prepare(&Authored {
            text: text.into(),
            ..Authored::default()
        })
    };
    let confirmed_body_id = |text: &str| {
        let blob: Vec<_> = prepare(text).grams.into_iter().flat_map(u64::to_le_bytes).collect();
        conn.query_one(
            "SELECT id FROM body_fingerprints WHERE chat_id=? AND state='confirmed' AND grams=?",
            rusqlite::params![CHAT, blob],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or_else(|err| panic!("missing confirmed body {text:?}: {err}"))
    };
    let family = [&full, &omit_first, &omit_middle, &omit_last].map(|body| confirmed_body_id(body));
    let unrelated_id = confirmed_body_id(&unrelated);

    post_then_edit(&fixture, 102, SENDER, &omit_first).await;
    let ban = fixture.assert_unguarded_ban(102).await;
    assert_eq!(
        conn.query_one(
            "SELECT fingerprint_id FROM body_edit_bans WHERE case_id=?",
            [ban.id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        family[1],
        "the first sleeper must match the variant omitting the first line",
    );
    let truncated = full.strip_suffix('s').unwrap();
    let snapshot = fixture
        .db
        .registry_snapshot(CHAT, &prepare(truncated), HashSet::new(), NOW, None)
        .await
        .unwrap();
    assert_eq!(
        snapshot.confirmed_body_fingerprints[0].id, family[3],
        "without undo, the truncated edit ranks the variant omitting the last line first",
    );

    if via_card {
        let undo = Fixture::callback_data(&fixture.card(), ":undo");
        fixture
            .dispatch(
                "callback_query",
                callback(&undo, ADMIN, CARD_CHAT, fixture.last_sent_id()),
            )
            .await;
    } else {
        fixture.dispatch("message", message(103, ADMIN, "/unban 50")).await;
    }
    assert_eq!(fixture.calls("unbanChatMember")[0]["user_id"], SENDER);
    assert_eq!(fixture.db.get_case(ban.id).await.unwrap().unwrap().state, "undone");

    post_then_edit(&fixture, 104, SENDER + 1, truncated).await;
    assert_eq!(
        fixture.calls("banChatMember").len(),
        1,
        "the truncated edit should get Review"
    );
    assert_body_review(&fixture, 104).await;

    let suspended_at = |id| {
        conn.query_one(
            "SELECT s.created_at FROM body_fingerprints f
             LEFT JOIN body_suspensions s ON s.chat_id=f.chat_id AND s.fingerprint_id=f.id
             WHERE f.id=? AND f.state='confirmed'",
            [id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .unwrap()
    };
    assert_eq!(family.map(suspended_at), [Some(NOW); 4]);
    assert_eq!(suspended_at(unrelated_id), None);
}

#[tokio::test]
async fn body_edit_undo_stops_after_two_hops_and_stays_in_chat() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("two-hops.db");
    let _db = Db::open(&path).await.unwrap();
    let mut conn = Connection::open(&path).unwrap();
    let tx = conn.transaction().unwrap();
    for (id, chat, lo, hi, state) in [
        (1, CHAT, 1_i64, 100_i64, "confirmed"), // F
        (2, CHAT, 1, 150, "confirmed"),         // S1: contains F
        (3, CHAT, 101, 162, "confirmed"),       // S2: 50 of its 62 grams are in row 2
        (4, CHAT, 143, 162, "confirmed"),       // Would require a third hop through row 3
        (5, CHAT, 31, 250, "confirmed"),        // Only 120 of its 220 grams are in row 2
        (6, CHAT - 1, 1, 100, "confirmed"),     // Same fingerprint in a different chat
        (7, CHAT, 1, 300, "provisional"),       // First hop still suspends this superset of F
        (8, CHAT, 251, 300, "confirmed"),       // Only the provisional superset bridges to this row
    ] {
        let blob: Vec<_> = (lo..=hi).flat_map(i64::to_le_bytes).collect();
        tx.execute(
            "INSERT INTO body_fingerprints(id,chat_id,state,source,grams,dense_len,created_at)
             VALUES (?,?,?,'label',?,?,?)",
            rusqlite::params![id, chat, state, blob, hi - lo + 3, NOW],
        )
        .unwrap();
        for gram in lo..=hi {
            tx.execute(
                "INSERT INTO body_gram_index VALUES (?,?,?)",
                rusqlite::params![chat, gram, id],
            )
            .unwrap();
        }
    }
    tx.execute(
        "INSERT INTO body_edit_bans(case_id,chat_id,user_id,fingerprint_id,created_at) VALUES (1,?,?,1,?)",
        rusqlite::params![CHAT, SENDER, NOW],
    )
    .unwrap();
    tx.execute("UPDATE body_edit_bans SET undone_at=? WHERE case_id=1", [NOW])
        .unwrap();
    tx.commit().unwrap();

    let suspended = conn
        .prepare("SELECT chat_id,fingerprint_id FROM body_suspensions ORDER BY fingerprint_id")
        .unwrap()
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(suspended, [(CHAT, 1), (CHAT, 2), (CHAT, 3), (CHAT, 7)]);
}

#[tokio::test]
async fn body_edit_undo_suspends_omitted_line_siblings_after_labels_expire() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("expired-labels.db");
    let fixture = Fixture::open_at("confirmed", true, &[], &path).await;
    seed_template(&fixture).await;
    sleeper(&fixture, 101, SENDER).await;
    fixture.assert_unguarded_ban(101).await;
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE labels SET created_at=? WHERE chat_id=? AND kind='body_fingerprint'",
        rusqlite::params![NOW - 31 * 86400, CHAT],
    )
    .unwrap();
    conn.execute(
        "UPDATE body_fingerprints SET last_hit_at=? WHERE chat_id=?",
        rusqlite::params![NOW, CHAT],
    )
    .unwrap();
    fixture.db.prune(NOW).await.unwrap();
    assert_eq!(
        conn.query_one("SELECT COUNT(*) FROM labels WHERE kind='body_fingerprint'", [], |r| r
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        0
    );

    fixture.dispatch("message", message(102, ADMIN, "/unban 50")).await;
    assert_eq!(fixture.calls("unbanChatMember")[0]["user_id"], SENDER);
    assert_eq!(
        conn.query_one("SELECT COUNT(*) FROM body_suspensions WHERE chat_id=?", [CHAT], |r| r
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        3
    );
    for (offset, line) in TEMPLATE.lines().enumerate() {
        let mid = 103 + offset as i64;
        post_then_edit(&fixture, mid, SENDER + 1 + offset as i64, line).await;
        assert_body_review(&fixture, mid).await;
    }
    assert_eq!(fixture.calls("banChatMember").len(), 1);
}

#[tokio::test]
async fn body_edit_undo_suspends_pointer_variant_learned_by_later_automatic_ban() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("later-automatic-ban.db");
    let fixture = Fixture::open_at("confirmed", true, &[], &path).await;
    seed_template(&fixture).await;
    sleeper(&fixture, 101, SENDER).await;
    let original = fixture.assert_unguarded_ban(101).await;
    let conn = Connection::open(&path).unwrap();
    let matched = conn
        .query_one(
            "SELECT fingerprint_id FROM body_edit_bans WHERE case_id=?",
            [original.id],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();

    let with_pointer = format!("{TEMPLATE}\nDM @fixture_deals_bot");
    fixture.clock.advance(Duration::from_secs(6));
    post_then_edit(&fixture, 102, SENDER + 1, &with_pointer).await;
    assert_eq!(fixture.calls("banChatMember")[1]["user_id"], SENDER + 1);
    let later = fixture.db.latest_ban_case(CHAT, SENDER + 1).await.unwrap().unwrap();
    let variant = conn
        .query_one(
            "SELECT f.id FROM body_fingerprints f JOIN labels l ON l.ref_id=f.id
             WHERE l.kind='body_fingerprint' AND l.case_id=? AND f.id<>?
             ORDER BY length(f.grams) DESC LIMIT 1",
            rusqlite::params![later.id, matched],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    let shares_labels = conn
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM labels WHERE kind='body_fingerprint' AND case_id=? AND ref_id=?)",
            rusqlite::params![later.id, matched],
            |r| r.get::<_, bool>(0),
        )
        .unwrap();
    assert!(!shares_labels);

    fixture.dispatch("message", message(103, ADMIN, "/unban 50")).await;
    let suspended = conn
        .query_one(
            "SELECT COUNT(*) FROM body_suspensions WHERE chat_id=? AND fingerprint_id IN (?,?)",
            rusqlite::params![CHAT, matched, variant],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(suspended, 2);
}

#[tokio::test]
async fn unban_records_body_undo_in_off_mode_or_when_already_unbanned() {
    for (mode, banned) in [("off", true), ("confirmed", false)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unban-early.db");
        let fixture = Fixture::open_at("confirmed", true, &[], &path).await;
        seed_template(&fixture).await;
        sleeper(&fixture, 101, SENDER).await;
        let case = fixture.assert_unguarded_ban(101).await;
        drop(fixture);

        let fixture = Fixture::open_at(mode, true, &[], &path).await;
        if banned {
            fixture.api.banned.lock().unwrap().insert(SENDER);
        }
        fixture.dispatch("message", message(102, ADMIN, "/unban 50")).await;
        assert_eq!(fixture.calls("unbanChatMember").len(), usize::from(banned));
        let conn = Connection::open(&path).unwrap();
        let undo = conn
            .query_one(
                "SELECT b.undone_at,s.created_at FROM body_edit_bans b
                 LEFT JOIN body_suspensions s USING(chat_id,fingerprint_id) WHERE b.case_id=?",
                [case.id],
                |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?)),
            )
            .unwrap();
        assert_eq!(undo, (Some(NOW), Some(NOW)), "{mode}, banned={banned}");
    }
}

#[tokio::test]
async fn unban_suspends_all_body_bans_even_with_a_newer_case_or_a_pruned_case() {
    for pruned in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unban-body.db");
        let fixture = Fixture::open_at("confirmed", true, &[], &path).await;
        seed_template(&fixture).await;
        sleeper(&fixture, 101, SENDER).await;
        let body_case = fixture.assert_unguarded_ban(101).await;
        let conn = Connection::open(&path).unwrap();
        if pruned {
            conn.execute(
                "UPDATE cases SET created_at=? WHERE id=?",
                rusqlite::params![NOW - 31 * 86400, body_case.id],
            )
            .unwrap();
            fixture.db.prune(NOW).await.unwrap();
            assert!(fixture.db.latest_ban_case(CHAT, SENDER).await.unwrap().is_none());
        } else {
            let later = zeta_gate::db::moderation::Case {
                message_id: 104,
                created_at: NOW + 1,
                decided_at: Some(NOW + 1),
                reasons: Vec::new(),
                ..body_case.clone()
            };
            let later_id = fixture.db.create_case(&later).await.unwrap();
            assert_eq!(
                fixture.db.latest_ban_case(CHAT, SENDER).await.unwrap().unwrap().id,
                later_id
            );
            // Simulate another recorded body ban for this user, independently of the latest case.
            conn.execute(
                "INSERT INTO body_edit_bans(case_id,chat_id,user_id,fingerprint_id,created_at)
                 SELECT ?1,chat_id,user_id,fingerprint_id,created_at FROM body_edit_bans WHERE case_id=?2",
                rusqlite::params![later_id + 1, body_case.id],
            )
            .unwrap();
        }
        fixture.clock.advance(Duration::from_secs(6));
        fixture.dispatch("message", message(102, ADMIN, "/unban 50")).await;
        assert_eq!(fixture.calls("unbanChatMember")[0]["user_id"], SENDER);
        let (rows, undone) = conn
            .query_one(
                "SELECT COUNT(*),COUNT(undone_at) FROM body_edit_bans WHERE chat_id=? AND user_id=?",
                [CHAT, SENDER],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap();
        let expected = if pruned { 1 } else { 2 };
        assert_eq!((rows, undone), (expected, expected));
        sleeper(&fixture, 103, SENDER + 1).await;
        assert_body_review(&fixture, 103).await;
        assert_eq!(fixture.calls("banChatMember").len(), 1);
    }
}

#[tokio::test]
async fn two_native_admin_bans_confirm_body_by_quorum_and_keep_fresh_post_scoring() {
    let fixture = Fixture::open("shadow", true).await;
    let second_admin = 111;
    fixture.api.admins.lock().unwrap().insert(second_admin);
    let text = "出售 AWS Claude OAI 大額官key，各類 AI 產品，大額可跑付，歡迎長期合作，提供批發與快速交付";
    let prepared = spam::prepare(&Authored {
        text: text.into(),
        ..Authored::default()
    });
    assert!(prepared.destinations.is_empty());
    for (index, actor) in [ADMIN, second_admin].into_iter().enumerate() {
        let sender = 81 + index as i64;
        fixture
            .dispatch("message", message(100 + index as i64, sender, text))
            .await;
        fixture
            .dispatch(
                "chat_member",
                json!({
                    "chat":group(CHAT), "from":user(actor), "date":NOW,
                    "old_chat_member":{"status":"member","user":user(sender)},
                    "new_chat_member":{"status":"kicked","user":user(sender)},
                }),
            )
            .await;
        let snapshot = fixture
            .db
            .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
            .await
            .unwrap();
        assert_eq!(snapshot.fingerprints.len(), 1);
        assert_eq!(snapshot.fingerprints[0].confirmed, index == 1);
        assert_eq!(snapshot.confirmed_body_fingerprints.len(), index);
    }

    let mut snapshot = fixture
        .db
        .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
        .await
        .unwrap();
    snapshot.confirmed_body_fingerprints.clear();
    let baseline = spam::analyze(
        &prepared,
        None,
        &snapshot,
        &spam::Context {
            tenure: spam::Tenure::New,
            edit_age_secs: None,
            account_scan_hit: false,
        },
    );
    assert_eq!(baseline.campaign, spam::CampaignEvidence::Confirmed);
    assert!(baseline.reasons.iter().any(|r| r.code == "fp_confirmed"));
    let fresh = Message::from_raw(message(102, 83, text));
    let observed = fixture
        .moderation
        .observe(&fresh, "fixture_gate_bot", NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.case.score, baseline.score);
    assert_eq!(observed.case.reasons, baseline.reasons);
    assert_eq!(
        observed.action,
        zeta_gate::moderation::decide(&baseline, spam::Tenure::New, false)
    );
}
