//! Independent provenance for Gemini-confirmed examples from moderator removals.

use super::{
    Connection, Db, DbError, Mode, OptionalExtension, Scope, Signature, ensure_chat_key, params, upsert_sample,
};
use crate::kick_history::Version;
use crate::learner_features::hashed;
use crate::moderation::BAN_FLOOR;
use crate::teaching::{Format, INDEPENDENT_FLOOR};

const JOB_SECONDS: i64 = 120;
const MATCH_FLOOR: f32 = 0.60;
const COPY_REVIEW_CEILING: f32 = BAN_FLOOR - 0.001;

// Persisted in kick_teaching_sources. Higher tiers take precedence over later weaker observations.
#[derive(Clone, Copy, Eq, PartialEq)]
#[repr(i64)]
enum SourceTier {
    Matched = 0,
    Independent = 1,
    Strong = 2,
}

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

fn signature(row: &rusqlite::Row<'_>) -> rusqlite::Result<Signature> {
    serde_json::from_str(&row.get::<_, String>(0)?)
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error)))
}

fn owner_anchors(conn: &Connection, scope: &str) -> rusqlite::Result<Vec<Signature>> {
    conn.prepare_cached(
        "SELECT signature FROM teaching_samples WHERE scope=? AND command_id>0
         AND (mode='blacklist' OR (mode='teach' AND score BETWEEN ? AND 1))",
    )?
    .query_map(params![scope, BAN_FLOOR], signature)?
    .collect()
}

pub(super) fn withdraw(conn: &Connection, scope: &str, admin: i64, identity: &str, at: i64) -> rusqlite::Result<()> {
    let last: Option<i64> = conn.query_row("SELECT max(id) FROM kick_teaching_jobs WHERE scope=?", [scope], |r| {
        r.get(0)
    })?;
    let fence = |identity: &str| -> rusqlite::Result<()> {
        let Some(job) = last else { return Ok(()) };
        conn.execute(
            "INSERT INTO kick_teaching_withdrawals(scope,fingerprint,through_job) VALUES(?,?,?)
             ON CONFLICT(scope,fingerprint) DO UPDATE SET through_job=excluded.through_job",
            params![scope, withdrawal_key(conn, admin, identity, at)?, job],
        )?;
        Ok(())
    };
    fence(identity)?;
    // A dependent source can hide behind a stronger score on the same Teach row.
    let dependent = conn
        .prepare_cached(
            "SELECT signature,id,identity FROM teaching_samples s
         WHERE scope=? AND command_id=0 AND mode='teach' AND EXISTS(
             SELECT 1 FROM kick_teaching_sources WHERE sample_id=s.id AND source_tier=?)",
        )?
        .query_map(params![scope, SourceTier::Matched as i64], |row| {
            Ok((signature(row)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if dependent.is_empty() {
        return Ok(());
    }
    let anchors = owner_anchors(conn, scope)?;
    for (candidate, id, identity) in dependent {
        // A template source is bound to one specific owner row. An ordinary
        // matched source can still rely on any qualifying same-route anchor.
        let matched = anchors.iter().any(|anchor| anchor.corroborates(&candidate));
        if conn.execute(
            "DELETE FROM kick_teaching_sources WHERE sample_id=?1 AND source_tier=?2 AND (
                (copy_anchor IS NULL AND NOT ?3) OR
                (copy_anchor IS NOT NULL AND NOT EXISTS (
                    SELECT 1 FROM teaching_samples WHERE scope=?4 AND id=copy_anchor AND command_id>0
                    AND (mode='blacklist' OR (mode='teach' AND score BETWEEN ?5 AND 1))
                )))",
            params![id, SourceTier::Matched as i64, matched, scope, BAN_FLOOR],
        )? != 0
        {
            reconcile_sample(conn, id)?;
            // A removed anchor must not revive its dependants via a delayed
            // weak result. Independent high-confidence decisions still stand.
            fence(&format!("matched:{identity}"))?;
        }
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
    // The caller holds the teaching reader through the Telegram action.
    pub(crate) async fn teaching_ban_active(&self, settings: &crate::config::Settings, chat: i64, id: i64) -> bool {
        let Some(scope) = Scope::source(settings, chat) else {
            return false;
        };
        self.teaching_samples(&scope).await.is_ok_and(|samples| {
            samples.iter().any(|row| {
                row.id == id
                    && (row.mode == Mode::Blacklist
                        || settings.llm_ban_enabled_for(chat) && crate::teaching::strong_score(settings, row.score))
            })
        })
    }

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
        if !(BAN_FLOOR..=1.0).contains(&score) {
            return Ok(false);
        }
        self.save_kick_sample(scope, job, signature, (SourceTier::Strong, score, None), now, version)
            .await
    }

    pub(crate) async fn save_matched_teaching(
        &self,
        scope: &Scope,
        job: KickJob,
        signature: Signature,
        score: f32,
        now: i64,
        version: Option<Version>,
    ) -> Result<bool, DbError> {
        if !(MATCH_FLOOR..BAN_FLOOR).contains(&score) {
            return Ok(false);
        }
        self.save_kick_sample(scope, job, signature, (SourceTier::Matched, score, None), now, version)
            .await
    }

    pub(crate) async fn save_independent_teaching(
        &self,
        scope: &Scope,
        job: KickJob,
        signature: Signature,
        score: f32,
        now: i64,
        version: Option<Version>,
    ) -> Result<bool, DbError> {
        if !(INDEPENDENT_FLOOR..BAN_FLOOR).contains(&score) || signature.format == Format::Destination {
            return Ok(false);
        }
        self.save_kick_sample(
            scope,
            job,
            signature,
            (SourceTier::Independent, score, None),
            now,
            version,
        )
        .await
    }

    /// The caller checked the bio's commercial offer and route. A template
    /// match can only support review of the complete text.
    pub(crate) async fn save_copy_teaching(
        &self,
        scope: &Scope,
        job: KickJob,
        signature: Signature,
        score: f32,
        now: i64,
        owner_sample_id: i64,
    ) -> Result<bool, DbError> {
        if !(INDEPENDENT_FLOOR..=1.0).contains(&score) || signature.format != Format::Text {
            return Ok(false);
        }
        self.save_kick_sample(
            scope,
            job,
            signature,
            (SourceTier::Matched, score, Some(owner_sample_id)),
            now,
            None,
        )
        .await
    }

    async fn save_kick_sample(
        &self,
        scope: &Scope,
        job: KickJob,
        signature: Signature,
        (tier, score, copy_anchor): (SourceTier, f32, Option<i64>),
        now: i64,
        version: Option<Version>,
    ) -> Result<bool, DbError> {
        let admin = scope.admin;
        self.teaching_change()
            .await
            .change_teaching(scope, move |conn, pool| {
                let Some(account) = current(conn, pool, job, now, version.as_ref().map(|v| v.message_id))? else {
                    return Ok(false);
                };
                let modes: &[Mode] = if tier == SourceTier::Strong {
                    &[Mode::Blacklist, Mode::Teach]
                } else if let Some(owner) = copy_anchor {
                    let anchor = conn.query_row(
                        "SELECT signature FROM teaching_samples WHERE scope=? AND id=? AND command_id>0
                         AND (mode='blacklist' OR (mode='teach' AND score BETWEEN ? AND 1))",
                        params![pool, owner, BAN_FLOOR],
                        self::signature,
                    ).optional()?;
                    // Legacy owner rows lack the template digest. Only an exact
                    // identity can bridge that gap, never a changed destination.
                    if !anchor.is_some_and(|anchor| {
                        anchor.same_template(&signature)
                            || anchor.template.is_none() && signature.has_active_template() && anchor.same_material(&signature)
                    }) {
                        return Ok(false);
                    }
                    &[Mode::Teach]
                } else {
                    let anchors = owner_anchors(conn, pool)?;
                    let matched = anchors.iter().any(|anchor| anchor.corroborates(&signature));
                    let conflict = tier == SourceTier::Independent
                        && !matched
                        && anchors.iter().any(|anchor| anchor.conflicting_route(&signature));
                    tracing::info!(job_id = job.id, matched, conflict, "kick teaching owner match");
                    if conflict || tier == SourceTier::Matched && !matched {
                        return Ok(false);
                    }
                    &[Mode::Teach]
                };
                let identity = signature.identity();
                let matched_key = (tier == SourceTier::Matched)
                    .then(|| withdrawal_key(conn, admin, &format!("matched:{identity}"), now))
                    .transpose()?;
                if conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM kick_teaching_withdrawals
                 WHERE scope=? AND fingerprint IN (?,?) AND through_job>=?)",
                    params![pool, withdrawal_key(conn, admin, &identity, now)?, matched_key, job.id],
                    |r| r.get::<_, bool>(0),
                )? {
                    return Ok(false);
                }
                // The duplicate can only supply context. It never substitutes for
                // the primary message's own eligibility and live version checks.
                let rapid_edit = if let Some(primary) = version {
                    let rapid = if primary.rapid_edit {
                        true
                    } else if let Some(copy) = primary.rapid_duplicate.as_deref() {
                        copy.rapid_edit
                            && copy.rapid_duplicate.is_none()
                            && copy.belongs_to(job.chat, job.user)
                            && copy.message_id != primary.message_id
                            && current(conn, pool, job, now, Some(copy.message_id))?.is_some()
                            && copy.current()
                    } else {
                        false
                    };
                    if !primary.belongs_to(job.chat, job.user) || !primary.current() {
                        return Ok(false);
                    }
                    rapid && signature.format != Format::Destination
                } else {
                    false
                };
                // Keep the raw verdict for audit only. Even a previous binary
                // recomputing max(score) must see a review-only contribution.
                let copy_score = copy_anchor.map(|_| score);
                let score = if copy_anchor.is_some() { score.min(COPY_REVIEW_CEILING) } else { score };
                let mut added = false;
                for &mode in modes {
                    let rating = (mode == Mode::Teach).then_some(score);
                    let (id, _) = upsert_sample(conn, pool, mode, 0, now, &signature, rating)?;
                    if conn.execute(
                        "INSERT INTO kick_teaching_sources(sample_id,account,at,score,source_tier,rapid_edit,copy_anchor,copy_score)
                         SELECT id,?,?,?,?,?,?,? FROM teaching_samples WHERE id=? AND command_id=0
                         ON CONFLICT(sample_id,account) DO UPDATE SET
                             at=excluded.at,score=excluded.score,source_tier=excluded.source_tier,rapid_edit=excluded.rapid_edit,
                             copy_anchor=excluded.copy_anchor,copy_score=excluded.copy_score
                         WHERE excluded.at>=at AND (excluded.source_tier,excluded.at)>(source_tier,at)",
                        params![account, job.at, score, tier as i64, rapid_edit, copy_anchor, copy_score, id],
                    )? != 0
                    {
                        added = true;
                        if mode == Mode::Teach {
                            refresh_score(conn, id)?;
                        }
                    }
                }
                Ok(added)
            })
            .await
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

fn reconcile_sample(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    if conn.execute(
        "DELETE FROM teaching_samples WHERE id=?1 AND command_id=0
         AND NOT EXISTS(SELECT 1 FROM kick_teaching_sources WHERE sample_id=?1)",
        [id],
    )? == 0
    {
        refresh_score(conn, id)?;
    }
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
        reconcile_sample(conn, id)?;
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
        let mut chats = vec![A, B];
        chats.sort_unstable();
        Scope { admin: -100999, chats }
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

    fn offer(mark: &str) -> Signature {
        Signature::build(
            b"test",
            &Authored {
                text: format!("陽光星球提供雲端服務和會員帳號，各種方案歡迎聯繫客服詢問{mark} @example_seller"),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap()
    }

    async fn anchor(db: &Db, mode: Mode, command: i64, score: Option<f32>) -> i64 {
        db.teaching_change()
            .await
            .save_teaching(&scope(), mode, command, 90, offer(""), score)
            .await
            .unwrap()
            .unwrap()
            .0
    }

    async fn matched(db: &Db, job: KickJob, score: f32) -> bool {
        db.save_matched_teaching(&scope(), job, offer("！"), score, job.at + 1, None)
            .await
            .unwrap()
    }

    async fn independent(db: &Db, job: KickJob, score: f32) -> bool {
        db.save_independent_teaching(&scope(), job, offer("！"), score, job.at + 1, None)
            .await
            .unwrap()
    }

    async fn automatic_teach(db: &Db) -> Option<(i64, f32)> {
        db.teaching_samples(&scope())
            .await
            .unwrap()
            .iter()
            .find(|row| row.mode == Mode::Teach && row.command_id == 0)
            .map(|row| (row.id, row.score.unwrap()))
    }

    fn bio(route: &str) -> Signature {
        Signature::build(
            b"test",
            &Authored {
                text: format!("招募兼職每天三百元 {route}"),
                ..Authored::default()
            },
            None,
            None,
        )
        .unwrap()
    }

    async fn owner_bio(db: &Db, pool: &Scope, command: i64, mode: Mode, score: Option<f32>) -> i64 {
        db.teaching_change()
            .await
            .save_teaching(pool, mode, command, 90, bio("https://example.com/one"), score)
            .await
            .unwrap()
            .unwrap()
            .0
    }

    async fn save_copy(db: &Db, job: KickJob, score: f32, owner: i64) -> bool {
        db.save_copy_teaching(&scope(), job, bio("https://example.org/two"), score, job.at + 1, owner)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn template_copy_requires_a_current_owner_row_in_the_same_pool() {
        let db = Db::open(":memory:").await.unwrap();
        let job = begin(&db, A, 42, 100).await;
        let other = Scope {
            admin: -100888,
            ..scope()
        };
        let foreign = owner_bio(&db, &other, 1, Mode::Blacklist, None).await;
        let weak = owner_bio(&db, &scope(), 2, Mode::Teach, Some(0.979)).await;
        let unrelated = anchor(&db, Mode::Blacklist, 3, None).await;
        let owner = owner_bio(&db, &scope(), 4, Mode::Blacklist, None).await;
        for invalid in [foreign, weak, unrelated, 0] {
            assert!(!save_copy(&db, job, 1.0, invalid).await);
        }
        for score in [0.849, 1.01, f32::NAN, f32::INFINITY] {
            assert!(!save_copy(&db, job, score, owner).await);
        }
        assert!(
            !db.save_copy_teaching(&scope(), job, bio("@example_seller"), 1.0, 101, owner)
                .await
                .unwrap()
        );
        assert!(
            !db.save_copy_teaching(&scope(), job, bio("https://example.org/two"), 1.0, 220, owner)
                .await
                .unwrap()
        );
        assert!(
            !db.save_copy_teaching(&scope(), job, bio("https://example.com/one"), 1.0, 101, owner)
                .await
                .unwrap()
        );
        assert_eq!(
            db.manual_teaching_state(&scope(), &bio("https://example.com/one").identity())
                .await
                .unwrap(),
            (Some(owner), Some(weak), Some(0.979))
        );
        assert!(automatic_teach(&db).await.is_none());
        assert!(save_copy(&db, job, 0.85, owner).await);
        let (auto, score) = automatic_teach(&db).await.unwrap();
        assert_eq!(score, 0.85);
        assert!(!save_copy(&db, job, 1.0, owner).await);
        assert!(!save_copy(&db, begin(&db, B, 43, 102).await, 1.0, auto).await);
        release(&db, A, 42, 103).await;
        assert!(!save_copy(&db, job, 1.0, owner).await);
        assert!(automatic_teach(&db).await.is_none());
    }

    #[tokio::test]
    async fn a_legacy_owner_can_support_only_an_exact_copy_with_a_current_template() {
        let db = Db::open(":memory:").await.unwrap();
        let job = begin(&db, A, 42, 100).await;
        let current = bio("https://example.com/one");
        assert!(current.template.is_some());
        let mut legacy = current.clone();
        legacy.template = None;
        let (owner, _) = db
            .teaching_change()
            .await
            .save_teaching(&scope(), Mode::Blacklist, 1, 90, legacy.clone(), None)
            .await
            .unwrap()
            .unwrap();
        assert!(!save_copy(&db, job, 1.0, owner).await);
        assert!(
            !db.save_copy_teaching(&scope(), job, legacy, 1.0, 101, owner)
                .await
                .unwrap()
        );
        assert!(
            db.save_copy_teaching(&scope(), job, current, 1.0, 101, owner)
                .await
                .unwrap()
        );
        let (_, score) = automatic_teach(&db).await.unwrap();
        assert!(score < BAN_FLOOR);
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope(), Mode::Blacklist, owner, 2)
                .await
                .unwrap()
        );
        assert!(db.teaching_samples(&scope()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn template_source_keeps_its_verdict_but_cannot_enable_a_ban_after_strong_source_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("copy.sqlite");
        let db = Db::open(&path).await.unwrap();
        let settings = ban_settings();
        let owner = owner_bio(&db, &scope(), 1, Mode::Teach, Some(0.98)).await;
        let job = begin(&db, A, 42, 100).await;
        assert!(save_copy(&db, job, 1.0, owner).await);
        let (id, score) = automatic_teach(&db).await.unwrap();
        assert!(score < BAN_FLOOR);
        assert_eq!(db.teaching_samples(&scope()).await.unwrap().len(), 2);
        db.call(move |conn| {
            let row = conn.query_row(
                "SELECT score,source_tier,copy_anchor,copy_score FROM kick_teaching_sources WHERE sample_id=?",
                [id],
                |r| {
                    Ok((
                        r.get::<_, f32>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, f32>(3)?,
                    ))
                },
            )?;
            assert_eq!(row, (score, 0, owner, 1.0));
            Ok(())
        })
        .await
        .unwrap();
        let strong = begin(&db, B, 43, 102).await;
        assert!(
            db.save_kick_teaching(&scope(), strong, bio("https://example.org/two"), 0.99, 103, None)
                .await
                .unwrap()
        );
        {
            let _guard = db.teaching_guard.read().await;
            assert!(db.teaching_ban_active(&settings, A, id).await);
        }
        release(&db, B, 43, 104).await;
        db.close().await.unwrap();
        let db = Db::open(&path).await.unwrap();
        assert_eq!(automatic_teach(&db).await, Some((id, score)));
        {
            let _guard = db.teaching_guard.read().await;
            assert!(!db.teaching_ban_active(&settings, A, id).await);
        }
        let pending = begin(&db, B, 44, 105).await;
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope(), Mode::Teach, owner, 2)
                .await
                .unwrap()
        );
        assert!(db.teaching_samples(&scope()).await.unwrap().is_empty());
        let replacement = owner_bio(&db, &scope(), 3, Mode::Teach, Some(1.0)).await;
        assert!(!save_copy(&db, pending, 1.0, owner).await);
        assert!(!save_copy(&db, pending, 1.0, replacement).await);
        assert!(save_copy(&db, begin(&db, B, 44, 110).await, 1.0, replacement).await);
    }

    #[tokio::test]
    async fn removing_a_specific_copy_anchor_preserves_other_anchors_and_independent_sources() {
        let db = Db::open(":memory:").await.unwrap();
        let independent = begin(&db, A, 42, 100).await;
        let post = bio("https://example.org/two");
        assert!(
            db.save_independent_teaching(&scope(), independent, post, 0.88, 101, None)
                .await
                .unwrap()
        );
        let blacklist = owner_bio(&db, &scope(), 1, Mode::Blacklist, None).await;
        let teach = owner_bio(&db, &scope(), 2, Mode::Teach, Some(0.98)).await;
        assert!(!save_copy(&db, begin(&db, A, 42, 102).await, 1.0, blacklist).await);
        assert!(save_copy(&db, begin(&db, A, 43, 103).await, 1.0, blacklist).await);
        assert!(save_copy(&db, begin(&db, B, 44, 104).await, 0.92, teach).await);
        let (id, _) = automatic_teach(&db).await.unwrap();
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope(), Mode::Blacklist, blacklist, 3)
                .await
                .unwrap()
        );
        assert_eq!(automatic_teach(&db).await, Some((id, 0.92)));
        assert!(
            db.teaching_change()
                .await
                .remove_teaching_pair(&scope(), teach, 4)
                .await
                .unwrap()
        );
        assert_eq!(automatic_teach(&db).await, Some((id, 0.88)));
        release(&db, A, 42, 107).await;
        assert!(db.teaching_samples(&scope()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn independent_teaching_has_its_own_threshold_and_never_adds_a_destination_or_blacklist() {
        let db = Db::open(":memory:").await.unwrap();
        let job = begin(&db, A, 42, 100).await;
        for score in [f32::NAN, f32::INFINITY, 0.849, 0.98, 1.0] {
            assert!(!independent(&db, job, score).await);
        }
        let route = Signature::build(
            b"test",
            &Authored {
                text: "@example_seller".into(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        assert!(
            !db.save_independent_teaching(&scope(), job, route, 0.97, 101, None)
                .await
                .unwrap()
        );
        assert!(independent(&db, job, 0.85).await);
        assert!(!independent(&db, job, 0.85).await);
        let rows = db.teaching_samples(&scope()).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].mode, rows[0].score, rows[0].command_id),
            (Mode::Teach, Some(0.85), 0)
        );
        assert_eq!(rows[0].signature.identity(), offer("！").identity());
        release(&db, A, 42, 103).await;
        assert!(db.teaching_samples(&scope()).await.unwrap().is_empty());
        assert!(!independent(&db, job, 0.97).await);
    }

    #[tokio::test]
    async fn conflicting_owner_route_blocks_an_independent_offer_unless_an_anchor_confirms_that_route() {
        let db = Db::open(":memory:").await.unwrap();
        let changed = Signature::build(
            b"test",
            &Authored {
                text: "陽光星球提供雲端服務和會員帳號，各種方案歡迎聯繫客服詢問 @example_other".into(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        assert!(changed.conflicting_route(&offer("！")));
        db.teaching_change()
            .await
            .save_teaching(&scope(), Mode::Blacklist, 1, 90, changed, None)
            .await
            .unwrap();
        let job = begin(&db, A, 42, 100).await;
        assert!(!independent(&db, job, 0.97).await);
        anchor(&db, Mode::Teach, 2, Some(0.98)).await;
        assert!(independent(&db, job, 0.97).await);
    }

    #[tokio::test]
    async fn source_tier_precedes_score_and_recency_for_one_account() {
        let db = Db::open(":memory:").await.unwrap();
        let owner = anchor(&db, Mode::Blacklist, 1, None).await;
        let first = begin(&db, A, 42, 100).await;
        assert!(matched(&db, first, 0.97).await);
        assert!(independent(&db, first, 0.85).await);
        let (id, score) = automatic_teach(&db).await.unwrap();
        assert_eq!(score, 0.85);
        assert!(!matched(&db, begin(&db, A, 42, 102).await, 0.96).await);
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope(), Mode::Blacklist, owner, 2)
                .await
                .unwrap()
        );
        assert_eq!(automatic_teach(&db).await, Some((id, 0.85)));
        let strong = begin(&db, A, 42, 104).await;
        assert!(
            db.save_kick_teaching(&scope(), strong, offer("！"), 0.99, 105, None)
                .await
                .unwrap()
        );
        assert!(!independent(&db, begin(&db, A, 42, 106).await, 0.97).await);
        assert_eq!(automatic_teach(&db).await, Some((id, 0.99)));
        release(&db, A, 42, 108).await;
        assert!(db.teaching_samples(&scope()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn removing_an_anchor_only_retracts_dependent_sources_across_restarts() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("mixed.sqlite");
        let db = Db::open(&path).await.unwrap();
        let owner = anchor(&db, Mode::Blacklist, 1, None).await;
        assert!(matched(&db, begin(&db, A, 42, 100).await, 0.97).await);
        assert!(independent(&db, begin(&db, A, 43, 101).await, 0.90).await);
        assert!(independent(&db, begin(&db, B, 43, 102).await, 0.85).await);
        let (id, _) = automatic_teach(&db).await.unwrap();
        db.close().await.unwrap();
        let db = Db::open(&path).await.unwrap();
        assert!(
            db.teaching_change()
                .await
                .remove_teaching_pair(&scope(), owner, 2)
                .await
                .unwrap()
        );
        assert_eq!(automatic_teach(&db).await, Some((id, 0.90)));
        release(&db, A, 43, 105).await;
        assert_eq!(automatic_teach(&db).await, Some((id, 0.85)));
        release(&db, B, 43, 106).await;
        assert!(db.teaching_samples(&scope()).await.unwrap().is_empty());
    }

    #[test]
    fn legacy_source_upgrade_preserves_anchor_requirements_and_is_idempotent() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE kick_teaching_sources (
                sample_id INTEGER NOT NULL, account TEXT NOT NULL, at INTEGER NOT NULL, score REAL NOT NULL,
                PRIMARY KEY(sample_id,account)
             ) WITHOUT ROWID;
             INSERT INTO kick_teaching_sources VALUES (1,'a',100,0.60),(1,'b',101,0.97),(1,'c',102,0.98);",
        )
        .unwrap();
        crate::db::migrate::apply(&mut conn).unwrap();
        conn.execute(
            "INSERT INTO kick_teaching_sources(sample_id,account,at,score,source_tier,rapid_edit)
             VALUES (1,'d',103,0.87,1,1)",
            [],
        )
        .unwrap();
        crate::db::migrate::apply(&mut conn).unwrap();
        let copies: i64 = conn
            .query_row(
                "SELECT count(*) FROM kick_teaching_sources WHERE copy_anchor IS NOT NULL OR copy_score IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(copies, 0);
        let rows = conn
            .prepare("SELECT at,source_tier,rapid_edit FROM kick_teaching_sources ORDER BY at")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, bool>(2)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            rows,
            [(100, 0, false), (101, 0, false), (102, 2, false), (103, 1, true)]
        );
    }

    #[tokio::test]
    async fn matched_teaching_requires_an_owner_anchor_and_never_writes_a_blacklist() {
        let db = Db::open(":memory:").await.unwrap();
        let job = begin(&db, A, 42, 100).await;
        assert!(offer("").corroborates(&offer("！")));
        assert_ne!(offer("").identity(), offer("！").identity());
        assert!(!matched(&db, job, 0.8).await);
        let other = Scope {
            admin: -100888,
            ..scope()
        };
        db.teaching_change()
            .await
            .save_teaching(&other, Mode::Blacklist, 1, 90, offer(""), None)
            .await
            .unwrap();
        assert!(!matched(&db, job, 0.8).await);
        anchor(&db, Mode::Teach, 2, Some(0.979)).await;
        assert!(!matched(&db, job, 0.8).await);
        anchor(&db, Mode::Blacklist, 3, None).await;
        for score in [f32::NAN, f32::INFINITY, 0.599, 0.98, 1.0] {
            assert!(!matched(&db, job, score).await);
        }
        assert!(matched(&db, job, 0.60).await);
        assert!(!matched(&db, job, 0.60).await);
        let rows = db.teaching_samples(&scope()).await.unwrap();
        let automatic: Vec<_> = rows.iter().filter(|row| row.command_id == 0).collect();
        assert_eq!(automatic.len(), 1);
        assert_eq!((automatic[0].mode, automatic[0].score), (Mode::Teach, Some(0.60)));
        assert_eq!(automatic[0].signature.identity(), offer("！").identity());
        release(&db, A, 42, 105).await;
        assert!(automatic_teach(&db).await.is_none());
        assert!(!matched(&db, job, 0.90).await);
    }

    #[tokio::test]
    async fn automatic_pairs_and_standalone_destinations_cannot_seed_matched_teaching() {
        let db = Db::open(":memory:").await.unwrap();
        let strong = begin(&db, A, 42, 100).await;
        assert!(
            db.save_kick_teaching(&scope(), strong, offer(""), 1.0, 101, None)
                .await
                .unwrap()
        );
        let job = begin(&db, B, 43, 102).await;
        assert!(!matched(&db, job, 0.97).await);
        for (command, text) in [(2, "@example_seller"), (3, "ordinary chat")] {
            let sample = Signature::build(
                b"test",
                &Authored {
                    text: text.to_owned(),
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();
            db.teaching_change()
                .await
                .save_teaching(&scope(), Mode::Blacklist, command, 90, sample.clone(), None)
                .await
                .unwrap();
            assert!(
                !db.save_matched_teaching(&scope(), job, sample, 0.95, 103, None)
                    .await
                    .unwrap()
            );
        }
        assert!(!matched(&db, job, 0.97).await);
    }

    fn ban_settings() -> Settings {
        Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222"),
            ("SHARED_CONFIRMATION_GROUPS", "-100111,-100222"),
            ("MODERATION_MODE", "enforce"),
            ("LLM_MODE", "assist"),
            ("LLM_PROVIDER", "gemini"),
            ("LLM_BAN_CHAT_IDS", "-100111"),
        ])
        .unwrap()
    }

    #[tokio::test]
    async fn withdrawing_the_last_strong_source_downgrades_the_same_id_before_enforcement() {
        let db = Db::open(":memory:").await.unwrap();
        let settings = ban_settings();
        assert_eq!(scope().key(), Scope::source(&settings, A).unwrap().key());
        anchor(&db, Mode::Teach, 1, Some(0.98)).await;
        assert!(matched(&db, begin(&db, B, 44, 100).await, 0.63).await);
        assert!(matched(&db, begin(&db, B, 43, 101).await, 0.85).await);
        let (id, score) = automatic_teach(&db).await.unwrap();
        assert_eq!(score, 0.85);
        let strong = begin(&db, A, 42, 102).await;
        assert!(
            db.save_kick_teaching(&scope(), strong, offer("！"), 0.99, 103, None)
                .await
                .unwrap()
        );
        assert!(!matched(&db, begin(&db, A, 42, 104).await, 0.95).await);
        assert_eq!(automatic_teach(&db).await, Some((id, 0.99)));
        {
            let _guard = db.teaching_guard.read().await;
            assert!(db.teaching_ban_active(&settings, A, id).await);
            assert!(!db.teaching_ban_active(&settings, B, id).await);
        }
        release(&db, A, 42, 106).await;
        assert_eq!(automatic_teach(&db).await, Some((id, 0.85)));
        {
            let _guard = db.teaching_guard.read().await;
            assert!(!db.teaching_ban_active(&settings, A, id).await);
        }
        release(&db, B, 43, 107).await;
        assert_eq!(automatic_teach(&db).await, Some((id, 0.63)));
        release(&db, B, 44, 108).await;
        assert_eq!(automatic_teach(&db).await, None);
    }

    #[tokio::test]
    async fn delayed_unban_keeps_a_newer_same_tier_observation_even_with_a_lower_score() {
        let db = Db::open(":memory:").await.unwrap();
        let first = begin(&db, A, 42, 100).await;
        assert!(save(&db, first, 0.99, 101).await);
        let second = begin(&db, A, 42, 105).await;
        assert!(save(&db, second, 0.98, 106).await);
        release(&db, A, 42, 102).await;
        assert_eq!(db.teaching_samples(&scope()).await.unwrap().len(), 2);
        assert_eq!(automatic_teach(&db).await.unwrap().1, 0.98);
        release(&db, A, 42, 107).await;
        assert!(db.teaching_samples(&scope()).await.unwrap().is_empty());

        anchor(&db, Mode::Blacklist, 1, None).await;
        assert!(matched(&db, begin(&db, A, 42, 110).await, 0.87).await);
        assert!(matched(&db, begin(&db, A, 42, 115).await, 0.76).await);
        release(&db, A, 42, 112).await;
        assert_eq!(automatic_teach(&db).await.unwrap().1, 0.76);
    }

    #[tokio::test]
    async fn removing_the_last_anchor_retires_weak_sources_hidden_by_a_strong_score() {
        let db = Db::open(":memory:").await.unwrap();
        let blacklist = anchor(&db, Mode::Blacklist, 1, None).await;
        let owner_teach = anchor(&db, Mode::Teach, 2, Some(0.98)).await;
        let weak = begin(&db, A, 42, 100).await;
        assert!(matched(&db, weak, 0.75).await);
        let (id, _) = automatic_teach(&db).await.unwrap();
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope(), Mode::Blacklist, blacklist, 501)
                .await
                .unwrap()
        );
        assert_eq!(automatic_teach(&db).await, Some((id, 0.75)));
        let strong = begin(&db, B, 43, 102).await;
        assert!(
            db.save_kick_teaching(&scope(), strong, offer("！"), 1.0, 103, None)
                .await
                .unwrap()
        );
        let pending = begin(&db, A, 44, 104).await;
        let independent = begin(&db, B, 45, 104).await;
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope(), Mode::Teach, owner_teach, 502)
                .await
                .unwrap()
        );
        assert_eq!(automatic_teach(&db).await, Some((id, 1.0)));
        release(&db, B, 43, 105).await;
        assert!(db.teaching_samples(&scope()).await.unwrap().is_empty());
        anchor(&db, Mode::Blacklist, 3, None).await;
        assert!(!matched(&db, pending, 0.9).await);
        assert!(
            db.save_kick_teaching(&scope(), independent, offer("！"), 0.99, 106, None)
                .await
                .unwrap()
        );
        release(&db, B, 45, 107).await;
        let later = begin(&db, A, 44, 107).await;
        assert!(matched(&db, later, 0.9).await);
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
    async fn only_a_current_rapid_duplicate_of_the_same_subject_can_supply_context() {
        for scenario in [
            "valid",
            "other_chat",
            "other_user",
            "same_message",
            "nested",
            "plain",
            "edited",
            "legit",
        ] {
            let db = Db::open(":memory:").await.unwrap();
            let history = History::default();
            let (settings, message, mut primary) = original(&history);
            assert!(primary.rapid_duplicate.is_none());
            let chat = if scenario == "other_chat" { B } else { A };
            let user = if scenario == "other_user" { 43 } else { 42 };
            let mut raw = message.raw;
            raw["message_id"] = json!(if scenario == "same_message" { 17 } else { 18 });
            raw["chat"]["id"] = json!(chat);
            raw["from"]["id"] = json!(user);
            let item = history.reply(&settings, &Message::from_raw(raw.clone()), 100).unwrap();
            let mut copy = history.version(chat, user, &item);
            assert!(copy.current());
            copy.rapid_edit = scenario != "plain";
            if scenario == "nested" {
                copy.rapid_duplicate = Some(Box::new(primary.clone()));
            }
            primary.rapid_duplicate = Some(Box::new(copy));
            let job = begin(&db, A, 42, 100).await;
            if scenario == "edited" {
                raw["edit_date"] = json!(101);
                history.invalidate_edit(&settings, &Message::from_raw(raw), 101);
            } else if scenario == "legit" {
                db.call(|conn| {
                    conn.execute(
                        "INSERT INTO cases(chat_id,user_id,message_id,revision,score,reasons,action,state,created_at)
                         VALUES(?,42,18,1,0,'[]','review','legit',101)",
                        [A],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
            }
            let material = Signature::fixture();
            assert!(
                db.save_kick_teaching(&scope(), job, material.clone(), 0.99, 102, Some(primary))
                    .await
                    .unwrap(),
                "{scenario}: a rejected duplicate must not veto an eligible primary"
            );
            assert_eq!(
                db.has_rapid_edit(&scope(), &material).await.unwrap(),
                scenario == "valid",
                "{scenario}"
            );
        }
    }

    #[tokio::test]
    async fn a_current_rapid_duplicate_never_authorizes_an_invalid_primary() {
        let db = Db::open(":memory:").await.unwrap();
        let history = History::default();
        let (settings, message, mut primary) = original(&history);
        let mut raw = message.raw.clone();
        raw["message_id"] = json!(18);
        let item = history.reply(&settings, &Message::from_raw(raw), 100).unwrap();
        let mut copy = history.version(A, 42, &item);
        copy.rapid_edit = true;
        primary.rapid_duplicate = Some(Box::new(copy.clone()));
        let job = begin(&db, A, 42, 100).await;
        let mut edit = message.raw;
        edit["edit_date"] = json!(101);
        history.invalidate_edit(&settings, &Message::from_raw(edit), 101);
        assert!(copy.current());
        assert!(!primary.current());
        assert!(
            !db.save_kick_teaching(&scope(), job, Signature::fixture(), 0.99, 102, Some(primary))
                .await
                .unwrap()
        );
        assert!(db.teaching_samples(&scope()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn rapid_edit_context_follows_only_the_flagged_source_across_replay_restart_and_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rapid.sqlite");
        let db = Db::open(&path).await.unwrap();
        let scope = scope();
        let history = History::default();
        let (_, _, mut version) = original(&history);
        version.rapid_edit = true;
        let flagged = begin(&db, A, 42, 100).await;
        let plain = begin(&db, B, 43, 101).await;
        assert!(independent(&db, plain, 0.96).await);
        assert!(!db.has_rapid_edit(&scope, &offer("！")).await.unwrap());
        for expected in [true, false] {
            assert_eq!(
                db.save_independent_teaching(&scope, flagged, offer("！"), 0.88, 103, Some(version.clone()))
                    .await
                    .unwrap(),
                expected
            );
        }
        let before = automatic_teach(&db).await.unwrap();
        assert_eq!(before.1, 0.96);
        assert!(db.has_rapid_edit(&scope, &offer("！")).await.unwrap());
        assert!(db.has_rapid_edit(&scope, &offer("")).await.unwrap());
        assert!(!db.has_rapid_edit(&scope, &Signature::fixture()).await.unwrap());
        assert!(
            !db.has_rapid_edit(
                &Scope {
                    admin: -100888,
                    ..scope.clone()
                },
                &offer("")
            )
            .await
            .unwrap()
        );
        db.call(|conn| {
            let counts: (i64, i64) = conn.query_row(
                "SELECT count(*),sum(rapid_edit) FROM kick_teaching_sources",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(counts, (2, 1));
            Ok(())
        })
        .await
        .unwrap();
        db.close().await.unwrap();
        let db = Db::open(&path).await.unwrap();
        assert!(db.has_rapid_edit(&scope, &offer("")).await.unwrap());
        release(&db, A, 42, 105).await;
        assert_eq!(automatic_teach(&db).await, Some(before));
        assert!(!db.has_rapid_edit(&scope, &offer("！")).await.unwrap());
        assert!(!db.has_rapid_edit(&scope, &offer("")).await.unwrap());
    }

    #[tokio::test]
    async fn rapid_edit_metadata_never_attaches_to_a_standalone_route() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = scope();
        let history = History::default();
        let (_, _, mut version) = original(&history);
        version.rapid_edit = true;
        let job = begin(&db, A, 42, 100).await;
        let route = Signature::build(
            b"test",
            &Authored {
                text: "@example_seller".into(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        for signature in [offer(""), route.clone()] {
            assert!(
                db.save_kick_teaching(&scope, job, signature, 0.99, 101, Some(version.clone()))
                    .await
                    .unwrap()
            );
        }
        assert!(db.has_rapid_edit(&scope, &offer("")).await.unwrap());
        assert!(!db.has_rapid_edit(&scope, &route).await.unwrap());
        let samples = db.teaching_samples(&scope).await.unwrap();
        assert_eq!(samples.len(), 4);
        assert!(
            samples
                .iter()
                .all(|s| s.rapid_edit != s.signature.same_material(&route))
        );
        let id = samples.iter().filter(|s| s.rapid_edit).map(|s| s.id).max().unwrap();
        assert!(
            db.teaching_change()
                .await
                .remove_teaching_pair(&scope, id, 600)
                .await
                .unwrap()
        );
        assert!(!db.has_rapid_edit(&scope, &offer("")).await.unwrap());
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
                .remove_teaching(&scope, Mode::Teach, id, 501)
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
