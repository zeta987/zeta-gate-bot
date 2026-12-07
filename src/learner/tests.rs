use std::time::UNIX_EPOCH;

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::clock::TestClock;
use responses::{ApiError, RawProposal};

fn example(id: i64, chat_id: i64, user_id: i64, positive: bool, text: &str) -> Example {
    Example {
        id,
        chat_id,
        user_id,
        positive,
        text: canonical(text),
    }
}

fn term(term: &str) -> RawProposal {
    RawProposal {
        kind: "term".into(),
        category: "sell".into(),
        term: Some(term.into()),
        tokens: None,
        max_gap: None,
        supporting_refs: vec!["made-up".into()],
        rationale_zh_tw: "字".repeat(130),
    }
}

fn output(proposals: Vec<RawProposal>) -> Output {
    Output {
        summary_zh_tw: "字".repeat(170),
        proposals,
    }
}

#[test]
fn learner_hard_negatives_are_the_exact_corpus_subset() {
    let expected: Vec<_> = include_str!("../../tests/fixtures/spam_corpus.jsonl")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["kind"] == "hard_negative")
        .map(|row| row["text"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(expected.len(), 148);
    assert_eq!(&*HARD_NEGATIVES, &expected);
}

#[test]
fn learner_validation_uses_distinct_senders_and_both_negative_sources() {
    let hard_word = HARD_VIEWS
        .iter()
        .flat_map(|view| view.split_whitespace())
        .find(|word| {
            word.is_ascii()
                && word.chars().count() >= 5
                && word.chars().count() <= 24
                && Pattern::Term { term: (*word).into() }.validate().is_ok()
                && !LEXICON.values().flatten().any(|term| term == word)
        })
        .expect("fixture contains suitable literals");
    let phrase = format!("獨家星際配給 超新星轉手 霓虹光年批次 {hard_word}");
    let mut examples = vec![
        example(1, 10, 1, true, &phrase),
        example(2, 11, 1, true, &phrase),
        example(3, 11, 2, true, &phrase),
        example(4, 11, 3, true, &format!("獨家星際配給 超新星轉手 {hard_word}")),
        example(5, 10, 4, false, "例句提到了超新星轉手"),
    ];
    let (summary, proposals, drops) = validate(
        output(vec![
            term("獨家星際配給"),
            term("独家星际配给"),
            term("超新星轉手"),
            term(hard_word),
            term("霓虹光年批次"),
        ]),
        &examples,
        &[],
        3,
    );
    assert_eq!(summary.chars().count(), 160);
    assert_eq!(drops.received, 5);
    assert_eq!(
        (drops.duplicate, drops.negative, drops.hard_negative, drops.support),
        (1, 1, 1, 1)
    );
    assert_eq!(proposals.len(), 1);
    assert_eq!(
        (proposals[0].positives, proposals[0].senders, proposals[0].chats),
        (4, 3, 2)
    );
    assert_eq!(proposals[0].rationale.chars().count(), 120);
    examples.pop();
    assert!(recheck(
        term("超新星轉手").literal().unwrap().validate().unwrap(),
        &examples
    ));
}

#[test]
fn learner_validation_rejects_length_stoplist_lexicon_and_rejected_rules() {
    let lexicon = LEXICON["sell"]
        .iter()
        .find(|term| Pattern::Term { term: (*term).clone() }.validate().is_ok())
        .unwrap();
    let rejected = term("獨家星際配給").literal().unwrap().validate().unwrap();
    let (_, offered, drops) = validate(
        output(vec![term("…"), term("模型訂閱"), term(lexicon), term("独家星际配给")]),
        &[],
        &[(rejected, "older_rejected".into())],
        3,
    );
    assert!(offered.is_empty());
    assert_eq!((drops.validity, drops.stoplist, drops.duplicate), (1, 1, 2));
}

fn completed(text: &str) -> Value {
    json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}]})
}

#[tokio::test]
async fn feature_responses_send_only_aggregates_ignore_unknown_ids_and_skip_empty_input() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed(
            r#"{"proposals":[{"id":"made-up","rationale_zh_tw":"忽略"},{"id":"premium+bio_destination","rationale_zh_tw":"這個組合的可信任對照沒有命中。"}]}"#,
        )))
        .expect(1)
        .mount(&server)
        .await;
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("aggregate.sqlite");
    let db = Db::open(&path).await.unwrap();
    let sql = rusqlite::Connection::open(&path).unwrap();
    let now = 1_800_000_000;
    for i in 0..30 {
        let positive = i < 5;
        let trusted = i >= 25;
        let at = now - (i % 2) * DAY - 2;
        sql.execute(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,first_post_at,is_premium,bio_flags,
                bio_hmac,avatar_hmac,verified,outcome,actioned_at,outcome_at,expires_at,updated_at)
             VALUES(-100987654321,765432100+?1,1,?2,1,?3,
                'private-bio-hmac','private-avatar-hmac',1,?4,?5,?5,?6,?2)",
            rusqlite::params![
                i,
                at,
                if positive { 3 } else { 1 },
                if positive { "admin_kick" } else { "none" },
                positive.then_some(at),
                now + DAY
            ],
        )
        .unwrap();
        if positive {
            sql.execute(
                "INSERT INTO learner_feature_removals(chat_id,user_id,episode,at) VALUES(-100987654321,765432100+?1,1,?2)",
                rusqlite::params![i, at],
            )
            .unwrap();
        }
        if trusted {
            sql.execute(
                "INSERT INTO member_meta(chat_id,user_id,approved) VALUES(-100987654321,765432100+?1,1)",
                [i],
            )
            .unwrap();
        }
    }
    db.record_seen(
        -100987654321,
        765432100,
        Some("private_username"),
        "Private Display Name",
        now,
    )
    .await
    .unwrap();
    let clock = TestClock::new(UNIX_EPOCH + Duration::from_secs(now as u64));
    let api = Responses::connect(&server.uri(), "fake").unwrap();
    let timeout = Duration::from_secs(5);
    assert!(
        api.ask_features(&db, &clock, 1, timeout, Vec::new())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    let telegram = Arc::new(crate::tg::testing::FakeTelegram::default());
    let settings = Settings::from_pairs([
        ("BOT_TOKEN", "1:TEST"),
        ("CAP_ADMIN_KEY", "fake"),
        ("PUBLIC_BASE_URL", "https://gate.example.test"),
        ("MODERATION_MODE", "shadow"),
        ("LEARNER_MODE", "on"),
        ("OPENAI_API_KEY", "fake"),
        ("ADMIN_CHAT_ID", "-100999"),
        ("LEARNER_DAILY_CALLS", "1"),
    ])
    .unwrap();
    let service = Service {
        settings: Arc::new(settings),
        db: db.clone(),
        clock: Arc::new(clock),
        bot: Bot::new(telegram.clone(), 1, "fixture_gate_bot"),
        api,
        chat: -100999,
        profile_queue: None,
        join_language: Arc::default(),
    };
    let mut diagnostics = Diagnostics::default();
    service.propose(false, &mut diagnostics).await.unwrap();
    assert_eq!(diagnostics.offered, 1);
    let calls = telegram.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "sendMessage");
    let digest = calls[0].1["text"].as_str().unwrap();
    assert!(digest.contains("特徵規則提案"));
    assert!(digest.contains("管理員處置命中 5 人｜一般 0/20｜可信任 0/5"));
    assert!(digest.contains("管理員處置命中 5/5 筆｜2 天｜相對一般組 38.50 倍"));
    assert!(!digest.contains("忽略"));
    let mut report = String::new();
    diagnostics.features.unwrap().append(&mut report);
    assert!(report.contains("已知一般 20 筆（至少 20 筆）"));
    assert!(report.contains("已知可信任 5 筆（至少 5 筆）"));
    assert!(!db.learner_reserve_call(now, 1).await.unwrap());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: Value = requests[0].body_json().unwrap();
    assert_eq!(body["model"], "gpt-6-luna");
    assert_eq!(body["text"]["format"]["strict"], true);
    let input = body["input"][0]["content"][0]["text"].as_str().unwrap();
    for private in [
        "100987654321",
        "765432100",
        "private_username",
        "Private Display Name",
        "private-bio-hmac",
        "private-avatar-hmac",
        "raw message text",
        "chats",
    ] {
        assert!(!input.contains(private));
    }
    let input: Value = serde_json::from_str(input).unwrap();
    assert_eq!(input.as_object().unwrap().len(), 2);
    assert_eq!(
        input["predicates"][0],
        json!({"id":"premium","kind":"modifier","label":"Premium"})
    );
    let candidate = input["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "premium+bio_destination")
        .unwrap();
    assert_eq!(
        candidate["counts"],
        json!({
            "positive_hits": 5, "positive_known": 5, "accounts": 5, "positive_days": 2,
            "baseline_hits": 0, "baseline_known": 20, "trusted_hits": 0, "trusted_known": 5, "lift": 38.5
        })
    );
}

#[tokio::test]
async fn scheduled_digest_offers_verification_evidence_without_moderator_examples() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed(
            r#"{"proposals":[{"id":"premium+bio_destination","rationale_zh_tw":"已確認這些帳號刊登廣告"}]}"#,
        )))
        .expect(1)
        .mount(&server)
        .await;
    let directory = tempfile::tempdir_in("target").unwrap();
    let path = directory.path().join("verification.sqlite");
    let db = Db::open(&path).await.unwrap();
    let sql = rusqlite::Connection::open(&path).unwrap();
    let now = 1_800_000_000;
    let interval = 6 * 3600;
    let clock = Arc::new(TestClock::new(UNIX_EPOCH + Duration::from_secs(now as u64)));
    let telegram = Arc::new(crate::tg::testing::FakeTelegram::default());
    let settings = Settings::from_pairs([
        ("BOT_TOKEN", "1:TEST"),
        ("CAP_ADMIN_KEY", "fake"),
        ("PUBLIC_BASE_URL", "https://gate.example.test"),
        ("MODERATION_MODE", "shadow"),
        ("LEARNER_MODE", "on"),
        ("OPENAI_API_KEY", "fake"),
        ("ADMIN_CHAT_ID", "-100999"),
        ("LEARNER_DAILY_CALLS", "1"),
    ])
    .unwrap();
    let service = Service {
        settings: Arc::new(settings),
        db,
        clock: clock.clone(),
        bot: Bot::new(telegram.clone(), 1, "fixture_gate_bot"),
        api: Responses::connect(&server.uri(), "fake").unwrap(),
        chat: -100999,
        profile_queue: None,
        join_language: Arc::default(),
    };

    // An empty scheduled run must leave the next scheduled feature run available.
    for manual in [false, true] {
        let mut diagnostics = Diagnostics::default();
        service.propose(manual, &mut diagnostics).await.unwrap();
        assert_eq!(diagnostics.offered, 0);
    }
    assert!(server.received_requests().await.unwrap().is_empty());

    for user in 1..=30 {
        let rejected = user <= 5;
        let chat = if rejected { -102 } else { -101 };
        let at = now + interval - (user % 2) * DAY - 2;
        sql.execute(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,first_post_at,
                 is_premium,bio_flags,verified,expires_at,updated_at,direct_gate_at,join_profile_fetched_at)
             VALUES(?1,?2,1,?3,?4,1,?5,?6,?7,?8,?9,?10)",
            rusqlite::params![
                chat,
                user,
                at - 120,
                (!rejected).then_some(at),
                if rejected { 3 } else { 1 },
                !rejected,
                now + 2 * DAY,
                at,
                rejected.then_some(at - 60),
                (user == 1).then_some(at - 45)
            ],
        )
        .unwrap();
        if rejected {
            let sid = format!("fixture-{user}");
            sql.execute(
                "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
                 VALUES(?1,'direct',?2,?3,'failed',?4,?5,?6,'cap_failed:fixture')",
                rusqlite::params![sid, chat, user, at - 60, at + 30, at],
            )
            .unwrap();
            sql.execute(
                "INSERT INTO verification_rejections(sid,attempt_key,at) VALUES(?1,'first',?2),(?1,'second',?3)",
                rusqlite::params![sid, at - 30, at],
            )
            .unwrap();
        } else if user > 25 {
            sql.execute(
                "INSERT INTO member_meta(chat_id,user_id,approved) VALUES(?1,?2,1)",
                [chat, user],
            )
            .unwrap();
        }
    }
    let passed_at = now + interval - 2 * DAY;
    sql.execute(
        "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,verified,expires_at,updated_at,direct_gate_at)
         VALUES(-101,31,1,?1,1,?2,?3,?1)",
        rusqlite::params![passed_at - 60, now + 2 * DAY, passed_at],
    )
    .unwrap();
    sql.execute(
        "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
         VALUES('fixture-passer','direct',-101,31,'passed',?1,?2,?3,'cap_ok')",
        rusqlite::params![passed_at - 60, passed_at + 30, passed_at],
    )
    .unwrap();

    clock.advance(Duration::from_secs(interval as u64));
    let mut diagnostics = Diagnostics::default();
    service.propose(false, &mut diagnostics).await.unwrap();
    assert_eq!((diagnostics.positives, diagnostics.offered), (0, 1));
    let calls = telegram.calls();
    assert_eq!(calls.len(), 1);
    let digest = calls[0].1["text"].as_str().unwrap();
    assert!(digest.contains("管理員處置命中 0 人｜一般 0/20｜可信任 0/5"));
    assert!(digest.contains("反覆驗證失敗帳號的特徵命中 5/5 人｜2 天｜相對一般組 38.50 倍"));
    assert!(digest.contains(concat!(
        "\n\n近 30 天證據群組：管理員移出 0 人、反覆驗證失敗 5 人、逾時未開始驗證 0 人、突襲加入 0 人。",
        "\n對照組（近 30 天，依帳號去重）：通過驗證 1 人、可信任 5 人、一般 20 人",
        "\n入群時已查到個人檔案特徵：1/6 人（近 30 天）",
    )));
    assert!(digest.contains("-102　0／0／0／5"));
    assert!(!digest.contains("已確認"));
    assert!(digest.encode_utf16().count() <= 4096);
    let watermark: i64 = sql
        .query_row("SELECT last_positive_id FROM learner_state WHERE id=1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(watermark, 0);

    let requests = server.received_requests().await.unwrap();
    let body: Value = requests[0].body_json().unwrap();
    let input: Value = serde_json::from_str(body["input"][0]["content"][0]["text"].as_str().unwrap()).unwrap();
    let candidate = input["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "premium+bio_destination")
        .unwrap();
    assert_eq!(candidate["counts"]["accounts"], 0);
    assert_eq!(candidate["counts"]["positive_hits"], 0);
    assert_eq!(
        candidate["counts"]["verification"],
        json!({"hits":5,"known":5,"days":2,"lift":38.5})
    );
}

#[test]
fn feature_digest_fits_with_five_phrase_and_three_feature_candidates() {
    use crate::db::learner::Metrics;
    use crate::feature_rules::{Candidate, Conjunction, Counts, EvidenceCounts};

    let phrase = Proposal {
        pattern: Pattern::Term {
            term: "🌕".repeat(180)
        },
        category: "sell".into(),
        rationale: "🌕".repeat(120),
        positives: 1000,
        senders: 1000,
        chats: 50,
    };
    let features: Vec<_> = [
        "premium+bio_confirmed",
        "no_avatar+quick_leave",
        "styled_name+profile_pointer",
    ]
    .into_iter()
    .map(|predicates| feature_rules::Proposal {
        candidate: Candidate {
            rule: Conjunction::parse(predicates).unwrap(),
            counts: Counts {
                positive_hits: 1000,
                accounts: 1000,
                positive_known: 2000,
                baseline_known: 1000,
                trusted_known: 1000,
                positive_days: 5,
                lift: 100.00,
                chats: (1..=50).map(|id| (-100_123_000_000 - id, (20, 0, 0))).collect(),
                verification: EvidenceCounts {
                    hits: 500,
                    known: 600,
                    days: 15,
                    lift: 50.00,
                    chats: (1..=50).map(|id| (-100_123_000_000 - id, 10)).collect(),
                },
                unstarted_timeout: EvidenceCounts {
                    hits: 200,
                    known: 250,
                    days: 10,
                    lift: 25.00,
                    chats: (1..=50).map(|id| (-100_123_000_000 - id, 4)).collect(),
                },
                baseline_hits: 0,
                trusted_hits: 0,
                raid_join: EvidenceCounts::default(),
            },
        },
        rationale: "🌕".repeat(120),
    })
    .collect();
    let text = texts::learner_digest(
        &"🌕".repeat(160),
        &vec![phrase; 5],
        &features,
        &Metrics {
            positives: 10,
            negatives: 10,
            hits: 10,
            shadow_rules: 10,
        },
        [1000, 600, 250, 0],
        [50, 1000, 2000],
        [100, 5000],
    );
    assert_eq!(
        text.matches("管理員處置命中 1000 人｜一般 0/1000｜可信任 0/1000")
            .count(),
        3
    );
    assert_eq!(text.matches("反覆驗證失敗帳號的特徵命中 500/600 人").count(), 3);
    assert_eq!(text.matches("字詞").count(), 5);
    assert!(text.contains("\n對照組（近 30 天，依帳號去重）：通過驗證 50 人、可信任 1000 人、一般 2000 人"));
    assert!(text.contains("\n入群時已查到個人檔案特徵：100/5000 人（近 30 天）"));
    assert!(text.encode_utf16().count() <= 4096 - 192);
}

#[tokio::test]
async fn learner_and_judge_use_separate_connections_to_the_same_origin() {
    use axum::{Json, Router, extract::ConnectInfo, http::Uri};
    use std::net::SocketAddr;
    use std::sync::Mutex;

    use crate::judge::{JudgeInput, openai::OpenAi, prompt::Evidence, provider::Provider};

    let seen = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new().fallback({
        let seen = seen.clone();
        move |ConnectInfo(peer): ConnectInfo<SocketAddr>, uri: Uri| async move {
            seen.lock().unwrap().push(peer);
            Json(match uri.path() {
                "/decisions" => json!({"answers":[{"type":"refusal"}]}),
                "/responses" => completed(r#"{"summary_zh_tw":"","proposals":[]}"#),
                other => panic!("unexpected path {other}"),
            })
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });
    let judge = OpenAi::new(crate::app::http_client().unwrap(), &base, "test-only").unwrap();
    let learner = Responses::connect(&base, "test-only").unwrap();
    let evidence = Evidence::from_input(&JudgeInput::default());
    let db = Db::open(":memory:").await.unwrap();
    let clock = TestClock::new(UNIX_EPOCH);
    judge.call(&evidence).await.unwrap();
    learner
        .ask(&db, &clock, 1, Duration::from_secs(5), &[], &[])
        .await
        .unwrap();
    judge.call(&evidence).await.unwrap();
    let peers = seen.lock().unwrap();
    assert_eq!(peers.len(), 3);
    assert_eq!(peers[0], peers[2], "judge connection should be reusable");
    assert_ne!(peers[0], peers[1], "learner must use a different pool");
    server.abort();
}

#[tokio::test]
async fn learner_responses_schema_and_input_exclude_ids_and_member_negatives() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed(r#"{"summary_zh_tw":"","proposals":[]}"#)))
        .expect(1)
        .mount(&server)
        .await;
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let db_path = directory.path().join("learner.db");
    let db = Db::open(&db_path).await.unwrap();
    let clock = TestClock::new(UNIX_EPOCH);
    let api = Responses::new(reqwest::Client::new(), &server.uri(), "test-only").unwrap();
    db.record_ban(823456789, 734567890, "fixture", None, 0, None)
        .await
        .unwrap();
    rusqlite::Connection::open(db_path)
        .unwrap()
        .execute(
            "INSERT INTO learner_examples(id,chat_id,user_id,message_id,source,label,created_at,text)
             VALUES(912345678,823456789,734567890,1,'admin_kick',1,0,?),
                   (2,1,1,1,'case',-1,0,'A PRIVATE MEMBER NEGATIVE')",
            ["星際供貨".repeat(180)],
        )
        .unwrap();
    let (_, examples) = db.learner_examples(0).await.unwrap();
    api.ask(&db, &clock, 1, Duration::from_secs(1), &examples, &[])
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    let body: Value = requests[0].body_json().unwrap();
    assert_eq!(body["model"], "gpt-6-luna");
    assert_eq!(body["store"], false);
    assert_eq!(body["reasoning"]["effort"], "medium");
    assert_eq!(body["text"]["format"]["strict"], true);
    let schema = &body["text"]["format"]["schema"];
    let proposal = &schema["properties"]["proposals"]["items"];
    for obj in [schema, proposal] {
        assert_eq!(obj["additionalProperties"], false);
        let properties = obj["properties"].as_object().unwrap();
        let required = obj["required"].as_array().unwrap();
        assert_eq!(properties.len(), required.len());
        assert!(
            required
                .iter()
                .all(|key| properties.contains_key(key.as_str().unwrap()))
        );
    }
    for forbidden in ["minLength", "maxLength", "allOf", "not", "if"] {
        assert!(!schema.to_string().contains(&format!("\"{forbidden}\"")));
    }
    assert_eq!(schema["properties"]["proposals"]["maxItems"], 5);
    let input = body["input"][0]["content"][0]["text"].as_str().unwrap();
    for absent in [
        "912345678",
        "823456789",
        "734567890",
        "private member negative",
        "user_id",
        "chat_id",
        "message_id",
    ] {
        assert!(!input.contains(absent), "{absent}");
    }
    let input: Value = serde_json::from_str(input).unwrap();
    assert_eq!(input["positives"][0]["ref"], "ex01");
    assert_eq!(input["positives"][0]["text"].as_str().unwrap().chars().count(), 400);
    assert_eq!(input["corpus_counterexamples"].as_array().unwrap().len(), 40);
}

#[tokio::test]
async fn learner_responses_discards_refusal_incomplete_and_malformed() {
    let db = Db::open(":memory:").await.unwrap();
    let clock = TestClock::new(UNIX_EPOCH);
    for (reply, want) in [
        (
            json!({"status":"completed","output":[{"type":"message","content":[{"type":"refusal"}]}]}),
            ApiError::Refused,
        ),
        (
            json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}),
            ApiError::Incomplete,
        ),
        (completed("{bad}"), ApiError::Malformed),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(reply))
            .expect(1)
            .mount(&server)
            .await;
        let api = Responses::new(reqwest::Client::new(), &server.uri(), "test-only").unwrap();
        assert_eq!(
            api.ask(&db, &clock, 10, Duration::from_secs(1), &[], &[])
                .await
                .unwrap_err(),
            want
        );
    }
}

#[tokio::test]
async fn learner_responses_retries_once_on_timeout_and_uses_separate_daily_cap() {
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path_to_db = directory.path().join("learner.db");
    let db = Db::open(&path_to_db).await.unwrap();
    let clock = TestClock::new(UNIX_EPOCH);
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(250)))
        .expect(2)
        .mount(&server)
        .await;
    let api = Responses::new(reqwest::Client::new(), &server.uri(), "test-only").unwrap();
    assert_eq!(
        api.ask(&db, &clock, 2, Duration::from_millis(100), &[], &[])
            .await
            .unwrap_err(),
        ApiError::Timeout
    );
    assert_eq!(
        api.ask(&db, &clock, 2, Duration::from_millis(100), &[], &[])
            .await
            .unwrap_err(),
        ApiError::Cap
    );
    let conn = rusqlite::Connection::open(path_to_db).unwrap();
    assert_eq!(
        conn.query_one("SELECT calls FROM learner_usage WHERE day=0", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        conn.query_one("SELECT count(*) FROM judge_usage", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn learner_responses_retries_a_server_error_once_but_does_not_call_with_zero_budget() {
    let db = Db::open(":memory:").await.unwrap();
    let clock = TestClock::new(UNIX_EPOCH);
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(503).set_body_string("private vendor error"))
        .expect(2)
        .mount(&server)
        .await;
    let api = Responses::new(reqwest::Client::new(), &server.uri(), "test-only").unwrap();
    assert_eq!(
        api.ask(&db, &clock, 0, Duration::from_secs(1), &[], &[])
            .await
            .unwrap_err(),
        ApiError::Cap
    );
    assert_eq!(
        api.ask(&db, &clock, 3, Duration::from_secs(1), &[], &[])
            .await
            .unwrap_err(),
        ApiError::Status(503)
    );
}

#[tokio::test]
async fn learner_responses_retry_excludes_examples_relabelled_or_undone_after_the_first_attempt() {
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let db_path = directory.path().join("learner.db");
    let db = Db::open(&db_path).await.unwrap();
    for user in [2, 4, 6] {
        db.record_ban(-10, user, "fixture", None, 0, None).await.unwrap();
    }
    db.learner_kick_example(None, (-10, 1), 2, "reversed promotion example", 0, None)
        .await
        .unwrap();
    db.learner_kick_example(None, (-10, 3), 4, "still confirmed example", 0, None)
        .await
        .unwrap();
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute_batch(
            "INSERT INTO cases(id,chat_id,user_id,message_id,revision,score,reasons,action,state,created_at)
             VALUES(1,-10,6,5,1,0,'[]','ban','learned_ban',0);
             INSERT INTO learner_examples(case_id,chat_id,user_id,message_id,source,label,created_at,text)
             VALUES(1,-10,6,5,'backfill',1,0,'undone promotion example');",
        )
        .unwrap();
    let (_, examples) = db.learner_examples(0).await.unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(move |_: &wiremock::Request| {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            assert_eq!(
                conn.execute("UPDATE learner_examples SET label=-1 WHERE user_id=2", [])
                    .unwrap(),
                1
            );
            assert_eq!(
                conn.execute("UPDATE cases SET state='undone' WHERE id=1", []).unwrap(),
                1
            );
            ResponseTemplate::new(503)
        })
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed(r#"{"summary_zh_tw":"","proposals":[]}"#)))
        .expect(1)
        .mount(&server)
        .await;
    let clock = TestClock::new(UNIX_EPOCH);
    let api = Responses::new(reqwest::Client::new(), &server.uri(), "test-only").unwrap();
    api.ask(&db, &clock, 2, Duration::from_secs(1), &examples, &[])
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    let texts = |index: usize| {
        let body: Value = requests[index].body_json().unwrap();
        let input: Value = serde_json::from_str(body["input"][0]["content"][0]["text"].as_str().unwrap()).unwrap();
        input["positives"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["text"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(requests.len(), 2);
    assert_eq!(
        texts(0),
        [
            "undone promotion example",
            "still confirmed example",
            "reversed promotion example"
        ]
    );
    assert_eq!(texts(1), ["still confirmed example"]);
}

#[tokio::test]
async fn learner_schedule_survives_restart_and_manual_runs_ignore_the_positive_watermark() {
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path_to_db = directory.path().join("schedule.db");
    let clock = Arc::new(TestClock::new(UNIX_EPOCH));
    let db = Db::open(&path_to_db).await.unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed(r#"{"summary_zh_tw":"","proposals":[]}"#)))
        .expect(2)
        .mount(&server)
        .await;
    let settings = Arc::new(
        Settings::from_pairs([
            ("BOT_TOKEN", "fake"),
            ("PUBLIC_BASE_URL", "https://example.test"),
            ("CAP_ADMIN_KEY", "fake"),
        ])
        .unwrap(),
    );
    let mut service = Service {
        db: db.clone(),
        settings,
        clock: clock.clone(),
        chat: -10,
        profile_queue: None,
        join_language: Arc::default(),
        bot: Bot::new(Arc::new(crate::tg::testing::FakeTelegram::default()), 42, "fake"),
        api: Responses::new(reqwest::Client::new(), &server.uri(), "test-only").unwrap(),
    };
    let mut diagnostics = Diagnostics::default();
    service.propose(false, &mut diagnostics).await.unwrap();
    assert!(diagnostics.api.starts_with("skipped"));
    db.record_ban(-20, 55, "fixture", None, 1, None).await.unwrap();
    service
        .db
        .learner_kick_example(None, (-20, 88), 55, "独家星际配给", 1, None)
        .await
        .unwrap();
    db.close().await.unwrap();
    service.db = Db::open(&path_to_db).await.unwrap();
    clock.advance(Duration::from_secs(3600));
    let mut diagnostics = Diagnostics::default();
    service.propose(false, &mut diagnostics).await.unwrap();
    assert!(diagnostics.api.is_empty());
    clock.advance(Duration::from_secs(5 * 3600));
    service.propose(false, &mut diagnostics).await.unwrap();
    assert_eq!(diagnostics.api, "ok");
    clock.advance(Duration::from_secs(6 * 3600));
    service.propose(false, &mut diagnostics).await.unwrap();
    assert!(diagnostics.api.starts_with("skipped"));
    clock.advance(Duration::from_secs(3600));
    service.propose(true, &mut diagnostics).await.unwrap();
    assert_eq!(diagnostics.api, "ok");
    clock.advance(Duration::from_secs(5 * 3600));
    service.propose(false, &mut diagnostics).await.unwrap();
    assert!(diagnostics.api.starts_with("skipped"));
}

#[tokio::test]
async fn learner_recovery_and_prune_fail_running_rows_and_promote_due_shadow_rules() {
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let filename = directory.path().join("prune.db");
    let db = Db::open(&filename).await.unwrap();
    let conn = rusqlite::Connection::open(filename).unwrap();
    let now = 60 * DAY;
    let old = now - 31 * DAY;
    let (run, _) = db.learner_begin_run(-10, now, None).await.unwrap().unwrap();
    assert!(db.learner_begin_run(-10, now, None).await.unwrap().is_none());
    db.learner_recover().await.unwrap();
    let state = |id| {
        conn.query_row("SELECT state FROM learner_runs WHERE id=?", [id], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
    };
    assert_eq!(state(run), "failed");
    let (stale, _) = db.learner_begin_run(-10, now - 7200, None).await.unwrap().unwrap();
    db.record_ban(-10, 1, "fixture", None, old, None).await.unwrap();
    db.learner_kick_example(None, (-10, 1), 1, "独家星际配给", old, None)
        .await
        .unwrap();
    let old_run: i64 = conn
        .query_one(
            "INSERT INTO learner_runs(chat_id,created_at,state) VALUES(-10,?,'complete') RETURNING id",
            [old],
            |row| row.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO learner_candidates(run_id,created_at,pattern,category,rationale,positives,senders,chats)
        VALUES(?1,?2,'{}','sell','',3,3,1)",
        [old_run, old],
    )
    .unwrap();
    for (term, hit) in [("lost coupon", None), ("seen coupon", Some(old))] {
        let pattern = serde_json::to_string(&Pattern::Term { term: term.into() }).unwrap();
        let id: i64 = conn
            .query_one(
                "INSERT INTO learner_rules(pattern,category,state,created_at,shadow_until,last_hit_at)
             VALUES(?1,'sell','shadow',?2,?2+72*3600,?3) RETURNING id",
                rusqlite::params![pattern, old, hit],
                |row| row.get(0),
            )
            .unwrap();
        if hit.is_some() {
            conn.execute("INSERT INTO learner_hits(rule_version,chat_id,message_id,revision,revision_date,revision_digest,created_at)
              VALUES(?1,-10,1,1,?2,'hash',?2)",[id,old]).unwrap();
        }
    }
    db.prune(now).await.unwrap();
    assert_eq!(state(stale), "failed");
    assert_eq!(
        db.learner_rule_page(0)
            .await
            .unwrap()
            .rules
            .into_iter()
            .map(|row| row.state)
            .collect::<Vec<_>>(),
        ["active", "active"]
    );
    for table in ["learner_examples", "learner_hits", "learner_candidates"] {
        assert_eq!(
            conn.query_one(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    assert_eq!(
        conn.query_one("SELECT COUNT(*) FROM learner_runs WHERE id=?", [old_run], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn insert_join_language_line_places_line_right_after_first_line() {
    let mut multiline = String::from("學習診斷\n觀察期間內的正樣本：0 則");
    insert_join_language_line(&mut multiline, (2, 5));
    assert_eq!(
        multiline,
        "學習診斷\n入群更新附帶語言：2/5（自啟動以來）\n觀察期間內的正樣本：0 則"
    );

    let mut single = String::from("📝 廣告模式學習摘要");
    insert_join_language_line(&mut single, (0, 0));
    assert_eq!(single, "📝 廣告模式學習摘要\n入群更新附帶語言：0/0（自啟動以來）");
}
