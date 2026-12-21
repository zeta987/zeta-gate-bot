use super::teaching::{PHOTO_AD, ROTATED_PHOTO_AD, keep_legacy_mode};
use super::*;
use rusqlite::{Connection, OpenFlags};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::time::timeout;
use zeta_gate::judge::{KickContext, Supplement, provider::BoxFuture};

const COPY: &str = "出售 API key，請私訊 @example_seller";
const CHATTER: &str = "山上的櫻花開了，我們明天打算搭第一班車上山。";
const CONTACT: &str = "出售 API key，請私訊 @example_seller_bot";
const WEAK: &str = "出售會員，請私訊 @example_offer";
const FALLBACK: &str = "出售手機，請私訊 @example_mobile";
const ANCHOR: &str = "春季限定方案，出售會員，從今天起提供多種方案供選擇，詳細清單與開通流程請私訊 @example_shop";

#[derive(Default)]
struct Teacher {
    kicks: Mutex<Vec<(JudgeInput, KickContext)>>,
    messages: Mutex<Vec<String>>,
    profiles: Mutex<Vec<JudgeInput>>,
    profile_verdict: Mutex<Option<JudgeOutcome>>,
    teaching_verdict: Mutex<Option<JudgeOutcome>>,
    offer_score: Mutex<Option<f32>>,
    pause: Mutex<Option<PausedCall>>,
}

impl Judge for Teacher {
    fn assess_kick<'a>(
        &'a self,
        input: &'a JudgeInput,
        context: &'a KickContext,
        media: Option<(&'static str, &'a [u8])>,
    ) -> BoxFuture<'a, JudgeOutcome> {
        self.kicks.lock().unwrap().push((input.clone(), context.clone()));
        let answer = if context.is_bio {
            assert!(media.is_none() && input.destinations.is_empty() && context.bio.is_none());
            self.assess_supplement(input, Supplement::Profile { scope: &context.scope })
        } else {
            self.assess_teaching(input, media)
        };
        let Some((entered, release)) = self.pause.lock().unwrap().take() else {
            return answer;
        };
        Box::pin(async move {
            entered.send(()).unwrap();
            release.await.unwrap();
            answer.await
        })
    }

    fn assess_offer<'a>(&'a self, _: &'a JudgeInput, _: &'a str) -> BoxFuture<'a, JudgeOutcome> {
        let score = self
            .offer_score
            .lock()
            .unwrap()
            .expect("unexpected live offer assessment");
        Box::pin(ready(JudgeOutcome::Verdict {
            provider: "gemini".into(),
            p_spam: score,
        }))
    }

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
        if let Some(verdict) = self.teaching_verdict.lock().unwrap().clone() {
            return Box::pin(ready(verdict));
        }
        Box::pin(ready(match input.text.as_str() {
            CONTACT => JudgeOutcome::NoOpinion {
                reason: "budget exhausted".into(),
            },
            WEAK => JudgeOutcome::Verdict {
                provider: "gemini".into(),
                p_spam: 0.849,
            },
            FALLBACK => JudgeOutcome::Verdict {
                provider: "openai".into(),
                p_spam: 1.0,
            },
            _ => JudgeOutcome::Verdict {
                provider: "gemini".into(),
                p_spam: if input.text == CHATTER { 0.01 } else { 1.0 },
            },
        }))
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

fn samples(dir: &TempDir) -> Vec<(String, Option<f32>, i64)> {
    let db = Connection::open_with_flags(dir.path().join("fixture.db"), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db.prepare("SELECT mode,score,command_id FROM teaching_samples ORDER BY identity,mode")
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
        .unwrap()
}

fn automatic_originals(dir: &TempDir) -> Value {
    let db = Connection::open_with_flags(dir.path().join("fixture.db"), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let rows: String = db
        .query_row(
            "SELECT json_group_array(json_array(kind,body,json(urls)))
             FROM (SELECT kind,body,urls FROM teaching_auto_originals ORDER BY kind,sample_id)",
            [],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_str(&rows).unwrap()
}

async fn teach_owner(f: &Fixture, judge: &Teacher, dir: &TempDir, text: &str) -> Vec<(String, Option<f32>, i64)> {
    f.enable_review_owner(CENTER_ADMIN);
    f.dispatch(
        "message",
        learner::admin_command(10, CENTER_ADMIN, &format!("/teachall {text}")),
    )
    .await;
    assert_eq!(*judge.messages.lock().unwrap(), [text]);
    let rows = samples(dir);
    assert_eq!(rows, [("blacklist".into(), None, 10), ("teach".into(), Some(1.0), 10)]);
    rows
}

fn assert_evidence(dir: &TempDir, pairs: usize, statuses: i64) {
    let samples = samples(dir);
    assert_eq!(samples.len(), 2 * pairs, "{samples:?}");
    if pairs == 0 {
        assert_eq!(automatic_originals(dir), json!([]));
    }
    for pair in samples.as_chunks::<2>().0 {
        assert_eq!(pair, &[("blacklist".into(), None, 0), ("teach".into(), Some(1.0), 0)]);
    }
    let db = Connection::open_with_flags(dir.path().join("fixture.db"), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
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
async fn confirmed_profile_card_teaches_the_rotated_copy_once_and_unban_retracts_only_its_source() {
    let (f, judge, dir) = setup("enforce", &[("LLM_BAN_CHAT_IDS", "-100321")]).await;
    let owner = teach_owner(&f, &judge, &dir, PHOTO_AD).await;
    let profile = json!({"id":SENDER,"type":"private","bio":ROTATED_PHOTO_AD});
    f.api.wire.push_result("getChat", Ok(profile.clone()));
    bio_gate::join(&f, SENDER).await;
    let data = bio_gate::review_action(&f, false);
    let click = callback(&data, ADMIN, CARD_CHAT, f.last_sent_id());
    assert!(f.card()["text"].as_str().unwrap().contains("簡介文案符合共用樣本 #2"));
    assert!(f.calls("banChatMember").is_empty());
    assert!(judge.kicks.lock().unwrap().is_empty());
    assert_eq!(samples(&dir), owner);

    // Check the current profile and source before banning, then collect a fresh
    // profile for learning. The review must not deadlock on the teaching reader.
    for result in [profile.clone(), group(CHAT), profile] {
        f.api.wire.push_result("getChat", Ok(result));
    }
    let before = f.api.wire.calls().len();
    timeout(Duration::from_secs(5), async {
        f.dispatch("callback_query", click.clone()).await;
        f.bot.wait_for_kick_teaching().await;
    })
    .await
    .unwrap();
    let order: Vec<_> = f.api.wire.calls()[before..]
        .iter()
        .filter(|(method, _)| matches!(method.as_str(), "getChat" | "banChatMember"))
        .map(|(method, body)| (method.clone(), body["chat_id"].as_i64().unwrap()))
        .collect();
    assert_eq!(
        order,
        [
            ("getChat".to_owned(), SENDER),
            ("getChat".to_owned(), CHAT),
            ("banChatMember".to_owned(), CHAT),
            ("getChat".to_owned(), SENDER),
        ]
    );
    assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_some());
    assert!(f.db.active_session(CHAT, SENDER).await.unwrap().is_none());
    f.dispatch("callback_query", click).await;
    f.bot.wait_for_kick_teaching().await;
    assert_eq!(f.calls("banChatMember").len(), 1);
    {
        let calls = judge.kicks.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (input, context) = &calls[0];
        assert!(context.is_bio && context.owner_copy_match);
        assert_eq!(input.text, ROTATED_PHOTO_AD);
        assert!(input.destinations.is_empty());
    }
    let rows = samples(&dir);
    assert_eq!(rows.len(), 3);
    assert!(owner.iter().all(|row| rows.contains(row)));
    assert_eq!(
        automatic_originals(&dir),
        json!([["bio", ROTATED_PHOTO_AD, ["https://t.me/+XyZ_nEw-73"]]])
    );
    assert!(
        rows.iter()
            .any(|(mode, score, command)| mode == "teach" && *command == 0 && score.is_some_and(|s| s < 0.98))
    );
    let mut peer = message(201, 61, ROTATED_PHOTO_AD);
    peer["chat"] = group(CHANNEL);
    f.db.record_join(CHANNEL, 61, NOW - 1200, "join", None, "Example")
        .await
        .unwrap();
    f.dispatch("message", peer).await;
    let case = f.case_for(&Fixture::callback_data(&f.card(), ":confirm")).await;
    assert_eq!(
        (case.chat_id, case.action.as_str(), case.state.as_str()),
        (CHANNEL, "review", "open")
    );
    assert_eq!(f.calls("banChatMember").len(), 1);
    f.dispatch("message", message(202, ADMIN, "/unban 50")).await;
    assert_eq!(f.calls("unbanChatMember").len(), 1);
    assert_eq!(samples(&dir), owner);
    assert_eq!(automatic_originals(&dir), json!([]));
}

#[tokio::test]
async fn failed_released_expired_or_withdrawn_copy_reviews_cannot_start_learning() {
    for outcome in ["refused", "unknown", "release", "expired", "withdrawn", "unauthorized"] {
        let (f, judge, dir) = setup("confirmed", &[]).await;
        let owner = teach_owner(&f, &judge, &dir, PHOTO_AD).await;
        let profile = json!({"id":SENDER,"type":"private","bio":ROTATED_PHOTO_AD});
        f.api.wire.push_result("getChat", Ok(profile.clone()));
        bio_gate::join(&f, SENDER).await;
        let data = bio_gate::review_action(&f, outcome == "release");
        let actor = if outcome == "unauthorized" { CENTER_ADMIN } else { ADMIN };
        let click = callback(&data, actor, CARD_CHAT, f.last_sent_id());
        match outcome {
            "expired" => f.clock.advance(Duration::from_secs(3600)),
            "withdrawn" => {
                f.dispatch(
                    "message",
                    learner::admin_command(11, CENTER_ADMIN, "/teachall remove 2"),
                )
                .await
            }
            "refused" => f.api.wire.push_result("banChatMember", Ok(json!(false))),
            "unknown" => f
                .api
                .wire
                .push_result("banChatMember", Err(TgError::new(503, "fixture"))),
            _ => {}
        }
        for result in [profile.clone(), group(CHAT), profile] {
            f.api.wire.push_result("getChat", Ok(result));
        }
        f.dispatch("callback_query", click).await;
        f.bot.wait_for_kick_teaching().await;
        assert_eq!(
            f.calls("banChatMember").len(),
            usize::from(matches!(outcome, "refused" | "unknown")),
            "{outcome}"
        );
        assert!(judge.kicks.lock().unwrap().is_empty(), "{outcome}");
        assert!(f.db.ban_record(CHAT, SENDER).await.unwrap().is_none());
        assert_eq!(samples(&dir), if outcome == "withdrawn" { vec![] } else { owner });
        if outcome == "release" {
            assert!(f.db.active_session(CHAT, SENDER).await.unwrap().is_none());
        }
    }
}

#[tokio::test]
async fn successful_status_and_offer_reviews_load_the_source_only_after_the_ban() {
    for status in [true, false] {
        let (f, judge, dir) = setup("enforce", &[("LLM_BAN_CHAT_IDS", "-100123")]).await;
        f.enable_review_owner(CENTER_ADMIN);
        let profile = if status {
            f.dispatch(
                "message",
                learner::admin_command(10, CENTER_ADMIN, "/teachstatus emoji 123"),
            )
            .await;
            json!({"id":SENDER,"type":"private","bio":CHATTER,"emoji_status_custom_emoji_id":"123"})
        } else {
            *judge.profile_verdict.lock().unwrap() = Some(JudgeOutcome::Verdict {
                provider: "gemini".into(),
                p_spam: 0.90,
            });
            json!({"id":SENDER,"type":"private","bio":COPY})
        };
        f.api.wire.push_result("getChat", Ok(profile.clone()));
        bio_gate::join(&f, SENDER).await;
        let click = callback(&bio_gate::review_action(&f, false), ADMIN, CARD_CHAT, f.last_sent_id());
        assert!(judge.kicks.lock().unwrap().is_empty());
        assert!(f.calls("banChatMember").is_empty());
        if status {
            f.api.wire.push_result("getChat", Ok(profile.clone()));
        }
        f.api.wire.push_result("getChat", Ok(group(CHAT)));
        f.api.wire.push_result("getChat", Ok(profile));
        let before = f.api.wire.calls().len();
        timeout(Duration::from_secs(5), async {
            f.dispatch("callback_query", click).await;
            f.bot.wait_for_kick_teaching().await;
        })
        .await
        .unwrap();
        let calls = f.api.wire.calls();
        let sequence = &calls[before..];
        let ban = sequence
            .iter()
            .position(|(method, _)| method == "banChatMember")
            .unwrap();
        let source = sequence
            .iter()
            .position(|(method, body)| method == "getChat" && body["chat_id"] == CHAT)
            .unwrap();
        assert!(source > ban);
        let kicks = judge.kicks.lock().unwrap();
        assert_eq!(kicks.len(), 1);
        assert!(kicks[0].1.is_bio && !kicks[0].1.owner_copy_match);
        if status {
            assert_evidence(&dir, 0, 1);
        } else {
            assert_eq!(samples(&dir), [("teach".into(), Some(0.90), 0)]);
        }
    }
}

#[tokio::test]
async fn rotating_a_greeting_invite_does_not_teach_a_profile_even_after_a_human_removal() {
    let (f, judge, dir) = setup("confirmed", &[]).await;
    let before = teach_owner(&f, &judge, &dir, "大家好謝謝大家支持 https://t.me/+AbC_fIx-42").await;
    f.api.wire.push_result(
        "getChat",
        Ok(json!({
            "id":SENDER,"type":"private","bio":"大家好謝謝大家支持 https://t.me/+XyZ_nEw-73"
        })),
    );
    f.dispatch("chat_member", change("member", "left", NOW)).await;
    f.bot.wait_for_kick_teaching().await;
    let calls = judge.kicks.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].1.is_bio && !calls[0].1.owner_copy_match);
    assert_eq!(samples(&dir), before);
}

#[tokio::test]
async fn removal_context_includes_the_profile_and_never_transfers_its_offer_to_chatter_or_replies() {
    const REPLY: &str = "我們約幾點在哪個車站集合？";
    const BIO: &str = "Example Person 出售 API key，請私訊 @example_profile";
    for native in [false, true] {
        let (f, judge, dir) = setup("confirmed", &[]).await;
        // A perfect score on every post cannot turn a separate profile offer into post evidence.
        *judge.teaching_verdict.lock().unwrap() = Some(JudgeOutcome::Verdict {
            provider: "gemini".into(),
            p_spam: 1.0,
        });
        *judge.profile_verdict.lock().unwrap() = Some(JudgeOutcome::Refused {
            provider: "gemini".into(),
        });
        let reply = reply_to(message(101, SENDER, REPLY), message(99, 61, COPY));
        f.dispatch("message", reply.clone()).await;
        for id in 102..=110 {
            f.dispatch("message", message(id, SENDER, CHATTER)).await;
        }
        f.api.wire.push_result(
            "getChat",
            Ok(json!({
                "id":SENDER,"type":"private","first_name":"Example 客服","username":"example_store",
                "personal_chat":{"id":CHANNEL,"type":"channel","title":"Example Channel"},
                "emoji_status_custom_emoji_id":"12345",
                "bio":BIO
            })),
        );
        if native {
            let mut removal = change("member", "kicked", NOW);
            removal["new_chat_member"]["user"]["is_premium"] = json!(true);
            f.dispatch("chat_member", removal).await;
        } else {
            f.dispatch("message", reply_to(message(111, ADMIN, "/kick"), reply))
                .await;
        }
        f.bot.wait_for_kick_teaching().await;
        let kicks = judge.kicks.lock().unwrap();
        assert_eq!(kicks.len(), 3, "{kicks:?}");
        if !native {
            assert_eq!(kicks[0].0.text, REPLY);
            assert!(kicks[0].1.reply_target);
        }
        let mut expected = vec![
            "display_name_commercial",
            "username_commercial",
            "has_username",
            "emoji_status",
            "personal_channel",
        ];
        if native {
            expected.push("premium");
        }
        expected.sort_unstable();
        let mut posts = Vec::new();
        for (input, context) in kicks.iter() {
            assert!(input.previous_text.is_none() && input.destinations.is_empty());
            assert!(!context.scope.is_empty() && !context.scope.contains("example"));
            let mut features = context.account_features.clone();
            features.sort_unstable();
            assert_eq!(features, expected);
            if context.is_bio {
                assert_eq!(input.text, BIO);
                assert!(!context.reply_target);
            } else {
                assert_eq!(context.bio.as_deref(), Some(BIO));
                assert_eq!(context.reply_target, !native && input.text == REPLY);
                posts.push(input.text.as_str());
            }
        }
        posts.sort_unstable();
        assert_eq!(posts, [CHATTER, REPLY]);
        assert_evidence(&dir, 0, 1);
    }
}

#[tokio::test]
async fn status_lookup_without_bio_opt_in_never_enriches_the_kick_assessment() {
    let (f, judge, dir) = setup("confirmed", &[("LLM_BIO_CHAT_IDS", "")]).await;
    f.dispatch("message", message(101, SENDER, COPY)).await;
    f.api.wire.push_result(
        "getChat",
        Ok(json!({
            "id":SENDER,"type":"private","first_name":"Example 客服","username":"example_store",
            "emoji_status_custom_emoji_id":"12345","bio":"Example Person 出售會員 @example_profile"
        })),
    );
    f.dispatch("chat_member", change("member", "left", NOW)).await;
    f.bot.wait_for_kick_teaching().await;
    let kicks = judge.kicks.lock().unwrap();
    assert_eq!(kicks.len(), 1);
    let (input, context) = &kicks[0];
    assert_eq!(input.text, COPY);
    assert!(!context.is_bio && context.bio.is_none() && context.account_features.is_empty());
    assert_evidence(&dir, 1, 1);
}

#[tokio::test]
async fn only_observed_rapid_edits_supply_later_kick_context_and_unban_withdraws_it() {
    for (observed, delay, rapid) in [(true, 1, true), (true, 60, true), (true, 61, false), (false, 30, false)] {
        let (f, judge, dir) = setup("confirmed", &[("ACCOUNT_SCAN", "false")]).await;
        if observed {
            f.dispatch("message", message(101, SENDER, CHATTER)).await;
        }
        let at = NOW + delay;
        f.clock.set(UNIX_EPOCH + Duration::from_secs(at as u64));
        let mut edit = message(101, SENDER, COPY);
        edit["edit_date"] = json!(at);
        f.dispatch("edited_message", edit).await;
        f.dispatch("chat_member", change("member", "kicked", at)).await;
        f.bot.wait_for_kick_teaching().await;
        assert_evidence(&dir, 1, 0);
        {
            let kicks = judge.kicks.lock().unwrap();
            assert_eq!(kicks.len(), 1);
            let (input, context) = &kicks[0];
            assert_eq!(input.text, COPY);
            assert!(input.previous_text.is_none());
            assert_eq!(context.edited_within_60s, rapid, "observed={observed}, delay={delay}");
            assert!(!context.trusted_edit_pattern);
        }
        // Use distinct reply targets without a live post, so the existing blacklist
        // cannot act first. Abstain to avoid introducing a second source.
        *judge.teaching_verdict.lock().unwrap() = Some(JudgeOutcome::NoOpinion {
            reason: "fixture".into(),
        });
        for (sender, expected) in [(61, rapid), (62, false)] {
            if sender == 62 {
                f.clock.advance(Duration::from_secs(6));
                f.dispatch("chat_member", change("kicked", "left", at + 6)).await;
                assert_evidence(&dir, 0, 0);
            }
            let mut command = message(200 + sender, ADMIN, "/kick");
            command["date"] = json!(at + if sender == 62 { 6 } else { 0 });
            f.dispatch("message", reply_to(command, message(100 + sender, sender, COPY)))
                .await;
            f.bot.wait_for_kick_teaching().await;
            let kicks = judge.kicks.lock().unwrap();
            assert_eq!(kicks.len(), if sender == 61 { 2 } else { 3 });
            let (input, context) = kicks.last().unwrap();
            assert_eq!(input.text, COPY);
            assert!(context.reply_target && !context.edited_within_60s);
            assert_eq!(context.trusted_edit_pattern, expected);
        }
    }
}

#[tokio::test]
async fn corroborated_kick_teaches_only_the_variant_and_preserves_independent_offer_decisions() {
    let (f, judge, dir) = setup("enforce", &[("LLM_BAN_CHAT_IDS", "-100321")]).await;
    let owner = teach_owner(&f, &judge, &dir, ANCHOR).await;
    let variant = ANCHOR.replace('春', "秋");
    *judge.teaching_verdict.lock().unwrap() = Some(JudgeOutcome::Verdict {
        provider: "gemini".into(),
        p_spam: 0.60,
    });
    f.dispatch("message", message(101, SENDER, &variant)).await;
    f.dispatch("message", message(102, ADMIN, "/kick 50")).await;
    f.bot.wait_for_kick_teaching().await;
    assert_eq!(*judge.messages.lock().unwrap(), [ANCHOR, variant.as_str()]);
    let rows = samples(&dir);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(owner.iter().all(|row| rows.contains(row)));
    assert!(rows.contains(&("teach".into(), Some(0.60), 0)));
    assert_eq!(automatic_originals(&dir), json!([["text", variant, ["@example_shop"]]]));

    // The original blacklist still matches by similarity. Neither match may mask a live seller verdict.
    for (sender, text, score, action, suffix) in [
        (61, variant.as_str(), Some(0.71), "review", ":confirm"),
        (62, variant.as_str(), Some(1.0), "ban", ":undo"),
        (63, ANCHOR, None, "ban", ":undo"),
    ] {
        *judge.offer_score.lock().unwrap() = score;
        f.db.record_join(CHANNEL, sender, NOW - 1200, "join", None, "Example")
            .await
            .unwrap();
        let mut peer = message(200 + sender, sender, text);
        peer["chat"] = group(CHANNEL);
        f.dispatch("message", peer).await;
        let case = f.case_for(&Fixture::callback_data(&f.card(), suffix)).await;
        assert_eq!(
            (case.chat_id, case.user_id, case.action.as_str()),
            (CHANNEL, sender, action)
        );
        if action == "ban" {
            let reason = if score.is_some() {
                "decision_ban"
            } else {
                "manual_blacklist"
            };
            assert!(case.reasons.iter().any(|r| r.code == reason), "{:?}", case.reasons);
        }
    }
    let bans = f.calls("banChatMember");
    assert_eq!(bans.len(), 3);
    assert_eq!(bans[1], json!({"chat_id":CHANNEL,"user_id":62,"revoke_messages":true}));
    f.dispatch("message", message(103, ADMIN, "/unban 50")).await;
    assert_eq!(samples(&dir), owner);
}

#[tokio::test]
async fn a_matching_attachment_needs_a_commercial_caption_unless_gemini_is_decisive() {
    for (caption, score, teach) in [
        ("", 0.60, false),
        ("已經購買會員，等候收貨 @example_shop", 0.97, false),
        (COPY, 0.60, true),
        ("", 0.98, true),
    ] {
        let (f, judge, dir) = setup("confirmed", &[("LLM_MEDIA_CHAT_IDS", "-100123")]).await;
        f.enable_review_owner(CENTER_ADMIN);
        let mut photo = json!({
            "chat":group(CARD_CHAT),"date":NOW,"from":user(SENDER),"message_id":9,
            "photo":[{"file_id":"photo","file_unique_id":"fixture","width":24,"height":24}]
        });
        if !caption.is_empty() {
            photo["caption"] = json!(caption);
        }
        for _ in 0..2 {
            f.api.wire.push_result(
                "getFile",
                Ok(json!({"file_unique_id":"fixture","file_path":"photos/fixture.jpg"})),
            );
            f.api.wire.push_download(Some(b"\xff\xd8\xffsample".to_vec()));
        }
        f.dispatch(
            "message",
            reply_to(learner::admin_command(10, CENTER_ADMIN, "/teachall"), photo.clone()),
        )
        .await;
        assert_eq!(*judge.messages.lock().unwrap(), [caption]);
        // A historical blacklist-only attachment leaves the Teach slot available to a kick.
        keep_legacy_mode(&dir, 10, "blacklist");
        assert_eq!(samples(&dir), [("blacklist".into(), None, 10)]);
        *judge.teaching_verdict.lock().unwrap() = Some(JudgeOutcome::Verdict {
            provider: "gemini".into(),
            p_spam: score,
        });
        photo["chat"] = group(CHAT);
        f.dispatch("message", reply_to(message(101, ADMIN, "/kick"), photo))
            .await;
        f.bot.wait_for_kick_teaching().await;
        assert_eq!(f.calls("getFile").len(), 2);
        assert_eq!(*judge.messages.lock().unwrap(), [caption, caption]);
        let mut expected = vec![("blacklist".to_owned(), None, 10)];
        if teach {
            expected.push(("teach".to_owned(), Some(score), 0));
        }
        assert_eq!(samples(&dir), expected, "{caption} {score}");
        if teach && !caption.is_empty() {
            assert_eq!(
                automatic_originals(&dir),
                json!([["caption", caption, ["@example_seller"]]])
            );
        } else {
            assert_eq!(automatic_originals(&dir), json!([]));
        }
    }
}

#[tokio::test]
async fn accepted_media_keeps_only_the_caption_and_its_literal_hidden_url() {
    const URL: &str = "https://example.org/Shop?plan=gold#Offers";
    let (f, judge, dir) = setup("confirmed", &[("LLM_MEDIA_CHAT_IDS", "-100123")]).await;
    let photo = json!({
        "chat":group(CHAT),"date":NOW,"from":user(SENDER),"message_id":101,
        "caption":"出售會員，請聯絡客服",
        "caption_entities":[{"type":"text_link","offset":8,"length":2,"url":URL}],
        "photo":[{"file_id":"photo","file_unique_id":"fixture","width":24,"height":24}],
        "reply_to_message":message(99, 61, CONTACT)
    });
    f.api.wire.push_result(
        "getFile",
        Ok(json!({"file_unique_id":"fixture","file_path":"photos/fixture.jpg"})),
    );
    f.api.wire.push_download(Some(b"\xff\xd8\xffsample".to_vec()));
    f.api.wire.push_result(
        "getChat",
        Ok(json!({"id":SENDER,"type":"private","first_name":"Example","username":"example_owner","bio":CHATTER})),
    );
    f.dispatch("message", reply_to(message(102, ADMIN, "/kick"), photo))
        .await;
    f.bot.wait_for_kick_teaching().await;
    assert_eq!(judge.kicks.lock().unwrap()[0].1.bio.as_deref(), Some(CHATTER));
    let saved = json!(["caption", "出售會員，請聯絡客服", [URL]]);
    assert_eq!(automatic_originals(&dir), json!([saved, saved]));
}

#[tokio::test]
async fn profile_corroboration_never_creates_a_destination_and_withdrawing_the_anchor_retires_it() {
    let (f, judge, dir) = setup("confirmed", &[]).await;
    teach_owner(&f, &judge, &dir, ANCHOR).await;
    keep_legacy_mode(&dir, 10, "teach");
    assert_eq!(samples(&dir), [("teach".into(), Some(1.0), 10)]);
    *judge.profile_verdict.lock().unwrap() = Some(JudgeOutcome::Verdict {
        provider: "gemini".into(),
        p_spam: 0.84,
    });
    f.api.wire.push_result(
        "getChat",
        Ok(json!({
            "id":SENDER,"type":"private","bio":ANCHOR.replace('春', "秋")
        })),
    );
    f.dispatch("chat_member", change("member", "left", NOW)).await;
    f.bot.wait_for_kick_teaching().await;
    assert_eq!(judge.profiles.lock().unwrap().len(), 1);
    let rows = samples(&dir);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows.contains(&("teach".into(), Some(0.84), 0)));
    f.dispatch(
        "message",
        learner::admin_command(11, CENTER_ADMIN, "/teachall remove 2"),
    )
    .await;
    assert!(samples(&dir).is_empty());
}

#[tokio::test]
async fn a_rotated_owner_offer_teaches_only_the_complete_copy_for_posts_and_bios() {
    for (source, variant, bio, score) in [
        (PHOTO_AD, ROTATED_PHOTO_AD, false, 0.78),
        (PHOTO_AD, ROTATED_PHOTO_AD, true, 0.78),
        (PHOTO_AD, ROTATED_PHOTO_AD, false, 0.60),
        (
            "春季特惠代開會員，請私訊 @example_shop",
            "春季特惠代開會員，請私訊 @example_store",
            false,
            0.98,
        ),
        (
            "春季特惠代開會員，請私訊 @example_shop",
            "春季特惠代開會員，請私訊 @example_store",
            true,
            1.0,
        ),
    ] {
        let (f, judge, dir) = setup("confirmed", &[]).await;
        let owner = teach_owner(&f, &judge, &dir, source).await;
        let verdict = JudgeOutcome::Verdict {
            provider: "gemini".into(),
            p_spam: score,
        };
        if bio {
            *judge.profile_verdict.lock().unwrap() = Some(verdict);
            f.api
                .wire
                .push_result("getChat", Ok(json!({"id":SENDER,"type":"private","bio":variant})));
        } else {
            *judge.teaching_verdict.lock().unwrap() = Some(verdict);
            f.dispatch("message", message(101, SENDER, variant)).await;
        }
        f.dispatch("chat_member", change("member", "kicked", NOW)).await;
        f.bot.wait_for_kick_teaching().await;
        {
            let calls = judge.kicks.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!((calls[0].1.is_bio, calls[0].1.owner_copy_match), (bio, bio));
        }
        let rows = samples(&dir);
        assert_eq!(rows.len(), 3, "{variant} {score}: {rows:?}");
        assert!(owner.iter().all(|row| rows.contains(row)));
        assert!(
            rows.iter()
                .any(|(mode, rating, command)| mode == "teach" && *command == 0 && rating.is_some_and(|p| p < 0.98))
        );
        let db = Connection::open_with_flags(dir.path().join("fixture.db"), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let audit: (i64, f32) = db
            .query_row("SELECT copy_anchor,copy_score FROM kick_teaching_sources", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(audit, (1, score));
        let mut peer = message(201, 61, variant);
        peer["chat"] = group(CHANNEL);
        f.dispatch("message", peer).await;
        assert!(f.calls("banChatMember").is_empty());
        let case = f.case_for(&Fixture::callback_data(&f.card(), ":confirm")).await;
        assert_eq!(
            (case.chat_id, case.message_id, case.action.as_str()),
            (CHANNEL, 201, "review")
        );
        f.dispatch(
            "message",
            learner::admin_command(11, CENTER_ADMIN, "/teachall remove 2"),
        )
        .await;
        assert!(samples(&dir).is_empty());
    }
}

#[tokio::test]
async fn weak_manual_teach_at_the_new_route_never_masks_a_rotated_owner_offer() {
    for bio in [false, true] {
        let (f, judge, dir) = setup("confirmed", &[]).await;
        let variant = ANCHOR.replace("example_shop", "example_store");
        let owner = teach_owner(&f, &judge, &dir, ANCHOR).await;
        *judge.teaching_verdict.lock().unwrap() = Some(JudgeOutcome::Verdict {
            provider: "gemini".into(),
            p_spam: 0.25,
        });
        f.dispatch(
            "message",
            learner::admin_command(11, CENTER_ADMIN, &format!("/teachall {variant}")),
        )
        .await;
        *judge.teaching_verdict.lock().unwrap() = None;
        assert_eq!(*judge.messages.lock().unwrap(), [ANCHOR, variant.as_str()]);
        // A legacy weak Teach must not grant the variant an exact blacklist match.
        keep_legacy_mode(&dir, 11, "teach");
        let before = samples(&dir);
        assert_eq!(before.len(), 3);
        assert!(owner.iter().all(|row| before.contains(row)));
        assert!(before.contains(&("teach".into(), Some(0.25), 11)));
        if bio {
            f.api
                .wire
                .push_result("getChat", Ok(json!({"id":SENDER,"type":"private","bio":variant})));
        } else {
            f.dispatch("message", message(101, SENDER, &variant)).await;
        }
        f.dispatch("chat_member", change("member", "kicked", NOW)).await;
        f.bot.wait_for_kick_teaching().await;
        let calls = judge.kicks.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!((calls[0].1.is_bio, calls[0].1.owner_copy_match), (bio, bio));
        assert_eq!(
            samples(&dir),
            before,
            "a perfect score cannot add a blacklist or a standalone route"
        );
    }
}

#[tokio::test]
async fn an_unreadable_owner_snapshot_allows_assessment_but_never_a_strong_write() {
    let (f, judge, dir) = setup("confirmed", &[]).await;
    let owner = teach_owner(&f, &judge, &dir, ANCHOR).await;
    let db = Connection::open(dir.path().join("fixture.db")).unwrap();
    let signature: String = db
        .query_row("SELECT signature FROM teaching_samples WHERE command_id=10", [], |r| {
            r.get(0)
        })
        .unwrap();
    db.execute(
        "UPDATE teaching_samples SET signature='invalid' WHERE command_id=10",
        [],
    )
    .unwrap();
    f.api
        .wire
        .push_result("getChat", Ok(json!({"id":SENDER,"type":"private","bio":COPY})));
    let (entered, waiting) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    *judge.pause.lock().unwrap() = Some((entered, paused));
    timeout(Duration::from_secs(5), async {
        f.dispatch("chat_member", change("member", "kicked", NOW)).await;
        waiting.await.expect("valid bio was not assessed");
        // A successful second lookup cannot repair the missing pre-verdict snapshot.
        db.execute(
            "UPDATE teaching_samples SET signature=? WHERE command_id=10",
            [signature],
        )
        .unwrap();
        resume.send(()).unwrap();
        f.bot.wait_for_kick_teaching().await;
    })
    .await
    .unwrap();
    let calls = judge.kicks.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].1.is_bio && !calls[0].1.owner_copy_match);
    assert_eq!(calls[0].0.text, COPY);
    assert_eq!(samples(&dir), owner);
}

#[tokio::test]
async fn a_pending_rotated_offer_cannot_become_a_strong_pair_after_withdrawal_or_edit() {
    for (bio, withdraw) in [(false, true), (true, true), (false, false)] {
        let (f, judge, dir) = setup("confirmed", &[]).await;
        let owner = teach_owner(&f, &judge, &dir, ANCHOR).await;
        let mut variant = message(101, SENDER, &ANCHOR.replace("example_shop", "example_store"));
        if bio {
            f.api.wire.push_result(
                "getChat",
                Ok(json!({"id":SENDER,"type":"private","bio":variant["text"]})),
            );
        } else {
            f.dispatch("message", variant.clone()).await;
        }
        let (entered, waiting) = oneshot::channel();
        let (resume, paused) = oneshot::channel();
        *judge.pause.lock().unwrap() = Some((entered, paused));
        timeout(Duration::from_secs(5), async {
            f.dispatch("chat_member", change("member", "kicked", NOW)).await;
            waiting.await.unwrap();
            assert_eq!(judge.kicks.lock().unwrap()[0].1.owner_copy_match, bio);
            if withdraw {
                f.dispatch(
                    "message",
                    learner::admin_command(11, CENTER_ADMIN, "/teachall remove 2"),
                )
                .await;
            } else {
                f.clock.advance(Duration::from_secs(1));
                variant["edit_date"] = json!(NOW + 1);
                variant["has_protected_content"] = json!(true);
                f.dispatch("edited_message", variant).await;
            }
            resume.send(()).unwrap();
            f.bot.wait_for_kick_teaching().await;
        })
        .await
        .expect("a pending assessment blocked withdrawal");
        assert_eq!(samples(&dir), if withdraw { vec![] } else { owner });
        assert_eq!(automatic_originals(&dir), json!([]));
    }
}

#[tokio::test]
async fn a_similar_offer_still_requires_a_trusted_route_and_an_eligible_gemini_verdict() {
    let variant = ANCHOR.replace('春', "秋");
    let gemini = |p_spam| JudgeOutcome::Verdict {
        provider: "gemini".into(),
        p_spam,
    };
    for (anchor, floor, verdict) in [
        (ANCHOR.replace("example_shop", "example_other"), "0.60", gemini(0.97)),
        (COPY.replace("example_seller", "example_shop"), "0.60", gemini(0.84)),
        (ANCHOR.into(), "0.50", gemini(0.59)),
        (ANCHOR.into(), "0.74", gemini(0.73)),
        (ANCHOR.into(), "0.60", gemini(0.98)),
        (ANCHOR.into(), "0.60", gemini(f32::NAN)),
        (ANCHOR.into(), "0.60", gemini(1.1)),
        (
            ANCHOR.into(),
            "0.60",
            JudgeOutcome::Verdict {
                provider: "openai".into(),
                p_spam: 0.97,
            },
        ),
        (
            ANCHOR.into(),
            "0.60",
            JudgeOutcome::Refused {
                provider: "gemini".into(),
            },
        ),
        (
            ANCHOR.into(),
            "0.60",
            JudgeOutcome::NoOpinion {
                reason: "unavailable".into(),
            },
        ),
    ] {
        let (f, judge, dir) = setup(
            "confirmed",
            &[("LLM_REVIEW_THRESHOLD", floor), ("LLM_DELETE_THRESHOLD", "0.99")],
        )
        .await;
        let owner = teach_owner(&f, &judge, &dir, &anchor).await;
        *judge.teaching_verdict.lock().unwrap() = Some(verdict.clone());
        f.dispatch("message", message(101, SENDER, &variant)).await;
        f.dispatch("chat_member", change("member", "kicked", NOW)).await;
        f.bot.wait_for_kick_teaching().await;
        assert_eq!(*judge.messages.lock().unwrap(), [anchor.as_str(), variant.as_str()]);
        assert_eq!(samples(&dir), owner, "{anchor} {floor} {verdict:?}");
    }
}

#[tokio::test]
async fn an_independent_offer_respects_both_floors_and_unban_revokes_its_only_source() {
    for (floor, score, accepted) in [
        ("0.60", 0.849, false),
        ("0.60", 0.85, true),
        ("0.60", 0.97, true),
        ("0.91", 0.90, false),
        ("0.91", 0.91, true),
    ] {
        let (f, judge, dir) = setup(
            "confirmed",
            &[("LLM_REVIEW_THRESHOLD", floor), ("LLM_DELETE_THRESHOLD", "0.98")],
        )
        .await;
        *judge.teaching_verdict.lock().unwrap() = Some(JudgeOutcome::Verdict {
            provider: "gemini".into(),
            p_spam: score,
        });
        f.dispatch("message", message(101, SENDER, COPY)).await;
        f.dispatch("message", message(102, ADMIN, "/kick 50")).await;
        f.bot.wait_for_kick_teaching().await;
        assert_eq!(*judge.messages.lock().unwrap(), [COPY]);
        if !accepted {
            assert!(samples(&dir).is_empty(), "review floor {floor}, score {score}");
            assert_eq!(automatic_originals(&dir), json!([]));
            continue;
        }
        assert_eq!(samples(&dir), [("teach".into(), Some(score), 0)]);
        assert_eq!(automatic_originals(&dir), json!([["text", COPY, ["@example_seller"]]]));
        let db = Connection::open_with_flags(dir.path().join("fixture.db"), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(
            db.query_row("SELECT source_tier FROM kick_teaching_sources", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        // A repeat in another group cannot turn this Teach-only example into an automatic ban.
        let mut peer = message(201, 61, COPY);
        peer["chat"] = group(CHANNEL);
        f.dispatch("message", peer).await;
        assert!(!f.calls("banChatMember").iter().any(|call| call["chat_id"] == CHANNEL));
        f.dispatch("message", message(103, ADMIN, "/unban 50")).await;
        assert!(samples(&dir).is_empty());
        assert_eq!(automatic_originals(&dir), json!([]));
        assert_eq!(
            db.query_row("SELECT count(*) FROM kick_teaching_sources", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}

#[tokio::test]
async fn even_a_perfect_gemini_score_cannot_train_repeated_chatter_or_customer_updates() {
    let (f, judge, dir) = setup("confirmed", &[]).await;
    *judge.teaching_verdict.lock().unwrap() = Some(JudgeOutcome::Verdict {
        provider: "gemini".into(),
        p_spam: 1.0,
    });
    let buyer = "我已經購買 VIP 會員，正在等候收貨 @example_shop";
    for id in 101..=112 {
        f.dispatch(
            "message",
            message(id, SENDER, if id % 2 == 0 { CHATTER } else { buyer }),
        )
        .await;
    }
    f.dispatch("message", message(113, ADMIN, "/kick 50")).await;
    f.bot.wait_for_kick_teaching().await;
    let mut seen = judge.messages.lock().unwrap().clone();
    seen.sort();
    let mut expected = [CHATTER, buyer];
    expected.sort();
    assert_eq!(seen, expected);
    assert_evidence(&dir, 0, 0);
}

#[tokio::test]
async fn a_silent_members_mixed_profile_is_judged_verbatim_and_only_the_complete_offer_is_taught() {
    for (pitch, can_learn) in [("代開 VIP 會員 API 中轉，請聯絡", true), ("API 中轉 VIP 客服", false)] {
        let (f, judge, dir) = setup("confirmed", &[]).await;
        *judge.profile_verdict.lock().unwrap() = Some(JudgeOutcome::Verdict {
            provider: "gemini".into(),
            p_spam: 0.85,
        });
        let bio =
            format!("Example Person {pitch} @example_shop 或 @example_store https://example.org/shop?item=3#info");
        f.api
            .wire
            .push_result("getChat", Ok(json!({"id":SENDER,"type":"private","bio":bio})));
        f.dispatch("chat_member", change("member", "left", NOW)).await;
        f.bot.wait_for_kick_teaching().await;
        assert!(judge.messages.lock().unwrap().is_empty());
        assert_eq!(
            *judge.profiles.lock().unwrap(),
            [JudgeInput {
                text: bio.clone(),
                ..Default::default()
            }]
        );
        if can_learn {
            assert_eq!(samples(&dir), [("teach".into(), Some(0.85), 0)]);
            assert_eq!(
                automatic_originals(&dir),
                json!([[
                    "bio",
                    bio,
                    [
                        "@example_shop",
                        "@example_store",
                        "https://example.org/shop?item=3#info"
                    ]
                ]])
            );
            let db =
                Connection::open_with_flags(dir.path().join("fixture.db"), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let signature: String = db
                .query_row("SELECT signature FROM teaching_samples", [], |r| r.get(0))
                .unwrap();
            let signature: Value = serde_json::from_str(&signature).unwrap();
            assert_eq!(signature["format"], "Text");
            assert!(signature["destination"].is_null());
            assert_eq!(signature["links"].as_array().unwrap().len(), 3);
            assert!(!signature.to_string().contains("example_shop"));
        } else {
            assert!(samples(&dir).is_empty());
            assert_eq!(automatic_originals(&dir), json!([]));
        }
    }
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
        let saved = json!(["text", COPY, ["@example_seller"]]);
        assert_eq!(automatic_originals(&dir), json!([saved, saved]));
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
async fn silent_members_get_full_profile_review_without_promoting_ambiguous_contacts() {
    for native in [true, false] {
        for (bio, pairs) in [
            ("🪐🌸", 0),
            ("歡迎加入交流群 https://t.me/+AbC_fIx-42", 0),
            ("代开会员 请联系 @example_shop 或 @example_store", 1),
            (
                "代開 VIP 會員 API 中轉，請聯絡 @example_shop 或 @example_store https://example.org/shop?item=3#info",
                1,
            ),
            ("會員 @example_shop", 0),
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
                    text: format!("Example Person {bio}"),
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
async fn every_nonempty_bio_is_preserved_for_reply_and_profile_without_granting_eligibility() {
    for bio in [
        "Alice，喜歡看書與散步。",
        "你好，我是 Alice，平時喜歡技術交流",
        "https://example.org/hidden?item=3",
        "  Alice 🪐\n@Example_Contact +886900000000\tuser@example.com https://example.org/A?item=3#Info  ",
        "@example_contact",
        "出售 API key，請私訊 @example_owner",
        "請聯絡本人",
        "我已經購買 VIP 會員，正在等候收貨 @example_shop",
        "已下單，等待收貨 @example_store",
        "我不出售 API key，只交流",
        "小心詐騙，請勿聯絡 @example_shop",
        "🪐🌸",
        "ZqxvFjord",
        "驗證碼 382641",
        "密碼 fixture-only，出售 API key，請私訊 @example_shop",
    ] {
        let (f, judge, dir) = setup("confirmed", &[]).await;
        *judge.teaching_verdict.lock().unwrap() = Some(JudgeOutcome::Verdict {
            provider: "gemini".into(),
            p_spam: 1.0,
        });
        f.api.wire.push_result(
            "getChat",
            Ok(json!({"id":SENDER,"type":"private","username":"example_owner","bio":bio})),
        );
        f.dispatch(
            "message",
            reply_to(message(102, ADMIN, "/kick"), message(101, SENDER, CHATTER)),
        )
        .await;
        f.bot.wait_for_kick_teaching().await;
        let calls = judge.kicks.lock().unwrap();
        let [(reply, selected), (profile, subject)] = calls.as_slice() else {
            panic!("expected one selected reply and one profile assessment for {bio:?}, got {calls:?}");
        };
        assert!(selected.reply_target && !selected.is_bio);
        assert_eq!(
            reply,
            &JudgeInput {
                text: CHATTER.into(),
                ..Default::default()
            }
        );
        assert!(subject.is_bio && !subject.reply_target);
        assert_eq!(selected.bio.as_deref(), Some(bio));
        assert_eq!(
            profile,
            &JudgeInput {
                text: bio.into(),
                ..Default::default()
            }
        );
        assert_evidence(&dir, 0, 0);
    }
}

#[tokio::test]
async fn disabled_empty_and_invalid_profiles_are_not_submitted() {
    for (opt_in, profile) in [
        ("", json!({"id":SENDER,"type":"private","bio":COPY})),
        ("-100123", json!({"id":SENDER + 1,"type":"private","bio":COPY})),
        ("-100123", json!({"id":SENDER,"type":"supergroup","bio":COPY})),
        ("-100123", json!({"id":SENDER,"type":"private","bio":" \n\t　"})),
        ("-100123", json!({"id":SENDER,"type":"private"})),
    ] {
        let (f, judge, dir) = setup("enforce", &[("LLM_BIO_CHAT_IDS", opt_in)]).await;
        f.api.wire.push_result("getChat", Ok(profile));
        f.dispatch("chat_member", change("member", "kicked", NOW)).await;
        f.bot.wait_for_kick_teaching().await;
        assert!(judge.kicks.lock().unwrap().is_empty());
        assert!(judge.profiles.lock().unwrap().is_empty());
        assert!(judge.messages.lock().unwrap().is_empty());
        assert_evidence(&dir, 0, 0);
    }
}

#[tokio::test]
async fn a_silent_members_eligible_offer_requires_an_affirmative_profile_verdict() {
    for refused in [true, false] {
        let (f, judge, dir) = setup("enforce", &[]).await;
        if refused {
            *judge.profile_verdict.lock().unwrap() = Some(JudgeOutcome::Refused {
                provider: "gemini".into(),
            });
        }
        f.api
            .wire
            .push_result("getChat", Ok(json!({"id":SENDER,"type":"private","bio":COPY})));
        f.dispatch("chat_member", change("member", "kicked", NOW)).await;
        f.bot.wait_for_kick_teaching().await;
        let calls = judge.kicks.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].1.is_bio);
        assert_eq!(calls[0].0.text, COPY);
        assert!(judge.messages.lock().unwrap().is_empty());
        assert_evidence(&dir, if refused { 0 } else { 2 }, 0);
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
async fn native_kick_checks_one_full_profile_and_unban_retracts_destination_and_status() {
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
            text: "Example Person 出售 API key，請私訊 @Example_Seller".into(),
            ..Default::default()
        }]
    );
    assert!(judge.messages.lock().unwrap().is_empty());
    assert_evidence(&dir, 2, 1);
    let bio = json!([
        "bio",
        "Example Person 出售 API key，請私訊 @Example_Seller",
        ["@Example_Seller"]
    ]);
    let target = json!(["destination", "@example_seller", ["@example_seller"]]);
    assert_eq!(automatic_originals(&dir), json!([bio, bio, target, target]));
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
