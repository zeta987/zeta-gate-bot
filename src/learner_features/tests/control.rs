use super::*;
use crate::config::JoinRulesMode;

async fn control_fixture(path: &Path) -> (Fixture, Worker, Request) {
    let mut fixture = Fixture::open(path, true, "180").await;
    let settings = Arc::make_mut(&mut fixture.settings);
    settings.moderation_mode = ModerationMode::Enforce;
    settings.join_rules = JoinRulesMode::Auto;
    let worker = fixture.worker(180);
    let request = Request {
        chat: CHAT,
        user: USER,
        episode: 1,
        kind: LookupKind::Control(NOW / DAY),
    };
    (fixture, worker, request)
}

fn member() -> Value {
    json!({"status":"member","user":{"id":USER,"is_bot":false,"first_name":"alice 🚀","last_name":"🍇","username":USERNAME}})
}

fn private() -> Value {
    json!({"type":"private","id":USER,"first_name":"alice 🚀","last_name":"🍇","username":USERNAME})
}

#[tokio::test]
async fn current_identity_and_status_survive_missing_photos_without_inventing_zero() {
    let (f, mut worker, request) = control_fixture(Path::new(":memory:")).await;
    for (photos, expected) in [
        (Err(TgError::new(403, "unavailable")), None),
        (Ok(json!({"total_count":0})), None),
        (Ok(json!({"photos":[]})), None),
        (Ok(json!({"total_count":1,"photos":[[]]})), None),
        (Ok(json!({"total_count":0,"photos":[[]]})), None),
        (Ok(json!({"total_count":0,"photos":[]})), Some("0")),
        (
            Ok(json!({"total_count":2,"photos":[[{"file_unique_id":AVATAR,"width":160,"height":160}]]})),
            Some("2+"),
        ),
    ] {
        f.api.push_result("getChatMember", Ok(member()));
        f.api.push_result("getChat", Ok(private()));
        f.api.push_result("getUserProfilePhotos", photos);
        let (profile, style) = worker.read_control_profile(request).await.unwrap();
        assert_eq!(profile.identity.unwrap().name_emoji.as_deref(), Some("🚀🍇"));
        assert_eq!(profile.status_rule, Some(0));
        assert_eq!(profile.photo_bucket, expected);
        assert_eq!(profile.complete, expected.is_some());
        assert_eq!(profile.avatar.is_some(), expected == Some("2+"));
        assert!(style.is_none());
    }
    assert!(f.db.get_member(CHAT, USER).await.unwrap().is_none());
}

#[tokio::test]
async fn stale_members_bots_and_inconsistent_profiles_never_request_a_photo() {
    let (f, mut worker, request) = control_fixture(Path::new(":memory:")).await;
    for status in ["left", "kicked", "administrator", "creator", "restricted"] {
        let mut invalid = member();
        invalid["status"] = json!(status);
        f.api.push_result("getChatMember", Ok(invalid));
        assert!(worker.read_control_profile(request).await.is_none());
    }
    for (field, value) in [
        ("id", json!(USER + 1)),
        ("is_bot", json!(true)),
        ("is_bot", Value::Null),
    ] {
        let mut invalid = member();
        invalid["user"][field] = value;
        f.api.push_result("getChatMember", Ok(invalid));
        assert!(worker.read_control_profile(request).await.is_none());
    }
    assert!(f.api.calls().iter().all(|(method, _)| method == "getChatMember"));
    for (field, value) in [
        ("id", json!(USER + 1)),
        ("type", json!("supergroup")),
        ("first_name", json!("changed")),
        ("last_name", Value::Null),
        ("username", json!("changed")),
    ] {
        let mut invalid = private();
        invalid[field] = value;
        f.api.push_result("getChatMember", Ok(member()));
        f.api.push_result("getChat", Ok(invalid));
        assert!(worker.read_control_profile(request).await.is_none());
    }
    assert!(f.api.calls().iter().all(|(method, _)| method != "getUserProfilePhotos"));
}

#[tokio::test]
async fn photo_flood_wait_releases_the_claim_and_partial_retries_leave_join_data_untouched() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("control.sqlite");
    let (f, mut worker, request) = control_fixture(&path).await;
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO members(chat_id,user_id,source,updated_at) VALUES(?1,?2,'seen',?3)",
        params![CHAT, USER, NOW - 1],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at) VALUES(?1,?2,3,?3)",
        params![CHAT, USER, NOW - 1],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO learner_member_features(chat_id,user_id,episode,first_post_at,last_post_at,updated_at,expires_at)
         VALUES(?1,?2,1,?3,?4,?4,?5)",
        params![CHAT, USER, NOW - 2 * DAY, NOW - 1, NOW + DAY],
    )
    .unwrap();
    let before = dump(&path);
    assert!(
        f.db.name_control_candidates(f.settings.clone(), NOW, 1)
            .await
            .unwrap()
            .is_empty()
    );
    worker.queue.sample(&f.db, f.settings.clone(), NOW).await.unwrap();
    let QueueStep::Fetch(queued) = worker.next_request() else {
        panic!("an active poster needs a current observation without any name-review candidates");
    };
    assert_eq!(queued, request);
    assert!(worker.queue.pop().is_none());
    f.api.push_result("getChatMember", Ok(member()));
    f.api.push_result("getChat", Ok(private()));
    f.api.push_result(
        "getUserProfilePhotos",
        Err(TgError {
            retry_after: Some(90),
            ..TgError::new(429, "test backoff")
        }),
    );
    let start = Instant::now();
    worker.fetch(queued).await;
    assert!(worker.limit.pause >= start + Duration::from_secs(90));
    worker.fetch_control(request).await.unwrap();
    assert_eq!(f.api.calls().len(), 3);
    let after_pause = dump(&path);
    assert!(after_pause["learner_profile_lookups"].is_empty());
    assert!(after_pause["learner_control_profiles"].is_empty());

    let mut resumed = f.worker(180);
    f.api.push_result("getChatMember", Ok(member()));
    f.api.push_result("getChat", Ok(private()));
    f.api
        .push_result("getUserProfilePhotos", Err(TgError::new(403, "unavailable")));
    resumed.fetch_control(request).await.unwrap();
    resumed.fetch_control(request).await.unwrap();
    assert_eq!(f.api.calls().len(), 6);
    let after = dump(&path);
    assert_eq!(after["learner_profile_lookups"].len(), 1);
    for table in ["learner_member_features", "join_rule_hits", "join_rules", "bans"] {
        assert_eq!(before[table], after[table]);
    }
    assert!(
        conn.query_row(
            "SELECT count(*)=1 FROM learner_control_profiles WHERE chat_id=?1 AND user_id=?2 AND episode=1
           AND observed_at=?3 AND length(name_emoji_hmac)=32 AND status_rule=0
           AND photo_bucket IS NULL AND avatar_hmac IS NULL AND style IS NULL",
            params![CHAT, USER, NOW],
            |r| r.get::<_, bool>(0),
        )
        .unwrap()
    );
}

#[tokio::test]
async fn ineligible_queues_never_start_a_current_profile_lookup() {
    let (f, mut worker, request) = control_fixture(Path::new(":memory:")).await;
    {
        let _guard = f.verifier.user_lock(CHAT, USER).await;
        timeout(Duration::from_millis(250), worker.fetch_control(request))
            .await
            .unwrap()
            .unwrap();
        assert!(
            timeout(Duration::from_millis(250), worker.read_control_profile(request))
                .await
                .unwrap()
                .is_none()
        );
    }
    for blocked in [
        Request {
            user: f.bot.id,
            ..request
        },
        Request { chat: OFF, ..request },
        Request {
            user: 1_087_968_824,
            ..request
        },
    ] {
        assert!(worker.read_control_profile(blocked).await.is_none());
    }
    Arc::make_mut(&mut worker.settings).join_rules = JoinRulesMode::Off;
    assert!(worker.read_control_profile(request).await.is_none());
    assert!(f.api.calls().is_empty());
}

#[tokio::test(start_paused = true)]
#[ignore = "requires the pinned public ONNX model at target/local-style-test/model.onnx"]
async fn local_model_control_counts_a_verified_poster_until_departure() {
    use crate::db::avatar_styles::Label;
    use crate::join_rules::emoji_progress;
    use image::{Rgb, RgbImage, codecs::jpeg::JpegEncoder};

    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("control.sqlite");
    std::fs::copy(
        "target/local-style-test/model.onnx",
        temp.path().join("avatar-style.onnx"),
    )
    .unwrap();
    let (f, mut worker, expected) = control_fixture(&path).await;
    let settings = Arc::make_mut(&mut worker.settings);
    settings.db_path = path.to_str().unwrap().to_owned();
    settings.allowed_chat_ids = [CHAT, -100222].into();
    settings.shared_confirmation_groups = vec![vec![CHAT, -100222]];
    let settings = worker.settings.clone();
    let conn = Connection::open(&path).unwrap();
    // One clean post after a mature pass. The original join has no profile snapshot.
    conn.execute(
        "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,
             verified,first_post_at,last_post_at,updated_at,expires_at)
         VALUES(?1,?2,1,?3-4*?4,?3-4*?4,0,1,?3-?4,?3-?4,?3-?4,?3+?4)",
        params![CHAT, USER, NOW, DAY],
    )
    .unwrap();
    conn.execute_batch(
        "INSERT INTO learner_passer_history
            SELECT chat_id,user_id,joined_at,joined_at+60,0 FROM learner_member_features;
         INSERT INTO members(chat_id,user_id,joined_at,source,updated_at)
            SELECT chat_id,user_id,joined_at,'join',updated_at FROM learner_member_features;
         INSERT INTO member_meta(chat_id,user_id,clean_msgs,last_clean_at)
            SELECT chat_id,user_id,1,first_post_at FROM learner_member_features;",
    )
    .unwrap();
    let before = dump(&path);
    let progress = async |now| {
        let inputs =
            f.db.join_rule_inputs(settings.clone(), crate::learner::since(&settings, now), now)
                .await
                .unwrap();
        emoji_progress(&inputs.episodes, CHAT)
    };
    assert_eq!(progress(NOW).await, [None, None]);
    assert!(f.db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
    let classifier = crate::avatar::launch(
        Some(&worker.queue),
        settings.clone(),
        f.db.clone(),
        f.bot.clone(),
        f.clock.clone(),
        Arc::downgrade(&f.verifier),
    )
    .await
    .expect("the pinned model should load");
    // Legacy name reviews use the metadata but must not download a thumbnail.
    f.api.push_result("getChatMember", Ok(member()));
    f.api.push_result("getChat", Ok(private()));
    f.api.push_result(
        "getUserProfilePhotos",
        Ok(json!({"total_count":1,"photos":[[
            {"file_id":"fixture","file_unique_id":AVATAR,"width":160,"height":160}
        ]]})),
    );
    let legacy = Request {
        kind: LookupKind::NameControl(NOW / DAY),
        ..expected
    };
    let (legacy_facts, style) = worker.read_control_profile(legacy).await.unwrap();
    assert!(style.is_none() && legacy_facts.status_rule.is_none());
    assert_eq!(f.api.calls().len(), 3);
    worker.queue.sample(&f.db, settings.clone(), NOW).await.unwrap();
    let QueueStep::Fetch(request) = worker.next_request() else {
        panic!("missing current sample for a verified poster");
    };
    assert_eq!(request, expected);
    f.api.push_result("getChatMember", Ok(member()));
    f.api.push_result("getChat", Ok(private()));
    f.api.push_result(
        "getUserProfilePhotos",
        Ok(json!({"total_count":1,"photos":[[
            {"file_id":"fixture","file_unique_id":AVATAR,"width":160,"height":160}
        ]]})),
    );
    f.api.push_result(
        "getFile",
        Ok(json!({"file_unique_id":AVATAR,"file_path":"photos/example.jpg"})),
    );
    let pixels = RgbImage::from_fn(160, 160, |x, y| {
        if x < 80 && y < 80 {
            Rgb([255, 0, 0])
        } else {
            Rgb([0, 127, 255])
        }
    });
    let mut jpeg = Vec::new();
    JpegEncoder::new(&mut jpeg).encode_image(&pixels).unwrap();
    f.api.push_download(Some(jpeg));

    // Prevent paused Tokio time from jumping to the two-second deadline while
    // SQLite or the real classifier is working on a separate thread.
    let (release, hold) = oneshot::channel();
    let guard = tokio::task::spawn_blocking(move || hold.blocking_recv());
    worker.fetch(request).await;
    release.send(()).unwrap();
    guard.await.unwrap().unwrap();
    drop(worker);
    classifier.await.unwrap();
    let calls = f.api.calls();
    assert_eq!(
        calls
            .iter()
            .skip(3)
            .map(|(method, _)| method.as_str())
            .collect::<Vec<_>>(),
        ["getChatMember", "getChat", "getUserProfilePhotos", "getFile"]
    );
    let votes = f.db.avatar_votes(CHAT, NOW).await.unwrap();
    assert_eq!(votes.len(), 1);
    assert_eq!((votes[0].user, votes[0].label), (USER, Label::Regular));
    let [Some(name), Some(status)] = progress(NOW).await else {
        panic!("name and confirmed absence of status must both be observable");
    };
    assert_eq!(name, status);
    assert_eq!((name.accounts, name.baseline, name.mature, name.trusted), (0, 1, 1, 0));
    assert_eq!(f.db.control_coverage(NOW).await.unwrap()[&CHAT].checked, 1);
    f.db.record_leave(CHAT, USER).await.unwrap();
    assert!(f.db.avatar_votes(CHAT, NOW + 1).await.unwrap().is_empty());
    assert!(f.db.control_coverage(NOW + 1).await.unwrap().is_empty());
    assert_eq!(progress(NOW + 1).await, [None, None]);
    let after = dump(&path);
    assert_eq!(after["learner_control_profiles"].len(), 1);
    for table in [
        "learner_member_features",
        "learner_passer_history",
        "learner_avatar_styles",
        "join_rule_hits",
    ] {
        assert_eq!(before[table], after[table]);
    }
}
