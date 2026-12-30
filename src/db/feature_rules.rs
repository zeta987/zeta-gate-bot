//! Additive storage for rules that can only run in shadow.

use std::collections::HashSet;
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, Row, params};
use tokio::sync::mpsc;

use super::{Db, DbError};
use crate::config::Settings;
use crate::feature_rules::{self, Cohort, Conjunction, Episode, Facts, Proposal};
use crate::learner_features;

pub(super) const V8: &str = "
CREATE TABLE IF NOT EXISTS learner_feature_candidates (
    id INTEGER PRIMARY KEY, run_id INTEGER NOT NULL REFERENCES learner_runs(id) ON DELETE CASCADE,
    predicates TEXT NOT NULL, selected INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL DEFAULT 'pending'
);
CREATE INDEX IF NOT EXISTS learner_feature_candidates_run ON learner_feature_candidates(run_id,id);
CREATE TABLE IF NOT EXISTS learner_feature_rules (
    id INTEGER PRIMARY KEY, predicates TEXT NOT NULL UNIQUE,
    state TEXT NOT NULL CHECK(state IN ('shadow','rejected','suspended','disabled')),
    created_at INTEGER NOT NULL, shadow_until INTEGER
);
CREATE TABLE IF NOT EXISTS learner_feature_hits (
    rule_id INTEGER NOT NULL REFERENCES learner_feature_rules(id),
    chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, episode INTEGER NOT NULL,
    hit_at INTEGER NOT NULL, trusted INTEGER NOT NULL, positive_at INTEGER, cleared_at INTEGER,
    PRIMARY KEY(rule_id,chat_id,user_id,episode),
    FOREIGN KEY(chat_id,user_id,episode) REFERENCES learner_member_features(chat_id,user_id,episode) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS learner_feature_hits_member ON learner_feature_hits(chat_id,user_id,episode);
CREATE INDEX IF NOT EXISTS learner_feature_hits_age ON learner_feature_hits(hit_at);
CREATE TABLE IF NOT EXISTS learner_profile_signals (
    chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, episode INTEGER NOT NULL,
    confirmed_destination INTEGER NOT NULL DEFAULT 0, shared_avatar INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(chat_id,user_id,episode),
    FOREIGN KEY(chat_id,user_id,episode) REFERENCES learner_member_features(chat_id,user_id,episode) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS learner_features_avatar ON learner_member_features(chat_id,avatar_hmac)
    WHERE avatar_hmac IS NOT NULL;
";

pub(super) const PASSER_INDEXES: &str = "
CREATE INDEX IF NOT EXISTS learner_passer_mutes ON permission_actions(chat_id,user_id,created_at)
    WHERE kind IN ('moderation_hold','moderation_expiry_restore');
CREATE INDEX IF NOT EXISTS learner_passer_review_hits ON learner_hits(review_id,created_at)
    WHERE review_id IS NOT NULL;
";

const DAY: i64 = 86400;
const CONTROL_WINDOW: i64 = 30 * DAY;
pub(super) const POSITIVE: &str = "f.actioned_at IS NOT NULL AND f.reversed_at IS NULL
    AND EXISTS (SELECT 1 FROM learner_feature_positive_evidence e
                WHERE (e.chat_id,e.user_id,e.episode)=(f.chat_id,f.user_id,f.episode))";
pub(super) const TRUSTED: &str = "(coalesce(m.approved,0) OR coalesce(m.clean_msgs,0)>=3
    OR coalesce(f.joined_at,member.joined_at)<=?2-2592000) IS TRUE";

// Gate evidence shares episode matching and exclusions, while each group counts its own evidence.
// The timeout marker outlives the strike used for the seven-day ban decision.
pub(super) const VERIFICATION_EPISODES: &str = "
WITH gate_evidence(chat_id,user_id,created_at,at,attempt_key,kind) AS (
    SELECT s.chat_id,s.user_id,s.created_at,r.at,r.attempt_key,'rejected'
    FROM sessions s JOIN verification_rejections r USING(sid)
    WHERE s.kind='direct' AND s.review_requested=0 AND (
        s.status='failed' AND (s.reason GLOB 'cap_failed:*' OR s.reason GLOB 'risk:*') OR
        s.status='expired' AND s.reason='timeout' AND s.flags IS NULL
    ) AND s.decided_at<=?2 AND r.at BETWEEN max(s.created_at,?1) AND s.decided_at AND r.at<s.expires_at
    UNION ALL
    SELECT chat_id,user_id,created_at,unstarted_timeout_at,NULL,'unstarted' FROM sessions
    WHERE kind='direct' AND unstarted_timeout_at BETWEEN ?1 AND ?2
    UNION ALL
    SELECT s.chat_id,s.user_id,s.created_at,g.at,NULL,'unstarted' FROM gate_strikes g
    JOIN sessions s USING(sid,chat_id,user_id)
    WHERE s.kind='direct' AND s.unstarted_timeout_at IS NULL AND g.at BETWEEN ?1 AND ?2
    UNION ALL
    SELECT j.chat_id,j.user_id,coalesce((
        SELECT max(s.created_at) FROM sessions s WHERE s.chat_id=j.chat_id AND s.user_id=j.user_id
            AND s.kind='direct' AND s.reason='raid' AND s.decided_at=j.at
    ),j.at),j.at,NULL,'raid'
    FROM gate_raid_joiners j WHERE j.at BETWEEN ?1 AND ?2
), eligible_evidence AS MATERIALIZED (
    SELECT f.chat_id,f.user_id,f.episode,r.at,r.attempt_key,r.kind
    FROM gate_evidence r JOIN learner_member_features f USING(chat_id,user_id)
    WHERE f.joined_at<=r.created_at AND (f.left_at IS NULL OR r.at<=f.left_at)
      AND f.joined_at>?2-2592000 AND f.expires_at>?2 AND f.profile_sampled_at IS NULL AND coalesce(f.is_admin,0)=0
      AND NOT f.verified AND (f.reversed_at IS NULL OR f.reversed_at>?2)
      AND NOT EXISTS (
          SELECT 1 FROM learner_member_features n
          WHERE n.chat_id=f.chat_id AND n.user_id=f.user_id
            AND n.joined_at BETWEEN f.joined_at AND CASE WHEN r.kind='rejected' THEN r.at ELSE r.created_at END
            AND (n.joined_at,n.episode)>(f.joined_at,f.episode)
      ) AND NOT EXISTS (
          SELECT 1 FROM member_meta m WHERE m.chat_id=f.chat_id AND m.user_id=f.user_id
              AND (m.approved OR m.clean_msgs>=3)
      ) AND NOT EXISTS (
          SELECT 1 FROM sessions p WHERE p.chat_id=f.chat_id AND p.user_id=f.user_id
              AND p.status IN ('passed','admitted')
              AND p.decided_at BETWEEN r.at AND ?2
      ) AND NOT EXISTS (
          SELECT 1 FROM learner_member_features n WHERE n.chat_id=f.chat_id AND n.user_id=f.user_id
              AND (n.reversed_at BETWEEN r.at AND ?2 OR n.verified AND
                  coalesce(n.joined_at,n.requested_at,n.first_post_at,n.updated_at) BETWEEN r.at AND ?2)
      ) AND NOT EXISTS (
          SELECT 1 FROM learner_feature_reversals cleared WHERE cleared.chat_id=f.chat_id
              AND cleared.user_id=f.user_id AND cleared.min_age=0 AND cleared.at BETWEEN r.at AND ?2
      ) AND NOT EXISTS (
          SELECT 1 FROM cases c WHERE c.chat_id=f.chat_id AND c.user_id=f.user_id
              AND c.state IN ('legit','undone','deleted_legit') AND c.decided_at BETWEEN r.at AND ?2
      ) AND NOT EXISTS (
          SELECT 1 FROM learner_unbans u WHERE u.chat_id=f.chat_id AND u.user_id=f.user_id
              AND u.updated_at BETWEEN r.at AND ?2
      ) AND NOT EXISTS (
          SELECT 1 FROM learner_reviews v WHERE v.chat_id=f.chat_id AND v.user_id=f.user_id
              AND v.state='not_ad' AND v.created_at<=?2
      ) AND NOT EXISTS (
          SELECT 1 FROM learner_examples e WHERE e.chat_id=f.chat_id AND e.user_id=f.user_id
              AND e.label=-1 AND e.source='not_ad' AND e.created_at BETWEEN r.at AND ?2
      )
), verification_members AS (
    SELECT chat_id,user_id,max(at) AS at FROM eligible_evidence WHERE kind='rejected'
    GROUP BY chat_id,user_id HAVING count(DISTINCT attempt_key)>=2
), verification_episodes AS (
    SELECT DISTINCT a.chat_id,a.user_id,a.episode,a.at
    FROM eligible_evidence a JOIN verification_members m USING(chat_id,user_id,at) WHERE a.kind='rejected'
), unstarted_episodes AS (
    SELECT chat_id,user_id,episode,max(at) AS at FROM eligible_evidence WHERE kind='unstarted'
    GROUP BY chat_id,user_id,episode
), raid_episodes AS (
    SELECT chat_id,user_id,episode,max(at) AS at FROM eligible_evidence WHERE kind='raid'
    GROUP BY chat_id,user_id,episode
)";

#[derive(Clone, Copy)]
pub(super) enum Outcome {
    Positive,
    Cleared,
}

pub(super) struct Change {
    pub chat: i64,
    pub user: i64,
    pub snapshot: Option<Box<Snapshot>>,
    pub at: i64,
    pub outcome: Option<Outcome>,
    pub compare_avatar_peers: bool,
    pub signals: bool,
    pub confirmed: bool,
    pub new_account_cutoff: i64,
}

pub(super) enum Work {
    Changed(Change),
    #[cfg(test)]
    Flush(tokio::sync::oneshot::Sender<()>),
}

// Only C1 captures send these notices. The worker never receives a Bot or a sender lock.
pub(super) async fn run(connection: tokio_rusqlite::Connection, mut work: mpsc::UnboundedReceiver<Work>) {
    while let Some(work) = work.recv().await {
        match work {
            Work::Changed(change) => {
                if connection.call(move |conn| evaluate(conn, change)).await.is_err() {
                    tracing::warn!(code = "db", "could not evaluate learner feature rules");
                }
            }
            #[cfg(test)]
            Work::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

const EPISODE_FIELDS: &str = "f.chat_id,f.user_id,f.episode,f.outcome_at,f.reversed_at,f.avatar_hmac,
    f.is_premium,f.name_script,f.name_styled,f.has_username,f.photo_bucket,f.bio_flags,f.pchat_flags,
    f.bio_has_confirmed_destination,f.bio_changed_since_join,f.first_post_at IS NOT NULL,
    f.min_edit_age_bkt,f.post_leave_bkt,f.join_post_bkt,f.msg_flags,
    coalesce(m.approved,0),coalesce(f.joined_at,member.joined_at),coalesce(m.clean_msgs,0)";
const EPISODES: &str = "FROM learner_member_features f LEFT JOIN member_meta m USING(chat_id,user_id)
    LEFT JOIN members member USING(chat_id,user_id)";
const IN_SCOPE: &str = "coalesce(f.is_admin,0)=0 AND f.expires_at>?2";
const AVATAR_PEERS: &str = "p.actioned_at IS NOT NULL AND p.reversed_at IS NULL
    AND coalesce(p.is_admin,0)=0 AND p.outcome_at<=?2 AND p.expires_at>?2 AND p.profile_sampled_at IS NULL
    AND EXISTS (SELECT 1 FROM learner_feature_positive_evidence e
                WHERE (e.chat_id,e.user_id,e.episode)=(p.chat_id,p.user_id,p.episode))";

pub(super) struct Snapshot {
    chat: i64,
    user: i64,
    episode: i64,
    outcome_at: Option<i64>,
    reversed_at: Option<i64>,
    avatar: Option<String>,
    facts: Facts,
}

impl Snapshot {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            chat: row.get(0)?,
            user: row.get(1)?,
            episode: row.get(2)?,
            outcome_at: row.get(3)?,
            reversed_at: row.get(4)?,
            avatar: row.get(5)?,
            facts: Facts {
                premium: row.get(6)?,
                script: row.get(7)?,
                styled: row.get(8)?,
                username: row.get(9)?,
                photo_bucket: row.get(10)?,
                bio: row.get(11)?,
                channel: row.get(12)?,
                bio_confirmed: row.get(13)?,
                bio_changed: row.get(14)?,
                posted: row.get(15)?,
                edit_bucket: row.get(16)?,
                leave_bucket: row.get(17)?,
                join_bucket: row.get(18)?,
                flags: row.get(19)?,
                approved: row.get(20)?,
                joined_at: row.get(21)?,
                clean: row.get(22)?,
            },
        })
    }

    fn avatar_shared(&self, conn: &Connection, at: i64) -> rusqlite::Result<Option<bool>> {
        if self.facts.photo_bucket.as_deref() == Some("0") {
            return Ok(Some(false));
        }
        let Some(avatar) = &self.avatar else { return Ok(None) };
        conn.prepare_cached(&format!(
            "SELECT count(*)=2 FROM (
            SELECT 1 FROM learner_member_features p WHERE p.chat_id=?1 AND p.avatar_hmac=?3
              AND (p.user_id,p.episode)<>(?4,?5) AND {AVATAR_PEERS} LIMIT 2
        )"
        ))?
        .query_row(params![self.chat, at, avatar, self.user, self.episode], |row| {
            row.get(0)
        })
    }
}

pub(super) fn snapshot(conn: &Connection, chat: i64, user: i64, episode: i64, at: i64) -> Option<Box<Snapshot>> {
    let result = conn
        .prepare_cached(&format!(
            "SELECT {EPISODE_FIELDS} {EPISODES} WHERE {IN_SCOPE}
        AND f.chat_id=?1 AND f.user_id=?3 AND f.episode=?4"
        ))
        .and_then(|mut stmt| {
            stmt.query_row(params![chat, at, user, episode], Snapshot::from_row)
                .optional()
        });
    match result {
        Ok(row) => row.map(Box::new),
        Err(_) => {
            tracing::warn!(code = "db", "could not snapshot learner feature row");
            None
        }
    }
}

fn evaluate(conn: &mut Connection, change: Change) -> rusqlite::Result<()> {
    let Change {
        chat,
        user,
        at,
        outcome,
        compare_avatar_peers,
        signals,
        confirmed,
        new_account_cutoff,
        snapshot,
    } = change;
    let tx = conn.transaction()?;
    let rules = {
        let mut stmt = tx.prepare_cached(
            "SELECT id,predicates FROM learner_feature_rules
             WHERE state='shadow' AND created_at<=? AND (SELECT NOT paused FROM learner_state WHERE id=1)",
        )?;
        stmt.query_map([at], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .filter_map(|row| match row {
                Ok((id, key)) => Conjunction::parse(&key).map(|rule| Ok((id, rule))),
                Err(error) => Some(Err(error)),
            })
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if let Some(current) =
        snapshot.filter(|_| (!rules.is_empty() || signals) && !matches!(outcome, Some(Outcome::Cleared)))
    {
        let record = |member: &Snapshot, confirmed: bool| -> rusqlite::Result<()> {
            let shared = member.avatar_shared(&tx, at)?;
            let cells = member
                .facts
                .cells(at, shared, feature_rules::new_account(member.user, new_account_cutoff));
            let trusted = member.facts.trusted(at);
            for &(rule_id, rule) in &rules {
                if rule.hits(&cells) {
                    tx.execute(
                        "INSERT INTO learner_feature_hits(rule_id,chat_id,user_id,episode,hit_at,trusted)
                         SELECT ?1,?2,?3,?4,?5,?6 WHERE EXISTS (
                             SELECT 1 FROM learner_member_features WHERE chat_id=?2 AND user_id=?3 AND episode=?4
                         ) ON CONFLICT(rule_id,chat_id,user_id,episode)
                         DO UPDATE SET trusted=max(trusted,excluded.trusted),hit_at=min(hit_at,excluded.hit_at)",
                        params![rule_id, chat, member.user, member.episode, at, trusted],
                    )?;
                }
            }
            let shared = shared.unwrap_or(false);
            if signals && (confirmed || shared) {
                tx.execute(
                    "INSERT INTO learner_profile_signals SELECT ?1,?2,?3,?4,?5 WHERE EXISTS (
                        SELECT 1 FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 AND episode=?3
                     )
                     ON CONFLICT(chat_id,user_id,episode) DO UPDATE SET
                       confirmed_destination=max(confirmed_destination,excluded.confirmed_destination),
                       shared_avatar=max(shared_avatar,excluded.shared_avatar)",
                    params![chat, member.user, member.episode, confirmed, shared],
                )?;
            }
            Ok(())
        };
        record(&current, confirmed)?;
        if compare_avatar_peers
            && current.outcome_at.is_some()
            && current.reversed_at.is_none()
            && let Some(avatar) = &current.avatar
        {
            let mut stmt = tx.prepare_cached(&format!(
                "SELECT {EPISODE_FIELDS} {EPISODES} WHERE {IN_SCOPE}
                AND f.chat_id=?1 AND f.avatar_hmac=?3 AND (f.user_id,f.episode)<>(?4,?5)
                AND f.reversed_at IS NULL AND f.updated_at<=?2"
            ))?;
            let peers = stmt.query_map(params![chat, at, avatar, user, current.episode], Snapshot::from_row)?;
            for peer in peers {
                record(&peer?, false)?;
            }
        }
    }
    if let Some(outcome) = outcome {
        let column = match outcome {
            Outcome::Positive => "positive_at",
            Outcome::Cleared => "cleared_at",
        };
        tx.execute(
            &format!(
                "UPDATE learner_feature_hits SET {column}=coalesce({column},?3)
                      WHERE chat_id=?1 AND user_id=?2 AND hit_at<=?3"
            ),
            params![chat, user, at],
        )?;
        if matches!(outcome, Outcome::Cleared) {
            tx.execute(
                "UPDATE learner_feature_rules SET state='suspended' WHERE state='shadow' AND id IN (
                     SELECT rule_id FROM learner_feature_hits WHERE chat_id=?1 AND user_id=?2 AND hit_at<=?3
                 )",
                params![chat, user, at],
            )?;
        }
    }
    tx.commit()
}

pub(super) fn store_candidate(conn: &Connection, run: i64, proposal: &Proposal) -> rusqlite::Result<i64> {
    conn.query_row(
        "INSERT INTO learner_feature_candidates(run_id,predicates) VALUES(?,?) RETURNING -id",
        params![run, proposal.candidate.rule.key()],
        |row| row.get(0),
    )
}

pub(super) fn stale_candidates(
    conn: &Connection,
    ids: impl Iterator<Item = i64>,
    settings: &Settings,
    now: i64,
) -> rusqlite::Result<HashSet<i64>> {
    let mut ids = ids.peekable();
    if ids.peek().is_none() {
        return Ok(HashSet::new());
    }
    let mut stmt = conn.prepare_cached("SELECT predicates FROM learner_feature_candidates WHERE id=?")?;
    let mut candidates = Vec::new();
    for id in ids {
        let key: String = stmt.query_row([-id], |row| row.get(0))?;
        candidates.push((id, Conjunction::parse(&key)));
    }
    let episodes = query_episodes(
        conn,
        crate::learner::since(settings, now),
        now,
        settings.learner_new_account_id_cutoff,
        |chat| learner_features::enabled(settings, chat),
    )?;
    let episodes = feature_rules::dedup_gate_evidence(episodes);
    Ok(candidates
        .into_iter()
        .filter_map(|(id, rule)| {
            rule.is_none_or(|rule| !feature_rules::still_supported(rule, &episodes))
                .then_some(id)
        })
        .collect())
}

#[derive(Debug)]
pub(crate) struct Rule {
    pub id: i64,
    pub label: String,
    pub state: String,
    pub hits: i64,
    pub trusted: i64,
    pub positive: i64,
    pub cleared: i64,
}

pub(super) const PASS_EPISODE: &str = "(
    SELECT n.episode FROM learner_member_features n WHERE (n.chat_id,n.user_id)=(s.chat_id,s.user_id)
      AND n.joined_at<=s.created_at AND (n.left_at IS NULL OR n.left_at>=s.created_at)
      ORDER BY n.joined_at DESC,n.episode DESC LIMIT 1
)";
const NO_REJOIN_DURING_PASS: &str = "NOT EXISTS (
    SELECT 1 FROM learner_member_features n WHERE (n.chat_id,n.user_id)=(s.chat_id,s.user_id)
      AND n.joined_at>s.created_at AND n.joined_at<=s.decided_at
)";

// Event::Legit writes an action marker at the decision timestamp and may write the flag there too.
// The earlier recorded action, if any, remains adverse and is checked independently.
const PASSER_FEATURE_RISK: &str = "EXISTS (
    SELECT 1 FROM learner_member_features n WHERE (n.chat_id,n.user_id)=(s.chat_id,s.user_id) AND (
        n.frozen_at BETWEEN s.decided_at AND ?2
        OR (n.leave_kind='kicked' OR n.leave_detail='removed') AND n.left_at BETWEEN s.decided_at AND ?2
        OR n.actioned_at BETWEEN s.decided_at AND ?2 AND NOT EXISTS (
            SELECT 1 FROM cases c WHERE (c.chat_id,c.user_id)=(n.chat_id,n.user_id)
              AND c.state='legit' AND c.decided_at=n.actioned_at
              AND (n.joined_at IS NULL OR c.created_at>=n.joined_at)
              AND (n.left_at IS NULL OR c.created_at<=n.left_at)
        )
        OR n.flagged_at BETWEEN s.decided_at AND ?2 AND NOT EXISTS (
            SELECT 1 FROM cases c WHERE (c.chat_id,c.user_id)=(n.chat_id,n.user_id)
              AND c.state='legit' AND c.decided_at BETWEEN n.flagged_at AND ?2
              AND (n.flagged_at IN (c.created_at,c.decided_at) OR EXISTS (
                  SELECT 1 FROM revisions rev WHERE (rev.chat_id,rev.message_id,rev.revision)=(c.chat_id,c.message_id,c.revision)
                    AND coalesce(rev.edit_date,rev.date)=n.flagged_at
              ))
              AND (n.joined_at IS NULL OR c.created_at>=n.joined_at)
              AND (n.left_at IS NULL OR c.created_at<=n.left_at)
        )
    )
)";

pub(super) fn passer_eligibility(minimum_age: i64) -> String {
    let feedback_only = super::moderation::feedback_only_sql("c");
    format!(
        "s.decided_at BETWEEN ?1 AND ?2-{minimum_age}
          AND coalesce(f.is_admin,0)=0 AND coalesce(f.direct_gate_raid,0)=0
          AND (f.left_at IS NULL OR f.left_at>=s.decided_at)
          AND NOT {PASSER_FEATURE_RISK}
          AND NOT EXISTS (
              SELECT 1 FROM learner_feature_positive_evidence e
                WHERE (e.chat_id,e.user_id,e.episode)=(f.chat_id,f.user_id,f.episode)
          ) AND {NO_REJOIN_DURING_PASS} AND NOT EXISTS (
              SELECT 1 FROM cases c WHERE (c.chat_id,c.user_id)=(s.chat_id,s.user_id)
                AND (c.created_at BETWEEN s.decided_at AND ?2 OR c.decided_at BETWEEN s.decided_at AND ?2)
                AND NOT {feedback_only}
                AND NOT ((c.state='legit' AND c.decided_at<=?2) IS TRUE)
          ) AND NOT EXISTS (
              SELECT 1 FROM bans b WHERE (b.chat_id,b.user_id)=(s.chat_id,s.user_id)
                AND b.banned_at BETWEEN s.decided_at AND ?2
          ) AND NOT EXISTS (
              SELECT 1 FROM learner_feature_removals r WHERE (r.chat_id,r.user_id)=(s.chat_id,s.user_id)
                AND r.at BETWEEN s.decided_at AND ?2
          ) AND NOT EXISTS (
              SELECT 1 FROM moderation_mutes m WHERE (m.chat_id,m.user_id)=(s.chat_id,s.user_id)
                AND m.applied_at BETWEEN s.decided_at AND ?2
          ) AND NOT EXISTS (
              SELECT 1 FROM permission_actions a WHERE (a.chat_id,a.user_id)=(s.chat_id,s.user_id)
                AND a.kind IN ('moderation_hold','moderation_expiry_restore')
                AND a.created_at BETWEEN s.decided_at AND ?2
          ) AND NOT EXISTS (
              SELECT 1 FROM learner_reviews v WHERE (v.chat_id,v.user_id)=(s.chat_id,s.user_id)
                AND (v.created_at BETWEEN s.decided_at AND ?2
                  OR v.last_hit_at BETWEEN s.decided_at AND ?2
                  OR v.sent_at BETWEEN s.decided_at AND ?2
                  OR EXISTS (SELECT 1 FROM learner_hits h WHERE h.review_id=v.id
                      AND (h.chat_id,h.message_id)=(v.chat_id,v.message_id)
                      AND h.created_at BETWEEN s.decided_at AND ?2))
          )"
    )
}

fn query_passers(conn: &Connection, now: i64, cutoff: i64) -> rusqlite::Result<Vec<Episode>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT s.chat_id,s.user_id,s.decided_at,
            f.join_is_premium,f.join_name_script,f.join_name_styled,f.join_has_username,
            f.join_photo_bucket,f.join_bio_flags,f.join_pchat_flags,f.join_bio_has_confirmed_destination,
            CASE WHEN f.join_photo_bucket='0' THEN 0 WHEN f.join_avatar_hmac IS NOT NULL THEN (
                SELECT count(*)=2 FROM (
                    SELECT 1 FROM learner_member_features p WHERE p.chat_id=f.chat_id AND p.avatar_hmac=f.join_avatar_hmac
                      AND (p.user_id,p.episode)<>(f.user_id,f.episode) AND {AVATAR_PEERS} LIMIT 2
                )
            ) END,coalesce(m.approved,0),coalesce(f.joined_at,member.joined_at),coalesce(m.clean_msgs,0)
        FROM learner_passer_sessions s
        LEFT JOIN learner_member_features f ON (f.chat_id,f.user_id)=(s.chat_id,s.user_id) AND f.episode={PASS_EPISODE}
        LEFT JOIN member_meta m ON (m.chat_id,m.user_id)=(s.chat_id,s.user_id)
        LEFT JOIN members member ON (member.chat_id,member.user_id)=(s.chat_id,s.user_id)
        WHERE {} AND NOT s.has_session_risk AND f.first_post_at IS NULL
          AND (f.episode IS NOT NULL OR NOT EXISTS (
              SELECT 1 FROM learner_member_features n WHERE (n.chat_id,n.user_id)=(s.chat_id,s.user_id)
                AND n.joined_at IS NULL AND n.requested_at IS NULL AND n.first_post_at BETWEEN s.created_at AND ?2
                AND NOT EXISTS (
                    SELECT 1 FROM learner_member_features newer WHERE (newer.chat_id,newer.user_id)=(n.chat_id,n.user_id)
                      AND newer.joined_at>s.created_at AND newer.joined_at<=n.first_post_at
                )
          ))",
        passer_eligibility(DAY)
    ))?;
    stmt.query_map([now.saturating_sub(CONTROL_WINDOW), now], |row| {
        let user = row.get(1)?;
        let facts = Facts {
            premium: row.get(3)?,
            script: row.get(4)?,
            styled: row.get(5)?,
            username: row.get(6)?,
            photo_bucket: row.get(7)?,
            bio: row.get(8)?,
            channel: row.get(9)?,
            bio_confirmed: row.get(10)?,
            bio_changed: None,
            posted: false,
            edit_bucket: None,
            leave_bucket: None,
            join_bucket: None,
            flags: 0,
            approved: row.get(12)?,
            joined_at: row.get(13)?,
            clean: row.get(14)?,
        };
        Ok(Episode {
            chat: row.get(0)?,
            user,
            at: row.get(2)?,
            cohort: Cohort::Passer,
            cells: facts.cells(now, row.get(11)?, feature_rules::new_account(user, cutoff)),
        })
    })?
    .collect()
}

fn query_episodes(
    conn: &Connection,
    since: i64,
    now: i64,
    cutoff: i64,
    served: impl Fn(i64) -> bool,
) -> rusqlite::Result<Vec<Episode>> {
    let moderator = format!("{POSITIVE} AND f.outcome_at BETWEEN ?1 AND ?2");
    let trusted = TRUSTED;
    let filter = format!(
        "f.profile_sampled_at BETWEEN ?3 AND ?2 OR f.profile_sampled_at IS NULL AND (
            {moderator} OR f.outcome='none' AND (
                ({trusted}) AND f.first_post_at BETWEEN ?3 AND ?2 OR NOT ({trusted}) AND
                f.first_post_at BETWEEN ?1 AND ?2 AND f.verified AND f.flagged_at IS NULL AND f.actioned_at IS NULL
            )
        )"
    );
    let mut stmt = conn.prepare_cached(&format!("{VERIFICATION_EPISODES} SELECT {EPISODE_FIELDS},
                CASE WHEN f.photo_bucket='0' THEN 0 WHEN f.avatar_hmac IS NOT NULL THEN (
                    SELECT count(*)=2 FROM (
                        SELECT 1 FROM learner_member_features p WHERE p.chat_id=f.chat_id AND p.avatar_hmac=f.avatar_hmac
                          AND (p.user_id,p.episode)<>(f.user_id,f.episode) AND {AVATAR_PEERS} LIMIT 2
                    )
                ) END,f.profile_sampled_at,v.at,({moderator}) IS TRUE,({filter}) IS TRUE,u.at,r.at,f.first_post_at {EPISODES}
                LEFT JOIN verification_episodes v USING(chat_id,user_id,episode)
                LEFT JOIN unstarted_episodes u USING(chat_id,user_id,episode)
                LEFT JOIN raid_episodes r USING(chat_id,user_id,episode)
                WHERE {IN_SCOPE} AND (({filter}) OR v.at IS NOT NULL OR u.at IS NOT NULL OR r.at IS NOT NULL)"))?;
    let rows = stmt.query_map([since, now, now.saturating_sub(CONTROL_WINDOW)], |row| {
        let snapshot = Snapshot::from_row(row)?;
        let outcome = snapshot.outcome_at;
        let sampled_at: Option<i64> = row.get(24)?;
        let rejected_at: Option<i64> = row.get(25)?;
        let cohort = if sampled_at.is_none() && row.get::<_, bool>(26)? {
            Cohort::Positive
        } else if sampled_at.is_some() || snapshot.facts.trusted(now) {
            Cohort::Trusted
        } else if let Some(at) = rejected_at {
            Cohort::VerificationRejected { at }
        } else {
            Cohort::Baseline
        };
        let cells = snapshot
            .facts
            .cells(now, row.get(23)?, feature_rules::new_account(snapshot.user, cutoff));
        let first_post_at: Option<i64> = row.get(30)?;
        let original = (row.get::<_, bool>(27)? || rejected_at.is_some()).then_some(Episode {
            chat: snapshot.chat,
            user: snapshot.user,
            at: match cohort {
                Cohort::VerificationRejected { at } => at,
                Cohort::Positive => outcome.unwrap_or_default(),
                _ => sampled_at.or(first_post_at).unwrap_or_default(),
            },
            cohort,
            cells,
        });
        let unstarted = row
            .get::<_, Option<i64>>(28)?
            .filter(|_| !snapshot.facts.trusted(now))
            .map(|at| Episode {
                chat: snapshot.chat,
                user: snapshot.user,
                at,
                cohort: Cohort::UnstartedTimeout { at },
                cells,
            });
        let raid = row
            .get::<_, Option<i64>>(29)?
            .filter(|_| !snapshot.facts.trusted(now))
            .map(|at| Episode {
                chat: snapshot.chat,
                user: snapshot.user,
                at,
                cohort: Cohort::RaidJoin { at },
                cells,
            });
        Ok([original, unstarted, raid])
    })?;
    let mut episodes = Vec::new();
    let mut existing_controls = HashSet::new();
    for row in rows {
        for row in row?.into_iter().flatten().filter(|row| served(row.chat)) {
            if matches!(row.cohort, Cohort::Baseline | Cohort::Trusted) {
                existing_controls.insert(row.user);
            }
            episodes.push(row);
        }
    }
    let mut passers = query_passers(conn, now, cutoff)?;
    passers.retain(|row| served(row.chat) && !existing_controls.contains(&row.user));
    if !passers.is_empty() {
        let positives = query_evidence_accounts(conn, now, true, served)?;
        episodes.extend(
            passers
                .into_iter()
                .filter(|row| !positives.iter().any(|group| group.contains(&row.user))),
        );
    }
    Ok(episodes)
}

fn query_evidence_accounts(
    conn: &Connection,
    now: i64,
    include_sampled: bool,
    served: impl Fn(i64) -> bool,
) -> rusqlite::Result<[HashSet<i64>; 4]> {
    let mut stmt = conn.prepare_cached(&format!(
        "{VERIFICATION_EPISODES}
         SELECT f.chat_id,f.user_id,0 FROM learner_member_features f
         WHERE {IN_SCOPE} AND (?3 OR f.profile_sampled_at IS NULL) AND {POSITIVE} AND f.outcome_at BETWEEN ?1 AND ?2
         UNION SELECT chat_id,user_id,1 FROM verification_episodes
         UNION SELECT chat_id,user_id,2 FROM unstarted_episodes
         UNION SELECT chat_id,user_id,3 FROM raid_episodes"
    ))?;
    let mut rows = stmt.query(params![now.saturating_sub(CONTROL_WINDOW), now, include_sampled])?;
    let mut accounts: [HashSet<i64>; 4] = std::array::from_fn(|_| HashSet::new());
    while let Some(row) = rows.next()? {
        if served(row.get(0)?) {
            accounts[usize::from(row.get::<_, u8>(2)?)].insert(row.get(1)?);
        }
    }
    Ok(accounts)
}

impl Db {
    #[cfg(test)]
    pub(crate) async fn feature_episodes(&self, since: i64, now: i64) -> Result<Vec<Episode>, DbError> {
        self.call(move |conn| query_episodes(conn, since, now, feature_rules::DEFAULT_NEW_ACCOUNT_ID_CUTOFF, |_| true))
            .await
    }

    pub(crate) async fn feature_episodes_for_settings(
        &self,
        settings: Arc<Settings>,
        now: i64,
    ) -> Result<Vec<Episode>, DbError> {
        self.call(move |conn| {
            query_episodes(
                conn,
                crate::learner::since(&settings, now),
                now,
                settings.learner_new_account_id_cutoff,
                |chat| learner_features::enabled(&settings, chat),
            )
        })
        .await
    }

    pub(crate) async fn feature_control_accounts(
        &self,
        settings: Arc<Settings>,
        now: i64,
    ) -> Result<[usize; 3], DbError> {
        self.call(move |conn| {
            let episodes = query_episodes(
                conn,
                now.saturating_sub(CONTROL_WINDOW),
                now,
                settings.learner_new_account_id_cutoff,
                |chat| learner_features::enabled(&settings, chat),
            )?;
            let mut controls: [HashSet<_>; 3] = std::array::from_fn(|_| HashSet::new());
            for row in episodes {
                let cohort = match row.cohort {
                    Cohort::Passer => 0,
                    Cohort::Trusted => 1,
                    Cohort::Baseline => 2,
                    _ => continue,
                };
                controls[cohort].insert(row.user);
            }
            Ok(controls.map(|cohort| cohort.len()))
        })
        .await
    }

    pub(crate) async fn feature_evidence_accounts(
        &self,
        settings: Arc<Settings>,
        now: i64,
    ) -> Result<[usize; 4], DbError> {
        self.call(move |conn| {
            query_evidence_accounts(conn, now, false, |chat| learner_features::enabled(&settings, chat))
                .map(|accounts| accounts.map(|group| group.len()))
        })
        .await
    }

    pub(crate) async fn existing_features(&self) -> Result<HashSet<String>, DbError> {
        self.call(|conn| {
            let mut stmt = conn.prepare(
                "SELECT predicates FROM learner_feature_rules
                 UNION SELECT c.predicates FROM learner_feature_candidates c JOIN learner_runs r ON r.id=c.run_id
                       WHERE c.state='pending' AND r.message_id IS NOT NULL",
            )?;
            stmt.query_map([], |row| row.get(0))?.collect()
        })
        .await
    }

    pub(crate) async fn feature_rule_count(&self) -> Result<i64, DbError> {
        self.call(|conn| conn.query_row("SELECT count(*) FROM learner_feature_rules", [], |r| r.get(0)))
            .await
    }

    pub(crate) async fn feature_rule_page(&self, offset: i64, limit: i64) -> Result<Vec<Rule>, DbError> {
        self.call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT r.id,r.predicates,r.state,count(h.rule_id),coalesce(sum(h.trusted),0),
                        count(CASE WHEN f.profile_sampled_at IS NULL AND h.positive_at IS NOT NULL AND EXISTS (
                            SELECT 1 FROM learner_member_features p
                            JOIN learner_feature_positive_evidence evidence USING(chat_id,user_id,episode)
                            WHERE p.chat_id=h.chat_id AND p.user_id=h.user_id AND p.outcome_at=h.positive_at
                              AND coalesce(p.is_admin,0)=0 AND p.profile_sampled_at IS NULL
                        ) THEN 1 END),count(h.cleared_at)
                 FROM (SELECT * FROM learner_feature_rules ORDER BY id DESC LIMIT ?2 OFFSET ?1) r
                 LEFT JOIN learner_feature_hits h ON h.rule_id=r.id
                 LEFT JOIN learner_member_features f USING(chat_id,user_id,episode) GROUP BY r.id ORDER BY r.id DESC",
            )?;
            stmt.query_map([offset, limit], |r| {
                let key: String = r.get(1)?;
                let label = Conjunction::parse(&key).map_or(key, Conjunction::label);
                Ok(Rule {
                    id: r.get(0)?,
                    label,
                    state: r.get(2)?,
                    hits: r.get(3)?,
                    trusted: r.get(4)?,
                    positive: r.get(5)?,
                    cleared: r.get(6)?,
                })
            })?
            .collect()
        })
        .await
    }

    pub(crate) async fn profile_signal_counts(&self) -> Result<(i64, i64), DbError> {
        self.call(|conn| {
            conn.query_row(
            "SELECT coalesce(sum(confirmed_destination),0),coalesce(sum(shared_avatar),0) FROM learner_profile_signals",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        )
        })
        .await
    }

    pub(super) async fn prune_feature_hits(&self, cutoff: i64) -> Result<(), DbError> {
        loop {
            let removed = self
                .call(move |conn| {
                    conn.execute(
                        "DELETE FROM learner_feature_hits WHERE rowid IN (
                     SELECT rowid FROM learner_feature_hits WHERE hit_at<? ORDER BY hit_at LIMIT 256
                 )",
                        [cutoff],
                    )
                })
                .await?;
            if removed < 256 {
                return Ok(());
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn flush_features(&self) {
        let (send, done) = tokio::sync::oneshot::channel();
        assert!(self.feature_work.send(Work::Flush(send)).is_ok());
        done.await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learner_features::BIO_DEST;

    fn passer_fixture() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        super::super::migrate::apply(&mut conn).unwrap();
        super::super::learner::migrate(&mut conn).unwrap();
        conn
    }

    fn insert_direct_pass(conn: &Connection, chat: i64, user: i64, at: i64) {
        conn.execute(
            "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at)
             VALUES(?1,'direct',?2,?3,'passed',?4,?5,?6)",
            params![format!("pass-{chat}-{user}"), chat, user, at - 60, at + 60, at],
        )
        .unwrap();
    }

    #[test]
    fn passers_stay_risk_free_after_maturity_and_distinguish_legit_from_actions() {
        const NOW: i64 = 2_000_000_000;
        const CHAT: i64 = -100111;
        let conn = passer_fixture();
        let pass = NOW - 5 * DAY;
        let incident = pass + 3 * DAY;
        let decision = incident + 60;
        for user in 1..=16 {
            insert_direct_pass(&conn, CHAT, user, pass);
            conn.execute(
                "INSERT INTO learner_member_features
                 (chat_id,user_id,episode,joined_at,flagged_at,actioned_at,frozen_at,expires_at,updated_at)
                 VALUES(?1,?2,1,?3,?4,?5,?6,?7,?3)",
                params![
                    CHAT,
                    user,
                    pass - 60,
                    matches!(user, 3..=8 | 13).then_some(incident),
                    match user {
                        4 => Some(incident),
                        3 | 5 | 6 | 8 | 13 => Some(decision),
                        _ => None,
                    },
                    (user == 5).then_some(incident),
                    NOW + DAY
                ],
            )
            .unwrap();
        }
        for user in [2, 3, 4, 5, 6, 8, 13, 15] {
            let state = match user {
                2 => "open",
                13 => "deleted_legit",
                _ => "legit",
            };
            conn.execute(
                "INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at,decided_at)
                 VALUES(?1,?2,1,1,0,'[]','review',?3,?4,?5)",
                params![CHAT, user, state, incident, (user != 2).then_some(decision)],
            ).unwrap();
        }
        conn.execute(
            "INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at)
             VALUES(?1,8,2,1,0,'[]','review','open',?2)",
            params![CHAT, decision + 60],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO moderation_mutes(chat_id,user_id,case_id,applied_at,until_date)
             SELECT chat_id,user_id,id,decided_at,?2 FROM cases WHERE chat_id=?1 AND user_id=6",
            params![CHAT, decision + DAY],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bans(chat_id,user_id,banned_at) VALUES(?1,9,?2)",
            params![CHAT, incident],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO learner_reviews
             (chat_id,user_id,message_id,created_at,last_hit_at,revision,revision_date,revision_digest,sent_at)
             VALUES(?1,10,1,?2,?2,1,?2,'digest',NULL),(?1,16,2,?3,?3,1,?3,'digest',?2)",
            params![CHAT, incident, pass - 10],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO permission_actions(chat_id,user_id,kind,payload,due_at,status,created_at)
             VALUES(?1,11,'moderation_expiry_restore','{}',?2,'succeeded',?3)",
            params![CHAT, incident + DAY, incident],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO learner_member_features
             (chat_id,user_id,episode,joined_at,left_at,leave_kind,leave_detail,expires_at,updated_at)
             VALUES(?1,12,2,?2,?3,'kicked','bot_ban',?4,?3),
                   (?1,14,2,?2,?3,'left','voluntary',?4,?3)",
            params![CHAT, incident - 60, incident, NOW + DAY],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,actioned_at,expires_at,updated_at)
             VALUES(?1,15,2,?2,?3,?4,?3)",
            params![CHAT, incident + 30, decision, NOW + DAY],
        )
        .unwrap();

        let controls = |now| {
            let mut users: Vec<_> = query_passers(&conn, now, 16)
                .unwrap()
                .into_iter()
                .map(|row| row.user)
                .collect();
            users.sort_unstable();
            users
        };
        assert_eq!(controls(pass + 2 * DAY), (1..=16).collect::<Vec<_>>());
        assert_eq!(controls(NOW), [1, 3, 14]);
    }

    #[test]
    fn a_post_outside_the_baseline_lookback_still_disqualifies_a_passer() {
        const NOW: i64 = 2_000_000_000;
        const CHAT: i64 = -100111;
        let conn = passer_fixture();
        let pass = NOW - 24 * DAY;
        for user in [1, 2, 3] {
            insert_direct_pass(&conn, CHAT, user, pass);
            conn.execute(
                "INSERT INTO learner_member_features
                 (chat_id,user_id,episode,joined_at,first_post_at,verified,expires_at,updated_at)
                 VALUES(?1,?2,1,?3,?4,1,?5,coalesce(?4,?3))",
                params![
                    CHAT,
                    user,
                    (user != 3).then_some(pass - 60),
                    (user != 2).then_some(NOW - 18 * DAY),
                    NOW + DAY
                ],
            )
            .unwrap();
        }
        let episodes = query_episodes(&conn, NOW - 14 * DAY, NOW, 16, |_| true).unwrap();
        assert_eq!(episodes.len(), 1);
        assert!(episodes[0].user == 2 && episodes[0].cohort == Cohort::Passer);
        let episodes = query_episodes(&conn, NOW - CONTROL_WINDOW, NOW, 16, |_| true).unwrap();
        assert_eq!(episodes.len(), 3);
        for user in [1, 3] {
            assert!(
                episodes
                    .iter()
                    .any(|row| row.user == user && row.cohort == Cohort::Baseline)
            );
        }
    }

    fn assert_cross_chat_gate_evidence_excludes_passer(
        group: usize,
        record_evidence: impl FnOnce(&Connection, i64, i64, i64) -> rusqlite::Result<()>,
    ) {
        const NOW: i64 = 2_000_000_000;
        const PASS_CHAT: i64 = -100111;
        const EVIDENCE_CHAT: i64 = -100222;
        const USER: i64 = 42;
        let conn = passer_fixture();
        let at = NOW - 20 * DAY;
        insert_direct_pass(&conn, PASS_CHAT, USER, NOW - 2 * DAY);
        conn.execute(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,expires_at,updated_at)
             VALUES(?1,?2,1,?3,?4,?3)",
            params![EVIDENCE_CHAT, USER, at - 120, NOW + DAY],
        )
        .unwrap();
        record_evidence(&conn, EVIDENCE_CHAT, USER, at).unwrap();

        let evidence = query_evidence_accounts(&conn, NOW, false, |_| true).unwrap();
        assert_eq!(evidence[group], HashSet::from([USER]));
        let since = NOW - 14 * DAY;
        assert!(query_episodes(&conn, since, NOW, 16, |_| true).unwrap().is_empty());
        let episodes = query_episodes(&conn, since, NOW, 16, |chat| chat == PASS_CHAT).unwrap();
        assert_eq!(episodes.len(), 1);
        assert!(episodes[0].user == USER && episodes[0].cohort == Cohort::Passer);
    }

    #[test]
    fn verification_rejection_in_another_served_chat_excludes_a_passer() {
        assert_cross_chat_gate_evidence_excludes_passer(1, |conn, chat, user, at| {
            conn.execute(
                "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
                 VALUES('rejection','direct',?1,?2,'failed',?3,?4,?5,'cap_failed:invalid-token')",
                params![chat, user, at - 60, at + 60, at + 10],
            )?;
            conn.execute(
                "INSERT INTO verification_rejections(sid,attempt_key,at)
                 VALUES('rejection','first',?1),('rejection','second',?2)",
                [at - 10, at],
            )?;
            Ok(())
        });
    }

    #[test]
    fn unstarted_timeout_in_another_served_chat_excludes_a_passer() {
        assert_cross_chat_gate_evidence_excludes_passer(2, |conn, chat, user, at| {
            conn.execute(
                "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason,unstarted_timeout_at)
                 VALUES('timeout','direct',?1,?2,'expired',?3,?4,?4,'timeout',?4)",
                params![chat, user, at - 60, at],
            )?;
            Ok(())
        });
    }

    #[test]
    fn raid_evidence_in_another_served_chat_excludes_a_passer() {
        assert_cross_chat_gate_evidence_excludes_passer(3, |conn, chat, user, at| {
            conn.execute(
                "INSERT INTO gate_raids(id,chat_id,started_at,ended_at,trigger) VALUES(1,?1,?2,?3,'manual')",
                params![chat, at - 60, at + 60],
            )?;
            conn.execute(
                "INSERT INTO gate_raid_joiners(raid_id,chat_id,user_id,at) VALUES(1,?1,?2,?3)",
                params![chat, user, at],
            )?;
            Ok(())
        });
    }

    #[test]
    fn direct_passers_mature_at_one_day_and_use_only_their_own_join_profile() {
        const NOW: i64 = 2_000_000_000;
        const CHAT: i64 = -100;
        let conn = passer_fixture();
        for user in 1..=18 {
            let pass = match user {
                1 => NOW - DAY,
                2 => NOW - DAY + 1,
                3 => NOW - CONTROL_WINDOW,
                4 => NOW - CONTROL_WINDOW - 1,
                _ => NOW - 2 * DAY,
            };
            let join = pass - 60;
            let after = pass + 60;
            let sid = format!("passer-{user}");
            conn.execute(
                "INSERT INTO sessions (sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason,flags)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    sid,
                    if user == 17 { "classic" } else { "direct" },
                    CHAT,
                    user,
                    if user == 18 { "failed" } else { "passed" },
                    join,
                    pass + 120,
                    pass,
                    if user == 1 { "admin:42" } else { "cap_ok" },
                    if user == 5 { "[\"risk\"]" } else { "[]" }
                ],
            )
            .unwrap();
            if user == 13 {
                conn.execute(
                    "INSERT INTO learner_member_features
                     (chat_id,user_id,episode,joined_at,left_at,outcome,outcome_at,actioned_at,expires_at,updated_at)
                     VALUES (?1,?2,1,?3,?4,'confirmed_ad',?4,?4,?5,?4)",
                    params![CHAT, user, join - 300, join - 60, NOW + DAY],
                )
                .unwrap();
            }
            match user {
                6 => conn.execute("INSERT INTO session_meta (sid,account_flag) VALUES (?1,'risk')", [sid]),
                7 | 12 | 13 => conn.execute(
                    "INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at)
                     VALUES (?1,?2,1,1,0,'[]','review','open',?3)",
                    params![CHAT, user, match user { 12 => pass + DAY + 1, 13 => pass - 1, _ => after }],
                ),
                8 => conn.execute("INSERT INTO bans(chat_id,user_id,banned_at) VALUES (?1,?2,?3)",
                    params![CHAT, user, pass + DAY]),
                2 | 5 | 9 | 14..=17 => {
                    conn.execute(
                        "INSERT INTO learner_member_features
                         (chat_id,user_id,episode,joined_at,first_post_at,msg_flags,is_premium,bio_flags,
                          join_is_premium,join_bio_flags,profile_fetched_at,join_profile_fetched_at,expires_at,updated_at)
                         VALUES (?1,?2,1,?3,?4,?5,1,?6,?7,?8,?9,?10,?11,?9)",
                        params![CHAT, user, join, (!matches!(user, 15 | 16)).then_some(after),
                            learner_features::POINTER, BIO_DEST, (user == 16).then_some(true),
                            (user == 16).then_some(BIO_DEST), after, (user == 16).then_some(join), NOW + DAY],
                    ).unwrap();
                    if matches!(user, 2 | 5) {
                        conn.execute(
                            "INSERT INTO member_meta(chat_id,user_id,clean_msgs) VALUES (?1,?2,3)",
                            params![CHAT, user],
                        )
                    } else if user == 9 {
                        conn.execute(
                            "INSERT INTO learner_feature_removals(chat_id,user_id,episode,at) VALUES (?1,?2,1,?3)",
                            params![CHAT, user, after],
                        )
                    } else if matches!(user, 14 | 17) {
                        conn.execute(
                            "UPDATE learner_member_features SET
                             outcome='confirmed_ad',actioned_at=?3,outcome_at=?3,profile_sampled_at=?3
                             WHERE chat_id=?1 AND user_id=?2",
                            params![CHAT, user, pass + DAY + 60],
                        )
                    } else {
                        Ok(0)
                    }
                }
                10 => conn.execute(
                    "INSERT INTO learner_reviews(chat_id,message_id,user_id,created_at,last_hit_at,revision,revision_date,revision_digest)
                     VALUES (?1,1,?2,?3,?3,1,?3,'digest')",
                    params![CHAT, user, after],
                ),
                11 => conn.execute(
                    "INSERT INTO permission_actions(chat_id,user_id,kind,payload,due_at,status,created_at)
                     VALUES (?1,?2,'moderation_expiry_restore','{}',?3,'succeeded',?4)",
                    params![CHAT, user, pass + DAY, after],
                ),
                _ => Ok(0),
            }.unwrap();
        }
        let mut passers = query_passers(&conn, NOW, 16).unwrap();
        passers.sort_by_key(|row| row.user);
        assert_eq!(
            passers.iter().map(|row| row.user).collect::<Vec<_>>(),
            [1, 3, 13, 15, 16]
        );
        let profile = Conjunction::parse("new_account+bio_destination").unwrap();
        let behavior = Conjunction::parse("new_account+profile_pointer").unwrap();
        for row in &passers {
            assert_eq!(profile.known(&row.cells), row.user == 16);
            assert!(!behavior.known(&row.cells));
        }
        assert!(profile.hits(&passers.last().unwrap().cells));
        let raised = query_passers(&conn, NOW, 17).unwrap();
        let row = raised.iter().find(|row| row.user == 16).unwrap();
        assert!(profile.known(&row.cells));
        assert!(!profile.hits(&row.cells));
        let episodes = query_episodes(&conn, NOW - 14 * DAY, NOW, 16, |_| true).unwrap();
        assert!(
            !episodes
                .iter()
                .any(|row| { matches!(row.user, 2 | 5 | 13 | 14) && row.cohort == Cohort::Passer })
        );
        for user in [2, 5, 14, 17] {
            assert!(
                episodes
                    .iter()
                    .any(|row| row.user == user && row.cohort == Cohort::Trusted)
            );
        }
    }

    #[tokio::test]
    async fn passers_extend_existing_controls_and_exclude_positives_across_served_chats() {
        const NOW: i64 = 2_000_000_000;
        const GATE_CHAT: i64 = -100111;
        const OTHER_CHAT: i64 = -100222;
        const DISABLED_CHAT: i64 = -100333;
        let temp = tempfile::tempdir_in("target").unwrap();
        let db = Db::open(temp.path().join("passer-controls.sqlite")).await.unwrap();
        let settings = Arc::new(
            Settings::from_pairs([
                ("BOT_TOKEN", "123456:replace-me"),
                ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
                ("PUBLIC_BASE_URL", "https://example.com"),
                ("ALLOWED_CHAT_IDS", "-100111,-100222,-100333"),
                ("ADMIN_CHAT_ID", "-100444"),
                ("MODERATION_MODE", "shadow"),
                ("MODERATION_MODE_OVERRIDES", "-100333:off"),
                ("LEARNER_MODE", "on"),
                ("OPENAI_API_KEY", "fake"),
                ("LEARNER_LOOKBACK_DAYS", "14"),
            ])
            .unwrap(),
        );
        db.call(|conn| {
            let pass_at = NOW - 2 * DAY;
            for user in 1..=9 {
                conn.execute(
                    "INSERT INTO sessions (sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at)
                     VALUES (?1,'direct',?2,?3,'passed',?4,?5,?6)",
                    params![format!("control-{user}"), GATE_CHAT, user, pass_at - 60, pass_at + 60, pass_at],
                )?;
            }
            for (chat, user) in [(GATE_CHAT, 1), (GATE_CHAT, 2), (GATE_CHAT, 3), (OTHER_CHAT, 7)]
                .into_iter().chain((100..149).map(|user| (OTHER_CHAT, user)))
            {
                conn.execute(
                    "INSERT INTO learner_member_features
                     (chat_id,user_id,episode,joined_at,first_post_at,is_premium,bio_flags,verified,expires_at,updated_at)
                     VALUES (?1,?2,1,?3,?4,1,?5,1,?6,?4)",
                    params![chat, user, pass_at-60, pass_at+60, if user == 1 { BIO_DEST } else { 0 }, NOW+DAY],
                )?;
            }
            conn.execute(
                "INSERT INTO member_meta(chat_id,user_id,approved,clean_msgs) VALUES (?1,2,1,0),(?1,3,0,3)",
                [GATE_CHAT],
            )?;
            conn.execute(
                "INSERT INTO learner_member_features
                 (chat_id,user_id,episode,joined_at,profile_sampled_at,is_premium,bio_flags,expires_at,updated_at)
                 VALUES (?1,9,1,?3,?4,1,0,?5,?4),(?2,10,1,?3,?4,1,0,?5,?4)",
                params![GATE_CHAT, OTHER_CHAT, pass_at-60, pass_at+60, NOW+DAY],
            )?;
            conn.execute(
                "INSERT INTO learner_member_features
                 (chat_id,user_id,episode,joined_at,join_is_premium,join_bio_flags,expires_at,updated_at)
                 VALUES (?1,4,1,?2,1,0,?3,?2)",
                params![GATE_CHAT, pass_at-60, NOW+DAY],
            )?;
            for (chat, user) in [(OTHER_CHAT, 5), (DISABLED_CHAT, 6)] {
                let kick = NOW - 20 * DAY;
                conn.execute(
                    "INSERT INTO learner_member_features
                     (chat_id,user_id,episode,joined_at,left_at,leave_kind,leave_detail,actioned_at,
                      outcome,outcome_at,expires_at,updated_at)
                     VALUES (?1,?2,1,?3,?4,'kicked','admin_ban',?4,'admin_ban',?4,?5,?4)",
                    params![chat, user, kick-60, kick, NOW+DAY],
                )?;
            }
            for user in 200..205 {
                let evidence_at = NOW - (2 + user % 2) * DAY;
                conn.execute(
                    "INSERT INTO learner_member_features
                     (chat_id,user_id,episode,is_premium,bio_flags,actioned_at,outcome,outcome_at,expires_at,updated_at)
                     VALUES (?1,?2,1,1,?3,?4,'confirmed_ad',?4,?5,?4)",
                    params![OTHER_CHAT, user, BIO_DEST, evidence_at, NOW+DAY],
                )?;
            }
            Ok(())
        }).await.unwrap();

        let episodes = db.feature_episodes_for_settings(settings.clone(), NOW).await.unwrap();
        let rule = Conjunction::parse("premium+bio_destination").unwrap();
        for user in [1, 2, 3, 7, 9] {
            let rows: Vec<_> = episodes.iter().filter(|row| row.user == user).collect();
            assert_eq!(rows.len(), 1);
            let row = rows[0];
            assert!(
                row.cohort
                    == if matches!(user, 1 | 7) {
                        Cohort::Baseline
                    } else {
                        Cohort::Trusted
                    }
            );
            assert!(rule.known(&row.cells));
            assert_eq!(rule.hits(&row.cells), user == 1);
        }
        let mut passers: Vec<_> = episodes
            .iter()
            .filter(|row| row.cohort == Cohort::Passer)
            .map(|row| row.user)
            .collect();
        passers.sort_unstable();
        assert_eq!(passers, [4, 6, 8]);
        assert_eq!(db.feature_control_accounts(settings, NOW).await.unwrap(), [3, 4, 51]);

        let (candidates, _) = feature_rules::mine(episodes, HashSet::new());
        let counts = &candidates
            .iter()
            .find(|candidate| candidate.rule == rule)
            .unwrap()
            .counts;
        assert_eq!((counts.baseline_hits, counts.baseline_known), (1, 51));
        assert_eq!((counts.trusted_hits, counts.trusted_known), (0, 5));
    }

    #[tokio::test]
    async fn feature_rule_page_requires_same_member_and_exact_outcome_evidence() {
        let temp = tempfile::tempdir_in("target").unwrap();
        let db = Db::open(&temp.path().join("shadow-outcome-evidence.sqlite"))
            .await
            .unwrap();
        db.call(|conn| {
            conn.execute_batch(
                "INSERT INTO learner_feature_rules(id,predicates,state,created_at)
                 VALUES (1,'premium+bio_destination','suspended',90);
                 INSERT INTO learner_member_features
                    (chat_id,user_id,episode,outcome,actioned_at,outcome_at,expires_at,updated_at)
                 VALUES (-100,1,1,'none',NULL,NULL,1000,100),
                        (-100,1,2,'admin_kick',200,200,1000,200),
                        (-100,2,1,'admin_kick',200,200,1000,200),
                        (-100,3,1,'none',NULL,NULL,1000,100),
                        (-100,3,2,'admin_kick',201,201,1000,201),
                        (-101,3,1,'admin_kick',200,200,1000,200);
                 INSERT INTO learner_feature_removals(chat_id,user_id,episode,at)
                 VALUES (-100,1,2,200),(-100,3,2,201),(-101,3,1,200);
                 INSERT INTO learner_feature_hits(rule_id,chat_id,user_id,episode,hit_at,trusted,positive_at,cleared_at)
                 VALUES (1,-100,1,1,100,0,200,210),
                        (1,-100,2,1,100,0,200,NULL),
                        (1,-100,3,1,100,0,200,NULL);",
            )
        })
        .await
        .unwrap();

        let rule = db.feature_rule_page(0, 5).await.unwrap().pop().unwrap();
        assert_eq!(
            (rule.state.as_str(), rule.hits, rule.positive, rule.cleared),
            ("suspended", 3, 1, 1)
        );
    }

    #[tokio::test]
    async fn verification_episodes_require_attributable_rejections_without_later_clearance() {
        const CHAT: i64 = -100;
        const NOW: i64 = 2_000_000_000;
        let temp = tempfile::tempdir_in("target").unwrap();
        let db = Db::open(&temp.path().join("verification-episodes.sqlite"))
            .await
            .unwrap();
        db.call(|conn| {
            for user in 1..=16 {
                conn.execute(
                    "INSERT INTO learner_member_features
                     (chat_id,user_id,episode,joined_at,is_premium,bio_flags,expires_at,updated_at)
                     VALUES (?1,?2,1,?3,1,?4,?5,?3)",
                    params![CHAT, user, NOW - 300, BIO_DEST, NOW + DAY],
                )?;
                let (chat, kind, status, reason, flags) = match user {
                    1 | 2 => (CHAT, "direct", "expired", "timeout", None),
                    4 => (CHAT, "guard", "failed", "cap_failed:invalid-token", None),
                    8 => (CHAT, "direct", "failed", "admin:1", None),
                    9 => (CHAT, "direct", "expired", "timeout", Some("[]")),
                    10 => (CHAT - 1, "direct", "failed", "cap_failed:invalid-token", None),
                    15 => (CHAT, "direct", "failed", "risk:hard_fail", Some("[\"hard_fail\"]")),
                    _ => (CHAT, "direct", "failed", "cap_failed:invalid-token", None),
                };
                let sid = format!("first-{user}");
                conn.execute(
                    "INSERT INTO sessions
                     (sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason,flags,attempts)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,99)",
                    params![
                        sid,
                        kind,
                        chat,
                        user,
                        status,
                        NOW - 190,
                        NOW - 70,
                        NOW - 60,
                        reason,
                        flags
                    ],
                )?;
                let rejections: &[(&str, i64)] = match user {
                    2 => &[], // The legacy attempt counter is not rejection evidence.
                    3 | 15 => &[("first", NOW - 170)],
                    12 => &[("first", NOW - 170), ("second", NOW - 110)],
                    _ => &[("first", NOW - 170), ("second", NOW - 160)],
                };
                for &(key, at) in rejections {
                    conn.execute(
                        "INSERT INTO verification_rejections(sid,attempt_key,at) VALUES (?1,?2,?3)",
                        params![sid, key, at],
                    )?;
                }
            }
            for user in [11, 12, 15] {
                conn.execute(
                    "INSERT INTO learner_member_features
                     (chat_id,user_id,episode,joined_at,is_premium,bio_flags,expires_at,updated_at)
                     VALUES (?1,?2,2,?3,0,?4,?5,?3)",
                    params![CHAT, user, NOW - 130, BIO_DEST, NOW + DAY],
                )?;
            }
            conn.execute(
                "INSERT INTO sessions (sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
                 VALUES ('repeat-3','direct',?1,3,'expired',?2,?4,?4,'timeout'),
                        ('repeat-15','direct',?1,15,'failed',?2,?4,?4,'risk:hard_fail'),
                        ('pass-5','direct',?1,5,'passed',?2,?4,?3,'cap_ok'),
                        ('admit-16','classic',?1,16,'admitted',?2,?4,?3,'joined')",
                params![CHAT, NOW - 120, NOW - 30, NOW - 20],
            )?;
            conn.execute(
                "INSERT INTO verification_rejections(sid,attempt_key,at) VALUES ('repeat-3','first',?1),('repeat-15','second',?1)",
                [NOW - 100],
            )?;
            conn.execute(
                "INSERT INTO member_meta(chat_id,user_id,approved) VALUES (?1,6,1)",
                [CHAT],
            )?;
            conn.execute(
                "INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at,decided_at)
                 VALUES (?1,7,1,1,0,'[]','review','legit',?2,?3)",
                params![CHAT, NOW - 180, NOW - 10],
            )?;
            conn.execute(
                "UPDATE learner_member_features SET outcome='admin_kick',outcome_at=?1,actioned_at=?1 WHERE user_id=13",
                [NOW - 250],
            )?;
            conn.execute(
                "INSERT INTO learner_feature_removals(chat_id,user_id,episode,at) VALUES(?1,13,1,?2)",
                params![CHAT, NOW - 250],
            )?;
            conn.execute(
                "UPDATE learner_member_features SET reversed_at=?1 WHERE user_id=14",
                [NOW - 10],
            )?;
            Ok(())
        })
        .await
        .unwrap();

        let mut episodes = db.feature_episodes(NOW - 200, NOW).await.unwrap();
        episodes.sort_by_key(|row| row.user);
        let rule = Conjunction::parse("premium+bio_destination").unwrap();
        let actual: Vec<_> = episodes
            .into_iter()
            .map(|row| {
                let Cohort::VerificationRejected { at } = row.cohort else {
                    panic!("unexpected cohort")
                };
                (row.user, at, rule.hits(&row.cells))
            })
            .collect();
        assert_eq!(
            actual,
            [
                (1, NOW - 160, true),
                (11, NOW - 160, true),
                (13, NOW - 160, true),
                (15, NOW - 100, false),
            ]
        );
    }

    #[tokio::test]
    async fn unstarted_evidence_survives_strike_pruning_and_qualifies_separately() {
        const CHAT: i64 = -1001234567890;
        const NOW: i64 = 2_000_000_000;
        let temp = tempfile::tempdir().unwrap();
        let db = Db::open(temp.path().join("unstarted-episodes.sqlite")).await.unwrap();
        let settings = Arc::new(
            Settings::from_pairs([
                ("BOT_TOKEN", "123456:replace-me"),
                ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
                ("PUBLIC_BASE_URL", "https://example.com"),
                ("MODERATION_MODE", "shadow"),
                ("LEARNER_MODE", "on"),
                ("OPENAI_API_KEY", "fake"),
                ("ADMIN_CHAT_ID", "-100111"),
            ])
            .unwrap(),
        );
        db.call(|conn| {
            for user in 1..=35 {
                let timed_out = user <= 10;
                let at = NOW - (10 + user % 2) * DAY;
                conn.execute(
                    "INSERT INTO learner_member_features
                      (chat_id,user_id,episode,joined_at,first_post_at,is_premium,bio_flags,verified,is_admin,expires_at,updated_at)
                     VALUES (?1,?2,1,?3,?4,1,?5,?6,?7,?8,?9)",
                    params![CHAT, user, at - 60, (!timed_out).then_some(at),
                            if timed_out { BIO_DEST } else { 0 }, !timed_out, user == 10, NOW + DAY, at],
                )?;
                if timed_out {
                    conn.execute(
                        "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at)
                         VALUES(?1,'direct',?2,?3,'pending',?4,?5)",
                        params![format!("timeout-{user}"), CHAT, user, at - 60, at],
                    )?;
                }
                if user > 30 || user == 6 {
                    conn.execute("INSERT INTO member_meta(chat_id,user_id,approved) VALUES(?1,?2,1)", [CHAT, user])?;
                }
            }
            conn.execute(
                "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
                 VALUES ('passed','direct',?1,7,'passed',?2,?3,?3,'cap_ok'),
                        ('admitted','classic',?1,8,'admitted',?2,?3,?3,'joined'),
                        ('retained','direct',?1,36,'pending',?4,?5,NULL,NULL)",
                params![CHAT, NOW-60, NOW-2, NOW-30*DAY-10, NOW-30*DAY+10],
            )?;
            conn.execute(
                "UPDATE learner_member_features SET reversed_at=?1 WHERE user_id=9",
                [NOW - 2],
            )?;
            conn.execute(
                "INSERT INTO learner_member_features
                  (chat_id,user_id,episode,joined_at,is_premium,bio_flags,expires_at,updated_at)
                 VALUES (?1,1,2,?2,0,0,?3,?2)",
                params![CHAT, NOW - 9 * DAY, NOW + DAY],
            )?;
            Ok(())
        }).await.unwrap();
        for user in 1..=10 {
            let at = NOW - (10 + user % 2) * DAY;
            assert_eq!(
                db.expire_with_gate_strike(&format!("timeout-{user}"), at)
                    .await
                    .unwrap(),
                Some(false)
            );
        }
        assert_eq!(
            db.expire_with_gate_strike("retained", NOW - 30 * DAY + 10)
                .await
                .unwrap(),
            Some(false)
        );
        assert_eq!(db.expire_with_gate_strike("retained", NOW).await.unwrap(), None);
        assert_eq!(
            db.feature_evidence_accounts(settings.clone(), NOW).await.unwrap(),
            [0, 0, 5, 0]
        );
        assert_eq!(
            db.call(|conn| conn.query_row("SELECT count(*) FROM gate_strikes", [], |r| r.get::<_, i64>(0)))
                .await
                .unwrap(),
            11
        );

        db.prune(NOW).await.unwrap();
        assert_eq!(
            db.call(|conn| conn.query_row("SELECT count(*) FROM gate_strikes", [], |r| r.get::<_, i64>(0)))
                .await
                .unwrap(),
            0
        );
        assert!(db.get_session("retained").await.unwrap().is_some());
        assert_eq!(
            db.feature_evidence_accounts(settings.clone(), NOW).await.unwrap(),
            [0, 0, 5, 0]
        );
        assert!(
            db.sweep_repeat_rejections(CHAT, NOW - 30 * DAY, NOW)
                .await
                .unwrap()
                .is_empty()
        );

        let episodes = db.feature_episodes(NOW - 14 * DAY, NOW).await.unwrap();
        let (candidates, _) = feature_rules::mine(episodes, HashSet::new());
        let counts = &candidates
            .iter()
            .find(|c| c.rule.key() == "premium+bio_destination")
            .unwrap()
            .counts;
        assert_eq!((counts.positive_hits, counts.verification.hits), (0, 0));
        assert_eq!(
            (
                counts.unstarted_timeout.hits,
                counts.unstarted_timeout.known,
                counts.unstarted_timeout.days
            ),
            (5, 5, 2)
        );
        assert_eq!(
            serde_json::to_value(counts).unwrap()["unstarted_timeout"],
            serde_json::json!({"hits":5,"known":5,"days":2,"lift":38.5})
        );

        db.clear_gate_strikes(CHAT, 1).await.unwrap();
        assert_eq!(db.feature_evidence_accounts(settings, NOW).await.unwrap(), [0, 0, 4, 0]);
        let (candidates, _) =
            feature_rules::mine(db.feature_episodes(NOW - 14 * DAY, NOW).await.unwrap(), HashSet::new());
        assert!(candidates.is_empty());
    }
}
