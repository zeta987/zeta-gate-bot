use super::*;
use tempfile::TempDir;
use zeta_gate::judge::{Judge, JudgeInput, JudgeOutcome, provider::BoxFuture};

const HQ: i64 = -100999;
const OWNER: i64 = 51;
const NEXT: i64 = 52;
const POOL: &str = "-100111,-100222";
const JPEG: &[u8] = b"\xff\xd8\xffselected";

type Assessment = (JudgeInput, Option<(&'static str, Vec<u8>)>);

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<Assessment>>,
    slow_started: tokio::sync::Notify,
    hold_next: std::sync::atomic::AtomicBool,
    resume: tokio::sync::Notify,
}

impl Judge for Recorder {
    fn assess<'a>(&'a self, _: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
        panic!("teaching commands must not enter ordinary assessment")
    }

    fn assess_supplement<'a>(
        &'a self,
        _: &'a JudgeInput,
        _: zeta_gate::judge::Supplement<'a>,
    ) -> BoxFuture<'a, JudgeOutcome> {
        panic!("teaching commands must not submit profiles or sticker previews")
    }

    fn assess_teaching<'a>(
        &'a self,
        input: &'a JudgeInput,
        media: Option<(&'static str, &'a [u8])>,
    ) -> BoxFuture<'a, JudgeOutcome> {
        self.calls
            .lock()
            .unwrap()
            .push((input.clone(), media.map(|(mime, bytes)| (mime, bytes.to_vec()))));
        Box::pin(async move {
            if self.hold_next.swap(false, std::sync::atomic::Ordering::Relaxed) {
                self.slow_started.notify_one();
                self.resume.notified().await;
                return JudgeOutcome::Verdict {
                    provider: "gemini".into(),
                    p_spam: 1.0,
                };
            }
            if input.text == "timeout" {
                self.slow_started.notify_one();
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            if input.text == "refusal" {
                JudgeOutcome::Refused {
                    provider: "gemini".into(),
                }
            } else {
                JudgeOutcome::Verdict {
                    provider: "gemini".into(),
                    p_spam: if input.text == "zero" { 0.0 } else { 1.0 },
                }
            }
        })
    }
}

async fn setup(provider: &str, pools: &str) -> (Harness, Arc<Recorder>, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("fixture.db")).await.unwrap();
    let mut h = Harness::with_config(
        db,
        &[
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222,-100333,-100444"),
            ("SHARED_CONFIRMATION_GROUPS", pools),
            ("LLM_MODE", "assist"),
            ("LLM_PROVIDER", provider),
            ("LLM_TIMEOUT_MS", "5"),
        ],
    )
    .await;
    h.api
        .chats
        .lock()
        .unwrap()
        .insert(HQ, json!({"id":HQ,"type":"supergroup"}));
    let judge = Arc::new(Recorder::default());
    h.dispatcher = h.dispatcher.with_judge(judge.clone());
    (h, judge, dir)
}

async fn offline_teaching(db: Db, pool: &str) -> Harness {
    let h = Harness::with_config(
        db,
        &[
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222,-100333,-100444,-100999"),
            ("SHARED_CONFIRMATION_GROUPS", pool),
        ],
    )
    .await;
    h.api
        .chats
        .lock()
        .unwrap()
        .insert(HQ, json!({"id":HQ,"type":"supergroup"}));
    h
}

async fn assert_saved(h: Harness, dir: &TempDir, expected: &[(&str, Option<f32>)]) {
    h.db.close().await.unwrap();
    let db = rusqlite::Connection::open(dir.path().join("fixture.db")).unwrap();
    let rows = db
        .prepare("SELECT mode,score FROM teaching_samples ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<f32>>(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rows.len(), expected.len());
    for ((mode, score), &sample) in rows.iter().zip(expected) {
        assert_eq!((mode.as_str(), *score), sample);
    }
}

fn owners(h: &Harness, sequence: &[i64]) {
    for &id in sequence {
        h.api.transport.push_result(
            "getChatAdministrators",
            Ok(json!([member(id, "creator"), admin(ADMIN, false, true)])),
        );
    }
}

fn post(h: &mut Harness, actor: i64, text: &str) -> Value {
    let mut message = h.message(actor, text);
    message["chat"] = json!({"id":HQ,"type":"supergroup"});
    message
}

fn private_material(h: &mut Harness, actor: i64, id: i64) -> Value {
    let mut message = h.message(actor, &format!("/start material_{id}"));
    message["chat"] = json!({"id":actor,"type":"private"});
    message
}

async fn submit(h: &mut Harness, actor: i64, text: &str, sequence: &[i64]) -> String {
    let command = post(h, actor, text);
    owners(h, sequence);
    let index = h.calls("sendMessage").len();
    h.update("message", command).await;
    h.calls("sendMessage")[index]["text"].as_str().unwrap().to_owned()
}

fn photo(h: &mut Harness) -> Value {
    let mut command = post(h, OWNER, "/teachall@gate_bot selected caption");
    command["caption"] = command["text"].take();
    command["caption_entities"] = command["entities"].take();
    command["photo"] = json!([{"file_id":"photo","file_unique_id":"selected"}]);
    h.api.transport.push_result(
        "getFile",
        Ok(json!({"file_unique_id":"selected","file_path":"photos/fixture.jpg"})),
    );
    h.api.transport.push_download(Some(JPEG.to_vec()));
    command
}

#[tokio::test]
async fn only_the_selected_body_or_forwarded_reply_and_its_attachment_reach_teaching() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let mut unrelated = post(&mut h, NEWBIE, "unselected https://example.org/private");
    unrelated["photo"] = json!([{"file_id":"unselected","file_unique_id":"unselected"}]);
    let mut direct = post(&mut h, OWNER, "/teachall@GATE_BOT selected body");
    direct["reply_to_message"] = unrelated.clone();
    owners(&h, &[OWNER, OWNER]);
    h.update("message", direct).await;
    assert!(h.calls("getFile").is_empty());

    let mut forwarded = post(&mut h, NEWBIE, "selected link");
    forwarded["forward_origin"] = json!({"type":"hidden_user","sender_user_name":"Private Sender","date":NOW});
    forwarded["quote"] = json!({"text":"unselected quote"});
    forwarded["reply_to_message"] = unrelated.clone();
    forwarded["entities"] = json!([{"type":"text_link","offset":9,"length":4,"url":"https://example.org/selected"}]);
    let mut reply = post(&mut h, OWNER, "/teachall");
    reply["reply_to_message"] = forwarded;
    owners(&h, &[OWNER, OWNER]);
    h.update("message", reply).await;
    assert!(h.calls("getFile").is_empty());

    let mut caption = photo(&mut h);
    caption["reply_to_message"] = unrelated;
    owners(&h, &[OWNER, OWNER, OWNER]);
    h.update("message", caption).await;
    assert_eq!(h.calls("getFile").len(), 1);
    assert_eq!(
        *judge.calls.lock().unwrap(),
        [
            (
                JudgeInput {
                    text: "selected body".into(),
                    ..Default::default()
                },
                None
            ),
            (
                JudgeInput {
                    text: "selected link".into(),
                    destinations: vec!["https://example.org/selected".into()],
                    ..Default::default()
                },
                None
            ),
            (
                JudgeInput {
                    text: "selected caption".into(),
                    ..Default::default()
                },
                Some(("image/jpeg", JPEG.to_vec()))
            ),
        ]
    );
    assert_saved(h, &dir, &[("blacklist", None), ("teach", Some(1.0))].repeat(3)).await;
}

#[tokio::test]
async fn teaching_requires_a_direct_fresh_command_in_the_private_review_group() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    owners(&h, &[OWNER, OWNER]);
    let mut edited = post(&mut h, OWNER, "/teachall example");
    h.update("edited_message", edited.clone()).await;
    edited["edit_date"] = json!(NOW);
    h.update("message", edited).await;
    for (key, value) in [
        ("chat", json!({"id":-100555,"type":"supergroup"})),
        ("chat", json!({"id":CHAT,"type":"group"})),
        ("chat", json!({"id":OWNER,"type":"private"})),
        ("chat", json!({"id":HQ,"type":"supergroup","username":"public_fixture"})),
        ("sender_chat", json!({"id":HQ,"type":"supergroup"})),
        ("via_bot", user(42)),
        (
            "forward_origin",
            json!({"type":"user","sender_user":user(NEXT),"date":NOW}),
        ),
        ("from", json!({"id":OWNER,"is_bot":true})),
    ] {
        let mut command = post(&mut h, OWNER, "/teachall example");
        command[key] = value;
        h.update("message", command).await;
    }
    assert!(h.calls("getChatAdministrators").is_empty());
    h.api.chats.lock().unwrap().get_mut(&HQ).unwrap()["active_usernames"] = json!(["public_fixture"]);
    let command = post(&mut h, OWNER, "/teachall example");
    h.update("message", command).await;
    assert!(h.ids("getChat", "chat_id").contains(&HQ));
    assert!(h.calls("getChatAdministrators").is_empty());
    assert!(judge.calls.lock().unwrap().is_empty());
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn invalid_replies_do_not_trigger_file_or_model_calls() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    for (key, value) in [
        ("chat", chat()),
        ("has_protected_content", json!(true)),
        ("text", json!("a".repeat(4097))),
        (
            "document",
            json!({"file_id":"pdf","file_unique_id":"pdf","mime_type":"application/pdf"}),
        ),
        (
            "photo",
            json!([{"file_id":"large","file_unique_id":"large","file_size":8388609}]),
        ),
    ] {
        let mut sample = post(&mut h, NEWBIE, "example");
        if matches!(key, "document" | "photo") {
            sample["caption"] = sample["text"].take();
        }
        sample[key] = value;
        let mut command = post(&mut h, OWNER, "/teachall");
        command["reply_to_message"] = sample;
        owners(&h, &[OWNER]);
        h.update("message", command).await;
    }
    assert_eq!(h.ids("getChatAdministrators", "chat_id"), [HQ; 5]);
    assert!(h.calls("getFile").is_empty());
    assert!(judge.calls.lock().unwrap().is_empty());
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn manual_quotes_never_expand_to_the_full_reply_or_its_attachment() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let mut sample = photo(&mut h);
    sample["caption"] = json!("private link chosen");
    sample["caption_entities"] =
        json!([{"type":"text_link","offset":8,"length":4,"url":"https://example.org/private"}]);
    for text in ["/teachall", "/teachall@gate_bot"] {
        let mut command = post(&mut h, OWNER, text);
        command["reply_to_message"] = sample.clone();
        command["quote"] = json!({"text":"chosen","position":13,"is_manual":true});
        owners(&h, &[OWNER]);
        h.update("message", command).await;
    }
    let responses = h.calls("sendMessage");
    assert_eq!(responses.len(), 2);
    for response in responses {
        let guidance = response["text"].as_str().unwrap();
        assert!(
            guidance.contains("貼在指令後面") && !guidance.contains("private"),
            "{guidance}"
        );
    }
    assert!(h.calls("getFile").is_empty());
    assert!(judge.calls.lock().unwrap().is_empty());
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn only_one_human_owner_may_submit_and_transfer_stops_pending_work() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    for roster in [
        json!([member(OWNER, "creator"), member(NEXT, "creator")]),
        json!([{"status":"creator","user":{"id":OWNER,"is_bot":true}}]),
        json!([admin(OWNER, false, true)]),
    ] {
        h.api.transport.push_result("getChatAdministrators", Ok(roster));
        submit(&mut h, OWNER, "/teachall example", &[]).await;
    }
    let caption = photo(&mut h);
    owners(&h, &[OWNER, NEXT]);
    h.update("message", caption).await;
    assert_eq!(h.calls("getFile").len(), 1);
    assert!(judge.calls.lock().unwrap().is_empty());
    submit(&mut h, OWNER, "/teachall submitted before transfer", &[OWNER, NEXT]).await;
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn ambiguous_or_missing_target_pool_disables_teaching() {
    for pools in ["", "-100111,-100222;-100333,-100444"] {
        let (mut h, judge, dir) = setup("gemini", pools).await;
        for text in [
            "/teachall example",
            "/teachall list",
            "/teachall remove 1",
            "/teachstatus 43",
        ] {
            let reply = submit(&mut h, OWNER, text, &[OWNER]).await;
            assert!(reply.contains("唯一的共用群組清單"), "{reply}");
        }
        assert!(judge.calls.lock().unwrap().is_empty());
        assert_saved(h, &dir, &[]).await;
    }
}

#[tokio::test]
async fn retired_commands_only_explain_migration_without_collecting_or_assessing_material() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let denied = submit(&mut h, NEXT, "/blacklist list", &[OWNER]).await;
    assert!(denied.contains("現任群主") && !denied.contains("/teachall"), "{denied}");
    for text in [
        "/teach private example",
        "/blacklist@gate_bot https://example.org/offer",
        "/black private example",
        "/teach list",
    ] {
        let notice = submit(&mut h, OWNER, text, &[OWNER]).await;
        assert!(
            notice.contains("<code>/teachall</code>") && notice.contains("本次未處理"),
            "{notice}"
        );
        assert!(notice.contains("Google") && !notice.contains("private") && !notice.contains("example.org"));
    }
    let material = photo(&mut h);
    let mut legacy = post(&mut h, OWNER, "/blacklist");
    legacy["reply_to_message"] = material;
    owners(&h, &[OWNER]);
    h.update("message", legacy).await;
    assert_eq!(h.texts().matches("本次未處理").count(), 5);
    assert!(judge.calls.lock().unwrap().is_empty());
    assert!(h.calls("getFile").is_empty());
    assert!(h.calls("banChatMember").is_empty());
    assert!(h.calls("restrictChatMember").is_empty());
    let commands: i64 = rusqlite::Connection::open(dir.path().join("fixture.db"))
        .unwrap()
        .query_row("SELECT count(*) FROM teaching_commands", [], |row| row.get(0))
        .unwrap();
    assert_eq!(commands, 0);
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn teachall_without_a_decision_service_matches_locally_until_withdrawal() {
    const COPY: &str = "初夏的海風掠過白色石階，沿著小徑可以看見整片藍色花田，黃昏時分記得帶上相機。";
    for assist in [false, true] {
        // No provider keys or injected judge, including when assist was requested.
        let mut settings = vec![
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222,-100999"),
            ("SHARED_CONFIRMATION_GROUPS", POOL),
            ("MODERATION_MODE", "enforce"),
        ];
        if assist {
            settings.push(("LLM_MODE", "assist"));
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.db");
        let mut h = Harness::with_config(Db::open(&path).await.unwrap(), &settings).await;
        h.api
            .chats
            .lock()
            .unwrap()
            .insert(HQ, json!({"id":HQ,"type":"supergroup"}));
        let add = post(&mut h, OWNER, &format!("/teachall {COPY}"));
        owners(&h, &[OWNER, OWNER, OWNER]);
        h.update("message", add.clone()).await;
        h.update("message", add.clone()).await;
        let replies = h.calls("sendMessage");
        let saved = replies[0]["text"].as_str().unwrap();
        assert!(
            saved.contains("文字") && saved.contains("這段文字只比對貼文。"),
            "{saved}"
        );
        assert!(saved.contains("未啟用 Gemini 評分，已保留本機特徵。"), "{saved}");
        assert!(!saved.contains("未提供有效分數") && !saved.contains("樣本分數"));
        assert!(saved.contains("/teachall remove 2") && saved.contains("2 群共用"));
        assert_eq!(replies[1]["text"], "這則指令已處理過，未重複執行。");
        assert!(h.calls("banChatMember").is_empty());
        let list = submit(&mut h, OWNER, "/teachall list", &[OWNER]).await;
        for label in ["1 筆", "#2　文字", "黑名單 ·", "教學 ·", "未評分", "手動重複 0 次"] {
            assert!(list.contains(label), "{list}");
        }
        assert!(!list.contains("#1") && !list.contains("教學 #2") && !list.contains(COPY));
        let counts: (i64, i64) =
            rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap()
                .query_row("SELECT count(*), count(score) FROM teaching_samples", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .unwrap();
        assert_eq!(counts, (2, 0));

        // The same ordinary text from a second member stops matching after withdrawal.
        for id in [61, 62] {
            h.db.record_join(CHAT, id, NOW - 1200, "join", None, "Example")
                .await
                .unwrap();
        }
        h.send(61, COPY).await;
        assert_eq!(h.ids("banChatMember", "user_id"), [61]);
        let removed = submit(&mut h, OWNER, "/teachall remove 2", &[OWNER, OWNER]).await;
        assert!(removed.contains("已撤回合併編號 #2"), "{removed}");
        owners(&h, &[OWNER]);
        h.update("message", add).await;
        h.send(62, COPY).await;
        assert_eq!(h.ids("banChatMember", "user_id"), [61]);
        assert!(h.calls("unbanChatMember").is_empty());
        assert_saved(h, &dir, &[]).await;
    }
}

#[tokio::test]
async fn teachall_without_a_judge_distinguishes_a_standalone_url_from_a_photo_with_the_same_caption() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = offline_teaching(Db::open(dir.path().join("fixture.db")).await.unwrap(), POOL).await;
    let url = "https://example.org/offer";
    let link = submit(&mut h, OWNER, &format!("/teachall {url}"), &[OWNER, OWNER]).await;
    assert!(
        link.contains("單一網址／帳號") && link.contains("貼文和入群簡介都會比對這個網址或帳號"),
        "{link}"
    );
    let mut image = photo(&mut h);
    image["caption"] = json!(format!("/teachall@gate_bot {url}"));
    owners(&h, &[OWNER, OWNER]);
    h.update("message", image).await;
    let replies = h.calls("sendMessage");
    let caption = replies[1]["text"].as_str().unwrap();
    assert!(
        caption.contains("圖片") && !caption.contains("貼文和入群簡介都會比對這個網址或帳號"),
        "{caption}"
    );
    assert_eq!(h.calls("getFile").len(), 1);
    assert_eq!(h.texts().matches("未啟用 Gemini 評分").count(), 2);
    owners(&h, &[OWNER, OWNER]);
    let request = private_material(&mut h, OWNER, 2);
    h.update("message", request).await;
    let view = h.calls("sendMessage").pop().unwrap();
    assert_eq!(view["chat_id"], OWNER);
    assert!(
        view["text"]
            .as_str()
            .unwrap()
            .starts_with(&format!("共用素材 #2 · 網址／帳號\n\n{url}"))
    );
    assert_saved(
        h,
        &dir,
        &[
            ("blacklist", None),
            ("teach", None),
            ("blacklist", None),
            ("teach", None),
        ],
    )
    .await;
}

#[tokio::test]
async fn teachall_scores_the_attachment_once_and_shows_one_withdrawal_id() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let mut command = photo(&mut h);
    command["reply_to_message"] = post(&mut h, NEWBIE, "ignored");
    owners(&h, &[OWNER, OWNER, OWNER, OWNER]);
    h.update("message", command.clone()).await;
    h.update("message", command).await;
    assert_eq!(h.calls("getFile").len(), 1);
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_eq!(judge.calls.lock().unwrap()[0].0.text, "selected caption");
    let reply = h.texts();
    assert!(
        reply.contains("合併編號 #2") && reply.contains("/teachall remove 2"),
        "{reply}"
    );
    assert_eq!(reply.matches("/teachall remove ").count(), 1);
    assert!(!reply.contains("#1") && !reply.contains("/blacklist") && !reply.contains("/teach "));
    assert!(reply.contains("已處理過"), "{reply}");
    let repeat = photo(&mut h);
    owners(&h, &[OWNER, OWNER]);
    h.update("message", repeat.clone()).await;
    assert!(h.texts().contains("沿用 Gemini 分數"));
    assert_eq!(h.calls("getFile").len(), 2);
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    // Matching Telegram metadata is insufficient when the downloaded content differs.
    let mut changed = repeat;
    changed["message_id"] = json!(h.id + 1);
    h.api.transport.push_result(
        "getFile",
        Ok(json!({"file_unique_id":"selected","file_path":"photos/fixture.jpg"})),
    );
    h.api.transport.push_download(Some(b"\xff\xd8\xffchanged".to_vec()));
    owners(&h, &[OWNER, OWNER, OWNER]);
    h.update("message", changed).await;
    assert_eq!(h.calls("getFile").len(), 3);
    assert_eq!(judge.calls.lock().unwrap().len(), 2);
    assert!(h.calls("banChatMember").is_empty());
    assert_saved(h, &dir, &[("blacklist", None), ("teach", Some(1.0))].repeat(2)).await;
}

#[tokio::test]
async fn teachall_reuses_existing_entries_and_preserves_local_matching_on_refusal() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let sample = post(&mut h, NEWBIE, "refusal");
    let mut reply = post(&mut h, OWNER, "/teachall");
    reply["reply_to_message"] = sample;
    owners(&h, &[OWNER, OWNER]);
    h.update("message", reply).await;
    let response = submit(&mut h, OWNER, "/teachall refusal", &[OWNER, OWNER]).await;
    assert_eq!(response.matches("已在清單中").count(), 1);
    assert!(
        response.contains("未提供有效分數") && response.contains("永久封鎖") && !response.contains("只用於送審"),
        "{response}"
    );
    assert_eq!(judge.calls.lock().unwrap().len(), 2);
    assert_saved(h, &dir, &[("blacklist", None), ("teach", None)]).await;
}

#[tokio::test]
async fn teachall_cannot_write_after_transfer_or_treat_management_as_an_example() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    assert!(
        submit(&mut h, OWNER, "/teachall list", &[OWNER])
            .await
            .contains("沒有素材")
    );
    assert!(
        submit(&mut h, OWNER, "/teachall remove 1", &[OWNER, OWNER])
            .await
            .contains("找不到")
    );
    for invalid in [
        "/teachall remove 1 extra",
        "/teachall remove blacklist",
        "/teachall remove teach 2 extra",
    ] {
        let response = submit(&mut h, OWNER, invalid, &[OWNER]).await;
        assert!(response.contains("/teachall list"), "{invalid}: {response}");
    }
    let reply = submit(&mut h, OWNER, "/teachall selected", &[OWNER, NEXT]).await;
    assert!(reply.contains("現任群主"), "{reply}");
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn manual_zero_is_reused_and_duplicates_count_once_per_command() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let original = submit(&mut h, OWNER, "/teachall zero", &[OWNER, OWNER]).await;
    assert!(
        original.contains("0.0000") && original.contains("已加入黑名單與教學清單"),
        "{original}"
    );
    let duplicate = post(&mut h, OWNER, "/teachall zero");
    owners(&h, &[OWNER, OWNER, OWNER]);
    h.update("message", duplicate.clone()).await;
    h.update("message", duplicate).await;
    assert!(h.texts().contains("沿用 Gemini 分數 0.0000") && h.texts().contains("已處理過"));
    let list = submit(&mut h, OWNER, "/teachall list", &[OWNER]).await;
    assert!(
        list.contains("1 筆") && list.contains("手動重複 1 次") && list.contains("自動來源 0"),
        "{list}"
    );
    assert!(
        list.contains("#2　文字") && list.contains("Gemini 0.0000") && !list.contains("zero"),
        "{list}"
    );
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_saved(h, &dir, &[("blacklist", None), ("teach", Some(0.0))]).await;
}

#[tokio::test(start_paused = true)]
async fn combined_list_sends_every_material_by_default_and_honours_explicit_pages() {
    let (mut h, judge, _dir) = setup("gemini", POOL).await;
    for i in 1..=9 {
        let actor = if i <= 5 { OWNER } else { NEXT };
        let response = submit(&mut h, actor, &format!("/teachall fixture-{i}"), &[actor, actor]).await;
        assert!(response.contains("合併編號"), "{response}");
    }
    let before = h.calls("sendMessage").len();
    let first = submit(&mut h, 53, "/teachall list", &[53, 53]).await;
    assert!(first.contains("9 筆") && !first.contains("下一頁"), "{first}");
    assert_eq!(first.matches("自動來源 0").count(), 8);
    assert!(!first.contains("fixture-") && !first.contains("#2　"));
    let sent = h.calls("sendMessage");
    assert_eq!(sent.len(), before + 2);
    let explicit = submit(&mut h, 53, "/teachall list 1", &[53]).await;
    assert!(explicit.contains("/teachall list 2"), "{explicit}");
    assert_eq!(h.calls("sendMessage").len(), before + 3);
    let last = submit(&mut h, 53, "/teachall list 2", &[53]).await;
    assert_eq!(sent[before + 1]["text"], last);
    assert_eq!(last.matches("自動來源 0").count(), 1);
    assert!(
        last.contains("#2　") && !last.contains("下一頁") && !last.contains("fixture-"),
        "{last}"
    );
    let outside = submit(&mut h, 53, "/teachall list 3", &[53]).await;
    assert!(outside.contains("共有 2 頁"), "{outside}");
    let search = submit(&mut h, 53, "/teachall list fixture-3", &[53]).await;
    assert!(search.contains("1 筆") && search.contains("#6　") && !search.contains("fixture-"));
    let before = h.calls("sendMessage").len();
    submit(&mut h, 54, "/teachall list", &[54, NEXT]).await;
    let sent = h.calls("sendMessage");
    assert_eq!(sent.len(), before + 2);
    let denied = sent.last().unwrap()["text"].as_str().unwrap();
    assert!(denied.contains("現任群主") && !denied.contains("material_"));
    assert_eq!(judge.calls.lock().unwrap().len(), 9);
}

#[tokio::test(start_paused = true)]
async fn offline_search_filters_before_paging_and_never_echoes_material_or_keywords() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.db");
    let mut h = offline_teaching(Db::open(&path).await.unwrap(), POOL).await;
    for i in 1..=10 {
        let actor = if i <= 5 { OWNER } else { NEXT };
        let body = match i {
            1 => "Blue Lake 藍色花田 74129 https://example.org/stone-path".to_owned(),
            10 => "unrelated fixture".to_owned(),
            _ => format!("Blue Lake 景點 {i}"),
        };
        let saved = submit(&mut h, actor, &format!("/teachall {body}"), &[actor, actor]).await;
        assert!(saved.contains("未啟用 Gemini 評分"), "{saved}");
    }
    let denied = submit(&mut h, 54, "/teachall list 藍色", &[OWNER]).await;
    assert!(denied.contains("現任群主") && !denied.contains("material_"));
    let before = h.calls("sendMessage").len();
    let first = submit(&mut h, 53, "/teachall list lue Lak", &[53, 53]).await;
    assert!(first.contains("9 筆") && first.contains("1/2"), "{first}");
    assert!(!first.contains("下一頁"));
    assert_eq!(first.matches("私訊查看").count(), 8);
    assert!(!first.contains("material_20") && !first.contains("material_2\""));
    let sent = h.calls("sendMessage");
    assert_eq!(sent.len(), before + 2);
    let second = sent[before + 1]["text"].as_str().unwrap();
    assert!(second.contains("2/2") && second.contains("material_2\""));
    assert_eq!(second.matches("私訊查看").count(), 1);
    assert!(sent[before..].iter().all(|body| body["reply_parameters"].is_null()));
    for query in ["2 lue Lak", "色花", "stone-path", "1 74129"] {
        let result = submit(&mut h, 53, &format!("/teachall list {query}"), &[53]).await;
        assert_eq!(result.matches("私訊查看").count(), 1, "{result}");
        assert!(
            result.contains("<a href=\"https://t.me/gate_bot?start=material_2\">私訊查看</a>"),
            "{result}"
        );
        assert!(result.contains(if query.starts_with("2 ") { "2/2" } else { "1 筆" }));
    }
    let empty = submit(&mut h, 54, "/teachall list 沒有這筆素材", &[54]).await;
    assert!(empty.contains("查無符合的原文") && !empty.contains("material_"));
    let replies = h.texts();
    for hidden in [
        "Blue Lake",
        "lue Lak",
        "色花",
        "74129",
        "example.org",
        "stone-path",
        "沒有這筆素材",
    ] {
        assert!(!replies.contains(hidden), "{hidden}");
    }
    let commands: i64 = rusqlite::Connection::open(path)
        .unwrap()
        .query_row("SELECT count(*) FROM teaching_commands", [], |row| row.get(0))
        .unwrap();
    assert_eq!(commands, 10);
    assert_saved(h, &dir, &[("blacklist", None), ("teach", None)].repeat(10)).await;
}

#[tokio::test]
async fn original_survives_a_restart_but_requires_the_live_owner_current_pool_and_combined_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.db");
    let mut h = offline_teaching(Db::open(&path).await.unwrap(), POOL).await;
    let body = "花田 <藍色> & 湖畔 https://example.org/private-route";
    submit(&mut h, OWNER, &format!("/teachall {body}"), &[OWNER, OWNER]).await;
    let list = submit(&mut h, OWNER, "/teachall list 花田", &[OWNER]).await;
    assert!(list.contains("https://t.me/gate_bot?start=material_2"));
    assert!(!list.contains("花田") && !list.contains("private-route"));
    h.db.close().await.unwrap();

    // No original Telegram message exists in this fresh transport.
    let mut h = offline_teaching(Db::open(&path).await.unwrap(), POOL).await;
    let mut forwarded = private_material(&mut h, OWNER, 2);
    forwarded["forward_origin"] = json!({"type":"user","date":NOW,"sender_user":user(NEXT)});
    h.update("message", forwarded).await;
    assert!(h.calls("getChatAdministrators").is_empty());
    for (actor, roster) in [(NEXT, &[OWNER][..]), (OWNER, &[OWNER, NEXT]), (OWNER, &[NEXT])] {
        owners(&h, roster);
        let request = private_material(&mut h, actor, 2);
        h.update("message", request).await;
        assert!(h.calls("sendMessage").is_empty());
    }
    assert_eq!(h.calls("getChatAdministrators").len(), 4);
    owners(&h, &[NEXT, NEXT]);
    let request = private_material(&mut h, NEXT, 2);
    h.update("message", request).await;
    let replies = h.calls("sendMessage");
    assert_eq!(replies.len(), 1);
    let original = &replies[0];
    assert_eq!(original["chat_id"], NEXT);
    assert!(original["parse_mode"].is_null());
    assert_eq!(original["link_preview_options"]["is_disabled"], true);
    let text = original["text"].as_str().unwrap();
    assert!(text.contains("共用素材 #2 · 文字") && text.contains(body), "{text}");
    assert!(!text.contains("/teachall"));
    assert!(h.calls("forwardMessage").is_empty() && h.calls("copyMessage").is_empty());

    let mut other = offline_teaching(h.db.clone(), "-100333,-100444").await;
    owners(&other, &[NEXT]);
    let wrong_pool = private_material(&mut other, NEXT, 2);
    other.update("message", wrong_pool).await;
    assert!(other.texts().contains("無法查看原文") && !other.texts().contains("花田"));
    let other_list = submit(&mut other, NEXT, "/teachall list 花田", &[NEXT]).await;
    assert!(other_list.contains("查無符合的原文") && !other_list.contains("material_"));

    // The hidden blacklist row is not a second way to access the material.
    owners(&h, &[NEXT]);
    let old_id = private_material(&mut h, NEXT, 1);
    h.update("message", old_id).await;
    assert!(
        h.calls("sendMessage")[1]["text"]
            .as_str()
            .unwrap()
            .contains("無法查看原文")
    );
    let removed = submit(&mut h, NEXT, "/teachall remove 2", &[NEXT, NEXT]).await;
    assert!(removed.contains("已撤回"));
    owners(&h, &[NEXT]);
    let revoked = private_material(&mut h, NEXT, 2);
    h.update("message", revoked).await;
    assert_eq!(h.texts().matches("無法查看原文").count(), 2);
    assert_eq!(h.texts().matches("花田").count(), 1);
    let originals: i64 = rusqlite::Connection::open(path)
        .unwrap()
        .query_row("SELECT count(*) FROM teaching_manual_originals", [], |row| row.get(0))
        .unwrap();
    assert_eq!(originals, 0);
}

#[tokio::test]
async fn caption_and_hidden_url_are_searchable_but_a_bare_photo_has_no_original() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.db");
    let mut h = offline_teaching(Db::open(&path).await.unwrap(), POOL).await;
    let url = "https://example.org/hidden-route";
    let mut captioned = photo(&mut h);
    captioned["caption"] = json!("/teachall@gate_bot 海邊花田");
    captioned["caption_entities"].as_array_mut().unwrap().push(json!({
        "type":"text_link", "url":url, "offset":"/teachall@gate_bot ".encode_utf16().count(), "length":4
    }));
    let mut bare = photo(&mut h);
    bare["caption"] = json!("/teachall@gate_bot");
    owners(&h, &[OWNER; 4]);
    h.update("message", captioned).await;
    h.update("message", bare).await;
    let all = submit(&mut h, OWNER, "/teachall list", &[OWNER]).await;
    assert!(
        all.contains("2 筆") && all.contains("僅指紋") && !all.contains("material_4"),
        "{all}"
    );
    for keyword in ["邊花", "hidden-route"] {
        let result = submit(&mut h, OWNER, &format!("/teachall list {keyword}"), &[OWNER]).await;
        assert!(result.contains("1 筆") && result.contains("material_2"), "{result}");
        assert!(!result.contains("海邊") && !result.contains("hidden-route"));
    }
    owners(&h, &[OWNER, OWNER, OWNER]);
    for id in [2, 4] {
        let request = private_material(&mut h, OWNER, id);
        h.update("message", request).await;
    }
    let private: Vec<_> = h
        .calls("sendMessage")
        .into_iter()
        .filter(|m| m["chat_id"] == OWNER)
        .collect();
    assert_eq!(private.len(), 2);
    let caption = private[0]["text"].as_str().unwrap();
    assert!(caption.contains("媒體說明") && caption.contains("海邊花田") && caption.contains(url));
    assert!(!caption.contains("/teachall") && !caption.contains("selected"));
    assert!(private[1]["text"].as_str().unwrap().contains("無法查看原文"));
    assert_eq!(h.calls("getFile").len(), 2);
    for method in ["sendPhoto", "sendDocument", "copyMessage", "forwardMessage"] {
        assert!(h.calls(method).is_empty(), "{method}");
    }
    let stored = rusqlite::Connection::open(path).unwrap();
    let rows = stored
        .prepare("SELECT DISTINCT kind,body,urls FROM teaching_manual_originals")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        rows,
        [("caption".to_owned(), "海邊花田".to_owned(), json!([url]).to_string())]
    );
}

#[tokio::test]
async fn combined_withdrawal_checks_current_owner_and_only_accepts_current_combined_id() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let both = submit(&mut h, OWNER, "/teachall selected", &[OWNER, OWNER]).await;
    assert!(
        both.contains("已加入黑名單與教學清單") && both.contains("/teachall remove 2"),
        "{both}"
    );
    for command in ["/teachall list", "/teachall remove 2"] {
        let denied = submit(&mut h, OWNER, command, &[NEXT]).await;
        assert!(denied.contains("現任群主") && !denied.contains("#2"), "{denied}");
    }
    let denied = submit(&mut h, OWNER, "/teachall remove 2", &[OWNER, NEXT]).await;
    assert!(denied.contains("現任群主"), "{denied}");
    let wrong = submit(&mut h, OWNER, "/teachall remove 1", &[OWNER, OWNER]).await;
    assert!(wrong.contains("找不到"), "{wrong}");
    let removed = submit(&mut h, OWNER, "/teachall remove 2", &[OWNER, OWNER]).await;
    assert!(removed.contains("已撤回") && removed.contains("另行解除"), "{removed}");
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn neither_retired_commands_nor_partial_removal_syntax_can_change_a_saved_pair() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    submit(&mut h, OWNER, "/teachall sample", &[OWNER, OWNER]).await;
    for text in ["/teachall remove blacklist 1", "/teachall remove teach 2"] {
        let rejected = submit(&mut h, OWNER, text, &[OWNER]).await;
        assert!(
            rejected.contains("/teachall list") && !rejected.contains(text),
            "{rejected}"
        );
    }
    for text in ["/blacklist remove 1", "/teach remove 2"] {
        let notice = submit(&mut h, OWNER, text, &[OWNER]).await;
        assert!(
            notice.contains("/teachall") && notice.contains("本次未處理"),
            "{notice}"
        );
    }
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_saved(h, &dir, &[("blacklist", None), ("teach", Some(1.0))]).await;
}

#[tokio::test]
async fn resubmission_after_withdrawal_does_not_reuse_the_withdrawn_score() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    submit(&mut h, OWNER, "/teachall sample", &[OWNER, OWNER]).await;
    let removed = submit(&mut h, OWNER, "/teachall remove 2", &[OWNER, OWNER]).await;
    assert!(removed.contains("已撤回"), "{removed}");
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    let repaired = submit(&mut h, OWNER, "/teachall sample", &[OWNER, OWNER]).await;
    assert!(
        repaired.contains("/teachall remove 4") && !repaired.contains("沿用 Gemini"),
        "{repaired}"
    );
    assert_eq!(judge.calls.lock().unwrap().len(), 2);
    assert_saved(h, &dir, &[("blacklist", None), ("teach", Some(1.0))]).await;
}

fn preview_sticker(id: &str, emoji: &str) -> Value {
    json!({"type":"custom_emoji","custom_emoji_id":id,"emoji":emoji})
}

#[tokio::test]
async fn status_uses_current_private_profile_and_replays_cannot_restore_a_removed_rule() {
    let (mut h, judge, _dir) = setup("gemini", POOL).await;
    h.api.chats.lock().unwrap().insert(
        43,
        json!({"id":43,"type":"private","emoji_status_custom_emoji_id":"123456","emoji_status_expiration_date":NOW+1}),
    );
    let command = post(&mut h, OWNER, "/teachstatus@gate_bot 43");
    h.api
        .transport
        .push_result("getCustomEmojiStickers", Err(TgError::new(429, "busy")));
    owners(&h, &[OWNER, OWNER]);
    h.update("message", command.clone()).await;
    assert!(h.texts().contains("/teachstatus remove 1"));
    let same = submit(&mut h, OWNER, "/teachstatus emoji 123456", &[OWNER, OWNER]).await;
    assert!(same.contains("#1"), "{same}");
    h.api
        .transport
        .push_result("getCustomEmojiStickers", Ok(json!([preview_sticker("123456", "⭐")])));
    let rules = submit(&mut h, OWNER, "/teachstatus list", &[OWNER, OWNER]).await;
    assert!(
        rules
            .lines()
            .any(|line| line == "<tg-emoji emoji-id=\"123456\">⭐</tg-emoji>　#1 · 群主指定 · 近 30 天 0 個不同帳號"),
        "{rules}"
    );
    assert_eq!(
        rules.matches("123456").count(),
        1,
        "only the HTML attribute may contain the id"
    );
    let removed = submit(&mut h, OWNER, "/teachstatus remove 1", &[OWNER, OWNER]).await;
    assert!(removed.contains("已移除"), "{removed}");
    owners(&h, &[OWNER]);
    h.update("message", command).await;
    assert!(h.texts().contains("已處理過"));
    assert_eq!(h.ids("getChat", "chat_id").iter().filter(|&&id| id == 43).count(), 1);
    assert_eq!(h.calls("getCustomEmojiStickers").len(), 3);
    assert!(h.calls("getStickerSet").is_empty());
    let empty = submit(&mut h, OWNER, "/teachstatus list", &[OWNER]).await;
    assert!(empty.contains("目前沒有"), "{empty}");
    assert_eq!(h.calls("getCustomEmojiStickers").len(), 3);
    assert!(judge.calls.lock().unwrap().is_empty());
    assert!(h.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn legacy_status_rules_need_no_sticker_lookup_or_invented_preview() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    submit(&mut h, OWNER, "/teachstatus emoji 123456", &[OWNER, OWNER]).await;
    let db = rusqlite::Connection::open(dir.path().join("fixture.db")).unwrap();
    assert_eq!(
        db.execute("UPDATE status_rules SET display_emoji_id=NULL WHERE id=1", [])
            .unwrap(),
        1
    );
    drop(db);
    let rules = submit(&mut h, OWNER, "/teachstatus list", &[OWNER]).await;
    assert!(
        rules.contains("舊版未留圖示") && rules.contains("#1 · 群主指定"),
        "{rules}"
    );
    assert!(!rules.contains("<tg-emoji") && !rules.contains("123456"), "{rules}");
    assert_eq!(h.ids("getChatAdministrators", "chat_id"), [HQ; 3]);
    assert_eq!(h.calls("getCustomEmojiStickers").len(), 1);
    assert!(judge.calls.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn status_previews_fetch_one_page_and_match_reordered_stickers_by_id() {
    let (mut h, judge, _dir) = setup("gemini", POOL).await;
    for id in 1..=9 {
        if id == 6 {
            tokio::time::advance(Duration::from_secs(61)).await;
        }
        let saved = submit(&mut h, OWNER, &format!("/teachstatus emoji 12345{id}"), &[OWNER, OWNER]).await;
        assert!(saved.contains(&format!("#{id}")), "{saved}");
    }
    let before = h.calls("getCustomEmojiStickers").len();
    h.api.transport.push_result(
        "getCustomEmojiStickers",
        Ok(json!([
            preview_sticker("123452", "🌙"),
            preview_sticker("123451", "🚀"),
            {"type":"regular","custom_emoji_id":"123458","emoji":"🔥"},
            {"type":"custom_emoji","custom_emoji_id":"123457"},
            preview_sticker("123459", "⭐")
        ])),
    );
    let first = submit(&mut h, OWNER, "/teachstatus list 1", &[OWNER, OWNER]).await;
    assert!(
        first.contains("第 1/2 頁") && first.contains("/teachstatus list 2"),
        "{first}"
    );
    assert_eq!(first.matches("<tg-emoji").count(), 2, "{first}");
    assert_eq!(first.matches("圖示暫時無法取得").count(), 6, "{first}");
    assert!(
        first.contains("<tg-emoji emoji-id=\"123459\">⭐</tg-emoji>　#9 · 群主指定"),
        "{first}"
    );
    assert!(
        first.contains("<tg-emoji emoji-id=\"123452\">🌙</tg-emoji>　#2 · 群主指定"),
        "{first}"
    );
    for hidden in ["#1 ", "🚀", "🔥", "123451", "123458", "123457"] {
        assert!(!first.contains(hidden), "{first}");
    }
    let calls = h.calls("getCustomEmojiStickers");
    assert_eq!(calls.len(), before + 1);
    let mut ids: Vec<String> = serde_json::from_value(calls[before]["custom_emoji_ids"].clone()).unwrap();
    ids.sort();
    assert_eq!(ids, (2..=9).map(|id| format!("12345{id}")).collect::<Vec<_>>());

    tokio::time::advance(Duration::from_secs(61)).await;
    h.api
        .transport
        .push_result("getCustomEmojiStickers", Ok(json!([preview_sticker("123451", "🚀")])));
    let second = submit(&mut h, OWNER, "/teachstatus list 2", &[OWNER, OWNER]).await;
    assert!(second.contains("第 2/2 頁") && !second.contains("下一頁"), "{second}");
    assert!(
        second.contains("<tg-emoji emoji-id=\"123451\">🚀</tg-emoji>　#1 · 群主指定"),
        "{second}"
    );
    assert_eq!(second.matches("<tg-emoji").count(), 1);
    let invalid = submit(&mut h, OWNER, "/teachstatus list 3", &[OWNER]).await;
    assert!(invalid.contains("有效頁碼"), "{invalid}");
    let calls = h.calls("getCustomEmojiStickers");
    assert_eq!(calls.len(), before + 2);
    assert_eq!(calls[before + 1]["custom_emoji_ids"], json!(["123451"]));
    assert_eq!(h.ids("getChatAdministrators", "chat_id"), [HQ; 23]);
    let before = h.calls("sendMessage").len();
    let first = submit(&mut h, OWNER, "/teachstatus list", &[OWNER; 4]).await;
    let sent = h.calls("sendMessage");
    assert_eq!(sent.len(), before + 2);
    assert!(first.contains("第 1/2 頁") && !first.contains("下一頁"));
    let second = sent[before + 1]["text"].as_str().unwrap();
    assert!(second.contains("第 2/2 頁") && second.contains("#1 · 群主指定"));
    assert!(h.calls("getStickerSet").is_empty());
    assert!(judge.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn status_previews_recheck_ownership_even_if_the_sticker_lookup_fails() {
    let (mut h, judge, _dir) = setup("gemini", POOL).await;
    submit(&mut h, OWNER, "/teachstatus emoji 123456", &[OWNER, OWNER]).await;
    let before = h.calls("getCustomEmojiStickers").len();
    let denied = submit(&mut h, OWNER, "/teachstatus list", &[NEXT]).await;
    assert!(denied.contains("現任群主") && !denied.contains("#1"));
    assert_eq!(h.calls("getCustomEmojiStickers").len(), before);
    for response in [
        Ok(json!([preview_sticker("123456", "⭐")])),
        Err(TgError::new(429, "busy")),
    ] {
        h.api.transport.push_result("getCustomEmojiStickers", response);
        let denied = submit(&mut h, OWNER, "/teachstatus list", &[OWNER, NEXT]).await;
        assert!(
            denied.contains("現任群主") && !denied.contains("#1") && !denied.contains("⭐"),
            "{denied}"
        );
    }
    h.api
        .transport
        .push_result("getCustomEmojiStickers", Err(TgError::new(429, "busy")));
    let fallback = submit(&mut h, OWNER, "/teachstatus list", &[OWNER, OWNER]).await;
    assert!(
        fallback.contains("圖示暫時無法取得") && fallback.contains("#1 · 群主指定"),
        "{fallback}"
    );
    assert!(
        !fallback.contains("<tg-emoji") && !fallback.contains("123456"),
        "{fallback}"
    );
    assert_eq!(h.calls("getCustomEmojiStickers").len(), before + 3);
    assert_eq!(h.ids("getChatAdministrators", "chat_id"), [HQ; 9]);
    assert!(judge.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rejected_custom_emoji_retry_once_with_the_matching_glyph_only_for_the_current_owner() {
    let (mut h, judge, _dir) = setup("gemini", POOL).await;
    submit(&mut h, OWNER, "/teachstatus emoji 123456", &[OWNER, OWNER]).await;
    for (reason, current) in [
        ("Bad Request: can't parse entities", OWNER),
        ("CUSTOM_EMOJI_INVALID", OWNER),
        ("CUSTOM_EMOJI_NOT_ALLOWED", OWNER),
        ("CUSTOM_EMOJI_INVALID", NEXT),
    ] {
        h.api
            .transport
            .push_result("getCustomEmojiStickers", Ok(json!([preview_sticker("123456", "⭐")])));
        h.api
            .transport
            .push_result("sendMessage", Err(TgError::new(400, reason)));
        let before = h.calls("sendMessage").len();
        let first = submit(&mut h, OWNER, "/teachstatus list", &[OWNER, OWNER, current]).await;
        assert!(first.contains("<tg-emoji emoji-id=\"123456\">⭐</tg-emoji>"), "{first}");
        let sent = h.calls("sendMessage");
        assert_eq!(sent.len(), before + 2, "{reason}");
        assert_eq!(sent[before]["parse_mode"], "HTML");
        assert_eq!(sent[before + 1]["chat_id"], HQ);
        assert_eq!(sent[before + 1]["reply_parameters"], sent[before]["reply_parameters"]);
        let fallback = sent[before + 1]["text"].as_str().unwrap();
        assert!(
            !fallback.contains("<tg-emoji") && !fallback.contains("123456"),
            "{fallback}"
        );
        if current == OWNER {
            assert!(fallback.contains("改用一般表情符號"), "{fallback}");
            assert!(
                fallback.contains("⭐　#1 · 群主指定 · 近 30 天 0 個不同帳號"),
                "{fallback}"
            );
        } else {
            assert!(
                fallback.contains("現任群主") && !fallback.contains("#1") && !fallback.contains("⭐"),
                "{fallback}"
            );
        }
    }
    assert_eq!(h.ids("getChatAdministrators", "chat_id"), [HQ; 14]);
    assert_eq!(h.calls("getCustomEmojiStickers").len(), 5);
    assert!(judge.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn status_list_does_not_retry_uncertain_sends_or_an_error_without_custom_emoji() {
    let (mut h, judge, _dir) = setup("gemini", POOL).await;
    submit(&mut h, OWNER, "/teachstatus emoji 123456", &[OWNER, OWNER]).await;
    for (code, reason, preview) in [
        (0, "timeout", true),
        (503, "CUSTOM_EMOJI_INVALID", true),
        (400, "Bad Request: message thread not found", true),
        (400, "Bad Request: can't parse entities", false),
    ] {
        let stickers = if preview {
            vec![preview_sticker("123456", "⭐")]
        } else {
            vec![]
        };
        h.api
            .transport
            .push_result("getCustomEmojiStickers", Ok(json!(stickers)));
        h.api
            .transport
            .push_result("sendMessage", Err(TgError::new(code, reason)));
        let before = h.calls("sendMessage").len();
        let first = submit(&mut h, OWNER, "/teachstatus list", &[OWNER, OWNER]).await;
        assert_eq!(first.contains("<tg-emoji"), preview);
        assert_eq!(h.calls("sendMessage").len(), before + 1, "{code} {reason}");
    }
    assert_eq!(h.ids("getChatAdministrators", "chat_id"), [HQ; 10]);
    assert!(judge.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn explicit_status_snapshots_only_related_pack_members_without_creating_more_rules() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let sticker = |id: &str| json!({"type":"custom_emoji","custom_emoji_id":id,"set_name":"FixturePack"});
    h.api
        .transport
        .push_result("getCustomEmojiStickers", Ok(json!([sticker("123")])));
    h.api.transport.push_result(
        "getStickerSet",
        Ok(json!({
            "name":"FixturePack","sticker_type":"custom_emoji","stickers":[sticker("123"),sticker("124")]
        })),
    );
    let response = submit(&mut h, OWNER, "/teachstatus emoji 123", &[OWNER, OWNER]).await;
    assert!(response.contains("#1"), "{response}");
    assert_eq!(h.calls("getCustomEmojiStickers").len(), 1);
    assert_eq!(h.calls("getStickerSet").len(), 1);
    assert!(judge.calls.lock().unwrap().is_empty());
    h.db.close().await.unwrap();
    let db = rusqlite::Connection::open(dir.path().join("fixture.db")).unwrap();
    let counts: (i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM status_rules), (SELECT count(*) FROM status_pack_members WHERE rule_id=1)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (1, 1));
}

#[tokio::test]
async fn status_rejects_other_chats_expired_profiles_and_malformed_ids() {
    let (mut h, judge, _dir) = setup("gemini", POOL).await;
    for profile in [
        json!({"id":43,"type":"supergroup","emoji_status_custom_emoji_id":"123"}),
        json!({"id":44,"type":"private","emoji_status_custom_emoji_id":"123"}),
        json!({"id":43,"type":"private","emoji_status_custom_emoji_id":"123","emoji_status_expiration_date":NOW}),
    ] {
        h.api.chats.lock().unwrap().insert(43, profile);
        let reply = submit(&mut h, OWNER, "/teachstatus 43", &[OWNER]).await;
        assert!(reply.contains("未加入規則"), "{reply}");
    }
    for command in ["/teachstatus emoji 0123", "/teachstatus 43 extra"] {
        let reply = submit(&mut h, OWNER, command, &[OWNER]).await;
        assert!(reply.contains("請用純文字"), "{reply}");
    }
    assert_eq!(h.ids("getChat", "chat_id").iter().filter(|&&id| id == 43).count(), 3);
    assert!(h.calls("getCustomEmojiStickers").is_empty());
    assert!(judge.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn status_requires_owner_before_lookup_and_rechecks_before_add_or_withdrawal() {
    let (mut h, judge, _dir) = setup("gemini", POOL).await;
    let denied = submit(&mut h, OWNER, "/teachstatus 43", &[NEXT]).await;
    assert!(denied.contains("現任群主") && !h.ids("getChat", "chat_id").contains(&43));
    let denied = submit(&mut h, OWNER, "/teachstatus emoji 123", &[OWNER, NEXT]).await;
    assert!(denied.contains("現任群主"), "{denied}");
    let added = submit(&mut h, OWNER, "/teachstatus emoji 456", &[OWNER, OWNER]).await;
    assert!(added.contains("#1"), "{added}");
    let denied = submit(&mut h, OWNER, "/teachstatus remove 1", &[OWNER, NEXT]).await;
    assert!(denied.contains("現任群主"), "{denied}");
    let list = submit(&mut h, OWNER, "/teachstatus list", &[OWNER, OWNER]).await;
    assert!(list.contains("#1") && !list.contains("#2"), "{list}");
    assert!(judge.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_replayed_teachall_never_calls_twice_or_restores_a_withdrawn_sample() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let command = post(&mut h, OWNER, "/teachall example");
    owners(&h, &[OWNER, OWNER, OWNER]);
    h.update("message", command.clone()).await;
    h.update("message", command.clone()).await;
    let list = submit(&mut h, OWNER, "/teachall list", &[OWNER]).await;
    assert!(list.contains("1 筆") && list.contains("#2　文字"), "{list}");
    let removed = submit(&mut h, OWNER, "/teachall remove 2", &[OWNER, OWNER]).await;
    assert!(removed.contains("已撤回合併編號 #2"), "{removed}");
    owners(&h, &[OWNER]);
    h.update("message", command).await;
    assert_eq!(h.texts().matches("已處理過").count(), 2);
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn transfer_between_the_two_remove_checks_preserves_the_sample() {
    let (mut h, _, dir) = setup("gemini", POOL).await;
    submit(&mut h, OWNER, "/teachall original", &[OWNER, OWNER]).await;
    let before = h.calls("getChatAdministrators").len();
    let denied = submit(&mut h, OWNER, "/teachall remove 2", &[OWNER, NEXT]).await;
    assert!(denied.contains("現任群主"), "{denied}");
    assert_eq!(h.calls("getChatAdministrators").len(), before + 2);
    let denied = submit(&mut h, OWNER, "/teachall remove 2", &[NEXT]).await;
    assert!(denied.contains("現任群主"), "{denied}");
    assert_eq!(h.calls("getChatAdministrators").len(), before + 3);
    assert_saved(h, &dir, &[("blacklist", None), ("teach", Some(1.0))]).await;
}

#[tokio::test]
async fn exhausted_teaching_quota_still_allows_withdrawal() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    submit(&mut h, OWNER, "/teachall original", &[OWNER, OWNER]).await;
    for _ in 0..4 {
        let list = submit(&mut h, OWNER, "/teachall list", &[OWNER]).await;
        assert!(list.contains("#2　文字"), "{list}");
    }
    let denied = submit(&mut h, OWNER, "/teachall another", &[]).await;
    assert!(denied.contains("頻繁"), "{denied}");
    let removed = submit(&mut h, OWNER, "/teachall remove 2", &[OWNER, OWNER]).await;
    assert!(removed.contains("已撤回合併編號 #2"), "{removed}");
    for _ in 0..4 {
        let missing = submit(&mut h, OWNER, "/teachall remove 2", &[OWNER, OWNER]).await;
        assert!(missing.contains("找不到"), "{missing}");
    }
    let limited = submit(&mut h, OWNER, "/teachall remove 2", &[]).await;
    assert!(limited.contains("頻繁"), "{limited}");
    let independent = submit(&mut h, NEXT, "/teachall remove 2", &[NEXT, NEXT]).await;
    assert!(independent.contains("找不到"), "{independent}");
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn withdrawing_a_photo_during_get_file_blocks_the_pending_add_and_its_replay() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let original = photo(&mut h);
    owners(&h, &[OWNER, OWNER, OWNER]);
    h.update("message", original).await;
    assert!(h.texts().contains("/teachall remove 2"));

    let mut pending = photo(&mut h);
    pending["photo"][0]["file_id"] = json!("paused_fixture");
    owners(&h, &[OWNER]);
    let dispatcher = h.dispatcher.clone();
    let add = dispatcher.dispatch(Update::from_raw(json!({"update_id":h.id,"message":pending.clone()})));
    tokio::pin!(add);
    tokio::select! {
        _ = h.api.file_requested.notified() => {},
        _ = &mut add => panic!("the second photo download did not start"),
    }
    let removed = tokio::time::timeout(
        Duration::from_secs(2),
        submit(&mut h, OWNER, "/teachall remove 2", &[OWNER, OWNER]),
    )
    .await
    .expect("withdrawal must not wait for getFile");
    assert!(removed.contains("已撤回"), "{removed}");
    owners(&h, &[OWNER, OWNER]);
    h.api.release_file.notify_one();
    add.await;
    assert!(h.texts().contains("本次未寫入"));
    tokio::time::timeout(Duration::from_secs(2), h.update("message", pending))
        .await
        .expect("replay must not request another download");
    assert!(h.texts().contains("已處理過"));
    assert_eq!(h.calls("getFile").len(), 2);
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn withdrawal_during_assessment_consumes_the_pending_command_even_without_a_prior_score() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let original = submit(&mut h, OWNER, "/teachall refusal", &[OWNER, OWNER]).await;
    assert!(
        original.contains("#2") && original.contains("未提供有效分數"),
        "{original}"
    );
    let command = post(&mut h, OWNER, "/teachall refusal");
    judge.hold_next.store(true, std::sync::atomic::Ordering::Relaxed);
    let dispatcher = h.dispatcher.clone();
    owners(&h, &[OWNER]);
    let add = dispatcher.dispatch(Update::from_raw(json!({"update_id":h.id,"message":command.clone()})));
    tokio::pin!(add);
    tokio::select! {
        _ = judge.slow_started.notified() => {},
        _ = &mut add => panic!("the assessment did not start"),
    }
    let removed = submit(&mut h, OWNER, "/teachall remove 2", &[OWNER, OWNER]).await;
    assert!(removed.contains("已撤回合併編號 #2"), "{removed}");
    owners(&h, &[OWNER, OWNER]);
    judge.resume.notify_one();
    add.await;
    assert!(h.texts().contains("本次未寫入"));
    h.update("message", command).await;
    assert!(h.texts().contains("已處理過"));
    assert_eq!(judge.calls.lock().unwrap().len(), 2);
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn replaying_a_combined_remove_cannot_delete_a_pair_created_after_the_command() {
    let (mut h, _, dir) = setup("gemini", POOL).await;
    let stale = post(&mut h, OWNER, "/teachall remove 2");
    owners(&h, &[OWNER, OWNER]);
    h.update("message", stale.clone()).await;
    assert!(h.texts().contains("找不到合併編號 #2"));
    let added = submit(&mut h, OWNER, "/teachall selected", &[OWNER, OWNER]).await;
    assert!(added.contains("/teachall remove 2"), "{added}");
    owners(&h, &[OWNER]);
    h.update("message", stale).await;
    assert!(h.texts().contains("已處理過"));
    assert_saved(h, &dir, &[("blacklist", None), ("teach", Some(1.0))]).await;
}

#[tokio::test]
async fn removal_completes_while_the_same_owners_assessment_is_pending() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    submit(&mut h, OWNER, "/teachall original", &[OWNER, OWNER]).await;
    let message = post(&mut h, OWNER, "/teachall timeout");
    owners(&h, &[OWNER]);
    let dispatcher = h.dispatcher.clone();
    let add = dispatcher.dispatch(Update::from_raw(json!({"update_id":h.id,"message":message})));
    tokio::pin!(add);
    tokio::select! {
        _ = judge.slow_started.notified() => {},
        _ = &mut add => panic!("the assessment did not start"),
    }
    // Leave the add future suspended at the model call until the removal finishes.
    let removed = tokio::time::timeout(
        Duration::from_secs(2),
        submit(&mut h, OWNER, "/teachall remove 2", &[OWNER, OWNER]),
    )
    .await
    .expect("withdrawal blocked by the pending assessment");
    assert!(removed.contains("已撤回合併編號 #2"), "{removed}");
    owners(&h, &[OWNER]);
    add.await;
    assert_saved(h, &dir, &[("blacklist", None), ("teach", None)]).await;
}

#[tokio::test(start_paused = true)]
async fn refusal_timeout_and_other_providers_leave_the_local_pair_unscored() {
    for provider in ["gemini", "openai"] {
        let (mut h, judge, dir) = setup(provider, POOL).await;
        for text in ["/teachall timeout", "/teachall refusal"] {
            let result = submit(&mut h, OWNER, text, &[OWNER, OWNER]).await;
            let expected = if provider == "gemini" {
                "未提供有效分數"
            } else {
                "未啟用 Gemini 評分"
            };
            assert!(
                result.contains(expected) && result.contains("黑名單獨立生效"),
                "{result}"
            );
        }
        assert_eq!(
            judge.calls.lock().unwrap().len(),
            if provider == "gemini" { 2 } else { 0 }
        );
        assert_saved(h, &dir, &[("blacklist", None), ("teach", None)].repeat(2)).await;
    }
}
