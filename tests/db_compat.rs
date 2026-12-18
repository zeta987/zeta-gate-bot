use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, types::Value};
use tempfile::TempDir;
use zeta_gate::clock::{Clock, SystemClock};
use zeta_gate::db::{Db, KickPrompt, NewSession, SessionCounter, Transition};

const CHAT: i64 = -1001234567890;
const NOW: i64 = 1796300000;
const DAY: i64 = 86400;
const PENDING: &str = "sidPending0000000000000a";
const PASSED: &str = "sidPassed00000000000000b";
const REQUEST: &str = "sidRequest0000000000000c";
const PROMPT: &str = "kp0000000001";

type Rows = Vec<Vec<Value>>;

fn fixture_copy() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("gate.db");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/python-legacy.db"),
        &copy,
    )
    .unwrap();
    (dir, copy)
}

#[tokio::test]
async fn migration_uses_join_or_preexisting_member_age() {
    let (_dir, path) = fixture_copy();
    let before = SystemClock.unix_seconds();
    let db = Db::open(&path).await.unwrap();
    let after = SystemClock.unix_seconds();
    let existing = db.member_meta(CHAT, 1_000_003).await.unwrap().first_seen.unwrap();
    assert!((before - 8 * DAY..=after - 8 * DAY).contains(&existing));
    let observed = db.member_meta(CHAT, 1_000_002).await.unwrap().first_seen;
    assert_eq!(
        observed,
        Some(
            db.get_member(CHAT, 1_000_002)
                .await
                .unwrap()
                .unwrap()
                .joined_at
                .unwrap()
        )
    );
    db.close().await.unwrap();
    let reopened = Db::open(&path).await.unwrap();
    assert_eq!(
        reopened.member_meta(CHAT, 1_000_003).await.unwrap().first_seen,
        Some(existing)
    );
}

fn rows(conn: &Connection, sql: &str) -> Rows {
    let mut statement = conn.prepare(sql).unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| (0..columns).map(|index| row.get(index)).collect())
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn legacy_snapshot(conn: &Connection, tables: &[String]) -> BTreeMap<String, (Rows, Rows)> {
    tables
        .iter()
        .map(|table| {
            let schema = rows(
                conn,
                &format!("SELECT type, name, sql FROM sqlite_schema WHERE tbl_name='{table}' ORDER BY type, name"),
            );
            // Include rowid since last_session uses it to break ties between creation timestamps.
            let records = rows(conn, &format!("SELECT rowid, * FROM \"{table}\" ORDER BY rowid"));
            (table.clone(), (schema, records))
        })
        .collect()
}

#[tokio::test]
async fn raid_migration_adds_tables_and_preserves_their_data_on_reopen() {
    let (_dir, path) = fixture_copy();
    let tables = ["gate_raids".to_owned(), "gate_raid_joiners".to_owned()];
    let before = Connection::open(&path).unwrap();
    assert!(
        rows(
            &before,
            "SELECT name FROM sqlite_schema WHERE name IN ('gate_raids','gate_raid_joiners')"
        )
        .is_empty()
    );
    drop(before);

    let db = Db::open(&path).await.unwrap();
    let session = db.get_session(PENDING).await.unwrap().unwrap();
    let migrated = Connection::open(&path).unwrap();
    migrated
        .execute(
            "INSERT INTO gate_raids(id,chat_id,started_at,manual,trigger,joins,silent_removals)
             VALUES (1,?1,?2,1,'manual',1,1)",
            rusqlite::params![CHAT, NOW],
        )
        .unwrap();
    migrated
        .execute(
            "INSERT INTO gate_raid_joiners(raid_id,chat_id,user_id,at) VALUES (1,?1,42,?2)",
            rusqlite::params![CHAT, NOW],
        )
        .unwrap();
    let snapshot = legacy_snapshot(&migrated, &tables);
    drop(migrated);
    db.close().await.unwrap();

    let reopened = Db::open(&path).await.unwrap();
    assert_eq!(reopened.get_session(PENDING).await.unwrap(), Some(session));
    assert_eq!(legacy_snapshot(&Connection::open(&path).unwrap(), &tables), snapshot);
}

#[tokio::test]
async fn adopts_python_fixture_in_place_with_additive_columns_and_preserves_legacy_rows() {
    let (_dir, path) = fixture_copy();
    let before = Connection::open(&path).unwrap();
    let legacy_tables: Vec<String> = before
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        legacy_tables,
        [
            "bans",
            "cap_bindings",
            "chats",
            "cooldowns",
            "failures",
            "ip_users",
            "kick_prompts",
            "members",
            "messages",
            "sessions",
            "usernames",
        ]
    );
    let expected = legacy_snapshot(&before, &legacy_tables);
    assert!(expected.values().all(|(_, rows)| !rows.is_empty()));
    drop(before);

    let (_expected_dir, expected_path) = fixture_copy();
    let migrated_fixture = Connection::open(expected_path).unwrap();
    migrated_fixture
        .execute_batch(
            "ALTER TABLE bans ADD COLUMN join_rule_id INTEGER;
         ALTER TABLE bans ADD COLUMN unban_stamp INTEGER;
         ALTER TABLE sessions ADD COLUMN prompt_at INTEGER;
         ALTER TABLE sessions ADD COLUMN unstarted_timeout_at INTEGER;
         ALTER TABLE sessions ADD COLUMN native_holdout_release TEXT;
         CREATE INDEX IF NOT EXISTS sessions_unstarted_timeout ON sessions(unstarted_timeout_at)
            WHERE unstarted_timeout_at IS NOT NULL;",
        )
        .unwrap();
    let mut expected = expected;
    expected.extend(legacy_snapshot(&migrated_fixture, &["bans".into(), "sessions".into()]));

    for _ in 0..2 {
        let db = Db::open(&path).await.unwrap();
        assert!(db.get_session(PENDING).await.unwrap().unwrap().active());
        db.close().await.unwrap();

        let after = Connection::open(&path).unwrap();
        assert_eq!(legacy_snapshot(&after, &legacy_tables), expected);
        assert_eq!(rows(&after, "PRAGMA user_version"), [[Value::Integer(10)]]);
        assert_eq!(rows(&after, "PRAGMA journal_mode"), [[Value::Text("wal".into())]]);

        for (table, expected_columns) in [
            ("session_ips", &["sid", "bucket", "stage", "at"][..]),
            ("session_meta", &["sid", "env", "redeems", "account_flag"][..]),
            ("teaching_commands", &["admin", "command_id", "sample_id"][..]),
            (
                "teaching_samples",
                &[
                    "id",
                    "scope",
                    "mode",
                    "identity",
                    "signature",
                    "score",
                    "command_id",
                    "created_at",
                ][..],
            ),
            (
                "permission_actions",
                &[
                    "id",
                    "chat_id",
                    "user_id",
                    "kind",
                    "payload",
                    "due_at",
                    "attempts",
                    "status",
                    "created_at",
                ][..],
            ),
        ] {
            let columns: Vec<String> = after
                .prepare(&format!("SELECT name FROM pragma_table_info('{table}') ORDER BY cid"))
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(columns, expected_columns, "{table}");
        }
    }
}

#[tokio::test]
async fn legacy_bans_stay_unstamped_and_new_stamps_survive_reopen() {
    let (_dir, path) = fixture_copy();
    let db = Db::open(&path).await.unwrap();
    db.record_ban(CHAT, 42, "Alice", None, NOW, Some(7)).await.unwrap();
    db.close().await.unwrap();

    let stamps = |conn: &Connection| {
        rows(
            conn,
            "SELECT user_id,unban_stamp FROM bans WHERE user_id IN (42,1000007) ORDER BY user_id",
        )
    };
    let expected = stamps(&Connection::open(&path).unwrap());
    assert_eq!(expected.len(), 2);
    assert!(matches!(expected[0][1], Value::Integer(_)));
    assert_eq!(expected[1][1], Value::Null);
    Db::open(&path).await.unwrap().close().await.unwrap();
    assert_eq!(stamps(&Connection::open(&path).unwrap()), expected);
}

#[tokio::test]
async fn restores_the_legacy_column_on_first_release_schema_and_keeps_higher_user_version() {
    let (_dir, path) = fixture_copy();
    let old = Connection::open(&path).unwrap();
    old.execute_batch("ALTER TABLE sessions DROP COLUMN restore_perms; PRAGMA user_version=17;")
        .unwrap();
    drop(old);

    let db = Db::open(&path).await.unwrap();
    let restored = db.get_session(PASSED).await.unwrap().unwrap();
    assert_eq!(restored.status, "passed");
    assert_eq!(restored.restore_perms, None);
    db.set_restore(PASSED, Some("{}")).await.unwrap();
    assert_eq!(
        db.get_session(PASSED).await.unwrap().unwrap().restore_perms.as_deref(),
        Some("{}")
    );
    db.close().await.unwrap();

    let after = Connection::open(&path).unwrap();
    assert_eq!(rows(&after, "PRAGMA user_version"), [[Value::Integer(17)]]);
    assert_eq!(rows(&after, "SELECT COUNT(*) FROM session_ips"), [[Value::Integer(0)]]);
}

fn new_session(sid: &str) -> NewSession<'_> {
    NewSession {
        sid,
        kind: "request",
        chat_id: CHAT,
        chat_title: "Example Group",
        user_id: 1000002,
        user_name: "新成員",
        now: NOW,
        expires_at: NOW + 60,
        query_id: Some("example"),
        user_chat_id: None,
        restore_perms: Some("{}"),
    }
}

#[tokio::test]
async fn reads_legacy_sessions_and_updates_sessions_and_bindings_atomically() {
    let (_dir, path) = fixture_copy();
    let db = Db::open(path).await.unwrap();
    let pending = db.session_by_page_token(&"f".repeat(64)).await.unwrap().unwrap();
    assert_eq!(pending.sid, PENDING);
    assert_eq!(pending.prompt_message_id, Some(501));
    assert_eq!(pending.challenges, 1);
    assert_eq!(pending.user_name, "新成員");
    let passed = db.get_session(PASSED).await.unwrap().unwrap();
    assert_eq!(passed.restore_perms.as_deref(), Some(r#"{"can_send_messages": false}"#));
    assert_eq!(passed.flags.as_deref(), Some(r#"["bh_touch_geometry"]"#));
    assert!(!passed.active());
    assert_eq!(
        db.get_session(REQUEST).await.unwrap().unwrap().query_id.as_deref(),
        Some("AAExampleQuery")
    );

    db.create_session(new_session("created")).await.unwrap();
    db.create_session(new_session("same-time")).await.unwrap();
    assert_eq!(db.last_session(CHAT, 1000002).await.unwrap().unwrap().sid, "same-time");
    db.set_prompt("created", 55).await.unwrap();
    db.set_user_chat("created", 88).await.unwrap();
    db.set_restore("created", None).await.unwrap();
    let ua = "😀".repeat(301);
    db.set_page_token("created", "token-hash", "192.0.2.3", &ua)
        .await
        .unwrap();
    assert!(
        db.set_page_token("same-time", "token-hash", "192.0.2.3", &ua)
            .await
            .is_err()
    );

    let clone = db.clone();
    let (a, b) = tokio::join!(
        db.bump("created", SessionCounter::Attempts),
        clone.bump("created", SessionCounter::Attempts)
    );
    let mut counts = [a.unwrap(), b.unwrap()];
    counts.sort();
    assert_eq!(counts, [1, 2]);
    assert_eq!(db.bump("created", SessionCounter::ReviewRequested).await.unwrap(), 1);
    assert_eq!(db.bump("missing", SessionCounter::Challenges).await.unwrap(), 0);

    assert!(
        db.transition(
            "created",
            Transition {
                now: Some(NOW),
                reason: Some("請求複核"),
                expires_at: Some(NOW),
                flags: Some(&["複核".into(), "widget".into()]),
                ..Transition::to("review")
            }
        )
        .await
        .unwrap()
    );
    let review = db.session_by_page_token("token-hash").await.unwrap().unwrap();
    assert!(review.active());
    assert_eq!(review.prompt_message_id, Some(55));
    assert_eq!(review.user_chat_id, Some(88));
    assert_eq!(review.restore_perms, None);
    assert_eq!(review.page_ua, Some("😀".repeat(300)));
    assert_eq!(review.decided_at, None);
    assert_eq!(review.flags.as_deref(), Some(r#"["複核", "widget"]"#));
    assert_eq!(db.due_sessions(NOW - 1).await.unwrap(), []);
    assert_eq!(db.due_sessions(NOW).await.unwrap(), [review]);
    assert!(
        !db.transition(
            "created",
            Transition {
                allowed_from: &[],
                ..Transition::to("passed")
            }
        )
        .await
        .unwrap()
    );
    assert!(
        !db.transition(
            "created",
            Transition {
                allowed_from: &["pending"],
                ..Transition::to("passed")
            }
        )
        .await
        .unwrap()
    );
    let (accepted, declined) = tokio::join!(
        db.transition(
            "created",
            Transition {
                now: Some(NOW),
                ..Transition::to("passed")
            }
        ),
        clone.transition(
            "created",
            Transition {
                now: Some(NOW),
                ..Transition::to("declined")
            }
        ),
    );
    assert_ne!(accepted.unwrap(), declined.unwrap());
    let decided = db.get_session("created").await.unwrap().unwrap();
    assert_eq!(decided.decided_at, Some(NOW));
    assert_eq!(decided.reason.as_deref(), Some("請求複核"));
    assert_eq!(
        db.active_session(CHAT, 1000002).await.unwrap().unwrap().sid,
        "same-time"
    );

    let digest = "a".repeat(64);
    assert_eq!(
        db.bound_sid(&digest, "challenge").await.unwrap().as_deref(),
        Some(PENDING)
    );
    db.bind(&digest, "challenge", "created", NOW).await.unwrap();
    db.bind(&digest, "token", "created", NOW).await.unwrap();
    assert!(!db.consume_binding(&digest, "challenge", "created").await.unwrap());
    let (a, b) = tokio::join!(
        db.consume_binding(&digest, "challenge", PENDING),
        clone.consume_binding(&digest, "challenge", PENDING),
    );
    assert_ne!(a.unwrap(), b.unwrap());
    assert_eq!(db.bound_sid(&digest, "challenge").await.unwrap(), None);
    assert_eq!(
        db.bound_sid(&digest, "token").await.unwrap().as_deref(),
        Some("created")
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn preserves_membership_episodes_and_claims_cooldowns_and_prompts_once() {
    let (_dir, path) = fixture_copy();
    let db = Db::open(&path).await.unwrap();
    assert_eq!(db.get_member(CHAT, 1000003).await.unwrap().unwrap().joined_at, None);
    assert_eq!(
        db.get_member(CHAT, 1000004).await.unwrap().unwrap().source.as_deref(),
        Some("left")
    );
    assert_eq!(db.resolve_username("@@VETERAN_USER").await.unwrap(), Some(1000001));
    db.record_join(CHAT, 1000004, NOW, "join", Some("Rejoined"), "Example")
        .await
        .unwrap();
    db.record_seen(CHAT, 1000004, Some("NewHandle"), "Example", NOW + 6)
        .await
        .unwrap();
    let updated = db.get_member(CHAT, 1000004).await.unwrap().unwrap();
    assert_eq!(updated.joined_at, Some(NOW));
    assert_eq!(updated.source.as_deref(), Some("join"));
    db.record_leave(CHAT, 1000004).await.unwrap();
    let left = db.get_member(CHAT, 1000004).await.unwrap().unwrap();
    assert_eq!(left.source.as_deref(), Some("left"));
    assert_eq!(left.joined_at, Some(NOW));
    db.record_seen(CHAT, 1000010, None, "Unknown", NOW).await.unwrap();
    assert_eq!(db.get_member(CHAT, 1000010).await.unwrap().unwrap().joined_at, None);
    assert_eq!(db.resolve_username("@NEWHANDLE").await.unwrap(), Some(1000004));
    db.note_username(Some("NEWHANDLE"), 1000010, NOW + 7).await.unwrap();
    assert_eq!(db.resolve_username("@newhandle").await.unwrap(), Some(1000010));
    db.note_chat(CHAT, "Renamed Group", NOW + 5).await.unwrap();
    let conn = Connection::open(path).unwrap();
    assert_eq!(
        rows(&conn, "SELECT title, first_seen_at FROM chats"),
        [[Value::Text("Renamed Group".into()), Value::Integer(NOW)]]
    );
    drop(conn);

    assert_eq!(db.reserve_cooldown(CHAT, 1000001, 60, NOW).await.unwrap(), 55);
    db.clear_cooldown(CHAT, 1000001, Some(NOW + 54)).await.unwrap();
    assert_eq!(db.reserve_cooldown(CHAT, 1000001, 60, NOW).await.unwrap(), 55);
    db.clear_cooldown(CHAT, 1000001, Some(NOW + 55)).await.unwrap();
    let clone = db.clone();
    let (a, b) = tokio::join!(
        db.reserve_cooldown(CHAT, 1000001, 60, NOW),
        clone.reserve_cooldown(CHAT, 1000001, 60, NOW),
    );
    let mut remaining = [a.unwrap(), b.unwrap()];
    remaining.sort();
    assert_eq!(remaining, [0, 60]);
    db.clear_cooldown(CHAT, 1000001, None).await.unwrap();
    assert_eq!(db.reserve_cooldown(CHAT, 1000001, 60, NOW).await.unwrap(), 0);
    assert_eq!(db.reserve_cooldown(CHAT, 1000001, 60, NOW + 60).await.unwrap(), 0);

    assert_eq!(db.kick_prompt_owner(PROMPT).await.unwrap(), Some(1000001));
    assert_eq!(db.take_kick_prompt(PROMPT, CHAT, 1000001).await.unwrap(), None); // Fixture state is "open".
    let prompt = KickPrompt {
        id: "new-prompt".into(),
        chat_id: CHAT,
        actor_id: 1000001,
        target_id: 1000008,
        target_message_id: 777,
        cooldown_until: NOW + 60,
        created_at: NOW,
        state: "pending".into(),
    };
    db.create_kick_prompt(&prompt).await.unwrap();
    assert_eq!(db.take_kick_prompt(&prompt.id, CHAT, 1000008).await.unwrap(), None);
    assert_eq!(db.take_kick_prompt(&prompt.id, CHAT - 1, 1000001).await.unwrap(), None);
    let (a, b) = tokio::join!(
        db.take_kick_prompt(&prompt.id, CHAT, 1000001),
        clone.take_kick_prompt(&prompt.id, CHAT, 1000001),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a.is_some(), b.is_some());
    assert_eq!(
        a.or(b).unwrap(),
        KickPrompt {
            state: "used".into(),
            ..prompt
        }
    );
    assert_eq!(db.kick_prompt_owner("new-prompt").await.unwrap(), Some(1000001));
    db.close().await.unwrap();
}

#[tokio::test]
async fn queries_legacy_bans_failures_messages_and_ips() {
    let (_dir, path) = fixture_copy();
    let db = Db::open(path).await.unwrap();
    let old_ban = db.ban_record(CHAT, 1000007).await.unwrap().unwrap();
    assert_eq!(old_ban.name.as_deref(), Some("Spam Seller"));
    assert_eq!(old_ban.banned_at, NOW - 400);
    assert_eq!(
        db.banned_username(CHAT, "@@EXAMPLE_SELLER").await.unwrap(),
        Some(1000007)
    );
    assert_eq!(db.find_bans(CHAT, "   @Seller  ", 10).await.unwrap(), [old_ban]);
    db.record_ban(CHAT, 1000007, "Renamed", Some("NewSeller"), NOW, Some(1000001))
        .await
        .unwrap();
    db.record_ban(CHAT, 1000008, "Another", Some(""), NOW - 10, None)
        .await
        .unwrap();
    assert_eq!(db.banned_username(CHAT, "@example_seller").await.unwrap(), None);
    let recent = db.recent_bans(CHAT, 2).await.unwrap();
    assert_eq!(recent[0].username.as_deref(), Some("newseller"));
    assert_eq!(recent[1].username, None);
    db.remove_ban(CHAT, 1000007).await.unwrap();
    assert_eq!(db.ban_record(CHAT, 1000007).await.unwrap(), None);

    assert_eq!(db.failures_since(CHAT, 1000009, NOW - 1000).await.unwrap(), 1);
    assert_eq!(db.failures_since(CHAT, 1000009, NOW - 999).await.unwrap(), 0);
    db.add_failure(CHAT, 1000009, NOW).await.unwrap();
    assert_eq!(db.failures_since(CHAT, 1000009, NOW - 1000).await.unwrap(), 2);
    db.clear_failures(CHAT, 1000009).await.unwrap();
    assert_eq!(db.failures_since(CHAT, 1000009, 0).await.unwrap(), 0);

    db.index_message(CHAT, 601, 1000001, NOW, false).await.unwrap();
    db.index_message(CHAT, 607, 1000002, NOW - 25, false).await.unwrap();
    db.index_message(CHAT, 608, 1000002, NOW - 21, false).await.unwrap();
    db.index_message(CHAT - 1, 608, 1000002, NOW, false).await.unwrap();
    assert_eq!(db.user_messages(CHAT, 1000002, NOW - 21, 2).await.unwrap(), [608, 601]);
    assert_eq!(db.user_messages(CHAT, 1000001, 0, 100).await.unwrap(), [602]);
    db.forget_messages(CHAT, &[]).await.unwrap();
    db.forget_messages(CHAT, &[601, 608]).await.unwrap();
    assert_eq!(db.user_messages(CHAT, 1000002, 0, 100).await.unwrap(), [607]);
    assert_eq!(db.user_messages(CHAT - 1, 1000002, 0, 100).await.unwrap(), [608]);

    assert_eq!(db.ip_user_count("203.0.113.7", NOW - 55).await.unwrap(), 1);
    assert_eq!(db.ip_user_count("2001:db8:1:2::/64", NOW - 25).await.unwrap(), 1);
    db.note_ip_user("203.0.113.7", 1000002, NOW).await.unwrap();
    db.note_ip_user("203.0.113.7", 1000006, NOW - 1).await.unwrap();
    assert_eq!(db.ip_user_count("203.0.113.7", NOW - 1).await.unwrap(), 2);
    assert_eq!(db.ip_user_count("203.0.113.7", NOW).await.unwrap(), 1);
    db.close().await.unwrap();
}

#[tokio::test]
async fn prunes_at_legacy_cutoffs_and_expires_side_table_ip_evidence() {
    let (_dir, path) = fixture_copy();
    let now = NOW + 31 * DAY;
    let db = Db::open(&path).await.unwrap();
    db.index_message(CHAT, 666, 1000002, now - 2 * DAY, false)
        .await
        .unwrap();
    db.bind("still-bound", "challenge", PENDING, now - 6 * 3600)
        .await
        .unwrap();
    db.note_ip_user("192.0.2.3", 1000002, now - DAY).await.unwrap();
    db.reserve_cooldown(CHAT, 1000002, 60, now - 60).await.unwrap();
    db.add_failure(CHAT, 1000009, now - 30 * DAY).await.unwrap();

    let conn = Connection::open(&path).unwrap();
    conn.execute("INSERT INTO session_meta (sid) VALUES (?), (?)", [PENDING, PASSED])
        .unwrap();
    for (sid, at) in [(PENDING, now - DAY), (PENDING, now - DAY - 1), (PASSED, now)] {
        conn.execute(
            "INSERT INTO session_ips VALUES (?, '192.0.2.3', 'open', ?)",
            rusqlite::params![sid, at],
        )
        .unwrap();
    }
    drop(conn);

    db.prune(now).await.unwrap();
    assert_eq!(db.user_messages(CHAT, 1000002, 0, 100).await.unwrap(), [666]);
    assert_eq!(db.bound_sid(&"a".repeat(64), "challenge").await.unwrap(), None);
    assert_eq!(
        db.bound_sid("still-bound", "challenge").await.unwrap().as_deref(),
        Some(PENDING)
    );
    assert_eq!(db.ip_user_count("203.0.113.7", 0).await.unwrap(), 0);
    assert_eq!(db.ip_user_count("192.0.2.3", 0).await.unwrap(), 1);
    assert_eq!(db.kick_prompt_owner(PROMPT).await.unwrap(), None);
    assert_eq!(db.failures_since(CHAT, 1000009, 0).await.unwrap(), 1);
    assert_eq!(db.get_session(PASSED).await.unwrap(), None);
    assert!(db.get_session(PENDING).await.unwrap().unwrap().active());
    assert!(db.get_session(REQUEST).await.unwrap().unwrap().active());
    db.close().await.unwrap();

    let after = Connection::open(path).unwrap();
    assert_eq!(
        rows(&after, "SELECT user_id, until FROM cooldowns"),
        [[Value::Integer(1000002), Value::Integer(now)]]
    );
    assert_eq!(
        rows(&after, "SELECT sid, at FROM session_ips"),
        [[Value::Text(PENDING.into()), Value::Integer(now - DAY)]]
    );
    assert_eq!(
        rows(&after, "SELECT sid FROM session_meta"),
        [[Value::Text(PENDING.into())]]
    );
}

#[tokio::test]
async fn prunes_service_notices_at_the_message_cutoff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gate.db");
    let db = Db::open(&path).await.unwrap();
    let cutoff = NOW - 2 * DAY;
    for (id, date) in [(1, cutoff - 1), (2, cutoff)] {
        db.index_message(CHAT, id, 1000002, date, true).await.unwrap();
    }

    let conn = Connection::open(&path).unwrap();
    let notices = "SELECT message_id, date FROM service_messages ORDER BY message_id";
    assert_eq!(db.user_messages(CHAT, 1000002, 0, 10).await.unwrap(), [2, 1]);
    assert_eq!(
        rows(&conn, notices),
        [
            [Value::Integer(1), Value::Integer(cutoff - 1)],
            [Value::Integer(2), Value::Integer(cutoff)],
        ]
    );

    db.prune(NOW).await.unwrap();

    assert_eq!(db.user_messages(CHAT, 1000002, 0, 10).await.unwrap(), [2]);
    assert_eq!(rows(&conn, notices), [[Value::Integer(2), Value::Integer(cutoff)]]);
}

#[tokio::test]
async fn upgrades_pre_strike_rust_schema_and_reopening_preserves_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gate.db");
    Db::open(&path).await.unwrap().close().await.unwrap();
    let legacy = Connection::open(&path).unwrap();
    // Recreate the pre-ticket schema in this synthetic database while retaining all other tables.
    legacy
        .execute_batch(
            "DROP TABLE gate_strikes;
             DROP INDEX sessions_unstarted_timeout;
             ALTER TABLE sessions DROP COLUMN unstarted_timeout_at;
             ALTER TABLE sessions DROP COLUMN prompt_at;",
        )
        .unwrap();
    assert_eq!(rows(&legacy, "PRAGMA user_version"), [[Value::Integer(10)]]);
    legacy.execute(
        "INSERT INTO sessions (sid,kind,chat_id,user_id,status,created_at,expires_at,prompt_message_id,restore_perms)
         VALUES ('pre-strike','direct',?1,42,'pending',?2,?3,77,'{}')",
        [CHAT, NOW, NOW + 60],
    ).unwrap();
    drop(legacy);

    let db = Db::open(&path).await.unwrap();
    let session = db.get_session("pre-strike").await.unwrap().unwrap();
    assert!(session.active());
    assert_eq!(session.prompt_message_id, Some(77));
    assert_eq!(session.prompt_at, None);
    assert_eq!(session.restore_perms.as_deref(), Some("{}"));
    assert_eq!(
        rows(
            &Connection::open(&path).unwrap(),
            "SELECT unstarted_timeout_at FROM sessions"
        ),
        [[Value::Null]]
    );

    db.set_delivered_prompt("pre-strike", 78, NOW + 1).await.unwrap();
    assert_eq!(
        db.expire_with_gate_strike("pre-strike", NOW + 60).await.unwrap(),
        Some(false)
    );
    db.close().await.unwrap();

    let tables = ["sessions".into(), "gate_strikes".into()];
    let expected = legacy_snapshot(&Connection::open(&path).unwrap(), &tables);
    let db = Db::open(&path).await.unwrap();
    let saved = db.get_session("pre-strike").await.unwrap().unwrap();
    assert_eq!(saved.status, "expired");
    assert_eq!(saved.prompt_message_id, Some(78));
    assert_eq!(saved.prompt_at, Some(NOW + 1));
    db.close().await.unwrap();
    assert_eq!(legacy_snapshot(&Connection::open(&path).unwrap(), &tables), expected);
}

#[tokio::test]
async fn pruning_at_seven_days_keeps_strike_and_longer_learner_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gate.db");
    let db = Db::open(&path).await.unwrap();
    let strike_at = NOW + 60;
    let session = NewSession {
        kind: "direct",
        query_id: None,
        ..new_session("test-timeout")
    };
    db.create_session(session).await.unwrap();
    assert_eq!(
        db.expire_with_gate_strike("test-timeout", strike_at).await.unwrap(),
        Some(false)
    );

    let conn = Connection::open(path).unwrap();
    db.prune(strike_at + 7 * DAY).await.unwrap();
    assert_eq!(
        rows(&conn, "SELECT at FROM gate_strikes"),
        [[Value::Integer(strike_at)]]
    );
    db.prune(strike_at + 8 * DAY + 1).await.unwrap();
    assert!(rows(&conn, "SELECT at FROM gate_strikes").is_empty());
    db.prune(strike_at + 30 * DAY).await.unwrap();
    assert_eq!(
        rows(&conn, "SELECT unstarted_timeout_at FROM sessions"),
        [[Value::Integer(strike_at)]]
    );
    db.prune(strike_at + 30 * DAY + 1).await.unwrap();
    assert!(db.get_session("test-timeout").await.unwrap().is_none());
}

#[tokio::test]
async fn pruning_keeps_only_pass_evidence_until_thirty_days_after_the_decision() {
    let dir = tempfile::tempdir_in("target").unwrap();
    let path = dir.path().join("gate.db");
    let db = Db::open(&path).await.unwrap();
    let sid = "test-direct-pass";
    let pass_at = NOW + 60;
    db.create_session(NewSession {
        kind: "direct",
        query_id: None,
        user_name: "alice",
        ..new_session(sid)
    })
    .await
    .unwrap();
    assert!(
        db.transition(
            sid,
            Transition {
                now: Some(pass_at),
                flags: Some(&[]),
                ..Transition::to("passed")
            },
        )
        .await
        .unwrap()
    );

    let conn = Connection::open(path).unwrap();
    let evidence = "SELECT chat_id,user_id,created_at,decided_at,has_session_risk FROM learner_passer_sessions";
    let expected = [[
        Value::Integer(CHAT),
        Value::Integer(1_000_002),
        Value::Integer(NOW),
        Value::Integer(pass_at),
        Value::Integer(0),
    ]];
    assert_eq!(rows(&conn, evidence), expected);
    db.prune(pass_at + 30 * DAY).await.unwrap();
    assert!(db.get_session(sid).await.unwrap().is_none());
    assert_eq!(rows(&conn, evidence), expected);
    db.prune(pass_at + 30 * DAY + 1).await.unwrap();
    assert!(rows(&conn, evidence).is_empty());
}

#[tokio::test]
async fn pruning_retries_passer_history_before_removing_a_needed_session() {
    let dir = tempfile::tempdir_in("target").unwrap();
    let path = dir.path().join("gate.db");
    let db = Db::open(&path).await.unwrap();
    let sid = "test-retained-pass";
    let pass_at = NOW + 60;
    db.create_session(NewSession {
        kind: "direct",
        query_id: None,
        user_name: "alice",
        ..new_session(sid)
    })
    .await
    .unwrap();
    db.transition(
        sid,
        Transition {
            now: Some(pass_at),
            ..Transition::to("passed")
        },
    )
    .await
    .unwrap();
    let expired = "test-expired-request";
    db.create_session(new_session(expired)).await.unwrap();
    db.transition(expired, Transition::to("expired")).await.unwrap();

    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_passer_archive BEFORE INSERT ON learner_passer_history
         BEGIN SELECT RAISE(ABORT, 'injected history write failure'); END;",
    )
    .unwrap();
    let prune_at = NOW + 30 * DAY + 1;
    db.prune(prune_at).await.unwrap();
    assert!(db.get_session(sid).await.unwrap().is_some());
    assert!(db.get_session(expired).await.unwrap().is_none());
    conn.execute_batch(
        "DROP TRIGGER fail_passer_archive;
         INSERT INTO learner_passer_history VALUES(-1001234567890,42,1,2,0);
         CREATE TRIGGER fail_passer_prune BEFORE DELETE ON learner_passer_history
         BEGIN SELECT RAISE(ABORT, 'injected history prune failure'); END;",
    )
    .unwrap();
    db.prune(prune_at).await.unwrap();
    assert!(db.get_session(sid).await.unwrap().is_some());
    assert_eq!(
        rows(&conn, "SELECT decided_at FROM learner_passer_history"),
        [[Value::Integer(2)]]
    );

    conn.execute_batch("DROP TRIGGER fail_passer_prune;").unwrap();
    db.prune(prune_at).await.unwrap();
    assert!(db.get_session(sid).await.unwrap().is_none());
    assert_eq!(
        rows(&conn, "SELECT decided_at FROM learner_passer_history"),
        [[Value::Integer(pass_at)]]
    );
}
