//! Only the classification is cached. Rebuild the human labels from current evidence on every read.

use std::{cmp::Reverse, collections::BTreeSet, sync::Arc};

use rusqlite::{OptionalExtension, params};

use super::control_profiles::eligible_sql;
use super::feature_rules::{PASS_EPISODE, TRUSTED, passer_eligibility};
use super::join_rules::JOIN_PROFILE_MAX_AGE;
use super::learner_features::{LATEST, RETENTION, chat_key};
use super::name_pattern::GROUP_ANONYMOUS_BOT;
use super::probe::PROBE_KICK_SECONDS;
use super::sweep_state::SWEEP_TTL;
use super::{Db, DbError};
use crate::avatar::enabled;
use crate::avatar_model::{MODEL_SHA256, Style};
use crate::config::Settings;
use crate::learner_features::{DAY, hashed};

#[cfg(test)]
mod tests;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS learner_avatar_styles (
    chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, episode INTEGER NOT NULL,
    avatar_hmac TEXT NOT NULL CHECK(length(avatar_hmac)=32 AND avatar_hmac NOT GLOB '*[^0-9a-f]*'),
    style TEXT NOT NULL CHECK(style IN ('anime','real')),
    model_sha256 TEXT NOT NULL, classified_at INTEGER NOT NULL,
    PRIMARY KEY(chat_id,user_id,episode),
    FOREIGN KEY(chat_id,user_id,episode) REFERENCES learner_member_features(chat_id,user_id,episode) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS learner_avatar_styles_age ON learner_avatar_styles(classified_at);
CREATE INDEX IF NOT EXISTS learner_avatar_releases ON permission_actions(chat_id,user_id,created_at)
    WHERE status='succeeded' AND kind IN ('lift','restore','probation');
";

#[derive(Clone)]
pub(crate) struct Subject {
    pub chat: i64,
    pub user: i64,
    pub episode: i64,
    pub avatar: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Label {
    Removed,
    Released,
    Regular,
}

pub(crate) struct Vote {
    pub user: i64,
    pub label: Label,
    pub style: Style,
}

// A local suggestion is not independent evidence against a control. Restrict this
// exception to the two feedback readers, including their nested eligibility CTEs.
pub(super) fn feedback_cases() -> String {
    format!(
        "cases AS NOT MATERIALIZED (SELECT * FROM main.cases x WHERE NOT {})",
        super::moderation::feedback_only_sql("x")
    )
}

// Bind ?1 = retention cutoff, ?2 = now, ?3 = group. Prefer the latest real observation.
// A partial later read can leave an old aggregate HMAC in place. Its own photo bucket
// must confirm the observation, and we never fall back to a superseded join photo.
fn subjects_sql() -> String {
    let joined = format!(
        "f.is_admin=0 AND f.direct_gate_at=f.joined_at AND f.join_photo_bucket IN ('1','2+')
         AND f.join_profile_fetched_at>?1 AND f.join_profile_fetched_at BETWEEN f.direct_gate_at
             AND min(f.direct_gate_at+{JOIN_PROFILE_MAX_AGE},coalesce(f.outcome_at,?2),?2)"
    );
    format!(
        "SELECT f.chat_id,f.user_id,f.episode,
         CASE WHEN ({joined}) AND (f.profile_fetched_at IS NULL OR f.profile_fetched_at<f.join_profile_fetched_at
             OR f.join_avatar_hmac=f.avatar_hmac) THEN f.join_profile_fetched_at
             ELSE f.profile_fetched_at END AS observed_at,
         CASE WHEN f.profile_fetched_at>=coalesce(f.join_profile_fetched_at,0) THEN
            CASE WHEN f.profile_fetched_at>?1 AND f.profile_fetched_at<=?2
              AND f.photo_bucket IN ('1','2+')
              AND CASE WHEN json_valid(f.join_control_profile)
                       THEN json_extract(f.join_control_profile,'$.photo_bucket') END=f.photo_bucket
              AND f.profile_fetched_at>=coalesce(f.joined_at,f.first_post_at,0)
              AND CASE f.profile_fetch_kind
                    WHEN 'outcome' THEN f.outcome IN ('admin_ban','admin_kick')
                        AND f.profile_fetched_at BETWEEN f.outcome_at AND f.outcome_at+60
                    WHEN 'sample' THEN f.profile_sampled_at=f.profile_fetched_at AND f.outcome='none'
                    WHEN 'first_post' THEN f.first_post_at<=f.profile_fetched_at
                    WHEN 'pointer' THEN f.is_admin=0 AND f.joined_at<=f.profile_fetched_at
                  END
              AND (f.outcome_at IS NULL OR f.profile_fetched_at<=f.outcome_at OR f.profile_fetch_kind='outcome')
            THEN f.avatar_hmac END
         WHEN {joined} THEN f.join_avatar_hmac END AS avatar
         FROM learner_member_features f
         WHERE f.chat_id=?3 AND f.user_id>0 AND f.user_id<>{GROUP_ANONYMOUS_BOT}
           AND coalesce(f.is_admin,0)=0 AND f.expires_at>?2 AND f.reversed_at IS NULL
           AND coalesce(f.native_actor_is_bot,0)=0
           AND (f.avatar_hmac IS NOT NULL OR f.join_avatar_hmac IS NOT NULL)
           AND f.episode=(SELECT episode FROM learner_member_features
               WHERE chat_id=f.chat_id AND user_id=f.user_id {LATEST})"
    )
}

// Before per-target success timestamps, a timed sweep needs the exact departure,
// membership and a successful button action inside the card plus execution windows.
// Never infer a human kick from a temporary ban or a probe alone.
pub(super) fn removal_sql() -> String {
    format!("
    f.outcome IN ('admin_kick','admin_ban') AND f.outcome_at>?1 AND f.outcome_at<=?2
    AND f.actioned_at<=f.outcome_at AND coalesce(f.joined_at,f.first_post_at,f.outcome_at)<=f.outcome_at
    AND EXISTS (SELECT 1 FROM learner_feature_removals r
        WHERE (r.chat_id,r.user_id,r.episode,r.at)=(f.chat_id,f.user_id,f.episode,f.outcome_at))
    AND (b.user_id IS NULL OR (b.banned_at=f.outcome_at AND b.join_rule_id IS NULL
         AND b.by_id>0 AND b.by_id NOT IN (f.user_id,?5)))
    AND ((f.outcome='admin_kick' AND b.user_id IS NOT NULL)
        OR (f.outcome='admin_kick' AND b.user_id IS NULL AND EXISTS (
            SELECT 1 FROM member_sweep_entries e JOIN member_sweeps s ON s.id=e.sweep_id
            WHERE e.user_id=f.user_id AND s.source_chat_id=f.chat_id AND s.created_at<=f.outcome_at
              AND s.actor_id>0 AND s.actor_id NOT IN (f.user_id,?5) AND s.card_message_id>0
              AND e.action='kick' AND e.attempted=1 AND e.selected=0 AND e.result='succeeded'
              AND (e.joined_at IS NULL OR f.joined_at IS NULL OR e.joined_at=f.joined_at)
              AND (f.joined_at IS NULL OR f.joined_at<=s.created_at)
              AND (e.kicked_at=f.outcome_at OR (e.kicked_at IS NULL AND e.joined_at=f.joined_at
                AND f.left_at=f.outcome_at AND f.leave_kind='kicked' AND f.leave_detail='gate_temp_ban'
                AND f.outcome_at<s.created_at+2*{SWEEP_TTL}
                AND NOT EXISTS (SELECT 1 FROM message_probes p WHERE (p.chat_id,p.user_id)=(f.chat_id,f.user_id)
                    AND p.state='kick_claimed' AND p.claimed_at BETWEEN f.outcome_at-{PROBE_KICK_SECONDS} AND f.outcome_at)
                AND NOT EXISTS (SELECT 1 FROM sessions x WHERE (x.chat_id,x.user_id)=(f.chat_id,f.user_id)
                    AND x.status IN ('failed','expired') AND x.decided_at=f.outcome_at)))
        ))
        OR (f.left_at=f.outcome_at
            AND NOT EXISTS (SELECT 1 FROM join_rule_native_bans n WHERE (n.chat_id,n.user_id)=(f.chat_id,f.user_id)
                AND (n.banned_at>f.outcome_at OR (n.banned_at=f.outcome_at
                    AND (n.actor_id IS NULL OR n.actor_id<=0 OR n.actor_id IN (f.user_id,?5)))))
            AND (
            (f.outcome='admin_kick' AND f.leave_kind='left' AND f.leave_detail='removed')
            OR (f.outcome='admin_ban' AND f.leave_kind='kicked' AND f.leave_detail='admin_ban'
                AND f.native_actor_is_bot=0))))
    AND {protections}", protections=removal_protections("f.outcome_at"))
}

pub(super) fn removal_protections(at: &str) -> String {
    format!(
        "
    NOT EXISTS (SELECT 1 FROM learner_unbans u WHERE (u.chat_id,u.user_id)=(f.chat_id,f.user_id)
        AND u.updated_at>={at})
    AND NOT EXISTS (SELECT 1 FROM learner_feature_reversals v WHERE (v.chat_id,v.user_id)=(f.chat_id,f.user_id)
        AND v.at>={at} AND v.at-v.min_age>={at})
    AND NOT EXISTS (SELECT 1 FROM member_joins j WHERE (j.chat_id,j.user_id)=(f.chat_id,f.user_id)
        AND j.joined_at>{at})
    AND NOT EXISTS (SELECT 1 FROM member_meta m WHERE (m.chat_id,m.user_id)=(f.chat_id,f.user_id) AND m.approved)
    AND NOT EXISTS (SELECT 1 FROM cases x WHERE (x.chat_id,x.user_id)=(f.chat_id,f.user_id)
        AND x.state IN ('legit','undone','deleted_legit') AND coalesce(x.decided_at,?2)>?1)
    AND NOT EXISTS (SELECT 1 FROM learner_reviews v WHERE (v.chat_id,v.user_id)=(f.chat_id,f.user_id)
        AND v.state='not_ad' AND v.last_hit_at>?1)
    AND NOT EXISTS (SELECT 1 FROM sessions s WHERE (s.chat_id,s.user_id)=(f.chat_id,f.user_id)
        AND s.status IN ('passed','admitted') AND s.decided_at>?1
        AND (s.decided_at>={at} OR s.reason GLOB 'admin*:*'))"
    )
}

// A passed session is committed before the Telegram permission call. Require the
// successful action for that very session, or a verified native human release.
// A subsequent profile fetch may corroborate the same HMAC but cannot backdate a new one.
pub(super) fn release_sql() -> String {
    format!(
        "
    SELECT s.decided_at AS released_at FROM sessions s WHERE (s.chat_id,s.user_id)=(f.chat_id,f.user_id)
        AND s.kind='direct' AND s.status='passed' AND s.created_at<=s.decided_at
        AND s.decided_at BETWEEN t.observed_at AND ?2 AND f.episode={PASS_EPISODE}
        AND ((s.reason GLOB 'admin_ui:*'
              AND CASE WHEN json_valid(s.native_holdout_release)
                       THEN json_extract(s.native_holdout_release,'$.human') END=1
              AND s.reason='admin_ui:' || cast(substr(s.reason,10) AS INTEGER)
              AND cast(substr(s.reason,10) AS INTEGER)>0
              AND cast(substr(s.reason,10) AS INTEGER) NOT IN (f.user_id,?5))
          OR EXISTS (SELECT 1 FROM permission_actions a WHERE (a.chat_id,a.user_id)=(s.chat_id,s.user_id)
              AND a.created_at=s.decided_at AND a.status='succeeded' AND a.kind IN ('lift','restore','probation')
              AND CASE WHEN json_valid(a.payload) THEN
                  a.payload->>'sid'=s.sid AND json_type(a.payload,'$.admin.id')='integer'
                  AND json_extract(a.payload,'$.admin.id')>0
                  AND json_extract(a.payload,'$.admin.id') NOT IN (f.user_id,?5)
                  AND s.reason='admin:' || json_extract(a.payload,'$.admin.id') END))
    UNION ALL SELECT x.decided_at FROM cases x WHERE (x.chat_id,x.user_id)=(f.chat_id,f.user_id)
        AND x.state='legit' AND x.decided_by>0 AND x.decided_by NOT IN (f.user_id,?5)
        AND x.created_at>=coalesce(f.joined_at,member.joined_at,f.first_post_at)
        AND x.decided_at BETWEEN max(x.created_at,t.observed_at) AND ?2
    UNION ALL SELECT e.created_at FROM learner_reviews v CROSS JOIN learner_examples e USING(chat_id,user_id,message_id)
        WHERE (v.chat_id,v.user_id)=(f.chat_id,f.user_id) AND v.state='not_ad'
          AND v.created_at>=coalesce(f.joined_at,member.joined_at,f.first_post_at)
          AND e.source='not_ad' AND e.label=-1 AND e.created_at BETWEEN max(v.last_hit_at,t.observed_at) AND ?2"
    )
}

// Start with the group's passing sessions and probe each episode by primary key.
// Membership in these sets is indexed once, including for non-posting passers.
// Priority 0 = explicit release, 1 = ordinary control, 2 = human removal.
fn labels_sql() -> String {
    format!(
        "WITH {cases}, passers AS MATERIALIZED (
            SELECT f.user_id,f.episode,max(s.has_session_risk) AS risk,
                   max(s.has_session_risk=0 AND ({eligible})) AS mature
            FROM learner_passer_sessions s CROSS JOIN learner_member_features f
              ON (f.chat_id,f.user_id)=(s.chat_id,s.user_id) AND f.episode={PASS_EPISODE}
            WHERE s.chat_id=?3 AND s.decided_at>?1 AND s.decided_at<=?2 AND s.created_at<=s.decided_at
            GROUP BY f.user_id,f.episode
        ), subjects AS ({subjects}), followups AS (
            -- Even a missing photo or an uncertain classification supersedes an older regular vote.
            -- These observations can never replace the photo that a human removed or released.
            SELECT p.user_id,p.episode,p.observed_at,p.avatar_hmac,p.photo_bucket,p.style,p.model_sha256
            FROM learner_control_profiles p JOIN learner_member_features f USING(chat_id,user_id,episode)
            WHERE p.chat_id=?3 AND p.observed_at>?1 AND p.observed_at<=?2
              AND p.observed_at=(SELECT max(n.observed_at) FROM learner_control_profiles n
                  WHERE (n.chat_id,n.user_id,n.episode)=(p.chat_id,p.user_id,p.episode) AND n.observed_at<=?2)
              AND p.observed_at>=coalesce(f.joined_at,f.requested_at,f.first_post_at,p.observed_at)
              AND p.observed_at>=max(coalesce(f.profile_fetched_at,0),coalesce(f.join_profile_fetched_at,0))
              AND f.reversed_at IS NULL AND coalesce(f.native_actor_is_bot,0)=0
        ), labelled AS (
            SELECT f.user_id,f.episode,f.updated_at,t.avatar,a.style,CASE
              WHEN {removal} THEN 2
              WHEN f.outcome='none' AND f.outcome_at IS NULL AND f.frozen_at IS NULL
                AND f.left_at IS NULL AND member.source IS NOT 'left' AND b.user_id IS NULL
                AND (member.joined_at IS NULL OR member.joined_at<=coalesce(f.joined_at,f.first_post_at,m.last_clean_at,0))
                AND NOT EXISTS (SELECT 1 FROM member_joins j WHERE (j.chat_id,j.user_id)=(f.chat_id,f.user_id)
                    AND j.joined_at>coalesce(f.joined_at,f.first_post_at,m.last_clean_at,0))
                AND NOT EXISTS (SELECT 1 FROM member_departures d WHERE (d.chat_id,d.user_id)=(f.chat_id,f.user_id)
                    AND d.left_at>=coalesce(f.joined_at,member.joined_at,f.first_post_at,m.last_clean_at,0))
                AND NOT EXISTS (SELECT 1 FROM learner_member_features n
                    WHERE (n.chat_id,n.user_id)=(f.chat_id,f.user_id) AND n.outcome<>'none' AND n.reversed_at IS NULL)
                AND NOT EXISTS (SELECT 1 FROM learner_feature_removals r
                    WHERE (r.chat_id,r.user_id)=(f.chat_id,f.user_id) AND r.at>?1)
                AND NOT EXISTS (SELECT 1 FROM cases x WHERE (x.chat_id,x.user_id)=(f.chat_id,f.user_id)
                    AND x.state NOT IN ('legit','deleted_legit') AND (x.created_at>?1 OR x.decided_at>?1))
                AND NOT EXISTS (SELECT 1 FROM moderation_mutes mm
                    WHERE (mm.chat_id,mm.user_id)=(f.chat_id,f.user_id))
              THEN CASE
                WHEN EXISTS ({release}) THEN 0
                WHEN f.direct_gate_raid=0 AND f.flagged_at IS NULL AND f.actioned_at IS NULL
                  AND (f.user_id,f.episode) NOT IN (SELECT user_id,episode FROM followups)
                  AND (f.user_id,f.episode) NOT IN (SELECT user_id,episode FROM passers WHERE risk)
                  AND ((f.user_id,f.episode) IN (SELECT user_id,episode FROM passers WHERE mature)
                    OR (({TRUSTED} OR m.join_rule_veteran) AND m.clean_msgs>0 AND m.last_clean_at>?1
                        AND m.last_clean_at BETWEEN coalesce(f.joined_at,member.joined_at,f.first_post_at,0) AND ?2))
                  AND NOT EXISTS (SELECT 1 FROM sessions s WHERE (s.chat_id,s.user_id)=(f.chat_id,f.user_id)
                      AND s.status='passed' AND s.reason GLOB 'admin*:*' AND s.decided_at>?1)
                  AND NOT EXISTS (SELECT 1 FROM cases x WHERE (x.chat_id,x.user_id)=(f.chat_id,f.user_id)
                      AND x.state IN ('legit','deleted_legit') AND x.decided_at>?1)
                  AND NOT EXISTS (SELECT 1 FROM learner_reviews v WHERE (v.chat_id,v.user_id)=(f.chat_id,f.user_id)
                      AND (v.created_at>?1 OR v.last_hit_at>?1 OR v.sent_at>?1))
                  AND NOT EXISTS (SELECT 1 FROM permission_actions a WHERE (a.chat_id,a.user_id)=(f.chat_id,f.user_id)
                      AND a.kind IN ('moderation_hold','moderation_expiry_restore'))
                  AND f.user_id NOT IN (SELECT user_id FROM learner_examples
                      WHERE chat_id=?3 AND created_at>?1 AND label=1)
                THEN 1 END
            END AS label
            FROM subjects t JOIN learner_member_features f USING(chat_id,user_id,episode)
            LEFT JOIN learner_avatar_styles a ON (a.chat_id,a.user_id,a.episode)=(t.chat_id,t.user_id,t.episode)
                AND a.avatar_hmac=t.avatar AND a.model_sha256=?4 AND a.classified_at>?1 AND a.classified_at<=?2
            LEFT JOIN member_meta m ON (m.chat_id,m.user_id)=(t.chat_id,t.user_id)
            LEFT JOIN members member ON (member.chat_id,member.user_id)=(t.chat_id,t.user_id)
            LEFT JOIN bans b ON (b.chat_id,b.user_id)=(t.chat_id,t.user_id)
            WHERE length(t.avatar)=32 AND t.avatar NOT GLOB '*[^0-9a-f]*'
              AND NOT EXISTS (SELECT 1 FROM join_rule_hits h
                  WHERE (h.chat_id,h.user_id)=(f.chat_id,f.user_id) AND h.action='ban')
        )",
        cases = feedback_cases(),
        eligible = passer_eligibility(DAY),
        subjects = subjects_sql(),
        removal = removal_sql(),
        release = release_sql()
    )
}

impl Db {
    pub(crate) async fn avatar_digest(&self, chat: i64, identity: &str) -> Result<Option<String>, DbError> {
        if identity.is_empty() {
            return Ok(None);
        }
        let identity = identity.to_owned();
        self.call(move |conn| Ok(chat_key(conn, chat)?.map(|key| hashed(&key, b"avatar", &identity))))
            .await
    }

    pub(crate) async fn join_avatar_digest(
        &self,
        chat: i64,
        user: i64,
        joined: i64,
        now: i64,
    ) -> Result<Option<String>, DbError> {
        self.call(move |conn| {
            conn.prepare_cached(&format!(
                "SELECT join_avatar_hmac FROM learner_member_features WHERE chat_id=?1 AND user_id=?2
                 AND joined_at=?3 AND direct_gate_at=?3 AND is_admin=0 AND left_at IS NULL AND outcome='none'
                 AND expires_at>?4 AND join_profile_fetched_at BETWEEN ?3 AND min(?3+{JOIN_PROFILE_MAX_AGE},?4)
                 AND join_profile_fetched_at>?5 AND join_photo_bucket IN ('1','2+')
                 AND length(join_avatar_hmac)=32 AND join_avatar_hmac NOT GLOB '*[^0-9a-f]*'
                 AND episode=(SELECT episode FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 {LATEST})"
            ))?
            .query_row(params![chat, user, joined, now, now.saturating_sub(RETENTION)], |r| {
                r.get(0)
            })
            .optional()
        })
        .await
    }

    pub(crate) async fn save_avatar_style(&self, subject: Subject, style: Style, now: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            let Subject {
                chat,
                user,
                episode,
                avatar,
            } = subject;
            let changed = conn
                .prepare_cached(&format!(
                "INSERT INTO learner_avatar_styles(chat_id,user_id,episode,avatar_hmac,style,model_sha256,classified_at)
                 SELECT chat_id,user_id,episode,avatar,?7,?8,?2 FROM ({})
                 WHERE user_id=?4 AND episode=?5 AND avatar=?6 AND length(avatar)=32 AND avatar NOT GLOB '*[^0-9a-f]*'
                 ON CONFLICT DO UPDATE SET avatar_hmac=excluded.avatar_hmac,style=excluded.style,
                    model_sha256=excluded.model_sha256,classified_at=excluded.classified_at
                 WHERE classified_at<=excluded.classified_at", subjects_sql()
            ))?
                .execute(params![
                    now.saturating_sub(RETENTION),
                    now,
                    chat,
                    user,
                    episode,
                    avatar,
                    style.key(),
                    MODEL_SHA256
                ])?;
            Ok(changed == 1)
        })
        .await
    }

    pub(crate) async fn avatar_style(
        &self,
        chat: i64,
        user: i64,
        avatar: &str,
        now: i64,
    ) -> Result<Option<Style>, DbError> {
        let avatar = avatar.to_owned();
        self.call(move |conn| {
            conn.prepare_cached(&format!(
                "SELECT a.style='anime' FROM ({}) s JOIN learner_avatar_styles a USING(chat_id,user_id,episode)
                 WHERE s.user_id=?4 AND s.avatar=?5 AND a.avatar_hmac=s.avatar AND a.model_sha256=?6
                   AND a.classified_at>?1 AND a.classified_at<=?2",
                subjects_sql()
            ))?
            .query_row(
                params![now.saturating_sub(RETENTION), now, chat, user, avatar, MODEL_SHA256],
                |r| Ok(if r.get(0)? { Style::Anime } else { Style::Real }),
            )
            .optional()
        })
        .await
    }

    pub(crate) async fn avatar_style_chats(&self, now: i64) -> Result<Vec<i64>, DbError> {
        self.call(move |conn| {
            conn.prepare_cached(
                "SELECT chat_id FROM learner_avatar_styles
                 WHERE classified_at>?1 AND classified_at<=?2 AND model_sha256=?3
                 UNION SELECT chat_id FROM learner_control_profiles
                 WHERE observed_at>?1 AND observed_at<=?2 AND model_sha256=?3 AND style IN ('anime','real')
                 ORDER BY chat_id",
            )?
            .query_map(params![now.saturating_sub(RETENTION), now, MODEL_SHA256], |r| r.get(0))?
            .collect()
        })
        .await
    }

    pub(crate) async fn avatar_history(
        &self,
        settings: Arc<Settings>,
        now: i64,
        limit: usize,
    ) -> Result<Vec<Subject>, DbError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.call(move |conn| {
            let since = now.saturating_sub(RETENTION);
            let mut chats = conn.prepare_cached(
                "SELECT DISTINCT chat_id FROM learner_member_features JOIN learner_feature_chat_keys USING(chat_id)
                 WHERE expires_at>?1 AND (avatar_hmac IS NOT NULL OR join_avatar_hmac IS NOT NULL)",
            )?;
            let mut selected = BTreeSet::new();
            let mut candidates = conn.prepare_cached(&format!(
                "{} SELECT label,updated_at,user_id,episode,avatar FROM labelled
                 WHERE label IS NOT NULL AND style IS NULL ORDER BY label,updated_at DESC,user_id LIMIT ?6",
                labels_sql()
            ))?;
            for chat in chats.query_map([now], |r| r.get::<_, i64>(0))? {
                let chat = chat?;
                if !enabled(&settings, chat) {
                    continue;
                }
                let mut rows = candidates.query(params![
                    since,
                    now,
                    chat,
                    MODEL_SHA256,
                    GROUP_ANONYMOUS_BOT,
                    i64::try_from(limit).unwrap_or(i64::MAX)
                ])?;
                while let Some(row) = rows.next()? {
                    selected.insert((
                        row.get::<_, i64>(0)?,
                        Reverse(row.get::<_, i64>(1)?),
                        chat,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                    ));
                    if selected.len() > limit {
                        selected.pop_last();
                    }
                }
            }
            Ok(selected
                .into_iter()
                .map(|(_, _, chat, user, episode, avatar)| Subject {
                    chat,
                    user,
                    episode,
                    avatar,
                })
                .collect())
        })
        .await
    }

    pub(crate) async fn avatar_votes(&self, chat: i64, now: i64) -> Result<Vec<Vote>, DbError> {
        self.call(move |conn| {
            // Only classified users can vote. Keep *all* their episodes and sessions for risk checks.
            // Scope the supplemental eligibility join separately so existing votes do not amplify it.
            conn.prepare_cached(&format!(
                "WITH voters AS MATERIALIZED (
                    SELECT user_id FROM learner_avatar_styles
                    WHERE chat_id=?3 AND classified_at>?1 AND classified_at<=?2 AND model_sha256=?4
                    UNION SELECT user_id FROM learner_control_profiles
                    WHERE chat_id=?3 AND observed_at>?1 AND observed_at<=?2 AND model_sha256=?4 AND style IS NOT NULL
                 ), learner_member_features AS NOT MATERIALIZED (
                    SELECT * FROM main.learner_member_features WHERE chat_id=?3 AND user_id IN (SELECT user_id FROM voters)
                 ), learner_passer_sessions AS NOT MATERIALIZED (
                    SELECT * FROM main.learner_passer_sessions WHERE chat_id=?3 AND user_id IN (SELECT user_id FROM voters)
                 ), votes AS (
                 {}, eligible AS (
                    WITH learner_member_features AS NOT MATERIALIZED (
                        SELECT * FROM main.learner_member_features WHERE chat_id=?3 AND user_id IN (SELECT user_id FROM followups)
                    ), learner_passer_sessions AS NOT MATERIALIZED (
                        SELECT * FROM main.learner_passer_sessions WHERE chat_id=?3 AND user_id IN (SELECT user_id FROM followups)
                    )
                    SELECT * FROM ({})
                 )
                 SELECT user_id,label,style='anime' FROM labelled WHERE label IS NOT NULL AND style IS NOT NULL
                 UNION ALL
                 SELECT p.user_id,1,p.style='anime' FROM followups p JOIN eligible e USING(user_id,episode)
                 WHERE (e.active_clean OR (e.mature AND e.pass_at<=p.observed_at))
                   AND p.photo_bucket IN ('1','2+') AND length(p.avatar_hmac)=32 AND p.avatar_hmac NOT GLOB '*[^0-9a-f]*'
                   AND p.style IN ('anime','real') AND p.model_sha256=?4
                   AND p.user_id NOT IN (SELECT user_id FROM labelled WHERE label IN (0,2))
                   AND NOT EXISTS (SELECT 1 FROM sessions s WHERE (s.chat_id,s.user_id)=(?3,p.user_id)
                       AND s.status='passed' AND s.reason GLOB 'admin*:*' AND s.decided_at>?1)
                   AND NOT EXISTS (SELECT 1 FROM cases x WHERE (x.chat_id,x.user_id)=(?3,p.user_id)
                       AND x.state IN ('legit','deleted_legit','undone') AND x.decided_at>?1)
                   AND NOT EXISTS (SELECT 1 FROM join_rule_hits h WHERE (h.chat_id,h.user_id)=(?3,p.user_id)
                       AND h.action='ban')
                 ) SELECT * FROM votes",
                labels_sql(),
                eligible_sql()
            ))?
            .query_map(
                params![
                    now.saturating_sub(RETENTION),
                    now,
                    chat,
                    MODEL_SHA256,
                    GROUP_ANONYMOUS_BOT
                ],
                |r| {
                    Ok(Vote {
                        user: r.get(0)?,
                        label: match r.get::<_, i64>(1)? {
                            0 => Label::Released,
                            1 => Label::Regular,
                            _ => Label::Removed,
                        },
                        style: if r.get(2)? { Style::Anime } else { Style::Real },
                    })
                },
            )?
            .collect()
        })
        .await
    }
}
