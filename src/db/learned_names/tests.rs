use super::*;
use crate::learner_features::DAY;

const CHAT: i64 = -100111;
const NOW: i64 = 4_000_000;
const NAME: &str = "青松雲帆書院";

async fn run(db: &Db, sql: &'static str) {
    db.call(move |conn| conn.execute_batch(sql)).await.unwrap();
}

async fn fixture() -> Db {
    let db = Db::open(":memory:").await.unwrap();
    run(
        &db,
        "
        WITH RECURSIVE ids(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM ids WHERE id<25)
        INSERT INTO sessions(sid,kind,chat_id,user_id,user_name,status,created_at,expires_at,decided_at,reason)
        SELECT 's'||id,'direct',-100111,id,
            CASE WHEN id<=5 THEN substr('甲乙丙丁戊',id,1)||'雲帆書院' ELSE 'Example Member '||id END,
            CASE WHEN id<=5 THEN 'failed' ELSE 'passed' END,
            3800000-id%2*86400,3800180-id%2*86400,3800030-id%2*86400,
            CASE WHEN id<=5 THEN 'admin:81' ELSE 'cap_ok' END FROM ids;
        INSERT INTO learner_member_features(chat_id,user_id,episode,is_admin,joined_at,direct_gate_at,
                join_has_username,join_profile_fetched_at,join_photo_bucket,join_bio_flags,
                verified,first_post_at,outcome,outcome_at,actioned_at,frozen_at,updated_at,expires_at)
            SELECT chat_id,user_id,1,0,created_at,created_at,0,created_at+1,'0',0,
                user_id>5,CASE WHEN user_id>5 THEN created_at+60 END,
                CASE WHEN user_id<=5 THEN 'admin_kick' ELSE 'none' END,
                CASE WHEN user_id<=5 THEN decided_at END,CASE WHEN user_id<=5 THEN decided_at END,
                CASE WHEN user_id<=5 THEN decided_at END,3999900,4100000 FROM sessions;
        INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at)
            SELECT chat_id,user_id,3,first_post_at FROM learner_member_features WHERE user_id BETWEEN 6 AND 10;
        INSERT INTO learner_feature_removals SELECT chat_id,user_id,episode,outcome_at
            FROM learner_member_features WHERE outcome='admin_kick';
        INSERT INTO bans(chat_id,user_id,name,banned_at,by_id)
            SELECT chat_id,user_id,user_name,decided_at,81 FROM sessions WHERE status='failed';
        INSERT INTO learner_member_features(chat_id,user_id,episode,is_admin,joined_at,direct_gate_at,
            join_has_username,updated_at,expires_at) VALUES(-100111,42,1,0,4000000,4000000,0,4000000,4100000);
    ",
    )
    .await;
    db
}

async fn hit(db: &Db) -> bool {
    db.learned_name(CHAT, 42, NOW, NOW, NAME, false)
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn legacy_names_need_no_stored_bucket_and_the_entrant_needs_no_profile_for_fragments() {
    let db = fixture().await;
    assert!(hit(&db).await);
    assert_eq!(
        db.name_learning_counts(CHAT, NOW).await.unwrap(),
        Counts {
            removed: 5,
            controls: 20,
            trusted: 5,
            complete: 20,
            complete_trusted: 5,
            blocked: 0,
        }
    );
    assert_eq!(db.name_learning_counts(CHAT - 1, NOW).await.unwrap(), Counts::default());
    assert_eq!(db.learned_name(CHAT, 42, NOW, NOW, NAME, true).await.unwrap(), None);
    assert_eq!(
        db.learned_name(CHAT, 42, NOW, NOW + 181, NAME, false).await.unwrap(),
        None
    );
    assert_eq!(
        db.learned_name(CHAT, 42, NOW - 1, NOW, NAME, false).await.unwrap(),
        None
    );
    assert_eq!(
        db.name_learning_counts(CHAT, NOW + 30 * DAY).await.unwrap(),
        Counts::default()
    );
}

#[tokio::test]
async fn empty_numeric_single_character_and_control_character_names_cannot_fill_control_quotas() {
    let db = fixture().await;
    run(
        &db,
        "UPDATE sessions SET user_name=CASE user_id
             WHEN 6 THEN '' WHEN 7 THEN '１２３' WHEN 8 THEN '王' WHEN 9 THEN 'Example'||char(10)||'Member'
         END WHERE user_id BETWEEN 6 AND 9;",
    )
    .await;
    let counts = db.name_learning_counts(CHAT, NOW).await.unwrap();
    assert_eq!((counts.controls, counts.trusted), (16, 1));
    assert_eq!((counts.complete, counts.complete_trusted), (16, 1));
    assert!(!hit(&db).await);
}

#[tokio::test]
async fn a_current_removal_needs_the_same_human_decision_ban_name_and_episode() {
    for sql in [
        "UPDATE sessions SET status='expired' WHERE user_id=1",
        "UPDATE sessions SET reason='admin:081' WHERE user_id=1",
        "UPDATE sessions SET reason='profile_name_pattern' WHERE user_id=1",
        "UPDATE sessions SET decided_at=decided_at+1 WHERE user_id=1",
        "UPDATE bans SET by_id=82 WHERE user_id=1",
        "UPDATE bans SET by_id=777000 WHERE user_id=1; UPDATE sessions SET reason='admin:777000' WHERE user_id=1",
        "UPDATE bans SET by_id=1 WHERE user_id=1; UPDATE sessions SET reason='admin:1' WHERE user_id=1",
        "UPDATE bans SET name='Replacement' WHERE user_id=1",
        "DELETE FROM bans WHERE user_id=1",
        "UPDATE learner_member_features SET native_actor_is_bot=1 WHERE user_id=1",
        "UPDATE learner_member_features SET direct_gate_raid=1 WHERE user_id=1",
        "UPDATE learner_member_features SET reversed_at=3999999 WHERE user_id=1",
        "UPDATE learner_member_features SET is_admin=NULL WHERE user_id=1",
        "UPDATE learner_member_features SET expires_at=4000000 WHERE user_id=1",
        "DELETE FROM learner_feature_removals WHERE user_id=1",
        "INSERT INTO member_joins VALUES(-100111,1,3999999)",
        "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at)
            VALUES('rejoin','direct',-100111,1,'pending',3999999,4000100)",
        "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at)
            SELECT 'duplicate',kind,chat_id,user_id,'cancelled',created_at+1,expires_at FROM sessions WHERE user_id=1",
    ] {
        let db = fixture().await;
        run(&db, sql).await;
        assert_eq!(db.name_learning_counts(CHAT, NOW).await.unwrap().removed, 4, "{sql}");
    }
}

#[tokio::test]
async fn unbans_keep_old_and_new_aliases_as_vetoes_without_supplying_controls_or_votes() {
    let db = fixture().await;
    run(
        &db,
        "
        INSERT INTO sessions(sid,kind,chat_id,user_id,user_name,status,created_at,expires_at,decided_at,reason)
            VALUES('auto','direct',-100111,27,'乙雲帆書院','failed',3900000,3900180,3900030,'profile_name_pattern'),
                  ('later','direct',-100111,27,'Other','failed',3950000,3950180,3950030,'profile_name_pattern');
        INSERT INTO members(chat_id,user_id,full_name,updated_at) VALUES(-100111,27,'Example',3999000);
        INSERT INTO learner_unbans VALUES(-100112,27,1,3999900);
    ",
    )
    .await;
    assert!(hit(&db).await);
    run(&db, "INSERT INTO learner_unbans VALUES(-100111,27,1,3999900)").await;
    assert!(!hit(&db).await);
    let counts = db.name_learning_counts(CHAT, NOW).await.unwrap();
    assert_eq!((counts.blocked, counts.removed, counts.controls), (1, 5, 20));
    run(
        &db,
        "UPDATE sessions SET user_name='Old' WHERE sid='auto';
             UPDATE members SET full_name='乙雲帆書院' WHERE user_id=27;",
    )
    .await;
    assert!(!hit(&db).await);
}

#[tokio::test]
async fn complete_profiles_are_timely_and_never_inferred_from_missing_fields() {
    let db = fixture().await;
    run(
        &db,
        "
        UPDATE learner_member_features SET join_photo_bucket=NULL WHERE user_id=6;
        UPDATE learner_member_features SET join_bio_flags=NULL WHERE user_id=7;
        UPDATE learner_member_features SET join_has_username=NULL WHERE user_id=8;
        UPDATE learner_member_features SET join_profile_fetched_at=joined_at+31 WHERE user_id=9;
        UPDATE learner_member_features SET join_profile_fetched_at=joined_at-1 WHERE user_id=10;
        UPDATE learner_member_features SET join_profile_fetched_at=joined_at+181 WHERE user_id=11;
        UPDATE sessions SET decided_at=created_at+220,expires_at=created_at+240 WHERE user_id=11;
    ",
    )
    .await;
    let counts = db.name_learning_counts(CHAT, NOW).await.unwrap();
    assert_eq!((counts.controls, counts.complete, counts.complete_trusted), (20, 14, 0));
    assert!(hit(&db).await);
}

#[tokio::test]
async fn trusted_members_can_supply_recent_names_and_verified_releases_survive_a_rename() {
    let db = fixture().await;
    run(&db, "
        DELETE FROM sessions WHERE user_id=6;
        INSERT INTO members(chat_id,user_id,source,joined_at,full_name,updated_at)
            SELECT chat_id,user_id,'join',joined_at,'Example',first_post_at FROM learner_member_features WHERE user_id=6;
        UPDATE sessions SET reason='admin:81' WHERE user_id=11;
        INSERT INTO permission_actions(chat_id,user_id,kind,payload,due_at,created_at,status)
            SELECT chat_id,user_id,'lift',json_object('sid',sid,'admin',json_object('id',81)),decided_at,decided_at,
                'succeeded' FROM sessions WHERE user_id=11;
        INSERT INTO members(chat_id,user_id,source,joined_at,full_name,updated_at)
            SELECT chat_id,user_id,'seen',joined_at,'Other',first_post_at FROM learner_member_features WHERE user_id=11;
    ").await;
    let counts = db.name_learning_counts(CHAT, NOW).await.unwrap();
    assert_eq!((counts.controls, counts.trusted, counts.complete), (20, 6, 19));
    assert!(hit(&db).await);
    run(&db, "UPDATE sessions SET user_name='乙雲帆書院' WHERE user_id=11").await;
    assert!(!hit(&db).await);
    run(&db, "UPDATE permission_actions SET status='failed' WHERE user_id=11").await;
    assert_eq!(db.name_learning_counts(CHAT, NOW).await.unwrap().controls, 19);
}

#[tokio::test]
async fn a_reserved_intent_can_be_rechecked_but_a_bound_holdout_is_protected() {
    let db = fixture().await;
    run(
        &db,
        "
        INSERT INTO sessions(sid,kind,chat_id,user_id,user_name,status,created_at,expires_at)
            VALUES('target','direct',-100111,42,'青松雲帆書院','profile_ban_pending',4000000,4000180);
    ",
    )
    .await;
    assert!(hit(&db).await);
    run(
        &db,
        "
        INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
            VALUES(1,'bio_destination+premium',9000000000,'moderator_removal','active',1,1,1,'{}');
        INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at,holdout_sid)
            VALUES(1,-100111,42,'holdout',4000000,4000000,'target');
    ",
    )
    .await;
    assert!(!hit(&db).await);
}

#[tokio::test]
async fn pause_clearance_prior_pass_and_departure_all_prevent_a_match() {
    for sql in [
        "UPDATE learner_state SET paused=1",
        "INSERT INTO member_meta(chat_id,user_id,passed_direct) VALUES(-100111,42,1)",
        "INSERT INTO member_meta(chat_id,user_id,approved) VALUES(-100111,42,1)",
        "INSERT INTO learner_unbans VALUES(-100111,42,1,3999999)",
        "INSERT INTO member_departures VALUES(-100111,42,4000000,1)",
        "UPDATE learner_member_features SET direct_gate_raid=1 WHERE user_id=42",
    ] {
        let db = fixture().await;
        run(&db, sql).await;
        assert!(!hit(&db).await, "{sql}");
    }
}
