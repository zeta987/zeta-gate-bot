//! Read existing gate names in one group snapshot. Nothing derived from a name is persisted.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::feedback::labelled_sql;
use super::join_rules::{JOIN_PROFILE_MAX_AGE, join_rule_exempt};
use super::learner_features::{LATEST, RETENTION};
use super::name_pattern::GROUP_ANONYMOUS_BOT;
use super::{Db, DbError, feedback_guard};
use crate::learner_features::name::learned::{Example, Match, Profile, learn};
use crate::spam::normalization::normalize;

#[cfg(test)]
mod tests;

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct Counts {
    pub removed: usize,
    pub controls: usize,
    pub trusted: usize,
    pub complete: usize,
    pub complete_trusted: usize,
    pub blocked: usize,
}

// Count sessions before checking names or status. A later observation cannot replace
// an empty or invalid first one. A delayed session can also belong to an earlier
// join, so check both histories from one full capture window before its creation
// through its decision. member_joins is shorter lived than the feature rows.
pub(crate) const DIRECT_SESSION: &str = "f.direct_gate_at=f.joined_at
             AND f.requested_at IS NULL AND s.sid=(
                 SELECT min(x.sid) FROM sessions x
                 WHERE x.chat_id=f.chat_id AND x.user_id=f.user_id AND x.kind='direct'
                   AND x.created_at BETWEEN f.joined_at AND f.joined_at+?4
                 HAVING count(*)=1
             )
             AND length(trim(s.sid))>0 AND s.created_at<=?2 AND s.expires_at>s.created_at
             AND s.decided_at BETWEEN s.created_at AND ?2
             AND (s.status IN ('passed','failed','expired')
                  OR (s.status='cancelled' AND s.reason IN ('left','raid')))
             AND s.reason IS NOT 'rejoined'
             AND (f.left_at IS NULL OR f.left_at>=s.created_at)
             AND (f.outcome_at IS NULL OR f.outcome_at>=s.created_at)
             AND NOT EXISTS (
                 SELECT 1 FROM learner_member_features n
                 WHERE n.chat_id=f.chat_id AND n.user_id=f.user_id AND n.episode<>f.episode
                   AND n.joined_at BETWEEN s.created_at-?4 AND s.decided_at
             )
             AND NOT EXISTS (
                 SELECT 1 FROM member_joins j WHERE j.chat_id=f.chat_id AND j.user_id=f.user_id
                   AND j.joined_at<>f.joined_at AND j.joined_at BETWEEN s.created_at-?4 AND s.decided_at
             )
             AND NOT EXISTS (
                 SELECT 1 FROM member_departures d WHERE d.chat_id=f.chat_id AND d.user_id=f.user_id
                   AND d.left_at BETWEEN f.joined_at AND s.created_at
             )";

// ?1..5 are the feedback reader's parameters. Only decisions before ?6 can
// supply evidence. A subsequent clearance still vetoes every retained alias.
fn names_sql() -> String {
    format!(
        "{}, veto(user_id) AS MATERIALIZED (
            SELECT user_id FROM sessions WHERE chat_id=?3 AND status IN ('passed','admitted')
            UNION SELECT user_id FROM member_meta WHERE chat_id=?3
                AND (approved OR join_rule_veteran OR passed_direct OR clean_msgs>=3)
            UNION SELECT user_id FROM members WHERE chat_id=?3 AND joined_at<=?1
            UNION SELECT user_id FROM learner_member_features WHERE chat_id=?3
                AND (verified OR is_admin OR reversed_at>=?1)
            UNION SELECT user_id FROM learner_feedback_receipts WHERE chat_id=?3 AND removed=0 AND at>=?1
            UNION SELECT user_id FROM learner_reviews WHERE chat_id=?3 AND state='not_ad'
            UNION SELECT user_id FROM cases WHERE chat_id=?3 AND state IN ('legit','undone','deleted_legit')
            UNION SELECT user_id FROM learner_examples WHERE chat_id=?3 AND label=-1 AND created_at>=?1
            UNION SELECT user_id FROM learner_unbans WHERE chat_id=?3 AND updated_at>=?1
            UNION SELECT user_id FROM learner_feature_reversals WHERE chat_id=?3 AND at>=?1
            UNION SELECT user_id FROM join_rule_exemptions WHERE chat_id=?3 AND until>?2
        ), aliases(user_id,sid) AS MATERIALIZED (
            SELECT user_id,sid FROM sessions WHERE chat_id=?3 AND created_at>?1 AND created_at<=?2
            UNION ALL SELECT user_id,NULL FROM members WHERE chat_id=?3 AND updated_at>?1 AND updated_at<=?2
                AND full_name IS NOT NULL
        )
        SELECT f.join_has_username,f.join_photo_bucket,f.join_bio_flags,
               a.sid=s.sid AND f.join_profile_fetched_at BETWEEN f.joined_at AND min(f.joined_at+?4,f.cutoff,s.decided_at)
                    AND f.join_profile_fetched_at<?6,
               a.user_id,CASE WHEN a.sid IS NULL THEN m.full_name ELSE original.user_name END,
               CASE WHEN f.label=2 AND a.user_id NOT IN veto THEN f.event_at END,
               f.label=1 OR coalesce(f.regular_trusted,0),
               f.label<>2 AND f.event_at<?6 AND f.direct_gate_raid=0 AND
                CASE WHEN a.sid IS NULL THEN m.source IS NOT 'left' AND m.updated_at>=f.start AND m.updated_at<?6
                     ELSE a.sid=s.sid AND s.status='passed' END
        FROM aliases a LEFT JOIN labelled f ON f.user_id=a.user_id
        LEFT JOIN sessions original ON original.sid=a.sid
        LEFT JOIN members m ON m.chat_id=?3 AND m.user_id=a.user_id
        LEFT JOIN sessions s ON f.joined_at>?1 AND {DIRECT_SESSION}
        LEFT JOIN bans b ON (b.chat_id,b.user_id)=(?3,f.user_id)
        WHERE a.user_id<>?7 AND a.user_id>0 AND a.user_id NOT IN (?5,777000,136817688)
          AND (a.sid IS NOT NULL OR m.full_name IS NOT s.user_name)
          AND (f.label<>2 OR a.user_id IN veto OR (
                f.label=2 AND f.event_at<?6 AND f.direct_gate_raid=0 AND a.sid=s.sid AND
                f.outcome='admin_kick' AND f.is_admin=0 AND f.verified=0 AND f.outcome_at=s.decided_at
                AND s.status='failed' AND s.reason='admin:'||b.by_id AND b.name=s.user_name
                AND b.by_id NOT IN (777000,136817688) AND b.banned_at=s.decided_at
                AND (f.left_at IS NULL OR f.left_at>=s.decided_at)
                AND NOT EXISTS (SELECT 1 FROM sessions n WHERE n.chat_id=?3 AND n.user_id=f.user_id
                    AND n.kind='direct' AND n.created_at>s.created_at)
                AND NOT EXISTS (SELECT 1 FROM gate_raid_joiners j WHERE j.chat_id=?3 AND j.user_id=f.user_id
                    AND j.at BETWEEN f.joined_at AND f.outcome_at)
                AND NOT EXISTS (SELECT 1 FROM gate_raids g WHERE g.chat_id=?3 AND g.started_at<=f.outcome_at
                    AND (g.ended_at IS NULL OR g.ended_at>=f.joined_at))
                AND NOT EXISTS (SELECT 1 FROM member_departures d WHERE d.chat_id=?3 AND d.user_id=f.user_id
                    AND d.left_at>=f.joined_at AND d.left_at<f.outcome_at)
              ))",
        labelled_sql(),
    )
}

// A partial or invalid observation can never establish an empty bio or zero photos.
fn profile(row: &Row<'_>) -> Option<Profile> {
    if !row.get::<_, bool>(3).ok()? {
        return None;
    }
    let username = match row.get::<_, i64>(0).ok()? {
        0 => false,
        1 => true,
        _ => return None,
    };
    let photos = match row.get_ref(1).ok()?.as_str().ok()? {
        "0" => 0,
        "1" => 1,
        "2+" => 2,
        _ => return None,
    };
    let bio = row.get::<_, u8>(2).ok().filter(|&v| matches!(v, 0 | 1 | 3 | 5 | 7))?;
    Some(Profile { username, photos, bio })
}

fn examples(conn: &Connection, chat: i64, user: i64, joined: i64, now: i64) -> rusqlite::Result<Vec<Example>> {
    let mut stmt = conn.prepare_cached(&names_sql())?;
    let mut rows = stmt.query(params![
        now.saturating_sub(RETENTION),
        now,
        chat,
        JOIN_PROFILE_MAX_AGE,
        GROUP_ANONYMOUS_BOT,
        joined,
        user
    ])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(5)?;
        let removed_at = row.get::<_, Option<i64>>(6)?;
        let folded = normalize(&name);
        let useful = folded.chars().filter(|c| c.is_alphanumeric()).take(2).count() == 2
            && folded.chars().any(char::is_alphabetic)
            && !name.chars().any(char::is_control);
        if !useful && removed_at.is_some() {
            continue;
        }
        let control = useful && row.get::<_, Option<bool>>(8)?.unwrap_or(false);
        result.push(Example {
            name,
            user: row.get(4)?,
            removed_at,
            profile: profile(row),
            control,
            trusted: control && row.get(7)?,
        });
    }
    Ok(result)
}

impl Db {
    pub(crate) async fn learned_name(
        &self,
        chat: i64,
        user: i64,
        joined: i64,
        now: i64,
        name: &str,
        username: bool,
    ) -> Result<Option<Match>, DbError> {
        if chat >= 0
            || user <= 0
            || matches!(user, GROUP_ANONYMOUS_BOT | 777000 | 136817688)
            || joined <= 0
            || !(joined..=joined.saturating_add(JOIN_PROFILE_MAX_AGE)).contains(&now)
            || name.trim().is_empty()
            || name.chars().any(char::is_control)
        {
            return Ok(None);
        }
        let name = name.to_owned();
        let snapshot = self
            .call(move |conn| {
                let tx = conn.transaction()?;
                if feedback_guard::protected(&tx, chat, user, now)? || join_rule_exempt(&tx, chat, user, now)? {
                    return Ok(None);
                }
                // A service-message prompt or our reserved intent can already exist.
                // A holdout belongs to that session even if this update arrived later.
                let target = tx
                    .prepare_cached(&format!(
                        "SELECT f.join_has_username,f.join_photo_bucket,f.join_bio_flags,
                        f.join_profile_fetched_at BETWEEN ?3 AND ?4
                        AND coalesce(f.profile_fetched_at,0)<=f.join_profile_fetched_at
                 FROM learner_member_features f LEFT JOIN members m USING(chat_id,user_id)
                 WHERE f.chat_id=?1 AND f.user_id=?2 AND f.joined_at=?3 AND f.direct_gate_at=?3
                   AND f.episode=(SELECT episode FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 {LATEST})
                   AND f.is_admin=0 AND f.verified=0 AND f.direct_gate_raid=0 AND f.requested_at IS NULL
                   AND f.expires_at>?4 AND f.outcome='none' AND f.left_at IS NULL AND f.reversed_at IS NULL
                   AND f.frozen_at IS NULL AND f.actioned_at IS NULL AND coalesce(f.identity_at,?3)<=?3
                   AND (f.join_has_username IS NULL OR f.join_has_username=?5)
                   AND m.source IS NOT 'left' AND (m.joined_at IS NULL OR m.joined_at=?3)
                   AND (m.full_name IS NULL OR m.full_name=?6)
                   AND NOT EXISTS (SELECT 1 FROM member_joins WHERE chat_id=?1 AND user_id=?2 AND joined_at>?3)
                   AND NOT EXISTS (SELECT 1 FROM member_departures WHERE chat_id=?1 AND user_id=?2 AND left_at>=?3)
                   AND NOT EXISTS (SELECT 1 FROM bans WHERE chat_id=?1 AND user_id=?2)
                   AND NOT EXISTS (SELECT 1 FROM gate_raids WHERE chat_id=?1 AND started_at<=?4
                        AND (ended_at IS NULL OR ended_at>=?3))
                   AND NOT EXISTS (SELECT 1 FROM sessions s WHERE s.chat_id=?1 AND s.user_id=?2
                        AND s.kind='direct' AND s.created_at>=?3 AND (s.status NOT IN ('pending','profile_ban_pending')
                            OR s.user_name<>?6 OR s.expires_at<=?4
                            OR EXISTS (SELECT 1 FROM join_rule_hits h WHERE h.chat_id=?1 AND h.user_id=?2
                                AND h.action='holdout' AND h.holdout_sid=s.sid)))"
                    ))?
                    .query_row(params![chat, user, joined, now, username, name], |row| Ok(profile(row)))
                    .optional()?;
                let Some(target) = target else { return Ok(None) };
                let samples = examples(&tx, chat, user, joined, now)?;
                tx.commit()?;
                Ok(Some((name, target, samples)))
            })
            .await?;
        let Some((name, target, samples)) = snapshot else {
            return Ok(None);
        };
        Ok(tokio::task::spawn_blocking(move || learn(&name, target, &samples)).await?)
    }

    pub(crate) async fn name_learning_counts(&self, chat: i64, now: i64) -> Result<Counts, DbError> {
        if chat >= 0 || now <= 0 {
            return Ok(Counts::default());
        }
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let samples = examples(&tx, chat, 0, now.saturating_add(1), now)?;
            let blocked = tx.query_row(
                "SELECT count(DISTINCT user_id) FROM sessions WHERE chat_id=?1 AND kind='direct'
                    AND status='failed' AND reason='profile_name_pattern' AND decided_at>?2 AND decided_at<=?3",
                [chat, now.saturating_sub(RETENTION), now],
                |row| row.get::<_, i64>(0),
            )?;
            tx.commit()?;
            let distinct = |include: fn(&Example) -> bool| {
                samples
                    .iter()
                    .filter(|e| include(e))
                    .map(|e| e.user)
                    .collect::<HashSet<_>>()
                    .len()
            };
            Ok(Counts {
                removed: distinct(|e| e.removed_at.is_some()),
                controls: distinct(|e| e.control),
                trusted: distinct(|e| e.trusted),
                complete: distinct(|e| e.control && e.profile.is_some()),
                complete_trusted: distinct(|e| e.trusted && e.profile.is_some()),
                blocked: blocked as usize,
            })
        })
        .await
    }
}
