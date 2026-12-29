use super::*;

const CHAT: i64 = -100111;
const NOW: i64 = 4_000_000;
const AVATAR: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn settings() -> Arc<Settings> {
    Arc::new(
        Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("MODERATION_MODE", "confirmed"),
            ("ADMIN_CHAT_ID", "-1001234567891"),
            ("LEARNER_MODE", "on"),
        ])
        .unwrap(),
    )
}

async fn run(db: &Db, sql: &'static str) {
    db.call(move |conn| conn.execute_batch(sql)).await.unwrap();
}

async fn fixture() -> Db {
    let db = Db::open(":memory:").await.unwrap();
    db.feature_key(CHAT, NOW, [3; 32]).await.unwrap();
    db.call(|conn| {
        conn.execute(
            "WITH RECURSIVE users(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM users WHERE id<15)
             INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,join_profile_fetched_at,
                 is_admin,join_photo_bucket,join_avatar_hmac,updated_at,expires_at)
             SELECT ?1,id,1,?2-100000,?2-100000,?2-99999,0,'1',?3,?2-200,?2+1000 FROM users",
            params![CHAT,NOW,AVATAR],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    run(&db, r#"
        UPDATE learner_member_features SET outcome='admin_kick',outcome_at=updated_at,actioned_at=updated_at,
            frozen_at=updated_at WHERE user_id<=4;
        INSERT INTO bans(chat_id,user_id,banned_at,by_id)
            SELECT chat_id,user_id,updated_at,81 FROM learner_member_features WHERE user_id=1;
        INSERT INTO join_rule_native_bans(chat_id,user_id,actor_id,banned_at)
            SELECT chat_id,user_id,NULL,updated_at FROM learner_member_features WHERE user_id=1;
        UPDATE learner_member_features SET left_at=updated_at,leave_kind='left',leave_detail='removed' WHERE user_id=2;
        UPDATE learner_member_features SET outcome='admin_ban',left_at=updated_at,leave_kind='kicked',
            leave_detail='admin_ban',native_actor_is_bot=0 WHERE user_id=3;
        UPDATE learner_member_features SET left_at=updated_at,leave_kind='kicked',leave_detail='bot_ban' WHERE user_id=4;
        INSERT INTO learner_feature_removals SELECT chat_id,user_id,episode,outcome_at
            FROM learner_member_features WHERE user_id<=4;
        INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
            SELECT 'test'||user_id,'direct',chat_id,user_id,'passed',joined_at,joined_at+60,joined_at+30,
                CASE WHEN user_id IN (5,6) THEN 'admin:81' WHEN user_id=7 THEN 'admin_ui:81' ELSE 'cap_ok' END
            FROM learner_member_features WHERE user_id BETWEEN 5 AND 9;
        UPDATE sessions SET native_holdout_release='{"human":1}' WHERE user_id=7;
        UPDATE sessions SET flags='["flag"]' WHERE user_id=9;
        INSERT INTO permission_actions(chat_id,user_id,kind,payload,due_at,created_at,status)
            SELECT chat_id,user_id,'lift',json_object('sid',sid,'admin',json_object('id',81)),decided_at,decided_at,
                CASE WHEN user_id=5 THEN 'succeeded' ELSE 'failed' END FROM sessions WHERE user_id IN (5,6);
        INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at)
            SELECT chat_id,user_id,3,updated_at FROM learner_member_features WHERE user_id IN (10,11);
        UPDATE learner_member_features SET joined_at=NULL,direct_gate_at=NULL,join_profile_fetched_at=NULL,
            join_photo_bucket=NULL,join_avatar_hmac=NULL,is_admin=NULL,first_post_at=updated_at-5,profile_fetched_at=updated_at,
            profile_fetch_kind='first_post',photo_bucket='1',avatar_hmac='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
            join_control_profile='{"photo_bucket":"1"}' WHERE user_id=11;
        INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at,decided_by,decided_at)
            SELECT chat_id,user_id,100,1,0,'[]','review','legit',joined_at+10,81,updated_at
            FROM learner_member_features WHERE user_id=12;
        UPDATE learner_member_features SET actioned_at=updated_at,flagged_at=joined_at+10 WHERE user_id=12;
        INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
            SELECT 'expired','direct',chat_id,user_id,'expired',joined_at,joined_at+60,joined_at+60,'timeout'
            FROM learner_member_features WHERE user_id=13;
        INSERT INTO learner_unbans(chat_id,user_id,epoch,updated_at)
            SELECT chat_id,user_id,updated_at,updated_at FROM learner_member_features WHERE user_id=14;
    "#).await;
    db
}

async fn history(db: &Db) -> Vec<i64> {
    db.avatar_history(settings(), NOW, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.user)
        .collect()
}

fn subject(user: i64) -> Subject {
    Subject {
        chat: CHAT,
        user,
        episode: 1,
        avatar: AVATAR.to_owned(),
    }
}

async fn sample_controls(db: &Db) {
    db.call(|conn| {
        conn.execute(
            "INSERT INTO learner_control_profiles(chat_id,user_id,episode,observed_at,photo_bucket,avatar_hmac,
                style,model_sha256,has_username,is_premium,name_kind,name_script,name_styled,bio_flags,pchat_flags,
                bio_has_confirmed_destination)
             SELECT chat_id,user_id,episode,?1-age,'1','bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
                CASE WHEN age=10 THEN 'anime' ELSE 'real' END,?2,0,0,'other','latin_only',0,0,0,0
             FROM learner_member_features CROSS JOIN (SELECT 20 AS age UNION ALL SELECT 10)
             WHERE user_id IN (1,5,8,10,15)",
            params![NOW, MODEL_SHA256],
        )?;
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn followups_only_replace_regular_votes_and_recheck_current_eligibility() {
    let db = fixture().await;
    sample_controls(&db).await;
    assert_eq!(db.avatar_style_chats(NOW).await.unwrap(), [CHAT]);
    for user in [1, 5, 8, 10] {
        assert!(db.save_avatar_style(subject(user), Style::Real, NOW).await.unwrap());
    }
    let mut votes = db.avatar_votes(CHAT, NOW).await.unwrap();
    votes.sort_by_key(|v| v.user);
    assert_eq!(
        votes.iter().map(|v| (v.user, v.label, v.style)).collect::<Vec<_>>(),
        [
            (1, Label::Removed, Style::Real),
            (5, Label::Released, Style::Real),
            (8, Label::Regular, Style::Anime),
            (10, Label::Regular, Style::Anime),
        ]
    );
    assert!(db.avatar_votes(-100222, NOW).await.unwrap().is_empty());
    run(
        &db,
        "UPDATE permission_actions SET status='cancelled' WHERE user_id=5;
              INSERT INTO learner_unbans VALUES(-100111,1,4000000,4000000);
              INSERT INTO member_joins VALUES(-100111,8,4000000);
              UPDATE learner_member_features SET is_admin=1 WHERE user_id=10;",
    )
    .await;
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
}

#[tokio::test]
async fn sparse_votes_keep_unsampled_episodes_and_archived_session_risk() {
    let db = fixture().await;
    run(
        &db,
        "WITH RECURSIVE users(id) AS (VALUES(16) UNION ALL SELECT id+1 FROM users WHERE id<2215)
         INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,join_profile_fetched_at,
            is_admin,join_photo_bucket,join_avatar_hmac,updated_at,expires_at)
         SELECT -100111,id,1,3900000,3900000,3900001,0,'1','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',3999800,4001000 FROM users;
         INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
         SELECT 'pass'||user_id,'direct',chat_id,user_id,'passed',joined_at,joined_at+60,joined_at+30,'cap_ok'
         FROM learner_member_features WHERE user_id>=16;",
    )
    .await;
    assert!(db.save_avatar_style(subject(2215), Style::Real, NOW).await.unwrap());
    assert_eq!(db.avatar_votes(CHAT, NOW).await.unwrap().len(), 1);
    sample_controls(&db).await;
    let mut users: Vec<_> = db
        .avatar_votes(CHAT, NOW)
        .await
        .unwrap()
        .into_iter()
        .map(|v| v.user)
        .collect();
    users.sort_unstable();
    assert_eq!(users, [8, 10, 2215]);
    run(
        &db,
        "INSERT INTO learner_passer_history(chat_id,user_id,created_at,decided_at,has_session_risk)
         VALUES(-100111,8,3900000,3900031,1),(-100111,2215,3900000,3900031,1);
         INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,updated_at,expires_at)
         VALUES(-100111,10,2,3999991,3999991,4001000);",
    )
    .await;
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
}

#[tokio::test]
async fn one_clean_post_can_supply_a_current_control_without_historical_photo_or_pass() {
    let db = fixture().await;
    sample_controls(&db).await;
    run(
        &db,
        "DELETE FROM learner_control_profiles WHERE user_id<>15;
         UPDATE learner_member_features SET joined_at=NULL,direct_gate_at=NULL,join_profile_fetched_at=NULL,
            join_photo_bucket=NULL,join_avatar_hmac=NULL,first_post_at=3999000 WHERE user_id=15;
         INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at) VALUES(-100111,15,1,3999000);",
    )
    .await;
    let votes = db.avatar_votes(CHAT, NOW).await.unwrap();
    assert_eq!(votes.len(), 1);
    assert_eq!(
        (votes[0].user, votes[0].label, votes[0].style),
        (15, Label::Regular, Style::Anime)
    );
    assert!(!history(&db).await.contains(&15));
    assert_eq!(db.avatar_style(CHAT, 15, AVATAR, NOW).await.unwrap(), None);
    run(&db, "UPDATE member_meta SET clean_msgs=0 WHERE user_id=15").await;
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
    assert!(db.avatar_style_chats(NOW + RETENTION).await.unwrap().is_empty());
}

#[tokio::test]
async fn missing_uncertain_and_superseded_controls_do_not_revive_an_old_avatar() {
    let db = fixture().await;
    sample_controls(&db).await;
    for user in [8, 10] {
        assert!(db.save_avatar_style(subject(user), Style::Real, NOW).await.unwrap());
    }
    run(
        &db,
        "UPDATE learner_control_profiles SET style=NULL,model_sha256=NULL WHERE user_id=8 AND observed_at=3999990;
              UPDATE learner_control_profiles SET photo_bucket='0',avatar_hmac=NULL,style=NULL,model_sha256=NULL
                WHERE user_id=10 AND observed_at=3999990;",
    )
    .await;
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
    let pending = history(&db).await;
    assert!(!pending.contains(&8) && !pending.contains(&10));
    run(
        &db,
        "UPDATE learner_control_profiles SET style='anime',model_sha256=lower(hex(zeroblob(32)))
          WHERE user_id=8 AND observed_at=3999990;",
    )
    .await;
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());

    let db = fixture().await;
    sample_controls(&db).await;
    run(
        &db,
        "UPDATE learner_member_features SET profile_fetched_at=4000000,photo_bucket='0' WHERE user_id=10;
              UPDATE learner_member_features SET reversed_at=4000000 WHERE user_id=8;",
    )
    .await;
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
}

#[tokio::test]
async fn history_prioritizes_controls_and_only_human_labels_or_eligible_controls_vote() {
    let db = fixture().await;
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
    assert_eq!(history(&db).await, [5, 7, 12, 8, 10, 11, 1, 2, 3]);
    assert_eq!(db.avatar_history(settings(), NOW, 1).await.unwrap()[0].user, 5);
    let mut disabled = settings();
    Arc::make_mut(&mut disabled).learner_profile_signals = false;
    assert!(db.avatar_history(disabled, NOW, 10).await.unwrap().is_empty());
    for user in 1..=15 {
        assert!(db.save_avatar_style(subject(user), Style::Real, NOW).await.unwrap());
    }
    assert!(history(&db).await.is_empty());
    let mut votes = db.avatar_votes(CHAT, NOW).await.unwrap();
    votes.sort_by_key(|v| v.user);
    assert_eq!(votes.len(), 9);
    for v in votes {
        assert_eq!(v.style, Style::Real);
        assert_eq!(
            v.label,
            match v.user {
                1..=3 => Label::Removed,
                5 | 7 | 12 => Label::Released,
                8 | 10 | 11 => Label::Regular,
                _ => panic!("unexpected vote"),
            }
        );
    }
    assert!(db.avatar_votes(-100222, NOW).await.unwrap().is_empty());
    assert_eq!(db.avatar_style_chats(NOW).await.unwrap(), [CHAT]);
}

#[tokio::test]
async fn cached_classifications_never_pin_a_retracted_or_contradicted_label() {
    let db = fixture().await;
    for s in db.avatar_history(settings(), NOW, 100).await.unwrap() {
        assert!(db.save_avatar_style(s, Style::Anime, NOW).await.unwrap());
    }
    run(
        &db,
        "INSERT INTO learner_unbans VALUES(-100111,1,4000000,4000000);
        UPDATE learner_member_features SET reversed_at=updated_at WHERE user_id=2;
        UPDATE learner_member_features SET native_actor_is_bot=1 WHERE user_id=3;
        UPDATE permission_actions SET status='cancelled' WHERE user_id=5;
        UPDATE sessions SET native_holdout_release=NULL WHERE user_id=7;
        INSERT INTO member_joins VALUES(-100111,8,4000000);
        UPDATE learner_member_features SET is_admin=1 WHERE user_id=10;
        UPDATE learner_member_features SET join_control_profile='{}' WHERE user_id=11;
        UPDATE cases SET state='undone' WHERE user_id=12;",
    )
    .await;
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
    assert!(history(&db).await.is_empty());
    run(
        &db,
        "DELETE FROM learner_unbans;
        UPDATE learner_member_features SET native_actor_is_bot=0,reversed_at=NULL WHERE user_id<=3;
        UPDATE learner_feature_removals SET at=at+1 WHERE user_id=1;
        INSERT INTO learner_feature_reversals VALUES(-100111,2,4000000,0);
        INSERT INTO member_meta(chat_id,user_id,approved) VALUES(-100111,3,1);",
    )
    .await;
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
}

#[tokio::test]
async fn only_current_complete_photos_and_matching_episodes_can_be_cached() {
    let db = fixture().await;
    assert_eq!(db.avatar_digest(-100222, "photo").await.unwrap(), None);
    db.feature_key(-100222, NOW, [4; 32]).await.unwrap();
    assert_ne!(
        db.avatar_digest(CHAT, "photo").await.unwrap(),
        db.avatar_digest(-100222, "photo").await.unwrap()
    );
    assert_eq!(
        db.join_avatar_digest(CHAT, 5, NOW - 100000, NOW)
            .await
            .unwrap()
            .as_deref(),
        Some(AVATAR)
    );
    assert_eq!(db.join_avatar_digest(CHAT, 5, NOW - 100001, NOW).await.unwrap(), None);
    assert!(db.save_avatar_style(subject(1), Style::Anime, NOW).await.unwrap());
    assert_eq!(db.avatar_style(CHAT, 1, AVATAR, NOW).await.unwrap(), Some(Style::Anime));
    assert_eq!(db.avatar_style(-100222, 1, AVATAR, NOW).await.unwrap(), None);
    run(
        &db,
        r#"UPDATE learner_member_features SET avatar_hmac='bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
        profile_fetch_kind='outcome',profile_fetched_at=outcome_at+1,photo_bucket='1',
        join_control_profile='{"photo_bucket":"1"}' WHERE user_id=1;
        INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,updated_at,expires_at)
            VALUES(-100111,2,2,3999999,3999999,4001000);
        UPDATE learner_member_features SET join_profile_fetched_at=joined_at+181 WHERE user_id=3;
        UPDATE learner_member_features SET join_profile_fetched_at=NULL WHERE user_id=5;"#,
    )
    .await;
    assert_eq!(db.avatar_style(CHAT, 1, AVATAR, NOW).await.unwrap(), None);
    for user in [1, 2, 3, 5] {
        assert!(!db.save_avatar_style(subject(user), Style::Real, NOW).await.unwrap());
    }
    let fresh = db
        .avatar_history(settings(), NOW, 100)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.user == 1)
        .unwrap();
    assert_eq!(fresh.avatar, "b".repeat(32));
    assert!(db.save_avatar_style(fresh, Style::Real, NOW).await.unwrap());
    run(&db, "UPDATE learner_avatar_styles SET model_sha256='older'").await;
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
    assert!(history(&db).await.contains(&1));
    run(&db, "UPDATE learner_member_features SET expires_at=9999999").await;
    db.prune_member_features(NOW + RETENTION).await.unwrap();
    let rows = db
        .call(|c| c.query_row("SELECT count(*) FROM learner_avatar_styles", [], |r| r.get::<_, i64>(0)))
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn later_first_post_cannot_transfer_a_release_to_a_different_photo() {
    let db = fixture().await;
    assert!(db.save_avatar_style(subject(5), Style::Anime, NOW).await.unwrap());
    run(
        &db,
        r#"UPDATE learner_member_features SET first_post_at=updated_at,
        profile_fetch_kind='first_post',profile_fetched_at=updated_at+1,photo_bucket='1',
        avatar_hmac='bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',join_control_profile='{"photo_bucket":"1"}'
        WHERE user_id IN (5,7,12);"#,
    )
    .await;
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
    assert_eq!(history(&db).await, [8, 10, 11, 1, 2, 3]);
    for user in [5, 7, 12] {
        let mut latest = subject(user);
        latest.avatar = "b".repeat(32);
        assert!(db.save_avatar_style(latest, Style::Real, NOW).await.unwrap());
    }
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
    // An identical re-observation has the original timing proof.
    run(
        &db,
        "UPDATE learner_member_features SET avatar_hmac=join_avatar_hmac WHERE user_id=5",
    )
    .await;
    assert!(history(&db).await.contains(&5));
    assert!(db.save_avatar_style(subject(5), Style::Anime, NOW).await.unwrap());
    let votes = db.avatar_votes(CHAT, NOW).await.unwrap();
    assert_eq!(votes.len(), 1);
    assert_eq!((votes[0].user, votes[0].label), (5, Label::Released));
}

#[tokio::test]
async fn only_a_successful_human_sweep_can_supply_a_timed_kick() {
    let db = fixture().await;
    run(
        &db,
        "INSERT INTO member_sweeps(source_chat_id,actor_id,card_chat_id,card_message_id,created_at,expires_at)
        VALUES(-100111,81,-100222,1,3999700,3999799);
        INSERT INTO member_sweep_entries(sweep_id,position,user_id,name,joined_at,generation,score,reasons,
            attempted,action,result,kicked_at)
        SELECT 1,0,user_id,'alice',joined_at,1,1,1,1,'kick','succeeded',outcome_at
        FROM learner_member_features WHERE user_id=4;",
    )
    .await;
    assert!(history(&db).await.contains(&4));
    assert!(db.save_avatar_style(subject(4), Style::Anime, NOW).await.unwrap());
    assert_eq!(db.avatar_votes(CHAT, NOW).await.unwrap().len(), 1);
    for update in [
        "UPDATE member_sweep_entries SET kicked_at=kicked_at+1",
        "UPDATE member_sweep_entries SET kicked_at=3999800,result='uncertain'",
        "UPDATE member_sweep_entries SET result='succeeded',kicked_at=NULL",
    ] {
        run(&db, update).await;
        assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
    }
    run(
        &db,
        "UPDATE learner_member_features SET leave_detail='gate_temp_ban' WHERE user_id=4",
    )
    .await;
    assert_eq!(db.avatar_votes(CHAT, NOW).await.unwrap().len(), 1);
    run(
        &db,
        "INSERT INTO message_probes(chat_id,user_id,message_id,date,created_at,due_at,state,claimed_at)
        VALUES(-100111,4,1,3999600,3999600,3999690,'kick_claimed',3999800);",
    )
    .await;
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
    run(
        &db,
        "DELETE FROM message_probes;
        INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
        VALUES('timeout','direct',-100111,4,'expired',3999700,3999800,3999800,'timeout');",
    )
    .await;
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
}
