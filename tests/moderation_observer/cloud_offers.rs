use super::*;

const OFFERS: [(&str, &str); 2] = [
    (
        "🪁 雲端現\u{fe0b}貨供應\nVertex 與 Azure 推理 A\u{e01ab}PI key\n@example_seller ← 業\u{fe0b}務詳情，本帳號不回覆",
        "example_seller",
    ),
    (
        "🪐 现\u{e01ab}货供应中\n多款云模型 ap\u{fe0b}i key\n@fixture_dealer ← 业\u{e01ab}务详情｜本号不回复",
        "fixture_dealer",
    ),
];

#[tokio::test]
async fn cloud_offers_reach_the_judge_for_young_members() {
    for tenure in [Tenure::New, Tenure::Recent] {
        for (text, handle) in OFFERS {
            let db = Db::open(":memory:").await.unwrap();
            let age = if tenure == Tenure::Recent { 2 * 86_400 } else { 60 };
            db.record_join(CHAT, USER, NOW - age, "join", None, "Fixture")
                .await
                .unwrap();
            let observer = Moderation::new(db.clone(), settings("enforce", "assist"));
            if tenure == Tenure::Recent {
                db.observe_member(CHAT, USER, NOW - age).await.unwrap();
                for time in [NOW - 1800, NOW - 1200, NOW - 600] {
                    assert!(db.credit_clean_message(CHAT, USER, time).await.unwrap());
                }
                assert_eq!(db.member_meta(CHAT, USER).await.unwrap().clean_msgs, 3);
            }
            let judge = TestJudge::verdict("gemini", 0.99);
            let observed = observer
                .with_judge(judge.clone())
                .observe(&message(4, text, None), "test_bot", NOW)
                .await
                .unwrap();
            let inputs = judge.seen.lock().unwrap();
            assert_eq!(inputs.len(), 1, "{tenure:?} {handle}");
            let input = &inputs[0];
            assert!(input.text.contains("现货供应"));
            assert!(input.text.to_ascii_lowercase().contains("api key"));
            assert!(!input.text.contains(['\u{fe0b}', '\u{e01ab}']));
            assert!(input.destinations.iter().any(|value| value == handle));
            let observed = observed.unwrap();
            assert_eq!(observed.tenure, tenure);
            if tenure == Tenure::Recent {
                assert_eq!(observed.action, Action::Review);
                assert!(!observed.enforced);
                assert!(
                    observed
                        .case
                        .reasons
                        .iter()
                        .any(|reason| reason.code == "active_member")
                );
            } else {
                assert!(matches!(observed.action, Action::DeleteMute(_)));
                assert!(observed.enforced);
            }
        }
    }
}

#[tokio::test]
async fn unconfirmed_offers_need_both_enforcement_and_a_positive_verdict_to_mute() {
    for (text, handle) in OFFERS {
        for (mode, llm, probability) in [
            ("confirmed", "assist", Some(0.99)),
            ("shadow", "assist", Some(0.99)),
            ("enforce", "shadow", Some(0.99)),
            ("enforce", "assist", Some(0.01)),
            ("enforce", "assist", None),
        ] {
            let db = Db::open(":memory:").await.unwrap();
            let judge = match probability {
                Some(p) => TestJudge::verdict("gemini", p),
                None => Arc::new(TestJudge {
                    seen: Mutex::default(),
                    outcome: JudgeOutcome::NoOpinion {
                        reason: "timeout".into(),
                    },
                }),
            };
            let observed = Moderation::new(db, settings(mode, llm))
                .with_judge(judge.clone())
                .observe(&message(1, text, None), "test_bot", NOW)
                .await
                .unwrap();
            assert_eq!(
                judge.seen.lock().unwrap().len(),
                1,
                "{handle} {mode} {llm} {probability:?}"
            );
            let observed = observed.unwrap();
            assert!(!observed.enforced);
            if mode == "enforce" {
                assert_eq!(observed.action, Action::Review);
            } else {
                assert!(matches!(observed.action, Action::Review | Action::DeleteMute(_)));
            }
        }
    }
}

#[tokio::test]
async fn ordinary_cloud_discussions_and_mentions_are_not_punished() {
    for text in [
        "@example_seller 請問 Azure 推理 API key 目前一個月的費用是多少？",
        "小心詐騙！有人貼「現貨供應，雲端 API key，業務詳情 @example_seller」，請勿聯絡。",
        "@fixture_dealer 请问云模型 API key 轮换之后需要重新启动服务吗？",
        "@example_seller",
    ] {
        let db = Db::open(":memory:").await.unwrap();
        let observed = Moderation::new(db, settings("enforce", "assist"))
            .with_judge(TestJudge::verdict("gemini", 0.99))
            .observe(&message(1, text, None), "test_bot", NOW)
            .await
            .unwrap();
        assert!(
            observed.is_none_or(|o| !o.enforced && o.action == Action::Review),
            "{text}"
        );
    }
}
