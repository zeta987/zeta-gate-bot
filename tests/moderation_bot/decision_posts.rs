use super::*;
use zeta_gate::judge::Supplement;

const SALE: &str = "🧰 雲端模型 API k\u{e01ab}ey 現貨供應\n@example_seller ← 業務詳情，本帳號不回覆";
const BAN: (&str, &str) = ("LLM_BAN_CHAT_IDS", "-100123");
const MEDIA: (&str, &str) = ("LLM_MEDIA_CHAT_IDS", "-100123");
const JPEG: &[u8] = b"\xff\xd8\xff\xe0";
const GROUPS: &str = "-100123,-100321,-100111,-100222";
const MANAGED: &[(&str, &str)] = &[
    ("ALLOWED_CHAT_IDS", GROUPS),
    ("SHARED_CONFIRMATION_GROUPS", GROUPS),
    ("LLM_BIO_CHAT_IDS", GROUPS),
    ("LLM_MEDIA_CHAT_IDS", GROUPS),
    ("LLM_BAN_CHAT_IDS", GROUPS),
    ("JOIN_RULES", "auto"),
    ("LEARNER_MODE", "on"),
];

struct PostJudge {
    verdict: JudgeOutcome,
    media: Mutex<Vec<(&'static str, Vec<u8>)>>,
    text_calls: AtomicI64,
    expected_chat: AtomicI64,
}

impl Judge for PostJudge {
    fn assess_offer<'a>(
        &'a self,
        input: &'a JudgeInput,
        scope: &'a str,
    ) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
        let chat = self.expected_chat.load(Ordering::Relaxed);
        assert_eq!(scope, zeta_gate::gate::verifier::digest(&format!("cloud-offer:{chat}")));
        self.assess(input)
    }

    fn assess<'a>(&'a self, _: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
        self.text_calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(ready(self.verdict.clone()))
    }

    fn assess_supplement<'a>(
        &'a self,
        _: &'a JudgeInput,
        supplement: Supplement<'a>,
    ) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
        let Supplement::Media { mime_type, bytes, .. } = supplement else {
            panic!("profile assessment was not enabled");
        };
        self.media.lock().unwrap().push((mime_type, bytes.to_vec()));
        Box::pin(ready(self.verdict.clone()))
    }
}

async fn setup(
    mode: &str,
    llm: &str,
    flags: &[(&str, &str)],
    provider: &str,
    p_spam: f32,
) -> (Fixture, Arc<PostJudge>) {
    setup_with_outcome(
        mode,
        llm,
        flags,
        JudgeOutcome::Verdict {
            provider: provider.into(),
            p_spam,
        },
    )
    .await
}

async fn setup_with_outcome(
    mode: &str,
    llm: &str,
    flags: &[(&str, &str)],
    verdict: JudgeOutcome,
) -> (Fixture, Arc<PostJudge>) {
    let mut options = vec![
        ("LLM_MODE", llm),
        ("LLM_PROVIDER", "gemini"),
        ("LLM_FALLBACK_PROVIDER", "openai"),
    ];
    options.extend_from_slice(flags);
    let mut f = Fixture::open_with(mode, true, &options).await;
    f.db.record_join(CHAT, SENDER, NOW - 1800, "join", None, "Fixture")
        .await
        .unwrap();
    let judge = Arc::new(PostJudge {
        verdict,
        media: Mutex::default(),
        text_calls: AtomicI64::default(),
        expected_chat: AtomicI64::new(CHAT),
    });
    f.bot = f.bot.with_judge(judge.clone());
    (f, judge)
}

#[tokio::test]
async fn decisive_seller_posts_in_each_managed_group_are_revoked_and_audited() {
    let (f, judge) = setup("enforce", "assist", MANAGED, "gemini", 0.99).await;
    for (chat, sender, text) in [
        (CHAT, SENDER, PITCH),
        (CHANNEL, 51, OFFER),
        (-100111, 52, SALE),
        (-100222, 53, "雲端模型 key 現貨供應，業務洽詢 @fixture_dealer"),
    ] {
        judge.expected_chat.store(chat, Ordering::Relaxed);
        if chat != CHAT {
            f.db.record_join(chat, sender, NOW - 1800, "join", None, "Fixture")
                .await
                .unwrap();
        }
        f.db.index_message(chat, 101, sender, NOW, false).await.unwrap();
        let mut post = message(102, sender, text);
        post["chat"] = group(chat);
        f.dispatch("message", post).await;
        let ban = json!({"chat_id":chat,"user_id":sender,"revoke_messages":true});
        assert!(f.calls("banChatMember").contains(&ban), "{chat} {text}");
        assert!(
            f.calls("deleteMessages")
                .iter()
                .any(|body| { body["chat_id"] == chat && body["message_ids"] == json!([101, 102]) })
        );
        let card = f.card();
        assert_eq!(card["chat_id"], CARD_CHAT);
        let case = f.case_for(&Fixture::callback_data(&card, ":undo")).await;
        assert_eq!((case.chat_id, case.user_id, case.message_id), (chat, sender, 102));
        assert_eq!(case.state, "banned");
    }
    assert_eq!(judge.text_calls.load(Ordering::Relaxed), 4);
    assert_eq!(f.calls("banChatMember").len(), 4);
}

async fn assert_central_review(f: &Fixture, id: i64) {
    for method in ["banChatMember", "restrictChatMember", "deleteMessage", "deleteMessages"] {
        assert!(f.calls(method).is_empty(), "unexpected {method} for post {id}");
    }
    let card = f.card();
    assert_eq!(card["chat_id"], CARD_CHAT);
    let case = f.case_for(&Fixture::callback_data(&card, ":confirm")).await;
    assert_eq!((case.chat_id, case.user_id, case.message_id), (CHAT, SENDER, id));
    assert_eq!((case.action.as_str(), case.state.as_str()), ("review", "open"));
}

#[tokio::test]
async fn uncertain_offers_and_unconfirmed_repeats_only_reach_central_review() {
    for (provider, score) in [("gemini", 0.80), ("gemini", 0.97), ("openai", 0.99)] {
        let (f, judge) = setup("enforce", "assist", MANAGED, provider, score).await;
        for (id, text) in [(101, PITCH), (102, PITCH), (103, OFFER)] {
            f.dispatch("message", message(id, SENDER, text)).await;
            assert_central_review(&f, id).await;
        }
        assert!(judge.text_calls.load(Ordering::Relaxed) > 0);
    }
    let (f, judge) = setup_with_outcome(
        "enforce",
        "assist",
        MANAGED,
        JudgeOutcome::NoOpinion {
            reason: "timeout".into(),
        },
    )
    .await;
    f.dispatch("message", message(101, SENDER, OFFER)).await;
    assert_eq!(judge.text_calls.load(Ordering::Relaxed), 1);
    assert_central_review(&f, 101).await;
}

#[tokio::test]
async fn weak_sales_signal_without_destination_gets_review_but_chatter_stays_quiet() {
    let (f, judge) = setup("enforce", "assist", MANAGED, "gemini", 0.99).await;
    f.dispatch("message", message(101, SENDER, "午安，今天的天氣真好"))
        .await;
    assert!(f.calls("sendMessage").is_empty());
    let before = judge.text_calls.load(Ordering::Relaxed);
    f.dispatch("message", message(102, SENDER, "出售官key")).await;
    assert_eq!(judge.text_calls.load(Ordering::Relaxed), before + 1);
    assert_central_review(&f, 102).await;
}

#[tokio::test]
async fn review_and_completed_card_keep_the_source_group_and_author() {
    let f = Fixture::open("shadow", true).await;
    let mut post = message(101, SENDER, OFFER);
    post["chat"]["title"] = json!("Example Group");
    post["chat"]["username"] = json!("example_group");
    post["chat"]["invite_link"] = json!("https://t.me/+ExampleInvite");
    post["from"]["first_name"] = json!("Alice");
    post["from"]["last_name"] = json!("Fixture");
    f.dispatch("message", post).await;
    let card = f.card();
    let text = card["text"].as_str().unwrap();
    let linked = format!("群組 <a href=\"https://t.me/example_group\">Example Group</a> <code>{CHAT}</code>");
    assert!(text.contains(&linked));
    assert!(!text.contains("ExampleInvite"));
    assert!(text.contains(&format!(
        "對象 <a href=\"tg://user?id={SENDER}\">Alice Fixture</a> <code>{SENDER}</code>"
    )));
    let data = Fixture::callback_data(&card, ":legit");
    let case = f.case_for(&data).await;
    let mut click = callback(&data, ADMIN, CARD_CHAT, case.card_message_id.unwrap());
    click["from"]["first_name"] = json!("Moderator");
    click["message"]["chat"]["title"] = json!("Headquarters");
    // Telegram sends the visible text, without the outbound HTML formatting.
    let identity = format!("群組 Example Group {CHAT}\n對象 Alice Fixture {SENDER}");
    let heading = "🛡️ 審核";
    click["message"]["text"] = json!(format!("{heading}\n{identity}\n訊息 101　新成員\n<example>"));
    click["message"]["entities"] = json!([{
        "type":"text_link", "offset":format!("{heading}\n群組 ").encode_utf16().count(),
        "length":"Example Group".len(), "url":"https://t.me/example_group"
    }]);
    let calls = f.api.wire.calls().len();
    f.dispatch("callback_query", click).await;
    assert!(
        !f.api.wire.calls()[calls..]
            .iter()
            .any(|(method, body)| { method == "getChat" || method == "getChatMember" && body["user_id"] == SENDER })
    );
    let edits = f.calls("editMessageText");
    let completed = edits.last().unwrap()["text"].as_str().unwrap();
    assert!(completed.contains(&linked), "{completed}");
    assert!(completed.contains(&format!(
        "對象 {} <code>{SENDER}</code>",
        texts::mention(SENDER, "Alice Fixture")
    )));
    assert!(completed.contains("&lt;example&gt;"));
    assert!(!completed.contains("Moderator"));
    assert!(!completed.contains("Headquarters"));
}

#[tokio::test]
async fn legacy_review_completion_restores_source_names_and_preserves_evidence() {
    let f = Fixture::open("shadow", true).await;
    f.dispatch("message", message(101, SENDER, OFFER)).await;
    let data = Fixture::callback_data(&f.card(), ":legit");
    let case = f.case_for(&data).await;
    let card_id = case.card_message_id.unwrap();
    f.db.note_chat(CHAT, "Example & Group", NOW).await.unwrap();
    f.db.record_join(CHAT, SENDER, NOW - 60, "join", None, "Alice <Fixture>")
        .await
        .unwrap();
    let mut click = callback(&data, ADMIN, CARD_CHAT, card_id);
    click["from"]["first_name"] = json!("Moderator");
    click["message"]["chat"]["title"] = json!("Headquarters");
    let heading = format!("🛡️ 廣告審核（影子模式） #{}", case.id);
    click["message"]["text"] = json!(format!(
        "{heading}\n群組 {CHAT}　訊息 101\n對象 {SENDER}　新成員　分數 6.0\n\n訊息\n<sample> & text"
    ));
    f.dispatch("callback_query", click).await;
    assert_eq!(f.case_for(&data).await.state, "legit");
    let edits = f.calls("editMessageText");
    let edit = edits.last().unwrap();
    assert_eq!(edit["chat_id"], CARD_CHAT);
    assert_eq!(edit["message_id"], card_id);
    let text = edit["text"].as_str().unwrap();
    assert!(text.contains(&heading));
    assert!(text.contains(&format!(
        "群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Example &amp; Group</a> <code>{CHAT}</code>"
    )));
    assert!(text.contains(&format!(
        "對象 <a href=\"tg://user?id={SENDER}\">Alice &lt;Fixture&gt;</a> <code>{SENDER}</code>"
    )));
    assert!(text.contains("訊息 <code>101</code>　新成員　分數 6.0\n\n訊息\n&lt;sample&gt; &amp; text"));
    assert!(text.ends_with(&format!("<b>{}</b>", texts::DONE)));
    assert!(!text.contains("Headquarters"));
    assert!(!text.contains("Moderator"));
}

#[tokio::test]
async fn legacy_card_at_a_former_headquarters_completes_without_new_identity_lookups() {
    let f = Fixture::open("shadow", true).await;
    f.dispatch("message", message(101, SENDER, OFFER)).await;
    let data = Fixture::callback_data(&f.card(), ":legit");
    let case = f.case_for(&data).await;
    let card_id = case.card_message_id.unwrap();
    f.db.set_case_card(case.id, CHANNEL, card_id).await.unwrap();
    let mut click = callback(&data, ADMIN, CHANNEL, card_id);
    let original = format!(
        "🛡️ 廣告審核（影子模式） #{}\n群組 {CHAT}　訊息 101\n對象 {SENDER}　新成員　分數 6.0",
        case.id
    );
    click["message"]["text"] = json!(original);
    let before = f.api.wire.calls().len();
    f.dispatch("callback_query", click).await;
    assert_eq!(f.case_for(&data).await.state, "legit");
    let calls = f.api.wire.calls();
    assert!(
        !calls[before..]
            .iter()
            .any(|(method, body)| { method == "getChat" || method == "getChatMember" && body["user_id"] == SENDER })
    );
    let edits = f.calls("editMessageText");
    let edit = edits.last().unwrap();
    assert_eq!(edit["chat_id"], CHANNEL);
    assert_eq!(edit["message_id"], card_id);
    assert_eq!(edit["text"], format!("{original}\n\n<b>{}</b>", texts::DONE));
}

#[tokio::test]
async fn channel_card_uses_the_sender_chat_title_without_a_user_mention() {
    let f = Fixture::open("shadow", true).await;
    let mut post = message(101, SENDER, OFFER);
    post["from"]["first_name"] = json!("Proxy Author");
    post["sender_chat"] = json!({"id":CHANNEL,"type":"channel","title":"Example Channel"});
    f.dispatch("message", post).await;
    let card = f.card();
    let text = card["text"].as_str().unwrap();
    assert!(text.contains(&format!("對象 Example Channel <code>{CHANNEL}</code>")));
    assert!(!text.contains("tg://user"));
    assert!(!text.contains("Proxy Author"));
}

#[tokio::test]
async fn opted_in_gemini_ban_revokes_and_cleans_up_indexed_posts() {
    let (f, judge) = setup("enforce", "assist", &[BAN], "gemini", 0.99).await;
    f.dispatch("message", message(101, SENDER, "嗨")).await;
    assert_eq!(f.db.member_meta(CHAT, SENDER).await.unwrap().clean_msgs, 0);
    f.dispatch("message", message(102, SENDER, SALE)).await;
    assert_eq!(judge.text_calls.load(Ordering::Relaxed), 1);
    f.assert_unguarded_ban(102).await;
    let ban = &f.calls("banChatMember")[0];
    assert_eq!(ban["chat_id"], CHAT);
    assert_eq!(ban["revoke_messages"], true);
    assert!(ban.get("until_date").is_none());
    assert_eq!(f.calls("deleteMessages")[0]["message_ids"], json!([101, 102]));
}

#[tokio::test]
async fn permanent_ban_requires_opt_in_modes_primary_verdict_and_own_pitch() {
    for (mode, llm, flags, provider, score, context) in [
        ("enforce", "assist", &[][..], "gemini", 0.99, json!({})),
        ("shadow", "assist", &[BAN], "gemini", 0.99, json!({})),
        ("confirmed", "assist", &[BAN], "gemini", 0.99, json!({})),
        ("enforce", "shadow", &[BAN], "gemini", 0.99, json!({})),
        ("enforce", "assist", &[BAN], "openai", 0.99, json!({})),
        ("enforce", "assist", &[BAN], "gemini", 0.01, json!({})),
        (
            "enforce",
            "assist",
            &[BAN],
            "gemini",
            0.99,
            json!({"quote":{"text":"引用範例","position":0}}),
        ),
        (
            "enforce",
            "assist",
            &[BAN],
            "gemini",
            0.99,
            json!({"forward_origin":{"type":"user","sender_user":user(51),"date":NOW-60}}),
        ),
    ] {
        let (f, _) = setup(mode, llm, flags, provider, score).await;
        let mut post = message(101, SENDER, SALE);
        post.as_object_mut()
            .unwrap()
            .extend(context.as_object().unwrap().clone());
        f.dispatch("message", post).await;
        assert!(
            f.calls("banChatMember").is_empty(),
            "{mode} {llm} {provider} {score} {context}"
        );
    }
}

fn attachment(kind: &str, mime: &str, unique_id: &str) -> Value {
    let mut post = json!({"message_id":101,"date":NOW,"chat":group(CHAT),"from":user(SENDER)});
    let file = json!({"file_id":format!("file_{unique_id}"),"file_unique_id":unique_id,
        "mime_type":mime,"duration":2,"width":12,"height":12});
    post[kind] = if kind == "photo" { json!([file]) } else { file };
    post
}

fn queue_file(f: &Fixture, unique_id: &str, bytes: &[u8]) {
    f.api.wire.push_result(
        "getFile",
        Ok(json!({"file_unique_id":unique_id,"file_path":"files/file_1"})),
    );
    f.api.wire.push_download(Some(bytes.to_vec()));
}

#[tokio::test]
async fn media_only_verdict_opens_review_without_punishment_or_repeat_evidence() {
    for (kind, mime, bytes) in [
        ("photo", "image/jpeg", JPEG),
        ("video", "video/mp4", b"\0\0\0\x18ftypisom"),
        ("audio", "audio/mpeg", b"ID3"),
        ("voice", "audio/ogg", b"OggS"),
    ] {
        let (f, judge) = setup("enforce", "assist", &[MEDIA, BAN], "gemini", 0.99).await;
        queue_file(&f, "b", bytes);
        f.dispatch("message", attachment(kind, mime, "b")).await;
        assert_eq!(*judge.media.lock().unwrap(), [(mime, bytes.to_vec())], "{kind}");
        assert_eq!(judge.text_calls.load(Ordering::Relaxed), 0);
        let card = f.card();
        let text = card["text"].as_str().unwrap();
        assert!(text.contains("https://t.me/c/123/101"));
        assert!(text.contains(&format!(
            "群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Test</a> <code>{CHAT}</code>"
        )));
        assert!(text.contains(&format!(
            "對象 <a href=\"tg://user?id={SENDER}\">Test</a> <code>{SENDER}</code>"
        )));
        let case = f.case_for(&Fixture::callback_data(&f.card(), ":confirm")).await;
        assert_eq!((case.message_id, case.action.as_str()), (101, "review"));
        assert!(!f.db.recent_actionable(CHAT, SENDER, 102, NOW).await.unwrap());
        for method in ["banChatMember", "restrictChatMember", "deleteMessage", "deleteMessages"] {
            assert!(f.calls(method).is_empty(), "{kind} {method}");
        }
    }
}

#[tokio::test]
async fn shadow_media_assessment_does_not_open_a_case() {
    let (f, judge) = setup("enforce", "shadow", &[MEDIA], "gemini", 0.99).await;
    queue_file(&f, "b", JPEG);
    f.dispatch("message", attachment("photo", "image/jpeg", "b")).await;
    assert_eq!(judge.media.lock().unwrap().len(), 1);
    assert!(f.calls("sendMessage").is_empty());
    assert!(f.calls("banChatMember").is_empty());
    assert!(f.calls("restrictChatMember").is_empty());
}

#[tokio::test]
async fn unavailable_or_refused_media_goes_only_to_headquarters() {
    for outcome in [
        JudgeOutcome::NoOpinion {
            reason: "timeout".into(),
        },
        JudgeOutcome::Refused {
            provider: "gemini".into(),
        },
    ] {
        let (f, _) = setup_with_outcome("enforce", "assist", MANAGED, outcome).await;
        queue_file(&f, "unrated", JPEG);
        f.dispatch("message", attachment("photo", "image/jpeg", "unrated"))
            .await;
        assert_central_review(&f, 101).await;
        assert!(!f.db.recent_actionable(CHAT, SENDER, 102, NOW).await.unwrap());
    }
}

#[tokio::test]
async fn unavailable_download_goes_to_hq_but_invalid_content_is_never_uploaded() {
    let (f, judge) = setup("enforce", "assist", MANAGED, "gemini", 0.99).await;
    queue_file(&f, "invalid_photo", b"invalid");
    f.dispatch("message", attachment("photo", "image/jpeg", "invalid_photo"))
        .await;
    assert!(f.calls("sendMessage").is_empty());
    f.api.wire.push_result("getFile", Err(TgError::new(503, "test")));
    let mut failed = attachment("photo", "image/jpeg", "missing_photo");
    failed["message_id"] = json!(102);
    f.dispatch("message", failed).await;
    assert!(judge.media.lock().unwrap().is_empty());
    assert_central_review(&f, 102).await;
    assert!(!f.db.recent_actionable(CHAT, SENDER, 103, NOW).await.unwrap());
}

#[tokio::test]
async fn occupied_media_slots_route_the_next_newcomer_to_hq() {
    struct HoldingJudge {
        busy: tokio::sync::Semaphore,
        release: tokio::sync::Notify,
    }
    impl Judge for HoldingJudge {
        fn assess<'a>(&'a self, _: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
            panic!("unexpected text assessment")
        }
        fn assess_supplement<'a>(
            &'a self,
            _: &'a JudgeInput,
            _: Supplement<'a>,
        ) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
            Box::pin(async move {
                self.busy.add_permits(1);
                self.release.notified().await;
                JudgeOutcome::Verdict {
                    provider: "gemini".into(),
                    p_spam: 0.01,
                }
            })
        }
    }
    let (mut f, _) = setup("enforce", "assist", MANAGED, "gemini", 0.99).await;
    let judge = Arc::new(HoldingJudge {
        busy: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Notify::new(),
    });
    f.bot = f.bot.with_judge(judge.clone());
    let occupied = |id| {
        queue_file(&f, "fixture_photo", JPEG);
        let mut post = attachment("photo", "image/jpeg", "fixture_photo");
        post["from"] = user(id);
        post["message_id"] = json!(id);
        f.dispatch("message", post)
    };
    let third = async {
        let _both = tokio::time::timeout(Duration::from_secs(4), judge.busy.acquire_many(2))
            .await
            .unwrap()
            .unwrap();
        f.dispatch("message", attachment("photo", "image/jpeg", "third")).await;
        assert_central_review(&f, 101).await;
        assert_eq!(f.calls("getFile").len(), 2);
        judge.release.notify_waiters();
    };
    tokio::join!(occupied(51), occupied(52), third);
}

#[tokio::test]
async fn media_fetch_skips_disabled_protected_invalid_admin_and_pending_posts() {
    let photo = attachment("photo", "image/jpeg", "b");
    let (disabled, judge) = setup("enforce", "assist", &[], "gemini", 0.99).await;
    disabled.dispatch("message", photo.clone()).await;
    assert!(disabled.calls("getFile").is_empty());
    assert!(judge.media.lock().unwrap().is_empty());

    let (f, judge) = setup("enforce", "assist", &[MEDIA], "gemini", 0.99).await;
    let mut protected = photo.clone();
    protected["has_protected_content"] = json!(true);
    f.dispatch("message", protected).await;
    let mut invalid = photo.clone();
    invalid["message_id"] = json!(102);
    invalid["photo"][0]["file_unique_id"] = Value::Null;
    f.dispatch("message", invalid).await;
    let mut admin = photo.clone();
    admin["message_id"] = json!(103);
    admin["from"] = user(ADMIN);
    f.dispatch("message", admin).await;
    f.db.create_session(NewSession {
        sid: "fixture-media-pending",
        kind: "direct",
        chat_id: CHAT,
        chat_title: "Test",
        user_id: SENDER,
        user_name: "Test",
        now: NOW,
        expires_at: NOW + 300,
        query_id: None,
        user_chat_id: None,
        restore_perms: None,
    })
    .await
    .unwrap();
    let mut pending = photo;
    pending["message_id"] = json!(104);
    f.dispatch("message", pending).await;
    assert!(f.calls("getFile").is_empty());
    assert!(judge.media.lock().unwrap().is_empty());
}

#[tokio::test]
async fn media_edit_with_unchanged_caption_is_reassessed_once_per_attachment() {
    let (f, judge) = setup("enforce", "assist", &[MEDIA], "gemini", 0.01).await;
    for (kind, id) in [("message", "b"), ("edited_message", "c")] {
        let mut photo = attachment("photo", "image/jpeg", id);
        photo["caption"] = json!("相簿");
        if kind == "edited_message" {
            photo["edit_date"] = json!(NOW + 1);
        }
        queue_file(&f, id, JPEG);
        f.dispatch(kind, photo.clone()).await;
        f.dispatch(kind, photo).await;
    }
    assert_eq!(f.calls("getFile").len(), 2);
    assert_eq!(judge.media.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn confirmed_rule_ban_skips_media_fetch() {
    let (f, judge) = setup("enforce", "assist", &[MEDIA], "gemini", 0.01).await;
    f.seed_confirmed().await;
    let mut photo = attachment("photo", "image/jpeg", "b");
    photo["caption"] = json!(OFFER);
    f.dispatch("message", photo).await;
    f.assert_unguarded_ban(101).await;
    assert!(f.calls("getFile").is_empty());
    assert!(judge.media.lock().unwrap().is_empty());
}

#[tokio::test]
async fn media_requires_a_fresh_role_check_even_after_a_cached_member_lookup() {
    for promote in [true, false] {
        let (f, judge) = setup("enforce", "assist", &[MEDIA], "gemini", 0.99).await;
        f.dispatch("message", message(80, SENDER, "Hi")).await;
        if promote {
            f.api.admins.lock().unwrap().insert(SENDER);
        } else {
            f.api.wire.push_result("getChatMember", Err(TgError::new(503, "test")));
        }
        queue_file(&f, "abc", JPEG);
        f.dispatch("message", attachment("photo", "image/jpeg", "abc")).await;
        assert!(judge.media.lock().unwrap().is_empty());
        assert!(f.calls("banChatMember").is_empty());
        assert!(f.calls("sendMessage").is_empty());
    }
}

#[tokio::test]
async fn command_caption_cannot_hide_a_photo() {
    let (f, judge) = setup("enforce", "assist", &[MEDIA], "gemini", 0.99).await;
    let mut post = attachment("photo", "image/jpeg", "command_photo");
    post["caption"] = json!("/help");
    post["caption_entities"] = json!([{"type":"bot_command","offset":0,"length":5}]);
    queue_file(&f, "command_photo", JPEG);
    f.dispatch("message", post).await;
    assert_eq!(judge.media.lock().unwrap().len(), 1);
    assert!(f.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn only_human_confirmation_can_turn_a_repeated_media_review_into_a_peer_ban() {
    for confirm in [false, true] {
        let (f, _) = setup(
            "enforce",
            "assist",
            &[
                ("ALLOWED_CHAT_IDS", "-100123,-100321"),
                ("SHARED_CONFIRMATION_GROUPS", "-100123,-100321"),
                ("LLM_MEDIA_CHAT_IDS", "-100123,-100321"),
                ("LLM_BAN_CHAT_IDS", "-100123,-100321"),
            ],
            "gemini",
            0.99,
        )
        .await;
        let first = attachment("photo", "image/jpeg", "same_picture");
        queue_file(&f, "same_picture", JPEG);
        f.dispatch("message", first.clone()).await;
        let card = f.card();
        assert!(f.calls("banChatMember").is_empty());
        let data = Fixture::callback_data(&card, if confirm { ":confirm" } else { ":legit" });
        let case = f.case_for(&data).await;
        f.dispatch(
            "callback_query",
            callback(&data, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
        assert_eq!(
            f.db.get_case(case.id).await.unwrap().unwrap().state,
            if confirm { "confirmed" } else { "legit" }
        );
        let mut peer = first;
        peer["chat"] = group(CHANNEL);
        peer["from"] = user(51);
        f.db.record_join(CHANNEL, 51, NOW - 60, "join", None, "Example")
            .await
            .unwrap();
        queue_file(&f, "same_picture", JPEG);
        f.dispatch("message", peer).await;
        let peer_bans = f
            .calls("banChatMember")
            .into_iter()
            .filter(|b| b["chat_id"] == CHANNEL && b["user_id"] == 51)
            .count();
        assert_eq!(peer_bans, usize::from(confirm));
    }
}
