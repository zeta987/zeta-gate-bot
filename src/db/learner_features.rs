//! Learner v7. This storage never receives raw profile or message text.

mod decision;

use std::collections::{BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::feature_rules::{Change, Outcome, Work, snapshot};
use super::join_rules::JOIN_PROFILE_MAX_AGE;
use super::{Db, DbError};
use crate::config::Settings;
use crate::feature_rules::new_account;
use crate::learner_features::{
    Behaviour, DAY, Event, Identity, LookupKind, Profile, Request, Stats, Window, enabled, hashed,
};

pub(super) const RETENTION: i64 = 30 * DAY;
const CLAIM_COOLDOWN: i64 = 600;
const SAMPLE_ACTIVITY: i64 = 14 * DAY;

// Older msg_flags do not establish whether a post contained a destination.
// Store per-day evidence without retaining any message or destination.
pub(super) const CONTROL_ACTIVITY: &str = "
CREATE TABLE IF NOT EXISTS learner_control_activity (
    chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, episode INTEGER NOT NULL, day INTEGER NOT NULL,
    first_at INTEGER, last_at INTEGER, blocked_at INTEGER, credited_at INTEGER,
    CHECK((first_at IS NULL AND last_at IS NULL AND blocked_at IS NOT NULL) OR
          (first_at IS NOT NULL AND last_at IS NOT NULL AND first_at<=last_at)),
    PRIMARY KEY(chat_id,user_id,episode,day),
    FOREIGN KEY(chat_id,user_id,episode) REFERENCES learner_member_features(chat_id,user_id,episode) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS learner_control_activity_day ON learner_control_activity(day);
";

pub(crate) struct ProfileClaim {
    previous_sample_claim_at: Option<i64>,
}

fn record_activity(
    conn: &Connection,
    (chat, user, episode): (i64, i64, i64),
    time: i64,
    clean: bool,
    credited: bool,
) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO learner_control_activity
         (chat_id,user_id,episode,day,first_at,last_at,blocked_at,credited_at)
         VALUES(?1,?2,?3,?4,?5,?5,?6,?7)
         ON CONFLICT(chat_id,user_id,episode,day) DO UPDATE SET
            first_at=coalesce(min(first_at,?5),first_at,?5),
            last_at=coalesce(max(last_at,?5),last_at,?5),
            blocked_at=coalesce(max(blocked_at,?6),blocked_at,?6),
            credited_at=coalesce(max(credited_at,?7),credited_at,?7)",
    )?
    .execute(params![
        chat,
        user,
        episode,
        time.div_euclid(DAY),
        clean.then_some(time),
        (!clean).then_some(time),
        (clean && credited).then_some(time)
    ])?;
    Ok(())
}

pub(super) const V7: &str = "
CREATE TABLE IF NOT EXISTS learner_feature_chat_keys (
    chat_id INTEGER PRIMARY KEY, secret BLOB NOT NULL CHECK(length(secret)=32), created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS learner_member_features (
    chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, episode INTEGER NOT NULL,
    joined_at INTEGER, requested_at INTEGER, first_post_at INTEGER, left_at INTEGER,
    leave_kind TEXT CHECK(leave_kind IN ('left','kicked','unknown')),
    leave_detail TEXT,
    name_script TEXT, name_styled INTEGER, has_username INTEGER, is_premium INTEGER,
    identity_at INTEGER, is_admin INTEGER,
    photo_bucket TEXT, avatar_hmac TEXT, bio_flags INTEGER, bio_hmac TEXT,
    join_bio_known INTEGER NOT NULL DEFAULT 0, join_bio_hmac TEXT,
    bio_has_confirmed_destination INTEGER, bio_changed_since_join INTEGER,
    dest_hmacs TEXT, pchat_flags INTEGER,
    join_post_bkt INTEGER, min_edit_age_bkt INTEGER, edit_count_bkt INTEGER,
    post_leave_bkt INTEGER, msg_flags INTEGER NOT NULL DEFAULT 0,
    verified INTEGER NOT NULL DEFAULT 0, flagged_at INTEGER, actioned_at INTEGER,
    outcome TEXT NOT NULL DEFAULT 'none' CHECK(outcome IN ('none','confirmed_ad','admin_kick','admin_ban')),
    outcome_at INTEGER, reversed_at INTEGER, frozen_at INTEGER, native_actor_is_bot INTEGER,
    profile_claimed_at INTEGER, profile_fetched_at INTEGER,
    expires_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
    PRIMARY KEY(chat_id,user_id,episode)
);
CREATE INDEX IF NOT EXISTS learner_features_chat_post ON learner_member_features(chat_id,first_post_at);
CREATE INDEX IF NOT EXISTS learner_features_post ON learner_member_features(first_post_at);
CREATE INDEX IF NOT EXISTS learner_features_outcome ON learner_member_features(outcome_at);
CREATE INDEX IF NOT EXISTS learner_features_expiry ON learner_member_features(expires_at);
CREATE TABLE IF NOT EXISTS learner_feature_reversals (
    chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, at INTEGER NOT NULL, min_age INTEGER NOT NULL,
    PRIMARY KEY(chat_id,user_id,at,min_age)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS learner_feature_reversals_age ON learner_feature_reversals(at);
CREATE TABLE IF NOT EXISTS learner_feature_removals (
    chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, episode INTEGER NOT NULL, at INTEGER NOT NULL,
    PRIMARY KEY(chat_id,user_id,episode),
    FOREIGN KEY(chat_id,user_id,episode) REFERENCES learner_member_features(chat_id,user_id,episode) ON DELETE CASCADE
) WITHOUT ROWID;
-- Historical outcomes need an independently captured exit with matching provenance.
CREATE VIEW IF NOT EXISTS learner_feature_positive_evidence AS
SELECT f.chat_id,f.user_id,f.episode FROM learner_member_features f
WHERE f.outcome='confirmed_ad' OR (f.outcome IN ('admin_ban','admin_kick') AND (
    EXISTS (SELECT 1 FROM learner_feature_removals r
            WHERE (r.chat_id,r.user_id,r.episode,r.at)=(f.chat_id,f.user_id,f.episode,f.outcome_at))
    OR (f.left_at=f.outcome_at AND f.leave_kind='kicked'
        AND (f.outcome='admin_ban' AND f.leave_detail='admin_ban'
             OR f.outcome='admin_kick' AND f.leave_detail='bot_ban'))
));
";

const ROW: &str = "chat_id=?1 AND user_id=?2 AND episode=?3";
pub(super) const LATEST: &str =
    "ORDER BY coalesce(joined_at,requested_at,first_post_at,left_at,updated_at) DESC, episode DESC LIMIT 1";

const V9: &str = "
ALTER TABLE learner_member_features ADD COLUMN last_post_at INTEGER;
ALTER TABLE learner_member_features ADD COLUMN profile_fetch_kind TEXT;
ALTER TABLE learner_member_features ADD COLUMN profile_sampled_at INTEGER;
CREATE INDEX learner_features_last_post ON learner_member_features(last_post_at);
CREATE TABLE IF NOT EXISTS learner_profile_lookups (
    member_hmac TEXT NOT NULL, attempted_at INTEGER NOT NULL, kind TEXT NOT NULL,
    PRIMARY KEY(member_hmac,attempted_at)
);
CREATE INDEX IF NOT EXISTS learner_profile_lookups_age ON learner_profile_lookups(attempted_at);
";

pub(super) fn migrate_v9(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(V9)?;
    // Preserve the cooldown when a legacy episode expires before its last lookup does.
    // V8 did not record the trigger, so these entries are absent from per-kind counts.
    let mut stmt = conn.prepare(
        "SELECT chat_id,user_id,max(coalesce(profile_claimed_at,profile_fetched_at)) AS latest
        FROM learner_member_features GROUP BY chat_id,user_id HAVING latest>unixepoch()-?1",
    )?;
    let mut rows = stmt.query([RETENTION])?;
    while let Some(row) = rows.next()? {
        let (chat, user, at) = (row.get(0)?, row.get::<_, i64>(1)?, row.get(2)?);
        let key = ensure_chat_key(conn, chat, at)?;
        conn.execute(
            "INSERT OR IGNORE INTO learner_profile_lookups VALUES(?1,?2,'legacy')",
            params![hashed(&key, b"profile-member", &user.to_string()), at],
        )?;
    }
    Ok(())
}

pub(super) fn migrate_v10(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "ALTER TABLE learner_member_features ADD COLUMN direct_gate_at INTEGER;
        ALTER TABLE learner_member_features ADD COLUMN direct_gate_raid INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE learner_member_features ADD COLUMN raid_profile_queued_at INTEGER;
        ALTER TABLE learner_member_features ADD COLUMN join_profile_fetched_at INTEGER;
        ALTER TABLE learner_member_features ADD COLUMN join_avatar_hmac TEXT;
        ALTER TABLE learner_member_features ADD COLUMN join_photo_bucket TEXT;
        ALTER TABLE learner_member_features ADD COLUMN join_bio_flags INTEGER;
        ALTER TABLE learner_member_features ADD COLUMN join_bio_has_confirmed_destination INTEGER;
        ALTER TABLE learner_member_features ADD COLUMN join_pchat_flags INTEGER;
        ALTER TABLE learner_member_features ADD COLUMN join_is_premium INTEGER;
        ALTER TABLE learner_member_features ADD COLUMN join_name_script TEXT;
        ALTER TABLE learner_member_features ADD COLUMN join_name_styled INTEGER;
        ALTER TABLE learner_member_features ADD COLUMN join_has_username INTEGER;
        ALTER TABLE learner_member_features ADD COLUMN is_new_account INTEGER;
        CREATE INDEX IF NOT EXISTS learner_features_direct_gate ON learner_member_features(direct_gate_at)
            WHERE direct_gate_at IS NOT NULL;
        CREATE INDEX IF NOT EXISTS learner_features_raid_profile_queue
            ON learner_member_features(chat_id,raid_profile_queued_at) WHERE raid_profile_queued_at IS NOT NULL;",
    )
}

pub(super) fn migrate_join_profile_claim(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("ALTER TABLE learner_member_features ADD COLUMN join_profile_claimed_at INTEGER;")
}

pub(super) fn chat_key(conn: &Connection, chat: i64) -> rusqlite::Result<Option<Vec<u8>>> {
    conn.query_row(
        "SELECT secret FROM learner_feature_chat_keys WHERE chat_id=?1",
        [chat],
        |r| r.get(0),
    )
    .optional()
}

pub(super) fn ensure_chat_key(conn: &Connection, chat: i64, now: i64) -> rusqlite::Result<Vec<u8>> {
    if let Some(key) = chat_key(conn, chat)? {
        return Ok(key);
    }
    let mut key = [0; 32];
    getrandom::fill(&mut key)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(std::io::Error::other(e.to_string()).into()))?;
    conn.execute(
        "INSERT INTO learner_feature_chat_keys VALUES(?1,?2,?3)",
        params![chat, key.as_slice(), now],
    )?;
    Ok(key.to_vec())
}

fn recently_looked_up(conn: &Connection, key: &[u8], user: i64, now: i64, kind: LookupKind) -> rusqlite::Result<bool> {
    // Only daily sampling shares the follow-up cooldown. Never suppress first-post capture.
    let control = matches!(kind, LookupKind::Sample(_)).then(|| super::name_controls::control_key(key, user));
    conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM learner_profile_lookups
                       WHERE member_hmac IN (?1,?3) AND attempted_at>?2 AND kind<>'join')",
    )?
    .query_row(
        params![
            hashed(key, b"profile-member", &user.to_string()),
            now - RETENTION,
            control
        ],
        |r| r.get(0),
    )
}

fn times(conn: &Connection, chat: i64, user: i64, episode: i64, at: i64) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "UPDATE learner_member_features SET
            updated_at=max(updated_at,?4),
            expires_at=(CASE WHEN left_at IS NULL AND outcome_at IS NULL AND reversed_at IS NULL
                THEN CASE WHEN joined_at IS NULL AND first_post_at IS NULL AND requested_at IS NOT NULL
                    THEN requested_at ELSE max(updated_at,?4) END
                ELSE max(coalesce(left_at,0),coalesce(outcome_at,0),coalesce(reversed_at,0)) END)+?5
            WHERE {ROW}"
        ),
        params![chat, user, episode, at, RETENTION],
    )?;
    Ok(())
}

fn recalculate_buckets(conn: &Connection, chat: i64, user: i64, episode: i64) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "UPDATE learner_member_features SET
            join_post_bkt=CASE
                WHEN first_post_at>=joined_at THEN 1+(first_post_at-joined_at>600)+(first_post_at-joined_at>3600)
            END,
            post_leave_bkt=CASE
                WHEN leave_detail='voluntary' AND left_at>=first_post_at
                    THEN 1+(left_at-first_post_at>60)+(left_at-first_post_at>600)
            END
            WHERE {ROW} AND frozen_at IS NULL"
        ),
        params![chat, user, episode],
    )?;
    Ok(())
}

fn name_emoji_hmac(
    conn: &Connection,
    chat: i64,
    at: i64,
    identity: Option<&Identity>,
) -> rusqlite::Result<Option<String>> {
    match identity.and_then(|i| i.name_emoji.as_deref()) {
        None => Ok(None),
        Some("") => Ok(Some(String::new())),
        Some(sequence) => {
            let key = ensure_chat_key(conn, chat, at)?;
            Ok(Some(crate::learner_features::emoji::name_digest(&key, sequence)))
        }
    }
}

fn set_identity(
    conn: &Connection,
    (chat, user, episode): (i64, i64, i64),
    at: i64,
    identity: &Identity,
    cutoff: i64,
    refresh_after: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "UPDATE learner_member_features SET
            name_script=?5,name_styled=?6,has_username=?7,is_premium=?8,name_kind=?9,identity_at=?4,is_new_account=?10
            WHERE {ROW} AND frozen_at IS NULL AND (identity_at IS NULL OR identity_at<=?11)"
        ),
        params![
            chat,
            user,
            episode,
            at,
            identity.script,
            identity.styled,
            identity.username,
            identity.premium,
            identity.name_kind,
            new_account(user, cutoff),
            refresh_after
        ],
    )?;
    Ok(())
}

fn episode_for(conn: &Connection, chat: i64, user: i64, at: i64, event: &Event) -> rusqlite::Result<Option<i64>> {
    let filter = match event {
        // A membership transition can precede delivery of the previous leave. Its date
        // identifies a new join regardless of whether we have processed that leave yet.
        Event::Join { .. } => {
            "AND (joined_at=?3 OR (joined_at IS NULL
            AND coalesce(requested_at,0)<=?3 AND (left_at IS NULL OR ?3<=left_at)
            AND (frozen_at IS NULL OR ?3<=frozen_at)))"
        }
        Event::Request { .. } => {
            "AND (joined_at IS NULL OR ?3<=joined_at)
            AND (left_at IS NULL OR ?3<left_at) AND (frozen_at IS NULL OR ?3<frozen_at)"
        }
        Event::Post { .. } => {
            "AND coalesce(joined_at,requested_at,0)<=?3
            AND (left_at IS NULL OR ?3<=left_at OR frozen_at IS NOT NULL)"
        }
        _ => "AND coalesce(joined_at,requested_at,0)<=?3",
    };
    let candidate = conn
        .query_row(
            &format!(
                "SELECT episode FROM learner_member_features
                WHERE chat_id=?1 AND user_id=?2
                  {filter}
                ORDER BY (?4 AND joined_at=?3) DESC,
                  coalesce(joined_at,requested_at,first_post_at,left_at,updated_at) DESC, episode DESC LIMIT 1"
            ),
            params![chat, user, at, matches!(event, Event::Join { .. })],
            |r| r.get(0),
        )
        .optional()?;
    if candidate.is_some() || matches!(event, Event::Role(_) | Event::Outcome("confirmed_ad") | Event::NotAd) {
        return Ok(candidate);
    }
    insert_episode(conn, chat, user, at).map(Some)
}

fn insert_episode(conn: &Connection, chat: i64, user: i64, at: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "INSERT INTO learner_member_features (chat_id,user_id,episode,updated_at,expires_at)
         VALUES(?1,?2, (SELECT coalesce(max(episode),0)+1 FROM learner_member_features WHERE chat_id=?1 AND user_id=?2),
                ?3,?4) RETURNING episode",
        params![chat, user, at, at.saturating_add(RETENTION)],
        |r| r.get(0),
    )
}

fn native_removal(conn: &Connection, chat: i64, user: i64, at: i64) -> rusqlite::Result<Option<(i64, i64, bool)>> {
    conn.query_row(
        "WITH removals AS (
             SELECT r.episode,r.at AS removed_at,f.reversed_at FROM learner_feature_removals r
             JOIN learner_member_features f USING(chat_id,user_id,episode)
             WHERE r.chat_id=?1 AND r.user_id=?2 AND r.at<=?3
             UNION ALL
             SELECT episode,left_at AS removed_at,reversed_at FROM learner_member_features
             WHERE chat_id=?1 AND user_id=?2 AND leave_kind='kicked' AND left_at<=?3
               AND leave_detail IN ('admin_ban','bot_ban','gate_temp_ban')
         )
         SELECT r.episode,r.removed_at,r.reversed_at IS NOT NULL FROM removals r
         WHERE NOT EXISTS (
             SELECT 1 FROM learner_member_features n WHERE n.chat_id=?1 AND n.user_id=?2
             AND (n.joined_at,n.episode)>(r.removed_at,r.episode) AND n.joined_at<?3
         )
         ORDER BY r.removed_at DESC,r.episode DESC LIMIT 1",
        params![chat, user, at],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()
}

fn following_reversal(
    conn: &Connection,
    chat: i64,
    user: i64,
    episode: i64,
    at: i64,
    moderator_removal: bool,
) -> rusqlite::Result<Option<i64>> {
    let mut statement = conn.prepare_cached(
        "SELECT at,min_age FROM learner_feature_reversals WHERE chat_id=?1 AND user_id=?2 AND at>=?3 ORDER BY at",
    )?;
    let mut rows = statement.query(params![chat, user, at])?;
    while let Some(row) = rows.next()? {
        let reversed_at = row.get::<_, i64>(0)?;
        let min_age = row.get::<_, i64>(1)?;
        let cutoff = reversed_at.saturating_sub(min_age);
        if min_age == 0
            || (moderator_removal
                && at <= cutoff
                && native_removal(conn, chat, user, reversed_at)?
                    .is_some_and(|(removed_episode, removed_at, _)| removed_episode == episode && removed_at <= cutoff))
        {
            return Ok(Some(reversed_at));
        }
    }
    Ok(None)
}

fn record_reversal(conn: &Connection, chat: i64, user: i64, at: i64, min_age: i64) -> rusqlite::Result<bool> {
    let inserted = conn.execute(
        "INSERT OR IGNORE INTO learner_feature_reversals(chat_id,user_id,at,min_age) VALUES (?1,?2,?3,?4)",
        params![chat, user, at, min_age],
    )? == 1;
    if !inserted {
        return Ok(false);
    }
    let cutoff = at.saturating_sub(min_age);
    let episode = if min_age == 0 {
        None
    } else {
        // A rejoin in the same Telegram second can follow an unban. Use the earlier
        // episode's removal and retain native kick/unban pairs only seconds apart.
        let Some((episode, _, _)) = native_removal(conn, chat, user, at)?
            .filter(|&(_, removed_at, reversed)| removed_at <= cutoff && !reversed)
        else {
            return Ok(false);
        };
        Some(episode)
    };
    let changed = conn.execute(
        "UPDATE learner_member_features SET reversed_at=?3,updated_at=max(updated_at,?3),expires_at=max(expires_at,?3+?6)
         WHERE chat_id=?1 AND user_id=?2 AND reversed_at IS NULL AND outcome_at<=?4
           AND (?5 IS NULL OR episode=?5 AND outcome IN ('admin_kick','admin_ban')
                AND EXISTS (SELECT 1 FROM learner_feature_positive_evidence e
                            WHERE (e.chat_id,e.user_id,e.episode)=(?1,?2,?5)))",
        params![chat, user, at, cutoff, episode, RETENTION],
    )?;
    Ok(changed > 0 || episode.is_none())
}

impl Db {
    // A formatting-only edit may have the same digest. It invalidates the
    // short-message evidence without creating a second moderation observation.
    pub(crate) async fn block_control_edit(&self, chat: i64, user: i64, post_at: i64, at: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let episode = tx
                .query_row(
                    "SELECT episode FROM learner_member_features
                 WHERE chat_id=?1 AND user_id=?2 AND first_post_at<=?3 AND coalesce(last_post_at,first_post_at)>=?3
                   AND coalesce(joined_at,requested_at,first_post_at)<=?3 AND (left_at IS NULL OR left_at>=?3)
                   AND expires_at>?4 AND frozen_at IS NULL ORDER BY episode DESC LIMIT 1",
                    params![chat, user, post_at, at],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(episode) = episode {
                record_activity(&tx, (chat, user, episode), at.max(post_at), false, false)?;
            }
            tx.commit()
        })
        .await
    }

    pub(crate) async fn feature_key(&self, chat: i64, now: i64, proposed: [u8; 32]) -> Result<Vec<u8>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT OR IGNORE INTO learner_feature_chat_keys VALUES(?1,?2,?3)",
                params![chat, proposed.as_slice(), now],
            )?;
            let key = tx.query_row(
                "SELECT secret FROM learner_feature_chat_keys WHERE chat_id=?1",
                [chat],
                |r| r.get(0),
            )?;
            tx.commit()?;
            Ok(key)
        })
        .await
    }

    pub(crate) async fn feature_event(
        &self,
        chat: i64,
        user: i64,
        at: i64,
        event: Event,
        signals: bool,
        new_account_cutoff: i64,
    ) -> Result<Option<Request>, DbError> {
        self.capture_event(chat, user, at, event, Some(signals), new_account_cutoff)
            .await
    }

    pub(crate) async fn capture_join_rule_event(
        &self,
        chat: i64,
        user: i64,
        at: i64,
        event: Event,
        new_account_cutoff: i64,
    ) -> Result<Option<Request>, DbError> {
        self.capture_event(chat, user, at, event, None, new_account_cutoff)
            .await
    }

    // None keeps episode evidence available to the local join miner without evaluating feature rules.
    async fn capture_event(
        &self,
        chat: i64,
        user: i64,
        at: i64,
        event: Event,
        signals: Option<bool>,
        new_account_cutoff: i64,
    ) -> Result<Option<Request>, DbError> {
        let work = signals.map(|_| self.feature_work.clone());
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let event_at = match &event {
                Event::Post { behaviour, .. } => behaviour.post_at,
                _ => at,
            };
            let mut change = Change {
                chat, user, snapshot: None, at, signals: signals.unwrap_or_default(), new_account_cutoff,
                confirmed: false, compare_avatar_peers: false,
                outcome: matches!(event, Event::Legit | Event::NotAd).then_some(Outcome::Cleared),
            };
            if let Event::Reverse { min_age } = &event {
                let cleared = record_reversal(&tx, chat, user, at, *min_age)?;
                tx.commit()?;
                if cleared && let Some(work) = work {
                    change.outcome = Some(Outcome::Cleared);
                    let _ = work.send(Work::Changed(change));
                }
                return Ok(None);
            }
            let episode = episode_for(&tx, chat, user, event_at, &event)?;
            let changed_inputs = matches!(event, Event::Join { .. } | Event::Post { .. } | Event::Request { .. }
                | Event::Refresh { .. } | Event::Leave { .. } | Event::Outcome(_));
            let Some(episode) = episode else {
                tx.commit()?;
                if change.outcome.is_some() && let Some(work) = work {
                    let _ = work.send(Work::Changed(change));
                }
                return Ok(None)
            };
            let update = |sql: &str, args: &[&dyn rusqlite::ToSql]| {
                tx.execute(&format!("UPDATE learner_member_features SET {sql} WHERE {ROW}"), args)
            };
            let mut kind = None;
            match event {
                Event::Join { identity, admin } => {
                    let emoji = name_emoji_hmac(&tx, chat, at, Some(&identity))?;
                    let trigger: bool = tx.query_row(&format!("SELECT joined_at IS NULL AND
                        first_post_at IS NOT NULL AND frozen_at IS NULL
                        FROM learner_member_features WHERE {ROW}"), params![chat,user,episode], |r| r.get(0))?;
                    kind = trigger.then_some(LookupKind::Pointer);
                    update("joined_at=min(coalesce(joined_at,?4),?4), is_admin=?5,
                        join_is_premium=coalesce(join_is_premium,?6), join_name_script=coalesce(join_name_script,?7),
                        join_name_styled=coalesce(join_name_styled,?8), join_has_username=coalesce(join_has_username,?9),
                        join_name_kind=CASE WHEN joined_at IS NULL THEN ?10 ELSE join_name_kind END,
                        join_name_emoji_hmac=CASE WHEN joined_at IS NULL THEN ?11 ELSE join_name_emoji_hmac END",
                        &[&chat,&user,&episode,&at,&admin,&identity.premium,&identity.script,&identity.styled,
                            &identity.username,&identity.name_kind,&emoji])?;
                    set_identity(&tx, (chat,user,episode), at, &identity, new_account_cutoff, at-600)?;
                    recalculate_buckets(&tx, chat, user, episode)?;
                }
                Event::Request { identity, bio } => {
                    tx.execute(&format!("UPDATE learner_member_features SET
                          requested_at=min(coalesce(requested_at,?4),?4),
                          join_bio_hmac=CASE WHEN join_bio_known=0 AND ?5 THEN ?6 ELSE join_bio_hmac END,
                          join_bio_known=join_bio_known OR ?5,
                          bio_flags=coalesce(bio_flags,?7),
                          bio_hmac=CASE WHEN bio_flags IS NULL THEN ?6 ELSE bio_hmac END
                          WHERE {ROW} AND frozen_at IS NULL"),
                        params![chat,user,episode,at,bio.is_some(),bio.as_ref().and_then(|b| b.hmac.as_deref()),
                            bio.as_ref().map(|b| b.flags)])?;
                    set_identity(&tx, (chat,user,episode), at, &identity, new_account_cutoff, at-600)?;
                }
                Event::Role(admin) => {
                    update("is_admin=?4", &[&chat,&user,&episode,&admin])?;
                }
                Event::Refresh { identity, profile } => {
                    set_identity(&tx, (chat,user,episode), at, &identity, new_account_cutoff, at-600)?;
                    if let Some(profile) = profile {
                        let updated = tx.execute(&format!("UPDATE learner_member_features SET
                            join_bio_hmac=CASE WHEN join_bio_known=0 AND (?5 IS NOT NULL OR (?4&1)=0)
                                THEN ?5 ELSE join_bio_hmac END,
                            join_bio_known=join_bio_known OR (?5 IS NOT NULL OR coalesce((?4&1)=0,0)),
                            bio_hmac=CASE WHEN bio_flags IS NULL THEN ?5 ELSE bio_hmac END,
                            bio_flags=coalesce(bio_flags,?4),
                            bio_has_confirmed_destination=coalesce(bio_has_confirmed_destination,?6),
                            pchat_flags=coalesce(pchat_flags,?7),dest_hmacs=coalesce(dest_hmacs,?8)
                            WHERE {ROW} AND frozen_at IS NULL"),
                            params![chat,user,episode,profile.bio.as_ref().map(|b| b.flags),
                                profile.bio.and_then(|b| b.hmac),profile.confirmed,profile.channel_flags,profile.destinations])?;
                        change.confirmed = updated > 0 && profile.confirmed_signal;
                    }
                }
                Event::Verified => {
                    update("verified=1", &[&chat,&user,&episode])?;
                }
                Event::Post { identity, behaviour: Behaviour { post_at, edit_age, flags, pointer, flagged, silent, control_post, credited } } => {
                    let first = tx.query_row(
                        &format!("SELECT first_post_at IS NULL FROM learner_member_features WHERE {ROW} AND frozen_at IS NULL"),
                        params![chat,user,episode], |r| r.get::<_, bool>(0),
                    ).optional()?;
                    if let Some(first) = first {
                        let edit_bucket = edit_age.map(|age| if age <= 60 { 1 } else if age <= 600 { 2 } else { 3 });
                        tx.execute(&format!("UPDATE learner_member_features SET
                             first_post_at=min(coalesce(first_post_at,?4),?4),
                             last_post_at=max(coalesce(last_post_at,first_post_at,?4),?4),
                             min_edit_age_bkt=CASE WHEN ?5 IS NOT NULL THEN min(coalesce(min_edit_age_bkt,?5),?5)
                                 ELSE min_edit_age_bkt END,
                             edit_count_bkt=min(coalesce(edit_count_bkt,0)+(?5 IS NOT NULL),4),
                             msg_flags=msg_flags|?6, flagged_at=CASE WHEN ?7 THEN coalesce(flagged_at,?8) ELSE flagged_at END
                             WHERE {ROW}"),
                            params![chat,user,episode,post_at,edit_bucket,flags,flagged,at])?;
                        set_identity(&tx, (chat,user,episode), at, &identity, new_account_cutoff, at-600)?;
                        recalculate_buckets(&tx, chat, user, episode)?;
                        if let Some(clean) = control_post {
                            let time = if clean { post_at } else { at };
                            record_activity(&tx, (chat,user,episode), time, clean, credited)?;
                        }
                        kind = if first && silent {
                            Some(LookupKind::FirstPost)
                        } else {
                            (first || pointer).then_some(LookupKind::Pointer)
                        };
                    }
                }
                Event::Leave { kind, detail, admin } => {
                    tx.execute(&format!("UPDATE learner_member_features SET left_at=?4,leave_kind=?5,leave_detail=?6
                        WHERE {ROW} AND (left_at IS NULL OR left_at<?4)"), params![chat,user,episode,at,kind,detail])?;
                    if admin {
                        update("is_admin=1", &[&chat,&user,&episode])?;
                    }
                    recalculate_buckets(&tx, chat, user, episode)?;
                }
                Event::Action { freeze } => {
                    update("actioned_at=coalesce(actioned_at,?4),
                            frozen_at=CASE WHEN ?5 THEN coalesce(frozen_at,?4) ELSE frozen_at END",
                        &[&chat,&user,&episode,&at,&freeze])?;
                }
                Event::NativeBotBan => {
                    update("actioned_at=coalesce(actioned_at,?4),frozen_at=coalesce(frozen_at,?4),native_actor_is_bot=1",
                        &[&chat,&user,&episode,&at])?;
                }
                Event::Legit => {
                    update("flagged_at=coalesce(flagged_at,?4),actioned_at=coalesce(actioned_at,?4)",
                        &[&chat,&user,&episode,&at])?;
                }
                Event::NotAd | Event::Reverse { .. } => {}
                Event::Outcome(outcome) => {
                    let admin = tx.query_row(&format!("UPDATE learner_member_features SET
                        outcome=?5,outcome_at=?4,frozen_at=coalesce(frozen_at,?4),actioned_at=coalesce(actioned_at,?4),
                        native_actor_is_bot=CASE WHEN ?5='admin_ban' THEN 0 ELSE native_actor_is_bot END
                        WHERE {ROW} AND outcome='none' RETURNING coalesce(is_admin,0)"),
                        params![chat,user,episode,at,outcome], |row| row.get::<_, bool>(0)).optional()?;
                    let Some(admin) = admin else {
                        return Ok(None);
                    };
                    // These recorder paths check actual membership and moderator attribution
                    // before supplying an outcome. Imported labels have no such marker.
                    let moderator_removal = matches!(outcome, "admin_kick" | "admin_ban");
                    if moderator_removal {
                        tx.execute("INSERT INTO learner_feature_removals (chat_id,user_id,episode,at) VALUES(?1,?2,?3,?4)",
                            params![chat,user,episode,at])?;
                    }
                    if let Some(reversed_at) = following_reversal(&tx, chat, user, episode, at, moderator_removal)? {
                        update("reversed_at=?4,updated_at=max(updated_at,?4)", &[&chat,&user,&episode,&reversed_at])?;
                        change.at = reversed_at;
                        change.outcome = (!admin).then_some(Outcome::Cleared);
                    } else {
                        change.compare_avatar_peers = !admin;
                        change.outcome = (!admin).then_some(Outcome::Positive);
                        kind = Some(LookupKind::Outcome);
                    }
                }
            }
            times(&tx, chat, user, episode, at)?;
            if work.is_some() && changed_inputs && !matches!(change.outcome, Some(Outcome::Cleared)) {
                change.snapshot = snapshot(&tx, chat, user, episode, at);
            }
            tx.commit()?;
            if (change.snapshot.is_some() || change.outcome.is_some()) && let Some(work) = work {
                let _ = work.send(Work::Changed(change));
            }
            Ok(kind.map(|kind| Request { chat, user, episode, kind }))
        }).await
    }

    pub(crate) async fn record_direct_gate(
        &self,
        chat: i64,
        user: i64,
        at: i64,
        raid: bool,
        queue_at: Option<i64>,
    ) -> Result<Option<Request>, DbError> {
        self.record_direct_gate_with_priority(chat, user, at, raid, queue_at, false)
            .await
    }

    pub(crate) async fn record_direct_gate_with_priority(
        &self,
        chat: i64,
        user: i64,
        at: i64,
        raid: bool,
        queue_at: Option<i64>,
        priority: bool,
    ) -> Result<Option<Request>, DbError> {
        self.call(move |conn| {
            // Reserve the sample with the join record so a restart cannot reset the per-chat cap.
            let join = conn
                .query_row(
                    "UPDATE learner_member_features SET direct_gate_at=?3,direct_gate_raid=?4,
                        raid_profile_queued_at=CASE WHEN ?4 AND ?5 IS NOT NULL AND NOT ?6 AND user_id%5=0 AND (
                            SELECT count(*) FROM learner_member_features
                            WHERE chat_id=?1 AND raid_profile_queued_at>?5-60 AND raid_profile_queued_at<=?5
                        )<12 THEN ?5 END
                    WHERE chat_id=?1 AND user_id=?2 AND joined_at=?3 AND direct_gate_at IS NULL
                    RETURNING episode, ?5 IS NOT NULL AND (?6 OR NOT ?4 OR raid_profile_queued_at IS NOT NULL)",
                    params![chat, user, at, raid, queue_at, priority],
                    |row| Ok((row.get(0)?, row.get::<_, bool>(1)?)),
                )
                .optional()?;
            Ok(join.and_then(|(episode, enqueue)| {
                enqueue.then_some(Request {
                    chat,
                    user,
                    episode,
                    kind: LookupKind::Join,
                })
            }))
        })
        .await
    }

    // Check wide requests before the live membership check, then recheck and
    // record an attempt together only when the worker is ready to fetch.
    pub(crate) async fn claim_profile(
        &self,
        request: Request,
        now: i64,
        record: bool,
    ) -> Result<Option<ProfileClaim>, DbError> {
        let Request {
            chat,
            user,
            episode,
            kind,
        } = request;
        if matches!(kind, LookupKind::NameControl(_) | LookupKind::Control(_))
            || matches!(kind, LookupKind::Sample(day) if day != now.div_euclid(DAY))
        {
            return Ok(None);
        }
        let history = match kind {
            LookupKind::FirstPost | LookupKind::Sample(_) => RETENTION,
            _ => DAY,
        };
        let claim_history = if kind == LookupKind::Pointer {
            CLAIM_COOLDOWN
        } else {
            history
        };
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(if record {
                TransactionBehavior::Immediate
            } else {
                TransactionBehavior::Deferred
            })?;
            let eligible = tx.query_row(&format!(
                "SELECT EXISTS (
                    SELECT 1 FROM learner_member_features f
                    JOIN learner_member_features latest ON (latest.chat_id,latest.user_id)=(f.chat_id,f.user_id)
                        AND latest.episode=(SELECT episode FROM learner_member_features
                            WHERE chat_id=:chat AND user_id=:user {LATEST})
                    LEFT JOIN member_meta m ON (m.chat_id,m.user_id)=(f.chat_id,f.user_id)
                    LEFT JOIN members member ON (member.chat_id,member.user_id)=(f.chat_id,f.user_id)
                    WHERE f.chat_id=:chat AND f.user_id=:user AND f.episode=:episode AND f.expires_at>:now
                      AND coalesce(f.is_admin,0)=0 AND coalesce(latest.is_admin,0)=0
                      AND CASE WHEN :kind='outcome' THEN
                          f.reversed_at IS NULL AND (f.profile_claimed_at IS NULL OR f.profile_fetch_kind='join')
                          AND EXISTS (SELECT 1 FROM learner_feature_positive_evidence e
                                      WHERE (e.chat_id,e.user_id,e.episode)=(f.chat_id,f.user_id,f.episode))
                      WHEN :kind='join' THEN f.episode=latest.episode AND f.direct_gate_at<=:now
                          AND f.join_profile_claimed_at IS NULL AND f.join_profile_fetched_at IS NULL
                      ELSE
                          f.episode=latest.episode AND f.frozen_at IS NULL AND CASE :kind
                              WHEN 'pointer' THEN f.is_admin=0 AND f.joined_at BETWEEN :week_ago AND :now
                                  AND NOT coalesce(m.approved,0) AND coalesce(m.clean_msgs,0)<3
                              WHEN 'first_post' THEN f.first_post_at IS NOT NULL AND f.left_at IS NULL
                                  AND f.outcome='none' AND NOT coalesce(m.approved,0)
                              WHEN 'sample' THEN f.left_at IS NULL AND f.outcome='none' AND coalesce(member.source,'')<>'left'
                                  AND max(coalesce(f.last_post_at,f.first_post_at,0),coalesce(m.last_clean_at,0))
                                      BETWEEN :activity_since AND :now
                                  AND (m.approved OR m.clean_msgs>=3 OR coalesce(f.joined_at,member.joined_at)<=:fetched_since)
                          END
                      END
                      AND (:kind='join' OR NOT EXISTS (SELECT 1 FROM learner_member_features p
                          WHERE p.chat_id=:chat AND p.user_id=:user
                            AND p.profile_fetch_kind IS NOT 'join'
                            AND (p.profile_fetched_at>:fetched_since OR p.profile_claimed_at>:claimed_since)))
                )"
            ), rusqlite::named_params! {
                ":chat": chat, ":user": user, ":episode": episode, ":now": now,
                ":week_ago": now-7*DAY, ":activity_since": now-SAMPLE_ACTIVITY, ":kind": kind.name(),
                ":fetched_since": now-history, ":claimed_since": now-claim_history,
            }, |r| r.get::<_, bool>(0))?;
            if !eligible {
                return Ok(None);
            }
            if history == RETENTION
                && let Some(key) = chat_key(&tx, chat)?
                && recently_looked_up(&tx, &key, user, now, kind)?
            {
                return Ok(None);
            }
            let mut previous_sample_claim_at = None;
            if record {
                let key = ensure_chat_key(&tx, chat, now)?;
                // The history key admits one attempt per second for each lookup family.
                let (domain, column) = if kind == LookupKind::Join {
                    (b"join-profile-member".as_slice(), "join_profile_claimed_at")
                } else {
                    (b"profile-member".as_slice(), "profile_claimed_at")
                };
                tx.execute(
                    "INSERT INTO learner_profile_lookups VALUES(?1,?2,?3)",
                    params![hashed(&key, domain, &user.to_string()), now, kind.name()],
                )?;
                if matches!(kind, LookupKind::Sample(_)) {
                    previous_sample_claim_at = tx.query_row(
                        &format!("SELECT profile_claimed_at FROM learner_member_features WHERE {ROW}"),
                        params![chat, user, episode],
                        |row| row.get(0),
                    )?;
                }
                tx.execute(&format!("UPDATE learner_member_features SET {column}=?4 WHERE {ROW}"),
                    params![chat,user,episode,now])?;
                tx.commit()?;
            }
            Ok(Some(ProfileClaim { previous_sample_claim_at }))
        }).await
    }

    pub(crate) async fn rollback_sample_claim(
        &self,
        request: Request,
        claimed_at: i64,
        claim: ProfileClaim,
    ) -> Result<(), DbError> {
        let Request {
            chat, user, episode, ..
        } = request;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let Some(key) = chat_key(&tx, chat)? else {
                return Ok(());
            };
            let removed = tx.execute(
                "DELETE FROM learner_profile_lookups WHERE member_hmac=?1 AND attempted_at=?2 AND kind='sample'",
                params![hashed(&key, b"profile-member", &user.to_string()), claimed_at],
            )?;
            if removed != 0 {
                tx.execute(
                    &format!(
                        "UPDATE learner_member_features SET profile_claimed_at=?5
                        WHERE {ROW} AND profile_claimed_at=?4"
                    ),
                    params![chat, user, episode, claimed_at, claim.previous_sample_claim_at],
                )?;
            }
            tx.commit()
        })
        .await
    }

    pub(crate) async fn trusted_profile_sample(
        &self,
        settings: std::sync::Arc<Settings>,
        now: i64,
        limit: usize,
    ) -> Result<Vec<Request>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let day = now.div_euclid(DAY);
            if tx.execute("UPDATE learner_state SET profile_sample_day=?1 WHERE id=1
                AND (profile_sample_day IS NULL OR profile_sample_day<?1)", [day])? == 0 {
                return Ok(Vec::new());
            }
            let limit = limit.min(super::name_controls::remaining(&tx, now, settings.learner_trusted_sample_per_day)?);
            let mut selected = BTreeSet::new();
            let mut keys = HashMap::new();
            {
                let mut stmt = tx.prepare_cached(&format!("WITH active AS (
                    SELECT chat_id,user_id FROM member_meta WHERE last_clean_at BETWEEN ?2 AND ?1
                    UNION SELECT chat_id,user_id FROM learner_member_features WHERE last_post_at BETWEEN ?2 AND ?1
                    UNION SELECT chat_id,user_id FROM learner_member_features WHERE first_post_at BETWEEN ?2 AND ?1
                ) SELECT a.chat_id,a.user_id,f.episode FROM active a
                LEFT JOIN member_meta m USING(chat_id,user_id) LEFT JOIN members member USING(chat_id,user_id)
                LEFT JOIN learner_member_features f ON (f.chat_id,f.user_id)=(a.chat_id,a.user_id) AND f.episode=(
                    SELECT episode FROM learner_member_features WHERE chat_id=a.chat_id AND user_id=a.user_id {LATEST})
                WHERE a.user_id>0 AND coalesce(member.source,'')<>'left' AND coalesce(f.is_admin,0)=0
                    AND f.left_at IS NULL AND f.frozen_at IS NULL AND coalesce(f.outcome,'none')='none'
                    AND max(coalesce(f.last_post_at,f.first_post_at,0),coalesce(m.last_clean_at,0)) BETWEEN ?2 AND ?1
                    AND (m.approved OR m.clean_msgs>=3 OR coalesce(f.joined_at,member.joined_at)<=?3)
                    AND NOT EXISTS (SELECT 1 FROM learner_member_features p WHERE (p.chat_id,p.user_id)=(a.chat_id,a.user_id)
                        AND p.profile_fetch_kind IS NOT 'join'
                        AND (p.profile_fetched_at>?3 OR p.profile_claimed_at>?3))"))?;
                let mut rows = stmt.query(params![now,now-SAMPLE_ACTIVITY,now-RETENTION])?;
                while let Some(row) = rows.next()? {
                    let (chat, user, episode) = (row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, Option<i64>>(2)?);
                    if !enabled(&settings, chat) {
                        continue;
                    }
                    let key = match keys.entry(chat) {
                        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::hash_map::Entry::Vacant(entry) => entry.insert(ensure_chat_key(&tx, chat, now)?),
                    };
                    if !recently_looked_up(&tx, key, user, now, LookupKind::Sample(day))? {
                        selected.insert((hashed(key, b"trusted-sample", &format!("{day}:{user}")), chat, user, episode));
                        if selected.len() > limit {
                            selected.pop_last();
                        }
                    }
                }
            }
            let mut requests = Vec::with_capacity(selected.len());
            for (_, chat, user, episode) in selected {
                let episode = match episode {
                    Some(episode) => episode,
                    None => insert_episode(&tx, chat, user, now)?,
                };
                requests.push(Request { chat, user, episode, kind: LookupKind::Sample(day) });
            }
            tx.commit()?;
            Ok(requests)
        }).await
    }

    pub(crate) async fn profile_lookup_counts(&self, now: i64) -> Result<([i64; 4], i64), DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT count(CASE WHEN kind='first_post' THEN 1 END), count(CASE WHEN kind='pointer' THEN 1 END),
                count(CASE WHEN kind='outcome' THEN 1 END), count(CASE WHEN kind IN ('sample','name_control','control') THEN 1 END),
                count(CASE WHEN kind IN ('sample','name_control','control') AND attempted_at>=?3 THEN 1 END)
            FROM learner_profile_lookups WHERE attempted_at>?1 AND attempted_at<=?2 AND kind<>'join'",
                params![now - DAY, now, now.div_euclid(DAY) * DAY],
                |r| Ok(([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?], r.get(4)?)),
            )
        })
        .await
    }

    pub(crate) async fn learner_join_profile_accounts(
        &self,
        settings: std::sync::Arc<Settings>,
        now: i64,
    ) -> Result<[usize; 2], DbError> {
        self.call(move |conn| {
            let mut statement = conn.prepare(
                "WITH joins AS (
                    SELECT chat_id,user_id,join_profile_fetched_at BETWEEN ?1 AND ?2 AS fetched
                    FROM learner_member_features WHERE direct_gate_at BETWEEN ?1 AND ?2 AND direct_gate_raid=0
                    UNION ALL
                    SELECT chat_id,user_id,0 FROM sessions WHERE kind='direct' AND created_at BETWEEN ?1 AND ?2
                ) SELECT chat_id,user_id,coalesce(max(fetched),0) FROM joins GROUP BY chat_id,user_id",
            )?;
            let mut rows = statement.query(params![now - RETENTION, now])?;
            let mut accounts = HashMap::new();
            while let Some(row) = rows.next()? {
                if enabled(&settings, row.get(0)?) {
                    let user = row.get::<_, i64>(1)?;
                    *accounts.entry(user).or_insert(false) |= row.get::<_, bool>(2)?;
                }
            }
            Ok([accounts.values().filter(|&&fetched| fetched).count(), accounts.len()])
        })
        .await
    }

    pub(crate) async fn store_profile(
        &self,
        request: Request,
        claimed: i64,
        at: i64,
        profile: Profile,
        signals: bool,
        new_account_cutoff: i64,
    ) -> Result<(), DbError> {
        self.write_profile(request, claimed, at, profile, Some(signals), new_account_cutoff)
            .await
    }

    pub(crate) async fn store_join_rule_evidence_profile(
        &self,
        request: Request,
        claimed: i64,
        at: i64,
        profile: Profile,
        new_account_cutoff: i64,
    ) -> Result<(), DbError> {
        self.write_profile(request, claimed, at, profile, None, new_account_cutoff)
            .await
    }

    async fn write_profile(
        &self,
        request: Request,
        claimed: i64,
        at: i64,
        profile: Profile,
        signals: Option<bool>,
        new_account_cutoff: i64,
    ) -> Result<(), DbError> {
        let Request {
            chat, user, episode, ..
        } = request;
        let work = signals.map(|_| self.feature_work.clone());
        self.call(move |conn| {
            if request.kind == LookupKind::Join {
                let avatar = "CASE WHEN f.join_photo_bucket IS NULL THEN ?7 ELSE f.join_avatar_hmac END";
                // Freeze the classification with the first usable profile, before its peer evidence can expire.
                conn.execute(&format!("UPDATE learner_member_features AS f SET
                    join_profile_fetched_at=CASE WHEN ?6 THEN coalesce(join_profile_fetched_at,?5) ELSE join_profile_fetched_at END,
                    join_status_rule=CASE WHEN f.join_status_rule IS NULL AND f.join_profile_fetched_at IS NULL
                         AND f.join_bio_flags IS NULL AND f.is_admin=0
                         AND (f.identity_at IS NULL OR f.identity_at<=?4)
                         AND f.joined_at=f.direct_gate_at AND f.left_at IS NULL AND f.frozen_at IS NULL
                         AND ?4 BETWEEN f.direct_gate_at AND ?5 AND ?5<=f.direct_gate_at+{JOIN_PROFILE_MAX_AGE}
                         THEN ?12 ELSE f.join_status_rule END,
                    join_avatar_hmac={avatar},
                    join_photo_bucket=coalesce(join_photo_bucket,?8),
                    join_bio_has_confirmed_destination=CASE WHEN join_bio_flags IS NULL THEN ?9 ELSE join_bio_has_confirmed_destination END,
                    join_bio_flags=coalesce(join_bio_flags,?10), join_pchat_flags=coalesce(join_pchat_flags,?11),
                    join_shared_avatar=CASE WHEN ?6 AND f.join_profile_fetched_at IS NULL
                         AND ?5 BETWEEN f.direct_gate_at AND f.direct_gate_at+{JOIN_PROFILE_MAX_AGE} THEN CASE
                        WHEN coalesce(f.join_photo_bucket,?8)='0' THEN 0
                        WHEN ({avatar}) IS NOT NULL THEN (
                            SELECT count(*)=2 FROM (
                                SELECT DISTINCT p.user_id FROM learner_member_features p
                                JOIN learner_feature_positive_evidence e USING(chat_id,user_id,episode)
                                WHERE p.chat_id=f.chat_id AND p.user_id<>f.user_id
                                  AND ((p.avatar_hmac=({avatar}) AND p.profile_fetched_at<=f.direct_gate_at)
                                       OR (p.join_avatar_hmac=({avatar})
                                           AND p.join_profile_fetched_at BETWEEN p.direct_gate_at
                                               AND min(p.direct_gate_at+{JOIN_PROFILE_MAX_AGE},f.direct_gate_at)))
                                  AND p.actioned_at IS NOT NULL AND p.reversed_at IS NULL
                                  AND coalesce(p.is_admin,0)=0 AND p.outcome_at<f.direct_gate_at
                                  AND p.expires_at>?5 AND p.profile_sampled_at IS NULL
                                  AND NOT EXISTS (SELECT 1 FROM join_rule_hits h WHERE h.user_id=p.user_id AND h.action='ban')
                                LIMIT 2
                            )
                        ) END ELSE f.join_shared_avatar END
                    WHERE {ROW} AND join_profile_claimed_at=?4 AND expires_at>?5
                      AND episode=(SELECT episode FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 {LATEST})"),
                    params![chat,user,episode,claimed,at,profile.complete,profile.avatar,profile.photo_bucket,
                        profile.confirmed,profile.bio.map(|bio| bio.flags),profile.channel_flags,profile.status_rule])?;
                return Ok(());
            }
            let tx = conn.transaction()?;
            let identity = profile.identity.as_ref();
            let emoji = name_emoji_hmac(&tx, chat, at, identity)?;
            let fresh_control = format!("?14 IS NOT NULL AND ?5 BETWEEN ?4 AND ?4+{JOIN_PROFILE_MAX_AGE}
                AND coalesce(is_admin,0)=0
                AND (identity_at IS NULL OR identity_at<=?4) AND frozen_at IS NULL AND left_at IS NULL
                AND episode=(SELECT episode FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 {LATEST})");
            // The join-rule control describes this lookup. The general feature columns below retain older
            // values after partial lookups and can also receive a later identity refresh.
            let changed = tx.execute(&format!("UPDATE learner_member_features SET
                bio_flags=coalesce(?6,bio_flags),
                bio_hmac=CASE WHEN ?6 IS NOT NULL THEN ?7 ELSE bio_hmac END,
                bio_has_confirmed_destination=CASE WHEN frozen_at IS NULL THEN coalesce(?8,bio_has_confirmed_destination)
                    ELSE bio_has_confirmed_destination END,
                bio_changed_since_join=CASE WHEN join_bio_known AND (?7 IS NOT NULL OR (?6&1)=0)
                    THEN coalesce(bio_changed_since_join,0) OR join_bio_hmac IS NOT ?7 ELSE bio_changed_since_join END,
                pchat_flags=coalesce(?9,pchat_flags), photo_bucket=coalesce(?10,photo_bucket),
                avatar_hmac=CASE WHEN ?10 IS NOT NULL THEN ?11 ELSE avatar_hmac END,
                dest_hmacs=coalesce(?12,dest_hmacs), profile_fetched_at=?5, profile_fetch_kind=?13,
                profile_sampled_at=CASE WHEN ?13='sample' THEN ?5 ELSE profile_sampled_at END,
                join_control_profile=json_object(
                    'identity_at',CASE WHEN ?14 IS NOT NULL THEN ?5 ELSE identity_at END,
                    'is_premium',coalesce(?14,is_premium),'name_script',coalesce(?15,name_script),
                    'name_styled',coalesce(?16,name_styled),'has_username',coalesce(?17,has_username),
                    'name_kind',coalesce(?18,name_kind),
                    'name_emoji_hmac',CASE WHEN {fresh_control} THEN ?19 END,
                    'status_rule',CASE WHEN {fresh_control} THEN ?20 END,
                    'photo_bucket',?10,'bio_flags',?6,'pchat_flags',?9,'bio_has_confirmed_destination',?8,
                    'shared_avatar',CASE WHEN ?10='0' THEN 0 END
                )
                WHERE {ROW} AND profile_claimed_at=?4 AND expires_at>?5"),
                params![chat,user,episode,claimed,at,profile.bio.as_ref().map(|bio| bio.flags),
                    profile.bio.and_then(|bio| bio.hmac),profile.confirmed,profile.channel_flags,profile.photo_bucket,
                    profile.avatar,profile.destinations,request.kind.name(),identity.map(|i| i.premium),
                    identity.map(|i| i.script),identity.map(|i| i.styled),identity.map(|i| i.username),
                    identity.map(|i| i.name_kind),emoji,profile.status_rule])?;
            let change = if changed > 0 {
                // A first-post role check supplies control evidence only. Keep the post's original identity.
                if request.kind != LookupKind::FirstPost && let Some(identity) = profile.identity {
                    set_identity(&tx, (chat,user,episode), at, &identity, new_account_cutoff, claimed)?;
                }
                signals.map(|signals| Change {
                    chat, user, snapshot: snapshot(&tx, chat, user, episode, at), at, outcome: None, signals, new_account_cutoff,
                    compare_avatar_peers: profile.avatar.is_some(), confirmed: profile.confirmed_signal,
                })
            } else {
                None
            };
            tx.commit()?;
            if let (Some(work), Some(change)) = (work, change) {
                let _ = work.send(Work::Changed(change));
            }
            Ok(())
        }).await
    }

    pub(crate) async fn feature_stats(&self, window: Window) -> Result<Stats, DbError> {
        self.call(move |conn| {
            // Use a denominator per known feature. No profile observations are selected into Rust.
            let columns = [
                "is_premium",
                "nullif(name_script,'unknown')='latin_only'",
                "name_styled",
                "photo_bucket='0'",
                "(bio_flags & 2)<>0",
                "bio_changed_since_join",
                "CASE WHEN first_post_at IS NOT NULL THEN coalesce(post_leave_bkt=1,0) END",
                "CASE WHEN first_post_at IS NOT NULL THEN coalesce(min_edit_age_bkt=1,0) END",
                "join_post_bkt=1",
                "CASE WHEN first_post_at IS NOT NULL THEN (msg_flags & 16)<>0 END",
                "CASE WHEN first_post_at IS NOT NULL THEN (msg_flags & 32)<>0 END",
            ]
            .map(|f| format!("coalesce(sum({f}),0),count({f})"))
            .join(",");
            let sql = format!(
                "WITH cohort AS (
                SELECT 1 AS kind,f.* FROM learner_member_features f
                WHERE coalesce(f.is_admin,0)=0 AND outcome_at BETWEEN ?1 AND ?2 AND reversed_at IS NULL
                  AND expires_at>?2 AND profile_sampled_at IS NULL
                  AND EXISTS (SELECT 1 FROM learner_feature_positive_evidence e
                              WHERE (e.chat_id,e.user_id,e.episode)=(f.chat_id,f.user_id,f.episode))
                UNION ALL
                SELECT CASE WHEN coalesce(m.approved,0) OR coalesce(m.clean_msgs,0)>=3
                    OR coalesce(f.joined_at,member.joined_at)<=?2-?3 OR f.profile_sampled_at IS NOT NULL THEN 2 ELSE 0 END AS kind,f.*
                FROM learner_member_features f
                LEFT JOIN member_meta m USING(chat_id,user_id)
                LEFT JOIN members member USING(chat_id,user_id)
                WHERE coalesce(f.is_admin,0)=0 AND f.expires_at>?2 AND (f.profile_sampled_at BETWEEN ?1 AND ?2
                  OR f.profile_sampled_at IS NULL AND f.first_post_at BETWEEN ?1 AND ?2 AND f.outcome='none'
                  AND ((f.verified AND f.flagged_at IS NULL AND f.actioned_at IS NULL)
                       OR coalesce(m.approved,0) OR coalesce(m.clean_msgs,0)>=3
                       OR coalesce(f.joined_at,member.joined_at)<=?2-?3))
            ) SELECT kind,count(*),{columns} FROM cohort GROUP BY kind"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let mut rows = stmt.query(params![window.since, window.now, RETENTION])?;
            let mut stats = Stats::default();
            while let Some(row) = rows.next()? {
                let cells = match row.get::<_, i64>(0)? {
                    0 => &mut stats.baseline,
                    1 => &mut stats.positive,
                    _ => {
                        stats.trusted = row.get(1)?;
                        continue;
                    }
                };
                for (index, cell) in cells.iter_mut().enumerate() {
                    *cell = (row.get(2 + index * 2)?, row.get(3 + index * 2)?);
                }
            }
            Ok(stats)
        })
        .await
    }

    pub(super) async fn prune_member_features(&self, now: i64) -> Result<(), DbError> {
        loop {
            let removed = self
                .call(move |conn| {
                    conn.execute(
                        "DELETE FROM learner_member_features WHERE rowid IN (
                    SELECT rowid FROM learner_member_features WHERE expires_at<=? ORDER BY expires_at LIMIT 256
                )",
                        [now],
                    )
                })
                .await?;
            if removed < 256 {
                break;
            }
        }
        self.call(move |conn| {
            conn.execute(
                "DELETE FROM learner_profile_lookups WHERE attempted_at<=?1",
                [now - RETENTION],
            )?;
            conn.execute("DELETE FROM learner_feature_reversals WHERE at<=?1", [now - RETENTION])?;
            conn.execute(
                "DELETE FROM learner_name_controls WHERE observed_at<=?1",
                [now - RETENTION],
            )?;
            conn.execute(
                "DELETE FROM learner_control_profiles WHERE observed_at<=?1",
                [now - RETENTION],
            )?;
            conn.execute(
                "DELETE FROM learner_control_activity WHERE day<?1",
                [(now - RETENTION).div_euclid(DAY)],
            )?;
            conn.execute(
                "DELETE FROM learner_avatar_styles WHERE classified_at<=?1",
                [now - RETENTION],
            )?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod emoji_tests {
    use super::*;
    use crate::learner_features::name_emoji_digest;
    use crate::tg::types::User;
    use serde_json::json;

    #[tokio::test]
    async fn join_emoji_is_chat_keyed_and_frozen_before_later_observations() {
        let db = Db::open(":memory:").await.unwrap();
        let member = |name: &str| User::from_raw(json!({"id":42,"first_name":name,"is_bot":false}));
        let alice = member("Alice 🚀");
        let chat = -100111;
        for name in [&alice, &member("Alice 🦉")] {
            db.capture_join_rule_event(
                chat,
                42,
                100,
                Event::Join {
                    identity: Identity::from(name),
                    admin: false,
                },
                0,
            )
            .await
            .unwrap();
        }
        let expected = name_emoji_digest(&db, chat, &alice, 100).await.unwrap();
        assert_ne!(name_emoji_digest(&db, -100222, &alice, 100).await, Some(expected));
        assert_eq!(name_emoji_digest(&db, chat, &member("Alice"), 100).await, Some([0; 16]));
        assert_eq!(name_emoji_digest(&db, chat, &member(""), 100).await, None);
        let join = db
            .record_direct_gate(chat, 42, 100, false, Some(101))
            .await
            .unwrap()
            .unwrap();
        assert!(db.claim_profile(join, 101, true).await.unwrap().is_some());
        for rule in [17, 18] {
            let profile = Profile {
                complete: true,
                status_rule: Some(rule),
                ..Profile::default()
            };
            db.store_join_rule_evidence_profile(join, 101, 102, profile, 0)
                .await
                .unwrap();
        }
        db.call(move |conn| {
            let row: (String, i64) = conn.query_row(
                "SELECT join_name_emoji_hmac,join_status_rule FROM learner_member_features WHERE user_id=42",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(row, (hex::encode(expected), 17));
            conn.execute(
                "UPDATE learner_member_features SET first_post_at=103 WHERE user_id=42",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let post = Request {
            kind: LookupKind::FirstPost,
            ..join
        };
        assert!(db.claim_profile(post, 103, true).await.unwrap().is_some());
        let profile = Profile {
            identity: Some(Identity::from(&member("Alice"))),
            status_rule: Some(0),
            ..Profile::default()
        };
        db.store_join_rule_evidence_profile(post, 103, 104, profile, 0)
            .await
            .unwrap();
        db.call(move |conn| {
            assert!(conn.query_row(
                "SELECT join_status_rule=17 AND join_name_emoji_hmac=?1
                    AND json_extract(join_control_profile,'$.name_emoji_hmac')=''
                    AND json_extract(join_control_profile,'$.status_rule')=0
                 FROM learner_member_features WHERE user_id=42",
                [hex::encode(expected)],
                |r| r.get::<_, bool>(0),
            )?);
            Ok(())
        })
        .await
        .unwrap();
    }
}
