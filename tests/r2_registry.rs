use std::collections::HashSet;

use rusqlite::{Connection, params};
use zeta_gate::db::Db;
use zeta_gate::db::moderation::{Case, Revision};
use zeta_gate::db::registry::RegistrySignal;
use zeta_gate::moderation::RevisionSnapshot;
use zeta_gate::spam::{Analysis, CampaignEvidence, DestKind, Destination, Prepared};

const CHAT: i64 = -1001234567890;
const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;

fn prepared() -> Prepared {
    Prepared {
        dense_len: 32,
        destinations: vec![Destination {
            kind: DestKind::Handle,
            value: "fixture_contact".into(),
            is_bot: false,
            framed: false,
        }],
        grams: (1..=30).collect(),
        ..Prepared::default()
    }
}

async fn learn_case(db: &Db, body: &Prepared, message_id: i64, date: i64, now: i64, signal: RegistrySignal) -> i64 {
    let case_id = db
        .create_case(&Case {
            id: 0,
            chat_id: CHAT,
            user_id: 42,
            message_id,
            revision: 1,
            score: 4.0,
            reasons: Vec::new(),
            action: "review".into(),
            state: "pending".into(),
            card_chat_id: None,
            card_message_id: None,
            created_at: date,
            decided_by: None,
            decided_at: None,
        })
        .await
        .unwrap();
    let revision = Revision {
        chat_id: CHAT,
        message_id,
        revision: 1,
        user_id: Some(42),
        sender_chat_id: None,
        date,
        edit_date: None,
        digest: format!("fixture-{message_id}"),
        dense_len: body.dense_len,
        destinations: body.destinations.clone(),
        score: 4.0,
        reasons: Vec::new(),
        excerpt: None,
        snapshot: serde_json::to_string(&RevisionSnapshot {
            norm: String::new(),
            original: None,
            variants: vec![body.grams.clone()],
            allowlist: HashSet::new(),
            contact_user_id: None,
            carrier_context: None,
        })
        .unwrap(),
        lexicon: 4.0,
        non_tenured: true,
    };
    db.learn_revision(case_id, &revision, message_id, signal, &HashSet::new(), now)
        .await
        .unwrap();
    case_id
}

async fn assert_confirmed(db: &Db, body: &Prepared, now: i64) -> i64 {
    let snapshot = db
        .registry_snapshot(CHAT, body, HashSet::new(), now, None)
        .await
        .unwrap();
    assert!(snapshot.confirmed_destinations.contains("fixture_contact"));
    let [fingerprint] = snapshot.fingerprints.as_slice() else {
        panic!("expected exactly one confirmed fingerprint");
    };
    assert!(fingerprint.confirmed);
    fingerprint.id
}

#[tokio::test]
async fn retracting_new_cases_preserves_renewed_registry_assets_after_label_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("registry.db")).await.unwrap();
    let body = prepared();
    let original = learn_case(&db, &body, 1, NOW, NOW, RegistrySignal::AdminConfirmation).await;
    let fp_id = assert_confirmed(&db, &body, NOW).await;
    db.touch_registry_hits(
        CHAT,
        &body,
        &Analysis {
            lexicon: 0.0,
            categories: Vec::new(),
            score: 5.0,
            reasons: Vec::new(),
            campaign: CampaignEvidence::Confirmed,
            warning_context: false,
            dest_hits: vec!["fixture_contact".into()],
            fp_hits: vec![fp_id],
            fp_content: false,
            fp_confirmed_body: None,
        },
        NOW + 29 * DAY,
    )
    .await
    .unwrap();

    let later = NOW + 31 * DAY;
    db.prune(later).await.unwrap();
    assert!(db.get_case(original).await.unwrap().is_none());
    assert_eq!(assert_confirmed(&db, &body, later).await, fp_id);

    let first = learn_case(&db, &body, 2, later, later, RegistrySignal::Automatic).await;
    let second = learn_case(&db, &body, 3, later, later, RegistrySignal::Member).await;
    db.retract_case_labels(second, later).await.unwrap();
    assert_eq!(assert_confirmed(&db, &body, later).await, fp_id);
    db.retract_case_labels(first, later).await.unwrap();
    assert_eq!(assert_confirmed(&db, &body, later).await, fp_id);

    db.prune(NOW + 60 * DAY).await.unwrap();
    let expired = db
        .registry_snapshot(CHAT, &body, HashSet::new(), NOW + 60 * DAY, None)
        .await
        .unwrap();
    assert!(expired.confirmed_destinations.is_empty() && expired.fingerprints.is_empty());
}

#[tokio::test]
async fn another_confirmation_survives_expiry_by_case_cascade() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("registry.db")).await.unwrap();
    let body = prepared();
    let original = learn_case(&db, &body, 1, NOW - 29 * DAY, NOW, RegistrySignal::AdminConfirmation).await;
    let second = learn_case(&db, &body, 2, NOW, NOW, RegistrySignal::AdminConfirmation).await;
    let fp_id = assert_confirmed(&db, &body, NOW).await;

    let later = NOW + 2 * DAY;
    db.prune(later).await.unwrap();
    assert!(db.get_case(original).await.unwrap().is_none());
    db.retract_case_labels(second, later).await.unwrap();
    assert_eq!(assert_confirmed(&db, &body, later).await, fp_id);
}

#[tokio::test]
async fn earlier_admin_quorum_survives_later_vote_retraction() {
    let db = Db::open(":memory:").await.unwrap();
    let body = prepared();
    let original = learn_case(&db, &body, 1, NOW - 29 * DAY, NOW, RegistrySignal::AdminVote).await;
    learn_case(&db, &body, 2, NOW, NOW, RegistrySignal::AdminVote).await;
    let fp_id = assert_confirmed(&db, &body, NOW).await;
    let later_vote = learn_case(&db, &body, 3, NOW, NOW, RegistrySignal::AdminVote).await;
    let later = NOW + 2 * DAY;
    db.prune(later).await.unwrap();
    assert!(db.get_case(original).await.unwrap().is_none());
    db.retract_case_labels(later_vote, later).await.unwrap();
    assert_eq!(assert_confirmed(&db, &body, later).await, fp_id);
}

#[tokio::test]
async fn migration_keeps_confirmed_assets_whose_labels_already_expired() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("registry.db");
    let db = Db::open(&path).await.unwrap();
    let body = prepared();
    let original = learn_case(&db, &body, 1, NOW, NOW, RegistrySignal::AdminConfirmation).await;
    let fp_id = assert_confirmed(&db, &body, NOW).await;
    db.close().await.unwrap();

    let conn = Connection::open(&path).unwrap();
    for table in ["destinations", "fingerprints"] {
        let present: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name='retained_confirmation')",
                [table],
                |row| row.get(0),
            )
            .unwrap();
        if present {
            conn.execute_batch(&format!("ALTER TABLE {table} DROP COLUMN retained_confirmation"))
                .unwrap();
        }
    }
    conn.execute("DELETE FROM labels WHERE case_id=?", [original]).unwrap();
    drop(conn);

    let db = Db::open(&path).await.unwrap();
    let unrelated = learn_case(&db, &body, 2, NOW + 1, NOW + 1, RegistrySignal::Automatic).await;
    db.retract_case_labels(unrelated, NOW + 1).await.unwrap();
    assert_eq!(assert_confirmed(&db, &body, NOW + 1).await, fp_id);
}

#[tokio::test]
async fn confirmed_candidates_rank_by_containment_and_keep_up_to_one_hundred() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("registry.db");
    let db = Db::open(&path).await.unwrap();
    let mut conn = Connection::open(&path).unwrap();
    let tx = conn.transaction().unwrap();
    let insert = |state, grams: Vec<u64>| {
        let blob = grams.iter().flat_map(|gram| gram.to_le_bytes()).collect::<Vec<_>>();
        let id: i64 = tx
            .query_row(
                "INSERT INTO fingerprints(chat_id,state,source,grams,dense_len,created_at)
                 VALUES (?,?,'fixture',?,60,?) RETURNING id",
                params![CHAT, state, blob, NOW],
                |row| row.get(0),
            )
            .unwrap();
        for gram in grams {
            tx.execute(
                "INSERT INTO gram_index(chat_id,gram,fp_id) VALUES(?,?,?)",
                params![CHAT, i64::try_from(gram).unwrap(), id],
            )
            .unwrap();
        }
        id
    };
    let longer = insert("confirmed", (1..=29).chain(100..=128).collect());
    let short = insert("confirmed", (1..=18).collect());
    for n in 0..101 {
        insert("provisional", (1..=30).chain([200 + n]).collect());
    }
    tx.commit().unwrap();

    let fingerprints = db
        .registry_snapshot(CHAT, &prepared(), HashSet::new(), NOW, None)
        .await
        .unwrap()
        .fingerprints;
    assert_eq!(fingerprints.len(), 100);
    assert_eq!([fingerprints[0].id, fingerprints[1].id], [short, longer]);
    assert!(fingerprints[2..].iter().all(|fp| !fp.confirmed));
}
