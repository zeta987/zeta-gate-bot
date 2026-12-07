use std::path::PathBuf;

use rusqlite::Connection;
use tempfile::TempDir;
use zeta_gate::db::moderation::{Case, MemberMeta, Revision};
use zeta_gate::db::{Db, NewSession};
use zeta_gate::spam::{DestKind, Destination, Reason};

const CHAT: i64 = -1002345678901;
const CHANNEL: i64 = -1003456789012;
const USER: i64 = 42;
const MESSAGE: i64 = 50;
const NOW: i64 = 1796300000;
const DAY: i64 = 86400;

fn database_path() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("moderation.db");
    (dir, path)
}

fn observation(message_id: i64, revision: i64) -> Revision {
    Revision {
        chat_id: CHAT,
        message_id,
        revision,
        user_id: Some(USER),
        sender_chat_id: None,
        date: NOW - 1,
        edit_date: None,
        digest: format!("test-digest-{message_id}-{revision}"),
        dense_len: 25,
        destinations: vec![Destination {
            kind: DestKind::Handle,
            value: "example_seller_bot".into(),
            framed: false,
            is_bot: true,
        }],
        score: 5.5,
        reasons: vec![Reason {
            code: "lexicon".into(),
            points: 3.0,
            evidence: "test evidence".into(),
        }],
        excerpt: Some("test excerpt".into()),
        snapshot: r#"{"norm":"moderation fixture"}"#.into(),
        lexicon: 6.0,
        non_tenured: true,
    }
}

fn moderation_case(message_id: i64, action: &str, state: &str, at: i64) -> Case {
    Case {
        id: 0,
        chat_id: CHAT,
        user_id: USER,
        message_id,
        revision: 1,
        score: 5.5,
        reasons: observation(message_id, 1).reasons,
        action: action.into(),
        state: state.into(),
        card_chat_id: None,
        card_message_id: None,
        created_at: at,
        decided_by: None,
        decided_at: None,
    }
}

#[tokio::test]
async fn v5_learner_backfill_adopts_live_and_archived_flagged_outcomes_once() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let file = dir.path().join("v4.db");
    let db = Db::open(&file).await.unwrap();
    let mut states = vec![
        ("confirmed", "lexicon", true, Some(1)),
        ("legit", "lexicon", false, Some(-1)),
        ("undone", "destination", false, Some(-1)),
        ("banned", "lexicon", false, None),
        ("open", "lexicon", false, None),
        ("manual_mute", "lexicon", false, None),
        ("deleted", "lexicon", false, None),
        ("confirmed", "carrier_only", false, None),
        ("learned_ban", "warning_cap", false, None),
        ("confirmed", "no_text", false, None),
    ];
    for reason in [
        "lexicon",
        "destination",
        "dest_bot",
        "confirmed_dest",
        "provisional_dest",
        "fp_confirmed",
        "fp_provisional",
        "campaign",
        "edit_introduced",
    ] {
        states.push(("learned_ban", reason, reason == "edit_introduced", Some(1)));
    }
    let mut expected = Vec::new();
    for (index, (state, reason, archive, label)) in states.into_iter().enumerate() {
        let id = 300 + index as i64;
        let mut revision = observation(id, 1);
        revision.reasons[0].code = reason.to_owned();
        revision.snapshot = if reason == "no_text" {
            r#"{"categories":[]}"#.to_owned()
        } else {
            r#"{"norm":"星际供应","original":null,"variants":[]}"#.to_owned()
        };
        if archive {
            revision.date = NOW - 3 * DAY;
        }
        let mut case = moderation_case(id, "review", state, NOW);
        case.reasons = revision.reasons.clone();
        let case_id = db
            .save_observation(&revision, Some(&case))
            .await
            .unwrap()
            .flatten()
            .unwrap();
        if let Some(label) = label {
            expected.push((case_id, label, "星际供应".to_owned()));
        }
    }
    db.prune(NOW).await.unwrap();
    db.close().await.unwrap();
    let conn = Connection::open(&file).unwrap();
    conn.execute_batch(
        "DROP TABLE learner_reviews; DROP TABLE learner_unbans; DROP TABLE learner_hits;
         DROP TABLE learner_candidates; DROP TABLE learner_runs; DROP TABLE learner_rules;
         DROP TABLE learner_examples; DROP TABLE learner_usage; DROP TABLE learner_state; PRAGMA user_version=4;",
    )
    .unwrap();
    drop(conn);

    for iteration in 0..2 {
        let db = Db::open(&file).await.unwrap();
        db.close().await.unwrap();
        let conn = Connection::open(&file).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            10
        );
        let mut query = conn
            .prepare("SELECT case_id,label,text FROM learner_examples ORDER BY case_id")
            .unwrap();
        let actual = query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(actual, expected);
        if iteration == 0 {
            let removed = expected.remove(0).0;
            conn.execute("DELETE FROM learner_examples WHERE case_id=?", [removed])
                .unwrap();
        }
    }
}

#[tokio::test]
async fn atomically_saves_one_case_per_observation_and_rolls_back_a_failed_case() {
    let (_dir, path) = database_path();
    let db = Db::open(&path).await.unwrap();
    let other = Db::open(&path).await.unwrap();
    let revision = observation(MESSAGE, 1);
    let mut case = moderation_case(MESSAGE, "review", "open", NOW);
    let (a, b) = tokio::join!(
        db.save_observation(&revision, Some(&case)),
        other.save_observation(&revision, Some(&case))
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a.is_some(), b.is_some());
    case.id = a.or(b).unwrap().unwrap();
    assert_eq!(db.get_case(case.id).await.unwrap(), Some(case));
    assert_eq!(
        db.latest_revision(CHAT, MESSAGE).await.unwrap().as_ref(),
        Some(&revision)
    );
    assert_eq!(db.revision(CHAT, MESSAGE, 1).await.unwrap(), Some(revision));

    let mut edit = observation(MESSAGE, 2);
    edit.sender_chat_id = Some(CHANNEL);
    edit.edit_date = Some(NOW);
    assert_eq!(db.save_observation(&edit, None).await.unwrap(), Some(None));
    assert_eq!(db.latest_revision(CHAT, MESSAGE).await.unwrap().as_ref(), Some(&edit));
    assert_eq!(
        db.latest_user_revision(CHAT, CHANNEL).await.unwrap().as_ref(),
        Some(&edit)
    );
    assert_eq!(db.latest_user_revision(CHAT, USER).await.unwrap().unwrap().revision, 1);
    assert_eq!(db.latest_revision(CHAT - 1, MESSAGE).await.unwrap(), None);

    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_case BEFORE INSERT ON cases BEGIN SELECT RAISE(ABORT,'test case insert failure'); END;",
    )
    .unwrap();
    let rejected = observation(MESSAGE + 1, 1);
    let rejected_case = moderation_case(MESSAGE + 1, "review", "open", NOW);
    assert!(db.save_observation(&rejected, Some(&rejected_case)).await.is_err());
    assert_eq!(db.latest_revision(CHAT, MESSAGE + 1).await.unwrap(), None);
    drop(conn);
    other.close().await.unwrap();
    db.close().await.unwrap();
}

#[tokio::test]
async fn clean_credit_and_approval_are_independent_and_scoped_to_the_member() {
    let (_dir, path) = database_path();
    let db = Db::open(&path).await.unwrap();
    let other = Db::open(&path).await.unwrap();
    assert_eq!(db.member_meta(CHAT, USER).await.unwrap(), MemberMeta::default());
    db.approve_member(CHAT, USER).await.unwrap();
    let (a, b) = tokio::join!(
        db.credit_clean_message(CHAT, USER, NOW),
        other.credit_clean_message(CHAT, USER, NOW)
    );
    assert_ne!(a.unwrap(), b.unwrap());
    assert!(!db.credit_clean_message(CHAT, USER, NOW + 599).await.unwrap());
    assert!(db.credit_clean_message(CHAT, USER, NOW + 600).await.unwrap());
    assert!(!db.credit_clean_message(CHAT, USER, NOW - 10).await.unwrap());
    let (a, b) = tokio::join!(
        db.observe_member(CHAT, USER, NOW - 800),
        other.observe_member(CHAT, USER, NOW - 900)
    );
    a.unwrap();
    b.unwrap();
    db.observe_member(CHAT, USER, NOW + 600).await.unwrap();
    assert_eq!(
        db.member_meta(CHAT, USER).await.unwrap(),
        MemberMeta {
            approved: true,
            clean_msgs: 2,
            last_clean_at: Some(NOW + 600),
            first_seen: Some(NOW - 900),
        }
    );
    assert_eq!(db.member_meta(CHAT - 1, USER).await.unwrap(), MemberMeta::default());
    db.observe_member(CHAT, USER + 1, NOW + 1).await.unwrap();
    assert_eq!(
        db.member_meta(CHAT, USER + 1).await.unwrap(),
        MemberMeta {
            first_seen: Some(NOW + 1),
            ..MemberMeta::default()
        }
    );
    let original = observation(MESSAGE, 1);
    assert!(db.save_revision(&original).await.unwrap());
    let repost = Revision {
        message_id: MESSAGE + 1,
        date: NOW + 1200,
        ..original
    };
    assert!(db.save_revision(&repost).await.unwrap());
    assert!(
        !db.credit_clean_revision(CHAT, USER, repost.message_id, &repost.digest, NOW + 1200)
            .await
            .unwrap()
    );
    assert_eq!(db.member_meta(CHAT, USER).await.unwrap().clean_msgs, 2);
    let same_message = observation(MESSAGE + 2, 1);
    assert!(db.save_revision(&same_message).await.unwrap());
    assert!(
        db.credit_clean_revision(CHAT, USER, same_message.message_id, &same_message.digest, NOW + 1200)
            .await
            .unwrap()
    );
    other.close().await.unwrap();
    db.close().await.unwrap();
}

#[tokio::test]
async fn accounts_use_the_latest_verification_with_a_stable_tiebreak() {
    let db = Db::open(":memory:").await.unwrap();
    let session = NewSession {
        sid: "first",
        kind: "direct",
        chat_id: CHAT,
        chat_title: "Example Group",
        user_id: USER,
        user_name: "Example User",
        now: NOW,
        expires_at: NOW + 300,
        query_id: None,
        user_chat_id: None,
        restore_perms: None,
    };
    db.create_session(session).await.unwrap();
    db.set_account_flag("first", "example_seller_bot").await.unwrap();
    assert!(db.member_account_flag(CHAT, USER).await.unwrap());
    assert!(!db.member_account_flag(CHAT - 1, USER).await.unwrap());
    db.create_session(NewSession {
        sid: "second",
        ..session
    })
    .await
    .unwrap();
    assert!(!db.member_account_flag(CHAT, USER).await.unwrap());
    db.set_account_flag("second", "example_seller_bot").await.unwrap();
    assert!(db.member_account_flag(CHAT, USER).await.unwrap());
    db.close().await.unwrap();
}

#[tokio::test]
async fn cases_require_a_distinct_recent_message_and_allow_one_admin_decision() {
    let (_dir, path) = database_path();
    let db = Db::open(&path).await.unwrap();
    let other = Db::open(&path).await.unwrap();
    let id = db
        .create_case(&moderation_case(MESSAGE, "review", "open", NOW - 3599))
        .await
        .unwrap();
    let old = db
        .create_case(&moderation_case(MESSAGE + 1, "review", "open", NOW - 3601))
        .await
        .unwrap();
    let native = db
        .create_case(&moderation_case(MESSAGE + 1, "ban", "learned_ban", NOW - 20))
        .await
        .unwrap();
    assert!(!db.recent_actionable(CHAT, USER, MESSAGE, NOW).await.unwrap());
    assert!(db.recent_actionable(CHAT, USER, MESSAGE + 1, NOW).await.unwrap());
    assert!(!db.recent_actionable(CHAT - 1, USER, MESSAGE + 1, NOW).await.unwrap());
    db.set_case_card(id, CHAT + 10, 10).await.unwrap();
    let (a, b) = tokio::join!(
        db.claim_case(id, "open", "legit", 1, NOW),
        other.claim_case(id, "open", "legit", 2, NOW)
    );
    assert_ne!(a.unwrap(), b.unwrap());
    assert!(!db.recent_actionable(CHAT, USER, MESSAGE + 1, NOW).await.unwrap());
    let decided = db.get_case(id).await.unwrap().unwrap();
    assert_eq!(
        (decided.card_chat_id, decided.card_message_id),
        (Some(CHAT + 10), Some(10))
    );
    assert_eq!(decided.decided_at, Some(NOW));
    assert!(matches!(decided.decided_by, Some(1 | 2)));
    let preview = db
        .create_case(&moderation_case(MESSAGE + 2, "ban", "open", NOW))
        .await
        .unwrap();
    assert_eq!(db.latest_ban_case(CHAT, USER).await.unwrap().unwrap().id, native);
    assert!(db.claim_case(old, "open", "confirmed", 1, NOW).await.unwrap());
    assert_eq!(db.latest_ban_case(CHAT, USER).await.unwrap().unwrap().id, old);
    assert!(db.claim_case(preview, "open", "banned", 1, NOW + 1).await.unwrap());
    assert_eq!(db.latest_ban_case(CHAT, USER).await.unwrap().unwrap().id, preview);
    other.close().await.unwrap();
    db.close().await.unwrap();
}

#[tokio::test]
async fn migration_preserves_higher_versions_and_prunes_revisions_without_removing_active_cases() {
    let (_dir, path) = database_path();
    std::fs::copy(
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/python-legacy.db"),
        &path,
    )
    .unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.pragma_update(None, "user_version", 2).unwrap();
    let (existing_chat, existing_user, old_observation): (i64, i64, i64) = conn
        .query_row(
            "SELECT chat_id,user_id,updated_at FROM members WHERE joined_at IS NULL LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    drop(conn);
    let migration_started = zeta_gate::clock::Clock::unix_seconds(&zeta_gate::clock::SystemClock);
    let db = Db::open(&path).await.unwrap();
    let first_seen = db
        .member_meta(existing_chat, existing_user)
        .await
        .unwrap()
        .first_seen
        .unwrap();
    let migration_ended = zeta_gate::clock::Clock::unix_seconds(&zeta_gate::clock::SystemClock);
    assert!((migration_started - 8 * DAY..=migration_ended - 8 * DAY).contains(&first_seen));
    db.record_seen(
        existing_chat,
        existing_user,
        None,
        "Example user",
        old_observation + DAY,
    )
    .await
    .unwrap();
    let revision = Revision {
        date: NOW - 2 * DAY - 1,
        ..observation(MESSAGE, 1)
    };
    let edited = Revision {
        revision: 2,
        edit_date: Some(NOW - 2 * DAY),
        ..revision.clone()
    };
    assert!(db.save_revision(&revision).await.unwrap());
    assert!(db.save_revision(&edited).await.unwrap());
    assert!(!db.save_revision(&edited).await.unwrap());
    let old = db
        .create_case(&moderation_case(MESSAGE, "ban", "learned_ban", NOW - 30 * DAY - 1))
        .await
        .unwrap();
    let kept = db
        .create_case(&moderation_case(MESSAGE, "review", "open", NOW - 30 * DAY))
        .await
        .unwrap();

    db.prune(NOW).await.unwrap();
    assert_eq!(db.revision(CHAT, MESSAGE, 1).await.unwrap(), None);
    assert_eq!(db.latest_revision(CHAT, MESSAGE).await.unwrap(), Some(edited));
    assert_eq!(db.get_case(old).await.unwrap(), None);
    assert_eq!(db.get_case(kept).await.unwrap().unwrap().revision, 1);
    db.close().await.unwrap();

    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        10
    );
    conn.pragma_update(None, "user_version", 17).unwrap();
    drop(conn);
    let db = Db::open(&path).await.unwrap();
    assert!(db.get_case(kept).await.unwrap().is_some());
    assert_eq!(
        db.member_meta(existing_chat, existing_user).await.unwrap().first_seen,
        Some(first_seen)
    );
    db.prune(NOW + 1).await.unwrap();
    assert!(db.get_case(kept).await.unwrap().is_none());
    let next = db
        .create_case(&moderation_case(MESSAGE, "review", "open", NOW))
        .await
        .unwrap();
    assert!(next > kept);
    db.close().await.unwrap();
    assert_eq!(
        Connection::open(&path)
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        17
    );
}

#[tokio::test]
async fn early_v3_adoption_preserves_attributable_admin_labels_only() {
    const ANONYMOUS_ADMIN: i64 = 1_087_968_824;
    let (_dir, path) = database_path();
    let db = Db::open(&path).await.unwrap();
    db.approve_member(CHAT, USER).await.unwrap();
    assert!(db.credit_clean_message(CHAT, USER, NOW).await.unwrap());
    db.record_seen(CHAT, USER, None, "Example User", NOW - 30 * DAY)
        .await
        .unwrap();
    let mut case_ids = Vec::new();
    for message_id in MESSAGE..MESSAGE + 7 {
        case_ids.push(
            db.create_case(&moderation_case(message_id, "ban", "learned_ban", NOW))
                .await
                .unwrap(),
        );
    }
    db.close().await.unwrap();

    let conn = Connection::open(&path).unwrap();
    for (table, column) in [("member_meta", "first_seen"), ("labels", "admin_actor")] {
        let exists = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
                [table, column],
                |row| row.get::<_, bool>(0),
            )
            .unwrap();
        if exists {
            conn.execute_batch(&format!("ALTER TABLE {table} DROP COLUMN {column}"))
                .unwrap();
        }
    }
    for id in 1..=6i64 {
        conn.execute(
            "INSERT INTO destinations(id,chat_id,kind,value,state,source,created_at) VALUES (?,?,'handle',?,'confirmed','label',?)",
            rusqlite::params![id, CHAT, format!("example_{id}"), NOW],
        ).unwrap();
        conn.execute(
            "INSERT INTO fingerprints(id,chat_id,state,source,grams,dense_len,created_at) VALUES (?,?,'confirmed','label',?,20,?)",
            rusqlite::params![id, CHAT, id.to_le_bytes().as_slice(), NOW],
        ).unwrap();
    }
    for kind in ["destination", "fingerprint"] {
        for (case_id, reference, state, actor, retracted) in [
            (case_ids[0], 1, "provisional", Some(12), None),
            (case_ids[1], 1, "provisional", Some(13), None),
            (case_ids[2], 2, "confirmed", None, None),
            (case_ids[3], 3, "confirmed", Some(14), Some(NOW)),
            (case_ids[4], 4, "confirmed", Some(ANONYMOUS_ADMIN), None),
            (case_ids[5], 5, "confirmed", Some(CHAT), None),
            (case_ids[6], 6, "confirmed", Some(15), None),
        ] {
            conn.execute(
                "INSERT INTO labels(case_id,chat_id,kind,ref_id,state,created_at,actor_id,retracted_at) VALUES (?,?,?,?,?,?,?,?)",
                rusqlite::params![case_id, CHAT, kind, reference, state, NOW, actor, retracted],
            ).unwrap();
        }
    }
    drop(conn);

    let first_migration = zeta_gate::clock::Clock::unix_seconds(&zeta_gate::clock::SystemClock);
    for _ in 0..2 {
        let reopened = Db::open(&path).await.unwrap();
        let meta = reopened.member_meta(CHAT, USER).await.unwrap();
        reopened.close().await.unwrap();
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            10
        );
        for table in ["destinations", "fingerprints"] {
            let mut statement = conn.prepare(&format!("SELECT state FROM {table} ORDER BY id")).unwrap();
            let states = statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(
                states,
                [
                    "provisional",
                    "provisional",
                    "provisional",
                    "provisional",
                    "provisional",
                    "confirmed"
                ]
            );
        }
        let promoted_labels: i64 = conn.query_row(
            "SELECT COUNT(*) FROM labels WHERE admin_actor AND state='confirmed' AND actor_id=15 AND retracted_at IS NULL",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(promoted_labels, 2);
        let member_labels: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM labels WHERE NOT admin_actor AND state='provisional'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(member_labels, 10);
        let first_seen = meta.first_seen.unwrap();
        let now = zeta_gate::clock::Clock::unix_seconds(&zeta_gate::clock::SystemClock);
        assert!((first_migration - 8 * DAY..=now - 8 * DAY).contains(&first_seen));
        assert_eq!(
            meta,
            MemberMeta {
                approved: true,
                clean_msgs: 1,
                last_clean_at: Some(NOW),
                first_seen: Some(first_seen),
            }
        );
    }
}
