use super::*;

const CHAT: i64 = -100111;
const NOW: i64 = 4_000_000;

#[tokio::test]
async fn query_contract() {
    let db = Db::open(":memory:").await.unwrap();
    db.call(|conn| {
        let sql = samples_sql();
        let stmt = conn.prepare(&sql)?;
        assert_eq!(stmt.parameter_count(), 5);
        assert_eq!(stmt.column_count(), 14);
        Ok(())
    })
    .await
    .unwrap();
}

async fn seed(db: &Db) {
    db.call(|conn| conn.execute_batch(r#"
        WITH RECURSIVE ids(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM ids WHERE id<20)
        INSERT INTO learner_member_features(chat_id,user_id,episode,is_admin,joined_at,direct_gate_at,first_post_at,
            join_is_premium,updated_at,expires_at)
        SELECT -100111,id,1,0,3800000,3800000,3890000,1,3999900,4100000 FROM ids;
        INSERT INTO members(chat_id,user_id,source,joined_at,updated_at)
            SELECT chat_id,user_id,'join',joined_at,updated_at FROM learner_member_features;
        UPDATE learner_member_features SET outcome='admin_kick',outcome_at=3999900,actioned_at=3999900,
            frozen_at=3999900 WHERE user_id IN (1,2,3,18,19,20);
        INSERT INTO learner_feature_removals SELECT chat_id,user_id,episode,outcome_at
            FROM learner_member_features WHERE outcome='admin_kick' AND user_id<>20;
        INSERT INTO bans(chat_id,user_id,banned_at,by_id)
            SELECT chat_id,user_id,3999900+(user_id IN (2,16)),CASE WHEN user_id<>3 THEN 81 END
            FROM learner_member_features WHERE user_id IN (1,2,3,14,16,20);
        UPDATE learner_member_features SET left_at=outcome_at,leave_kind='left',leave_detail='removed'
            WHERE user_id=19;
        INSERT INTO member_sweeps(id,source_chat_id,actor_id,card_chat_id,card_message_id,created_at,expires_at,state)
            VALUES(1,-100111,81,-100999,42,3999800,3999900,'kick');
        INSERT INTO member_sweep_entries(sweep_id,position,user_id,name,joined_at,generation,score,reasons,
            attempted,action,result,kicked_at) VALUES(1,0,18,'Alice',3800000,0,5,1,1,'kick','succeeded',3999900);
        INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason,flags)
            SELECT 's'||user_id,'direct',chat_id,user_id,'passed',joined_at,joined_at+60,joined_at+30,
                CASE WHEN user_id IN (5,6) THEN 'admin:81' ELSE 'cap_ok' END,
                CASE WHEN user_id=8 THEN '["flag"]' END
            FROM learner_member_features WHERE user_id BETWEEN 5 AND 8;
        INSERT INTO permission_actions(chat_id,user_id,kind,payload,due_at,created_at,status)
            SELECT chat_id,user_id,'lift',json_object('sid',sid,'admin',json_object('id',81)),decided_at,decided_at,
                CASE WHEN user_id=5 THEN 'succeeded' ELSE 'failed' END FROM sessions WHERE user_id IN (5,6);
        INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at)
            SELECT chat_id,user_id,3,3999900 FROM learner_member_features WHERE user_id IN (9,10);
        INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at,decided_at,decided_by)
            VALUES(-100111,4,4,1,5,'[]','review','legit',3900000,3999900,81),
                  (-100111,9,9,1,5,'[{"code":"feedback_review_only"}]','review','open',3900000,NULL,NULL),
                  (-100111,10,10,1,5,'[]','review','open',3900000,NULL,NULL),
                  (-100111,12,12,1,5,'[]','review','confirmed',3900000,3999900,81),
                  (-100111,13,13,1,5,'[]','ban','confirmed',3900000,3999900,NULL);
        INSERT INTO learner_reviews(chat_id,user_id,message_id,created_at,last_hit_at,revision,revision_date,revision_digest,state)
            VALUES(-100111,11,11,3900000,3900000,1,3900000,'fixture','not_ad');
        INSERT INTO learner_examples(chat_id,user_id,message_id,source,label,created_at,text)
            VALUES(-100111,11,11,'not_ad',-1,3999900,'fixture');
        UPDATE learner_member_features SET outcome='confirmed_ad',outcome_at=3999900,
            actioned_at=3999890,frozen_at=3999890 WHERE user_id IN (12,13);
        INSERT INTO bans(chat_id,user_id,banned_at,by_id) VALUES(-100111,12,3999890,81),(-100111,13,3999890,81);
        INSERT INTO learner_feedback_receipts(chat_id,user_id,episode,at,removed)
            VALUES(-100111,14,1,3999900,1),(-100111,15,1,3999900,0),(-100111,16,1,3999900,1);
    "#)).await.unwrap();
}

#[tokio::test]
async fn human_actions_and_safe_controls_are_unique_and_revalidated_on_restart() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("feedback.db");
    let db = Db::open(&path).await.unwrap();
    seed(&db).await;
    let samples = db.feedback_samples(CHAT, NOW).await.unwrap();
    use Label::{Regular, Released, Removed};
    assert_eq!(
        samples.iter().map(|s| (s.user, s.label)).collect::<Vec<_>>(),
        [
            (1, Removed),
            (4, Released),
            (5, Released),
            (7, Regular),
            (9, Regular),
            (11, Released),
            (12, Removed),
            (14, Removed),
            (15, Released),
            (18, Removed),
            (19, Removed)
        ]
    );
    assert_eq!(samples[2].at, 3_800_030);
    assert!(db.feedback_samples(-100222, NOW).await.unwrap().is_empty());
    assert!(db.feedback_samples(CHAT, NOW + RETENTION).await.unwrap().is_empty());
    db.close().await.unwrap();
    let db = Db::open(&path).await.unwrap();
    db.call(|conn| {
        conn.execute_batch(
            "INSERT INTO learner_unbans VALUES(-100111,1,4000000,4000000);
         UPDATE cases SET state='undone' WHERE user_id=4;
         UPDATE permission_actions SET status='cancelled';
         INSERT INTO member_joins VALUES(-100111,7,3999999);
         UPDATE cases SET reasons='malformed' WHERE user_id=9;
         DELETE FROM learner_examples WHERE user_id=11;
         UPDATE bans SET by_id=82 WHERE user_id=12;
         DELETE FROM bans WHERE user_id=14;
         INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,updated_at,expires_at)
             VALUES(-100111,15,2,3999999,3999999,4100000);
         UPDATE member_sweep_entries SET result='uncertain';
         UPDATE learner_member_features SET reversed_at=4000000 WHERE user_id=19;",
        )
    })
    .await
    .unwrap();
    assert!(db.feedback_samples(CHAT, NOW).await.unwrap().is_empty());
}

#[tokio::test]
async fn only_known_predecision_fields_enter_the_snapshot() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db).await;
    db.call(|conn|conn.execute_batch(
        "UPDATE learner_member_features SET join_is_premium=NULL,join_has_username=0,join_name_script='styled_latin',
            join_name_kind='promo',join_name_styled=1,join_name_emoji_hmac='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
            join_status_rule=7,join_profile_fetched_at=3800010,join_photo_bucket='0',join_shared_avatar=0,join_bio_flags=5,
            join_pchat_flags=3 WHERE user_id=1;
         UPDATE learner_member_features SET join_profile_fetched_at=3800031,join_photo_bucket='0',
            join_status_rule=7,join_bio_flags=3,profile_fetched_at=3800035,profile_fetch_kind='sample',
            join_control_profile=json_object('identity_at',3800035,'is_premium',0,'status_rule',0)
            WHERE user_id=5;"
    )).await.unwrap();
    let samples = db.feedback_samples(CHAT, NOW).await.unwrap();
    let mut expected = Signals::default();
    for signal in [
        Signal::Styled,
        Signal::NoUsername,
        Signal::PromoName,
        Signal::NameEmoji,
        Signal::Status,
        Signal::NoAvatar,
        Signal::HasBio,
        Signal::BioAd,
        Signal::HasChannel,
        Signal::ChannelDestination,
    ] {
        expected.set(signal, Some(true));
    }
    expected.set(Signal::Latin, Some(false));
    expected.set(Signal::BioDestination, Some(false));
    expected.set(Signal::SharedAvatar, Some(false));
    assert_eq!(samples.iter().find(|s| s.user == 1).unwrap().signals, expected);
    let mut before = Signals::default();
    before.set(Signal::Premium, Some(true));
    assert_eq!(samples.iter().find(|s| s.user == 5).unwrap().signals, before);
}
