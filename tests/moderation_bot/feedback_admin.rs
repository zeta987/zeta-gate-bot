use rusqlite::{Connection, params};

use super::join_rule_actions::SECOND_SOURCE;
use super::*;

const DAY: i64 = 86_400;

async fn fixture(path: &Path) -> Fixture {
    // Neither a shared teaching pool, an OpenAI key nor join-rule mining is required.
    let mut fixture = Fixture::open_at(
        "confirmed",
        true,
        &[
            ("ALLOWED_CHAT_IDS", "-100123,-100456,-100999"),
            ("LEARNER_MODE", "on"),
            ("JOIN_RULES", "off"),
            ("LLM_MODE", "assist"),
            ("LLM_PROVIDER", "gemini"),
            ("GEMINI_API_KEY", "test-only"),
        ],
        path,
    )
    .await;
    fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
    fixture.start_join_rule_learner();
    fixture
}

async fn reply(fixture: &Fixture, id: i64, actor: i64, command: &str) -> String {
    fixture
        .dispatch("message", learner::admin_command(id, actor, command))
        .await;
    let sent = fixture.calls("sendMessage");
    let mut replies = sent
        .iter()
        .filter(|body| body["chat_id"] == CARD_CHAT && body["reply_parameters"]["message_id"] == id);
    let response = replies.next().expect("a reply to the command");
    assert!(replies.next().is_none(), "one page per command");
    let text = response["text"].as_str().unwrap();
    assert!(text.encode_utf16().count() <= 4096);
    text.to_owned()
}

fn seed_profiles(conn: &Connection) {
    // Five removals over two days, five releases, one mature ordinary passer.
    conn.execute(
        "WITH RECURSIVE ids(u) AS (VALUES(101) UNION ALL SELECT u+1 FROM ids WHERE u<111)
         INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,
             join_has_username,join_name_kind,updated_at,expires_at)
         SELECT ?1,u,1,?2,?2,0,u>105,CASE WHEN u<=105 THEN 'promo' ELSE 'other' END,?2,?3 FROM ids",
        params![CHAT, NOW - 4 * DAY, NOW + DAY],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO learner_feedback_receipts(chat_id,user_id,episode,at,removed)
         SELECT chat_id,user_id,episode,?2-(user_id%2)*?3,user_id<=105
         FROM learner_member_features WHERE chat_id=?1 AND user_id BETWEEN 101 AND 110",
        params![CHAT, NOW - 60, DAY],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO bans(chat_id,user_id,banned_at,by_id)
         SELECT chat_id,user_id,at,?2 FROM learner_feedback_receipts WHERE chat_id=?1 AND removed=1",
        params![CHAT, ADMIN],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO members(chat_id,user_id,source,joined_at,updated_at)
         SELECT chat_id,user_id,'join',joined_at,updated_at FROM learner_member_features WHERE chat_id=?1 AND user_id=111",
        [CHAT],
    ).unwrap();
    conn.execute(
        "INSERT INTO learner_passer_history(chat_id,user_id,created_at,decided_at,has_session_risk)
         SELECT chat_id,user_id,joined_at,joined_at+30,0 FROM learner_member_features WHERE chat_id=?1 AND user_id=111",
        [CHAT],
    )
    .unwrap();
}

fn seed_messages(conn: &Connection) {
    for user in 201..=204 {
        let (label, state, body) = if user == 204 {
            (-1, "legit", "這裡分享最近學習模型的心得還有一些問題需要大家解答")
        } else {
            (1, "confirmed", "星河星際體驗禮包限量供應現在登記即可獲得專屬通行證")
        };
        let at = NOW - 60 - (user % 2) * DAY;
        let text = spam::learned::canonical(body);
        conn.execute(
            "INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at,decided_by,decided_at)
             VALUES(?1,?2,?2,1,0,'[]','review',?3,?4,?5,?4)",
            params![CHAT, user, state, at, ADMIN],
        ).unwrap();
        let case = conn.last_insert_rowid();
        let revision = json!({
            "chat_id":CHAT,"user_id":user,"message_id":user,"revision":1,
            "reasons":[{"code":"judge","points":0.0,"evidence":"gemini: 0.95"}],
            "snapshot":json!({"norm":text}).to_string()
        });
        conn.execute(
            "INSERT INTO case_revisions(case_id,revision_data) VALUES(?,?)",
            params![case, revision.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO learner_examples(case_id,chat_id,user_id,message_id,source,label,created_at,text)
             VALUES(?1,?2,?3,?3,'backfill',?4,?5,?6)",
            params![case, CHAT, user, label, at, text],
        )
        .unwrap();
    }
}

#[tokio::test]
async fn learned_feedback_recomputes_real_counts_with_gemini_only() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("feedback-admin.db");
    let fixture = fixture(&path).await;
    let conn = Connection::open(path).unwrap();
    seed_profiles(&conn);
    seed_messages(&conn);
    fixture
        .api
        .chat_admins
        .lock()
        .unwrap()
        .insert((SECOND_SOURCE, CENTER_ADMIN));
    // An observed group precedes an enabled group with no training data.
    let text = reply(&fixture, 401, CENTER_ADMIN, "/learned feedback").await;
    for expected in [
        "近 30 天自學回饋（第 1／2 頁）",
        "群組 -100123",
        "姓名自動封鎖未啟用",
        "姓名學習可用的人工拒絕 0 人，已自動封鎖 0 人",
        "有效移除 5 人、人工放行 5 人、正常對照 1 人",
        "自動組合審核規則 1 條",
        "姓名含廣告詞組＋無使用者名稱",
        "群內訊息規則 1 條",
        "Gemini 正樣本 3 則、負樣本 1 則",
        "下一頁 /learned feedback 2",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    assert!(!text.contains("-100456") && !text.contains("星河星際") && !text.contains("學習模型的心得"));
    conn.execute(
        "UPDATE learner_member_features SET reversed_at=?1 WHERE chat_id=?2 AND user_id=101",
        [NOW, CHAT],
    )
    .unwrap();
    conn.execute(
        "UPDATE cases SET state='undone' WHERE chat_id=?1 AND user_id=201",
        [CHAT],
    )
    .unwrap();
    conn.execute("UPDATE learner_state SET paused=1 WHERE id=1", [])
        .unwrap();
    let updated = reply(&fixture, 402, CENTER_ADMIN, "/learned feedback 1").await;
    for expected in [
        "已暫停送審",
        "有效移除 4 人",
        "自動組合審核規則 0 條",
        "群內訊息規則 0 條",
        // Undoing 201 withdraws a positive. Only 204 has a legitimate verdict.
        "Gemini 正樣本 2 則、負樣本 1 則",
    ] {
        assert!(updated.contains(expected), "{updated}");
    }
}

#[tokio::test]
async fn learned_feedback_pages_hide_revoked_groups_and_require_both_roles() {
    let fixture = fixture(Path::new(":memory:")).await;
    let denied = reply(&fixture, 501, ADMIN, "/learned feedback").await;
    assert_eq!(denied, texts::ADMIN_ONLY_COMMAND);
    fixture
        .api
        .chat_admins
        .lock()
        .unwrap()
        .insert((SECOND_SOURCE, CENTER_ADMIN));
    let first = reply(&fixture, 502, CENTER_ADMIN, "/learned@fixture_gate_bot feedback").await;
    assert!(first.contains("第 1／2 頁") && first.contains("-100456") && !first.contains("-100123"));
    let second = reply(&fixture, 503, CENTER_ADMIN, "/learned feedback 2").await;
    assert!(second.contains("第 2／2 頁") && second.contains("-100123") && !second.contains("-100456"));
    fixture
        .api
        .chat_admins
        .lock()
        .unwrap()
        .remove(&(SECOND_SOURCE, CENTER_ADMIN));
    let only = reply(&fixture, 504, CENTER_ADMIN, "/learned feedback").await;
    assert!(only.contains("第 1／1 頁") && only.contains("-100123") && !only.contains("-100456"));
    let invalid = reply(&fixture, 505, CENTER_ADMIN, "/learned feedback 2").await;
    assert!(invalid.contains("頁碼") && !invalid.contains("群組 -"));
    fixture.api.chat_admins.lock().unwrap().remove(&(CHAT, CENTER_ADMIN));
    let none = reply(&fixture, 506, CENTER_ADMIN, "/learned feedback").await;
    assert_eq!(none, "目前沒有可查閱的來源群。");
}

#[tokio::test]
async fn learned_feedback_preserves_regular_list_and_rejects_invalid_pages() {
    let fixture = fixture(Path::new(":memory:")).await;
    for (id, command) in [(601, "/learned"), (602, "/learned 2"), (603, "/learned other")] {
        let text = reply(&fixture, id, CENTER_ADMIN, command).await;
        assert!(text.contains("已學習的規則") && text.contains("/learned feedback"));
        assert!(!text.contains("有效移除"));
    }
    let invalid = reply(&fixture, 604, CENTER_ADMIN, "/learned feedback 0").await;
    assert!(invalid.contains("頁碼") && !invalid.contains("已學習的規則"));
}
