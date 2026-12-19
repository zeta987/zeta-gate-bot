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
}

impl Judge for Recorder {
    fn assess<'a>(&'a self, _: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
        panic!("teaching commands must not enter ordinary assessment")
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
                    p_spam: 1.0,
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

async fn submit(h: &mut Harness, actor: i64, text: &str, sequence: &[i64]) -> String {
    let command = post(h, actor, text);
    owners(h, sequence);
    let index = h.calls("sendMessage").len();
    h.update("message", command).await;
    h.calls("sendMessage")[index]["text"].as_str().unwrap().to_owned()
}

fn photo(h: &mut Harness) -> Value {
    let mut command = post(h, OWNER, "/teach@gate_bot selected caption");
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
    let mut direct = post(&mut h, OWNER, "/teach@GATE_BOT selected body");
    direct["reply_to_message"] = unrelated.clone();
    owners(&h, &[OWNER, OWNER]);
    h.update("message", direct).await;
    assert!(h.calls("getFile").is_empty());

    let mut forwarded = post(&mut h, NEWBIE, "selected link");
    forwarded["forward_origin"] = json!({"type":"hidden_user","sender_user_name":"Private Sender","date":NOW});
    forwarded["quote"] = json!({"text":"unselected quote"});
    forwarded["reply_to_message"] = unrelated.clone();
    forwarded["entities"] = json!([{"type":"text_link","offset":9,"length":4,"url":"https://example.org/selected"}]);
    let mut reply = post(&mut h, OWNER, "/teach");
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
    assert_saved(h, &dir, &[("teach", Some(1.0)); 3]).await;
}

#[tokio::test]
async fn teaching_requires_a_direct_fresh_command_in_the_private_review_group() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    owners(&h, &[OWNER, OWNER]);
    let mut edited = post(&mut h, OWNER, "/teach example");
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
        let mut command = post(&mut h, OWNER, "/teach example");
        command[key] = value;
        h.update("message", command).await;
    }
    assert!(h.calls("getChatAdministrators").is_empty());
    h.api.chats.lock().unwrap().get_mut(&HQ).unwrap()["active_usernames"] = json!(["public_fixture"]);
    let command = post(&mut h, OWNER, "/blacklist example");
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
        let mut command = post(&mut h, OWNER, "/teach");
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
    for text in ["/teach", "/blacklist"] {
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
        submit(&mut h, OWNER, "/teach example", &[]).await;
    }
    let caption = photo(&mut h);
    owners(&h, &[OWNER, NEXT]);
    h.update("message", caption).await;
    assert_eq!(h.calls("getFile").len(), 1);
    assert!(judge.calls.lock().unwrap().is_empty());
    submit(&mut h, OWNER, "/teach submitted before transfer", &[OWNER, NEXT]).await;
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn ambiguous_or_missing_target_pool_disables_teaching() {
    for pools in ["", "-100111,-100222;-100333,-100444"] {
        let (mut h, judge, dir) = setup("gemini", pools).await;
        for text in [
            "/teach example",
            "/blacklist example",
            "/teachall example",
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
async fn blacklist_is_local_and_management_is_mode_specific_and_owner_only() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let saved = submit(
        &mut h,
        OWNER,
        "/blacklist@gate_bot https://example.org/offer",
        &[OWNER, OWNER],
    )
    .await;
    assert!(saved.contains("#1"), "{saved}");
    let invalid = submit(&mut h, OWNER, "/teach remove 1 extra", &[OWNER]).await;
    assert!(invalid.contains("格式有誤"), "{invalid}");
    let wrong_mode = submit(&mut h, OWNER, "/teach remove 1", &[OWNER, OWNER]).await;
    assert!(wrong_mode.contains("找不到"), "{wrong_mode}");
    for text in ["/blacklist list", "/blacklist remove 1"] {
        let denied = submit(&mut h, OWNER, text, &[NEXT]).await;
        assert!(denied.contains("現任群主") && !denied.contains("#1"), "{denied}");
    }
    let list = submit(&mut h, NEXT, "/blacklist list", &[NEXT]).await;
    assert!(list.contains("#1") && !list.contains("example.org"), "{list}");
    assert!(judge.calls.lock().unwrap().is_empty());
    assert!(h.calls("banChatMember").is_empty());
    assert_saved(h, &dir, &[("blacklist", None)]).await;
}

#[tokio::test]
async fn teachall_selects_and_scores_the_attachment_once_and_lists_both_withdrawals() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let mut command = photo(&mut h);
    command["caption"] = json!("/teachall@gate_bot selected caption");
    command["caption_entities"][0]["length"] = json!("/teachall@gate_bot".len());
    command["reply_to_message"] = post(&mut h, NEWBIE, "ignored");
    owners(&h, &[OWNER, OWNER, OWNER, OWNER]);
    h.update("message", command.clone()).await;
    h.update("message", command).await;
    assert_eq!(h.calls("getFile").len(), 1);
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_eq!(judge.calls.lock().unwrap()[0].0.text, "selected caption");
    let reply = h.texts();
    assert!(
        reply.contains("/blacklist remove 1") && reply.contains("/teach remove 2"),
        "{reply}"
    );
    assert!(reply.contains("已處理過"), "{reply}");
    assert!(h.calls("banChatMember").is_empty());
    assert_saved(h, &dir, &[("blacklist", None), ("teach", Some(1.0))]).await;
}

#[tokio::test]
async fn teachall_reuses_existing_entries_and_preserves_local_matching_on_refusal() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    submit(&mut h, OWNER, "/blacklist refusal", &[OWNER, OWNER]).await;
    let sample = post(&mut h, NEWBIE, "refusal");
    let mut reply = post(&mut h, OWNER, "/teachall");
    reply["reply_to_message"] = sample;
    owners(&h, &[OWNER, OWNER]);
    h.update("message", reply).await;
    let response = submit(&mut h, OWNER, "/teachall refusal", &[OWNER, OWNER]).await;
    assert_eq!(response.matches("已在清單中").count(), 2);
    assert!(
        response.contains("只用於送審") && response.contains("永久封鎖"),
        "{response}"
    );
    assert_eq!(judge.calls.lock().unwrap().len(), 2);
    assert_saved(h, &dir, &[("blacklist", None), ("teach", None)]).await;
}

#[tokio::test]
async fn teachall_cannot_write_after_transfer_or_treat_management_as_an_example() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    for command in ["/teachall list", "/teachall remove 1"] {
        assert!(
            submit(&mut h, OWNER, command, &[OWNER])
                .await
                .contains("/blacklist list")
        );
    }
    let reply = submit(&mut h, OWNER, "/teachall selected", &[OWNER, NEXT]).await;
    assert!(reply.contains("現任群主"), "{reply}");
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_saved(h, &dir, &[]).await;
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
    let rules = submit(&mut h, OWNER, "/teachstatus list", &[OWNER]).await;
    assert!(
        rules.contains("#1") && rules.contains("群主指定") && !rules.contains("123456"),
        "{rules}"
    );
    let removed = submit(&mut h, OWNER, "/teachstatus remove 1", &[OWNER, OWNER]).await;
    assert!(removed.contains("已移除"), "{removed}");
    owners(&h, &[OWNER]);
    h.update("message", command).await;
    assert!(h.texts().contains("已處理過"));
    assert_eq!(h.ids("getChat", "chat_id").iter().filter(|&&id| id == 43).count(), 1);
    assert_eq!(h.calls("getCustomEmojiStickers").len(), 2);
    assert!(h.calls("getStickerSet").is_empty());
    let empty = submit(&mut h, OWNER, "/teachstatus list", &[OWNER]).await;
    assert!(empty.contains("目前沒有"), "{empty}");
    assert!(judge.calls.lock().unwrap().is_empty());
    assert!(h.calls("banChatMember").is_empty());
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
    let list = submit(&mut h, OWNER, "/teachstatus list", &[OWNER]).await;
    assert!(list.contains("#1") && !list.contains("#2"), "{list}");
    assert!(judge.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_replayed_teach_never_calls_twice_or_restores_a_withdrawn_sample() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    let command = post(&mut h, OWNER, "/teach example");
    owners(&h, &[OWNER, OWNER, OWNER]);
    h.update("message", command.clone()).await;
    h.update("message", command.clone()).await;
    let list = submit(&mut h, OWNER, "/teach list", &[OWNER]).await;
    assert!(list.contains("1 筆") && list.contains("#1"), "{list}");
    let removed = submit(&mut h, OWNER, "/teach remove 1", &[OWNER, OWNER]).await;
    assert!(removed.contains("移除 #1"), "{removed}");
    owners(&h, &[OWNER]);
    h.update("message", command).await;
    assert_eq!(h.texts().matches("已處理過").count(), 2);
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn transfer_between_the_two_remove_checks_preserves_the_sample() {
    let (mut h, _, dir) = setup("gemini", POOL).await;
    submit(&mut h, OWNER, "/teach original", &[OWNER, OWNER]).await;
    let before = h.calls("getChatAdministrators").len();
    let denied = submit(&mut h, OWNER, "/teach remove 1", &[OWNER, NEXT]).await;
    assert!(denied.contains("現任群主"), "{denied}");
    assert_eq!(h.calls("getChatAdministrators").len(), before + 2);
    let denied = submit(&mut h, OWNER, "/teach remove 1", &[NEXT]).await;
    assert!(denied.contains("現任群主"), "{denied}");
    assert_eq!(h.calls("getChatAdministrators").len(), before + 3);
    assert_saved(h, &dir, &[("teach", Some(1.0))]).await;
}

#[tokio::test]
async fn exhausted_teaching_quota_still_allows_withdrawal() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    submit(&mut h, OWNER, "/teach original", &[OWNER, OWNER]).await;
    for _ in 0..4 {
        let list = submit(&mut h, OWNER, "/teach list", &[OWNER]).await;
        assert!(list.contains("#1"), "{list}");
    }
    let denied = submit(&mut h, OWNER, "/teach another", &[]).await;
    assert!(denied.contains("頻繁"), "{denied}");
    let removed = submit(&mut h, OWNER, "/teach remove 1", &[OWNER, OWNER]).await;
    assert!(removed.contains("移除 #1"), "{removed}");
    for _ in 0..4 {
        let missing = submit(&mut h, OWNER, "/teach remove 1", &[OWNER, OWNER]).await;
        assert!(missing.contains("找不到"), "{missing}");
    }
    let limited = submit(&mut h, OWNER, "/teach remove 1", &[]).await;
    assert!(limited.contains("頻繁"), "{limited}");
    let independent = submit(&mut h, NEXT, "/teach remove 1", &[NEXT, NEXT]).await;
    assert!(independent.contains("找不到"), "{independent}");
    assert_eq!(judge.calls.lock().unwrap().len(), 1);
    assert_saved(h, &dir, &[]).await;
}

#[tokio::test]
async fn removal_completes_while_the_same_owners_assessment_is_pending() {
    let (mut h, judge, dir) = setup("gemini", POOL).await;
    submit(&mut h, OWNER, "/teach original", &[OWNER, OWNER]).await;
    let message = post(&mut h, OWNER, "/teach timeout");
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
        submit(&mut h, OWNER, "/teach remove 1", &[OWNER, OWNER]),
    )
    .await
    .expect("withdrawal blocked by the pending assessment");
    assert!(removed.contains("移除 #1"), "{removed}");
    owners(&h, &[OWNER]);
    add.await;
    assert_saved(h, &dir, &[("teach", None)]).await;
}

#[tokio::test(start_paused = true)]
async fn refusal_timeout_and_other_providers_leave_only_unscored_review_samples() {
    for provider in ["gemini", "openai"] {
        let (mut h, judge, dir) = setup(provider, POOL).await;
        for text in ["/teach timeout", "/teach refusal"] {
            let result = submit(&mut h, OWNER, text, &[OWNER, OWNER]).await;
            assert!(result.contains("只用於送審"), "{result}");
        }
        assert_eq!(
            judge.calls.lock().unwrap().len(),
            if provider == "gemini" { 2 } else { 0 }
        );
        assert_saved(h, &dir, &[("teach", None); 2]).await;
    }
}
