use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use super::{Db, DbError};

pub(crate) const MAX_SWEEP_CANDIDATES: usize = 12;
const SWEEP_NAME_CHARS: usize = 64;
const SWEEP_TTL: i64 = 15 * 60;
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
    joined_at INTEGER,
    generation INTEGER NOT NULL,
    score INTEGER NOT NULL CHECK (score BETWEEN 0 AND 255),
    reasons INTEGER NOT NULL CHECK (reasons BETWEEN 0 AND 255),
    selected INTEGER NOT NULL DEFAULT 0 CHECK (selected IN (0, 1)),
    attempted INTEGER NOT NULL DEFAULT 0 CHECK (attempted IN (0, 1)),
    result TEXT CHECK (result IN ('succeeded', 'succeeded_without_record', 'skipped', 'failed', 'uncertain')),
    PRIMARY KEY (sweep_id, position),
    UNIQUE (sweep_id, user_id)
);
CREATE INDEX IF NOT EXISTS ix_member_sweep_entries_user ON member_sweep_entries(user_id, sweep_id);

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
    pub joined_at: Option<i64>,
    pub generation: i64,
    pub score: u8,
    pub reasons: u8,
}

pub(crate) struct NewSweep {
    pub source_chat_id: i64,
    pub actor_id: i64,
    pub card_chat_id: i64,
    pub now: i64,
    pub candidates: Vec<SweepCandidate>,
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
    fn key(self) -> &'static str {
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
    conn.execute_batch(SCHEMA)
}

pub(super) fn prune(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM member_sweeps WHERE expires_at<=?",
        [now.saturating_sub(SWEEP_RETENTION)],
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
    Ok(())
}

fn batch_from_row(row: &Row<'_>) -> rusqlite::Result<SweepBatch> {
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

fn load_entries(conn: &Connection, id: i64) -> rusqlite::Result<Vec<SweepEntry>> {
    conn.prepare(
        "SELECT user_id,name,joined_at,generation,score,reasons,selected,attempted,result
         FROM member_sweep_entries WHERE sweep_id=? ORDER BY position",
    )?
    .query_map([id], |row| {
        let result: Option<String> = row.get(8)?;
        Ok(SweepEntry {
            candidate: SweepCandidate {
                user_id: row.get(0)?,
                name: row.get(1)?,
                joined_at: row.get(2)?,
                generation: row.get(3)?,
                score: row.get(4)?,
                reasons: row.get(5)?,
            },
            selected: row.get(6)?,
            attempted: row.get(7)?,
            result: result.as_deref().map(SweepTargetResult::parse).transpose()?,
        })
    })?
    .collect()
}

fn bound_batch(conn: &Connection, callback: SweepCallback, now: i64) -> rusqlite::Result<Option<SweepBatch>> {
    conn.query_row(
        "SELECT * FROM member_sweeps
         WHERE id=? AND actor_id=? AND card_chat_id=? AND card_message_id=? AND expires_at>?",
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

fn target_generation_is_current(conn: &Connection, id: i64, user_id: i64) -> rusqlite::Result<bool> {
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
    pub(crate) async fn create_sweep(&self, new: NewSweep) -> Result<SweepBatch, DbError> {
        self.call(move |conn| {
            if new.candidates.len() > MAX_SWEEP_CANDIDATES {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let tx = conn.transaction()?;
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
                let inserted = tx.execute(
                    "INSERT INTO member_sweep_entries (sweep_id,position,user_id,name,joined_at,generation,score,reasons)
                     SELECT ?1,?2,?3,?4,?5,?6,?7,?8 FROM members m
                     LEFT JOIN member_sweep_generations g ON g.chat_id=m.chat_id AND g.user_id=m.user_id
                     WHERE m.chat_id=?9 AND m.user_id=?3 AND m.source IS NOT 'left'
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
                        new.source_chat_id
                    ],
                )?;
                if inserted == 1 {
                    batch.entries.push(SweepEntry {
                        candidate,
                        selected: false,
                        attempted: false,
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
                "UPDATE member_sweeps SET card_message_id=?1
                 WHERE id=?2 AND card_chat_id=?3 AND expires_at>?4 AND state='open'
                 AND (card_message_id IS NULL OR card_message_id=?1)",
                params![card_message_id, id, card_chat_id, now],
            )?;
            Ok(changed == 1)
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

    /// Returns the frozen selection only to the caller that first commits the claim.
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
                    let Some(entry) = batch.entries.get_mut(index).filter(|entry| entry.result.is_none()) else {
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
                        "UPDATE member_sweep_entries SET selected=1 WHERE sweep_id=? AND selected=0 AND result IS NULL",
                        [batch.id],
                    )? != 0;
                    for entry in &mut batch.entries {
                        entry.selected = entry.result.is_none();
                    }
                    ("open", changed)
                }
                SweepDecision::Claim(action) => {
                    if !batch.entries.iter().any(|entry| entry.selected) {
                        return Ok(None);
                    }
                    batch.state = SweepState::Claimed(action);
                    (action.key(), true)
                }
                SweepDecision::Skip => {
                    batch.state = SweepState::Skipped;
                    ("skipped", true)
                }
            };
            if changed {
                let updated = tx.execute(
                    "UPDATE member_sweeps SET state=?,version=version+1 WHERE id=? AND version=? AND state='open'",
                    params![state, batch.id, callback.version],
                )?;
                if updated != 1 {
                    return Ok(None);
                }
                batch.version += 1;
            }
            tx.commit()?;
            Ok(Some(batch))
        })
        .await
    }

    /// Reserve a selected target at most once. Call while holding the target lock.
    pub(crate) async fn claim_sweep_target(&self, id: i64, user_id: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !target_generation_is_current(&tx, id, user_id)? {
                return Ok(false);
            }
            let changed = tx.execute(
                "UPDATE member_sweep_entries SET attempted=1
                 WHERE sweep_id=?1 AND user_id=?2 AND selected=1 AND attempted=0 AND result IS NULL
                 AND EXISTS (SELECT 1 FROM member_sweeps WHERE id=?1 AND state IN ('kick','ban'))",
                params![id, user_id],
            )?;
            tx.commit()?;
            Ok(changed == 1)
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

    /// Keep the first result for each selected target. A duplicate may confirm the same result.
    pub(crate) async fn record_sweep_result(
        &self,
        id: i64,
        user_id: i64,
        result: SweepTargetResult,
    ) -> Result<bool, DbError> {
        self.call(move |conn| {
            let changed = conn.execute(
                "UPDATE member_sweep_entries SET result=?1
                 WHERE sweep_id=?2 AND user_id=?3 AND selected=1 AND attempted=1 AND (result IS NULL OR result=?1)
                 AND EXISTS (SELECT 1 FROM member_sweeps WHERE id=?2 AND state IN ('kick','ban'))",
                params![result.key(), id, user_id],
            )?;
            Ok(changed == 1)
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
            joined_at: Some(NOW),
            generation,
            score: 30,
            reasons: 1,
        }
    }

    async fn create_with_candidates(db: &Db, candidates: Vec<SweepCandidate>) -> SweepBatch {
        db.create_sweep(NewSweep {
            source_chat_id: GROUP,
            actor_id: ACTOR,
            card_chat_id: CARD_CHAT,
            now: NOW,
            candidates,
        })
        .await
        .unwrap()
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
        assert!(db.skip_sweep(callback(&claim), NOW).await.unwrap().is_none());
        assert!(!db.claim_sweep_target(claim.id, 2).await.unwrap());
        assert!(db.claim_sweep_target(claim.id, 1).await.unwrap());
        assert!(!db.claim_sweep_target(claim.id, 1).await.unwrap());
        for result in [SweepTargetResult::Uncertain, SweepTargetResult::Uncertain] {
            assert!(db.record_sweep_result(claim.id, 1, result).await.unwrap());
        }
        assert!(
            !db.record_sweep_result(claim.id, 1, SweepTargetResult::Succeeded)
                .await
                .unwrap()
        );
        let refreshed = db.sweep_callback_batch(original, NOW).await.unwrap().unwrap();
        assert_eq!(refreshed.entries[0].result, Some(SweepTargetResult::Uncertain));
        assert!(refreshed.entries[0].attempted);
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
        assert!(db.claim_sweep_target(claim.id, 2).await.unwrap());
        db.record_leave(GROUP, 2).await.unwrap();
        db.record_leave(GROUP, 3).await.unwrap();
        let changed = db.sweep_callback_batch(callback(&claim), NOW).await.unwrap().unwrap();
        assert_eq!(changed.version, claim.version);
        assert!(changed.entries[1].attempted && changed.entries[1].result.is_none());
        assert!(changed.entries[2].selected && !changed.entries[2].attempted);
        assert_eq!(changed.entries[2].result, Some(SweepTargetResult::Skipped));
        assert!(!db.claim_sweep_target(claim.id, 3).await.unwrap());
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
        assert!(db.claim_sweep_target(claim.id, 3).await.unwrap());
        assert!(db.sweep_target_generation_is_current(claim.id, 3).await.unwrap());
        db.observe_sweep_member_transition(GROUP, 3).await.unwrap();
        assert!(!db.sweep_target_generation_is_current(claim.id, 3).await.unwrap());
        assert!(
            db.record_sweep_result(claim.id, 3, SweepTargetResult::Skipped)
                .await
                .unwrap()
        );

        let fresh = create_with_candidates(&db, vec![candidate(1, 2), candidate(2, 1)]).await;
        assert_eq!(fresh.entries.len(), 2);
    }

    #[tokio::test]
    async fn sweep_skip_and_expiry_prevent_replays() {
        let db = Db::open(":memory:").await.unwrap();
        let open = create(&db).await;
        assert!(db.anchor_sweep(open.id, CARD_CHAT, CARD_MESSAGE, NOW).await.unwrap());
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
}
