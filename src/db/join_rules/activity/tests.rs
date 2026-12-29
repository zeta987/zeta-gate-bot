use super::*;

const A: i64 = -100111;
const B: i64 = -100222;
const NOW: i64 = 60 * DAY;

fn settings() -> Arc<Settings> {
    Arc::new(
        Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
            ("LEARNER_MODE", "on"),
            ("MODERATION_MODE", "confirmed"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222,-100999"),
        ])
        .unwrap(),
    )
}

async fn seed(db: &Db, chat: i64, posters: i64, passes: i64) {
    db.call(move |conn| {
        conn.execute(
            "WITH RECURSIVE ids(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM ids WHERE x<?2)
             INSERT INTO learner_member_features(chat_id,user_id,episode,is_admin,joined_at,first_post_at,updated_at,expires_at)
             SELECT ?1,x,1,0,?3-172800,CASE WHEN x<=?2 THEN ?3-100 END,?3,?3+2592000 FROM ids",
            [chat,posters,NOW],
        )?;
        conn.execute(
            "INSERT INTO members(chat_id,user_id,joined_at,source,updated_at)
             SELECT chat_id,user_id,joined_at,'join',updated_at FROM learner_member_features WHERE chat_id=?1",
            [chat],
        )?;
        conn.execute(
            "WITH RECURSIVE ids(x) AS (SELECT 1 WHERE ?2>0 UNION ALL SELECT x+1 FROM ids WHERE x<?2)
             INSERT INTO learner_passer_history(chat_id,user_id,created_at,decided_at,has_session_risk)
             SELECT ?1,x,?3-86401,?3-86400,x%2 FROM ids",
            [chat,passes,NOW],
        )?;
        Ok(())
    }).await.unwrap();
}

async fn read(db: &Db, chat: i64, now: i64) -> ChatActivity {
    db.call(move |conn| {
        let rows = load(conn, &settings(), now, Some(chat))?;
        assert_eq!(rows.len(), 1);
        Ok(rows[&chat])
    })
    .await
    .unwrap()
}

async fn established(db: &Db, chat: i64) {
    db.call(move |conn| {
        conn.execute(
            "UPDATE learner_member_features SET joined_at=?2-60,last_post_at=first_post_at,first_post_at=?2
             WHERE chat_id=?1 AND user_id=1",
            [chat, NOW - WINDOW],
        )?;
        conn.execute(
            "UPDATE members SET joined_at=?2-60 WHERE chat_id=?1 AND user_id=1",
            [chat, NOW - WINDOW],
        )?;
        conn.execute(
            "UPDATE learner_passer_history SET created_at=?2-60,decided_at=?2 WHERE chat_id=?1 AND user_id=1",
            [chat, NOW - WINDOW],
        )?;
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn retained_daily_posts_fill_the_gap_between_old_and_recent_episode_bounds() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db, A, 2, 2).await;
    established(&db, A).await;
    db.call(|conn| {
        conn.execute(
            "UPDATE learner_member_features SET joined_at=?1-45*86400,first_post_at=?1-40*86400,
                 last_post_at=?1-86400 WHERE user_id=1",
            [NOW],
        )?;
        conn.execute("UPDATE members SET joined_at=?1-45*86400 WHERE user_id=1", [NOW])?;
        let old = NOW - 7 * DAY;
        conn.execute(
            "INSERT INTO learner_control_activity(chat_id,user_id,episode,day,blocked_at)
             VALUES(?1,1,1,?2,?3)",
            [A, old / DAY, old],
        )?;
        assert_eq!(retained(conn, A, NOW, NOW)?, (2, 2, false), "an edit is not a post");
        // Two departed episodes have a retained daily post for the same additional account.
        conn.execute(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,left_at,updated_at,expires_at)
             VALUES(?1,3,1,?2-100,?2,?2+86400),(?1,3,2,?2-10,?2,?2+86400)",
            [A, NOW],
        )?;
        let recent = NOW - 2 * DAY;
        conn.execute(
            "INSERT INTO learner_control_activity(chat_id,user_id,episode,day,first_at,last_at)
             VALUES(?1,3,1,?2,?3,?3),(?1,3,2,?2,?3+60,?3+60)",
            [A, recent / DAY, recent],
        )?;
        assert_eq!(retained(conn, A, NOW, NOW)?, (3, 2, false));
        conn.execute(
            "UPDATE learner_control_activity SET first_at=?1,last_at=?1+120,credited_at=?1+60 WHERE user_id=1",
            [old],
        )?;
        assert_eq!(retained(conn, A, NOW, NOW)?, (3, 2, true));
        let tx = conn.transaction()?;
        tx.execute_batch("ALTER TABLE learner_control_activity RENAME COLUMN credited_at TO legacy_credit")?;
        assert_eq!(retained(&tx, A, NOW, NOW)?, (3, 2, true));
        tx.execute_batch("DROP TABLE learner_control_activity")?;
        assert_eq!(retained(&tx, A, NOW, NOW)?, (2, 2, false));
        tx.rollback()
    })
    .await
    .unwrap();
    db.sample_join_activity(settings(), NOW).await.unwrap();
    let observed = read(&db, A, NOW).await;
    assert_eq!(observed.history_since, Some(NOW));
    assert_eq!((observed.speakers, observed.hours), (2, 0));
    assert_eq!(observed.enforced, ControlFloors::default());
}

#[tokio::test]
async fn retained_population_includes_historical_members_until_real_samples_take_over() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db, A, 81, 60).await;
    established(&db, A).await;
    db.call(|conn| {
        conn.execute_batch(
            "UPDATE members SET source='left' WHERE user_id>51;
             UPDATE learner_member_features SET is_admin=1,left_at=updated_at WHERE user_id>51;
             INSERT INTO bans(chat_id,user_id,banned_at,by_id)
                 SELECT chat_id,user_id,updated_at,99 FROM learner_member_features WHERE user_id>51;
             INSERT INTO learner_member_features(chat_id,user_id,episode,first_post_at,updated_at,expires_at)
                 SELECT chat_id,user_id,2,first_post_at,updated_at,expires_at FROM learner_member_features WHERE user_id>51;
             INSERT INTO learner_passer_history SELECT chat_id,user_id,created_at-1,decided_at,0
                 FROM learner_passer_history WHERE user_id>51;",
        )?;
        assert_eq!(retained(conn,A,NOW,NOW)?,(81,60,true));
        Ok(())
    }).await.unwrap();
    db.sample_join_activity(settings(), NOW).await.unwrap();
    let initial = read(&db, A, NOW).await;
    assert_eq!(initial.history_since, Some(NOW));
    assert_eq!((initial.speakers, initial.passers, initial.hours), (51, 60, 0));
    assert_eq!(initial.target, floors(81, 60));
    assert_eq!(initial.enforced, ControlFloors::default());
    // Pruning retained historical records cannot lower the initial population estimate.
    db.call(|conn| {
        conn.execute_batch(
            "DELETE FROM learner_member_features WHERE user_id>51;
         DELETE FROM learner_passer_history WHERE user_id=1;",
        )
    })
    .await
    .unwrap();
    for h in 1..72 {
        db.sample_join_activity(settings(), NOW + h * HOUR).await.unwrap();
    }
    let before = read(&db, A, NOW + WINDOW - 1).await;
    assert_eq!(before.history_since, Some(NOW));
    assert_eq!((before.hours, before.target), (71, initial.target));
    assert_eq!(before.enforced, ControlFloors::default());
    db.sample_join_activity(settings(), NOW + WINDOW).await.unwrap();
    let after = read(&db, A, NOW + WINDOW).await;
    assert!(after.history_since.is_none());
    assert_eq!((after.hours, after.enforced), (72, floors(51, 59)));
    assert_eq!(after.enforced, after.target);
    db.call(|conn| {
        let markers: i64 = conn.query_row("SELECT count(*) FROM join_rule_activity_seed", [], |r| r.get(0))?;
        assert_eq!(markers, 1);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn upgrade_uses_existing_first_tick_and_losing_that_tick_never_restarts_the_estimate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    let db = Db::open(&path).await.unwrap();
    seed(&db, A, 51, 51).await;
    established(&db, A).await;
    db.call(|conn| {
        conn.execute_batch("DROP TABLE join_rule_activity_seed")?;
        for h in 0..=3 {
            conn.execute(
                "INSERT INTO join_rule_activity VALUES(?1,?2,?3,51,51)",
                [A, NOW / HOUR + h, NOW + h * HOUR],
            )?;
        }
        Ok(())
    })
    .await
    .unwrap();
    db.close().await.unwrap();
    let db = Db::open(&path).await.unwrap();
    let now = NOW + 3 * HOUR + 120;
    db.sample_join_activity(settings(), now).await.unwrap();
    let initial = read(&db, A, now).await;
    assert_eq!(initial.history_since, Some(NOW));
    assert_eq!((initial.hours, initial.target), (3, floors(51, 51)));
    assert_eq!(initial.enforced, ControlFloors::default());
    db.call(|conn| {
        assert_eq!(
            conn.query_row("SELECT count(*) FROM join_rule_activity", [], |r| r.get::<_, i64>(0))?,
            4
        );
        conn.execute("DELETE FROM join_rule_activity WHERE sampled_at=?1", [NOW])?;
        Ok(())
    })
    .await
    .unwrap();
    db.close().await.unwrap();
    let db = Db::open(&path).await.unwrap();
    db.sample_join_activity(settings(), now + HOUR).await.unwrap();
    let lost = read(&db, A, now + HOUR).await;
    assert!(lost.history_since.is_none());
    assert_eq!(lost.enforced, ControlFloors::default());
    db.call(|conn| {
        let anchor: i64 = conn.query_row(
            "SELECT first_at FROM join_rule_activity_seed WHERE chat_id=0",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(anchor, NOW);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn no_seed_after_a_gap_or_with_only_one_old_population() {
    let db = Db::open(":memory:").await.unwrap();
    db.sample_join_activity(settings(), NOW - HOUR).await.unwrap();
    for chat in [A, B] {
        seed(&db, chat, 51, 51).await;
        established(&db, chat).await;
    }
    db.call(|conn| {
        conn.execute(
            "UPDATE learner_passer_history SET decided_at=?2 WHERE chat_id=?1 AND user_id=1",
            [B, NOW - WINDOW + 1],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    db.sample_join_activity(settings(), NOW).await.unwrap();
    assert_eq!(read(&db, A, NOW).await.history_since, Some(NOW));
    assert!(read(&db, B, NOW).await.history_since.is_none());
    // Later evidence cannot qualify a group that lacked support on its original sample.
    db.call(|conn| {
        conn.execute(
            "UPDATE learner_passer_history SET decided_at=?2 WHERE chat_id=?1 AND user_id=1",
            [B, NOW - WINDOW],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    db.sample_join_activity(settings(), NOW + HOUR).await.unwrap();
    assert!(read(&db, B, NOW + HOUR).await.history_since.is_none());
    db.sample_join_activity(settings(), NOW + 3 * HOUR).await.unwrap();
    let gap = read(&db, A, NOW + 3 * HOUR).await;
    assert!(gap.history_since.is_none());
    assert_eq!((gap.hours, gap.enforced), (0, ControlFloors::default()));
}

#[tokio::test]
async fn no_estimate_without_retained_posts_or_a_valid_database_marker() {
    let db = Db::open(":memory:").await.unwrap();
    for chat in [A, B] {
        seed(&db, chat, 51, 51).await;
        established(&db, chat).await;
    }
    db.call(|conn| {
        conn.execute(
            "UPDATE learner_member_features SET first_post_at=?2 WHERE chat_id=?1 AND user_id=1",
            [B, NOW - CONTROL_WINDOW - 1],
        )?;
        conn.execute(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,first_post_at,updated_at,expires_at)
             VALUES(?1,100,1,?2+1,?2,?2+86400)",
            [B, NOW],
        )?;
        assert_eq!(retained(conn, B, NOW, NOW)?, (51, 51, false));
        Ok(())
    })
    .await
    .unwrap();
    db.sample_join_activity(settings(), NOW).await.unwrap();
    assert_eq!(read(&db, A, NOW).await.history_since, Some(NOW));
    assert!(read(&db, B, NOW).await.history_since.is_none());
    db.call(|conn| conn.execute_batch("DELETE FROM join_rule_activity_seed WHERE chat_id=0"))
        .await
        .unwrap();
    db.sample_join_activity(settings(), NOW + HOUR).await.unwrap();
    let lost = read(&db, A, NOW + HOUR).await;
    assert!(lost.history_since.is_none());
    assert_eq!(lost.enforced, ControlFloors::default());
}

#[tokio::test]
async fn per_group_populations_have_independent_floors_and_ignore_command_frequency() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db, A, 51, 51).await;
    seed(&db, B, 3, 0).await;
    seed(&db, -100333, 150, 60).await;
    seed(&db, -100999, 150, 60).await;
    assert_eq!(read(&db, A, NOW).await.target, ControlFloors::default());
    db.sample_join_activity(settings(), NOW).await.unwrap();
    db.sample_join_activity(settings(), NOW + 900).await.unwrap();
    db.call(|conn| {
        let before = conn.total_changes();
        let values = load(conn, &settings(), NOW + 1800, None)?;
        assert_eq!(conn.total_changes(), before);
        assert_eq!(values.len(), 2);
        let a = values[&A];
        assert_eq!((a.speakers, a.passers, a.hours), (51, 51, 0));
        assert_eq!(
            a.target,
            ControlFloors {
                baseline: 13,
                mature: 9
            }
        );
        assert_eq!(a.enforced, ControlFloors::default());
        let b = values[&B];
        assert_eq!((b.speakers, b.passers), (3, 0));
        assert_eq!(
            b.target,
            ControlFloors {
                baseline: 10,
                mature: 8
            }
        );
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM join_rule_activity WHERE sampled_at=?1",
            [NOW],
            |r| r.get(0),
        )?;
        assert_eq!(count, 2);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(floors(8000, 8000), ControlFloors::default());
    assert_eq!(floors(200, 13).mature, 9);
}

#[tokio::test]
async fn speakers_need_a_current_post_and_passers_count_before_evidence_filters() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db, A, 11, 11).await;
    db.call(|conn| {
        conn.execute_batch(
            "UPDATE members SET source='left' WHERE user_id=1;
             UPDATE learner_member_features SET is_admin=1 WHERE user_id=2;
             UPDATE learner_member_features SET left_at=updated_at WHERE user_id=3;
             UPDATE learner_member_features SET first_post_at=joined_at-1 WHERE user_id=4;
             UPDATE learner_member_features SET first_post_at=NULL WHERE user_id=5;
             UPDATE learner_member_features SET expires_at=updated_at WHERE user_id=6;
             UPDATE learner_member_features SET first_post_at=updated_at+60 WHERE user_id=7;
             UPDATE members SET joined_at=updated_at-20 WHERE user_id=8;
             INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,updated_at,expires_at)
                 SELECT chat_id,user_id,2,updated_at-20,updated_at,expires_at FROM learner_member_features WHERE user_id=9;
             UPDATE learner_member_features SET first_post_at=NULL,last_post_at=updated_at-20 WHERE user_id=10;
             UPDATE learner_member_features SET flagged_at=updated_at,verified=0 WHERE user_id=11;
             INSERT INTO learner_passer_history SELECT chat_id,user_id,created_at-1,decided_at,0
                 FROM learner_passer_history WHERE user_id=1;",
        )?;
        for user in [-1,0,777000,136817688,1087968824] {
            conn.execute(
                "INSERT INTO learner_member_features(chat_id,user_id,episode,first_post_at,updated_at,expires_at)
                 VALUES(?1,?2,1,?3,?3,?3+86400)", [A,user,NOW],
            )?;
            conn.execute("INSERT INTO members(chat_id,user_id,source,updated_at) VALUES(?1,?2,'seen',?3)",[A,user,NOW])?;
        }
        conn.execute(
            "INSERT INTO learner_passer_history VALUES(?1,12,?2-86400,?2-86399,0),
                (?1,13,?2-2592100,?2-2592001,0),(?1,14,?2-86399,?2-86400,0)",
            [A,NOW],
        )?;
        Ok(())
    }).await.unwrap();
    db.sample_join_activity(settings(), NOW).await.unwrap();
    let a = read(&db, A, NOW).await;
    assert_eq!((a.speakers, a.passers), (2, 11));
}

#[tokio::test]
async fn full_elapsed_hours_survive_restart_and_missing_or_stale_hours_restore_fixed_floors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("activity.db");
    let db = Db::open(&path).await.unwrap();
    seed(&db, A, 51, 51).await;
    db.sample_join_activity(settings(), NOW + 900).await.unwrap();
    for hour in 1..=36 {
        db.sample_join_activity(settings(), NOW + hour * HOUR).await.unwrap();
    }
    db.close().await.unwrap();
    let db = Db::open(&path).await.unwrap();
    for hour in 37..=72 {
        db.sample_join_activity(settings(), NOW + hour * HOUR).await.unwrap();
    }
    let early = read(&db, A, NOW + WINDOW + 899).await;
    assert_eq!(early.hours, 71);
    assert_eq!(early.enforced, ControlFloors::default());
    let ready = read(&db, A, NOW + WINDOW + 900).await;
    assert_eq!(ready.hours, 72);
    assert_eq!(
        ready.enforced,
        ControlFloors {
            baseline: 13,
            mature: 9
        }
    );
    let boundary = NOW + 73 * HOUR;
    assert_eq!(read(&db, A, boundary + 59).await.enforced, ready.enforced);
    assert_eq!(
        read(&db, A, boundary + GRACE + 1).await.enforced,
        ControlFloors::default()
    );
    db.sample_join_activity(settings(), boundary + GRACE + 1).await.unwrap();
    db.call(|conn| {
        conn.execute("DELETE FROM join_rule_activity WHERE hour=?1", [NOW / HOUR + 50])?;
        Ok(())
    })
    .await
    .unwrap();
    let gap = read(&db, A, boundary + GRACE + 1).await;
    assert_eq!(gap.hours, 22);
    assert_eq!(gap.enforced, ControlFloors::default());
    db.sample_join_activity(settings(), NOW + 200 * HOUR).await.unwrap();
    assert_eq!(read(&db, A, NOW + 200 * HOUR).await.hours, 0);
    db.call(|conn| {
        assert_eq!(
            conn.query_row("SELECT count(*) FROM join_rule_activity", [], |r| r.get::<_, i64>(0))?,
            1
        );
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn peaks_are_independent_and_current_growth_raises_floors_without_a_tick() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db, A, 180, 12).await;
    db.sample_join_activity(settings(), NOW).await.unwrap();
    db.call(|conn| {
        conn.execute_batch("UPDATE learner_member_features SET first_post_at=NULL WHERE user_id>51;")?;
        conn.execute(
            "INSERT INTO learner_passer_history
             SELECT chat_id,user_id,?1-86401,?1-86400,0 FROM learner_member_features WHERE user_id BETWEEN 13 AND 51",
            [NOW],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    for hour in 1..=72 {
        db.sample_join_activity(settings(), NOW + hour * HOUR).await.unwrap();
    }
    let peak = read(&db, A, NOW + WINDOW).await;
    assert_eq!((peak.speakers, peak.passers), (51, 51));
    assert_eq!(peak.target, ControlFloors::default());
    assert_eq!(
        read(&db, A, NOW + WINDOW + 1).await.enforced,
        ControlFloors {
            baseline: 13,
            mature: 9
        }
    );
    db.call(|conn| conn.execute_batch("UPDATE learner_member_features SET first_post_at=updated_at"))
        .await
        .unwrap();
    assert_eq!(read(&db, A, NOW + WINDOW + 2).await.enforced, ControlFloors::default());
}

#[tokio::test]
async fn no_population_is_not_a_zero_target_or_a_successful_hour() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db, A, 0, 0).await;
    db.sample_join_activity(settings(), NOW).await.unwrap();
    let empty = read(&db, A, NOW).await;
    assert_eq!((empty.speakers, empty.passers, empty.hours), (0, 0, 0));
    assert_eq!(empty.target, ControlFloors::default());
    db.call(|conn| conn.execute_batch("UPDATE learner_member_features SET first_post_at=updated_at"))
        .await
        .unwrap();
    assert_eq!(read(&db, A, NOW + 1).await.target, ControlFloors::default());
    db.sample_join_activity(settings(), NOW + HOUR).await.unwrap();
    assert_eq!(read(&db, A, NOW + HOUR).await.hours, 0);
}

#[tokio::test]
async fn broken_history_falls_back_consistently_for_each_group_without_hiding_population_errors() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db, A, 2, 2).await;
    seed(&db, B, 2, 2).await;
    db.call(|conn| {
        let now = NOW + WINDOW;
        conn.execute(
            "WITH RECURSIVE samples(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM samples WHERE n<72),
             chats(id) AS (VALUES(?1),(?2))
             INSERT INTO join_rule_activity(chat_id,hour,sampled_at,speakers,passers)
             SELECT id,?3/3600+n,?3+3600*n,2,2 FROM samples CROSS JOIN chats",
            [A, B, NOW],
        )?;
        let warm = load(conn, &settings(), now, None)?;
        assert_eq!(warm.len(), 2);
        assert!(warm.values().all(|a| a.enforced == floors(2, 2) && a.hours == 72));
        let fixed = ChatActivity {
            speakers: 2,
            passers: 2,
            ..ChatActivity::default()
        };
        let reversed = load(conn, &settings(), now - 1, None)?;
        assert_eq!(reversed[&A], fixed);
        for change in [
            "ALTER TABLE join_rule_activity RENAME COLUMN speakers TO missing_speakers",
            "ALTER TABLE join_rule_activity RENAME COLUMN passers TO older_passers;
             ALTER TABLE join_rule_activity ADD COLUMN passers INTEGER",
            "UPDATE join_rule_activity SET passers='unknown' WHERE chat_id=-100111",
            "UPDATE join_rule_activity SET speakers=2.5 WHERE chat_id=-100111",
            "DROP TABLE join_rule_activity",
        ] {
            let tx = conn.transaction()?;
            tx.execute_batch(change)?;
            let values = load(&tx, &settings(), now, None)?;
            assert_eq!(values[&A], fixed, "{change}");
            let expected_b = if change.starts_with("UPDATE") { warm[&B] } else { fixed };
            assert_eq!(values[&B], expected_b, "{change}");
            for chat in [A, B] {
                let scoped = load(&tx, &settings(), now, Some(chat))?;
                assert_eq!(scoped[&chat], values[&chat], "{change}");
            }
            tx.rollback()?;
        }
        assert_eq!(load(conn, &settings(), now, None)?, warm);
        let tx = conn.transaction()?;
        tx.execute_batch("DROP TABLE join_rule_activity; DROP VIEW learner_passer_sessions;")?;
        assert!(load(&tx, &settings(), now, None).is_err());
        tx.rollback()
    })
    .await
    .unwrap();
}
