use super::*;
use crate::learner_features::{Bio, Identity};
use crate::tg::types::User;
use serde_json::json;

const CHAT: i64 = -100111;
const NOW: i64 = 40 * DAY + 600;

fn settings() -> Arc<Settings> {
    Arc::new(
        Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("MODERATION_MODE", "confirmed"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("LEARNER_MODE", "on"),
        ])
        .unwrap(),
    )
}

fn request(user: i64, at: i64) -> Request {
    Request {
        chat: CHAT,
        user,
        episode: 1,
        kind: LookupKind::Control(at.div_euclid(DAY)),
    }
}

fn profile() -> Profile {
    Profile {
        identity: Some(Identity::from(&User::from_raw(
            json!({"id":42,"is_bot":false,"first_name":"Alice 🦉"}),
        ))),
        photo_bucket: Some("1"),
        avatar: Some("ab".repeat(16)),
        status_rule: Some(0),
        bio: Some(Bio { flags: 0, hmac: None }),
        confirmed: Some(false),
        channel_flags: Some(0),
        complete: true,
        ..Profile::default()
    }
}

async fn seed(db: &Db) {
    db.call(|conn| {
        conn.execute(
            "WITH ids(x) AS (VALUES(1),(2),(3),(4),(5),(6),(7))
             INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,
                 verified,first_post_at,profile_fetched_at,profile_fetch_kind,updated_at,expires_at)
             SELECT ?1,x,1,?2-4*?3,?2-4*?3,0,x IN (1,3,5,7),
                CASE WHEN x<>3 THEN ?2-2*?3 END,?2-?3,'first_post',?2-?3,?2+40*?3 FROM ids",
            [CHAT, NOW, DAY],
        )?;
        conn.execute_batch(
            "INSERT INTO learner_passer_history
               SELECT chat_id,user_id,joined_at-(user_id=7),joined_at+60,user_id=5
               FROM learner_member_features WHERE user_id IN (1,3,5,7);
             INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at)
               SELECT chat_id,user_id,CASE WHEN user_id=4 THEN 1 ELSE 3 END,updated_at
               FROM learner_member_features WHERE user_id IN (2,4,5,6);
             UPDATE learner_member_features SET flagged_at=updated_at WHERE user_id=6;",
        )?;
        let key = ensure_chat_key(conn, CHAT, NOW)?;
        conn.execute(
            "INSERT INTO learner_profile_lookups VALUES(?1,?2,'first_post'),(?3,?2,'sample'),(?4,?2,'name_control')",
            params![
                hashed(&key, b"profile-member", "1"),
                NOW - DAY,
                hashed(&key, b"profile-member", "2"),
                control_key(&key, 4)
            ],
        )?;
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn contemporaneous_credits_and_mature_passes_are_distinct_and_rechecked() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db).await;
    let found = db.control_candidates(settings(), NOW, 12, true).await.unwrap();
    assert_eq!(found.len(), 4);
    assert!(found[..3].contains(&request(3, NOW)) && found[..3].contains(&request(4, NOW)));
    assert!(found.contains(&request(1, NOW)) && found.contains(&request(2, NOW)));
    db.call(|conn| {
        let rows = conn
            .prepare(&format!(
                "SELECT user_id,trusted,mature,baseline,active_clean FROM ({}) ORDER BY user_id",
                eligible_sql()
            ))?
            .query_map([NOW - RETENTION, NOW, CHAT], |r| {
                Ok([r.get::<_, i64>(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?])
            })?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(
            rows,
            [[1, 0, 1, 1, 0], [2, 1, 0, 0, 1], [3, 0, 1, 0, 0], [4, 0, 0, 0, 1]]
        );
        Ok(())
    })
    .await
    .unwrap();
    let first = request(1, NOW);
    assert!(db.claim_control(first, NOW, 2).await.unwrap());
    db.call(|conn| {
        conn.execute_batch(
            "UPDATE learner_passer_history SET has_session_risk=1 WHERE user_id=1;
        UPDATE learner_member_features SET left_at=updated_at WHERE user_id=2",
        )
    })
    .await
    .unwrap();
    assert!(
        !db.save_control(first, NOW, NOW + 1, profile(), Some(Style::Real))
            .await
            .unwrap()
    );
    assert!(!db.claim_control(request(2, NOW), NOW, 2).await.unwrap());
    let mut shadow = settings();
    Arc::make_mut(&mut shadow).moderation_mode = crate::config::ModerationMode::Shadow;
    assert!(db.control_candidates(shadow, NOW, 12, true).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_earlier_timeout_does_not_disqualify_a_later_clean_pass() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db).await;
    db.call(|conn| {
        conn.execute_batch(
            "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
             SELECT 'earlier','direct',chat_id,user_id,'expired',joined_at-600,joined_at-300,joined_at-300,'timeout'
             FROM learner_member_features WHERE user_id=1;",
        )?;
        assert!(needed(conn, request(1, NOW), NOW)?);
        conn.execute(
            "INSERT INTO session_meta(sid,account_flag) VALUES('earlier','risk')",
            [],
        )?;
        assert!(!needed(conn, request(1, NOW), NOW)?);
        conn.execute("DELETE FROM session_meta WHERE sid='earlier'", [])?;
        conn.execute("UPDATE sessions SET decided_at=decided_at+300 WHERE sid='earlier'", [])?;
        assert!(!needed(conn, request(1, NOW), NOW)?);
        conn.execute_batch(
            "DELETE FROM sessions WHERE sid='earlier';
             INSERT INTO gate_raids(id,chat_id,started_at,trigger)
                 SELECT 1,chat_id,joined_at-300,'minute' FROM learner_member_features WHERE user_id=1;
             INSERT INTO gate_raid_joiners(raid_id,chat_id,user_id,at)
                 SELECT 1,chat_id,user_id,joined_at-30 FROM learner_member_features WHERE user_id=1;",
        )?;
        assert!(needed(conn, request(1, NOW), NOW)?);
        conn.execute("UPDATE gate_raid_joiners SET at=at+30 WHERE user_id=1", [])?;
        assert!(!needed(conn, request(1, NOW), NOW)?);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_trusted_sample_cannot_fill_a_missing_passer_status_on_its_own() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db).await;
    db.call(|conn| {
        conn.execute_batch(
            "INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at)
                 SELECT chat_id,user_id,3,updated_at FROM learner_member_features WHERE user_id=1;
             UPDATE learner_member_features SET profile_fetch_kind='sample',profile_sampled_at=profile_fetched_at,
                 photo_bucket='0',join_control_profile=json_object('identity_at',profile_fetched_at,
                     'status_rule',0,'name_emoji_hmac','','photo_bucket','0','bio_flags',0,'pchat_flags',0,
                     'bio_has_confirmed_destination',0,'has_username',1)
                 WHERE user_id IN (1,2);",
        )?;
        assert!(needed(conn, request(1, NOW), NOW)?);
        assert!(!needed(conn, request(2, NOW), NOW)?);
        Ok(())
    })
    .await
    .unwrap();
    let req = request(1, NOW);
    assert!(db.claim_control(req, NOW, 2).await.unwrap());
    assert!(
        db.save_control(req, NOW, NOW + 1, profile(), Some(Style::Real))
            .await
            .unwrap()
    );
    let inputs = db.join_rule_inputs(settings(), NOW - 14 * DAY, NOW + 2).await.unwrap();
    let progress = crate::join_rules::emoji_progress(&inputs.episodes, CHAT);
    let status = progress[1].unwrap();
    assert_eq!((status.trusted, status.mature, status.baseline), (2, 1, 0));
}

#[tokio::test]
async fn claims_survive_restart_share_budget_and_preserve_independent_observations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controls.db");
    let db = Db::open(&path).await.unwrap();
    seed(&db).await;
    let complete = request(1, NOW);
    let partial = request(2, NOW);
    let failed = request(4, NOW);
    assert!(db.claim_control(complete, NOW, 1).await.unwrap());
    assert!(!db.claim_control(partial, NOW, 1).await.unwrap());
    db.release_control(complete, NOW).await.unwrap();
    assert!(db.claim_control(complete, NOW, 1).await.unwrap());
    assert!(
        db.save_control(complete, NOW, NOW + 1, profile(), Some(Style::Anime))
            .await
            .unwrap()
    );
    db.release_control(complete, NOW).await.unwrap();
    assert!(!db.claim_control(partial, NOW + 2, 1).await.unwrap());
    assert!(db.claim_control(partial, NOW + 2, 3).await.unwrap());
    assert!(
        db.save_control(partial, NOW + 2, NOW + 3, profile(), None)
            .await
            .unwrap()
    );
    assert!(db.claim_control(failed, NOW + 4, 3).await.unwrap());
    db.close().await.unwrap();
    let db = Db::open(&path).await.unwrap();
    for (user, days, allowed) in [(1, 8, false), (2, 6, false), (2, 8, true), (4, 2, false), (4, 4, true)] {
        let at = NOW + days * DAY;
        assert_eq!(db.claim_control(request(user, at), at, 3).await.unwrap(), allowed);
    }
    db.call(|conn| {
        let stored: i64 = conn.query_row(
            "SELECT count(*) FROM learner_control_profiles p JOIN learner_member_features f USING(chat_id,user_id,episode)
             WHERE p.user_id=1 AND p.style='anime' AND p.model_sha256=? AND length(p.name_emoji_hmac)=32
               AND f.profile_sampled_at IS NULL AND f.join_status_rule IS NULL AND f.profile_fetch_kind='first_post'",
            [MODEL_SHA256], |r| r.get(0))?;
        assert_eq!(stored, 1);
        Ok(())
    }).await.unwrap();
}

#[tokio::test]
async fn a_single_control_claim_can_fill_both_tables_once() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db).await;
    db.call(|conn| {
        conn.execute(
            "WITH ids(id) AS (VALUES(11),(12),(13),(14),(15)),
             joins(id,at) AS (SELECT id,?2-?3*(3+(id=15)) FROM ids)
             INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,
                 join_profile_fetched_at,join_name_kind,join_has_username,join_photo_bucket,join_bio_flags,
                 outcome,outcome_at,actioned_at,expires_at,updated_at)
             SELECT ?1,id,1,at,at,0,at+5,'words',0,'1',1,'admin_kick',at+60,at+60,?2+?3,at+60 FROM joins",
            [CHAT, NOW, DAY],
        )?;
        conn.execute_batch(
            "INSERT INTO learner_feature_removals SELECT chat_id,user_id,episode,outcome_at
                 FROM learner_member_features WHERE user_id>=11;
             INSERT INTO bans(chat_id,user_id,banned_at,by_id)
                 SELECT chat_id,user_id,outcome_at,99 FROM learner_member_features WHERE user_id>=11;
             INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at)
                 SELECT chat_id,user_id,1,updated_at FROM learner_member_features WHERE user_id=1;",
        )
    })
    .await
    .unwrap();
    let control = request(1, NOW);
    let (a, b) = tokio::join!(db.claim_control(control, NOW, 2), db.claim_control(control, NOW, 2));
    assert_ne!(a.unwrap(), b.unwrap());
    assert!(!db.claim_control(control, NOW + 1, 2).await.unwrap());
    assert!(db.save_control(control, NOW, NOW + 1, profile(), None).await.unwrap());
    assert!(!db.save_control(control, NOW, NOW + 2, profile(), None).await.unwrap());
    db.call(|conn| {
        let counts: (i64, i64, i64) = conn.query_row(
            "SELECT (SELECT count(*) FROM learner_control_profiles WHERE user_id=1),
                    (SELECT count(*) FROM learner_name_controls WHERE user_id=1),
                    (SELECT count(*) FROM learner_profile_lookups WHERE kind='control')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(counts, (1, 1, 1));
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_busy_verified_cohort_leaves_slots_for_quiet_passers_and_active_members() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db).await;
    db.call(|conn| {
        conn.execute(
            "WITH RECURSIVE ids(id) AS (VALUES(100) UNION ALL SELECT id+1 FROM ids WHERE id<2099)
             INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,
                 verified,first_post_at,updated_at,expires_at)
             SELECT ?1,id,1,?2-4*?3,?2-4*?3,0,1,?2-2*?3,?2-?3,?2+40*?3 FROM ids",
            [CHAT, NOW, DAY],
        )?;
        conn.execute_batch(
            "INSERT INTO learner_passer_history SELECT chat_id,user_id,joined_at,joined_at+60,0
             FROM learner_member_features WHERE user_id>=100;",
        )?;
        assert!(needed(conn, request(3, NOW), NOW)?);
        Ok(())
    })
    .await
    .unwrap();
    let found = db.control_candidates(settings(), NOW, 3, true).await.unwrap();
    assert_eq!(found.len(), 3);
    assert!(found.contains(&request(3, NOW)) && found.contains(&request(4, NOW)));
    db.call(|conn| {
        conn.execute_batch(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,updated_at,expires_at)
             SELECT chat_id,user_id,2,joined_at+100,updated_at,expires_at FROM learner_member_features WHERE user_id=3;",
        )?;
        assert!(!needed(conn,request(3,NOW),NOW)?);
        Ok(())
    }).await.unwrap();
}

#[tokio::test]
async fn a_known_digest_needs_no_style_retry_without_a_model_but_missing_fields_do() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db).await;
    for user in 1..=3 {
        let control = request(user, NOW);
        assert!(db.claim_control(control, NOW, 3).await.unwrap());
        let mut observation = profile();
        if user == 1 {
            observation.status_rule = None;
        } else if user == 3 {
            observation.avatar = None;
        }
        assert!(db.save_control(control, NOW, NOW + 1, observation, None).await.unwrap());
    }
    let at = NOW + 8 * DAY;
    let without = db.control_candidates(settings(), at, 12, false).await.unwrap();
    assert_eq!(without.len(), 3);
    assert_eq!(without[0], request(4, at));
    assert!(without.contains(&request(1, at)) && without.contains(&request(3, at)));
    let with = db.control_candidates(settings(), at, 12, true).await.unwrap();
    assert_eq!(with.len(), 4);
    assert_eq!(with[0], request(4, at));
    assert!(with.contains(&request(2, at)));
}
