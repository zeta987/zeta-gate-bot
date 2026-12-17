use super::*;
use zeta_gate::gate::verifier::digest;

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

async fn join(fixture: &Fixture, actor: i64) {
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
