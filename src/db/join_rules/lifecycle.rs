use super::{CONTROL_WINDOW, Db, DbError, EpisodeSnapshot, MINING_INTERVAL, decode_rule, emoji, episode_snapshots};
use crate::bot::texts;
use crate::config::{JoinRulesMode, Settings};
use crate::join_rules::{ControlFloors, Episode, JoinRule, activation_support};
use crate::learner_features::DAY;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::collections::HashMap;
use std::sync::Arc;

const SHADOW_AGE: i64 = 3 * DAY;
pub(super) const REMOVED_ACCOUNTS: i64 = 5;
const IDLE_AGE: i64 = 14 * DAY;

#[derive(Clone, Debug)]
pub(crate) struct ActivationEvidence {
    pub id: i64,
    pub rule: JoinRule,
    pub shadow_age: i64,
    pub hits: i64,
    pub removed: i64,
    pub mature_passers: i64,
    pub floors: ControlFloors,
    // Includes trusted members and passers who can veto without qualifying for the floor.
    pub matching_controls: i64,
    emoji_supported: bool,
}

impl ActivationEvidence {
    pub(crate) fn blocking_reasons(&self) -> impl Iterator<Item = &'static str> {
        [
            (self.shadow_age < SHADOW_AGE, "shadow_time"),
            (self.hits < self.floors.shadow_accounts() as i64, "shadow_hits"),
            (self.removed < REMOVED_ACCOUNTS, "moderator_removals"),
            (self.mature_passers < self.floors.mature as i64, "mature_passers"),
            (self.matching_controls != 0, "control_match"),
            (!self.emoji_supported, "emoji_support"),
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

#[derive(Default)]
pub(crate) struct HoldoutChanges {
    pub resumed: Vec<i64>,
    pub suspended: Vec<i64>,
}

fn holdout_reviews_ready(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='join_rule_holdout_reviews')",
        [],
        |row| row.get(0),
    )
}

pub(in crate::db) fn settle_pass_join_rules(
    conn: &Connection,
    sid: &str,
    native_release: Option<super::NativeHoldoutRelease>,
    human_at: Option<i64>,
) -> rusqlite::Result<Vec<i64>> {
    // The core gate can run without the optional learner migration.
    if !holdout_reviews_ready(conn)? {
        return Ok(Vec::new());
    }
    let ids = if let Some(at) = human_at {
        let (chat, user) = conn.query_row("SELECT chat_id,user_id FROM sessions WHERE sid=?1", [sid], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        super::recovery::suspend_rules_for_member(conn, chat, user, at, texts::JOIN_RULE_LEGIT_REASON)?
    } else {
        begin_holdout_reviews(conn, sid, native_release.map(|release| release.at))?
    };
    if let Some(release) = native_release
        && let Some(update_id) = release.update_id
        && (release.human || !ids.is_empty())
    {
        conn.execute(
            "UPDATE sessions SET native_holdout_release=json_object('update_id',?2,'rules',json(?3),'human',?4)
             WHERE sid=?1",
            params![sid, update_id, serde_json::json!(ids).to_string(), release.human],
        )?;
    }
    Ok(ids)
}

fn begin_holdout_reviews(conn: &Connection, sid: &str, native_at: Option<i64>) -> rusqlite::Result<Vec<i64>> {
    let mut ids = conn
        .prepare_cached(
            "INSERT INTO join_rule_holdout_reviews(rule_id,session_id,chat_id,user_id,passed_at,active_since)
             SELECT r.id,s.sid,s.chat_id,s.user_id,coalesce(?2,s.decided_at),
                    coalesce(q.active_since,r.holdout_active_since,r.state_changed_at)
             FROM sessions s JOIN join_rule_hits h USING(chat_id,user_id)
             JOIN join_rules r ON r.id=h.rule_id
             LEFT JOIN (
                 SELECT rule_id,min(active_since) AS active_since FROM join_rule_holdout_reviews GROUP BY rule_id
             ) q ON q.rule_id=r.id
             WHERE s.sid=?1 AND s.kind='direct' AND s.status='passed'
               AND h.action='holdout' AND h.holdout_sid=s.sid AND h.last_at<=coalesce(?2,s.decided_at)
               AND (r.state='active' AND h.last_at>=coalesce(r.holdout_active_since,r.state_changed_at) OR
                    r.state='shadow' AND h.last_at BETWEEN q.active_since AND r.state_changed_at)
             ON CONFLICT DO NOTHING RETURNING rule_id",
        )?
        .query_map(params![sid, native_at], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    for &id in &ids {
        // A pause keeps the original shadow evidence and the rate from the activation being reviewed.
        let previous = conn
            .query_row(
                "SELECT shadow_since,state_changed_at,shadow_hourly_rate,traits GLOB 'emoji_v1:*'
                 FROM join_rules WHERE id=?1 AND state='active'",
                [id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<f64>>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            )
            .optional()?;
        if let Some((shadow_since, activated, rate, exact)) = previous {
            let rate = match rate {
                Some(rate) => Some(rate),
                None if exact => promotion_observation(conn, id)?.map(|(age, hits)| shadow_hourly_rate(hits, age)),
                None => Some(legacy_shadow_hourly_rate(conn, id, shadow_since, activated)?),
            };
            conn.execute(
                "UPDATE join_rules SET state='shadow',state_changed_at=(SELECT decided_at FROM sessions WHERE sid=?2),
                     holdout_active_since=CASE WHEN ?4 THEN coalesce(holdout_active_since,state_changed_at)
                         ELSE holdout_active_since END,
                     shadow_hourly_rate=?3 WHERE id=?1",
                params![id, sid, rate, exact],
            )?;
            if !exact {
                conn.execute("DELETE FROM join_rule_activation_checks WHERE rule_id=?1", [id])?;
            }
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

struct HoldoutCandidate {
    id: i64,
    expired: bool,
    activation: Option<(i64, JoinRule, i64)>,
}

fn ready_holdout_rules(conn: &Connection, now: i64, can_resume: bool) -> rusqlite::Result<Vec<HoldoutCandidate>> {
    if !holdout_reviews_ready(conn)? {
        return Ok(Vec::new());
    }
    // Each review's deadline is independent. A confirmed review can wait for a later review,
    // but the last deadline also ends a review batch whose activation support never returned.
    conn.prepare_cached(
        "WITH confirmations AS (
             SELECT q.rule_id,q.passed_at+?2 AS deadline,EXISTS (
                 SELECT 1 FROM learner_feature_removals e WHERE (e.chat_id,e.user_id)=(q.chat_id,q.user_id)
                   AND e.at>q.passed_at AND e.at<q.passed_at+?2 AND e.at<=?1
                   AND NOT EXISTS (
                       SELECT 1 FROM learner_member_features f WHERE (f.chat_id,f.user_id,f.episode) =
                           (e.chat_id,e.user_id,e.episode) AND f.reversed_at BETWEEN e.at AND ?1
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM learner_feature_reversals v
                       WHERE (v.chat_id,v.user_id)=(q.chat_id,q.user_id) AND v.min_age=0 AND v.at BETWEEN e.at AND ?1
                   )
             ) AS confirmed
             FROM join_rule_holdout_reviews q
         ), decisions AS (
             SELECT rule_id,max(deadline)<=?1 OR max(deadline<=?1 AND NOT confirmed) AS expired,
                    min(confirmed) AS all_confirmed
             FROM confirmations GROUP BY rule_id
         )
         SELECT r.id,r.traits,r.cutoff,r.state,r.shadow_since,d.expired
         FROM decisions d JOIN join_rules r ON r.id=d.rule_id
         WHERE r.state='shadow' AND (d.expired OR (?3 AND d.all_confirmed)) ORDER BY r.id",
    )?
    .query_map(params![now, DAY, can_resume], |row| {
        let shadow_since = row.get(4)?;
        Ok(HoldoutCandidate {
            id: row.get(0)?,
            expired: row.get(5)?,
            activation: decode_rule(row).1.map(|rule| (rule.id, rule.rule, shadow_since)),
        })
    })?
    .collect()
}

fn shadow_candidates(conn: &Connection, only: Option<i64>) -> rusqlite::Result<Vec<(i64, JoinRule, i64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id,traits,cutoff,state,shadow_since FROM join_rules
         WHERE state='shadow' AND (?1 IS NULL OR id=?1) AND NOT EXISTS (
             SELECT 1 FROM join_rule_holdout_reviews q WHERE q.rule_id=join_rules.id
         ) ORDER BY id",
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
    settings: &Settings,
    episodes: &[Episode],
    (id, rule, shadow_since): (i64, JoinRule, i64),
    floors: ControlFloors,
    now: i64,
    promotion: Option<(i64, i64)>,
) -> rusqlite::Result<ActivationEvidence> {
    let (shadow_age, hits) = match promotion {
        Some(saved) => saved,
        None => (
            now.saturating_sub(shadow_since),
            shadow_hits(conn, id, shadow_since, now)?,
        ),
    };
    let (removed, mature_passers, matching_controls) = activation_support(rule, episodes);
    let evidence = ActivationEvidence {
        id,
        rule,
        shadow_age,
        hits,
        removed: removed as i64,
        mature_passers: mature_passers as i64,
        floors,
        matching_controls: matching_controls as i64,
        emoji_supported: emoji::supported(conn, settings, rule, episodes, floors, None, now)?,
    };
    conn.execute(
        "INSERT INTO join_rule_activation_checks(rule_id,shadow_age,hits,removed,controls,mature_passers,
             matching_controls,emoji_supported,required_baseline,required_mature)
         VALUES(?1,?2,?3,?4,0,?5,?6,?7,?8,?9) ON CONFLICT(rule_id) DO UPDATE SET shadow_age=excluded.shadow_age,
             hits=excluded.hits,removed=excluded.removed,controls=0,mature_passers=excluded.mature_passers,
             matching_controls=excluded.matching_controls,emoji_supported=excluded.emoji_supported,
             required_baseline=excluded.required_baseline,required_mature=excluded.required_mature",
        params![
            id,
            evidence.shadow_age,
            hits,
            evidence.removed,
            evidence.mature_passers,
            evidence.matching_controls,
            rule.emoji.map(|_| evidence.emoji_supported),
            floors.baseline as i64,
            floors.mature as i64,
        ],
    )?;
    Ok(evidence)
}

fn shadow_hits(conn: &Connection, id: i64, shadow_since: i64, end: i64) -> rusqlite::Result<i64> {
    conn.prepare_cached(
        "SELECT count(DISTINCT h.user_id) FROM join_rule_hits h JOIN join_rules r ON r.id=h.rule_id
         WHERE h.rule_id=?1 AND h.action='shadow' AND h.first_at BETWEEN ?2 AND ?3
             AND (r.traits NOT GLOB 'emoji_v1:*' OR r.traits GLOB 'emoji_v1:' || h.chat_id || ':*')
             AND (NOT r.owner_reobserved OR h.first_at>?2)",
    )?
    .query_row(params![id, shadow_since, end], |row| row.get(0))
}

// Use only the observation that promoted this exact rule. The first activation
// time survives repeated holdout pauses. Neither active siblings nor later hits
// while paused can extend the original observation or increase its account count.
pub(super) fn promotion_observation(conn: &Connection, id: i64) -> rusqlite::Result<Option<(i64, i64)>> {
    conn.prepare_cached(
        "SELECT c.shadow_age,c.hits FROM join_rule_activation_checks c JOIN join_rules r ON r.id=c.rule_id
         WHERE c.rule_id=?1 AND r.traits GLOB 'emoji_v1:*' AND c.shadow_age>=?2
           AND typeof(c.hits)='integer' AND c.hits>=0
           AND c.shadow_age=coalesce(r.holdout_active_since,r.state_changed_at)-r.shadow_since
           AND (r.holdout_active_since IS NULL OR r.holdout_active_since<=r.state_changed_at)
           AND (r.state='active' OR (r.state='shadow' AND r.holdout_active_since IS NOT NULL
             AND EXISTS (SELECT 1 FROM join_rule_holdout_reviews q WHERE q.rule_id=r.id)
             AND NOT EXISTS (SELECT 1 FROM join_rule_holdout_reviews q
                 WHERE q.rule_id=r.id AND (q.active_since<>r.holdout_active_since OR q.passed_at<q.active_since))))",
    )?
    .query_row(params![id, SHADOW_AGE], |row| Ok((row.get(0)?, row.get(1)?)))
    .optional()
}

pub(super) fn sufficient_shadow_observation(
    conn: &Connection,
    id: i64,
    floors: ControlFloors,
) -> rusqlite::Result<bool> {
    Ok(promotion_observation(conn, id)?.is_some_and(|(_, hits)| hits >= floors.shadow_accounts() as i64))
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
        "UPDATE join_rules SET state='active',state_changed_at=?2,shadow_hourly_rate=?3,suspension_reason=NULL,
             holdout_active_since=NULL
         WHERE id=?1 AND state='shadow'",
        params![evidence.id, now, rate],
    )?;
    Ok(())
}

impl Db {
    pub(crate) async fn native_release_already_settled(
        &self,
        chat: i64,
        user: i64,
        release: super::NativeHoldoutRelease,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            if !holdout_reviews_ready(conn)? {
                return Ok(false);
            }
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions s
                 WHERE s.chat_id=?1 AND s.user_id=?2 AND s.status='passed'
                   AND json_extract(s.native_holdout_release,'$.update_id')=?3
                   AND (NOT ?4 OR json_extract(s.native_holdout_release,'$.human')=1))",
                params![chat, user, release.update_id, release.human],
                |row| row.get(0),
            )
        })
        .await
    }

    pub(crate) async fn advance_holdout_reviews(
        &self,
        settings: Arc<Settings>,
        now: i64,
    ) -> Result<HoldoutChanges, DbError> {
        let can_resume = settings.learner_on && settings.join_rules == JoinRulesMode::Auto;
        if self
            .call(move |conn| Ok(ready_holdout_rules(conn, now, can_resume)?.is_empty()))
            .await?
        {
            return Ok(HoldoutChanges::default());
        }
        self.change_join_rules(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut changes = HoldoutChanges::default();
            let mut candidates = Vec::new();
            for candidate in ready_holdout_rules(&tx, now, can_resume)? {
                if candidate.expired {
                    tx.execute(
                        "UPDATE join_rules SET state='suspended',state_changed_at=?2,suspension_reason=?3 WHERE id=?1",
                        params![candidate.id, now, texts::JOIN_RULE_HOLDOUT_REASON],
                    )?;
                    changes.suspended.push(candidate.id);
                } else if let Some(activation) = candidate.activation {
                    candidates.push(activation);
                }
            }
            if !candidates.is_empty() {
                let activity = if candidates.iter().any(|(_, rule, _)| rule.emoji.is_some()) {
                    super::activity::load(&tx, &settings, now, None)?
                } else {
                    Default::default()
                };
                let snapshots = episode_snapshots(&tx, &settings, now.saturating_sub(CONTROL_WINDOW), now, true)?;
                let mut by_cutoff = HashMap::new();
                for candidate in candidates {
                    let promotion = if candidate.1.emoji.is_some() {
                        // Missing legacy evidence stays paused until the existing
                        // review deadline, when only owner reobservation can restart it.
                        let Some(saved) = promotion_observation(&tx, candidate.0)? else {
                            continue;
                        };
                        Some(saved)
                    } else {
                        None
                    };
                    let episodes = by_cutoff.entry(candidate.1.cutoff)
                        .or_insert_with(|| derive_episodes(&snapshots, candidate.1.cutoff));
                    let floors = ControlFloors::for_rule(candidate.1, &activity);
                    let evidence = assess(&tx, &settings, episodes, candidate, floors, now, promotion)?;
                    if evidence.blocking_reasons().all(|reason| reason == "shadow_time" && evidence.rule.emoji.is_none())
                        && emoji::confirmed_holdouts(&tx, &snapshots, &evidence)? {
                        tx.execute(
                            "UPDATE join_rules SET state='active',state_changed_at=?2,suspension_reason=NULL,
                                 holdout_active_since=(SELECT min(active_since) FROM join_rule_holdout_reviews WHERE rule_id=?1)
                             WHERE id=?1",
                            params![evidence.id, now],
                        )?;
                        changes.resumed.push(evidence.id);
                    }
                }
            }
            tx.commit()?;
            Ok(changes)
        }).await
    }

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
                     shadow_hourly_rate=NULL,suspension_reason=NULL,holdout_active_since=NULL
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
            let active_emoji = emoji::active(&tx)?;
            if !candidates.is_empty() || !active_emoji.is_empty() {
                let activity = if !active_emoji.is_empty() || candidates.iter().any(|(_, rule, _)| rule.emoji.is_some())
                {
                    super::activity::load(&tx, &settings, now, None)?
                } else {
                    Default::default()
                };
                let snapshots = episode_snapshots(&tx, &settings, now.saturating_sub(CONTROL_WINDOW), now, true)?;
                let mut by_cutoff = HashMap::new();
                for (id, rule) in active_emoji {
                    let episodes = by_cutoff
                        .entry(rule.cutoff)
                        .or_insert_with(|| derive_episodes(&snapshots, rule.cutoff));
                    let floors = ControlFloors::for_rule(rule, &activity);
                    if !sufficient_shadow_observation(&tx, id, floors)?
                        || !emoji::still_eligible(&tx, &settings, rule, episodes, floors, None, now)?
                    {
                        tx.execute(
                            "UPDATE join_rules SET state='shadow',shadow_since=?2,state_changed_at=?2,
                             shadow_hourly_rate=NULL,suspension_reason=NULL,holdout_active_since=NULL
                             WHERE id=?1 AND state='active'",
                            params![id, now],
                        )?;
                        tx.execute("DELETE FROM join_rule_activation_checks WHERE rule_id=?1", [id])?;
                    }
                }
                for candidate in candidates {
                    let episodes = by_cutoff
                        .entry(candidate.1.cutoff)
                        .or_insert_with(|| derive_episodes(&snapshots, candidate.1.cutoff));
                    // Report projected progress only. Never carry an estimate into
                    // promotion, including the tick on which the 72 hours elapse.
                    let shadow_since = candidate.2;
                    if (0..SHADOW_AGE).contains(&now.saturating_sub(shadow_since))
                        && let Some((chat, _)) = candidate.1.emoji
                        && let Some(group) = activity.get(&chat)
                        && group.history_since.is_some_and(|first| shadow_since >= first)
                    {
                        assess(&tx, &settings, episodes, candidate, group.target, now, None)?;
                        continue;
                    }
                    let floors = ControlFloors::for_rule(candidate.1, &activity);
                    let evidence = assess(&tx, &settings, episodes, candidate, floors, now, None)?;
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
            if candidate.1.emoji.is_some() {
                return Ok(ActivationResult::Reobserve);
            }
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
            let evidence = assess(
                &tx,
                &settings,
                &episodes,
                candidate,
                ControlFloors::default(),
                now,
                None,
            )?;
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
                "SELECT r.id,r.traits,r.cutoff,r.state,c.shadow_age,c.hits,c.removed,c.mature_passers,c.matching_controls,
                        c.emoji_supported,c.required_baseline,c.required_mature
                 FROM join_rules r JOIN join_rule_activation_checks c ON c.rule_id=r.id
                 WHERE r.state='shadow' AND c.mature_passers IS NOT NULL ORDER BY r.id",
            )?;
            let mut rows = stmt.query([])?;
            let mut assessments = Vec::new();
            while let Some(row) = rows.next()? {
                if let Some(rule) = decode_rule(row).1 {
                    // A legacy or partial check has no reliable dynamic thresholds.
                    let floors = match (row.get::<_, Option<i64>>(10)?, row.get::<_, Option<i64>>(11)?) {
                        (Some(baseline), Some(mature)) if rule.rule.emoji.is_some() && baseline > 0 && mature > 0 => {
                            ControlFloors { baseline: baseline as usize, mature: mature as usize }
                        }
                        _ => ControlFloors::default(),
                    };
                    assessments.push(ActivationEvidence {
                        id: rule.id,
                        rule: rule.rule,
                        shadow_age: row.get(4)?,
                        hits: row.get(5)?,
                        removed: row.get(6)?,
                        mature_passers: row.get(7)?,
                        floors,
                        matching_controls: row.get(8)?,
                        emoji_supported: rule.rule.emoji.is_none() || row.get::<_, Option<bool>>(9)?.unwrap_or(false),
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
                     suspension_reason=NULL,shadow_hourly_rate=NULL,owner_reobserved=1,holdout_active_since=NULL
                 WHERE id=?1 AND (state='suspended' OR state='shadow' AND EXISTS (
                     SELECT 1 FROM join_rule_holdout_reviews q WHERE q.rule_id=join_rules.id
                 ))",
                params![id, now],
            )? != 0;
            if changed {
                tx.execute("DELETE FROM join_rule_holdout_reviews WHERE rule_id=?1", [id])?;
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
