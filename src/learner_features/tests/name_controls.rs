use super::*;
use crate::config::JoinRulesMode;

const DISPLAY: &str = "Example Cloud";

async fn queued_control(path: &Path) -> (Fixture, Worker, Request) {
    let mut f = Fixture::open(path, true, "180").await;
    let settings = Arc::make_mut(&mut f.settings);
    settings.moderation_mode = ModerationMode::Enforce;
    settings.join_rules = JoinRulesMode::Auto;
    let sql = Connection::open(path).unwrap();
    // Five prior removals across two days, all with the same frozen join profile.
    sql.execute(
        "WITH ids(id) AS (VALUES(2),(3),(4),(5),(6)),
         joins(id,at) AS (SELECT id,?2-?3*(3+(id=6)) FROM ids)
         INSERT INTO learner_member_features(
             chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,join_profile_fetched_at,
             join_name_kind,join_has_username,join_photo_bucket,join_bio_flags,
             outcome,outcome_at,actioned_at,expires_at,updated_at)
         SELECT ?1,id,1,at,at,0,at+5,'words',0,'1',0,'admin_kick',at+60,at+60,?2+?3,at+60 FROM joins",
        params![CHAT, NOW, DAY],
    )
    .unwrap();
    sql.execute_batch(
        "INSERT INTO learner_feature_removals
             SELECT chat_id,user_id,episode,outcome_at FROM learner_member_features;
         INSERT INTO bans(chat_id,user_id,banned_at,by_id)
             SELECT chat_id,user_id,outcome_at,99 FROM learner_member_features;",
    )
    .unwrap();
    // A regular poster whose join and admin status were never observed.
    sql.execute(
        "INSERT INTO members(chat_id,user_id,source,updated_at) VALUES(?1,?2,'seen',?3)",
        params![CHAT, USER, NOW - 1],
    )
    .unwrap();
    sql.execute(
        "INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at) VALUES(?1,?2,3,?3)",
        params![CHAT, USER, NOW - 1],
    )
    .unwrap();
    let first = NOW - 2 * DAY;
    let key = f.db.feature_key(CHAT, first, [0; 32]).await.unwrap();
    sql.execute(
        "INSERT INTO learner_member_features(chat_id,user_id,episode,first_post_at,last_post_at,updated_at,expires_at,
             profile_claimed_at,profile_fetched_at,profile_fetch_kind,photo_bucket,bio_flags)
         VALUES(?1,?2,1,?3,?4,?4,?5,?3,?3,'first_post','0',1)",
        params![CHAT, USER, first, NOW - 1, NOW + DAY],
    )
    .unwrap();
    sql.execute(
        "INSERT INTO learner_profile_lookups(member_hmac,attempted_at,kind) VALUES(?1,?2,'first_post')",
        params![hashed(&key, b"profile-member", &USER.to_string()), first],
    )
    .unwrap();
    sql.execute("UPDATE learner_state SET profile_sample_day=?1 WHERE id=1", [NOW / DAY])
        .unwrap();

    let mut worker = f.worker(180);
    worker.queue.sample(&f.db, f.settings.clone(), NOW).await.unwrap();
    let QueueStep::Fetch(request) = worker.next_request() else {
        panic!("unused daily sampling budget should be available");
    };
    assert_eq!((request.chat, request.user, request.episode), (CHAT, USER, 1));
    assert_eq!(request.kind, LookupKind::NameControl(NOW / DAY));
    (f, worker, request)
}

fn member_result(api: &FakeTelegram, status: &str) {
    api.push_result(
        "getChatMember",
        Ok(json!({"status":status,"user":{"id":USER,"is_bot":false,"first_name":DISPLAY}})),
    );
}

fn private_chat() -> Value {
    json!({"id":USER,"type":"private","first_name":DISPLAY})
}

#[tokio::test]
async fn fills_unused_budget_once_without_changing_join_evidence_or_enforcing() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("control.sqlite");
    let (f, mut worker, request) = queued_control(&path).await;
    let before = dump(&path);
    member_result(&f.api, "member");
    f.api.push_result("getChat", Ok(private_chat()));
    f.api.push_result(
        "getUserProfilePhotos",
        Ok(json!({"total_count":1,"photos":[[
            {"file_unique_id":AVATAR,"file_id":"fixture","width":80,"height":80}
        ]]})),
    );
    worker.fetch(request).await;
    // A stale queued copy must fail its claim before any more Telegram calls.
    worker.fetch(request).await;
    worker
        .queue
        .sample(&f.db, f.settings.clone(), NOW + 3600)
        .await
        .unwrap();
    assert!(worker.queue.pop().is_none());
    assert_eq!(
        f.api.calls(),
        [
            ("getChatMember".to_owned(), json!({"chat_id":CHAT,"user_id":USER})),
            ("getChat".to_owned(), json!({"chat_id":USER})),
            ("getUserProfilePhotos".to_owned(), json!({"user_id":USER,"limit":1})),
        ]
    );
    assert_eq!(f.db.profile_lookup_counts(NOW).await.unwrap(), ([0, 0, 0, 1], 1));
    let after = dump(&path);
    for table in ["learner_member_features", "join_rules", "join_rule_hits", "bans"] {
        assert_eq!(before[table], after[table], "{table}");
    }
    assert_eq!(after["learner_name_controls"].len(), 1);
    let matched = Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM learner_name_controls WHERE chat_id=?1 AND user_id=?2 AND episode=1
             AND observed_at=?3 AND name_kind='words' AND has_username=0 AND photo_bucket='1' AND bio_flags=0",
            params![CHAT, USER, NOW],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(matched, 1);
}

#[tokio::test]
async fn skips_former_members_admins_and_incomplete_profiles() {
    for status in ["left", "administrator", "member"] {
        let temp = tempfile::tempdir_in("target").unwrap();
        let path = temp.path().join("ineligible.sqlite");
        let (f, mut worker, request) = queued_control(&path).await;
        member_result(&f.api, status);
        if status == "member" {
            f.api.push_result("getChat", Ok(private_chat()));
            f.api
                .push_result("getUserProfilePhotos", Ok(json!({"total_count":1,"photos":[]})));
        }
        worker.fetch(request).await;
        assert_eq!(f.api.calls().len(), if status == "member" { 3 } else { 1 }, "{status}");
        assert!(dump(&path)["learner_name_controls"].is_empty(), "{status}");
    }
}

#[tokio::test]
async fn a_surname_change_during_sampling_cannot_supply_a_control() {
    for (member_last, profile_last) in [(None, Some("River")), (Some("River"), None)] {
        let temp = tempfile::tempdir_in("target").unwrap();
        let path = temp.path().join("rename.sqlite");
        let (f, mut worker, request) = queued_control(&path).await;
        f.api.push_result(
            "getChatMember",
            Ok(json!({
                "status":"member","user":{"id":USER,"first_name":"Example","last_name":member_last,"is_bot":false}
            })),
        );
        f.api.push_result(
            "getChat",
            Ok(json!({
                "id":USER,"type":"private","first_name":"Example","last_name":profile_last
            })),
        );
        worker.fetch(request).await;
        assert_eq!(f.api.calls().len(), 2);
        assert!(dump(&path)["learner_name_controls"].is_empty());
    }
}

#[tokio::test]
async fn rate_limit_stops_photo_lookup_and_releases_the_daily_claim() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("backoff.sqlite");
    let (f, mut worker, request) = queued_control(&path).await;
    member_result(&f.api, "member");
    f.api.push_result(
        "getChat",
        Err(TgError {
            retry_after: Some(90),
            ..TgError::new(429, "test backoff")
        }),
    );
    let start = Instant::now();
    worker.fetch(request).await;
    assert_eq!(f.api.calls().len(), 2);
    assert!(worker.limit.pause >= start + Duration::from_secs(90));
    assert_eq!(f.db.profile_lookup_counts(NOW).await.unwrap(), ([0; 4], 0));
    assert!(dump(&path)["learner_name_controls"].is_empty());
}
