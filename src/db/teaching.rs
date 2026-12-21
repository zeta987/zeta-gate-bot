//! Owner examples and independently retractable moderator-removal evidence.

mod backfill;
mod kick;
mod list;
mod originals;

pub(crate) use kick::KickJob;
pub(super) use kick::{import_copy_teaching, prune, revoke_kick};
pub(crate) use list::TeachingListItem;

use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::{Db, DbError, learner_features::ensure_chat_key};
use crate::teaching::{Mode, Sample, Scope, Signature, Submission};

pub(super) type Cache = HashMap<String, (i64, Arc<Vec<Sample>>)>;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS teaching_samples (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope TEXT NOT NULL,
    mode TEXT NOT NULL CHECK(mode IN ('blacklist','teach')),
    identity TEXT NOT NULL,
    signature TEXT NOT NULL,
    score REAL CHECK(score BETWEEN 0 AND 1),
    command_id INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE(scope,mode,identity)
);
CREATE TABLE IF NOT EXISTS teaching_commands (
    admin INTEGER NOT NULL,
    command_id INTEGER NOT NULL,
    sample_id INTEGER REFERENCES teaching_samples(id) ON DELETE SET NULL,
    PRIMARY KEY(admin,command_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS teaching_commands_sample ON teaching_commands(sample_id) WHERE sample_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS teaching_identity ON teaching_samples(scope,identity);
CREATE TABLE IF NOT EXISTS teaching_duplicates (
    scope TEXT NOT NULL,
    identity TEXT NOT NULL,
    duplicates INTEGER NOT NULL,
    PRIMARY KEY(scope,identity)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS forget_teaching_duplicates AFTER DELETE ON teaching_samples
WHEN NOT EXISTS (SELECT 1 FROM teaching_samples WHERE scope=OLD.scope AND identity=OLD.identity)
BEGIN
    DELETE FROM teaching_duplicates WHERE scope=OLD.scope AND identity=OLD.identity;
END;
CREATE TABLE IF NOT EXISTS kick_teaching_jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account TEXT NOT NULL UNIQUE,
    scope TEXT,
    at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS kick_teaching_scope ON kick_teaching_jobs(scope,id) WHERE scope IS NOT NULL;
CREATE TABLE IF NOT EXISTS kick_teaching_sources (
    sample_id INTEGER NOT NULL REFERENCES teaching_samples(id) ON DELETE CASCADE,
    account TEXT NOT NULL,
    at INTEGER NOT NULL,
    score REAL NOT NULL CHECK(score BETWEEN 0 AND 1),
    source_tier INTEGER NOT NULL DEFAULT 0 CHECK(source_tier IN (0,1,2)),
    rapid_edit INTEGER NOT NULL DEFAULT 0 CHECK(rapid_edit IN (0,1)),
    copy_anchor INTEGER,
    copy_score REAL CHECK(copy_score BETWEEN 0 AND 1),
    PRIMARY KEY(sample_id,account)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS kick_teaching_account ON kick_teaching_sources(account,at);
CREATE TABLE IF NOT EXISTS teaching_manual_originals (
    sample_id INTEGER PRIMARY KEY REFERENCES teaching_samples(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    body TEXT NOT NULL,
    urls TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS teaching_auto_originals (
    sample_id INTEGER NOT NULL,
    account TEXT NOT NULL,
    kind TEXT NOT NULL,
    body TEXT NOT NULL,
    urls TEXT NOT NULL,
    PRIMARY KEY(sample_id,account),
    FOREIGN KEY(sample_id,account) REFERENCES kick_teaching_sources(sample_id,account) ON DELETE CASCADE
) WITHOUT ROWID;
-- Source upserts assign at even when a higher tier wins at the same instant.
-- Older writers cannot refresh the original. Current writers refill it in this transaction.
CREATE TRIGGER IF NOT EXISTS forget_replaced_teaching_original
AFTER UPDATE OF at ON kick_teaching_sources
BEGIN
    DELETE FROM teaching_auto_originals WHERE sample_id=OLD.sample_id AND account=OLD.account;
END;
CREATE TABLE IF NOT EXISTS kick_teaching_withdrawals (
    scope TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    through_job INTEGER NOT NULL,
    PRIMARY KEY(scope,fingerprint)
) WITHOUT ROWID;
";

impl Db {
    /// Snapshot both row ids, including automatic rows, but never reuse an automatic score.
    pub(crate) async fn manual_teaching_state(
        &self,
        scope: &Scope,
        identity: &str,
    ) -> Result<(Option<i64>, Option<i64>, Option<f32>), DbError> {
        let (key, identity) = (scope.key(), identity.to_owned());
        self.call(move |conn| {
            conn.query_row(
                "SELECT max(CASE WHEN mode='blacklist' THEN id END),
                        max(CASE WHEN mode='teach' THEN id END),
                        max(CASE WHEN mode='teach' AND command_id>0 AND score BETWEEN 0 AND 1 THEN score END)
                 FROM teaching_samples WHERE scope=? AND identity=?",
                params![key, identity],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        })
        .await
    }

    pub(crate) async fn teaching_key(&self, scope: &Scope, now: i64) -> Result<Vec<u8>, DbError> {
        let admin = scope.admin;
        self.call(move |conn| ensure_chat_key(conn, admin, now)).await
    }

    pub(crate) async fn teaching_samples(&self, scope: &Scope) -> Result<Arc<Vec<Sample>>, DbError> {
        let key = scope.key();
        let mut cache = self.teaching_cache.lock().await;
        // A maintenance process can backfill existing rows without restarting the poller.
        // Compare only values obtained on this same SQLite connection.
        let version = self
            .call(|conn| conn.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0)))
            .await?;
        if let Some((stored, samples)) = cache.get(&key)
            && *stored == version
        {
            return Ok(Arc::clone(samples));
        }
        let scope = key.clone();
        let samples = self
            .call(move |conn| {
                conn.prepare_cached(
                    "SELECT id,mode,signature,score,created_at,command_id,
                        EXISTS(SELECT 1 FROM kick_teaching_sources WHERE sample_id=s.id AND rapid_edit=1),
                        EXISTS(SELECT 1 FROM kick_teaching_sources k JOIN teaching_samples owner ON owner.id=k.copy_anchor
                          WHERE k.sample_id=s.id AND k.source_tier=0 AND k.copy_score BETWEEN ?2 AND 1
                            AND owner.scope=s.scope AND owner.command_id>0
                            AND (owner.mode='blacklist' OR (owner.mode='teach' AND owner.score BETWEEN ?3 AND 1)))
                 FROM teaching_samples s WHERE scope=?1 ORDER BY id DESC",
                )?
                .query_map(params![scope, crate::teaching::MATCH_FLOOR, crate::moderation::BAN_FLOOR], |row| {
                    let mode = match row.get::<_, String>(1)?.as_str() {
                        "blacklist" => Mode::Blacklist,
                        "teach" => Mode::Teach,
                        _ => return Err(rusqlite::Error::InvalidQuery),
                    };
                    let signature = serde_json::from_str(&row.get::<_, String>(2)?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(error))
                    })?;
                    Ok(Sample {
                        id: row.get(0)?,
                        mode,
                        signature,
                        score: row.get(3)?,
                        #[cfg(test)]
                        created_at: row.get(4)?,
                        command_id: row.get(5)?,
                        rapid_edit: row.get(6)?,
                        copy_source: row.get(7)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
            })
            .await?;
        let samples = Arc::new(samples);
        cache.insert(key, (version, Arc::clone(&samples)));
        Ok(samples)
    }

    /// Gemini context only. This flag is never a match, score or enforcement decision.
    pub(crate) async fn has_rapid_edit(&self, scope: &Scope, candidate: &Signature) -> Result<bool, DbError> {
        if candidate.format == crate::teaching::Format::Destination {
            return Ok(false);
        }
        Ok(self.teaching_samples(scope).await?.iter().any(|sample| {
            sample.rapid_edit && (sample.signature.same_material(candidate) || sample.signature.corroborates(candidate))
        }))
    }

    pub(crate) async fn seen_teaching_command(&self, admin: i64, command_id: i64) -> Result<bool, DbError> {
        self.call(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM teaching_commands WHERE admin=? AND command_id=?)",
                [admin, command_id],
                |row| row.get(0),
            )
        })
        .await
    }

    /// The enforcing caller holds teaching_guard for reading from this check through the action.
    pub(crate) async fn teaching_active(&self, scope: &Scope, id: i64) -> Result<bool, DbError> {
        let key = scope.key();
        self.call(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM teaching_samples WHERE scope=? AND id=?)",
                params![key, id],
                |row| row.get(0),
            )
        })
        .await
    }

    /// Reserve the writer before rechecking ownership. No query or cache lock is held during that check.
    pub(crate) async fn teaching_change(&self) -> TeachingChange<'_> {
        TeachingChange {
            db: self,
            guard: self.teaching_guard.clone().write_owned().await,
        }
    }
}

pub(crate) struct TeachingChange<'a> {
    db: &'a Db,
    guard: tokio::sync::OwnedRwLockWriteGuard<()>,
}

impl TeachingChange<'_> {
    // Let the SQLite worker own both guards so a cancelled caller cannot expose a stale cache during commit.
    pub(in crate::db) async fn change_teaching<T, F>(self, scope: &Scope, change: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection, &str) -> rusqlite::Result<T> + Send + 'static,
    {
        let key = scope.key();
        let Self { db, guard } = self;
        let mut cache = db.teaching_cache.clone().lock_owned().await;
        db.call(move |conn| {
            let _guard = guard;
            cache.remove(&key);
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = change(&tx, &key)?;
            tx.commit()?;
            Ok(result)
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn save_teaching(
        self,
        scope: &Scope,
        mode: Mode,
        command_id: i64,
        now: i64,
        signature: Signature,
        score: Option<f32>,
    ) -> Result<Option<(i64, bool)>, DbError> {
        let admin = scope.admin;
        self.change_teaching(scope, move |conn, key| {
            let prior = conn
                .query_row(
                    "SELECT s.id FROM teaching_commands c LEFT JOIN teaching_samples s
                   ON s.id=c.sample_id AND s.scope=?3 AND s.mode=?4
                 WHERE c.admin=?1 AND c.command_id=?2",
                    params![admin, command_id, key, mode.as_str()],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?;
            if let Some(id) = prior {
                return Ok(id.map(|id| (id, false)));
            }

            count_duplicate(conn, key, &signature, Some(mode), score)?;
            let sample = upsert_sample(conn, key, mode, command_id, now, &signature, score)?;
            conn.execute(
                "INSERT INTO teaching_commands(admin,command_id,sample_id) VALUES(?,?,?)",
                [admin, command_id, sample.0],
            )?;
            Ok(Some(sample))
        })
        .await
    }

    pub(crate) async fn save_teaching_pair(
        self,
        scope: &Scope,
        command_id: i64,
        now: i64,
        submission: impl Into<Submission>,
        score: Option<f32>,
    ) -> Result<Option<[(i64, bool); 2]>, DbError> {
        let Submission { signature, original } = submission.into();
        let admin = scope.admin;
        self.change_teaching(scope, move |conn, key| {
            // Neither sample owns the replay marker. Withdrawing either or both must not restore them.
            if !claim_command(conn, admin, command_id)? {
                return Ok(None);
            }
            count_duplicate(conn, key, &signature, None, score)?;
            let blocked = upsert_sample(conn, key, Mode::Blacklist, command_id, now, &signature, None)?;
            let taught = upsert_sample(conn, key, Mode::Teach, command_id, now, &signature, score)?;
            if command_id > 0
                && let Some(original) = original
            {
                originals::manual(conn, [blocked.0, taught.0], &original)?;
            }
            Ok(Some([blocked, taught]))
        })
        .await
    }

    pub(crate) async fn discard_teaching(self, scope: &Scope, command: i64) -> Result<(), DbError> {
        let admin = scope.admin;
        self.change_teaching(scope, move |conn, _| {
            claim_command(conn, admin, command)?;
            Ok(())
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn remove_teaching(
        self,
        scope: &Scope,
        mode: Mode,
        id: i64,
        command: i64,
    ) -> Result<bool, DbError> {
        let admin = scope.admin;
        self.change_teaching(scope, move |conn, key| {
            if !claim_command(conn, admin, command)? {
                return Ok(false);
            }
            let removed = conn
                .query_row(
                    "DELETE FROM teaching_samples WHERE scope=? AND mode=? AND id=? RETURNING identity,created_at",
                    params![key, mode.as_str(), id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()?;
            let Some((identity, created_at)) = removed else {
                return Ok(false);
            };
            kick::withdraw(conn, key, admin, &identity, created_at)?;
            Ok(true)
        })
        .await
    }

    pub(crate) async fn remove_teaching_pair(self, scope: &Scope, id: i64, command: i64) -> Result<bool, DbError> {
        let admin = scope.admin;
        self.change_teaching(scope, move |conn, key| {
            if !claim_command(conn, admin, command)? {
                return Ok(false);
            }
            let Some((identity, created_at)) = conn
                .query_row(
                    "SELECT identity,created_at FROM teaching_samples s WHERE scope=?1 AND id=?2
                 AND NOT EXISTS(SELECT 1 FROM teaching_samples WHERE scope=?1 AND identity=s.identity AND id>?2)",
                    params![key, id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()?
            else {
                return Ok(false);
            };
            conn.execute(
                "DELETE FROM teaching_samples WHERE scope=? AND identity=?",
                params![key, identity],
            )?;
            kick::withdraw(conn, key, admin, &identity, created_at)?;
            Ok(true)
        })
        .await
    }
}

// Even a no-op withdrawal consumes the command. A stale id may become valid later.
fn claim_command(conn: &Connection, admin: i64, command: i64) -> rusqlite::Result<bool> {
    Ok(conn.execute(
        "INSERT INTO teaching_commands(admin,command_id) VALUES(?,?) ON CONFLICT DO NOTHING",
        [admin, command],
    )? != 0)
}

// Called once per fresh command, before either mode changes. Filling a missing
// score, opting into plain bio review, adding a mode or promoting an automatic
// row is a substantive change.
fn count_duplicate(
    conn: &Connection,
    scope: &str,
    signature: &Signature,
    mode: Option<Mode>,
    score: Option<f32>,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO teaching_duplicates(scope,identity,duplicates)
         SELECT ?1,?2,1 WHERE (
             SELECT count(*) FROM teaching_samples
             WHERE scope=?1 AND identity=?2 AND command_id>0 AND (?3 IS NULL OR mode=?3)
               AND NOT (mode='teach' AND score IS NULL AND ?4)
               AND NOT (mode='blacklist' AND ?5 AND coalesce(json_extract(signature,'$.plain_bio_review'),0)=0)
         )=CASE WHEN ?3 IS NULL THEN 2 ELSE 1 END
         ON CONFLICT(scope,identity) DO UPDATE SET duplicates=duplicates+1",
        params![
            scope,
            signature.identity(),
            mode.map(Mode::as_str),
            score.is_some(),
            signature.plain_bio_review()
        ],
    )?;
    Ok(())
}

fn upsert_sample(
    conn: &Connection,
    key: &str,
    mode: Mode,
    command_id: i64,
    now: i64,
    signature: &Signature,
    score: Option<f32>,
) -> rusqlite::Result<(i64, bool)> {
    if score.is_some_and(|value| !(0.0..=1.0).contains(&value)) {
        return Err(rusqlite::Error::ToSqlConversionFailure("invalid teaching score".into()));
    }
    let identity = signature.identity();
    let plain_review = mode == Mode::Blacklist && command_id > 0 && signature.plain_bio_review();
    let mut retained = None;
    if let Some((id, previous, duplicates)) = conn
        .query_row(
            "SELECT s.id,s.command_id,d.duplicates FROM teaching_samples s
             LEFT JOIN teaching_duplicates d USING(scope,identity)
             WHERE s.scope=? AND s.mode=? AND s.identity=?",
            params![key, mode.as_str(), identity],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            },
        )
        .optional()?
    {
        if command_id == 0 || previous != 0 {
            if plain_review && previous > 0 {
                // Preserve the original id, fingerprints and any unknown metadata.
                conn.execute(
                    "UPDATE teaching_samples SET signature=json_set(signature,'$.plain_bio_review',json('true'))
                     WHERE id=? AND coalesce(json_extract(signature,'$.plain_bio_review'),0)=0",
                    [id],
                )?;
            }
            if command_id != 0
                && mode == Mode::Teach
                && let Some(value) = score
            {
                conn.execute(
                    "UPDATE teaching_samples SET score=? WHERE id=? AND score IS NULL",
                    params![value, id],
                )?;
            }
            return Ok((id, false));
        }
        // Retire the automatic id to invalidate pending matches. The identity
        // survives this replacement even if the last-row trigger fires.
        retained = duplicates;
        conn.execute("DELETE FROM teaching_samples WHERE id=?", [id])?;
    }
    let data =
        serde_json::to_string(signature).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    conn.execute(
        "INSERT INTO teaching_samples(scope,mode,identity,signature,score,command_id,created_at)
         VALUES(?1,?2,?3,CASE WHEN ?8 THEN json_remove(?4,'$.plain_bio_review') ELSE ?4 END,?5,?6,?7)",
        params![
            key,
            mode.as_str(),
            identity,
            data,
            score,
            command_id,
            now,
            signature.plain_bio_review() && !plain_review
        ],
    )?;
    let id = conn.last_insert_rowid();
    if let Some(count) = retained {
        conn.execute(
            "INSERT INTO teaching_duplicates(scope,identity,duplicates) VALUES(?,?,?) ON CONFLICT DO NOTHING",
            params![key, identity, count],
        )?;
    }
    Ok((id, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> Scope {
        Scope {
            admin: -100111,
            chats: vec![-100112, -100113],
        }
    }

    #[tokio::test]
    async fn only_a_fresh_manual_blacklist_submission_opts_in_a_legacy_row() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let authored = crate::model::Authored {
            text: "招募兼職每天三百元".into(),
            ..Default::default()
        };
        let mut signature = Signature::build(b"test", &authored, None, None).unwrap();
        let mut legacy = signature.clone();
        legacy.template = None;
        let [(blocked, _), (taught, _)] = db
            .teaching_change()
            .await
            .save_teaching_pair(&scope, 10, 100, legacy, None)
            .await
            .unwrap()
            .unwrap();
        db.call(move |conn| {
            conn.execute(
                "UPDATE teaching_samples SET signature=json_set(signature,'$.other',42) WHERE id=?",
                [blocked],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        signature.enable_plain_bio_review(&authored);
        assert!(signature.plain_bio_review());
        assert_eq!(
            db.teaching_change()
                .await
                .save_teaching_pair(&scope, 10, 101, signature.clone(), None)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            db.teaching_change()
                .await
                .save_teaching(&scope, Mode::Teach, 11, 102, signature.clone(), Some(1.0))
                .await
                .unwrap(),
            Some((taught, false))
        );
        assert!(
            db.teaching_samples(&scope)
                .await
                .unwrap()
                .iter()
                .all(|s| !s.signature.plain_bio_review())
        );

        assert_eq!(
            db.teaching_change()
                .await
                .save_teaching_pair(&scope, 12, 103, signature.clone(), None)
                .await
                .unwrap(),
            Some([(blocked, false), (taught, false)])
        );
        let rows = db.teaching_samples(&scope).await.unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows.iter() {
            assert_eq!(row.signature.plain_bio_review(), row.id == blocked);
            assert_eq!(row.signature.template, None);
            assert_eq!(row.command_id, 10);
            assert_eq!(row.signature.identity(), signature.identity());
        }
        let preserved = db
            .call(move |conn| {
                conn.query_row(
                    "SELECT json_extract(signature,'$.other') FROM teaching_samples WHERE id=?",
                    [blocked],
                    |row| row.get::<_, i64>(0),
                )
            })
            .await
            .unwrap();
        assert_eq!(preserved, 42);
        assert_eq!(db.teaching_list(&scope, 1).await.unwrap().1[0].duplicates, 0);
        assert_eq!(
            db.teaching_change()
                .await
                .save_teaching(&scope, Mode::Blacklist, 13, 104, signature, None)
                .await
                .unwrap(),
            Some((blocked, false))
        );
        assert_eq!(db.teaching_list(&scope, 1).await.unwrap().1[0].duplicates, 1);
    }

    #[tokio::test]
    async fn shared_signature_does_not_mark_automatic_or_teach_rows() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let authored = crate::model::Authored {
            text: "招募兼職每天三百元".into(),
            ..Default::default()
        };
        let mut signature = Signature::build(b"test", &authored, None, None).unwrap();
        signature.enable_plain_bio_review(&authored);
        db.teaching_change()
            .await
            .change_teaching(&scope, move |conn, key| {
                upsert_sample(conn, key, Mode::Blacklist, 0, 100, &signature, None)?;
                upsert_sample(conn, key, Mode::Teach, 1, 101, &signature, Some(1.0))?;
                Ok(())
            })
            .await
            .unwrap();
        let rows = db.teaching_samples(&scope).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|s| !s.signature.plain_bio_review()));
    }

    #[tokio::test]
    async fn no_op_removal_replays_cannot_delete_a_future_row_or_a_newly_visible_pair_id() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let remove = async |id, command| {
            db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Teach, id, command)
                .await
                .unwrap()
        };
        let remove_pair = async |id, command| {
            db.teaching_change()
                .await
                .remove_teaching_pair(&scope, id, command)
                .await
                .unwrap()
        };
        assert!(!remove(2, 10).await);
        let [(blocked, _), (taught, _)] = db
            .teaching_change()
            .await
            .save_teaching_pair(&scope, 11, 100, Signature::fixture(), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(taught, 2);
        assert!(!remove(taught, 10).await);
        assert!(db.teaching_active(&scope, taught).await.unwrap());
        assert!(!remove_pair(blocked, 12).await);
        assert!(remove(taught, 13).await);
        assert!(!remove_pair(blocked, 12).await);
        assert!(!remove_pair(blocked, 13).await);
        assert!(db.teaching_active(&scope, blocked).await.unwrap());
        assert!(remove_pair(blocked, 14).await);
        for command in 10..=14 {
            assert!(db.seen_teaching_command(scope.admin, command).await.unwrap());
        }
    }

    #[tokio::test]
    async fn discarded_pending_commands_cannot_rebuild_a_withdrawn_mode_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("discard.sqlite");
        let db = Db::open(&path).await.unwrap();
        let scope = scope();
        let identity = Signature::fixture().identity();
        let [(blocked, _), (taught, _)] = db
            .teaching_change()
            .await
            .save_teaching_pair(&scope, 10, 100, Signature::fixture(), None)
            .await
            .unwrap()
            .unwrap();
        let before = db.manual_teaching_state(&scope, &identity).await.unwrap();
        assert_eq!(before, (Some(blocked), Some(taught), None));
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Blacklist, blocked, 12)
                .await
                .unwrap()
        );
        let writer = db.teaching_change().await;
        let after = db.manual_teaching_state(&scope, &identity).await.unwrap();
        assert_eq!(after, (None, Some(taught), None));
        writer.discard_teaching(&scope, 11).await.unwrap();
        db.close().await.unwrap();
        let db = Db::open(&path).await.unwrap();
        assert!(db.seen_teaching_command(scope.admin, 11).await.unwrap());
        assert!(
            db.teaching_change()
                .await
                .save_teaching_pair(&scope, 11, 110, Signature::fixture(), Some(1.0))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.teaching_change()
                .await
                .save_teaching(&scope, Mode::Blacklist, 11, 110, Signature::fixture(), None)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(db.manual_teaching_state(&scope, &identity).await.unwrap(), after);
        let (replacement, _) = db
            .teaching_change()
            .await
            .save_teaching(&scope, Mode::Blacklist, 13, 111, Signature::fixture(), None)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(replacement, blocked);
        assert_eq!(
            db.manual_teaching_state(&scope, &identity).await.unwrap(),
            (Some(replacement), Some(taught), None)
        );
    }

    #[tokio::test]
    async fn duplicate_commands_and_withdrawal_survive_restart_without_restoring_deleted_fingerprints() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("gate.db");
        let db = Db::open(&path).await.unwrap();
        let scope = scope();
        let key = db.teaching_key(&scope, 100).await.unwrap();
        let signature = Signature::fixture();
        let (first, added) = db
            .teaching_change()
            .await
            .save_teaching(&scope, Mode::Teach, 10, 100, signature.clone(), None)
            .await
            .unwrap()
            .unwrap();
        assert!(added);
        let saved = db.teaching_samples(&scope).await.unwrap();
        assert!(Arc::ptr_eq(&saved, &db.clone().teaching_samples(&scope).await.unwrap()));
        assert_eq!(saved[0].score, None);
        assert_eq!(saved[0].signature.identity(), signature.identity());
        assert_eq!(
            db.teaching_change()
                .await
                .save_teaching(&scope, Mode::Teach, 11, 101, signature.clone(), Some(0.75))
                .await
                .unwrap(),
            Some((first, false))
        );
        db.close().await.unwrap();

        let db = Db::open(&path).await.unwrap();
        assert_eq!(db.teaching_key(&scope, 110).await.unwrap(), key);
        let samples = db.teaching_samples(&scope).await.unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(
            (samples[0].command_id, samples[0].created_at, samples[0].score),
            (10, 100, Some(0.75))
        );
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Teach, first, 20)
                .await
                .unwrap()
        );
        assert!(
            !db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Teach, first, 21)
                .await
                .unwrap()
        );
        assert!(db.teaching_samples(&scope).await.unwrap().is_empty());
        assert!(!db.teaching_active(&scope, saved[0].id).await.unwrap());
        db.close().await.unwrap();

        let db = Db::open(&path).await.unwrap();
        assert!(db.teaching_samples(&scope).await.unwrap().is_empty());
        for command in [10, 11] {
            assert!(db.seen_teaching_command(scope.admin, command).await.unwrap());
            assert_eq!(
                db.teaching_change()
                    .await
                    .save_teaching(&scope, Mode::Teach, command, 120, signature.clone(), None)
                    .await
                    .unwrap(),
                None
            );
        }
        let (next, added) = db
            .teaching_change()
            .await
            .save_teaching(&scope, Mode::Teach, 12, 120, signature, None)
            .await
            .unwrap()
            .unwrap();
        assert!(added && next > first);
        assert!(!db.teaching_active(&scope, first).await.unwrap());
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn matching_samples_remain_separate_by_mode_and_scope() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let other = Scope {
            admin: scope.admin,
            chats: vec![-100112],
        };
        let (blocked, _) = db
            .teaching_change()
            .await
            .save_teaching(&scope, Mode::Blacklist, 10, 100, Signature::fixture(), None)
            .await
            .unwrap()
            .unwrap();
        assert!(db.teaching_samples(&other).await.unwrap().is_empty());
        assert!(!db.teaching_active(&other, blocked).await.unwrap());
        assert!(!db.seen_teaching_command(-100114, 10).await.unwrap());
        assert_eq!(
            db.teaching_change()
                .await
                .save_teaching(&other, Mode::Blacklist, 10, 101, Signature::fixture(), None)
                .await
                .unwrap(),
            None
        );
        assert!(
            !db.teaching_change()
                .await
                .remove_teaching(&other, Mode::Blacklist, blocked, 20)
                .await
                .unwrap()
        );
        assert!(
            !db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Teach, blocked, 21)
                .await
                .unwrap()
        );

        let (teach, added) = db
            .teaching_change()
            .await
            .save_teaching(&scope, Mode::Teach, 11, 102, Signature::fixture(), Some(0.0))
            .await
            .unwrap()
            .unwrap();
        assert!(added);
        let samples = db.teaching_samples(&scope).await.unwrap();
        assert_eq!((samples[0].id, samples[1].id), (teach, blocked));
        assert!(samples[0].mode == Mode::Teach && samples[1].mode == Mode::Blacklist);
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Teach, teach, 22)
                .await
                .unwrap()
        );
        assert!(db.teaching_active(&scope, blocked).await.unwrap());
    }

    #[tokio::test]
    async fn invalid_scores_leave_no_command_or_sample_and_concurrent_replays_add_only_once() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        for score in [f32::NAN, f32::INFINITY, -0.1, 1.1] {
            assert!(
                db.teaching_change()
                    .await
                    .save_teaching(&scope, Mode::Teach, 10, 100, Signature::fixture(), Some(score))
                    .await
                    .is_err()
            );
        }
        assert!(!db.seen_teaching_command(scope.admin, 10).await.unwrap());
        assert!(db.teaching_samples(&scope).await.unwrap().is_empty());
        let save = || async {
            db.teaching_change()
                .await
                .save_teaching(&scope, Mode::Teach, 10, 100, Signature::fixture(), Some(1.0))
                .await
        };
        let (a, b) = tokio::join!(save(), save());
        let (id, added) = a.unwrap().unwrap();
        assert_eq!(b.unwrap(), Some((id, !added)));
        let samples = db.teaching_samples(&scope).await.unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].score, Some(1.0));
    }

    #[tokio::test]
    async fn paired_save_rolls_back_both_rows_and_the_marker_and_cannot_replay_after_withdrawal() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let save = async |score| {
            db.teaching_change()
                .await
                .save_teaching_pair(&scope, 10, 100, Signature::fixture(), score)
                .await
        };
        assert!(save(Some(f32::NAN)).await.is_err());
        assert!(db.teaching_samples(&scope).await.unwrap().is_empty());
        assert!(!db.seen_teaching_command(scope.admin, 10).await.unwrap());
        let (first, second) = tokio::join!(save(Some(0.9)), save(Some(0.9)));
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_ne!(first.is_some(), second.is_some());
        let [(blocked, added), (taught, inserted)] = first.or(second).unwrap();
        assert!(added && inserted);
        let samples = db.teaching_samples(&scope).await.unwrap();
        assert_eq!(samples.len(), 2);
        assert_eq!((samples[0].id, samples[0].score), (taught, Some(0.9)));
        assert_eq!((samples[1].id, samples[1].score), (blocked, None));
        for (mode, id) in [(Mode::Teach, taught), (Mode::Blacklist, blocked)] {
            assert!(
                db.teaching_change()
                    .await
                    .remove_teaching(&scope, mode, id, 20 + id)
                    .await
                    .unwrap()
            );
            assert!(save(None).await.unwrap().is_none());
        }
        assert!(db.teaching_samples(&scope).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancelling_before_authorization_leaves_the_cache_and_database_free() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let cached = db.teaching_samples(&scope).await.unwrap();
        let change = db.teaching_change().await;
        assert!(db.teaching_guard.try_read().is_err());
        assert!(db.teaching_cache.try_lock().is_ok());
        assert!(!db.seen_teaching_command(scope.admin, 10).await.unwrap());
        drop(change);
        assert!(db.teaching_guard.try_write().is_ok());
        assert!(Arc::ptr_eq(&cached, &db.teaching_samples(&scope).await.unwrap()));
    }

    #[tokio::test]
    async fn cancelling_a_queued_write_leaves_the_permit_and_cache_with_the_worker() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        assert!(db.teaching_samples(&scope).await.unwrap().is_empty());
        let change = db.teaching_change().await;

        // Keep the SQLite worker busy until the caller has dropped its queued request.
        let (ready, started) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let worker = db.clone();
        let blocker = tokio::spawn(async move {
            worker
                .call(move |_| {
                    let _ = ready.send(());
                    let _ = wait.recv();
                    Ok(())
                })
                .await
                .unwrap();
        });
        started.await.unwrap();
        let mut save = Box::pin(change.save_teaching(&scope, Mode::Blacklist, 10, 100, Signature::fixture(), None));
        tokio::select! {
            biased;
            result = &mut save => panic!("write bypassed the SQLite queue: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        drop(save);
        assert!(db.teaching_guard.try_read().is_err());
        assert!(db.teaching_cache.try_lock().is_err());
        release.send(()).unwrap();
        blocker.await.unwrap();
        let _guard = db.teaching_guard.read().await;
        let samples = db.teaching_samples(&scope).await.unwrap();
        assert_eq!(samples.len(), 1);
        assert!(db.teaching_active(&scope, samples[0].id).await.unwrap());
    }

    #[tokio::test]
    async fn withdrawal_waits_for_an_in_progress_enforcement_check() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let (id, _) = db
            .teaching_change()
            .await
            .save_teaching(&scope, Mode::Blacklist, 10, 100, Signature::fixture(), None)
            .await
            .unwrap()
            .unwrap();
        let guard = db.teaching_guard.read().await;
        let remove = async {
            let change = db.teaching_change().await;
            assert!(db.teaching_guard.try_read().is_err());
            change.remove_teaching(&scope, Mode::Blacklist, id, 20).await
        };
        tokio::pin!(remove);
        tokio::select! {
            biased;
            result = &mut remove => panic!("withdrawal bypassed the reader: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        // A queued writer prevents a new reader, but the current reader can still check the database.
        assert!(db.teaching_guard.try_read().is_err());
        assert!(db.teaching_active(&scope, id).await.unwrap());
        drop(guard);
        assert!(remove.await.unwrap());
        assert!(!db.teaching_active(&scope, id).await.unwrap());
    }
}
