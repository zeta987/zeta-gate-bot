use super::*;
use rusqlite::{Connection, OpenFlags};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::time::timeout;
use zeta_gate::judge::{Supplement, provider::BoxFuture};

const COPY: &str = "出售 API key，請私訊 @example_seller";
const CHATTER: &str = "山上的櫻花開了，我們明天打算搭第一班車上山。";
const CONTACT: &str = "出售 API key，請私訊 @example_seller_bot";
const WEAK: &str = "出售會員，請私訊 @example_offer";
const FALLBACK: &str = "出售手機，請私訊 @example_mobile";

#[derive(Default)]
struct Teacher {
    messages: Mutex<Vec<String>>,
    profiles: Mutex<Vec<JudgeInput>>,
    profile_verdict: Mutex<Option<JudgeOutcome>>,
    pause: Mutex<Option<PausedCall>>,
}

impl Judge for Teacher {
    fn assess<'a>(&'a self, _: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
        Box::pin(ready(JudgeOutcome::NoOpinion {
            reason: "ordinary message".into(),
        }))
    }

    fn assess_teaching<'a>(
        &'a self,
        input: &'a JudgeInput,
        _: Option<(&'static str, &'a [u8])>,
    ) -> BoxFuture<'a, JudgeOutcome> {
        self.messages.lock().unwrap().push(input.text.clone());
        let pause = self.pause.lock().unwrap().take();
        Box::pin(async move {
            if let Some((entered, release)) = pause {
                entered.send(()).unwrap();
                release.await.unwrap();
            }
            match input.text.as_str() {
                CONTACT => JudgeOutcome::NoOpinion {
                    reason: "budget exhausted".into(),
                },
                WEAK => JudgeOutcome::Verdict {
                    provider: "gemini".into(),
                    p_spam: 0.97,
                },
                FALLBACK => JudgeOutcome::Verdict {
                    provider: "openai".into(),
                    p_spam: 1.0,
                },
                _ => JudgeOutcome::Verdict {
                    provider: "gemini".into(),
                    p_spam: if input.text == CHATTER { 0.01 } else { 1.0 },
                },
            }
        })
    }

    fn assess_supplement<'a>(
        &'a self,
        input: &'a JudgeInput,
        supplement: Supplement<'a>,
    ) -> BoxFuture<'a, JudgeOutcome> {
        assert!(matches!(supplement, Supplement::Profile { .. }));
        self.profiles.lock().unwrap().push(input.clone());
        if let Some(verdict) = self.profile_verdict.lock().unwrap().clone() {
            return Box::pin(ready(verdict));
        }
        Box::pin(ready(JudgeOutcome::Verdict {
            provider: "gemini".into(),
            p_spam: 1.0,
        }))
    }
}

async fn setup(mode: &str, extra: &[(&str, &str)]) -> (Fixture, Arc<Teacher>, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = vec![
        ("ALLOWED_CHAT_IDS", "-100123,-100321"),
        ("SHARED_CONFIRMATION_GROUPS", "-100123,-100321"),
        ("LLM_MODE", "assist"),
        ("LLM_PROVIDER", "gemini"),
        ("LLM_BIO_CHAT_IDS", "-100123"),
    ];
    settings.extend_from_slice(extra);
    let mut f = Fixture::open_at(mode, true, &settings, &dir.path().join("fixture.db")).await;
    f.api.chat_admins.lock().unwrap().extend([(CHAT, BOT), (CHANNEL, BOT)]);
    let judge = Arc::new(Teacher::default());
    f.bot = f.bot.with_judge(judge.clone());
    (f, judge, dir)
}

fn assert_evidence(dir: &TempDir, pairs: usize, statuses: i64) {
    let db = Connection::open_with_flags(dir.path().join("fixture.db"), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let samples = db
        .prepare("SELECT mode,score,command_id FROM teaching_samples ORDER BY identity,mode")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<f32>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(samples.len(), 2 * pairs, "{samples:?}");
    for pair in samples.as_chunks::<2>().0 {
        assert_eq!(pair, &[("blacklist".into(), None, 0), ("teach".into(), Some(1.0), 0)]);
    }
    let count: i64 = db
        .query_row("SELECT count(rule_id) FROM status_evidence", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, statuses);
}

fn change(old: &str, new: &str, at: i64) -> Value {
    json!({
        "chat":group(CHAT), "from":user(ADMIN), "date":at,
        "old_chat_member":{"status":old,"user":user(SENDER)},
        "new_chat_member":{"status":new,"user":user(SENDER)}
    })
}

#[tokio::test]
async fn named_removals_recheck_only_the_senders_recent_history_and_enforce_it_in_a_peer() {
    for (mode, native) in [("confirmed", true), ("enforce", false)] {
        let (f, judge, dir) = setup(mode, &[("ACCOUNT_SCAN", "false")]).await;
        for (id, age, text) in [
            (101, 48 * 3600 + 1, "expired example"),
            (102, 48 * 3600 - 1, CHATTER),
            (103, 0, COPY),
        ] {
            let at = NOW - age;
            f.clock.set(UNIX_EPOCH + Duration::from_secs(at as u64));
            let mut post = message(id, SENDER, text);
            post["date"] = json!(at);
            f.dispatch("message", post).await;
        }
        assert!(
            f.db.latest_revision(CHAT, 102)
                .await
                .unwrap()
                .unwrap()
                .excerpt
                .is_none()
        );
        f.dispatch("message", message(104, 61, "another sender")).await;
        let mut elsewhere = message(105, SENDER, "another chat");
        elsewhere["chat"] = group(CHANNEL);
        f.dispatch("message", elsewhere).await;
        assert!(judge.messages.lock().unwrap().is_empty());
        assert!(f.calls("banChatMember").is_empty());
        if native {
            let ban = change("member", "kicked", NOW);
            f.dispatch("chat_member", ban.clone()).await;
            f.dispatch("chat_member", ban).await;
        } else {
            f.dispatch("message", message(106, ADMIN, "/kick 50")).await;
            assert_eq!(f.calls("banChatMember")[0]["user_id"], SENDER);
        }
        f.bot.wait_for_kick_teaching().await;
        let mut seen = judge.messages.lock().unwrap().clone();
        seen.sort();
        let mut expected = [COPY, CHATTER];
        expected.sort();
        assert_eq!(seen, expected);
        assert_evidence(&dir, 1, 0);
        assert!(!f.calls("getChat").iter().any(|body| body["chat_id"] == SENDER));

        for (sender, text) in [(62, CHATTER), (63, COPY)] {
            f.db.record_join(CHANNEL, sender, NOW - 1200, "join", None, "Example")
                .await
                .unwrap();
            let mut peer = message(200 + sender, sender, text);
            peer["chat"] = group(CHANNEL);
            f.dispatch("message", peer).await;
        }
        let bans: Vec<_> = f
            .calls("banChatMember")
            .into_iter()
            .filter(|body| body["chat_id"] == CHANNEL)
            .collect();
        assert_eq!(bans.len(), 1, "{mode}");
        assert_eq!(bans[0]["user_id"], 63);
        let case = f.case_for(&Fixture::callback_data(&f.card(), ":undo")).await;
        assert_eq!((case.chat_id, case.message_id), (CHANNEL, 263));
        assert!(case.reasons.iter().any(|reason| reason.code == "manual_blacklist"));
    }
}

#[tokio::test]
async fn silent_members_get_redacted_profile_review_without_promoting_ambiguous_contacts() {
    for native in [true, false] {
        for (bio, redacted, pairs) in [
            (
                "歡迎加入交流群 https://t.me/+AbC_fIx-42",
                "欢迎 加入 交流群 [private Telegram invite]",
                0,
            ),
            (
                "代开会员 请联系 @example_shop 或 @example_store",
                "代开 会员 联系 [Telegram contact] [Telegram contact]",
                1,
            ),
            ("會員 @example_shop", "会员 [Telegram contact]", 0),
        ] {
            let (f, judge, dir) = setup("confirmed", &[]).await;
            f.api.wire.push_result(
                "getChat",
                Ok(json!({
                    "id":SENDER,"type":"private","bio":format!("Example Person {bio}")
                })),
            );
            if native {
                f.dispatch("chat_member", change("member", "left", NOW)).await;
            } else {
                f.dispatch("message", message(101, ADMIN, "/kick 50")).await;
                assert_eq!(f.calls("banChatMember")[0]["user_id"], SENDER);
            }
            f.bot.wait_for_kick_teaching().await;
            assert!(judge.messages.lock().unwrap().is_empty());
            assert_eq!(
                *judge.profiles.lock().unwrap(),
                [JudgeInput {
                    text: redacted.into(),
                    ..Default::default()
                }],
                "native = {native}, {bio}"
            );
            assert_evidence(&dir, pairs, 0);
            if pairs > 0 {
                let db = Connection::open_with_flags(dir.path().join("fixture.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .unwrap();
                let routes: i64 = db
                    .query_row(
                        "SELECT count(json_extract(signature,'$.destination')) FROM teaching_samples",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(routes, 0, "multi-contact copy must not blacklist either address");
            }
        }
    }
}

#[tokio::test]
async fn disabled_invalid_and_refused_profiles_never_become_samples() {
    for (opt_in, profile, refused) in [
        ("", json!({"id":SENDER,"type":"private","bio":COPY}), false),
        ("-100123", json!({"id":SENDER + 1,"type":"private","bio":COPY}), false),
        ("-100123", json!({"id":SENDER,"type":"supergroup","bio":COPY}), false),
        (
            "-100123",
            json!({"id":SENDER,"type":"private","bio":"小心詐騙，請勿聯絡 @example_shop"}),
            false,
        ),
        ("-100123", json!({"id":SENDER,"type":"private","bio":COPY}), true),
    ] {
        let (f, judge, dir) = setup("enforce", &[("LLM_BIO_CHAT_IDS", opt_in)]).await;
        if refused {
            *judge.profile_verdict.lock().unwrap() = Some(JudgeOutcome::Refused {
                provider: "gemini".into(),
            });
        }
        f.api.wire.push_result("getChat", Ok(profile));
        f.dispatch("chat_member", change("member", "kicked", NOW)).await;
        f.bot.wait_for_kick_teaching().await;
        assert_eq!(judge.profiles.lock().unwrap().len(), usize::from(refused));
        assert!(judge.messages.lock().unwrap().is_empty());
        assert_evidence(&dir, 0, 0);
    }
}

#[tokio::test]
async fn replaying_a_successful_kick_later_does_not_resubmit_the_profile() {
    let (f, judge, dir) = setup("enforce", &[]).await;
    let command = message(101, ADMIN, "/kick 50");
    for _ in 0..2 {
        // Keep the target eligible on redelivery so a "kicked" lookup cannot mask a duplicate job.
        f.api.banned.lock().unwrap().remove(&SENDER);
        f.api
            .wire
            .push_result("getChat", Ok(json!({"id":SENDER,"type":"private","bio":COPY})));
        f.dispatch("message", command.clone()).await;
        f.bot.wait_for_kick_teaching().await;
        assert_eq!(judge.profiles.lock().unwrap().len(), 1);
        assert_evidence(&dir, 2, 0);
        f.clock.advance(Duration::from_secs(15));
    }
    assert_eq!(f.calls("banChatMember")[0]["user_id"], SENDER);
}

#[tokio::test]
async fn native_kick_checks_one_redacted_profile_and_unban_retracts_destination_and_status() {
    let (f, judge, dir) = setup("enforce", &[]).await;
    f.api.wire.push_result(
        "getChat",
        Ok(json!({
            "id":SENDER,"type":"private","emoji_status_custom_emoji_id":"12345",
            "bio":"Example Person 出售 API key，請私訊 @Example_Seller"
        })),
    );
    let ban = change("member", "kicked", NOW);
    f.dispatch("chat_member", ban.clone()).await;
    f.bot.wait_for_kick_teaching().await;
    assert_eq!(
        f.calls("getChat")
            .iter()
            .filter(|body| body["chat_id"] == SENDER)
            .count(),
        1
    );
    assert_eq!(
        *judge.profiles.lock().unwrap(),
        [JudgeInput {
            text: "出售 api key 私讯 [Telegram contact]".into(),
            ..Default::default()
        }]
    );
    assert!(judge.messages.lock().unwrap().is_empty());
    assert_evidence(&dir, 2, 1);
    // Telegram's immediate ban/unban pair represents a kick. A later release is a reversal.
    f.clock.advance(Duration::from_secs(5));
    f.dispatch("chat_member", change("kicked", "left", NOW + 5)).await;
    assert_evidence(&dir, 2, 1);
    for (sender, elapsed) in [(61, 5), (62, 6)] {
        if elapsed == 6 {
            f.clock.advance(Duration::from_secs(1));
            f.dispatch("chat_member", change("kicked", "left", NOW + 6)).await;
            f.dispatch("chat_member", ban.clone()).await;
            f.bot.wait_for_kick_teaching().await;
            assert_evidence(&dir, 0, 0);
        }
        f.api.wire.push_result(
            "getChat",
            Ok(json!({
                "id":sender,"type":"private","bio":"歡迎交流 @example_seller"
            })),
        );
        f.dispatch(
            "chat_member",
            json!({
                "chat":group(CHANNEL),"from":user(sender),"date":NOW+elapsed,
                "old_chat_member":{"status":"left","user":user(sender)},
                "new_chat_member":{"status":"member","user":user(sender)}
            }),
        )
        .await;
    }
    assert_eq!(
        f.calls("banChatMember"),
        [json!({"chat_id":CHANNEL,"user_id":61,"revoke_messages":true})]
    );
    assert!(f.db.active_session(CHANNEL, 62).await.unwrap().is_some());
    assert_eq!(judge.profiles.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn local_unban_retracts_a_native_kick_even_when_telegram_already_released_the_member() {
    for status in ["left", "kicked"] {
        let (f, _, dir) = setup("confirmed", &[]).await;
        f.dispatch("message", message(101, SENDER, COPY)).await;
        f.api.wire.push_result(
            "getChat",
            Ok(json!({"id":SENDER,"type":"private","emoji_status_custom_emoji_id":"12345"})),
        );
        f.dispatch("chat_member", change("member", status, NOW)).await;
        f.bot.wait_for_kick_teaching().await;
        f.clock.advance(Duration::from_secs(5));
        if status == "kicked" {
            f.dispatch("chat_member", change("kicked", "left", NOW + 5)).await;
        }
        f.api.left.lock().unwrap().insert(SENDER);
        assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_none());
        assert_evidence(&dir, 1, 1);
        let mut unban = message(102, ADMIN, "/unban 50");
        unban["date"] = json!(NOW + 5);
        f.dispatch("message", unban).await;
        assert!(f.calls("unbanChatMember").is_empty());
        assert_evidence(&dir, 0, 0);
    }
}

#[tokio::test]
async fn only_a_source_group_unban_retracts_emoji_only_evidence_after_the_job_expires() {
    let (f, judge, dir) = setup("confirmed", &[]).await;
    f.api.wire.push_result(
        "getChat",
        Ok(json!({"id":SENDER,"type":"private","emoji_status_custom_emoji_id":"12345"})),
    );
    f.dispatch("chat_member", change("member", "left", NOW)).await;
    f.bot.wait_for_kick_teaching().await;
    f.api.left.lock().unwrap().insert(SENDER);
    assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_none());
    assert!(judge.messages.lock().unwrap().is_empty());
    assert!(judge.profiles.lock().unwrap().is_empty());
    f.clock.advance(Duration::from_secs(121));
    assert_evidence(&dir, 0, 1);

    f.api.chat_admins.lock().unwrap().insert((CHANNEL, ADMIN));
    for (chat, votes) in [(CHANNEL, 1), (CHAT, 0)] {
        let mut unban = message(102, ADMIN, "/unban 50");
        unban["chat"] = group(chat);
        unban["date"] = json!(NOW + 121);
        f.dispatch("message", unban).await;
        assert!(
            f.calls("getChatMember")
                .iter()
                .any(|call| call["chat_id"] == chat && call["user_id"] == SENDER)
        );
        assert_evidence(&dir, 0, votes);
    }
    assert!(f.calls("unbanChatMember").is_empty());
}

#[tokio::test]
async fn a_legit_card_excludes_that_post_from_history_and_explicit_kick_replies() {
    for explicit in [false, true] {
        let (f, judge, dir) = setup("enforce", &[("ACCOUNT_SCAN", "false")]).await;
        let original = message(101, SENDER, OFFER);
        f.dispatch("message", original.clone()).await;
        let action = Fixture::callback_data(&f.card(), ":legit");
        let case = f.case_for(&action).await;
        assert_eq!(case.message_id, 101);
        f.dispatch(
            "callback_query",
            callback(&action, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
        assert_eq!(f.case_for(&action).await.state, "legit");

        // A later removal can still teach an independent offer by the same member.
        f.clock.advance(Duration::from_secs(10));
        let mut other = message(102, SENDER, COPY);
        other["date"] = json!(NOW + 10);
        f.dispatch("message", other).await;
        let mut kick = if explicit {
            reply_to(message(103, ADMIN, "/kick"), original)
        } else {
            message(103, ADMIN, "/kick 50")
        };
        kick["date"] = json!(NOW + 10);
        f.dispatch("message", kick).await;
        f.bot.wait_for_kick_teaching().await;
        assert_eq!(*judge.messages.lock().unwrap(), [COPY], "explicit reply = {explicit}");
        assert_evidence(&dir, 1, 0);
    }
}

#[tokio::test]
async fn untrusted_verdicts_and_failed_kicks_never_train_even_from_an_explicit_reply() {
    let (f, judge, dir) = setup("confirmed", &[]).await;
    let contact = message(103, SENDER, CONTACT);
    f.dispatch("message", message(101, SENDER, WEAK)).await;
    f.dispatch("message", message(102, SENDER, FALLBACK)).await;
    f.dispatch("message", contact.clone()).await;
    f.api.wire.push_result("banChatMember", Ok(json!(false)));
    f.dispatch("message", reply_to(message(104, ADMIN, "/kick"), contact.clone()))
        .await;
    f.bot.wait_for_kick_teaching().await;
    assert!(judge.messages.lock().unwrap().is_empty());
    assert_evidence(&dir, 0, 0);

    f.api
        .wire
        .push_result("getChat", Err(TgError::new(400, "profile unavailable")));
    f.dispatch("message", reply_to(message(105, ADMIN, "/kick"), contact.clone()))
        .await;
    f.bot.wait_for_kick_teaching().await;
    assert_eq!(f.calls("banChatMember").len(), 2);
    let mut seen = judge.messages.lock().unwrap().clone();
    seen.sort();
    let mut expected = [CONTACT, WEAK, FALLBACK];
    expected.sort();
    assert_eq!(seen, expected);
    assert_evidence(&dir, 0, 0);
    let prepared = spam::prepare(&zeta_gate::tg::extract::authored(&contact));
    let registry =
        f.db.registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
            .await
            .unwrap();
    assert!(registry.provisional_destinations.is_empty());
    assert!(registry.confirmed_destinations.is_empty());
}

#[tokio::test]
async fn disabled_teaching_and_unverified_removals_never_send_history() {
    for (mode, setting) in [
        ("shadow", ("LLM_MODE", "assist")),
        ("enforce", ("LLM_MODE", "shadow")),
        ("confirmed", ("LLM_PROVIDER", "openai")),
        ("enforce", ("SHARED_CONFIRMATION_GROUPS", "")),
    ] {
        let (f, judge, dir) = setup(mode, &[setting]).await;
        f.dispatch("message", message(101, SENDER, COPY)).await;
        f.dispatch("chat_member", change("member", "kicked", NOW)).await;
        f.bot.wait_for_kick_teaching().await;
        assert!(judge.messages.lock().unwrap().is_empty(), "{mode} {setting:?}");
        assert_evidence(&dir, 0, 0);
    }

    let (f, judge, dir) = setup("confirmed", &[]).await;
    f.dispatch("message", message(101, SENDER, COPY)).await;
    let mut bot = change("member", "kicked", NOW);
    bot["from"]["is_bot"] = json!(true);
    f.dispatch("chat_member", bot).await;
    f.dispatch("chat_member", change("member", "kicked", NOW - 61)).await;
    f.api.restrict_revoked.lock().unwrap().insert(ADMIN);
    f.dispatch("chat_member", change("member", "kicked", NOW)).await;
    f.bot.wait_for_kick_teaching().await;
    assert!(judge.messages.lock().unwrap().is_empty());
    assert_evidence(&dir, 0, 0);
}

#[tokio::test]
async fn unban_completes_while_gemini_is_pending_and_the_late_answer_cannot_train() {
    let (f, judge, dir) = setup("enforce", &[("ACCOUNT_SCAN", "false")]).await;
    f.dispatch("message", message(101, SENDER, COPY)).await;
    let (entered, waiting) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    *judge.pause.lock().unwrap() = Some((entered, paused));
    timeout(Duration::from_secs(5), async {
        f.dispatch("message", message(102, ADMIN, "/kick 50")).await;
        waiting.await.expect("Gemini assessment never started");
        f.dispatch("message", message(103, ADMIN, "/unban 50")).await;
        assert_eq!(f.calls("unbanChatMember")[0]["user_id"], SENDER);
        resume.send(()).expect("assessment ended before the unban");
        f.bot.wait_for_kick_teaching().await;
    })
    .await
    .expect("kick or unban blocked by a pending assessment");
    assert_eq!(*judge.messages.lock().unwrap(), [COPY]);
    assert_evidence(&dir, 0, 0);
}

#[tokio::test]
async fn protected_edits_invalidate_both_in_flight_and_queued_teaching_samples() {
    let (f, judge, dir) = setup("confirmed", &[("ACCOUNT_SCAN", "false")]).await;
    let posts = [
        message(101, SENDER, "出售 API key，請私訊 @example_other"),
        message(102, SENDER, COPY),
    ];
    for post in &posts {
        f.dispatch("message", post.clone()).await;
    }
    let (entered, waiting) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    *judge.pause.lock().unwrap() = Some((entered, paused));
    timeout(Duration::from_secs(5), async {
        f.dispatch("chat_member", change("member", "kicked", NOW)).await;
        waiting.await.expect("first teaching assessment never started");
        assert_eq!(judge.messages.lock().unwrap().len(), 1);
        f.clock.advance(Duration::from_secs(1));
        for mut edit in posts {
            // The content digest is unchanged. Only Telegram's protection flag changed.
            edit["edit_date"] = json!(NOW + 1);
            edit["has_protected_content"] = json!(true);
            f.dispatch("edited_message", edit).await;
        }
        resume.send(()).expect("assessment ended before both edits arrived");
        f.bot.wait_for_kick_teaching().await;
    })
    .await
    .expect("protected edits or teaching completion blocked by a pending assessment");
    assert_eq!(
        judge.messages.lock().unwrap().len(),
        1,
        "queued protected text reached Gemini"
    );
    assert_evidence(&dir, 0, 0);
}
