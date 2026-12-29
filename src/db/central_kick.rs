//! Durable command replay protection and exclusive claims for central moderation.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::moderation::Case;
use super::sweep_state::{MAX_SWEEP_CANDIDATES, SweepCallback, SweepTargetResult, target_generation_is_current};
use super::{Db, DbError};

const RETENTION: i64 = 30 * 86_400;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS central_kick_commands (
    admin_chat_id INTEGER NOT NULL,
    command_message_id INTEGER NOT NULL,
    claimed_at INTEGER NOT NULL,
    PRIMARY KEY(admin_chat_id,command_message_id)
);
CREATE INDEX IF NOT EXISTS central_kick_age ON central_kick_commands(claimed_at);
CREATE TABLE IF NOT EXISTS central_kick_pending (
    sweep_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    version INTEGER NOT NULL,
    admin_chat_id INTEGER NOT NULL,
    command_message_id INTEGER NOT NULL,
    PRIMARY KEY(sweep_id,user_id),
    FOREIGN KEY(sweep_id,user_id) REFERENCES member_sweep_entries(sweep_id,user_id) ON DELETE CASCADE,
    FOREIGN KEY(admin_chat_id,command_message_id)
        REFERENCES central_kick_commands(admin_chat_id,command_message_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS central_kick_pending_command ON central_kick_pending(admin_chat_id,command_message_id);
CREATE INDEX IF NOT EXISTS cases_bound_card ON cases(card_chat_id,card_message_id) WHERE card_message_id IS NOT NULL;
";

pub(super) fn prune(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    let cutoff = now.saturating_sub(RETENTION);
    // A worker may have stopped after its last reservation. Leave its result
    // uncertain, and do not leave a permanently open card with no actions.
    conn.execute(
        "UPDATE member_sweeps SET state='ban',expires_at=?1,version=version+1
         WHERE state='open' AND id IN (
             SELECT p.sweep_id FROM central_kick_pending p
             JOIN central_kick_commands c USING(admin_chat_id,command_message_id)
             GROUP BY p.sweep_id HAVING max(c.claimed_at)<=?2
         ) AND NOT EXISTS(SELECT 1 FROM member_sweep_entries WHERE sweep_id=member_sweeps.id AND attempted=0 AND result IS NULL)",
        [now, cutoff],
    )?;
    conn.execute("DELETE FROM central_kick_commands WHERE claimed_at<=?", [cutoff])?;
    Ok(())
}

fn claim_command(conn: &Connection, admin: i64, command: i64, now: i64) -> rusqlite::Result<bool> {
    if admin == 0 || command <= 0 || now <= 0 {
        return Ok(false);
    }
    Ok(conn.execute(
        "INSERT INTO central_kick_commands(admin_chat_id,command_message_id,claimed_at) VALUES(?,?,?)
         ON CONFLICT DO NOTHING",
        [admin, command, now],
    )? == 1)
}

impl Db {
    /// The handler validates command age and live authority before reserving the command.
    pub(crate) async fn claim_central_kick(&self, admin: i64, command: i64, now: i64) -> Result<bool, DbError> {
        self.call(move |conn| claim_command(conn, admin, command, now)).await
    }

    pub(crate) async fn case_by_card(&self, admin: i64, message: i64) -> Result<Option<Case>, DbError> {
        if admin == 0 || message <= 0 {
            return Ok(None);
        }
        self.call(move |conn| {
            conn.query_row(
                "SELECT * FROM cases WHERE id=(
                     SELECT max(id) FROM cases WHERE card_chat_id=? AND card_message_id=? HAVING count(*)=1
                 )",
                [admin, message],
                Case::from_row,
            )
            .optional()
        })
        .await
    }

    /// Compete with ordinary moderation callbacks using the same processing state.
    pub(crate) async fn claim_review_card(&self, case: &Case, actor: i64, now: i64) -> Result<bool, DbError> {
        let (Some(admin), Some(message)) = (case.card_chat_id, case.card_message_id) else {
            return Ok(false);
        };
        if admin == 0
            || admin == case.chat_id
            || message <= 0
            || case.chat_id >= 0
            || case.user_id <= 0
            || actor <= 0
            || actor == case.user_id
            || now < case.created_at
            || !matches!(case.state.as_str(), "open" | "muted")
        {
            return Ok(false);
        }
        let case = case.clone();
        self.call(move |conn| {
            Ok(conn.execute(
                "UPDATE cases SET state='processing',decided_by=?1,decided_at=?2
                 WHERE id=?3 AND chat_id=?4 AND user_id=?5 AND message_id=?6 AND revision=?7
                   AND card_chat_id=?8 AND card_message_id=?9 AND state=?10 AND action=?11 AND created_at=?12
                   AND NOT EXISTS(SELECT 1 FROM cases WHERE card_chat_id=?8 AND card_message_id=?9 AND id<>?3)
                   AND NOT EXISTS(SELECT 1 FROM member_joins WHERE chat_id=?4 AND user_id=?5 AND joined_at>?12)
                   AND NOT EXISTS(SELECT 1 FROM case_revisions WHERE case_id=?3 AND superseded=1)
                   AND NOT EXISTS(SELECT 1 FROM revisions WHERE chat_id=?4 AND message_id=?6 AND revision>?7)",
                params![
                    actor,
                    now,
                    case.id,
                    case.chat_id,
                    case.user_id,
                    case.message_id,
                    case.revision,
                    admin,
                    message,
                    case.state,
                    case.action,
                    case.created_at
                ],
            )? == 1)
        })
        .await
    }

    /// The caller holds the member lock. A waiting button can have reserved this
    /// membership, but cannot start a second action after this confirmed ban.
    pub(crate) async fn resolve_kicked_sweeps(
        &self,
        admin: i64,
        source: i64,
        user: i64,
        now: i64,
    ) -> Result<Vec<(i64, i64)>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let cards = tx
                .prepare(
                    "SELECT s.id,s.actor_id FROM member_sweeps s JOIN member_sweep_entries e ON e.sweep_id=s.id
                 WHERE s.card_chat_id=? AND s.source_chat_id=? AND s.card_message_id IS NOT NULL
                   AND s.created_at<=? AND e.user_id=? AND e.result IS NULL
                   AND ((s.state='open' AND s.expires_at>? AND e.attempted=0)
                     OR (e.attempted=1 AND e.selected=0 AND e.action IS NOT NULL))",
                )?
                .query_map(params![admin, source, now, user, now], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<rusqlite::Result<Vec<(i64, i64)>>>()?;
            let mut changed = Vec::new();
            for (id, actor) in cards {
                if !target_generation_is_current(&tx, id, user)? {
                    continue;
                }
                tx.execute(
                    "UPDATE member_sweep_entries SET attempted=1,selected=0,result='succeeded',action='ban',username=NULL
                     WHERE sweep_id=? AND user_id=?",
                    [id, user],
                )?;
                advance_after_ban(&tx, id, now)?;
                changed.push((id, actor));
            }
            tx.commit()?;
            Ok(changed)
        })
        .await
    }

    /// Either all requested members are reserved or none are. Persist uncertainty
    /// before Telegram so that cancellation, restart and stale buttons cannot repeat an action.
    pub(crate) async fn claim_central_sweep(
        &self,
        callback: SweepCallback,
        command: i64,
        source: i64,
        users: &[i64],
        now: i64,
    ) -> Result<bool, DbError> {
        if source >= 0
            || source == callback.card_chat_id
            || callback.actor_id <= 0
            || callback.card_message_id <= 0
            || callback.version < 0
            || !(1..=MAX_SWEEP_CANDIDATES).contains(&users.len())
            || users
                .iter()
                .enumerate()
                .any(|(i, &u)| u <= 0 || u == callback.actor_id || users[..i].contains(&u))
        {
            return Ok(false);
        }
        let users = users.to_vec();
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let SweepCallback { id, actor_id, card_chat_id, card_message_id, version } = callback;
            if !claim_command(&tx, card_chat_id, command, now)? {
                return Ok(false);
            }
            if !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM member_sweeps WHERE id=?1 AND source_chat_id=?2 AND actor_id=?3
                   AND card_chat_id=?4 AND card_message_id=?5 AND version=?6 AND state='open'
                   AND created_at<=?7 AND expires_at>?7)",
                params![id,source,actor_id,card_chat_id,card_message_id,version,now], |r| r.get::<_,bool>(0),
            )? {
                tx.commit()?;
                return Ok(false);
            }
            for &user in &users {
                if !target_generation_is_current(&tx,id,user)? || !tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM member_sweep_entries WHERE sweep_id=? AND user_id=? AND attempted=0 AND result IS NULL)",
                    [id,user], |r| r.get::<_,bool>(0),
                )? {
                    tx.commit()?;
                    return Ok(false);
                }
            }
            for user in users {
                tx.execute(
                    "INSERT INTO central_kick_pending(sweep_id,user_id,version,admin_chat_id,command_message_id)
                     VALUES(?,?,?,?,?)", [id,user,version,card_chat_id,command],
                )?;
                tx.execute(
                    "UPDATE member_sweep_entries SET attempted=1,selected=0,result='uncertain',action='ban',username=NULL
                     WHERE sweep_id=? AND user_id=?", [id,user],
                )?;
            }
            tx.execute("UPDATE member_sweeps SET version=version+1 WHERE id=?", [id])?;
            tx.commit()?;
            Ok(true)
        }).await
    }

    /// Use the original callback version, even when another decision has since
    /// changed the card. Removing the pending binding makes uncertainty final too.
    pub(crate) async fn finish_central_sweep(
        &self,
        callback: SweepCallback,
        command: i64,
        user: i64,
        result: SweepTargetResult,
        now: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let SweepCallback { id, actor_id, card_chat_id, card_message_id, version } = callback;
            if tx.execute(
                "DELETE FROM central_kick_pending WHERE sweep_id=?1 AND user_id=?2 AND version=?3
                 AND admin_chat_id=?4 AND command_message_id=?5 AND EXISTS(
                     SELECT 1 FROM member_sweeps WHERE id=?1 AND actor_id=?6 AND card_chat_id=?4 AND card_message_id=?7)",
                params![id,user,version,card_chat_id,command,actor_id,card_message_id],
            )? != 1 || tx.execute(
                "UPDATE member_sweep_entries SET result=? WHERE sweep_id=? AND user_id=?
                 AND attempted=1 AND selected=0 AND result='uncertain'",
                params![result.key(),id,user],
            )? != 1 {
                return Ok(false);
            }
            advance_after_ban(&tx,id,now)?;
            tx.commit()?;
            Ok(true)
        }).await
    }
}

// Never revive or extend an already closed card.
fn advance_after_ban(tx: &Connection, id: i64, now: i64) -> rusqlite::Result<()> {
    let closed = tx.execute(
                "UPDATE member_sweeps SET state='ban',expires_at=?2,version=version+1
                 WHERE id=?1 AND state='open'
                   AND NOT EXISTS(SELECT 1 FROM member_sweep_entries WHERE sweep_id=?1 AND attempted=0 AND result IS NULL)
                   AND NOT EXISTS(SELECT 1 FROM central_kick_pending WHERE sweep_id=?1)",
                [id,now],
            )?;
    if closed == 1 {
        tx.execute("UPDATE member_sweep_entries SET username=NULL WHERE sweep_id=?", [id])?;
    } else {
        tx.execute("UPDATE member_sweeps SET version=version+1 WHERE id=?", [id])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sweep_state::{NewSweep, SweepAction, SweepBatch, SweepCandidate, SweepSelection, SweepState};

    const SOURCE: i64 = -100111;
    const ADMIN: i64 = -100999;
    const ACTOR: i64 = 7;
    const NOW: i64 = 1_800_000_000;
    const CARD: i64 = 12;

    async fn sweep(db: &Db) -> SweepCallback {
        let mut candidates = Vec::new();
        for user in [42, 43, 44] {
            db.record_join(SOURCE, user, NOW, "join", None, "alice").await.unwrap();
            candidates.push(SweepCandidate {
                user_id: user,
                name: "alice".into(),
                username: Some("example_user".into()),
                joined_at: Some(NOW),
                generation: 0,
                score: 30,
                reasons: 1,
                avatar_hint: None,
                nomination: None,
            });
        }
        let batch = db
            .create_sweep(NewSweep {
                source_chat_id: SOURCE,
                actor_id: ACTOR,
                card_chat_id: ADMIN,
                now: NOW,
                candidates,
                nomination_snapshot: None,
            })
            .await
            .unwrap();
        assert!(db.anchor_sweep(batch.id, ADMIN, CARD, NOW).await.unwrap());
        SweepCallback {
            id: batch.id,
            actor_id: ACTOR,
            card_chat_id: ADMIN,
            card_message_id: CARD,
            version: batch.version,
        }
    }

    async fn status(db: &Db, card: SweepCallback) -> SweepBatch {
        db.sweep_status(card.id, ACTOR, ADMIN).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn confirmed_ban_supersedes_a_waiting_button_but_never_an_owned_reply() {
        let db = Db::open(":memory:").await.unwrap();
        let card = sweep(&db).await;
        assert!(db.claim_central_sweep(card, 10, SOURCE, &[42], NOW).await.unwrap());
        let current = SweepCallback {
            version: status(&db, card).await.version,
            ..card
        };
        let selected = db
            .select_sweep(current, SweepSelection::All, NOW)
            .await
            .unwrap()
            .unwrap();
        let selected = SweepCallback {
            version: selected.version,
            ..card
        };
        assert!(
            db.claim_sweep(selected, SweepAction::Kick, NOW)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db.resolve_kicked_sweeps(ADMIN, SOURCE, 42, NOW)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            db.resolve_kicked_sweeps(ADMIN, -100222, 43, NOW)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            db.resolve_kicked_sweeps(ADMIN, SOURCE, 43, NOW).await.unwrap(),
            [(card.id, ACTOR)]
        );
        assert!(
            !db.record_sweep_result(card.id, 43, SweepTargetResult::Skipped, SweepAction::Kick, NOW)
                .await
                .unwrap()
        );
        let result = status(&db, card).await;
        assert_eq!(result.entries[0].result, Some(SweepTargetResult::Uncertain));
        assert_eq!(result.entries[1].result, Some(SweepTargetResult::Succeeded));
        assert_eq!(result.entries[1].action, Some(SweepAction::Ban));
        assert_eq!(result.entries[2].result, None);
    }

    async fn review(db: &Db) -> Case {
        let mut case = Case {
            id: 0,
            chat_id: SOURCE,
            user_id: 42,
            message_id: 22,
            revision: 1,
            score: 4.0,
            reasons: vec![],
            action: "review".into(),
            state: "open".into(),
            card_chat_id: Some(ADMIN),
            card_message_id: Some(CARD),
            created_at: NOW,
            decided_by: None,
            decided_at: None,
        };
        case.id = db.create_case(&case).await.unwrap();
        case
    }

    #[tokio::test]
    async fn binding_revision_and_later_rejoin_are_checked_at_the_case_claim() {
        let db = Db::open(":memory:").await.unwrap();
        let case = review(&db).await;
        assert_eq!(db.case_by_card(ADMIN, CARD).await.unwrap(), Some(case.clone()));
        assert!(db.case_by_card(SOURCE, CARD).await.unwrap().is_none());
        for stale in [
            Case {
                card_message_id: Some(CARD + 1),
                ..case.clone()
            },
            Case {
                chat_id: -100222,
                ..case.clone()
            },
            Case {
                user_id: 43,
                ..case.clone()
            },
            Case {
                revision: 2,
                ..case.clone()
            },
            Case {
                state: "muted".into(),
                ..case.clone()
            },
        ] {
            assert!(!db.claim_review_card(&stale, ACTOR, NOW).await.unwrap());
        }
        db.record_join(SOURCE, 42, NOW + 1, "join", None, "alice")
            .await
            .unwrap();
        assert!(!db.claim_review_card(&case, ACTOR, NOW + 2).await.unwrap());
        assert_eq!(db.get_case(case.id).await.unwrap(), Some(case));
    }

    #[tokio::test]
    async fn ambiguous_cards_and_competing_moderation_callbacks_fail_closed() {
        let db = Db::open(":memory:").await.unwrap();
        let case = review(&db).await;
        let second = review(&db).await;
        assert!(db.case_by_card(ADMIN, CARD).await.unwrap().is_none());
        assert!(!db.claim_review_card(&case, ACTOR, NOW).await.unwrap());
        db.set_case_card(second.id, ADMIN, CARD + 1).await.unwrap();
        let (direct, button) = tokio::join!(
            db.claim_review_card(&case, ACTOR, NOW),
            db.claim_case(case.id, "open", "processing", 8, NOW),
        );
        assert_ne!(direct.unwrap(), button.unwrap());
        assert!(!db.claim_review_card(&case, ACTOR, NOW).await.unwrap());
    }

    #[tokio::test]
    async fn invalid_card_or_member_prevents_every_target_from_being_reserved() {
        let db = Db::open(":memory:").await.unwrap();
        let card = sweep(&db).await;
        let initial = status(&db, card).await;
        for (i, invalid) in [
            SweepCallback { actor_id: 8, ..card },
            SweepCallback {
                card_chat_id: -100222,
                ..card
            },
            SweepCallback {
                card_message_id: CARD + 1,
                ..card
            },
            SweepCallback {
                id: card.id + 1,
                ..card
            },
            SweepCallback {
                version: card.version + 1,
                ..card
            },
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                !db.claim_central_sweep(invalid, 100 + i as i64, SOURCE, &[42], NOW)
                    .await
                    .unwrap()
            );
        }
        assert!(!db.claim_central_sweep(card, 110, -100222, &[42], NOW).await.unwrap());
        assert!(!db.claim_central_sweep(card, 111, SOURCE, &[42], NOW - 1).await.unwrap());
        assert!(!db.claim_central_sweep(card, 112, SOURCE, &[42, 42], NOW).await.unwrap());
        assert!(!db.claim_central_sweep(card, 113, SOURCE, &[42, 99], NOW).await.unwrap());
        assert_eq!(status(&db, card).await, initial);
        db.record_leave(SOURCE, 43).await.unwrap();
        db.record_join(SOURCE, 43, NOW, "join", None, "alice").await.unwrap();
        let after = status(&db, card).await;
        let updated = SweepCallback {
            version: after.version,
            ..card
        };
        assert!(
            !db.claim_central_sweep(updated, 114, SOURCE, &[42, 43], NOW)
                .await
                .unwrap()
        );
        assert_eq!(status(&db, card).await, after);
        db.call(|conn| {
            conn.execute("UPDATE member_sweeps SET expires_at=?", [NOW])?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(!db.claim_central_sweep(updated, 115, SOURCE, &[42], NOW).await.unwrap());
    }

    #[tokio::test]
    async fn partial_claims_exclude_buttons_and_complete_each_member_exactly_once() {
        let db = Db::open(":memory:").await.unwrap();
        let mut card = sweep(&db).await;
        card.version = db
            .select_sweep(card, SweepSelection::All, NOW)
            .await
            .unwrap()
            .unwrap()
            .version;
        assert!(db.claim_central_sweep(card, 100, SOURCE, &[43, 42], NOW).await.unwrap());
        assert!(db.claim_sweep(card, SweepAction::Ban, NOW).await.unwrap().is_none());
        assert!(!db.claim_central_kick(ADMIN, 100, NOW).await.unwrap());
        let pending = status(&db, card).await;
        assert_eq!(pending.version, card.version + 1);
        assert_eq!(pending.state, SweepState::Open);
        for target in &pending.entries[..2] {
            assert!(target.attempted && !target.selected);
            assert_eq!(target.result, Some(SweepTargetResult::Uncertain));
        }
        assert!(pending.entries[2].result.is_none() && !pending.entries[2].attempted);
        let fresh = SweepCallback {
            version: pending.version,
            ..card
        };
        assert!(!db.claim_central_sweep(fresh, 101, SOURCE, &[42], NOW).await.unwrap());
        assert!(
            !db.finish_central_sweep(fresh, 100, 42, SweepTargetResult::Succeeded, NOW)
                .await
                .unwrap()
        );
        assert!(
            !db.finish_central_sweep(card, 101, 42, SweepTargetResult::Succeeded, NOW)
                .await
                .unwrap()
        );
        assert!(
            !db.finish_central_sweep(card, 100, 44, SweepTargetResult::Succeeded, NOW)
                .await
                .unwrap()
        );
        assert!(
            db.finish_central_sweep(card, 100, 43, SweepTargetResult::Uncertain, NOW)
                .await
                .unwrap()
        );
        assert!(
            !db.finish_central_sweep(card, 100, 43, SweepTargetResult::Succeeded, NOW)
                .await
                .unwrap()
        );
        let next = SweepCallback {
            version: pending.version + 1,
            ..card
        };
        assert!(db.claim_central_sweep(next, 102, SOURCE, &[44], NOW).await.unwrap());
        assert!(
            db.finish_central_sweep(next, 102, 44, SweepTargetResult::Skipped, NOW)
                .await
                .unwrap()
        );
        assert_eq!(status(&db, card).await.state, SweepState::Open);
        assert!(
            db.finish_central_sweep(card, 100, 42, SweepTargetResult::Succeeded, NOW + 1)
                .await
                .unwrap()
        );
        let done = status(&db, card).await;
        assert_eq!(done.state, SweepState::Claimed(SweepAction::Ban));
        assert_eq!(done.expires_at, NOW + 1);
        assert_eq!(done.version, card.version + 5);
        assert!(done.entries.iter().all(|entry| entry.candidate.username.is_none()));
        assert_eq!(done.entries[0].result, Some(SweepTargetResult::Succeeded));
        assert_eq!(done.entries[1].result, Some(SweepTargetResult::Uncertain));
        assert_eq!(done.entries[2].result, Some(SweepTargetResult::Skipped));
    }

    #[tokio::test]
    async fn button_claims_and_later_closure_cannot_take_over_a_reserved_member() {
        let db = Db::open(":memory:").await.unwrap();
        let card = sweep(&db).await;
        assert!(db.claim_central_sweep(card, 100, SOURCE, &[42], NOW).await.unwrap());
        let fresh = SweepCallback {
            version: card.version + 1,
            ..card
        };
        let selected = db.select_sweep(fresh, SweepSelection::All, NOW).await.unwrap().unwrap();
        assert!(!selected.entries[0].selected);
        assert!(selected.entries[1].selected);
        let latest = SweepCallback {
            version: selected.version,
            ..card
        };
        let claim = db.claim_sweep(latest, SweepAction::Kick, NOW).await.unwrap().unwrap();
        assert_eq!(
            claim.entries.iter().map(|e| e.candidate.user_id).collect::<Vec<_>>(),
            [43, 44]
        );
        assert!(
            !db.record_sweep_result(card.id, 42, SweepTargetResult::Succeeded, SweepAction::Kick, NOW)
                .await
                .unwrap()
        );
        assert!(
            db.record_sweep_result(card.id, 43, SweepTargetResult::Succeeded, SweepAction::Kick, NOW)
                .await
                .unwrap()
        );
        assert!(!db.claim_central_sweep(latest, 101, SOURCE, &[44], NOW).await.unwrap());
        assert!(
            db.finish_central_sweep(card, 100, 42, SweepTargetResult::Failed, NOW + 2)
                .await
                .unwrap()
        );
        let closed = status(&db, card).await;
        assert_eq!(closed.state, SweepState::Claimed(SweepAction::Kick));
        assert_eq!(closed.expires_at, NOW);
        assert_eq!(closed.entries[0].result, Some(SweepTargetResult::Failed));
    }

    #[tokio::test]
    async fn commands_survive_restart_and_unfinished_targets_never_become_retryable() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("central.sqlite");
        let db = Db::open(&path).await.unwrap();
        let card = sweep(&db).await;
        let (a, b) = tokio::join!(
            db.claim_central_kick(ADMIN, 100, NOW),
            db.claim_central_kick(ADMIN, 100, NOW)
        );
        assert_ne!(a.unwrap(), b.unwrap());
        assert!(
            db.claim_central_sweep(card, 101, SOURCE, &[42, 43, 44], NOW)
                .await
                .unwrap()
        );
        db.close().await.unwrap();
        let db = Db::open(&path).await.unwrap();
        assert!(!db.claim_central_kick(ADMIN, 100, NOW + 1).await.unwrap());
        assert!(!db.claim_central_kick(ADMIN, 101, NOW + 1).await.unwrap());
        let fresh = SweepCallback {
            version: card.version + 1,
            ..card
        };
        assert!(
            !db.claim_central_sweep(fresh, 102, SOURCE, &[43], NOW + 1)
                .await
                .unwrap()
        );
        db.prune(NOW + RETENTION).await.unwrap();
        let closed = status(&db, card).await;
        assert_eq!(closed.state, SweepState::Claimed(SweepAction::Ban));
        assert!(
            closed
                .entries
                .iter()
                .all(|e| e.attempted && e.result == Some(SweepTargetResult::Uncertain))
        );
        db.call(|conn| {
            assert_eq!(
                conn.query_row("SELECT count(*) FROM central_kick_pending", [], |r| r.get::<_, i64>(0))?,
                0
            );
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM central_kick_commands WHERE command_message_id=100",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            Ok(())
        })
        .await
        .unwrap();
    }
}
