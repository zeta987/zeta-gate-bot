use std::sync::Arc;

use super::*;
use crate::db::Db;
use crate::db::join_rules::ActivationResult;
use crate::teaching::Scope;

const NOW: i64 = 4_000_000;
const CHAT: i64 = -100111;
const OTHER: i64 = -100222;
const NAME_RULE: &str = "emoji_v1:-100111:name:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa+no_username";

fn settings() -> Arc<Settings> {
    Arc::new(
        Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("MODERATION_MODE", "confirmed"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222"),
            ("SHARED_CONFIRMATION_GROUPS", "-100111,-100222"),
            ("LEARNER_MODE", "on"),
            ("JOIN_RULES", "auto"),
        ])
        .unwrap(),
    )
}

async fn run(db: &Db, sql: &'static str) {
    db.call(move |conn| conn.execute_batch(sql)).await.unwrap();
}

// Five confirmed removals over two days, twenty baseline users, five trusted
// accounts and thirty mature passers. None requires a full profile lookup.
async fn fixture() -> Db {
    let db = Db::open(":memory:").await.unwrap();
    db.call(|conn| {
        conn.execute(
            "INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
             VALUES(1,?1,1000000,'moderator_removal','shadow',?2,?2,?2,'{}')",
            params![NAME_RULE,NOW-4*DAY],
        )?;
        conn.execute(
            "WITH RECURSIVE users(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM users WHERE id<60),
             times AS (SELECT id,CASE WHEN id=5 THEN ?1-600 ELSE ?1-2*86400 END AS at FROM users)
             INSERT INTO learner_member_features(chat_id,user_id,episode,is_admin,joined_at,direct_gate_at,
                 join_has_username,join_name_emoji_hmac,join_status_rule,first_post_at,verified,
                 outcome,outcome_at,actioned_at,frozen_at,updated_at,expires_at)
             SELECT ?2,id,1,0,at-60,at-60,0,CASE WHEN id<=5 THEN 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' ELSE '' END,
                 id<=5,CASE WHEN id BETWEEN 6 AND 25 THEN at END,id BETWEEN 6 AND 25,
                 CASE WHEN id<=5 THEN 'admin_kick' ELSE 'none' END,
                 CASE WHEN id<=5 THEN at END,CASE WHEN id<=5 THEN at END,CASE WHEN id<=5 THEN at END,at,?1+86400
             FROM times",
            params![NOW,CHAT],
        )?;
        conn.execute_batch(
            "INSERT INTO learner_feature_removals SELECT chat_id,user_id,episode,outcome_at
                 FROM learner_member_features WHERE user_id<=5;
             INSERT INTO bans(chat_id,user_id,banned_at,by_id)
                 SELECT chat_id,user_id,outcome_at,81 FROM learner_member_features WHERE user_id<=5;
             INSERT INTO member_meta(chat_id,user_id,approved)
                 SELECT chat_id,user_id,1 FROM learner_member_features WHERE user_id BETWEEN 26 AND 30;
             INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
                 SELECT 'pass'||user_id,'direct',chat_id,user_id,'passed',joined_at,joined_at+60,joined_at+30,'cap_ok'
                 FROM learner_member_features WHERE user_id>30;
             INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at)
                 SELECT 1,chat_id,user_id+100,'shadow',joined_at,joined_at FROM learner_member_features WHERE user_id<=10;"
        )
    }).await.unwrap();
    db
}

async fn eligible(db: &Db, chat: i64, user: i64) -> bool {
    db.call(move |conn| eligible_emoji_ban(conn, &settings(), 1, chat, user, NOW))
        .await
        .unwrap()
}

async fn promote(db: &Db) -> bool {
    !db.advance_join_rule_lifecycle(settings(), NOW, true)
        .await
        .unwrap()
        .activated
        .is_empty()
}

#[tokio::test]
async fn no_early_approval_and_only_same_chat_shadow_hits_count() {
    let db = fixture().await;
    assert!(!db.join_rule_page(0, 1).await.unwrap()[0].can_approve_early);
    assert!(matches!(
        db.early_activate_join_rule(settings(), 1, NOW).await.unwrap(),
        ActivationResult::Reobserve
    ));
    run(&db, "UPDATE join_rule_hits SET chat_id=-100222 WHERE user_id=110").await;
    db.record_join_rule_hits(vec![1], OTHER, 99, NOW).await.unwrap();
    assert!(!promote(&db).await);
    assert_eq!(db.join_rule_page(0, 1).await.unwrap()[0].shadow_accounts, 9);
    assert_eq!(db.join_rule_activation_status().await.unwrap()[0].hits, 9);
    db.record_join_rule_hits(vec![1], CHAT, 99, NOW).await.unwrap();
    assert!(promote(&db).await);
    assert!(eligible(&db, CHAT, 99).await);
    assert!(!eligible(&db, OTHER, 99).await);
    assert!(!eligible(&db, CHAT, 5).await);
    assert!(!eligible(&db, CHAT, 31).await);
}

#[tokio::test]
async fn the_fifth_human_and_baseline_must_still_qualify_at_enforcement() {
    let db = fixture().await;
    run(
        &db,
        "UPDATE learner_member_features SET direct_gate_raid=1 WHERE user_id=5",
    )
    .await;
    assert!(!promote(&db).await);
    assert_eq!(db.join_rule_activation_status().await.unwrap()[0].removed, 4);
    run(
        &db,
        "UPDATE learner_member_features SET direct_gate_raid=0 WHERE user_id=5;
        UPDATE learner_feature_removals SET at=at-1 WHERE user_id=5",
    )
    .await;
    assert!(!promote(&db).await);
    assert_eq!(db.join_rule_activation_status().await.unwrap()[0].removed, 4);
    run(
        &db,
        "UPDATE learner_feature_removals SET at=at+1 WHERE user_id=5;
        UPDATE learner_member_features SET join_name_emoji_hmac=NULL WHERE user_id=6;",
    )
    .await;
    assert!(!promote(&db).await);
    assert!(
        db.join_rule_activation_status().await.unwrap()[0]
            .blocking_reasons()
            .any(|r| r == "emoji_support")
    );
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac='' WHERE user_id=6",
    )
    .await;
    assert!(promote(&db).await);
    assert!(eligible(&db, CHAT, 99).await);
    run(
        &db,
        "UPDATE learner_member_features SET direct_gate_raid=1 WHERE user_id=5",
    )
    .await;
    assert!(!eligible(&db, CHAT, 99).await);
    run(
        &db,
        "UPDATE learner_member_features SET direct_gate_raid=0 WHERE user_id=5;
        INSERT INTO learner_feature_reversals VALUES(-100111,5,4000000,0)",
    )
    .await;
    assert!(!eligible(&db, CHAT, 99).await);
    assert!(!promote(&db).await);
    assert_eq!(db.join_rule_page(0, 1).await.unwrap()[0].state, "shadow");
}

#[tokio::test]
async fn a_peer_group_removal_cannot_hide_a_local_trusted_control() {
    let db = fixture().await;
    run(
        &db,
        "INSERT INTO learner_member_features(chat_id,user_id,episode,updated_at,expires_at,outcome_at,outcome)
        VALUES(-100222,26,1,3999900,4000100,3999900,'admin_kick');
        INSERT INTO learner_feature_removals VALUES(-100222,26,1,3999900);",
    )
    .await;
    assert!(promote(&db).await);
    assert!(eligible(&db, CHAT, 99).await);
    db.call(|conn| {
        let rows = scoped_snapshots(conn, &settings(), NOW - CONTROL_WINDOW, NOW, true, Some(CHAT))?;
        assert!(rows.iter().all(|row| row.chat == CHAT));
        assert_eq!(
            rows.iter()
                .filter(|row| row.cohort == crate::feature_rules::Cohort::Baseline)
                .count(),
            20
        );
        assert!(rows.iter().any(|row| row.user == 26));
        Ok(())
    })
    .await
    .unwrap();
    run(&db, r#"UPDATE learner_member_features SET profile_fetched_at=3999900,
        join_control_profile='{"identity_at":3999900,"has_username":0,"name_emoji_hmac":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}'
        WHERE chat_id=-100111 AND user_id=26;"#).await;
    assert!(!eligible(&db, CHAT, 99).await);
}

#[tokio::test]
async fn fresh_status_without_a_complete_profile_only_supplies_identity_and_status() {
    let db = fixture().await;
    let joined = NOW - 660;
    run(
        &db,
        "UPDATE learner_member_features SET join_photo_bucket='0',join_bio_flags=7 WHERE user_id=5",
    )
    .await;
    let (snapshot, at) = db.join_rule_profile(CHAT, 5, 1, joined + 30).await.unwrap().unwrap();
    assert_eq!(at, joined);
    let traits = snapshot.traits(5, 1000000);
    let identity = JoinRule::parse("emoji_v1:-100111:status:1+no_username", 1000000).unwrap();
    let photo = JoinRule::parse("emoji_v1:-100111:status:1+no_avatar", 1000000).unwrap();
    let ordinary = JoinRule::parse("bio_destination+no_username", 1000000).unwrap();
    assert_eq!(identity.matches(&traits), Some(true));
    assert_eq!(photo.matches(&traits), None);
    assert_eq!(ordinary.matches(&traits), None);
    assert!(db.join_rule_profile(CHAT, 5, 1, joined - 1).await.unwrap().is_none());
    assert!(db.join_rule_profile(CHAT, 5, 1, joined + 181).await.unwrap().is_none());
    run(
        &db,
        "UPDATE learner_member_features SET join_status_rule=0 WHERE user_id=5",
    )
    .await;
    assert!(db.join_rule_profile(CHAT, 5, 1, joined + 30).await.unwrap().is_none());
}

#[tokio::test]
async fn historic_status_needs_its_exact_live_source_even_after_reteaching() {
    let db = fixture().await;
    let scope = Scope::configured(&settings()).unwrap();
    let id = crate::db::status::teach(&db, &scope, 1, "1234567890123456789", &[], NOW - 3 * DAY)
        .await
        .unwrap();
    assert_eq!(id, 1);
    run(
        &db,
        "UPDATE join_rules SET traits='emoji_v1:-100111:status:1+no_username'",
    )
    .await;
    assert!(promote(&db).await);
    assert!(eligible(&db, CHAT, 99).await);
    assert!(crate::db::status::remove(&db, &scope, 2, id, NOW).await.unwrap());
    assert!(!eligible(&db, CHAT, 99).await);
    assert_ne!(
        crate::db::status::teach(&db, &scope, 3, "1234567890123456789", &[], NOW)
            .await
            .unwrap(),
        id
    );
    assert!(!eligible(&db, CHAT, 99).await);
}

#[tokio::test]
async fn holdouts_require_strict_removals_and_fresh_baseline_support() {
    let db = fixture().await;
    run(
        &db,
        "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
        VALUES('holdout','direct',-100111,5,'passed',3999340,3999400,3999380,'cap_ok');
        INSERT INTO join_rule_holdout_reviews(rule_id,session_id,chat_id,user_id,passed_at,active_since)
        VALUES(1,'holdout',-100111,5,3999380,3999300);
        UPDATE learner_member_features SET join_name_emoji_hmac=NULL WHERE user_id=6;",
    )
    .await;
    assert!(
        db.advance_holdout_reviews(settings(), NOW)
            .await
            .unwrap()
            .resumed
            .is_empty()
    );
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac='' WHERE user_id=6;
         UPDATE sessions SET created_at=3999339 WHERE sid='holdout'",
    )
    .await;
    assert!(
        db.advance_holdout_reviews(settings(), NOW)
            .await
            .unwrap()
            .resumed
            .is_empty()
    );
    run(&db, "UPDATE sessions SET created_at=3999340 WHERE sid='holdout'").await;
    assert_eq!(db.advance_holdout_reviews(settings(), NOW).await.unwrap().resumed, [1]);
}
