use super::teaching::{PHOTO_AD, ROTATED_PHOTO_AD, keep_legacy_mode};
use super::*;
use zeta_gate::gate::verifier::digest;
use zeta_gate::judge::Supplement;

const DEST: &str = "t.me/+AbC_fIx-42";

async fn setup(mode: &str, destination: &str) -> Fixture {
    let rule = digest(&format!("gate-bio-v1:{destination}"));
    let fixture = if destination.is_empty() {
        Fixture::open(mode, true).await
    } else {
        Fixture::open_with(mode, true, &[("GATE_BIO_DENYLIST", &rule)]).await
    };
    fixture.api.admins.lock().unwrap().insert(BOT);
    fixture.api.wire.push_result(
        "getChat",
        Ok(json!({"id":SENDER,"type":"private","bio":format!("歡迎交流 https://{DEST}")})),
    );
    fixture
}

fn native_join(actor: i64, date: i64) -> Value {
    json!({
        "chat":group(CHAT), "from":user(actor), "date":date,
        "old_chat_member":{"status":"left","user":user(SENDER)},
        "new_chat_member":{"status":"member","user":user(SENDER)}
    })
}

pub(super) async fn join(fixture: &Fixture, actor: i64) {
    fixture.dispatch("chat_member", native_join(actor, NOW)).await;
}

async fn service_join(fixture: &Fixture) {
    fixture
        .dispatch(
            "message",
            json!({
                "chat":group(CHAT), "from":user(SENDER), "date":NOW,
                "message_id":101, "new_chat_members":[user(SENDER)]
            }),
        )
        .await;
}

#[tokio::test]
async fn service_join_and_its_request_twin_never_authorize_a_ban() {
    let fixture = setup("enforce", DEST).await;
    service_join(&fixture).await;
    assert!(fixture.calls("banChatMember").is_empty());
    let mut request = native_join(SENDER, NOW);
    request["via_join_request"] = json!(true);
    fixture.dispatch("chat_member", request).await;
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.db.ban_record(CHAT, SENDER).await.unwrap().is_none());
}

#[tokio::test]
async fn stale_self_join_cannot_override_a_newer_admin_invitation() {
    let fixture = setup("enforce", DEST).await;
    join(&fixture, ADMIN).await;
    let member = fixture.db.get_member(CHAT, SENDER).await.unwrap().unwrap();
    assert_eq!(member.joined_at, Some(NOW));
    fixture.dispatch("chat_member", native_join(SENDER, NOW - 60)).await;
    assert!(fixture.calls("restrictChatMember").is_empty());
    assert!(fixture.calls("banChatMember").is_empty());
    let member = fixture.db.get_member(CHAT, SENDER).await.unwrap().unwrap();
    assert_eq!(member.joined_at, Some(NOW));
}

#[tokio::test]
async fn native_direct_join_checks_pending_service_gate_once_and_removes_prompt() {
    let fixture = setup("enforce", DEST).await;
    service_join(&fixture).await;
    assert!(fixture.calls("banChatMember").is_empty());
    let session = fixture.db.active_session(CHAT, SENDER).await.unwrap().unwrap();
    let prompt = session.prompt_message_id.unwrap();
    join(&fixture, SENDER).await;
    join(&fixture, SENDER).await;
    assert_eq!(
        fixture.calls("banChatMember"),
        [json!({"chat_id":CHAT,"user_id":SENDER,"revoke_messages":true})]
    );
    assert!(fixture.db.active_session(CHAT, SENDER).await.unwrap().is_none());
    assert!(fixture.api.wire.calls().iter().any(|(method, body)| {
        body["chat_id"] == CHAT
            && match method.as_str() {
                "deleteMessage" => body["message_id"] == prompt,
                "deleteMessages" => body["message_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(prompt))),
                "editMessageReplyMarkup" | "editMessageText" => {
                    body["message_id"] == prompt
                        && body["reply_markup"]["inline_keyboard"]
                            .as_array()
                            .is_none_or(Vec::is_empty)
                }
                _ => false,
            }
    }));
}

#[tokio::test]
async fn failed_redelivery_does_not_charge_a_timeout_for_a_deleted_prompt() {
    let f = setup("confirmed", DEST).await;
    service_join(&f).await;
    f.api
        .wire
        .push_result("banChatMember", Err(TgError::new(503, "fixture")));
    join(&f, SENDER).await;
    assert_eq!(f.calls("banChatMember").len(), 1);
    f.api.wire.push_result("sendMessage", Err(TgError::new(400, "fixture")));
    f.clock.advance(Duration::from_secs(31));
    f.verifier.sweep_once().await.unwrap();
    let gate = f.db.active_session(CHAT, SENDER).await.unwrap().unwrap();
    assert_eq!((gate.prompt_message_id, gate.prompt_at), (None, None));
    f.clock.advance(Duration::from_secs(3600));
    f.verifier.sweep_once().await.unwrap();
    assert_eq!(f.db.failures_since(CHAT, SENDER, NOW).await.unwrap(), 0);
}

async fn assert_gate(fixture: &Fixture) {
    let session = fixture.db.active_session(CHAT, SENDER).await.unwrap().unwrap();
    assert!(session.prompt_message_id.is_some());
    assert_eq!(fixture.card()["chat_id"], CHAT);
    assert!(fixture.db.ban_record(CHAT, SENDER).await.unwrap().is_none());
}

const MANUAL_SETTINGS: &[(&str, &str)] = &[
    ("ALLOWED_CHAT_IDS", "-100123,-100321,-100456,-100789,-100999"),
    ("SHARED_CONFIRMATION_GROUPS", "-100123,-100321,-100456,-100789"),
];

async fn manual_gate(mode: &str, command: &str) -> Fixture {
    let fixture = Fixture::open_with(mode, true, MANUAL_SETTINGS).await;
    fixture.enable_review_owner(CENTER_ADMIN);
    fixture
        .dispatch("message", learner::admin_command(301, CENTER_ADMIN, command))
        .await;
    fixture
}

fn queue_status(fixture: &Fixture, emoji: &str, bio: &str) {
    fixture.api.wire.push_result(
        "getChat",
        Ok(json!({"id":SENDER,"type":"private","emoji_status_custom_emoji_id":emoji,"bio":bio})),
    );
}

fn sender_lookups(fixture: &Fixture) -> usize {
    fixture
        .calls("getChat")
        .iter()
        .filter(|body| body["chat_id"] == SENDER)
        .count()
}

async fn teach_status(f: &Fixture) {
    f.enable_review_owner(CENTER_ADMIN);
    f.dispatch(
        "message",
        learner::admin_command(300, CENTER_ADMIN, "/teachstatus emoji 123"),
    )
    .await;
}

async fn assert_status_review(f: &Fixture) {
    assert!(f.calls("banChatMember").is_empty());
    assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_none());
    let session = f.db.active_session(CHAT, SENDER).await.unwrap().unwrap();
    assert_eq!(session.status, "review");
    assert_eq!(session.prompt_message_id, None);
    review_action(f, false);
    let card = f.card();
    let text = card["text"].as_str().unwrap();
    assert!(text.contains("表情符號狀態符合共用規則 #1"), "{text}");
    assert!(!text.contains("AbC_fIx") && !text.contains("example.org") && !text.contains("@example_"));
}

#[tokio::test]
async fn taught_status_and_commercial_bio_require_one_full_judgment_then_a_live_profile_check() {
    for bio in [
        PHOTO_AD,
        "  像素夠高的請找我，每張陸拾元\n @example_art  ",
        "代開 VIP 會員 API 中轉，請聯絡 https://example.org/shop?item=3#info",
        SALE,
    ] {
        let (f, judge) = gemini_fixture("enforce", verdict(0.794_214_2)).await;
        teach_status(&f).await;
        queue_status(&f, "123", bio);
        queue_status(&f, "123", bio);
        join(&f, SENDER).await;
        join(&f, SENDER).await;
        assert_eq!(
            *judge.inputs.lock().unwrap(),
            [ProfileInput::Status(JudgeInput {
                text: bio.into(),
                ..Default::default()
            })]
        );
        assert_eq!(sender_lookups(&f), 2, "{bio}");
        let sends = f.calls("sendMessage");
        let text = sends.last().unwrap()["text"].as_str().unwrap();
        assert!(
            text.contains("表情符號狀態符合共用規則 #1") && text.contains("Gemini"),
            "{text}"
        );
        assert!(!text.contains(bio) && !text.contains("入群規則") && !text.contains("/teachall"));
        assert_eq!(
            f.calls("banChatMember"),
            [json!({"chat_id":CHAT,"user_id":SENDER,"revoke_messages":true})],
            "{bio}"
        );
        assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_some());
        assert!(f.db.active_session(CHAT, SENDER).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn taught_status_with_a_visible_route_but_no_offer_stays_in_review_even_at_full_score() {
    for bio in [
        "拿貨討論組，同業經驗分享 https://t.me/+AbC_fIx-42",
        "歡迎入群 https://t.me/+AbC_fIx-42",
        "個人攝影作品分享 https://example.org/gallery",
        "@example_art",
        "活動照片，每張壹佰元 @example_gallery",
    ] {
        let (f, judge) = gemini_fixture("enforce", verdict(1.0)).await;
        teach_status(&f).await;
        queue_status(&f, "123", bio);
        join(&f, SENDER).await;
        assert_eq!(
            *judge.inputs.lock().unwrap(),
            [ProfileInput::Status(JudgeInput {
                text: bio.into(),
                ..Default::default()
            })]
        );
        assert_eq!(sender_lookups(&f), 1);
        assert_status_review(&f).await;
    }
}

#[tokio::test]
async fn a_department_contact_or_question_is_not_a_commercial_offer_with_a_taught_status() {
    for bio in ["採購部門，請聯絡 @example_office", "有人招募代理嗎 @example_office"] {
        let (f, _) = gemini_fixture("enforce", verdict(1.0)).await;
        teach_status(&f).await;
        queue_status(&f, "123", bio);
        queue_status(&f, "123", bio);
        join(&f, SENDER).await;
        assert_status_review(&f).await;
    }
}

#[tokio::test]
async fn taught_status_alone_or_with_protected_bio_stays_local() {
    for bio in [
        "",
        RECRUIT,
        "收高清照片，每張伍元",
        "小心詐騙，請勿聯絡 收高清照片，每張伍元 @example_art",
        "引用原文：收高清照片，每張伍元 @example_art",
        "密碼 example 收高清照片，每張伍元 @example_art",
        "出售會員，請聯絡 @botfather",
        "出售會員，請聯絡 @fixture_friend",
    ] {
        let (f, judge) = gemini_fixture("enforce", verdict(1.0)).await;
        teach_status(&f).await;
        f.db.record_join(CHAT, 61, NOW - 60, "join", Some("fixture_friend"), "Friend")
            .await
            .unwrap();
        f.db.approve_member(CHAT, 61).await.unwrap();
        queue_status(&f, "123", bio);
        join(&f, SENDER).await;
        assert!(judge.inputs.lock().unwrap().is_empty(), "{bio}");
        assert_status_review(&f).await;
    }
}

#[tokio::test]
async fn taught_status_keeps_the_review_on_a_weak_or_unavailable_decision() {
    for answer in [
        verdict(0.794_214_1),
        verdict(f32::NAN),
        JudgeOutcome::Verdict {
            provider: "openai".into(),
            p_spam: 1.0,
        },
        JudgeOutcome::Refused {
            provider: "gemini".into(),
        },
        JudgeOutcome::NoOpinion {
            reason: "fixture".into(),
        },
    ] {
        let (f, judge) = gemini_fixture("enforce", answer).await;
        teach_status(&f).await;
        queue_status(&f, "123", PHOTO_AD);
        join(&f, SENDER).await;
        assert!(matches!(
            judge.inputs.lock().unwrap().as_slice(),
            [ProfileInput::Status(_)]
        ));
        assert_eq!(sender_lookups(&f), 1);
        assert_status_review(&f).await;
    }
}

#[tokio::test]
async fn a_stalled_status_judgment_leaves_time_for_a_review() {
    let (f, judge) = gemini_fixture("enforce", verdict(1.0)).await;
    teach_status(&f).await;
    queue_status(&f, "123", PHOTO_AD);
    let (entered, _waiting) = tokio::sync::oneshot::channel();
    let (release, paused) = tokio::sync::oneshot::channel();
    *judge.pause.lock().unwrap() = Some((entered, paused));
    tokio::time::timeout(Duration::from_secs(5), join(&f, SENDER))
        .await
        .unwrap();
    assert!(release.send(()).is_err());
    assert!(matches!(
        judge.inputs.lock().unwrap().as_slice(),
        [ProfileInput::Status(_)]
    ));
    assert_status_review(&f).await;
}

#[tokio::test]
async fn a_status_verdict_cannot_follow_a_changed_or_expired_profile() {
    for (emoji, bio, expiry) in [
        ("123", ROTATED_PHOTO_AD, NOW + 60),
        ("124", PHOTO_AD, NOW + 60),
        ("123", PHOTO_AD, NOW),
    ] {
        let (f, judge) = gemini_fixture("enforce", verdict(1.0)).await;
        teach_status(&f).await;
        queue_status(&f, "123", PHOTO_AD);
        f.api.wire.push_result(
            "getChat",
            Ok(json!({
                "id":SENDER, "type":"private", "bio":bio,
                "emoji_status_custom_emoji_id":emoji, "emoji_status_expiration_date":expiry
            })),
        );
        join(&f, SENDER).await;
        assert_eq!(sender_lookups(&f), 2);
        assert_eq!(judge.inputs.lock().unwrap().len(), 1);
        assert!(f.calls("banChatMember").is_empty());
        if bio != PHOTO_AD {
            assert_status_review(&f).await;
        } else {
            assert_gate(&f).await;
        }
    }
}

#[tokio::test]
async fn a_failed_status_recheck_or_newly_exempt_alias_cannot_authorize_a_ban() {
    for result in [
        Err(TgError::new(503, "fixture")),
        Ok(json!({
            "id":SENDER, "type":"private", "bio":SALE,
            "emoji_status_custom_emoji_id":"123", "active_usernames":["Example_Seller"]
        })),
    ] {
        let (f, judge) = gemini_fixture("enforce", verdict(1.0)).await;
        teach_status(&f).await;
        queue_status(&f, "123", SALE);
        f.api.wire.push_result("getChat", result);
        join(&f, SENDER).await;
        assert_eq!(sender_lookups(&f), 2);
        assert_eq!(judge.inputs.lock().unwrap().len(), 1);
        assert!(f.calls("banChatMember").is_empty());
        assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn withdrawing_the_status_rule_or_bot_rights_during_live_checks_prevents_the_ban() {
    for withdraw in [true, false] {
        let (f, judge) = gemini_fixture("enforce", verdict(1.0)).await;
        teach_status(&f).await;
        queue_status(&f, "123", PHOTO_AD);
        queue_status(&f, "123", PHOTO_AD);
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, paused) = tokio::sync::oneshot::channel();
        *f.api.pause_member_check.lock().unwrap() = Some((entered, paused));
        let change = async {
            tokio::time::timeout(Duration::from_secs(3), waiting)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(sender_lookups(&f), 2);
            if withdraw {
                f.dispatch(
                    "message",
                    learner::admin_command(302, CENTER_ADMIN, "/teachstatus remove 1"),
                )
                .await;
            } else {
                f.api.restrict_revoked.lock().unwrap().insert(BOT);
            }
            release.send(()).unwrap();
        };
        tokio::join!(join(&f, SENDER), change);
        assert_eq!(judge.inputs.lock().unwrap().len(), 1);
        assert!(f.calls("banChatMember").is_empty());
        assert_gate(&f).await;
    }
}

#[tokio::test]
async fn taught_status_does_not_rescore_a_blacklisted_destination_exact_copy_or_rotated_copy() {
    for (sample, bio, rotated) in [
        ("@example_seller", SALE, false),
        (PHOTO_AD, PHOTO_AD, false),
        (PHOTO_AD, ROTATED_PHOTO_AD, true),
    ] {
        let (f, judge) = gemini_fixture("enforce", verdict(1.0)).await;
        teach_status(&f).await;
        blacklist_copy(&f, sample).await;
        queue_status(&f, "123", bio);
        join(&f, SENDER).await;
        if rotated {
            assert!(matches!(
                judge.inputs.lock().unwrap().as_slice(),
                [ProfileInput::Rotated(_)]
            ));
        } else {
            assert!(judge.inputs.lock().unwrap().is_empty());
        }
        assert_eq!(sender_lookups(&f), 1);
        assert_eq!(f.calls("banChatMember").len(), 1);
    }
}

#[tokio::test]
async fn status_only_reviews_empty_bios_without_gemini_and_allows_source_moderator_decisions() {
    for (mode, approve) in [("confirmed", true), ("enforce", false)] {
        let fixture = manual_gate(mode, "/teachstatus emoji 123456789").await;
        queue_status(&fixture, "123456789", "");
        join(&fixture, SENDER).await;
        let data = review_action(&fixture, approve);
        let id = fixture.last_sent_id();
        let card = fixture.card();
        let text = card["text"].as_str().unwrap();
        assert!(text.contains("表情符號狀態") && !text.contains("123456789"), "{text}");
        assert!(fixture.calls("banChatMember").is_empty());
        assert_eq!(sender_lookups(&fixture), 1);
        let session = fixture.db.active_session(CHAT, SENDER).await.unwrap().unwrap();
        assert!(!session.flags.unwrap().contains("123456789"));
        fixture
            .dispatch("callback_query", callback(&data, CENTER_ADMIN, CARD_CHAT, id))
            .await;
        assert_eq!(sender_lookups(&fixture), 1);
        queue_status(&fixture, "123456789", "");
        fixture
            .dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id))
            .await;
        assert_eq!(
            fixture.calls("answerCallbackQuery").last().unwrap()["text"],
            texts::DONE
        );
        assert_eq!(fixture.calls("banChatMember").len(), usize::from(!approve));
        assert!(fixture.db.active_session(CHAT, SENDER).await.unwrap().is_none());
    }
}

async fn record_three_status_removals(fixture: &Fixture) {
    for target in [61, 62, 63] {
        fixture.api.wire.push_result(
            "getChat",
            Ok(json!({"id":target, "type":"private", "emoji_status_custom_emoji_id":"123"})),
        );
        fixture
            .dispatch(
                "chat_member",
                json!({
                    "chat":group(CHAT), "from":user(ADMIN), "date":NOW,
                    "old_chat_member":{"status":"member","user":user(target)},
                    "new_chat_member":{"status":"kicked","until_date":0,"user":user(target)}
                }),
            )
            .await;
    }
}

#[tokio::test]
async fn an_automatically_observed_status_cannot_enable_combined_bans() {
    let (f, judge) = gemini_fixture("enforce", verdict(1.0)).await;
    f.enable_review_owner(CENTER_ADMIN);
    record_three_status_removals(&f).await;
    queue_status(&f, "123", PHOTO_AD);
    join(&f, SENDER).await;
    assert!(judge.inputs.lock().unwrap().is_empty());
    assert_status_review(&f).await;
}

#[tokio::test]
async fn three_native_removals_enable_status_review_until_one_unban() {
    let fixture = manual_gate("enforce", "/teachstatus list").await;
    record_three_status_removals(&fixture).await;
    queue_status(&fixture, "123", "");
    join(&fixture, SENDER).await;
    let card = callback(
        &review_action(&fixture, false),
        ADMIN,
        CARD_CHAT,
        fixture.last_sent_id(),
    );
    assert!(fixture.calls("banChatMember").is_empty());
    fixture.clock.advance(Duration::from_secs(60));
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT), "from":user(ADMIN), "date":NOW+60,
                "old_chat_member":{"status":"kicked","until_date":0,"user":user(61)},
                "new_chat_member":{"status":"left","user":user(61)}
            }),
        )
        .await;
    queue_status(&fixture, "123", "");
    fixture.dispatch("callback_query", card).await;
    assert_eq!(sender_lookups(&fixture), 1);
    assert_eq!(
        fixture.calls("answerCallbackQuery").last().unwrap()["text"],
        texts::SESSION_GONE
    );
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn status_review_rechecks_the_exact_rule_and_bot_rights() {
    let fixture = manual_gate("enforce", "/teachstatus emoji 123").await;
    queue_status(&fixture, "123", "");
    join(&fixture, SENDER).await;
    let data = review_action(&fixture, false);
    let card = callback(&data, ADMIN, CARD_CHAT, fixture.last_sent_id());
    queue_status(&fixture, "124", "");
    fixture.dispatch("callback_query", card.clone()).await;
    fixture.api.restrict_revoked.lock().unwrap().insert(BOT);
    queue_status(&fixture, "123", "");
    fixture.dispatch("callback_query", card.clone()).await;
    fixture.api.restrict_revoked.lock().unwrap().remove(&BOT);
    fixture
        .dispatch(
            "message",
            learner::admin_command(302, CENTER_ADMIN, "/teachstatus remove 1"),
        )
        .await;
    let lookups = sender_lookups(&fixture);
    fixture.dispatch("callback_query", card.clone()).await;
    assert_eq!(sender_lookups(&fixture), lookups);
    fixture
        .dispatch(
            "message",
            learner::admin_command(303, CENTER_ADMIN, "/teachstatus emoji 123"),
        )
        .await;
    queue_status(&fixture, "123", "");
    fixture.dispatch("callback_query", card).await;
    assert_eq!(sender_lookups(&fixture), lookups + 1);
    assert!(fixture.calls("banChatMember").is_empty());
    assert_eq!(
        fixture.db.active_session(CHAT, SENDER).await.unwrap().unwrap().status,
        "review"
    );
}

#[tokio::test]
async fn status_never_expands_the_join_scope_or_overrides_bio_safeguards() {
    for mode in ["off", "shadow"] {
        let fixture = manual_gate(mode, "/teachstatus emoji 123").await;
        queue_status(&fixture, "123", "");
        join(&fixture, SENDER).await;
        assert_eq!(sender_lookups(&fixture), 0);
        assert_gate(&fixture).await;
    }
    for (bio, ban) in [("@example_seller", true), ("Beware of @example_seller", false)] {
        let fixture = manual_gate("enforce", "/teachstatus emoji 123").await;
        fixture
            .dispatch(
                "message",
                learner::admin_command(302, CENTER_ADMIN, "/teachall @example_seller"),
            )
            .await;
        queue_status(&fixture, "123", bio);
        join(&fixture, SENDER).await;
        assert_eq!(fixture.calls("banChatMember").len(), usize::from(ban));
        if !ban {
            let card = fixture.card();
            assert_eq!(card["chat_id"], CARD_CHAT);
            assert!(card["text"].as_str().unwrap().contains("防詐提醒"));
        }
    }
}

#[tokio::test]
async fn same_pack_annotates_existing_bio_reviews_only() {
    for bio in ["", PHOTO_AD, "Beware of @example_seller"] {
        let (fixture, judge) = gemini_fixture("enforce", verdict(1.0)).await;
        blacklist_copy(&fixture, "@example_seller").await;
        let sticker = |id: &str| json!({"type":"custom_emoji","custom_emoji_id":id,"set_name":"FixturePack"});
        fixture
            .api
            .wire
            .push_result("getCustomEmojiStickers", Ok(json!([sticker("123")])));
        fixture.api.wire.push_result(
            "getStickerSet",
            Ok(json!({
                "name":"FixturePack","sticker_type":"custom_emoji","stickers":[sticker("123"),sticker("124")]
            })),
        );
        fixture
            .dispatch(
                "message",
                learner::admin_command(302, CENTER_ADMIN, "/teachstatus emoji 123"),
            )
            .await;
        queue_status(&fixture, "124", bio);
        join(&fixture, SENDER).await;
        assert_eq!(sender_lookups(&fixture), 1);
        assert_eq!(fixture.calls("getStickerSet").len(), 1);
        assert!(fixture.calls("banChatMember").is_empty());
        assert!(judge.inputs.lock().unwrap().is_empty());
        if bio.is_empty() || bio == PHOTO_AD {
            assert_gate(&fixture).await;
        } else {
            let card = fixture.card();
            assert_eq!(card["chat_id"], CARD_CHAT);
            let text = card["text"].as_str().unwrap();
            assert!(
                text.contains("防詐提醒") && text.contains("同一表情包，僅供參考"),
                "{text}"
            );
        }
    }
}

#[tokio::test]
async fn manual_bio_url_checks_the_whole_page_in_a_multi_link_profile_without_a_judge() {
    for (page, hit) in [
        ("https://example.org/offers?a=1", true),
        ("https://example.org/offers?a=2", false),
        ("https://example.org/other?a=1", false),
    ] {
        let fixture = manual_gate("enforce", "/teachall https://example.org/offers?a=1").await;
        queue_bio(&fixture, &format!("https://example.com/news {page}"));
        join(&fixture, SENDER).await;
        assert_eq!(fixture.calls("banChatMember").len(), usize::from(hit), "{page}");
        if hit {
            assert_eq!(
                fixture.calls("banChatMember")[0],
                json!({"chat_id":CHAT,"user_id":SENDER,"revoke_messages":true})
            );
            assert!(fixture.db.active_session(CHAT, SENDER).await.unwrap().is_none());
            assert!(fixture.calls("sendMessage").iter().all(|msg| msg["chat_id"] != CHAT));
        } else {
            assert_gate(&fixture).await;
        }
    }
}

#[tokio::test]
async fn teachall_bare_destinations_match_without_a_judge() {
    for (sample, bio) in [
        (
            "https://example.org/offers?a=1",
            "最新優惠 https://example.org/offers?a=1",
        ),
        ("@example_seller", "請私訊 @example_seller"),
    ] {
        let f = manual_gate("confirmed", &format!("/teachall {sample}")).await;
        queue_bio(&f, bio);
        join(&f, SENDER).await;
        assert_eq!(
            f.calls("banChatMember"),
            [json!({"chat_id":CHAT,"user_id":SENDER,"revoke_messages":true})],
            "{sample}"
        );
        assert!(f.db.active_session(CHAT, SENDER).await.unwrap().is_none());
        let sends = f.calls("sendMessage");
        let text = sends.last().unwrap()["text"].as_str().unwrap();
        assert!(
            text.contains("共用素材 #2") && text.contains("/teachall list"),
            "{text}"
        );
        assert!(!text.contains(sample) && !text.contains("Gemini"));
    }
}

#[tokio::test]
async fn teachall_full_copy_does_not_blacklist_the_embedded_url() {
    for (bio, hit) in [(PHOTO_AD, true), ("https://t.me/+AbC_fIx-42", false)] {
        let f = manual_gate("enforce", &format!("/teachall {PHOTO_AD}")).await;
        queue_bio(&f, bio);
        join(&f, SENDER).await;
        assert_eq!(sender_lookups(&f), 1);
        assert_eq!(f.calls("banChatMember").len(), usize::from(hit), "{bio}");
        if hit {
            assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_some());
        } else {
            assert_gate(&f).await;
        }
    }
}

const LINKLESS_AD: &str = "招募兼職每天三百元，日結佣金，名額有限";

#[tokio::test]
async fn exact_linkless_ad_is_review_only_and_can_be_released() {
    for mode in ["enforce", "confirmed"] {
        let f = manual_gate(mode, &format!("/teachall {LINKLESS_AD}")).await;
        queue_bio(&f, LINKLESS_AD);
        join(&f, SENDER).await;
        assert_eq!(sender_lookups(&f), 1);
        assert!(f.calls("banChatMember").is_empty());
        assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_none());
        let session = f.db.active_session(CHAT, SENDER).await.unwrap().unwrap();
        assert_eq!(session.status, "review");
        assert_eq!(session.prompt_message_id, None);
        let card = f.card();
        let text = card["text"].as_str().unwrap();
        assert!(
            text.contains("簡介文案符合共用樣本 #2") && !text.contains(LINKLESS_AD),
            "{text}"
        );
        let release = review_action(&f, true);
        f.dispatch("callback_query", callback(&release, ADMIN, CARD_CHAT, f.last_sent_id()))
            .await;
        assert_eq!(f.calls("answerCallbackQuery").last().unwrap()["text"], texts::DONE);
        assert!(f.db.active_session(CHAT, SENDER).await.unwrap().is_none());
        assert!(f.calls("banChatMember").is_empty());
    }
}

#[tokio::test]
async fn linkless_bio_requires_an_active_exact_blacklist() {
    let greeting = "大家好，歡迎一起交流，謝謝大家支持";
    let warning = "小心詐騙，招募兼職每天三百元，日結佣金，名額有限";
    for (sample, bio) in [
        (LINKLESS_AD, "招募兼職每天四百元，日結佣金，名額有限"),
        (greeting, greeting),
        (warning, warning),
    ] {
        let f = manual_gate("enforce", &format!("/teachall {sample}")).await;
        queue_bio(&f, bio);
        join(&f, SENDER).await;
        assert!(f.calls("banChatMember").is_empty(), "{bio}");
        assert_gate(&f).await;
    }
    let f = manual_gate("enforce", &format!("/teachall {LINKLESS_AD}")).await;
    f.dispatch(
        "message",
        learner::admin_command(302, CENTER_ADMIN, "/teachall remove 2"),
    )
    .await;
    queue_bio(&f, LINKLESS_AD);
    join(&f, SENDER).await;
    assert!(f.calls("banChatMember").is_empty());
    assert_gate(&f).await;
}

#[tokio::test]
async fn withdrawn_linkless_sample_cannot_authorize_an_old_review() {
    let f = manual_gate("confirmed", &format!("/teachall {LINKLESS_AD}")).await;
    queue_bio(&f, LINKLESS_AD);
    join(&f, SENDER).await;
    let id = f.last_sent_id();
    let ban = review_action(&f, false);
    let release = review_action(&f, true);
    let card = f.card();
    let material = card["text"]
        .as_str()
        .unwrap()
        .split_once("共用樣本 #")
        .unwrap()
        .1
        .split_once('。')
        .unwrap()
        .0;
    assert_eq!(material, "2");
    f.dispatch(
        "message",
        learner::admin_command(302, CENTER_ADMIN, &format!("/teachall remove {material}")),
    )
    .await;
    queue_bio(&f, LINKLESS_AD);
    f.api.wire.push_result("getChat", Ok(group(CHAT)));
    f.dispatch("callback_query", callback(&ban, ADMIN, CARD_CHAT, id)).await;
    assert!(f.calls("banChatMember").is_empty());
    assert_eq!(
        f.db.active_session(CHAT, SENDER).await.unwrap().unwrap().status,
        "review"
    );
    f.dispatch("callback_query", callback(&release, ADMIN, CARD_CHAT, id))
        .await;
    assert_eq!(f.calls("answerCallbackQuery").last().unwrap()["text"], texts::DONE);
    assert!(f.db.active_session(CHAT, SENDER).await.unwrap().is_none());
}

#[tokio::test]
async fn legacy_teach_only_samples_cannot_enable_bio_checks() {
    for sample in ["@example_seller", LINKLESS_AD] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.db");
        let f = Fixture::open_at("enforce", true, MANUAL_SETTINGS, &path).await;
        blacklist_copy(&f, sample).await;
        drop(f);
        keep_legacy_mode(&dir, 301, "teach");
        let f = Fixture::open_at("enforce", true, MANUAL_SETTINGS, &path).await;
        queue_bio(&f, sample);
        join(&f, SENDER).await;
        assert_eq!(sender_lookups(&f), 0, "{sample}");
        assert!(f.calls("banChatMember").is_empty());
        assert_gate(&f).await;
    }
}

#[tokio::test]
async fn a_full_owner_ad_can_enable_bio_checks_without_blacklisting_its_embedded_link() {
    let f = manual_gate("enforce", "/teachall 低價出售 API key，請私訊 @example_seller").await;
    queue_bio(&f, "@example_seller");
    join(&f, SENDER).await;
    assert_eq!(sender_lookups(&f), 1);
    assert_gate(&f).await;
}

#[tokio::test]
async fn owner_copy_and_status_share_one_card_and_a_ban_must_still_match_both() {
    let f = manual_gate("confirmed", "/teachall 大家好謝謝大家支持 https://t.me/+AbC_fIx-42").await;
    f.dispatch(
        "message",
        learner::admin_command(302, CENTER_ADMIN, &format!("/teachall {PHOTO_AD}")),
    )
    .await;
    f.dispatch(
        "message",
        learner::admin_command(303, CENTER_ADMIN, "/teachstatus emoji 123"),
    )
    .await;
    queue_status(&f, "123", ROTATED_PHOTO_AD);
    join(&f, SENDER).await;
    let card = f.card();
    let text = card["text"].as_str().unwrap();
    assert!(text.contains("簡介文案符合共用樣本 #4"), "{text}");
    assert!(text.contains("表情符號狀態符合共用規則 #1"), "{text}");
    assert!(!text.contains("XyZ_nEw") && !text.contains("AbC_fIx"));
    assert!(f.calls("banChatMember").is_empty());
    let id = f.last_sent_id();
    let data = review_action(&f, false);
    for (emoji, bio) in [
        ("124", ROTATED_PHOTO_AD),
        ("123", "大家好謝謝大家支持 https://t.me/+XyZ_nEw-73"),
    ] {
        queue_status(&f, emoji, bio);
        f.api.wire.push_result("getChat", Ok(group(CHAT)));
        f.dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id))
            .await;
        assert!(f.calls("banChatMember").is_empty());
        assert_eq!(
            f.db.active_session(CHAT, SENDER).await.unwrap().unwrap().status,
            "review"
        );
    }
    f.dispatch(
        "callback_query",
        callback(&review_action(&f, true), ADMIN, CARD_CHAT, id),
    )
    .await;
    assert!(f.db.active_session(CHAT, SENDER).await.unwrap().is_none());
    assert!(f.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn an_owner_greeting_with_another_invite_keeps_the_ordinary_gate() {
    let f = manual_gate("enforce", "/teachall 大家好謝謝大家支持 https://t.me/+AbC_fIx-42").await;
    queue_bio(&f, "大家好謝謝大家支持 https://t.me/+XyZ_nEw-73");
    join(&f, SENDER).await;
    assert_gate(&f).await;
}

async fn blacklist_copy(f: &Fixture, copy: &str) {
    f.enable_review_owner(CENTER_ADMIN);
    f.dispatch(
        "message",
        learner::admin_command(301, CENTER_ADMIN, &format!("/teachall {copy}")),
    )
    .await;
}

#[tokio::test]
async fn exact_blacklisted_bio_bans_without_a_profile_judgment() {
    for mode in ["enforce", "confirmed"] {
        let (f, judge) = gemini_fixture(mode, verdict(0.0)).await;
        blacklist_copy(&f, PHOTO_AD).await;
        queue_bio(&f, PHOTO_AD);
        join(&f, SENDER).await;
        assert!(judge.inputs.lock().unwrap().is_empty());
        assert_eq!(
            f.calls("banChatMember"),
            [json!({"chat_id":CHAT,"user_id":SENDER,"revoke_messages":true})]
        );
        assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_some());
        assert!(f.db.active_session(CHAT, SENDER).await.unwrap().is_none());
        let sends = f.calls("sendMessage");
        let text = sends.last().unwrap()["text"].as_str().unwrap();
        assert!(text.contains("共用素材 #2") && text.contains("共用黑名單"), "{text}");
        assert!(!text.contains("Gemini") && !text.contains("AbC_fIx"));
    }
}

#[tokio::test]
async fn rotated_blacklisted_bio_sends_only_the_complete_current_bio_once() {
    for bio in [
        ROTATED_PHOTO_AD,
        &PHOTO_AD.replace("AbC_fIx", "abc_fix"),
        "  收高\u{200b}清照片，每張伍元\n https://t.me/+XyZ_nEw-73  ",
    ] {
        let (f, judge) = gemini_fixture("enforce", verdict(0.794_214_2)).await;
        blacklist_copy(&f, PHOTO_AD).await;
        queue_bio(&f, bio);
        join(&f, SENDER).await;
        join(&f, SENDER).await;
        assert_eq!(
            *judge.teaching.lock().unwrap(),
            [JudgeInput {
                text: PHOTO_AD.into(),
                destinations: vec![format!("https://{DEST}")],
                ..JudgeInput::default()
            }]
        );
        assert_eq!(
            *judge.inputs.lock().unwrap(),
            [ProfileInput::Rotated(JudgeInput {
                text: bio.into(),
                ..Default::default()
            })]
        );
        assert_eq!(
            f.calls("banChatMember"),
            [json!({"chat_id":CHAT,"user_id":SENDER,"revoke_messages":true})]
        );
        assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_some());
        assert!(f.db.active_session(CHAT, SENDER).await.unwrap().is_none());
        let sends = f.calls("sendMessage");
        let text = sends.last().unwrap()["text"].as_str().unwrap();
        assert!(text.contains("共用素材 #2") && text.contains("Gemini"), "{text}");
        assert!(!text.contains("AbC_fIx") && !text.contains("XyZ_nEw") && !text.contains("abc_fix"));
    }
}

#[tokio::test]
async fn rotated_copy_without_kick_vocabulary_still_gets_the_complete_bio_assessed() {
    let (f, judge) = gemini_fixture("enforce", verdict(0.4)).await;
    blacklist_copy(&f, "招募兼職每天三百元 @example_seller").await;
    let bio = "招募兼職每天三百元 @example_other";
    queue_bio(&f, bio);
    join(&f, SENDER).await;
    assert_eq!(
        *judge.inputs.lock().unwrap(),
        [ProfileInput::Rotated(JudgeInput {
            text: bio.into(),
            ..Default::default()
        })]
    );
    assert!(f.calls("banChatMember").is_empty());
    review_action(&f, false);
}

#[tokio::test]
async fn rotated_copy_pointing_to_the_members_own_alias_stays_local() {
    let (f, judge) = gemini_fixture("enforce", verdict(1.0)).await;
    blacklist_copy(&f, "招募兼職每天三百元 @example_seller").await;
    queue_bio(&f, "招募兼職每天三百元 @Example_Owner");
    join(&f, SENDER).await;
    assert!(judge.inputs.lock().unwrap().is_empty());
    assert_gate(&f).await;
}

#[tokio::test]
async fn sensitive_rotated_blacklisted_bio_goes_to_review_without_a_judgment() {
    let (f, judge) = gemini_fixture("enforce", verdict(1.0)).await;
    blacklist_copy(&f, &format!("密碼 example {PHOTO_AD}")).await;
    let teaching = judge.teaching.lock().unwrap().clone();
    queue_bio(&f, &format!("密碼 example {ROTATED_PHOTO_AD}"));
    join(&f, SENDER).await;
    assert_eq!(*judge.teaching.lock().unwrap(), teaching);
    assert!(judge.inputs.lock().unwrap().is_empty());
    assert!(f.calls("banChatMember").is_empty());
    assert_eq!(
        f.db.active_session(CHAT, SENDER).await.unwrap().unwrap().status,
        "review"
    );
    let card = f.card();
    let text = card["text"].as_str().unwrap();
    assert!(text.contains("簡介文案符合共用樣本 #2"), "{text}");
    assert!(!text.contains("密碼") && !text.contains("XyZ_nEw"));
}

#[tokio::test]
async fn weak_or_unavailable_rotated_bio_decisions_keep_the_sample_in_review() {
    for answer in [
        verdict(0.794_214_1),
        verdict(f32::NAN),
        JudgeOutcome::Verdict {
            provider: "openai".into(),
            p_spam: 1.0,
        },
        JudgeOutcome::Refused {
            provider: "gemini".into(),
        },
        JudgeOutcome::NoOpinion {
            reason: "fixture".into(),
        },
    ] {
        let (f, judge) = gemini_fixture("enforce", answer).await;
        blacklist_copy(&f, PHOTO_AD).await;
        queue_bio(&f, ROTATED_PHOTO_AD);
        join(&f, SENDER).await;
        assert_eq!(judge.inputs.lock().unwrap().len(), 1);
        assert!(f.calls("banChatMember").is_empty());
        assert_eq!(
            f.db.active_session(CHAT, SENDER).await.unwrap().unwrap().status,
            "review"
        );
        let card = f.card();
        assert_eq!(card["chat_id"], CARD_CHAT);
        let text = card["text"].as_str().unwrap();
        assert!(text.contains("簡介文案符合共用樣本 #2"), "{text}");
        assert!(!text.contains("XyZ_nEw") && !text.contains("AbC_fIx"));
    }
}

#[tokio::test]
async fn rotated_blacklisted_bio_requires_both_permissions_and_the_stricter_threshold() {
    for (bio_chats, ban_chats, threshold, score, calls) in [
        ("-100321", "-100123", "0.8", 1.0, 0),
        ("-100123", "-100321", "0.8", 1.0, 0),
        ("-100123", "-100123", "0.9", 0.89, 1),
        ("-100123", "-100123", "0.7", 0.79, 1),
    ] {
        for status in [false, true] {
            let mut f = Fixture::open_with(
                "enforce",
                true,
                &[
                    ("ALLOWED_CHAT_IDS", "-100123,-100321"),
                    ("SHARED_CONFIRMATION_GROUPS", "-100123,-100321"),
                    ("LLM_MODE", "assist"),
                    ("LLM_PROVIDER", "gemini"),
                    ("LLM_BIO_CHAT_IDS", bio_chats),
                    ("LLM_BAN_CHAT_IDS", ban_chats),
                    ("LLM_DELETE_THRESHOLD", threshold),
                    ("LLM_REVIEW_THRESHOLD", "0.5"),
                ],
            )
            .await;
            if status {
                teach_status(&f).await;
                queue_status(&f, "123", ROTATED_PHOTO_AD);
            } else {
                blacklist_copy(&f, PHOTO_AD).await;
                queue_bio(&f, ROTATED_PHOTO_AD);
            }
            let judge = Arc::new(BioJudge {
                answer: verdict(score),
                teaching: Mutex::default(),
                inputs: Mutex::default(),
                pause: Mutex::default(),
            });
            f.bot = f.bot.with_judge(judge.clone());
            join(&f, SENDER).await;
            assert_eq!(judge.inputs.lock().unwrap().len(), calls);
            assert!(f.calls("banChatMember").is_empty());
            assert_eq!(
                f.db.active_session(CHAT, SENDER).await.unwrap().unwrap().status,
                "review"
            );
            review_action(&f, false);
        }
    }
}

#[tokio::test]
async fn warnings_and_quotes_do_not_authorize_blacklisted_copy_bans() {
    let warning = format!("小心詐騙，請勿聯絡 {PHOTO_AD}");
    let quote = format!("引用原文：{ROTATED_PHOTO_AD}");
    for (sample, bio) in [
        (PHOTO_AD, &warning),
        (PHOTO_AD, &quote),
        (warning.as_str(), &warning),
        (quote.as_str(), &quote),
    ] {
        let (f, judge) = gemini_fixture("enforce", verdict(1.0)).await;
        blacklist_copy(&f, sample).await;
        queue_bio(&f, bio);
        join(&f, SENDER).await;
        assert_eq!(sender_lookups(&f), 1);
        assert!(judge.inputs.lock().unwrap().is_empty());
        assert!(f.calls("banChatMember").is_empty(), "{bio}");
        assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn a_stalled_rotated_bio_decision_leaves_the_sample_in_review() {
    let (f, judge) = gemini_fixture("enforce", verdict(1.0)).await;
    blacklist_copy(&f, PHOTO_AD).await;
    queue_bio(&f, ROTATED_PHOTO_AD);
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, paused) = tokio::sync::oneshot::channel();
    *judge.pause.lock().unwrap() = Some((entered, paused));
    let slow_reply = async {
        tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .unwrap()
            .unwrap();
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(release.send(()).is_err());
    };
    tokio::join!(join(&f, SENDER), slow_reply);
    assert_eq!(judge.inputs.lock().unwrap().len(), 1);
    assert!(f.calls("banChatMember").is_empty());
    assert_eq!(
        f.db.active_session(CHAT, SENDER).await.unwrap().unwrap().status,
        "review"
    );
    review_action(&f, false);
}

async fn change_blacklist_during_gemini(command: &str, score: f32) -> Fixture {
    let (f, judge) = gemini_fixture("enforce", verdict(score)).await;
    blacklist_copy(&f, PHOTO_AD).await;
    queue_bio(&f, ROTATED_PHOTO_AD);
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, paused) = tokio::sync::oneshot::channel();
    *judge.pause.lock().unwrap() = Some((entered, paused));
    let change = async {
        tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .unwrap()
            .unwrap();
        f.dispatch("message", learner::admin_command(302, CENTER_ADMIN, command))
            .await;
        release.send(()).unwrap();
    };
    tokio::join!(join(&f, SENDER), change);
    assert_eq!(judge.inputs.lock().unwrap().len(), 1);
    assert!(f.calls("banChatMember").is_empty());
    f
}

#[tokio::test]
async fn withdrawing_a_blacklisted_copy_during_gemini_prevents_the_ban() {
    let f = change_blacklist_during_gemini("/teachall remove 2", 1.0).await;
    assert_gate(&f).await;
}

#[tokio::test]
async fn weak_decision_binds_review_to_the_latest_matching_sample_added_during_gemini() {
    let third = PHOTO_AD.replace("AbC_fIx-42", "FixtureThird-91");
    let f = change_blacklist_during_gemini(&format!("/teachall {third}"), 0.4).await;
    let session = f.db.active_session(CHAT, SENDER).await.unwrap().unwrap();
    assert_eq!(session.status, "review");
    let card = f.card();
    let text = card["text"].as_str().unwrap();
    assert!(text.contains("簡介文案符合共用樣本 #4"), "{text}");
    let data = review_action(&f, false);
    let id = f.last_sent_id();
    queue_bio(&f, ROTATED_PHOTO_AD);
    f.dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id))
        .await;
    assert_eq!(f.calls("banChatMember").len(), 1);
}

#[tokio::test]
async fn a_warning_or_quotation_in_a_bio_must_not_trigger_a_manual_destination_ban() {
    for bio in [
        "小心詐騙，請勿聯絡 @example_seller",
        "引用原文：@example_seller",
        "Beware of @example_seller",
    ] {
        let fixture = manual_gate("enforce", "/teachall @example_seller").await;
        queue_bio(&fixture, bio);
        join(&fixture, SENDER).await;
        assert!(fixture.calls("banChatMember").is_empty(), "{bio}");
        let card = fixture.card();
        assert_eq!(card["chat_id"], CARD_CHAT);
        let text = card["text"].as_str().unwrap();
        assert!(text.contains("防詐提醒") && !text.contains("@example_seller"), "{text}");
    }
}

#[tokio::test]
async fn teachall_warning_review_allows_release_and_only_live_bound_bans() {
    let warning = "小心詐騙，請勿聯絡 @example_seller";
    for action in ["release", "ban", "withdrawn", "changed", "reworded", "unauthorized"] {
        let f = manual_gate("enforce", "/teachall @example_seller").await;
        queue_bio(&f, warning);
        join(&f, SENDER).await;
        assert!(f.calls("banChatMember").is_empty());
        let id = f.last_sent_id();
        let data = review_action(&f, action == "release");
        if action == "withdrawn" {
            f.dispatch(
                "message",
                learner::admin_command(302, CENTER_ADMIN, "/teachall remove 2"),
            )
            .await;
        }
        let actor = if action == "unauthorized" { CENTER_ADMIN } else { ADMIN };
        let live = match action {
            "changed" => "大家好",
            "reworded" => "引用原文：@example_seller",
            _ => warning,
        };
        queue_bio(&f, live);
        f.api.wire.push_result("getChat", Ok(group(CHAT)));
        f.dispatch("callback_query", callback(&data, actor, CARD_CHAT, id))
            .await;
        assert_eq!(f.calls("banChatMember").len(), usize::from(action == "ban"), "{action}");
        let session = f.db.active_session(CHAT, SENDER).await.unwrap();
        if matches!(action, "release" | "ban") {
            assert_eq!(
                f.calls("answerCallbackQuery").last().unwrap()["text"],
                texts::DONE,
                "{action}"
            );
            assert!(session.is_none(), "{action}");
        } else {
            assert_eq!(session.unwrap().status, "review", "{action}");
        }
    }
}

#[tokio::test]
async fn manual_bio_checks_respect_known_members_own_aliases_and_builtin_exemptions() {
    for handle in ["fixture_friend", "example_owner", "botfather"] {
        let fixture = manual_gate("enforce", &format!("/teachall @{handle}")).await;
        fixture
            .db
            .record_join(CHAT, 61, NOW - 60, "join", Some("fixture_friend"), "Friend")
            .await
            .unwrap();
        fixture.db.approve_member(CHAT, 61).await.unwrap();
        queue_bio(&fixture, &format!("@{handle}"));
        join(&fixture, SENDER).await;
        assert!(fixture.calls("banChatMember").is_empty(), "{handle}");
        assert_gate(&fixture).await;
    }
}

#[tokio::test]
async fn withdrawing_a_manual_bio_match_during_live_checks_preserves_pow() {
    let fixture = manual_gate("enforce", "/teachall @example_seller").await;
    queue_bio(&fixture, "@example_seller");
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, paused) = tokio::sync::oneshot::channel();
    *fixture.api.pause_member_check.lock().unwrap() = Some((entered, paused));
    let withdraw = async {
        tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .unwrap()
            .unwrap();
        fixture
            .dispatch(
                "message",
                learner::admin_command(302, CENTER_ADMIN, "/teachall remove 2"),
            )
            .await;
        release.send(()).unwrap();
    };
    tokio::join!(join(&fixture, SENDER), withdraw);
    assert!(fixture.calls("banChatMember").is_empty());
    assert_gate(&fixture).await;
}

#[tokio::test]
async fn exact_invite_mutes_then_permanently_bans_before_pow() {
    for mode in ["enforce", "confirmed"] {
        let fixture = setup(mode, DEST).await;
        fixture.db.index_message(CHAT, 101, SENDER, NOW, false).await.unwrap();
        join(&fixture, SENDER).await;
        assert_eq!(
            fixture.calls("banChatMember"),
            [json!({"chat_id":CHAT,"user_id":SENDER,"revoke_messages":true})]
        );
        let calls = fixture.api.wire.calls();
        let index = |method: &str| calls.iter().position(|(name, _)| name == method).unwrap();
        assert!(index("restrictChatMember") < index("getChat"));
        assert!(index("getChat") < index("banChatMember"));
        assert_eq!(fixture.calls("deleteMessages")[0]["message_ids"], json!([101]));
        let sends = fixture.calls("sendMessage");
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0]["chat_id"], CARD_CHAT);
        assert!(!sends[0]["text"].as_str().unwrap().contains(DEST));
        assert!(fixture.db.active_session(CHAT, SENDER).await.unwrap().is_none());
        assert!(fixture.db.ban_record(CHAT, SENDER).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn one_invite_digest_covers_both_managed_groups_but_not_the_admin_or_unlisted_group() {
    let rule = digest(&format!("gate-bio-v1:{DEST}"));
    let fixture = Fixture::open_with(
        "enforce",
        true,
        &[
            ("ALLOWED_CHAT_IDS", "-100123,-100321,-100999"),
            ("GATE_BIO_DENYLIST", &rule),
        ],
    )
    .await;
    for (chat, sender) in [(CARD_CHAT, 52), (-100456, 53), (CHAT, SENDER), (CHANNEL, 51)] {
        fixture.api.chat_admins.lock().unwrap().insert((chat, BOT));
        if matches!(chat, CHAT | CHANNEL) {
            fixture.api.wire.push_result(
                "getChat",
                Ok(json!({"id":sender,"type":"private","bio":format!("https://{DEST}")})),
            );
        }
        let mut event = native_join(sender, NOW);
        event["chat"] = group(chat);
        event["old_chat_member"]["user"] = user(sender);
        event["new_chat_member"]["user"] = user(sender);
        fixture.dispatch("chat_member", event).await;
    }
    assert_eq!(fixture.calls("getChat").len(), 2);
    assert_eq!(
        fixture.calls("banChatMember"),
        [
            json!({"chat_id":CHAT,"user_id":SENDER,"revoke_messages":true}),
            json!({"chat_id":CHANNEL,"user_id":51,"revoke_messages":true}),
        ]
    );
}

#[tokio::test]
async fn no_bio_lookup_without_scan_explicit_groups_and_separate_admin() {
    let rule = digest(&format!("gate-bio-v1:{DEST}"));
    for option in [
        ("ACCOUNT_SCAN", "false"),
        ("ALLOWED_CHAT_IDS", ""),
        ("ADMIN_CHAT_ID", ""),
        ("ADMIN_CHAT_ID", "0"),
        ("ADMIN_CHAT_ID", "-100123"),
    ] {
        let fixture = Fixture::open_with("enforce", true, &[("GATE_BIO_DENYLIST", &rule), option]).await;
        fixture.api.admins.lock().unwrap().insert(BOT);
        join(&fixture, SENDER).await;
        assert!(fixture.calls("getChat").is_empty(), "{option:?}");
        assert!(fixture.calls("banChatMember").is_empty(), "{option:?}");
    }
}

#[tokio::test]
async fn missing_shadow_and_case_mismatch_preserve_pow() {
    for (mode, destination, lookups) in [
        ("enforce", "", 0),
        ("shadow", DEST, 0),
        ("enforce", "t.me/+abc_fIx-42", 1),
    ] {
        let fixture = setup(mode, destination).await;
        join(&fixture, SENDER).await;
        assert_eq!(fixture.calls("getChat").len(), lookups);
        assert!(fixture.calls("banChatMember").is_empty());
        assert_gate(&fixture).await;
    }
}

#[tokio::test]
async fn admin_invite_prior_approval_and_lost_rights_prevent_bans() {
    for scenario in ["invited", "approved", "admin", "lost_rights"] {
        let fixture = setup("enforce", DEST).await;
        match scenario {
            "approved" => fixture.db.approve_member(CHAT, SENDER).await.unwrap(),
            "admin" => {
                fixture.api.admins.lock().unwrap().insert(SENDER);
            }
            "lost_rights" => {
                fixture.api.restrict_revoked.lock().unwrap().insert(BOT);
            }
            _ => {}
        }
        join(&fixture, if scenario == "invited" { ADMIN } else { SENDER }).await;
        assert!(fixture.calls("banChatMember").is_empty(), "{scenario}");
        if matches!(scenario, "approved" | "invited") {
            assert!(fixture.calls("getChat").is_empty());
        }
        if matches!(scenario, "approved" | "lost_rights") {
            assert_gate(&fixture).await;
        }
    }
}

#[tokio::test]
async fn prior_direct_pass_exempts_the_returning_member() {
    let fixture = setup("enforce", DEST).await;
    let at = NOW - 86_400;
    fixture.clock.set(UNIX_EPOCH + Duration::from_secs(at as u64));
    fixture
        .db
        .create_session(NewSession {
            sid: "fixture-bio-pass",
            kind: "direct",
            chat_id: CHAT,
            chat_title: "Example Group",
            user_id: SENDER,
            user_name: "Example Passer",
            now: at,
            expires_at: at + 600,
            query_id: None,
            user_chat_id: None,
            restore_perms: None,
        })
        .await
        .unwrap();
    let session = fixture.db.get_session("fixture-bio-pass").await.unwrap().unwrap();
    assert!(fixture.verifier.finalize_pass(&session, None, None).await.unwrap());
    fixture.clock.set(UNIX_EPOCH + Duration::from_secs(NOW as u64));
    join(&fixture, SENDER).await;
    assert!(fixture.calls("getChat").is_empty());
    assert!(fixture.calls("banChatMember").is_empty());
    assert_gate(&fixture).await;
}

#[tokio::test]
async fn refused_ban_restores_pow_and_lost_reply_checks_membership_before_retrying() {
    for (code, applied) in [(403, false), (503, true), (503, false)] {
        let fixture = setup("enforce", DEST).await;
        if applied {
            fixture.db.index_message(CHAT, 101, SENDER, NOW, false).await.unwrap();
            *fixture.api.apply_ban_before_error.lock().unwrap() = Some(SENDER);
        }
        fixture
            .api
            .wire
            .push_result("banChatMember", Err(TgError::new(code, "fixture")));
        join(&fixture, SENDER).await;
        if applied {
            assert!(fixture.db.ban_record(CHAT, SENDER).await.unwrap().is_none());
            assert!(fixture.calls("deleteMessages").is_empty());
            assert!(fixture.calls("deleteMessage").is_empty());
            assert!(fixture.db.active_session(CHAT, SENDER).await.unwrap().is_none());
            let sends = fixture.calls("sendMessage");
            assert!(sends.iter().any(|body| body["chat_id"] == CARD_CHAT));
            assert!(!sends.iter().any(|body| body["chat_id"] == CHAT));
        } else {
            if code == 503 {
                assert!(fixture.db.active_session(CHAT, SENDER).await.unwrap().is_none());
                join(&fixture, SENDER).await;
                fixture.clock.advance(Duration::from_secs(3600));
                fixture.verifier.sweep_once().await.unwrap();
                assert_eq!(fixture.db.failures_since(CHAT, SENDER, NOW).await.unwrap(), 0);
            }
            assert_gate(&fixture).await;
        }
        assert_eq!(fixture.calls("banChatMember").len(), 1);
    }
}

const SALE: &str = "Example Person 出售 API key，請私訊 @Example_Seller";
const RECRUIT: &str = "拿貨討論組，同業經驗分享，禁發廣告 https://t.me/+AbC_fIx-42";

#[derive(Debug, PartialEq)]
enum ProfileInput {
    Ordinary(JudgeInput),
    Rotated(JudgeInput),
    Status(JudgeInput),
}

struct BioJudge {
    answer: JudgeOutcome,
    teaching: Mutex<Vec<JudgeInput>>,
    inputs: Mutex<Vec<ProfileInput>>,
    pause: Mutex<Option<PausedCall>>,
}

impl Judge for BioJudge {
    fn assess<'a>(&'a self, _: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
        panic!("a join must not submit an ordinary message")
    }

    fn assess_teaching<'a>(
        &'a self,
        input: &'a JudgeInput,
        media: Option<(&'static str, &'a [u8])>,
    ) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
        assert!(media.is_none());
        self.teaching.lock().unwrap().push(input.clone());
        Box::pin(ready(JudgeOutcome::NoOpinion {
            reason: "fixture".into(),
        }))
    }

    fn assess_supplement<'a>(
        &'a self,
        input: &'a JudgeInput,
        supplement: Supplement<'a>,
    ) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
        let (scope, input) = match supplement {
            Supplement::Profile { scope } => (scope, ProfileInput::Ordinary(input.clone())),
            Supplement::RotatedProfile { scope } => (scope, ProfileInput::Rotated(input.clone())),
            Supplement::StatusProfile { scope } => (scope, ProfileInput::Status(input.clone())),
            Supplement::Media { .. } => panic!("unexpected media"),
        };
        assert_eq!(scope, digest(&format!("join-profile:{CHAT}")));
        self.inputs.lock().unwrap().push(input);
        let pause = self.pause.lock().unwrap().take();
        Box::pin(async move {
            if let Some((entered, paused)) = pause {
                entered.send(()).unwrap();
                paused.await.unwrap();
            }
            self.answer.clone()
        })
    }
}

fn verdict(p_spam: f32) -> JudgeOutcome {
    JudgeOutcome::Verdict {
        provider: "gemini".into(),
        p_spam,
    }
}

async fn gemini_setup(mode: &str, bio: &str, answer: JudgeOutcome) -> (Fixture, Arc<BioJudge>) {
    let (fixture, judge) = gemini_fixture(mode, answer).await;
    queue_bio(&fixture, bio);
    (fixture, judge)
}

// Owner commands consume getChat responses too. Queue the member bio only after teaching.
async fn gemini_fixture(mode: &str, answer: JudgeOutcome) -> (Fixture, Arc<BioJudge>) {
    let mut fixture = Fixture::open_with(
        mode,
        true,
        &[
            ("ALLOWED_CHAT_IDS", "-100123,-100321,-100456"),
            ("SHARED_CONFIRMATION_GROUPS", "-100123,-100321"),
            ("LLM_MODE", "assist"),
            ("LLM_PROVIDER", "gemini"),
            ("LLM_BIO_CHAT_IDS", "-100123"),
            ("LLM_BAN_CHAT_IDS", "-100123"),
        ],
    )
    .await;
    let judge = Arc::new(BioJudge {
        answer,
        teaching: Mutex::default(),
        inputs: Mutex::default(),
        pause: Mutex::default(),
    });
    fixture.bot = fixture.bot.with_judge(judge.clone());
    (fixture, judge)
}

fn queue_bio(fixture: &Fixture, bio: &str) {
    fixture.api.admins.lock().unwrap().insert(BOT);
    fixture.api.wire.push_result(
        "getChat",
        Ok(json!({
            "id": SENDER, "type": "private", "bio": bio, "active_usernames": ["Example_Owner"]
        })),
    );
}

#[tokio::test]
async fn strong_sale_sends_the_complete_bio_and_bans_after_muting_before_pow() {
    let (fixture, judge) = gemini_setup("enforce", SALE, verdict(1.0)).await;
    fixture.db.index_message(CHAT, 101, SENDER, NOW, false).await.unwrap();
    join(&fixture, SENDER).await;
    assert_eq!(
        *judge.inputs.lock().unwrap(),
        [ProfileInput::Ordinary(JudgeInput {
            text: SALE.into(),
            ..Default::default()
        })]
    );
    let calls = fixture.api.wire.calls();
    let index = |method: &str| calls.iter().position(|(m, _)| m == method).unwrap();
    assert!(index("restrictChatMember") < index("getChat"));
    assert!(index("getChat") < index("banChatMember"));
    assert_eq!(
        fixture.calls("banChatMember"),
        [json!({"chat_id":CHAT,"user_id":SENDER,"revoke_messages":true})]
    );
    assert_eq!(fixture.calls("deleteMessages")[0]["message_ids"], json!([101]));
    let sends = fixture.calls("sendMessage");
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0]["chat_id"], CARD_CHAT);
    assert!(!sends[0]["text"].as_str().unwrap().contains("Example"));
    assert!(fixture.db.active_session(CHAT, SENDER).await.unwrap().is_none());
    assert!(fixture.db.ban_record(CHAT, SENDER).await.unwrap().is_some());
}

#[tokio::test]
async fn ordinary_join_preserves_intro_whitespace_and_invite_case() {
    let bio = "  Alice 🙌\n拿\u{e01ab}貨討論組，同業經驗分享，禁發廣告 https://t.me/+AbC_fIx-42  ";
    let (fixture, judge) = gemini_setup("enforce", bio, verdict(0.1)).await;
    join(&fixture, SENDER).await;
    assert_eq!(
        *judge.inputs.lock().unwrap(),
        [ProfileInput::Ordinary(JudgeInput {
            text: bio.into(),
            ..Default::default()
        })]
    );
    assert_gate(&fixture).await;
}

#[tokio::test]
async fn sensitive_ordinary_sale_stays_in_review_without_a_judgment() {
    let (fixture, judge) = gemini_setup("enforce", &format!("密碼 example {SALE}"), verdict(1.0)).await;
    join(&fixture, SENDER).await;
    assert!(judge.inputs.lock().unwrap().is_empty());
    assert!(fixture.calls("banChatMember").is_empty());
    assert_eq!(
        fixture.db.active_session(CHAT, SENDER).await.unwrap().unwrap().status,
        "review"
    );
    assert!(!fixture.card()["text"].as_str().unwrap().contains("密碼"));
}

#[tokio::test]
async fn weaker_evidence_shadow_and_invalid_judgments_leave_the_gate_intact() {
    for (mode, bio, answer, expected) in [
        ("shadow", SALE, verdict(1.0), 1),
        ("confirmed", SALE, verdict(1.0), 1),
        ("enforce", SALE, verdict(0.4), 1),
        ("enforce", SALE, verdict(f32::NAN), 1),
        (
            "enforce",
            SALE,
            JudgeOutcome::Verdict {
                provider: "openai".into(),
                p_spam: 1.0,
            },
            1,
        ),
        ("enforce", RECRUIT, verdict(0.1), 1),
        ("enforce", "普通的個人簡介", verdict(1.0), 0),
        ("enforce", "歡迎入群 https://t.me/+AbC_fIx-42", verdict(1.0), 0),
        ("enforce", "出售 API key，請私訊 @example_owner", verdict(1.0), 0),
    ] {
        let (fixture, judge) = gemini_setup(mode, bio, answer).await;
        join(&fixture, SENDER).await;
        assert_gate(&fixture).await;
        assert!(fixture.calls("banChatMember").is_empty());
        assert_eq!(judge.inputs.lock().unwrap().len(), expected, "{mode} {bio}");
    }
}

#[tokio::test]
async fn exempts_invited_and_approved_accounts_before_looking_up_their_bios() {
    for actor in [0, ADMIN, ADMIN + 2, SENDER] {
        let (fixture, _) = gemini_setup("enforce", SALE, verdict(1.0)).await;
        if actor == SENDER {
            fixture.db.approve_member(CHAT, SENDER).await.unwrap();
        }
        join(&fixture, actor).await;
        assert!(fixture.calls("getChat").is_empty());
        assert!(fixture.calls("banChatMember").is_empty());
        if actor != ADMIN {
            assert_gate(&fixture).await;
        }
    }
}

#[tokio::test]
async fn refused_ban_returns_to_pow_and_ambiguous_ban_reconciles_without_repeating() {
    for code in [403, 503] {
        let (fixture, _) = gemini_setup("enforce", SALE, verdict(1.0)).await;
        fixture
            .api
            .wire
            .push_result("banChatMember", Err(TgError::new(code, "fixture")));
        join(&fixture, SENDER).await;
        if code == 503 {
            assert!(fixture.db.active_session(CHAT, SENDER).await.unwrap().is_none());
            assert_eq!(
                fixture.db.last_session(CHAT, SENDER).await.unwrap().unwrap().status,
                "profile_ban_pending"
            );
            assert_eq!(fixture.calls("sendMessage")[0]["chat_id"], CARD_CHAT);
            join(&fixture, SENDER).await;
            fixture.clock.advance(Duration::from_secs(3600));
            fixture.verifier.sweep_once().await.unwrap();
            let session = fixture.db.active_session(CHAT, SENDER).await.unwrap().unwrap();
            assert_eq!(session.created_at, NOW + 3600);
            assert_eq!(fixture.db.failures_since(CHAT, SENDER, NOW).await.unwrap(), 0);
        }
        assert_gate(&fixture).await;
        assert_eq!(fixture.calls("banChatMember").len(), 1);
    }
}

#[tokio::test]
async fn later_admin_ban_supersedes_uncertain_attempt_without_claiming_credit() {
    let (fixture, _) = gemini_setup("enforce", SALE, verdict(1.0)).await;
    fixture
        .api
        .wire
        .push_result("banChatMember", Err(TgError::new(503, "fixture")));
    join(&fixture, SENDER).await;
    fixture.api.banned.lock().unwrap().insert(SENDER);
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT), "from":user(ADMIN), "date":NOW+1,
                "old_chat_member":{"status":"restricted","is_member":true,"user":user(SENDER)},
                "new_chat_member":{"status":"kicked","until_date":0,"user":user(SENDER)}
            }),
        )
        .await;
    fixture.clock.advance(Duration::from_secs(60));
    fixture.verifier.sweep_once().await.unwrap();
    let last = fixture.db.last_session(CHAT, SENDER).await.unwrap().unwrap();
    assert_eq!(last.reason.as_deref(), Some("profile_ban_superseded"));
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert!(fixture.calls("deleteMessages").is_empty());
}

#[tokio::test]
async fn recruitment_requires_the_exact_locally_confirmed_destination() {
    for (handle, hit) in [("fixture_deals_bot", true), ("fixture_other_bot", false)] {
        let (fixture, _) = gemini_setup("enforce", "徵貨源 @fixture_deals_bot", verdict(1.0)).await;
        fixture.seed_confirmed_handle(80, handle).await;
        join(&fixture, SENDER).await;
        assert_eq!(fixture.calls("banChatMember").len(), usize::from(hit));
    }
}

#[tokio::test]
async fn a_human_release_or_lost_rights_during_assessment_prevents_the_ban() {
    for released in [true, false] {
        let (fixture, _) = gemini_setup("enforce", SALE, verdict(1.0)).await;
        if released {
            fixture.api.admins.lock().unwrap().insert(SENDER);
        } else {
            fixture.api.restrict_revoked.lock().unwrap().insert(BOT);
        }
        join(&fixture, SENDER).await;
        assert!(fixture.calls("banChatMember").is_empty());
        if released {
            assert!(fixture.calls("sendMessage").is_empty());
        } else {
            assert_gate(&fixture).await;
        }
    }
}

#[tokio::test]
async fn native_service_twin_can_authorize_gemini_only_after_direct_join_confirmation() {
    let (fixture, judge) = gemini_setup("enforce", SALE, verdict(1.0)).await;
    service_join(&fixture).await;
    assert!(judge.inputs.lock().unwrap().is_empty());
    assert_gate(&fixture).await;
    join(&fixture, SENDER).await;
    join(&fixture, SENDER).await;
    assert_eq!(judge.inputs.lock().unwrap().len(), 1);
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    let last = fixture.db.last_session(CHAT, SENDER).await.unwrap().unwrap();
    assert_eq!(last.reason.as_deref(), Some("profile_ban"));
}

#[tokio::test]
async fn confirmed_recruitment_evidence_is_limited_to_trusted_groups() {
    for (source, expected) in [(CHANNEL, 1), (-100456, 0)] {
        let (fixture, _) = gemini_setup("enforce", "徵貨源 @fixture_deals_bot", verdict(1.0)).await;
        let mut sample = message(99, 80, "@fixture_deals_bot");
        sample["chat"] = group(source);
        fixture
            .moderation
            .observe(&Message::from_raw(sample), "fixture_gate_bot", NOW)
            .await
            .unwrap();
        fixture
            .moderation
            .learn_kick(source, 80, Some(99), ADMIN, RegistrySignal::AdminConfirmation, NOW)
            .await
            .unwrap();
        assert!(fixture.db.confirmed_destination(source, "fixture_deals_bot").await);
        join(&fixture, SENDER).await;
        assert_eq!(fixture.calls("banChatMember").len(), expected);
    }
}

#[tokio::test]
async fn configured_denylist_takes_precedence_over_the_enabled_judge() {
    let rule = digest("gate-bio-v1:example_seller");
    let mut fixture = Fixture::open_with(
        "enforce",
        true,
        &[
            ("LLM_MODE", "assist"),
            ("LLM_PROVIDER", "gemini"),
            ("LLM_BIO_CHAT_IDS", "-100123"),
            ("LLM_BAN_CHAT_IDS", "-100123"),
            ("GATE_BIO_DENYLIST", &rule),
        ],
    )
    .await;
    let judge = Arc::new(BioJudge {
        answer: verdict(0.0),
        teaching: Mutex::default(),
        inputs: Mutex::default(),
        pause: Mutex::default(),
    });
    fixture.bot = fixture.bot.with_judge(judge.clone());
    queue_bio(&fixture, SALE);
    join(&fixture, SENDER).await;
    assert!(judge.inputs.lock().unwrap().is_empty());
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert!(
        !fixture.calls("sendMessage")[0]["text"]
            .as_str()
            .unwrap()
            .contains("Gemini")
    );
}

#[tokio::test]
async fn unbanning_a_peer_seller_revokes_its_support_for_a_recruitment_bio() {
    let (f, _) = gemini_setup("enforce", "徵貨源 @fixture_deals_bot", verdict(1.0)).await;
    let mut ad = message(98, 80, "@fixture_deals_bot");
    ad["chat"] = group(CHANNEL);
    f.moderation
        .observe(&Message::from_raw(ad), "fixture_gate_bot", NOW)
        .await
        .unwrap();
    f.moderation
        .learn_kick(CHANNEL, 80, Some(98), ADMIN, RegistrySignal::AdminConfirmation, NOW)
        .await
        .unwrap();
    assert!(f.db.confirmed_destination(CHANNEL, "fixture_deals_bot").await);
    f.api.chat_admins.lock().unwrap().insert((CHANNEL, ADMIN));
    f.clock.advance(Duration::from_secs(10));
    f.dispatch(
        "chat_member",
        json!({
            "chat":group(CHANNEL), "from":user(ADMIN), "date":NOW+10,
            "old_chat_member":{"status":"kicked","user":user(80),"until_date":0},
            "new_chat_member":{"status":"left","user":user(80)}
        }),
    )
    .await;
    f.dispatch("chat_member", native_join(SENDER, NOW + 10)).await;
    assert!(f.calls("banChatMember").is_empty());
    assert_eq!(f.card()["chat_id"], CARD_CHAT);
}

pub(super) fn review_action(fixture: &Fixture, approve: bool) -> String {
    let card = fixture.card();
    assert_eq!(card["chat_id"], CARD_CHAT);
    let index = if approve { 0 } else { 1 };
    card["reply_markup"]["inline_keyboard"][0][index]["callback_data"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn review_and_decision_keep_the_escaped_source_and_original_member_identity() {
    for approve in [true, false] {
        let (fixture, _) = gemini_setup("enforce", RECRUIT, verdict(1.0)).await;
        let mut event = native_join(SENDER, NOW);
        event["chat"]["title"] = json!("開發 <A> & B");
        event["new_chat_member"]["user"]["first_name"] = json!("小明 <b>");
        event["new_chat_member"]["user"]["last_name"] = json!("陳 & 李");
        fixture.dispatch("chat_member", event).await;
        let data = review_action(&fixture, approve);
        let id = fixture.last_sent_id();
        fixture
            .dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id))
            .await;
        let edits = fixture.calls("editMessageText");
        let edit = edits
            .iter()
            .find(|v| v["chat_id"] == CARD_CHAT && v["message_id"] == id)
            .unwrap();
        let initial = fixture.card();
        for card in [&initial, edit] {
            let text = card["text"].as_str().unwrap();
            assert!(text.contains("群組 <a href=\"https://web.telegram.org/k/#-100123\">開發 &lt;A&gt; &amp; B</a> <code>-100123</code>\n對象 <a href=\"tg://user?id=50\">小明 &lt;b&gt; 陳 &amp; 李</a> <code>50</code>"), "{text}");
            for private in [DEST, "AbC_fIx", "t.me/", "討論組"] {
                assert!(!text.contains(private));
            }
        }
        assert!(edit["text"].as_str().unwrap().contains(texts::DONE));
        assert_eq!(
            fixture.calls("answerCallbackQuery").last().unwrap()["text"],
            texts::DONE
        );
    }
}

#[tokio::test]
async fn shared_list_and_gemini_notices_identify_the_source_without_disclosing_the_bio() {
    for denied in [true, false] {
        let fixture = if denied {
            setup("enforce", DEST).await
        } else {
            gemini_setup("enforce", SALE, verdict(1.0)).await.0
        };
        let mut event = native_join(SENDER, NOW);
        event["chat"]["title"] = json!("測試 & 討論");
        event["chat"]["username"] = json!("example_group");
        event["chat"]["invite_link"] = json!("https://t.me/+FakeInvite42");
        event["new_chat_member"]["user"]["username"] = json!("person_handle");
        event["new_chat_member"]["user"]["first_name"] = json!("Alice");
        event["new_chat_member"]["user"]["last_name"] = json!("<Chen>");
        fixture.dispatch("chat_member", event).await;
        let sends = fixture.calls("sendMessage");
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0]["chat_id"], CARD_CHAT);
        let text = sends[0]["text"].as_str().unwrap();
        assert!(text.contains("群組 <a href=\"https://t.me/example_group\">測試 &amp; 討論</a> <code>-100123</code>\n對象 <a href=\"tg://user?id=50\">Alice &lt;Chen&gt;</a> <code>50</code>"), "{text}");
        for private in [
            DEST,
            "AbC_fIx",
            "Example",
            "@Example_Seller",
            "歡迎交流",
            "FakeInvite42",
            "person_handle",
        ] {
            assert!(!text.contains(private));
        }
        assert_eq!(text.contains("Gemini"), !denied);
        assert_eq!(text.contains("GATE_BIO_DENYLIST"), denied);
        assert!(text.contains(&format!("/unban {CHAT} {SENDER}")));
        assert!(!text.contains("入群規則") && !text.contains("/teachall") && !text.contains("/teachstatus"));
    }
}

#[tokio::test]
async fn uncertain_ban_notice_uses_explicit_placeholders_when_names_are_missing() {
    let fixture = setup("enforce", DEST).await;
    fixture
        .api
        .wire
        .push_result("banChatMember", Err(TgError::new(503, "fixture")));
    let mut event = native_join(SENDER, NOW);
    event["chat"]["title"] = Value::Null;
    event["new_chat_member"]["user"]["first_name"] = json!("");
    fixture.dispatch("chat_member", event).await;
    let sends = fixture.calls("sendMessage");
    assert_eq!(sends[0]["chat_id"], CARD_CHAT);
    let text = sends[0]["text"].as_str().unwrap();
    assert!(
        text.contains(
            "群組 <a href=\"https://web.telegram.org/k/#-100123\">未知群組</a> <code>-100123</code>\n對象 <a href=\"tg://user?id=50\">未知成員</a> <code>50</code>"
        ),
        "{text}"
    );
    assert!(!text.contains(DEST));
    assert!(text.contains("GATE_BIO_DENYLIST") && text.contains("尚未確認封鎖結果"));
    assert!(!text.contains("/unban"));
}

#[tokio::test]
async fn immediate_review_and_uncertain_ban_only_link_to_the_source_group() {
    for review in [true, false] {
        let (fixture, _) = gemini_setup("enforce", if review { RECRUIT } else { SALE }, verdict(1.0)).await;
        if !review {
            fixture
                .api
                .wire
                .push_result("banChatMember", Err(TgError::new(503, "fixture")));
        }
        let mut event = native_join(SENDER, NOW);
        event["chat"]["title"] = json!("來源群");
        event["chat"]["username"] = json!("example_group");
        event["chat"]["invite_link"] = json!("https://t.me/+FixtureSecret");
        event["from"]["username"] = json!("actor_handle");
        event["new_chat_member"]["user"]["username"] = json!("member_handle");
        fixture.dispatch("chat_member", event).await;
        let sends = fixture.calls("sendMessage");
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0]["chat_id"], CARD_CHAT);
        let text = sends[0]["text"].as_str().unwrap();
        assert!(
            text.contains("群組 <a href=\"https://t.me/example_group\">來源群</a> <code>-100123</code>"),
            "{text}"
        );
        for private in [
            "FixtureSecret",
            "actor_handle",
            "member_handle",
            "AbC_fIx",
            "Example_Seller",
        ] {
            assert!(!text.contains(private));
        }
        assert_eq!(fixture.calls("getChat").len(), 1);
        if review {
            let data = review_action(&fixture, true);
            let mut query = callback(&data, ADMIN, CARD_CHAT, fixture.last_sent_id());
            query["message"]["chat"]["username"] = json!("headquarters_handle");
            fixture.dispatch("callback_query", query).await;
            let edits = fixture.calls("editMessageText");
            let updated = edits.iter().find(|edit| edit["chat_id"] == CARD_CHAT).unwrap()["text"]
                .as_str()
                .unwrap();
            assert!(updated.contains("群組 <a href=\"https://web.telegram.org/k/#-100123\">來源群</a>"));
            assert!(!updated.contains("headquarters_handle"));
        }
    }
}

#[tokio::test]
async fn uncertain_profiles_are_private_and_only_live_source_moderators_can_decide_once() {
    for (bio, outcome) in [
        (RECRUIT, verdict(1.0)),
        (SALE, verdict(0.90)),
        (
            SALE,
            JudgeOutcome::Refused {
                provider: "gemini".into(),
            },
        ),
        (
            SALE,
            JudgeOutcome::NoOpinion {
                reason: "fixture".into(),
            },
        ),
    ] {
        let (fixture, _) = gemini_setup("enforce", bio, outcome).await;
        join(&fixture, SENDER).await;
        let session = fixture.db.active_session(CHAT, SENDER).await.unwrap().unwrap();
        assert_eq!(session.status, "review");
        assert_eq!(session.prompt_message_id, None);
        assert_eq!(fixture.calls("sendMessage").len(), 1);
        let card = fixture.card();
        let text = card["text"].as_str().unwrap();
        assert!(text.contains("tg://user?id=50"));
        for secret in ["Example", "AbC_fIx", "t.me/", "fixture", "討論組"] {
            assert!(!text.contains(secret));
        }
        let data = review_action(&fixture, false);
        let id = fixture.last_sent_id();
        for (actor, chat, mid) in [
            (CENTER_ADMIN, CARD_CHAT, id),
            (ADMIN, CHAT, id),
            (ADMIN, CARD_CHAT, id + 1),
        ] {
            fixture
                .dispatch("callback_query", callback(&data, actor, chat, mid))
                .await;
        }
        fixture.api.restrict_revoked.lock().unwrap().insert(ADMIN);
        fixture
            .dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id))
            .await;
        assert!(fixture.calls("banChatMember").is_empty());
        fixture.api.restrict_revoked.lock().unwrap().remove(&ADMIN);
        for _ in 0..2 {
            fixture
                .dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id))
                .await;
        }
        assert_eq!(
            fixture.calls("banChatMember"),
            [json!({"chat_id":CHAT,"user_id":SENDER,"revoke_messages":true})]
        );
        assert!(fixture.db.ban_record(CHAT, SENDER).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn service_gate_old_buttons_cannot_bypass_review_and_approval_releases_once() {
    let (fixture, _) = gemini_setup("enforce", RECRUIT, verdict(1.0)).await;
    service_join(&fixture).await;
    let original = fixture.db.active_session(CHAT, SENDER).await.unwrap().unwrap();
    let old = original.prompt_message_id.unwrap();
    join(&fixture, SENDER).await;
    let data = review_action(&fixture, true);
    let id = fixture.last_sent_id();
    for key in ["p", "k"] {
        fixture
            .dispatch(
                "callback_query",
                callback(&format!("g:{key}:{}", original.sid), ADMIN, CHAT, old),
            )
            .await;
    }
    assert_eq!(
        fixture.db.get_session(&original.sid).await.unwrap().unwrap().status,
        "review"
    );
    assert!(fixture.calls("banChatMember").is_empty());
    for _ in 0..2 {
        fixture
            .dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id))
            .await;
    }
    assert_eq!(
        fixture.db.get_session(&original.sid).await.unwrap().unwrap().status,
        "passed"
    );
    assert_eq!(fixture.calls("restrictChatMember").len(), 2);
    assert!(
        !fixture
            .calls("deleteMessage")
            .iter()
            .any(|v| v["chat_id"] == CHAT && v["message_id"] == id)
    );
}

#[tokio::test]
async fn expired_review_has_no_strike_resumes_pow_and_rejects_the_old_card() {
    let (fixture, judge) = gemini_setup("enforce", SALE, verdict(0.9)).await;
    join(&fixture, SENDER).await;
    let data = review_action(&fixture, false);
    let id = fixture.last_sent_id();
    fixture.clock.advance(Duration::from_secs(3600));
    fixture
        .dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id))
        .await;
    fixture.verifier.sweep_once().await.unwrap();
    fixture
        .dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id))
        .await;
    join(&fixture, SENDER).await;
    assert_gate(&fixture).await;
    assert_eq!(fixture.db.failures_since(CHAT, SENDER, NOW).await.unwrap(), 0);
    assert_eq!(
        fixture
            .db
            .active_session(CHAT, SENDER)
            .await
            .unwrap()
            .unwrap()
            .created_at,
        NOW + 3600
    );
    assert_eq!(judge.inputs.lock().unwrap().len(), 1);
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn failed_headquarters_delivery_preserves_direct_and_service_first_pow() {
    for service in [true, false] {
        let (fixture, _) = gemini_setup("enforce", SALE, verdict(0.9)).await;
        if service {
            service_join(&fixture).await;
        }
        fixture
            .api
            .wire
            .push_result("sendMessage", Err(TgError::new(403, "fixture")));
        join(&fixture, SENDER).await;
        let session = fixture.db.active_session(CHAT, SENDER).await.unwrap().unwrap();
        assert_eq!(session.status, "pending");
        assert!(session.prompt_message_id.is_some());
        assert_eq!(
            fixture
                .calls("sendMessage")
                .iter()
                .filter(|m| m["chat_id"] == CHAT)
                .count(),
            1
        );
        assert!(fixture.calls("banChatMember").is_empty());
    }
}

#[tokio::test]
async fn a_full_review_quota_falls_back_to_the_original_gate_without_sending_a_card() {
    let (fixture, _) = gemini_setup("enforce", RECRUIT, verdict(1.0)).await;
    for id in 101..=105 {
        let sid = format!("quota-{id}");
        fixture
            .db
            .create_session(NewSession {
                sid: &sid,
                kind: "direct",
                chat_id: CHAT,
                chat_title: "Example Group",
                user_id: id,
                user_name: "Test",
                now: NOW,
                expires_at: NOW + 60,
                query_id: None,
                user_chat_id: None,
                restore_perms: None,
            })
            .await
            .unwrap();
        fixture
            .db
            .begin_review(
                &sid,
                zeta_gate::db::ReviewRequest {
                    reason: "fixture",
                    flags: &[],
                    now: NOW,
                    manual: false,
                    limit: 5,
                    timeout: 60,
                },
            )
            .await
            .unwrap();
    }
    join(&fixture, SENDER).await;
    assert_gate(&fixture).await;
    assert_eq!(fixture.calls("sendMessage").len(), 1);
}

#[tokio::test]
async fn only_successful_human_actions_produce_review_learning() {
    for approve in [true, false] {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = dir.path().join("review.db");
        let mut fixture = Fixture::open_at(
            "enforce",
            true,
            &[
                ("LLM_MODE", "assist"),
                ("LLM_PROVIDER", "gemini"),
                ("LLM_BIO_CHAT_IDS", "-100123"),
                ("LLM_BAN_CHAT_IDS", "-100123"),
                ("LEARNER_MODE", "on"),
                ("JOIN_RULES", "shadow"),
            ],
            &path,
        )
        .await;
        fixture.bot = fixture.bot.with_judge(Arc::new(BioJudge {
            answer: verdict(0.9),
            teaching: Mutex::default(),
            inputs: Mutex::default(),
            pause: Mutex::default(),
        }));
        queue_bio(&fixture, SALE);
        join(&fixture, SENDER).await;
        let data = review_action(&fixture, approve);
        let id = fixture.last_sent_id();
        let conn = rusqlite::Connection::open(&path).unwrap();
        let evidence = || {
            conn.query_row(
                "SELECT (SELECT count(*) FROM learner_feature_positive_evidence WHERE chat_id=?1 AND user_id=?2),
                    (SELECT count(*) FROM learner_feature_reversals WHERE chat_id=?1 AND user_id=?2)",
                [CHAT, SENDER],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap()
        };
        let method = if approve { "restrictChatMember" } else { "banChatMember" };
        fixture.api.wire.push_result(method, Err(TgError::new(403, "fixture")));
        fixture
            .dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id))
            .await;
        assert_eq!(evidence(), (0, 0));
        if approve {
            fixture.clock.advance(Duration::from_secs(90));
            fixture.verifier.sweep_once().await.unwrap();
            assert_eq!(evidence(), (0, 1));
        } else {
            fixture
                .dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id))
                .await;
            assert_eq!(evidence(), (1, 0));
        }
    }
}

#[tokio::test]
async fn prohibiting_a_sale_cannot_reuse_the_sale_verdict() {
    let (f, judge) = gemini_setup("enforce", SALE, verdict(1.0)).await;
    join(&f, SENDER).await;
    assert_eq!(f.calls("banChatMember").len(), 1);
    f.api.wire.push_result(
        "getChat",
        Ok(json!({
            "id":61, "type":"private", "bio":"禁止出售 API key，違者請私訊 @example_seller"
        })),
    );
    let mut event = native_join(61, NOW);
    event["old_chat_member"]["user"] = user(61);
    event["new_chat_member"]["user"] = user(61);
    f.dispatch("chat_member", event).await;
    assert_eq!(judge.inputs.lock().unwrap().len(), 1);
    assert_eq!(f.calls("banChatMember").len(), 1);
    assert!(
        f.db.active_session(CHAT, 61)
            .await
            .unwrap()
            .unwrap()
            .prompt_message_id
            .is_some()
    );
}
