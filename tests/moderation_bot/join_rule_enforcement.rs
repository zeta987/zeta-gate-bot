use super::*;

fn enqueue_bio(fixture: &Fixture) {
    fixture.api.wire.push_result(
        "getChat",
        Ok(json!({"id":ACCOUNT,"type":"private","first_name":"Example","bio":"t.me/example_seller"})),
    );
}

#[tokio::test]
async fn veteran_join_and_three_clean_messages_exempt_accounts_from_active_rules() {
    for mode in ["enforce", "shadow"] {
        let (_temp, fixture, conn) = setup(mode, &LOCAL_LEARNER).await;
        let veteran = ACCOUNT;
        let clean = ACCOUNT + 1;
        seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "active");
        fixture
            .db
            .record_join(CHAT, veteran, NOW - 30 * 86_400, "join", None, "Example Veteran")
            .await
            .unwrap();
        fixture.db.record_leave(CHAT, veteran).await.unwrap();
        fixture.seed_clean_credits(clean, 601, 2, 3).await;

        for account in [veteran, clean] {
            join(&fixture, account, account, "member").await;
            let session = fixture.db.active_session(CHAT, account).await.unwrap().unwrap();
            assert_eq!(session.kind, "direct");
            assert!(session.prompt_message_id.is_some());
        }
        fixture.clock.advance(Duration::from_secs(1));
        fixture.db.record_leave(CHAT, veteran).await.unwrap();
        join(&fixture, veteran, veteran, "member").await;
        assert!(fixture.db.active_session(CHAT, veteran).await.unwrap().is_some());
        assert!(hits(&conn).is_empty(), "mode={mode}");
        assert!(fixture.calls("banChatMember").is_empty(), "mode={mode}");
    }
}

#[tokio::test]
async fn only_local_direct_passes_exempt_joiners_even_after_session_pruning() {
    let (_temp, fixture, conn) = setup("confirmed", &LOCAL_LEARNER).await;
    let rule = seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "active");
    let local = ACCOUNT;
    let pruned_local = ACCOUNT + 1;
    let other_chat_only = ACCOUNT + 2;
    let pruned_native = ACCOUNT + 3;
    for (account, chat, sid, at) in [
        (pruned_local, CHAT, "fixture-old-local-pass", NOW - 31 * 86_400),
        (pruned_native, CHAT, "fixture-old-native-pass", NOW - 31 * 86_400),
        (local, CHAT, "fixture-local-pass", NOW - 60),
        (other_chat_only, CARD_CHAT, "fixture-other-chat-pass", NOW - 60),
    ] {
        fixture.clock.set(UNIX_EPOCH + Duration::from_secs(at as u64));
        fixture
            .db
            .create_session(NewSession {
                sid,
                kind: "direct",
                chat_id: chat,
                chat_title: "Example Group",
                user_id: account,
                user_name: "Example Passer",
                now: at,
                expires_at: at + 600,
                query_id: None,
                user_chat_id: None,
                restore_perms: None,
            })
            .await
            .unwrap();
        if account == pruned_native {
            fixture
                .dispatch(
                    "chat_member",
                    json!({
                        "chat": group(chat), "from": user(ADMIN), "date": at,
                        "old_chat_member": {"status": "restricted", "user": user(account), "is_member": true},
                        "new_chat_member": {"status": "member", "user": user(account)}
                    }),
                )
                .await;
        } else {
            let session = fixture.db.get_session(sid).await.unwrap().unwrap();
            assert!(fixture.verifier.finalize_pass(&session, None, None).await.unwrap());
        }
        assert_eq!(fixture.db.get_session(sid).await.unwrap().unwrap().status, "passed");
    }
    fixture.clock.set(UNIX_EPOCH + Duration::from_secs(NOW as u64));
    fixture.db.prune(NOW).await.unwrap();
    for sid in ["fixture-old-local-pass", "fixture-old-native-pass"] {
        assert!(fixture.db.get_session(sid).await.unwrap().is_none());
    }

    for account in [local, pruned_local, pruned_native] {
        join(&fixture, account, account, "member").await;
        let session = fixture.db.active_session(CHAT, account).await.unwrap().unwrap();
        assert!(session.prompt_message_id.is_some());
    }
    assert!(hits(&conn).is_empty());
    assert!(fixture.calls("banChatMember").is_empty());

    join(&fixture, other_chat_only, other_chat_only, "member").await;
    assert!(
        fixture
            .db
            .active_session(CHAT, other_chat_only)
            .await
            .unwrap()
            .is_none()
    );
    let bans = fixture.calls("banChatMember");
    assert_eq!(bans.len(), 1);
    assert_eq!(bans[0]["user_id"], other_chat_only);
    assert_eq!(hits(&conn), [(rule, other_chat_only, "ban".into(), NOW, NOW)]);
}

#[tokio::test]
async fn active_profile_rule_uses_fast_join_lookup_before_gate_prompt() {
    let (_temp, mut fixture, conn) = setup("enforce", &LOCAL_LEARNER).await;
    let rule = seed_rule(&conn, PROFILE_RULE, ACCOUNT, "active");
    let (dispatcher, worker) = fixture.bot.clone().launch_profile_worker_for_lab();
    fixture.bot = dispatcher;
    enqueue_bio(&fixture);

    join(&fixture, ACCOUNT, ACCOUNT, "member").await;

    assert_eq!(fixture.calls("getChat").len(), 1);
    assert_eq!(fixture.calls("getUserProfilePhotos").len(), 1);
    let bans = fixture.calls("banChatMember");
    assert_eq!(bans.len(), 1);
    assert!(bans[0].get("until_date").is_none());
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
    assert!(fixture.calls("sendMessage").iter().all(|body| body["chat_id"] != CHAT));
    assert_eq!(hits(&conn), [(rule, ACCOUNT, "ban".into(), NOW, NOW)]);
    let fetched_at: i64 = conn
        .query_row(
            "SELECT join_profile_fetched_at FROM learner_member_features WHERE chat_id=? AND user_id=?",
            params![CHAT, ACCOUNT],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fetched_at, NOW);
    worker.unwrap().abort();
}

#[tokio::test]
async fn slow_active_profile_completes_after_the_gate_and_only_records_shadow() {
    let (_temp, mut fixture, conn) = setup("confirmed", &LOCAL_LEARNER).await;
    let rule = seed_rule(&conn, PROFILE_RULE, ACCOUNT, "active");
    let (dispatcher, worker) = fixture.bot.clone().launch_profile_worker_for_lab();
    fixture.bot = dispatcher;
    enqueue_bio(&fixture);
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *fixture.api.pause_profile_photos.lock().unwrap() = Some((entered, resume));

    let (joined, entered) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(3), join(&fixture, ACCOUNT, ACCOUNT, "member")),
        tokio::time::timeout(Duration::from_secs(3), started),
    );
    joined.expect("the join must proceed while the profile is still paused");
    entered.expect("the worker must start the profile lookup").unwrap();
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some());
    assert!(fixture.calls("sendMessage").iter().any(|body| body["chat_id"] == CHAT));
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(hits(&conn).is_empty());

    fixture.clock.advance(Duration::from_secs(2));
    release.send(()).unwrap();
    let shadow_hits = wait_for(|| {
        let rows = hits(&conn);
        (!rows.is_empty()).then_some(rows)
    })
    .await;
    assert_eq!(shadow_hits, [(rule, ACCOUNT, "shadow".into(), NOW, NOW)]);
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some());
    worker.unwrap().abort();
}

#[tokio::test]
async fn failed_active_profile_lookup_falls_back_to_the_gate() {
    let (_temp, mut fixture, conn) = setup("enforce", &LOCAL_LEARNER).await;
    seed_rule(&conn, PROFILE_RULE, ACCOUNT, "active");
    let (dispatcher, worker) = fixture.bot.clone().launch_profile_worker_for_lab();
    fixture.bot = dispatcher;
    fixture
        .api
        .wire
        .push_result("getChat", Err(TgError::new(503, "fixture profile unavailable")));

    join(&fixture, ACCOUNT, ACCOUNT, "member").await;

    assert_eq!(fixture.calls("getChat").len(), 1);
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some());
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(hits(&conn).is_empty());
    worker.unwrap().abort();
}

#[tokio::test]
async fn declined_permanent_join_ban_continues_with_the_gate() {
    for refusal in [
        Ok(json!(false)),
        Err(TgError::new(400, "fixture could not ban the member")),
    ] {
        let (_temp, fixture, conn) = setup("enforce", &LOCAL_LEARNER).await;
        seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "active");
        fixture.api.wire.push_result("banChatMember", refusal);

        join(&fixture, ACCOUNT, ACCOUNT, "member").await;

        let bans = fixture.calls("banChatMember");
        assert_eq!(bans.len(), 1);
        assert!(bans[0].get("until_date").is_none());
        assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some());
        let notices = fixture.calls("sendMessage");
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0]["chat_id"], CHAT);
        assert!(hits(&conn).is_empty());
        assert!(fixture.db.recent_bans(CHAT, 3).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn join_rule_notice_retries_once_at_retry_after_without_retrying_the_ban() {
    for reject_retry in [false, true] {
        let (_temp, fixture, conn) = setup("enforce", &LOCAL_LEARNER).await;
        let rule = seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "active");
        let mut throttled = TgError::new(429, "fixture notice rate limit");
        throttled.retry_after = Some(35);
        fixture.api.wire.push_result("sendMessage", Err(throttled.clone()));
        if reject_retry {
            fixture.api.wire.push_result("sendMessage", Err(throttled));
        }

        join(&fixture, ACCOUNT, ACCOUNT, "member").await;
        assert_eq!(fixture.calls("sendMessage").len(), 1);
        assert_eq!(hits(&conn), [(rule, ACCOUNT, "ban".into(), NOW, NOW)]);
        fixture.clock.advance(Duration::from_secs(34));
        fixture.verifier.sweep_once().await.unwrap();
        assert_eq!(fixture.calls("sendMessage").len(), 1);
        fixture.clock.advance(Duration::from_secs(1));
        fixture.verifier.sweep_once().await.unwrap();
        let notices = fixture.calls("sendMessage");
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[0], notices[1]);
        assert_eq!(notices[1]["chat_id"], CARD_CHAT);
        let payload = format!("ju:{rule}:{CHAT}:{ACCOUNT}");
        assert_eq!(Fixture::callback_data(&notices[1], &payload), payload);
        let bulk_payload = format!("jb:{rule}");
        assert_eq!(Fixture::callback_data(&notices[1], &bulk_payload), bulk_payload);
        fixture.clock.advance(Duration::from_secs(3601));
        fixture.verifier.sweep_once().await.unwrap();
        assert_eq!(fixture.calls("sendMessage").len(), 2);
        assert_eq!(fixture.calls("banChatMember").len(), 1);
    }
}
