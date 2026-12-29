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

// Start with a real promotion. The active sibling write uses the same path as
// record_join_rule_ban, and the session transition must open the holdout review.
async fn enter_holdout(db: &Db, hits: i64, raise_floor: bool) {
    use crate::db::Transition;
    use crate::learner_features::Event;
    db.call(move |c| c.execute("DELETE FROM join_rule_hits WHERE user_id>100+?1", [hits]))
        .await
        .unwrap();
    assert!(promote(db).await);
    db.call(|c| crate::db::join_rules::record_join_rule_shadows(c, vec![1], CHAT, 199, NOW + 1, true))
        .await
        .unwrap();
    let page = db.join_rule_page(0, 1).await.unwrap();
    assert_eq!(page[0].state, "active");
    assert_eq!(page[0].shadow_accounts, hits);
    if raise_floor {
        // A high-water mark of sixty requires ten mature passers and four hits.
        run(
            db,
            "UPDATE join_rule_activity SET speakers=60,passers=60 WHERE hour=4000000/3600-1",
        )
        .await;
    }
    let key = [42; 32];
    let user = (300..1000)
        .find(|&id| crate::join_rules::is_holdout(&key, CHAT, id))
        .unwrap();
    db.call(move |c| {
        c.execute(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,is_admin,joined_at,direct_gate_at,
            join_has_username,join_name_emoji_hmac,updated_at,expires_at)
            VALUES(?1,?2,1,0,?3,?3,0,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',?3,?3+2592000)",
            params![CHAT, user, NOW + 10],
        )?;
        c.execute(
            "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at)
            VALUES('holdout','direct',?1,?2,'pending',?3,?3+120)",
            params![CHAT, user, NOW + 10],
        )
    })
    .await
    .unwrap();
    assert!(
        db.select_join_rule_ban(key, &[1], "holdout", CHAT, user, NOW + 11)
            .await
            .unwrap()
            .is_none()
    );
    let passed = Transition {
        now: Some(NOW + 20),
        reason: Some("cap_ok"),
        ..Transition::to("passed")
    };
    assert_eq!(
        db.transition_with_holdouts("holdout", passed, None).await.unwrap(),
        (true, vec![1])
    );
    db.capture_join_rule_event(CHAT, user, NOW + 20, Event::Verified, 1000000)
        .await
        .unwrap();
    db.record_join_rule_hits(vec![1], CHAT, 198, NOW + 21).await.unwrap();
    let page = db.join_rule_page(0, 1).await.unwrap();
    assert_eq!(page[0].state, "shadow");
    assert_eq!(page[0].shadow_accounts, hits);
    db.record_ban(CHAT, user, "alice", None, NOW + 30, Some(81))
        .await
        .unwrap();
    db.capture_join_rule_event(CHAT, user, NOW + 30, Event::Outcome("admin_kick"), 1000000)
        .await
        .unwrap();
}

#[tokio::test]
async fn holdouts_require_strict_removals_and_fresh_baseline_support() {
    let db = fixture().await;
    enter_holdout(&db, 10, false).await;
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac=NULL WHERE user_id=6",
    )
    .await;
    assert!(
        db.advance_holdout_reviews(settings(), NOW + 40)
            .await
            .unwrap()
            .resumed
            .is_empty()
    );
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac='' WHERE user_id=6;
         UPDATE sessions SET created_at=4000009 WHERE sid='holdout'",
    )
    .await;
    assert!(
        db.advance_holdout_reviews(settings(), NOW + 41)
            .await
            .unwrap()
            .resumed
            .is_empty()
    );
    run(&db, "UPDATE sessions SET created_at=4000010 WHERE sid='holdout'").await;
    assert_eq!(
        db.advance_holdout_reviews(settings(), NOW + 42).await.unwrap().resumed,
        [1]
    );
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
    // Trusted 26 and mature 31 also have independently credited posts.
    // User 6 qualifies twice as a baseline member and counts once.
    assert_eq!(
        (name.accounts, name.baseline, name.trusted, name.mature),
        (5, 22, 5, 31)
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
    assert!(eligible(&db, CHAT, 6).await);
    assert!(!eligible(&db, CHAT, 26).await);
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
    // Recent activity qualifies independently of the original first-post window.
    assert!(
        inputs(&db, NOW - DAY)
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
    assert_eq!(partial.baseline, 21);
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
async fn recent_release_only_vetoes_while_a_credited_speaker_retains_the_veto_and_adds_a_baseline() {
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
    assert!(
        !rows
            .iter()
            .any(|r| r.chat == CHAT && r.user == 61 && r.at == 3999900 && r.cohort == Cohort::Baseline)
    );
    // The other group has normal credit and no fresh release. Both roles survive.
    assert!(
        rows.iter()
            .any(|r| r.chat == OTHER && r.user == 61 && r.cohort == Cohort::Baseline)
    );
    assert!(
        rows.iter()
            .any(|r| r.chat == OTHER && r.user == 61 && r.veto_only_passer)
    );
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
        let (proposals, diagnostics) =
            crate::join_rules::mine(&data.episodes, 1000000, &data.existing, &data.stored, &data.activity);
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

#[tokio::test]
async fn trusted_upgrade_keeps_the_credited_entrant_in_the_emoji_baseline() {
    let db = fixture().await;
    let before = inputs(&db, NOW - CONTROL_WINDOW).await;
    assert_eq!(
        crate::join_rules::emoji_progress(&before, CHAT)[0].unwrap().baseline,
        20
    );
    run(
        &db,
        "INSERT INTO members(chat_id,user_id,joined_at,source,updated_at)
             SELECT chat_id,user_id,joined_at,'join',3999950 FROM learner_member_features WHERE user_id=6;
         INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at) VALUES(-100111,6,3,3999950);
         UPDATE learner_member_features SET last_post_at=3999950,join_profile_fetched_at=joined_at+20,
             join_is_premium=0,join_name_kind='other',join_name_script='cjk',join_name_styled=0,
             join_bio_flags=0,join_bio_has_confirmed_destination=0,join_pchat_flags=0,join_photo_bucket='0'
             WHERE user_id=6;",
    )
    .await;
    let after = inputs(&db, NOW - CONTROL_WINDOW).await;
    let name = crate::join_rules::emoji_progress(&after, CHAT)[0].unwrap();
    assert_eq!((name.baseline, name.trusted, name.mature), (20, 6, 30));
    assert!(promote(&db).await);
    assert!(eligible(&db, CHAT, 99).await);
    // The remaining five trusted accounts suffice, but there are only nineteen other speakers.
    assert!(!eligible(&db, CHAT, 6).await);
    run(
        &db,
        "UPDATE member_meta SET last_clean_at=NULL WHERE user_id=6;
        UPDATE learner_member_features SET last_post_at=first_post_at WHERE user_id=6;",
    )
    .await;
    assert!(!eligible(&db, CHAT, 99).await);
    let silent = inputs(&db, NOW - CONTROL_WINDOW).await;
    assert_eq!(
        crate::join_rules::emoji_progress(&silent, CHAT)[0].unwrap().baseline,
        19
    );
}

#[tokio::test]
async fn old_first_post_still_uses_the_mining_window_without_independent_activity() {
    let db = control_fixture().await;
    run(
        &db,
        "UPDATE member_meta SET clean_msgs=0,last_clean_at=NULL WHERE user_id=6;
        UPDATE learner_member_features SET last_post_at=first_post_at WHERE user_id=6;",
    )
    .await;
    for (age, credited) in [(DAY, false), (3 * DAY, true)] {
        let rows = inputs(&db, NOW - age).await;
        assert_eq!(
            rows.iter().any(|r| r.user == 6 && r.cohort == Cohort::Baseline),
            credited
        );
        assert!(
            rows.iter()
                .any(|r| r.user == 6 && r.cohort == Cohort::Passer && !r.veto_only_passer)
        );
    }
}

#[tokio::test]
async fn one_speaker_can_have_three_separate_observations_but_never_mix_them_across_time_or_rejoins() {
    let db = control_fixture().await;
    run(&db,r#"UPDATE learner_member_features SET join_name_emoji_hmac='',join_status_rule=0,
        join_profile_fetched_at=joined_at+5,join_bio_flags=0,
        profile_fetch_kind='sample',profile_sampled_at=3999100,profile_fetched_at=3999100,
        join_control_profile='{"identity_at":3999100,"has_username":1,"name_emoji_hmac":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","status_rule":null,"bio_flags":3}'
        WHERE user_id=26;
        UPDATE member_meta SET last_clean_at=3999950 WHERE user_id=26;"#).await;
    let rows = inputs(&db, NOW - CONTROL_WINDOW).await;
    let observations: Vec<_> = rows
        .iter()
        .filter(|r| r.user == 26 && r.cohort == Cohort::Baseline)
        .collect();
    assert_eq!(observations.len(), 3);
    assert_eq!(crate::join_rules::emoji_progress(&rows, CHAT)[0].unwrap().baseline, 22);
    let name = JoinRule::parse(NAME_RULE, 1000000).unwrap();
    assert!(observations.iter().all(|r| name.matches(&r.traits) == Some(false)));
    let status = JoinRule::parse("emoji_v1:-100111:status:1+no_username", 1000000).unwrap();
    assert_eq!(
        status.matches(&observations.iter().find(|r| r.at == 3999100).unwrap().traits),
        None
    );
    assert_eq!(
        status.matches(&observations.iter().find(|r| r.at == 3999900).unwrap().traits),
        Some(false)
    );
    run(&db,"INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,is_admin,last_post_at,updated_at,expires_at)
        VALUES(-100111,26,2,3999960,0,3999990,3999990,4086200);
        UPDATE members SET joined_at=3999960 WHERE user_id=26;
        UPDATE member_meta SET last_clean_at=3999990 WHERE user_id=26;").await;
    assert!(
        !inputs(&db, NOW - CONTROL_WINDOW)
            .await
            .iter()
            .any(|r| r.user == 26 && r.cohort == Cohort::Baseline)
    );
}

#[tokio::test]
async fn a_legacy_two_day_span_only_vetoes_until_independent_credit_is_available() {
    let db = fixture().await;
    run(
        &db,
        "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,
        join_name_emoji_hmac,join_has_username,updated_at,expires_at)
        VALUES(-100111,61,1,3700000,3700000,0,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',0,3999990,4086200);
        INSERT INTO members(chat_id,user_id,joined_at,source,updated_at) VALUES(-100111,61,3700000,'join',3999990);",
    )
    .await;
    assert!(promote(&db).await);
    assert!(eligible(&db, CHAT, 99).await);
    run(
        &db,
        "UPDATE learner_member_features SET first_post_at=3800000,last_post_at=3972800 WHERE user_id=61",
    )
    .await;
    let rows = inputs(&db, NOW - CONTROL_WINDOW).await;
    assert!(rows.iter().any(|r| r.user == 61 && r.veto_only_passer));
    assert!(
        rows.iter()
            .filter(|r| r.user == 61)
            .all(|r| r.cohort == Cohort::Passer && r.veto_only_passer)
    );
    let counts = crate::join_rules::emoji_progress(&rows, CHAT)[0].unwrap();
    assert_eq!((counts.baseline, counts.trusted, counts.mature), (20, 5, 30));
    assert!(!eligible(&db, CHAT, 99).await);
    run(
        &db,
        "UPDATE learner_member_features SET edit_count_bkt=1 WHERE user_id=61",
    )
    .await;
    assert!(eligible(&db, CHAT, 99).await);
    run(
        &db,
        "UPDATE learner_member_features SET edit_count_bkt=0,flagged_at=3999999 WHERE user_id=61",
    )
    .await;
    assert!(eligible(&db, CHAT, 99).await);
    run(
        &db,
        "UPDATE learner_member_features SET flagged_at=NULL WHERE user_id=61;
        INSERT INTO learner_control_activity(chat_id,user_id,episode,day,first_at,last_at)
        VALUES(-100111,61,1,3800000/86400,3800000,3800000),
              (-100111,61,1,3972800/86400,3972800,3972800);",
    )
    .await;
    let credited = inputs(&db, NOW - CONTROL_WINDOW).await;
    assert!(credited.iter().any(|r| r.user == 61 && r.cohort == Cohort::Baseline));
    assert_eq!(
        crate::join_rules::emoji_progress(&credited, CHAT)[0].unwrap().baseline,
        21
    );
    assert!(!eligible(&db, CHAT, 99).await);
    run(
        &db,
        "INSERT INTO learner_control_activity(chat_id,user_id,episode,day,blocked_at)
        VALUES(-100111,61,1,3886400/86400,3886400)",
    )
    .await;
    let blocked = inputs(&db, NOW - CONTROL_WINDOW).await;
    assert!(!blocked.iter().any(|r| r.user == 61 && r.cohort == Cohort::Baseline));
    assert!(blocked.iter().any(|r| r.user == 61 && r.veto_only_passer));
    assert!(!eligible(&db, CHAT, 99).await);
    // Aging out of the added baseline also makes this recent speaker a
    // veteran. The existing trusted cohort must still veto the exact match.
    run(
        &db,
        "DELETE FROM learner_control_activity WHERE user_id=61 AND blocked_at IS NOT NULL;
        UPDATE learner_member_features SET joined_at=1407999,direct_gate_at=1407999 WHERE user_id=61;
        UPDATE members SET joined_at=1407999 WHERE user_id=61;",
    )
    .await;
    let aged = inputs(&db, NOW - CONTROL_WINDOW).await;
    let rule = JoinRule::parse(NAME_RULE, 1000000).unwrap();
    assert!(!aged.iter().any(|r| r.user == 61 && r.cohort == Cohort::Baseline));
    assert!(
        aged.iter()
            .any(|r| r.user == 61 && r.cohort == Cohort::Trusted && rule.matches(&r.traits) == Some(true))
    );
    assert_eq!(activation_support(rule, &aged), (5, 30, 1));
    assert!(!eligible(&db, CHAT, 99).await);
}

#[tokio::test]
async fn a_supplemental_legacy_veto_expires_when_the_original_join_has_no_known_emoji() {
    let db = fixture().await;
    run(&db,
        "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,is_admin,first_post_at,last_post_at,updated_at,expires_at)
           VALUES(-100111,61,1,1407999,0,3800000,3972800,3999990,4086200);
         INSERT INTO members(chat_id,user_id,joined_at,source,updated_at) VALUES(-100111,61,1407999,'join',3999990);"
    ).await;
    assert!(promote(&db).await);
    run(
        &db,
        "INSERT INTO learner_control_profiles(chat_id,user_id,episode,observed_at,name_emoji_hmac,has_username,
             is_premium,name_kind,name_script,name_styled)
           VALUES(-100111,61,1,1408001,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',0,0,'other','cjk',0);",
    )
    .await;
    assert!(!eligible(&db, CHAT, 99).await);
    let current = inputs(&db, NOW - CONTROL_WINDOW).await;
    assert!(
        current
            .iter()
            .any(|r| r.user == 61 && r.cohort == Cohort::Passer && r.veto_only_passer)
    );
    assert!(!current.iter().any(|r| r.user == 61 && r.cohort == Cohort::Baseline));
    run(
        &db,
        "UPDATE learner_control_profiles SET observed_at=1408000 WHERE user_id=61",
    )
    .await;
    assert!(eligible(&db, CHAT, 99).await);
    assert!(
        !inputs(&db, NOW - CONTROL_WINDOW)
            .await
            .iter()
            .any(|r| r.user == 61 && (r.cohort == Cohort::Baseline || r.veto_only_passer))
    );
}

async fn activity_history(db: &Db, chat: i64, population: i64) {
    db.call(move |conn| {
        conn.execute(
            "WITH RECURSIVE samples(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM samples WHERE n<72)
             INSERT INTO join_rule_activity(chat_id,hour,sampled_at,speakers,passers)
             SELECT ?1,?2/3600-n,?2-3600*n,?3,?3 FROM samples",
            params![chat, NOW, population],
        )
    })
    .await
    .unwrap();
}

// Keep the population independent of the fraction with an observed emoji field.
// A 72-hour peak of 51 speakers and passers requires 13 and 9 known controls.
async fn small_group() -> Db {
    let db = fixture().await;
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac=NULL
                WHERE user_id BETWEEN 19 AND 25 OR user_id>39;",
    )
    .await;
    activity_history(&db, CHAT, 51).await;
    db
}

#[tokio::test]
async fn enforced_floors_are_local_and_persist_without_relaxing_ordinary_or_legacy_checks() {
    let db = small_group().await;
    activity_history(&db, OTHER, 500).await;
    run(&db,"DELETE FROM join_rule_hits WHERE user_id>103;
        UPDATE learner_member_features SET join_has_username=NULL WHERE user_id=39;
        INSERT INTO learner_member_features(chat_id,user_id,episode,is_admin,joined_at,first_post_at,updated_at,expires_at)
        VALUES(-100222,99,1,0,3999000,3999100,3999100,4100000);
        INSERT INTO members(chat_id,user_id,joined_at,source,updated_at) VALUES(-100222,99,3999000,'join',3999100);
        INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
        SELECT 2,'bio_destination+premium',cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal
        FROM join_rules WHERE id=1;
        INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
        SELECT 3,replace(traits,'-100111','-100222'),cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal
        FROM join_rules WHERE id=1;").await;
    assert!(!promote(&db).await);
    let checks = db.join_rule_activation_status().await.unwrap();
    assert_eq!(checks.len(), 3);
    assert_eq!(
        (
            checks[0].floors.baseline,
            checks[0].floors.mature,
            checks[0].mature_passers
        ),
        (13, 9, 8)
    );
    assert!(checks[0].blocking_reasons().any(|reason| reason == "mature_passers"));
    assert_eq!((checks[1].floors.baseline, checks[1].floors.mature), (20, 30));
    assert_eq!((checks[2].floors.baseline, checks[2].floors.mature), (20, 30));
    run(
        &db,
        "UPDATE join_rule_activation_checks SET required_baseline=NULL,required_mature=NULL WHERE rule_id=1",
    )
    .await;
    let old = db.join_rule_activation_status().await.unwrap();
    assert_eq!((old[0].floors.baseline, old[0].floors.mature), (20, 30));
    run(
        &db,
        "UPDATE learner_member_features SET join_has_username=0 WHERE user_id=39;
        UPDATE learner_member_features SET join_has_username=NULL WHERE user_id=18",
    )
    .await;
    assert!(!promote(&db).await);
    let checks = db.join_rule_activation_status().await.unwrap();
    assert_eq!(
        (
            checks[0].floors.baseline,
            checks[0].floors.mature,
            checks[0].mature_passers
        ),
        (13, 9, 9)
    );
    assert!(checks[0].blocking_reasons().any(|reason| reason == "emoji_support"));
    run(
        &db,
        "UPDATE learner_member_features SET join_has_username=0 WHERE user_id=18;
        UPDATE learner_member_features SET join_has_username=NULL WHERE user_id=30",
    )
    .await;
    assert!(!promote(&db).await);
    run(
        &db,
        "UPDATE learner_member_features SET join_has_username=0 WHERE user_id=30",
    )
    .await;
    assert!(matches!(
        db.early_activate_join_rule(settings(), 1, NOW).await.unwrap(),
        ActivationResult::Reobserve
    ));
    let ready = db.advance_join_rule_lifecycle(settings(), NOW, true).await.unwrap();
    assert_eq!(ready.activated.len(), 1);
    assert_eq!(ready.activated[0].hits, 3);
    assert_eq!(
        (ready.activated[0].floors.baseline, ready.activated[0].floors.mature),
        (13, 9)
    );
    assert!(eligible(&db, CHAT, 99).await);
    assert!(!eligible(&db, OTHER, 99).await);
    for user in [5, 18, 30, 39] {
        assert!(!eligible(&db, CHAT, user).await);
    }
    // A manual release remains a veto even when the account is too recent to count.
    run(&db,"UPDATE learner_member_features SET join_name_emoji_hmac='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
             joined_at=3999920,direct_gate_at=3999920,updated_at=3999999,verified=1 WHERE user_id=40;
        UPDATE sessions SET reason='admin:81',created_at=3999920,expires_at=4000060,decided_at=3999999 WHERE user_id=40;").await;
    assert!(!eligible(&db, CHAT, 99).await);
    assert!(!promote(&db).await);
    assert_eq!(
        db.join_rule_page(0, 3)
            .await
            .unwrap()
            .iter()
            .find(|r| r.id == 1)
            .unwrap()
            .state,
        "shadow"
    );
}

#[tokio::test]
async fn an_active_rule_rechecks_missing_evidence_and_incomplete_activity_history() {
    let db = small_group().await;
    assert!(promote(&db).await);
    assert!(eligible(&db, CHAT, 99).await);
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac=NULL WHERE user_id=39",
    )
    .await;
    assert!(!eligible(&db, CHAT, 99).await);
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac='' WHERE user_id=39",
    )
    .await;
    assert!(eligible(&db, CHAT, 99).await);
    run(
        &db,
        "DELETE FROM join_rule_activity WHERE chat_id=-100111 AND hour=4000000/3600-36",
    )
    .await;
    assert!(!eligible(&db, CHAT, 99).await);
    assert!(!promote(&db).await);
    assert_eq!(db.join_rule_page(0, 1).await.unwrap()[0].state, "shadow");
    assert!(!promote(&db).await);
    let checks = db.join_rule_activation_status().await.unwrap();
    assert_eq!((checks[0].floors.baseline, checks[0].floors.mature), (20, 30));
}

#[tokio::test]
async fn holdout_resume_requires_the_enforced_high_water_mark() {
    let db = small_group().await;
    enter_holdout(&db, 3, false).await;
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac=NULL WHERE user_id=39",
    )
    .await;
    assert!(
        db.advance_holdout_reviews(settings(), NOW + 40)
            .await
            .unwrap()
            .resumed
            .is_empty()
    );
    let checks = db.join_rule_activation_status().await.unwrap();
    assert_eq!((checks[0].floors.mature, checks[0].mature_passers), (9, 8));
    assert_eq!((checks[0].shadow_age, checks[0].hits), (4 * DAY, 3));
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac='' WHERE user_id=39",
    )
    .await;
    assert_eq!(
        db.advance_holdout_reviews(settings(), NOW + 41).await.unwrap().resumed,
        [1]
    );
    assert!(
        db.call(|c| eligible_emoji_ban(c, &settings(), 1, CHAT, 99, NOW + 42))
            .await
            .unwrap()
    );
    // A larger recent population applies immediately even if the live count has since fallen.
    run(
        &db,
        "UPDATE join_rule_activity SET speakers=500,passers=500
             WHERE chat_id=-100111 AND hour=4000000/3600-1;",
    )
    .await;
    assert!(
        !db.call(|c| eligible_emoji_ban(c, &settings(), 1, CHAT, 99, NOW + 43))
            .await
            .unwrap()
    );
    assert!(
        db.advance_join_rule_lifecycle(settings(), NOW + 44, true)
            .await
            .unwrap()
            .activated
            .is_empty()
    );
    assert_eq!(db.join_rule_page(0, 1).await.unwrap()[0].state, "shadow");
}

#[tokio::test]
async fn holdout_does_not_reclassify_active_or_paused_hits_as_original_observations() {
    for (hits, raise, can_resume) in [(3, false, true), (3, true, false), (4, true, true)] {
        let db = fixture().await;
        activity_history(&db, CHAT, 51).await;
        enter_holdout(&db, hits, raise).await;
        let changes = db.advance_holdout_reviews(settings(), NOW + 40).await.unwrap();
        assert_eq!(changes.resumed.contains(&1), can_resume);
        let page = db.join_rule_page(0, 1).await.unwrap();
        assert_eq!(page[0].shadow_accounts, hits);
        assert_eq!(page[0].state, if can_resume { "active" } else { "shadow" });
        let saved = db
            .call(|c| crate::db::join_rules::lifecycle::promotion_observation(c, 1))
            .await
            .unwrap();
        assert_eq!(saved, Some((4 * DAY, hits)));
        assert_eq!(
            db.call(|c| eligible_emoji_ban(c, &settings(), 1, CHAT, 99, NOW + 41))
                .await
                .unwrap(),
            can_resume
        );
        if !can_resume {
            let checks = db.join_rule_activation_status().await.unwrap();
            assert_eq!(checks[0].floors.shadow_accounts(), 4);
            assert_eq!(checks[0].blocking_reasons().collect::<Vec<_>>(), ["shadow_hits"]);
            assert_eq!(
                db.advance_holdout_reviews(settings(), NOW + 20 + DAY)
                    .await
                    .unwrap()
                    .suspended,
                [1]
            );
            assert!(db.reobserve_join_rule(1, NOW + 21 + DAY).await.unwrap());
            assert_eq!(db.join_rule_page(0, 1).await.unwrap()[0].shadow_accounts, 0);
        }
    }
}

#[tokio::test]
async fn a_legacy_holdout_without_its_promotion_assessment_cannot_resume() {
    let db = small_group().await;
    enter_holdout(&db, 3, false).await;
    run(&db, "DELETE FROM join_rule_activation_checks WHERE rule_id=1").await;
    assert!(
        db.advance_holdout_reviews(settings(), NOW + 40)
            .await
            .unwrap()
            .resumed
            .is_empty()
    );
    assert_eq!(db.join_rule_page(0, 1).await.unwrap()[0].state, "shadow");
    assert_eq!(
        db.advance_holdout_reviews(settings(), NOW + 20 + DAY)
            .await
            .unwrap()
            .suspended,
        [1]
    );
}

#[tokio::test]
async fn a_previous_resume_cannot_replace_the_initial_observation_and_idle_resets_its_origin() {
    for legacy in [false, true] {
        let db = small_group().await;
        enter_holdout(&db, 3, false).await;
        assert_eq!(
            db.advance_holdout_reviews(settings(), NOW + 40).await.unwrap().resumed,
            [1]
        );
        let at = if legacy {
            // Older versions re-counted hits right up to the resumption timestamp.
            run(
                &db,
                "UPDATE join_rule_activation_checks SET shadow_age=shadow_age+40,hits=5",
            )
            .await;
            assert!(
                !db.call(|c| eligible_emoji_ban(c, &settings(), 1, CHAT, 99, NOW + 41))
                    .await
                    .unwrap()
            );
            NOW + 41
        } else {
            NOW + 15 * DAY
        };
        let changes = db.advance_join_rule_lifecycle(settings(), at, true).await.unwrap();
        assert_eq!(changes.idle.contains(&1), !legacy);
        assert_eq!(db.join_rule_page(0, 1).await.unwrap()[0].state, "shadow");
        assert!(
            db.call(|conn| conn.query_row(
                "SELECT holdout_active_since IS NULL FROM join_rules WHERE id=1",
                [],
                |r| r.get::<_, bool>(0)
            ))
            .await
            .unwrap()
        );
    }
}

#[tokio::test]
async fn pending_ban_uses_the_live_population_before_excluding_the_subject() {
    use crate::db::join_rules::enforcement::SelectedJoinRuleBan;
    let db = fixture().await;
    activity_history(&db, CHAT, 48).await;
    // The 49th speaker raises the live baseline requirement from 12 to 13.
    // Only thirteen of those speakers have known name emoji, including user 18.
    run(&db,"UPDATE learner_member_features SET join_name_emoji_hmac=NULL
             WHERE user_id BETWEEN 19 AND 25 OR user_id>39;
        WITH RECURSIVE speakers(id) AS (VALUES(200) UNION ALL SELECT id+1 FROM speakers WHERE id<228)
        INSERT INTO learner_member_features(chat_id,user_id,episode,is_admin,joined_at,first_post_at,updated_at,expires_at)
            SELECT -100111,id,1,0,3999000,3999100,3999100,4100000 FROM speakers;
        INSERT INTO members(chat_id,user_id,joined_at,source,updated_at)
            SELECT chat_id,user_id,joined_at,'join',updated_at FROM learner_member_features WHERE first_post_at IS NOT NULL;").await;
    let changes = db.advance_join_rule_lifecycle(settings(), NOW, true).await.unwrap();
    assert_eq!(changes.activated[0].floors.baseline, 13);
    let selection = SelectedJoinRuleBan {
        rule_id: 1,
        siblings: vec![],
        observed_at: NOW,
    };
    let begin = |user| db.begin_join_rule_ban(&selection, settings(), (CHAT, user), NOW, (NOW, 1), None);
    assert!(begin(18).await.unwrap().is_none());
    assert!(!db.has_pending_join_rule_ban(CHAT, 18).await.unwrap());
    assert!(begin(99).await.unwrap().is_some());
    run(
        &db,
        "ALTER TABLE join_rule_activity RENAME COLUMN speakers TO missing_speakers",
    )
    .await;
    // A missing activity column cannot make 13/9 sufficient. The same
    // pending-ban path still works with all of the original evidence.
    assert!(begin(98).await.unwrap().is_none());
    assert!(!db.has_pending_join_rule_ban(CHAT, 98).await.unwrap());
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac='' WHERE join_name_emoji_hmac IS NULL",
    )
    .await;
    assert!(begin(97).await.unwrap().is_some());
    assert!(db.has_pending_join_rule_ban(CHAT, 97).await.unwrap());
}

#[tokio::test]
async fn minimum_dynamic_baseline_still_requires_ten_known_accounts() {
    let db = fixture().await;
    activity_history(&db, CHAT, 30).await;
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac=NULL
             WHERE user_id BETWEEN 15 AND 25 OR user_id>38",
    )
    .await;
    assert!(!promote(&db).await);
    let checks = db.join_rule_activation_status().await.unwrap();
    assert_eq!(
        (
            checks[0].floors.baseline,
            checks[0].floors.mature,
            checks[0].mature_passers
        ),
        (10, 8, 8)
    );
    assert!(checks[0].blocking_reasons().any(|reason| reason == "emoji_support"));
    run(
        &db,
        "UPDATE learner_member_features SET join_name_emoji_hmac='' WHERE user_id=15",
    )
    .await;
    assert!(promote(&db).await);
    assert!(eligible(&db, CHAT, 99).await);
    assert!(!eligible(&db, CHAT, 38).await);
    assert!(!eligible(&db, CHAT, 15).await);
}

#[tokio::test]
async fn dynamic_reobservation_needs_three_distinct_local_hits_after_the_boundary_and_72_hours() {
    let db = small_group().await;
    let start = NOW - 3 * DAY + 1;
    run(
        &db,
        "UPDATE join_rule_hits SET first_at=3740800,last_at=3740800;
        UPDATE join_rules SET state='suspended',state_changed_at=3740800 WHERE id=1;",
    )
    .await;
    assert!(db.reobserve_join_rule(1, start).await.unwrap());
    db.record_join_rule_hits(vec![1], CHAT, 103, start).await.unwrap();
    for (chat, user) in [(CHAT, 101), (CHAT, 101), (OTHER, 103), (CHAT, 102)] {
        db.record_join_rule_hits(vec![1], chat, user, start + 1).await.unwrap();
    }
    assert!(!promote(&db).await);
    let checks = db.join_rule_activation_status().await.unwrap();
    assert_eq!((checks[0].hits, checks[0].floors.shadow_accounts()), (2, 3));
    assert_eq!(
        checks[0].blocking_reasons().collect::<Vec<_>>(),
        ["shadow_time", "shadow_hits"]
    );
    db.record_join_rule_hits(vec![1], CHAT, 103, start + 2).await.unwrap();
    assert!(!promote(&db).await);
    let checks = db.join_rule_activation_status().await.unwrap();
    assert_eq!(checks[0].blocking_reasons().collect::<Vec<_>>(), ["shadow_time"]);
    let changes = db.advance_join_rule_lifecycle(settings(), NOW + 1, true).await.unwrap();
    assert_eq!(changes.activated.len(), 1);
    let evidence = &changes.activated[0];
    assert_eq!((evidence.hits, evidence.shadow_age), (3, 3 * DAY));
    let rate = db
        .call(|c| {
            c.query_row("SELECT shadow_hourly_rate FROM join_rules WHERE id=1", [], |r| {
                r.get::<_, f64>(0)
            })
        })
        .await
        .unwrap();
    assert!((rate - 3.0 / 72.0).abs() < f64::EPSILON);
}

#[tokio::test]
async fn ordinary_rules_still_require_ten_shadow_accounts_in_a_small_group() {
    let db = fixture().await;
    activity_history(&db, CHAT, 51).await;
    run(
        &db,
        "UPDATE join_rules SET traits='bio_destination+premium' WHERE id=1;
        UPDATE learner_member_features SET join_profile_fetched_at=joined_at+1,join_is_premium=1,
            join_bio_flags=CASE WHEN user_id<=5 THEN 3 ELSE 0 END;
        DELETE FROM join_rule_hits WHERE user_id=110;",
    )
    .await;
    assert!(!promote(&db).await);
    let checks = db.join_rule_activation_status().await.unwrap();
    assert_eq!((checks[0].hits, checks[0].floors.shadow_accounts()), (9, 10));
    assert_eq!(checks[0].blocking_reasons().collect::<Vec<_>>(), ["shadow_hits"]);
    db.record_join_rule_hits(vec![1], CHAT, 110, NOW).await.unwrap();
    assert!(promote(&db).await);
}

#[tokio::test]
async fn rising_shadow_floor_blocks_pending_bans_before_the_next_lifecycle_check() {
    use crate::db::join_rules::enforcement::SelectedJoinRuleBan;
    // All 20 baseline accounts and all 30 mature passers remain available.
    let db = fixture().await;
    activity_history(&db, CHAT, 51).await;
    run(&db, "DELETE FROM join_rule_hits WHERE user_id>103").await;
    assert!(promote(&db).await);
    run(&db, "DELETE FROM join_rule_hits WHERE action='shadow'").await;
    assert!(eligible(&db, CHAT, 99).await);
    // Sibling observations during enforcement cannot be used to change the
    // number of accounts actually observed when this rule was promoted.
    for user in 200..210 {
        db.record_join_rule_hits(vec![1], CHAT, user, NOW + 1).await.unwrap();
    }
    run(
        &db,
        "UPDATE join_rule_activity SET speakers=500,passers=500 WHERE chat_id=-100111",
    )
    .await;
    let selection = SelectedJoinRuleBan {
        rule_id: 1,
        siblings: vec![],
        observed_at: NOW + 2,
    };
    assert!(
        db.begin_join_rule_ban(&selection, settings(), (CHAT, 99), NOW + 2, (NOW + 2, 1), None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!db.has_pending_join_rule_ban(CHAT, 99).await.unwrap());
    assert_eq!(db.join_rule_page(0, 1).await.unwrap()[0].state, "active");
    db.advance_join_rule_lifecycle(settings(), NOW + 2, true).await.unwrap();
    assert_eq!(db.join_rule_page(0, 1).await.unwrap()[0].state, "shadow");
    db.advance_join_rule_lifecycle(settings(), NOW + 3, true).await.unwrap();
    let checks = db.join_rule_activation_status().await.unwrap();
    assert_eq!((checks[0].hits, checks[0].floors.shadow_accounts()), (0, 10));
}

#[tokio::test]
async fn missing_or_stale_promotion_evidence_cannot_be_replaced_by_the_hit_log() {
    for update in [
        "DELETE FROM join_rule_activation_checks",
        "UPDATE join_rule_activation_checks SET shadow_age=shadow_age-1",
    ] {
        let db = fixture().await;
        assert!(promote(&db).await);
        run(&db, update).await;
        assert!(!eligible(&db, CHAT, 99).await);
        assert!(!promote(&db).await);
        assert_eq!(db.join_rule_page(0, 1).await.unwrap()[0].state, "shadow");
    }
}

#[tokio::test]
async fn seeded_goals_are_only_for_new_shadow_progress_and_never_authorize_promotion() {
    const FIRST: i64 = NOW - 4 * 3600;
    let db = fixture().await;
    // Existing posts and passes date back five days. Exactly ten baseline and
    // eight mature users have a known name observation. Only four hours are live.
    run(&db,
        "UPDATE learner_member_features SET expires_at=4604800;
         UPDATE learner_member_features SET joined_at=3568000,direct_gate_at=3568000 WHERE user_id IN (6,31);
         UPDATE learner_member_features SET first_post_at=3568060 WHERE user_id=6;
         UPDATE sessions SET created_at=3568000,decided_at=3568030,expires_at=3568120 WHERE user_id=31;
         UPDATE learner_member_features SET join_name_emoji_hmac=NULL WHERE user_id BETWEEN 16 AND 25 OR user_id>38;
         INSERT INTO members(chat_id,user_id,joined_at,source,updated_at)
             SELECT chat_id,user_id,joined_at,'join',updated_at FROM learner_member_features WHERE first_post_at IS NOT NULL;
         DELETE FROM join_rule_hits;"
    ).await;
    for hour in 0..=4 {
        db.sample_join_activity(settings(), FIRST + hour * 3600).await.unwrap();
    }
    let activity = db
        .call(|conn| crate::db::join_rules::activity::load(conn, &settings(), NOW, Some(CHAT)))
        .await
        .unwrap();
    let group = activity[&CHAT];
    assert_eq!(group.history_since, Some(FIRST));
    assert_eq!(group.hours, 4);
    assert_eq!(
        group.target,
        ControlFloors {
            baseline: 10,
            mature: 8
        }
    );
    assert_eq!(group.enforced, ControlFloors::default());
    for user in 101..104 {
        db.record_join_rule_hits(vec![1], CHAT, user, FIRST + 60).await.unwrap();
    }
    // One second before the first live sample is already too early. Rounding
    // to whole hours would incorrectly show the reduced target for this rule.
    for (since, projected) in [(FIRST - 1, false), (FIRST + 1, true), (FIRST, true)] {
        db.call(move |conn| {
            conn.execute(
                "UPDATE join_rules SET created_at=?1,shadow_since=?1,state_changed_at=?1 WHERE id=1",
                [since],
            )
        })
        .await
        .unwrap();
        assert!(!promote(&db).await);
        let checks = db.join_rule_activation_status().await.unwrap();
        assert_eq!(checks[0].hits, 3);
        if projected {
            assert_eq!(checks[0].floors, group.target);
            assert_eq!(checks[0].blocking_reasons().collect::<Vec<_>>(), ["shadow_time"]);
        } else {
            assert_eq!(checks[0].floors, group.enforced);
            assert!(checks[0].blocking_reasons().any(|reason| reason == "shadow_hits"));
        }
        assert!(matches!(
            db.early_activate_join_rule(settings(), 1, NOW).await.unwrap(),
            ActivationResult::Reobserve
        ));
        assert!(!eligible(&db, CHAT, 99).await);
    }
    // The shadow clock reaches 72 hours while the live population has a gap.
    let deadline = FIRST + 3 * DAY;
    db.sample_join_activity(settings(), deadline).await.unwrap();
    let changes = db
        .advance_join_rule_lifecycle(settings(), deadline, true)
        .await
        .unwrap();
    assert!(changes.activated.is_empty());
    let checks = db.join_rule_activation_status().await.unwrap();
    assert_eq!(checks[0].shadow_age, 3 * DAY);
    assert_eq!(checks[0].floors, ControlFloors::default());
    assert!(checks[0].blocking_reasons().any(|reason| reason == "shadow_hits"));
    assert!(!checks[0].blocking_reasons().any(|reason| reason == "shadow_time"));
}
