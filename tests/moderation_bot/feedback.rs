use rusqlite::{Connection, params};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeta_gate::spam::learned::canonical;

use super::join_rule_actions::{SECOND_SOURCE, native_change};
use super::*;

const COPY: &str = "星河星際體驗禮包限量供應現在登記即可獲得專屬通行證";
const REVIEW: &str = "feedback_review_only";

async fn trained(llm_mode: &str) -> (tempfile::TempDir, Fixture, Connection) {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("feedback.db");
    let f = Fixture::open_at(
        "enforce",
        true,
        &[
            ("LEARNER_MODE", "on"),
            ("ALLOWED_CHAT_IDS", "-100123,-100456,-100999"),
            ("SHARED_CONFIRMATION_GROUPS", "-100123,-100456"),
            ("LLM_MODE", llm_mode),
            ("LLM_PROVIDER", "gemini"),
        ],
        &path,
    )
    .await;
    let conn = Connection::open(path).unwrap();
    // Three earlier human confirmations on two days. No registry entries or
    // cloud learner credentials are needed to replay the group's own labels.
    let text = canonical(COPY);
    let reasons = json!([{"code":"judge","points":0.0,"evidence":"gemini: 0.95"}]).to_string();
    let snapshot = json!({"norm":text,"variants":[]}).to_string();
    for (user, at) in [(61, NOW - 86_400), (62, NOW - 600), (63, NOW - 300)] {
        let mid = user + 1000;
        conn.execute(
            "INSERT INTO revisions(chat_id,message_id,revision,user_id,date,digest,dense_len,destinations,
                 score,reasons,snapshot,lexicon,non_tenured)
             VALUES(?1,?2,1,?3,?4,'fixture',24,'[]',3,?5,?6,5,1)",
            params![CHAT, mid, user, at, reasons, snapshot],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,
                 created_at,decided_by,decided_at)
             VALUES(?1,?2,?3,1,3,?4,'review','confirmed',?5,?6,?5)",
            params![CHAT, user, mid, reasons, at, ADMIN],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO learner_examples(case_id,chat_id,user_id,message_id,source,label,created_at,text)
             VALUES(?1,?2,?3,?4,'case',1,?5,?6)",
            params![conn.last_insert_rowid(), CHAT, user, mid, at, text],
        )
        .unwrap();
    }
    (dir, f, conn)
}

fn assert_no_enforcement(f: &Fixture) {
    for method in ["banChatMember", "deleteMessage", "deleteMessages", "restrictChatMember"] {
        assert!(f.calls(method).is_empty(), "unexpected {method}");
    }
}

#[tokio::test]
async fn local_feedback_keeps_the_clean_revision_and_cannot_escalate_a_later_review() {
    let (_dir, f, conn) = trained("off").await;
    f.dispatch("message", message(101, SENDER, COPY)).await;
    f.dispatch("message", message(101, SENDER, COPY)).await;
    assert_eq!(f.calls("sendRichMessage").len(), 1);
    let card = f.card();
    assert_eq!(card["chat_id"], CARD_CHAT);
    assert!(rich_markdown(&card).contains(COPY));
    let case = f.case_for(&Fixture::callback_data(&card, ":confirm")).await;
    assert_eq!(case.action, "review");
    assert_eq!(case.reasons[0].code, REVIEW);
    assert_eq!(case.reasons[0].points, 0.0);
    assert!(rich_markdown(&card).contains(&case.reasons[0].evidence));
    let original = f.db.latest_revision(CHAT, 101).await.unwrap().unwrap();
    assert!(original.excerpt.is_none() && original.reasons.is_empty());
    assert!(!original.snapshot.contains("norm"));
    let archived = f.db.case_revision(&case).await.unwrap().unwrap();
    assert_eq!(archived.excerpt.as_deref(), Some(COPY));
    assert_eq!(archived.digest, original.digest);
    assert_eq!(archived.reasons, case.reasons);
    assert_eq!(f.db.member_meta(CHAT, SENDER).await.unwrap().clean_msgs, 1);
    assert!(!f.db.recent_actionable(CHAT, SENDER, 102, NOW).await.unwrap());
    let examples: i64 = conn
        .query_row("SELECT count(*) FROM learner_examples", [], |row| row.get(0))
        .unwrap();
    assert_eq!(examples, 3);
    f.dispatch("message", message(102, SENDER, "出售官key @example_person"))
        .await;
    let later = f.case_for(&Fixture::callback_data(&f.card(), ":confirm")).await;
    assert_eq!(later.message_id, 102);
    assert_eq!(later.action, "review");
    assert!(later.reasons.iter().all(|r| r.code != REVIEW));
    assert_no_enforcement(&f);
}

#[tokio::test]
async fn feedback_respects_source_context_approval_and_a_native_reversal() {
    let (_dir, f, _conn) = trained("off").await;
    let mut peer = message(100, SENDER, COPY);
    peer["chat"] = group(SECOND_SOURCE);
    f.dispatch("message", peer).await;
    f.dispatch("message", message(101, 61, COPY)).await;
    f.dispatch("message", message(102, 71, &format!("提醒：{COPY}"))).await;
    f.dispatch("message", reply_to(message(103, 72, COPY), message(90, 89, "Context")))
        .await;
    f.db.approve_member(CHAT, 73).await.unwrap();
    f.dispatch("message", message(104, 73, COPY)).await;
    f.seed_clean_credits(74, 110, 2, 3).await;
    f.dispatch("message", message(105, 74, COPY)).await;
    assert!(f.calls("sendRichMessage").is_empty());
    f.dispatch("message", message(106, SENDER, COPY)).await;
    assert_eq!(f.calls("sendRichMessage").len(), 1);
    assert_eq!(
        f.case_for(&Fixture::callback_data(&f.card(), ":confirm"))
            .await
            .message_id,
        106
    );
    native_change(&f, ADMIN, 61, "kicked", "left").await;
    f.dispatch("message", message(107, 75, COPY)).await;
    assert_eq!(f.calls("sendRichMessage").len(), 1);
    assert_no_enforcement(&f);
}

#[tokio::test]
async fn human_feedback_uses_the_bound_copy_and_a_release_vetoes_immediately() {
    for (button, expected) in [(":legit", -1), (":confirm", 1)] {
        let (_dir, f, conn) = trained("off").await;
        f.dispatch("message", message(101, SENDER, COPY)).await;
        let data = Fixture::callback_data(&f.card(), button);
        let case = f.case_for(&data).await;
        assert_no_enforcement(&f);
        f.dispatch(
            "callback_query",
            callback(&data, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
        let recorded: (i64, String) = conn
            .query_row(
                "SELECT label,text FROM learner_examples WHERE case_id=?1",
                [case.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(recorded, (expected, canonical(COPY)));
        if expected == 1 {
            assert_eq!(f.calls("banChatMember").len(), 1);
            f.dispatch("message", message(201, ADMIN, &format!("/unban {SENDER}")))
                .await;
            assert_eq!(f.case_for(&data).await.state, "undone");
        } else {
            assert_eq!(f.case_for(&data).await.state, "legit");
            assert!(f.db.member_meta(CHAT, SENDER).await.unwrap().approved);
        }
        let before = f.calls("sendRichMessage").len();
        f.dispatch("message", message(102, SENDER + 1, COPY)).await;
        assert_eq!(f.calls("sendRichMessage").len(), before);
    }
}

struct TextJudge(Mutex<Vec<JudgeInput>>);

impl Judge for TextJudge {
    fn assess<'a>(&'a self, input: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
        self.0.lock().unwrap().push(input.clone());
        Box::pin(ready(JudgeOutcome::Verdict {
            provider: "gemini".into(),
            p_spam: 0.93,
        }))
    }
}

#[tokio::test]
async fn only_an_existing_assist_verdict_supports_a_less_similar_post() {
    for mode in ["assist", "shadow"] {
        let (_dir, mut f, _conn) = trained(mode).await;
        let judge = Arc::new(TextJudge(Mutex::default()));
        f.bot = f.bot.with_judge(judge.clone());
        // Two local lexicon categories score three as a new sender. This
        // triggers the existing decision path below the normal review tier.
        let related = format!("{COPY}集章完成即享輕鬆包換");
        f.dispatch("message", message(101, SENDER, &related)).await;
        assert_eq!(judge.0.lock().unwrap().len(), 1);
        assert_eq!(f.db.latest_revision(CHAT, 101).await.unwrap().unwrap().score, 3.0);
        assert_eq!(f.calls("sendRichMessage").len(), usize::from(mode == "assist"));
        if mode == "assist" {
            let case = f.case_for(&Fixture::callback_data(&f.card(), ":confirm")).await;
            assert_eq!(case.reasons[0].code, REVIEW);
            assert!(
                case.reasons
                    .iter()
                    .any(|r| r.code == "judge" && r.evidence == "gemini: 0.93")
            );
        }
        f.dispatch("message", message(102, SENDER + 1, COPY)).await;
        assert_eq!(judge.0.lock().unwrap().len(), 1);
        assert_eq!(f.calls("sendRichMessage").len(), 1 + usize::from(mode == "assist"));
        // A later ordinary assessment must not send the copy retained only
        // for the moderator as prior text. Avoid the independent fast-edit tier.
        let mut edit = message(102, SENDER + 1, "出售復古紀念套組瑕疵包換");
        edit["edit_date"] = json!(NOW + 601);
        f.clock.advance(Duration::from_secs(601));
        f.dispatch("edited_message", edit).await;
        let inputs = judge.0.lock().unwrap();
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[1].previous_text, None);
        assert_no_enforcement(&f);
    }
}

#[tokio::test]
async fn automatic_verification_allows_feedback_but_a_human_release_and_pause_protect_the_sender() {
    let (_dir, f, conn) = trained("off").await;
    for (sender, reason) in [(71, "admin:7"), (72, "cap_ok")] {
        conn.execute(
            "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
             VALUES(?1,'direct',?2,?3,'passed',?4-300,?4+300,?4-60,?5)",
            params![format!("feedback-{sender}"), CHAT, sender, NOW, reason],
        )
        .unwrap();
        f.dispatch("message", message(sender + 100, sender, COPY)).await;
    }
    assert_eq!(f.calls("sendRichMessage").len(), 1);
    let case = f.case_for(&Fixture::callback_data(&f.card(), ":legit")).await;
    assert_eq!(case.user_id, 72);
    conn.execute("UPDATE learner_state SET paused=1 WHERE id=1", [])
        .unwrap();
    f.dispatch("message", message(180, 73, COPY)).await;
    assert_eq!(f.calls("sendRichMessage").len(), 1);
    assert_no_enforcement(&f);
}

#[tokio::test]
async fn a_feedback_case_write_failure_preserves_the_observation_and_credit() {
    let (_dir, f, conn) = trained("off").await;
    conn.execute_batch(
        "CREATE TRIGGER reject_feedback BEFORE INSERT ON case_revisions
         BEGIN SELECT RAISE(ABORT,'fixture archive unavailable'); END;",
    )
    .unwrap();
    f.dispatch("message", message(101, SENDER, COPY)).await;
    assert!(f.calls("sendRichMessage").is_empty());
    assert!(f.db.latest_revision(CHAT, 101).await.unwrap().is_some());
    assert_eq!(f.db.member_meta(CHAT, SENDER).await.unwrap().clean_msgs, 1);
    let count: i64 = conn
        .query_row("SELECT count(*) FROM cases WHERE user_id=?1", [SENDER], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
    assert_no_enforcement(&f);
}

#[tokio::test]
async fn the_third_clean_post_cannot_create_its_own_feedback_card() {
    let (_dir, f, conn) = trained("off").await;
    f.seed_clean_credits(SENDER, 81, 2, 2).await;
    f.dispatch("message", message(101, SENDER, COPY)).await;
    let meta = f.db.member_meta(CHAT, SENDER).await.unwrap();
    assert_eq!((meta.clean_msgs, meta.last_clean_at), (3, Some(NOW)));
    assert!(f.db.latest_revision(CHAT, 101).await.unwrap().is_some());
    let cases: i64 = conn
        .query_row("SELECT count(*) FROM cases WHERE user_id=?1", [SENDER], |r| r.get(0))
        .unwrap();
    assert_eq!(cases, 0);
    assert!(f.calls("sendRichMessage").is_empty());
    assert_no_enforcement(&f);
}

#[tokio::test]
async fn approval_or_pause_after_matching_wins_before_a_feedback_card_is_saved() {
    for change in [
        "UPDATE member_meta SET approved=1 WHERE chat_id=NEW.chat_id AND user_id=NEW.user_id",
        "UPDATE learner_state SET paused=1 WHERE id=1",
    ] {
        let (_dir, f, conn) = trained("off").await;
        conn.execute_batch(&format!(
            "CREATE TRIGGER fixture_change AFTER INSERT ON revisions WHEN NEW.message_id=101
             BEGIN {change}; END;"
        ))
        .unwrap();
        f.dispatch("message", message(101, SENDER, COPY)).await;
        assert!(f.db.latest_revision(CHAT, 101).await.unwrap().is_some());
        assert!(f.calls("sendRichMessage").is_empty(), "{change}");
        assert_no_enforcement(&f);
    }
}

#[tokio::test]
async fn a_confirmed_feedback_copy_stays_local_across_scheduling_manual_runs_and_readoption() {
    let (dir, initial, conn) = trained("off").await;
    drop(initial);
    let file = dir.path().join("feedback.db");
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(learner::response(json!([]))))
        .expect(2)
        .mount(&server)
        .await;
    // All ordinary examples have already been proposed. Only the new local
    // confirmation could advance the scheduled run's positive watermark.
    conn.execute(
        "UPDATE learner_state SET last_positive_id=(SELECT max(id) FROM learner_examples) WHERE id=1",
        [],
    )
    .unwrap();
    let mut f = Fixture::open_at("enforce", true, &learner::ENABLED, &file).await;
    let local = format!("{COPY}青鳥");
    f.dispatch("message", message(101, SENDER, &local)).await;
    let data = Fixture::callback_data(&f.card(), ":confirm");
    let case = f.case_for(&data).await;
    assert_eq!(case.reasons[0].code, REVIEW);
    f.dispatch(
        "callback_query",
        callback(&data, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
    )
    .await;
    assert_eq!(f.case_for(&data).await.state, "confirmed");
    let local_sample = || {
        conn.query_row(
            "SELECT source,text FROM learner_examples WHERE case_id=?1 AND label=1",
            [case.id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .unwrap()
    };
    assert_eq!(local_sample(), ("case".to_owned(), canonical(&local)));
    let task = learner::start(&mut f, &conn, &server).await;
    assert!(server.received_requests().await.unwrap().is_empty());
    learner::run_manual(&f, 301).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    drop(f);

    // Simulate a restart that must reconstruct just this label from the
    // archived revision. A backfill must respect the original card's scope.
    conn.execute("DELETE FROM learner_examples WHERE case_id=?1", [case.id])
        .unwrap();
    conn.execute(
        "UPDATE learner_state SET examples_adopted=0,last_run_at=NULL WHERE id=1",
        [],
    )
    .unwrap();
    let mut restarted = Fixture::open_at("enforce", true, &learner::ENABLED, &file).await;
    assert_eq!(local_sample(), ("backfill".to_owned(), canonical(&local)));
    let (bot, task) = restarted.bot.clone().launch_learner_for_lab(&server.uri());
    restarted.bot = bot;
    learner::wait_for(|| {
        conn.query_row(
            "SELECT count(*)=3 FROM learner_runs WHERE state='complete'",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
        .then_some(())
    })
    .await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    learner::run_manual(&restarted, 302).await;
    task.unwrap().abort();
    for request in server.received_requests().await.unwrap() {
        let body: Value = request.body_json().unwrap();
        let payload: Value = serde_json::from_str(body["input"][0]["content"][0]["text"].as_str().unwrap()).unwrap();
        let positives = payload["positives"].as_array().unwrap();
        assert_eq!(positives.len(), 3);
        assert!(positives.iter().all(|sample| sample["text"] == canonical(COPY)));
        assert!(!payload.to_string().contains(&canonical(&local)));
    }
}

#[tokio::test]
async fn old_feedback_buttons_cannot_punish_after_a_reversal_or_clearance_but_can_still_release() {
    for change in [
        "withdrawn",
        "legitimate",
        "approved",
        "paused",
        "wrong author",
        "missing archive",
        "expired",
    ] {
        let (_dir, f, conn) = trained("off").await;
        f.dispatch("message", message(101, SENDER, COPY)).await;
        let card = f.card();
        let key = Fixture::callback_data(&card, ":confirm");
        let case = f.case_for(&key).await;
        let card_id = case.card_message_id.unwrap();
        match change {
            "withdrawn" => native_change(&f, ADMIN, 61, "kicked", "left").await,
            "legitimate" => {
                f.dispatch("message", message(102, SENDER + 1, COPY)).await;
                let other = Fixture::callback_data(&f.card(), ":legit");
                let id = f.case_for(&other).await.card_message_id.unwrap();
                assert_ne!(id, card_id);
                f.dispatch("callback_query", callback(&other, ADMIN, CARD_CHAT, id))
                    .await;
                assert_eq!(f.case_for(&other).await.state, "legit");
            }
            "approved" => f.db.approve_member(CHAT, SENDER).await.unwrap(),
            "paused" => {
                conn.execute("UPDATE learner_state SET paused=1 WHERE id=1", [])
                    .unwrap();
            }
            "wrong author" => {
                conn.execute(
                    "UPDATE case_revisions SET revision_data=json_set(revision_data,'$.user_id',999) WHERE case_id=?1",
                    [case.id],
                )
                .unwrap();
            }
            "missing archive" => {
                conn.execute("DELETE FROM case_revisions WHERE case_id=?1", [case.id])
                    .unwrap();
            }
            "expired" => f.clock.advance(Duration::from_secs(31 * 86_400)),
            _ => unreachable!(),
        }
        for suffix in [":confirm", ":delete", ":mute"] {
            let data = Fixture::callback_data(&card, suffix);
            f.dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, card_id))
                .await;
            assert_eq!(f.case_for(&data).await.state, "open", "{change}, {suffix}");
            assert_eq!(f.calls("answerCallbackQuery").last().unwrap()["show_alert"], true);
        }
        assert_no_enforcement(&f);
        let legit = Fixture::callback_data(&card, ":legit");
        f.dispatch("callback_query", callback(&legit, ADMIN, CARD_CHAT, card_id))
            .await;
        assert_eq!(f.case_for(&legit).await.state, "legit", "{change}");
        assert!(f.db.member_meta(CHAT, SENDER).await.unwrap().approved);
    }
}

#[tokio::test]
async fn central_kick_rechecks_the_bound_feedback_card_without_another_judgment() {
    for withdrawn in [true, false] {
        let (_dir, mut f, conn) = trained("assist").await;
        f.enable_review_owner(ADMIN);
        let judge = Arc::new(TextJudge(Mutex::default()));
        f.bot = f.bot.with_judge(judge.clone());
        let related = format!("{COPY}集章完成即享輕鬆包換");
        f.dispatch("message", message(101, SENDER, &related)).await;
        let sent = f.card();
        let data = Fixture::callback_data(&sent, ":confirm");
        let case = f.case_for(&data).await;
        assert_eq!(case.reasons[0].code, REVIEW);
        if withdrawn {
            native_change(&f, ADMIN, 61, "kicked", "left").await;
        }
        let mut command = learner::admin_command(101_001, ADMIN, "/kick");
        command["entities"] = json!([{"type":"bot_command","offset":0,"length":5}]);
        let original = json!({
            "chat":group(CARD_CHAT),"from":user(BOT),"date":NOW,"message_id":case.card_message_id.unwrap(),
            "reply_markup":sent["reply_markup"],"text":"Example review"
        });
        f.dispatch("message", reply_to(command, original)).await;
        assert_eq!(judge.0.lock().unwrap().len(), 1);
        assert!(f.calls("getChat").iter().all(|call| call["chat_id"] != SENDER));
        if withdrawn {
            assert_eq!(f.case_for(&data).await.state, "open");
            assert_no_enforcement(&f);
        } else {
            assert_eq!(f.case_for(&data).await.state, "confirmed");
            assert_eq!(f.calls("banChatMember").len(), 1);
            let learned: String = conn
                .query_row(
                    "SELECT text FROM learner_examples WHERE case_id=?1 AND label=1",
                    [case.id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(learned, canonical(&related));
        }
    }
}
