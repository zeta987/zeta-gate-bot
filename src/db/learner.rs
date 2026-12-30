//! Persistence for the pattern learner.

mod reviews;

pub(crate) use reviews::{ReviewClaim, ReviewDraft};

use std::collections::HashSet;
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use crate::clock::Clock;
use crate::config::Settings;
use crate::spam::learned::{Matcher, Pattern, view};

use super::moderation::{CARRIER_ONLY_CASE, Case, Revision};
use super::{Db, DbError};

const DAY: i64 = 86_400;
const RETENTION: i64 = 30 * DAY;
const EXAMPLE_BATCH: i64 = 200;
const RULE_BATCH: i64 = 500;
pub(super) const CURRENT_POSITIVE: &str = "e.label=1
AND NOT EXISTS (SELECT 1 FROM learner_examples n WHERE n.chat_id=e.chat_id AND n.message_id=e.message_id AND n.label=-1)
AND NOT EXISTS (SELECT 1 FROM cases n WHERE n.chat_id=e.chat_id AND n.message_id=e.message_id
    AND n.state IN ('legit','undone','deleted_legit'))
AND (e.source<>'admin_kick' OR EXISTS (
    SELECT 1 FROM bans b WHERE b.chat_id=e.chat_id AND b.user_id=e.user_id
      AND e.kick_epoch=coalesce((SELECT epoch FROM learner_unbans u
          WHERE u.chat_id=e.chat_id AND u.user_id=e.user_id),0)
)) AND (e.case_id IS NULL OR EXISTS (
    SELECT 1 FROM cases c WHERE c.id=e.case_id AND (c.state='confirmed' OR
        (c.state='learned_ban' AND EXISTS (SELECT 1 FROM bans b WHERE b.chat_id=e.chat_id AND b.user_id=e.user_id)))
))";
// A run has at most two 5-minute API attempts, plus local work and the Telegram send.
const STALE_RUN: i64 = 20 * 60;

const V5: &str = "
CREATE TABLE IF NOT EXISTS learner_state (
    id INTEGER PRIMARY KEY CHECK (id=1),
    examples_adopted INTEGER NOT NULL DEFAULT 0,
    paused INTEGER NOT NULL DEFAULT 0,
    generation INTEGER NOT NULL DEFAULT 0,
    example_generation INTEGER NOT NULL DEFAULT 0,
    last_run_at INTEGER,
    last_positive_id INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS learner_examples (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    source TEXT NOT NULL,
    label INTEGER NOT NULL CHECK (label IN (-1,1)),
    case_id INTEGER UNIQUE,
    created_at INTEGER NOT NULL,
    text TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS ix_learner_unlinked_example
    ON learner_examples(chat_id,message_id,user_id) WHERE case_id IS NULL;
CREATE INDEX IF NOT EXISTS ix_learner_examples_window ON learner_examples(created_at DESC,id DESC);
CREATE INDEX IF NOT EXISTS ix_learner_examples_positive_message ON learner_examples(chat_id,message_id) WHERE label=1;
CREATE INDEX IF NOT EXISTS ix_learner_kick_reversal
    ON learner_examples(chat_id,user_id,created_at,id) WHERE source='admin_kick' AND label=1;
CREATE TABLE IF NOT EXISTS learner_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at INTEGER NOT NULL,
    state TEXT NOT NULL,
    message_id INTEGER,
    chat_id INTEGER NOT NULL,
    rendered TEXT NOT NULL DEFAULT ''
);
CREATE UNIQUE INDEX IF NOT EXISTS ix_learner_runs_running ON learner_runs(state) WHERE state='running';
CREATE INDEX IF NOT EXISTS ix_learner_runs_message ON learner_runs(chat_id,message_id);
CREATE INDEX IF NOT EXISTS ix_learner_runs_created ON learner_runs(created_at);
CREATE TABLE IF NOT EXISTS learner_candidates (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id INTEGER NOT NULL REFERENCES learner_runs(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    pattern TEXT NOT NULL,
    category TEXT NOT NULL,
    rationale TEXT NOT NULL,
    positives INTEGER NOT NULL,
    senders INTEGER NOT NULL,
    chats INTEGER NOT NULL,
    selected INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL DEFAULT 'pending'
);
CREATE INDEX IF NOT EXISTS ix_learner_candidates_run ON learner_candidates(run_id,id);
CREATE INDEX IF NOT EXISTS ix_learner_candidates_pending ON learner_candidates(id) WHERE state='pending';
CREATE INDEX IF NOT EXISTS ix_learner_candidates_created ON learner_candidates(created_at);
CREATE TABLE IF NOT EXISTS learner_rules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    pattern TEXT NOT NULL UNIQUE,
    category TEXT NOT NULL,
    state TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    shadow_until INTEGER,
    last_hit_at INTEGER
);
CREATE INDEX IF NOT EXISTS ix_learner_rules_state ON learner_rules(state,id);
CREATE INDEX IF NOT EXISTS ix_learner_shadow_created ON learner_rules(created_at,id) WHERE state='shadow';
CREATE INDEX IF NOT EXISTS ix_learner_unused_shadow ON learner_rules(created_at,id) WHERE state='shadow' AND last_hit_at IS NULL;
CREATE TABLE IF NOT EXISTS learner_hits (
    rule_version INTEGER NOT NULL REFERENCES learner_rules(id),
    chat_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    revision_date INTEGER NOT NULL,
    revision_digest TEXT NOT NULL,
    case_id INTEGER,
    created_at INTEGER NOT NULL,
    outcome INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(rule_version,chat_id,message_id,revision,revision_date,revision_digest)
);
CREATE INDEX IF NOT EXISTS ix_learner_hits_revision ON learner_hits(chat_id,message_id,revision);
CREATE INDEX IF NOT EXISTS ix_learner_hits_created ON learner_hits(created_at);
CREATE INDEX IF NOT EXISTS ix_learner_hits_confirmed ON learner_hits(rule_version) WHERE outcome=1;
CREATE TABLE IF NOT EXISTS learner_lists (
    chat_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    PRIMARY KEY(chat_id,message_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS learner_usage (
    day INTEGER PRIMARY KEY,
    calls INTEGER NOT NULL
);
";

pub(super) fn migrate(conn: &mut Connection) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(V5)?;
    tx.execute("INSERT OR IGNORE INTO learner_state(id) VALUES(1)", [])?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if !super::migrate::has_column(&tx, "learner_state", "review_send_after")? {
        tx.execute_batch(reviews::V6)?;
    }
    if !super::migrate::has_column(&tx, "learner_reviews", "confirm_id")? {
        tx.execute_batch(reviews::CONFIRM_CLAIMS)?;
    }
    tx.execute_batch(super::learner_features::V7)?;
    tx.execute_batch(super::feature_rules::V8)?;
    if !super::migrate::has_column(&tx, "learner_state", "profile_sample_day")? {
        tx.execute_batch("ALTER TABLE learner_state ADD COLUMN profile_sample_day INTEGER")?;
    }
    if !super::migrate::has_column(&tx, "learner_member_features", "profile_fetch_kind")? {
        super::learner_features::migrate_v9(&tx)?;
    }
    if !super::migrate::has_column(&tx, "learner_member_features", "direct_gate_at")? {
        super::learner_features::migrate_v10(&tx)?;
    }
    if !super::migrate::has_column(&tx, "learner_member_features", "join_profile_claimed_at")? {
        super::learner_features::migrate_join_profile_claim(&tx)?;
    }
    if !super::migrate::has_column(&tx, "learner_member_features", "join_destination_hmac")? {
        tx.execute_batch("ALTER TABLE learner_member_features ADD COLUMN join_destination_hmac TEXT")?;
    }
    if !super::migrate::has_column(&tx, "learner_member_features", "join_name_emoji_hmac")? {
        tx.execute_batch(
            "ALTER TABLE learner_member_features ADD COLUMN join_name_emoji_hmac TEXT
             CHECK(join_name_emoji_hmac='' OR (length(join_name_emoji_hmac)=32 AND join_name_emoji_hmac NOT GLOB '*[^0-9a-f]*'))",
        )?;
    }
    if !super::migrate::has_column(&tx, "learner_member_features", "join_status_rule")? {
        tx.execute_batch(
            "ALTER TABLE learner_member_features ADD COLUMN join_status_rule INTEGER
             CHECK(join_status_rule IS NULL OR (typeof(join_status_rule)='integer' AND join_status_rule>=0))",
        )?;
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS learner_features_join_destination
         ON learner_member_features(chat_id,join_destination_hmac) WHERE join_destination_hmac IS NOT NULL",
    )?;
    super::passer_history::migrate(&tx)?;
    tx.execute_batch(super::feature_rules::PASSER_INDEXES)?;
    super::join_rules::migrate(&tx)?;
    tx.execute_batch(super::name_controls::SCHEMA)?;
    tx.execute_batch(super::learner_features::CONTROL_ACTIVITY)?;
    tx.execute_batch(super::control_profiles::SCHEMA)?;
    tx.execute_batch(super::avatar_styles::SCHEMA)?;
    super::feedback_messages::migrate(&tx)?;
    if version < 10 {
        tx.pragma_update(None, "user_version", 10)?;
    }
    tx.commit()
}

fn backfill_cases(conn: &Connection, after: i64, through: i64) -> rusqlite::Result<Vec<BackfillCase>> {
    let mut select = conn.prepare(&format!(
        "SELECT c.id,c.chat_id,c.user_id,c.message_id,c.state,COALESCE(c.decided_at,c.created_at),
                COALESCE(a.revision_data->>'snapshot',r.snapshot)
         FROM cases c LEFT JOIN revisions r USING(chat_id,message_id,revision)
         LEFT JOIN case_revisions a ON a.case_id=c.id
         WHERE c.id>?1 AND c.id<=?2 AND NOT {CARRIER_ONLY_CASE}
           AND NOT EXISTS (
             SELECT 1 FROM json_each(COALESCE(a.revision_data->'reasons',r.reasons)) reason
             WHERE reason.value->>'code' IN ('carrier_only','media_only')
           )
           AND (c.state IN ('confirmed','legit','undone','deleted_legit') OR (
             c.state='learned_ban' AND EXISTS (
               SELECT 1 FROM json_each(COALESCE(a.revision_data->'reasons',r.reasons)) reason
               WHERE reason.value->>'code' IN ('lexicon','destination','dest_bot','confirmed_dest',
                  'provisional_dest','fp_confirmed','fp_confirmed_body','fp_provisional','campaign','edit_introduced')
             )
           ))",
    ))?;
    select
        .query_map([after, through], |row| {
            Ok(BackfillCase {
                id: row.get(0)?,
                chat: row.get(1)?,
                user: row.get(2)?,
                message: row.get(3)?,
                label: label(&row.get::<_, String>(4)?),
                at: row.get(5)?,
                text: row.get(6)?,
            })
        })?
        .collect()
}

struct BackfillCase {
    id: i64,
    chat: i64,
    user: i64,
    message: i64,
    label: i64,
    at: i64,
    text: Option<String>,
}

fn label(state: &str) -> i64 {
    if matches!(state, "legit" | "undone" | "deleted_legit") {
        -1
    } else {
        1
    }
}

fn flagged_example(snapshot: &str) -> Option<String> {
    let snapshot = serde_json::from_str::<serde_json::Value>(snapshot).ok()?;
    if snapshot.get("carrier_context").is_some_and(|value| !value.is_null()) {
        return None;
    }
    example_text(snapshot.get("norm")?.as_str()?)
}

fn example_text(norm: &str) -> Option<String> {
    // Neither a later moderator decision nor historical adoption authorizes
    // sending a teaching command to the pattern learner.
    if crate::moderation::is_teaching_command(norm) {
        return None;
    }
    let text: String = view(norm).chars().take(1000).collect();
    (!text.trim().is_empty()).then_some(text)
}

#[derive(Debug, Clone)]
pub(crate) struct Example {
    pub id: i64,
    pub chat_id: i64,
    pub user_id: i64,
    pub positive: bool,
    pub text: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Proposal {
    pub pattern: Pattern,
    pub category: String,
    pub rationale: String,
    pub positives: i64,
    pub senders: i64,
    pub chats: i64,
}

#[derive(Debug)]
pub(crate) struct Candidate {
    pub id: i64,
    pub pattern: Option<Pattern>,
    pub selected: bool,
    pub state: String,
}

#[derive(Debug)]
pub(crate) struct Digest {
    pub id: i64,
    pub rendered: String,
    pub candidates: Vec<Candidate>,
}

#[derive(Debug)]
pub(crate) struct Rule {
    pub id: i64,
    pub pattern: Pattern,
    pub state: String,
    pub hits: i64,
    pub active_hits: i64,
    pub cards: i64,
    pub confirmed: i64,
    pub cleared: i64,
    pub not_ad: i64,
    pub shadow_blocked: bool,
}

#[derive(Debug)]
pub(crate) struct RulePage {
    pub paused: bool,
    pub page: i64,
    pub pages: i64,
    pub rules: Vec<Rule>,
    pub features: Vec<super::feature_rules::Rule>,
    pub joins: Vec<super::join_rules::ListedRule>,
}

pub(crate) struct Metrics {
    pub positives: i64,
    pub negatives: i64,
    pub shadow_rules: i64,
    pub hits: i64,
}

#[derive(Default)]
pub(super) struct MatcherCache {
    generation: Option<i64>,
    matcher: Option<Arc<Matcher>>,
    active: Arc<HashSet<i64>>,
}

pub(crate) struct RuleMatches {
    pub(crate) has_active: bool,
    generation: i64,
    hits: Vec<i64>,
}

pub(crate) struct HitStamp<'a> {
    pub(crate) chat: i64,
    pub(crate) message: i64,
    pub(crate) revision: i64,
    pub(crate) date: i64,
    pub(crate) digest: &'a str,
}

impl<'a> From<&'a Revision> for HitStamp<'a> {
    fn from(rev: &'a Revision) -> Self {
        Self {
            chat: rev.chat_id,
            message: rev.message_id,
            revision: rev.revision,
            date: rev.edit_date.unwrap_or(rev.date),
            digest: &rev.digest,
        }
    }
}

impl std::fmt::Debug for MatcherCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MatcherCache")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

fn from_pattern(row: &Row<'_>, index: usize) -> rusqlite::Result<Pattern> {
    let json: String = row.get(index)?;
    serde_json::from_str(&json)
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(error)))
}

fn to_pattern(pattern: &Pattern) -> String {
    serde_json::to_string(pattern).expect("literal pattern serializes")
}

fn bump_generation(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("UPDATE learner_state SET generation=generation+1 WHERE id=1", [])?;
    Ok(())
}

fn suspend(conn: &Connection, rule: i64) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE learner_rules SET state='suspended' WHERE id=? AND state IN ('shadow','active')",
        [rule],
    )? > 0;
    if changed {
        bump_generation(conn)?;
    }
    Ok(changed)
}

fn unban_epoch(conn: &Connection, chat: i64, user: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT epoch FROM learner_unbans WHERE chat_id=? AND user_id=?",
        [chat, user],
        |row| row.get(0),
    )
    .optional()
    .map(|epoch| epoch.unwrap_or_default())
}

fn current_kick(conn: &Connection, chat: i64, user: i64, epoch: Option<i64>) -> rusqlite::Result<(bool, i64)> {
    let current = unban_epoch(conn, chat, user)?;
    let banned = epoch.is_none_or(|expected| current == expected)
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM bans WHERE chat_id=? AND user_id=?)",
            [chat, user],
            |row| row.get(0),
        )?;
    Ok((banned, current))
}

impl Db {
    pub(super) async fn learner_adopt_examples(&self) -> Result<(), DbError> {
        if self
            .call(|conn| {
                conn.query_row("SELECT examples_adopted FROM learner_state WHERE id=1", [], |row| {
                    row.get(0)
                })
            })
            .await?
        {
            return Ok(());
        }
        let mut after = 0;
        loop {
            let (last, cases) = self
                .call(move |conn| {
                    let last: Option<i64> = conn.query_row(
                        "SELECT max(id) FROM (SELECT id FROM cases WHERE id>? ORDER BY id LIMIT ?)",
                        [after, EXAMPLE_BATCH],
                        |row| row.get(0),
                    )?;
                    let cases = last.map_or_else(|| Ok(Vec::new()), |last| backfill_cases(conn, after, last))?;
                    Ok((last, cases))
                })
                .await?;
            let Some(last) = last else { break };
            after = last;
            let cases = tokio::task::spawn_blocking(move || {
                cases
                    .into_iter()
                    .filter_map(|case| {
                        let text = flagged_example(case.text.as_deref()?)?;
                        Some((case, text))
                    })
                    .collect::<Vec<_>>()
            })
            .await?;
            self.call(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                for (case, text) in cases {
                    tx.execute(
                        "INSERT INTO learner_examples(case_id,chat_id,user_id,message_id,source,label,created_at,text)
                         VALUES(?,?,?,?,'backfill',?,?,?) ON CONFLICT(case_id) DO NOTHING",
                        params![case.id, case.chat, case.user, case.message, case.label, case.at, text],
                    )?;
                }
                tx.commit()
            })
            .await?;
        }
        self.call(|conn| {
            conn.execute("UPDATE learner_state SET examples_adopted=1 WHERE id=1", [])?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn learner_match(&self, norm: &str, include_shadow: bool) -> Result<Option<RuleMatches>, DbError> {
        if norm.is_empty() {
            return Ok(None);
        }
        loop {
            let (generation, paused): (i64, bool) = self
                .call(|conn| {
                    conn.query_row("SELECT generation,paused FROM learner_state WHERE id=1", [], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                })
                .await?;
            let (matcher, active) = {
                let mut cache = self.learner_matcher.lock().await;
                if cache.generation.is_some_and(|cached| cached > generation) {
                    continue;
                }
                if cache.generation != Some(generation) {
                    let mut rules = Vec::new();
                    let mut active = HashSet::new();
                    let mut after = 0;
                    loop {
                        let page: Vec<(i64, Pattern, bool)> = self
                            .call(move |conn| {
                                let mut stmt = conn.prepare(
                                    "SELECT id,pattern,state='active' FROM learner_rules
                                 WHERE state IN ('shadow','active') AND id>? ORDER BY id LIMIT ?",
                                )?;
                                stmt.query_map([after, RULE_BATCH], |row| {
                                    Ok((row.get(0)?, from_pattern(row, 1)?, row.get(2)?))
                                })?
                                .collect()
                            })
                            .await?;
                        let done = page.len() < RULE_BATCH as usize;
                        for (id, pattern, is_active) in page {
                            after = id;
                            if is_active {
                                active.insert(id);
                            }
                            rules.push((id, pattern));
                        }
                        if done {
                            break;
                        }
                    }
                    cache.matcher = if rules.is_empty() {
                        None
                    } else {
                        Some(Arc::new(
                            tokio::task::spawn_blocking(move || Matcher::new(rules)).await?,
                        ))
                    };
                    cache.active = Arc::new(active);
                    cache.generation = Some(generation);
                }
                (cache.matcher.clone(), cache.active.clone())
            };
            let Some(matcher) = matcher else { return Ok(None) };
            if active.is_empty() && (paused || !include_shadow) {
                return Ok(None);
            }
            let norm = norm.to_owned();
            let (hits, has_active) = tokio::task::spawn_blocking(move || {
                let mut hits = matcher.hits(&view(&norm));
                if paused || !include_shadow {
                    hits.retain(|id| active.contains(id));
                }
                let has_active = !paused && hits.iter().any(|id| active.contains(id));
                (hits, has_active)
            })
            .await?;
            return Ok((!hits.is_empty()).then_some(RuleMatches {
                generation,
                hits,
                has_active,
            }));
        }
    }

    /// The outer option asks the observer to rematch if rules changed before the write.
    pub(crate) async fn learner_record_hits(
        &self,
        stamp: &HitStamp<'_>,
        case_id: Option<i64>,
        now: i64,
        trusted: bool,
        matches: RuleMatches,
        draft: Option<ReviewDraft>,
    ) -> Result<Option<Option<i64>>, DbError> {
        let HitStamp {
            chat,
            message,
            revision,
            date,
            digest,
        } = *stamp;
        let hash = digest.to_owned();
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current: i64 = tx.query_row("SELECT generation FROM learner_state WHERE id=1", [], |row| row.get(0))?;
            if current != matches.generation {
                return Ok(None);
            }
            // An unban or reply kick can finish between save_observation and this transaction.
            let decided: Option<(i64, i64)> = tx
                .query_row(
                    &format!(
                        "SELECT c.id,
                     CASE WHEN c.state IN ('legit','undone','deleted_legit') THEN -1 ELSE 1 END AS outcome
                     FROM cases c LEFT JOIN learner_examples e ON e.case_id=c.id AND e.message_id=c.message_id
                     WHERE c.chat_id=?1 AND c.message_id=?2 AND c.revision=?3
                       AND (c.state IN ('confirmed','legit','undone','deleted_legit')
                            OR (c.state='learned_ban' AND ({CURRENT_POSITIVE})))
                     ORDER BY outcome,c.id DESC LIMIT 1"
                    ),
                    params![chat, message, revision],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let outcome = decided.map_or(0, |(_, outcome)| outcome);
            let case_id = case_id.or_else(|| decided.map(|(id, _)| id));
            let review_id = if let Some(draft) = draft.filter(|_| case_id.is_none()) {
                reviews::upsert(&tx, draft, &matches.hits, now)?
            } else {
                None
            };
            for rule in matches.hits {
                tx.execute(
                    "INSERT OR IGNORE INTO learner_hits(rule_version,chat_id,message_id,revision,revision_date,
                           revision_digest,case_id,created_at,outcome,active,trusted,review_id)
                     SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,state='active',?10,?11 FROM learner_rules WHERE id=?1",
                    params![
                        rule, chat, message, revision, date, hash, case_id, now, outcome, trusted, review_id
                    ],
                )?;
                tx.execute(
                    "UPDATE learner_rules SET last_hit_at=?2,
                        last_confirmed_at=CASE WHEN ?3=1 THEN max(coalesce(last_confirmed_at,?2),?2)
                                               ELSE last_confirmed_at END WHERE id=?1",
                    params![rule, now, outcome],
                )?;
                if outcome < 0 {
                    suspend(&tx, rule)?;
                }
            }
            tx.commit()?;
            Ok(Some(review_id))
        })
        .await
    }
    pub(crate) async fn learner_case_outcome(
        &self,
        case: &Case,
        revision: Option<&Revision>,
        reply_norm: Option<&str>,
        source: &'static str,
        now: i64,
        kick_epoch: Option<i64>,
    ) -> Result<(), DbError> {
        let text = if case.is_carrier_only()
            || revision.is_some_and(|rev| {
                rev.reasons
                    .iter()
                    .any(|reason| matches!(reason.code.as_str(), "carrier_only" | "media_only"))
            }) {
            None
        } else if source == "admin_kick" {
            reply_norm.and_then(example_text)
        } else {
            revision.and_then(|rev| flagged_example(&rev.snapshot))
        };
        let stamp = revision.map(|rev| (rev.edit_date.unwrap_or(rev.date), rev.digest.clone()));
        let (date, hash) = stamp.unzip();
        let (id, chat, message, number, user) = (case.id, case.chat_id, case.message_id, case.revision, case.user_id);
        let outcome = self
            .call(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let state: Option<String> = tx
                    .query_row("SELECT state FROM cases WHERE id=?", [id], |row| row.get(0))
                    .optional()?;
                let Some(state) =
                    state.filter(|state| matches!(state.as_str(), "confirmed" | "legit" | "undone" | "deleted_legit" | "learned_ban")
                        || (source == "native_unban" && state == "banned"))
                else {
                    return Ok(None);
                };
                let (current, epoch) = if source == "admin_kick" && state == "learned_ban" {
                    current_kick(&tx,chat,user,kick_epoch)?
                } else { (true, 0) };
                let outcome = if current && source != "native_unban" { label(&state) } else { -1 };
                let changed = if let Some(text) = text {
                    tx.execute(
                        "INSERT INTO learner_examples(case_id,chat_id,user_id,message_id,source,label,created_at,text,kick_epoch)
                     VALUES(?,?,?,?,?,?,?,?,?)
                     ON CONFLICT(case_id) DO UPDATE SET label=excluded.label,source=excluded.source,
                         created_at=excluded.created_at,kick_epoch=excluded.kick_epoch
                         WHERE learner_examples.label<>excluded.label",
                        params![id, chat, user, message, source, outcome, now, text, epoch],
                    )?
                } else {
                    tx.execute(
                        "UPDATE learner_examples SET label=?,source=?,created_at=? WHERE case_id=? AND label<>?",
                        params![outcome, source, now, id, outcome],
                    )?
                };
                if changed > 0 {
                    tx.execute(
                        "UPDATE learner_state SET example_generation=example_generation+1 WHERE id=1",
                        [],
                    )?;
                }
                tx.commit()?;
                Ok(Some(outcome))
            })
            .await?;
        let Some(outcome) = outcome else { return Ok(()) };
        let mut after = 0;
        loop {
            let hash = hash.clone();
            let (count, last) = self
                .call(move |conn| {
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    // Telegram can reuse revision numbers after the revision prune.
                    let (count, last): (i64, Option<i64>) = tx.query_row(
                        "SELECT count(*),max(rowid) FROM (
                       SELECT rowid FROM learner_hits WHERE chat_id=? AND message_id=? AND revision=? AND rowid>?
                       ORDER BY rowid LIMIT ?
                     )",
                        params![chat, message, number, after, RULE_BATCH],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?;
                    if let Some(last) = last {
                        let mut stmt = tx.prepare(
                            "UPDATE learner_hits SET outcome=?1,case_id=COALESCE(case_id,?2)
                         WHERE chat_id=?3 AND message_id=?4 AND revision=?5
                           AND (case_id=?2 OR (revision_date=?6 AND revision_digest=?7))
                           AND outcome<>-2 AND (outcome>=0 OR ?1<0) AND rowid>?8 AND rowid<=?9
                         RETURNING rule_version",
                        )?;
                        let rules = stmt
                            .query_map(
                                params![outcome, id, chat, message, number, date, hash, after, last],
                                |row| row.get::<_, i64>(0),
                            )?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        for rule in rules {
                            if outcome < 0 {
                                suspend(&tx, rule)?;
                            } else {
                                tx.execute(
                                    "UPDATE learner_rules SET last_confirmed_at=max(coalesce(last_confirmed_at,?2),?2)
                                     WHERE id=?1",
                                    [rule, now],
                                )?;
                            }
                        }
                    }
                    tx.commit()?;
                    Ok((count, last))
                })
                .await?;
            if count < RULE_BATCH {
                return Ok(());
            }
            after = last.expect("a full hit batch has a final row");
        }
    }

    pub(crate) async fn learner_kick_example(
        &self,
        case_id: Option<i64>,
        (chat, message): (i64, i64),
        user: i64,
        norm: &str,
        now: i64,
        epoch: Option<i64>,
    ) -> Result<(), DbError> {
        let Some(text) = example_text(norm) else { return Ok(()) };
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (banned, epoch) = current_kick(&tx,chat,user,epoch)?;
            if tx.execute(
                "INSERT INTO learner_examples(case_id,chat_id,user_id,message_id,source,label,created_at,text,kick_epoch)
                 VALUES(?1,?2,?3,?4,'admin_kick',
                   CASE WHEN (SELECT state FROM cases WHERE id=?1) IN ('legit','undone','deleted_legit')
                      OR NOT ?7
                   THEN -1 ELSE 1 END,?5,?6,?8)
                 ON CONFLICT(case_id) DO UPDATE SET message_id=excluded.message_id,text=excluded.text,
                    label=min(learner_examples.label,excluded.label)
                 ON CONFLICT DO NOTHING",
                params![case_id, chat, user, message, now, text, banned, epoch],
            )? > 0
            {
                tx.execute(
                    "UPDATE learner_state SET example_generation=example_generation+1 WHERE id=1",
                    [],
                )?;
            }
            tx.commit()
        })
        .await
    }

    pub(crate) async fn learner_examples(&self, since: i64) -> Result<(i64, Vec<Example>), DbError> {
        // Approval compares this generation after backtesting, including changes between pages.
        let generation = self
            .call(|conn| {
                conn.query_row("SELECT example_generation FROM learner_state WHERE id=1", [], |row| {
                    row.get(0)
                })
            })
            .await?;
        let mut examples = Vec::new();
        let mut before = (i64::MAX, i64::MAX);
        loop {
            let page = self.learner_example_batch(since, before).await?;
            let done = page.len() < EXAMPLE_BATCH as usize;
            if let Some((created_at, example)) = page.last() {
                before = (*created_at, example.id);
            }
            examples.extend(page.into_iter().map(|(_, example)| example));
            if done {
                return Ok((generation, examples));
            }
        }
    }

    async fn learner_example_batch(&self, since: i64, before: (i64, i64)) -> Result<Vec<(i64, Example)>, DbError> {
        // Both scheduling and the outbound payload use this page. The original
        // case marker survives confirmation and adoption as a backfilled example.
        // Keep CURRENT_POSITIVE unchanged for chat-local feedback matching.
        self.call(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT created_at,id,chat_id,user_id,label,text FROM learner_examples e INDEXED BY ix_learner_examples_window
                 WHERE created_at>=?1 AND (created_at,id)<(?2,?3)
                   AND (e.label=-1 OR (({CURRENT_POSITIVE}) AND NOT EXISTS (
                       SELECT 1 FROM cases c WHERE c.id=e.case_id AND CASE WHEN json_valid(c.reasons)
                         THEN json_extract(c.reasons,'$[0].code')='feedback_review_only' ELSE 0 END
                   )))
                 ORDER BY created_at DESC,id DESC LIMIT ?4",
            ))?;
            stmt.query_map(params![since, before.0, before.1, EXAMPLE_BATCH], |row| {
                Ok((row.get(0)?, Example {
                    id: row.get(1)?,
                    chat_id: row.get(2)?,
                    user_id: row.get(3)?,
                    positive: row.get::<_, i64>(4)? > 0,
                    text: row.get(5)?,
                }))
            })?.collect()
        }).await
    }

    pub(crate) async fn learner_positive_ids(&self, ids: Vec<i64>) -> Result<HashSet<i64>, DbError> {
        let mut positives = HashSet::new();
        for batch in ids.chunks(EXAMPLE_BATCH as usize) {
            let batch = batch.to_vec();
            positives.extend(
                self.call(move |conn| {
                    let mut stmt = conn.prepare(&format!(
                        "SELECT 1 FROM learner_examples e WHERE e.id=? AND ({CURRENT_POSITIVE})"
                    ))?;
                    let mut positives = Vec::new();
                    for id in batch {
                        if stmt.exists([id])? {
                            positives.push(id);
                        }
                    }
                    Ok(positives)
                })
                .await?,
            );
        }
        Ok(positives)
    }

    pub(crate) async fn learner_unban_epoch(&self, chat: i64, user: i64) -> Result<i64, DbError> {
        self.call(move |conn| unban_epoch(conn, chat, user)).await
    }

    pub(crate) async fn learner_relabel_kicks(&self, chat: i64, user: i64, now: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO learner_unbans(chat_id,user_id,epoch,updated_at) VALUES(?1,?2,?3,?3)
                 ON CONFLICT(chat_id,user_id) DO UPDATE SET
                    epoch=max(learner_unbans.epoch+1,excluded.epoch),updated_at=excluded.updated_at",
                params![chat, user, now],
            )?;
            tx.execute(
                "UPDATE learner_state SET example_generation=example_generation+1 WHERE id=1",
                [],
            )?;
            tx.commit()
        })
        .await?;
        let since = now.saturating_sub(RETENTION);
        loop {
            let changed = self
                .call(move |conn| {
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    let changed = tx.execute(
                        "UPDATE learner_examples SET label=-1 WHERE id IN (
                       SELECT id FROM learner_examples WHERE chat_id=?1 AND user_id=?2
                        AND source='admin_kick' AND label=1 AND created_at>=?3 ORDER BY created_at DESC,id DESC LIMIT ?4
                     )",
                        params![chat, user, since, EXAMPLE_BATCH],
                    )?;
                    if changed != 0 {
                        tx.execute(
                            "UPDATE learner_state SET example_generation=example_generation+1 WHERE id=1",
                            [],
                        )?;
                    }
                    tx.commit()?;
                    Ok(changed)
                })
                .await?;
            if changed < EXAMPLE_BATCH as usize {
                return Ok(());
            }
        }
    }

    pub(crate) async fn learner_record_list(&self, chat: i64, message: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO learner_lists(chat_id,message_id) VALUES(?,?)",
                [chat, message],
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn learner_is_list(&self, chat: i64, message: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM learner_lists WHERE chat_id=? AND message_id=?)",
                [chat, message],
                |row| row.get(0),
            )
        })
        .await
    }

    pub(crate) async fn learner_begin_run(
        &self,
        chat: i64,
        now: i64,
        scheduled_interval: Option<i64>,
    ) -> Result<Option<(i64, i64)>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (last_run, last_positive): (Option<i64>, i64) = tx.query_row(
                "SELECT last_run_at,last_positive_id FROM learner_state WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if scheduled_interval
                .zip(last_run)
                .is_some_and(|(interval, last)| now < last.saturating_add(interval))
            {
                return Ok(None);
            }
            if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM learner_runs WHERE state='running')",
                [],
                |row| row.get(0),
            )? {
                return Ok(None);
            }
            if scheduled_interval.is_some() {
                tx.execute("UPDATE learner_state SET last_run_at=? WHERE id=1", [now])?;
            }
            let id = tx.query_one(
                "INSERT INTO learner_runs(chat_id,created_at,state) VALUES(?,?,'running') RETURNING id",
                params![chat, now],
                |row| row.get(0),
            )?;
            tx.commit()?;
            Ok(Some((id, last_positive)))
        })
        .await
    }

    pub(crate) async fn learner_finish_run(
        &self,
        id: i64,
        watermark: Option<i64>,
        rendered: String,
        proposals: Vec<Proposal>,
        feature_proposals: Vec<crate::feature_rules::Proposal>,
        now: i64,
    ) -> Result<Option<Digest>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let state = match (watermark, proposals.is_empty() && feature_proposals.is_empty()) {
                (None,_) => "failed",
                (Some(_),true) => "complete",
                (Some(_),false) => "running",
            };
            if tx.execute("UPDATE learner_runs SET state=?,rendered=? WHERE id=? AND state='running'",
                params![state,rendered,id])? != 1 {
                return Ok(None);
            }
            let mut candidates = Vec::new();
            for proposal in proposals {
                let candidate = tx.query_one(
                    "INSERT INTO learner_candidates(run_id,created_at,pattern,category,rationale,positives,senders,chats)
                     VALUES(?,?,?,?,?,?,?,?) RETURNING id",
                    params![id,now,to_pattern(&proposal.pattern),proposal.category,proposal.rationale,
                            proposal.positives,proposal.senders,proposal.chats], |row| row.get(0),
                )?;
                candidates.push(Candidate { id: candidate, pattern: Some(proposal.pattern), selected: false, state: "pending".into() });
            }
            for proposal in feature_proposals {
                let candidate = super::feature_rules::store_candidate(&tx, id, &proposal)?;
                candidates.push(Candidate { id: candidate, pattern: None, selected: false, state: "pending".into() });
            }
            if let Some(watermark) = watermark.filter(|_| candidates.is_empty()) {
                advance_watermark(&tx,watermark)?;
            }
            tx.commit()?;
            Ok(Some(Digest { id, rendered, candidates }))
        }).await
    }

    pub(crate) async fn learner_finish_delivery(
        &self,
        run: i64,
        chat: i64,
        sent: Option<(i64, i64)>,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (message,watermark) = sent.unzip();
            let state = if sent.is_some() { "complete" } else { "failed" };
            let changed = tx.execute(
                "UPDATE learner_runs SET message_id=?,state=? WHERE id=? AND chat_id=? AND state='running' AND message_id IS NULL",
                params![message,state,run,chat],
            )?==1;
            if let Some(watermark) = watermark.filter(|_| changed) {
                advance_watermark(&tx,watermark)?;
            }
            tx.commit()?;
            Ok(changed && sent.is_some())
        }).await
    }

    pub(crate) async fn learner_reserve_call(&self, now: i64, cap: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            Ok(cap > 0
                && conn.execute(
                    "INSERT INTO learner_usage(day,calls) VALUES(?1,1)
                 ON CONFLICT(day) DO UPDATE SET calls=calls+1 WHERE calls<?2",
                    params![now.div_euclid(DAY), cap],
                )? == 1)
        })
        .await
    }

    pub(crate) async fn learner_patterns(&self, now: i64) -> Result<Vec<(Pattern, String)>, DbError> {
        let mut patterns = Vec::new();
        for pending in [false, true] {
            let stale = now.saturating_sub(7 * DAY);
            let mut after = 0;
            loop {
                let page: Vec<(i64, String, Option<String>)> = self.call(move |conn| {
                    let sql = if pending {
                        "SELECT c.id,c.pattern,CASE WHEN r.message_id IS NOT NULL THEN 'pending' END
                         FROM learner_candidates c JOIN learner_runs r ON r.id=c.run_id
                         WHERE c.state='pending' AND c.id>?1 ORDER BY c.id LIMIT ?2"
                    } else {
                        "SELECT id,pattern,CASE WHEN state='rejected' AND created_at<?3 THEN 'older_rejected' ELSE state END
                         FROM learner_rules WHERE id>?1 ORDER BY id LIMIT ?2"
                    };
                    let mut stmt = conn.prepare(sql)?;
                    let args: &[&dyn rusqlite::ToSql] = if pending {
                        &[&after, &RULE_BATCH]
                    } else {
                        &[&after, &RULE_BATCH, &stale]
                    };
                    stmt.query_map(args, |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?.collect()
                }).await?;
                let done = page.len() < RULE_BATCH as usize;
                if let Some((id, _, _)) = page.last() {
                    after = *id;
                }
                patterns.extend(
                    page.into_iter()
                        .filter_map(|(_, pattern, state)| Some((state?, pattern))),
                );
                if done {
                    break;
                }
            }
        }
        patterns.sort_unstable();
        patterns.dedup();
        patterns
            .into_iter()
            .map(|(state, json)| {
                let pattern = serde_json::from_str(&json).map_err(DbError::LearnerPattern)?;
                Ok((pattern, state))
            })
            .collect()
    }

    pub(crate) async fn learner_metrics(&self, now: i64) -> Result<Metrics, DbError> {
        let since = now.saturating_sub(7 * DAY);
        let (examples, positives) = self
            .learner_count_window(
                "SELECT created_at,id,label FROM learner_examples
             WHERE created_at>=?1 AND (created_at,id)<(?2,?3) ORDER BY created_at DESC,id DESC LIMIT ?4",
                since,
                EXAMPLE_BATCH,
            )
            .await?;
        let (shadow_rules, _) = self
            .learner_count_window(
                "SELECT created_at,id,0 FROM learner_rules WHERE state='shadow'
             AND created_at>=?1 AND (created_at,id)<(?2,?3) ORDER BY created_at DESC,id DESC LIMIT ?4",
                since,
                RULE_BATCH,
            )
            .await?;
        let (hits, _) = self
            .learner_count_window(
                "SELECT created_at,rowid,0 FROM (
                   SELECT created_at,rowid FROM learner_hits WHERE created_at=?2 AND rowid<?3
                   ORDER BY rowid DESC LIMIT ?4
                 ) UNION ALL SELECT created_at,rowid,0 FROM (
                   SELECT created_at,rowid FROM learner_hits WHERE created_at>=?1 AND created_at<?2
                   ORDER BY created_at DESC,rowid DESC LIMIT ?4
                 ) LIMIT ?4",
                since,
                RULE_BATCH,
            )
            .await?;
        Ok(Metrics {
            positives,
            negatives: examples - positives,
            shadow_rules,
            hits,
        })
    }

    async fn learner_count_window(&self, sql: &'static str, since: i64, limit: i64) -> Result<(i64, i64), DbError> {
        let (mut total, mut positives) = (0, 0);
        let (mut date, mut id) = (i64::MAX, i64::MAX);
        loop {
            let (page_count, page_positives, oldest) = self
                .call(move |conn| {
                    let mut stmt = conn.prepare(sql)?;
                    let mut rows = stmt.query(params![since, date, id, limit])?;
                    let (mut count, mut positives) = (0, 0);
                    let mut oldest = (date, id);
                    while let Some(row) = rows.next()? {
                        count += 1;
                        positives += i64::from(row.get::<_, i64>(2)? == 1);
                        oldest = (row.get(0)?, row.get(1)?);
                    }
                    Ok((count, positives, oldest))
                })
                .await?;
            total += page_count;
            positives += page_positives;
            if page_count < limit {
                return Ok((total, positives));
            }
            (date, id) = oldest;
        }
    }

    pub(crate) async fn learner_digest(
        &self,
        chat: i64,
        message: i64,
        run: Option<i64>,
        toggle: Option<i64>,
        select_all: bool,
    ) -> Result<Option<Digest>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let run = tx
                .query_row(
                    "SELECT id,rendered FROM learner_runs WHERE chat_id=?1 AND message_id=?2 AND state='complete'
                 AND (?3 IS NULL OR id=?3)
                 AND (?4 IS NULL OR id=(SELECT run_id FROM learner_candidates WHERE id=?4)
                     OR id=(SELECT run_id FROM learner_feature_candidates WHERE id=-?4))",
                    params![chat, message, run, toggle],
                    |row| Ok((row.get::<_, i64>(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((id, rendered)) = run else { return Ok(None) };
            if let Some(toggle) = toggle {
                let table = candidate_table(toggle);
                tx.execute(&format!("UPDATE {table} SET selected=1-selected WHERE id=? AND state='pending'"),
                    [toggle.abs()])?;
            }
            if select_all {
                tx.execute(
                    "UPDATE learner_candidates SET selected=1 WHERE id IN (
                       SELECT id FROM learner_candidates WHERE run_id=? ORDER BY id LIMIT ?
                     ) AND state='pending' AND selected=0",
                    [id, RULE_BATCH],
                )?;
                tx.execute(
                    "UPDATE learner_feature_candidates SET selected=1 WHERE run_id=? AND state='pending' AND selected=0",
                    [id],
                )?;
            }
            let candidates = candidates(&tx, id)?;
            tx.commit()?;
            Ok(Some(Digest {
                id,
                rendered,
                candidates,
            }))
        })
        .await
    }

    /// A stale selection or newly labelled example asks the caller to re-read before applying.
    pub(crate) async fn learner_decide(
        &self,
        run: i64,
        choices: Vec<(i64, bool)>,
        generation: Option<i64>,
        settings: Arc<Settings>,
        clock: Arc<dyn Clock>,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = clock.unix_seconds();
            let shadow_until = now.saturating_add(settings.learner_shadow_hours * 3600);
            let current: i64 = tx.query_row("SELECT example_generation FROM learner_state WHERE id=1", [], |row| {
                row.get(0)
            })?;
            let selected: Vec<_> = candidates(&tx, run)?
                .into_iter()
                .filter(|entry| entry.state == "pending" && entry.selected)
                .collect();
            if generation.is_some_and(|generation| generation != current)
                || !selected
                    .iter()
                    .map(|entry| entry.id)
                    .eq(choices.iter().map(|&(id, _)| id))
            {
                return Ok(false);
            }
            let stale_features = if generation.is_some() {
                let ids = choices
                    .iter()
                    .filter_map(|&(id, passed)| (id < 0 && passed).then_some(id));
                super::feature_rules::stale_candidates(&tx, ids, &settings, now)?
            } else {
                HashSet::new()
            };
            let mut state_changed = false;
            for (candidate, (_, passed)) in selected.into_iter().zip(choices) {
                let desired = match (generation.is_some(), passed && !stale_features.contains(&candidate.id)) {
                    (true, true) => Some("shadow"),
                    (false, _) => Some("rejected"),
                    _ => None,
                };
                let state = if let Some(desired) = desired
                    && candidate.id < 0
                {
                    let changes = tx.execute(
                        "INSERT INTO learner_feature_rules(predicates,state,created_at,shadow_until)
                             SELECT predicates,?2,?3,?4 FROM learner_feature_candidates WHERE id=?1
                             ON CONFLICT(predicates) DO NOTHING",
                        params![
                            -candidate.id,
                            desired,
                            now,
                            (desired == "shadow").then_some(shadow_until)
                        ],
                    )?;
                    if changes > 0 { desired } else { "duplicate" }
                } else if let Some(desired) = desired {
                    let changes = tx.execute(
                        "INSERT INTO learner_rules(pattern,category,state,created_at,shadow_until)
                         SELECT ?2,category,?3,?4,?5 FROM learner_candidates WHERE id=?1
                         ON CONFLICT(pattern) DO NOTHING",
                        params![
                            candidate.id,
                            to_pattern(candidate.pattern.as_ref().expect("phrase candidate has a pattern")),
                            desired,
                            now,
                            (desired == "shadow").then_some(shadow_until)
                        ],
                    )?;
                    state_changed |= changes > 0;
                    if changes > 0 { desired } else { "duplicate" }
                } else {
                    "vetoed"
                };
                let table = candidate_table(candidate.id);
                tx.execute(
                    &format!("UPDATE {table} SET state=?,selected=0 WHERE id=? AND selected=1 AND state='pending'"),
                    params![state, candidate.id.abs()],
                )?;
            }
            if state_changed {
                bump_generation(&tx)?;
            }
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    pub(crate) async fn learner_rule_page(&self, page: i64) -> Result<RulePage, DbError> {
        Ok(self
            .learner_rule_pages(Some(page))
            .await?
            .pop()
            .expect("at least one page"))
    }

    pub(crate) async fn learner_rule_pages(&self, requested: Option<i64>) -> Result<Vec<RulePage>, DbError> {
        const PAGE_SIZE: usize = 5;
        let paused = self
            .call(|conn| conn.query_row("SELECT paused FROM learner_state WHERE id=1", [], |row| row.get(0)))
            .await?;
        let requested = requested.map(|page| page.max(0));
        let mut pages = 0;
        let mut before = i64::MAX;
        let mut ids = Vec::new();
        loop {
            let batch: Vec<i64> = self
                .call(move |conn| {
                    let mut stmt = conn.prepare("SELECT id FROM learner_rules WHERE id<? ORDER BY id DESC LIMIT ?")?;
                    stmt.query_map([before, RULE_BATCH], |row| row.get(0))?.collect()
                })
                .await?;
            let Some(&last) = batch.last() else { break };
            before = last;
            let batch_pages = batch.len().div_ceil(PAGE_SIZE) as i64;
            if let Some(page) = requested {
                if page >= pages {
                    let offset = (page - pages).min(batch_pages - 1) as usize * PAGE_SIZE;
                    ids = batch[offset..].iter().copied().take(PAGE_SIZE).collect();
                }
            } else {
                ids.extend_from_slice(&batch);
            }
            pages += batch_pages;
            if batch.len() < RULE_BATCH as usize {
                break;
            }
        }
        let phrase_pages = pages;
        // A command reads each family once. A callback only needs its own page.
        let (mut features, mut joins, feature_pages, join_pages) = if requested.is_none() {
            let features = self.feature_rule_page(0, i64::MAX).await?;
            let joins = self.join_rule_page(0, i64::MAX).await?;
            let feature_pages = features.len().div_ceil(PAGE_SIZE) as i64;
            let join_pages = joins.len().div_ceil(PAGE_SIZE) as i64;
            (features, joins, feature_pages, join_pages)
        } else {
            let feature_pages = (self.feature_rule_count().await? + PAGE_SIZE as i64 - 1) / PAGE_SIZE as i64;
            let join_pages = (self.join_rule_count().await? + PAGE_SIZE as i64 - 1) / PAGE_SIZE as i64;
            (Vec::new(), Vec::new(), feature_pages, join_pages)
        };
        let join_start = phrase_pages + feature_pages;
        let pages = (join_start + join_pages).max(1);
        let requested = requested.map(|page| page.min(pages - 1));
        if let Some(page) = requested {
            if page >= join_start && join_pages > 0 {
                joins = self
                    .join_rule_page((page - join_start) * PAGE_SIZE as i64, PAGE_SIZE as i64)
                    .await?;
            } else if page >= phrase_pages && page < join_start {
                features = self
                    .feature_rule_page((page - phrase_pages) * PAGE_SIZE as i64, PAGE_SIZE as i64)
                    .await?;
            }
        }
        let mut features = features.into_iter();
        let mut joins = joins.into_iter();
        let mut ids = ids.into_iter();
        let mut result = Vec::new();
        for page in requested.unwrap_or(0)..=requested.unwrap_or(pages - 1) {
            let mut part = RulePage {
                paused,
                page,
                pages,
                rules: vec![],
                features: vec![],
                joins: vec![],
            };
            if page < phrase_pages {
                part.rules = self
                    .learner_phrase_rules(ids.by_ref().take(PAGE_SIZE).collect())
                    .await?;
            } else if page < join_start {
                part.features = features.by_ref().take(PAGE_SIZE).collect();
            } else {
                part.joins = joins.by_ref().take(PAGE_SIZE).collect();
            }
            result.push(part);
        }
        Ok(result)
    }

    async fn learner_phrase_rules(&self, ids: Vec<i64>) -> Result<Vec<Rule>, DbError> {
        let mut rules = self
            .call(move |conn| {
                let mut stmt = conn.prepare("SELECT pattern,state,shadow_blocked FROM learner_rules WHERE id=?")?;
                ids.into_iter()
                    .map(|id| {
                        stmt.query_row([id], |row| {
                            Ok(Rule {
                                id,
                                pattern: from_pattern(row, 0)?,
                                state: row.get(1)?,
                                shadow_blocked: row.get(2)?,
                                hits: 0,
                                active_hits: 0,
                                cards: 0,
                                confirmed: 0,
                                cleared: 0,
                                not_ad: 0,
                            })
                        })
                    })
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .await?;
        for rule in &mut rules {
            let id = rule.id;
            let mut after = 0;
            loop {
                let (count, active, confirmed, cleared, not_ad, last) = self
                    .call(move |conn| {
                        conn.query_row(
                            "SELECT count(*),count(*) FILTER(WHERE active=1),count(*) FILTER(WHERE outcome=1),
                                count(*) FILTER(WHERE outcome=-1),count(*) FILTER(WHERE outcome=-2),max(rowid)
                         FROM (SELECT rowid,outcome,active FROM learner_hits WHERE rule_version=? AND rowid>?
                               ORDER BY rowid LIMIT ?)",
                            [id, after, RULE_BATCH],
                            |row| {
                                Ok((
                                    row.get::<_, i64>(0)?,
                                    row.get::<_, i64>(1)?,
                                    row.get::<_, i64>(2)?,
                                    row.get::<_, i64>(3)?,
                                    row.get::<_, i64>(4)?,
                                    row.get::<_, Option<i64>>(5)?,
                                ))
                            },
                        )
                    })
                    .await?;
                rule.hits += count - active;
                rule.active_hits += active;
                rule.confirmed += confirmed;
                rule.cleared += cleared;
                rule.not_ad += not_ad;
                if count < RULE_BATCH {
                    break;
                }
                after = last.expect("a full hit batch has a final row");
            }
            rule.cards = self
                .call(move |conn| {
                    conn.query_row(
                "SELECT count(DISTINCT h.review_id) FROM learner_hits h JOIN learner_reviews r ON r.id=h.review_id
                 WHERE h.rule_version=? AND r.sent_at IS NOT NULL",
                [id], |row| row.get(0),
            )
                })
                .await?;
        }
        Ok(rules)
    }

    pub(crate) async fn learner_controls(&self, disable: Option<i64>, pause: Option<bool>) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(id) = disable.filter(|id| *id < 0) {
                tx.execute(
                    "UPDATE learner_feature_rules SET state='disabled' WHERE id=? AND state IN ('shadow','suspended')",
                    [-id],
                )?;
            }
            if let Some(id) = disable.filter(|id| *id > 0)
                && tx.execute(
                    "UPDATE learner_rules SET state='disabled' WHERE id=? AND state IN ('shadow','active','suspended')",
                    [id],
                )? > 0
            {
                bump_generation(&tx)?;
            }
            if let Some(paused) = pause {
                tx.execute(
                    "UPDATE learner_state SET paused=?1,generation=generation+1 WHERE id=1 AND paused<>?1",
                    [paused],
                )?;
            }
            tx.commit()
        })
        .await
    }

    pub(crate) async fn learner_recover(&self) -> Result<(), DbError> {
        self.call(|conn| {
            conn.execute("UPDATE learner_runs SET state='failed' WHERE state='running'", [])?;
            Ok(())
        })
        .await
    }

    async fn learner_rule_lifecycle(&self, now: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let expired = tx.execute(
                "UPDATE learner_rules SET state='expired' WHERE state='active'
                   AND max(coalesce(active_at,shadow_until,created_at),coalesce(last_confirmed_at,created_at))<=?",
                [now.saturating_sub(RETENTION)],
            )?;
            if expired > 0 {
                tx.execute(
                    "UPDATE learner_state SET generation=generation+? WHERE id=1",
                    [expired as i64],
                )?;
            }
            tx.commit()
        })
        .await?;
        let mut after = 0;
        let mut examples = None;
        loop {
            let due: Vec<(i64, Pattern)> = self
                .call(move |conn| {
                    let mut stmt = conn.prepare(
                        "SELECT id,pattern FROM learner_rules
                     WHERE id>? AND state='shadow' AND shadow_blocked=0 AND shadow_until<=?
                     ORDER BY id LIMIT ?",
                    )?;
                    stmt.query_map(params![after, now, RULE_BATCH], |row| {
                        Ok((row.get(0)?, from_pattern(row, 1)?))
                    })?
                    .collect()
                })
                .await?;
            let Some((last, _)) = due.last() else { return Ok(()) };
            if examples.is_none() {
                let (generation, rows) = self.learner_examples(now.saturating_sub(RETENTION)).await?;
                examples = Some((
                    generation,
                    Arc::new(rows.into_iter().filter(|row| !row.positive).collect::<Vec<_>>()),
                ));
            }
            let (generation, negatives) = examples.as_ref().expect("examples loaded");
            let generation = *generation;
            let negatives = negatives.clone();
            let last = *last;
            let decisions = tokio::task::spawn_blocking(move || {
                due.into_iter()
                    .map(|(id, pattern)| (id, crate::learner::recheck(pattern, &negatives)))
                    .collect::<Vec<_>>()
            })
            .await?;
            let applied = self.call(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let current: i64 = tx.query_row("SELECT example_generation FROM learner_state WHERE id=1",
                    [], |row| row.get(0))?;
                if current != generation {
                    return Ok(false);
                }
                for (id, passes) in decisions {
                    let (negative, trusted): (bool, i64) = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM learner_hits WHERE rule_version=r.id AND outcome<0),
                         (SELECT count(*) FROM learner_hits WHERE rule_version=r.id AND trusted=1 AND outcome=0
                          AND created_at>=r.created_at AND created_at<r.shadow_until)
                         FROM learner_rules r WHERE r.id=?",
                        [id], |row| Ok((row.get(0)?,row.get(1)?)),
                    )?;
                    let (state, blocked) = if !passes || negative {
                        ("suspended", false)
                    } else if trusted >= 3 {
                        ("shadow", true)
                    } else {
                        ("active", false)
                    };
                    if tx.execute(
                        "UPDATE learner_rules SET state=?2,shadow_blocked=?3,active_at=?4 WHERE id=?1 AND state='shadow'",
                        params![id,state,blocked,(state=="active").then_some(now)],
                    )? > 0 {
                        bump_generation(&tx)?;
                    }
                }
                tx.commit()?;
                Ok(true)
            }).await?;
            if applied {
                after = last;
            } else {
                // Changes to examples during re-validation defer this batch to the next sweep.
                return Ok(());
            }
        }
    }

    pub(super) async fn learner_prune(&self, now: i64) -> Result<(), DbError> {
        if self.prune_member_features(now).await.is_err() {
            tracing::warn!(code = "db", "could not prune learner member features");
        }
        let cutoff = now.saturating_sub(RETENTION);
        if let Err(error) = self.prune_feature_hits(cutoff).await {
            tracing::warn!(%error, "could not prune learner feature hits");
        }
        if let Err(error) = self.call(move |conn| super::join_rules::prune(conn, now)).await {
            tracing::warn!(%error, "could not prune join rule hits");
        }
        if let Err(error) = self.call(move |conn| reviews::prune(conn, now)).await {
            tracing::warn!(%error, "could not expire learner reviews");
        }
        if let Err(error) = self.learner_rule_lifecycle(now).await {
            tracing::warn!(%error, "could not update learner rule lifecycle");
        }
        self.call(move |conn| fail_stale_runs(conn, now)).await?;
        for (sql, cutoff, limit, examples) in [
            (
                "DELETE FROM learner_examples WHERE id IN (
                    SELECT id FROM learner_examples WHERE label=1 AND created_at<? ORDER BY created_at,id LIMIT ?
                )",
                cutoff,
                EXAMPLE_BATCH,
                true,
            ),
            // Remove expired positives first. A negative still vetoes every surviving positive for its message.
            (
                "DELETE FROM learner_examples WHERE id IN (
                    SELECT n.id FROM learner_examples n WHERE n.label=-1 AND n.created_at<? AND NOT EXISTS (
                        SELECT 1 FROM learner_examples p WHERE p.chat_id=n.chat_id AND p.message_id=n.message_id
                          AND p.label=1
                    ) ORDER BY n.created_at,n.id LIMIT ?
                )",
                cutoff,
                EXAMPLE_BATCH,
                true,
            ),
            (
                "DELETE FROM learner_unbans WHERE (chat_id,user_id) IN (
                SELECT chat_id,user_id FROM learner_unbans WHERE updated_at<? ORDER BY updated_at LIMIT ?
            )",
                cutoff,
                EXAMPLE_BATCH,
                false,
            ),
            (
                "DELETE FROM learner_candidates WHERE id IN (
                SELECT id FROM learner_candidates WHERE created_at<? ORDER BY created_at,id LIMIT ?
            )",
                cutoff,
                RULE_BATCH,
                false,
            ),
            // A run creates at most eight candidates. Keep cascades bounded as well.
            (
                "DELETE FROM learner_runs WHERE id IN (
                SELECT id FROM learner_runs WHERE created_at<? ORDER BY created_at,id LIMIT ?
            )",
                cutoff,
                RULE_BATCH / 8,
                false,
            ),
            (
                "DELETE FROM learner_hits WHERE rowid IN (
                SELECT rowid FROM learner_hits WHERE created_at<? ORDER BY created_at,rowid LIMIT ?
            )",
                cutoff,
                RULE_BATCH,
                false,
            ),
            (
                "DELETE FROM learner_usage WHERE day IN (
                SELECT day FROM learner_usage WHERE day<? ORDER BY day LIMIT ?
            )",
                cutoff.div_euclid(DAY),
                RULE_BATCH,
                false,
            ),
        ] {
            loop {
                let changed = self
                    .call(move |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        let changed = tx.execute(sql, [cutoff, limit])?;
                        if examples && changed != 0 {
                            tx.execute(
                                "UPDATE learner_state SET example_generation=example_generation+1 WHERE id=1",
                                [],
                            )?;
                        }
                        tx.commit()?;
                        Ok(changed)
                    })
                    .await?;
                if changed < limit as usize {
                    break;
                }
            }
        }
        Ok(())
    }
}

fn candidate_table(id: i64) -> &'static str {
    if id < 0 {
        "learner_feature_candidates"
    } else {
        "learner_candidates"
    }
}

fn candidates(conn: &Connection, run: i64) -> rusqlite::Result<Vec<Candidate>> {
    let mut stmt = conn.prepare(
        "SELECT id,pattern,selected,state
         FROM learner_candidates WHERE run_id=? ORDER BY id LIMIT ?",
    )?;
    let mut entries = stmt
        .query_map([run, RULE_BATCH], |row| {
            Ok(Candidate {
                id: row.get(0)?,
                pattern: Some(from_pattern(row, 1)?),
                selected: row.get(2)?,
                state: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut stmt =
        conn.prepare("SELECT -id,selected,state FROM learner_feature_candidates WHERE run_id=? ORDER BY id")?;
    for entry in stmt.query_map([run], |row| {
        Ok(Candidate {
            id: row.get(0)?,
            pattern: None,
            selected: row.get(1)?,
            state: row.get(2)?,
        })
    })? {
        entries.push(entry?);
    }
    Ok(entries)
}

fn fail_stale_runs(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE learner_runs SET state='failed' WHERE state='running' AND created_at<=?",
        [now.saturating_sub(STALE_RUN)],
    )?;
    Ok(())
}

fn advance_watermark(conn: &Connection, watermark: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE learner_state SET last_positive_id=MAX(last_positive_id,?) WHERE id=1",
        [watermark],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teaching_commands_are_never_provider_examples() {
        for norm in [
            "/black selected",
            "/teach selected",
            "  /blacklist@gate_bot selected",
            "/teachall@other_bot selected",
            "/TEACHSTATUS emoji 123",
        ] {
            assert!(example_text(norm).is_none());
            assert!(flagged_example(&serde_json::json!({"norm":norm}).to_string()).is_none());
        }
        for norm in ["/help selected", "how to use /teach", "/teacher notes"] {
            assert!(example_text(norm).is_some());
        }
    }

    #[tokio::test]
    async fn learner_upgrades_v9_and_earlier_v10_schemas_idempotently() {
        let directory = tempfile::tempdir_in("target").unwrap();
        for starting_version in [9, 10] {
            let path = directory.path().join(format!("learner-v{starting_version}.db"));
            let mut conn = Connection::open(&path).unwrap();
            super::super::migrate::apply(&mut conn).unwrap();
            for ddl in [
                V5,
                reviews::V6,
                reviews::CONFIRM_CLAIMS,
                super::super::learner_features::V7,
                super::super::feature_rules::V8,
            ] {
                conn.execute_batch(ddl).unwrap();
            }
            super::super::learner_features::migrate_v9(&conn).unwrap();
            if starting_version == 10 {
                super::super::learner_features::migrate_v10(&conn).unwrap();
            }
            conn.pragma_update(None, "user_version", starting_version).unwrap();
            conn.execute(
                "INSERT INTO learner_member_features(chat_id,user_id,episode,is_premium,profile_fetched_at,
                profile_fetch_kind,updated_at,expires_at) VALUES(-1001234567890,42,1,1,100,'first_post',100,200)",
                [],
            )
            .unwrap();
            drop(conn);

            for _ in 0..3 {
                let db = Db::open(&path).await.unwrap();
                db.call(|conn| {
                    assert_eq!(
                        conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
                        10
                    );
                    assert!(conn.query_row(
                        "SELECT join_name_emoji_hmac IS NULL AND join_status_rule IS NULL FROM learner_member_features",
                        [],
                        |row| row.get::<_, bool>(0),
                    )?);
                    assert_eq!(
                        conn.query_row(
                            "SELECT is_premium,profile_fetch_kind,join_profile_fetched_at,raid_profile_queued_at,
                            join_profile_claimed_at
                        FROM learner_member_features WHERE chat_id=-1001234567890 AND user_id=42",
                            [],
                            |row| {
                                Ok((
                                    row.get::<_, bool>(0)?,
                                    row.get::<_, String>(1)?,
                                    row.get(2)?,
                                    row.get(3)?,
                                    row.get(4)?,
                                ))
                            },
                        )?,
                        (true, "first_post".to_owned(), None::<i64>, None::<i64>, None::<i64>)
                    );
                    Ok(())
                })
                .await
                .unwrap();
                db.close().await.unwrap();
            }
        }
    }

    #[test]
    fn learner_v10_keeps_v8_rows_and_preserves_legacy_profile_cooldown() {
        let mut conn = Connection::open_in_memory().unwrap();
        super::super::migrate::apply(&mut conn).unwrap();
        conn.execute_batch(V5).unwrap();
        conn.execute_batch(reviews::V6).unwrap();
        conn.execute_batch(super::super::learner_features::V7).unwrap();
        conn.execute_batch(super::super::feature_rules::V8).unwrap();
        conn.execute_batch("PRAGMA user_version=8;
            INSERT INTO learner_member_features(chat_id,user_id,episode,verified,profile_claimed_at,profile_fetched_at,updated_at,expires_at)
                VALUES(-41,42,1,1,unixepoch()-10,unixepoch()-8,unixepoch()-20,unixepoch()+10);
            INSERT INTO learner_runs(id,chat_id,created_at,state) VALUES(1,-41,unixepoch(),'complete');
            INSERT INTO learner_feature_candidates(run_id,predicates,selected) VALUES(1,'premium+bio_destination',1);").unwrap();
        migrate(&mut conn).unwrap();
        migrate(&mut conn).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            10
        );
        assert_eq!(
            conn.query_row(
                "SELECT id,run_id,predicates,state,selected FROM learner_feature_candidates WHERE run_id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap(),
            (
                1_i64,
                1_i64,
                String::from("premium+bio_destination"),
                String::from("pending"),
                true
            )
        );
        assert_eq!(
            conn.query_row(
                "SELECT direct_gate_at,join_profile_fetched_at,join_bio_flags,is_new_account
                 FROM learner_member_features WHERE chat_id=-41",
                [],
                |r| Ok((r.get::<_, Option<i64>>(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap(),
            (None, None::<i64>, None::<i64>, None::<bool>)
        );
        assert_eq!(
            conn.query_row(
                "SELECT verified,profile_fetch_kind,profile_claimed_at FROM learner_member_features WHERE chat_id=-41",
                [],
                |r| Ok((
                    r.get::<_, bool>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?
                ))
            )
            .unwrap(),
            (
                true,
                None,
                conn.query_row(
                    "SELECT attempted_at FROM learner_profile_lookups WHERE kind='legacy'",
                    [],
                    |r| r.get(0)
                )
                .unwrap()
            )
        );
        // The v8 learner creates these objects idempotently and writes named columns.
        conn.execute_batch(super::super::learner_features::V7).unwrap();
        conn.execute_batch(super::super::feature_rules::V8).unwrap();
        conn.execute(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,updated_at,expires_at) VALUES(-41,42,2,1,2)",
            [],
        )
        .unwrap();
    }

    #[tokio::test]
    async fn learner_v6_migrates_batch_a_rules_and_hits_in_place() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = dir.path().join("batch-a.db");
        let mut conn = Connection::open(&path).unwrap();
        super::super::migrate::apply(&mut conn).unwrap();
        conn.execute_batch(V5).unwrap();
        conn.execute_batch(
            "INSERT INTO learner_state(id,examples_adopted,generation) VALUES(1,1,9);
             INSERT INTO learner_rules(id,pattern,category,state,created_at,shadow_until)
               VALUES(4,'{\"kind\":\"term\",\"term\":\"sample\"}','sell','shadow',10,259210);
             INSERT INTO learner_hits(rule_version,chat_id,message_id,revision,revision_date,revision_digest,created_at)
               VALUES(4,-1,22,1,11,'digest',11);
             PRAGMA user_version=5;",
        )
        .unwrap();
        drop(conn);
        let db = Db::open(&path).await.unwrap();
        let rule = db.learner_rule_page(0).await.unwrap().rules.pop().unwrap();
        assert_eq!((rule.id, rule.hits, rule.active_hits, rule.cards), (4, 1, 0, 0));
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            10
        );
        assert_eq!(
            conn.query_row("SELECT generation FROM learner_state", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            9
        );
    }

    #[tokio::test]
    async fn learner_adoption_failure_is_nonfatal_and_next_open_retries() {
        let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = directory.path().join("adopt.db");
        Db::open(&path).await.unwrap().close().await.unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "UPDATE learner_state SET examples_adopted=0;
             CREATE TRIGGER fail_learner_adoption BEFORE UPDATE OF examples_adopted ON learner_state
             WHEN NEW.examples_adopted=1 BEGIN SELECT RAISE(ABORT,'injected adoption failure'); END;",
        )
        .unwrap();

        let db = Db::open(&path).await.unwrap();
        assert!(db.learner_adopt_examples().await.is_err());
        db.close().await.unwrap();
        let adopted = || {
            conn.query_row("SELECT examples_adopted FROM learner_state", [], |row| {
                row.get::<_, bool>(0)
            })
            .unwrap()
        };
        assert!(!adopted());

        conn.execute("DROP TRIGGER fail_learner_adoption", []).unwrap();
        Db::open(&path).await.unwrap().close().await.unwrap();
        assert!(adopted());
    }

    #[tokio::test]
    async fn learner_prune_failure_leaves_core_prune_committed_and_successful() {
        let db = Db::open(":memory:").await.unwrap();
        let now = 3 * DAY;
        db.call(|conn| {
            conn.execute_batch(
                "INSERT INTO messages VALUES(-1,1,2,0);
                 INSERT INTO learner_runs(chat_id,created_at,state) VALUES(-1,0,'running');
                 CREATE TEMP TABLE core_prune_deletes(message_id);
                 CREATE TEMP TRIGGER record_core_prune AFTER DELETE ON messages BEGIN
                    INSERT INTO core_prune_deletes VALUES(OLD.message_id);
                    INSERT INTO messages VALUES(-1,OLD.message_id+1,2,0);
                 END;
                 CREATE TEMP TRIGGER fail_learner_prune BEFORE UPDATE ON learner_runs
                 BEGIN SELECT RAISE(ABORT,'injected prune failure'); END;",
            )
        })
        .await
        .unwrap();
        assert!(db.learner_prune(now).await.is_err());
        db.prune(now).await.unwrap();
        db.call(|conn| {
            assert_eq!(
                conn.query_row("SELECT count(*) FROM core_prune_deletes", [], |r| r.get::<_, i64>(0))?,
                1
            );
            assert_eq!(
                conn.query_row("SELECT message_id FROM messages", [], |r| r.get::<_, i64>(0))?,
                2
            );
            assert_eq!(
                conn.query_row("SELECT state FROM learner_runs", [], |r| r.get::<_, String>(0))?,
                "running"
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn learner_example_queries_cap_each_page_at_two_hundred_newest_rows() {
        let db = Db::open(":memory:").await.unwrap();
        db.record_ban(-1, 1, "fixture", None, 9, None).await.unwrap();
        db.call(|conn| {
            conn.execute(
                "WITH RECURSIVE seed(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM seed WHERE id<403)
                 INSERT INTO learner_examples(chat_id,user_id,message_id,source,label,created_at,text)
                 SELECT -1,1,id,'admin_kick',1,CASE WHEN id=1 THEN 9 ELSE 10 END,'sample' FROM seed",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let first = db.learner_example_batch(10, (i64::MAX, i64::MAX)).await.unwrap();
        assert_eq!(first.len(), 200);
        assert_eq!(first[0].1.id, 403);
        assert_eq!(first.last().unwrap().1.id, 204);
        let (_, examples) = db.learner_examples(10).await.unwrap();
        assert!(examples.iter().map(|example| example.id).eq((2..=403).rev()));
    }
}
