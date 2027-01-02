use rusqlite::{Connection, params};
use zeta_gate::clock::Clock;

use super::join_rule_actions::SECOND_SOURCE;
use super::*;

const DAY: i64 = 86_400;
const VARIANT: &str = "青松雲帆書院";
const REMOVED: &[&str] = &[
    "白石雲帆書院",
    "紫竹雲帆書院",
    "丹楓雲帆書院",
    "秋月雲帆書院",
    "晨星雲帆書院",
];

// Populate only pre-existing tables. No learned rule or precomputed match is supplied.
async fn trained(mode: &str, names: &[&str]) -> (tempfile::TempDir, Fixture, Connection) {
    let (dir, f, conn) = join_rule_actions::fixture(mode, "auto").await;
    f.api
        .chat_admins
        .lock()
        .unwrap()
        .extend([(CHAT, BOT), (SECOND_SOURCE, BOT)]);
    let tx = conn.unchecked_transaction().unwrap();
    for (id, &name) in (101_i64..).zip(names) {
        let joined = NOW - (2 + (id - 101) / 4) * DAY;
        tx.execute(
            "INSERT INTO sessions(sid,kind,chat_id,user_id,user_name,status,created_at,expires_at,decided_at,reason)
             VALUES('removed-'||?2,'direct',?1,?2,?3,'failed',?4,?4+180,?4+30,'admin:'||?5)",
            params![CHAT, id, name, joined, ADMIN],
        )
        .unwrap();
    }
    // Twenty mature direct passes with later clean credit, including five trusted posters.
    for id in 201..=220 {
        tx.execute(
            "INSERT INTO sessions(sid,kind,chat_id,user_id,user_name,status,created_at,expires_at,decided_at,reason)
             VALUES('pass-'||?2,'direct',?1,?2,'Example Member '||?2,'passed',?3,?3+180,?3+30,'cap_ok')",
            params![CHAT, id, NOW - 2 * DAY],
        )
        .unwrap();
    }
    tx.execute(
        "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,
             join_name_kind,join_has_username,join_profile_fetched_at,join_photo_bucket,join_bio_flags,
             verified,first_post_at,last_post_at,outcome,outcome_at,
             frozen_at,actioned_at,updated_at,expires_at)
         SELECT chat_id,user_id,1,created_at,created_at,0,
             CASE WHEN status='failed' AND user_name LIKE '% %' THEN 'words' ELSE 'other' END,
             0,created_at+5,'0',0,status='passed',
             CASE WHEN status='passed' THEN created_at+60 END,
             CASE WHEN status='passed' THEN ?1 END,
             CASE WHEN status='failed' THEN 'admin_kick' ELSE 'none' END,
             CASE WHEN status='failed' THEN decided_at END,
             CASE WHEN status='failed' THEN decided_at END,
             CASE WHEN status='failed' THEN decided_at END,
             CASE WHEN status='failed' THEN decided_at ELSE ?1 END,?2 FROM sessions",
        params![NOW - DAY, NOW + DAY],
    )
    .unwrap();
    tx.execute_batch(
        "INSERT INTO members(chat_id,user_id,source,joined_at,full_name,updated_at)
             SELECT chat_id,user_id,'join',created_at,user_name,decided_at FROM sessions;
         INSERT INTO member_joins(chat_id,user_id,joined_at)
             SELECT chat_id,user_id,created_at FROM sessions;
         INSERT INTO member_meta(chat_id,user_id,approved,clean_msgs,last_clean_at,passed_direct)
             SELECT chat_id,user_id,user_id<=205,CASE WHEN user_id<=205 THEN 3 ELSE 1 END,last_post_at,1
             FROM learner_member_features WHERE verified;
         INSERT INTO learner_feature_removals(chat_id,user_id,episode,at)
             SELECT chat_id,user_id,episode,outcome_at FROM learner_member_features WHERE outcome='admin_kick';",
    )
    .unwrap();
    tx.execute(
        "INSERT INTO bans(chat_id,user_id,name,banned_at,by_id)
         SELECT chat_id,user_id,user_name,decided_at,?1 FROM sessions WHERE status='failed'",
        [ADMIN],
    )
    .unwrap();
    tx.commit().unwrap();
    (dir, f, conn)
}

async fn join(f: &Fixture, chat: i64, id: i64, name: &str, live: &str) {
    let mut account = user(id);
    account["first_name"] = json!(name);
    let mut current = account.clone();
    current["first_name"] = json!(live);
    f.api.member_overrides.lock().unwrap().insert(
        (chat, id),
        Ok(json!({"status":"restricted","user":current,"is_member":true,"until_date":0,"can_send_messages":false})),
    );
    f.dispatch(
        "chat_member",
        json!({
            "chat":group(chat),"from":account,"date":f.clock.unix_seconds(),
            "old_chat_member":{"status":"left","user":account},
            "new_chat_member":{"status":"member","user":account}
        }),
    )
    .await;
}

async fn assert_pending(f: &Fixture, chat: i64, id: i64) {
    assert!(f.db.ban_record(chat, id).await.unwrap().is_none());
    let session = f.db.active_session(chat, id).await.unwrap().unwrap();
    assert_eq!(session.status, "pending");
    assert!(session.prompt_message_id.is_some());
}

#[tokio::test]
async fn earlier_human_removals_ban_a_new_name_variant_without_a_review() {
    for mode in ["enforce", "confirmed"] {
        let (_dir, f, conn) = trained(mode, REMOVED).await;
        join(&f, CHAT, SENDER, VARIANT, VARIANT).await;
        assert_eq!(
            f.calls("banChatMember"),
            [json!({"chat_id":CHAT,"user_id":SENDER,"revoke_messages":true})],
            "{mode}"
        );
        let session = f.db.last_session(CHAT, SENDER).await.unwrap().unwrap();
        assert_eq!(session.status, "failed");
        assert_eq!(session.reason.as_deref(), Some("profile_name_pattern"));
        assert!(session.prompt_message_id.is_none());
        let automatic: bool = conn
            .query_row(
                "SELECT by_id IS NULL FROM bans WHERE chat_id=?1 AND user_id=?2",
                params![CHAT, SENDER],
                |row| row.get(0),
            )
            .unwrap();
        assert!(automatic);
        let notices = f.calls("sendMessage");
        let [notice] = notices.as_slice() else {
            panic!("expected only an automatic ban notice, got {notices:?}");
        };
        assert_eq!(notice["chat_id"], CARD_CHAT);
        let text = notice["text"].as_str().unwrap();
        assert!(
            text.contains("姓名") && text.contains(&format!("/unban {CHAT} {SENDER}")),
            "{text}"
        );
    }
}

#[tokio::test]
async fn a_gate_rejection_adds_the_fifth_vote_for_the_next_new_name() {
    let (_dir, f, _conn) = trained("enforce", &REMOVED[..4]).await;
    let fifth = 71;
    let next = 72;
    let name = "冬霧雲帆書院";
    join(&f, CHAT, fifth, name, name).await;
    assert!(f.calls("banChatMember").is_empty());
    assert_pending(&f, CHAT, fifth).await;
    let gate = f.db.active_session(CHAT, fifth).await.unwrap().unwrap();
    let reject = Fixture::callback_data(&f.card(), &format!("g:k:{}", gate.sid));
    f.clock.advance(Duration::from_secs(15));
    f.dispatch(
        "callback_query",
        callback(&reject, ADMIN, CHAT, gate.prompt_message_id.unwrap()),
    )
    .await;
    let rejected = f.db.get_session(&gate.sid).await.unwrap().unwrap();
    assert_eq!(rejected.status, "failed");
    assert_eq!(rejected.reason, Some(format!("admin:{ADMIN}")));
    assert!(f.db.ban_record(CHAT, fifth).await.unwrap().is_some());

    // The new join must follow the moderator decision, including at second precision.
    f.clock.advance(Duration::from_secs(1));
    join(&f, CHAT, next, VARIANT, VARIANT).await;
    let bans = f.calls("banChatMember");
    assert_eq!(bans.len(), 2);
    assert_eq!(bans[0]["user_id"], fifth);
    assert_eq!(bans[1]["user_id"], next);
    let blocked = f.db.last_session(CHAT, next).await.unwrap().unwrap();
    assert_eq!(blocked.reason.as_deref(), Some("profile_name_pattern"));
    assert!(blocked.prompt_message_id.is_none());
}

#[tokio::test]
async fn nonmatches_other_groups_shadow_mode_and_live_renames_keep_verification() {
    for (mode, chat, name, live) in [
        ("enforce", CHAT, "青松讀書會", "青松讀書會"),
        ("enforce", SECOND_SOURCE, VARIANT, VARIANT),
        ("shadow", CHAT, VARIANT, VARIANT),
        ("enforce", CHAT, VARIANT, "青松讀書會"),
    ] {
        let (_dir, f, _conn) = trained(mode, REMOVED).await;
        join(&f, chat, SENDER, name, live).await;
        assert!(f.calls("banChatMember").is_empty());
        assert_pending(&f, chat, SENDER).await;
    }
}

#[tokio::test]
async fn an_automatic_or_reversed_ban_cannot_supply_the_fifth_removal() {
    for change in [
        "UPDATE bans SET by_id=NULL WHERE user_id=101",
        "INSERT INTO learner_unbans(chat_id,user_id,epoch,updated_at)
         SELECT chat_id,user_id,banned_at+1,banned_at+1 FROM bans WHERE user_id=101",
    ] {
        let (_dir, f, conn) = trained("enforce", REMOVED).await;
        assert_eq!(conn.execute(change, []).unwrap(), 1);
        join(&f, CHAT, SENDER, VARIANT, VARIANT).await;
        assert!(f.calls("banChatMember").is_empty(), "{change}");
        assert_pending(&f, CHAT, SENDER).await;
    }
}

#[tokio::test]
async fn an_unban_after_the_initial_match_prevents_the_telegram_call() {
    let (_dir, f, conn) = trained("enforce", REMOVED).await;
    // Withdraw one vote exactly when the intent is reserved, after the live rights check.
    conn.execute_batch(
        "CREATE TRIGGER withdraw_vote AFTER INSERT ON sessions WHEN NEW.reason='profile_name_pattern'
         BEGIN
             INSERT INTO learner_unbans(chat_id,user_id,epoch,updated_at)
             SELECT chat_id,user_id,NEW.created_at,NEW.created_at FROM bans WHERE user_id=101;
         END;",
    )
    .unwrap();
    join(&f, CHAT, SENDER, VARIANT, VARIANT).await;
    let withdrawals: i64 = conn
        .query_row("SELECT count(*) FROM learner_unbans WHERE user_id=101", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(withdrawals, 1);
    assert!(f.calls("banChatMember").is_empty());
    assert_pending(&f, CHAT, SENDER).await;
}

#[tokio::test]
async fn a_trusted_member_with_the_same_fragment_vetoes_the_ban() {
    let (_dir, f, conn) = trained("enforce", REMOVED).await;
    conn.execute_batch(
        "UPDATE sessions SET user_name='紅葉雲帆書院' WHERE user_id=201;
         UPDATE members SET full_name='紅葉雲帆書院' WHERE user_id=201;",
    )
    .unwrap();
    join(&f, CHAT, SENDER, VARIANT, VARIANT).await;
    assert!(f.calls("banChatMember").is_empty());
    assert_pending(&f, CHAT, SENDER).await;
}

#[tokio::test]
async fn lost_restriction_rights_or_a_refused_ban_keep_the_gate() {
    for refused in [false, true] {
        let (_dir, f, _conn) = trained("enforce", REMOVED).await;
        if refused {
            f.api
                .wire
                .push_result("banChatMember", Err(TgError::new(403, "fixture")));
        } else {
            f.api.restrict_revoked.lock().unwrap().insert(BOT);
        }
        join(&f, CHAT, SENDER, VARIANT, VARIANT).await;
        assert_eq!(f.calls("banChatMember").len(), usize::from(refused));
        assert_pending(&f, CHAT, SENDER).await;
    }
}

#[tokio::test]
async fn a_native_direct_join_rechecks_a_service_prompt_but_respects_a_bound_holdout() {
    let id = 60;
    for (held, service_name) in [(false, VARIANT), (true, VARIANT), (false, "青松讀書會")] {
        let (_dir, f, conn) = trained("enforce", REMOVED).await;
        let mut account = user(id);
        account["first_name"] = json!(VARIANT);
        // The service path reads the live member before applying the verification mute.
        let mut live = account.clone();
        live["first_name"] = json!(service_name);
        f.api
            .member_overrides
            .lock()
            .unwrap()
            .insert((CHAT, id), Ok(json!({"status":"member","user":live})));
        f.dispatch(
            "message",
            json!({"chat":group(CHAT),"from":account,"date":NOW,"message_id":101,"new_chat_members":[account]}),
        )
        .await;
        assert!(f.calls("banChatMember").is_empty());
        assert_pending(&f, CHAT, id).await;
        let session = f.db.active_session(CHAT, id).await.unwrap().unwrap();
        assert_eq!(session.user_name, service_name);
        if held {
            let rule = join_rule_actions::seed_rule(&conn, "active", id);
            conn.execute(
                "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at,holdout_sid)
                 VALUES(?1,?2,?3,'holdout',?4,?4,?5)",
                params![rule, CHAT, id, NOW, session.sid],
            )
            .unwrap();
        }
        join(&f, CHAT, id, VARIANT, VARIANT).await;
        join(&f, CHAT, id, VARIANT, VARIANT).await;
        if held || service_name != VARIANT {
            assert!(f.calls("banChatMember").is_empty());
            assert_pending(&f, CHAT, id).await;
            assert_eq!(f.db.active_session(CHAT, id).await.unwrap().unwrap().sid, session.sid);
        } else {
            assert_eq!(f.calls("banChatMember").len(), 1);
            assert!(f.db.active_session(CHAT, id).await.unwrap().is_none());
            assert!(f.db.ban_record(CHAT, id).await.unwrap().is_some());
        }
    }
}

#[tokio::test]
async fn paused_learning_keeps_the_gate_even_for_a_supported_fragment() {
    let (_dir, f, conn) = trained("enforce", REMOVED).await;
    assert_eq!(
        conn.execute("UPDATE learner_state SET paused=1 WHERE id=1", [])
            .unwrap(),
        1
    );
    join(&f, CHAT, SENDER, VARIANT, VARIANT).await;
    assert!(f.calls("banChatMember").is_empty());
    assert_pending(&f, CHAT, SENDER).await;
}

#[tokio::test]
async fn a_shared_shape_needs_a_complete_join_profile_even_with_no_photos() {
    // Ten distinct short word pairs on three days, with no common long word or avatar.
    let names = [
        "Aldem Nivor",
        "Belum Serin",
        "Cavor Mendo",
        "Demra Hovel",
        "Elnor Kavon",
        "Firan Rolan",
        "Guvan Picor",
        "Havin Torel",
        "Ilven Daron",
        "Jorin Welar",
    ];
    let entrant = "Velis Coram";
    for (complete, comparable) in [(true, true), (false, true), (true, false)] {
        let (_dir, mut f, conn) = trained("enforce", &names).await;
        if comparable {
            // All other controls have digits. This pair has the same script and word
            // count as the entrant, but shorter words and the same complete profile.
            conn.execute_batch(
                "UPDATE sessions SET user_name='Ari Von' WHERE user_id=201;
                 UPDATE members SET full_name='Ari Von' WHERE user_id=201;
                 UPDATE learner_member_features SET join_name_kind='words' WHERE user_id=201;",
            )
            .unwrap();
        }
        let (bot, worker) = f.bot.clone().launch_profile_worker_for_lab();
        f.bot = bot;
        let worker = worker.unwrap();
        f.api.chat_overrides.lock().unwrap().insert(
            SENDER,
            json!({"id":SENDER,"type":"private","first_name":entrant,"bio":""}),
        );
        if !complete {
            f.api
                .wire
                .push_result("getUserProfilePhotos", Err(TgError::new(403, "fixture")));
        }
        join(&f, CHAT, SENDER, entrant, entrant).await;
        worker.abort();
        assert!(
            f.calls("getUserProfilePhotos")
                .iter()
                .any(|body| body["user_id"] == SENDER)
        );
        if complete {
            let observed: bool = conn
                .query_row(
                    "SELECT join_photo_bucket='0' AND join_bio_flags=0 AND join_has_username=0
                    AND join_profile_fetched_at IS NOT NULL FROM learner_member_features
                 WHERE chat_id=?1 AND user_id=?2",
                    params![CHAT, SENDER],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(observed);
        }
        if complete && comparable {
            assert_eq!(f.calls("banChatMember").len(), 1);
            let session = f.db.last_session(CHAT, SENDER).await.unwrap().unwrap();
            assert_eq!(session.reason.as_deref(), Some("profile_name_pattern"));
        } else {
            assert!(f.calls("banChatMember").is_empty());
            assert_pending(&f, CHAT, SENDER).await;
        }
    }
}
