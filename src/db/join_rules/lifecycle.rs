use super::{CONTROL_WINDOW, Db, DbError, EpisodeSnapshot, MINING_INTERVAL, decode_rule, episode_snapshots};
use crate::bot::texts;
use crate::config::{JoinRulesMode, Settings};
use crate::join_rules::{Episode, JoinRule, activation_support};
use crate::learner_features::DAY;
use rusqlite::{Connection, TransactionBehavior, params};
use std::collections::HashMap;
use std::sync::Arc;

const SHADOW_AGE: i64 = 3 * DAY;
const SHADOW_ACCOUNTS: i64 = 10;
const REMOVED_ACCOUNTS: i64 = 5;
const MIN_MATURE_PASSERS: i64 = 30;
const IDLE_AGE: i64 = 14 * DAY;

#[derive(Clone, Debug)]
pub(crate) struct ActivationEvidence {
    pub id: i64,
    pub rule: JoinRule,
    pub shadow_age: i64,
    pub hits: i64,
    pub removed: i64,
    pub mature_passers: i64,
    // Includes trusted members and passers who can veto without qualifying for the floor.
    pub matching_controls: i64,
}

impl ActivationEvidence {
    pub(crate) fn blocking_reasons(&self) -> impl Iterator<Item = &'static str> {
        [
            (self.shadow_age < SHADOW_AGE, "shadow_time"),
            (self.hits < SHADOW_ACCOUNTS, "shadow_hits"),
            (self.removed < REMOVED_ACCOUNTS, "moderator_removals"),
            (self.mature_passers < MIN_MATURE_PASSERS, "mature_passers"),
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
    Reobserve,
}

#[derive(Default)]
pub(crate) struct LifecycleChanges {
    pub activated: Vec<ActivationEvidence>,
    pub idle: Vec<i64>,
}

pub(in crate::db) fn suspend_holdout_rules_for_session(
    conn: &Connection,
    sid: &str,
    at: Option<i64>,
) -> rusqlite::Result<Vec<i64>> {
    // Learner migrations are optional for the core gate. Without this column,
    // this version cannot have recorded an enforcing holdout.
    if !crate::db::migrate::has_column(conn, "join_rules", "suspension_reason")? {
        return Ok(Vec::new());
    }
    let mut ids = conn
        .prepare_cached(
            "UPDATE join_rules SET state='suspended',state_changed_at=coalesce(?2,state_changed_at),suspension_reason=?3
             WHERE state='active' AND id IN (
                 SELECT h.rule_id FROM sessions s JOIN join_rule_hits h USING(chat_id,user_id)
                 WHERE s.sid=?1 AND h.action='holdout' AND h.holdout_sid=s.sid
                     AND h.last_at BETWEEN state_changed_at AND coalesce(?2,h.last_at)
             ) RETURNING id",
        )?
        .query_map(params![sid, at, texts::JOIN_RULE_HOLDOUT_REASON], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    ids.sort_unstable();
    Ok(ids)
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
    let hits = shadow_hits(conn, id, shadow_since, now)?;
    let (removed, mature_passers, matching_controls) = activation_support(rule, episodes);
    let evidence = ActivationEvidence {
        id,
        rule,
        shadow_age: now.saturating_sub(shadow_since),
        hits,
        removed: removed as i64,
        mature_passers: mature_passers as i64,
        matching_controls: matching_controls as i64,
    };
    conn.execute(
        "INSERT INTO join_rule_activation_checks(rule_id,shadow_age,hits,removed,controls,mature_passers,matching_controls)
         VALUES(?1,?2,?3,?4,0,?5,?6) ON CONFLICT(rule_id) DO UPDATE SET shadow_age=excluded.shadow_age,
             hits=excluded.hits,removed=excluded.removed,controls=0,mature_passers=excluded.mature_passers,
             matching_controls=excluded.matching_controls",
        params![id, evidence.shadow_age, hits, evidence.removed, evidence.mature_passers, evidence.matching_controls],
    )?;
    Ok(evidence)
}

fn shadow_hits(conn: &Connection, id: i64, shadow_since: i64, end: i64) -> rusqlite::Result<i64> {
    conn.prepare_cached(
        "SELECT count(DISTINCT h.user_id) FROM join_rule_hits h JOIN join_rules r ON r.id=h.rule_id
         WHERE h.rule_id=?1 AND h.action='shadow' AND h.first_at BETWEEN ?2 AND ?3
             AND (NOT r.owner_reobserved OR h.first_at>?2)",
    )?
    .query_row(params![id, shadow_since, end], |row| row.get(0))
}

pub(super) fn shadow_hourly_rate(hits: i64, duration: i64) -> f64 {
    hits as f64 / (duration as f64 / MINING_INTERVAL as f64).max(1.0)
}

pub(super) fn legacy_shadow_hourly_rate(
    conn: &Connection,
    id: i64,
    shadow_since: i64,
    activated: i64,
) -> rusqlite::Result<f64> {
    let hits = shadow_hits(conn, id, shadow_since, activated)?;
    Ok(shadow_hourly_rate(hits, activated.saturating_sub(shadow_since)))
}

fn activate(conn: &Connection, evidence: &ActivationEvidence, now: i64) -> rusqlite::Result<()> {
    let rate = shadow_hourly_rate(evidence.hits, evidence.shadow_age);
    conn.execute(
        "UPDATE join_rules SET state='active',state_changed_at=?2,shadow_hourly_rate=?3,suspension_reason=NULL
         WHERE id=?1 AND state='shadow'",
        params![evidence.id, now, rate],
    )?;
    Ok(())
}

impl Db {
    pub(crate) async fn advance_join_rule_lifecycle(
        &self,
        settings: Arc<Settings>,
        now: i64,
        force: bool,
    ) -> Result<LifecycleChanges, DbError> {
        if settings.join_rules == JoinRulesMode::Off {
            return Ok(LifecycleChanges::default());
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
            return Ok(LifecycleChanges::default());
        }
        self.change_join_rules(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let claimed = tx.execute(
                "UPDATE learner_state SET join_rule_lifecycle_at=?1 WHERE id=1 AND
                     (?2 OR join_rule_lifecycle_at IS NULL OR join_rule_lifecycle_at<=?3)",
                params![now, force, cutoff],
            )?;
            if claimed == 0 {
                return Ok(LifecycleChanges::default());
            }
            let mut idle = tx
                .prepare_cached(
                    "UPDATE join_rules AS r SET state='shadow',shadow_since=?1,state_changed_at=?1,
                     shadow_hourly_rate=NULL,suspension_reason=NULL
                 WHERE r.state='active' AND r.state_changed_at<=?2 AND NOT EXISTS (
                     SELECT 1 FROM join_rule_hits h WHERE h.rule_id=r.id AND h.last_at>?2
                 ) RETURNING id",
                )?
                .query_map(params![now, now.saturating_sub(IDLE_AGE)], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            idle.sort_unstable();
            let candidates = if settings.learner_on {
                shadow_candidates(&tx, None)?
            } else {
                Vec::new()
            };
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
                        activate(&tx, &evidence, now)?;
                        activated.push(evidence);
                    }
                }
            }
            tx.commit()?;
            Ok(LifecycleChanges { activated, idle })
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
            let (owner_reobserved, recycled): (bool, bool) = tx.query_row(
                "SELECT owner_reobserved,shadow_since>created_at FROM join_rules WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if owner_reobserved {
                return Ok(ActivationResult::Reobserve);
            }
            let snapshots = episode_snapshots(&tx, &settings, now.saturating_sub(CONTROL_WINDOW), now, true)?;
            let episodes = derive_episodes(&snapshots, candidate.1.cutoff);
            let evidence = assess(&tx, &episodes, candidate, now)?;
            let result = if evidence.matching_controls != 0 {
                ActivationResult::ControlMatched
            } else if recycled && evidence.blocking_reasons().next().is_some() {
                ActivationResult::Reobserve
            } else {
                activate(&tx, &evidence, now)?;
                ActivationResult::Activated(evidence)
            };
            tx.commit()?;
            Ok(result)
        })
        .await
    }

    pub(crate) async fn join_rule_activation_status(&self) -> Result<Vec<ActivationEvidence>, DbError> {
        self.call(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT r.id,r.traits,r.cutoff,r.state,c.shadow_age,c.hits,c.removed,c.mature_passers,c.matching_controls
                 FROM join_rules r JOIN join_rule_activation_checks c ON c.rule_id=r.id
                 WHERE r.state='shadow' AND c.mature_passers IS NOT NULL ORDER BY r.id",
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
                        mature_passers: row.get(7)?,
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

    pub(crate) async fn reobserve_join_rule(&self, id: i64, now: i64) -> Result<bool, DbError> {
        self.change_join_rules(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = tx.execute(
                "UPDATE join_rules SET state='shadow',shadow_since=?2,state_changed_at=?2,
                     suspension_reason=NULL,shadow_hourly_rate=NULL,owner_reobserved=1
                 WHERE id=?1 AND state='suspended'",
                params![id, now],
            )? != 0;
            if changed {
                tx.execute("DELETE FROM join_rule_activation_checks WHERE rule_id=?1", [id])?;
            }
            tx.commit()?;
            Ok(changed)
        })
        .await
    }

    pub(crate) async fn suspend_join_rules_for_member(
        &self,
        chat: i64,
        user: i64,
        at: i64,
        reason: &'static str,
    ) -> Result<Vec<i64>, DbError> {
        self.change_join_rules(move |conn| super::recovery::suspend_rules_for_member(conn, chat, user, at, reason))
            .await
    }

    pub(in crate::db) async fn change_join_rules<T, F>(&self, change: F) -> Result<T, DbError>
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
