use std::collections::HashSet;

use rusqlite::{Connection, params};
use tempfile::TempDir;
use zeta_gate::db::moderation::{Case, Revision};
use zeta_gate::db::registry::RegistrySignal;
use zeta_gate::db::{ConfirmedDestinations, Db};
use zeta_gate::model::Authored;
use zeta_gate::moderation::RevisionSnapshot;
use zeta_gate::spam::{Context, Prepared, Tenure, analyze, fingerprint_variants, prepare};

#[path = "moderation_registry/body_backfill.rs"]
mod body_backfill;

const CHAT: i64 = -1001234567890;
const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;

async fn fixture() -> (TempDir, Db, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("registry.db");
    let db = Db::open(&path).await.unwrap();
    let conn = Connection::open(path).unwrap();
    (dir, db, conn)
}

fn content(text: &str) -> Prepared {
    prepare(&Authored {
        text: text.into(),
        ..Authored::default()
    })
}

fn revision(chat_id: i64, message_id: i64, user_id: i64, at: i64, body: &Prepared) -> Revision {
    let snapshot = RevisionSnapshot {
        norm: body.norm.clone(),
        original: Some(body.original.clone()),
        variants: fingerprint_variants(body),
        allowlist: HashSet::new(),
        contact_user_id: None,
        carrier_context: None,
    };
    Revision {
        chat_id,
        message_id,
        revision: 1,
        user_id: Some(user_id),
        sender_chat_id: None,
        date: at,
        edit_date: None,
        digest: format!("fixture-{message_id}"),
        dense_len: body.dense_len,
        destinations: body.destinations.clone(),
        score: 4.0,
        reasons: Vec::new(),
        excerpt: None,
        snapshot: serde_json::to_string(&snapshot).unwrap(),
        lexicon: 4.0,
        non_tenured: true,
    }
}

async fn case(db: &Db, rev: &Revision) -> i64 {
    db.create_case(&Case {
        id: 0,
        chat_id: rev.chat_id,
        user_id: rev.user_id.unwrap(),
        message_id: rev.message_id,
        revision: rev.revision,
        score: rev.score,
        reasons: Vec::new(),
        action: "review".into(),
        state: "pending".into(),
        card_chat_id: None,
        card_message_id: None,
        created_at: rev.date,
        decided_by: None,
        decided_at: None,
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn learns_eligible_hosts_and_fingerprints_and_retracts_only_one_cases_evidence() {
    let (_dir, db, conn) = fixture().await;
    let allowlist = HashSet::from(["botfather".to_owned()]);
    db.record_seen(CHAT, 50, Some("ordinary_member"), "Example", NOW)
        .await
        .unwrap();
    db.approve_member(CHAT, 50).await.unwrap();
    db.record_seen(CHAT - 1, 51, Some("outside_member"), "Outside", NOW)
        .await
        .unwrap();
    let body = content(
        "Many different words make this fixture body long enough for stored fingerprints. \n@ordinary_member @outside_member @botfather https://sub.example.net/start https://github.com/example/project",
    );
    let rev = revision(CHAT, 101, 42, NOW, &body);
    let other = revision(CHAT, 102, 43, NOW, &body);
    let admin = revision(CHAT, 103, 44, NOW, &body);
    let same_actor = revision(CHAT, 104, 45, NOW, &body);
    let automatic = revision(CHAT, 105, 46, NOW, &body);
    let first = case(&db, &rev).await;
    let second = case(&db, &other).await;
    let third = case(&db, &admin).await;
    let duplicate_actor = case(&db, &same_actor).await;
    let auto_case = case(&db, &automatic).await;

    db.learn_revision(first, &rev, 11, RegistrySignal::Member, &allowlist, NOW)
        .await
        .unwrap();
    db.learn_revision(first, &rev, 11, RegistrySignal::Member, &allowlist, NOW)
        .await
        .unwrap();
    db.learn_revision(
        duplicate_actor,
        &same_actor,
        11,
        RegistrySignal::Member,
        &allowlist,
        NOW,
    )
    .await
    .unwrap();
    db.learn_revision(auto_case, &automatic, 0, RegistrySignal::Automatic, &allowlist, NOW)
        .await
        .unwrap();
    let provisional = db
        .registry_snapshot(CHAT, &body, allowlist.clone(), NOW, None)
        .await
        .unwrap();
    assert!(provisional.confirmed_destinations.is_empty());
    assert_eq!(
        provisional.member_handles,
        HashSet::from(["ordinary_member".to_owned()])
    );
    assert!(provisional.provisional_destinations.contains("host:example.net"));
    assert!(provisional.provisional_destinations.contains("outside_member"));
    for ignored in ["ordinary_member", "botfather", "host:github.com"] {
        assert!(!provisional.provisional_destinations.contains(ignored));
    }
    assert!(!provisional.fingerprints.is_empty());
    assert!(provisional.fingerprints.iter().all(|fp| !fp.confirmed));

    db.learn_revision(second, &other, 12, RegistrySignal::Member, &allowlist, NOW + 1)
        .await
        .unwrap();
    let unrelated_path = content("https://extra.example.net/another https://github.com/example/another");
    let lookup = db
        .registry_snapshot(CHAT, &unrelated_path, HashSet::new(), NOW + 1, None)
        .await
        .unwrap();
    assert_eq!(
        lookup.provisional_destinations,
        HashSet::from(["host:example.net".to_owned()])
    );
    assert!(lookup.confirmed_destinations.is_empty());
    let own_host = unrelated_path
        .destinations
        .iter()
        .find(|d| d.value.contains("example.net"))
        .unwrap();
    assert!(!db.confirmed_destination_with_alias(CHAT, own_host).await);
    assert!(!db.confirmed_destination_with_alias(CHAT - 1, own_host).await);

    db.learn_revision(
        third,
        &admin,
        13,
        RegistrySignal::AdminConfirmation,
        &allowlist,
        NOW + 2,
    )
    .await
    .unwrap();
    assert!(db.confirmed_destination_with_alias(CHAT, own_host).await);
    db.retract_case_labels(second, NOW + 3).await.unwrap();
    assert!(db.confirmed_destination(CHAT, "host:example.net").await);
    db.retract_case_labels(third, NOW + 4).await.unwrap();
    let downgrade = db
        .registry_snapshot(CHAT, &body, allowlist.clone(), NOW + 4, None)
        .await
        .unwrap();
    assert!(downgrade.confirmed_destinations.is_empty());
    assert!(downgrade.provisional_destinations.contains("host:example.net"));
    assert!(downgrade.fingerprints.iter().all(|fp| !fp.confirmed));

    db.retract_case_labels(first, NOW + 5).await.unwrap();
    db.retract_case_labels(duplicate_actor, NOW + 5).await.unwrap();
    let bookkeeping = db
        .registry_snapshot(CHAT, &body, allowlist.clone(), NOW + 5, None)
        .await
        .unwrap();
    assert!(bookkeeping.confirmed_destinations.is_empty());
    assert!(bookkeeping.provisional_destinations.contains("host:example.net"));
    let automatic_labels: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM labels WHERE case_id=? AND actor_id IS NULL AND retracted_at IS NULL",
            [auto_case],
            |row| row.get(0),
        )
        .unwrap();
    assert!(automatic_labels > 0);
    db.retract_case_labels(auto_case, NOW + 5).await.unwrap();
    db.learn_revision(first, &rev, 11, RegistrySignal::Member, &allowlist, NOW + 6)
        .await
        .unwrap();
    let empty = db
        .registry_snapshot(CHAT, &body, allowlist, NOW + 6, None)
        .await
        .unwrap();
    assert!(empty.provisional_destinations.is_empty() && empty.fingerprints.is_empty());
    let history: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM labels WHERE case_id=? AND retracted_at=?",
            params![first, NOW + 5],
            |row| row.get(0),
        )
        .unwrap();
    assert!(history > 1);
}

#[tokio::test]
async fn member_handle_exemption_requires_current_trust_and_no_blocking_case() {
    let (_dir, db, conn) = fixture().await;
    let mut handles = Vec::new();
    for (index, (handle, join_age, clean, approved, case_state)) in [
        ("new_member", Some(3600), 3, false, None),
        ("steady_member", Some(7 * DAY), 3, false, None),
        ("unclean_member", Some(7 * DAY), 2, false, None),
        ("unobserved_join", None, 3, false, None),
        ("approved_member", None, 0, true, None),
        ("approved_left", None, 0, true, None),
        ("unknown_membership", None, 0, true, None),
        ("open_case", None, 0, true, Some("open")),
        ("confirmed_case", None, 0, true, Some("confirmed")),
        ("banned_case", None, 0, true, Some("banned")),
        ("processing_case", None, 0, true, Some("processing")),
        ("muted_case", None, 0, true, Some("muted")),
        ("closed_mute", None, 0, true, Some("manual_mute")),
        ("restored_member", None, 0, true, Some("legit")),
    ]
    .into_iter()
    .enumerate()
    {
        let id = 500 + index as i64;
        if let Some(join_age) = join_age {
            db.record_join(CHAT, id, NOW - join_age, "join", Some(handle), "Fixture")
                .await
                .unwrap();
        } else {
            db.record_seen(CHAT, id, Some(handle), "Fixture", NOW).await.unwrap();
        }
        for step in 0..clean {
            assert!(
                db.credit_clean_message(CHAT, id, NOW - (clean - step) * 600)
                    .await
                    .unwrap()
            );
        }
        if approved {
            db.approve_member(CHAT, id).await.unwrap();
        }
        if handle == "approved_left" {
            db.record_leave(CHAT, id).await.unwrap();
        }
        if handle == "unknown_membership" {
            conn.execute(
                "UPDATE members SET source=NULL WHERE chat_id=? AND user_id=?",
                [CHAT, id],
            )
            .unwrap();
        }
        if let Some(state) = case_state {
            let rev = revision(CHAT, id, id, NOW, &Prepared::default());
            let case_id = case(&db, &rev).await;
            assert!(db.claim_case(case_id, "pending", state, 11, NOW).await.unwrap());
        }
        handles.push(format!("@{handle}"));
    }
    let body = content(&handles.join(" "));
    let expected = HashSet::from([
        "steady_member".to_owned(),
        "approved_member".to_owned(),
        "closed_mute".to_owned(),
        "restored_member".to_owned(),
    ]);
    let snapshot = db
        .registry_snapshot(CHAT, &body, HashSet::new(), NOW, None)
        .await
        .unwrap();
    assert_eq!(snapshot.member_handles, expected);
    let rev = revision(CHAT, 201, 42, NOW, &body);
    let id = case(&db, &rev).await;
    db.learn_revision(id, &rev, 11, RegistrySignal::Member, &HashSet::new(), NOW)
        .await
        .unwrap();
    let learned = db
        .registry_snapshot(CHAT, &body, HashSet::new(), NOW, None)
        .await
        .unwrap();
    assert!(learned.provisional_destinations.contains("new_member"));
    assert!(learned.provisional_destinations.contains("open_case"));
    assert!(learned.provisional_destinations.is_disjoint(&expected));
}

#[tokio::test]
async fn only_distinct_authorized_admin_votes_confirm_and_support_a_registry_entry() {
    let (_dir, db, conn) = fixture().await;
    let allowlist = HashSet::new();
    let body =
        content("Many different words make this fixture long enough to produce fingerprints for @example_contact");
    let mut second_admin_case = 0;
    for (offset, (actor, signal)) in [
        (101, RegistrySignal::Member),
        (102, RegistrySignal::Member),
        (200, RegistrySignal::Automatic),
        (101, RegistrySignal::AdminVote),
        (101, RegistrySignal::AdminVote),
        (102, RegistrySignal::AdminVote),
    ]
    .into_iter()
    .enumerate()
    {
        let rev = revision(CHAT, 500 + offset as i64, 42, NOW, &body);
        let id = case(&db, &rev).await;
        db.learn_revision(id, &rev, actor, signal, &allowlist, NOW)
            .await
            .unwrap();
        let snapshot = db
            .registry_snapshot(CHAT, &body, allowlist.clone(), NOW, None)
            .await
            .unwrap();
        let expected_confirmed = offset == 5;
        assert_eq!(
            snapshot.confirmed_destinations.contains("example_contact"),
            expected_confirmed
        );
        assert!(!snapshot.fingerprints.is_empty());
        assert!(
            snapshot
                .fingerprints
                .iter()
                .all(|fp| fp.confirmed == expected_confirmed)
        );
        second_admin_case = id;
    }
    let (actor, is_admin): (i64, bool) = conn
        .query_row(
            "SELECT actor_id,admin_actor FROM labels WHERE actor_id=200 LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((actor, is_admin), (200, false));
    db.retract_case_labels(second_admin_case, NOW + 1).await.unwrap();
    let snapshot = db
        .registry_snapshot(CHAT, &body, allowlist, NOW + 1, None)
        .await
        .unwrap();
    assert!(snapshot.confirmed_destinations.is_empty());
    assert!(snapshot.provisional_destinations.contains("example_contact"));
    assert!(snapshot.fingerprints.iter().all(|fp| !fp.confirmed));
}

#[tokio::test]
async fn campaign_counts_distinct_recent_qualifying_senders_and_the_current_sender_once() {
    let (_dir, db, _) = fixture().await;
    let body = content("@example_contact");
    for (message_id, user_id, age, lexicon, non_tenured, chat_id, channel) in [
        (1, 11, 0, 4.0, true, CHAT, None),
        (2, 11, 4, 4.0, true, CHAT, None),
        (3, 12, 5, 5.0, true, CHAT, Some(CHAT - 10)),
        (4, 13, 6, 5.0, true, CHAT, Some(CHAT - 10)),
        (5, 14, DAY + 1, 4.0, true, CHAT, None),
        (6, 15, 4, 3.9, true, CHAT, None),
        (7, 16, 4, 4.0, false, CHAT, None),
        (8, 17, 4, 4.0, true, CHAT - 1, None),
    ] {
        let mut rev = revision(chat_id, message_id, user_id, NOW - age, &body);
        rev.lexicon = lexicon;
        rev.non_tenured = non_tenured;
        rev.sender_chat_id = channel;
        db.save_revision(&rev).await.unwrap();
    }
    for (sender, count) in [(None, 2), (Some(11), 2), (Some(CHAT - 10), 2), (Some(18), 3)] {
        let snapshot = db
            .registry_snapshot(CHAT, &body, HashSet::new(), NOW, sender)
            .await
            .unwrap();
        assert_eq!(snapshot.campaign_accounts["example_contact"], count);
    }
}

#[tokio::test]
async fn gram_index_returns_the_top_hundred_chat_scoped_candidates() {
    let (_dir, db, mut conn) = fixture().await;
    let mut grams: Vec<_> = (1..=20).collect();
    grams.push(u64::MAX);
    let mut selected = 0;
    let tx = conn.transaction().unwrap();
    for seq in 0..105 {
        let mut stored = grams[..if seq == 104 { 19 } else { 15 }].to_vec();
        stored.extend([100 + seq, u64::MAX]);
        let blob = stored.iter().flat_map(|gram| gram.to_le_bytes()).collect::<Vec<_>>();
        let id: i64 = tx.query_row(
            "INSERT INTO fingerprints(chat_id,state,source,grams,dense_len,created_at) VALUES(?, 'confirmed','fixture',?,30,?) RETURNING id",
            params![CHAT, blob, NOW], |row| row.get(0),
        ).unwrap();
        for gram in stored {
            tx.execute(
                "INSERT INTO gram_index(chat_id,gram,fp_id) VALUES(?,?,?)",
                params![CHAT, i64::from_le_bytes(gram.to_le_bytes()), id],
            )
            .unwrap();
        }
        selected = id;
    }
    tx.commit().unwrap();
    let body = Prepared {
        grams,
        dense_len: 30,
        ..Prepared::default()
    };
    let peers = db
        .registry_snapshot(CHAT, &body, HashSet::new(), NOW, None)
        .await
        .unwrap()
        .fingerprints;
    assert_eq!(peers.len(), 100);
    assert_eq!(peers[0].id, selected);
    assert_eq!(peers[0].grams.last(), Some(&u64::MAX));
    let isolated = db
        .registry_snapshot(CHAT - 1, &body, HashSet::new(), NOW, None)
        .await
        .unwrap();
    assert!(isolated.fingerprints.is_empty());
}

#[tokio::test]
async fn a_confirmed_alias_hit_renews_once_and_pruning_retains_renewed_assets() {
    let (_dir, db, conn) = fixture().await;
    let old = NOW - 31 * DAY;
    let body = content("https://example.net/first https://example.net/second");
    for (kind, value, state, created) in [
        ("host", "host:example.net", "confirmed", NOW - 29 * DAY),
        ("host", "host:example.org", "confirmed", old),
        ("url", "example.net/first", "provisional", NOW - 8 * DAY),
    ] {
        conn.execute(
            "INSERT INTO destinations(chat_id,kind,value,state,source,created_at) VALUES(?,?,?,?, 'fixture',?)",
            params![CHAT, kind, value, state, created],
        )
        .unwrap();
    }
    let holder = revision(CHAT, 201, 42, NOW, &body);
    let case_id = case(&db, &holder).await;
    let fp_id: i64 = conn.query_row(
        "INSERT INTO fingerprints(chat_id,state,source,grams,dense_len,created_at) VALUES(?, 'confirmed','fixture',X'0100',30,?) RETURNING id",
        params![CHAT, old], |row| row.get(0),
    ).unwrap();
    conn.execute(
        "INSERT INTO gram_index(chat_id,gram,fp_id) VALUES(?,1,?)",
        params![CHAT, fp_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO labels(case_id,chat_id,kind,ref_id,state,created_at,actor_id) VALUES(?,?,'fingerprint',?,'confirmed',?,11)",
        params![case_id, CHAT, fp_id, NOW],
    ).unwrap();
    conn.execute(
        "INSERT INTO labels(case_id,chat_id,kind,ref_id,state,created_at,actor_id)
         SELECT ?,chat_id,'destination',id,state,CASE value WHEN 'host:example.net' THEN ? ELSE ? END,11 FROM destinations",
        params![case_id, old, NOW],
    ).unwrap();
    let registry = db
        .registry_snapshot(CHAT, &body, HashSet::new(), NOW, None)
        .await
        .unwrap();
    let report = analyze(
        &body,
        None,
        &registry,
        &Context {
            tenure: Tenure::New,
            edit_age_secs: None,
            account_scan_hit: false,
        },
    );
    assert_eq!(report.dest_hits.len(), 2);
    db.touch_registry_hits(CHAT, &body, &report, NOW).await.unwrap();
    db.prune(NOW + 2 * DAY).await.unwrap();
    let rows: Vec<(String, i64, i64)> = conn
        .prepare("SELECT value,hits,last_hit_at FROM destinations")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, [("host:example.net".to_owned(), 1, NOW)]);
    assert!(db.get_case(case_id).await.unwrap().is_some());
    for sql in [
        "SELECT COUNT(*) FROM labels",
        "SELECT COUNT(*) FROM fingerprints",
        "SELECT COUNT(*) FROM gram_index",
    ] {
        assert_eq!(conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap(), 0);
    }
}
