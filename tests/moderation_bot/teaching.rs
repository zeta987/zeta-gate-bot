use super::*;

const POOL: [i64; 4] = [CHAT, CHANNEL, -100111, -100222];
const OTHER: i64 = -100456;
const COPY: &str = "初夏的海風掠過白色石階，沿著小徑可以看見整片藍色花田，黃昏時分記得帶上相機。";
const URL: &str = "https://example.org/summer/blue?plan=gold";
pub(super) const PHOTO_AD: &str = "收高清照片，每張伍元 https://t.me/+AbC_fIx-42";
pub(super) const ROTATED_PHOTO_AD: &str = "收高清照片，每張伍元 https://t.me/+XyZ_nEw-73";

struct Teacher(Option<f32>);

impl Judge for Teacher {
    fn assess<'a>(&'a self, _: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
        Box::pin(ready(JudgeOutcome::NoOpinion {
            reason: "ordinary post".into(),
        }))
    }

    fn assess_teaching<'a>(
        &'a self,
        _: &'a JudgeInput,
        _: Option<(&'static str, &'a [u8])>,
    ) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
        Box::pin(ready(match self.0 {
            Some(p_spam) => JudgeOutcome::Verdict {
                provider: "gemini".into(),
                p_spam,
            },
            None => JudgeOutcome::NoOpinion {
                reason: "timeout".into(),
            },
        }))
    }
}

async fn setup(score: Option<f32>) -> (Fixture, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut f = Fixture::open_at(
        "enforce",
        true,
        &[
            ("ALLOWED_CHAT_IDS", "-100123,-100321,-100111,-100222,-100456"),
            ("SHARED_CONFIRMATION_GROUPS", "-100123,-100321,-100111,-100222"),
            ("LLM_MODE", "assist"),
            ("LLM_PROVIDER", "gemini"),
            ("LLM_BAN_CHAT_IDS", "-100123,-100321,-100111,-100222"),
            ("LLM_MEDIA_CHAT_IDS", "-100111"),
        ],
        &dir.path().join("fixture.db"),
    )
    .await;
    f.enable_review_owner(CENTER_ADMIN);
    f.api.chat_admins.lock().unwrap().extend(POOL.map(|chat| (chat, BOT)));
    f.bot = f.bot.with_judge(Arc::new(Teacher(score)));
    (f, dir)
}

fn samples(dir: &tempfile::TempDir) -> Vec<i64> {
    let conn = rusqlite::Connection::open_with_flags(
        dir.path().join("fixture.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    conn.prepare("SELECT id FROM teaching_samples ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

// Recreate a single-purpose sample from before /teachall. A second connection
// makes the bot reload its cached samples through SQLite's data_version.
pub(super) fn keep_legacy_mode(dir: &tempfile::TempDir, command_id: i64, mode: &str) {
    assert!(matches!(mode, "blacklist" | "teach"));
    let conn = rusqlite::Connection::open_with_flags(
        dir.path().join("fixture.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    assert_eq!(
        conn.execute(
            "DELETE FROM teaching_samples WHERE command_id=?1 AND mode<>?2",
            rusqlite::params![command_id, mode],
        )
        .unwrap(),
        1
    );
}

fn post(chat: i64, id: i64, sender: i64, text: &str) -> Value {
    let mut raw = message(id, sender, text);
    raw["chat"] = group(chat);
    raw
}

async fn command(f: &Fixture, id: i64, text: &str) {
    f.dispatch("message", post(CARD_CHAT, id, CENTER_ADMIN, text)).await;
}

async fn publish(f: &Fixture, raw: Value) {
    let chat = raw["chat"]["id"].as_i64().unwrap();
    let sender = raw["from"]["id"].as_i64().unwrap();
    f.db.record_join(chat, sender, NOW - 1200, "join", None, "Example")
        .await
        .unwrap();
    f.dispatch("message", raw).await;
}

async fn assert_card(f: &Fixture, chat: i64, sender: i64, id: i64, banned: bool) {
    let card = f.card();
    assert_eq!(card["chat_id"], CARD_CHAT);
    let data = Fixture::callback_data(&card, if banned { ":undo" } else { ":confirm" });
    let case = f.case_for(&data).await;
    assert_eq!((case.chat_id, case.user_id, case.message_id), (chat, sender, id));
    if banned {
        assert_eq!(case.state, "banned");
        assert!(
            f.calls("banChatMember")
                .contains(&json!({"chat_id":chat,"user_id":sender,"revoke_messages":true}))
        );
    } else {
        assert_eq!((case.action.as_str(), case.state.as_str()), ("review", "open"));
        for method in ["banChatMember", "restrictChatMember", "deleteMessage", "deleteMessages"] {
            assert!(f.calls(method).is_empty(), "{method}");
        }
    }
}

#[tokio::test]
async fn nine_character_owner_copy_with_a_new_invite_only_opens_a_review_in_the_pool() {
    for mode in ["blacklist", "teach"] {
        let (f, dir) = setup(Some(1.0)).await;
        command(&f, 10, "/teachall 大家好謝謝大家支持 https://t.me/+AbC_fIx-42").await;
        keep_legacy_mode(&dir, 10, "blacklist");
        command(&f, 11, &format!("/teachall {PHOTO_AD}")).await;
        keep_legacy_mode(&dir, 11, mode);
        let ids = samples(&dir);
        assert_eq!(ids.len(), 2);
        // Neither a generic greeting nor an identical template outside the pool
        // can borrow the owner's manual evidence.
        for (chat, sender, text) in [
            (CHAT, 61, "大家好謝謝大家支持 https://t.me/+XyZ_nEw-73"),
            (OTHER, 62, ROTATED_PHOTO_AD),
        ] {
            publish(&f, post(chat, 100, sender, text)).await;
        }
        for card in f.calls("sendRichMessage") {
            if card["reply_markup"].is_object() {
                let case = f.case_for(&Fixture::callback_data(&card, ":confirm")).await;
                assert!(!case.reasons.iter().any(|reason| reason.code.starts_with("manual_")));
            }
        }
        publish(&f, post(CHANNEL, 101, SENDER, ROTATED_PHOTO_AD)).await;
        assert_card(&f, CHANNEL, SENDER, 101, false).await;
        let card = f.card();
        let case = f.case_for(&Fixture::callback_data(&card, ":confirm")).await;
        assert!(
            case.reasons
                .iter()
                .any(|r| r.code == "manual_similar" && r.evidence == ids[1].to_string())
        );
        assert!(rich_markdown(&card).contains(&format!("<pre>{}</pre>", ids[1])));
        assert_eq!(samples(&dir), ids);
    }
}

#[tokio::test]
async fn one_teachall_pair_applies_to_four_groups_and_removal_survives_redelivery() {
    let (f, dir) = setup(None).await;
    let add = format!("/teachall {COPY}");
    command(&f, 10, &add).await;
    command(&f, 11, &add).await;
    let entries = samples(&dir);
    assert_eq!(entries.len(), 2);
    command(&f, 12, "/teachall list").await;
    let replies = f.calls("sendMessage");
    let list = replies.last().unwrap()["text"].as_str().unwrap();
    assert!(
        list.contains("1 筆") && list.contains(&format!("#{}", entries[1])),
        "{list}"
    );
    f.db.approve_member(CHAT, 62).await.unwrap();
    for (chat, sender) in [(OTHER, 60), (CARD_CHAT, 61), (CHAT, ADMIN), (CHAT, 62)] {
        publish(&f, post(chat, 101, sender, COPY)).await;
    }
    assert!(f.calls("banChatMember").is_empty());
    for (chat, sender) in POOL.into_iter().zip(70..) {
        publish(&f, post(chat, 102, sender, COPY)).await;
        assert_card(&f, chat, sender, 102, true).await;
    }
    let card = f.card();
    let case = f.case_for(&Fixture::callback_data(&card, ":undo")).await;
    assert_eq!(case.reasons[0].evidence, entries[0].to_string());
    assert!(rich_markdown(&card).contains(&format!("<pre>{}</pre>", entries[1])));
    command(&f, 13, &format!("/teachall remove {}", entries[1])).await;
    command(&f, 10, &add).await;
    assert!(samples(&dir).is_empty());
    for (chat, sender) in POOL.into_iter().zip(80..) {
        publish(&f, post(chat, 103, sender, COPY)).await;
    }
    assert_eq!(f.calls("banChatMember").len(), 4);
}

#[tokio::test]
async fn withdrawing_a_sample_during_live_member_check_cancels_ban_and_repeat_evidence() {
    let (f, dir) = setup(None).await;
    command(&f, 10, &format!("/teachall {COPY}")).await;
    let id = *samples(&dir).last().unwrap();
    // Cache the initial role check so the barrier stops the live pre-ban check.
    assert!(!f.verifier.is_admin(CHAT, SENDER).await);
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (resume, paused) = tokio::sync::oneshot::channel();
    *f.api.pause_member_check.lock().unwrap() = Some((entered, paused));
    let withdraw = async {
        waiting.await.unwrap();
        assert!(f.db.latest_revision(CHAT, 101).await.unwrap().is_some());
        command(&f, 11, &format!("/teachall remove {id}")).await;
        assert!(samples(&dir).is_empty());
        resume.send(()).unwrap();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(publish(&f, message(101, SENDER, COPY)), withdraw);
    })
    .await
    .unwrap();
    assert!(f.calls("banChatMember").is_empty());
    assert!(f.calls("deleteMessages").is_empty());
    assert!(!f.db.recent_actionable(CHAT, SENDER, 102, NOW).await.unwrap());
}

#[tokio::test]
async fn undo_protects_the_released_sender_without_removing_the_sample_for_others() {
    let (f, _dir) = setup(None).await;
    command(&f, 10, &format!("/teachall {COPY}")).await;
    publish(&f, message(101, SENDER, COPY)).await;
    let case = f.assert_unguarded_ban(101).await;
    let data = Fixture::callback_data(&f.card(), ":undo");
    f.dispatch(
        "callback_query",
        callback(&data, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
    )
    .await;
    assert_eq!(f.case_for(&data).await.state, "undone");
    assert_eq!(f.calls("unbanChatMember").len(), 1);
    publish(&f, message(102, SENDER, COPY)).await;
    assert_eq!(f.calls("banChatMember").len(), 1);
    publish(&f, message(103, 63, COPY)).await;
    assert_card(&f, CHAT, 63, 103, true).await;
}

#[tokio::test]
async fn a_blacklisted_post_is_not_a_ban_when_quoted_forwarded_or_only_similar() {
    let (f, _dir) = setup(None).await;
    command(&f, 10, &format!("/teachall {COPY}")).await;
    let mut forwarded = message(101, 60, COPY);
    forwarded["forward_origin"] = json!({"type":"user","date":NOW-1,"sender_user":user(90)});
    let mut quote = message(102, 61, COPY);
    quote["entities"] = json!([{"type":"blockquote","offset":0,"length":COPY.encode_utf16().count()}]);
    for raw in [
        forwarded,
        quote,
        message(103, 62, &format!("小心詐騙，請勿相信這段訊息：{COPY}")),
        message(104, 63, &COPY.replace("相機", "畫筆")),
    ] {
        publish(&f, raw).await;
    }
    assert!(f.calls("banChatMember").is_empty());
    assert!(f.calls("restrictChatMember").is_empty());
}

#[tokio::test]
async fn blacklist_matches_whole_url_and_hidden_link_without_expanding_to_site_or_query() {
    let (f, _dir) = setup(None).await;
    command(&f, 10, &format!("/teachall {URL}")).await;
    for (id, url) in [(101, URL.replace("blue", "red")), (102, URL.replace("gold", "silver"))] {
        publish(&f, message(id, id, &format!("出售夏季限定方案，立即購買 {url}"))).await;
    }
    assert!(f.calls("banChatMember").is_empty());
    publish(&f, message(103, 63, &format!("出售夏季限定方案，立即購買 {URL}"))).await;
    assert_card(&f, CHAT, 63, 103, true).await;
    let mut hidden = message(104, 64, "出售夏季限定方案，立即購買");
    hidden["entities"] = json!([{"type":"text_link","offset":9,"length":4,"url":URL}]);
    publish(&f, hidden).await;
    assert_card(&f, CHAT, 64, 104, true).await;
}

#[tokio::test]
async fn exact_blacklisted_invite_in_join_bio_stops_pow_only_for_matching_case() {
    let (f, _dir) = setup(None).await;
    command(&f, 10, "/teachall https://t.me/+AbC_fIx-42").await;
    for (sender, invite) in [(60, "abc_fIx-42"), (61, "AbC_fIx-42")] {
        f.api.wire.push_result(
            "getChat",
            Ok(json!({"id":sender,"type":"private","bio":format!("歡迎交流 https://t.me/+{invite}")})),
        );
        f.dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT),"from":user(sender),"date":NOW,
                "old_chat_member":{"status":"left","user":user(sender)},
                "new_chat_member":{"status":"member","user":user(sender)}
            }),
        )
        .await;
    }
    assert!(
        f.db.active_session(CHAT, 60)
            .await
            .unwrap()
            .unwrap()
            .prompt_message_id
            .is_some()
    );
    assert!(f.db.active_session(CHAT, 61).await.unwrap().is_none());
    assert_eq!(
        f.calls("banChatMember"),
        [json!({"chat_id":CHAT,"user_id":61,"revoke_messages":true})]
    );
}

#[tokio::test]
async fn teach_needs_strong_gemini_evidence_for_exact_text_even_on_edits() {
    for score in [Some(0.98), Some(0.97), None] {
        let (f, dir) = setup(score).await;
        command(&f, 10, &format!("/teachall {COPY}")).await;
        keep_legacy_mode(&dir, 10, "teach");
        assert_eq!(samples(&dir).len(), 1);
        publish(&f, message(101, SENDER, "今天有點熱")).await;
        let mut edit = message(101, SENDER, COPY);
        edit["edit_date"] = json!(NOW + 2);
        f.dispatch("edited_message", edit).await;
        assert_card(&f, CHAT, SENDER, 101, score == Some(0.98)).await;
    }
}

fn media(kind: &str, unique: &str, id: i64, sender: i64) -> Value {
    let mut raw = json!({"chat":group(CHAT),"date":NOW,"message_id":id,"from":user(sender)});
    let file = json!({"file_id":format!("file_{unique}"),"file_unique_id":unique,"width":24,"height":24,"duration":2});
    raw[kind] = if kind == "photo" { json!([file]) } else { file };
    raw
}

fn queue_file(f: &Fixture, unique: &str, bytes: &[u8]) {
    f.api.wire.push_result(
        "getFile",
        Ok(json!({"file_unique_id":unique,"file_path":"files/file_1"})),
    );
    f.api.wire.push_download(Some(bytes.to_vec()));
}

#[tokio::test]
async fn teaching_commands_outside_hq_stay_local_without_bypassing_confirmed_ads() {
    use zeta_gate::judge::{Supplement, provider::BoxFuture};

    struct LocalOnly;
    impl Judge for LocalOnly {
        fn assess<'a>(&'a self, _: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
            panic!("ordinary text assessment leaked a command")
        }
        fn assess_offer<'a>(&'a self, _: &'a JudgeInput, _: &'a str) -> BoxFuture<'a, JudgeOutcome> {
            panic!("offer assessment leaked a command")
        }
        fn assess_teaching<'a>(
            &'a self,
            _: &'a JudgeInput,
            _: Option<(&'static str, &'a [u8])>,
        ) -> BoxFuture<'a, JudgeOutcome> {
            panic!("unauthorized teaching assessment")
        }
        fn assess_supplement<'a>(&'a self, _: &'a JudgeInput, _: Supplement<'a>) -> BoxFuture<'a, JudgeOutcome> {
            panic!("media assessment leaked a command")
        }
        fn assess_carrier<'a>(&'a self, _: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
            panic!("carrier assessment leaked a command")
        }
    }

    let (mut f, dir) = setup(None).await;
    f.bot = f.bot.with_judge(Arc::new(LocalOnly));
    publish(&f, message(100, 90, "/teach@another_bot hello")).await;
    assert!(f.calls("sendMessage").is_empty());
    assert!(f.calls("sendRichMessage").is_empty());
    assert!(!f.db.recent_actionable(CHAT, 90, 104, NOW + 1).await.unwrap());
    for (id, verb) in [
        (101, "/teach"),
        (102, "/blacklist@fixture_gate_bot"),
        (104, "/teachall"),
        (105, "/black"),
    ] {
        publish(&f, message(id, id, &format!("{verb} {PITCH}"))).await;
        let mut edit = message(id, id, &format!("{verb} {OFFER}"));
        edit["edit_date"] = json!(NOW + 2);
        f.dispatch("edited_message", edit).await;
        let mut picture = media("photo", "command_photo", id, id + 10);
        picture["chat"] = group(-100111);
        picture["caption"] = json!(verb);
        picture["caption_entities"] = json!([{"type":"bot_command","offset":0,"length":verb.len()}]);
        queue_file(&f, "command_photo", b"\xff\xd8\xff\xe0");
        publish(&f, picture).await;
    }
    assert!(samples(&dir).is_empty());
    f.seed_confirmed().await;
    publish(&f, message(103, SENDER, &format!("/teach {OFFER}"))).await;
    assert_card(&f, CHAT, SENDER, 103, true).await;
    publish(&f, message(106, 63, &format!("/teachall {OFFER}"))).await;
    assert_card(&f, CHAT, 63, 106, true).await;
    assert!(samples(&dir).is_empty());
}

async fn teach_file(f: &Fixture, kind: &str, bytes: &[u8]) {
    let mut raw = media(kind, "original", 10, CENTER_ADMIN);
    raw["chat"] = group(CARD_CHAT);
    raw["caption"] = json!("/teachall");
    raw["caption_entities"] = json!([{"type":"bot_command","offset":0,"length":9}]);
    queue_file(f, "original", bytes);
    f.dispatch("message", raw).await;
}

#[tokio::test]
async fn same_voice_needs_review_without_a_verdict_unless_explicitly_blacklisted() {
    for blacklist in [false, true] {
        let (f, dir) = setup(None).await;
        let mut sample = media("voice", "original", 9, 72);
        sample["chat"] = group(CARD_CHAT);
        queue_file(&f, "original", b"OggS");
        f.dispatch(
            "message",
            reply_to(post(CARD_CHAT, 10, CENTER_ADMIN, "/teachall"), sample),
        )
        .await;
        keep_legacy_mode(&dir, 10, if blacklist { "blacklist" } else { "teach" });
        publish(&f, media("voice", "original", 101, SENDER)).await;
        assert_card(&f, CHAT, SENDER, 101, blacklist).await;
    }
}

#[tokio::test]
async fn taught_photo_video_and_voice_match_across_the_pool_until_removed() {
    for (kind, bytes) in [
        ("photo", &b"\xff\xd8\xff\xe0"[..]),
        ("video", b"\0\0\0\x18ftypisom"),
        ("voice", b"OggS"),
    ] {
        for legacy in [false, true] {
            let (f, dir) = setup(Some(0.99)).await;
            teach_file(&f, kind, bytes).await;
            if legacy {
                keep_legacy_mode(&dir, 10, "teach");
            }
            let entries = samples(&dir);
            assert_eq!(entries.len(), if legacy { 1 } else { 2 }, "{kind}");
            let mut exact = media(kind, "original", 101, SENDER);
            exact["chat"] = group(CHANNEL);
            publish(&f, exact).await;
            assert_card(&f, CHANNEL, SENDER, 101, true).await;
            command(&f, 11, &format!("/teachall remove {}", entries.last().unwrap())).await;
            assert!(samples(&dir).is_empty());
            publish(&f, media(kind, "original", 102, 61)).await;
            assert_eq!(f.calls("banChatMember").len(), 1);
        }
    }
}

#[tokio::test]
async fn changed_caption_and_lightly_modified_bytes_get_review_but_an_exact_edit_can_ban() {
    let (f, dir) = setup(Some(0.99)).await;
    let mut bytes: Vec<u8> = (0u64..8192)
        .flat_map(|i| xxhash_rust::xxh3::xxh3_64(&i.to_le_bytes()).to_le_bytes())
        .collect();
    bytes[..3].copy_from_slice(b"\xff\xd8\xff");
    teach_file(&f, "photo", &bytes).await;
    keep_legacy_mode(&dir, 10, "teach");
    let mut captioned = media("photo", "original", 101, 60);
    captioned["caption"] = json!("夏季攝影展");
    queue_file(&f, "original", &bytes);
    publish(&f, captioned).await;
    assert_card(&f, CHAT, 60, 101, false).await;

    let mut variant = bytes.clone();
    variant[12000] ^= 1;
    queue_file(&f, "variant", &variant);
    publish(&f, media("photo", "variant", 102, 61)).await;
    assert_card(&f, CHAT, 61, 102, false).await;

    let mut protected = media("photo", "original", 103, 62);
    protected["has_protected_content"] = json!(true);
    publish(&f, protected).await;
    assert!(f.calls("banChatMember").is_empty());
    let mut edit = media("photo", "reencoded", 102, 61);
    edit["edit_date"] = json!(NOW + 3);
    queue_file(&f, "reencoded", &bytes);
    f.dispatch("edited_message", edit).await;
    assert_card(&f, CHAT, 61, 102, true).await;
}
