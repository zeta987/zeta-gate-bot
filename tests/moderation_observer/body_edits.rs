use super::*;
use std::collections::HashSet;

use rusqlite::Connection;
use serde::Deserialize;
use zeta_gate::db::registry::RegistrySignal;
use zeta_gate::moderation::RevisionSnapshot;
use zeta_gate::spam::{self, Context, RegistrySnapshot};

const BODY: &str =
    "Priority allocation includes dedicated capacity and predictable delivery windows for scheduled reservations";
const EXTRA: &str = "Acoustic panels and adjustable shelves come in walnut, maple, and birch";
const HARMLESS: &str = "Hi there";
const LONG_URL: &str =
    "https://example.test/acoustic-panels-and-adjustable-shelves-walnut-maple-birch-red-oak-natural-finish";

async fn seed(db: &Db, id: i64, text: &str, signal: RegistrySignal, learn_destinations: bool) -> i64 {
    let body = prepare(&Authored {
        text: text.into(),
        ..Authored::default()
    });
    let rev = Revision {
        chat_id: CHAT,
        message_id: id,
        revision: 1,
        user_id: Some(80),
        sender_chat_id: None,
        date: NOW,
        edit_date: None,
        digest: format!("seed-{id}"),
        dense_len: body.dense_len,
        destinations: body.destinations.clone(),
        score: 4.0,
        reasons: Vec::new(),
        excerpt: None,
        snapshot: serde_json::to_string(&RevisionSnapshot {
            norm: body.norm.clone(),
            original: Some(text.into()),
            variants: spam::fingerprint_variants(&body),
            allowlist: HashSet::new(),
            contact_user_id: None,
            carrier_context: None,
        })
        .unwrap(),
        lexicon: 0.0,
        non_tenured: true,
    };
    let case = Case {
        id: 0,
        chat_id: CHAT,
        user_id: 80,
        message_id: id,
        revision: 1,
        score: 4.0,
        action: "review".into(),
        state: "open".into(),
        reasons: Vec::new(),
        card_chat_id: None,
        card_message_id: None,
        created_at: NOW,
        decided_by: None,
        decided_at: None,
    };
    let case_id = db.save_observation(&rev, Some(&case)).await.unwrap().unwrap().unwrap();
    let allowlist = if learn_destinations {
        HashSet::new()
    } else {
        rev.destinations
            .iter()
            .map(|destination| destination.value.clone())
            .collect()
    };
    db.learn_revision(case_id, &rev, 1, signal, &allowlist, NOW)
        .await
        .unwrap();
    case_id
}

async fn registry(db: &Db, text: &str) -> (spam::Prepared, RegistrySnapshot) {
    let body = prepare(&Authored {
        text: text.into(),
        ..Authored::default()
    });
    let registry = db
        .registry_snapshot(CHAT, &body, HashSet::new(), NOW, None)
        .await
        .unwrap();
    (body, registry)
}

async fn score(db: &Db, text: &str) -> Analysis {
    let (body, registry) = registry(db, text).await;
    spam::analyze(
        &body,
        None,
        &registry,
        &Context {
            tenure: Tenure::New,
            edit_age_secs: Some(6),
            account_scan_hit: false,
        },
    )
}

#[tokio::test]
async fn fresh_posts_keep_legacy_provisional_scoring_in_both_learning_orders() {
    for (body_first, signal) in [
        (true, RegistrySignal::AdminVote),
        (false, RegistrySignal::AdminVote),
        (false, RegistrySignal::Automatic),
    ] {
        let db = Db::open(":memory:").await.unwrap();
        let linked = format!("{BODY} {LONG_URL}");
        let body_seed = (&*linked, RegistrySignal::AdminConfirmation);
        let legacy_seed = (BODY, signal);
        let order = if body_first {
            [body_seed, legacy_seed]
        } else {
            [legacy_seed, body_seed]
        };
        for (index, (text, how)) in order.into_iter().enumerate() {
            seed(&db, 90 + index as i64, text, how, false).await;
        }
        db.create_session(zeta_gate::db::NewSession {
            sid: "scanned",
            kind: "join",
            chat_id: CHAT,
            chat_title: "fixture",
            user_id: USER,
            user_name: "fixture",
            now: NOW,
            expires_at: NOW + 60,
            query_id: None,
            user_chat_id: None,
            restore_perms: None,
        })
        .await
        .unwrap();
        db.set_account_flag("scanned", "fixture").await.unwrap();
        let (prepared, registry) = registry(&db, BODY).await;
        assert_eq!(registry.confirmed_body_fingerprints[0].grams, prepared.grams);
        let legacy_id = if body_first { 2 } else { 1 };
        let analysis = spam::analyze(
            &prepared,
            None,
            &registry,
            &Context {
                tenure: Tenure::New,
                edit_age_secs: None,
                account_scan_hit: true,
            },
        );
        let expected = [
            (
                "fp_provisional",
                3.0,
                format!("Fingerprint {legacy_id} (1.00 containment)"),
            ),
            ("tenure_new", 1.0, "New sender".into()),
            ("account_scan", 2.0, "Confirmed destination in sender profile".into()),
        ]
        .map(|(code, points, evidence)| spam::Reason {
            code: code.into(),
            points,
            evidence,
        });
        assert_eq!(analysis.campaign, CampaignEvidence::Provisional);
        assert_eq!(analysis.fp_hits, [legacy_id]);
        assert_eq!(analysis.reasons, expected);
        let observer = Moderation::new(db, settings("confirmed", "off"));
        let post = observer
            .observe(&message(1, BODY, None), "test_bot", NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((post.action, post.case.score), (Action::Review, 6.0));
        assert_eq!(post.case.reasons, expected);
    }
}

#[tokio::test]
async fn warning_comments_and_indented_quote_prefixes_do_not_ban() {
    let long_comment = "abcdefghijklmnopqrstuvwxyzabcdefghijklmn";
    assert_eq!(long_comment.len(), 40);
    let template = prepare(&Authored {
        text: BODY.into(),
        ..Authored::default()
    });
    let long = prepare(&Authored {
        text: format!("{long_comment}\n{BODY}"),
        ..Authored::default()
    });
    assert!(
        long.grams
            .iter()
            .filter(|gram| template.grams.binary_search(gram).is_err())
            .count()
            > 16
    );
    for prefix in [
        "小心骗子，这是广告，大家别买\n",
        "小心！又來了，這是詐騙廣告，大家別買：\n",
        "小心！這是詐騙，又來了：",
        "小心！這種廣告又來了，別上當\n",
        "有人私訊我這個，這是詐騙嗎？\n",
        "WatchSCAMCheck\n",
        "LikelyPHISHING\n",
        &format!("{long_comment}\n"),
        "  > ",
        "＞",
        "\u{3000}＞",
    ] {
        let db = Db::open(":memory:").await.unwrap();
        seed(&db, 90, BODY, RegistrySignal::AdminConfirmation, false).await;
        let observer = Moderation::new(db.clone(), settings("confirmed", "off"));
        observer
            .observe(&message(1, HARMLESS, None), "test_bot", NOW)
            .await
            .unwrap();
        let text = format!("{prefix}{BODY}");
        let result = observer
            .observe(&message(1, &text, Some(NOW + 6)), "test_bot", NOW + 6)
            .await
            .unwrap();
        assert_ne!(
            result.as_ref().map(|observed| observed.action),
            Some(Action::Ban),
            "{prefix}"
        );
        assert!(
            result
                .iter()
                .all(|observed| observed.case.reasons.iter().all(|r| r.code != "fp_confirmed_body"))
        );
    }
}

#[tokio::test]
async fn profile_pointers_and_short_marker_free_edits_still_ban() {
    for suffix in [
        "",
        "⬅️⬅️看这",
        "⬅️⬅️本号不私信",
        "⬅️⬅️⬅️本号不私信",
        "⬅️⬅️竹叶进裙，欢迎咨询合作！",
        "笑死",
    ] {
        let text = format!("{BODY}\n{suffix}");
        let db = Db::open(":memory:").await.unwrap();
        seed(&db, 90, BODY, RegistrySignal::AdminConfirmation, false).await;
        let (prepared, registry) = registry(&db, &text).await;
        assert!(prepared.destinations.is_empty());
        let fp = &registry.confirmed_body_fingerprints[0];
        let count = prepared
            .grams
            .iter()
            .filter(|gram| fp.grams.binary_search(gram).is_err())
            .count();
        eprintln!("{suffix:?}: {count} outside grams");
        assert!(count <= 16, "{suffix}: {count}");
        let observer = Moderation::new(db, settings("confirmed", "off"));
        observer
            .observe(&message(1, HARMLESS, None), "test_bot", NOW)
            .await
            .unwrap();
        let ban = observer
            .observe(&message(1, &text, Some(NOW + 6)), "test_bot", NOW + 6)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ban.action, Action::Ban, "{suffix}");
        assert!(ban.case.reasons.iter().any(|r| r.code == "fp_confirmed_body"));
    }
}

#[tokio::test]
async fn a_body_match_refreshes_only_the_body_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("refresh.db");
    let db = Db::open(&path).await.unwrap();
    seed(
        &db,
        90,
        &format!("{BODY} {LONG_URL}"),
        RegistrySignal::AdminConfirmation,
        false,
    )
    .await;
    let analysis = score(&db, BODY).await;
    let body_id = analysis.fp_confirmed_body.unwrap();
    assert!(analysis.fp_hits.is_empty());
    let conn = Connection::open(&path).unwrap();
    let hits =
        || {
            conn.query_one(
        "SELECT f.last_hit_at,b.last_hit_at FROM body_fingerprints b JOIN fingerprints f ON f.id=b.id WHERE b.id=?",
        [body_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    ).unwrap()
        };
    assert_eq!(hits(), (NOW, NOW));
    let observer = Moderation::new(db.clone(), settings("confirmed", "off"));
    observer
        .observe(&message(1, HARMLESS, None), "test_bot", NOW)
        .await
        .unwrap();
    let ban = observer
        .observe(&message(1, BODY, Some(NOW + 6)), "test_bot", NOW + 6)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ban.action, Action::Ban);
    assert_eq!(hits(), (NOW, NOW + 6));
}

async fn make_recent(db: &Db) {
    db.record_join(CHAT, USER, NOW - 2 * 86_400, "join", None, "User")
        .await
        .unwrap();
    for seconds in [1800, 1200, 600] {
        assert!(db.credit_clean_message(CHAT, USER, NOW - seconds).await.unwrap());
    }
}

#[tokio::test]
async fn young_sleepers_ban_below_seven_with_or_without_the_handle_and_run_the_judge() {
    for (handle, delay) in [(false, 6), (true, 60)] {
        let db = Db::open(":memory:").await.unwrap();
        let judge = TestJudge::verdict("openai", 0.05);
        let observer = Moderation::new(db.clone(), settings("confirmed", "shadow")).with_judge(judge.clone());
        let template = BODY.replacen("dedicated", "dedicated @botfather", 1);
        seed(&db, 90, &template, RegistrySignal::AdminConfirmation, false).await;
        let text = if handle { &template } else { BODY };
        observer
            .observe(&message(1, HARMLESS, None), "test_bot", NOW)
            .await
            .unwrap();
        let observed = observer
            .observe(&message(1, text, Some(NOW + delay)), "test_bot", NOW + delay)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.tenure, Tenure::New);
        assert_eq!(
            (observed.action, observed.case.score, observed.enforced),
            (Action::Ban, 6.0, true)
        );
        let id = score(&db, text).await.fp_confirmed_body.unwrap();
        let reason = &observed.case.reasons[0];
        assert_eq!(
            (reason.code.as_str(), reason.points, reason.evidence.as_str()),
            (
                "fp_confirmed_body",
                0.0,
                format!("Fingerprint {id} in edited text").as_str()
            )
        );
        let revision = db.latest_revision(CHAT, 1).await.unwrap().unwrap();
        assert_eq!(revision.excerpt.as_deref(), Some(text));
        assert!(serde_json::from_str::<RevisionSnapshot>(&revision.snapshot).is_ok());
        assert_eq!(judge.seen.lock().unwrap().len(), 1);
        assert!(observed.case.reasons.iter().any(|r| r.code == "judge"));
    }
}

#[tokio::test]
async fn a_body_edit_with_two_clean_credits_gets_review() {
    let db = Db::open(":memory:").await.unwrap();
    seed(&db, 90, BODY, RegistrySignal::AdminConfirmation, false).await;
    for seconds in [1200, 600] {
        assert!(db.credit_clean_message(CHAT, USER, NOW - seconds).await.unwrap());
    }
    let observer = Moderation::new(db.clone(), settings("confirmed", "off"));
    observer
        .observe(&message(1, HARMLESS, None), "test_bot", NOW)
        .await
        .unwrap();
    assert_eq!(db.member_meta(CHAT, USER).await.unwrap().clean_msgs, 2);
    let observed = observer
        .observe(&message(1, BODY, Some(NOW + 6)), "test_bot", NOW + 6)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.action, Action::Review);
}

#[tokio::test]
async fn body_edits_with_the_template_already_present_get_review() {
    // Use an allowlisted link so normal destination scoring does not decide the action.
    for suffix in ["aaaaaaaaaaaaaaaaaaaa", "https://telegram.me/botfather"] {
        let db = Db::open(":memory:").await.unwrap();
        let observer = Moderation::new(db.clone(), settings("confirmed", "off"));
        assert!(
            observer
                .observe(&message(1, BODY, None), "test_bot", NOW)
                .await
                .unwrap()
                .is_none()
        );
        let old = db.latest_revision(CHAT, 1).await.unwrap().unwrap();
        assert!(old.score < 4.0);
        seed(&db, 90, BODY, RegistrySignal::AdminConfirmation, false).await;
        let text = format!("{BODY}\n{suffix}");
        let (prepared, snapshot) = registry(&db, &text).await;
        let fp = &snapshot.confirmed_body_fingerprints[0];
        let added = prepared.dense_len - old.dense_len;
        assert!(added >= 20 && added < (4 * (fp.grams.len() + 2)).div_ceil(5));
        if !suffix.starts_with("https://") {
            assert_eq!(added, 20);
            assert!(
                prepared
                    .grams
                    .iter()
                    .filter(|gram| fp.grams.binary_search(gram).is_err())
                    .count()
                    <= 16
            );
        }
        let observed = observer
            .observe(&message(1, &text, Some(NOW + 6)), "test_bot", NOW + 6)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.action, Action::Review, "{suffix}");
    }
}

#[tokio::test]
async fn body_edit_exclusions_keep_normal_tiers() {
    for kind in [
        "fresh",
        "late",
        "typo",
        "channel",
        "forward",
        "inline",
        "blockquote",
        "expandable_blockquote",
        "prefix",
        "quoted",
    ] {
        let db = Db::open(":memory:").await.unwrap();
        let observer = Moderation::new(db.clone(), settings("confirmed", "off"));
        let mut first = message(
            1,
            if kind == "typo" {
                &BODY[..BODY.len() - 1]
            } else {
                HARMLESS
            },
            None,
        )
        .raw;
        if kind == "channel" {
            first["sender_chat"] = json!({"id": CHAT - 1, "type": "channel"});
        }
        if kind != "fresh" {
            observer
                .observe(&Message::from_raw(first.clone()), "test_bot", NOW)
                .await
                .unwrap();
        }
        seed(&db, 90, BODY, RegistrySignal::AdminConfirmation, false).await;
        if kind == "fresh" {
            let (_, registry) = registry(&db, BODY).await;
            assert_eq!(registry.fingerprints.len(), 1);
            assert_eq!(registry.confirmed_body_fingerprints.len(), 1);
            assert_eq!(
                registry.fingerprints[0].grams,
                registry.confirmed_body_fingerprints[0].grams
            );
        }
        let mut edit = first;
        edit["text"] = json!(BODY);
        let delay = if kind == "late" { 61 } else { 6 };
        if kind != "fresh" {
            edit["edit_date"] = json!(NOW + delay);
        }
        match kind {
            "forward" => edit["forward_origin"] = json!({"type":"hidden_user","sender_user_name":"Unknown","date":NOW}),
            "inline" => {
                edit["via_bot"] = json!({"id": 333, "is_bot":true, "first_name":"Bot", "username":"fixture_bot"})
            }
            "blockquote" | "expandable_blockquote" => {
                edit["entities"] = json!([{"type":kind,"offset":0,"length":BODY.len()}]);
            }
            "prefix" => edit["text"] = json!(format!(">{BODY}")),
            "quoted" => edit["text"] = json!(format!("小心！「{BODY}」")),
            _ => {}
        }
        let result = observer
            .observe(&Message::from_raw(edit), "test_bot", NOW + delay)
            .await
            .unwrap();
        assert_ne!(
            result.as_ref().map(|observed| observed.action),
            Some(Action::Ban),
            "{kind}"
        );
        if matches!(kind, "fresh" | "late") {
            let case = result.unwrap().case;
            assert_eq!((case.action.as_str(), case.score), ("review", 6.0));
        }
    }
}

#[tokio::test]
async fn confirmed_fingerprints_under_thirty_grams_cannot_trigger_the_body_rule() {
    let db = Db::open(":memory:").await.unwrap();
    let observer = Moderation::new(db.clone(), settings("confirmed", "off"));
    let short = "Flexible renewal dates apply";
    seed(&db, 90, short, RegistrySignal::AdminConfirmation, false).await;
    let (_, registry) = registry(&db, short).await;
    assert_eq!(registry.fingerprints.len(), 1);
    assert!(registry.fingerprints[0].confirmed && registry.fingerprints[0].grams.len() < 30);
    assert!(score(&db, short).await.fp_confirmed_body.is_none());
    observer
        .observe(&message(1, "Hi", None), "test_bot", NOW)
        .await
        .unwrap();
    let result = observer
        .observe(&message(1, short, Some(NOW + 6)), "test_bot", NOW + 6)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((result.action, result.case.score), (Action::Review, 6.0));
}

#[tokio::test]
async fn confirmed_destination_and_provisional_body_at_six_still_get_review() {
    let db = Db::open(":memory:").await.unwrap();
    let observer = Moderation::new(db.clone(), settings("confirmed", "off"));
    make_recent(&db).await;
    let handle = "@confirmed_fixture";
    observer
        .observe(&message(1, handle, None), "test_bot", NOW)
        .await
        .unwrap();
    seed(&db, 90, handle, RegistrySignal::AdminConfirmation, true).await;
    seed(
        &db,
        91,
        &format!("{EXTRA} {LONG_URL}"),
        RegistrySignal::Automatic,
        false,
    )
    .await;
    let result = observer
        .observe(
            &message(1, &format!("{EXTRA} {handle}"), Some(NOW + 6)),
            "test_bot",
            NOW + 6,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!((result.action, result.case.score), (Action::Review, 6.0));
    assert!(result.case.reasons.iter().any(|r| r.code == "confirmed_dest"));
}

#[tokio::test]
async fn bare_destination_mentions_do_not_ban_with_an_untraceable_two_line_legacy_ad() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy-mentions.db");
    let db = Db::open(&path).await.unwrap();
    let handle = "confirmed_fixture";
    seed(
        &db,
        90,
        &format!("{BODY}\n@{handle}"),
        RegistrySignal::AdminConfirmation,
        true,
    )
    .await;
    db.close().await.unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DELETE FROM labels WHERE kind IN ('fingerprint','body_fingerprint');
                        DROP TABLE body_fingerprints; DROP TABLE body_gram_index;
                        DROP TABLE body_edit_bans; DROP TABLE body_suspensions;",
    )
    .unwrap();
    let db = Db::open(&path).await.unwrap();
    let (legacy, no_body): (i64, i64) = conn
        .query_one(
            "SELECT (SELECT COUNT(*) FROM fingerprints),(SELECT COUNT(*) FROM body_fingerprints)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(legacy > 0);
    assert_eq!(no_body, 0);
    let observer = Moderation::new(db.clone(), settings("confirmed", "off"));
    for (id, text) in [
        "@confirmed_fixture",
        "confirmed_fixture",
        "＠confirmed_fixture",
        "https://t[.]me/confirmed_fixture",
    ]
    .into_iter()
    .enumerate()
    {
        assert!(score(&db, text).await.fp_confirmed_body.is_none(), "{text}");
        let result = observer
            .observe(&message(100 + id as i64, text, None), "test_bot", NOW)
            .await
            .unwrap();
        assert_ne!(result.map(|observed| observed.action), Some(Action::Ban), "{text}");
    }
}

#[tokio::test]
async fn body_only_ban_below_four_is_flagged_but_automatic_learning_cannot_propagate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("body-only.db");
    let db = Db::open(&path).await.unwrap();
    let conn = Connection::open(&path).unwrap();
    let original = seed(
        &db,
        90,
        &format!("{BODY} {LONG_URL}"),
        RegistrySignal::AdminConfirmation,
        false,
    )
    .await;
    let observer = Moderation::new(db.clone(), settings("confirmed", "off"));
    observer
        .observe(&message(1, HARMLESS, None), "test_bot", NOW)
        .await
        .unwrap();
    let expanded = format!("{BODY}\nadditional note");
    let ban = observer
        .observe(&message(1, &expanded, Some(NOW + 6)), "test_bot", NOW + 6)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((ban.action, ban.case.score), (Action::Ban, 1.0));
    assert!(ban.case.reasons.iter().any(|r| r.code == "fp_confirmed_body"));
    let revision = db.latest_revision(CHAT, 1).await.unwrap().unwrap();
    assert!(revision.excerpt.is_some());
    assert!(serde_json::from_str::<RevisionSnapshot>(&revision.snapshot).is_ok());
    observer.learn_automatic_ban(&ban.case, NOW + 6).await.unwrap();
    let (expanded_body, reg) = registry(&db, &expanded).await;
    let (status, admin_actor): (String, bool) = conn
        .query_one(
            "SELECT fp.state,l.admin_actor FROM body_fingerprints fp JOIN labels l
             ON l.kind='body_fingerprint' AND l.ref_id=fp.id WHERE fp.grams=? AND l.case_id=?",
            rusqlite::params![
                expanded_body
                    .grams
                    .iter()
                    .flat_map(|g| g.to_le_bytes())
                    .collect::<Vec<_>>(),
                ban.case.id
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "provisional");
    assert!(!admin_actor);
    assert!(
        reg.confirmed_body_fingerprints
            .iter()
            .all(|fp| fp.grams != expanded_body.grams)
    );
    db.retract_case_labels(original, NOW + 6).await.unwrap();
    assert!(score(&db, &expanded).await.fp_confirmed_body.is_none());
    observer
        .observe(&message(2, HARMLESS, None), "test_bot", NOW)
        .await
        .unwrap();
    let result = observer
        .observe(&message(2, &expanded, Some(NOW + 6)), "test_bot", NOW + 6)
        .await
        .unwrap();
    assert_ne!(result.map(|o| o.action), Some(Action::Ban));
}

#[tokio::test]
async fn nonfiring_body_matches_store_the_same_revision_and_leave_it_clean() {
    for tenured in [false, true] {
        let mut revisions = Vec::new();
        for has_body in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("scope.db");
            let db = Db::open(&path).await.unwrap();
            if has_body {
                seed(
                    &db,
                    90,
                    &format!("{BODY} {LONG_URL}"),
                    RegistrySignal::AdminConfirmation,
                    false,
                )
                .await;
                assert!(score(&db, BODY).await.fp_confirmed_body.is_some());
            }
            let observer = Moderation::new(db.clone(), settings("confirmed", "off"));
            let edit_date = if tenured {
                db.record_join(CHAT, USER, NOW - 9 * 86_400, "join", None, "User")
                    .await
                    .unwrap();
                observer
                    .observe(&message(1, HARMLESS, None), "test_bot", NOW)
                    .await
                    .unwrap();
                Some(NOW + 6)
            } else {
                None
            };
            assert!(
                observer
                    .observe(&message(1, BODY, edit_date), "test_bot", NOW + 6)
                    .await
                    .unwrap()
                    .is_none()
            );
            let revision = db.latest_revision(CHAT, 1).await.unwrap().unwrap();
            assert!(revision.excerpt.is_none() && revision.reasons.is_empty());
            let snapshot: serde_json::Value = serde_json::from_str(&revision.snapshot).unwrap();
            assert!(snapshot.get("categories").is_some() && snapshot.get("variants").is_none());
            revisions.push(revision);
        }
        assert_eq!(revisions[0], revisions[1]);
    }
}

#[derive(Deserialize)]
struct Sample {
    id: String,
    label: String,
    text: String,
}

#[tokio::test]
async fn ham_and_gray_corpus_remain_ban_free_as_sleeper_edits() {
    let db = Db::open(":memory:").await.unwrap();
    let observer = Moderation::new(db.clone(), settings("confirmed", "off"));
    let corpus = include_str!("../fixtures/spam_corpus.jsonl");
    let samples: Vec<Sample> = corpus.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    for (index, sample) in samples.iter().enumerate().filter(|(_, sample)| sample.label == "spam") {
        seed(
            &db,
            1000 + index as i64,
            &sample.text,
            RegistrySignal::AdminConfirmation,
            true,
        )
        .await;
    }
    let mut tested = 0;
    let mut body_matches = Vec::new();
    let mut bans = Vec::new();
    for (index, sample) in samples
        .iter()
        .enumerate()
        .filter(|(_, sample)| matches!(sample.label.as_str(), "ham" | "gray"))
    {
        tested += 1;
        let id = 2000 + index as i64;
        let mut first = message(id, HARMLESS, None).raw;
        first["from"]["id"] = json!(10_000 + id);
        observer
            .observe(&Message::from_raw(first.clone()), "test_bot", NOW)
            .await
            .unwrap();
        let mut edit = first;
        edit["text"] = json!(sample.text);
        edit["edit_date"] = json!(NOW + 6);
        if score(&db, &sample.text).await.fp_confirmed_body.is_some() {
            body_matches.push(&sample.id);
        }
        let result = observer
            .observe(&Message::from_raw(edit), "test_bot", NOW + 6)
            .await
            .unwrap();
        if let Some(observed) = result.filter(|observed| observed.action == Action::Ban) {
            bans.push((&sample.id, observed.case.reasons));
        }
    }
    eprintln!(
        "ham/gray sleeper edits: {tested}, confirmed body matches: {} {body_matches:?}, bans: {}",
        body_matches.len(),
        bans.len()
    );
    assert_eq!(tested, 168);
    assert!(bans.is_empty(), "{bans:?}");
}

#[tokio::test]
async fn body_template_holdout_does_not_match() {
    let db = Db::open(":memory:").await.unwrap();
    let templates = [
        BODY,
        EXTRA,
        "Weekend catering includes rosemary bread, grilled zucchini and chilled lemon sorbet",
        "Independent watchmakers calibrate antique chronometers using handheld timing instruments",
    ];
    for (index, template) in templates[..3].iter().enumerate() {
        seed(
            &db,
            90 + index as i64,
            template,
            RegistrySignal::AdminConfirmation,
            false,
        )
        .await;
        assert!(score(&db, template).await.fp_confirmed_body.is_some());
    }
    assert!(score(&db, templates[3]).await.fp_confirmed_body.is_none());
}
