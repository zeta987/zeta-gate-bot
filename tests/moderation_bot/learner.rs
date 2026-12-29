use std::collections::BTreeMap;

use rusqlite::{Connection, params, types::Value as SqlValue};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeta_gate::spam::learned::canonical;

use super::*;

pub(super) const ENABLED: [(&str, &str); 3] = [
    ("LEARNER_MODE", "on"),
    ("OPENAI_API_KEY", "test-only"),
    ("ALLOWED_CHAT_IDS", "-100123,-100999,-100456"),
];
const SECOND_CHAT: i64 = -100_456;
const PATTERNS: [&str; 6] = [
    "星際限定補給",
    "超新星季卡",
    "霓虹批次兌付",
    "引力港配給",
    "銀河木星優先券",
    "星際俱樂部補倉",
];

pub(super) fn response(proposals: Value) -> Value {
    let text = json!({"summary_zh_tw":"測試摘要","proposals":proposals}).to_string();
    json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}]})
}

pub(super) fn admin_command(id: i64, actor: i64, text: &str) -> Value {
    let mut raw = message(id, actor, text);
    raw["chat"] = group(CARD_CHAT);
    raw
}

pub(super) async fn wait_for<T>(mut read: impl FnMut() -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(value) = read() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fixture timed out")
}

fn buttons(body: &Value) -> Vec<(&str, &str)> {
    body["reply_markup"]["inline_keyboard"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row.as_array().unwrap())
        .map(|button| {
            (
                button["text"].as_str().unwrap(),
                button["callback_data"].as_str().unwrap(),
            )
        })
        .collect()
}

fn select_button(body: &Value, text: &str) -> String {
    buttons(body)
        .into_iter()
        .find(|(label, _)| label.contains(text))
        .unwrap()
        .1
        .to_owned()
}

async fn click(fixture: &Fixture, data: &str, sent: i64) {
    fixture
        .dispatch("callback_query", callback(data, CENTER_ADMIN, CARD_CHAT, sent))
        .await;
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn rule_states(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT state FROM learner_rules ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

pub(super) async fn run_manual(fixture: &Fixture, command_id: i64) {
    fixture
        .dispatch("message", admin_command(command_id, CENTER_ADMIN, "/digest"))
        .await;
    wait_for(|| {
        fixture.calls("sendMessage").into_iter().find(|body| {
            body["reply_parameters"]["message_id"] == command_id && body["text"].as_str().unwrap().contains("學習診斷")
        })
    })
    .await;
}

pub(super) async fn start(
    fixture: &mut Fixture,
    conn: &Connection,
    server: &MockServer,
) -> tokio::task::JoinHandle<()> {
    let (bot, task) = fixture.bot.clone().launch_learner_for_lab(&server.uri());
    fixture.bot = bot;
    wait_for(|| (count(conn, "SELECT COUNT(*) FROM learner_runs WHERE state='complete'") == 1).then_some(())).await;
    task.unwrap()
}

#[tokio::test]
async fn manual_digest_reports_empty_controls_and_join_profile_coverage() {
    let mut fixture = Fixture::open_with("shadow", true, &ENABLED).await;
    let (dispatcher, task) = fixture.bot.clone().launch_learner_for_lab("http://127.0.0.1:1");
    fixture.bot = dispatcher;
    run_manual(&fixture, 301).await;

    let calls = fixture.calls("sendMessage");
    let diagnostics = calls
        .iter()
        .find(|body| body["reply_parameters"]["message_id"] == 301)
        .unwrap()["text"]
        .as_str()
        .unwrap();
    assert!(diagnostics.contains(concat!(
        "\n對照組（近 30 天，依帳號去重）：通過驗證 0 人、可信任 0 人、一般 0 人",
        "\n入群時已查到個人檔案特徵：0/0 人（近 30 天）",
    )));
    assert!(!diagnostics.contains("近 30 天證據群組"));
    assert!(diagnostics.encode_utf16().count() <= 4096);
    task.unwrap().abort();
}

#[tokio::test]
async fn learner_commands_preserve_admin_chat_moderation_with_learner_off_and_on() {
    #[derive(Default)]
    struct RecordingJudge(Mutex<Vec<String>>);
    impl Judge for RecordingJudge {
        fn assess<'a>(&'a self, input: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
            self.0.lock().unwrap().push(input.text.clone());
            Box::pin(ready(JudgeOutcome::Verdict {
                provider: "openai".into(),
                p_spam: 0.99,
            }))
        }
    }

    for mode in ["off", "on"] {
        let options = [
            ("LEARNER_MODE", mode),
            ("OPENAI_API_KEY", "test-only"),
            ("ALLOWED_CHAT_IDS", "-100123,-100999"),
            ("LLM_MODE", "assist"),
        ];
        let mut baseline = None;
        for command in ["", "/digest ", "/learned "] {
            let mut fixture = Fixture::open_with("enforce", true, &options).await;
            let judge = Arc::new(RecordingJudge::default());
            fixture.bot = fixture.bot.with_judge(judge.clone());
            let (dispatcher, task) = fixture.bot.clone().launch_learner_for_lab("http://127.0.0.1:1");
            fixture.bot = dispatcher;
            let text = format!("{command}{PITCH}");
            fixture.dispatch("message", admin_command(101, SENDER, &text)).await;
            let observation = fixture.db.latest_revision(CARD_CHAT, 101).await.unwrap().unwrap();
            let snapshot: RevisionSnapshot = serde_json::from_str(&observation.snapshot).unwrap();
            assert_eq!(snapshot.original.as_deref().unwrap_or(&snapshot.norm), text);
            assert_eq!(
                judge.0.lock().unwrap().as_slice(),
                [text.as_str()],
                "score={}",
                observation.score
            );
            let mut card = fixture.card();
            let action = Fixture::callback_data(&card, ":legit");
            let case = fixture.case_for(&action).await;
            assert_eq!(case.state, "muted");
            let deletions = fixture.calls("deleteMessage");
            let restrictions = fixture.calls("restrictChatMember");
            assert_eq!(deletions, [json!({"chat_id":CARD_CHAT,"message_id":101})]);
            assert_eq!(restrictions.len(), 1);
            if !command.is_empty() {
                card["text"] = json!(card["text"].as_str().unwrap().replace(command, ""));
                let sends = fixture.calls("sendMessage");
                assert_eq!(sends.len(), if mode == "on" { 2 } else { 1 });
                assert_eq!(sends[0]["reply_markup"], card["reply_markup"]);
            }
            let evidence = (
                observation.score,
                observation.destinations,
                case,
                card,
                deletions,
                restrictions,
            );
            if let Some(baseline) = &baseline {
                assert_eq!(&evidence, baseline, "learner={mode}, command={command}");
            } else {
                baseline = Some(evidence);
            }
            if let Some(task) = task {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            }
        }
    }
}

#[tokio::test]
async fn off_mode_reply_kicks_are_relabelled_by_unban_and_picker_before_the_next_digest() {
    let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let file = temp.path().join("fixture.db");
    let mut fixture = Fixture::open_at("off", true, &ENABLED, &file).await;
    let db = Connection::open(&file).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response(json!([]))))
        .expect(1)
        .mount(&server)
        .await;
    let task = start(&mut fixture, &db, &server).await;
    for (id, user, text) in [
        (210, 901, PATTERNS[0]),
        (212, 902, PATTERNS[1]),
        (214, 903, PATTERNS[2]),
    ] {
        let target = message(id, user, text);
        fixture.dispatch("message", target.clone()).await;
        fixture
            .dispatch("message", reply_to(message(id + 1, ADMIN, "/kick"), target))
            .await;
    }
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM learner_examples WHERE case_id IS NULL AND label=1"
        ),
        3
    );
    fixture.dispatch("message", message(216, ADMIN, "/unban 901")).await;
    fixture.dispatch("message", message(217, ADMIN, "/unban")).await;
    let picker = fixture.last_sent_id();
    let button = Fixture::stamped_button(&fixture.card(), "ub", [CHAT, 902]);
    fixture
        .dispatch("callback_query", callback(&button, ADMIN, CHAT, picker))
        .await;
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM learner_examples WHERE case_id IS NULL AND label=-1 AND user_id IN (901,902)"
        ),
        2
    );
    assert_eq!(fixture.calls("unbanChatMember").len(), 2);

    run_manual(&fixture, 310).await;
    assert!(fixture.calls("sendMessage").iter().any(|body| {
        body["reply_parameters"]["message_id"] == 310
            && body["text"].as_str().unwrap().contains("被踢帳號特徵（近 14 天）")
    }));
    let requests = server.received_requests().await.unwrap();
    let body: Value = requests[0].body_json().unwrap();
    let input: Value = serde_json::from_str(body["input"][0]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        input["positives"],
        json!([{"ref":"ex01","text":canonical(PATTERNS[2])}])
    );
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn learner_digest_buttons_diagnostics_rule_controls_and_negative_suspension() {
    let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let file = temp.path().join("fixture.db");
    let mut fixture = Fixture::open_at("shadow", true, &ENABLED, &file).await;
    let db = Connection::open(&file).unwrap();
    let server = MockServer::start().await;
    let proposed = PATTERNS
        .iter()
        .map(|term| {
            json!({
                "kind":"term","category":"sell","term":term,"tokens":null,"max_gap":null,
                "supporting_refs":["untrusted-ref"],"rationale_zh_tw":"<b>看 @unsafe_bot 或 https://bad.example</b>"
            })
        })
        .collect();
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response(Value::Array(proposed))))
        .expect(1)
        .mount(&server)
        .await;
    let task = start(&mut fixture, &db, &server).await;
    assert_eq!(count(&db, "SELECT COUNT(*) FROM learner_usage"), 0);
    fixture.api.chat_admins.lock().unwrap().insert((SECOND_CHAT, ADMIN));
    for (index, sender) in [901, 902, 903].into_iter().enumerate() {
        let id = 210 + 2 * index as i64;
        let chat = if index == 0 { SECOND_CHAT } else { CHAT };
        // The admin command path learns one supplied example from each of two source chats.
        let mut target = message(
            id,
            sender,
            &format!("{} pager_fixture_{}", PATTERNS.join(" "), index + 1),
        );
        target["chat"] = group(chat);
        fixture.dispatch("message", target.clone()).await;
        let mut kick = reply_to(message(id + 1, ADMIN, "/kick"), target);
        kick["chat"] = group(chat);
        fixture.dispatch("message", kick).await;
    }
    assert_eq!(count(&db, "SELECT COUNT(*) FROM learner_examples WHERE label=1"), 3);
    assert_eq!(count(&db, "SELECT COUNT(DISTINCT chat_id) FROM learner_examples"), 2);
    run_manual(&fixture, 310).await;
    let card = fixture.card();
    assert!(card["parse_mode"].is_null());
    let text = card["text"].as_str().unwrap();
    assert!(text.contains("bad[.]example") && text.contains("＠unsafe_bot"));
    assert!(text.contains("3 位發言者、2 個聊天室"));
    assert!(text.contains("被踢帳號特徵（近 14 天）"));
    assert!(text.encode_utf16().count() <= 4096);
    let digest_id = count(&db, "SELECT message_id FROM learner_runs WHERE message_id IS NOT NULL");
    assert_eq!(
        buttons(&card)
            .iter()
            .filter(|(label, _)| label.starts_with('☐'))
            .count(),
        5
    );
    assert!(!buttons(&card).iter().any(|(label, _)| label.starts_with('☑')));
    let diagnostic = fixture
        .calls("sendMessage")
        .into_iter()
        .find(|body| body["reply_parameters"]["message_id"] == 310)
        .unwrap();
    let diagnostic = diagnostic["text"].as_str().unwrap();
    assert!(
        diagnostic.contains("API：ok")
            && diagnostic.contains("收到提案：6 項")
            && diagnostic.contains("格式或長度 1")
            && diagnostic.contains("可供審查：5 項")
    );

    let first = select_button(&card, "提案 1");
    fixture
        .dispatch("callback_query", callback(&first, SENDER, CARD_CHAT, digest_id))
        .await;
    assert_eq!(count(&db, "SELECT sum(selected) FROM learner_candidates"), 0);
    let denied = fixture.calls("answerCallbackQuery");
    assert!(denied.last().unwrap()["text"].as_str().unwrap().contains("管理員"));

    click(&fixture, &first, digest_id).await;
    let selected = fixture.calls("editMessageText").pop().unwrap();
    assert!(buttons(&selected).iter().any(|(label, _)| *label == "☑ 提案 1"));
    let run = count(&db, "SELECT id FROM learner_runs WHERE message_id IS NOT NULL");
    let candidate = first.strip_prefix("ls:").unwrap();
    let explain = select_button(&selected, "查看樣本");
    let legacy = format!("la:{run}:e{candidate}");
    let back = format!("la:{run}:b");
    let page = |index| format!("la:{run}:v{candidate}.{index}");
    assert_eq!(explain, page(0));
    let sends = fixture.calls("sendMessage").len();
    let edits = fixture.calls("editMessageText").len();

    for data in [&explain, &legacy, &page(1), &back] {
        fixture
            .dispatch("callback_query", callback(data, SENDER, CARD_CHAT, digest_id))
            .await;
        let answer = fixture.calls("answerCallbackQuery").pop().unwrap();
        assert!(answer["text"].as_str().unwrap().contains("管理員"));
        assert_eq!(answer["show_alert"], true);
    }
    assert_eq!(fixture.calls("editMessageText").len(), edits);

    click(&fixture, &explain, digest_id).await;
    assert_eq!(fixture.calls("sendMessage").len(), sends);
    let calls = fixture.calls("editMessageText");
    assert_eq!(calls.len(), edits + 1);
    let first_sample = calls.last().unwrap();
    assert_eq!(first_sample["chat_id"], CARD_CHAT);
    assert_eq!(first_sample["message_id"], digest_id);
    assert!(first_sample["parse_mode"].is_null());
    let (header, excerpt) = first_sample["text"].as_str().unwrap().split_once("\n\n").unwrap();
    assert!(header.starts_with("提案 1 的命中樣本（第 1/3 則）\n字詞 "));
    assert!(header.contains(&canonical(PATTERNS[0])));
    assert!(excerpt.ends_with("pager_fixture_3"), "{excerpt}");
    assert!(!excerpt.contains("pager_fixture_1") && !excerpt.contains("pager_fixture_2"));
    assert_eq!(
        buttons(first_sample),
        [("下一則 ▶", page(1).as_str()), ("↩️ 返回摘要", back.as_str())]
    );

    click(&fixture, &select_button(first_sample, "下一則"), digest_id).await;
    let second_sample = fixture.calls("editMessageText").pop().unwrap();
    let text = second_sample["text"].as_str().unwrap();
    assert!(
        text.starts_with("提案 1 的命中樣本（第 2/3 則）") && text.ends_with("pager_fixture_2"),
        "{text}"
    );
    assert_eq!(
        buttons(&second_sample),
        [
            ("◀ 上一則", page(0).as_str()),
            ("下一則 ▶", page(2).as_str()),
            ("↩️ 返回摘要", back.as_str())
        ]
    );
    click(&fixture, &select_button(&second_sample, "下一則"), digest_id).await;
    let last_sample = fixture.calls("editMessageText").pop().unwrap();
    let text = last_sample["text"].as_str().unwrap();
    assert!(
        text.starts_with("提案 1 的命中樣本（第 3/3 則）") && text.ends_with("pager_fixture_1"),
        "{text}"
    );
    assert_eq!(
        buttons(&last_sample),
        [("◀ 上一則", page(1).as_str()), ("↩️ 返回摘要", back.as_str())]
    );

    fixture.api.wire.push_result(
        "editMessageText",
        Err(TgError::new(400, "Bad Request: message is not modified")),
    );
    let out_of_range = format!("la:{run}:v{candidate}.{}", u128::MAX);
    assert!(out_of_range.len() <= 64);
    click(&fixture, &out_of_range, digest_id).await;
    assert_eq!(fixture.calls("editMessageText").pop().unwrap(), last_sample);
    assert!(fixture.calls("answerCallbackQuery").pop().unwrap()["text"].is_null());
    click(&fixture, &select_button(&last_sample, "上一則"), digest_id).await;
    assert_eq!(fixture.calls("editMessageText").pop().unwrap(), second_sample);
    click(&fixture, &legacy, digest_id).await;
    assert_eq!(&fixture.calls("editMessageText").pop().unwrap(), first_sample);

    click(&fixture, &select_button(first_sample, "返回摘要"), digest_id).await;
    let restored = fixture.calls("editMessageText").pop().unwrap();
    assert_eq!(restored, selected);
    assert_eq!(fixture.calls("sendMessage").len(), sends);
    let apply = select_button(&restored, "套用所選");
    click(&fixture, &apply, digest_id).await;
    assert_eq!(rule_states(&db), ["shadow"]);
    assert_eq!(count(&db, "SELECT shadow_until FROM learner_rules"), NOW + 72 * 3600);

    let progress = fixture.calls("editMessageText").pop().unwrap();
    assert!(progress["text"].as_str().unwrap().contains("處理進度"));
    let edits = fixture.calls("editMessageText").len();
    for data in [&explain, &legacy] {
        click(&fixture, data, digest_id).await;
        assert_eq!(
            fixture.calls("answerCallbackQuery").pop().unwrap()["text"],
            "這個按鈕已失效。"
        );
    }
    assert_eq!(fixture.calls("editMessageText").len(), edits);
    click(&fixture, &select_button(&progress, "查看樣本"), digest_id).await;
    click(&fixture, &back, digest_id).await;
    assert_eq!(fixture.calls("editMessageText").pop().unwrap(), progress);

    // A negative labelled after generation vetoes the otherwise valid second candidate.
    fixture
        .dispatch("message", message(501, 905, &format!("{OFFER}\n{}", PATTERNS[1])))
        .await;
    let legit = Fixture::callback_data(&fixture.card(), ":legit");
    let case = fixture.case_for(&legit).await;
    fixture
        .dispatch(
            "callback_query",
            callback(&legit, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    click(&fixture, &select_button(&progress, "提案 2"), digest_id).await;
    click(&fixture, &apply, digest_id).await;
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM learner_candidates WHERE state='vetoed'"),
        1
    );
    let updated = fixture.calls("editMessageText").pop().unwrap();
    click(&fixture, &select_button(&updated, "全選"), digest_id).await;
    let all_selected = fixture.calls("editMessageText").pop().unwrap();
    click(&fixture, &select_button(&all_selected, "拒絕所選"), digest_id).await;
    assert_eq!(rule_states(&db), ["shadow", "rejected", "rejected", "rejected"]);
    let final_card = fixture.calls("editMessageText").pop().unwrap();
    assert!(buttons(&final_card).is_empty());
    assert!(final_card["text"].as_str().unwrap().contains("測試摘要"));
    assert!(!final_card["text"].as_str().unwrap().contains("Fixture card"));
    let edits = fixture.calls("editMessageText").len();
    for data in [&explain, &legacy, &back] {
        click(&fixture, data, digest_id).await;
        assert_eq!(
            fixture.calls("answerCallbackQuery").pop().unwrap()["text"],
            "這個按鈕已失效。"
        );
    }
    assert_eq!(fixture.calls("editMessageText").len(), edits);

    fixture
        .dispatch("message", admin_command(311, SENDER, "/learned"))
        .await;
    assert!(
        fixture.calls("sendMessage").pop().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("管理員")
    );
    let mut anonymous = admin_command(312, 1087968824, "/digest");
    anonymous["sender_chat"] = group(CARD_CHAT);
    fixture.dispatch("message", anonymous).await;
    assert!(
        fixture.calls("sendMessage").pop().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("匿名身分")
    );

    fixture
        .dispatch("message", admin_command(313, CENTER_ADMIN, "/learned"))
        .await;
    let learned = fixture.card();
    let listed = fixture.last_sent_id();
    assert_ne!(listed, digest_id);
    let edits = fixture.calls("editMessageText").len();
    for data in ["lw:p:0", "lw:s:0", "lw:r:0", "lw:d:1:0"] {
        click(&fixture, data, digest_id).await;
        assert_eq!(
            fixture.calls("answerCallbackQuery").pop().unwrap()["text"],
            "這個按鈕已失效。"
        );
    }
    assert_eq!(fixture.calls("editMessageText").len(), edits);
    assert_eq!(count(&db, "SELECT paused FROM learner_state"), 0);
    assert_eq!(rule_states(&db)[0], "shadow");
    click(&fixture, "lw:p:0", listed).await;
    assert_eq!(fixture.calls("editMessageText").pop().unwrap()["message_id"], listed);
    click(&fixture, &select_button(&learned, "暫停影子比對與送審"), listed).await;
    assert_eq!(count(&db, "SELECT paused FROM learner_state"), 1);
    fixture.dispatch("message", message(502, 906, PATTERNS[0])).await;
    assert_eq!(count(&db, "SELECT COUNT(*) FROM learner_hits"), 0);
    let paused = fixture.calls("editMessageText").pop().unwrap();
    click(&fixture, &select_button(&paused, "恢復"), listed).await;
    assert_eq!(count(&db, "SELECT paused FROM learner_state"), 0);

    // A hit in another chat is recorded even past shadow_until. The normal review still appears.
    fixture.clock.advance(Duration::from_secs(73 * 3600));
    let mut hit = message(503, 907, &format!("{OFFER}\n{}", PATTERNS[0]));
    hit["date"] = json!(NOW + 73 * 3600);
    hit["chat"] = group(SECOND_CHAT);
    fixture.dispatch("message", hit).await;
    assert_eq!(count(&db, "SELECT COUNT(*) FROM learner_hits WHERE chat_id=-100456"), 1);
    assert_eq!(rule_states(&db)[0], "shadow");
    let legit = Fixture::callback_data(&fixture.card(), ":legit");
    let case = fixture.case_for(&legit).await;
    fixture
        .dispatch(
            "callback_query",
            callback(&legit, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(rule_states(&db)[0], "suspended");
    assert_eq!(count(&db, "SELECT outcome FROM learner_hits"), -1);
    fixture
        .dispatch("message", admin_command(314, CENTER_ADMIN, "/learned"))
        .await;
    let learned = fixture.card();
    assert!(learned["text"].as_str().unwrap().contains("放行或撤銷 1 則"));
    click(&fixture, &select_button(&learned, "停用 #1"), fixture.last_sent_id()).await;
    assert_eq!(rule_states(&db)[0], "disabled");
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn learner_sample_pager_with_no_matches_only_offers_back() {
    let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let file = temp.path().join("fixture.db");
    let mut fixture = Fixture::open_at("off", true, &ENABLED, &file).await;
    let db = Connection::open(&file).unwrap();
    db.execute(
        "INSERT INTO learner_runs(id, chat_id, message_id, created_at, state, rendered)
         VALUES (1, ?1, 100, ?2, 'complete', '測試摘要')",
        params![CARD_CHAT, NOW],
    )
    .unwrap();
    let pattern = json!({"kind":"template", "tokens":["私人客服", "bad.example"], "max_gap":8});
    db.execute(
        "INSERT INTO learner_candidates(id, run_id, created_at, pattern, category, rationale, positives, senders, chats)
         VALUES (1, 1, ?1, ?2, 'sell', '', 3, 3, 1)",
        params![NOW, pattern.to_string()],
    )
    .unwrap();
    let (bot, task) = fixture.bot.clone().launch_learner_for_lab("http://127.0.0.1:1");
    fixture.bot = bot;

    click(&fixture, "la:1:v1.5", 100).await;
    let edits = fixture.calls("editMessageText");
    assert_eq!(edits.len(), 1);
    assert_eq!(
        edits[0]["text"],
        "提案 1 的命中樣本\n樣板 私人客服 → bad[.]example（間隔 ≤ 8 字）\n\n目前沒有可顯示的樣本。"
    );
    assert_eq!(buttons(&edits[0]), [("↩️ 返回摘要", "la:1:b")]);
    click(&fixture, "la:1:b", 100).await;
    assert_eq!(fixture.calls("editMessageText").pop().unwrap()["text"], "測試摘要");
    assert!(fixture.calls("sendMessage").is_empty());

    let task = task.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn learner_disabled_buttons_still_acknowledge_callbacks() {
    let fixture = Fixture::open("shadow", true).await;
    for data in ["ls:1", "la:1:a", "lw:s:0"] {
        fixture
            .dispatch("callback_query", callback(data, CENTER_ADMIN, CARD_CHAT, 100))
            .await;
    }
    let answers = fixture.calls("answerCallbackQuery");
    assert_eq!(answers.len(), 3);
    assert!(answers.iter().all(|answer| answer["text"] == "學習功能未啟用。"));
}

fn normalize_command_word(text: &str) -> String {
    text.replace("/digest", "/zzz").replace("/learned", "/zzz")
}

fn normalize_ad_revision(db: &Connection, raw: Value, actor: i64) {
    use zeta_gate::gate::verifier::digest;
    use zeta_gate::tg::extract::authored;

    let message_id = raw["message_id"].as_i64().unwrap();
    let text = raw["text"].as_str().unwrap();
    let mut normalized = raw.clone();
    normalized["text"] = json!(normalize_command_word(text));
    let original = spam::prepare(&authored(&raw));
    let normalized = spam::prepare(&authored(&normalized));
    let fingerprint =
        |value: &spam::Prepared| digest(&serde_json::to_string(&(&value.original, &value.destinations)).unwrap());

    let row = db.query_row(
        "SELECT digest,dense_len,snapshot,excerpt FROM revisions WHERE chat_id=? AND message_id=?",
        [CARD_CHAT, message_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        },
    );
    if actor == CENTER_ADMIN {
        assert!(matches!(row, Err(rusqlite::Error::QueryReturnedNoRows)));
        return;
    }
    let (hash, length, snapshot, excerpt) = row.unwrap();
    assert_eq!(hash, fingerprint(&original));
    assert_eq!(length, original.dense_len as i64);
    let mut snapshot: Value = serde_json::from_str(&snapshot).unwrap();
    if snapshot.get("norm").is_some() {
        assert_eq!(snapshot["norm"], original.norm);
        assert_eq!(snapshot["variants"], json!(spam::fingerprint_variants(&original)));
        snapshot["norm"] = json!(normalized.norm);
        snapshot["variants"] = json!(spam::fingerprint_variants(&normalized));
        if let Some(text) = snapshot["original"].as_str() {
            assert_eq!(text, original.original);
            snapshot["original"] = json!(normalized.original);
        }
    }
    db.execute(
        "UPDATE revisions SET digest=?,dense_len=?,snapshot=?,excerpt=? WHERE chat_id=? AND message_id=?",
        params![
            fingerprint(&normalized),
            normalized.dense_len as i64,
            snapshot.to_string(),
            excerpt.as_deref().map(normalize_command_word),
            CARD_CHAT,
            message_id
        ],
    )
    .unwrap();
}

#[tokio::test]
async fn learner_off_commands_match_unknown_commands_in_telegram_and_every_core_row() {
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let options = [
        ("LEARNER_MODE", "off"),
        ("OPENAI_API_KEY", "test-only"),
        ("ALLOWED_CHAT_IDS", "-100123,-100999"),
    ];
    for followup in ["kick", "unban"] {
        let mut baseline = None;
        for actual_commands in [false, true] {
            let path = directory.path().join(format!("{followup}-{actual_commands}.db"));
            let fixture = Fixture::open_at("shadow", true, &options, &path).await;
            let db = Connection::open(path).unwrap();
            let mut ad_messages = Vec::new();
            for (index, word) in ["/digest", "/learned", "/digest@fixture_gate_bot"]
                .into_iter()
                .enumerate()
            {
                let word = if actual_commands {
                    word.to_owned()
                } else {
                    normalize_command_word(word)
                };
                for (offset, actor) in [(0, CENTER_ADMIN), (1, SENDER + index as i64)] {
                    let raw = admin_command(100 + 2 * index as i64 + offset, actor, &format!("{word} {PITCH}"));
                    fixture.dispatch("message", raw.clone()).await;
                    ad_messages.push((raw, actor));
                }
            }
            let moderator = 908;
            fixture.api.chat_admins.lock().unwrap().insert((CARD_CHAT, moderator));
            for (id, command) in (200..205).zip(["/digest", "/learned", "/digest", "/learned", "/digest"]) {
                let command = if actual_commands { command } else { "/zzz" };
                fixture.dispatch("message", admin_command(id, moderator, command)).await;
            }
            if followup == "kick" {
                let target = admin_command(205, 901, "ordinary text");
                fixture
                    .dispatch("message", reply_to(admin_command(206, moderator, "/kick"), target))
                    .await;
                assert_eq!(fixture.calls("banChatMember").len(), 1);
            } else {
                fixture.api.banned.lock().unwrap().insert(901);
                fixture
                    .dispatch("message", admin_command(206, moderator, "/unban 901"))
                    .await;
                assert_eq!(fixture.calls("unbanChatMember").len(), 1);
            }
            // Check and normalize just the persisted text and the fields derived from its command word.
            for (raw, actor) in ad_messages {
                normalize_ad_revision(&db, raw, actor);
            }
            let calls: Vec<_> = fixture
                .api
                .wire
                .calls()
                .into_iter()
                .map(|(method, body)| (method, normalize_command_word(&body.to_string())))
                .collect();
            let outcome = (calls, table_snapshot(&db));
            if let Some(baseline) = &baseline {
                assert_eq!(&outcome, baseline, "{followup}");
            } else {
                baseline = Some(outcome);
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn learned_registers_each_automatic_page_and_keeps_legacy_navigation_working() {
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = directory.path().join("lists.db");
    let mut fixture = Fixture::open_at("off", true, &ENABLED, &path).await;
    let db = Connection::open(path).unwrap();
    for term in PATTERNS {
        let pattern = json!({"kind":"term","term":canonical(term)}).to_string();
        db.execute(
            "INSERT INTO learner_rules(pattern,category,state,created_at,shadow_until) VALUES(?,'sell','shadow',?,?)",
            params![pattern, NOW, NOW + 72 * 3600],
        )
        .unwrap();
    }
    let (dispatcher, task) = fixture.bot.clone().launch_learner_for_lab("http://127.0.0.1:1");
    fixture.bot = dispatcher;
    fixture
        .dispatch("message", admin_command(100, CENTER_ADMIN, "/learned"))
        .await;
    let sent = fixture.calls("sendMessage");
    assert_eq!(sent.len(), 2);
    assert_eq!(count(&db, "SELECT count(*) FROM learner_lists"), 2);
    let last = fixture.last_sent_id();
    for (body, id, label) in [(&sent[0], last - 1, "停用 #6"), (&sent[1], last, "停用 #1")] {
        assert!(buttons(body).iter().all(|(_, data)| !data.starts_with("lw:p:")));
        click(&fixture, &select_button(body, label), id).await;
        assert_eq!(fixture.calls("editMessageText").pop().unwrap()["message_id"], id);
    }
    assert_eq!(
        rule_states(&db),
        ["disabled", "shadow", "shadow", "shadow", "shadow", "disabled"]
    );
    click(&fixture, "lw:p:1", last - 1).await;
    let old = fixture.calls("editMessageText").pop().unwrap();
    assert_eq!(old["message_id"], last - 1);
    assert!(old["text"].as_str().unwrap().contains("第 2／2 頁"));
    assert_eq!(select_button(&old, "上一頁"), "lw:p:0");
    let task = task.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn five_learner_commands_use_their_own_bucket_and_do_not_throttle_kick() {
    let mut fixture = Fixture::open_with("off", true, &ENABLED).await;
    let (dispatcher, task) = fixture.bot.clone().launch_learner_for_lab("http://127.0.0.1:1");
    fixture.bot = dispatcher;
    for id in 100..=105 {
        fixture
            .dispatch("message", admin_command(id, CENTER_ADMIN, "/learned"))
            .await;
    }
    let list_replies = fixture.calls("sendMessage");
    assert_eq!(list_replies.len(), 5);
    assert!(list_replies.iter().all(|body| body["chat_id"] == CARD_CHAT));
    fixture
        .dispatch(
            "message",
            reply_to(
                admin_command(107, CENTER_ADMIN, "/kick"),
                admin_command(106, 901, "ordinary text"),
            ),
        )
        .await;
    assert_eq!(
        fixture.calls("banChatMember"),
        [json!({"chat_id":CARD_CHAT,"user_id":901})]
    );
    let task = task.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn backfilled_positives_unbanned_with_learner_off_or_undone_without_relabel_are_not_sent() {
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let file = directory.path().join("backfilled.db");
    let seed = Fixture::open_at("shadow", true, &[], &file).await;
    for (index, pattern) in PATTERNS.iter().take(3).enumerate() {
        let mid = 100 + index as i64;
        let user = 901 + index as i64;
        seed.dispatch("message", message(mid, user, &format!("{OFFER}\n{pattern}")))
            .await;
    }
    seed.db.close().await.unwrap();
    let conn = Connection::open(&file).unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE cases SET state=CASE WHEN message_id=100 THEN 'confirmed' ELSE 'learned_ban' END
             WHERE chat_id=? AND message_id IN (100,101,102)",
            [CHAT],
        )
        .unwrap(),
        3
    );
    conn.execute("UPDATE learner_state SET examples_adopted=0", []).unwrap();

    let off = Fixture::open_at("shadow", true, &[("LEARNER_MODE", "off")], &file).await;
    for user in [901, 902, 903] {
        off.db
            .record_ban(CHAT, user, "Fixture", None, NOW, Some(ADMIN))
            .await
            .unwrap();
    }
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM learner_examples WHERE source='backfill' AND label=1"
        ),
        3
    );
    off.api.banned.lock().unwrap().insert(901);
    off.dispatch("message", message(200, ADMIN, "/unban 901")).await;
    assert_eq!(off.calls("unbanChatMember").len(), 1);
    assert_eq!(
        count(&conn, "SELECT label FROM learner_examples WHERE message_id=100"),
        -1
    );
    assert_eq!(
        conn.execute(
            "UPDATE cases SET state='undone' WHERE chat_id=? AND message_id=101",
            [CHAT]
        )
        .unwrap(),
        1
    );
    assert_eq!(
        count(&conn, "SELECT label FROM learner_examples WHERE message_id=101"),
        1
    );
    off.db.close().await.unwrap();

    let mut on = Fixture::open_at("shadow", true, &ENABLED, &file).await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response(json!([]))))
        .expect(1)
        .mount(&server)
        .await;
    let task = start(&mut on, &conn, &server).await;
    let requests = server.received_requests().await.unwrap();
    let body: Value = requests[0].body_json().unwrap();
    let input: Value = serde_json::from_str(body["input"][0]["content"][0]["text"].as_str().unwrap()).unwrap();
    let surviving_text: String = conn
        .query_row("SELECT text FROM learner_examples WHERE message_id=102", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(input["positives"], json!([{"ref":"ex01","text":surviving_text}]));
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn sweeper_does_not_repeat_core_prune_after_learner_prune_failure() {
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = directory.path().join("sweep.db");
    let fixture = Fixture::open_at("off", true, &[], &path).await;
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "INSERT INTO messages VALUES(-1,1,2,0);
         INSERT INTO learner_runs(chat_id,created_at,state) VALUES(-1,0,'running');
         CREATE TABLE core_prune_deletes(message_id);
         CREATE TRIGGER record_core_prune AFTER DELETE ON messages WHEN OLD.chat_id=-1 BEGIN
            INSERT INTO core_prune_deletes VALUES(OLD.message_id);
            INSERT INTO messages VALUES(-1,OLD.message_id+1,2,0);
         END;
         CREATE TRIGGER fail_learner_prune BEFORE UPDATE ON learner_runs
         BEGIN SELECT RAISE(ABORT,'injected prune failure'); END;",
    )
    .unwrap();
    let verifier = fixture.verifier.clone();
    let sweeper = tokio::spawn(async move { verifier.run_sweeper(Duration::from_millis(10)).await });
    wait_for(|| (count(&conn, "SELECT count(*) FROM core_prune_deletes") > 0).then_some(())).await;
    // Two later session transitions prove that the sweeper advanced past the next prune check.
    for (sid, user_id) in [("first", 901), ("second", 902)] {
        fixture
            .db
            .create_session(NewSession {
                sid,
                kind: "direct",
                chat_id: CHAT,
                chat_title: "Test",
                user_id,
                user_name: "Test",
                now: NOW - 60,
                expires_at: NOW - 1,
                query_id: None,
                user_chat_id: None,
                restore_perms: None,
            })
            .await
            .unwrap();
        wait_for(|| {
            conn.query_row("SELECT status<>'pending' FROM sessions WHERE sid=?", [sid], |row| {
                row.get::<_, bool>(0)
            })
            .unwrap()
            .then_some(())
        })
        .await;
    }
    sweeper.abort();
    assert!(sweeper.await.unwrap_err().is_cancelled());
    assert_eq!(count(&conn, "SELECT count(*) FROM core_prune_deletes"), 1);
    assert_eq!(count(&conn, "SELECT message_id FROM messages WHERE chat_id=-1"), 2);
}

// Each differential run creates its own random stamp per (chat, user) ban.
// Use the same stable symbol for that ban in the row and its verified Undo button.
pub(super) fn ban_stamp_symbol(chat: i64, user: i64) -> String {
    format!("<ban-{chat}-{user}>")
}

pub(super) fn table_snapshot(db: &Connection) -> BTreeMap<String, Vec<Vec<SqlValue>>> {
    let tables = db
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT GLOB 'learner_*'")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    tables
        .into_iter()
        .map(|name| {
            let filter = if name == "sqlite_sequence" {
                " WHERE name NOT GLOB 'learner_*'"
            } else {
                ""
            };
            let order = match name.as_str() {
                "join_rule_activity" => "chat_id, hour",
                "join_rule_holdout_reviews" => "rule_id, session_id",
                "teaching_commands" => "admin, command_id",
                "teaching_duplicates" => "scope, identity",
                "member_sweep_nominations" => "sweep_id, user_id",
                "status_evidence" => "scope, account",
                "status_withdrawals" => "scope, emoji",
                "status_pack_members" => "rule_id, emoji",
                "kick_teaching_sources" | "teaching_auto_originals" => "sample_id, account",
                "kick_teaching_withdrawals" => "scope, fingerprint",
                _ => "rowid",
            };
            let mut statement = db
                .prepare(&format!("SELECT * FROM \"{name}\"{filter} ORDER BY {order}"))
                .unwrap();
            let columns = statement.column_count();
            let snapshot_column = (name == "revisions").then(|| statement.column_index("snapshot").unwrap());
            let stamp_column = (name == "bans").then(|| statement.column_index("unban_stamp").unwrap());
            let mut stamps = HashSet::new();
            let rows = statement
                .query_map([], |row| {
                    (0..columns)
                        .map(|column| {
                            if Some(column) == stamp_column {
                                let Some(stamp) = row.get::<_, Option<i64>>(column)? else {
                                    return Ok(SqlValue::Null);
                                };
                                assert!(stamps.insert(stamp), "different bans reused an unban stamp");
                                Ok(SqlValue::Text(ban_stamp_symbol(
                                    row.get("chat_id")?,
                                    row.get("user_id")?,
                                )))
                            } else if Some(column) == snapshot_column {
                                // Each run serializes the same allowlist from a separately seeded HashSet.
                                let data: String = row.get(column)?;
                                let mut snapshot: Value = serde_json::from_str(&data).unwrap();
                                if let Some(allowlist) = snapshot["allowlist"].as_array_mut() {
                                    allowlist.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                                }
                                Ok(SqlValue::Text(snapshot.to_string()))
                            } else {
                                row.get(column)
                            }
                        })
                        .collect()
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            (name, rows)
        })
        .collect()
}

#[tokio::test]
async fn learner_shadow_is_differentially_invisible_outside_learner_tables() {
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let mut outcomes = Vec::new();
    for with_shadow in [false, true] {
        let path = directory.path().join(format!("{with_shadow}.db"));
        let f = Fixture::open_at("shadow", true, &ENABLED, &path).await;
        let db = Connection::open(path).unwrap();
        let pattern = serde_json::to_string(&spam::learned::Pattern::Term {
            term: canonical(PATTERNS[0]),
        })
        .unwrap();
        if with_shadow {
            db.execute("INSERT INTO learner_rules(pattern,category,state,created_at,shadow_until) VALUES(?,'sell','shadow',?,?)",
                params![pattern,NOW,NOW+72*3600]).unwrap();
        }
        let padded = format!("A regular message about next week's meeting {}", PATTERNS[0]);
        let clean = message(201, 912, &padded);
        f.dispatch("message", clean.clone()).await;
        f.dispatch("message", reply_to(message(202, ADMIN, "/kick"), clean))
            .await;
        if with_shadow {
            assert_eq!(count(&db, "SELECT outcome FROM learner_hits WHERE message_id=201"), 1);
        }
        f.dispatch("message", message(203, ADMIN, "/unban 912")).await;
        let promo = format!("{OFFER}\n{}", PATTERNS[0]);
        f.dispatch("message", message(204, 913, &promo)).await;
        let data = Fixture::callback_data(&f.card(), ":confirm");
        let case = f.case_for(&data).await;
        f.dispatch(
            "callback_query",
            callback(&data, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
        f.clock.advance(Duration::from_secs(700));
        f.dispatch("message", message(205, 914, &padded)).await;
        f.dispatch("message", message(206, 915, &promo)).await;
        let data = Fixture::callback_data(&f.card(), ":legit");
        let case = f.case_for(&data).await;
        f.dispatch(
            "callback_query",
            callback(&data, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;

        if with_shadow {
            assert_eq!(count(&db, "SELECT COUNT(*) FROM learner_hits"), 1);
            assert_eq!(count(&db, "SELECT outcome FROM learner_hits"), -1);
            assert_eq!(rule_states(&db), ["suspended"]);
        }
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM learner_examples WHERE message_id=201 AND label=-1"
            ),
            1
        );
        outcomes.push((table_snapshot(&db), f.api.wire.calls()));
    }
    let [(without_tables, without_calls), (with_tables, with_calls)] = outcomes.try_into().unwrap();
    assert!(without_tables.keys().eq(with_tables.keys()));
    for (table, rows) in without_tables {
        assert_eq!(rows, with_tables[&table], "{table}");
    }
    assert_eq!(without_calls, with_calls);
}
