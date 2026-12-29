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

async fn control_fixture() -> Db {
    let db = fixture().await;
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac=NULL,join_status_rule=NULL
             WHERE user_id IN (6,26,31);
         INSERT INTO members(chat_id,user_id,joined_at,source,updated_at)
             SELECT chat_id,user_id,joined_at,'join',3999900 FROM learner_member_features WHERE user_id IN (6,26,31);
         INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at)
             VALUES(-100111,6,1,3999800),(-100111,31,1,3999800);
         UPDATE member_meta SET clean_msgs=3,last_clean_at=3999800 WHERE user_id=26;
         UPDATE learner_member_features SET last_post_at=3999800 WHERE user_id IN (6,26,31);
         INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
             SELECT 'pass6','direct',chat_id,user_id,'passed',joined_at,joined_at+60,joined_at+30,'cap_ok'
             FROM learner_member_features WHERE user_id=6;
         INSERT INTO learner_control_profiles(chat_id,user_id,episode,observed_at,name_emoji_hmac,status_rule,
             photo_bucket,has_username,is_premium,name_kind,name_script,name_styled,bio_flags,pchat_flags,
             bio_has_confirmed_destination)
             SELECT chat_id,user_id,episode,3999900,'',0,'0',0,1,'other','cjk',0,3,0,0
             FROM learner_member_features WHERE user_id IN (6,26,31);",
    )
    .await;
    db
}

async fn inputs(db: &Db, since: i64) -> Vec<Episode> {
    db.join_rule_inputs(settings(), since, NOW).await.unwrap().episodes
}

#[tokio::test]
async fn supplemental_controls_are_independent_emoji_only_observations() {
    let db = control_fixture().await;
    let rows = inputs(&db, NOW - CONTROL_WINDOW).await;
    let ordinary = JoinRule::parse("bio_destination+premium", 1000000).unwrap();
    let rule = JoinRule::parse(NAME_RULE, 1000000).unwrap();
    let [Some(name), Some(status)] = crate::join_rules::emoji_progress(&rows, CHAT) else {
        panic!()
    };
    assert_eq!(
        (name.accounts, name.baseline, name.trusted, name.mature),
        (5, 20, 5, 31)
    );
    assert_eq!(status, name);
    for (user, cohort) in [(6, Cohort::Baseline), (26, Cohort::Trusted), (31, Cohort::Passer)] {
        let snapshot = rows
            .iter()
            .find(|r| r.user == user && r.at == NOW - 100 && r.cohort == cohort)
            .unwrap();
        assert_eq!(rule.matches(&snapshot.traits), Some(false));
        assert_eq!(ordinary.matches(&snapshot.traits), None);
        assert!(!snapshot.veto_only_passer);
    }
    assert_eq!(activation_support(ordinary, &rows), (0, 0, 0));
    assert!(promote(&db).await);
    assert!(eligible(&db, CHAT, 99).await);
    assert!(!eligible(&db, CHAT, 6).await);
    let frozen = db
        .call(|conn| {
            conn.query_row(
                "SELECT count(*) FROM learner_member_features WHERE user_id IN (6,26,31)
         AND join_name_emoji_hmac IS NULL AND join_status_rule IS NULL AND join_control_profile IS NULL
         AND profile_fetched_at IS NULL AND join_profile_fetched_at IS NULL AND join_has_username=0",
                [],
                |r| r.get::<_, i64>(0),
            )
        })
        .await
        .unwrap();
    assert_eq!(frozen, 3);
    // A later profile cannot turn an older first post into a new baseline member.
    assert!(
        !inputs(&db, NOW - DAY)
            .await
            .iter()
            .any(|r| r.user == 6 && r.cohort == Cohort::Baseline)
    );
    run(
        &db,
        "UPDATE learner_control_profiles SET status_rule=NULL WHERE user_id=31",
    )
    .await;
    let [Some(still_name), Some(partial)] =
        crate::join_rules::emoji_progress(&inputs(&db, NOW - CONTROL_WINDOW).await, CHAT)
    else {
        panic!()
    };
    assert_eq!(still_name, name);
    assert_eq!(partial.mature, 30);
    run(
        &db,
        "UPDATE learner_control_profiles SET observed_at=1408000 WHERE user_id=26",
    )
    .await;
    assert!(!eligible(&db, CHAT, 99).await);
}

#[tokio::test]
async fn resampling_never_erases_a_veto_or_combines_two_profiles() {
    let db = control_fixture().await;
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
        WHERE user_id=26",
    )
    .await;
    let rows = inputs(&db, NOW - CONTROL_WINDOW).await;
    let rule = JoinRule::parse(NAME_RULE, 1000000).unwrap();
    let compound = JoinRule::parse(
        "emoji_v1:-100111:name:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa+bio_destination",
        1000000,
    )
    .unwrap();
    assert_eq!(activation_support(rule, &rows).2, 1);
    assert_eq!(activation_support(compound, &rows).2, 0);
    assert_eq!(crate::join_rules::emoji_progress(&rows, CHAT)[0].unwrap().trusted, 5);
    assert!(!promote(&db).await);
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac='' WHERE user_id=26",
    )
    .await;
    assert!(promote(&db).await);
    run(
        &db,
        "UPDATE learner_control_profiles SET name_emoji_hmac='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
        WHERE user_id=26",
    )
    .await;
    assert!(!eligible(&db, CHAT, 99).await);
    run(
        &db,
        "INSERT INTO bans(chat_id,user_id,banned_at,by_id) VALUES(-100111,26,3999999,81)",
    )
    .await;
    let rows = inputs(&db, NOW - CONTROL_WINDOW).await;
    assert!(!rows.iter().any(|r| r.user == 26 && r.at == NOW - 100));
    run(
        &db,
        "DELETE FROM bans WHERE user_id=26;
        UPDATE learner_control_profiles SET observed_at=4000001 WHERE user_id=26",
    )
    .await;
    assert!(eligible(&db, CHAT, 99).await);
}

#[tokio::test]
async fn an_active_only_member_can_veto_known_traits_without_increasing_any_floor() {
    let db = control_fixture().await;
    run(&db,
        "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,is_admin,first_post_at,last_post_at,updated_at,expires_at)
           VALUES(-100111,61,1,3999700,0,3999780,3999800,3999800,4086200),
                 (-100222,61,1,3999700,0,3999780,3999800,3999800,4086200);
         INSERT INTO members(chat_id,user_id,joined_at,source,updated_at)
           SELECT chat_id,user_id,joined_at,'join',updated_at FROM learner_member_features WHERE user_id=61;
         INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at)
           VALUES(-100111,61,1,3999800),(-100222,61,1,3999800);
         INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
           VALUES('release61','direct',-100111,61,'passed',3999700,3999800,3999760,'admin:81');
         UPDATE learner_member_features SET verified=1 WHERE chat_id=-100111 AND user_id=61;
         INSERT INTO learner_control_profiles(chat_id,user_id,episode,observed_at,name_emoji_hmac,has_username,
             is_premium,name_kind,name_script,name_styled)
           VALUES(-100222,61,1,3999900,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',0,0,'other','cjk',0);"
    ).await;
    assert!(promote(&db).await);
    assert!(eligible(&db, CHAT, 99).await);
    run(
        &db,
        "INSERT INTO learner_control_profiles(chat_id,user_id,episode,observed_at,name_emoji_hmac,has_username,
             is_premium,name_kind,name_script,name_styled)
           VALUES(-100111,61,1,3999900,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',0,0,'other','cjk',0),
                 (-100111,61,1,3999990,'',0,0,'other','cjk',0);",
    )
    .await;
    let rows = inputs(&db, NOW - CONTROL_WINDOW).await;
    let sampled = rows
        .iter()
        .find(|r| r.user == 61 && r.chat == CHAT && r.at == 3999900)
        .unwrap();
    assert!(sampled.veto_only_passer);
    let photo = JoinRule::parse(
        "emoji_v1:-100111:name:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa+no_avatar",
        1000000,
    )
    .unwrap();
    assert_eq!(photo.matches(&sampled.traits), None);
    let name = JoinRule::parse(NAME_RULE, 1000000).unwrap();
    assert_eq!(activation_support(name, &rows), (5, 31, 1));
    assert!(!eligible(&db, CHAT, 99).await);
    run(
        &db,
        "UPDATE learner_member_features SET flagged_at=3999999 WHERE chat_id=-100111 AND user_id=61",
    )
    .await;
    assert!(eligible(&db, CHAT, 99).await);
}

#[tokio::test]
async fn supplemental_data_triggers_a_recheck_without_changing_ordinary_mining() {
    let db = control_fixture().await;
    // Only ordinary proposals compete for the existing three slots. The
    // supplemental profiles would veto these proposals if they leaked in.
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac=NULL,join_status_rule=NULL,
        join_profile_fetched_at=joined_at+1,join_is_premium=1,
        join_bio_flags=CASE WHEN user_id<=5 THEN 3 ELSE 0 END",
    )
    .await;
    let mine = |data: &crate::db::join_rules::Inputs| {
        let (proposals, diagnostics) = crate::join_rules::mine(&data.episodes, 1000000, &data.existing, &data.stored);
        let results: Vec<_> = proposals
            .into_iter()
            .map(|p| (p.rule.key(), serde_json::to_value(p.counts).unwrap()))
            .collect();
        assert!(!results.is_empty());
        (results, diagnostics)
    };
    let sampled = db
        .join_rule_inputs(settings(), NOW - CONTROL_WINDOW, NOW)
        .await
        .unwrap();
    run(&db, "DELETE FROM learner_control_profiles").await;
    let original = db
        .join_rule_inputs(settings(), NOW - CONTROL_WINDOW, NOW)
        .await
        .unwrap();
    assert_ne!(sampled.fingerprint, original.fingerprint);
    assert_eq!(mine(&sampled), mine(&original));
    let rule = JoinRule::parse("bio_destination+premium", 1000000).unwrap();
    assert_eq!(activation_support(rule, &sampled.episodes), (5, 31, 0));
    assert_eq!(activation_support(rule, &original.episodes), (5, 31, 0));
}
