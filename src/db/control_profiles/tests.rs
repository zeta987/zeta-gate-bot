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

fn activity(conn: &Connection, user: i64) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        &format!("SELECT (SELECT activity_at FROM ({}) WHERE user_id=?4)", eligible_sql()),
        [NOW - RETENTION, NOW, CHAT, user],
        |row| row.get(0),
    )
}

#[tokio::test]
async fn multi_day_posters_are_supplemental_only_and_require_the_same_current_membership() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db).await;
    db.call(|conn| {
        conn.execute_batch(
            "DELETE FROM member_meta WHERE user_id=4;
             UPDATE learner_member_features SET first_post_at=first_post_at-100,last_post_at=first_post_at+172700,
                 msg_flags=1,edit_count_bkt=0 WHERE user_id=4;",
        )?;
        assert_eq!(activity(conn, 4)?, None, "missing membership");
        conn.execute_batch(
            "INSERT INTO members(chat_id,user_id,joined_at,source,updated_at)
             SELECT chat_id,user_id,joined_at,'join',updated_at FROM learner_member_features WHERE user_id=4;",
        )?;
        assert_eq!(
            activity(conn, 4)?,
            None,
            "legacy aggregate alone cannot supply a baseline"
        );
        let ordinary_only: bool = conn.query_row(
            &format!(
                "SELECT multi_day AND NOT (active_clean OR mature OR trusted OR baseline) FROM ({}) WHERE user_id=4",
                eligible_sql()
            ),
            [NOW - RETENTION, NOW, CHAT],
            |row| row.get(0),
        )?;
        assert!(ordinary_only && needed(conn, request(4, NOW), NOW)?);
        for change in ["msg_flags=2", "edit_count_bkt=1", "min_edit_age_bkt=1"] {
            let tx = conn.transaction()?;
            tx.execute(
                &format!("UPDATE learner_member_features SET {change} WHERE user_id=4"),
                [],
            )?;
            assert!(!needed(&tx, request(4, NOW), NOW)?, "{change}");
            tx.rollback()?;
        }
        let last = NOW - 100;
        let first = last - 2 * DAY;
        for at in [first, last] {
            conn.execute(
                "INSERT INTO learner_control_activity(chat_id,user_id,episode,day,first_at,last_at)
                 VALUES(?1,4,1,?2,?3,?3)",
                [CHAT, at.div_euclid(DAY), at],
            )?;
            assert_eq!(activity(conn, 4)?, (at == last).then_some(last));
        }
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE learner_control_activity SET first_at=first_at+3600,last_at=last_at+3600 WHERE first_at=?1",
            [first],
        )?;
        assert_eq!(activity(&tx, 4)?, None, "47 hours of low-risk activity");
        tx.rollback()?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO learner_control_activity(chat_id,user_id,episode,day,blocked_at) VALUES(?1,4,1,?2,?3)",
            [CHAT, (first + DAY).div_euclid(DAY), first + DAY],
        )?;
        assert_eq!(
            activity(&tx, 4)?,
            None,
            "an intervening blocked message vetoes baseline credit"
        );
        assert!(needed(&tx, request(4, NOW), NOW)?);
        tx.rollback()?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO learner_passer_history VALUES(?1,4,?2,?3,0)",
            [CHAT, NOW - 4 * DAY, first],
        )?;
        assert_eq!(activity(&tx, 4)?, None, "first post must follow the pass");
        tx.execute(
            "UPDATE learner_passer_history SET decided_at=decided_at-1 WHERE user_id=4",
            [],
        )?;
        assert_eq!(activity(&tx, 4)?, Some(last), "48 hours after a valid pass");
        tx.rollback()?;
        for change in [
            "last_post_at=last_post_at-1",
            "last_post_at=NULL",
            "first_post_at=NULL",
            "last_post_at=expires_at",
            "first_post_at=joined_at-1",
            "flagged_at=updated_at",
            "is_admin=1",
            "direct_gate_raid=1",
        ] {
            let tx = conn.transaction()?;
            tx.execute(
                &format!("UPDATE learner_member_features SET {change} WHERE user_id=4"),
                [],
            )?;
            assert_eq!(activity(&tx, 4)?, None, "{change}");
            tx.rollback()?;
        }
        let tx = conn.transaction()?;
        tx.execute("UPDATE members SET joined_at=?1 WHERE user_id=4", [NOW - 40 * DAY])?;
        tx.execute(
            "UPDATE learner_member_features SET joined_at=?1,first_post_at=?2,
                 min_edit_age_bkt=1,edit_count_bkt=1,msg_flags=16 WHERE user_id=4",
            [NOW - 40 * DAY, NOW - RETENTION - 1],
        )?;
        assert_eq!(
            activity(&tx, 4)?,
            Some(last),
            "recent proof survives older edits and flags"
        );
        assert!(needed(&tx, request(4, NOW), NOW)?);
        tx.execute(
            "UPDATE learner_control_activity SET blocked_at=last_at WHERE first_at=?1",
            [last],
        )?;
        assert_eq!(activity(&tx, 4)?, None);
        assert!(!needed(&tx, request(4, NOW), NOW)?);
        tx.execute("UPDATE learner_control_activity SET blocked_at=NULL", [])?;
        // A row on the cutoff day is not evidence when both timestamps precede the window.
        let stale = NOW - RETENTION - 1;
        tx.execute(
            "UPDATE learner_control_activity SET day=?1,first_at=?2,last_at=?2 WHERE first_at=?3",
            [stale.div_euclid(DAY), stale, first],
        )?;
        assert_eq!(activity(&tx, 4)?, None, "one recent observation is insufficient");
        assert!(!needed(&tx, request(4, NOW), NOW)?);
        tx.execute(
            "UPDATE learner_control_activity SET last_at=?1 WHERE first_at=?2",
            [stale + 2, stale],
        )?;
        assert_eq!(
            activity(&tx, 4)?,
            Some(last),
            "use the later in-window post on the cutoff day"
        );
        tx.execute("DELETE FROM learner_control_activity", [])?;
        assert_eq!(activity(&tx, 4)?, None);
        assert!(
            !needed(&tx, request(4, NOW), NOW)?,
            "legacy span starts before the window"
        );
        tx.rollback()?;
        conn.execute_batch(
            "INSERT INTO member_joins(chat_id,user_id,joined_at)
             SELECT chat_id,user_id,joined_at+1 FROM learner_member_features WHERE user_id=4;",
        )?;
        assert_eq!(activity(conn, 4)?, None);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn credited_activity_survives_trust_promotion_but_must_follow_the_pass() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db).await;
    db.call(|conn| {
        conn.execute_batch(
            "INSERT INTO learner_passer_history SELECT chat_id,user_id,joined_at,joined_at+60,0
             FROM learner_member_features WHERE user_id=4;",
        )?;
        let pass = NOW - 4 * DAY + 60;
        for (count, at, expected) in [
            (1, pass, None),
            (1, pass + 1, Some(pass + 1)),
            (3, NOW - 1, Some(NOW - 1)),
        ] {
            conn.execute(
                "UPDATE member_meta SET clean_msgs=?1,last_clean_at=?2 WHERE user_id=4",
                [count, at],
            )?;
            assert_eq!(activity(conn, 4)?, expected);
            let trusted: bool = conn.query_row(
                &format!("SELECT trusted FROM ({}) WHERE user_id=4", eligible_sql()),
                [NOW - RETENTION, NOW, CHAT],
                |row| row.get(0),
            )?;
            assert_eq!(trusted, count >= 3);
        }
        conn.execute(
            "UPDATE learner_passer_history SET has_session_risk=1 WHERE user_id=4",
            [],
        )?;
        assert_eq!(activity(conn, 4)?, None);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn legacy_credit_is_ambiguous_when_previous_membership_survives_the_first_episode() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db).await;
    db.call(|conn| {
        assert_eq!(activity(conn, 2)?, Some(NOW - DAY));
        for history in [
            "INSERT INTO member_joins(chat_id,user_id,joined_at) VALUES(?1,2,?2)",
            "INSERT INTO member_departures(chat_id,user_id,left_at,voluntary) VALUES(?1,2,?2,1)",
            "INSERT INTO learner_passer_history(chat_id,user_id,created_at,decided_at,has_session_risk)
                 VALUES(?1,2,?2,?2+30,0)",
            "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
                 VALUES('older','direct',?1,2,'expired',?2,?2+30,?2+30,'timeout')",
        ] {
            let tx = conn.transaction()?;
            tx.execute(history, [CHAT, NOW - 6 * DAY])?;
            assert_eq!(activity(&tx, 2)?, None, "{history}");
            let at = NOW - 2 * DAY;
            tx.execute(
                "INSERT INTO learner_control_activity(chat_id,user_id,episode,day,first_at,last_at,credited_at)
                 VALUES(?1,2,1,?2,?3,?3,?3)",
                [CHAT, at.div_euclid(DAY), at],
            )?;
            assert_eq!(activity(&tx, 2)?, Some(at), "{history}");
            tx.rollback()?;
        }
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn delayed_credit_needs_a_real_post_after_the_current_join_and_pass() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db).await;
    db.call(|conn| {
        let rejoined = NOW - 2 * DAY;
        let passed = rejoined + 60;
        let processed = NOW - 1;
        conn.execute(
            "UPDATE learner_member_features SET first_post_at=?1-60,left_at=?1 WHERE user_id=2",
            [rejoined - 60],
        )?;
        conn.execute(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,is_admin,joined_at,updated_at,expires_at)
             VALUES(?1,2,2,0,?2,?3,?4)",
            [CHAT, rejoined, processed, NOW + DAY],
        )?;
        conn.execute("UPDATE member_meta SET last_clean_at=?1 WHERE user_id=2", [processed])?;
        // A delayed update from the previous membership may have raised the shared credit counter.
        assert_eq!(activity(conn, 2)?, None);
        conn.execute(
            "UPDATE learner_member_features SET first_post_at=?1 WHERE user_id=2 AND episode=2",
            [rejoined - 120],
        )?;
        assert_eq!(activity(conn, 2)?, None);
        conn.execute(
            "INSERT INTO learner_passer_history VALUES(?1,2,?2,?3,0)",
            [CHAT, rejoined, passed],
        )?;
        for posted in [passed - 1, passed, NOW + 1, passed + 1] {
            conn.execute(
                "UPDATE learner_member_features SET last_post_at=?1 WHERE user_id=2 AND episode=2",
                [posted],
            )?;
            assert_eq!(activity(conn, 2)?, None, "no credit for the post at {posted}");
            assert!(conn.query_row(
                &format!(
                    "SELECT trusted AND active_clean AND mature FROM ({}) WHERE user_id=2 AND episode=2",
                    eligible_sql()
                ),
                [NOW - RETENTION, NOW, CHAT],
                |row| row.get::<_, bool>(0),
            )?);
        }
        let day = passed.div_euclid(DAY);
        conn.execute(
            "INSERT INTO learner_control_activity(chat_id,user_id,episode,day,first_at,last_at,credited_at)
             VALUES(?1,2,1,?2,?3,?3,?3),(?1,2,2,?2,?4,?4,NULL)",
            [CHAT, day, rejoined - 120, passed + 1],
        )?;
        assert_eq!(activity(conn, 2)?, None, "previous credit plus a new short post");
        conn.execute(
            "UPDATE learner_control_activity SET first_at=?1,credited_at=?1 WHERE episode=2",
            [passed],
        )?;
        assert_eq!(activity(conn, 2)?, None, "credit at pass time is not after the pass");
        conn.execute(
            "UPDATE learner_member_features SET last_post_at=?1 WHERE user_id=2 AND episode=2",
            [passed + 90],
        )?;
        conn.execute(
            "UPDATE learner_control_activity SET last_at=?1,credited_at=?1 WHERE episode=2",
            [passed + 90],
        )?;
        assert_eq!(
            activity(conn, 2)?,
            Some(passed + 90),
            "current episode's own credited post"
        );
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn three_same_chat_human_removals_weight_sampling_without_starving_other_groups() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db).await;
    db.call(|conn| {
        conn.execute_batch(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,is_admin,first_post_at,updated_at,expires_at)
             SELECT -100222,user_id,1,0,first_post_at,updated_at,expires_at FROM learner_member_features WHERE user_id<=4;
             INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at)
             SELECT chat_id,user_id,3,updated_at FROM learner_member_features WHERE chat_id=-100222;",
        )?;
        conn.execute(
            "WITH ids(id) AS (VALUES(11),(12),(13))
             INSERT INTO learner_member_features(chat_id,user_id,episode,is_admin,joined_at,direct_gate_at,
                 join_name_emoji_hmac,outcome,outcome_at,actioned_at,updated_at,expires_at)
             SELECT ?1,id,1,0,?2-60,?2-60,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','admin_kick',?2,?2,?2,?2+86400 FROM ids",
            [CHAT,NOW-100],
        )?;
        conn.execute_batch(
            "INSERT INTO learner_feature_removals SELECT chat_id,user_id,episode,outcome_at
                 FROM learner_member_features WHERE user_id>=11;
             INSERT INTO bans(chat_id,user_id,banned_at,by_id)
                 SELECT chat_id,user_id,outcome_at,99 FROM learner_member_features WHERE user_id>=11;",
        )?;
        assert_eq!(priority_chats(conn,NOW)?,BTreeSet::from([CHAT]));
        Ok(())
    }).await.unwrap();
    let found = db.control_candidates(settings(), NOW, 4, true).await.unwrap();
    assert_eq!(
        found.iter().map(|r| r.chat).collect::<Vec<_>>(),
        [CHAT, -100222, CHAT, CHAT]
    );
    db.call(|conn| {
        conn.execute(
            "UPDATE learner_member_features SET join_name_emoji_hmac='' WHERE user_id=11",
            [],
        )?;
        assert!(priority_chats(conn, NOW)?.is_empty());
        conn.execute(
            "UPDATE learner_member_features SET join_status_rule=9 WHERE user_id>=11",
            [],
        )?;
        assert!(priority_chats(conn, NOW)?.contains(&CHAT));
        conn.execute("UPDATE bans SET by_id=NULL WHERE user_id=13", [])?;
        assert!(priority_chats(conn, NOW)?.is_empty());
        Ok(())
    })
    .await
    .unwrap();
    let found = db.control_candidates(settings(), NOW, 4, true).await.unwrap();
    assert_eq!(found.iter().filter(|r| r.chat == CHAT).count(), 2);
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
                     'is_premium',0,'name_script','latin_only','name_styled',0,'name_kind','other',
                     'status_rule',0,'name_emoji_hmac','','photo_bucket','0','bio_flags',0,'pchat_flags',0,
                     'bio_has_confirmed_destination',0,'has_username',1,'shared_avatar',0)
                 WHERE user_id IN (1,2);",
        )?;
        assert!(needed(conn, request(1, NOW), NOW)?);
        assert!(!needed(conn, request(2, NOW), NOW)?);
        for missing in [
            "$.name_kind",
            "$.name_script",
            "$.name_styled",
            "$.is_premium",
            "$.status_rule",
        ] {
            let tx = conn.transaction()?;
            tx.execute(
                "UPDATE learner_member_features SET join_control_profile=json_remove(join_control_profile,?1)
                 WHERE user_id=2",
                [missing],
            )?;
            assert!(needed(&tx, request(2, NOW), NOW)?, "{missing}");
            tx.rollback()?;
        }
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
    // Both trusted members have credited activity. Only the first has a mature pass.
    assert_eq!((status.trusted, status.mature, status.baseline), (2, 1, 2));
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
