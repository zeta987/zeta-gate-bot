use super::*;

const POST: i64 = 501;
const SALES: &str = "出售GPT成品号，质保，私聊 https://sales.example.test/fixture";

async fn setup(mode: &str) -> Fixture {
    Fixture::open_with(mode, true, &[("LEARNER_MODE", "off")]).await
}

async fn transition(fixture: &Fixture, actor: i64, old: (&str, bool), new: (&str, bool), delay: i64) {
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat": group(CHAT), "from": user(actor), "date": NOW + delay,
                "old_chat_member": {"status": old.0, "is_member": old.1, "user": user(SENDER)},
                "new_chat_member": {"status": new.0, "is_member": new.1, "user": user(SENDER)},
                "via_join_request": true,
            }),
        )
        .await;
}

async fn leave(fixture: &Fixture, delay: i64) {
    transition(fixture, SENDER, ("member", true), ("left", false), delay).await;
}

async fn joined(fixture: &Fixture, delay: i64) {
    transition(fixture, SENDER, ("left", false), ("member", true), delay).await;
}

async fn post(fixture: &Fixture, body: &str) {
    fixture.dispatch("message", message(POST, SENDER, body)).await;
}

fn edit(body: &str) -> Value {
    let mut update = message(POST, SENDER, body);
    update["edit_date"] = json!(NOW + 6);
    update
}

fn assert_no_ban(fixture: &Fixture) {
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.calls("deleteMessages").is_empty());
}

async fn assert_single_ban(fixture: &Fixture, delay: i64) -> zeta_gate::db::moderation::Case {
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert_eq!(fixture.calls("banChatMember")[0]["user_id"], SENDER);
    let purge = fixture.calls("deleteMessages");
    assert_eq!(purge.len(), 1);
    assert_eq!(purge[0]["message_ids"], json!([POST]));
    let audit: Vec<_> = ["sendMessage", "sendRichMessage", "editMessageText"]
        .into_iter()
        .flat_map(|method| fixture.calls(method))
        .filter(|call| {
            [&call["text"], &call["rich_message"]["markdown"]]
                .iter()
                .any(|field| field.as_str().is_some_and(|s| s.contains("廣告來源已封鎖")))
        })
        .collect();
    assert_eq!(audit.len(), 1);
    let case = fixture.case_for(&Fixture::callback_data(&audit[0], ":undo")).await;
    assert_eq!((case.action.as_str(), case.state.as_str()), ("ban", "banned"));
    let body = if audit[0]["chat_id"] == CHAT {
        assert!(audit[0].get("rich_message").is_none());
        audit[0]["text"].as_str().unwrap()
    } else {
        assert_eq!(audit[0]["chat_id"], CARD_CHAT);
        rich_markdown(&audit[0])
    };
    assert!(body.contains("發文後 10 秒內自行退群"));
    let evidence = format!("left {delay} s after posting");
    assert!(body.contains(&evidence));
    assert!(
        case.reasons
            .iter()
            .any(|reason| reason.code == "post_and_leave" && reason.evidence == evidence)
    );
    case
}

#[tokio::test]
async fn departure_refresh_uses_the_originating_group_and_checked_member() {
    let fixture = setup("confirmed").await;
    post(&fixture, SALES).await;
    fixture.api.left.lock().unwrap().insert(SENDER);
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":{"id":CHAT,"type":"supergroup","title":"Example Group"},
                "from":user(SENDER),"date":NOW + 1,
                "old_chat_member":{"status":"member","user":user(SENDER)},
                "new_chat_member":{"status":"left","user":user(SENDER)}
            }),
        )
        .await;
    let case = assert_single_ban(&fixture, 1).await;
    assert_eq!(fixture.calls("sendRichMessage").len(), 1);
    let edits = fixture.calls("editMessageText");
    assert_eq!(edits.len(), 1);
    let audit = edits.last().unwrap();
    assert_eq!(audit["chat_id"], CARD_CHAT);
    assert_eq!(audit["message_id"], case.card_message_id.unwrap());
    let text = rich_markdown(audit);
    assert!(text.contains(&format!(
        "群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Example Group</a> <code>{CHAT}</code>"
    )));
    assert!(text.contains(&format!(
        "對象 <a href=\"tg://user?id={SENDER}\">Test</a> <code>{SENDER}</code>"
    )));
    assert!(fixture.calls("getChat").is_empty());
}

#[tokio::test]
async fn departure_refresh_only_changes_format_on_rejection_and_never_resends_after_timeout() {
    for (code, description, attempts) in [(400, "can't parse rich message", 2), (0, "timed out", 1)] {
        let fixture = setup("confirmed").await;
        post(&fixture, SALES).await;
        let action = Fixture::callback_data(&fixture.card(), ":confirm");
        let original = fixture.case_for(&action).await;
        fixture
            .api
            .wire
            .push_result("editMessageText", Err(TgError::new(code, description)));
        fixture.api.left.lock().unwrap().insert(SENDER);
        leave(&fixture, 1).await;
        let edits = fixture.calls("editMessageText");
        assert_eq!(edits.len(), attempts);
        assert!(rich_markdown(&edits[0]).contains("廣告來源已封鎖"));
        for edit in &edits {
            assert_eq!(edit["chat_id"], CARD_CHAT);
            assert_eq!(edit["message_id"], original.card_message_id.unwrap());
        }
        if attempts == 2 {
            assert_eq!(edits[1]["parse_mode"], "HTML");
            assert!(edits[1]["text"].as_str().unwrap().contains("廣告來源已封鎖"));
            assert_eq!(edits[1]["reply_markup"], edits[0]["reply_markup"]);
        }
        assert_eq!(fixture.calls("sendRichMessage").len(), 1);
        assert!(
            fixture
                .calls("sendMessage")
                .iter()
                .all(|body| body["chat_id"] != CARD_CHAT)
        );
        assert_eq!(fixture.calls("banChatMember").len(), 1);
        assert_eq!(fixture.case_for(&action).await.state, "banned");
    }
}

#[tokio::test]
async fn harmless_first_post_bans_once_in_either_order_even_with_later_sales_edit() {
    for leave_first in [true, false] {
        for sales_edit in [false, true] {
            let fixture = setup("confirmed").await;
            // A join in the same second as the post must not block the rule.
            joined(&fixture, 0).await;
            if leave_first {
                fixture.api.left.lock().unwrap().insert(SENDER);
                leave(&fixture, 1).await;
            }
            post(&fixture, "Hi there").await;
            if !leave_first {
                assert_no_ban(&fixture);
                fixture.api.left.lock().unwrap().insert(SENDER);
                leave(&fixture, 1).await;
            }
            let case = assert_single_ban(&fixture, 1).await;
            assert!(case.score < 4.0);
            let calls_before_edit = fixture.api.wire.calls().len();
            if sales_edit {
                fixture.clock.advance(Duration::from_secs(6));
                fixture.dispatch("edited_message", edit(SALES)).await;
                assert_eq!(fixture.api.wire.calls().len(), calls_before_edit);
                assert_eq!(
                    fixture.db.latest_revision(CHAT, POST).await.unwrap().unwrap().revision,
                    1
                );
                assert!(fixture.db.get_case(case.id + 1).await.unwrap().is_none());
            }
        }
    }
}

#[tokio::test]
async fn first_observed_update_can_be_an_edit_at_the_ten_second_boundary() {
    let fixture = setup("confirmed").await;
    fixture.clock.advance(Duration::from_secs(10));
    fixture.api.left.lock().unwrap().insert(SENDER);
    leave(&fixture, 10).await;
    fixture.dispatch("edited_message", edit(SALES)).await;
    assert_single_ban(&fixture, 10).await;
}

#[tokio::test]
async fn concurrent_post_and_duplicate_departure_produce_one_ban() {
    let fixture = setup("confirmed").await;
    fixture.api.banned.lock().unwrap().insert(SENDER);
    tokio::join!(post(&fixture, "Hi there"), leave(&fixture, 1), leave(&fixture, 1));
    let case = assert_single_ban(&fixture, 1).await;
    assert!(fixture.db.get_case(case.id + 1).await.unwrap().is_none());
}

#[tokio::test]
async fn post_leave_ban_has_an_undo_audit_card_without_an_admin_chat() {
    let fixture = Fixture::open_with("confirmed", false, &[("LEARNER_MODE", "off")]).await;
    fixture.api.left.lock().unwrap().insert(SENDER);
    post(&fixture, "Hi there").await;
    leave(&fixture, 1).await;
    let case = assert_single_ban(&fixture, 1).await;
    assert_eq!(case.card_chat_id, Some(CHAT));
    assert!(fixture.calls("sendRichMessage").is_empty());
}

#[tokio::test]
async fn automatic_post_leave_learning_uses_the_banned_revision_score() {
    for leave_first in [true, false] {
        for (body, should_learn) in [
            (
                "Hi there, the forecast is sunny today https://sales.example.test/fixture",
                false,
            ),
            (SALES, true),
        ] {
            let fixture = setup("confirmed").await;
            if leave_first {
                fixture.api.left.lock().unwrap().insert(SENDER);
                leave(&fixture, 1).await;
            }
            post(&fixture, body).await;
            if !leave_first {
                fixture.api.left.lock().unwrap().insert(SENDER);
                leave(&fixture, 1).await;
            }
            let case = assert_single_ban(&fixture, 1).await;
            let revision = fixture.db.case_revision(&case).await.unwrap().unwrap();
            assert_eq!(revision.score >= 4.0, should_learn);
            let prepared = spam::prepare(&Authored {
                text: body.into(),
                ..Authored::default()
            });
            let registry = fixture
                .db
                .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
                .await
                .unwrap();
            assert_eq!(registry.fingerprints.is_empty(), !should_learn);
            assert!(registry.confirmed_destinations.is_empty());
        }
    }
}

#[tokio::test]
async fn only_a_voluntary_member_to_left_transition_in_the_window_qualifies() {
    for (actor, old, new, delay) in [
        (SENDER, ("member", true), ("left", false), 11),
        (SENDER, ("member", true), ("left", false), -1),
        (ADMIN, ("member", true), ("kicked", false), 1),
        (ADMIN, ("member", true), ("left", false), 1),
        (BOT, ("member", true), ("kicked", false), 1),
        (BOT, ("member", true), ("restricted", false), 1),
        (SENDER, ("restricted", true), ("restricted", false), 1),
        (SENDER, ("administrator", true), ("left", false), 1),
    ] {
        let fixture = setup("confirmed").await;
        post(&fixture, "Hi there").await;
        fixture.api.left.lock().unwrap().insert(SENDER);
        transition(&fixture, actor, old, new, delay).await;
        assert_no_ban(&fixture);
    }
}

#[tokio::test]
async fn intervening_join_blocks_both_delivery_orders() {
    for leave_first in [true, false] {
        let fixture = setup("confirmed").await;
        joined(&fixture, 3).await;
        fixture.api.left.lock().unwrap().insert(SENDER);
        if leave_first {
            leave(&fixture, 3).await;
            // A later join must not erase the one at the departure timestamp.
            joined(&fixture, 8).await;
        }
        post(&fixture, "Hi there").await;
        if !leave_first {
            leave(&fixture, 3).await;
        }
        assert_no_ban(&fixture);
    }
}

#[tokio::test]
async fn later_departure_does_not_reuse_an_earlier_departure_after_rejoin() {
    let fixture = setup("confirmed").await;
    post(&fixture, "Hi there").await;
    leave(&fixture, 1).await; // Telegram still reports member.
    joined(&fixture, 2).await;
    fixture.api.left.lock().unwrap().insert(SENDER);
    leave(&fixture, 11).await;
    assert_no_ban(&fixture);
}

#[tokio::test]
async fn departure_skips_member_lookup_after_two_plain_messages() {
    let fixture = setup("confirmed").await;
    fixture.dispatch("message", message(POST - 1, SENDER, "Hello")).await;
    post(&fixture, "Hi there").await;
    let lookups = fixture.calls("getChatMember").len();

    fixture.api.left.lock().unwrap().insert(SENDER);
    leave(&fixture, 1).await;

    assert_eq!(fixture.calls("getChatMember").len(), lookups);
    assert_no_ban(&fixture);
}

#[tokio::test]
async fn message_with_history_only_runs_the_ordinary_moderation_member_lookup() {
    let fixture = setup("enforce").await;
    fixture.dispatch("message", message(POST - 1, SENDER, "Hello")).await;
    // The first post is outside the departure window, and the in-window post is delivered late.
    fixture.clock.advance(Duration::from_secs(16));
    fixture.api.left.lock().unwrap().insert(SENDER);
    leave(&fixture, 16).await;
    let lookups = fixture.calls("getChatMember").len();

    let mut delayed = message(POST, SENDER, OFFER);
    delayed["date"] = json!(NOW + 15);
    fixture.dispatch("message", delayed).await;

    assert_eq!(
        fixture.calls("getChatMember")[lookups..],
        [json!({"chat_id": CHAT, "user_id": SENDER})]
    );
    let case = fixture
        .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
        .await;
    assert_eq!((case.action.as_str(), case.state.as_str()), ("delete_mute", "open"));
    assert_eq!(fixture.calls("deleteMessage")[0]["message_id"], POST);
    assert_no_ban(&fixture);
}

#[tokio::test]
async fn only_young_senders_with_first_message_proof_qualify() {
    for history in [
        "message",
        "case",
        "established",
        "old",
        "approved",
        "credits",
        "first_seen",
    ] {
        let fixture = setup("confirmed").await;
        match history {
            "message" => fixture.dispatch("message", message(POST - 1, SENDER, "Hello")).await,
            "case" => {
                let earlier = Message::from_raw(message(POST - 1, SENDER, SALES));
                assert!(
                    fixture
                        .moderation
                        .observe(&earlier, "fixture_gate_bot", NOW)
                        .await
                        .unwrap()
                        .is_some()
                );
            }
            "established" => joined(&fixture, -8 * 86_400).await,
            "old" => fixture.db.observe_member(CHAT, SENDER, NOW - 8 * 86_400).await.unwrap(),
            "approved" => fixture.db.approve_member(CHAT, SENDER).await.unwrap(),
            "credits" => {
                for at in [NOW - 600, NOW] {
                    assert!(fixture.db.credit_clean_message(CHAT, SENDER, at).await.unwrap());
                }
            }
            "first_seen" => fixture.db.observe_member(CHAT, SENDER, NOW - 121).await.unwrap(),
            _ => unreachable!(),
        }
        post(&fixture, "Hi there").await;
        fixture.api.left.lock().unwrap().insert(SENDER);
        leave(&fixture, 1).await;
        assert!(fixture.calls("banChatMember").is_empty(), "{history}");
    }
}

#[tokio::test]
async fn sender_chat_is_ineligible() {
    let fixture = setup("confirmed").await;
    let mut sent_as_channel = message(POST, SENDER, "Hi there");
    sent_as_channel["sender_chat"] = json!({"id": CHANNEL, "type": "channel"});
    fixture.dispatch("message", sent_as_channel).await;
    fixture.api.left.lock().unwrap().insert(SENDER);
    leave(&fixture, 1).await;
    assert_no_ban(&fixture);
    assert!(fixture.calls("banChatSenderChat").is_empty());
}

#[tokio::test]
async fn shadow_records_the_behaviour_without_enforcement() {
    for leave_first in [true, false] {
        let fixture = setup("shadow").await;
        fixture.api.left.lock().unwrap().insert(SENDER);
        if leave_first {
            leave(&fixture, 1).await;
        }
        post(&fixture, "Hi there").await;
        if !leave_first {
            leave(&fixture, 1).await;
        }
        let case = fixture.db.get_case(1).await.unwrap().unwrap();
        assert_eq!((case.action.as_str(), case.state.as_str()), ("ban", "open"));
        assert!(case.reasons.iter().any(|reason| reason.code == "post_and_leave"));
        assert!(fixture.calls("sendMessage").is_empty());
        assert!(fixture.calls("sendRichMessage").is_empty());
        assert!(fixture.calls("editMessageText").is_empty());
        assert_no_ban(&fixture);
    }
}

#[tokio::test]
async fn shadow_promotion_records_the_reason_without_updating_the_review_card() {
    let fixture = setup("shadow").await;
    post(&fixture, SALES).await;
    let data = Fixture::callback_data(&fixture.card(), ":confirm");
    assert_eq!(fixture.calls("sendRichMessage").len(), 1);
    fixture.api.left.lock().unwrap().insert(SENDER);
    leave(&fixture, 1).await;
    let case = fixture.case_for(&data).await;
    assert_eq!((case.action.as_str(), case.state.as_str()), ("ban", "open"));
    assert!(case.reasons.iter().any(|reason| reason.code == "post_and_leave"));
    assert_eq!(fixture.calls("sendRichMessage").len(), 1);
    assert!(fixture.calls("sendMessage").is_empty());
    assert!(fixture.calls("editMessageText").is_empty());
    assert_no_ban(&fixture);
}

#[tokio::test]
async fn membership_preflight_failure_preserves_existing_review() {
    for api_error in [false, true] {
        let fixture = setup("confirmed").await;
        post(&fixture, SALES).await;
        let original = fixture
            .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
            .await;
        if api_error {
            fixture.api.wire.push_result(
                "getChatMember",
                Err(TgError {
                    code: 503,
                    description: "fixture error".into(),
                    retry_after: None,
                    migrate_to_chat_id: None,
                }),
            );
        }
        leave(&fixture, 1).await;
        assert_no_ban(&fixture);
        let current = fixture.db.get_case(original.id).await.unwrap().unwrap();
        assert_eq!(
            (current.action, current.state, current.decided_by),
            (original.action, original.state, None)
        );
        assert_eq!(current.reasons, original.reasons);
        assert!(fixture.calls("editMessageText").is_empty());
    }
}

#[tokio::test]
async fn human_decision_blocks_promotion() {
    let fixture = setup("confirmed").await;
    post(&fixture, SALES).await;
    let data = Fixture::callback_data(&fixture.card(), ":legit");
    fixture
        .dispatch(
            "callback_query",
            callback(&data, ADMIN, CARD_CHAT, fixture.last_sent_id()),
        )
        .await;
    let decided = fixture.case_for(&data).await;
    assert_eq!(decided.state, "legit");
    fixture.api.left.lock().unwrap().insert(SENDER);
    leave(&fixture, 1).await;
    assert_no_ban(&fixture);
    assert_eq!(fixture.case_for(&data).await.state, "legit");
}

#[tokio::test]
async fn departure_cannot_promote_a_superseded_case() {
    let fixture = setup("confirmed").await;
    post(&fixture, SALES).await;
    let data = Fixture::callback_data(&fixture.card(), ":confirm");
    fixture.clock.advance(Duration::from_secs(6));
    fixture.dispatch("edited_message", edit("Hi there")).await;
    let original = fixture.case_for(&data).await;
    let current = fixture.db.latest_revision(CHAT, POST).await.unwrap().unwrap();
    assert!(current.revision > original.revision && current.score < 4.0);
    fixture.api.left.lock().unwrap().insert(SENDER);
    leave(&fixture, 7).await;
    assert_no_ban(&fixture);
    assert_eq!(fixture.case_for(&data).await.action, original.action);
    assert!(fixture.db.get_case(original.id + 1).await.unwrap().is_none());
}

#[tokio::test]
async fn auto_muted_current_case_is_promoted_in_place_after_voluntary_leave() {
    let fixture = setup("enforce").await;
    post(&fixture, OFFER).await;
    let original = fixture
        .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
        .await;
    assert_eq!(original.state, "muted");
    fixture.api.left.lock().unwrap().insert(SENDER);
    transition(&fixture, SENDER, ("restricted", true), ("left", false), 1).await;
    let banned = assert_single_ban(&fixture, 1).await;
    assert_eq!(banned.id, original.id);
    assert_eq!(fixture.calls("restrictChatMember").len(), 1);
}

#[tokio::test]
async fn enforce_keeps_delete_mute_after_leave_and_rejoin() {
    for delay in [5, 11] {
        let fixture = setup("enforce").await;
        fixture.clock.advance(Duration::from_secs((delay + 2) as u64));
        leave(&fixture, delay).await;
        joined(&fixture, delay + 1).await;
        post(&fixture, OFFER).await;
        let case = fixture
            .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
            .await;
        assert_eq!((case.action.as_str(), case.state.as_str()), ("delete_mute", "muted"));
        assert!(!case.reasons.iter().any(|reason| reason.code == "post_and_leave"));
        assert_eq!(fixture.calls("deleteMessage")[0]["message_id"], POST);
        assert_eq!(fixture.calls("restrictChatMember").len(), 1);
        assert_no_ban(&fixture);
    }
}

#[tokio::test]
async fn join_then_post_does_not_add_a_delete_while_join_holds_the_sender_lock() {
    let fixture = setup("confirmed").await;
    let (paused, entered) = tokio::sync::oneshot::channel();
    let (resume, released) = tokio::sync::oneshot::channel();
    *fixture.api.pause_member_check.lock().unwrap() = Some((paused, released));
    let join = fixture.dispatch(
        "chat_member",
        json!({
            "chat": group(CHAT), "from": user(SENDER + 1), "date": NOW - 1,
            "old_chat_member": {"status": "left", "user": user(SENDER)},
            "new_chat_member": {"status": "member", "user": user(SENDER)},
        }),
    );
    let message = async {
        entered.await.unwrap();
        // The join is paused at the inviter's role check, before the joining marker.
        // This pinned handler reaches the sender lock after indexing and checking the gate.
        let observation = post(&fixture, "Hi there");
        tokio::pin!(observation);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut observation)
                .await
                .is_err()
        );
        let indexed = fixture.db.user_messages(CHAT, SENDER, NOW, 1).await.unwrap();
        resume.send(()).unwrap();
        observation.await;
        assert_eq!(indexed, vec![POST]);
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(join, message);
    })
    .await
    .unwrap();
    assert!(fixture.db.active_session(CHAT, SENDER).await.unwrap().is_some());
    assert!(fixture.calls("deleteMessage").is_empty());
    assert_no_ban(&fixture);
}

#[tokio::test]
async fn ordinary_automatic_ban_learns_before_notice_and_audit_card() {
    let fixture = setup("confirmed").await;
    fixture.seed_confirmed().await;
    let body = format!("{OFFER} https://sales.example.test/ordinary-ban");
    let prepared = spam::prepare(&Authored {
        text: body.clone(),
        ..Authored::default()
    });
    let (paused, entered) = tokio::sync::oneshot::channel();
    let (resume, released) = tokio::sync::oneshot::channel();
    *fixture.api.pause_send.lock().unwrap() = Some((paused, released));
    let check_order = async {
        entered.await.unwrap();
        let registry = fixture
            .db
            .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
            .await
            .unwrap();
        let card_already_sent =
            !fixture.calls("sendMessage").is_empty() || !fixture.calls("sendRichMessage").is_empty();
        resume.send(()).unwrap();
        assert!(!card_already_sent);
        assert!(
            registry
                .provisional_destinations
                .contains("sales.example.test/ordinary-ban")
        );
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(post(&fixture, &body), check_order);
    })
    .await
    .unwrap();
    let case = fixture.assert_unguarded_ban(POST).await;
    assert!(!case.reasons.iter().any(|reason| reason.code == "post_and_leave"));
}

#[tokio::test]
async fn opens_v4_database_with_unrelated_candidate_table() {
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = directory.path().join("fixture.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "PRAGMA user_version=4; CREATE TABLE post_leave_candidates (case_id INTEGER PRIMARY KEY);
                        INSERT INTO post_leave_candidates VALUES (1);",
    )
    .unwrap();
    let fixture = Fixture::open_at("confirmed", true, &[("LEARNER_MODE", "off")], &path).await;
    post(&fixture, "Hi there").await;
    fixture.api.left.lock().unwrap().insert(SENDER);
    leave(&fixture, 1).await;
    assert_single_ban(&fixture, 1).await;
    assert_eq!(
        conn.query_row("SELECT case_id FROM post_leave_candidates", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn permission_write_failure_precedes_legacy_record_leave() {
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = directory.path().join("fixture.db");
    let fixture = Fixture::open_at("confirmed", true, &[("LEARNER_MODE", "off")], &path).await;
    joined(&fixture, 0).await;
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute("DROP TABLE permission_actions", []).unwrap();
    transition(&fixture, ADMIN, ("member", true), ("left", false), 1).await;
    let member = fixture.db.get_member(CHAT, SENDER).await.unwrap().unwrap();
    assert_eq!(member.source.as_deref(), Some("join"));
}
