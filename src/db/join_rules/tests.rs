use super::*;
use crate::join_rules::{Counts, EvidenceGroup};
use crate::learner_features::{BIO_DEST, Behaviour, Bio, Event, HAS_BIO, Identity, Profile};

const NOW: i64 = 1_800_000_000;
const CHAT: i64 = -100111;
const OTHER_CHAT: i64 = -1001234567891;
const CUTOFF: i64 = 8_000_000_000;

fn proposal() -> Proposal {
    Proposal {
        rule: JoinRule::parse("bio_destination+premium", CUTOFF).unwrap(),
        group: EvidenceGroup::Moderator,
        counts: Counts {
            accounts: 5,
            days: 2,
            lift: 30.0,
            evidence_known: 5,
            controls: 5,
            trusted_known: 5,
            baseline_hits: 0,
            baseline_known: 20,
        },
    }
}

fn settings() -> Arc<Settings> {
    Arc::new(
        Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("MODERATION_MODE", "shadow"),
            ("LEARNER_MODE", "on"),
        ])
        .unwrap(),
    )
}

fn identity(premium: bool) -> Identity {
    Identity {
        name_emoji: None,
        premium,
        script: "latin_only",
        name_kind: "other",
        styled: false,
        username: true,
    }
}

async fn capture(db: &Db, chat: i64, user: i64, at: i64, event: Event) {
    db.capture_join_rule_event(chat, user, at, event, CUTOFF).await.unwrap();
}

async fn join(db: &Db, chat: i64, user: i64, at: i64, profile: Option<Profile>) {
    capture(
        db,
        chat,
        user,
        at,
        Event::Join {
            identity: identity(true),
            admin: false,
        },
    )
    .await;
    if let Some(profile) = profile {
        let request = db
            .record_direct_gate(chat, user, at, false, Some(at))
            .await
            .unwrap()
            .unwrap();
        assert!(db.claim_profile(request, at, true).await.unwrap().is_some());
        db.store_join_rule_evidence_profile(request, at, at, profile, CUTOFF)
            .await
            .unwrap();
    }
}

fn avatar_profile(name: &str) -> Profile {
    Profile {
        photo_bucket: Some("1"),
        avatar: Some(crate::learner_features::hashed(&[0; 32], b"avatar", name)),
        complete: true,
        ..Profile::default()
    }
}

#[test]
fn migration_is_additive_and_idempotent() {
    let mut conn = Connection::open_in_memory().unwrap();
    super::super::migrate::apply(&mut conn).unwrap();
    conn.execute_batch(super::super::learner_features::V7).unwrap();
    conn.execute_batch(super::super::feature_rules::V8).unwrap();
    super::super::learner_features::migrate_v9(&conn).unwrap();
    super::super::learner_features::migrate_v10(&conn).unwrap();
    conn.execute(
        "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,join_profile_fetched_at,
              join_photo_bucket,updated_at,expires_at) VALUES(?1,42,1,?2,?2,?2,'0',?2,?3)",
        params![CHAT, NOW, NOW + DAY],
    )
    .unwrap();
    let feature_schema = |conn: &Connection| -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "SELECT sql FROM sqlite_schema WHERE name LIKE 'learner_feature_%'
               AND tbl_name IN ('learner_feature_rules','learner_feature_hits','learner_feature_candidates')
             ORDER BY name",
            )
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let original = feature_schema(&conn);
    conn.execute(
        "INSERT INTO learner_feature_rules(predicates,state,created_at) VALUES('sample','shadow',1)",
        [],
    )
    .unwrap();
    // Seed the pre-safety-net join-rule schema before running the upgrade twice.
    conn.execute_batch(TABLES).unwrap();
    conn.execute(
        "INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
         VALUES(1,'bio_destination+premium',?,'moderator_removal','active',1,1,1,'{}')",
        [CUTOFF],
    )
    .unwrap();
    conn.execute("INSERT INTO join_rule_hits VALUES(1,?1,42,'ban',1,1)", [CHAT])
        .unwrap();
    let recent: i64 = conn.query_row("SELECT unixepoch()-5", [], |row| row.get(0)).unwrap();
    conn.execute(
        "INSERT INTO gate_raids(chat_id,started_at,ended_at,manual,trigger,rule_bans) VALUES(?1,?2,?3,0,'minute',2)",
        params![OTHER_CHAT, recent - 20, recent + 1],
    )
    .unwrap();
    for chat in [CHAT, OTHER_CHAT] {
        conn.execute(
            "INSERT INTO join_rule_hits VALUES(1,?1,1000001,'ban',?2,?2)",
            params![chat, recent],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO join_rule_ban_notices(rule_id,chat_id,user_id,banned_at,retry_at) VALUES(1,?1,1000001,?2,?2)",
            params![chat, recent],
        )
        .unwrap();
    }
    let outside_first = recent - 30;
    conn.execute(
        "INSERT INTO join_rule_hits VALUES(1,?1,1000002,'ban',?2,?3)",
        params![OTHER_CHAT, outside_first, recent],
    )
    .unwrap();
    super::super::learner::migrate(&mut conn).unwrap();
    super::super::learner::migrate(&mut conn).unwrap();
    assert_eq!(feature_schema(&conn), original);
    let missing: bool = conn
        .query_row(
            "SELECT join_shared_avatar IS NULL AND name_kind IS NULL AND join_name_kind IS NULL
             FROM learner_member_features",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(missing);
    let state = |table| {
        conn.query_row(&format!("SELECT state FROM {table} WHERE id=1"), [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
    };
    assert_eq!(state("learner_feature_rules"), "shadow");
    assert_eq!(state("join_rules"), "active");
    let prior_hit: String = conn
        .query_row("SELECT action FROM join_rule_hits WHERE user_id=42", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(prior_hit, "ban");
    for (chat, user, want) in [
        (CHAT, 1000001, Some(recent)),
        (OTHER_CHAT, 1000001, None),
        (OTHER_CHAT, 1000002, Some(outside_first)),
    ] {
        let rate_at = conn
            .query_row(
                "SELECT last_non_raid_ban_at FROM join_rule_hits WHERE chat_id=?1 AND user_id=?2",
                params![chat, user],
                |row| row.get::<_, Option<i64>>(0),
            )
            .unwrap();
        assert_eq!(rate_at, want);
    }
    let raid_at = conn
        .query_row(
            "SELECT last_raid_ban_at FROM join_rule_hits WHERE chat_id=?1 AND user_id=1000001",
            [OTHER_CHAT],
            |row| row.get::<_, Option<i64>>(0),
        )
        .unwrap();
    assert_eq!(
        raid_at,
        Some(recent),
        "migration must recover a recorded raid ban for rolling ceiling checks"
    );
    assert_eq!(
        conn.query_row("SELECT bans FROM join_rule_raid_counts WHERE rule_id=1", [], |row| row
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        2,
        "migration must recover the known per-rule raid count only once"
    );
    for (chat, attempt) in [(CHAT, 0), (OTHER_CHAT, 2)] {
        assert_eq!(
            conn.query_row(
                "SELECT attempt FROM join_rule_ban_notices WHERE chat_id=?1",
                [chat],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            attempt,
            "migration must retire queued raid notices while preserving ordinary notices"
        );
    }
    let safety_state: (Option<String>, Option<f64>) = conn
        .query_row(
            "SELECT suspension_reason,shadow_hourly_rate FROM join_rules WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(safety_state, (None, None));
    assert!(
        conn.execute("UPDATE learner_feature_rules SET state='active' WHERE id=1", [])
            .is_err()
    );
}

#[tokio::test]
async fn the_raid_ceiling_suspends_a_rule_paused_for_holdout_while_the_ban_was_in_flight() {
    let db = Db::open(":memory:").await.unwrap();
    let rules = db
        .finish_join_rule_mining(vec![proposal()], NOW - DAY, 1, Diagnostics::default())
        .await
        .unwrap();
    let rule = rules[0].id;
    db.call(move |conn| {
        conn.execute("UPDATE join_rules SET state='active' WHERE id=?1", [rule])?;
        Ok(())
    })
    .await
    .unwrap();
    db.open_raid(CHAT, NOW, "manual", None).await.unwrap();
    let user = crate::tg::types::User::from_raw(serde_json::json!({"id": 42, "first_name": "Test"}));
    let selection = db
        .select_join_rule_ban([0x42; 32], &[rule], "fixture-ban", CHAT, user.id, NOW)
        .await
        .unwrap()
        .unwrap();
    db.change_join_rules(move |conn| {
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at)
             VALUES('fixture-pass','direct',?1,1000001,'passed',?2,?2+60,?2)",
            params![CHAT, NOW],
        )?;
        tx.execute(
            "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at,holdout_sid)
             VALUES(?1,?2,1000001,'holdout',?3,?3,'fixture-pass')",
            params![rule, CHAT, NOW],
        )?;
        assert_eq!(settle_pass_join_rules(&tx, "fixture-pass", None, None)?, [rule]);
        tx.commit()
    })
    .await
    .unwrap();
    let reason = db
        .record_join_rule_ban(
            &selection,
            JoinRuleBan {
                rule_id: rule,
                chat: CHAT,
                user: user.id,
                banned_at: NOW,
            },
            &user,
            NOW,
            1,
            true,
        )
        .await
        .unwrap();
    assert!(
        reason.is_some(),
        "reaching the ceiling must suspend a rule during its pending holdout review"
    );
    assert_eq!(
        db.call(move |conn| {
            conn.query_row(
                "SELECT count(*) FROM join_rule_holdout_reviews WHERE rule_id=?1",
                [rule],
                |row| row.get::<_, i64>(0),
            )
        })
        .await
        .unwrap(),
        0
    );
}

#[tokio::test]
async fn a_later_raid_ban_preserves_the_previous_non_raid_ban_time() {
    let db = Db::open(":memory:").await.unwrap();
    let rules = db
        .finish_join_rule_mining(vec![proposal()], NOW - DAY, 1, Diagnostics::default())
        .await
        .unwrap();
    let id = rules[0].id;
    let user = crate::tg::types::User::from_raw(serde_json::json!({"id": 42, "first_name": "Test"}));
    db.call(move |conn| {
        conn.execute("UPDATE join_rules SET state='active' WHERE id=?1", [id])?;
        Ok(())
    })
    .await
    .unwrap();
    let selection = db
        .select_join_rule_ban([0x42; 32], &[id], "fixture", CHAT, user.id, NOW)
        .await
        .unwrap()
        .unwrap();
    let ban = JoinRuleBan {
        rule_id: id,
        chat: CHAT,
        user: user.id,
        banned_at: NOW,
    };
    db.record_join_rule_ban(&selection, ban, &user, NOW, 50, false)
        .await
        .unwrap();
    db.open_raid(CHAT, NOW + 1, "manual", None).await.unwrap();
    db.record_join_rule_ban(
        &selection,
        JoinRuleBan {
            banned_at: NOW + 2,
            ..ban
        },
        &user,
        NOW + 2,
        50,
        false,
    )
    .await
    .unwrap();
    let timestamps = db
        .call(move |conn| {
            conn.query_row(
                "SELECT last_at,last_non_raid_ban_at FROM join_rule_hits
                 WHERE rule_id=?1 AND chat_id=?2 AND user_id=42 AND action='ban'",
                params![id, CHAT],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(timestamps, (NOW + 2, Some(NOW)));
}

#[test]
fn appeal_upgrade_preserves_current_cards_and_the_latest_global_quota_once() {
    let mut conn = Connection::open_in_memory().unwrap();
    super::super::migrate::apply(&mut conn).unwrap();
    conn.execute_batch(super::super::learner_features::V7).unwrap();
    conn.execute_batch(super::super::feature_rules::V8).unwrap();
    super::super::learner_features::migrate_v9(&conn).unwrap();
    super::super::learner_features::migrate_v10(&conn).unwrap();
    conn.execute_batch(TABLES).unwrap();
    let now: i64 = conn.query_row("SELECT unixepoch()", [], |row| row.get(0)).unwrap();
    conn.execute_batch(
        "INSERT INTO join_rules VALUES(1,'bio_destination+premium',9000000000,'moderator_removal','active',1,1,1,'{}');
         INSERT INTO join_rules VALUES(2,'latin_name+no_username+premium',9000000000,'moderator_removal','active',1,1,1,'{}');
         CREATE TABLE join_rule_appeals (
             rule_id INTEGER NOT NULL REFERENCES join_rules(id),
             chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, at INTEGER NOT NULL,
             PRIMARY KEY(user_id,rule_id)
         );
         CREATE INDEX join_rule_appeals_user_at ON join_rule_appeals(user_id,at);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO join_rule_appeals VALUES(1,?1,42,?2),(2,?3,42,?4)",
        params![CHAT, now - 5, OTHER_CHAT, now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO join_rule_hits VALUES(1,?1,42,'ban',?2,?2)",
        params![CHAT, now - 10],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO bans(chat_id,user_id,banned_at,join_rule_id) VALUES(?1,42,?2,1)",
        params![CHAT, now - 10],
    )
    .unwrap();

    super::super::learner::migrate(&mut conn).unwrap();
    let active = conn
        .query_row(
            "SELECT rule_id,chat_id,user_id,at,banned_at FROM join_rule_appeals",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(active, (1_i64, CHAT, 42_i64, now - 5, None));
    assert_eq!(
        conn.query_row("SELECT at FROM join_rule_appeal_rate WHERE user_id=42", [], |row| row
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        now
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM join_rule_appeals_legacy", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        2
    );

    conn.execute("UPDATE bans SET by_id=9,join_rule_id=NULL WHERE user_id=42", [])
        .unwrap();
    recovery::prune(&conn, now).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM join_rule_appeals", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        conn.query_row("SELECT at FROM join_rule_appeal_rate WHERE user_id=42", [], |row| row
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        now
    );

    conn.execute("UPDATE bans SET by_id=NULL,join_rule_id=1 WHERE user_id=42", [])
        .unwrap();
    super::super::learner::migrate(&mut conn).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM join_rule_appeals", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn an_accepted_ban_records_sibling_hits_in_their_original_shadow_period() {
    let db = Db::open(":memory:").await.unwrap();
    db.call(move |conn| {
        for (id, traits) in [
            (1, "bio_destination+premium"),
            (2, "latin_name+no_username+premium"),
            (3, "latin_name+new_account+premium"),
        ] {
            conn.execute(
                "INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
                 VALUES (?1,?2,?3,'moderator_removal','active',?4,?4,?4,'{}')",
                params![id, traits, CUTOFF, NOW - DAY],
            )?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let user = crate::tg::types::User::from_raw(serde_json::json!({"id": 42, "first_name": "Test"}));
    let selection = db
        .select_join_rule_ban([0x42; 32], &[1, 2, 3], "fixture", CHAT, user.id, NOW)
        .await
        .unwrap()
        .unwrap();
    db.call(move |conn| {
        conn.execute(
            "UPDATE join_rules SET state='shadow',shadow_since=?1,state_changed_at=?1,owner_reobserved=(id=2)
             WHERE id IN (2,3)",
            [NOW + 1],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    db.record_join_rule_hits(vec![3], CHAT, user.id, NOW + 2).await.unwrap();
    db.record_join_rule_ban(
        &selection,
        JoinRuleBan {
            rule_id: selection.rule_id,
            chat: CHAT,
            user: user.id,
            banned_at: NOW + 3,
        },
        &user,
        NOW + 3,
        50,
        false,
    )
    .await
    .unwrap();

    let hits: Vec<(i64, String, i64, i64)> = db
        .call(move |conn| {
            conn.prepare("SELECT rule_id,action,first_at,last_at FROM join_rule_hits ORDER BY rule_id")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .unwrap();
    assert_eq!(
        hits,
        [
            (1, "ban".into(), NOW + 3, NOW + 3),
            (2, "shadow".into(), NOW, NOW),
            (3, "shadow".into(), NOW + 2, NOW + 2)
        ]
    );
}

#[tokio::test]
async fn concurrent_appeal_claims_share_quota_and_only_its_holder_can_roll_it_back() {
    let db = Db::open(":memory:").await.unwrap();
    let rules = db
        .finish_join_rule_mining(vec![proposal()], NOW - DAY, 1, Diagnostics::default())
        .await
        .unwrap();
    let first = recovery::JoinRuleBan {
        rule_id: rules[0].id,
        chat: CHAT,
        user: 42,
        banned_at: NOW - 1,
    };
    let second = recovery::JoinRuleBan {
        chat: OTHER_CHAT,
        ..first
    };
    let (a, b) = tokio::join!(
        db.claim_join_rule_appeal(first, NOW),
        db.claim_join_rule_appeal(second, NOW)
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a, b);
    let (claimed, other) = if a { (first, second) } else { (second, first) };

    db.release_join_rule_appeal(other, NOW).await.unwrap();
    assert!(!db.claim_join_rule_appeal(other, NOW).await.unwrap());
    db.release_join_rule_appeal(claimed, NOW).await.unwrap();
    assert!(db.claim_join_rule_appeal(other, NOW).await.unwrap());
    db.release_join_rule_appeal(claimed, NOW).await.unwrap();
    assert!(!db.claim_join_rule_appeal(claimed, NOW).await.unwrap());
}

#[tokio::test]
async fn new_shadow_period_counts_repeat_accounts_only_after_a_fresh_hit() {
    let db = Db::open(":memory:").await.unwrap();
    let created = db
        .finish_join_rule_mining(vec![proposal()], NOW - 20 * DAY, 1, Diagnostics::default())
        .await
        .unwrap();
    let id = created[0].id;
    db.record_join_rule_hits(vec![id], CHAT, 42, NOW - 19 * DAY)
        .await
        .unwrap();
    db.call(move |conn| {
        conn.execute(
            "UPDATE join_rules SET shadow_since=?2,state_changed_at=?2 WHERE id=?1",
            params![id, NOW],
        )
    })
    .await
    .unwrap();
    assert_eq!(db.join_rule_page(0, 1).await.unwrap()[0].shadow_accounts, 0);
    for at in [NOW - 1, NOW + 2, NOW + 1, NOW - 1] {
        db.record_join_rule_hits(vec![id], CHAT, 42, at).await.unwrap();
    }
    assert_eq!(db.join_rule_page(0, 1).await.unwrap()[0].shadow_accounts, 1);
    let dates = db
        .call(move |conn| {
            conn.query_row(
                "SELECT first_at,last_at FROM join_rule_hits WHERE rule_id=?1 AND chat_id=?2 AND user_id=42",
                params![id, CHAT],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(dates, (NOW + 1, NOW + 2));
}

#[tokio::test]
async fn successful_run_refreshes_cache_counts_distinct_accounts_and_prunes_hits() {
    let db = Db::open(":memory:").await.unwrap();
    assert!(db.shadow_join_rules().await.unwrap().is_empty());
    let start = NOW - 100 * DAY;
    let created = db
        .finish_join_rule_mining(vec![proposal()], start, 1, Diagnostics::default())
        .await
        .unwrap();
    let id = created[0].id;
    assert_eq!(db.shadow_join_rules().await.unwrap()[0].rule.cutoff, CUTOFF);
    assert!(
        db.finish_join_rule_mining(Vec::new(), start + MINING_INTERVAL - 1, 2, Diagnostics::default())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(db.join_rule_mining_state().await.unwrap().unwrap().fingerprint, 1);
    for (chat, user, at) in [
        (CHAT, 42, NOW - 95 * DAY),
        (CHAT, 42, NOW - 35 * DAY),
        (OTHER_CHAT, 42, NOW - 20 * DAY),
        (CHAT, 1000001, NOW - 91 * DAY),
    ] {
        db.record_join_rule_hits(vec![id], chat, user, at).await.unwrap();
    }
    assert_eq!(db.learner_rule_page(0).await.unwrap().joins[0].shadow_accounts, 2);
    let dates = db
        .call(move |conn| {
            conn.query_row(
                "SELECT first_at,last_at FROM join_rule_hits WHERE rule_id=? AND chat_id=? AND user_id=42",
                [id, CHAT],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(dates, (NOW - 95 * DAY, NOW - 35 * DAY));
    db.prune(NOW).await.unwrap();
    assert_eq!(db.learner_rule_page(0).await.unwrap().joins[0].shadow_accounts, 1);
    db.call(move |conn| conn.execute("UPDATE join_rules SET state='disabled' WHERE id=?", [id]))
        .await
        .unwrap();
    db.prune(NOW).await.unwrap();
    let count = db
        .call(move |conn| conn.query_row("SELECT count(*) FROM join_rule_hits", [], |row| row.get::<_, i64>(0)))
        .await
        .unwrap();
    assert_eq!(count, 1);
    assert!(
        db.finish_join_rule_mining(vec![proposal()], NOW, 2, Diagnostics::default())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(db.learner_rule_page(0).await.unwrap().joins[0].state, "disabled");
}

#[tokio::test]
async fn invalid_stored_join_rules_do_not_break_matching_mining_or_pagination() {
    let db = Db::open(":memory:").await.unwrap();
    db.call(|conn| {
        conn.execute_batch(
            "INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal) VALUES
             (-1,'bio_confirmed+latin_name',8000000000,'moderator_removal','shadow',1,1,1,'{}'),
             (2,'premium+bio_destination',8000000000,'moderator_removal','shadow',1,1,1,'{}'),
             (3,'bio_ad+premium',8000000000,'moderator_removal','disabled',1,1,1,'{}'),
             (4,'unknown_trait+premium',8000000000,'moderator_removal','shadow',1,1,1,'{}'),
             (5,'bio_confirmed+premium',8000000000,'moderator_removal','active',1,1,1,'{}'),
             (6,'channel_destination+premium',8000000000,'moderator_removal','suspended',1,1,1,'{}'),
             (7,'premium+shared_avatar',8000000000,'moderator_removal','shadow',1,1,1,'{}'),
             (8,CAST('bio_destination+styled_name' AS BLOB),8000000000,'moderator_removal','shadow',1,1,1,'{}'),
             (9,'bio_confirmed+styled_name','fake-cutoff','moderator_removal','active',1,1,1,'{}'),
             (10,'bio_ad+latin_name',8000000000,'moderator_removal','shadow',1,1,1,'{}'),
             (11,'no_avatar+premium+shared_avatar',8000000000,'moderator_removal','shadow',1,1,1,'{}'),
             (12,'bio_destination+latin_name',8000000000,'moderator_removal','disabled',1,1,1,'{}'),
             (13,'latin_name+shared_avatar',0,'moderator_removal','shadow',1,1,1,'{}');",
        )
    })
    .await
    .unwrap();

    let ids = |rules: &[ShadowRule]| rules.iter().map(|rule| rule.id).collect::<Vec<_>>();
    assert_eq!(ids(&db.shadow_join_rules().await.unwrap()), [2, 7, 10]);

    let inputs = db.join_rule_inputs(settings(), NOW - 7 * DAY, NOW).await.unwrap();
    let mut stored_keys: Vec<_> = inputs.stored.iter().map(|rule| rule.key()).collect();
    stored_keys.sort_unstable();
    assert_eq!(
        stored_keys,
        [
            "bio_ad+latin_name",
            "bio_ad+premium",
            "bio_confirmed+premium",
            "bio_destination+latin_name",
            "bio_destination+premium",
            "channel_destination+premium",
            "premium+shared_avatar"
        ]
    );
    assert!(inputs.existing.contains("bio_destination+premium"));
    assert!(inputs.existing.contains("latin_name+shared_avatar"));
    assert!(!inputs.existing.contains("bio_destination+styled_name"));

    let first = db.learner_rule_page(0).await.unwrap();
    assert_eq!((first.page, first.pages), (0, 2));
    assert_eq!(
        first.joins.iter().map(|rule| rule.id).collect::<Vec<_>>(),
        [12, 10, 7, 6, 5]
    );
    let last = db.learner_rule_page(1).await.unwrap();
    assert_eq!((last.page, last.pages), (1, 2));
    assert_eq!(last.joins.iter().map(|rule| rule.id).collect::<Vec<_>>(), [3, 2]);

    let mut new = proposal();
    new.rule = JoinRule::parse("bio_ad+no_username", CUTOFF).unwrap();
    let created = db
        .finish_join_rule_mining(vec![new], NOW, inputs.fingerprint, Diagnostics::default())
        .await
        .unwrap();
    assert_eq!(ids(&db.shadow_join_rules().await.unwrap()), [2, 7, 10, created[0].id]);
}

#[tokio::test]
async fn mining_publication_rechecks_stored_overlaps_within_the_write() {
    let db = Db::open(":memory:").await.unwrap();
    let inputs = db
        .join_rule_inputs(settings(), NOW - CONTROL_WINDOW, NOW)
        .await
        .unwrap();
    assert!(inputs.stored.is_empty());

    db.call(|conn| {
        conn.execute_batch(
            "INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal) VALUES
             (1,'bio_destination+premium',8000000000,'moderator_removal','disabled',1,1,1,'{}'),
             (2,'bio_ad+new_account+premium',8000000000,'moderator_removal','suspended',1,1,1,'{}'),
             (3,'bio_confirmed+latin_name',8000000000,'moderator_removal','suspended',1,1,1,'{}');",
        )
    })
    .await
    .unwrap();
    let proposals = [
        "bio_destination+new_account+premium",
        "bio_ad+new_account",
        "bio_destination+latin_name",
        "premium+shared_avatar",
    ]
    .into_iter()
    .map(|key| Proposal {
        rule: JoinRule::parse(key, CUTOFF).unwrap(),
        ..proposal()
    })
    .collect();
    let created = db
        .finish_join_rule_mining(proposals, NOW, inputs.fingerprint, Diagnostics::default())
        .await
        .unwrap();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].proposal.rule.key(), "premium+shared_avatar");
    assert_eq!(db.join_rule_count().await.unwrap(), 4);
}

#[tokio::test]
async fn capture_snapshots_keep_posting_passers_and_exclude_join_bans_globally() {
    let db = Db::open(":memory:").await.unwrap();
    let at = NOW - 3 * DAY;
    let removed = 1000001;
    let passer = 1000002;
    let partial = 1000003;
    let profile = |complete| Profile {
        bio: Some(Bio {
            flags: HAS_BIO | BIO_DEST,
            hmac: None,
        }),
        complete,
        ..Profile::default()
    };
    for (user, complete) in [(removed, true), (passer, true), (partial, false)] {
        join(&db, CHAT, user, at, Some(profile(complete))).await;
    }
    capture(&db, CHAT, removed, at + DAY, Event::Outcome("admin_kick")).await;
    capture(&db, CHAT, passer, at + 60, Event::Verified).await;
    capture(
        &db,
        CHAT,
        passer,
        at + 1800,
        Event::Post {
            identity: identity(false),
            behaviour: Behaviour {
                post_at: at + 1800,
                control_post: None,
                credited: false,
                edit_age: None,
                flags: 0,
                pointer: false,
                flagged: false,
                silent: false,
            },
        },
    )
    .await;
    capture(
        &db,
        CHAT,
        partial,
        at + 1800,
        Event::Refresh {
            identity: identity(false),
            profile: Some(profile(true)),
        },
    )
    .await;
    capture(&db, CHAT, partial, at + DAY, Event::Outcome("admin_kick")).await;
    db.call(move |conn| {
        conn.execute(
            "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at)
         VALUES('example','direct',?1,?2,'passed',?3,?3+120,?3+60)",
            params![CHAT, passer, at],
        )
    })
    .await
    .unwrap();

    let rule = proposal().rule;
    let inputs = db.join_rule_inputs(settings(), NOW - 7 * DAY, NOW).await.unwrap();
    assert!(
        inputs
            .episodes
            .iter()
            .any(|row| row.user == removed && matches!(row.cohort, Cohort::Positive))
    );
    let passer = inputs
        .episodes
        .iter()
        .find(|row| row.user == passer && matches!(row.cohort, Cohort::Passer))
        .unwrap();
    assert_eq!(rule.matches(&passer.traits), Some(true));
    let partial = inputs
        .episodes
        .iter()
        .find(|row| row.user == partial && matches!(row.cohort, Cohort::Positive))
        .unwrap();
    assert_eq!(rule.matches(&partial.traits), None);
    let check_time = db
        .join_rule_inputs(settings(), NOW - 7 * DAY + 60, NOW + 60)
        .await
        .unwrap();
    assert_eq!(inputs.fingerprint, check_time.fingerprint);

    let id = db
        .finish_join_rule_mining(vec![proposal()], NOW, inputs.fingerprint, Diagnostics::default())
        .await
        .unwrap()[0]
        .id;
    db.call(move |conn| {
        conn.execute(
            "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(?1,?2,?3,'ban',?4,?4)",
            params![id, OTHER_CHAT, removed, NOW],
        )
    })
    .await
    .unwrap();
    let inputs_without_ban = db.join_rule_inputs(settings(), NOW - 7 * DAY, NOW).await.unwrap();
    assert!(!inputs_without_ban.episodes.iter().any(|row| row.user == removed));
    assert_ne!(inputs.fingerprint, inputs_without_ban.fingerprint);
}

#[tokio::test]
async fn shared_avatar_freezes_two_distinct_prior_same_chat_removals_and_observations() {
    let db = Db::open(":memory:").await.unwrap();
    let at = NOW - 3 * DAY;
    let peer = 1000001;
    let rule = JoinRule::parse("premium+shared_avatar", CUTOFF).unwrap();
    let runtime_match = async |user, checked_at| {
        db.join_rule_profile(CHAT, user, 1, checked_at)
            .await
            .unwrap()
            .and_then(|(facts, _)| rule.matches(&facts.traits(user, CUTOFF)))
    };
    join(&db, CHAT, 42, at - 200, Some(avatar_profile("first"))).await;
    db.call(|conn| {
        conn.execute(
            "UPDATE learner_member_features SET join_profile_fetched_at=direct_gate_at+181 WHERE user_id=42",
            [],
        )
    })
    .await
    .unwrap();
    capture(&db, CHAT, 42, at - 10, Event::Outcome("admin_kick")).await;
    for (chat, user, joined, name) in [
        (CHAT, peer, at, "first"),
        (CHAT, peer, at + 20, "first"),
        (CHAT, peer, at + 40, "second"),
        (OTHER_CHAT, 1000002, at + 40, "first"),
    ] {
        join(&db, chat, user, joined, Some(avatar_profile(name))).await;
        capture(&db, chat, user, joined + 10, Event::Outcome("admin_kick")).await;
    }
    let second = 1000003;
    join(&db, CHAT, second, at + 60, Some(avatar_profile("first"))).await;
    join(&db, CHAT, 1000008, at + 60, None).await;
    join(&db, CHAT, 1000004, at + 90, Some(avatar_profile("first"))).await;
    assert_eq!(runtime_match(1000004, at + 90).await, Some(false));
    capture(&db, CHAT, second, at + 120, Event::Outcome("admin_kick")).await;
    join(&db, CHAT, 1000005, at + 120, Some(avatar_profile("first"))).await;
    assert_eq!(runtime_match(1000005, at + 120).await, Some(false));
    let request = db
        .capture_join_rule_event(CHAT, 1000008, at + 121, Event::Outcome("admin_kick"), CUTOFF)
        .await
        .unwrap()
        .unwrap();
    join(&db, CHAT, 1000009, at + 125, Some(avatar_profile("first"))).await;
    assert_eq!(runtime_match(1000009, at + 125).await, Some(true));
    join(&db, CHAT, 1000006, at + 125, Some(avatar_profile("second"))).await;
    assert_eq!(runtime_match(1000006, at + 125).await, Some(false));
    assert!(db.claim_profile(request, at + 130, true).await.unwrap().is_some());
    db.store_join_rule_evidence_profile(request, at + 130, at + 130, avatar_profile("second"), CUTOFF)
        .await
        .unwrap();
    join(&db, CHAT, 1000007, at + 140, Some(avatar_profile("second"))).await;
    assert_eq!(runtime_match(1000007, at + 140).await, Some(true));

    join(&db, CHAT, 1000010, at + 141, Some(avatar_profile("first"))).await;
    join(
        &db,
        CHAT,
        1000011,
        at + 142,
        Some(Profile {
            photo_bucket: Some("0"),
            complete: true,
            ..Profile::default()
        }),
    )
    .await;
    db.call(move |conn| {
        conn.execute(
            "UPDATE learner_member_features SET join_shared_avatar=NULL WHERE user_id=1000010",
            [],
        )?;
        conn.execute(
            "UPDATE learner_member_features SET reversed_at=?1 WHERE user_id=?2",
            params![at + 150, peer],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        runtime_match(1000010, NOW).await,
        None,
        "legacy profile without a classification"
    );
    assert_eq!(runtime_match(1000011, NOW).await, Some(false));

    let subjects = [
        (1000004, 200, false),
        (1000005, 220, false),
        (1000006, 240, false),
        (1000007, 260, true),
        (1000009, 280, true),
    ];
    for (user, removed_at, _) in subjects {
        capture(&db, CHAT, user, at + removed_at, Event::Outcome("admin_kick")).await;
    }
    let inputs = db.join_rule_inputs(settings(), NOW - 7 * DAY, NOW).await.unwrap();
    for (user, _, expected) in subjects {
        let mined = inputs.episodes.iter().find(|row| row.user == user).unwrap();
        assert_eq!(runtime_match(user, NOW).await, Some(expected), "{user}");
        assert_eq!(rule.matches(&mined.traits), Some(expected), "{user}");
    }
}

#[tokio::test]
async fn shared_avatar_passer_veto_survives_pruning_its_older_peers() {
    let db = Db::open(":memory:").await.unwrap();
    let removed = NOW - 35 * DAY;
    let joined = removed + 10 * DAY;
    for user in 1000001..=1000002 {
        join(&db, CHAT, user, removed - 60, Some(avatar_profile("shared"))).await;
        capture(&db, CHAT, user, removed, Event::Outcome("admin_kick")).await;
    }
    let passer = 42;
    join(&db, CHAT, passer, joined, Some(avatar_profile("shared"))).await;
    db.call(move |conn| {
        conn.execute(
            "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
         VALUES('shared-avatar-passer','direct',?1,?2,'passed',?3,?3+60,?3+10,'cap_ok')",
            params![CHAT, passer, joined],
        )
    })
    .await
    .unwrap();
    db.prune(NOW).await.unwrap();
    let members: i64 = db
        .call(|conn| conn.query_row("SELECT count(*) FROM learner_member_features", [], |row| row.get(0)))
        .await
        .unwrap();
    assert_eq!(members, 1);

    let rule = JoinRule::parse("premium+shared_avatar", CUTOFF).unwrap();
    let settings = settings();
    let inputs = db
        .join_rule_inputs(settings.clone(), NOW - CONTROL_WINDOW, NOW)
        .await
        .unwrap();
    let episode = inputs
        .episodes
        .iter()
        .find(|episode| episode.user == passer && episode.cohort == Cohort::Passer)
        .expect("pruning preserves the newer passer episode");
    assert_eq!(rule.matches(&episode.traits), Some(true));
    let (_, diagnostics) = crate::join_rules::mine(
        &inputs.episodes,
        CUTOFF,
        &inputs.existing,
        &inputs.stored,
        &inputs.activity,
    );
    assert!(diagnostics.g_control > 0);

    let id = db
        .finish_join_rule_mining(
            vec![Proposal { rule, ..proposal() }],
            NOW,
            inputs.fingerprint,
            diagnostics,
        )
        .await
        .unwrap()[0]
        .id;
    assert!(matches!(
        db.early_activate_join_rule(settings, id, NOW).await.unwrap(),
        ActivationResult::ControlMatched
    ));
}

#[tokio::test]
async fn join_profile_age_uses_direct_gate_time_for_runtime_and_mining() {
    let db = Db::open(":memory:").await.unwrap();
    let joined = NOW - 2 * DAY;
    let rule = proposal().rule;
    for (user, age) in [(1000001, 180), (1000002, 181), (1000003, 180)] {
        join(&db, CHAT, user, joined, None).await;
        let request = db
            .record_direct_gate(CHAT, user, joined, false, Some(joined))
            .await
            .unwrap()
            .unwrap();
        let fetched = joined + age;
        assert!(db.claim_profile(request, joined, true).await.unwrap().is_some());
        let profile = Profile {
            bio: Some(Bio {
                flags: HAS_BIO | BIO_DEST,
                hmac: None,
            }),
            complete: true,
            ..Profile::default()
        };
        db.store_join_rule_evidence_profile(request, joined, fetched, profile, CUTOFF)
            .await
            .unwrap();
        capture(&db, CHAT, user, joined + 200, Event::Outcome("admin_kick")).await;
    }
    db.call(|conn| {
        conn.execute(
            "UPDATE learner_member_features SET direct_gate_at=NULL WHERE user_id=1000003",
            [],
        )
    })
    .await
    .unwrap();

    let inputs = db.join_rule_inputs(settings(), NOW - 7 * DAY, NOW).await.unwrap();
    for (user, expected) in [(1000001, Some(true)), (1000002, None), (1000003, None)] {
        let snapshot = db.join_rule_profile(CHAT, user, 1, NOW).await.unwrap();
        let mined = inputs.episodes.iter().find(|row| row.user == user).unwrap();
        assert_eq!(
            snapshot.and_then(|(facts, _)| rule.matches(&facts.traits(user, CUTOFF))),
            expected,
            "{user}"
        );
        assert_eq!(rule.matches(&mined.traits), expected, "{user}");
    }
}

#[tokio::test]
async fn join_and_trusted_name_kinds_survive_replays_and_later_identity_refreshes() {
    let db = Db::open(":memory:").await.unwrap();
    let joined = NOW - 2 * DAY;
    let sampled = NOW - DAY;
    join(&db, CHAT, 42, joined, Some(avatar_profile("example"))).await;
    let promo = || Identity {
        name_kind: "promo",
        ..identity(true)
    };
    capture(
        &db,
        CHAT,
        42,
        joined,
        Event::Join {
            identity: promo(),
            admin: false,
        },
    )
    .await;
    db.call(move |conn| {
        conn.execute(
            "INSERT INTO member_meta(chat_id,user_id,approved,last_clean_at) VALUES(?1,42,1,?2)",
            params![CHAT, sampled],
        )
    })
    .await
    .unwrap();
    let request = db.trusted_profile_sample(settings(), sampled, 1).await.unwrap()[0];
    assert!(db.claim_profile(request, sampled, true).await.unwrap().is_some());
    let profile = Profile {
        identity: Some(promo()),
        photo_bucket: Some("0"),
        ..Profile::default()
    };
    db.store_join_rule_evidence_profile(request, sampled, sampled, profile, CUTOFF)
        .await
        .unwrap();
    capture(
        &db,
        CHAT,
        42,
        NOW,
        Event::Refresh {
            identity: Identity {
                name_kind: "caps",
                ..identity(true)
            },
            profile: None,
        },
    )
    .await;

    let rule = JoinRule::parse("premium+promo_name", CUTOFF).unwrap();
    let (live, _) = db.join_rule_profile(CHAT, 42, 1, NOW).await.unwrap().unwrap();
    assert_eq!(rule.matches(&live.traits(42, CUTOFF)), Some(false));
    let inputs = db.join_rule_inputs(settings(), NOW - 7 * DAY, NOW).await.unwrap();
    assert_eq!(inputs.episodes.len(), 2);
    for episode in &inputs.episodes {
        assert!(episode.cohort == Cohort::Trusted);
        assert_eq!(rule.matches(&episode.traits), Some(episode.at == sampled));
    }

    // A pre-upgrade lookup cannot borrow the name from a more recent observation.
    let updated = db
        .call(|conn| {
            conn.execute(
                "UPDATE learner_member_features SET
                     join_control_profile=json_remove(join_control_profile,'$.name_kind')
                 WHERE name_kind='caps' AND join_name_kind='other'",
                [],
            )
        })
        .await
        .unwrap();
    assert_eq!(updated, 1);
    let legacy = db.join_rule_inputs(settings(), NOW - 7 * DAY, NOW).await.unwrap();
    assert_ne!(legacy.fingerprint, inputs.fingerprint);
    let control = legacy.episodes.iter().find(|e| e.at == sampled).unwrap();
    assert_eq!(rule.matches(&control.traits), None);
}

#[tokio::test]
async fn legacy_identity_has_a_ten_minute_cutoff_and_profile_traits_stay_unknown() {
    let db = Db::open(":memory:").await.unwrap();
    let joined = NOW - 2 * DAY;
    for user in [1000001, 1000002] {
        join(&db, CHAT, user, joined, None).await;
        capture(&db, CHAT, user, joined + 1200, Event::Outcome("admin_kick")).await;
    }
    db.call(move |conn| {
        conn.execute(
            "UPDATE learner_member_features SET
               join_is_premium=NULL,join_name_script=NULL,join_name_styled=NULL,join_has_username=NULL,
               join_name_kind=NULL,name_kind='promo',
               identity_at=CASE user_id WHEN 1000001 THEN joined_at+600 ELSE joined_at+601 END,
               has_username=0,bio_flags=?1
             WHERE chat_id=?2",
            params![HAS_BIO | BIO_DEST, CHAT],
        )
    })
    .await
    .unwrap();
    let inputs = db.join_rule_inputs(settings(), NOW - 7 * DAY, NOW).await.unwrap();
    let identity = JoinRule::parse("latin_name+no_username+premium", CUTOFF).unwrap();
    let promo = JoinRule::parse("premium+promo_name", CUTOFF).unwrap();
    let profile = JoinRule::parse("bio_destination+premium", CUTOFF).unwrap();
    assert_eq!(inputs.episodes.len(), 2);
    for row in inputs.episodes {
        let expected = (row.user == 1000001).then_some(true);
        assert_eq!(identity.matches(&row.traits), expected);
        assert_eq!(promo.matches(&row.traits), None);
        assert_eq!(profile.matches(&row.traits), None);
    }
}
