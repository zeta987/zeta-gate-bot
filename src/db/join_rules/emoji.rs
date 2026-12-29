//! An exact emoji rule must retain its human evidence and controls in its own group.

use rusqlite::{Connection, OptionalExtension, params};

use super::lifecycle::{ActivationEvidence, MIN_MATURE_PASSERS, REMOVED_ACCOUNTS};
use super::{CONTROL_WINDOW, Cohort, EpisodeSnapshot, JoinSnapshot, PASS_EPISODE, decode_rule, scoped_snapshots};
use crate::config::Settings;
use crate::db::control_profiles::eligible_sql;
use crate::join_rules::{EmojiKey, Episode, JoinRule, activation_support, emoji_supported};
use crate::learner_features::DAY;

pub(super) fn name(value: &str) -> Option<[u8; 16]> {
    if value.is_empty() {
        return Some([0; 16]);
    }
    let mut digest = [0; 16];
    if value.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return None;
    }
    hex::decode_to_slice(value, &mut digest).ok()?;
    (digest != [0; 16]).then_some(digest)
}

// A supplemental observation never fills gaps in a join or an earlier control.
// Keep every eligible snapshot for vetoes. The emoji miner and /learned count
// distinct users within each cohort, including users with multiple observations.
pub(super) fn append_control_profiles(
    conn: &Connection,
    settings: &Settings,
    since: i64,
    now: i64,
    only_chat: Option<i64>,
    episodes: &mut Vec<EpisodeSnapshot>,
) -> rusqlite::Result<()> {
    if !settings.join_rule_learning() {
        return Ok(());
    }
    let cutoff = now.saturating_sub(CONTROL_WINDOW);
    let scope = if only_chat.is_some() {
        "chat_id=?3"
    } else {
        "?3 IS NULL"
    };
    let mut chats = conn.prepare_cached(&format!(
        "SELECT DISTINCT chat_id FROM learner_control_profiles
         WHERE {scope} AND observed_at>?1 AND observed_at<=?2
           AND (name_emoji_hmac IS NOT NULL OR status_rule IS NOT NULL)"
    ))?;
    // Start with sampled users before the eligibility query groups passes.
    // Keep all of each user's episodes so a newer join or adverse event still wins.
    let mut profiles = conn.prepare_cached(&format!(
        "WITH sampled AS MATERIALIZED (
            SELECT * FROM learner_control_profiles WHERE chat_id=?3 AND observed_at>?1 AND observed_at<=?2
              AND (name_emoji_hmac IS NOT NULL OR status_rule IS NOT NULL)
         ), learner_member_features AS NOT MATERIALIZED (
            SELECT * FROM main.learner_member_features WHERE chat_id=?3 AND user_id IN (SELECT user_id FROM sampled)
         ), learner_passer_sessions AS NOT MATERIALIZED (
            SELECT * FROM main.learner_passer_sessions WHERE chat_id=?3 AND user_id IN (SELECT user_id FROM sampled)
         ), eligible AS ({})
         SELECT p.user_id,p.observed_at,e.trusted,
            (e.mature AND e.pass_at BETWEEN ?1 AND min(?2-{DAY},p.observed_at)) IS TRUE,
            (e.baseline AND e.first_post_at BETWEEN ?4 AND p.observed_at) IS TRUE,
            e.active_clean,
            p.is_premium,p.name_script,p.name_styled,p.has_username,1,
            p.photo_bucket,p.bio_flags,p.pchat_flags,p.bio_has_confirmed_destination,
            CASE WHEN p.photo_bucket='0' THEN 0 END,p.name_kind,p.name_emoji_hmac,p.status_rule
         FROM sampled p JOIN eligible e USING(user_id,episode)
         JOIN learner_member_features f ON (f.chat_id,f.user_id,f.episode)=(p.chat_id,p.user_id,p.episode)
         WHERE p.observed_at>=coalesce(f.joined_at,f.requested_at,f.first_post_at,p.observed_at)
           AND NOT EXISTS (SELECT 1 FROM join_rule_hits h
               WHERE (h.chat_id,h.user_id)=(p.chat_id,p.user_id) AND h.action='ban')",
        eligible_sql()
    ))?;
    for chat in chats.query_map(params![cutoff, now, only_chat], |row| row.get::<_, i64>(0))? {
        let chat = chat?;
        if chat >= 0
            || settings.admin_chat_id == Some(chat)
            || settings.is_profile_attribution_test_chat(chat)
            || !crate::learner_features::enabled(settings, chat)
        {
            continue;
        }
        let mut rows = profiles.query(params![cutoff, now, chat, since])?;
        while let Some(row) = rows.next()? {
            let trusted: bool = row.get(2)?;
            let mature: bool = row.get(3)?;
            let baseline: bool = row.get(4)?;
            let veto_only = row.get::<_, bool>(5)? && !trusted && !mature && !baseline;
            for (include, cohort) in [
                (trusted, Cohort::Trusted),
                (mature || veto_only, Cohort::Passer),
                (baseline, Cohort::Baseline),
            ] {
                if include {
                    let mut snapshot = JoinSnapshot::from_row(row, 6, chat)?;
                    snapshot.emoji_only = true;
                    episodes.push(EpisodeSnapshot {
                        chat,
                        user: row.get(0)?,
                        at: row.get(1)?,
                        cohort,
                        veto_only_passer: veto_only,
                        snapshot,
                    });
                }
            }
        }
    }
    Ok(())
}

pub(super) fn supported(
    conn: &Connection,
    settings: &Settings,
    rule: JoinRule,
    episodes: &[Episode],
    exclude_user: Option<i64>,
    now: i64,
) -> rusqlite::Result<bool> {
    let Some((chat, anchor)) = rule.emoji else {
        return Ok(true);
    };
    if settings.join_rule_enforcement_destination(chat).is_none()
        || settings.is_profile_attribution_test_chat(chat)
        || !emoji_supported(rule, episodes)
    {
        return Ok(false);
    }
    match anchor {
        EmojiKey::Name(_) => Ok(true),
        EmojiKey::Status(id) => crate::db::status::rule_active_by_id(conn, settings, chat, id, exclude_user, now),
    }
}

// The observation window and shadow account floor govern promotion. After that,
// the current proposal and activation cohorts must independently remain sufficient.
pub(super) fn still_eligible(
    conn: &Connection,
    settings: &Settings,
    rule: JoinRule,
    episodes: &[Episode],
    exclude_user: Option<i64>,
    now: i64,
) -> rusqlite::Result<bool> {
    let (removed, mature, matches) = activation_support(rule, episodes);
    Ok(removed >= REMOVED_ACCOUNTS as usize
        && mature >= MIN_MATURE_PASSERS as usize
        && matches == 0
        && supported(conn, settings, rule, episodes, exclude_user, now)?)
}

pub(super) fn active(conn: &Connection) -> rusqlite::Result<Vec<(i64, JoinRule)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id,traits,cutoff,state FROM join_rules WHERE state='active' AND traits GLOB 'emoji_v1:*'",
    )?;
    let mut rows = stmt.query([])?;
    let mut active = Vec::new();
    while let Some(row) = rows.next()? {
        if let Some(stored) = decode_rule(row).1 {
            active.push((stored.id, stored.rule));
        }
    }
    Ok(active)
}

pub(super) fn confirmed_holdouts(
    conn: &Connection,
    snapshots: &[EpisodeSnapshot],
    evidence: &ActivationEvidence,
) -> rusqlite::Result<bool> {
    let Some((chat, _)) = evidence.rule.emoji else {
        return Ok(true);
    };
    // The generic holdout check is account-based. For an exact rule a different
    // episode must not be used to confirm the person who passed this session.
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT q.chat_id,q.user_id,q.passed_at,f.outcome_at
         FROM join_rule_holdout_reviews q
         LEFT JOIN sessions s ON (s.sid,s.chat_id,s.user_id)=(q.session_id,q.chat_id,q.user_id)
           AND s.kind='direct' AND s.status='passed' AND q.passed_at BETWEEN s.created_at AND s.decided_at
         LEFT JOIN learner_member_features f ON (f.chat_id,f.user_id)=(s.chat_id,s.user_id) AND f.episode={PASS_EPISODE}
         WHERE q.rule_id=?1"
    ))?;
    let mut rows = stmt.query([evidence.id])?;
    while let Some(row) = rows.next()? {
        let user = row.get::<_, i64>(1)?;
        let passed = row.get::<_, i64>(2)?;
        let Some(removed) = row.get::<_, Option<i64>>(3)? else {
            return Ok(false);
        };
        if row.get::<_, i64>(0)? != chat
            || !snapshots.iter().any(|s| {
                s.chat == chat
                    && s.user == user
                    && s.snapshot.human
                    && s.at == removed
                    && s.at > passed
                    && s.at < passed.saturating_add(DAY)
                    && evidence.rule.matches(&s.snapshot.traits(user, evidence.rule.cutoff)) == Some(true)
            })
        {
            return Ok(false);
        }
    }
    Ok(true)
}

// Called inside the pending-ban write transaction, before any Telegram action.
// Excluding the target may block this action without invalidating the rule for others.
pub(in crate::db) fn eligible_emoji_ban(
    conn: &Connection,
    settings: &Settings,
    id: i64,
    chat: i64,
    user: i64,
    now: i64,
) -> rusqlite::Result<bool> {
    let Some(rule) = conn
        .prepare_cached(
            "SELECT id,traits,cutoff,state FROM join_rules WHERE id=?1 AND state='active' AND state_changed_at<=?2",
        )?
        .query_row(params![id, now], |row| Ok(decode_rule(row).1.map(|stored| stored.rule)))
        .optional()?
        .flatten()
    else {
        return Ok(false);
    };
    let Some((source, _)) = rule.emoji else {
        return Ok(true);
    };
    if source != chat || user <= 0 {
        return Ok(false);
    }
    let episodes: Vec<_> = scoped_snapshots(
        conn,
        settings,
        now.saturating_sub(CONTROL_WINDOW),
        now,
        true,
        Some(chat),
    )?
    .into_iter()
    .filter(|s| s.user != user)
    .map(|s| s.episode(rule.cutoff))
    .collect();
    still_eligible(conn, settings, rule, &episodes, Some(user), now)
}

#[cfg(test)]
mod tests;
