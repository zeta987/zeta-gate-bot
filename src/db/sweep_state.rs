use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use super::{Db, DbError};

pub(crate) const MAX_SWEEP_CANDIDATES: usize = 12;
const SWEEP_NAME_CHARS: usize = 64;
pub(crate) const SWEEP_TTL: i64 = 15 * 60;
const SWEEP_RETENTION: i64 = 30 * 86400;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS member_sweep_generations (
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    generation INTEGER NOT NULL DEFAULT 0 CHECK (typeof(generation)='integer' AND generation>=0),
    PRIMARY KEY (chat_id, user_id),
    FOREIGN KEY (chat_id, user_id) REFERENCES members(chat_id, user_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS member_sweeps (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    source_chat_id INTEGER NOT NULL,
    actor_id INTEGER NOT NULL,
    card_chat_id INTEGER NOT NULL,
    card_message_id INTEGER,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    version INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'kick', 'ban', 'skipped')),
    UNIQUE (card_chat_id, card_message_id)
);
CREATE INDEX IF NOT EXISTS ix_member_sweeps_expiry ON member_sweeps(expires_at);

CREATE TABLE IF NOT EXISTS member_sweep_entries (
    sweep_id INTEGER NOT NULL REFERENCES member_sweeps(id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position BETWEEN 0 AND 11),
    user_id INTEGER NOT NULL,
    name TEXT NOT NULL CHECK (length(name) <= 64),
    username TEXT,
    joined_at INTEGER,
    generation INTEGER NOT NULL,
    score INTEGER NOT NULL CHECK (score BETWEEN 0 AND 255),
    reasons INTEGER NOT NULL CHECK (reasons BETWEEN 0 AND 255),
    avatar_weight INTEGER,
    avatar_hint TEXT,
    kicked_at INTEGER,
    selected INTEGER NOT NULL DEFAULT 0 CHECK (selected IN (0, 1)),
    attempted INTEGER NOT NULL DEFAULT 0 CHECK (attempted IN (0, 1)),
    action TEXT CHECK (action IN ('kick','ban')),
    result TEXT CHECK (result IN ('succeeded', 'succeeded_without_record', 'skipped', 'failed', 'uncertain')),
    PRIMARY KEY (sweep_id, position),
    UNIQUE (sweep_id, user_id)
);
CREATE INDEX IF NOT EXISTS ix_member_sweep_entries_user ON member_sweep_entries(user_id, sweep_id);

CREATE TABLE IF NOT EXISTS member_sweep_nominations (
    sweep_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    tier TEXT NOT NULL CHECK (tier IN ('A','B')),
    ordinal INTEGER NOT NULL CHECK (ordinal BETWEEN 1 AND 255),
    PRIMARY KEY (sweep_id, user_id),
    UNIQUE (sweep_id, ordinal),
    FOREIGN KEY (sweep_id,user_id) REFERENCES member_sweep_entries(sweep_id,user_id) ON DELETE CASCADE
) WITHOUT ROWID;

CREATE TRIGGER IF NOT EXISTS sweep_member_generation_change
AFTER UPDATE OF generation ON member_sweep_generations
WHEN NEW.generation IS NOT OLD.generation
BEGIN
    UPDATE member_sweeps SET version=version+1
    WHERE source_chat_id=OLD.chat_id AND state='open' AND id IN (
        SELECT sweep_id FROM member_sweep_entries
        WHERE user_id=OLD.user_id AND result IS NULL AND attempted=0
    );
    UPDATE member_sweep_entries
    SET result='skipped', selected=CASE WHEN EXISTS (
        SELECT 1 FROM member_sweeps WHERE id=member_sweep_entries.sweep_id AND state='open'
    ) THEN 0 ELSE selected END
    WHERE user_id=OLD.user_id AND result IS NULL AND attempted=0 AND EXISTS (
        SELECT 1 FROM member_sweeps WHERE id=member_sweep_entries.sweep_id AND source_chat_id=OLD.chat_id
          AND (state='open' OR (state IN ('kick','ban') AND member_sweep_entries.selected=1))
    );
END;
";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SweepCandidate {
    pub user_id: i64,
    pub name: String,
    /// Navigation only. An action always targets user_id and the captured membership generation.
    pub username: Option<String>,
    pub joined_at: Option<i64>,
    pub generation: i64,
    pub score: u8,
    pub reasons: u8,
    /// Snapshot for tie-breaking and display only. Never used for eligibility or selection.
    pub avatar_hint: Option<(i16, String)>,
    pub nomination: Option<(char, u8)>,
}

pub(crate) struct NewSweep {
    pub source_chat_id: i64,
    pub actor_id: i64,
    pub card_chat_id: i64,
    pub now: i64,
    pub candidates: Vec<SweepCandidate>,
    pub nomination_snapshot: Option<NominationSnapshot>,
}

// An absent member and a member observed without a join date are different states.
// These values live only for the duration of the maintenance call.
#[derive(PartialEq)]
struct MemberVersion {
    joined_at: Option<i64>,
    source: Option<String>,
    username: Option<String>,
    full_name: Option<String>,
    updated_at: i64,
    generation: Option<i64>,
}

#[derive(PartialEq)]
pub(crate) struct NominationSnapshot {
    chat: i64,
    members: Vec<(i64, Option<MemberVersion>)>,
}

fn nomination_snapshot(
    conn: &Connection,
    chat: i64,
    users: impl Iterator<Item = i64>,
) -> rusqlite::Result<NominationSnapshot> {
    let mut statement = conn.prepare_cached(
        "SELECT m.joined_at,m.source,m.username,m.full_name,m.updated_at,g.generation
         FROM members m LEFT JOIN member_sweep_generations g USING(chat_id,user_id)
         WHERE m.chat_id=? AND m.user_id=?",
    )?;
    let mut members = Vec::new();
    for user in users {
        let member = statement
            .query_row([chat, user], |row| {
                Ok(MemberVersion {
                    joined_at: row.get(0)?,
                    source: row.get(1)?,
                    username: row.get(2)?,
                    full_name: row.get(3)?,
                    updated_at: row.get(4)?,
                    generation: row.get(5)?,
                })
            })
            .optional()?;
        members.push((user, member));
    }
    Ok(NominationSnapshot { chat, members })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SweepAction {
    Kick,
    Ban,
}

impl SweepAction {
    fn key(self) -> &'static str {
        match self {
            Self::Kick => "kick",
            Self::Ban => "ban",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SweepState {
    Open,
    Claimed(SweepAction),
    Skipped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SweepTargetResult {
    Succeeded,
    SucceededWithoutRecord,
    Skipped,
    Failed,
    Uncertain,
}

impl SweepTargetResult {
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::SucceededWithoutRecord => "succeeded_without_record",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
            Self::Uncertain => "uncertain",
        }
    }

    fn parse(key: &str) -> rusqlite::Result<Self> {
        match key {
            "succeeded" => Ok(Self::Succeeded),
            "succeeded_without_record" => Ok(Self::SucceededWithoutRecord),
            "skipped" => Ok(Self::Skipped),
            "failed" => Ok(Self::Failed),
            "uncertain" => Ok(Self::Uncertain),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SweepEntry {
    pub candidate: SweepCandidate,
    pub selected: bool,
    pub attempted: bool,
    pub action: Option<SweepAction>,
    pub result: Option<SweepTargetResult>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SweepBatch {
    pub id: i64,
    pub source_chat_id: i64,
    pub actor_id: i64,
    pub card_chat_id: i64,
    pub card_message_id: Option<i64>,
    pub created_at: i64,
    pub expires_at: i64,
    pub version: i64,
    pub state: SweepState,
    pub entries: Vec<SweepEntry>,
}

impl SweepBatch {
    pub(crate) fn nominated(&self) -> bool {
        self.entries.iter().any(|entry| entry.candidate.nomination.is_some())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SweepCallback {
    pub id: i64,
    pub actor_id: i64,
    pub card_chat_id: i64,
    pub card_message_id: i64,
    pub version: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SweepSelection {
    Set { index: usize, selected: bool },
    All,
}

enum SweepDecision {
    Select(SweepSelection),
    Claim(SweepAction),
    Skip,
}

pub(super) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA)?;
    if !super::migrate::has_column(conn, "member_sweep_entries", "username")? {
        conn.execute_batch("ALTER TABLE member_sweep_entries ADD COLUMN username TEXT;")?;
    }
    if !super::migrate::has_column(conn, "member_sweep_entries", "action")? {
        conn.execute_batch(
            "ALTER TABLE member_sweep_entries ADD COLUMN action TEXT CHECK (action IN ('kick','ban'));",
        )?;
    }
    if !super::migrate::has_column(conn, "member_sweep_entries", "avatar_weight")? {
        conn.execute_batch("ALTER TABLE member_sweep_entries ADD COLUMN avatar_weight INTEGER;")?;
    }
    if !super::migrate::has_column(conn, "member_sweep_entries", "avatar_hint")? {
        conn.execute_batch("ALTER TABLE member_sweep_entries ADD COLUMN avatar_hint TEXT;")?;
    }
    if !super::migrate::has_column(conn, "member_sweep_entries", "kicked_at")? {
        conn.execute_batch("ALTER TABLE member_sweep_entries ADD COLUMN kicked_at INTEGER;")?;
    }
    Ok(())
}

pub(super) fn prune(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE member_sweep_entries SET username=NULL WHERE username IS NOT NULL
         AND sweep_id IN (SELECT id FROM member_sweeps WHERE created_at<=? OR expires_at<=?)",
        [now.saturating_sub(SWEEP_TTL), now],
    )?;
    conn.execute(
        "DELETE FROM member_sweeps WHERE (card_message_id IS NULL AND expires_at<=?) OR expires_at<=?",
        [now, now.saturating_sub(SWEEP_RETENTION)],
    )?;
    Ok(())
}

/// Advance an observed member's generation in the caller's transaction.
pub(super) fn advance_member_generation(conn: &Connection, chat_id: i64, user_id: i64) -> rusqlite::Result<()> {
    // Seed at zero so the first change runs the same invalidation trigger as later changes.
    conn.execute(
        "INSERT INTO member_sweep_generations (chat_id,user_id)
         SELECT chat_id,user_id FROM members WHERE chat_id=? AND user_id=?
         ON CONFLICT(chat_id,user_id) DO NOTHING",
        params![chat_id, user_id],
    )?;
    conn.execute(
        "UPDATE member_sweep_generations SET generation=generation+1 WHERE chat_id=? AND user_id=?",
        params![chat_id, user_id],
    )?;
    // The generation trigger already retired this entry and advanced the version.
    // No result writer may remain to close the card when its last pending user leaves.
    conn.execute(
        "UPDATE member_sweeps SET state='skipped',expires_at=max(created_at,unixepoch())
         WHERE state='open' AND source_chat_id=?1 AND expires_at>unixepoch()
           AND id IN (SELECT sweep_id FROM member_sweep_entries WHERE user_id=?2 AND attempted=0 AND result='skipped')
           AND NOT EXISTS (SELECT 1 FROM member_sweep_entries
                           WHERE sweep_id=member_sweeps.id AND attempted=0 AND result IS NULL)",
        [chat_id, user_id],
    )?;
    Ok(())
}

pub(super) fn batch_from_row(row: &Row<'_>) -> rusqlite::Result<SweepBatch> {
    let state = match row.get_ref("state")?.as_str()? {
        "open" => SweepState::Open,
        "kick" => SweepState::Claimed(SweepAction::Kick),
        "ban" => SweepState::Claimed(SweepAction::Ban),
        "skipped" => SweepState::Skipped,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(SweepBatch {
        id: row.get("id")?,
        source_chat_id: row.get("source_chat_id")?,
        actor_id: row.get("actor_id")?,
        card_chat_id: row.get("card_chat_id")?,
        card_message_id: row.get("card_message_id")?,
        created_at: row.get("created_at")?,
        expires_at: row.get("expires_at")?,
        version: row.get("version")?,
        state,
        entries: Vec::new(),
    })
}

pub(super) fn load_entries(conn: &Connection, id: i64) -> rusqlite::Result<Vec<SweepEntry>> {
    conn.prepare(
        "SELECT user_id,name,joined_at,generation,score,reasons,selected,attempted,result,tier,ordinal,username,action,
                avatar_weight,avatar_hint
         FROM member_sweep_entries LEFT JOIN member_sweep_nominations USING(sweep_id,user_id)
         WHERE sweep_id=? ORDER BY position",
    )?
    .query_map([id], |row| {
        let result: Option<String> = row.get(8)?;
        Ok(SweepEntry {
            candidate: SweepCandidate {
                user_id: row.get(0)?,
                name: row.get(1)?,
                username: row.get(11)?,
                joined_at: row.get(2)?,
                generation: row.get(3)?,
                score: row.get(4)?,
                reasons: row.get(5)?,
                avatar_hint: row.get::<_, Option<i16>>(13)?.zip(row.get(14)?),
                nomination: match row.get::<_, Option<String>>(9)?.as_deref() {
                    Some("A") => Some(('A', row.get(10)?)),
                    Some("B") => Some(('B', row.get(10)?)),
                    None => None,
                    _ => return Err(rusqlite::Error::InvalidQuery),
                },
            },
            selected: row.get(6)?,
            attempted: row.get(7)?,
            action: match row.get::<_, Option<String>>(12)?.as_deref() {
                Some("kick") => Some(SweepAction::Kick),
                Some("ban") => Some(SweepAction::Ban),
                None => None,
                _ => return Err(rusqlite::Error::InvalidQuery),
            },
            result: result.as_deref().map(SweepTargetResult::parse).transpose()?,
        })
    })?
    .collect()
}

fn bound_batch(conn: &Connection, callback: SweepCallback, now: i64) -> rusqlite::Result<Option<SweepBatch>> {
    conn.query_row(
        "SELECT * FROM member_sweeps
         WHERE id=?1 AND actor_id=?2 AND card_chat_id=?3 AND card_message_id=?4
           AND state='open' AND created_at<=?5 AND expires_at>?5",
        params![
            callback.id,
            callback.actor_id,
            callback.card_chat_id,
            callback.card_message_id,
            now
        ],
        batch_from_row,
    )
    .optional()
}

pub(super) fn target_generation_is_current(conn: &Connection, id: i64, user_id: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM member_sweep_entries e
            JOIN member_sweeps b ON b.id=e.sweep_id
            JOIN members m ON m.chat_id=b.source_chat_id AND m.user_id=e.user_id
            LEFT JOIN member_sweep_generations g ON g.chat_id=m.chat_id AND g.user_id=m.user_id
            WHERE e.sweep_id=? AND e.user_id=? AND m.source IS NOT 'left'
              AND m.joined_at IS e.joined_at AND COALESCE(g.generation,0)=e.generation
        )",
        params![id, user_id],
        |row| row.get(0),
    )
}

impl Db {
    pub(crate) async fn nomination_snapshot(
        &self,
        chat: i64,
        targets: &[(u8, i64)],
    ) -> Result<NominationSnapshot, DbError> {
        let targets = targets.to_vec();
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let snapshot = nomination_snapshot(&tx, chat, targets.into_iter().map(|(_, user)| user))?;
            tx.commit()?;
            Ok(snapshot)
        })
        .await
    }

    pub(crate) async fn create_sweep(&self, new: NewSweep) -> Result<SweepBatch, DbError> {
        self.call(move |conn| {
            if new.candidates.len() > MAX_SWEEP_CANDIDATES {
                return Err(rusqlite::Error::InvalidQuery);
            }
            // Take SQLite's writer reservation before comparing with the pre-Telegram
            // snapshot. The poller cannot advance an episode between this check and commit.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if new.candidates.iter().any(|c| c.nomination.is_some()) {
                let current = nomination_snapshot(&tx, new.source_chat_id, new.candidates.iter().map(|c| c.user_id))?;
                if new.nomination_snapshot.as_ref() != Some(&current) || new.candidates.iter().any(|c| c.nomination.is_none()) {
                    return Err(rusqlite::Error::InvalidQuery);
                }
            }
            let mut batch = tx.query_row(
                "INSERT INTO member_sweeps (source_chat_id,actor_id,card_chat_id,created_at,expires_at)
                 VALUES (?,?,?,?,?) RETURNING *",
                params![
                    new.source_chat_id,
                    new.actor_id,
                    new.card_chat_id,
                    new.now,
                    new.now.saturating_add(SWEEP_TTL)
                ],
                batch_from_row,
            )?;
            for mut candidate in new.candidates {
                candidate.name = candidate.name.chars().take(SWEEP_NAME_CHARS).collect();
                if candidate.nomination.is_some() {
                    // Record only the verified observation. Never infer a join date, revive
                    // a departure, replace an existing member or update the username index.
                    tx.execute(
                        "INSERT INTO members(chat_id,user_id,joined_at,source,updated_at)
                         VALUES(?,?,NULL,'seen',?) ON CONFLICT(chat_id,user_id) DO NOTHING",
                        params![new.source_chat_id, candidate.user_id, new.now],
                    )?;
                    let Some((joined_at, generation)) = super::sweep_scoring::nominated_member(
                        &tx, new.source_chat_id, candidate.user_id, new.now,
                    )? else {
                        return Err(rusqlite::Error::InvalidQuery);
                    };
                    candidate.joined_at = joined_at;
                    candidate.generation = generation;
                    // Never reopen a recorded decision for this membership episode. A
                    // later generation must not be blocked by the prior card's lifetime.
                    let duplicate: bool = tx.query_row(
                        "SELECT EXISTS (SELECT 1 FROM member_sweep_entries e JOIN member_sweeps b ON b.id=e.sweep_id
                         WHERE b.source_chat_id=? AND e.user_id=? AND e.joined_at IS ? AND e.generation=?
                           AND ((b.state='open' AND b.expires_at>?) OR b.state='skipped'
                             OR (b.state IN ('kick','ban') AND e.selected=1)
                             OR e.attempted=1 OR e.result IS NOT NULL))",
                        params![new.source_chat_id, candidate.user_id, joined_at, generation, new.now], |r| r.get(0),
                    )?;
                    if duplicate {
                        return Err(rusqlite::Error::InvalidQuery);
                    }
                }
                let inserted = tx.execute(
                    "INSERT INTO member_sweep_entries (sweep_id,position,user_id,name,joined_at,generation,score,reasons,
                                                      username,avatar_weight,avatar_hint)
                     SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11 FROM members m
                     LEFT JOIN member_sweep_generations g ON g.chat_id=m.chat_id AND g.user_id=m.user_id
                     WHERE m.chat_id=?12 AND m.user_id=?3 AND m.source IS NOT 'left'
                       AND m.joined_at IS ?5 AND COALESCE(g.generation,0)=?6",
                    params![
                        batch.id,
                        batch.entries.len() as i64,
                        candidate.user_id,
                        candidate.name,
                        candidate.joined_at,
                        candidate.generation,
                        candidate.score,
                        candidate.reasons,
                        candidate.username,
                        candidate.avatar_hint.as_ref().map(|hint| hint.0),
                        candidate.avatar_hint.as_ref().map(|hint| hint.1.as_str()),
                        new.source_chat_id
                    ],
                )?;
                if let Some((tier, ordinal)) = candidate.nomination {
                    if inserted != 1 {
                        return Err(rusqlite::Error::InvalidQuery);
                    }
                    tx.execute(
                        "INSERT INTO member_sweep_nominations(sweep_id,user_id,tier,ordinal) VALUES(?,?,?,?)",
                        params![batch.id, candidate.user_id, tier.to_string(), ordinal],
                    )?;
                }
                if inserted == 1 {
                    batch.entries.push(SweepEntry {
                        candidate,
                        selected: false,
                        attempted: false,
                        action: None,
                        result: None,
                    });
                }
            }
            tx.commit()?;
            Ok(batch)
        })
        .await
    }

    pub(crate) async fn anchor_sweep(
        &self,
        id: i64,
        card_chat_id: i64,
        card_message_id: i64,
        now: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            let changed = conn.execute(
                "UPDATE member_sweeps SET card_message_id=?1,
                   expires_at=CASE WHEN card_message_id IS NULL THEN ?5 ELSE expires_at END
                 WHERE id=?2 AND card_chat_id=?3 AND created_at<=?4 AND expires_at>?4 AND state='open' AND ?1>0
                 AND (card_message_id IS NULL OR card_message_id=?1)",
                params![card_message_id, id, card_chat_id, now, i64::MAX],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    /// Only the live, originally bound card can authorize a reply action.
    pub(crate) async fn sweep_by_card(
        &self,
        admin: i64,
        message: i64,
        actor: i64,
        now: i64,
    ) -> Result<Option<SweepBatch>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let Some(mut batch) = tx
                .query_row(
                    "SELECT * FROM member_sweeps WHERE card_chat_id=?1 AND card_message_id=?2 AND actor_id=?3
                 AND state='open' AND created_at<=?4 AND expires_at>?4 AND ?2>0 AND ?3>0",
                    params![admin, message, actor, now],
                    batch_from_row,
                )
                .optional()?
            else {
                return Ok(None);
            };
            batch.entries = load_entries(&tx, batch.id)?;
            tx.commit()?;
            Ok(Some(batch))
        })
        .await
    }

    /// Return the current bound card view. Mutations independently require the exact version.
    pub(crate) async fn sweep_callback_batch(
        &self,
        callback: SweepCallback,
        now: i64,
    ) -> Result<Option<SweepBatch>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let Some(mut batch) = bound_batch(&tx, callback, now)? else {
                return Ok(None);
            };
            batch.entries = load_entries(&tx, batch.id)?;
            tx.commit()?;
            Ok(Some(batch))
        })
        .await
    }

    pub(crate) async fn sweep_status(
        &self,
        id: i64,
        actor: i64,
        card_chat: i64,
    ) -> Result<Option<SweepBatch>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let Some(mut batch) = tx.query_row(
                "SELECT * FROM member_sweeps WHERE id=? AND actor_id=? AND card_chat_id=? AND card_message_id IS NOT NULL",
                params![id, actor, card_chat],
                batch_from_row,
            ).optional()? else {
                return Ok(None);
            };
            batch.entries = load_entries(&tx, batch.id)?;
            tx.commit()?;
            Ok(Some(batch))
        }).await
    }

    pub(crate) async fn select_sweep(
        &self,
        callback: SweepCallback,
        selection: SweepSelection,
        now: i64,
    ) -> Result<Option<SweepBatch>, DbError> {
        self.apply_sweep_decision(callback, SweepDecision::Select(selection), now)
            .await
    }

    /// Only the winning caller receives the pre-claim selection. This is a work
    /// list, not a card snapshot. Reload the bound card before rendering it.
    pub(crate) async fn claim_sweep(
        &self,
        callback: SweepCallback,
        action: SweepAction,
        now: i64,
    ) -> Result<Option<SweepBatch>, DbError> {
        self.apply_sweep_decision(callback, SweepDecision::Claim(action), now)
            .await
    }

    pub(crate) async fn skip_sweep(&self, callback: SweepCallback, now: i64) -> Result<Option<SweepBatch>, DbError> {
        self.apply_sweep_decision(callback, SweepDecision::Skip, now).await
    }

    async fn apply_sweep_decision(
        &self,
        callback: SweepCallback,
        decision: SweepDecision,
        now: i64,
    ) -> Result<Option<SweepBatch>, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let Some(mut batch) = bound_batch(&tx, callback, now)?
                .filter(|batch| batch.version == callback.version && batch.state == SweepState::Open)
            else {
                return Ok(None);
            };
            batch.entries = load_entries(&tx, batch.id)?;
            let (state, changed) = match decision {
                SweepDecision::Select(SweepSelection::Set { index, selected }) => {
                    let Some(entry) = batch.entries.get_mut(index).filter(|entry| !entry.attempted && entry.result.is_none()) else {
                        return Ok(None);
                    };
                    let changed = entry.selected != selected;
                    if changed {
                        tx.execute(
                            "UPDATE member_sweep_entries SET selected=? WHERE sweep_id=? AND position=?",
                            params![selected, batch.id, index as i64],
                        )?;
                        entry.selected = selected;
                    }
                    ("open", changed)
                }
                SweepDecision::Select(SweepSelection::All) => {
                    let changed = tx.execute(
                        "UPDATE member_sweep_entries SET selected=1 WHERE sweep_id=? AND selected=0 AND attempted=0 AND result IS NULL",
                        [batch.id],
                    )? != 0;
                    for entry in &mut batch.entries {
                        entry.selected = !entry.attempted && entry.result.is_none();
                    }
                    ("open", changed)
                }
                SweepDecision::Claim(action) => {
                    let remaining = batch.entries.iter().any(|e| !e.selected && !e.attempted && e.result.is_none());
                    batch.entries.retain(|e| e.selected && !e.attempted && e.result.is_none());
                    if batch.entries.is_empty() || tx.execute(
                        "UPDATE member_sweep_entries SET attempted=1,selected=0,username=NULL,action=?
                         WHERE sweep_id=? AND selected=1 AND attempted=0 AND result IS NULL",
                        params![action.key(),batch.id],
                    )? != batch.entries.len() {
                        return Ok(None);
                    }
                    if remaining {
                        ("open", true)
                    } else {
                        batch.state = SweepState::Claimed(action);
                        (action.key(), true)
                    }
                }
                SweepDecision::Skip => {
                    tx.execute(
                        "UPDATE member_sweep_entries SET selected=0,result='skipped'
                         WHERE sweep_id=? AND attempted=0 AND result IS NULL",
                        [batch.id],
                    )?;
                    for entry in batch.entries.iter_mut().filter(|e| !e.attempted && e.result.is_none()) {
                        entry.selected = false;
                        entry.result = Some(SweepTargetResult::Skipped);
                    }
                    batch.state = SweepState::Skipped;
                    ("skipped", true)
                }
            };
            if changed {
                if batch.state != SweepState::Open {
                    // Closed cards age out 30 days after this committed decision.
                    batch.expires_at = now;
                }
                let updated = tx.execute(
                    "UPDATE member_sweeps SET state=?,expires_at=?,version=version+1 WHERE id=? AND version=? AND state='open'",
                    params![state, batch.expires_at, batch.id, callback.version],
                )?;
                if updated != 1 {
                    return Ok(None);
                }
                if batch.state != SweepState::Open {
                    tx.execute(
                        "UPDATE member_sweep_entries SET username=NULL WHERE sweep_id=? AND username IS NOT NULL",
                        [batch.id],
                    )?;
                    for entry in &mut batch.entries {
                        entry.candidate.username = None;
                    }
                }
                batch.version += 1;
            }
            tx.commit()?;
            Ok(Some(batch))
        })
        .await
    }

    /// Record a confirmed service-message transition even if the member snapshot is unchanged.
    pub(crate) async fn observe_sweep_member_transition(&self, chat_id: i64, user_id: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            advance_member_generation(&tx, chat_id, user_id)?;
            tx.commit()
        })
        .await
    }

    pub(crate) async fn sweep_target_generation_is_current(&self, id: i64, user_id: i64) -> Result<bool, DbError> {
        self.call(move |conn| target_generation_is_current(conn, id, user_id))
            .await
    }

    pub(crate) async fn nominated_member_eligible(&self, chat: i64, user: i64, now: i64) -> Result<bool, DbError> {
        self.call(move |conn| Ok(super::sweep_scoring::nominated_member(conn, chat, user, now)?.is_some()))
            .await
    }

    pub(crate) async fn sweep_button_reserved(&self, id: i64, user: i64, action: SweepAction) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM member_sweep_entries
                 WHERE sweep_id=? AND user_id=? AND attempted=1 AND selected=0 AND result IS NULL AND action=?)",
                params![id, user, action.key()],
                |row| row.get(0),
            )
        })
        .await
    }

    // Only the normal result writer can finalize the reservation. A timestamp alone
    // cannot prove a successful timed kick if the worker stops before that write.
    pub(crate) async fn record_sweep_kick_time(&self, id: i64, user: i64, at: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            Ok(conn.execute(
                "UPDATE member_sweep_entries SET kicked_at=?1
                 WHERE sweep_id=?2 AND user_id=?3 AND attempted=1 AND selected=0
                   AND result IS NULL AND action='kick' AND kicked_at IS NULL",
                [at, id, user],
            )? == 1)
        })
        .await
    }

    /// A button reservation starts with a NULL result. Central command reservations
    /// start as uncertain and can only be completed by their owning command.
    pub(crate) async fn record_sweep_result(
        &self,
        id: i64,
        user_id: i64,
        result: SweepTargetResult,
        action: SweepAction,
        now: i64,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if tx.execute(
                "UPDATE member_sweep_entries SET result=?1
                 WHERE sweep_id=?2 AND user_id=?3 AND selected=0 AND attempted=1 AND result IS NULL AND action=?4",
                params![result.key(), id, user_id, action.key()],
            )? != 1 {
                return Ok(false);
            }
            // A membership change can retire the last unclaimed member while a
            // button action is in flight. Never extend an earlier close or skip.
            if tx.execute(
                "UPDATE member_sweeps SET state=?2,expires_at=?3 WHERE id=?1 AND state='open'
                 AND NOT EXISTS(SELECT 1 FROM member_sweep_entries WHERE sweep_id=?1 AND attempted=0 AND result IS NULL)",
                params![id, action.key(), now],
            )? == 1 {
                tx.execute("UPDATE member_sweep_entries SET username=NULL WHERE sweep_id=?", [id])?;
            }
            tx.execute(
                "UPDATE member_sweeps SET version=version+1 WHERE id=?",
                [id],
            )?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROUP: i64 = -101;
    const CARD_CHAT: i64 = -102;
    const CARD_MESSAGE: i64 = 7;
    const ACTOR: i64 = 8;
    const NOW: i64 = 1_800_000_000;

    fn candidate(user_id: i64, generation: i64) -> SweepCandidate {
        SweepCandidate {
            user_id,
            name: format!("User {user_id}"),
            username: None,
            joined_at: Some(NOW),
            generation,
            score: 30,
            reasons: 1,
            avatar_hint: None,
            nomination: None,
        }
    }

    async fn create_with_candidates(db: &Db, candidates: Vec<SweepCandidate>) -> SweepBatch {
        db.create_sweep(NewSweep {
            source_chat_id: GROUP,
            actor_id: ACTOR,
            card_chat_id: CARD_CHAT,
            now: NOW,
            candidates,
            nomination_snapshot: None,
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn usernames_survive_selection_only_until_close_or_expiry() {
        for expire in [false, true] {
            let db = Db::open(":memory:").await.unwrap();
            db.record_join(GROUP, 1, NOW, "join", None, "Alice").await.unwrap();
            let mut person = candidate(1, 0);
            person.username = Some("example_user".into());
            let batch = create_with_candidates(&db, vec![person]).await;
            db.anchor_sweep(batch.id, CARD_CHAT, CARD_MESSAGE, NOW).await.unwrap();
            let selected = db
                .select_sweep(callback(&batch), SweepSelection::All, NOW)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(selected.entries[0].candidate.username.as_deref(), Some("example_user"));
            if expire {
                db.call(|conn| prune(conn, NOW + SWEEP_TTL)).await.unwrap();
            } else {
                let closed = db.skip_sweep(callback(&selected), NOW).await.unwrap().unwrap();
                assert!(closed.entries[0].candidate.username.is_none());
            }
            let status = db.sweep_status(batch.id, ACTOR, CARD_CHAT).await.unwrap().unwrap();
            assert!(status.entries[0].candidate.username.is_none());
            assert_eq!(status.entries[0].candidate.user_id, 1);
        }
    }

    #[test]
    fn older_sweep_cards_migrate_without_guessing_profile_names() {
        let conn = Connection::open_in_memory().unwrap();
        let legacy = SCHEMA
            .replace("    username TEXT,", "")
            .replace("    avatar_weight INTEGER,", "")
            .replace("    avatar_hint TEXT,", "")
            .replace("    kicked_at INTEGER,", "")
            .replace("    action TEXT CHECK (action IN ('kick','ban')),", "");
        conn.execute_batch(&legacy).unwrap();
        assert!(!super::super::migrate::has_column(&conn, "member_sweep_entries", "action").unwrap());
        conn.execute_batch(
            "INSERT INTO member_sweeps(id,source_chat_id,actor_id,card_chat_id,created_at,expires_at) VALUES(1,-101,8,-102,1,901);
             INSERT INTO member_sweep_entries(sweep_id,position,user_id,name,generation,score,reasons)
             VALUES(1,0,42,'@example_user',0,4,1);",
        ).unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        let old = load_entries(&conn, 1).unwrap();
        assert_eq!(old[0].candidate.name, "@example_user");
        assert!(old[0].candidate.username.is_none());
        assert!(old[0].candidate.avatar_hint.is_none());
        assert_eq!(old[0].action, None);
        assert!(
            conn.query_row("SELECT kicked_at IS NULL FROM member_sweep_entries", [], |row| row
                .get::<_, bool>(0))
                .unwrap()
        );
    }

    #[tokio::test]
    async fn nominations_reject_cross_connection_observation_and_same_second_rejoin() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sweep.db");
        let cli = Db::open(&path).await.unwrap();
        let poller = Db::open(&path).await.unwrap();
        let targets = [(1, 41), (2, 42)];
        let proposal = |snapshot| NewSweep {
            source_chat_id: GROUP,
            actor_id: ACTOR,
            card_chat_id: CARD_CHAT,
            now: NOW,
            candidates: targets
                .into_iter()
                .map(|(number, user_id)| SweepCandidate {
                    user_id,
                    name: "Alice".into(),
                    username: None,
                    joined_at: None,
                    generation: 0,
                    score: 0,
                    reasons: 0,
                    avatar_hint: None,
                    nomination: Some(('A', number)),
                })
                .collect(),
            nomination_snapshot: Some(snapshot),
        };

        // This new row has the same NULL date and effective generation zero as a missing row.
        let absent = cli.nomination_snapshot(GROUP, &targets).await.unwrap();
        poller.record_seen(GROUP, 42, None, "Alice", NOW).await.unwrap();
        assert!(cli.create_sweep(proposal(absent)).await.is_err());
        assert!(poller.get_member(GROUP, 41).await.unwrap().is_none());

        // All visible member fields are restored by a same-second rejoin. Only the generation changes.
        poller.record_join(GROUP, 42, NOW, "join", None, "Alice").await.unwrap();
        let before = cli.nomination_snapshot(GROUP, &targets).await.unwrap();
        let original = cli.get_member(GROUP, 42).await.unwrap();
        poller.record_leave(GROUP, 42).await.unwrap();
        poller.record_join(GROUP, 42, NOW, "join", None, "Alice").await.unwrap();
        assert_eq!(cli.get_member(GROUP, 42).await.unwrap(), original);
        assert!(cli.create_sweep(proposal(before)).await.is_err());
        assert!(poller.get_member(GROUP, 41).await.unwrap().is_none());
        let current = cli.nomination_snapshot(GROUP, &targets).await.unwrap();
        let batch = cli.create_sweep(proposal(current)).await.unwrap();
        assert_eq!(batch.id, 1);
        assert_eq!(batch.entries.len(), 2);
        assert_eq!(batch.entries[1].candidate.generation, 3);
    }

    async fn create(db: &Db) -> SweepBatch {
        for user in 1..=3 {
            db.record_join(GROUP, user, NOW, "join", None, "name").await.unwrap();
        }
        create_with_candidates(db, (1..=3).map(|user_id| candidate(user_id, 0)).collect()).await
    }

    fn callback(batch: &SweepBatch) -> SweepCallback {
        SweepCallback {
            id: batch.id,
            actor_id: ACTOR,
            card_chat_id: CARD_CHAT,
            card_message_id: CARD_MESSAGE,
            version: batch.version,
        }
    }

    #[tokio::test]
    async fn sweep_binds_card_and_commits_only_the_current_selection() {
        let db = Db::open(":memory:").await.unwrap();
        let empty = create(&db).await;
        let original = callback(&empty);
        assert!(empty.entries.iter().all(|entry| !entry.selected));
        assert!(db.sweep_callback_batch(original, NOW).await.unwrap().is_none());
        assert!(
            !db.anchor_sweep(empty.id, CARD_CHAT + 1, CARD_MESSAGE, NOW)
                .await
                .unwrap()
        );
        assert!(db.anchor_sweep(empty.id, CARD_CHAT, CARD_MESSAGE, NOW).await.unwrap());
        assert!(
            !db.anchor_sweep(empty.id, CARD_CHAT, CARD_MESSAGE + 1, NOW)
                .await
                .unwrap()
        );
        for foreign in [
            SweepCallback {
                actor_id: ACTOR + 1,
                ..original
            },
            SweepCallback {
                card_chat_id: CARD_CHAT + 1,
                ..original
            },
            SweepCallback {
                card_message_id: CARD_MESSAGE + 1,
                ..original
            },
        ] {
            assert!(
                db.select_sweep(foreign, SweepSelection::All, NOW)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert!(
            db.claim_sweep(original, SweepAction::Kick, NOW)
                .await
                .unwrap()
                .is_none()
        );

        let all = db
            .select_sweep(original, SweepSelection::All, NOW)
            .await
            .unwrap()
            .unwrap();
        assert!(all.entries.iter().all(|entry| entry.selected));
        assert!(
            db.claim_sweep(original, SweepAction::Kick, NOW)
                .await
                .unwrap()
                .is_none()
        );
        let opt_out = SweepSelection::Set {
            index: 1,
            selected: false,
        };
        let subset = db.select_sweep(callback(&all), opt_out, NOW).await.unwrap().unwrap();
        assert!(db.select_sweep(callback(&all), opt_out, NOW).await.unwrap().is_none());
        assert_eq!(
            db.select_sweep(callback(&subset), opt_out, NOW).await.unwrap(),
            Some(subset.clone())
        );
        let (kick, ban) = tokio::join!(
            db.claim_sweep(callback(&subset), SweepAction::Kick, NOW),
            db.claim_sweep(callback(&subset), SweepAction::Ban, NOW)
        );
        let (kick, ban) = (kick.unwrap(), ban.unwrap());
        assert_ne!(kick.is_some(), ban.is_some());
        let action = if kick.is_some() {
            SweepAction::Kick
        } else {
            SweepAction::Ban
        };
        let claim = kick.or(ban).unwrap();
        assert_eq!(
            claim
                .entries
                .iter()
                .filter(|entry| entry.selected)
                .map(|entry| entry.candidate.user_id)
                .collect::<Vec<_>>(),
            [1, 3]
        );
        assert_eq!((claim.state, claim.expires_at), (SweepState::Open, i64::MAX));
        let reserved = db.sweep_callback_batch(original, NOW).await.unwrap().unwrap();
        assert_eq!(reserved.version, subset.version + 1);
        assert!(reserved.entries.iter().all(|e| !e.selected && e.result.is_none()));
        assert_eq!(
            reserved.entries.iter().map(|e| e.attempted).collect::<Vec<_>>(),
            [true, false, true]
        );
        assert!(
            db.claim_sweep(callback(&reserved), action, NOW)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !db.record_sweep_result(claim.id, 2, SweepTargetResult::Skipped, action, NOW)
                .await
                .unwrap()
        );
        assert!(
            db.record_sweep_result(claim.id, 1, SweepTargetResult::Uncertain, action, NOW)
                .await
                .unwrap()
        );
        for result in [SweepTargetResult::Uncertain, SweepTargetResult::Succeeded] {
            assert!(!db.record_sweep_result(claim.id, 1, result, action, NOW).await.unwrap());
        }
        let refreshed = db.sweep_status(claim.id, ACTOR, CARD_CHAT).await.unwrap().unwrap();
        assert_eq!(refreshed.entries[0].result, Some(SweepTargetResult::Uncertain));
        assert!(refreshed.entries[0].attempted);
        let late = NOW + SWEEP_TTL + 1;
        let all = db
            .select_sweep(callback(&refreshed), SweepSelection::All, late)
            .await
            .unwrap()
            .unwrap();
        let final_claim = db
            .claim_sweep(callback(&all), SweepAction::Ban, late)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(final_claim.entries.len(), 1);
        assert_eq!(final_claim.entries[0].candidate.user_id, 2);
        assert_eq!(final_claim.state, SweepState::Claimed(SweepAction::Ban));
        assert_eq!(final_claim.expires_at, late);
        assert!(db.sweep_callback_batch(original, late).await.unwrap().is_none());
        assert!(
            db.record_sweep_result(claim.id, 3, SweepTargetResult::Succeeded, action, late + 1)
                .await
                .unwrap()
        );
        let closed = db.sweep_status(claim.id, ACTOR, CARD_CHAT).await.unwrap().unwrap();
        assert_eq!(closed.expires_at, late);
        assert_eq!(closed.entries[2].result, Some(SweepTargetResult::Succeeded));
    }

    #[tokio::test]
    async fn interrupted_partial_button_claim_survives_restart_and_skip_preserves_the_reservation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("partial.db");
        let db = Db::open(&path).await.unwrap();
        let open = create(&db).await;
        db.anchor_sweep(open.id, CARD_CHAT, CARD_MESSAGE, NOW).await.unwrap();
        let selected = db
            .select_sweep(
                callback(&open),
                SweepSelection::Set {
                    index: 1,
                    selected: true,
                },
                NOW,
            )
            .await
            .unwrap()
            .unwrap();
        let original = callback(&selected);
        let claim = db.claim_sweep(original, SweepAction::Kick, NOW).await.unwrap().unwrap();
        assert_eq!(claim.entries.len(), 1);
        assert_eq!(claim.entries[0].candidate.user_id, 2);
        db.close().await.unwrap();

        let db = Db::open(&path).await.unwrap();
        let late = NOW + SWEEP_TTL + 1;
        assert!(
            db.claim_sweep(original, SweepAction::Ban, late)
                .await
                .unwrap()
                .is_none()
        );
        let remaining = db
            .sweep_by_card(CARD_CHAT, CARD_MESSAGE, ACTOR, late)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(remaining.state, SweepState::Open);
        assert!(remaining.entries[1].attempted && !remaining.entries[1].selected);
        assert!(remaining.entries[1].result.is_none());
        assert!(
            db.select_sweep(
                callback(&remaining),
                SweepSelection::Set {
                    index: 1,
                    selected: true
                },
                late
            )
            .await
            .unwrap()
            .is_none()
        );
        let closed = db.skip_sweep(callback(&remaining), late).await.unwrap().unwrap();
        assert_eq!(closed.state, SweepState::Skipped);
        assert_eq!(closed.entries[0].result, Some(SweepTargetResult::Skipped));
        assert_eq!(closed.entries[2].result, Some(SweepTargetResult::Skipped));
        assert!(closed.entries[1].attempted && closed.entries[1].result.is_none());
        assert!(
            db.sweep_by_card(CARD_CHAT, CARD_MESSAGE, ACTOR, late)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn the_last_departure_closes_the_card_before_or_after_a_button_result() {
        for finish_first in [false, true] {
            let db = Db::open(":memory:").await.unwrap();
            let open = create(&db).await;
            db.anchor_sweep(open.id, CARD_CHAT, CARD_MESSAGE, NOW).await.unwrap();
            let selected = db
                .select_sweep(
                    callback(&open),
                    SweepSelection::Set {
                        index: 0,
                        selected: true,
                    },
                    NOW,
                )
                .await
                .unwrap()
                .unwrap();
            let claim = db
                .claim_sweep(callback(&selected), SweepAction::Ban, NOW)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(claim.state, SweepState::Open);
            db.record_leave(GROUP, 2).await.unwrap();
            let finish =
                || db.record_sweep_result(claim.id, 1, SweepTargetResult::Succeeded, SweepAction::Ban, NOW + 1);
            if finish_first {
                assert!(finish().await.unwrap());
            }
            assert!(
                db.sweep_by_card(CARD_CHAT, CARD_MESSAGE, ACTOR, NOW)
                    .await
                    .unwrap()
                    .is_some()
            );
            db.record_leave(GROUP, 3).await.unwrap();
            let retired = db.sweep_status(claim.id, ACTOR, CARD_CHAT).await.unwrap().unwrap();
            assert_eq!(retired.state, SweepState::Skipped);
            assert!((NOW..i64::MAX).contains(&retired.expires_at));
            assert!(
                db.sweep_by_card(CARD_CHAT, CARD_MESSAGE, ACTOR, NOW)
                    .await
                    .unwrap()
                    .is_none()
            );
            if !finish_first {
                assert!(finish().await.unwrap());
            }
            let closed = db.sweep_status(claim.id, ACTOR, CARD_CHAT).await.unwrap().unwrap();
            assert_eq!(closed.state, SweepState::Skipped);
            assert_eq!(closed.expires_at, retired.expires_at);
            assert_eq!(closed.entries[0].action, Some(SweepAction::Ban));
            assert_eq!(closed.entries[0].result, Some(SweepTargetResult::Succeeded));
            assert!(
                closed.entries[1..]
                    .iter()
                    .all(|entry| entry.result == Some(SweepTargetResult::Skipped))
            );
        }
    }

    #[tokio::test]
    async fn a_superseded_button_cannot_send_or_replace_a_separate_ban() {
        let db = Db::open(":memory:").await.unwrap();
        let open = create(&db).await;
        db.anchor_sweep(open.id, CARD_CHAT, CARD_MESSAGE, NOW).await.unwrap();
        let selected = db
            .select_sweep(callback(&open), SweepSelection::All, NOW)
            .await
            .unwrap()
            .unwrap();
        let claim = db
            .claim_sweep(callback(&selected), SweepAction::Kick, NOW)
            .await
            .unwrap()
            .unwrap();
        let id = claim.id;
        assert!(db.sweep_button_reserved(id, 1, SweepAction::Kick).await.unwrap());
        assert!(!db.sweep_button_reserved(id, 1, SweepAction::Ban).await.unwrap());
        db.call(move |conn| {
            conn.execute(
                "UPDATE member_sweep_entries SET action='ban',result='succeeded' WHERE sweep_id=? AND user_id=1",
                [id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(!db.sweep_button_reserved(id, 1, SweepAction::Kick).await.unwrap());
        assert!(!db.sweep_button_reserved(id, 1, SweepAction::Ban).await.unwrap());
        assert!(
            !db.record_sweep_result(id, 1, SweepTargetResult::Skipped, SweepAction::Kick, NOW)
                .await
                .unwrap()
        );
        assert!(
            db.record_sweep_result(id, 2, SweepTargetResult::Succeeded, SweepAction::Kick, NOW)
                .await
                .unwrap()
        );
        let current = db.sweep_status(id, ACTOR, CARD_CHAT).await.unwrap().unwrap();
        assert_eq!(current.entries[0].action, Some(SweepAction::Ban));
        assert_eq!(current.entries[1].action, Some(SweepAction::Kick));
        assert!(
            current.entries[..2]
                .iter()
                .all(|e| e.result == Some(SweepTargetResult::Succeeded))
        );
    }

    #[tokio::test]
    async fn sweep_observed_transition_invalidates_open_or_unattempted_targets_only() {
        let db = Db::open(":memory:").await.unwrap();
        let open = create(&db).await;
        assert!(db.anchor_sweep(open.id, CARD_CHAT, CARD_MESSAGE, NOW).await.unwrap());
        let selected = db
            .select_sweep(callback(&open), SweepSelection::All, NOW)
            .await
            .unwrap()
            .unwrap();

        db.record_seen(GROUP, 1, None, "renamed", NOW + 1).await.unwrap();
        db.record_join(GROUP, 1, NOW, "join", None, "renamed").await.unwrap();
        assert_eq!(
            db.sweep_callback_batch(callback(&selected), NOW).await.unwrap(),
            Some(selected.clone())
        );
        db.record_leave(GROUP, 1).await.unwrap();
        db.record_join(GROUP, 1, NOW, "join", None, "name").await.unwrap();
        assert!(
            db.claim_sweep(callback(&selected), SweepAction::Ban, NOW)
                .await
                .unwrap()
                .is_none()
        );
        let changed = db.sweep_callback_batch(callback(&open), NOW).await.unwrap().unwrap();
        assert_eq!(changed.version, selected.version + 1);
        assert!(!changed.entries[0].selected);
        assert_eq!(changed.entries[0].result, Some(SweepTargetResult::Skipped));
        assert_eq!(
            db.select_sweep(callback(&changed), SweepSelection::All, NOW)
                .await
                .unwrap(),
            Some(changed.clone())
        );

        let claim = db
            .claim_sweep(callback(&changed), SweepAction::Ban, NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.entries.len(), 2);
        db.record_leave(GROUP, 2).await.unwrap();
        db.record_leave(GROUP, 3).await.unwrap();
        let changed = db.sweep_status(claim.id, ACTOR, CARD_CHAT).await.unwrap().unwrap();
        assert_eq!(changed.version, claim.version);
        assert!(changed.entries[1].attempted && changed.entries[1].result.is_none());
        assert!(changed.entries[2].attempted && !changed.entries[2].selected);
        assert!(changed.entries[2].result.is_none());
        assert!(!db.sweep_target_generation_is_current(claim.id, 2).await.unwrap());
        assert!(!db.sweep_target_generation_is_current(claim.id, 3).await.unwrap());
    }

    #[tokio::test]
    async fn sweep_rejects_stale_roster_snapshots_even_when_join_time_matches() {
        let db = Db::open(":memory:").await.unwrap();
        for user in 1..=3 {
            db.record_join(GROUP, user, NOW, "join", None, "name").await.unwrap();
        }
        let roster = [candidate(1, 0), candidate(2, 0), candidate(3, 0)];
        db.record_leave(GROUP, 1).await.unwrap();
        db.record_leave(GROUP, 1).await.unwrap();
        db.record_join(GROUP, 1, NOW, "join", None, "name").await.unwrap();
        db.observe_sweep_member_transition(GROUP, 2).await.unwrap();

        let open = create_with_candidates(&db, roster.to_vec()).await;
        assert_eq!(open.entries.len(), 1);
        assert_eq!(open.entries[0].candidate.user_id, 3);
        assert!(db.anchor_sweep(open.id, CARD_CHAT, CARD_MESSAGE, NOW).await.unwrap());
        let selected = db
            .select_sweep(
                callback(&open),
                SweepSelection::Set {
                    index: 0,
                    selected: true,
                },
                NOW,
            )
            .await
            .unwrap()
            .unwrap();
        let claim = db
            .claim_sweep(callback(&selected), SweepAction::Kick, NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.entries[0].candidate.user_id, 3);
        assert!(db.sweep_target_generation_is_current(claim.id, 3).await.unwrap());
        db.observe_sweep_member_transition(GROUP, 3).await.unwrap();
        assert!(!db.sweep_target_generation_is_current(claim.id, 3).await.unwrap());
        assert!(
            db.record_sweep_result(claim.id, 3, SweepTargetResult::Skipped, SweepAction::Kick, NOW)
                .await
                .unwrap()
        );

        let fresh = create_with_candidates(&db, vec![candidate(1, 2), candidate(2, 1)]).await;
        assert_eq!(fresh.entries.len(), 2);
    }

    #[tokio::test]
    async fn bound_sweeps_stay_open_until_decided_then_age_from_closure() {
        for skip in [true, false] {
            let db = Db::open(":memory:").await.unwrap();
            let open = create(&db).await;
            assert!(db.anchor_sweep(open.id, CARD_CHAT, CARD_MESSAGE, NOW).await.unwrap());
            let late = NOW + SWEEP_RETENTION + 10;
            db.call(move |conn| prune(conn, late)).await.unwrap();
            for (chat, message, actor) in [
                (CARD_CHAT + 1, CARD_MESSAGE, ACTOR),
                (CARD_CHAT, CARD_MESSAGE + 1, ACTOR),
                (CARD_CHAT, CARD_MESSAGE, ACTOR + 1),
            ] {
                assert!(db.sweep_by_card(chat, message, actor, late).await.unwrap().is_none());
            }
            let found = db
                .sweep_by_card(CARD_CHAT, CARD_MESSAGE, ACTOR, late)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(found.expires_at, i64::MAX);
            assert_eq!(found.created_at, NOW);
            let selected = db
                .select_sweep(callback(&found), SweepSelection::All, late)
                .await
                .unwrap()
                .unwrap();
            let closed = if skip {
                db.skip_sweep(callback(&selected), late).await.unwrap().unwrap()
            } else {
                db.claim_sweep(callback(&selected), SweepAction::Ban, late)
                    .await
                    .unwrap()
                    .unwrap()
            };
            assert_eq!(closed.expires_at, late);
            assert_eq!(closed.created_at, NOW);
            assert!(
                db.sweep_by_card(CARD_CHAT, CARD_MESSAGE, ACTOR, late)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(db.skip_sweep(callback(&closed), late).await.unwrap().is_none());
            db.call(move |conn| prune(conn, late + SWEEP_RETENTION - 1))
                .await
                .unwrap();
            assert!(db.sweep_status(open.id, ACTOR, CARD_CHAT).await.unwrap().is_some());
            db.call(move |conn| prune(conn, late + SWEEP_RETENTION)).await.unwrap();
            assert!(db.sweep_status(open.id, ACTOR, CARD_CHAT).await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn unbound_and_legacy_sweeps_do_not_gain_lifetime_on_replay() {
        let db = Db::open(":memory:").await.unwrap();
        let open = create(&db).await;
        assert!(
            !db.anchor_sweep(open.id, CARD_CHAT, CARD_MESSAGE, open.expires_at)
                .await
                .unwrap()
        );
        assert!(
            db.sweep_by_card(CARD_CHAT, CARD_MESSAGE, ACTOR, NOW)
                .await
                .unwrap()
                .is_none()
        );
        let id = open.id;
        db.call(move |conn| {
            conn.execute(
                "UPDATE member_sweeps SET card_message_id=? WHERE id=?",
                [CARD_MESSAGE, id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(db.anchor_sweep(open.id, CARD_CHAT, CARD_MESSAGE, NOW).await.unwrap());
        assert!(
            !db.anchor_sweep(open.id, CARD_CHAT, CARD_MESSAGE, open.expires_at)
                .await
                .unwrap()
        );
        assert!(
            db.sweep_by_card(CARD_CHAT, CARD_MESSAGE, ACTOR, open.expires_at)
                .await
                .unwrap()
                .is_none()
        );
        assert!(db.skip_sweep(callback(&open), open.expires_at).await.unwrap().is_none());
        let skipped = db.skip_sweep(callback(&open), NOW).await.unwrap().unwrap();
        assert_eq!(skipped.state, SweepState::Skipped);
        assert!(db.skip_sweep(callback(&skipped), NOW).await.unwrap().is_none());
        assert!(
            db.select_sweep(callback(&skipped), SweepSelection::All, NOW)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn attempted_or_completed_targets_stay_frozen_without_blocking_the_rest() {
        let db = Db::open(":memory:").await.unwrap();
        let open = create(&db).await;
        db.anchor_sweep(open.id, CARD_CHAT, CARD_MESSAGE, NOW).await.unwrap();
        db.call(|conn| {
            conn.execute("UPDATE member_sweep_entries SET attempted=1 WHERE user_id=1", [])?;
            conn.execute("UPDATE member_sweep_entries SET result='uncertain' WHERE user_id=2", [])?;
            Ok(())
        })
        .await
        .unwrap();
        for index in 0..2 {
            assert!(
                db.select_sweep(callback(&open), SweepSelection::Set { index, selected: true }, NOW)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        let all = db
            .select_sweep(callback(&open), SweepSelection::All, NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            all.entries.iter().map(|e| e.selected).collect::<Vec<_>>(),
            [false, false, true]
        );
        let claimed = db
            .claim_sweep(callback(&all), SweepAction::Ban, NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claimed.entries.len(), 1);
        assert_eq!(claimed.entries[0].candidate.user_id, 3);
    }

    #[tokio::test]
    async fn pending_and_closed_nominations_deduplicate_only_the_same_episode() {
        let db = Db::open(":memory:").await.unwrap();
        let nominate = async |now| {
            let snapshot = db.nomination_snapshot(GROUP, &[(1, 42)]).await.unwrap();
            db.create_sweep(NewSweep {
                source_chat_id: GROUP,
                actor_id: ACTOR,
                card_chat_id: CARD_CHAT,
                now,
                candidates: vec![SweepCandidate {
                    nomination: Some(('A', 1)),
                    score: 0,
                    reasons: 0,
                    ..candidate(42, 0)
                }],
                nomination_snapshot: Some(snapshot),
            })
            .await
        };
        let first = nominate(NOW).await.unwrap();
        db.anchor_sweep(first.id, CARD_CHAT, CARD_MESSAGE, NOW).await.unwrap();
        let late = NOW + SWEEP_TTL + 1;
        assert!(nominate(late).await.is_err());
        db.record_leave(GROUP, 42).await.unwrap();
        db.record_join(GROUP, 42, late, "join", None, "Alice").await.unwrap();
        let second = nominate(late).await.unwrap();
        db.anchor_sweep(second.id, CARD_CHAT, CARD_MESSAGE + 1, late)
            .await
            .unwrap();
        let mut current = callback(&second);
        current.card_message_id += 1;
        db.skip_sweep(current, late).await.unwrap().unwrap();
        assert!(nominate(late + 1).await.is_err());
        db.record_leave(GROUP, 42).await.unwrap();
        db.record_join(GROUP, 42, late + 2, "join", None, "Alice")
            .await
            .unwrap();
        assert!(nominate(late + 2).await.is_ok());
    }
}
