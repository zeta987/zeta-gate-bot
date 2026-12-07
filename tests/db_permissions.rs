use std::path::{Path, PathBuf};

use rusqlite::Connection;
use tempfile::TempDir;
use zeta_gate::db::{Db, NewSession, PermissionAction, PermissionActionResult, Transition};

const CHAT: i64 = -1001234567890;
const USER: i64 = 1000001;
const NOW: i64 = 1796300000;
const EXPIRES: i64 = NOW + 300;
const PAYLOAD: &str = r#"{"can_send_messages":true}"#;

fn db_path() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gate.db");
    (dir, path)
}

async fn create(db: &Db, sid: &str, kind: &str, chat_id: i64, user_id: i64) {
    db.create_session(NewSession {
        sid,
        kind,
        chat_id,
        chat_title: "Example Group",
        user_id,
        user_name: "Example User",
        now: NOW - 60,
        expires_at: EXPIRES,
        query_id: None,
        user_chat_id: None,
        restore_perms: None,
    })
    .await
    .unwrap();
}

async fn enqueue(db: &Db, sid: &str, now: i64) -> i64 {
    db.pass_and_enqueue_permission(sid, now, "cap_ok", None, "lift", PAYLOAD)
        .await
        .unwrap()
        .unwrap()
}

fn persisted_action(path: &Path, id: i64) -> (String, i64, i64) {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT status, attempts, due_at FROM permission_actions WHERE id=?",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

#[tokio::test]
async fn prunes_only_old_finished_permission_actions() {
    let (_dir, path) = db_path();
    let db = Db::open(&path).await.unwrap();
    let mut expired = Vec::new();
    for (index, outcome) in [
        PermissionActionResult::Succeeded,
        PermissionActionResult::Failed,
        PermissionActionResult::Cancelled,
    ]
    .into_iter()
    .enumerate()
    {
        let sid = format!("old-{index}");
        create(&db, &sid, "direct", CHAT, USER + index as i64).await;
        let id = enqueue(&db, &sid, NOW).await;
        assert!(db.finish_permission_action(id, 0, outcome).await.unwrap());
        expired.push(id);
    }
    create(&db, "pending", "direct", CHAT, USER + 10).await;
    let pending = enqueue(&db, "pending", NOW).await;
    create(&db, "recent", "direct", CHAT, USER + 11).await;
    let recent = enqueue(&db, "recent", NOW + 1).await;
    assert!(
        db.finish_permission_action(recent, 0, PermissionActionResult::Succeeded)
            .await
            .unwrap()
    );
    db.prune(NOW + 30 * 86400 + 1).await.unwrap();
    let conn = Connection::open(&path).unwrap();
    for id in expired {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM permission_actions WHERE id=?)",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!exists);
    }
    assert_eq!(persisted_action(&path, pending).0, "pending");
    assert_eq!(persisted_action(&path, recent).0, "succeeded");
}

#[tokio::test]
async fn only_one_connection_can_pass_and_enqueue_for_a_review_session() {
    let (_dir, path) = db_path();
    let db = Db::open(&path).await.unwrap();
    let other = Db::open(&path).await.unwrap();
    create(&db, "native", "classic", CHAT, USER).await;
    assert_eq!(
        db.pass_and_enqueue_permission("native", NOW, "cap_ok", None, "lift", PAYLOAD)
            .await
            .unwrap(),
        None
    );
    assert_eq!(db.get_session("native").await.unwrap().unwrap().status, "pending");

    create(&db, "direct", "direct", CHAT, USER).await;
    assert!(
        db.transition(
            "direct",
            Transition {
                flags: Some(&["needs_review".to_owned()]),
                ..Transition::to("review")
            }
        )
        .await
        .unwrap()
    );
    db.add_failure(CHAT, USER, NOW - 10).await.unwrap();
    db.add_failure(CHAT, USER + 1, NOW - 10).await.unwrap();
    db.add_failure(CHAT - 1, USER, NOW - 10).await.unwrap();
    let (first, second) = tokio::join!(
        db.pass_and_enqueue_permission("direct", NOW, "admin:1", None, "restore", PAYLOAD),
        other.pass_and_enqueue_permission("direct", NOW, "admin:1", None, "restore", PAYLOAD),
    );
    let results = [first.unwrap(), second.unwrap()];
    assert_eq!(results.iter().flatten().count(), 1);
    let id = results.into_iter().flatten().next().unwrap();
    let session = db.get_session("direct").await.unwrap().unwrap();
    assert_eq!(session.status, "passed");
    assert_eq!(session.decided_at, Some(NOW));
    assert_eq!(session.reason.as_deref(), Some("admin:1"));
    assert_eq!(session.flags.as_deref(), Some(r#"["needs_review"]"#));
    assert_eq!(session.expires_at, EXPIRES);
    assert_eq!(db.failures_since(CHAT, USER, 0).await.unwrap(), 0);
    assert_eq!(db.failures_since(CHAT, USER + 1, 0).await.unwrap(), 1);
    assert_eq!(db.failures_since(CHAT - 1, USER, 0).await.unwrap(), 1);
    assert_eq!(
        db.due_permission_actions(NOW).await.unwrap(),
        [PermissionAction {
            id,
            chat_id: CHAT,
            user_id: USER,
            kind: "restore".to_owned(),
            payload: PAYLOAD.to_owned(),
            due_at: NOW,
            attempts: 0,
            created_at: NOW,
        }]
    );
    other.close().await.unwrap();
    db.close().await.unwrap();
}

#[tokio::test]
async fn failure_after_queue_insert_rolls_back_the_queue_and_pass() {
    let (_dir, path) = db_path();
    let db = Db::open(&path).await.unwrap();
    create(&db, "direct", "direct", CHAT, USER).await;
    db.add_failure(CHAT, USER, NOW - 10).await.unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER cannot_clear_failures BEFORE DELETE ON failures \
         BEGIN SELECT RAISE(ABORT, 'test failure while clearing history'); END;",
    )
    .unwrap();
    assert!(
        db.pass_and_enqueue_permission("direct", NOW, "cap_ok", Some(&["flag".into()]), "lift", PAYLOAD)
            .await
            .is_err()
    );
    let session = db.get_session("direct").await.unwrap().unwrap();
    assert_eq!(session.status, "pending");
    assert_eq!(session.decided_at, None);
    assert_eq!(session.flags, None);
    assert!(db.due_permission_actions(NOW).await.unwrap().is_empty());
    assert_eq!(db.failures_since(CHAT, USER, 0).await.unwrap(), 1);

    conn.execute_batch("DROP TRIGGER cannot_clear_failures").unwrap();
    drop(conn);
    let id = db
        .pass_and_enqueue_permission("direct", NOW, "cap_ok", Some(&["flag".into()]), "lift", PAYLOAD)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        db.get_session("direct").await.unwrap().unwrap().flags.as_deref(),
        Some(r#"["flag"]"#)
    );
    assert!(db.pending_permission_action(id, NOW).await.unwrap().is_some());
    db.close().await.unwrap();
}

#[tokio::test]
async fn retry_due_time_and_attempt_cas_survive_reopen_with_stable_due_order() {
    let (_dir, path) = db_path();
    let db = Db::open(&path).await.unwrap();
    for sid in ["first", "earliest", "latest"] {
        create(&db, sid, "direct", CHAT, USER).await;
    }
    let first = enqueue(&db, "first", NOW).await;
    let earliest = enqueue(&db, "earliest", NOW - 1).await;
    let latest = enqueue(&db, "latest", NOW).await;
    let due = db.due_permission_actions(NOW - 1).await.unwrap();
    assert_eq!(due.iter().map(|action| action.id).collect::<Vec<_>>(), [earliest]);
    let due = db.due_permission_actions(NOW).await.unwrap();
    assert_eq!(
        due.iter().map(|action| action.id).collect::<Vec<_>>(),
        [earliest, first, latest]
    );

    assert!(
        db.finish_permission_action(earliest, 0, PermissionActionResult::Retry { due_at: NOW + 30 })
            .await
            .unwrap()
    );
    assert!(
        !db.finish_permission_action(earliest, 0, PermissionActionResult::Succeeded)
            .await
            .unwrap()
    );
    assert_eq!(db.pending_permission_action(earliest, NOW + 29).await.unwrap(), None);
    assert!(
        db.finish_permission_action(first, 0, PermissionActionResult::Succeeded)
            .await
            .unwrap()
    );
    assert!(
        db.finish_permission_action(latest, 0, PermissionActionResult::Failed)
            .await
            .unwrap()
    );
    assert_eq!(persisted_action(&path, first), ("succeeded".into(), 1, NOW));
    assert_eq!(persisted_action(&path, latest), ("failed".into(), 1, NOW));
    db.close().await.unwrap();

    let db = Db::open(&path).await.unwrap();
    let due = db.due_permission_actions(NOW + 30).await.unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!((due[0].id, due[0].attempts, due[0].due_at), (earliest, 1, NOW + 30));
    assert!(
        !db.finish_permission_action(earliest, 0, PermissionActionResult::Deferred { due_at: NOW + 45 })
            .await
            .unwrap()
    );
    assert!(
        db.finish_permission_action(earliest, 1, PermissionActionResult::Deferred { due_at: NOW + 45 })
            .await
            .unwrap()
    );
    assert_eq!(db.pending_permission_action(earliest, NOW + 44).await.unwrap(), None);
    let at_expiry = db.pending_permission_action(earliest, NOW + 45).await.unwrap().unwrap();
    assert_eq!((at_expiry.attempts, at_expiry.due_at), (1, NOW + 45));
    assert!(
        db.finish_permission_action(earliest, 1, PermissionActionResult::Succeeded)
            .await
            .unwrap()
    );
    assert_eq!(persisted_action(&path, earliest), ("succeeded".into(), 2, NOW + 45));
    assert!(db.due_permission_actions(NOW + 45).await.unwrap().is_empty());
    db.close().await.unwrap();
}

#[tokio::test]
async fn admin_cancellation_is_member_scoped_inclusive_and_respects_terminal_states() {
    let (_dir, path) = db_path();
    let db = Db::open(&path).await.unwrap();
    for (sid, chat, user) in [
        ("older", CHAT, USER),
        ("equal", CHAT, USER),
        ("newer", CHAT, USER),
        ("other-chat", CHAT - 1, USER),
        ("other-user", CHAT, USER + 1),
        ("terminal", CHAT, USER),
    ] {
        create(&db, sid, "direct", chat, user).await;
    }
    let older = enqueue(&db, "older", NOW - 1).await;
    let equal = enqueue(&db, "equal", NOW).await;
    let newer = enqueue(&db, "newer", NOW + 1).await;
    let other_chat = enqueue(&db, "other-chat", NOW - 1).await;
    let other_user = enqueue(&db, "other-user", NOW - 1).await;
    let terminal = enqueue(&db, "terminal", NOW - 1).await;
    assert!(
        db.finish_permission_action(older, 0, PermissionActionResult::Retry { due_at: NOW + 30 })
            .await
            .unwrap()
    );
    assert!(
        db.finish_permission_action(terminal, 0, PermissionActionResult::Succeeded)
            .await
            .unwrap()
    );

    db.cancel_pending_permissions(CHAT, USER, NOW).await.unwrap();
    assert_eq!(persisted_action(&path, older), ("cancelled".into(), 1, NOW + 30));
    assert_eq!(persisted_action(&path, equal), ("cancelled".into(), 0, NOW));
    assert_eq!(persisted_action(&path, terminal), ("succeeded".into(), 1, NOW - 1));
    assert!(
        !db.finish_permission_action(older, 1, PermissionActionResult::Succeeded)
            .await
            .unwrap()
    );
    assert_eq!(db.pending_permission_action(older, NOW + 30).await.unwrap(), None);
    let due = db.due_permission_actions(NOW + 30).await.unwrap();
    assert_eq!(
        due.iter().map(|action| action.id).collect::<Vec<_>>(),
        [other_chat, other_user, newer]
    );
    assert!(
        db.finish_permission_action(newer, 0, PermissionActionResult::Cancelled)
            .await
            .unwrap()
    );
    assert_eq!(persisted_action(&path, newer), ("cancelled".into(), 0, NOW + 1));
    db.close().await.unwrap();
}
