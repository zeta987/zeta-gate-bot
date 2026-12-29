//! An exact emoji rule must retain its human evidence and controls in its own group.

use rusqlite::{Connection, OptionalExtension, params};

use super::lifecycle::{ActivationEvidence, MIN_MATURE_PASSERS, REMOVED_ACCOUNTS};
use super::{CONTROL_WINDOW, EpisodeSnapshot, PASS_EPISODE, decode_rule, scoped_snapshots};
use crate::config::Settings;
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
