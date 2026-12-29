//! Independent observations of current members. Never rewrite a join or a training cohort.

use std::{collections::BTreeSet, sync::Arc};

use rusqlite::{Connection, TransactionBehavior, params};

use super::join_rules::JOIN_PROFILE_MAX_AGE;
use super::learner_features::{LATEST, RETENTION, chat_key, ensure_chat_key};
use super::name_controls::{available, control_key, remaining};
use super::name_pattern::{GROUP_ANONYMOUS_BOT, control_members_sql, eligible_members_sql, needs_name_controls};
use super::{Db, DbError};
use crate::avatar_model::{MODEL_SHA256, Style};
use crate::config::Settings;
use crate::learner_features::{DAY, LookupKind, Profile, REPLY, Request, emoji::name_digest, enabled, hashed};

#[cfg(test)]
mod tests;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS learner_control_profiles (
    chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, episode INTEGER NOT NULL, observed_at INTEGER NOT NULL,
    name_emoji_hmac TEXT CHECK(name_emoji_hmac='' OR (length(name_emoji_hmac)=32 AND name_emoji_hmac NOT GLOB '*[^0-9a-f]*')),
    status_rule INTEGER CHECK(status_rule>=0),
    photo_bucket TEXT CHECK(photo_bucket IN ('0','1','2+')),
    avatar_hmac TEXT CHECK(length(avatar_hmac)=32 AND avatar_hmac NOT GLOB '*[^0-9a-f]*'),
    style TEXT CHECK(style IN ('anime','real')), model_sha256 TEXT,
    has_username INTEGER NOT NULL CHECK(has_username IN (0,1)),
    is_premium INTEGER NOT NULL CHECK(is_premium IN (0,1)),
    name_kind TEXT NOT NULL CHECK(name_kind IN ('words','caps','promo','other')),
    name_script TEXT NOT NULL CHECK(name_script IN ('styled_latin','latin_only','cjk','emoji_only','unknown','mixed')),
    name_styled INTEGER NOT NULL CHECK(name_styled IN (0,1)),
    bio_flags INTEGER CHECK(bio_flags IN (0,1,3,5,7)),
    pchat_flags INTEGER CHECK(pchat_flags IN (0,1,3)),
    bio_has_confirmed_destination INTEGER CHECK(bio_has_confirmed_destination IN (0,1)),
    CHECK((style IS NULL AND model_sha256 IS NULL) OR
          (style IS NOT NULL AND model_sha256 IS NOT NULL AND avatar_hmac IS NOT NULL AND photo_bucket IN ('1','2+'))),
    PRIMARY KEY(chat_id,user_id,episode,observed_at),
    FOREIGN KEY(chat_id,user_id,episode) REFERENCES learner_member_features(chat_id,user_id,episode) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS learner_control_profiles_age ON learner_control_profiles(observed_at);
";

// ?1 = retention cutoff, ?2 = now, ?3 = chat. A mature pass need not have a post.
// Clean credit alone never implies a pass or inclusion in the verified baseline.
pub(super) fn eligible_sql() -> String {
    format!(
        "{}, activity AS (
           -- An old first post does not age out a member with current low-risk evidence.
           SELECT *, CASE WHEN known_member AND first_post_at>=start
               AND last_post_at BETWEEN first_post_at+{span} AND ?2
               AND (NOT passed OR pass_at IS NOT NULL)
               THEN max(?1,first_post_at,coalesce(last_pass_at+1,?1)) END AS evidence_start
           FROM current_members
         ), observed AS (
           SELECT c.*,
             (first_post_at>=evidence_start AND min_edit_age_bkt IS NULL
               AND coalesce(edit_count_bkt,0)=0 AND msg_flags IN (0,{REPLY})) IS TRUE AS legacy_span,
             CASE WHEN evidence_start IS NOT NULL THEN (
               SELECT CASE WHEN count(*) FILTER (WHERE a.last_at>=c.evidence_start)>=2
                     AND max(a.last_at)<=c.last_post_at
                     AND max(a.last_at)-min(CASE WHEN a.first_at>=c.evidence_start THEN a.first_at
                                                 WHEN a.last_at>=c.evidence_start THEN a.last_at END)>={span}
                     AND count(*) FILTER (WHERE a.blocked_at BETWEEN max(c.start,?1) AND ?2)=0
                   THEN max(a.last_at) END
               FROM learner_control_activity a
               WHERE (a.chat_id,a.user_id,a.episode)=(?3,c.user_id,c.episode)
                 AND a.day BETWEEN ?1/{DAY} AND ?2/{DAY}
             ) END AS observed_at FROM activity c
         ), previous_passes AS (
             SELECT user_id,min(created_at) AS earliest_session
             FROM learner_passer_sessions WHERE chat_id=?3 GROUP BY user_id
         )
         SELECT user_id,episode,(active_clean AND trusted) IS TRUE AS trusted,
             pass_at IS NOT NULL AS mature,
             (verified AND profile_sampled_at IS NULL AND NOT coalesce(trusted,0)
                AND first_post_at>pass_at AND first_post_at<=?2) IS TRUE AS baseline,
             active_clean IS TRUE AS active_clean,first_post_at,pass_at,
           coalesce(CASE WHEN active_clean AND coalesce(last_post_at,first_post_at) BETWEEN max(start,?1) AND ?2
               AND (NOT passed OR (pass_at IS NOT NULL AND last_clean_at>last_pass_at
                    AND coalesce(last_post_at,first_post_at)>last_pass_at))
             THEN coalesce((
                 SELECT max(a.credited_at) FROM learner_control_activity a
                 WHERE (a.chat_id,a.user_id,a.episode)=(?3,c.user_id,c.episode)
                   AND a.credited_at BETWEEN max(?1,c.start,coalesce(c.last_pass_at+1,?1))
                                         AND min(?2,c.last_clean_at,coalesce(c.last_post_at,c.first_post_at))
                   AND a.credited_at BETWEEN a.first_at AND a.last_at AND a.day=a.credited_at/{DAY}
             ),
             -- Legacy credit uses processing time and is ambiguous after a prior membership.
             CASE WHEN c.episode=1 AND (earliest_session IS NULL OR earliest_session>=c.current_join)
                 AND NOT EXISTS (SELECT 1 FROM learner_control_activity a
                     WHERE (a.chat_id,a.user_id,a.episode)=(?3,c.user_id,c.episode) AND a.credited_at IS NOT NULL)
                 AND NOT EXISTS (SELECT 1 FROM learner_member_features old
                     WHERE old.chat_id=?3 AND old.user_id=c.user_id AND old.episode<>c.episode)
                 AND NOT EXISTS (SELECT 1 FROM member_departures d WHERE d.chat_id=?3 AND d.user_id=c.user_id)
                 AND NOT EXISTS (SELECT 1 FROM member_joins j
                     WHERE j.chat_id=?3 AND j.user_id=c.user_id AND j.joined_at IS NOT c.current_join)
                 AND NOT EXISTS (SELECT 1 FROM members m WHERE m.chat_id=?3 AND m.user_id=c.user_id
                     AND m.joined_at IS NOT NULL AND m.joined_at IS NOT c.current_join)
                 AND NOT EXISTS (SELECT 1 FROM sessions s WHERE s.chat_id=?3 AND s.user_id=c.user_id
                     AND (c.current_join IS NULL OR s.created_at<c.current_join))
               THEN c.last_clean_at END)
           END,observed_at) AS activity_at,
           -- A legacy span entirely inside the window still permits follow-up and vetoes.
           legacy_span OR observed_at IS NOT NULL AS multi_day
         FROM observed c
         LEFT JOIN previous_passes USING(user_id)
         LEFT JOIN (SELECT user_id,max(at) AS raid_at FROM gate_raid_joiners
                     WHERE chat_id=?3 AND at>=?1 GROUP BY user_id) USING(user_id)
         WHERE clean_history AND (active_clean OR pass_at IS NOT NULL OR legacy_span OR observed_at IS NOT NULL)
           AND reversed_at IS NULL AND coalesce(native_actor_is_bot,0)=0 AND user_id NOT IN (136817688,777000)
           AND (start IS NULL OR start<=?2) AND (first_post_at IS NULL OR first_post_at<=?2)
           AND NOT EXISTS (SELECT 1 FROM sessions s LEFT JOIN session_meta sm USING(sid)
               WHERE s.chat_id=?3 AND s.user_id=c.user_id AND (s.created_at>=?1 OR s.decided_at>=?1 OR s.expires_at>=?1)
                 AND (sm.account_flag IS NOT NULL OR s.status IN ('pending','review','failed')
                   OR (s.status='expired' AND (s.reason='timeout' AND s.flags IS NULL AND s.review_requested=0
                     AND s.created_at<=coalesce(s.decided_at,s.expires_at)
                     AND coalesce(s.decided_at,s.expires_at)<c.current_join) IS NOT TRUE)))
           AND (raid_at IS NULL OR raid_at<c.current_join)",
        control_members_sql(),
        span = 2 * DAY,
    )
}

// Never infer coverage from an old lookup timestamp. A first-post observation may be
// invisible to both join cohorts. A NULL model parameter means classification is unavailable,
// so a known photo digest is sufficient for coverage but can never supply a style vote.
fn needed_sql() -> String {
    format!(
        "WITH eligible AS ({}) SELECT e.user_id,e.episode,
             CASE WHEN (f.verified AND e.first_post_at IS NOT NULL) OR e.trusted THEN 0 WHEN e.mature THEN 1 ELSE 2 END AS priority,
             EXISTS (SELECT 1 FROM learner_control_profiles p
                 WHERE (p.chat_id,p.user_id,p.episode)=(?3,e.user_id,e.episode) AND p.observed_at>?1) AS retry
         FROM eligible e JOIN learner_member_features f USING(user_id,episode)
         WHERE f.chat_id=?3
           AND NOT EXISTS (SELECT 1 FROM learner_control_profiles p
               WHERE (p.chat_id,p.user_id,p.episode)=(?3,e.user_id,e.episode) AND p.observed_at>?1
                 AND (p.observed_at>?2-{partial} OR (p.name_emoji_hmac IS NOT NULL AND p.status_rule IS NOT NULL
                    AND p.bio_flags IS NOT NULL AND p.pchat_flags IS NOT NULL AND p.bio_has_confirmed_destination IS NOT NULL
                    AND (p.photo_bucket='0' OR (p.photo_bucket IN ('1','2+') AND p.avatar_hmac IS NOT NULL
                        AND (?4 IS NULL OR (p.style IS NOT NULL AND p.model_sha256=?4)))))))
           AND (f.direct_gate_at=f.joined_at AND f.direct_gate_at>?1 AND (e.mature OR e.trusted OR e.activity_at IS NOT NULL)
             AND f.join_profile_fetched_at BETWEEN f.direct_gate_at AND min(?2,f.direct_gate_at+{JOIN_PROFILE_MAX_AGE})
             AND f.join_name_emoji_hmac IS NOT NULL AND f.join_status_rule IS NOT NULL
             AND f.join_name_kind IS NOT NULL AND f.join_has_username IS NOT NULL AND f.join_is_premium IS NOT NULL
             AND f.join_name_script IS NOT NULL AND f.join_name_styled IS NOT NULL
             AND f.join_bio_flags IS NOT NULL AND f.join_bio_has_confirmed_destination IS NOT NULL
             AND f.join_pchat_flags IS NOT NULL AND (f.join_photo_bucket='0'
                 OR (?4 IS NULL AND f.join_photo_bucket IN ('1','2+') AND f.join_avatar_hmac IS NOT NULL) OR EXISTS (
                 SELECT 1 FROM learner_avatar_styles a
                 WHERE (a.chat_id,a.user_id,a.episode)=(?3,e.user_id,e.episode)
                   AND a.avatar_hmac=f.join_avatar_hmac AND a.model_sha256=?4 AND a.classified_at BETWEEN ?1 AND ?2
             ))) IS NOT TRUE
           AND ((e.trusted OR e.activity_at IS NOT NULL) AND NOT e.mature AND f.profile_fetch_kind='sample'
             AND f.profile_sampled_at=f.profile_fetched_at AND f.profile_fetched_at>?1 AND f.profile_fetched_at<=?2
             AND json_extract(f.join_control_profile,'$.identity_at')=f.profile_fetched_at
             AND json_extract(f.join_control_profile,'$.name_kind') IS NOT NULL
             AND json_extract(f.join_control_profile,'$.name_script') IS NOT NULL
             AND json_extract(f.join_control_profile,'$.name_styled') IS NOT NULL
             AND json_extract(f.join_control_profile,'$.has_username') IS NOT NULL
             AND json_extract(f.join_control_profile,'$.is_premium') IS NOT NULL
             AND json_extract(f.join_control_profile,'$.name_emoji_hmac') IS NOT NULL
             AND json_extract(f.join_control_profile,'$.status_rule') IS NOT NULL
             AND json_extract(f.join_control_profile,'$.bio_flags') IS NOT NULL
             AND json_extract(f.join_control_profile,'$.pchat_flags') IS NOT NULL
             AND json_extract(f.join_control_profile,'$.bio_has_confirmed_destination') IS NOT NULL
             AND json_extract(f.join_control_profile,'$.photo_bucket')=f.photo_bucket
             AND (f.photo_bucket='0'
                 OR (?4 IS NULL AND f.photo_bucket IN ('1','2+') AND f.avatar_hmac IS NOT NULL) OR EXISTS (
                 SELECT 1 FROM learner_avatar_styles a
                 WHERE (a.chat_id,a.user_id,a.episode)=(?3,e.user_id,e.episode)
                   AND a.avatar_hmac=f.avatar_hmac AND a.model_sha256=?4 AND a.classified_at BETWEEN ?1 AND ?2
             ))) IS NOT TRUE",
        eligible_sql(), partial = 7 * DAY,
    )
}

// Limit expensive pass aggregation before grouping, without restricting this user's
// episode history: a later join or another adverse episode can still veto the lookup.
const MEMBER_HISTORY: &str = "WITH learner_member_features AS NOT MATERIALIZED (
        SELECT * FROM main.learner_member_features WHERE chat_id=?3 AND user_id=?5
    ), learner_passer_sessions AS NOT MATERIALIZED (
        SELECT * FROM main.learner_passer_sessions WHERE chat_id=?3 AND user_id=?5
    ), gate_raid_joiners AS NOT MATERIALIZED (
        SELECT * FROM main.gate_raid_joiners WHERE chat_id=?3 AND user_id=?5
    )";

fn needed(conn: &Connection, request: Request, now: i64) -> rusqlite::Result<bool> {
    conn.prepare_cached(&format!(
        "{MEMBER_HISTORY} SELECT EXISTS(SELECT 1 FROM ({}) WHERE user_id=?5 AND episode=?6)",
        needed_sql()
    ))?
    .query_row(
        params![
            now - RETENTION,
            now,
            request.chat,
            MODEL_SHA256,
            request.user,
            request.episode
        ],
        |row| row.get(0),
    )
}

// Failure cooldown is independent of sample/name-control history. The primary key
// also prevents two lookup families from claiming the same account in one second.
fn cooling(conn: &Connection, digest: &str, now: i64) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM learner_profile_lookups
            WHERE member_hmac=?1 AND attempted_at>?2 AND (kind='control' OR attempted_at=?3))",
    )?
    .query_row(params![digest, now - 3 * DAY, now], |row| row.get(0))
}

// Spend additional sampling slots only on a cluster of independently attributable
// removals. Keep the two emoji namespaces and the evidence for each chat separate.
fn priority_chats(conn: &Connection, now: i64) -> rusqlite::Result<BTreeSet<i64>> {
    conn.prepare_cached(&format!(
        "WITH removed AS MATERIALIZED (
             SELECT f.chat_id,f.user_id,f.join_name_emoji_hmac AS name,f.join_status_rule AS status
             FROM learner_member_features f LEFT JOIN bans b USING(chat_id,user_id)
             WHERE f.user_id>0 AND f.user_id NOT IN (?3,777000,?5) AND f.is_admin=0 AND f.direct_gate_raid=0
               AND f.joined_at>?1 AND f.joined_at<=f.outcome_at AND f.expires_at>?2
               AND f.reversed_at IS NULL AND coalesce(f.native_actor_is_bot,0)=0
               AND f.profile_sampled_at IS NULL
               AND (length(f.join_name_emoji_hmac)=32 OR f.join_status_rule>0)
               AND f.episode=(SELECT episode FROM learner_member_features
                   WHERE chat_id=f.chat_id AND user_id=f.user_id {LATEST})
               AND NOT EXISTS (SELECT 1 FROM join_rule_hits h
                   WHERE h.chat_id=f.chat_id AND h.user_id=f.user_id AND h.action='ban')
               AND ({removal})
         )
         SELECT chat_id FROM removed WHERE length(name)=32 AND name<>lower(hex(zeroblob(16)))
             GROUP BY chat_id,name HAVING count(DISTINCT user_id)>=?4
         UNION
         SELECT chat_id FROM removed WHERE status>0
             GROUP BY chat_id,status HAVING count(DISTINCT user_id)>=?4",
        removal = super::avatar_styles::removal_sql(),
    ))?
    .query_map([now - RETENTION, now, 136817688, 3, GROUP_ANONYMOUS_BOT], |row| {
        row.get(0)
    })?
    .collect()
}

impl Db {
    pub(crate) async fn control_candidates(
        &self,
        settings: Arc<Settings>,
        now: i64,
        limit: usize,
        model_ready: bool,
    ) -> Result<Vec<Request>, DbError> {
        self.call(move |conn| {
            let limit = limit.min(remaining(conn, now, settings.learner_trusted_sample_per_day)?);
            if limit == 0 {
                return Ok(Vec::new());
            }
            let day = now.div_euclid(DAY);
            let mut selected = BTreeSet::new();
            let priority_chats = priority_chats(conn, now)?;
            let mut chats = conn.prepare_cached(
                "SELECT DISTINCT chat_id FROM learner_member_features WHERE chat_id<0 AND expires_at>?1",
            )?;
            let mut members = conn.prepare_cached(&needed_sql())?;
            for chat in chats.query_map([now], |row| row.get::<_, i64>(0))? {
                let chat = chat?;
                if !enabled(&settings, chat)
                    || settings.admin_chat_id == Some(chat)
                    || settings.is_profile_attribution_test_chat(chat)
                    || settings.join_rule_enforcement_destination(chat).is_none()
                {
                    continue;
                }
                let mut rows =
                    members.query(params![now - RETENTION, now, chat, model_ready.then_some(MODEL_SHA256)])?;
                let mut groups = [BTreeSet::new(), BTreeSet::new(), BTreeSet::new()];
                let mut group_key: Option<Vec<u8>> = None;
                while let Some(row) = rows.next()? {
                    let key = match &group_key {
                        Some(key) => key,
                        None => group_key.insert(ensure_chat_key(conn, chat, now)?),
                    };
                    let (user, episode, priority, retry) = (
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        usize::from(row.get::<_, u8>(2)?),
                        row.get::<_, bool>(3)?,
                    );
                    if cooling(conn, &control_key(key, user), now)? {
                        continue;
                    }
                    let rank = hashed(key, b"control-sample", &format!("{day}:{user}"));
                    let group = &mut groups[priority];
                    group.insert((retry, rank, user, episode));
                    if group.len() > limit {
                        group.pop_last();
                    }
                }
                // Visit all three cohorts before drawing a second member from one of them.
                // Rotate the first slot daily so even a single remaining lookup is fair.
                let mut order = Vec::new();
                for (priority, group) in groups.into_iter().enumerate() {
                    let turn = (priority + day.rem_euclid(3) as usize) % 3;
                    for (index, (retry, rank, user, episode)) in group.into_iter().enumerate() {
                        order.push((retry, index, turn, priority, rank, user, episode));
                    }
                }
                order.sort_unstable();
                // Every chat gets its first slot before any chat gets its two extra slots.
                let boosted = priority_chats.contains(&chat);
                let weight = if boosted { 3 } else { 1 };
                for (i, (_, _, _, priority, rank, user, episode)) in order.into_iter().take(limit).enumerate() {
                    selected.insert((i / weight, i % weight, !boosted, priority, rank, chat, user, episode));
                    if selected.len() > limit {
                        selected.pop_last();
                    }
                }
            }
            Ok(selected
                .into_iter()
                .map(|(_, _, _, _, _, chat, user, episode)| Request {
                    chat,
                    user,
                    episode,
                    kind: LookupKind::Control(day),
                })
                .collect())
        })
        .await
    }

    pub(crate) async fn claim_control(&self, request: Request, now: i64, daily_limit: usize) -> Result<bool, DbError> {
        if request.kind != LookupKind::Control(now.div_euclid(DAY)) || request.chat >= 0 {
            return Ok(false);
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if remaining(&tx, now, daily_limit)? == 0 || !needed(&tx, request, now)? {
                return Ok(false);
            }
            let digest = control_key(&ensure_chat_key(&tx, request.chat, now)?, request.user);
            if cooling(&tx, &digest, now)? {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO learner_profile_lookups(member_hmac,attempted_at,kind) VALUES(?1,?2,'control')",
                params![digest, now],
            )?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    pub(crate) async fn release_control(&self, request: Request, claimed: i64) -> Result<(), DbError> {
        if request.kind != LookupKind::Control(claimed.div_euclid(DAY)) {
            return Ok(());
        }
        self.call(move |conn| {
            if let Some(key) = chat_key(conn, request.chat)? {
                conn.execute(
                    "DELETE FROM learner_profile_lookups WHERE member_hmac=?1 AND attempted_at=?2 AND kind='control'
                     AND NOT EXISTS (SELECT 1 FROM learner_control_profiles WHERE chat_id=?3 AND user_id=?4 AND observed_at>=?2)",
                    params![control_key(&key, request.user), claimed, request.chat, request.user],
                )?;
            }
            Ok(())
        })
        .await
    }

    pub(crate) async fn save_control(
        &self,
        request: Request,
        claimed: i64,
        now: i64,
        profile: Profile,
        style: Option<Style>,
    ) -> Result<bool, DbError> {
        let day = claimed.div_euclid(DAY);
        if request.kind != LookupKind::Control(day)
            || now.div_euclid(DAY) != day
            || !(claimed..=claimed.saturating_add(JOIN_PROFILE_MAX_AGE)).contains(&now)
        {
            return Ok(false);
        }
        let Some(identity) = profile.identity else {
            return Ok(false);
        };
        let Request {
            chat, user, episode, ..
        } = request;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let Some(key) = chat_key(&tx, chat)? else {
                return Ok(false);
            };
            let claimed_lookup: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM learner_profile_lookups
                    WHERE member_hmac=?1 AND attempted_at=?2 AND kind='control')",
                params![control_key(&key, user), claimed],
                |row| row.get(0),
            )?;
            if !claimed_lookup || !needed(&tx, request, now)? {
                return Ok(false);
            }
            let emoji = identity.name_emoji.as_deref().map(|seq| name_digest(&key, seq));
            let avatar = profile.avatar.filter(|_| matches!(profile.photo_bucket, Some("1" | "2+")));
            let style = style.filter(|_| avatar.is_some());
            let bio = profile.bio.map(|b| b.flags);
            tx.execute(
                "INSERT INTO learner_control_profiles
                    (chat_id,user_id,episode,observed_at,name_emoji_hmac,status_rule,photo_bucket,avatar_hmac,
                     style,model_sha256,has_username,is_premium,name_kind,name_script,name_styled,
                     bio_flags,pchat_flags,bio_has_confirmed_destination)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
                params![chat, user, episode, now, emoji, profile.status_rule, profile.photo_bucket, avatar,
                    style.map(Style::key), style.map(|_| MODEL_SHA256), identity.username, identity.premium,
                    identity.name_kind, identity.script, identity.styled, bio, profile.channel_flags, profile.confirmed],
            )?;
            // The name review has stricter sampling rules and its original lookup cooldown.
            // Never replace a recent veto, even with a more complete independent observation.
            if let (Some(photo), Some(bio)) = (profile.photo_bucket, bio)
                && available(&tx, &key, chat, user, now, Some(claimed))?.is_some()
                && tx.prepare_cached(&format!(
                    "{MEMBER_HISTORY} SELECT EXISTS(SELECT 1 FROM ({}) WHERE user_id=?5 AND episode=?4)",
                    eligible_members_sql()
                ))?.query_row(params![now - RETENTION, now, chat, episode, user], |row| row.get::<_, bool>(0))?
                && needs_name_controls(&tx, chat, now)?
            {
                tx.execute(
                    "INSERT INTO learner_name_controls
                        (chat_id,user_id,episode,observed_at,name_kind,has_username,photo_bucket,bio_flags)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
                     ON CONFLICT(chat_id,user_id) DO UPDATE SET episode=excluded.episode,observed_at=excluded.observed_at,
                         name_kind=excluded.name_kind,has_username=excluded.has_username,
                         photo_bucket=excluded.photo_bucket,bio_flags=excluded.bio_flags
                     WHERE learner_name_controls.observed_at<=?9",
                    params![chat, user, episode, now, identity.name_kind, identity.username, photo, bio, now - RETENTION],
                )?;
            }
            tx.commit()?;
            Ok(true)
        })
        .await
    }
}
