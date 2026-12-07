use super::*;
use rusqlite::{Connection, params};

const PEER: i64 = CHANNEL;
const OUTSIDE: i64 = CHAT - 1;
const BODY: &str = "Priority allocation includes dedicated capacity and predictable delivery windows.";

async fn fixture(path: &Path, sharing: bool) -> Fixture {
    pooled_fixture(path, "confirmed", sharing).await
}

async fn pooled_fixture(path: &Path, mode: &str, sharing: bool) -> Fixture {
    let allowed = format!("{CHAT},{PEER},{OUTSIDE}");
    let pool = if sharing {
        format!("{CHAT},{PEER}")
    } else {
        String::new()
    };
    Fixture::open_at(
        mode,
        true,
        &[("ALLOWED_CHAT_IDS", &allowed), ("SHARED_CONFIRMATION_GROUPS", &pool)],
        path,
    )
    .await
}

fn post(chat: i64, mid: i64, sender: i64, text: &str) -> Value {
    let mut post = message(mid, sender, text);
    post["chat"] = group(chat);
    post
}

async fn seed(f: &Fixture, mid: i64, source: i64, text: &str, actor: i64, signal: RegistrySignal) {
    f.moderation
        .observe(
            &Message::from_raw(post(source, mid, mid, text)),
            "fixture_gate_bot",
            NOW,
        )
        .await
        .unwrap();
    f.moderation
        .learn_kick(source, mid, Some(mid), actor, signal, NOW)
        .await
        .unwrap();
}

async fn seed_body(f: &Fixture) {
    f.seed_confirmed().await;
    let text = format!("{BODY}\n@fixture_deals_bot");
    seed(f, 100, CHAT, &text, ADMIN, RegistrySignal::AdminConfirmation).await;
}

async fn observe(f: &Fixture, post: Value, now: i64) -> Option<zeta_gate::moderation::Observed> {
    f.moderation
        .observe(&Message::from_raw(post), "fixture_gate_bot", now)
        .await
        .unwrap()
}

async fn undo_from_card(f: &Fixture, ban: &zeta_gate::db::moderation::Case) {
    f.api.chat_admins.lock().unwrap().insert((PEER, ADMIN));
    let undo = Fixture::callback_data(&f.card(), ":undo");
    f.dispatch(
        "callback_query",
        callback(&undo, ADMIN, CARD_CHAT, ban.card_message_id.unwrap()),
    )
    .await;
    assert_eq!(f.db.get_case(ban.id).await.unwrap().unwrap().state, "undone");
}

async fn sleeper(f: &Fixture, chat: i64, mid: i64, sender: i64, body: &str) {
    f.dispatch("message", post(chat, mid, sender, "Hi there")).await;
    f.clock.advance(Duration::from_secs(6));
    let mut edit = post(chat, mid, sender, body);
    edit["edit_date"] = json!(NOW + 6);
    f.dispatch("edited_message", edit).await;
}

fn confirmed_body_id(conn: &Connection, chat: i64, body: &str) -> i64 {
    let blob: Vec<_> = spam::prepare(&Authored {
        text: body.into(),
        ..Authored::default()
    })
    .grams
    .into_iter()
    .flat_map(u64::to_le_bytes)
    .collect();
    conn.query_row(
        "SELECT id FROM body_fingerprints WHERE chat_id=? AND grams=? AND state='confirmed'",
        params![chat, blob],
        |row| row.get(0),
    )
    .unwrap_or_else(|error| panic!("missing confirmed body {body:?} in {chat}: {error}"))
}

#[tokio::test]
async fn shared_confirmation_tier_records_peer_hits_only_without_local_confirmation() {
    for local in [true, false] {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = dir.path().join("shared-tier.db");
        let f = fixture(&path, true).await;
        let ad = format!("{OFFER}\n{BODY}");
        seed(&f, 100, CHAT, &ad, ADMIN, RegistrySignal::AdminConfirmation).await;
        if local {
            seed(
                &f,
                101,
                PEER,
                "@fixture_deals_bot",
                ADMIN,
                RegistrySignal::AdminConfirmation,
            )
            .await;
        }
        f.clock.advance(Duration::from_secs(1));
        f.dispatch("message", post(PEER, 102, SENDER, &ad)).await;
        let ban = f.assert_unguarded_ban(102).await;
        assert!(!ban.reasons.iter().any(|r| r.code == "fp_confirmed_body"));
        let conn = Connection::open(&path).unwrap();
        let kinds: Vec<String> = conn
            .prepare("SELECT DISTINCT kind FROM shared_hits WHERE case_id=? AND source_chat_id=? ORDER BY kind")
            .unwrap()
            .query_map([ban.id, CHAT], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            kinds,
            if local {
                &[][..]
            } else {
                &["destination", "fingerprint"]
            }
        );
        undo_from_card(&f, &ban).await;
        let active_scoring_label: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM labels WHERE chat_id=? AND kind='fingerprint' AND retracted_at IS NULL)",
                [CHAT],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(active_scoring_label, local);
        assert_eq!(f.db.confirmed_destination(CHAT, "fixture_deals_bot").await, local);
    }
}

#[tokio::test]
async fn shared_confirmation_unban_revokes_tier_hits_from_all_user_cases() {
    let f = fixture(Path::new(":memory:"), true).await;
    let handles = ["fixture_first_bot", "fixture_second_bot", "fixture_unrelated_bot"];
    for (i, handle) in handles.into_iter().enumerate() {
        let mid = 110 + i as i64;
        let text = format!("@{handle}");
        seed(&f, mid, CHAT, &text, ADMIN, RegistrySignal::AdminConfirmation).await;
        let sender = if i < 2 { SENDER } else { SENDER + 1 };
        let review = observe(&f, post(PEER, mid, sender, &text), NOW + 1).await.unwrap();
        assert_eq!(review.action, Action::Review);
        assert!(review.case.reasons.iter().any(|r| r.code == "shared_confirmation"));
    }
    f.api.chat_admins.lock().unwrap().insert((PEER, ADMIN));
    f.dispatch("message", post(PEER, 119, ADMIN, &format!("/unban {SENDER}")))
        .await;
    assert!(f.calls("unbanChatMember").is_empty());
    for (i, handle) in handles.into_iter().enumerate() {
        assert_eq!(f.db.confirmed_destination(CHAT, handle).await, i == 2, "{handle}");
    }
}

#[tokio::test]
async fn shared_confirmation_body_tie_prefers_local_and_undo_suspends_it() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("local-tie.db");
    let f = fixture(&path, true).await;
    seed_body(&f).await;
    seed(
        &f,
        101,
        PEER,
        &format!("{BODY}\n@fixture_deals_bot"),
        ADMIN,
        RegistrySignal::AdminConfirmation,
    )
    .await;
    let conn = Connection::open(&path).unwrap();
    let local = confirmed_body_id(&conn, PEER, BODY);
    assert!(confirmed_body_id(&conn, CHAT, BODY) < local);
    sleeper(&f, PEER, 102, SENDER, BODY).await;
    let ban = f.assert_unguarded_ban(102).await;
    let recorded: i64 = conn
        .query_one(
            "SELECT fingerprint_id FROM body_edit_bans WHERE case_id=?",
            [ban.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(recorded, local);
    undo_from_card(&f, &ban).await;
    sleeper(&f, PEER, 103, SENDER + 1, BODY).await;
    let review = f.case_for(&Fixture::callback_data(&f.card(), ":legit")).await;
    assert_eq!((review.message_id, review.action.as_str()), (103, "review"));
    assert_eq!(f.calls("banChatMember").len(), 1);
    assert!(f.db.confirmed_destination(CHAT, "fixture_deals_bot").await);
}

#[derive(Clone, Copy, Debug)]
enum Reversal {
    Card,
    Legit,
    AlreadyUnbanned,
    Off,
    NewerCase,
    PrunedCase,
}

#[tokio::test]
async fn shared_confirmation_body_undo_suspends_both_families_from_cards() {
    for reversal in [Reversal::Card, Reversal::Legit] {
        assert_shared_body_undo_suspends_families(reversal).await;
    }
}

#[tokio::test]
async fn shared_confirmation_body_unban_suspends_both_families_on_all_paths() {
    for reversal in [
        Reversal::AlreadyUnbanned,
        Reversal::Off,
        Reversal::NewerCase,
        Reversal::PrunedCase,
    ] {
        assert_shared_body_undo_suspends_families(reversal).await;
    }
}

async fn assert_shared_body_undo_suspends_families(reversal: Reversal) {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("shared-family.db");
    let mut f = fixture(&path, true).await;
    let first = "Moonlit canoes drift past granite cliffs";
    let middle = "Quartz pebbles mark the orchard gate";
    let last = "Wicker baskets";
    let full = format!("{first}\n{middle}\n{last}");
    let omit_first = format!("{middle}\n{last}");
    let variants = [
        full.as_str(),
        &omit_first,
        &format!("{first}\n{last}"),
        &format!("{first}\n{middle}"),
    ];
    let sample = format!("{full}\n@fixture_deals_bot");
    f.seed_confirmed().await;
    seed(&f, 100, CHAT, &sample, ADMIN, RegistrySignal::AdminConfirmation).await;
    let conn = Connection::open(&path).unwrap();
    let source = variants.map(|body| confirmed_body_id(&conn, CHAT, body));
    if matches!(reversal, Reversal::Legit) {
        f.db.close().await.unwrap();
        f = pooled_fixture(&path, "shadow", true).await;
    }
    sleeper(&f, PEER, 101, SENDER, &omit_first).await;
    let ban = if matches!(reversal, Reversal::Legit) {
        f.case_for(&Fixture::callback_data(&f.card(), ":legit")).await
    } else {
        f.assert_unguarded_ban(101).await
    };
    assert_eq!(ban.action, "ban");
    assert!(ban.reasons.iter().any(|r| r.code == "fp_confirmed_body"));
    let (kind, matched): (String, i64) = conn
        .query_one(
            "SELECT kind,ref_id FROM shared_hits WHERE case_id=? AND source_chat_id=? AND kind='body_fingerprint'",
            [ban.id, CHAT],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((kind.as_str(), matched), ("body_fingerprint", source[1]));
    seed(&f, 102, PEER, &sample, ADMIN, RegistrySignal::AdminConfirmation).await;
    let reading = variants.map(|body| confirmed_body_id(&conn, PEER, body));

    match reversal {
        Reversal::Card => undo_from_card(&f, &ban).await,
        Reversal::Legit => {
            f.api.chat_admins.lock().unwrap().insert((PEER, ADMIN));
            let legit = Fixture::callback_data(&f.card(), ":legit");
            f.dispatch(
                "callback_query",
                callback(&legit, ADMIN, CARD_CHAT, ban.card_message_id.unwrap()),
            )
            .await;
            assert_eq!(f.db.get_case(ban.id).await.unwrap().unwrap().state, "legit");
        }
        _ => {
            match reversal {
                Reversal::AlreadyUnbanned => assert!(f.api.banned.lock().unwrap().remove(&SENDER)),
                Reversal::Off => {
                    f.db.close().await.unwrap();
                    f = pooled_fixture(&path, "off", true).await;
                    f.api.banned.lock().unwrap().insert(SENDER);
                }
                Reversal::NewerCase => {
                    let newer =
                        f.db.create_case(&zeta_gate::db::moderation::Case {
                            message_id: 103,
                            created_at: NOW + 7,
                            ..ban.clone()
                        })
                        .await
                        .unwrap();
                    assert_eq!(f.db.latest_ban_case(PEER, SENDER).await.unwrap().unwrap().id, newer);
                }
                Reversal::PrunedCase => {
                    let expired = NOW - 31 * 86400;
                    conn.execute(
                        "UPDATE fingerprints SET created_at=?1 WHERE state='provisional' AND id IN (
                            SELECT ref_id FROM labels WHERE kind='fingerprint' AND case_id=?2
                         )",
                        [expired, ban.id],
                    )
                    .unwrap();
                    conn.execute("UPDATE cases SET created_at=? WHERE id=?", [expired, ban.id])
                        .unwrap();
                    conn.execute("UPDATE shared_hits SET created_at=? WHERE case_id=?", [expired, ban.id])
                        .unwrap();
                    f.db.prune(NOW).await.unwrap();
                    assert!(f.db.latest_ban_case(PEER, SENDER).await.unwrap().is_none());
                }
                Reversal::Card | Reversal::Legit => unreachable!(),
            }
            f.api.chat_admins.lock().unwrap().insert((PEER, ADMIN));
            f.dispatch("message", post(PEER, 104, ADMIN, &format!("/unban {SENDER}")))
                .await;
            assert_eq!(
                f.calls("unbanChatMember").len(),
                usize::from(!matches!(reversal, Reversal::AlreadyUnbanned))
            );
        }
    }

    let revoked: bool = conn.query_one(
        "SELECT NOT EXISTS(SELECT 1 FROM labels WHERE chat_id=? AND kind='body_fingerprint' AND ref_id=? AND retracted_at IS NULL)
          AND NOT EXISTS(SELECT 1 FROM body_fingerprints WHERE id=?2 AND state='confirmed')",
        [CHAT, matched],
        |row| row.get(0),
    ).unwrap();
    assert!(revoked, "{reversal:?}");
    if matches!(reversal, Reversal::Off | Reversal::Legit) {
        f.db.close().await.unwrap();
        f = fixture(&path, true).await;
    }
    for (chat, family) in [(CHAT, source), (PEER, reading)] {
        for (i, (body, id)) in variants.into_iter().zip(family).enumerate() {
            let suspended: bool = conn
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM body_suspensions WHERE chat_id=? AND fingerprint_id=?)",
                    [chat, id],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(suspended, "{reversal:?}, {chat}, {body:?}");
            let mid = 110 + i as i64;
            let sender = SENDER + 1 + i as i64;
            assert!(observe(&f, post(chat, mid, sender, "Hi there"), NOW).await.is_none());
            let mut edit = post(chat, mid, sender, body);
            edit["edit_date"] = json!(NOW + 6);
            let observed = observe(&f, edit, NOW + 6).await.unwrap();
            assert_eq!(
                observed.action,
                Action::Review,
                "{reversal:?}, {chat}, {body:?}: {:?}",
                observed.case.reasons
            );
            assert!(observed.case.reasons.iter().all(|r| r.code != "fp_confirmed_body"));
        }
    }
}

#[tokio::test]
async fn shared_confirmation_bans_a_pooled_paste_with_local_weight() {
    let f = fixture(Path::new(":memory:"), true).await;
    let ad = format!("{OFFER}\n{BODY}");
    f.dispatch("message", post(CHAT, 100, 100, &ad)).await;
    let confirm = Fixture::callback_data(&f.card(), ":confirm");
    let case = f.case_for(&confirm).await;
    f.dispatch(
        "callback_query",
        callback(&confirm, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
    )
    .await;
    assert_eq!(f.case_for(&confirm).await.state, "confirmed");
    let pooled = observe(&f, post(PEER, 101, SENDER, &ad), NOW + 1).await.unwrap();
    let local = observe(&f, post(CHAT, 102, SENDER, &ad), NOW + 1).await.unwrap();
    let outside = observe(&f, post(OUTSIDE, 103, SENDER, &ad), NOW + 1).await.unwrap();
    assert_eq!(pooled.action, Action::Ban);
    assert!(pooled.enforced);
    assert!(pooled.case.score >= 7.0);
    assert_eq!((pooled.action, pooled.case.score), (local.action, local.case.score));
    let shared: Vec<_> = pooled
        .case
        .reasons
        .iter()
        .filter(|r| r.code == "shared_confirmation")
        .collect();
    assert_eq!(shared.len(), 1);
    assert_eq!(shared[0].points, 0.0);
    assert!(
        outside
            .case
            .reasons
            .iter()
            .all(|r| !r.code.starts_with("fp_confirmed") && r.code != "confirmed_dest")
    );

    let disabled = fixture(Path::new(":memory:"), false).await;
    seed(&disabled, 100, CHAT, &ad, ADMIN, RegistrySignal::AdminConfirmation).await;
    let off = observe(&disabled, post(PEER, 101, SENDER, &ad), NOW + 1).await.unwrap();
    assert_eq!(off.action, outside.action);
    assert_eq!(off.case.score, outside.case.score);
    assert_eq!(
        serde_json::to_vec(&off.case.reasons).unwrap(),
        serde_json::to_vec(&outside.case.reasons).unwrap()
    );
    // Serialized tier, enforcement flag, score and reason list from the same fixture on aac919c.
    use sha2::Digest;
    let decision = serde_json::to_vec(&(off.case.action, off.enforced, off.case.score, off.case.reasons)).unwrap();
    assert_eq!(
        hex::encode(sha2::Sha256::digest(decision)),
        "4f6358dfb32d5b572de33c2f4dab81695d1226573c693493a0bc9947e0084cc7"
    );
}

#[tokio::test]
async fn shared_confirmation_body_edit_bans_and_unban_retracts_the_source() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("shared-body.db");
    let f = fixture(&path, true).await;
    seed_body(&f).await;
    f.dispatch("message", post(PEER, 101, SENDER, "Hi there")).await;
    f.clock.advance(Duration::from_secs(6));
    let mut edit = post(PEER, 101, SENDER, BODY);
    edit["edit_date"] = json!(NOW + 6);
    f.dispatch("edited_message", edit).await;
    let ban = f.assert_unguarded_ban(101).await;
    assert!(ban.reasons.iter().any(|r| r.code == "fp_confirmed_body"));
    assert!(
        ban.reasons
            .iter()
            .any(|r| r.code == "shared_confirmation" && r.points == 0.0)
    );
    assert!(f.card()["text"].as_str().unwrap().contains("其他群組已確認"));
    let conn = Connection::open(&path).unwrap();
    let hit_count: i64 = conn
        .query_one("SELECT COUNT(*) FROM shared_hits WHERE case_id=?", [ban.id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(hit_count, 1, "only the selected body fingerprint drove the ban");
    let (body, touched): (i64, i64) = conn
        .query_row(
            "SELECT h.ref_id, fp.last_hit_at FROM shared_hits h JOIN body_fingerprints fp ON fp.id=h.ref_id
         WHERE h.case_id=? AND h.kind='body_fingerprint' AND h.source_chat_id=fp.chat_id AND fp.chat_id=?",
            [ban.id, CHAT],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(touched, NOW + 6);
    f.api.chat_admins.lock().unwrap().insert((PEER, ADMIN));
    f.clock.advance(Duration::from_secs(1));
    f.dispatch("message", post(PEER, 102, ADMIN, &format!("/unban {SENDER}")))
        .await;
    assert_eq!(f.db.get_case(ban.id).await.unwrap().unwrap().state, "undone");
    assert_eq!(
        conn.query_row(
            "SELECT retracted_at FROM labels WHERE ref_id=? AND kind='body_fingerprint' AND chat_id=?",
            params![body, CHAT],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        NOW + 7
    );
    assert!(
        !conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM body_fingerprints WHERE chat_id=? AND id=? AND state='confirmed')",
                [CHAT, body],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    );
    assert_eq!(
        conn.query_row(
            "SELECT created_at FROM body_suspensions WHERE chat_id=? AND fingerprint_id=?",
            [CHAT, body],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        NOW + 7
    );
    // The body-edit undo leaves the independent scoring fingerprint available for Review.
    for (chat, mid, sender) in [(CHAT, 102, SENDER + 1), (PEER, 103, SENDER + 2)] {
        let fresh = observe(&f, post(chat, mid, sender, BODY), NOW + 8).await.unwrap();
        assert_eq!(fresh.action, Action::Review);
        assert!(fresh.case.reasons.iter().any(|r| r.code == "fp_confirmed"));
    }
}

#[tokio::test]
async fn shared_confirmation_requires_a_live_explicit_admin_label_and_confirmed_row() {
    let text = format!("{OFFER}\n{BODY}");
    for signal in [
        RegistrySignal::Automatic,
        RegistrySignal::Member,
        RegistrySignal::AdminVote,
        RegistrySignal::AdminConfirmation,
    ] {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = dir.path().join("shared-labels.db");
        let f = fixture(&path, true).await;
        seed(&f, 100, CHAT, &text, ADMIN, signal).await;
        let conn = Connection::open(&path).unwrap();
        if signal == RegistrySignal::AdminVote {
            seed(&f, 101, CHAT, &text, CENTER_ADMIN, signal).await;
            assert!(f.db.confirmed_destination(CHAT, "fixture_deals_bot").await);
        } else if signal == RegistrySignal::AdminConfirmation {
            conn.execute("UPDATE labels SET retracted_at=?", [NOW]).unwrap();
        } else if signal == RegistrySignal::Automatic {
            // Reproduce an otherwise confirmed row supported by a non-admin label.
            conn.execute_batch(
                "UPDATE labels SET state='confirmed'; UPDATE destinations SET state='confirmed';
                 UPDATE fingerprints SET state='confirmed'; UPDATE body_fingerprints SET state='confirmed';",
            )
            .unwrap();
        }
        assert!(
            observe(&f, post(PEER, 110, SENDER, "@fixture_deals_bot"), NOW + 1)
                .await
                .is_none(),
            "{signal:?}"
        );
        assert!(
            observe(&f, post(PEER, 111, SENDER + 1, "Hi there"), NOW + 1)
                .await
                .is_none()
        );
        let mut edit = post(PEER, 111, SENDER + 1, &text);
        edit["edit_date"] = json!(NOW + 6);
        let case = observe(&f, edit, NOW + 6).await.unwrap().case;
        assert_ne!(case.action, "ban", "{signal:?}");
        assert!(
            case.reasons
                .iter()
                .all(|r| !r.code.starts_with("fp_") && r.code != "shared_confirmation"),
            "{signal:?}"
        );
    }
}

#[tokio::test]
async fn shared_confirmation_destination_respects_reading_chat_exemptions() {
    let f = fixture(Path::new(":memory:"), true).await;
    let member = 71;
    let admin_contact = 72;
    f.db.record_join(PEER, member, NOW, "join", Some("fixture_member"), "Fixture Member")
        .await
        .unwrap();
    f.db.approve_member(PEER, member).await.unwrap();
    f.api.chat_admins.lock().unwrap().insert((PEER, admin_contact));
    for (mid, handle) in [
        (100, "fixture_member"),
        (101, "fixture_peer"),
        (102, "fixture_deals_bot"),
    ] {
        seed(
            &f,
            mid,
            CHAT,
            &format!("@{handle}"),
            ADMIN,
            RegistrySignal::AdminConfirmation,
        )
        .await;
        assert!(f.db.confirmed_destination(CHAT, handle).await);
    }
    for (mid, contact) in [(103, member), (104, admin_contact)] {
        let source = Message::from_raw(contact_message(mid, mid, contact, "Fixture Contact"));
        f.moderation.observe(&source, "fixture_gate_bot", NOW).await.unwrap();
        f.moderation
            .learn_kick(CHAT, mid, Some(mid), ADMIN, RegistrySignal::AdminConfirmation, NOW)
            .await
            .unwrap();
        assert!(f.db.confirmed_destination(CHAT, &format!("contact:{contact}")).await);
        let mut target = contact_message(mid, SENDER, contact, "Fixture Contact");
        target["chat"] = group(PEER);
        f.dispatch("message", target).await;
        assert_eq!(f.db.latest_revision(PEER, mid).await.unwrap().unwrap().score, 3.0);
    }
    for (mid, handle) in [
        (110, "fixture_member"),
        (111, "fixture_peer"),
        (112, "fixture_deals_bot"),
    ] {
        let mut target = post(PEER, mid, SENDER, &format!("@{handle}"));
        target["chat"]["username"] = json!("fixture_peer");
        let hit = observe(&f, target, NOW + 1).await;
        assert_eq!(hit.is_some(), handle == "fixture_deals_bot", "{handle}");
    }
}

#[tokio::test]
async fn shared_confirmation_body_obeys_both_source_and_reading_chat_suspensions() {
    for suspended_in in [CHAT, PEER] {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = dir.path().join("shared-suspension.db");
        let f = fixture(&path, true).await;
        seed_body(&f).await;
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO body_suspensions SELECT ?1,id,?2 FROM body_fingerprints WHERE chat_id=?3",
            [suspended_in, NOW, CHAT],
        )
        .unwrap();
        assert!(observe(&f, post(PEER, 101, SENDER, "Hi there"), NOW).await.is_none());
        let mut edit = post(PEER, 101, SENDER, BODY);
        edit["edit_date"] = json!(NOW + 6);
        let observed = observe(&f, edit, NOW + 6).await.unwrap();
        assert_eq!(observed.action, Action::Review);
        assert!(observed.case.reasons.iter().any(|r| r.code == "fp_confirmed"));
        assert!(observed.case.reasons.iter().all(|r| r.code != "fp_confirmed_body"));
    }
}

#[tokio::test]
async fn shared_confirmation_body_ranks_with_local_candidates_before_reading_chat_suspension() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("body-ranking.db");
    let f = fixture(&path, true).await;
    seed_body(&f).await;
    let longer = format!("{BODY} Annual renewals include workshop scheduling.");
    seed(
        &f,
        102,
        PEER,
        &format!("{longer}\n@fixture_deals_bot"),
        ADMIN,
        RegistrySignal::AdminConfirmation,
    )
    .await;

    let conn = Connection::open(&path).unwrap();
    for (mid, sender, action) in [(110, SENDER, Action::Ban), (111, SENDER + 1, Action::Review)] {
        assert!(observe(&f, post(PEER, mid, sender, "Hi there"), NOW).await.is_none());
        let mut edit = post(PEER, mid, sender, &longer);
        edit["edit_date"] = json!(NOW + 6);
        let result = observe(&f, edit, NOW + 6).await.unwrap();
        assert_eq!(result.action, action);
        if action == Action::Ban {
            let local_id: i64 = conn
                .query_row(
                    "SELECT fp.id FROM body_edit_bans b JOIN body_fingerprints fp ON fp.id=b.fingerprint_id
                 WHERE b.case_id=? AND fp.chat_id=?",
                    [result.case.id, PEER],
                    |row| row.get(0),
                )
                .unwrap();
            conn.execute("INSERT INTO body_suspensions VALUES (?,?,?)", [PEER, local_id, NOW + 6])
                .unwrap();
        }
    }
}

#[tokio::test]
async fn shared_confirmation_scoring_fingerprints_have_a_separate_candidate_budget() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("fingerprint-budget.db");
    let f = fixture(&path, true).await;
    let prepared = spam::prepare(&Authored {
        text: BODY.into(),
        ..Authored::default()
    });
    let mut conn = Connection::open(&path).unwrap();
    let tx = conn.transaction().unwrap();
    for source in [PEER, CHAT] {
        let seed_case: i64 = tx
            .query_row(
                "INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at)
             VALUES (?,80,100,1,0,'[]','ban','confirmed',?) RETURNING id",
                [source, NOW],
                |row| row.get(0),
            )
            .unwrap();
        for n in 0..110 {
            let mut grams = prepared.grams.clone();
            // The shared candidates are a better containment match than the local candidates.
            if source == CHAT {
                grams.remove(12 + n % 12);
                grams.remove(n / 12);
            } else {
                grams.push(n as u64);
                grams.sort_unstable();
            }
            let blob: Vec<u8> = grams.iter().flat_map(|g| g.to_le_bytes()).collect();
            let id: i64 = tx
                .query_row(
                    "INSERT INTO fingerprints(chat_id,state,source,grams,dense_len,created_at)
                 VALUES (?,'confirmed','label',?,?,?) RETURNING id",
                    params![source, blob, prepared.dense_len as i64, NOW],
                    |row| row.get(0),
                )
                .unwrap();
            for gram in grams {
                tx.execute(
                    "INSERT INTO gram_index VALUES (?,?,?)",
                    params![source, i64::from_le_bytes(gram.to_le_bytes()), id],
                )
                .unwrap();
            }
            tx.execute(
                "INSERT INTO labels(case_id,chat_id,kind,ref_id,state,created_at,admin_actor)
                 VALUES (?,?,'fingerprint',?,'confirmed',?,1)",
                params![seed_case, source, id, NOW],
            )
            .unwrap();
        }
    }
    tx.commit().unwrap();
    let case = observe(&f, post(PEER, 101, SENDER, BODY), NOW + 1).await.unwrap().case;
    assert!(
        case.reasons
            .iter()
            .any(|r| r.code == "fp_confirmed" && r.evidence.starts_with("Fingerprint 1 ("))
    );
    for (source, expected) in [(PEER, 100), (CHAT, 20)] {
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM fingerprints WHERE chat_id=? AND last_hit_at=?",
                [source, NOW + 1],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            expected
        );
    }
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM shared_hits WHERE case_id=? AND kind='fingerprint' AND source_chat_id=?",
            [case.id, CHAT],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        0
    );
}

#[tokio::test]
async fn shared_confirmation_legit_revokes_destination_aliases_without_touching_unrelated_evidence() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("shared-legit.db");
    let f = fixture(&path, true).await;
    let url = "https://example.org/offer";
    seed(&f, 100, CHAT, url, ADMIN, RegistrySignal::AdminConfirmation).await;
    f.seed_confirmed().await;
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE destinations SET retained_confirmation=1 WHERE value='host:example.org'",
        [],
    )
    .unwrap();
    f.clock.advance(Duration::from_secs(1));
    f.dispatch("message", post(PEER, 101, SENDER, url)).await;
    let legit = Fixture::callback_data(&f.card(), ":legit");
    let case = f.case_for(&legit).await;
    assert_eq!(case.action, "review");
    let source_hits = conn.query_row(
        "SELECT COUNT(*) FROM destinations WHERE chat_id=? AND last_hit_at=? AND value IN ('example.org/offer','host:example.org')",
        [CHAT, NOW + 1], |row| row.get::<_, i64>(0),
    ).unwrap();
    assert_eq!(source_hits, 2);
    f.api.chat_admins.lock().unwrap().insert((PEER, ADMIN));
    f.clock.advance(Duration::from_secs(1));
    f.dispatch(
        "callback_query",
        callback(&legit, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
    )
    .await;
    assert_eq!(f.case_for(&legit).await.state, "legit");
    for source in [PEER, CHAT] {
        assert!(
            observe(
                &f,
                post(source, 110, SENDER + 1, "https://example.org/another"),
                NOW + 3
            )
            .await
            .is_none()
        );
    }
    assert!(f.db.confirmed_destination(CHAT, "fixture_deals_bot").await);
}

#[tokio::test]
async fn shared_confirmation_local_reversal_keeps_peer_confirmation() {
    let f = fixture(Path::new(":memory:"), true).await;
    f.seed_confirmed().await;
    seed(
        &f,
        100,
        PEER,
        "@peer_offer_bot",
        ADMIN,
        RegistrySignal::AdminConfirmation,
    )
    .await;
    let local_case = f.db.latest_ban_case(PEER, 100).await.unwrap().unwrap();
    f.moderation.retract_case(&local_case, NOW + 1).await.unwrap();
    assert!(!f.db.confirmed_destination(PEER, "peer_offer_bot").await);
    assert!(f.db.confirmed_destination(CHAT, "fixture_deals_bot").await);
    let pooled = observe(&f, post(PEER, 101, SENDER, "@fixture_deals_bot"), NOW + 2)
        .await
        .unwrap();
    assert!(pooled.case.reasons.iter().any(|r| r.code == "shared_confirmation"));
}

#[tokio::test]
async fn shared_confirmation_table_creation_failure_keeps_local_moderation_available() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("missing-shared-hits.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE fixture(id INTEGER); CREATE INDEX shared_hits ON fixture(id)")
        .unwrap();
    drop(conn);
    let f = fixture(&path, true).await;
    f.seed_confirmed().await;
    assert!(
        observe(&f, post(PEER, 101, SENDER, "@fixture_deals_bot"), NOW + 1)
            .await
            .is_none()
    );
    assert!(
        observe(&f, post(CHAT, 102, SENDER, "@fixture_deals_bot"), NOW + 1)
            .await
            .is_some()
    );
}
