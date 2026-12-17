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
        let (_temp, mut fixture, conn) = setup(mode, &LOCAL_LEARNER).await;
        fixture.start_join_rule_learner();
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
    let (_temp, mut fixture, conn) = setup("confirmed", &LOCAL_LEARNER).await;
    let rule = seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "active");
    fixture.start_join_rule_learner();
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
    fixture.start_join_rule_learner();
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
    fixture.start_join_rule_learner();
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
    fixture.start_join_rule_learner();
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
        let (_temp, mut fixture, conn) = setup("enforce", &LOCAL_LEARNER).await;
        seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "active");
        fixture.start_join_rule_learner();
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
async fn unrecordable_join_rule_ban_is_compensated_before_any_fallback() {
    for (raid, unban_succeeds) in [(false, true), (true, true), (false, false), (true, false)] {
        let (_temp, mut fixture, conn) = setup("enforce", &LOCAL_LEARNER).await;
        let rule = seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "active");
        fixture.start_join_rule_learner();
        conn.execute_batch(
            "CREATE TRIGGER reject_rule_ban BEFORE INSERT ON bans
             BEGIN SELECT RAISE(ABORT, 'fixture cannot record ban'); END;",
        )
        .unwrap();
        if raid {
            fixture.verifier.raid_on(CHAT).await.unwrap();
        }
        fixture
            .api
            .wire
            .push_result("unbanChatMember", Ok(json!(unban_succeeds)));
        let sends_before = fixture.calls("sendMessage").len();

        join(&fixture, ACCOUNT, ACCOUNT, "member").await;

        let calls = fixture.api.wire.calls();
        let bans: Vec<_> = calls
            .iter()
            .enumerate()
            .filter(|(_, (method, _))| method == "banChatMember")
            .collect();
        let (unban_index, (_, unban)) = calls
            .iter()
            .enumerate()
            .find(|(_, (m, _))| m == "unbanChatMember")
            .unwrap();
        assert_eq!(bans.len(), if raid && unban_succeeds { 2 } else { 1 });
        assert!(bans[0].0 < unban_index);
        assert!(bans[0].1.1.get("until_date").is_none());
        assert_eq!(unban["user_id"], ACCOUNT);
        assert_eq!(unban["only_if_banned"], true);
        assert_eq!(fixture.calls("unbanChatMember").len(), 1);
        if raid && unban_succeeds {
            assert!(unban_index < bans[1].0);
            assert_eq!(bans[1].1.1["until_date"], NOW + 60);
        }
        assert!(hits(&conn).is_empty());
        assert!(fixture.db.recent_bans(CHAT, 3).await.unwrap().is_empty());
        let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap();
        let sends = fixture.calls("sendMessage");
        if !unban_succeeds {
            let [alert] = &sends[sends_before..] else {
                panic!("expected one admin alert when the ban cannot be rolled back");
            };
            assert!(alert.get("reply_markup").is_none());
            assert_eq!(alert["chat_id"], CARD_CHAT);
            assert_eq!(alert["parse_mode"], "HTML");
            assert_eq!(
                alert["text"],
                format!(
                    "⚠️ 入群規則 #{rule} 已封鎖成員\n群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Test</a> <code>{CHAT}</code>\n對象 {} <code>{ACCOUNT}</code>\n無法記錄也無法自動解除，請用 /unban {ACCOUNT} 手動處理。",
                    texts::mention(ACCOUNT, "Test")
                )
            );
        }
        if raid || !unban_succeeds {
            assert!(session.is_none());
        } else {
            assert!(session.unwrap().prompt_message_id.is_some());
            assert_eq!(fixture.calls("restrictChatMember").len(), 2);
            assert_eq!(sends.len(), sends_before + 1);
        }
        if raid {
            let raids = fixture.verifier.active_raids().await.unwrap();
            assert_eq!(
                (raids[0].rule_bans, raids[0].silent_removals),
                (0, i64::from(unban_succeeds))
            );
            if unban_succeeds {
                assert_eq!(sends.len(), sends_before);
            }
        }
    }
}

#[tokio::test]
async fn stopped_learner_downgrades_a_profile_match_while_lookup_is_pending() {
    let (_temp, mut fixture, conn) = setup("enforce", &LOCAL_LEARNER).await;
    let rule = seed_rule(&conn, PROFILE_RULE, ACCOUNT, "active");
    let learner = fixture.start_join_rule_learner();
    let (dispatcher, worker) = fixture.bot.clone().launch_profile_worker_for_lab();
    fixture.bot = dispatcher;
    enqueue_bio(&fixture);
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *fixture.api.pause_profile_photos.lock().unwrap() = Some((entered, resume));

    let stop_learner = async {
        tokio::time::timeout(Duration::from_secs(2), started)
            .await
            .unwrap()
            .unwrap();
        learner.abort();
        wait_for(|| learner.is_finished().then_some(())).await;
        release.send(()).unwrap();
    };
    tokio::join!(join(&fixture, ACCOUNT, ACCOUNT, "member"), stop_learner);

    assert_eq!(hits(&conn), [(rule, ACCOUNT, "shadow".into(), NOW, NOW)]);
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some());
    worker.unwrap().abort();
}

#[tokio::test]
async fn failed_raid_removal_preserves_the_mute_and_snapshot_after_profile_wait() {
    let (_temp, mut fixture, conn) = setup("enforce", &LOCAL_LEARNER).await;
    seed_rule(&conn, PROFILE_RULE, ACCOUNT, "active");
    fixture.start_join_rule_learner();
    let (dispatcher, worker) = fixture.bot.clone().launch_profile_worker_for_lab();
    fixture.bot = dispatcher;
    fixture.verifier.raid_on(CHAT).await.unwrap();
    let sends_before = fixture.calls("sendMessage").len();
    fixture
        .api
        .wire
        .push_result("getChat", Err(TgError::new(400, "fixture profile unavailable")));
    fixture.api.wire.push_result("banChatMember", Ok(json!(false)));
    fixture.api.wire.push_result("restrictChatMember", Ok(json!(true)));
    fixture.clock.advance(Duration::from_secs(1));
    let mut account = user(ACCOUNT);
    account["is_premium"] = json!(true);
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat": group(CHAT), "from": account, "date": NOW + 1,
                "old_chat_member": {"status": "left", "user": account},
                "new_chat_member": {"status": "restricted", "is_member": true, "user": account,
                                    "can_send_photos": true, "until_date": NOW + 600}
            }),
        )
        .await;

    assert_eq!(fixture.calls("banChatMember")[0]["until_date"], NOW + 61);
    let restrictions = fixture.calls("restrictChatMember");
    assert_eq!(restrictions.len(), 1);
    assert_eq!(restrictions[0]["permissions"]["can_send_photos"], false);
    let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
    assert_eq!(session.kind, "direct");
    assert_eq!(session.created_at, NOW + 1);
    assert_eq!(session.reason.as_deref(), Some("raid_removal_pending"));
    assert!(session.prompt_message_id.is_none());
    let restore: Value = serde_json::from_str(session.restore_perms.as_deref().unwrap()).unwrap();
    assert_eq!(restore["perms"]["can_send_photos"], true);
    assert_eq!(restore["until"], NOW + 600);
    assert_eq!(fixture.calls("sendMessage").len(), sends_before);

    fixture
        .api
        .wire
        .push_result("banChatMember", Err(TgError::new(400, "fixture removal failed")));
    fixture.clock.advance(Duration::from_secs(
        (session.expires_at - fixture.clock.unix_seconds()) as u64,
    ));
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(fixture.calls("banChatMember").len(), 2);
    assert!(fixture.db.get_session(&session.sid).await.unwrap().unwrap().active());
    fixture.clock.advance(Duration::from_secs(1));
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(fixture.calls("banChatMember")[2]["until_date"], session.expires_at + 61);
    assert_eq!(fixture.calls("restrictChatMember").len(), 1);
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
    let cancelled = fixture.db.get_session(&session.sid).await.unwrap().unwrap();
    assert_eq!(cancelled.status, "cancelled");
    assert_eq!(cancelled.reason.as_deref(), Some("raid"));
    let raid = fixture.verifier.active_raids().await.unwrap().pop().unwrap();
    assert_eq!((raid.joins, raid.silent_removals), (1, 1));
    assert_eq!(fixture.calls("sendMessage").len(), sends_before);
    worker.unwrap().abort();
}

#[tokio::test]
async fn failed_raid_removal_reapplies_the_mute_after_a_compensated_rule_ban() {
    let (_temp, mut fixture, conn) = setup("enforce", &LOCAL_LEARNER).await;
    seed_rule(&conn, PROFILE_RULE, ACCOUNT, "active");
    fixture.start_join_rule_learner();
    let (dispatcher, worker) = fixture.bot.clone().launch_profile_worker_for_lab();
    fixture.bot = dispatcher;
    fixture.verifier.raid_on(CHAT).await.unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_rule_ban BEFORE INSERT ON bans
         BEGIN SELECT RAISE(ABORT, 'fixture cannot record ban'); END;",
    )
    .unwrap();
    enqueue_bio(&fixture);
    fixture.api.wire.push_result("banChatMember", Ok(json!(true)));
    fixture.api.wire.push_result("banChatMember", Ok(json!(false)));

    join(&fixture, ACCOUNT, ACCOUNT, "member").await;

    let bans = fixture.calls("banChatMember");
    assert_eq!(bans.len(), 2);
    assert!(bans[0].get("until_date").is_none());
    assert_eq!(bans[1]["until_date"], NOW + 60);
    assert_eq!(fixture.calls("unbanChatMember").len(), 1);
    let restrictions = fixture.calls("restrictChatMember");
    assert_eq!(restrictions.len(), 2);
    assert_eq!(restrictions[0], restrictions[1]);
    assert_eq!(restrictions[1]["permissions"]["can_send_messages"], false);
    let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
    assert_eq!(session.reason.as_deref(), Some("raid_removal_pending"));
    assert!(session.prompt_message_id.is_none());
    worker.unwrap().abort();
}

#[tokio::test]
async fn failed_raid_removal_without_initial_mute_keeps_a_session_even_when_mute_fails() {
    for mute in [
        Ok(json!(true)),
        Ok(json!(false)),
        Err(TgError::new(400, "fixture mute failed")),
    ] {
        let (_temp, fixture, _conn) = setup("off", &[]).await;
        fixture.verifier.raid_on(CHAT).await.unwrap();
        let sends_before = fixture.calls("sendMessage").len();
        fixture.clock.advance(Duration::from_secs(2));
        fixture.api.wire.push_result("banChatMember", Ok(json!(false)));
        fixture.api.wire.push_result("restrictChatMember", mute);

        join(&fixture, ACCOUNT, ACCOUNT, "member").await;

        let restrictions = fixture.calls("restrictChatMember");
        let [restriction] = restrictions.as_slice() else {
            panic!("expected one mute attempt after the removal was refused");
        };
        assert_eq!(restriction["permissions"]["can_send_messages"], false);
        assert_eq!(restriction["permissions"]["can_send_photos"], false);
        assert!(restriction.get("until_date").is_none());
        let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
        assert_eq!(session.kind, "direct");
        assert_eq!(session.status, "pending");
        assert!(session.prompt_message_id.is_none());
        assert_eq!(fixture.calls("sendMessage").len(), sends_before);

        fixture.clock.advance(Duration::from_secs(1));
        fixture.verifier.sweep_once().await.unwrap();
        assert_eq!(fixture.calls("banChatMember")[1]["until_date"], NOW + 63);
        assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
        assert_eq!(fixture.calls("sendMessage").len(), sends_before);
    }
}

#[tokio::test]
async fn failed_raid_removal_expires_without_strike_after_manual_or_automatic_raid_end() {
    for manual in [false, true] {
        let (_temp, fixture, conn) = setup(
            "off",
            &[
                ("RAID_JOINS_PER_MINUTE", "1"),
                ("RAID_MIN_SECONDS", "10"),
                ("RAID_END_BELOW_JOINS_PER_5_MINUTES", "2"),
            ],
        )
        .await;
        if manual {
            fixture.verifier.raid_on(CHAT).await.unwrap();
        }
        fixture.api.wire.push_result("banChatMember", Ok(json!(false)));
        join(&fixture, ACCOUNT, ACCOUNT, "member").await;
        let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
        assert!(session.prompt_message_id.is_none());
        assert_eq!(fixture.verifier.active_raids().await.unwrap().len(), 1);

        fixture.clock.advance(Duration::from_secs(10));
        if manual {
            assert!(fixture.verifier.raid_off(CHAT).await.unwrap());
        } else {
            fixture.api.wire.push_result("banChatMember", Ok(json!(false)));
            fixture.verifier.sweep_once().await.unwrap();
        }
        assert!(fixture.verifier.active_raids().await.unwrap().is_empty());
        assert!(fixture.db.get_session(&session.sid).await.unwrap().unwrap().active());

        fixture
            .clock
            .advance(Duration::from_secs((session.expires_at - NOW - 10) as u64));
        fixture.verifier.sweep_once().await.unwrap();
        let expired = fixture.db.get_session(&session.sid).await.unwrap().unwrap();
        assert_eq!(expired.status, "expired");
        assert_eq!(expired.reason.as_deref(), Some("timeout"));
        let bans = fixture.calls("banChatMember");
        assert_eq!(bans.len(), if manual { 2 } else { 3 });
        assert_eq!(bans.last().unwrap()["until_date"], session.expires_at + 60);
        assert_eq!(fixture.calls("restrictChatMember").len(), 1);
        assert_eq!(fixture.db.failures_since(CHAT, ACCOUNT, NOW).await.unwrap(), 0);
        let strikes: i64 = conn
            .query_row("SELECT COUNT(*) FROM gate_strikes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(strikes, 0);
    }
}

#[tokio::test]
async fn obsolete_raid_restore_does_not_release_a_member() {
    let (_temp, fixture, conn) = setup("off", &[]).await;
    conn.execute(
        "INSERT INTO permission_actions(chat_id,user_id,kind,payload,due_at,created_at)
         VALUES(?1,?2,'raid_restore','{\"muted_until\":0,\"restore\":null,\"after_unban\":false}',?3,?3)",
        params![CHAT, ACCOUNT, NOW],
    )
    .unwrap();

    fixture.verifier.sweep_once().await.unwrap();

    let status: String = conn
        .query_row("SELECT status FROM permission_actions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(status, "cancelled");
    assert!(fixture.calls("getChatMember").is_empty());
    assert!(fixture.calls("restrictChatMember").is_empty());
}

#[tokio::test]
async fn join_rule_notice_retries_once_at_retry_after_without_retrying_the_ban() {
    for reject_retry in [false, true] {
        let (_temp, mut fixture, conn) = setup("enforce", &LOCAL_LEARNER).await;
        let rule = seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "active");
        fixture.start_join_rule_learner();
        let mut throttled = TgError::new(429, "fixture notice rate limit");
        fixture.db.note_chat(CHAT, "Test", NOW).await.unwrap();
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
        assert!(notices[1]["text"].as_str().unwrap().contains(&format!(
            "群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Test</a> <code>{CHAT}</code>\n對象 {} <code>{ACCOUNT}</code>",
            texts::mention(ACCOUNT, "Test")
        )));
        let payload = Fixture::stamped_button(&notices[1], "ju", [rule, CHAT, ACCOUNT]);
        assert_eq!(
            notices[1]["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
            payload
        );
        let bulk_payload = format!("jb:{rule}");
        assert_eq!(Fixture::callback_data(&notices[1], &bulk_payload), bulk_payload);
        fixture.clock.advance(Duration::from_secs(3601));
        fixture.verifier.sweep_once().await.unwrap();
        assert_eq!(fixture.calls("sendMessage").len(), 2);
        assert_eq!(fixture.calls("banChatMember").len(), 1);
    }
}
