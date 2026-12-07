use std::path::{Path, PathBuf};

use rusqlite::Connection;
use tempfile::TempDir;
use zeta_gate::db::{CapSlot, Db, NewSession, ReviewClaim, ReviewRequest, Transition};

const CHAT: i64 = -1001234567890;
const NOW: i64 = 1796300000;
const A: &str = "192.0.2.1";
const B: &str = "198.51.100.1";
const C: &str = "2001:db8:1:2::/64";

fn db_path() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gate.db");
    (dir, path)
}

async fn create(db: &Db, sid: &str, kind: &str, user_id: i64, chat_id: i64, expires_at: i64) {
    db.create_session(NewSession {
        sid,
        kind,
        chat_id,
        chat_title: "Example Group",
        user_id,
        user_name: "Example Member",
        now: NOW - 2,
        expires_at,
        query_id: None,
        user_chat_id: None,
        restore_perms: None,
    })
    .await
    .unwrap();
}

fn evidence(path: &Path, sid: &str) -> Vec<(String, String, i64)> {
    let conn = Connection::open(path).unwrap();
    conn.prepare("SELECT stage, bucket, at FROM session_ips WHERE sid=? ORDER BY rowid")
        .unwrap()
        .query_map([sid], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[tokio::test]
async fn records_admitted_stages_across_page_reopens_and_preserves_state_at_expiry() {
    let (_dir, path) = db_path();
    let db = Db::open(&path).await.unwrap();
    create(&db, "target", "direct", 1, CHAT, NOW + 10).await;
    create(&db, "other", "direct", 2, CHAT, NOW + 10).await;
    assert!(
        db.open_page_with_env("target", "page-a", A, "agent", Some("{}".into()), NOW)
            .await
            .unwrap()
    );
    assert!(
        db.open_page_with_env("target", "page-b", B, "agent", None, NOW + 1)
            .await
            .unwrap()
    );
    assert_eq!(db.session_by_page_token("page-a").await.unwrap(), None);
    assert_eq!(
        db.session_by_page_token("page-b")
            .await
            .unwrap()
            .unwrap()
            .page_ip
            .as_deref(),
        Some(B)
    );
    assert!(
        db.open_page_with_env("other", "page-b", C, "agent", None, NOW + 1)
            .await
            .is_err()
    );
    assert!(evidence(&path, "other").is_empty());

    assert_eq!(
        db.reserve_challenge("target", A, NOW + 2, 1).await.unwrap(),
        CapSlot::Allowed
    );
    assert_eq!(
        db.reserve_challenge("target", C, NOW + 2, 1).await.unwrap(),
        CapSlot::Limit
    );
    db.bind("other-challenge", "challenge", "other", NOW).await.unwrap();
    assert_eq!(
        db.reserve_redeem("target", "other-challenge", C, NOW + 3, 2)
            .await
            .unwrap(),
        CapSlot::Unbound
    );
    db.bind("target-challenge", "challenge", "target", NOW).await.unwrap();
    assert_eq!(
        db.reserve_redeem("target", "target-challenge", A, NOW + 3, 2)
            .await
            .unwrap(),
        CapSlot::Allowed
    );
    db.bind("target-proof", "token", "target", NOW).await.unwrap();
    assert_eq!(
        db.consume_completion("target", "target-proof", B, NOW + 4)
            .await
            .unwrap(),
        Some(1)
    );

    assert!(db.transition("target", Transition::to("review")).await.unwrap());
    assert!(
        db.open_page_with_env("target", "page-review", B, "agent", None, NOW + 5)
            .await
            .unwrap()
    );
    assert_eq!(
        db.reserve_challenge("target", C, NOW + 5, 2).await.unwrap(),
        CapSlot::Inactive
    );
    assert!(
        !db.open_page_with_env("target", "page-expired", C, "agent", None, NOW + 10)
            .await
            .unwrap()
    );
    assert_eq!(
        db.session_by_page_token("page-review")
            .await
            .unwrap()
            .unwrap()
            .challenges,
        2
    );
    assert_eq!(
        db.reserve_redeem("other", "other-challenge", C, NOW + 10, 2)
            .await
            .unwrap(),
        CapSlot::Inactive
    );
    assert_eq!(
        db.reserve_challenge("other", C, NOW + 10, 2).await.unwrap(),
        CapSlot::Inactive
    );
    db.bind("expired-proof", "token", "other", NOW).await.unwrap();
    assert_eq!(
        db.consume_completion("other", "expired-proof", C, NOW + 10)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        db.bound_sid("expired-proof", "token").await.unwrap().as_deref(),
        Some("other")
    );
    assert!(evidence(&path, "other").is_empty());
    assert_eq!(
        evidence(&path, "target"),
        [
            ("open", A, NOW),
            ("open", B, NOW + 1),
            ("challenge", A, NOW + 2),
            ("redeem", A, NOW + 3),
            ("complete", B, NOW + 4),
            ("open", B, NOW + 5)
        ]
        .map(|(stage, bucket, at)| (stage.to_owned(), bucket.to_owned(), at)),
    );
    let env: (String, i64) = Connection::open(&path)
        .unwrap()
        .query_row("SELECT env, redeems FROM session_meta WHERE sid='target'", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(env, ("{}".into(), 1));
    db.close().await.unwrap();
}

#[tokio::test]
async fn counts_only_distinct_recent_bound_redeemers_and_uses_max_across_buckets() {
    let db = Db::open(":memory:").await.unwrap();
    for (sid, user_id, bucket, at) in [
        ("nat-only", 7, A, NOW),
        ("prior-a", 2, A, NOW - 1),
        ("same-user-a", 2, A, NOW),
        ("different-user-a", 3, A, NOW),
        ("prior-b", 5, B, NOW),
        ("unrelated", 6, C, NOW),
    ] {
        create(&db, sid, "direct", user_id, CHAT, NOW + 20).await;
        if sid == "nat-only" {
            assert!(
                db.open_page_with_env(sid, "nat-page", bucket, "agent", None, at)
                    .await
                    .unwrap()
            );
        } else {
            db.bind(sid, "challenge", sid, at).await.unwrap();
            for _ in 0..2 {
                assert_eq!(
                    db.reserve_redeem(sid, sid, bucket, at, 2).await.unwrap(),
                    CapSlot::Allowed
                );
            }
        }
    }
    create(&db, "target", "direct", 1, CHAT, NOW + 20).await;
    assert!(
        db.open_page_with_env("target", "page-a", A, "agent", None, NOW)
            .await
            .unwrap()
    );
    assert!(
        db.open_page_with_env("target", "page-b", B, "agent", None, NOW + 2)
            .await
            .unwrap()
    );
    db.bind("proof", "token", "target", NOW).await.unwrap();
    assert_eq!(
        db.consume_completion("target", "proof", B, NOW + 2).await.unwrap(),
        Some(1)
    );
    // A contributes two distinct users, B contributes one, and C was never touched.
    assert_eq!(db.max_recent_redeemers("target", NOW).await.unwrap(), 2);
    assert_eq!(db.max_recent_redeemers("target", NOW - 1).await.unwrap(), 2);
    assert_eq!(db.max_recent_redeemers("target", NOW + 1).await.unwrap(), 0);
    db.close().await.unwrap();
}

#[tokio::test]
async fn serializes_redeem_and_completion_across_connections_and_rolls_back_a_partial_completion() {
    let (_dir, path) = db_path();
    let db = Db::open(&path).await.unwrap();
    let other = Db::open(&path).await.unwrap();
    create(&db, "target", "direct", 1, CHAT, NOW + 20).await;
    db.bind("challenge", "challenge", "target", NOW).await.unwrap();
    let (one, two) = tokio::join!(
        db.reserve_redeem("target", "challenge", A, NOW, 1),
        other.reserve_redeem("target", "challenge", B, NOW, 1),
    );
    let outcomes = [one.unwrap(), two.unwrap()];
    assert!(outcomes.contains(&CapSlot::Allowed));
    assert!(outcomes.contains(&CapSlot::Limit));

    db.bind("proof", "token", "target", NOW).await.unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_complete BEFORE INSERT ON session_ips WHEN NEW.stage='complete' \
         BEGIN SELECT RAISE(ABORT, 'test evidence write failure'); END;",
    )
    .unwrap();
    assert!(db.consume_completion("target", "proof", A, NOW).await.is_err());
    assert_eq!(db.get_session("target").await.unwrap().unwrap().attempts, 0);
    assert_eq!(db.bound_sid("proof", "token").await.unwrap().as_deref(), Some("target"));
    conn.execute_batch("DROP TRIGGER fail_complete").unwrap();
    drop(conn);

    let (one, two) = tokio::join!(
        db.consume_completion("target", "proof", A, NOW),
        other.consume_completion("target", "proof", B, NOW),
    );
    let outcomes = [one.unwrap(), two.unwrap()];
    assert!(outcomes.contains(&Some(1)));
    assert!(outcomes.contains(&None));
    assert_eq!(db.bound_sid("proof", "token").await.unwrap(), None);
    assert_eq!(
        evidence(&path, "target")
            .iter()
            .map(|entry| entry.0.as_str())
            .collect::<Vec<_>>(),
        ["redeem", "complete"]
    );
    other.close().await.unwrap();
    db.close().await.unwrap();
}

#[tokio::test]
async fn shares_chat_quota_without_changing_busy_sessions_and_exempts_native_handoffs() {
    let (_dir, path) = db_path();
    let db = Db::open(&path).await.unwrap();
    let other = Db::open(&path).await.unwrap();
    let expiry = NOW + 1200;
    create(&db, "first", "direct", 1, CHAT, expiry).await;
    create(&db, "second", "direct", 2, CHAT, expiry).await;
    let request = |now, manual| ReviewRequest {
        reason: "review",
        flags: &[],
        now,
        manual,
        limit: 1,
        timeout: 1800,
    };
    assert_eq!(
        db.begin_review("first", request(NOW, true)).await.unwrap(),
        ReviewClaim::Inactive
    );
    for (sid, token) in [("first", "first-page"), ("second", "second-page")] {
        assert!(db.open_page_with_env(sid, token, A, "agent", None, NOW).await.unwrap());
    }
    let (one, two) = tokio::join!(
        db.begin_review("first", request(NOW, true)),
        other.begin_review("second", request(NOW, true)),
    );
    let (started, busy) = match (one.unwrap(), two.unwrap()) {
        (ReviewClaim::Started, ReviewClaim::Busy) => ("first", "second"),
        (ReviewClaim::Busy, ReviewClaim::Started) => ("second", "first"),
        claims => panic!("unexpected claims {claims:?}"),
    };
    let card = db.get_session(started).await.unwrap().unwrap();
    assert_eq!(
        (&*card.status, card.review_requested, card.expires_at, card.decided_at),
        ("review", 1, expiry, None)
    );
    let denied = db.get_session(busy).await.unwrap().unwrap();
    assert_eq!(
        (
            &*denied.status,
            denied.review_requested,
            denied.expires_at,
            denied.reason
        ),
        ("pending", 0, expiry, None)
    );
    assert_eq!(
        db.begin_review(started, request(NOW, true)).await.unwrap(),
        ReviewClaim::Inactive
    );
    assert_eq!(
        db.begin_review(busy, request(NOW + 599, false)).await.unwrap(),
        ReviewClaim::Busy
    );

    for (sid, kind, user_id) in [("guard", "guard", 3), ("classic", "classic", 4)] {
        create(&db, sid, kind, user_id, CHAT, expiry).await;
        db.set_page_token(sid, sid, A, "agent").await.unwrap(); // P2 sessions have no open evidence yet.
        assert_eq!(
            db.begin_review(sid, request(NOW + 599, true)).await.unwrap(),
            ReviewClaim::Started
        );
        let handed_off = db.get_session(sid).await.unwrap().unwrap();
        assert_eq!(
            (
                &*handed_off.status,
                handed_off.review_requested,
                handed_off.expires_at,
                handed_off.decided_at
            ),
            ("handed_off", 1, expiry, Some(NOW + 599))
        );
    }
    create(&db, "unrelated", "direct", 5, CHAT - 1, expiry).await;
    assert_eq!(
        db.begin_review("unrelated", request(NOW + 599, false)).await.unwrap(),
        ReviewClaim::Started
    );
    assert_eq!(
        db.begin_review(busy, request(NOW + 600, true)).await.unwrap(),
        ReviewClaim::Started
    );
    assert_eq!(db.get_session(busy).await.unwrap().unwrap().expires_at, expiry);
    create(&db, "expired", "direct", 6, CHAT, NOW).await;
    assert_eq!(
        db.begin_review("expired", request(NOW, false)).await.unwrap(),
        ReviewClaim::Inactive
    );

    db.prune(NOW + 600).await.unwrap();
    let conn = Connection::open(&path).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM review_prompts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2);
    drop(conn);
    other.close().await.unwrap();
    db.close().await.unwrap();
}
