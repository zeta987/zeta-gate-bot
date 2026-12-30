use super::*;
use crate::db::PermissionActionResult;
use crate::feedback::Label;

const CHAT: i64 = -100111;
const USER: i64 = 42;
const BAN: JoinRuleBan = JoinRuleBan {
    chat: CHAT,
    user: USER,
    rule_id: 1,
    banned_at: 102,
};

async fn pending() -> Db {
    let db = Db::open(":memory:").await.unwrap();
    db.call(|conn| {
        conn.execute_batch(
            "INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
                 VALUES(1,'bio_destination+premium',8000000000,'moderator_removal','active',1,1,1,'{}');
             INSERT INTO members(chat_id,user_id,joined_at,source,updated_at) VALUES(-100111,42,100,'join',100);
             INSERT INTO member_joins VALUES(-100111,42,100);
             INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,updated_at,expires_at,join_is_premium)
                 VALUES(-100111,42,2,100,100,0,100,900,1);
             INSERT INTO join_rule_pending_bans(chat_id,user_id,rule_id,requested_at,observed_at,siblings,
                 retry_at,gate_restore,join_event_at,join_update_id)
                 VALUES(-100111,42,1,102,100,'[]',-1,'null',100,10);",
        )
    }).await.unwrap();
    db
}

async fn queue(db: &Db, stamp: Option<i64>) -> PermissionAction {
    db.finish_join_rule_unban(CHAT, USER, 105, "fixture", true, stamp.map(|id| (BAN, id)))
        .await
        .unwrap();
    let mut actions = db.due_permission_actions(105).await.unwrap();
    assert_eq!(actions.len(), 1);
    actions.pop().unwrap()
}

#[tokio::test]
async fn only_the_bound_successful_restore_is_an_effective_release_even_after_reversal() {
    let db = pending().await;
    let action = queue(&db, Some(10)).await;
    db.capture_join_rule_event(
        CHAT,
        USER,
        105,
        crate::learner_features::Event::Reverse { min_age: 0 },
        0,
    )
    .await
    .unwrap();
    db.learner_relabel_kicks(CHAT, USER, 105).await.unwrap();
    db.confirm_review_restore(&action, 105).await.unwrap();
    assert!(db.feedback_samples(CHAT, 105).await.unwrap().is_empty());
    let other = db
        .enqueue_permission_action(CHAT, USER, "join_rule_restore", "null", 105)
        .await
        .unwrap();
    let unrelated = db.pending_permission_action(other, 105).await.unwrap().unwrap();
    assert!(
        db.finish_permission_action(other, 0, PermissionActionResult::Succeeded)
            .await
            .unwrap()
    );
    db.confirm_review_restore(&unrelated, 106).await.unwrap();
    assert!(receipts(&db).await.is_empty());
    assert!(
        db.finish_permission_action(action.id, 0, PermissionActionResult::Succeeded)
            .await
            .unwrap()
    );
    db.confirm_review_restore(&action, 107).await.unwrap();
    db.confirm_review_restore(&action, 108).await.unwrap();
    assert_eq!(receipts(&db).await, [(2, 107, false)]);
    let samples = db.feedback_samples(CHAT, 108).await.unwrap();
    assert_eq!(samples.len(), 1);
    assert_eq!(
        (samples[0].user, samples[0].at, samples[0].label),
        (USER, 107, Label::Released)
    );
    assert!(db.feedback_samples(-100222, 108).await.unwrap().is_empty());
    db.record_leave(CHAT, USER).await.unwrap();
    assert!(db.feedback_samples(CHAT, 109).await.unwrap().is_empty());
}

#[tokio::test]
async fn stale_cancelled_unattributed_and_superseded_restores_do_not_count() {
    use PermissionActionResult::{Cancelled, Failed, Succeeded};
    for (stamp, result, rejoined) in [
        (None, Succeeded, false),
        (Some(9), Succeeded, false),
        (Some(10), Failed, false),
        (Some(10), Cancelled, false),
        (Some(10), Succeeded, true),
    ] {
        let db = pending().await;
        let action = queue(&db, stamp).await;
        if rejoined {
            db.record_join(CHAT, USER, 106, "join", None, "alice").await.unwrap();
        }
        assert!(db.finish_permission_action(action.id, 0, result).await.unwrap());
        db.confirm_review_restore(&action, 107).await.unwrap();
        assert!(receipts(&db).await.is_empty());
        db.call(|conn| {
            crate::db::join_rules::prune(conn, 108)?;
            assert_eq!(
                conn.query_row("SELECT count(*) FROM learner_feedback_restores", [], |r| r
                    .get::<_, i64>(0))?,
                0
            );
            Ok(())
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn optional_restore_storage_failure_does_not_cancel_permission_work() {
    for table in ["learner_feedback_restores", "learner_feedback_receipts"] {
        let db = pending().await;
        db.call(move |conn| {
            conn.execute_batch(&format!(
                "CREATE TRIGGER reject_optional BEFORE INSERT ON {table}
             BEGIN SELECT RAISE(ROLLBACK,'fixture feedback unavailable'); END;"
            ))
        })
        .await
        .unwrap();
        let action = queue(&db, Some(10)).await;
        assert!(db.pending_review(CHAT, USER).await.unwrap().is_none());
        assert!(
            db.finish_permission_action(action.id, 0, PermissionActionResult::Succeeded)
                .await
                .unwrap()
        );
        let result = db.confirm_review_restore(&action, 106).await;
        assert_eq!(result.is_err(), table == "learner_feedback_receipts");
        assert!(receipts(&db).await.is_empty());
        assert_release_protected(&db).await;
        db.call(move |conn| {
            assert!(conn.query_row(
                "SELECT status='succeeded' FROM permission_actions WHERE id=?1",
                [action.id],
                |r| r.get::<_, bool>(0)
            )?);
            Ok(())
        })
        .await
        .unwrap();
    }
}

// The unban, suspension and original exemption belong to the gate settlement,
// even when no optional learning receipt could be stored.
async fn assert_release_protected(db: &Db) {
    assert!(db.join_rule_exempt(CHAT, USER, 106).await.unwrap());
    assert!(db.feedback_protected(CHAT, USER, 106).await.unwrap());
    assert!(db.ban_record(CHAT, USER).await.unwrap().is_none());
    assert!(db.pending_review(CHAT, USER).await.unwrap().is_none());
    assert_eq!(db.join_rule_page(0, 1).await.unwrap()[0].state, "suspended");
    assert!(db.feedback_samples(CHAT, 106).await.unwrap().is_empty());
}

async fn receipts(db: &Db) -> Vec<(i64, i64, bool)> {
    db.call(|conn| {
        conn.prepare("SELECT episode,at,removed FROM learner_feedback_receipts WHERE chat_id=?1 AND user_id=?2")?
            .query_map([CHAT, USER], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn manual_ban_is_bound_once_without_creating_a_rule_hit() {
    let db = pending().await;
    db.record_review_ban(BAN, 7, 105, Some(10)).await.unwrap();
    assert_eq!(receipts(&db).await, [(2, 105, true)]);
    assert!(db.pending_review(CHAT, USER).await.unwrap().is_none());
    db.call(|conn| {
        assert!(conn.query_row(
            "SELECT by_id=7 AND banned_at=105 AND join_rule_id IS NULL
                AND NOT EXISTS (SELECT 1 FROM join_rule_hits)
                AND NOT EXISTS (SELECT 1 FROM join_rule_raid_counts)
                AND NOT EXISTS (SELECT 1 FROM learner_member_features WHERE outcome<>'none' OR verified)
             FROM bans WHERE chat_id=?1 AND user_id=?2",
            [CHAT, USER],
            |r| r.get::<_, bool>(0),
        )?);
        assert!(Receipt::pending(conn, BAN, 106, Source::CardBan(10)).is_none());
        conn.execute("DELETE FROM learner_member_features WHERE episode=2", [])?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(receipts(&db).await.is_empty());
}

#[tokio::test]
async fn native_release_needs_a_newer_verified_update_and_is_not_a_pass() {
    for (update, accepted) in [(None, false), (Some(9), false), (Some(10), false), (Some(11), true)] {
        let db = pending().await;
        db.disown_pending_gate_mute(CHAT, USER, 105).await.unwrap();
        let changed = db
            .release_pending_gate_mute(CHAT, USER, 105, "fixture", update)
            .await
            .unwrap();
        assert_eq!(changed, Some(vec![1]));
        assert_eq!(
            receipts(&db).await,
            if accepted { vec![(2, 105, false)] } else { vec![] }
        );
        assert!(
            db.release_pending_gate_mute(CHAT, USER, 106, "fixture", Some(12))
                .await
                .unwrap()
                .is_none()
        );
        db.call(|conn| {
            assert!(
                !conn.query_row("SELECT verified FROM learner_member_features", [], |r| r
                    .get::<_, bool>(0))?
            );
            Ok(())
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn missing_ambiguous_or_superseded_evidence_never_supplies_a_label() {
    for change in [
        "UPDATE join_rule_pending_bans SET join_event_at=NULL",
        "UPDATE join_rule_pending_bans SET join_update_id=11",
        "UPDATE members SET source='left'",
        "INSERT INTO member_joins VALUES(-100111,42,104)",
        "UPDATE learner_member_features SET is_admin=1",
        "UPDATE learner_member_features SET expires_at=105",
        "UPDATE learner_member_features SET direct_gate_at=99",
        "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,is_admin,updated_at,expires_at)
            VALUES(-100111,42,3,100,0,100,900)",
    ] {
        let db = pending().await;
        db.call(move |conn| conn.execute_batch(change)).await.unwrap();
        db.record_review_ban(BAN, 7, 105, Some(10)).await.unwrap();
        assert!(receipts(&db).await.is_empty(), "{change}");
    }
    for (actor, update) in [(7, None), (USER, Some(10)), (1_087_968_824, Some(10))] {
        let db = pending().await;
        db.record_review_ban(BAN, actor, 105, update).await.unwrap();
        assert!(receipts(&db).await.is_empty());
    }
}

#[tokio::test]
async fn feedback_insert_failure_never_rolls_back_settlement_or_creates_a_phantom_receipt() {
    for ban in [false, true] {
        let db = pending().await;
        db.call(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_receipt BEFORE INSERT ON learner_feedback_receipts
                 BEGIN SELECT RAISE(ROLLBACK,'fixture receipt unavailable'); END;",
            )
        })
        .await
        .unwrap();
        if ban {
            db.record_review_ban(BAN, 7, 105, Some(10)).await.unwrap();
            assert!(db.ban_record(CHAT, USER).await.unwrap().is_some());
        } else {
            assert_eq!(
                db.release_pending_gate_mute(CHAT, USER, 105, "fixture", Some(11))
                    .await
                    .unwrap(),
                Some(vec![1])
            );
            assert_release_protected(&db).await;
        }
        assert!(db.pending_review(CHAT, USER).await.unwrap().is_none());
        assert!(receipts(&db).await.is_empty());
    }
    let db = pending().await;
    db.call(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER reject_ban BEFORE INSERT ON bans BEGIN SELECT RAISE(ABORT,'fixture ban unavailable'); END;",
        )
    })
    .await
    .unwrap();
    assert!(db.record_review_ban(BAN, 7, 105, Some(10)).await.is_err());
    assert!(db.pending_review(CHAT, USER).await.unwrap().is_some());
    assert!(receipts(&db).await.is_empty());
}
