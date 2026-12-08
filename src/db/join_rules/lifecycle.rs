use super::{CONTROL_WINDOW, Db, DbError, EpisodeSnapshot, MINING_INTERVAL, decode_rule, episode_snapshots};
use crate::config::{JoinRulesMode, Settings};
use crate::join_rules::{Episode, JoinRule, activation_support};
use crate::learner_features::DAY;
use rusqlite::{Connection, TransactionBehavior, params};
use std::collections::HashMap;
use std::sync::Arc;

const SHADOW_AGE: i64 = 3 * DAY;
const SHADOW_ACCOUNTS: i64 = 10;
const REMOVED_ACCOUNTS: i64 = 5;
const KNOWN_CONTROLS: i64 = 30;

#[derive(Clone, Debug)]
pub(crate) struct ActivationEvidence {
    pub id: i64,
    pub rule: JoinRule,
    pub shadow_age: i64,
    pub hits: i64,
    pub removed: i64,
    pub controls: i64,
    pub matching_controls: i64,
}

impl ActivationEvidence {
    pub(crate) fn blocking_reasons(&self) -> impl Iterator<Item = &'static str> {
        [
            (self.shadow_age < SHADOW_AGE, "shadow_time"),
            (self.hits < SHADOW_ACCOUNTS, "shadow_hits"),
            (self.removed < REMOVED_ACCOUNTS, "moderator_removals"),
            (self.controls < KNOWN_CONTROLS, "known_controls"),
            (self.matching_controls != 0, "control_match"),
        ]
        .into_iter()
        .filter_map(|(blocked, reason)| blocked.then_some(reason))
    }
}

#[derive(Debug)]
pub(crate) enum ActivationResult {
    Activated(ActivationEvidence),
    NotShadow,
    ModeDisabled,
    ControlMatched,
}

fn shadow_candidates(conn: &Connection, only: Option<i64>) -> rusqlite::Result<Vec<(i64, JoinRule, i64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id,traits,cutoff,state,shadow_since FROM join_rules
         WHERE state='shadow' AND (?1 IS NULL OR id=?1) ORDER BY id",
    )?;
    let mut rows = stmt.query([only])?;
    let mut shadow = Vec::new();
    while let Some(row) = rows.next()? {
        if let Some(rule) = decode_rule(row).1 {
            shadow.push((rule.id, rule.rule, row.get(4)?));
        }
    }
    Ok(shadow)
}

fn assess(
    conn: &Connection,
    episodes: &[Episode],
    (id, rule, shadow_since): (i64, JoinRule, i64),
    now: i64,
) -> rusqlite::Result<ActivationEvidence> {
    let hits = conn
        .prepare_cached(
            "SELECT count(DISTINCT user_id) FROM join_rule_hits WHERE rule_id=?1 AND action='shadow'
             AND first_at BETWEEN ?2 AND ?3",
        )?
        .query_row(params![id, shadow_since, now], |row| row.get(0))?;
    let (removed, controls, matching_controls) = activation_support(rule, episodes);
    let evidence = ActivationEvidence {
        id,
        rule,
        shadow_age: now.saturating_sub(shadow_since),
        hits,
        removed: removed as i64,
        controls: controls as i64,
        matching_controls: matching_controls as i64,
    };
    conn.execute(
        "INSERT INTO join_rule_activation_checks(rule_id,shadow_age,hits,removed,controls,matching_controls)
         VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(rule_id) DO UPDATE SET shadow_age=excluded.shadow_age,
             hits=excluded.hits,removed=excluded.removed,controls=excluded.controls,matching_controls=excluded.matching_controls",
        params![id, evidence.shadow_age, hits, evidence.removed, evidence.controls, evidence.matching_controls],
    )?;
    Ok(evidence)
}

fn activate(conn: &Connection, id: i64, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE join_rules SET state='active',state_changed_at=?2 WHERE id=?1 AND state='shadow'",
        params![id, now],
    )?;
    Ok(())
}

impl Db {
    pub(crate) async fn advance_join_rule_lifecycle(
        &self,
        settings: Arc<Settings>,
        now: i64,
        force: bool,
    ) -> Result<Vec<ActivationEvidence>, DbError> {
        if !settings.join_rule_learning() {
            return Ok(Vec::new());
        }
        let cutoff = now.saturating_sub(MINING_INTERVAL);
        if !force
            && !self
                .call(move |conn| {
                    conn.query_row(
                "SELECT join_rule_lifecycle_at IS NULL OR join_rule_lifecycle_at<=?1 FROM learner_state WHERE id=1",
                [cutoff],
                |row| row.get::<_, bool>(0),
            )
                })
                .await?
        {
            return Ok(Vec::new());
        }
        self.change_join_rules(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let claimed = tx.execute(
                "UPDATE learner_state SET join_rule_lifecycle_at=?1 WHERE id=1 AND
                     (?2 OR join_rule_lifecycle_at IS NULL OR join_rule_lifecycle_at<=?3)",
                params![now, force, cutoff],
            )?;
            if claimed == 0 {
                return Ok(Vec::new());
            }
            let candidates = shadow_candidates(&tx, None)?;
            let mut activated = Vec::new();
            if !candidates.is_empty() {
                let snapshots = episode_snapshots(&tx, &settings, now.saturating_sub(CONTROL_WINDOW), now, true)?;
                let mut by_cutoff = HashMap::new();
                for candidate in candidates {
                    let episodes = by_cutoff
                        .entry(candidate.1.cutoff)
                        .or_insert_with(|| derive_episodes(&snapshots, candidate.1.cutoff));
                    let evidence = assess(&tx, episodes, candidate, now)?;
                    if settings.join_rules == JoinRulesMode::Auto && evidence.blocking_reasons().next().is_none() {
                        activate(&tx, evidence.id, now)?;
                        activated.push(evidence);
                    }
                }
            }
            tx.commit()?;
            Ok(activated)
        })
        .await
    }

    pub(crate) async fn early_activate_join_rule(
        &self,
        settings: Arc<Settings>,
        id: i64,
        now: i64,
    ) -> Result<ActivationResult, DbError> {
        if !settings.learner_on || settings.join_rules != JoinRulesMode::Auto {
            return Ok(ActivationResult::ModeDisabled);
        }
        self.change_join_rules(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let Some(candidate) = shadow_candidates(&tx, Some(id))?.pop() else {
                return Ok(ActivationResult::NotShadow);
            };
            let snapshots = episode_snapshots(&tx, &settings, now.saturating_sub(CONTROL_WINDOW), now, true)?;
            let episodes = derive_episodes(&snapshots, candidate.1.cutoff);
            let evidence = assess(&tx, &episodes, candidate, now)?;
            let result = if evidence.matching_controls == 0 {
                activate(&tx, id, now)?;
                ActivationResult::Activated(evidence)
            } else {
                ActivationResult::ControlMatched
            };
            tx.commit()?;
            Ok(result)
        })
        .await
    }

    pub(crate) async fn join_rule_activation_status(&self) -> Result<Vec<ActivationEvidence>, DbError> {
        self.call(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT r.id,r.traits,r.cutoff,r.state,c.shadow_age,c.hits,c.removed,c.controls,c.matching_controls
                 FROM join_rules r JOIN join_rule_activation_checks c ON c.rule_id=r.id
                 WHERE r.state='shadow' ORDER BY r.id",
            )?;
            let mut rows = stmt.query([])?;
            let mut assessments = Vec::new();
            while let Some(row) = rows.next()? {
                if let Some(rule) = decode_rule(row).1 {
                    assessments.push(ActivationEvidence {
                        id: rule.id,
                        rule: rule.rule,
                        shadow_age: row.get(4)?,
                        hits: row.get(5)?,
                        removed: row.get(6)?,
                        controls: row.get(7)?,
                        matching_controls: row.get(8)?,
                    });
                }
            }
            Ok(assessments)
        })
        .await
    }

    pub(crate) async fn disable_join_rule(&self, id: i64, now: i64) -> Result<bool, DbError> {
        self.change_join_rules(move |conn| {
            Ok(conn.execute(
            "UPDATE join_rules SET state='disabled',state_changed_at=CASE WHEN state='disabled' THEN state_changed_at
                 ELSE ?2 END WHERE id=?1",
            params![id, now],
        )? != 0)
        })
        .await
    }

    pub(crate) async fn suspend_join_rules_for_member(
        &self,
        chat: i64,
        user: i64,
        at: i64,
    ) -> Result<Vec<i64>, DbError> {
        self.change_join_rules(move |conn| {
            let mut stmt = conn.prepare_cached(
                "UPDATE join_rules SET state='suspended',state_changed_at=max(state_changed_at,?3)
                 WHERE state IN ('shadow','active') AND id IN (
                     SELECT h.rule_id FROM join_rule_hits h WHERE h.chat_id=?1 AND h.user_id=?2 AND h.first_at<=?3
                 ) RETURNING id",
            )?;
            let mut ids = stmt
                .query_map(params![chat, user, at], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            ids.sort_unstable();
            Ok(ids)
        })
        .await
    }

    pub(super) async fn change_join_rules<T, F>(&self, change: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let mut cache = self.join_rule_matcher.lock().await;
        // Invalidate before enqueueing the write, including when the caller cancels during SQLite work.
        *cache = None;
        self.call(change).await
    }
}

fn derive_episodes(snapshots: &[EpisodeSnapshot], cutoff: i64) -> Vec<Episode> {
    snapshots.iter().map(|snapshot| snapshot.episode(cutoff)).collect()
}
