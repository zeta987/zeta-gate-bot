//! The maintenance importer can reuse only the original, unexpired Gemini verdict.
use super::{Db, DbError, teaching::import_copy_teaching};
use crate::clock::{Clock, SystemClock};
use crate::judge::{self, KickContext};
use crate::teaching::{MATCH_FLOOR, Original, Scope, Signature};
use rusqlite::{Connection, OptionalExtension, params};

#[derive(Clone, PartialEq)]
pub(crate) struct ConfirmedReview {
    pub user: i64,
    chat: i64,
    admin: i64,
    card: i64,
    at: i64,
    features: Vec<&'static str>,
}

pub(super) fn confirmed(
    conn: &Connection,
    chat: i64,
    admin: i64,
    card: i64,
    bio: &str,
) -> rusqlite::Result<Option<ConfirmedReview>> {
    if chat >= 0 || card <= 0 || admin >= 0 || bio.trim().is_empty() {
        return Ok(None);
    }
    let mut statement = conn.prepare(
                "SELECT k.secret,f.bio_hmac,f.has_username,f.is_premium,f.pchat_flags,json_extract(s.flags,'$[0]'),s.user_id,s.decided_at
                 FROM sessions s
                 JOIN learner_member_features f ON f.chat_id=s.chat_id AND f.user_id=s.user_id AND f.outcome_at=s.decided_at
                 JOIN learner_feature_chat_keys k ON k.chat_id=s.chat_id
                 JOIN bans b ON b.chat_id=s.chat_id AND b.user_id=s.user_id AND b.banned_at=s.decided_at
                 WHERE s.chat_id=? AND s.kind='direct' AND s.status='failed' AND s.reason='admin:' || b.by_id
                   AND json_valid(s.flags) AND json_extract(s.flags,'$[1]')=? AND json_extract(s.flags,'$[2]')=?
                   AND f.outcome='admin_kick' AND f.reversed_at IS NULL AND f.profile_fetch_kind='outcome'
                   AND f.profile_fetched_at BETWEEN f.outcome_at AND f.outcome_at+60
                   AND json_extract(f.join_control_profile,'$.bio_flags') IS NOT NULL AND f.bio_hmac IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM member_joins j WHERE j.chat_id=s.chat_id AND j.user_id=s.user_id
                                   AND j.joined_at>s.decided_at) LIMIT 2",
            )?;
    let mut rows = statement.query(rusqlite::params![chat, admin.to_string(), card.to_string()])?;
    let Some(row) = rows.next()? else { return Ok(None) };
    let key: Vec<u8> = row.get(0)?;
    if crate::learner_features::hashed(&key, b"bio", bio.trim()) != row.get::<_, String>(1)? {
        return Ok(None);
    }
    let mut flags = Vec::new();
    if row.get::<_, Option<bool>>(2)? == Some(true) {
        flags.push("has_username");
    }
    if row.get::<_, Option<bool>>(3)? == Some(true) {
        flags.push("premium");
    }
    let kind: String = row.get(5)?;
    if kind.starts_with("status:") || kind.starts_with("sample:") && kind.matches(':').count() == 2 {
        flags.push("emoji_status");
    }
    if row.get::<_, Option<i64>>(4)?.unwrap_or_default() & 1 != 0 {
        flags.push("personal_channel");
    }

    let review = ConfirmedReview {
        user: row.get(6)?,
        at: row.get(7)?,
        chat,
        admin,
        card,
        features: flags,
    };
    Ok(rows.next()?.is_none().then_some(review))
}

impl ConfirmedReview {
    pub(crate) fn context(&self, matched: bool) -> KickContext {
        KickContext {
            scope: crate::gate::verifier::digest(&format!("review-recheck:{}:{}", self.chat, self.card)),
            is_bio: true,
            owner_copy_match: matched,
            account_features: self.features.clone(),
            ..Default::default()
        }
    }

    /// Revalidate the case, generation and cached input under the same writer as the Teach insertion.
    /// Never accept a score from the command line or fall back to a new provider request.
    pub(crate) async fn teach_cached(
        self,
        db: &Db,
        scope: &Scope,
        prepared: &crate::spam::Prepared,
        (signature, owner): (Signature, i64),
        cut: f32,
        apply: bool,
    ) -> Result<Option<(f32, bool)>, DbError> {
        if scope.admin != self.admin || !scope.chats.contains(&self.chat) {
            return Ok(None);
        }
        let Some(key) = judge::guard::cached_profile_key(prepared, &self.context(true)) else {
            return Ok(None);
        };
        let pool = scope.clone();
        let bio = prepared.original.clone();
        db.teaching_change()
            .await
            .change_teaching(scope, move |conn, scope_key| {
                let now = SystemClock.unix_seconds();
                if confirmed(conn, self.chat, self.admin, self.card, &bio)?.as_ref() != Some(&self) {
                    return Ok(None);
                }
                let score: Option<f32> = conn
                    .query_row(
                        "SELECT j.p FROM judge_cache j JOIN teaching_samples s ON s.scope=?1 AND s.id=?2
                         WHERE j.key=?3 AND j.provider='gemini' AND j.created_at BETWEEN ?4 AND ?5
                           AND j.expires_at>?5 AND s.command_id>0 AND s.created_at<=j.created_at",
                        params![scope_key, owner, key, self.at, now],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(p) = score.filter(|p| (cut.max(MATCH_FLOOR)..=1.0).contains(p)) else {
                    return Ok(None);
                };
                // A preview must exercise clearance, replay and owner checks as well.
                if !apply {
                    conn.execute_batch("SAVEPOINT preview_copy")?;
                }
                let original = Original::new(
                    &crate::model::Authored {
                        text: bio,
                        ..Default::default()
                    },
                    signature.format,
                    true,
                );
                let stored = import_copy_teaching(
                    conn,
                    &pool,
                    (self.chat, self.user, self.at),
                    &signature,
                    original.as_ref(),
                    (p, owner),
                    now,
                )?;
                if !apply {
                    conn.execute_batch("ROLLBACK TO preview_copy; RELEASE preview_copy")?;
                    if !stored {
                        return Ok(None);
                    }
                }
                Ok(Some((p, apply && stored)))
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::judge::CachedVerdict, model::Authored, spam, teaching::Mode};

    #[tokio::test]
    async fn importing_a_verified_profile_requires_its_exact_cached_verdict_and_cannot_replay() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = Scope {
            admin: -100222,
            chats: vec![-100333, -100111],
        };
        let old = "徵集高清照片，每張報價伍拾元 https://example.org/old";
        let bio = old.replace("/old", "/new");
        db.seed_confirmed_profile(&bio).await;
        let key = db.teaching_key(&scope, 5).await.unwrap();
        let old = Authored {
            text: old.into(),
            ..Default::default()
        };
        let anchor = Signature::build(&key, &old, None, None).unwrap();
        let (owner, _) = db
            .teaching_change()
            .await
            .save_teaching(&scope, Mode::Blacklist, 3, 5, anchor, None)
            .await
            .unwrap()
            .unwrap();
        let review = db
            .confirmed_review(-100111, scope.admin, 8, bio.clone())
            .await
            .unwrap()
            .unwrap();
        let prepared = spam::prepare(&Authored {
            text: bio.clone(),
            ..Default::default()
        });
        let candidate = crate::bot::rotated_bio_sample(&db, &scope, &bio, &Default::default(), 30)
            .await
            .unwrap();
        assert_eq!(candidate.1, owner);
        let run = |cut, apply| {
            review
                .clone()
                .teach_cached(&db, &scope, &prepared, candidate.clone(), cut, apply)
        };
        let cache = |matched| judge::guard::cached_profile_key(&prepared, &review.context(matched)).unwrap();
        let verdict = CachedVerdict { p: 0.78, spam: true };
        let now = SystemClock.unix_seconds();
        db.judge_cache_put(vec![cache(false)], "gemini", verdict, now, 600)
            .await
            .unwrap();
        assert_eq!(run(0.60, true).await.unwrap(), None);
        db.judge_cache_put(vec![cache(true)], "gemini", verdict, now - 10, 1)
            .await
            .unwrap();
        assert_eq!(run(0.60, true).await.unwrap(), None);
        db.judge_cache_put(vec![cache(true)], "gemini", verdict, now, 600)
            .await
            .unwrap();
        assert_eq!(run(0.80, true).await.unwrap(), None);
        assert_eq!(run(0.60, false).await.unwrap(), Some((0.78, false)));
        assert_eq!(db.teaching_samples(&scope).await.unwrap().len(), 1);
        assert_eq!(
            db.call(
                |conn| conn.query_row("SELECT count(*) FROM teaching_auto_originals", [], |r| r
                    .get::<_, i64>(0))
            )
            .await
            .unwrap(),
            0
        );
        assert_eq!(run(0.60, true).await.unwrap(), Some((0.78, true)));
        assert!(run(0.60, false).await.unwrap().is_none());
        assert_eq!(run(0.60, true).await.unwrap(), Some((0.78, false)));
        let active = db.teaching_samples(&scope).await.unwrap();
        assert_eq!(active.len(), 2);
        let stored = db.teaching_original(&scope, active[0].id).await.unwrap().unwrap();
        assert_eq!(stored.kind, "bio");
        assert_eq!(stored.body, bio);
        assert!(
            active
                .iter()
                .any(|s| s.mode == Mode::Teach && s.copy_source && s.score == Some(0.78))
        );
        db.call(|conn| conn.execute("UPDATE bans SET banned_at=23", []))
            .await
            .unwrap();
        assert!(run(0.60, true).await.unwrap().is_none());
    }
}
