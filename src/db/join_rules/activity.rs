//! Hourly group populations for exact emoji rules. These counts are not control evidence.

use std::{collections::BTreeMap, sync::Arc};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::{CONTROL_WINDOW, DAY, Db, DbError, Settings, enabled};
use crate::db::learner_features::LATEST;
use crate::join_rules::{ChatActivity, ControlFloors};

#[cfg(test)]
mod tests;

const HOUR: i64 = 3600;
const WINDOW: i64 = 72 * HOUR;
const GRACE: i64 = 120;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS join_rule_activity (
    chat_id INTEGER NOT NULL,
    hour INTEGER NOT NULL,
    sampled_at INTEGER NOT NULL CHECK(sampled_at>=0 AND sampled_at/3600=hour),
    speakers INTEGER NOT NULL CHECK(speakers>=0),
    passers INTEGER NOT NULL CHECK(passers>=0),
    PRIMARY KEY(chat_id,hour)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS join_rule_activity_hour ON join_rule_activity(hour);
CREATE TABLE IF NOT EXISTS join_rule_activity_seed (
    chat_id INTEGER PRIMARY KEY,
    first_at INTEGER NOT NULL CHECK(typeof(first_at)='integer' AND first_at>=0),
    speakers INTEGER NOT NULL CHECK(typeof(speakers)='integer' AND speakers>=0),
    passers INTEGER NOT NULL CHECK(typeof(passers)='integer' AND passers>=0)
);
INSERT INTO join_rule_activity_seed(chat_id,first_at,speakers,passers)
    SELECT 0,0,0,0 WHERE NOT EXISTS (SELECT 1 FROM join_rule_activity_seed);
";

fn floors(speakers: usize, passers: usize) -> ControlFloors {
    ControlFloors {
        baseline: speakers.div_ceil(4).clamp(10, 20),
        mature: speakers.div_ceil(6).min(passers - passers / 3).clamp(8, 30),
    }
}

fn populations(
    conn: &Connection,
    settings: &Settings,
    now: i64,
    only_chat: Option<i64>,
) -> rusqlite::Result<BTreeMap<i64, ChatActivity>> {
    let mut groups = BTreeMap::new();
    if !settings.join_rule_learning() {
        return Ok(groups);
    }
    let since = now.saturating_sub(CONTROL_WINDOW);
    let scope = if only_chat.is_some() {
        "chat_id=?2"
    } else {
        "?2 IS NULL"
    };
    let mut chats = conn.prepare_cached(&format!(
        "SELECT DISTINCT chat_id FROM learner_member_features WHERE expires_at>?1 AND chat_id<0 AND {scope}"
    ))?;
    // Event::Post already excludes bots, sender chats and service messages at capture.
    // Suppress old posts after a rejoin even when an earlier episode remains in retention.
    let mut speakers = conn.prepare_cached(&format!(
        "SELECT count(DISTINCT f.user_id)
         FROM learner_member_features f JOIN members m USING(chat_id,user_id)
         WHERE f.chat_id=?1 AND f.user_id>0 AND f.user_id NOT IN (1087968824,136817688,777000)
           AND coalesce(f.is_admin,0)=0 AND f.left_at IS NULL AND m.source IS NOT 'left' AND f.expires_at>?3
           AND f.episode=(SELECT episode FROM learner_member_features
               WHERE chat_id=f.chat_id AND user_id=f.user_id {LATEST})
           AND (m.joined_at IS NULL OR f.joined_at IS NULL OR m.joined_at<=f.joined_at)
           AND (f.first_post_at BETWEEN max(?2,coalesce(f.joined_at,m.joined_at,f.requested_at,0)) AND ?3
             OR f.last_post_at BETWEEN max(?2,coalesce(f.joined_at,m.joined_at,f.requested_at,0)) AND ?3)
           AND NOT EXISTS (SELECT 1 FROM member_joins j WHERE (j.chat_id,j.user_id)=(f.chat_id,f.user_id)
               AND j.joined_at>coalesce(f.joined_at,m.joined_at,f.first_post_at,f.last_post_at))
           AND NOT EXISTS (SELECT 1 FROM member_departures d WHERE (d.chat_id,d.user_id)=(f.chat_id,f.user_id)
               AND d.left_at>=coalesce(f.joined_at,m.joined_at,f.first_post_at,f.last_post_at))
           AND NOT EXISTS (SELECT 1 FROM bans b WHERE (b.chat_id,b.user_id)=(f.chat_id,f.user_id))"
    ))?;
    // Count the population before any role, risk or feature filtering. A pass alone
    // does not establish that the account is an eligible control.
    let mut passers = conn.prepare_cached(
        "SELECT count(DISTINCT user_id) FROM learner_passer_sessions
         WHERE chat_id=?1 AND user_id>0 AND created_at<=decided_at AND decided_at BETWEEN ?2 AND ?3",
    )?;
    for chat in chats.query_map(params![now, only_chat], |row| row.get::<_, i64>(0))? {
        let chat = chat?;
        if settings.admin_chat_id == Some(chat)
            || settings.is_profile_attribution_test_chat(chat)
            || !enabled(settings, chat)
        {
            continue;
        }
        let speakers = speakers.query_row([chat, since, now], |row| row.get::<_, i64>(0))?;
        let passers = passers.query_row([chat, since, now.saturating_sub(DAY)], |row| row.get::<_, i64>(0))?;
        groups.insert(
            chat,
            ChatActivity {
                speakers: speakers as usize,
                passers: passers as usize,
                ..ChatActivity::default()
            },
        );
    }
    Ok(groups)
}

// Deliberately include all retained episodes, without filtering on a later departure,
// ban, expiry or role. The broader population can only increase a control requirement.
fn retained(conn: &Connection, chat: i64, first: i64, now: i64) -> rusqlite::Result<(i64, i64, bool)> {
    let since = first.saturating_sub(CONTROL_WINDOW).max(1);
    let proof = first.saturating_sub(WINDOW);
    // A member's first and last posts can straddle the entire proof window. Daily
    // bounds and credits are original post times; blocked_at can be an edit time.
    let (daily, credits): (bool, bool) = conn.query_row(
        "SELECT count(*) FILTER (WHERE name IN ('chat_id','user_id','day','first_at','last_at'))=5,
                count(*) FILTER (WHERE name='credited_at')=1
         FROM pragma_table_info('learner_control_activity') WHERE type='INTEGER'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let daily_posts = if daily {
        let credit = if credits {
            "WHEN credited_at BETWEEN ?2 AND ?3 AND credited_at BETWEEN first_at AND last_at THEN credited_at"
        } else {
            ""
        };
        format!(
            "UNION ALL
             SELECT user_id,CASE WHEN first_at BETWEEN ?2 AND ?3 THEN first_at
                           {credit}
                           WHEN last_at BETWEEN ?2 AND ?3 THEN last_at END
             FROM learner_control_activity WHERE chat_id=?1 AND day BETWEEN ?2/{DAY} AND ?3/{DAY}
               AND first_at/{DAY}=day AND last_at/{DAY}=day AND first_at<=last_at"
        )
    } else {
        String::new()
    };
    let (speakers, old_post): (i64, bool) = conn
        .prepare_cached(&format!(
            "SELECT count(DISTINCT user_id),coalesce(min(at)<=?4,0) FROM (
             SELECT user_id,first_post_at AS at FROM learner_member_features
             WHERE chat_id=?1 AND first_post_at BETWEEN ?2 AND ?3
             UNION ALL
             SELECT user_id,last_post_at FROM learner_member_features
             WHERE chat_id=?1 AND last_post_at BETWEEN ?2 AND ?3
             {daily_posts}
         ) WHERE user_id>0 AND user_id NOT IN (1087968824,136817688,777000) AND typeof(at)='integer'",
        ))?
        .query_row([chat, since, now, proof], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let (passers, old_pass): (i64, bool) = conn
        .prepare_cached(
            "SELECT count(DISTINCT user_id),coalesce(min(decided_at)<=?4,0)
         FROM learner_passer_sessions WHERE chat_id=?1 AND user_id>0
           AND typeof(decided_at)='integer' AND created_at<=decided_at AND decided_at BETWEEN ?2 AND ?3",
        )?
        .query_row([chat, since, now.saturating_sub(DAY), proof], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    Ok((speakers, passers, old_post && old_pass))
}

// Chat zero is a permanent database-wide marker, independent of the 96-hour cleanup.
// Only the initial sample can establish eligibility. New groups cannot inherit it.
fn update_seed(conn: &Connection, groups: &BTreeMap<i64, ChatActivity>, anchor: i64, now: i64) -> rusqlite::Result<()> {
    let first = if anchor == 0 {
        let Some(at) = conn.query_row("SELECT min(sampled_at) FROM join_rule_activity", [], |row| {
            row.get::<_, Option<i64>>(0)
        })?
        else {
            return Ok(());
        };
        if conn.execute(
            "UPDATE join_rule_activity_seed SET first_at=?1 WHERE chat_id=0 AND first_at=0",
            [at],
        )? != 1
        {
            return Ok(());
        }
        at
    } else {
        anchor
    };
    if now >= first.saturating_add(WINDOW) {
        conn.execute("DELETE FROM join_rule_activity_seed WHERE chat_id<>0", [])?;
        return Ok(());
    }
    if first <= 0 || now < first {
        return Ok(());
    }
    for &chat in groups.keys() {
        let eligible: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM join_rule_activity WHERE chat_id=?1 AND sampled_at=?2
                AND (speakers>0 OR passers>0)) AND (?3 OR EXISTS(
                SELECT 1 FROM join_rule_activity_seed WHERE chat_id=?1 AND first_at=?2))",
            params![chat, first, anchor == 0],
            |row| row.get(0),
        )?;
        if !eligible {
            continue;
        }
        let (speakers, passers, proven) = retained(conn, chat, first, now)?;
        if anchor == 0 && !proven {
            continue;
        }
        conn.execute(
            "INSERT INTO join_rule_activity_seed(chat_id,first_at,speakers,passers) VALUES(?1,?2,?3,?4)
             ON CONFLICT(chat_id) DO UPDATE SET speakers=max(speakers,excluded.speakers),
                 passers=max(passers,excluded.passers) WHERE first_at=excluded.first_at",
            [chat, first, speakers, passers],
        )?;
    }
    Ok(())
}

impl Db {
    pub(crate) async fn sample_join_activity(&self, settings: Arc<Settings>, now: i64) -> Result<(), DbError> {
        if now <= 0 || !settings.join_rule_learning() {
            return Ok(());
        }
        self.call(move |conn| {
            let hour = now.div_euclid(HOUR);
            // The complete group set is committed atomically. Most minute ticks only probe the hour index.
            let recorded: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM join_rule_activity WHERE hour=?1)",
                [hour],
                |row| row.get(0),
            )?;
            let anchor: Option<i64> = conn
                .query_row(
                    "SELECT first_at FROM join_rule_activity_seed WHERE chat_id=0",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if recorded && anchor != Some(0) {
                return Ok(());
            }
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let groups = populations(&tx, &settings, now, None)?;
            for (&chat, activity) in &groups {
                tx.execute(
                    "INSERT INTO join_rule_activity(chat_id,hour,sampled_at,speakers,passers)
                     VALUES(?1,?2,?3,?4,?5) ON CONFLICT(chat_id,hour) DO NOTHING",
                    params![chat, hour, now, activity.speakers as i64, activity.passers as i64],
                )?;
            }
            if let Some(anchor) = anchor {
                update_seed(&tx, &groups, anchor, now)?;
            }
            tx.execute("DELETE FROM join_rule_activity WHERE hour<=?1", [hour - 96])?;
            tx.commit()
        })
        .await
    }
}

// Check the optional table before applying any relaxed floor. Do not catch SQLite
// errors: an unavailable connection or a damaged database is not a legacy schema.
fn usable_history(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT count(*)=5 FROM pragma_table_info('join_rule_activity')
         WHERE type='INTEGER' AND [notnull]=1 AND (
             (name='chat_id' AND pk=1) OR (name='hour' AND pk=2)
             OR (name IN ('sampled_at','speakers','passers') AND pk=0))",
        [],
        |row| row.get(0),
    )
}

/// Read the caller's transaction without recording observations or advancing the clock.
pub(super) fn load(
    conn: &Connection,
    settings: &Settings,
    now: i64,
    only_chat: Option<i64>,
) -> rusqlite::Result<BTreeMap<i64, ChatActivity>> {
    let mut groups = populations(conn, settings, now, only_chat)?;
    if groups.is_empty() {
        return Ok(groups);
    }
    if !usable_history(conn)? {
        tracing::warn!("using fixed control floors because join activity history is unavailable or incompatible");
        return Ok(groups);
    }
    let hour = now.div_euclid(HOUR);
    let seed_compatible: bool = conn.query_row(
        "SELECT count(*)=4 FROM pragma_table_info('join_rule_activity_seed')
         WHERE type='INTEGER' AND ((name='chat_id' AND pk=1)
            OR (name IN ('first_at','speakers','passers') AND [notnull]=1 AND pk=0))",
        [],
        |row| row.get(0),
    )?;
    let mut history = conn.prepare_cached(
        "SELECT hour,sampled_at,speakers,passers,
             typeof(hour)='integer' AND typeof(sampled_at)='integer'
             AND typeof(speakers)='integer' AND typeof(passers)='integer'
             AND sampled_at>=0 AND sampled_at/3600=hour AND speakers>=0 AND passers>=0
         FROM join_rule_activity
         WHERE chat_id=?1 AND hour>=?2 ORDER BY hour DESC",
    )?;
    'groups: for (&chat, activity) in &mut groups {
        if activity.speakers == 0 && activity.passers == 0 {
            continue;
        }
        let mut rows = history.query([chat, hour - 73])?;
        let mut peak = (activity.speakers, activity.passers);
        let mut expected = hour;
        let mut earliest = now;
        let mut continuous = true;
        let mut fresh = false;
        while let Some(row) = rows.next()? {
            // A broken row affects only this group, whether we are evaluating
            // the full list or rechecking one pending action.
            if !row.get::<_, bool>(4)? {
                tracing::warn!("using fixed control floors for invalid group activity history");
                continue 'groups;
            }
            let bucket: i64 = row.get(0)?;
            let at: i64 = row.get(1)?;
            let speakers = row.get::<_, i64>(2)? as usize;
            let passers = row.get::<_, i64>(3)? as usize;
            if !fresh {
                // A read at the hour boundary can precede the minute worker's first tick.
                if at > now
                    || (bucket != hour && (bucket != hour - 1 || now.rem_euclid(HOUR) > GRACE))
                    || speakers == 0 && passers == 0
                {
                    break;
                }
                expected = bucket;
                fresh = true;
            }
            if at >= now.saturating_sub(WINDOW) {
                peak.0 = peak.0.max(speakers);
                peak.1 = peak.1.max(passers);
            }
            if continuous && bucket == expected && (speakers != 0 || passers != 0) {
                earliest = at;
                expected -= 1;
            } else {
                continuous = false;
            }
        }
        if fresh {
            activity.target = floors(peak.0, peak.1);
            activity.hours = ((now - earliest).min(WINDOW) / HOUR) as usize;
            if activity.hours == 72 {
                activity.enforced = activity.target;
            } else if seed_compatible
                && continuous
                && let Some((speakers, passers)) = conn
                    .query_row(
                        "SELECT s.speakers,s.passers FROM join_rule_activity_seed s
                 JOIN join_rule_activity_seed origin USING(first_at)
                 WHERE origin.chat_id=0 AND s.chat_id=?1 AND s.first_at=?2 AND s.first_at>0
                   AND typeof(s.speakers)='integer' AND typeof(s.passers)='integer'
                   AND s.speakers>0 AND s.passers>0",
                        [chat, earliest],
                        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                    )
                    .optional()?
            {
                let (current_speakers, current_passers, _) = retained(conn, chat, earliest, now)?;
                activity.target = floors(
                    peak.0.max(speakers.max(current_speakers) as usize),
                    peak.1.max(passers.max(current_passers) as usize),
                );
                // Retained records can guide shadow proposals only. Enforcement still
                // requires the original floors until all 72 live hours are available.
                activity.history_since = Some(earliest);
            }
        }
    }
    Ok(groups)
}
