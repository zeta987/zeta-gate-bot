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

const DAY: i64 = 86400;
const POSITIVE: &str = "f.actioned_at IS NOT NULL AND f.reversed_at IS NULL
    AND EXISTS (SELECT 1 FROM learner_feature_positive_evidence e
                WHERE (e.chat_id,e.user_id,e.episode)=(f.chat_id,f.user_id,f.episode))";
const VETERAN: &str = "coalesce(f.joined_at,member.joined_at)<=?2-2592000";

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
            let cells = member.facts.cells(at, shared);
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
    let mut episodes = query_episodes(conn, crate::learner::since(settings, now), now)?;
    episodes.retain(|row| learner_features::enabled(settings, row.chat));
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

fn query_episodes(conn: &Connection, since: i64, now: i64) -> rusqlite::Result<Vec<Episode>> {
    let moderator = format!("{POSITIVE} AND f.outcome_at BETWEEN ?1 AND ?2");
    let filter = format!(
        "f.profile_sampled_at BETWEEN ?1 AND ?2 OR f.profile_sampled_at IS NULL AND (
                 {moderator} OR
                f.outcome='none' AND f.first_post_at BETWEEN ?1 AND ?2 AND
                  (f.verified AND f.flagged_at IS NULL AND f.actioned_at IS NULL
                   OR coalesce(m.approved,0) OR coalesce(m.clean_msgs,0)>=3 OR {VETERAN}))"
    );
    let mut stmt = conn.prepare_cached(&format!("{VERIFICATION_EPISODES} SELECT {EPISODE_FIELDS},
                CASE WHEN f.photo_bucket='0' THEN 0 WHEN f.avatar_hmac IS NOT NULL THEN (
                    SELECT count(*)=2 FROM (
                        SELECT 1 FROM learner_member_features p WHERE p.chat_id=f.chat_id AND p.avatar_hmac=f.avatar_hmac
                          AND (p.user_id,p.episode)<>(f.user_id,f.episode) AND {AVATAR_PEERS} LIMIT 2
                    )
                ) END,f.profile_sampled_at IS NOT NULL,v.at,({moderator}) IS TRUE,({filter}) IS TRUE,u.at,r.at {EPISODES}
                LEFT JOIN verification_episodes v USING(chat_id,user_id,episode)
                LEFT JOIN unstarted_episodes u USING(chat_id,user_id,episode)
                LEFT JOIN raid_episodes r USING(chat_id,user_id,episode)
                WHERE {IN_SCOPE} AND (({filter}) OR v.at IS NOT NULL OR u.at IS NOT NULL OR r.at IS NOT NULL)"))?;
    let rows = stmt.query_map([since, now], |row| {
        let snapshot = Snapshot::from_row(row)?;
        let outcome = snapshot.outcome_at;
        let sampled: bool = row.get(24)?;
        let rejected_at: Option<i64> = row.get(25)?;
        let cohort = if !sampled && row.get::<_, bool>(26)? {
            Cohort::Positive
        } else if sampled || snapshot.facts.trusted(now) {
            Cohort::Trusted
        } else if let Some(at) = rejected_at {
            Cohort::VerificationRejected { at }
        } else {
            Cohort::Baseline
        };
        let cells = snapshot.facts.cells(now, row.get(23)?);
        let original = (row.get::<_, bool>(27)? || rejected_at.is_some()).then_some(Episode {
            chat: snapshot.chat,
            user: snapshot.user,
            day: match cohort {
                Cohort::VerificationRejected { at } => at,
                _ => outcome.unwrap_or_default(),
            }
            .div_euclid(DAY),
            cohort,
            cells,
        });
        let unstarted = row
            .get::<_, Option<i64>>(28)?
            .filter(|_| !snapshot.facts.trusted(now))
            .map(|at| Episode {
                chat: snapshot.chat,
                user: snapshot.user,
                day: at.div_euclid(DAY),
                cohort: Cohort::UnstartedTimeout { at },
                cells,
            });
        let raid = row
            .get::<_, Option<i64>>(29)?
            .filter(|_| !snapshot.facts.trusted(now))
            .map(|at| Episode {
                chat: snapshot.chat,
                user: snapshot.user,
                day: at.div_euclid(DAY),
                cohort: Cohort::RaidJoin { at },
                cells,
            });
        Ok([original, unstarted, raid])
    })?;
    let mut episodes = Vec::new();
    for row in rows {
        episodes.extend(row?.into_iter().flatten());
    }
    Ok(episodes)
}

impl Db {
    pub(crate) async fn feature_episodes(&self, since: i64, now: i64) -> Result<Vec<Episode>, DbError> {
        self.call(move |conn| query_episodes(conn, since, now)).await
    }

    pub(crate) async fn feature_evidence_accounts(
        &self,
        settings: Arc<Settings>,
        now: i64,
    ) -> Result<[usize; 4], DbError> {
        self.call(move |conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "{VERIFICATION_EPISODES}
                 SELECT f.chat_id,f.user_id,0 FROM learner_member_features f
                 WHERE {IN_SCOPE} AND f.profile_sampled_at IS NULL AND {POSITIVE} AND f.outcome_at BETWEEN ?1 AND ?2
                 UNION SELECT chat_id,user_id,1 FROM verification_episodes
                 UNION SELECT chat_id,user_id,2 FROM unstarted_episodes
                 UNION SELECT chat_id,user_id,3 FROM raid_episodes"
            ))?;
            let mut rows = stmt.query([now.saturating_sub(30 * DAY), now])?;
            let mut accounts: [HashSet<i64>; 4] = std::array::from_fn(|_| HashSet::new());
            while let Some(row) = rows.next()? {
                if learner_features::enabled(&settings, row.get(0)?) {
                    accounts[usize::from(row.get::<_, u8>(2)?)].insert(row.get(1)?);
                }
            }
            Ok(accounts.map(|group| group.len()))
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
