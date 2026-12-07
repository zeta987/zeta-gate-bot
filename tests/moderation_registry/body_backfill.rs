use super::*;
use std::sync::Arc;

use zeta_gate::config::Settings;
use zeta_gate::moderation::Moderation;

const BODY: &str = "Priority allocation includes dedicated capacity and predictable delivery windows";
const OTHER: &str = "Acoustic panels and adjustable shelves come in walnut maple and birch";

fn insert_legacy(conn: &Connection, body: &Prepared, state: &str, created: i64, hit: i64, retained: bool) -> i64 {
    let grams = &fingerprint_variants(body)[0];
    let blob = grams.iter().flat_map(|gram| gram.to_le_bytes()).collect::<Vec<_>>();
    let id = conn.query_one(
        "INSERT INTO fingerprints(chat_id,state,source,grams,dense_len,created_at,last_hit_at,retained_confirmation)
         VALUES (?1,?2,'label',?3,?4,?5,?6,?7) RETURNING id",
        params![CHAT,state,blob,body.dense_len as i64,created,hit,retained],
        |row| row.get::<_, i64>(0),
    ).unwrap();
    for gram in grams {
        conn.execute(
            "INSERT INTO gram_index(chat_id,gram,fp_id) VALUES (?,?,?)",
            params![CHAT, i64::from_le_bytes(gram.to_le_bytes()), id],
        )
        .unwrap();
    }
    id
}

fn body_id(conn: &Connection, text: &str) -> Option<i64> {
    use rusqlite::OptionalExtension;
    let blob = content(text)
        .grams
        .iter()
        .flat_map(|gram| gram.to_le_bytes())
        .collect::<Vec<_>>();
    conn.query_row("SELECT id FROM body_fingerprints WHERE grams=?", [blob], |r| r.get(0))
        .optional()
        .unwrap()
}

fn stats(conn: &Connection, table: &str, id: i64) -> (String, i64, Option<i64>, bool) {
    conn.query_one(
        &format!("SELECT state,created_at,last_hit_at,retained_confirmation FROM {table} WHERE id=?"),
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .unwrap()
}

async fn labelled_legacy(db: &Db, conn: &Connection, rev: &Revision, fp: i64, signal: RegistrySignal) -> i64 {
    let case_id = case(db, rev).await;
    conn.execute(
        "INSERT INTO labels(case_id,chat_id,kind,ref_id,state,actor_id,admin_actor,created_at)
        VALUES (?,?,'fingerprint',?,?,?,?,?)",
        params![
            case_id,
            CHAT,
            fp,
            if signal == RegistrySignal::AdminConfirmation {
                "confirmed"
            } else {
                "provisional"
            },
            (signal != RegistrySignal::Automatic).then_some(rev.message_id),
            matches!(signal, RegistrySignal::AdminConfirmation | RegistrySignal::AdminVote),
            rev.date
        ],
    )
    .unwrap();
    case_id
}

async fn upgrade(db: Db, conn: &Connection, dir: &TempDir) -> Db {
    db.close().await.unwrap();
    conn.execute_batch(
        "DROP TABLE body_fingerprints; DROP TABLE body_gram_index;
         DROP TABLE body_edit_bans; DROP TABLE body_suspensions;",
    )
    .unwrap();
    Db::open(dir.path().join("registry.db")).await.unwrap()
}

#[tokio::test]
async fn body_suspension_upgrade_replaces_the_aac919c_trigger() {
    let (dir, db, conn) = fixture().await;
    db.close().await.unwrap();
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS suspend_undone_body_edit_ban_confirmed_bridges;
         DROP TRIGGER IF EXISTS suspend_undone_body_edit_ban_two_hops;
         CREATE TRIGGER suspend_undone_body_edit_ban_two_hops
         AFTER UPDATE OF undone_at ON body_edit_bans
         BEGIN SELECT 'old trigger body'; END;",
    )
    .unwrap();
    let _db = Db::open(dir.path().join("registry.db")).await.unwrap();
    let triggers: Vec<(String, String)> = conn
        .prepare("SELECT name,sql FROM sqlite_schema WHERE type='trigger' AND tbl_name='body_edit_bans'")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let [(name, sql)] = triggers.as_slice() else {
        panic!("expected one suspension trigger, got {triggers:?}");
    };
    assert_eq!(name, "suspend_undone_body_edit_ban_confirmed_bridges");
    assert!(!sql.contains("old trigger body"));
}

#[tokio::test]
async fn body_backfill_aggregates_contributors_and_copies_labels_in_either_order() {
    use RegistrySignal::{AdminConfirmation, AdminVote, Automatic};
    for (signals, expected) in [
        ([AdminConfirmation, Automatic], "confirmed"),
        ([Automatic, AdminConfirmation], "confirmed"),
        ([AdminVote, AdminVote], "confirmed"),
        ([AdminVote, Automatic], "provisional"),
    ] {
        let (dir, db, conn) = fixture().await;
        let mut source = Vec::new();
        for (index, signal) in signals.into_iter().enumerate() {
            let mid = 100 + index as i64;
            let sample = content(&BODY.replace("dedicated", &format!("dedicated @seller_{mid}")));
            let rev = revision(CHAT, mid, 42 + mid, NOW + mid, &sample);
            let status = if signal == AdminConfirmation {
                "confirmed"
            } else {
                "provisional"
            };
            let fp = insert_legacy(&conn, &sample, status, NOW - mid, NOW + mid, index == 1);
            let case_id = labelled_legacy(&db, &conn, &rev, fp, signal).await;
            if index == 0 {
                db.save_observation(&rev, None).await.unwrap();
            } else {
                // Learner reviews can keep their flagged revision only in the archive.
                conn.execute(
                    "INSERT INTO case_revisions(case_id,revision_data) VALUES (?,?)",
                    params![case_id, serde_json::to_string(&rev).unwrap()],
                )
                .unwrap();
            }
            source.push((case_id, fp, stats(&conn, "fingerprints", fp)));
        }
        let db = upgrade(db, &conn, &dir).await;
        let id = body_id(&conn, BODY).unwrap();
        assert_eq!(
            stats(&conn, "body_fingerprints", id),
            (
                expected.into(),
                NOW + 100,
                (expected == "confirmed").then_some(NOW + 101),
                false
            )
        );
        let index_entries = conn
            .query_one("SELECT COUNT(*) FROM body_gram_index WHERE fp_id=?", [id], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(index_entries, content(BODY).grams.len() as i64);
        let label = |case_id, kind, id| -> (String, Option<i64>, bool, i64) {
            conn.query_one(
                "SELECT state,actor_id,admin_actor,created_at FROM labels
                WHERE case_id=? AND kind=? AND ref_id=? AND retracted_at IS NULL",
                params![case_id, kind, id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
        };
        for (case_id, fp, original) in source {
            assert_eq!(stats(&conn, "fingerprints", fp), original);
            assert_eq!(
                label(case_id, "body_fingerprint", id),
                label(case_id, "fingerprint", fp)
            );
        }
        let counts = || {
            conn.query_one(
                "SELECT (SELECT COUNT(*) FROM body_fingerprints),(SELECT COUNT(*) FROM labels WHERE kind='body_fingerprint')",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .unwrap()
        };
        let before = counts();
        db.close().await.unwrap();
        // A second backfill would recreate this label.
        conn.execute("DELETE FROM labels WHERE kind='body_fingerprint' AND id=(SELECT MAX(id) FROM labels WHERE kind='body_fingerprint')", []).unwrap();
        let reopened = Db::open(dir.path().join("registry.db")).await.unwrap();
        assert_eq!(body_id(&conn, BODY), Some(id));
        assert_eq!(counts(), (before.0, before.1 - 1));
        if expected == "provisional" {
            // A new automatic signal leaves the available admin support below quorum.
            let rev = revision(CHAT, 200, 42, NOW + 200, &content(BODY));
            let id_new = case(&reopened, &rev).await;
            reopened
                .learn_revision(id_new, &rev, 0, RegistrySignal::Automatic, &HashSet::new(), NOW + 200)
                .await
                .unwrap();
            assert_eq!(stats(&conn, "body_fingerprints", id).0, "provisional");
        }
    }
}

#[tokio::test]
async fn body_backfill_skips_missing_corrupt_and_retracted_evidence_and_preserves_collisions() {
    let (dir, db, conn) = fixture().await;
    let collision = insert_legacy(&conn, &content(BODY), "provisional", NOW - 20, NOW - 10, false);
    let labelled = content(&BODY.replace("dedicated", "dedicated @legacy_seller"));
    let confirmed = insert_legacy(&conn, &labelled, "confirmed", NOW - 200, NOW, true);
    let rev = revision(CHAT, 100, 42, NOW, &labelled);
    db.save_observation(&rev, None).await.unwrap();
    labelled_legacy(&db, &conn, &rev, confirmed, RegistrySignal::AdminConfirmation).await;

    for (index, status) in ["no_label", "no_revision", "bad_snapshot", "bad_archive", "retracted"]
        .into_iter()
        .enumerate()
    {
        let mid = 120 + index as i64;
        let labelled = content(&format!("{OTHER} @legacy_seller_{mid} and optional accessories"));
        let legacy = insert_legacy(&conn, &labelled, "confirmed", NOW - 20, NOW, false);
        let mut rev = revision(CHAT, mid, 42, NOW, &labelled);
        if status == "no_label" {
            continue;
        }
        let case = labelled_legacy(&db, &conn, &rev, legacy, RegistrySignal::AdminConfirmation).await;
        if status == "retracted" {
            conn.execute("UPDATE labels SET retracted_at=? WHERE case_id=?", params![NOW, case])
                .unwrap();
        }
        if status == "bad_snapshot" {
            rev.snapshot = "{broken".into();
        }
        if status == "bad_archive" {
            conn.execute(
                "INSERT INTO case_revisions(case_id,revision_data) VALUES (?,'{broken')",
                [case],
            )
            .unwrap();
        }
        if matches!(status, "bad_snapshot" | "retracted") {
            db.save_observation(&rev, None).await.unwrap();
        }
    }
    let _db = upgrade(db, &conn, &dir).await;
    let body = body_id(&conn, BODY).unwrap();
    assert_eq!(
        stats(&conn, "fingerprints", collision),
        ("provisional".into(), NOW - 20, Some(NOW - 10), false)
    );
    assert_eq!(
        stats(&conn, "fingerprints", confirmed),
        ("confirmed".into(), NOW - 200, Some(NOW), true)
    );
    assert_eq!(
        stats(&conn, "body_fingerprints", body),
        ("confirmed".into(), NOW, Some(NOW), false)
    );
    assert_eq!(
        conn.query_one("SELECT COUNT(*) FROM body_fingerprints", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn backfill_copies_the_strongest_live_label_per_case() {
    let (dir, db, conn) = fixture().await;
    let rev = revision(CHAT, 100, 42, NOW, &content(BODY));
    db.save_observation(&rev, None).await.unwrap();
    let case_id = case(&db, &rev).await;
    for (index, (state, admin, retracted)) in [
        ("confirmed", true, true),
        ("provisional", false, false),
        ("provisional", true, false),
        ("confirmed", false, false),
        ("confirmed", true, false),
        ("confirmed", true, false),
    ]
    .into_iter()
    .enumerate()
    {
        let offset = index as i64;
        let sample = content(&format!("{BODY} @legacy_seller_{index}"));
        let fp = insert_legacy(&conn, &sample, "confirmed", NOW, NOW, true);
        conn.execute(
            "INSERT INTO labels(case_id,chat_id,kind,ref_id,state,actor_id,admin_actor,created_at,retracted_at)
             VALUES (?,?,'fingerprint',?,?,?,?,?,?)",
            params![
                case_id,
                CHAT,
                fp,
                state,
                10 + offset,
                admin,
                NOW + offset,
                retracted.then_some(NOW + 6)
            ],
        )
        .unwrap();
    }
    let _db = upgrade(db, &conn, &dir).await;
    let body = body_id(&conn, BODY).unwrap();
    let label = conn.query_one(
        "SELECT state,actor_id,admin_actor,created_at FROM labels WHERE kind='body_fingerprint' AND case_id=? AND ref_id=?",
        params![case_id, body],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?, r.get::<_, i64>(3)?)),
    ).unwrap();
    assert_eq!(label, ("confirmed".into(), 14, true, NOW + 4));
    assert_eq!(
        stats(&conn, "body_fingerprints", body),
        ("confirmed".into(), NOW + 4, Some(NOW + 4), false)
    );
}

#[tokio::test]
async fn backfill_never_inherits_cross_case_confirmation_after_unban() {
    let (dir, db, conn) = fixture().await;
    let shared = insert_legacy(&conn, &content(BODY), "confirmed", NOW, NOW, false);
    let c1 = revision(CHAT, 100, 42, NOW, &content(&format!("{BODY}\n{OTHER}")));
    let c2_text = format!("{BODY}\nWe calibrate antique chronometers and restore brass dials");
    let c2 = revision(CHAT, 101, 43, NOW + 1, &content(&c2_text));
    for rev in [&c1, &c2] {
        db.save_observation(rev, None).await.unwrap();
    }
    let admin_case = labelled_legacy(&db, &conn, &c1, shared, RegistrySignal::AdminConfirmation).await;
    let auto_case = labelled_legacy(&db, &conn, &c2, shared, RegistrySignal::Automatic).await;
    let db = upgrade(db, &conn, &dir).await;
    let shared_body = body_id(&conn, BODY).unwrap();
    let c2_body = body_id(&conn, &c2_text).unwrap();
    assert_eq!(stats(&conn, "body_fingerprints", shared_body).0, "confirmed");
    assert_eq!(stats(&conn, "body_fingerprints", c2_body).0, "provisional");
    assert_eq!(conn.query_one(
        "SELECT COUNT(*) FROM labels WHERE kind='body_fingerprint' AND case_id=? AND state='provisional' AND admin_actor=0",
        [auto_case], |r| r.get::<_, i64>(0),
    ).unwrap(), 3);

    let settings = Arc::new(
        Settings::from_pairs([
            ("BOT_TOKEN", "test"),
            ("PUBLIC_BASE_URL", "https://example.test"),
            ("CAP_ADMIN_KEY", "test"),
        ])
        .unwrap(),
    );
    let observer = Moderation::new(db.clone(), settings);
    let admin_case = db.get_case(admin_case).await.unwrap().unwrap();
    observer
        .unban_learn(CHAT, 42, Some(&admin_case), NOW + 2)
        .await
        .unwrap();
    assert_eq!(db.get_case(admin_case.id).await.unwrap().unwrap().state, "undone");
    assert_eq!(stats(&conn, "body_fingerprints", shared_body).0, "provisional");
    assert_eq!(
        conn.query_one(
            "SELECT COUNT(*) FROM body_fingerprints WHERE state='confirmed'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap(),
        0
    );
}

#[tokio::test]
async fn legacy_and_body_rows_retract_and_expire_with_their_ban_records() {
    let (dir, db, conn) = fixture().await;
    let with_inline = content(&BODY.replace("dedicated", "dedicated @legacy_seller"));
    let matching = content(OTHER);
    let legacy = insert_legacy(&conn, &with_inline, "confirmed", NOW, NOW, false);
    let matching_legacy = insert_legacy(&conn, &matching, "confirmed", NOW, NOW, false);
    let inline_rev = revision(CHAT, 100, 42, NOW, &with_inline);
    let matching_rev = revision(CHAT, 101, 43, NOW, &matching);
    for rev in [&inline_rev, &matching_rev] {
        db.save_observation(rev, None).await.unwrap();
    }
    let inline_case = labelled_legacy(&db, &conn, &inline_rev, legacy, RegistrySignal::AdminConfirmation).await;
    let matching_case = labelled_legacy(
        &db,
        &conn,
        &matching_rev,
        matching_legacy,
        RegistrySignal::AdminConfirmation,
    )
    .await;
    let db = upgrade(db, &conn, &dir).await;
    let body = body_id(&conn, BODY).unwrap();
    let matching_body = body_id(&conn, OTHER).unwrap();
    for (case_id, user_id, fp) in [(inline_case, 42, body), (matching_case, 43, matching_body)] {
        conn.execute(
            "INSERT INTO body_edit_bans(case_id,chat_id,user_id,fingerprint_id,created_at) VALUES (?,?,?,?,?)",
            params![case_id, CHAT, user_id, fp, NOW],
        )
        .unwrap();
    }
    db.retract_case_labels(inline_case, NOW + 1).await.unwrap();
    assert_eq!(
        conn.query_one("SELECT COUNT(*) FROM fingerprints", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        conn.query_one("SELECT COUNT(*) FROM body_edit_bans", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(body_id(&conn, OTHER), Some(matching_body));
    db.retract_case_labels(matching_case, NOW + 1).await.unwrap();
    assert!(body_id(&conn, OTHER).is_none());
    let expiry = revision(CHAT, 102, 44, NOW, &matching);
    let expiry_case = case(&db, &expiry).await;
    db.learn_revision(
        expiry_case,
        &expiry,
        11,
        RegistrySignal::AdminConfirmation,
        &HashSet::new(),
        NOW,
    )
    .await
    .unwrap();
    let expiring = body_id(&conn, OTHER).unwrap();
    conn.execute(
        "INSERT INTO body_edit_bans(case_id,chat_id,user_id,fingerprint_id,created_at) VALUES (?,?,?,?,?)",
        params![expiry_case, CHAT, 44, expiring, NOW],
    )
    .unwrap();
    conn.execute(
        "UPDATE body_edit_bans SET undone_at=? WHERE case_id=?",
        params![NOW, expiry_case],
    )
    .unwrap();
    let suspensions = || {
        conn.query_one("SELECT COUNT(*) FROM body_suspensions", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(suspensions(), 1);
    db.prune(NOW + 31 * DAY).await.unwrap();
    assert_eq!(suspensions(), 0);
    assert_eq!(
        conn.query_one("SELECT COUNT(*) FROM fingerprints", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        conn.query_one("SELECT COUNT(*) FROM body_edit_bans", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        conn.query_one(
            "SELECT (SELECT COUNT(*) FROM gram_index) + (SELECT COUNT(*) FROM body_gram_index)",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[tokio::test]
async fn cases_opened_before_upgrade_learn_bodies_except_from_carrier_snapshots() {
    let (dir, db, conn) = fixture().await;
    let with_inline = content(&BODY.replace("dedicated", "dedicated @legacy_seller"));
    let eligible = revision(CHAT, 100, 42, NOW, &with_inline);
    let mut carrier = revision(CHAT, 101, 43, NOW, &content(OTHER));
    let mut snapshot: serde_json::Value = serde_json::from_str(&carrier.snapshot).unwrap();
    snapshot["carrier_context"] = serde_json::json!({"kind":"venue","score":0,"judge_text":null});
    snapshot["variants"] = serde_json::json!([]);
    carrier.snapshot = snapshot.to_string();
    let mut cases = Vec::new();
    for rev in [&eligible, &carrier] {
        db.save_observation(rev, None).await.unwrap();
        cases.push(case(&db, rev).await);
    }
    let db = upgrade(db, &conn, &dir).await;
    assert!(body_id(&conn, BODY).is_none());
    let settings = Arc::new(
        Settings::from_pairs([
            ("BOT_TOKEN", "test"),
            ("PUBLIC_BASE_URL", "https://example.test"),
            ("CAP_ADMIN_KEY", "test"),
        ])
        .unwrap(),
    );
    let observer = Moderation::new(db.clone(), settings);
    for id in cases {
        let case = db.get_case(id).await.unwrap().unwrap();
        assert!(observer.learn_case(&case, 123, NOW + 1).await.unwrap());
    }
    let id = body_id(&conn, BODY).unwrap();
    assert_eq!(stats(&conn, "body_fingerprints", id).0, "confirmed");
    assert!(body_id(&conn, OTHER).is_none());
}
