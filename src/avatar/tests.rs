use super::*;
use crate::clock::TestClock;
use crate::tg::testing::FakeTelegram;
use image::{Rgb, RgbImage, codecs::jpeg::JpegEncoder};
use rusqlite::{Connection, params};
use std::time::UNIX_EPOCH;

const CHAT: i64 = -100111;
const NOW: i64 = 4_000_000;

fn settings(path: &Path) -> Arc<Settings> {
    Arc::new(
        Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("MODERATION_MODE", "confirmed"),
            ("ALLOWED_CHAT_IDS", "-100111,-100999"),
            ("LEARNER_MODE", "on"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("DB_PATH", path.to_str().unwrap()),
        ])
        .unwrap(),
    )
}

#[tokio::test]
async fn no_operator_model_means_no_avatar_downloads() {
    let dir = tempfile::tempdir().unwrap();
    let s = settings(&dir.path().join("db.sqlite"));
    assert!(enabled(&s, CHAT));
    assert!(!enabled(&s, -100999));
    assert!(!enabled(&s, -100222));
    let q = ProfileQueue::default();
    let api = Arc::new(FakeTelegram::default());
    let db = Db::open(":memory:").await.unwrap();
    assert!(
        launch(
            Some(&q),
            s,
            db,
            Bot::new(api.clone(), 1, "test_bot"),
            Arc::new(TestClock::new(UNIX_EPOCH)),
            std::sync::Weak::new()
        )
        .await
        .is_none()
    );
    assert!(q.avatar.get().is_none());
    assert!(api.calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn controls_use_the_bounded_queue_without_votes_or_an_episode_write() {
    let profiles = ProfileQueue::default();
    let photos = UserProfilePhotos::from_raw(json!({"total_count":1,"photos":[[
        {"file_id":"fixture","file_unique_id":"current","width":160,"height":160}
    ]]}));
    assert_eq!(control_style(&profiles, CHAT, 42, &photos).await, None);
    let (sender, mut jobs) = mpsc::channel(1);
    assert!(
        profiles
            .avatar
            .set(Queue {
                settings: settings(Path::new("db.sqlite")),
                sender,
            })
            .is_ok()
    );
    assert_eq!(control_style(&profiles, -100999, 42, &photos).await, None);
    assert_eq!(
        control_style(&profiles, CHAT, 42, &UserProfilePhotos::default()).await,
        None
    );
    assert!(jobs.is_empty());

    let respond = async {
        let job = timeout(Duration::from_secs(3), jobs.recv()).await.unwrap().unwrap();
        assert_eq!((job.chat, job.user, job.episode), (CHAT, 42, None));
        assert_eq!(job.photo.identity(), "current");
        job.reply.unwrap().send(Some(Style::Anime)).unwrap();
    };
    let (style, ()) = tokio::join!(control_style(&profiles, CHAT, 42, &photos), respond);
    assert_eq!(style, Some(Style::Anime));

    // No worker reply. Timed-out jobs are discarded by the worker, and a full queue refuses more work.
    assert_eq!(control_style(&profiles, CHAT, 42, &photos).await, None);
    let start = Instant::now();
    assert_eq!(control_style(&profiles, CHAT, 43, &photos).await, None);
    assert_eq!(Instant::now(), start);
    assert!(jobs.try_recv().unwrap().reply.unwrap().is_closed());
    assert!(jobs.is_empty());
}

#[tokio::test]
#[ignore = "requires the pinned public ONNX model at target/local-style-test/model.onnx"]
async fn local_model_replays_only_the_original_photo_then_rechecks_labels() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    std::fs::copy(
        "target/local-style-test/model.onnx",
        dir.path().join("avatar-style.onnx"),
    )
    .unwrap();
    let s = settings(&path);
    let db = Db::open(&path).await.unwrap();
    let clock = TestClock::new(UNIX_EPOCH + Duration::from_secs(NOW as u64));
    db.feature_key(CHAT, NOW, [1; 32]).await.unwrap();
    let avatar = db.avatar_digest(CHAT, "original").await.unwrap().unwrap();
    let sql = Connection::open(&path).unwrap();
    for user in [42, 43] {
        sql.execute("INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,join_profile_fetched_at,
            is_admin,join_photo_bucket,join_avatar_hmac,updated_at,expires_at,outcome,outcome_at,actioned_at,frozen_at)
            VALUES(?1,?2,1,?3-900,?3-900,?3-899,0,'1',?4,?3-60,?3+1000,'admin_kick',?3-60,?3-60,?3-60)",
            params![CHAT,user,NOW,avatar]).unwrap();
        sql.execute(
            "INSERT INTO bans(chat_id,user_id,banned_at,by_id) VALUES(?1,?2,?3-60,81)",
            [CHAT, user, NOW],
        )
        .unwrap();
        sql.execute(
            "INSERT INTO learner_feature_removals VALUES(?1,?2,1,?3-60)",
            [CHAT, user, NOW],
        )
        .unwrap();
    }
    let wire = Arc::new(FakeTelegram::default());
    let bot = Bot::new(wire.clone(), 1, "test_bot");
    let preview = backfill(s.clone(), &db, None, &clock).await.unwrap();
    assert_eq!(preview["eligible"], 2);
    assert!(wire.calls().is_empty());
    for key in ["original", "changed"] {
        wire.push_result(
            "getUserProfilePhotos",
            Ok(json!({"total_count":1,"photos":[[
                {"file_id":"fixture", "file_unique_id":key,"width":160,"height":160}
            ]]})),
        );
    }
    wire.push_result(
        "getFile",
        Ok(json!({"file_unique_id":"original","file_path":"photos/example.jpg"})),
    );
    let pixels = RgbImage::from_fn(160, 160, |x, y| {
        if x < 80 && y < 80 {
            Rgb([255, 0, 0])
        } else {
            Rgb([0, 127, 255])
        }
    });
    let mut bytes = Vec::new();
    JpegEncoder::new(&mut bytes).encode_image(&pixels).unwrap();
    wire.push_download(Some(bytes));
    let result = backfill(s.clone(), &db, Some(&bot), &clock).await.unwrap();
    assert_eq!(result["saved"], 1, "{result}");
    assert_eq!(result["changed"], 1);
    assert_eq!(wire.calls().iter().filter(|(m, _)| m == "getFile").count(), 1);
    assert_eq!(db.avatar_votes(CHAT, NOW).await.unwrap().len(), 1);
    assert_eq!(backfill(s, &db, None, &clock).await.unwrap()["eligible"], 1);
    sql.execute("UPDATE learner_member_features SET reversed_at=?1", [NOW])
        .unwrap();
    assert!(db.avatar_votes(CHAT, NOW).await.unwrap().is_empty());
}
