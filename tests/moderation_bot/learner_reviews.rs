use rusqlite::{Connection, params};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeta_gate::clock::Clock;

use super::learner::ENABLED;
use super::*;

const TERM: &str = "星際限定補給";
const SECOND_TERM: &str = "霓虹批次兌付";
const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;

async fn setup(mode: &str, extra: &[(&str, &str)]) -> (tempfile::TempDir, Fixture, Connection) {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let file = dir.path().join("reviews.db");
    let options: Vec<_> = ENABLED.into_iter().chain(extra.iter().copied()).collect();
    let fixture = Fixture::open_at(mode, true, &options, &file).await;
    let db = Connection::open(&file).unwrap();
    (dir, fixture, db)
}

fn rule(db: &Connection, term: &str, state: &str) {
    db.execute(
        "INSERT INTO learner_rules(pattern,category,state,created_at,shadow_until)
         VALUES(?,'sell',?,?,?)",
        params![
            json!({"kind":"term","term":spam::learned::canonical(term)}).to_string(),
            state,
            NOW,
            NOW + 72 * 3600
        ],
    )
    .unwrap();
    db.execute("UPDATE learner_state SET generation=generation+1 WHERE id=1", [])
        .unwrap();
}

fn number(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn review_card_id(db: &Connection) -> i64 {
    number(
        db,
        "SELECT card_message_id FROM learner_reviews ORDER BY id DESC LIMIT 1",
    )
}

fn learner_cards(f: &Fixture, method: &str) -> Vec<Value> {
    f.calls(method)
        .into_iter()
        .filter(|body| {
            body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                .as_str()
                .is_some_and(|data| data.starts_with("lv:"))
        })
        .collect()
}

async fn prior_status_evidence() -> (tempfile::TempDir, Fixture, Connection) {
    let (dir, f, db) = setup("enforce", &[("SHARED_CONFIRMATION_GROUPS", "-100123,-100456")]).await;
    let peer = -100456;
    f.api.chat_admins.lock().unwrap().insert((peer, ADMIN));
    f.api.wire.push_result(
        "getChat",
        Ok(json!({
            "id":SENDER,"type":"private","emoji_status_custom_emoji_id":"123"
        })),
    );
    f.dispatch(
        "chat_member",
        json!({
            "chat":group(peer), "from":user(ADMIN), "date":NOW,
            "old_chat_member":{"status":"member","user":user(SENDER)},
            "new_chat_member":{"status":"left","user":user(SENDER)}
        }),
    )
    .await;
    assert_eq!(number(&db, "SELECT count(rule_id) FROM status_evidence"), 1);
    (dir, f, db)
}

#[tokio::test]
async fn only_successful_human_gate_releases_retract_status_evidence_at_decision_time() {
    for action in ["native", "button", "automatic"] {
        let (_dir, f, db) = prior_status_evidence().await;
        f.dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT), "from":user(SENDER), "date":NOW,
                "old_chat_member":{"status":"left","user":user(SENDER)},
                "new_chat_member":{"status":"member","user":user(SENDER)}
            }),
        )
        .await;
        let gate = f.db.active_session(CHAT, SENDER).await.unwrap().unwrap();
        f.clock.advance(Duration::from_secs(30));
        match action {
            "native" => {
                f.dispatch(
                    "chat_member",
                    json!({
                        "chat":group(CHAT), "from":user(ADMIN), "date":NOW+2,
                        "old_chat_member":{"status":"restricted","is_member":true,"user":user(SENDER)},
                        "new_chat_member":{"status":"member","user":user(SENDER)}
                    }),
                )
                .await;
            }
            "button" => {
                let data = format!("g:p:{}", gate.sid);
                let prompt = gate.prompt_message_id.unwrap();
                f.dispatch("callback_query", callback(&data, SENDER, CHAT, prompt))
                    .await;
                assert_eq!(number(&db, "SELECT count(rule_id) FROM status_evidence"), 1);
                f.dispatch("callback_query", callback(&data, ADMIN, CHAT, prompt)).await;
            }
            _ => assert!(f.verifier.finalize_pass(&gate, None, None).await.unwrap()),
        }
        assert_eq!(
            f.db.get_session(&gate.sid).await.unwrap().unwrap().status,
            "passed",
            "{action}"
        );
        if action == "automatic" {
            assert_eq!(number(&db, "SELECT count(rule_id) FROM status_evidence"), 1);
        } else {
            assert_eq!(
                number(&db, "SELECT at FROM status_evidence WHERE rule_id IS NULL"),
                NOW + if action == "native" { 2 } else { 30 }
            );
        }
    }
}

#[tokio::test]
async fn learner_not_ad_retracts_status_evidence_only_on_a_successful_claim() {
    let (_dir, f, db) = prior_status_evidence().await;
    rule(&db, TERM, "active");
    f.dispatch("message", message(199, SENDER, TERM)).await;
    let action = Fixture::callback_data(&learner_cards(&f, "sendMessage")[0], ":n");
    let sent = review_card_id(&db);
    f.dispatch("callback_query", callback(&action, SENDER, CARD_CHAT, sent))
        .await;
    assert_eq!(number(&db, "SELECT count(rule_id) FROM status_evidence"), 1);
    f.clock.advance(Duration::from_secs(10));
    f.dispatch("callback_query", callback(&action, ADMIN, CARD_CHAT, sent))
        .await;
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_reviews WHERE state='not_ad'"),
        1
    );
    f.clock.advance(Duration::from_secs(10));
    f.dispatch("callback_query", callback(&action, ADMIN, CARD_CHAT, sent))
        .await;
    assert_eq!(
        number(&db, "SELECT at FROM status_evidence WHERE rule_id IS NULL"),
        NOW + 10
    );
}

#[tokio::test]
async fn learner_review_names_are_display_only_on_send_and_resolution() {
    let (_dir, f, db) = setup("enforce", &[]).await;
    rule(&db, TERM, "active");
    let mut raw = message(199, SENDER, TERM);
    raw["chat"]["title"] = json!("Example Group 📚");
    raw["chat"]["username"] = json!("example_group");
    raw["from"]["first_name"] = json!("Example Member");
    f.dispatch("message", raw).await;

    let check = |card: &Value, url: &str| {
        let text = card["text"].as_str().unwrap();
        assert!(card.get("parse_mode").is_none());
        assert_eq!(
            card["entities"],
            json!([{
                "type":"text_link",
                "offset":"學習規則審查\n群組 ".encode_utf16().count(),
                "length":"Example Group 📚".encode_utf16().count(),
                "url":url
            }])
        );
        let header = format!(
            "學習規則審查\n群組 Example Group 📚（{CHAT}）\n對象 Example Member（{SENDER}）\n訊息 199\n\n訊息\n"
        );
        assert!(text.starts_with(&header) && text.contains(TERM), "{text}");
        let (rendered, snapshot): (String, String) = db
            .query_row(
                "SELECT rendered,revision_data FROM learner_reviews WHERE message_id=199",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(rendered.contains(&format!("群組 {CHAT}　訊息 199\n對象 {SENDER}")));
        for stored in [rendered, snapshot] {
            assert!(!stored.contains("Example Group") && !stored.contains("Example Member"));
        }
    };
    let card = &learner_cards(&f, "sendMessage")[0];
    check(card, "https://t.me/example_group");
    let sent = review_card_id(&db);
    // Callback delivery has no source message and must use the same chat's records.
    f.db.note_chat(CHAT, "Example Group 📚", NOW).await.unwrap();
    let action = Fixture::callback_data(card, ":n");
    f.dispatch("callback_query", callback(&action, ADMIN, CARD_CHAT, sent))
        .await;
    let edit = f
        .calls("editMessageText")
        .into_iter()
        .find(|body| body["message_id"] == sent)
        .unwrap();
    check(&edit, &format!("https://web.telegram.org/k/#{CHAT}"));
    assert!(edit["text"].as_str().unwrap().contains("已標記為非廣告"));
    assert_eq!(edit["reply_markup"]["inline_keyboard"], json!([]));
}

#[tokio::test]
async fn learner_review_confirms_once_with_captured_revision() {
    let (_dir, f, db) = setup("enforce", &[]).await;
    rule(&db, TERM, "active");
    let text = format!("{TERM}，我把今天開會整理好的研究資料留在桌上供同事查閱。");
    let mut raw = message(200, SENDER, &text);
    raw["date"] = json!(NOW - 30);
    f.dispatch("message", raw).await;
    assert_eq!(number(&db, "SELECT count(*) FROM learner_hits WHERE active=1"), 1);
    let cards = learner_cards(&f, "sendMessage");
    assert_eq!(cards.len(), 1);
    assert!(cards[0]["parse_mode"].is_null());
    assert_eq!(number(&db, "SELECT count(*) FROM cases"), 0);
    let action = Fixture::callback_data(&cards[0], ":c");
    let sent = review_card_id(&db);
    let elapsed = 48 * HOUR - 5;
    f.clock.advance(Duration::from_secs(elapsed));
    f.db.prune(NOW + elapsed as i64).await.unwrap();
    assert!(f.db.latest_revision(CHAT, 200).await.unwrap().is_none());
    let press = || f.dispatch("callback_query", callback(&action, ADMIN, CARD_CHAT, sent));
    tokio::join!(press(), press());
    assert_eq!(f.calls("banChatMember").len(), 1);
    assert_eq!(f.calls("deleteMessages")[0]["message_ids"], json!([200]));
    assert_eq!(f.calls("answerCallbackQuery").len(), 2);
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM cases WHERE state='confirmed' AND reasons->0->>'code'='learned_rule'"
        ),
        1
    );
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM case_revisions WHERE revision_data->>'excerpt' LIKE '星際限定補給%'"
        ),
        1
    );
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM labels WHERE kind='fingerprint' AND admin_actor=1 AND actor_id=7 AND state='confirmed'"
        ),
        1
    );
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM labels WHERE kind='body_fingerprint' AND admin_actor=1 AND actor_id=7 AND state='confirmed'"
        ),
        1
    );
    assert_eq!(number(&db, "SELECT count(*) FROM learner_examples WHERE label=1"), 1);
    assert_eq!(number(&db, "SELECT count(*) FROM learner_hits WHERE outcome=1"), 1);
}

#[tokio::test]
async fn learner_review_concurrent_cards_for_one_sender_ban_once_and_finish_both() {
    let (_dir, f, db) = setup("enforce", &[]).await;
    rule(&db, TERM, "active");
    f.dispatch("message", message(201, SENDER, TERM)).await;
    let first = review_card_id(&db);
    f.dispatch("message", message(202, SENDER, TERM)).await;
    let second = review_card_id(&db);
    let cards = learner_cards(&f, "sendMessage");
    assert_eq!(cards.len(), 2);
    let press = |index: usize, id| {
        f.dispatch(
            "callback_query",
            callback(&Fixture::callback_data(&cards[index], ":c"), ADMIN, CARD_CHAT, id),
        )
    };
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *f.api.pause_ban.lock().unwrap() = Some((entered_tx, release_rx));
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(press(0, first), async {
            entered_rx.await.unwrap();
            press(1, second).await;
            release_tx.send(()).unwrap();
        });
    })
    .await
    .expect("the second callback should finish while the first ban is paused");

    assert_eq!(f.calls("banChatMember").len(), 1);
    assert_eq!(number(&db, "SELECT count(*) FROM cases WHERE state='confirmed'"), 1);
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_reviews WHERE state='confirmed'"),
        2
    );
    assert_eq!(f.calls("answerCallbackQuery")[0]["text"], "此審查已處理。");
    let edits = f.calls("editMessageText");
    assert_eq!(edits.len(), 2);
    for (edit, id) in edits.iter().zip([first, second]) {
        assert_eq!(edit["message_id"], id);
        assert_eq!(edit["reply_markup"]["inline_keyboard"], json!([]));
    }
}

#[tokio::test]
async fn learner_promotion_revalidates_new_and_corpus_negatives_and_flags_trusted_hits() {
    let (_dir, f, db) = setup("enforce", &[]).await;
    rule(&db, TERM, "shadow");
    rule(&db, SECOND_TERM, "shadow");
    rule(&db, "手機驗證", "shadow");
    f.db.approve_member(CHAT, SENDER).await.unwrap();
    f.db.record_join(CHAT, SENDER + 1, NOW - 31 * DAY as i64, "fixture", None, "Veteran")
        .await
        .unwrap();
    for (id, sender) in [(201, SENDER), (202, SENDER + 1), (203, SENDER)] {
        f.dispatch("message", message(id, sender, TERM)).await;
    }
    assert_eq!(number(&db, "SELECT count(*) FROM learner_hits WHERE trusted=1"), 3);
    let negative = spam::learned::canonical(SECOND_TERM);
    db.execute(
        "INSERT INTO learner_examples(chat_id,user_id,message_id,source,label,created_at,text)
                VALUES(?,?,?,?, -1,?,?)",
        params![CHAT, SENDER + 2, 204, "case", NOW + 48 * HOUR as i64, negative],
    )
    .unwrap();
    f.db.prune(NOW + 72 * HOUR as i64).await.unwrap();
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_rules WHERE state='suspended'"),
        2
    );
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM learner_rules WHERE state='shadow' AND shadow_blocked=1"
        ),
        1
    );
    assert!(learner_cards(&f, "sendMessage").is_empty());
}

#[tokio::test]
async fn learner_send_releases_sender_lock_and_edits_the_original_card_after_revision_prune() {
    let (_dir, f, db) = setup("enforce", &[]).await;
    rule(&db, TERM, "active");
    *f.api.card_lock_probe.lock().unwrap() = Some(f.verifier.clone());
    let mut raw = message(210, SENDER, &format!("{TERM} @ordinary_user"));
    raw["date"] = json!(NOW - 30);
    f.dispatch("message", raw.clone()).await;
    let original = learner_cards(&f, "sendMessage");
    assert_eq!(original.len(), 1);
    assert!(original[0]["text"].as_str().unwrap().contains("＠ordinary_user"));
    let card_id = review_card_id(&db);
    let elapsed = 48 * HOUR - 5;
    f.clock.advance(Duration::from_secs(elapsed));
    f.db.prune(NOW + elapsed as i64).await.unwrap();
    assert!(f.db.latest_revision(CHAT, 210).await.unwrap().is_none());
    raw["edit_date"] = json!(NOW + elapsed as i64);
    raw["text"] = json!(format!("{TERM} 更新討論內容"));
    f.dispatch("edited_message", raw).await;
    assert_eq!(learner_cards(&f, "sendMessage").len(), 1);
    let edits = learner_cards(&f, "editMessageText");
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0]["message_id"], card_id);
    assert!(edits[0]["text"].as_str().unwrap().contains("更新討論內容"));
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM learner_reviews WHERE revision=1 AND created_at=1700000000"
        ),
        1
    );
    assert_eq!(number(&db, "SELECT count(*) FROM learner_hits WHERE revision=1"), 2);
}

#[tokio::test]
async fn learner_records_but_does_not_send_when_paused_off_capped_trusted_or_channel() {
    for condition in [
        "paused",
        "learner_off",
        "moderation_off",
        "cap",
        "approved",
        "veteran",
        "channel",
    ] {
        let mode = if condition == "moderation_off" {
            "off"
        } else {
            "enforce"
        };
        let options = match condition {
            "learner_off" => vec![("LEARNER_MODE", "off")],
            "cap" => vec![("LEARNER_CARDS_PER_HOUR", "1")],
            _ => vec![],
        };
        let (_dir, f, db) = setup(mode, &options).await;
        rule(&db, TERM, "active");
        let mut target = message(220, SENDER, TERM);
        let mut calls = 0;
        match condition {
            "paused" => {
                db.execute("UPDATE learner_state SET paused=1,generation=generation+1", [])
                    .unwrap();
            }
            "cap" => {
                f.dispatch("message", message(221, SENDER + 2, TERM)).await;
                calls = 1;
            }
            "approved" => f.db.approve_member(CHAT, SENDER).await.unwrap(),
            "veteran" => {
                f.db.record_join(CHAT, SENDER, NOW - 31 * DAY as i64, "fixture", None, "Veteran")
                    .await
                    .unwrap()
            }
            "channel" => {
                target["sender_chat"] = json!({"id":CHANNEL,"type":"channel"});
            }
            _ => {}
        }
        f.dispatch("message", target).await;
        assert_eq!(learner_cards(&f, "sendMessage").len(), calls, "{condition}");
        assert_eq!(
            number(
                &db,
                "SELECT count(*) FROM learner_hits WHERE message_id=220 AND active=1"
            ),
            1,
            "{condition}"
        );
        assert_eq!(
            number(&db, "SELECT count(*) FROM learner_reviews WHERE message_id=220"),
            0,
            "{condition}"
        );
    }
}

#[tokio::test]
async fn learner_warning_context_and_hits_with_cases_do_not_send_cards() {
    let (_dir, f, db) = setup("enforce", &[]).await;
    f.seed_confirmed().await;
    rule(&db, TERM, "active");
    f.db.record_join(CHAT, SENDER, NOW - 8 * DAY as i64, "fixture", None, "Established")
        .await
        .unwrap();
    let warning = format!("昨天收到陌生人傳來的可疑私訊，大家注意這是詐騙嗎？「{OFFER}」{TERM}");
    f.dispatch("message", message(230, SENDER, &warning)).await;
    assert_eq!(number(&db, "SELECT count(*) FROM learner_hits WHERE message_id=230"), 1);
    assert_eq!(number(&db, "SELECT count(*) FROM cases WHERE message_id=230"), 0);
    assert!(
        f.db.latest_revision(CHAT, 230)
            .await
            .unwrap()
            .unwrap()
            .reasons
            .iter()
            .any(|reason| matches!(reason.code.as_str(), "warning_cap" | "quoted_campaign"))
    );
    assert!(learner_cards(&f, "sendMessage").is_empty());
    f.dispatch("message", message(231, SENDER + 9, &format!("{OFFER}\n{TERM}")))
        .await;
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM learner_hits WHERE message_id=231 AND case_id IS NOT NULL"
        ),
        1
    );
    assert!(learner_cards(&f, "sendMessage").is_empty());
}

#[tokio::test]
async fn learner_review_refuses_admin_chat_rights_and_rolls_back_a_failed_ban() {
    let (_dir, f, db) = setup("shadow", &[]).await;
    rule(&db, TERM, "active");
    f.dispatch("message", message(240, SENDER, TERM)).await;
    let sent = review_card_id(&db);
    f.dispatch("message", message(241, SENDER, TERM)).await;
    let action = Fixture::callback_data(&learner_cards(&f, "sendMessage")[0], ":c");
    f.dispatch("callback_query", callback(&action, CENTER_ADMIN, CARD_CHAT, sent))
        .await;
    assert_eq!(f.calls("answerCallbackQuery")[0]["show_alert"], true);
    assert!(f.calls("banChatMember").is_empty());
    assert!(
        f.calls("getChatMember")
            .iter()
            .any(|call| call["chat_id"] == CHAT && call["user_id"] == CENTER_ADMIN)
    );
    f.api.wire.push_result("banChatMember", Err(TgError::new(403, "test")));
    f.dispatch("callback_query", callback(&action, ADMIN, CARD_CHAT, sent))
        .await;
    assert_eq!(f.calls("banChatMember").len(), 1);
    assert!(f.calls("deleteMessages").is_empty());
    assert_eq!(number(&db, "SELECT count(*) FROM cases"), 0);
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_reviews WHERE state='pending'"),
        2
    );
    f.dispatch("callback_query", callback(&action, ADMIN, CARD_CHAT, sent))
        .await;
    assert_eq!(number(&db, "SELECT count(*) FROM cases WHERE state='confirmed'"), 1);
}

#[tokio::test]
async fn learner_review_skips_already_banned_senders() {
    for has_case in [false, true] {
        let (_dir, f, db) = setup("shadow", &[]).await;
        rule(&db, TERM, "active");
        f.dispatch("message", message(250, SENDER, TERM)).await;
        let action = Fixture::callback_data(&learner_cards(&f, "sendMessage")[0], ":c");
        let sent = review_card_id(&db);
        if has_case {
            f.clock.advance(Duration::from_secs(1));
            f.dispatch(
                "message",
                reply_to(message(251, ADMIN, "/kick"), message(250, SENDER, TERM)),
            )
            .await;
            f.api.banned.lock().unwrap().remove(&SENDER);
        } else {
            f.api.banned.lock().unwrap().insert(SENDER);
        }
        let bans = f.calls("banChatMember").len();
        f.dispatch("callback_query", callback(&action, ADMIN, CARD_CHAT, sent))
            .await;
        assert_eq!(f.calls("banChatMember").len(), bans);
        assert_eq!(number(&db, "SELECT count(*) FROM cases"), i64::from(has_case));
        assert_eq!(
            number(
                &db,
                "SELECT count(*) FROM learner_reviews WHERE state='already_handled'"
            ),
            1
        );
    }
}

#[tokio::test]
async fn learner_review_bans_a_rejoined_sender_with_an_old_confirmed_case() {
    let (_dir, f, db) = setup("shadow", &[]).await;
    rule(&db, TERM, "active");
    f.dispatch("message", message(251, SENDER, TERM)).await;
    let action = Fixture::callback_data(&learner_cards(&f, "sendMessage")[0], ":c");
    f.dispatch(
        "callback_query",
        callback(&action, ADMIN, CARD_CHAT, review_card_id(&db)),
    )
    .await;
    assert_eq!(number(&db, "SELECT count(*) FROM cases WHERE state='confirmed'"), 1);

    f.api.banned.lock().unwrap().remove(&SENDER);
    for (seconds, old, new) in [(1, "kicked", "left"), (2, "left", "member")] {
        f.clock.advance(Duration::from_secs(1));
        f.dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT),"from":user(ADMIN),"date":NOW+seconds,
                "old_chat_member":{"status":old,"user":user(SENDER)},
                "new_chat_member":{"status":new,"user":user(SENDER)}
            }),
        )
        .await;
    }
    assert_eq!(
        f.db.get_member(CHAT, SENDER).await.unwrap().unwrap().joined_at,
        Some(NOW + 2)
    );
    rule(&db, SECOND_TERM, "active");
    let mut post = message(252, SENDER, SECOND_TERM);
    post["date"] = json!(NOW + 2);
    f.dispatch("message", post).await;
    let action = Fixture::callback_data(&learner_cards(&f, "sendMessage")[1], ":c");
    f.dispatch(
        "callback_query",
        callback(&action, ADMIN, CARD_CHAT, review_card_id(&db)),
    )
    .await;
    assert_eq!(f.calls("banChatMember").len(), 2);
    assert_eq!(number(&db, "SELECT count(*) FROM cases WHERE state='confirmed'"), 2);
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_reviews WHERE state='confirmed'"),
        2
    );
    assert!(f.api.banned.lock().unwrap().contains(&SENDER));
}

async fn mock_digest_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(learner::response(json!([]))))
        .expect(1)
        .mount(&server)
        .await;
    server
}

async fn digest_input(f: &Fixture, server: &MockServer, command: i64) -> Value {
    learner::run_manual(f, command).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: Value = requests[0].body_json().unwrap();
    serde_json::from_str(body["input"][0]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn learner_review_bans_carrier_only_contacts_without_training_on_them() {
    let (_dir, mut f, db) = setup("shadow", &[]).await;
    let server = mock_digest_server().await;
    let task = learner::start(&mut f, &db, &server).await;
    rule(&db, TERM, "active");
    let contact = |mid, sender, name| {
        let mut contact = contact_message(mid, sender, 111, name);
        contact["contact"].as_object_mut().unwrap().remove("user_id");
        contact
    };
    f.dispatch("message", contact(253, SENDER, TERM)).await;
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM learner_reviews
             WHERE (revision_data->>'snapshot')->'carrier_context'->>'kind'='contact'"
        ),
        1
    );
    let action = Fixture::callback_data(&learner_cards(&f, "sendMessage")[0], ":c");
    f.dispatch(
        "callback_query",
        callback(&action, ADMIN, CARD_CHAT, review_card_id(&db)),
    )
    .await;
    assert_eq!(f.calls("banChatMember").len(), 1);
    assert_eq!(number(&db, "SELECT count(*) FROM cases WHERE state='confirmed'"), 1);
    assert_eq!(number(&db, "SELECT count(*) FROM learner_examples"), 0);

    rule(&db, SECOND_TERM, "active");
    f.dispatch("message", contact(254, SENDER + 1, SECOND_TERM)).await;
    let action = Fixture::callback_data(&learner_cards(&f, "sendMessage")[1], ":n");
    f.dispatch(
        "callback_query",
        callback(&action, ADMIN, CARD_CHAT, review_card_id(&db)),
    )
    .await;
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_reviews WHERE state='not_ad'"),
        1
    );
    assert_eq!(number(&db, "SELECT count(*) FROM learner_examples"), 0);

    let text = message(255, SENDER + 2, "ordinary evidence marker for the next digest");
    f.dispatch("message", text.clone()).await;
    f.dispatch("message", reply_to(message(256, ADMIN, "/kick"), text))
        .await;
    let input = digest_input(&f, &server, 257).await;
    assert_eq!(input["positives"].as_array().unwrap().len(), 1);
    assert!(
        input
            .to_string()
            .contains("ordinary evidence marker for the next digest")
    );
    assert!(!input.to_string().contains(TERM));
    assert!(!input.to_string().contains(SECOND_TERM));
    task.abort();
}

#[tokio::test]
async fn learner_not_ad_veto_survives_prune_until_its_later_positive_expires() {
    let (_dir, mut f, db) = setup("shadow", &[("LEARNER_LOOKBACK_DAYS", "30")]).await;
    let server = mock_digest_server().await;
    let task = learner::start(&mut f, &db, &server).await;
    rule(&db, TERM, "active");
    let post = message(262, SENDER, &format!("{TERM} keep this vetoed evidence out"));
    f.dispatch("message", post.clone()).await;
    let action = Fixture::callback_data(&learner_cards(&f, "sendMessage")[0], ":n");
    f.dispatch(
        "callback_query",
        callback(&action, ADMIN, CARD_CHAT, review_card_id(&db)),
    )
    .await;
    f.clock.advance(Duration::from_secs(DAY));
    f.dispatch("message", reply_to(message(263, ADMIN, "/kick"), post))
        .await;
    let mut retained = message(264, SENDER + 1, "retain this ordinary evidence in the digest");
    retained["date"] = json!(f.clock.unix_seconds());
    f.dispatch("message", retained.clone()).await;
    f.dispatch("message", reply_to(message(265, ADMIN, "/kick"), retained))
        .await;
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM learner_examples WHERE message_id=262 AND label=1"
        ),
        1
    );

    f.clock.advance(Duration::from_secs(29 * DAY + 1));
    f.db.prune(f.clock.unix_seconds()).await.unwrap();
    let input = digest_input(&f, &server, 266).await;
    assert_eq!(input["positives"].as_array().unwrap().len(), 1);
    assert!(
        input
            .to_string()
            .contains("retain this ordinary evidence in the digest")
    );
    assert!(!input.to_string().contains("keep this vetoed evidence out"));
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_examples WHERE message_id=262"),
        2
    );

    f.clock.advance(Duration::from_secs(DAY));
    f.db.prune(f.clock.unix_seconds()).await.unwrap();
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_examples WHERE message_id=262"),
        0
    );
    task.abort();
}

#[tokio::test]
async fn learner_not_an_ad_suspends_all_hits_preserves_member_meta_and_negatives_outlive_the_card() {
    let (_dir, f, db) = setup("enforce", &[]).await;
    rule(&db, TERM, "active");
    rule(&db, SECOND_TERM, "shadow");
    f.dispatch("message", message(260, SENDER, &format!("{TERM} {SECOND_TERM}")))
        .await;
    let before = f.db.member_meta(CHAT, SENDER).await.unwrap();
    let generation = number(&db, "SELECT generation FROM learner_state");
    let action = Fixture::callback_data(&learner_cards(&f, "sendMessage")[0], ":n");
    f.dispatch(
        "callback_query",
        callback(&action, ADMIN, CARD_CHAT, review_card_id(&db)),
    )
    .await;
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_rules WHERE state='suspended'"),
        2
    );
    assert!(number(&db, "SELECT generation FROM learner_state") > generation);
    assert!(
        f.calls("editMessageText")[0]["text"]
            .as_str()
            .unwrap()
            .contains("#1、#2")
    );
    assert!(
        !f.calls("editMessageText")[0]["text"]
            .as_str()
            .unwrap()
            .contains("Fixture card")
    );
    assert!(f.calls("banChatMember").is_empty());
    assert_eq!(before, f.db.member_meta(CHAT, SENDER).await.unwrap());
    assert_eq!(number(&db, "SELECT count(*) FROM cases"), 0);
    f.db.prune(NOW + 48 * HOUR as i64).await.unwrap();
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM learner_reviews WHERE revision_data IS NOT NULL OR rendered IS NOT NULL"
        ),
        0
    );
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM learner_examples WHERE source='not_ad' AND label=-1"
        ),
        1
    );
    f.db.prune(NOW + 30 * DAY as i64 + 1).await.unwrap();
    assert_eq!(number(&db, "SELECT count(*) FROM learner_examples"), 0);
}

#[tokio::test]
async fn learner_bound_card_syncs_without_identity_after_configuration_changes() {
    for change in [
        ("ADMIN_CHAT_ID", "-100456"),
        ("LEARNER_MODE", "off"),
        ("ALLOWED_CHAT_IDS", "-100999,-100456"),
        ("MODERATION_MODE", "off"),
    ] {
        let (dir, initial, db) = setup("enforce", &[]).await;
        rule(&db, TERM, "active");
        let mut post = message(268, SENDER, TERM);
        post["from"]["first_name"] = json!("Example Member");
        initial.dispatch("message", post).await;
        let sent = review_card_id(&db);
        // The member name is local, but the missing title would require a Telegram lookup.
        initial.db.note_chat(CHAT, "", NOW).await.unwrap();
        drop(initial);
        db.execute(
            "UPDATE learner_reviews SET state='not_ad',dirty=1,version=version+1,
             rendered=rendered||char(10)||'已標記為非廣告。' WHERE message_id=268",
            [],
        )
        .unwrap();
        let stored: String = db
            .query_row("SELECT rendered FROM learner_reviews WHERE message_id=268", [], |row| {
                row.get(0)
            })
            .unwrap();
        let options: Vec<_> = ENABLED.into_iter().chain([change]).collect();
        let f = Fixture::open_at("enforce", true, &options, &dir.path().join("reviews.db")).await;
        let verifier = f.verifier.clone();
        let sweep = tokio::spawn(async move { verifier.run_sweeper(Duration::from_millis(10)).await });
        learner::wait_for(|| {
            (number(&db, "SELECT dirty FROM learner_reviews WHERE message_id=268") == 0).then_some(())
        })
        .await;
        sweep.abort();
        let edits = f.calls("editMessageText");
        assert_eq!(edits.len(), 1, "{change:?}");
        assert_eq!(edits[0]["chat_id"], CARD_CHAT);
        assert_eq!(edits[0]["message_id"], sent);
        assert_eq!(edits[0]["text"], stored);
        assert!(edits[0].get("entities").is_none());
        assert!(!stored.contains("Example Member"));
        assert_eq!(edits[0]["reply_markup"]["inline_keyboard"], json!([]));
        for method in ["getChat", "getChatMember", "sendMessage"] {
            assert!(f.calls(method).is_empty(), "{change:?} {method}");
        }
    }
}

#[tokio::test]
async fn learner_cleared_resolution_never_looks_up_names_or_restores_an_old_render() {
    let (_dir, f, db) = setup("enforce", &[]).await;
    rule(&db, TERM, "active");
    f.dispatch("message", message(269, SENDER, TERM)).await;
    let sent = review_card_id(&db);
    // A processed card can still have a queued edit when the snapshot is gone.
    db.execute(
        "UPDATE learner_reviews SET state='not_ad',revision_data=NULL,dirty=1,version=version+1",
        [],
    )
    .unwrap();
    let lookups = (f.calls("getChat").len(), f.calls("getChatMember").len());
    let verifier = f.verifier.clone();
    let sweep = tokio::spawn(async move { verifier.run_sweeper(Duration::from_millis(10)).await });
    let edit = learner::wait_for(|| f.calls("editMessageText").pop()).await;
    sweep.abort();
    assert_eq!(edit["message_id"], sent);
    assert_eq!(edit["text"], "學習規則審查已逾期。");
    assert!(edit.get("entities").is_none());
    assert_eq!(edit["reply_markup"]["inline_keyboard"], json!([]));
    assert_eq!((f.calls("getChat").len(), f.calls("getChatMember").len()), lookups);
}

#[tokio::test]
async fn learner_expiry_edits_the_card_and_scrubs_the_snapshot_after_processing_recovery() {
    let (_dir, f, db) = setup("enforce", &[]).await;
    rule(&db, TERM, "active");
    f.dispatch("message", message(270, SENDER, TERM)).await;
    let action = Fixture::callback_data(&learner_cards(&f, "sendMessage")[0], ":c");
    let sent = review_card_id(&db);
    db.execute("UPDATE learner_reviews SET state='processing',processing_at=?", [NOW])
        .unwrap();
    f.db.prune(NOW + 600).await.unwrap();
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_reviews WHERE state='pending'"),
        1
    );
    f.clock.advance(Duration::from_secs(48 * HOUR));
    let lookups = (f.calls("getChat").len(), f.calls("getChatMember").len());
    let verifier = f.verifier.clone();
    let sweep = tokio::spawn(async move { verifier.run_sweeper(Duration::from_millis(10)).await });
    let edit = learner::wait_for(|| f.calls("editMessageText").pop()).await;
    sweep.abort();
    assert_eq!(edit["message_id"], sent);
    assert_eq!(edit["text"], "學習規則審查已逾期。");
    assert!(edit.get("entities").is_none());
    assert_eq!(edit["reply_markup"]["inline_keyboard"], json!([]));
    assert_eq!((f.calls("getChat").len(), f.calls("getChatMember").len()), lookups);
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM learner_reviews WHERE state='expired' AND revision_data IS NULL AND rendered IS NULL"
        ),
        1
    );
    f.dispatch("callback_query", callback(&action, ADMIN, CARD_CHAT, sent))
        .await;
    assert!(f.calls("banChatMember").is_empty());
    assert_eq!(f.calls("answerCallbackQuery").len(), 1);
}

#[tokio::test]
async fn learner_shadow_promotes_at_deadline_and_active_rules_expire() {
    let (_dir, f, db) = setup("enforce", &[]).await;
    rule(&db, TERM, "shadow");
    let due = NOW + 72 * 3600;
    f.db.prune(due - 1).await.unwrap();
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_rules WHERE state='shadow'"),
        1
    );
    f.db.prune(due).await.unwrap();
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_rules WHERE state='active'"),
        1
    );
    f.db.prune(due + 30 * 86_400).await.unwrap();
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_rules WHERE state='expired'"),
        1
    );
}

#[tokio::test]
async fn learner_429_defers_sends_without_retrying_under_the_sender_lock() {
    let (_dir, f, db) = setup("enforce", &[]).await;
    rule(&db, TERM, "active");
    let mut throttled = TgError::new(429, "fixture");
    throttled.retry_after = Some(35);
    f.api.wire.push_result("sendMessage", Err(throttled));
    let mut queued = message(280, SENDER, TERM);
    queued["from"]["first_name"] = json!("Queued Member");
    f.dispatch("message", queued).await;
    f.clock.advance(Duration::from_secs(34));
    f.dispatch("message", message(281, SENDER + 1, TERM)).await;
    assert_eq!(learner_cards(&f, "sendMessage").len(), 1);
    assert_eq!(number(&db, "SELECT review_send_after FROM learner_state"), NOW + 35);
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM learner_reviews WHERE card_message_id IS NOT NULL"
        ),
        0
    );
    f.db.note_chat(CHAT, "Queued Group", NOW).await.unwrap();
    f.clock.advance(Duration::from_secs(1));
    let sender = f.verifier.user_lock(CHAT, SENDER).await;
    let verifier = f.verifier.clone();
    let sweep = tokio::spawn(async move { verifier.run_sweeper(Duration::from_millis(10)).await });
    learner::wait_for(|| {
        (number(
            &db,
            "SELECT count(*) FROM learner_reviews WHERE message_id=281 AND card_message_id IS NOT NULL",
        ) == 1)
            .then_some(())
    })
    .await;
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM learner_reviews WHERE message_id=280 AND card_message_id IS NOT NULL"
        ),
        0
    );
    drop(sender);
    learner::wait_for(|| {
        (number(
            &db,
            "SELECT count(*) FROM learner_reviews WHERE card_message_id IS NOT NULL",
        ) == 2)
            .then_some(())
    })
    .await;
    sweep.abort();
    let cards = learner_cards(&f, "sendMessage");
    assert_eq!(cards.len(), 3);
    let retried = cards[2]["text"].as_str().unwrap();
    assert!(
        retried.contains("Queued Group") && retried.contains("Queued Member"),
        "{retried}"
    );
    assert!(retried.contains(&CHAT.to_string()) && retried.contains(&SENDER.to_string()));
}

#[tokio::test]
async fn learner_off_answers_old_review_buttons() {
    let (_dir, f, _db) = setup("enforce", &[("LEARNER_MODE", "off")]).await;
    f.dispatch("callback_query", callback("lv:4:c", ADMIN, CARD_CHAT, 123))
        .await;
    assert_eq!(f.calls("answerCallbackQuery")[0]["text"], "學習功能未啟用。");
}

#[tokio::test]
async fn learner_shadow_and_active_without_admin_decisions_preserve_all_core_rows_and_calls() {
    let mut baseline = None;
    for state in ["absent", "shadow", "active"] {
        let (_dir, f, db) = setup("enforce", &[]).await;
        if state != "absent" {
            rule(&db, TERM, state);
        }
        f.seed_confirmed().await;
        let mut original = message(290, SENDER, &format!("{TERM}，我把今天整理的資料留給各位同事查閱。"));
        f.dispatch("message", original.clone()).await;
        f.clock.advance(Duration::from_secs(650));
        original["edit_date"] = json!(NOW + 650);
        original["text"] = json!(format!("{TERM}，資料已更新，明天開會再討論。"));
        f.dispatch("edited_message", original).await;
        let text = format!("{OFFER}\n{TERM}");
        f.dispatch("message", message(291, SENDER + 1, &text)).await;
        f.dispatch("message", message(292, SENDER, "這是後來送出的普通討論訊息。"))
            .await;
        f.dispatch("message", message(293, SENDER, &text)).await;
        assert_eq!(learner_cards(&f, "sendMessage").len(), usize::from(state == "active"));
        assert_eq!(
            learner_cards(&f, "editMessageText").len(),
            usize::from(state == "active")
        );
        let mut calls: Vec<_> = f
            .api
            .wire
            .calls()
            .into_iter()
            .filter(|(_, body)| {
                !body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                    .as_str()
                    .is_some_and(|data| data.starts_with("lv:"))
            })
            .collect();
        // Only replace the random field after matching the entire callback to the
        // case and its current ban. Swapped, missing or duplicate buttons must fail.
        let mut undos = HashMap::new();
        for (message, user) in [(291, SENDER + 1), (293, SENDER)] {
            let (case, stamp): (i64, i64) = db
                .query_row(
                    "SELECT c.id,b.unban_stamp FROM cases c JOIN bans b USING(chat_id,user_id)
                     WHERE c.chat_id=? AND c.user_id=? AND c.message_id=? AND c.state='banned'",
                    params![CHAT, user, message],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            let symbol = learner::ban_stamp_symbol(CHAT, user);
            undos.insert(
                format!("mc:{case}:v2:{stamp}:undo"),
                format!("mc:{case}:v2:{symbol}:undo"),
            );
        }
        for (_, body) in &mut calls {
            let Some(rows) = body
                .pointer_mut("/reply_markup/inline_keyboard")
                .and_then(Value::as_array_mut)
            else {
                continue;
            };
            for button in rows.iter_mut().flat_map(|row| row.as_array_mut().unwrap()) {
                if let Some(data) = button["callback_data"].as_str()
                    && data.starts_with("mc:")
                    && data.ends_with(":undo")
                {
                    let normalized = undos.remove(data).expect("Undo must match exactly one current ban");
                    button["callback_data"] = Value::String(normalized);
                }
            }
        }
        assert!(undos.is_empty(), "missing automatic-ban Undo button");
        let evidence = (learner::table_snapshot(&db), calls);
        if let Some(ref baseline) = baseline {
            assert_eq!(&evidence, baseline, "{state}");
        } else {
            baseline = Some(evidence);
        }
    }
}

#[tokio::test]
async fn learner_openai_omits_kick_then_legit_and_kick_unbanned_during_purge() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    for scenario in ["legit", "unban", "unban_and_reban"] {
        let (_dir, mut f, db) = setup("shadow", &[]).await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(learner::response(json!([]))))
            .expect(1)
            .mount(&server)
            .await;
        let task = learner::start(&mut f, &db, &server).await;
        let retained = message(300, SENDER + 1, "retained evidence marker from an ordinary fixture");
        f.dispatch("message", retained.clone()).await;
        f.dispatch("message", reply_to(message(301, ADMIN, "/kick"), retained))
            .await;
        let removed = message(302, SENDER, &format!("{OFFER}\nexcluded evidence marker"));
        f.dispatch("message", removed.clone()).await;
        let case_card = f.card();
        let case_button = Fixture::callback_data(&case_card, ":legit");
        let case_card_id = f.last_sent_id();
        f.db.add_failure(CHAT, SENDER, NOW - 1).await.unwrap();
        let kick = f.dispatch("message", reply_to(message(303, ADMIN, "/kick"), removed));
        if scenario == "legit" {
            kick.await;
            f.dispatch("callback_query", callback(&case_button, ADMIN, CARD_CHAT, case_card_id))
                .await;
        } else {
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            *f.api.pause_bulk_delete.lock().unwrap() = Some((entered_tx, release_rx));
            tokio::join!(kick, async {
                tokio::time::timeout(Duration::from_secs(3), entered_rx)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(f.db.failures_since(CHAT, SENDER, 0).await.unwrap(), 0);
                f.dispatch("message", message(304, ADMIN, "/unban 50")).await;
                assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_none());
                f.db.add_failure(CHAT, SENDER, NOW + 1).await.unwrap();
                f.db.index_message(CHAT, 306, SENDER, NOW + 1, false).await.unwrap();
                if scenario == "unban_and_reban" {
                    f.db.record_ban(CHAT, SENDER, "Fixture", None, NOW, Some(ADMIN))
                        .await
                        .unwrap();
                }
                release_tx.send(()).unwrap();
            });
            assert_eq!(f.db.failures_since(CHAT, SENDER, 0).await.unwrap(), 1);
            assert_eq!(f.db.user_messages(CHAT, SENDER, NOW + 1, 10).await.unwrap(), [306]);
            assert!(
                !f.db.confirmed_destination(CHAT, "fixture_deals_bot").await,
                "{scenario}"
            );
        }
        learner::run_manual(&f, 305).await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "{scenario}");
        let body: Value = requests[0].body_json().unwrap();
        let input: Value = serde_json::from_str(body["input"][0]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(input["positives"].as_array().unwrap().len(), 1, "{scenario} {input}");
        assert!(
            input["positives"][0]["text"]
                .as_str()
                .unwrap()
                .contains("retained evidence marker")
        );
        assert!(!input.to_string().contains("excluded evidence marker"));
        task.abort();
    }
}

#[tokio::test]
async fn learner_native_unban_suspends_the_shadow_hit_without_changing_the_case() {
    let (_dir, f, db) = setup("shadow", &[]).await;
    rule(&db, TERM, "shadow");
    let raw = message(310, SENDER, TERM);
    f.dispatch("message", raw.clone()).await;
    f.dispatch("message", reply_to(message(311, ADMIN, "/kick"), raw)).await;
    assert_eq!(number(&db, "SELECT count(*) FROM learner_hits WHERE outcome=1"), 1);
    f.dispatch(
        "chat_member",
        json!({
            "chat":group(CHAT),"from":user(ADMIN),"date":NOW+1,
            "old_chat_member":{"status":"kicked","user": user(SENDER)},
            "new_chat_member":{"status":"left","user": user(SENDER)}
        }),
    )
    .await;
    assert_eq!(number(&db, "SELECT count(*) FROM learner_hits WHERE outcome=-1"), 1);
    assert_eq!(
        number(&db, "SELECT count(*) FROM learner_rules WHERE state='suspended'"),
        1
    );
    assert_eq!(number(&db, "SELECT count(*) FROM cases WHERE state='learned_ban'"), 1);
}
