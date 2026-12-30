//! Chat-local review hints. Only the existing human decisions can supply votes.
//! The cache holds gram hashes and vote references, never message or judge text.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, params};

use super::{Db, DbError, learner::CURRENT_POSITIVE, moderation::CASE_RETENTION, name_pattern::GROUP_ANONYMOUS_BOT};
use crate::learner_features::{DAY, hashed};
use crate::model::Authored;
use crate::spam::{self, Reason, learned};

#[cfg(test)]
mod tests;

pub(super) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS learner_examples_by_chat ON learner_examples(chat_id,created_at DESC,id DESC);
         CREATE TEMP TABLE IF NOT EXISTS feedback_changes(chat_id INTEGER PRIMARY KEY, generation INTEGER NOT NULL);",
    )?;
    // The main learner's generation does not cover case state changes or releases.
    // This connection-local counter is disposable. PRAGMA data_version covers other writers.
    for (name, event, row, condition) in [
        ("example", "INSERT ON learner_examples", "NEW", "1"),
        ("relabel", "UPDATE ON learner_examples", "NEW", "1"),
        ("prune", "DELETE ON learner_examples", "OLD", "1"),
        ("decision", "UPDATE OF state,decided_by,decided_at ON cases", "NEW", "1"),
        (
            "release",
            "INSERT ON cases",
            "NEW",
            "NEW.state IN ('legit','undone','deleted_legit')",
        ),
        ("forget", "DELETE ON cases", "OLD", "1"),
        ("replace", "UPDATE OF banned_at,by_id,join_rule_id ON bans", "NEW", "1"),
        ("unban", "DELETE ON bans", "OLD", "1"),
        ("epoch", "INSERT ON learner_unbans", "NEW", "1"),
        ("reopen", "UPDATE ON learner_unbans", "NEW", "1"),
        (
            "retract",
            "UPDATE OF retracted_at ON labels",
            "NEW",
            "NEW.retracted_at IS NOT NULL",
        ),
        ("reversal", "INSERT ON learner_feature_reversals", "NEW", "1"),
        ("removal", "INSERT ON learner_feature_removals", "NEW", "1"),
        ("removed", "DELETE ON learner_feature_removals", "OLD", "1"),
        (
            "rejoin",
            "INSERT ON member_joins",
            "NEW",
            "EXISTS (SELECT 1 FROM learner_feature_removals
            WHERE chat_id=NEW.chat_id AND user_id=NEW.user_id)",
        ),
        (
            "pass",
            "UPDATE OF status ON sessions",
            "NEW",
            "NEW.status IN ('passed','admitted') AND EXISTS (SELECT 1 FROM learner_feature_removals
                WHERE chat_id=NEW.chat_id AND user_id=NEW.user_id)",
        ),
        (
            "clear",
            "UPDATE OF state,revision_data ON learner_reviews",
            "NEW",
            "NEW.state='not_ad' OR OLD.state='not_ad'",
        ),
        ("approval", "INSERT ON member_meta", "NEW", "NEW.approved=1"),
        (
            "approve",
            "UPDATE OF approved ON member_meta",
            "NEW",
            "OLD.approved<>NEW.approved",
        ),
    ] {
        conn.execute_batch(&format!(
            "CREATE TEMP TRIGGER IF NOT EXISTS feedback_{name} AFTER {event} WHEN {condition}
             BEGIN
                INSERT INTO feedback_changes VALUES({row}.chat_id,1)
                ON CONFLICT(chat_id) DO UPDATE SET generation=generation+1;
             END;"
        ))?;
    }
    // Teaching sources deliberately carry no chat id. A change invalidates the
    // cache, but is never itself evidence that a sample belongs to any group.
    for (name, event) in [
        ("added", "INSERT ON teaching_auto_originals"),
        ("edited", "UPDATE ON teaching_auto_originals"),
        ("withdrawn", "DELETE ON teaching_auto_originals"),
        ("claimed", "UPDATE OF command_id ON teaching_samples"),
    ] {
        conn.execute_batch(&format!(
            "CREATE TEMP TRIGGER IF NOT EXISTS feedback_{name} AFTER {event} BEGIN
                INSERT INTO feedback_changes VALUES(0,1) ON CONFLICT(chat_id) DO UPDATE SET generation=generation+1;
             END;"
        ))?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    pub(crate) rules: usize,
    pub(crate) gemini_positive: usize,
    pub(crate) gemini_negative: usize,
}

#[derive(Default)]
pub(super) struct Cache(HashMap<i64, Arc<Snapshot>>);

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache").field("chats", &self.0.len()).finish()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    generation: i64,
    external: i64,
    paused: bool,
}

struct Snapshot {
    stamp: Stamp,
    built: i64,
    expires: i64,
    summary: Summary,
    rules: Vec<Rule>,
    negatives: Vec<Vec<u64>>,
    gemini: [Votes; 3],
}

struct Rule {
    grams: Vec<u64>,
    votes: Votes,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Example(i64),
    Kick { sample: i64, at: i64 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Vote {
    source: Source,
    user: i64,
    day: i64,
}

#[derive(Default)]
struct Votes(HashMap<i64, Vote>);

impl Votes {
    // Rows arrive newest first. Multiple examples by the same sender cannot add a vote or a day.
    fn add(&mut self, vote: Vote) {
        self.0.entry(vote.user).or_insert(vote);
    }

    fn proof(&self, exclude: i64) -> Option<[Vote; 3]> {
        let mut peers = self.0.values().filter(|v| v.user != exclude);
        let (a, b, mut c) = (peers.next()?, peers.next()?, peers.next()?);
        if a.day == b.day && b.day == c.day {
            c = peers.find(|v| v.day != a.day)?;
        }
        Some([*a, *b, *c])
    }
}

// Only the exact two-decimal evidence emitted by apply_judgment on this revision.
fn gemini_score(reasons: &[Reason]) -> Option<u8> {
    if reasons
        .iter()
        .any(|r| matches!(r.code.as_str(), "media_only" | "carrier_only" | "judge_refused"))
    {
        return None;
    }
    let mut judges = reasons.iter().filter(|r| r.code == "judge");
    let evidence = judges.next()?.evidence.strip_prefix("gemini: ")?;
    if judges.next().is_some() {
        return None;
    }
    match evidence.as_bytes() {
        [b'0', b'.', a @ b'0'..=b'9', b @ b'0'..=b'9'] => Some((a - b'0') * 10 + (b - b'0')),
        b"1.00" => Some(100),
        _ => None,
    }
}

fn band(score: u8) -> Option<usize> {
    match score {
        70..=79 => Some(0),
        80..=89 => Some(1),
        90..=100 => Some(2),
        _ => None,
    }
}

struct Example {
    vote: Vote,
    at: i64,
    positive: bool,
    text: String,
    reasons: Option<String>,
    snapshot: Option<String>,
    kick_score: Option<u8>,
    expires: i64,
}

impl Example {
    fn score(&self) -> Option<u8> {
        if self.kick_score.is_some() {
            return self.kick_score;
        }
        let snapshot: serde_json::Value = serde_json::from_str(self.snapshot.as_ref()?).ok()?;
        if snapshot.get("carrier_context").is_some_and(|v| !v.is_null())
            || !learned::view(snapshot["norm"].as_str()?)
                .chars()
                .take(1000)
                .eq(self.text.chars())
        {
            return None;
        }
        let reasons: Vec<Reason> = serde_json::from_str(self.reasons.as_ref()?).ok()?;
        gemini_score(&reasons)
    }
}

fn examples(conn: &Connection, chat: i64, now: i64) -> rusqlite::Result<Vec<Example>> {
    // A retained revision wins over a reused live revision number. An unlinked /kick
    // can teach text, but it cannot borrow a judge score from the user's latest post.
    let sql = format!(
        "WITH evidence AS (
          SELECT e.id,e.user_id,e.created_at,e.text,
            CASE WHEN e.label=-1 AND (e.source='not_ad' OR (c.state='legit' AND c.decided_by>0
                AND c.decided_by NOT IN (e.user_id,{GROUP_ANONYMOUS_BOT},777000,136817688)
                AND c.decided_at BETWEEN c.created_at AND ?3)) THEN -1
              WHEN e.label=-1 OR m.approved=1 OR EXISTS (
                SELECT 1 FROM cases n WHERE n.chat_id=e.chat_id AND n.message_id=e.message_id
                  AND n.state IN ('legit','undone','deleted_legit'))
              OR EXISTS (SELECT 1 FROM learner_unbans u WHERE u.chat_id=e.chat_id AND u.user_id=e.user_id
                         AND u.updated_at>=e.created_at)
              OR EXISTS (SELECT 1 FROM learner_feature_reversals f WHERE f.chat_id=e.chat_id AND f.user_id=e.user_id
                         AND f.at>=e.created_at AND f.at-f.min_age>=e.created_at)
              OR EXISTS (SELECT 1 FROM labels l WHERE l.case_id=c.id AND l.retracted_at IS NOT NULL)
              THEN -2
              WHEN ({CURRENT_POSITIVE}) AND (
                (e.source IN ('case','backfill') AND c.state='confirmed'
                 AND c.decided_by>0 AND c.decided_by NOT IN (e.user_id,{GROUP_ANONYMOUS_BOT},777000,136817688)
                 AND c.decided_at BETWEEN c.created_at AND ?3)
                OR (e.source='admin_kick' AND EXISTS (
                    SELECT 1 FROM bans b WHERE b.chat_id=e.chat_id AND b.user_id=e.user_id
                      AND b.by_id>0 AND b.by_id NOT IN (e.user_id,{GROUP_ANONYMOUS_BOT},777000,136817688)
                      AND b.join_rule_id IS NULL AND b.banned_at<=e.created_at)))
              THEN 1 ELSE 0 END AS label,
            CASE WHEN v.id IS NOT NULL THEN v.revision_data->'reasons'
                 WHEN a.revision_data IS NULL THEN r.reasons ELSE a.revision_data->'reasons' END AS reasons,
            CASE WHEN v.id IS NOT NULL THEN v.revision_data->>'snapshot'
                 WHEN a.revision_data IS NULL THEN r.snapshot ELSE a.revision_data->>'snapshot' END AS snapshot,
            CASE WHEN v.id IS NOT NULL AND json_valid(v.revision_data) THEN
                    v.revision_data->>'chat_id'=e.chat_id AND v.revision_data->>'user_id'=e.user_id
                    AND v.revision_data->>'message_id'=e.message_id AND v.revision_data->>'revision'=v.revision
                    AND v.revision_data->>'digest'=v.revision_digest AND v.revision_data->>'sender_chat_id' IS NULL
                    AND coalesce(v.revision_data->>'edit_date',v.revision_data->>'date')=v.revision_date
                 WHEN a.revision_data IS NULL THEN r.user_id=e.user_id AND r.sender_chat_id IS NULL
                    AND coalesce(r.edit_date,r.date)<=c.created_at
                 WHEN json_valid(a.revision_data) THEN
                    a.revision_data->>'chat_id'=e.chat_id AND a.revision_data->>'user_id'=e.user_id
                    AND a.revision_data->>'message_id'=e.message_id AND a.revision_data->>'revision'=c.revision
                    AND a.revision_data->>'sender_chat_id' IS NULL END AS associated
          FROM learner_examples e
          LEFT JOIN cases c ON c.id=e.case_id AND (c.chat_id,c.user_id,c.message_id)=(e.chat_id,e.user_id,e.message_id)
          LEFT JOIN case_revisions a ON a.case_id=c.id
          LEFT JOIN revisions r ON (r.chat_id,r.message_id,r.revision)=(c.chat_id,c.message_id,c.revision)
          LEFT JOIN learner_reviews v ON e.source='not_ad' AND e.case_id IS NULL AND v.id=(
              SELECT min(id) FROM learner_reviews WHERE chat_id=e.chat_id AND user_id=e.user_id
                  AND message_id=e.message_id AND state='not_ad' AND last_hit_at<=e.created_at HAVING count(*)=1)
          LEFT JOIN member_meta m ON (m.chat_id,m.user_id)=(e.chat_id,e.user_id)
          WHERE e.chat_id=?1 AND e.created_at>?2 AND e.created_at<=?3 AND e.user_id>0 AND e.message_id>0
            AND e.user_id NOT IN ({GROUP_ANONYMOUS_BOT},777000,136817688)
        )
        SELECT id,user_id,created_at,text,label,CASE WHEN label<>-2 AND associated THEN reasons END,
               CASE WHEN label<>-2 AND associated THEN snapshot END FROM evidence WHERE label<>0 ORDER BY created_at DESC,id DESC"
    );
    conn.prepare_cached(&sql)?
        .query_map(params![chat, now.saturating_sub(CASE_RETENTION), now], |r| {
            let at: i64 = r.get(2)?;
            Ok(Example {
                vote: Vote {
                    source: Source::Example(r.get(0)?),
                    user: r.get(1)?,
                    day: at.div_euclid(DAY),
                },
                at,
                text: r.get(3)?,
                positive: r.get::<_, i64>(4)? == 1,
                reasons: r.get(5)?,
                snapshot: r.get(6)?,
                kick_score: None,
                expires: at.saturating_add(CASE_RETENTION),
            })
        })?
        .collect()
}

// Kick teaching records the command time, while removal evidence records the
// successful ban. collect_removal accepts a command at most 60 seconds old.
// This binds a saved post to a human removal, not to a particular reply.
fn kick_examples(conn: &Connection, chat: i64, now: i64, user: Option<i64>) -> rusqlite::Result<Vec<Example>> {
    let Some(key) = super::learner_features::chat_key(conn, chat)? else {
        return Ok(Vec::new());
    };
    let filter = if user.is_some() { "f.user_id=?4" } else { "?4 IS NULL" };
    let sql = format!(
        "SELECT f.user_id,f.outcome_at,f.expires_at,max(coalesce(f.joined_at,0),coalesce(m.joined_at,0))
         FROM learner_member_features f
         JOIN bans b ON (b.chat_id,b.user_id,b.banned_at)=(f.chat_id,f.user_id,f.outcome_at)
         JOIN learner_feature_removals r ON (r.chat_id,r.user_id,r.episode,r.at)=(f.chat_id,f.user_id,f.episode,f.outcome_at)
         LEFT JOIN members m ON (m.chat_id,m.user_id)=(f.chat_id,f.user_id)
         WHERE f.chat_id=?3 AND {filter} AND f.outcome='admin_kick' AND f.outcome_at>?1 AND f.outcome_at<=?2
           AND f.expires_at>?2 AND f.reversed_at IS NULL AND coalesce(f.native_actor_is_bot,0)=0
           AND f.actioned_at<=f.outcome_at AND coalesce(f.is_admin,0)=0
           AND f.user_id>0 AND f.user_id NOT IN ({GROUP_ANONYMOUS_BOT},777000,136817688)
           AND b.join_rule_id IS NULL AND b.by_id>0 AND b.by_id NOT IN (f.user_id,{GROUP_ANONYMOUS_BOT},777000,136817688)
           AND f.episode=(SELECT episode FROM learner_member_features WHERE chat_id=f.chat_id AND user_id=f.user_id {latest})
           AND NOT EXISTS (SELECT 1 FROM learner_feedback_receipts p WHERE (p.chat_id,p.user_id)=(f.chat_id,f.user_id)
                           AND p.removed=0 AND p.at>=f.outcome_at)
           AND {protections}",
        latest = super::learner_features::LATEST,
        protections = super::avatar_styles::removal_protections("f.outcome_at"),
    );
    let cutoff = now.saturating_sub(CASE_RETENTION);
    let mut subjects = conn.prepare_cached(&sql)?;
    let mut rows = subjects.query(params![cutoff, now, chat, user])?;
    // A strong removal can write a Teach and Blacklist pair. Read Teach only,
    // and use the original Gemini score rather than a capped copy-review score.
    let mut posts = conn.prepare_cached(
        "SELECT k.sample_id,k.at,coalesce(k.copy_score,k.score),o.body
         FROM kick_teaching_sources k JOIN teaching_auto_originals o USING(sample_id,account)
         JOIN teaching_samples s ON s.id=k.sample_id
         WHERE k.account=?1 AND k.at BETWEEN ?2 AND ?3 AND s.command_id=0 AND s.mode='teach'
           AND o.kind='text' AND length(trim(o.body))>0
           AND NOT EXISTS (SELECT 1 FROM member_joins j WHERE j.chat_id=?4 AND j.user_id=?5 AND j.joined_at>k.at)
           AND NOT EXISTS (SELECT 1 FROM learner_unbans u WHERE u.chat_id=?4 AND u.user_id=?5 AND u.updated_at>=k.at)
         ORDER BY k.at DESC,k.sample_id DESC",
    )?;
    let mut result = Vec::new();
    while let Some(subject) = rows.next()? {
        let sender: i64 = subject.get(0)?;
        let at: i64 = subject.get(1)?;
        let expires: i64 = subject.get(2)?;
        let joined: i64 = subject.get(3)?;
        let earliest = joined.max(at.saturating_sub(60)).max(cutoff.saturating_add(1));
        // The scope can span groups. Only this chat's subject HMAC identifies this sender.
        let account = hashed(&key, b"kick-teaching-subject-v1", &sender.to_string());
        let mut evidence = posts.query(params![account, earliest, at, chat, sender])?;
        while let Some(post) = evidence.next()? {
            let saved: i64 = post.get(1)?;
            let score: f32 = post.get(2)?;
            let body: String = post.get(3)?;
            if !(0.0..=1.0).contains(&score) || crate::moderation::is_teaching_command(&body) {
                continue;
            }
            result.push(Example {
                vote: Vote {
                    source: Source::Kick {
                        sample: post.get(0)?,
                        at: saved,
                    },
                    user: sender,
                    day: at.div_euclid(DAY),
                },
                at,
                positive: true,
                text: learned::canonical(&body).chars().take(1000).collect(),
                snapshot: None,
                reasons: None,
                kick_score: Some((score * 100.0).round() as u8),
                expires: expires.min(saved.saturating_add(CASE_RETENTION)),
            });
        }
    }
    Ok(result)
}

fn grams(text: &str) -> Vec<u64> {
    spam::prepare(&Authored {
        text: text.chars().take(1000).collect(),
        ..Default::default()
    })
    .grams
}

static HARD_NEGATIVES: LazyLock<Vec<Vec<u64>>> = LazyLock::new(|| {
    include_str!("../../data/learner_hard_negatives.txt")
        .lines()
        .map(|line| grams(&serde_json::from_str::<String>(line).expect("embedded hard-negative JSON line")))
        .collect()
});

// Sørensen-Dice overlap of the spam engine's sorted, distinct character trigrams.
// Demand close variants for text-only review. A looser match needs calibrated Gemini support.
const CLOSE: usize = 86;
const RELATED: usize = 70;

fn similar(a: &[u64], b: &[u64], percent: usize) -> bool {
    let required = ((a.len() + b.len()) * percent).div_ceil(200);
    let (mut i, mut j, mut overlap) = (0, 0, 0);
    while overlap + (a.len() - i).min(b.len() - j) >= required && overlap < required {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                overlap += 1;
                i += 1;
                j += 1;
            }
        }
    }
    overlap >= required
}

impl Snapshot {
    fn veto(&self, text: &[u64]) -> bool {
        self.negatives
            .iter()
            .chain(HARD_NEGATIVES.iter())
            .any(|n| similar(text, n, RELATED))
    }

    fn build(stamp: Stamp, now: i64, rows: Vec<Example>) -> Self {
        let mut snapshot = Self {
            stamp,
            built: now,
            expires: rows.iter().map(|row| row.expires).min().unwrap_or(i64::MAX),
            summary: Summary::default(),
            rules: Vec::new(),
            negatives: Vec::new(),
            gemini: Default::default(),
        };
        let mut blocked = [false; 3];
        let mut judged = HashSet::new();
        for row in rows.iter().filter(|r| !r.positive) {
            snapshot.negatives.push(grams(&row.text));
            if let Some(score) = row.score() {
                if let Some(index) = band(score) {
                    blocked[index] = true;
                }
                judged.insert(row.vote.user);
            }
        }
        snapshot.summary.gemini_negative = judged.len();
        // Only compare against anchors sharing grams. Never chain through an intermediate match.
        let mut index: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut anchors: Vec<Rule> = Vec::new();
        for row in rows.into_iter().filter(|r| r.positive) {
            if let Some(score) = row.score()
                && judged.insert(row.vote.user)
            {
                snapshot.summary.gemini_positive += 1;
                if let Some(i) = band(score)
                    && !blocked[i]
                {
                    snapshot.gemini[i].add(row.vote);
                }
            }
            if row.text.chars().filter(|ch| ch.is_alphabetic()).take(12).count() < 12
                || (learned::Pattern::Term {
                    term: row.text.chars().take(24).collect(),
                })
                .validate()
                .is_err()
            {
                continue;
            }
            let text = grams(&row.text);
            if text.len() < 10 {
                continue;
            }
            let mut seen = HashSet::new();
            let anchor = text
                .iter()
                .filter_map(|g| index.get(g))
                .flatten()
                .copied()
                .find(|&i| seen.insert(i) && similar(&anchors[i].grams, &text, CLOSE));
            let id = anchor.unwrap_or_else(|| {
                let id = anchors.len();
                for &gram in &text {
                    index.entry(gram).or_default().push(id);
                }
                anchors.push(Rule {
                    grams: text,
                    votes: Votes::default(),
                });
                id
            });
            anchors[id].votes.add(row.vote);
        }
        snapshot.rules = anchors
            .into_iter()
            .filter(|rule| rule.votes.proof(0).is_some() && !snapshot.veto(&rule.grams))
            .collect();
        snapshot.summary.rules = snapshot.rules.len();
        snapshot
    }

    fn proof(&self, user: i64, norm: &str, reasons: &[Reason]) -> Option<Vec<Vote>> {
        if self.rules.is_empty() {
            return None;
        }
        let text = grams(&learned::view(norm));
        if text.len() < 10 || self.veto(&text) {
            return None;
        }
        let supporting = gemini_score(reasons)
            .and_then(band)
            .and_then(|i| self.gemini[i].proof(user));
        self.rules.iter().find_map(|rule| {
            let mut proof = rule.votes.proof(user)?.to_vec();
            if !similar(&text, &rule.grams, CLOSE) {
                let calibration = supporting?;
                if !similar(&text, &rule.grams, RELATED) {
                    return None;
                }
                proof.extend(calibration);
            }
            Some(proof)
        })
    }
}

impl Db {
    async fn feedback_stamp(&self, chat: i64) -> Result<Stamp, DbError> {
        self.call(move |conn| {
            conn.prepare_cached(
                "SELECT coalesce((SELECT sum(generation) FROM feedback_changes WHERE chat_id IN (?,0)),0),
                        (SELECT data_version FROM pragma_data_version),paused FROM learner_state WHERE id=1",
            )?
            .query_row([chat], |r| {
                Ok(Stamp {
                    generation: r.get(0)?,
                    external: r.get(1)?,
                    paused: r.get(2)?,
                })
            })
        })
        .await
    }

    async fn feedback_snapshot(&self, chat: i64, now: i64) -> Result<Option<Arc<Snapshot>>, DbError> {
        let stamp = self.feedback_stamp(chat).await?;
        if let Some(snapshot) = self.feedback_messages.lock().await.0.get(&chat)
            && snapshot.stamp == stamp
            && (snapshot.built..snapshot.expires).contains(&now)
        {
            return Ok(Some(snapshot.clone()));
        }
        let (rows, next) = self
            .call(move |conn| {
                let next = conn.query_row(
                    "SELECT min(created_at) FROM learner_examples WHERE chat_id=? AND created_at>?",
                    [chat, now],
                    |r| r.get::<_, Option<i64>>(0),
                )?;
                let mut rows = examples(conn, chat, now)?;
                rows.extend(kick_examples(conn, chat, now, None)?);
                rows.sort_by_key(|row| std::cmp::Reverse(row.at));
                Ok((rows, next))
            })
            .await?;
        let mut snapshot = tokio::task::spawn_blocking(move || Snapshot::build(stamp, now, rows)).await?;
        if let Some(next) = next {
            snapshot.expires = snapshot.expires.min(next);
        }
        // A busy group must not hold up a post while new decisions keep arriving.
        if self.feedback_stamp(chat).await? != stamp {
            return Ok(None);
        }
        let snapshot = Arc::new(snapshot);
        self.feedback_messages.lock().await.0.insert(chat, snapshot.clone());
        Ok(Some(snapshot))
    }

    pub(crate) async fn feedback_message_summary(&self, chat: i64, now: i64) -> Result<Summary, DbError> {
        Ok(self
            .feedback_snapshot(chat, now)
            .await?
            .map(|s| s.summary)
            .unwrap_or_default())
    }

    pub(crate) async fn feedback_message_match(
        &self,
        chat: i64,
        user: i64,
        norm: &str,
        reasons: &[Reason],
        now: i64,
    ) -> Result<bool, DbError> {
        if user <= 0 || norm.chars().take(12).count() < 12 || crate::moderation::is_teaching_command(norm) {
            return Ok(false);
        }
        let Some(snapshot) = self.feedback_snapshot(chat, now).await? else {
            return Ok(false);
        };
        if snapshot.stamp.paused {
            return Ok(false);
        }
        let Some(proof) = snapshot.proof(user, norm, reasons) else {
            return Ok(false);
        };
        // Re-read only the three to six actual witnesses, even on a cache hit.
        let mut ids = Vec::new();
        let mut kicks = Vec::new();
        for vote in proof {
            match vote.source {
                Source::Example(id) => ids.push(id),
                Source::Kick { .. } if !kicks.contains(&vote) => kicks.push(vote),
                Source::Kick { .. } => {}
            }
        }
        if !kicks.is_empty()
            && !self
                .call(move |conn| {
                    for vote in kicks {
                        if !kick_examples(conn, chat, now, Some(vote.user))?
                            .iter()
                            .any(|row| row.vote == vote)
                        {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })
                .await?
        {
            return Ok(false);
        }
        ids.sort_unstable();
        ids.dedup();
        let count = ids.len();
        Ok(self.learner_positive_ids(ids).await?.len() == count && self.feedback_stamp(chat).await? == snapshot.stamp)
    }
}
