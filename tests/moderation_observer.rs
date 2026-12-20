#![cfg(feature = "lab")]

use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde_json::json;
use zeta_gate::config::Settings;
use zeta_gate::db::Db;
use zeta_gate::db::moderation::{Case, Revision};
use zeta_gate::judge::{Judge, JudgeInput, JudgeOutcome};
use zeta_gate::model::Authored;
use zeta_gate::moderation::{Action, Moderation, decide};
use zeta_gate::spam::{Analysis, CampaignEvidence, Tenure, prepare};
use zeta_gate::tg::types::Message;

#[path = "moderation_observer/body_edits.rs"]
mod body_edits;
#[path = "moderation_observer/cloud_offers.rs"]
mod cloud_offers;

const CHAT: i64 = -1001234567890;
const USER: i64 = 42;
const NOW: i64 = 1_800_000_000;

fn settings(mode: &str, llm: &str) -> Arc<Settings> {
    settings_with(mode, llm, &[])
}

fn settings_with(mode: &str, llm: &str, overrides: &[(&str, &str)]) -> Arc<Settings> {
    Arc::new(
        Settings::from_pairs(
            [
                ("BOT_TOKEN", "test-token"),
                ("PUBLIC_BASE_URL", "https://example.test"),
                ("CAP_ADMIN_KEY", "test-key"),
                ("MODERATION_MODE", mode),
                ("LLM_MODE", llm),
            ]
            .into_iter()
            .chain(overrides.iter().copied()),
        )
        .unwrap(),
    )
}

fn message(id: i64, text: &str, edit_date: Option<i64>) -> Message {
    Message::from_raw(json!({
        "chat":{"type":"supergroup","id":CHAT,"title":"Fixture private title"},
        "from":{"id":USER,"first_name":"Fixture personal name"},
        "message_id":id,"text":text,"date":NOW,"edit_date":edit_date
    }))
}

fn analysis(score: f32, campaign: CampaignEvidence, warning_context: bool) -> Analysis {
    Analysis {
        score,
        campaign,
        warning_context,
        lexicon: 0.0,
        categories: vec![],
        reasons: vec![],
        fp_hits: vec![],
        fp_content: false,
        fp_confirmed_body: None,
        dest_hits: vec![],
    }
}

#[test]
fn reason_free_scores_do_not_trigger_automatic_tiers() {
    use CampaignEvidence::{Confirmed, None, Provisional};
    assert_eq!(
        decide(&analysis(7.0, Confirmed, false), Tenure::Recent, false),
        Action::Review
    );
    assert_eq!(
        decide(&analysis(7.0, Provisional, false), Tenure::New, false),
        Action::Review
    );
    assert_eq!(
        decide(&analysis(7.0, Confirmed, false), Tenure::Established, true),
        Action::Review
    );
    assert_eq!(
        decide(&analysis(6.9, Confirmed, true), Tenure::New, true),
        Action::Review
    );
    assert_eq!(decide(&analysis(4.0, None, false), Tenure::New, true), Action::Review);
    assert_eq!(decide(&analysis(4.0, None, false), Tenure::Veteran, true), Action::None);
}

struct TestJudge {
    seen: Mutex<Vec<JudgeInput>>,
    outcome: JudgeOutcome,
}

impl TestJudge {
    fn verdict(provider: &str, p_spam: f32) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::default(),
            outcome: JudgeOutcome::Verdict {
                provider: provider.to_owned(),
                p_spam,
            },
        })
    }
}

impl Judge for TestJudge {
    fn assess_carrier<'a>(&'a self, input: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
        self.assess(input)
    }

    fn assess<'a>(&'a self, input: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
        self.seen.lock().unwrap().push(input.clone());
        Box::pin(ready(self.outcome.clone()))
    }
}

/// Answers after a real delay, like a primary that timed out before the fallback replied.
struct SlowJudge {
    delay: std::time::Duration,
    p_spam: f32,
}

impl Judge for SlowJudge {
    fn assess<'a>(&'a self, _input: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
        Box::pin(async move {
            tokio::time::sleep(self.delay).await;
            JudgeOutcome::Verdict {
                provider: "openai".to_owned(),
                p_spam: self.p_spam,
            }
        })
    }
}

#[tokio::test]
async fn judge_deadline_leaves_the_fallback_time_to_answer() {
    // LLM_TIMEOUT_MS defaults to 1500: one call gets 1.75 s, primary plus fallback 3.25 s.
    // An answer after 1.8 s is dropped without a fallback and used with one.
    for (fallback, expected) in [("", Action::Review), ("gemini", Action::DeleteMute(86_400))] {
        let db = Db::open(":memory:").await.unwrap();
        let settings = settings_with(
            "enforce",
            "assist",
            &[("LLM_PROVIDER", "openai"), ("LLM_FALLBACK_PROVIDER", fallback)],
        );
        let judge = Arc::new(SlowJudge {
            delay: std::time::Duration::from_millis(1_800),
            p_spam: 0.99,
        });
        let observer = Moderation::new(db, settings).with_judge(judge);
        let observed = observer
            .observe(&message(1, "出售官key @example_seller_bot", None), "test_bot", NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.action, expected, "fallback {fallback:?}");
    }
}

#[tokio::test]
async fn judge_assist_can_raise_review_to_mute_but_mode_still_limits_actions() {
    for (mode, enforced) in [("enforce", true), ("confirmed", false), ("shadow", false)] {
        let db = Db::open(":memory:").await.unwrap();
        let judge = TestJudge::verdict("openai", 0.99);
        let observer = Moderation::new(db, settings(mode, "assist")).with_judge(judge.clone());
        let observed = observer
            .observe(&message(1, "出售官key @example_seller_bot", None), "test_bot", NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.action, Action::DeleteMute(86_400));
        assert_eq!(observed.enforced, enforced);
        let inputs = judge.seen.lock().unwrap();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].destinations, ["example_seller_bot"]);
        assert!(!inputs[0].text.contains("Fixture"));
        assert!(observed.case.reasons.iter().any(|r| r.code == "judge"));
    }
}

#[tokio::test]
async fn edited_messages_keep_original_and_normalized_evidence_separate() {
    #[derive(Default)]
    struct RevisionJudge(Mutex<Vec<(JudgeInput, JudgeInput)>>);

    impl Judge for RevisionJudge {
        fn assess<'a>(&'a self, _: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
            panic!("expected both provider inputs")
        }

        fn assess_revision<'a>(
            &'a self,
            input: &'a JudgeInput,
            original: &'a JudgeInput,
            offer_scope: Option<&'a str>,
        ) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
            assert!(offer_scope.is_none());
            self.0.lock().unwrap().push((input.clone(), original.clone()));
            Box::pin(ready(JudgeOutcome::NoOpinion { reason: "test".into() }))
        }
    }

    for (prior, retained) in [
        (
            format!("出售官KEY @Example_Seller_bot {}\n尾端", "原".repeat(1100)),
            true,
        ),
        ("/teach@Example_Bot 出售官KEY @Example_Seller_bot".into(), false),
        ("Ordinary chat".into(), false),
    ] {
        let db = Db::open(":memory:").await.unwrap();
        let observer = Moderation::new(db, settings("shadow", "assist"));
        observer
            .observe(&message(1, &prior, None), "test_bot", NOW)
            .await
            .unwrap();
        let judge = Arc::new(RevisionJudge::default());
        let observer = observer.with_judge(judge.clone());
        let text = "出售官KEY @Example_Seller_bot\n  ";
        let edit = message(1, text, Some(NOW + 1));
        observer.observe(&edit, "test_bot", NOW + 1).await.unwrap();
        let calls = judge.0.lock().unwrap();
        let [(limited, original)] = calls.as_slice() else {
            panic!("expected one ordinary assessment")
        };
        assert_eq!(original.text, text);
        assert_eq!(original.destinations, ["@Example_Seller_bot"]);
        assert_eq!(original.previous_text.as_deref(), retained.then_some(prior.as_str()));
        assert_eq!(limited.destinations, ["example_seller_bot"]);
        assert_ne!(limited.text, text);
        assert_eq!(
            limited.previous_text.as_ref().map(|s| s.chars().count()),
            retained.then_some(1000)
        );
    }
}

#[tokio::test]
async fn assist_judge_cannot_raise_unconfirmed_contact_card_above_review() {
    let db = Db::open(":memory:").await.unwrap();
    let judge = TestJudge::verdict("openai", 0.99);
    let observer = Moderation::new(db, settings("enforce", "assist"));
    let contact = Message::from_raw(json!({
        "chat": {"type": "supergroup", "id": CHAT},
        "from": {"id": USER, "first_name": "Sender"},
        "message_id": 1, "date": NOW,
        "contact": {"first_name": "出售官key @example_seller", "user_id": 123, "phone_number": "+12025550100"}
    }));
    observer.observe(&contact, "test_bot", NOW).await.unwrap();
    observer
        .learn_kick(
            CHAT,
            USER,
            Some(1),
            77,
            zeta_gate::db::registry::RegistrySignal::AdminVote,
            NOW,
        )
        .await
        .unwrap();
    let mut raw = contact.raw;
    raw["message_id"] = json!(2);
    let contact = Message::from_raw(raw);
    let observer = observer.with_judge(judge.clone());
    let observed = observer.observe(&contact, "test_bot", NOW).await.unwrap().unwrap();
    assert_eq!(judge.seen.lock().unwrap().len(), 1);
    assert!(observed.case.reasons.iter().any(|r| r.code == "lexicon"));
    assert_eq!(observed.action, Action::Review);
    assert!(!observed.enforced);
}

#[tokio::test]
async fn a_carrier_edit_keeps_the_previous_authored_text_in_the_judge_input() {
    let db = Db::open(":memory:").await.unwrap();
    let observer = Moderation::new(db, settings("shadow", "assist"));
    let prior = message(1, "出售官key @example_seller_bot 2025550100", None);
    observer.observe(&prior, "test_bot", NOW).await.unwrap().unwrap();

    let judge = TestJudge::verdict("openai", 0.0);
    let observer = observer.with_judge(judge.clone());
    let mut raw = prior.raw;
    raw.as_object_mut().unwrap().remove("text");
    raw["contact"] = json!({"first_name": "Ada", "user_id": 123, "phone_number": "2025550100"});
    raw["edit_date"] = json!(NOW + 1);
    let observed = observer
        .observe(&Message::from_raw(raw), "test_bot", NOW + 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.action, Action::Review);
    let inputs = judge.seen.lock().unwrap();
    let [input] = inputs.as_slice() else {
        panic!("expected one judge call for the edit");
    };
    let previous = input.previous_text.as_deref().unwrap();
    assert!(previous.contains("@example_seller_bot"));
    assert!(previous.contains("2025550100"));
}

#[tokio::test]
async fn an_own_text_edit_keeps_carrier_text_out_of_the_previous_judge_input() {
    let db = Db::open(":memory:").await.unwrap();
    let observer = Moderation::new(db, settings("enforce", "assist"));
    let mut prior = message(1, "", None).raw;
    prior["contact"] = json!({"first_name": "Ada", "user_id": 123});
    let observed = observer
        .observe(&Message::from_raw(prior), "test_bot", NOW)
        .await
        .unwrap()
        .unwrap();
    assert!(observed.case.reasons.iter().any(|reason| reason.code == "carrier_only"));
    let judge = TestJudge::verdict("openai", 0.0);
    let observer = observer.with_judge(judge.clone());
    observer
        .observe(
            &message(1, "出售官key @example_seller_bot", Some(NOW + 1)),
            "test_bot",
            NOW + 1,
        )
        .await
        .unwrap()
        .unwrap();
    let inputs = judge.seen.lock().unwrap();
    let [input] = inputs.as_slice() else {
        panic!("expected one judge call for the edit");
    };
    assert!(input.previous_text.is_none());
}

#[tokio::test]
async fn carrier_evidence_does_not_use_the_authored_judges_shared_state() {
    struct AuthoredJudge(Arc<TestJudge>);

    impl Judge for AuthoredJudge {
        fn assess<'a>(&'a self, input: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
            self.0.assess(input)
        }
    }

    let db = Db::open(":memory:").await.unwrap();
    let judge = TestJudge::verdict("openai", 0.0);
    let observer =
        Moderation::new(db, settings("enforce", "assist")).with_judge(Arc::new(AuthoredJudge(judge.clone())));
    let mut raw = message(1, "", None).raw;
    raw["contact"] = json!({"first_name":"Ada @shophandle","user_id":123});
    let result = observer
        .observe(&Message::from_raw(raw), "test_bot", NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.action, Action::Review);
    assert!(judge.seen.lock().unwrap().is_empty());
    observer
        .observe(&message(2, "出售官key @example_seller_bot", None), "test_bot", NOW)
        .await
        .unwrap();
    assert_eq!(judge.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn guards_cap_judge_mutes_only_in_enforce_and_preserve_repeat_escalation_otherwise() {
    for mode in ["enforce", "confirmed", "shadow"] {
        let db = Db::open(":memory:").await.unwrap();
        let judge = TestJudge::verdict("openai", 0.99);
        let observer = Moderation::new(db.clone(), settings(mode, "assist")).with_judge(judge.clone());
        for id in 1..=3 {
            let clean_post = message(id, &format!("An ordinary message about the weather, number {id}"), None);
            let time = NOW - (4 - id) * 600;
            assert!(observer.observe(&clean_post, "test_bot", time).await.unwrap().is_none());
        }
        assert_eq!(db.member_meta(CHAT, USER).await.unwrap().clean_msgs, 3);
        let mut target = message(4, "Ordinary target", None).raw;
        target["from"]["id"] = json!(USER + 1);
        let target = Message::from_raw(target);
        assert!(observer.observe(&target, "test_bot", NOW).await.unwrap().is_none());
        let clean = db.latest_revision(CHAT, 4).await.unwrap().unwrap();
        assert!(
            db.save_revision(&Revision {
                revision: 2,
                score: 4.0,
                ..clean.clone()
            })
            .await
            .unwrap()
        );
        assert!(db.save_revision(&Revision { revision: 3, ..clean }).await.unwrap());

        let mut reply = message(5, "出售官key @example_seller_bot", None).raw;
        reply["reply_to_message"] = target.raw;
        let observed = observer
            .observe(&Message::from_raw(reply.clone()), "test_bot", NOW)
            .await
            .unwrap()
            .unwrap();
        assert!(!observed.enforced);
        assert_eq!(judge.seen.lock().unwrap().len(), 1);
        assert!(observed.case.reasons.iter().any(|reason| reason.code == "judge"));
        let revision = db.latest_revision(CHAT, 5).await.unwrap().unwrap();
        if mode == "enforce" {
            assert_eq!(observed.action, Action::Review);
            for code in ["reply_discussion", "active_member"] {
                assert!(
                    observed
                        .case
                        .reasons
                        .iter()
                        .any(|reason| reason.code == code && reason.points == 0.0)
                );
            }
            assert!(!revision.non_tenured);
            assert!(!db.recent_actionable(CHAT, USER, 7, NOW).await.unwrap());
        } else {
            // Replay in a separate database so the two copies cannot create campaign evidence.
            let control_db = Db::open(":memory:").await.unwrap();
            let control = Moderation::new(control_db.clone(), settings(mode, "assist"))
                .with_judge(judge)
                .observe(&Message::from_raw(reply), "test_bot", NOW)
                .await
                .unwrap()
                .unwrap();
            let control_revision = control_db.latest_revision(CHAT, 5).await.unwrap().unwrap();
            assert_eq!(observed.action, Action::DeleteMute(86_400), "{mode}");
            assert_eq!(observed.action, control.action);
            assert_eq!(observed.case.action, control.case.action);
            assert_eq!(observed.case.reasons, control.case.reasons);
            assert!(revision.non_tenured);
            assert_eq!(revision.non_tenured, control_revision.non_tenured);
            assert!(db.recent_actionable(CHAT, USER, 7, NOW).await.unwrap());

            let next = Moderation::new(db.clone(), settings(mode, "off"))
                .observe(&message(7, "出售官key @other_seller_bot", None), "test_bot", NOW)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(next.action, Action::DeleteMute(600), "{mode}");
            assert!(!next.enforced);
        }
    }
}

#[tokio::test]
async fn judge_assist_uses_delete_cut_for_the_provider_that_answered() {
    let mute = Action::DeleteMute(86_400);
    let gemini_cut = 0.794_214_2_f32;
    for (primary, fallback, provider, p_spam, expected) in [
        ("openai", "", "openai", 0.71, Action::Review),
        ("openai", "", "openai", 0.72, mute),
        ("gemini", "", "gemini", gemini_cut.next_down(), Action::Review),
        ("gemini", "", "gemini", gemini_cut, mute),
        ("gemini", "openai", "openai", 0.72, mute),
        ("openai", "gemini", "gemini", 0.72, Action::Review),
        ("openai", "gemini", "gemini", gemini_cut.next_down(), Action::Review),
        ("openai", "gemini", "gemini", gemini_cut, mute),
        ("openai", "", "gemini", 0.99, Action::Review),
    ] {
        let db = Db::open(":memory:").await.unwrap();
        let settings = settings_with(
            "enforce",
            "assist",
            &[("LLM_PROVIDER", primary), ("LLM_FALLBACK_PROVIDER", fallback)],
        );
        let observer = Moderation::new(db, settings).with_judge(TestJudge::verdict(provider, p_spam));
        let observed = observer
            .observe(&message(1, "出售官key @example_seller_bot", None), "test_bot", NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.action, expected, "{primary}/{fallback}: {provider} {p_spam}");
    }
}

#[tokio::test]
async fn judge_assist_honors_primary_delete_and_review_overrides() {
    let mute = Action::DeleteMute(86_400);
    for (p_spam, review_action, mute_action) in [
        (0.50, Action::Review, mute),
        (0.794_214_2, Action::Review, mute),
        (0.80, mute, mute),
        (0.49, Action::Review, Action::Review),
    ] {
        let db = Db::open(":memory:").await.unwrap();
        let settings = settings_with(
            "enforce",
            "assist",
            &[("LLM_DELETE_THRESHOLD", "0.80"), ("LLM_REVIEW_THRESHOLD", "0.50")],
        );
        let observer = Moderation::new(db, settings).with_judge(TestJudge::verdict("gemini", p_spam));
        let observed = observer
            .observe(&message(1, "出售官key @example_seller_bot", None), "test_bot", NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.action, review_action, "delete override at {p_spam}");
        observer
            .observe(&message(2, "普通說明", None), "test_bot", NOW + 1)
            .await
            .unwrap();
        let observed = observer
            .observe(
                &message(
                    2,
                    "出售 AI 大額官key，可跑付，有量來談，私聊我 @another_seller_bot",
                    Some(NOW + 2),
                ),
                "test_bot",
                NOW + 2,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.action, mute_action, "review override at {p_spam}");
    }
}

#[tokio::test]
async fn unknown_join_is_new_until_seven_days_of_observed_history() {
    for (known_for, expected_tenure, guarded) in [(2 * 3600, Tenure::New, true), (30 * 86_400, Tenure::Unknown, false)]
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("moderation.db");
        let db = Db::open(&path).await.unwrap();
        let observer = Moderation::new(db.clone(), settings("enforce", "off"));
        let first_sighting = NOW - known_for;
        observer
            .observe(&message(1, "Hello", None), "test_bot", first_sighting)
            .await
            .unwrap();
        for offset in [1, 601, 1201] {
            assert!(
                db.credit_clean_message(CHAT, USER, first_sighting + offset)
                    .await
                    .unwrap()
            );
        }
        assert!(
            db.get_member(CHAT, USER)
                .await
                .unwrap()
                .and_then(|member| member.joined_at)
                .is_none()
        );

        // A confirmed destination distinguishes a guard cap from a tenure-based review.
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute(
            "INSERT INTO destinations (chat_id,kind,value,state,source,hits,created_at,last_hit_at)
             VALUES (?1,'handle','example_seller_bot','confirmed','fixture',0,?2,?2)",
            rusqlite::params![CHAT, NOW - 1],
        )
        .unwrap();
        drop(conn);
        let observed = observer
            .observe(&message(2, "出售官key @example_seller_bot", None), "test_bot", NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((observed.tenure, observed.action), (expected_tenure, Action::Review));
        assert_eq!(
            observed
                .case
                .reasons
                .iter()
                .any(|reason| reason.code == "active_member"),
            guarded
        );
        assert_eq!(
            db.member_meta(CHAT, USER).await.unwrap().first_seen,
            Some(first_sighting)
        );
    }
}

#[tokio::test]
async fn reversing_a_ban_restores_handle_eligibility_after_rejoin() {
    let db = Db::open(":memory:").await.unwrap();
    let observer = Moderation::new(db.clone(), settings("enforce", "off"));
    db.record_join(CHAT, USER, NOW - 86_400, "join", Some("fixture_member"), "Fixture")
        .await
        .unwrap();
    db.approve_member(CHAT, USER).await.unwrap();
    let id = db
        .create_case(&Case {
            id: 0,
            chat_id: CHAT,
            user_id: USER,
            message_id: 1,
            revision: 1,
            score: 7.0,
            reasons: Vec::new(),
            action: "ban".to_owned(),
            state: "banned".to_owned(),
            card_chat_id: None,
            card_message_id: None,
            created_at: NOW - 1,
            decided_by: None,
            decided_at: None,
        })
        .await
        .unwrap();
    let reference = prepare(&Authored {
        text: "@fixture_member".to_owned(),
        ..Authored::default()
    });
    let before = db
        .registry_snapshot(CHAT, &reference, Default::default(), NOW, None)
        .await
        .unwrap();
    assert!(before.member_handles.is_empty());

    db.record_leave(CHAT, USER).await.unwrap();
    let reversed = db.latest_ban_case(CHAT, USER).await.unwrap().unwrap();
    let mut later = reversed.clone();
    later.created_at = NOW + 1;
    let later_id = db.create_case(&later).await.unwrap();
    observer
        .unban_learn(CHAT, USER, Some(&reversed), NOW + 1)
        .await
        .unwrap();
    assert_eq!(db.get_case(id).await.unwrap().unwrap().state, "undone");
    assert_eq!(db.get_case(later_id).await.unwrap().unwrap().state, "banned");
    db.claim_case(later_id, "banned", "undone", 0, NOW + 1).await.unwrap();
    let away = db
        .registry_snapshot(CHAT, &reference, Default::default(), NOW, None)
        .await
        .unwrap();
    assert!(away.member_handles.is_empty());
    db.record_join(CHAT, USER, NOW, "join", Some("fixture_member"), "Fixture")
        .await
        .unwrap();
    let after = db
        .registry_snapshot(CHAT, &reference, Default::default(), NOW, None)
        .await
        .unwrap();
    assert!(after.member_handles.contains("fixture_member"));
}

#[tokio::test]
async fn clean_credit_rejects_edits_and_reposts_and_excerpts_only_appear_on_flagged_posts() {
    let db = Db::open(":memory:").await.unwrap();
    let observer = Moderation::new(db.clone(), settings("enforce", "off"));
    let text = "今天分享一段很長的程式設計心得，也謝謝大家前面提供的範例與測試建議";
    observer
        .observe(&message(1, text, None), "test_bot", NOW)
        .await
        .unwrap();
    assert_eq!(db.member_meta(CHAT, USER).await.unwrap().clean_msgs, 1);
    assert!(db.latest_revision(CHAT, 1).await.unwrap().unwrap().excerpt.is_none());
    observer
        .observe(&message(2, text, None), "test_bot", NOW + 601)
        .await
        .unwrap();
    observer
        .observe(
            &message(
                1,
                "這是一段新的程式設計心得，主要想補充測試資料如何整理與閱讀",
                Some(NOW + 602),
            ),
            "test_bot",
            NOW + 602,
        )
        .await
        .unwrap();
    assert_eq!(db.member_meta(CHAT, USER).await.unwrap().clean_msgs, 1);
    observer
        .observe(
            &message(3, "分享另一個程式設計題目的解法，方便大家在周末討論與練習", None),
            "test_bot",
            NOW + 603,
        )
        .await
        .unwrap();
    assert_eq!(db.member_meta(CHAT, USER).await.unwrap().clean_msgs, 2);
}

#[tokio::test]
async fn clean_revisions_keep_only_edit_metadata_and_flagged_revisions_keep_evidence() {
    let db = Db::open(":memory:").await.unwrap();
    let observer = Moderation::new(db.clone(), settings("enforce", "off"));
    let original = "今天分享一段篇幅充足的程式設計心得，也謝謝前面提供範例的各位。";
    observer
        .observe(&message(1, original, None), "test_bot", NOW)
        .await
        .unwrap();
    let clean = db.latest_revision(CHAT, 1).await.unwrap().unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(&clean.snapshot).unwrap();
    assert_eq!(snapshot, json!({"categories":[]}));
    assert!(!clean.digest.is_empty());
    assert!(clean.dense_len >= 20);
    assert!(clean.excerpt.is_none());
    assert!(clean.reasons.is_empty());
    let flagged = observer
        .observe(
            &message(
                1,
                "出售 AI 大額官key，可跑付，有量來談，私聊我 @example_seller_bot",
                Some(NOW + 1),
            ),
            "test_bot",
            NOW + 1,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(
        flagged
            .case
            .reasons
            .iter()
            .any(|reason| reason.code == "edit_introduced")
    );
    let rev = db.latest_revision(CHAT, 1).await.unwrap().unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&rev.snapshot).unwrap();
    assert!(evidence["norm"].is_string());
    assert!(!evidence["variants"].as_array().unwrap().is_empty());
    assert!(rev.excerpt.is_some());
    db.prune(NOW + 48 * 3_600 + 2).await.unwrap();
    assert!(db.revision(CHAT, 1, clean.revision).await.unwrap().is_none());
    assert!(db.case_revision(&flagged.case).await.unwrap().is_some());
}

#[tokio::test]
async fn edit_scoring_uses_the_prior_lexicon_threshold_after_text_is_discarded() {
    let db = Db::open(":memory:").await.unwrap();
    let observer = Moderation::new(db.clone(), settings("enforce", "off"));
    let pitch = "出售官key";
    for (id, original, introduces_lexicon) in [(1, "普通說明", true), (2, pitch, false)] {
        assert!(
            observer
                .observe(&message(id, original, None), "test_bot", NOW)
                .await
                .unwrap()
                .is_none()
        );
        let clean = db.latest_revision(CHAT, id).await.unwrap().unwrap();
        assert_eq!(clean.lexicon < 4.0, introduces_lexicon);
        assert!(!clean.snapshot.contains("variants"));
        let observed = observer
            .observe(&message(id, &format!("{pitch}。"), Some(NOW + 1)), "test_bot", NOW + 1)
            .await
            .unwrap();
        assert_eq!(
            observed.is_some_and(|value| value.case.reasons.iter().any(|reason| reason.code == "edit_introduced")),
            introduces_lexicon
        );
    }
}

#[tokio::test]
async fn a_registry_hit_preserves_evidence_even_below_the_flag_score() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("moderation.db");
    let db = Db::open(&path).await.unwrap();
    db.approve_member(CHAT, USER).await.unwrap();
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute(
        "INSERT INTO destinations (chat_id,kind,value,state,source,hits,created_at,last_hit_at)
         VALUES (?1,'handle','example_contact','provisional','fixture',0,?2,?2)",
        rusqlite::params![CHAT, NOW - 1],
    )
    .unwrap();
    drop(conn);
    let observer = Moderation::new(db.clone(), settings("enforce", "off"));
    let observed = observer
        .observe(&message(1, "@example_contact", None), "test_bot", NOW)
        .await
        .unwrap();
    assert!(observed.is_none());
    let rev = db.latest_revision(CHAT, 1).await.unwrap().unwrap();
    assert!(rev.score < 4.0);
    assert!(rev.reasons.iter().any(|reason| reason.code == "provisional_dest"));
    assert!(rev.snapshot.contains("variants"));
    assert!(rev.excerpt.is_some());
}
