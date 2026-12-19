//! Independent provenance for Gemini-confirmed examples from moderator removals.

use super::{
    Connection, Db, DbError, Mode, OptionalExtension, Scope, Signature, ensure_chat_key, params, upsert_sample,
};
use crate::kick_history::Version;
use crate::learner_features::hashed;

const JOB_SECONDS: i64 = 120;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct KickJob {
    pub(crate) id: i64,
    chat: i64,
    user: i64,
    pub(crate) at: i64,
}

// Key the subject to the source chat, not to the current pool or its administrator.
// An unban after reconfiguration must still find evidence from the previous pool.
fn subject(conn: &Connection, chat: i64, user: i64, at: i64) -> rusqlite::Result<String> {
    let key = ensure_chat_key(conn, chat, at)?;
    Ok(hashed(&key, b"kick-teaching-subject-v1", &user.to_string()))
}

fn withdrawal_key(conn: &Connection, admin: i64, identity: &str, at: i64) -> rusqlite::Result<String> {
    let key = ensure_chat_key(conn, admin, at)?;
    Ok(hashed(&key, b"kick-teaching-withdrawal-v1", identity))
}

pub(super) fn withdraw(conn: &Connection, scope: &str, admin: i64, identity: &str, at: i64) -> rusqlite::Result<()> {
    let last: Option<i64> = conn.query_row("SELECT max(id) FROM kick_teaching_jobs WHERE scope=?", [scope], |r| {
        r.get(0)
    })?;
    if let Some(job) = last {
        conn.execute(
            "INSERT INTO kick_teaching_withdrawals(scope,fingerprint,through_job) VALUES(?,?,?)
             ON CONFLICT(scope,fingerprint) DO UPDATE SET through_job=excluded.through_job",
            params![scope, withdrawal_key(conn, admin, identity, at)?, job],
        )?;
    }
    Ok(())
}

pub(in crate::db) fn prune(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    // Retain the last timestamp per subject to reject replays across restarts.
    conn.execute(
        "UPDATE kick_teaching_jobs SET scope=NULL WHERE scope IS NOT NULL AND at<=?",
        [now.saturating_sub(JOB_SECONDS)],
    )?;
    conn.execute(
        "DELETE FROM kick_teaching_withdrawals AS w WHERE NOT EXISTS (
             SELECT 1 FROM kick_teaching_jobs WHERE scope=w.scope AND id<=w.through_job)",
        [],
    )?;
    Ok(())
}

fn current(
    conn: &Connection,
    scope: &str,
    job: KickJob,
    now: i64,
    message_id: Option<i64>,
) -> rusqlite::Result<Option<String>> {
    if now >= job.at.saturating_add(JOB_SECONDS) {
        return Ok(None);
    }
    conn.query_row(
        "SELECT account FROM kick_teaching_jobs WHERE id=?1 AND scope=?2 AND at=?3
         AND NOT EXISTS(SELECT 1 FROM members WHERE chat_id=?4 AND user_id=?5 AND joined_at>?3)
         AND NOT EXISTS(SELECT 1 FROM member_joins WHERE chat_id=?4 AND user_id=?5 AND joined_at>?3)
         AND (?6 IS NULL OR (
             NOT EXISTS(SELECT 1 FROM learner_examples WHERE chat_id=?4 AND message_id=?6 AND label=-1)
             AND NOT EXISTS(SELECT 1 FROM cases WHERE chat_id=?4 AND message_id=?6
                            AND state IN ('legit','undone','deleted_legit'))
         ))",
        params![job.id, scope, job.at, job.chat, job.user, message_id],
        |r| r.get(0),
    )
    .optional()
}

impl Db {
    pub(crate) async fn begin_kick_teaching(
        &self,
        scope: &Scope,
        chat: i64,
        user: i64,
        at: i64,
    ) -> Result<Option<KickJob>, DbError> {
        if user <= 0 || chat >= 0 || !scope.chats.contains(&chat) {
            return Ok(None);
        }
        let scope = scope.key();
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let account = subject(&tx, chat, user, at)?;
            // Replacing the row gives each newer kick a fresh, never reused id.
            tx.execute(
                "DELETE FROM kick_teaching_jobs WHERE account=? AND at<?",
                params![account, at],
            )?;
            let job = tx
                .query_row(
                    "INSERT INTO kick_teaching_jobs(account,scope,at) VALUES(?,?,?)
                 ON CONFLICT(account) DO NOTHING RETURNING id",
                    params![account, scope, at],
                    |r| {
                        Ok(KickJob {
                            id: r.get(0)?,
                            chat,
                            user,
                            at,
                        })
                    },
                )
                .optional()?;
            tx.commit()?;
            Ok(job)
        })
        .await
    }

    pub(crate) async fn has_kick_teaching(&self, chat: i64, user: i64, now: i64) -> Result<bool, DbError> {
        if chat >= 0 || user <= 0 {
            return Ok(false);
        }
        self.call(move |conn| {
            let Some(key) = conn
                .query_row(
                    "SELECT secret FROM learner_feature_chat_keys WHERE chat_id=?",
                    [chat],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .optional()?
            else {
                return Ok(false);
            };
            if crate::db::status::has_source(conn, &key, chat, user, now)? {
                return Ok(true);
            }
            let account = hashed(&key, b"kick-teaching-subject-v1", &user.to_string());
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM kick_teaching_sources WHERE account=?1 AND at<=?2)
                 OR EXISTS(SELECT 1 FROM kick_teaching_jobs j
                    WHERE account=?1 AND scope IS NOT NULL AND at<=?2 AND at>?3
                    AND NOT EXISTS(SELECT 1 FROM members WHERE chat_id=?4 AND user_id=?5 AND joined_at>j.at)
                    AND NOT EXISTS(SELECT 1 FROM member_joins WHERE chat_id=?4 AND user_id=?5 AND joined_at>j.at))",
                params![account, now, now.saturating_sub(JOB_SECONDS), chat, user],
                |r| r.get(0),
            )
        })
        .await
    }

    pub(crate) async fn kick_teaching_current(
        &self,
        scope: &Scope,
        job: KickJob,
        now: i64,
        message_id: Option<i64>,
    ) -> Result<bool, DbError> {
        let scope = scope.key();
        self.call(move |conn| Ok(current(conn, &scope, job, now, message_id)?.is_some()))
            .await
    }

    pub(crate) async fn save_kick_teaching(
        &self,
        scope: &Scope,
        job: KickJob,
        signature: Signature,
        score: f32,
        now: i64,
        version: Option<Version>,
    ) -> Result<bool, DbError> {
        if !(crate::moderation::BAN_FLOOR..=1.0).contains(&score) {
            return Ok(false);
        }
        let admin = scope.admin;
        self.teaching_change().await.change_teaching(scope, move |conn, pool| {
            let Some(account) = current(conn, pool, job, now, version.as_ref().map(|v| v.message_id))? else {
                return Ok(false);
            };
            if conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM kick_teaching_withdrawals WHERE scope=? AND fingerprint=? AND through_job>=?)",
                params![pool, withdrawal_key(conn, admin, &signature.identity(), now)?, job.id],
                |r| r.get::<_, bool>(0),
            )? || version.is_some_and(|v| !v.current()) {
                return Ok(false);
            }
            let mut added = false;
            for mode in [Mode::Blacklist, Mode::Teach] {
                let rating = (mode == Mode::Teach).then_some(score);
                let (id, _) = upsert_sample(conn, pool, mode, 0, now, &signature, rating)?;
                if conn.execute(
                    "INSERT INTO kick_teaching_sources(sample_id,account,at,score)
                     SELECT id,?,?,? FROM teaching_samples WHERE id=? AND command_id=0
                     ON CONFLICT(sample_id,account) DO UPDATE SET at=excluded.at,score=excluded.score
                     WHERE excluded.at>at",
                    params![account, job.at, score, id],
                )? != 0 {
                    added = true;
                    if mode == Mode::Teach {
                        refresh_score(conn, id)?;
                    }
                }
            }
            Ok(added)
        }).await
    }
}

fn refresh_score(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE teaching_samples SET score=(SELECT max(score) FROM kick_teaching_sources WHERE sample_id=?1)
         WHERE id=?1 AND command_id=0 AND mode='teach'",
        [id],
    )?;
    Ok(())
}

/// Called in the release transaction under the same writer as owner changes.
pub(in crate::db) fn revoke_kick(
    conn: &Connection,
    chat: i64,
    user: i64,
    at: i64,
    enabled: bool,
) -> rusqlite::Result<bool> {
    if !enabled
        && !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM learner_feature_chat_keys WHERE chat_id=?)",
            [chat],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(false);
    }
    let account = subject(conn, chat, user, at)?;
    if !enabled
        && !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM kick_teaching_jobs WHERE account=?1)
         OR EXISTS(SELECT 1 FROM kick_teaching_sources WHERE account=?1)",
            [&account],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO kick_teaching_jobs(account,scope,at) VALUES(?,NULL,?)
         ON CONFLICT(account) DO UPDATE SET scope=NULL,at=excluded.at WHERE excluded.at>=at",
        params![account, at],
    )?;
    let affected = conn
        .prepare_cached("DELETE FROM kick_teaching_sources WHERE account=? AND at<=? RETURNING sample_id")?
        .query_map(params![account, at], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for &id in &affected {
        if conn.execute(
            "DELETE FROM teaching_samples WHERE id=?1 AND command_id=0
             AND NOT EXISTS(SELECT 1 FROM kick_teaching_sources WHERE sample_id=?1)",
            [id],
        )? == 0
        {
            refresh_score(conn, id)?;
        }
    }
    Ok(!affected.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Settings, kick_history::History, model::Authored, status, tg::types::Message};
    use serde_json::json;

    const A: i64 = -100111;
    const B: i64 = -100222;

    fn scope() -> Scope {
        Scope {
            admin: -100999,
            chats: vec![A, B],
        }
    }

    async fn begin(db: &Db, chat: i64, user: i64, at: i64) -> KickJob {
        db.begin_kick_teaching(&scope(), chat, user, at).await.unwrap().unwrap()
    }

    async fn release(db: &Db, chat: i64, user: i64, at: i64) {
        // No teaching pool configured after a restart.
        let s = Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
            ("ACCOUNT_SCAN", "false"),
            ("MODERATION_MODE", "off"),
        ])
        .unwrap();
        status::revoke(db, &s, chat, user, at).await.unwrap();
    }

    async fn save(db: &Db, job: KickJob, score: f32, now: i64) -> bool {
        db.save_kick_teaching(&scope(), job, Signature::fixture(), score, now, None)
            .await
            .unwrap()
    }

    fn original(history: &History) -> (Settings, Message, Version) {
        let settings = Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222"),
            ("SHARED_CONFIRMATION_GROUPS", "-100111,-100222"),
            ("MODERATION_MODE", "confirmed"),
            ("LLM_MODE", "assist"),
            ("LLM_PROVIDER", "gemini"),
        ])
        .unwrap();
        let message = Message::from_raw(json!({
            "message_id": 17, "date": 90, "text":"Example offer",
            "from":{"id":42,"is_bot":false},"chat":{"id":A,"type":"supergroup"}
        }));
        let item = history.reply(&settings, &message, 100).unwrap();
        let version = history.version(A, 42, &item);
        (settings, message, version)
    }

    #[tokio::test]
    async fn edited_while_waiting_for_the_writer_cannot_commit_a_stale_pair() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let job = begin(&db, A, 42, 100).await;
        let history = History::default();
        let (settings, message, version) = original(&history);
        assert!(version.current());
        let writer = db.teaching_change().await;
        let save = db.save_kick_teaching(&scope, job, Signature::fixture(), 1.0, 101, Some(version));
        tokio::pin!(save);
        tokio::select! {
            biased;
            result = &mut save => panic!("writer was bypassed: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        let mut edit = message.raw;
        edit["edit_date"] = json!(101);
        edit["text"] = json!("replacement");
        history.invalidate_edit(&settings, &Message::from_raw(edit), 101);
        drop(writer);
        assert!(!save.await.unwrap());
        assert!(db.teaching_samples(&scope).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn human_negatives_block_only_the_matching_chat_and_message_including_late_decisions() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let job = begin(&db, A, 42, 100).await;
        let other = begin(&db, B, 42, 100).await;
        let history = History::default();
        let (_, _, version) = original(&history);
        assert!(db.kick_teaching_current(&scope, job, 100, Some(17)).await.unwrap());
        db.call(|conn| {
            conn.execute(
                "INSERT INTO learner_examples(chat_id,user_id,message_id,source,label,created_at,text)
                 VALUES(?,42,17,'review',-1,101,'example')",
                [A],
            )?;
            for (id, state) in [(18, "legit"), (19, "undone"), (20, "deleted_legit")] {
                conn.execute(
                    "INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at)
                     VALUES(?,42,?,1,0,'[]','review',?,101)",
                    params![A, id, state],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
        for message in 17..=20 {
            assert!(!db.kick_teaching_current(&scope, job, 101, Some(message)).await.unwrap());
            assert!(
                db.kick_teaching_current(&scope, other, 101, Some(message))
                    .await
                    .unwrap()
            );
        }
        assert!(db.kick_teaching_current(&scope, job, 101, Some(21)).await.unwrap());
        assert!(
            !db.save_kick_teaching(&scope, job, Signature::fixture(), 1.0, 101, Some(version))
                .await
                .unwrap()
        );
        assert!(db.teaching_samples(&scope).await.unwrap().is_empty());
        assert!(save(&db, job, 1.0, 101).await);
    }

    #[tokio::test]
    async fn explicit_release_finds_only_live_jobs_or_persisted_sources_without_creating_keys() {
        let db = Db::open(":memory:").await.unwrap();
        assert!(!db.has_kick_teaching(B, 42, 99).await.unwrap());
        let job = begin(&db, A, 42, 100).await;
        assert!(db.has_kick_teaching(A, 42, 101).await.unwrap());
        assert!(!db.has_kick_teaching(A, 43, 101).await.unwrap());
        assert!(!db.has_kick_teaching(B, 42, 101).await.unwrap());
        assert!(!db.has_kick_teaching(A, 42, 220).await.unwrap());
        assert!(save(&db, job, 1.0, 101).await);
        db.prune(221).await.unwrap();
        assert!(db.has_kick_teaching(A, 42, 222).await.unwrap());
        release(&db, A, 42, 222).await;
        assert!(!db.has_kick_teaching(A, 42, 223).await.unwrap());
        db.call(|conn| {
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM learner_feature_chat_keys WHERE chat_id=?",
                    [B],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn release_precedes_tied_kicks_across_restart_and_never_cancels_a_newer_kick() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("kick.sqlite");
        let db = Db::open(&path).await.unwrap();
        assert_eq!(db.begin_kick_teaching(&scope(), -100333, 42, 100).await.unwrap(), None);
        let first = begin(&db, A, 42, 100).await;
        assert_eq!(db.begin_kick_teaching(&scope(), A, 42, 100).await.unwrap(), None);
        assert!(db.kick_teaching_current(&scope(), first, 101, None).await.unwrap());
        for bad in [f32::NAN, f32::INFINITY, 1.1, 0.97] {
            assert!(!save(&db, first, bad, 101).await);
        }
        assert!(save(&db, first, 0.99, 101).await);
        assert!(!save(&db, first, 1.0, 102).await);
        assert_eq!(db.teaching_samples(&scope()).await.unwrap().len(), 2);
        db.close().await.unwrap();
        let db = Db::open(&path).await.unwrap();
        release(&db, A, 42, 100).await;
        assert!(!db.kick_teaching_current(&scope(), first, 101, None).await.unwrap());
        assert!(db.teaching_samples(&scope()).await.unwrap().is_empty());
        assert_eq!(db.begin_kick_teaching(&scope(), A, 42, 100).await.unwrap(), None);
        let newer = begin(&db, A, 42, 105).await;
        assert!(newer.id > first.id);
        assert!(!save(&db, first, 1.0, 106).await);
        assert!(save(&db, newer, 1.0, 106).await);
        release(&db, A, 42, 104).await;
        assert!(db.kick_teaching_current(&scope(), newer, 106, None).await.unwrap());
        assert_eq!(db.teaching_samples(&scope()).await.unwrap().len(), 2);
        release(&db, A, 42, 108).await;
        assert!(db.teaching_samples(&scope()).await.unwrap().is_empty());
        db.call(|conn| revoke_kick(conn, B, 43, 120, true)).await.unwrap();
        assert_eq!(db.begin_kick_teaching(&scope(), B, 43, 119).await.unwrap(), None);
    }

    #[tokio::test]
    async fn rejoining_or_expiry_invalidates_pending_results_and_disabled_chats_create_no_keys() {
        let db = Db::open(":memory:").await.unwrap();
        release(&db, A, 42, 100).await;
        db.call(|conn| {
            for table in ["learner_feature_chat_keys", "kick_teaching_jobs"] {
                assert_eq!(
                    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get::<_, i64>(0))?,
                    0
                );
            }
            Ok(())
        })
        .await
        .unwrap();
        let job = begin(&db, A, 42, 100).await;
        assert!(!db.kick_teaching_current(&scope(), job, 220, None).await.unwrap());
        db.record_join(A, 42, 102, "direct", None, "alice").await.unwrap();
        assert!(!db.kick_teaching_current(&scope(), job, 103, None).await.unwrap());
        assert!(!save(&db, job, 1.0, 103).await);
        assert!(db.teaching_samples(&scope()).await.unwrap().is_empty());
        release(&db, A, 43, 101).await;
        db.call(|conn| {
            let (count, account): (i64, String) =
                conn.query_row("SELECT count(*),max(account) FROM kick_teaching_jobs", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
            assert_eq!(count, 1);
            assert_eq!(account.len(), 32);
            assert_ne!(account, "42");
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn release_removes_only_its_own_score_and_both_rows_need_their_last_source() {
        let db = Db::open(":memory:").await.unwrap();
        for (chat, user, score) in [(A, 42, 1.0), (B, 42, 0.99), (A, 43, 0.98)] {
            let job = begin(&db, chat, user, 100).await;
            assert!(save(&db, job, score, 101).await);
        }
        let samples = db.teaching_samples(&scope()).await.unwrap();
        assert_eq!(samples.len(), 2);
        assert!(samples.iter().all(|sample| sample.command_id == 0));
        assert_eq!(samples[0].score, Some(1.0));
        assert!(!db.seen_teaching_command(scope().admin, 0).await.unwrap());
        release(&db, A, 42, 110).await;
        assert_eq!(db.teaching_samples(&scope()).await.unwrap()[0].score, Some(0.99));
        release(&db, B, 42, 110).await;
        assert_eq!(db.teaching_samples(&scope()).await.unwrap()[0].score, Some(0.98));
        release(&db, A, 43, 110).await;
        assert!(db.teaching_samples(&scope()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn owner_scores_and_signatures_win_in_either_order() {
        for owner_first in [true, false] {
            let db = Db::open(":memory:").await.unwrap();
            let scope = scope();
            let owner = async || {
                db.teaching_change()
                    .await
                    .save_teaching(&scope, Mode::Teach, 17, 100, Signature::fixture(), None)
                    .await
                    .unwrap()
                    .unwrap()
                    .0
            };
            let job = begin(&db, A, 42, 99).await;
            let id = if owner_first {
                let id = owner().await;
                assert!(save(&db, job, 1.0, 101).await);
                id
            } else {
                assert!(save(&db, job, 1.0, 100).await);
                let auto = db.teaching_samples(&scope).await.unwrap()[0].id;
                let id = owner().await;
                assert!(!db.teaching_active(&scope, auto).await.unwrap());
                id
            };
            release(&db, A, 42, 102).await;
            let rows = db.teaching_samples(&scope).await.unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!((rows[0].id, rows[0].command_id, rows[0].score), (id, 17, None));
        }
    }

    #[tokio::test]
    async fn owner_removal_fences_only_that_identity_for_preexisting_jobs() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let job = begin(&db, A, 42, 100).await;
        let pending = begin(&db, B, 43, 101).await;
        assert!(save(&db, job, 1.0, 102).await);
        let id = db.teaching_samples(&scope).await.unwrap()[0].id;
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Teach, id)
                .await
                .unwrap()
        );
        assert!(!save(&db, pending, 1.0, 103).await);
        assert_eq!(db.teaching_samples(&scope).await.unwrap().len(), 1);
        let other = Signature::build(
            b"test",
            &Authored {
                text: "Another offer".into(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        assert!(
            db.save_kick_teaching(&scope, pending, other, 1.0, 103, None)
                .await
                .unwrap()
        );
        let later = begin(&db, A, 42, 104).await;
        assert!(save(&db, later, 1.0, 105).await);
        assert_eq!(db.teaching_samples(&scope).await.unwrap().len(), 4);
        let expired = begin(&db, B, 44, 105).await;
        assert!(!save(&db, expired, 1.0, 105 + JOB_SECONDS).await);
        db.prune(105 + JOB_SECONDS).await.unwrap();
        assert!(
            !db.kick_teaching_current(&scope, expired, 105 + JOB_SECONDS, None)
                .await
                .unwrap()
        );
        db.call(|conn| {
            let count: i64 = conn.query_row("SELECT count(*) FROM kick_teaching_withdrawals", [], |r| r.get(0))?;
            assert_eq!(count, 0);
            Ok(())
        })
        .await
        .unwrap();
    }
}
