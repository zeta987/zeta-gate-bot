use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::model::ClientEnv;

use super::sessions::{encode_flags, write_page_token};
use super::{Db, DbError};

pub(super) const REVIEW_WINDOW_SECS: i64 = 600;
const STRIKE_WINDOW_SECS: i64 = 7 * 86400;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RejectionSource {
    ProviderSolution,
    GatePolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapSlot {
    Allowed,
    Inactive,
    Unbound,
    Limit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewClaim {
    Started,
    Busy,
    Inactive,
}

pub struct ReviewRequest<'a> {
    pub reason: &'a str,
    pub flags: &'a [String],
    pub now: i64,
    pub manual: bool,
    pub limit: i64,
    pub timeout: i64,
}

fn append_ip(conn: &Connection, sid: &str, bucket: &str, stage: &str, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO session_ips(sid, bucket, stage, at) VALUES (?, ?, ?, ?)",
        params![sid, bucket, stage, now],
    )?;
    Ok(())
}

pub(super) fn clear_gate_strikes(conn: &Connection, chat: i64, user: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM gate_strikes WHERE chat_id=?1 AND user_id=?2", [chat, user])?;
    conn.execute(
        "UPDATE sessions SET unstarted_timeout_at=NULL
         WHERE chat_id=?1 AND user_id=?2 AND unstarted_timeout_at IS NOT NULL",
        [chat, user],
    )?;
    Ok(())
}

impl Db {
    /// Atomically expire an eligible session and record its strike if no raid overlaps it.
    /// Returns whether a recorded strike was a repeat.
    pub async fn expire_with_gate_strike(&self, sid: &str, at: i64) -> Result<Option<bool>, DbError> {
        let sid = sid.to_owned();
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let member = tx
                .query_row(
                    "UPDATE sessions SET status='expired',decided_at=?2,reason='timeout',unstarted_timeout_at=(
                        SELECT ?2 WHERE NOT EXISTS (
                            SELECT 1 FROM gate_raids AS raid
                            WHERE raid.chat_id=sessions.chat_id AND raid.started_at<=?2
                              AND (raid.ended_at IS NULL OR raid.ended_at>=sessions.created_at)))
                 WHERE sid=?1 AND kind='direct' AND status IN ('pending','review') AND expires_at<=?2
                 RETURNING chat_id,user_id,unstarted_timeout_at IS NOT NULL",
                    params![sid, at],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, bool>(2)?)),
                )
                .optional()?;
            let Some((chat, user, strike)) = member else {
                return Ok(None);
            };
            if !strike {
                tx.commit()?;
                return Ok(Some(false));
            }
            tx.execute(
                "INSERT INTO gate_strikes(sid,chat_id,user_id,at) VALUES(?1,?2,?3,?4)",
                params![sid, chat, user, at],
            )?;
            let repeat = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM gate_strikes
                 WHERE chat_id=?1 AND user_id=?2 AND at>?3 AND at<=?4 AND sid<>?5)",
                params![chat, user, at.saturating_sub(STRIKE_WINDOW_SECS), at, sid],
                |row| row.get(0),
            )?;
            tx.commit()?;
            Ok(Some(repeat))
        })
        .await
    }

    pub async fn clear_gate_strikes(&self, chat: i64, user: i64) -> Result<(), DbError> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            clear_gate_strikes(&tx, chat, user)?;
            tx.commit()
        })
        .await
    }

    /// Store only an already-hashed, session-bound challenge or verification token.
    pub(crate) async fn record_verification_rejection(
        &self,
        sid: &str,
        attempt_key: &str,
        at: i64,
        source: RejectionSource,
    ) -> Result<(), DbError> {
        let sid = sid.to_owned();
        let attempt_key = attempt_key.to_owned();
        self.call(move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO verification_rejections(sid,attempt_key,at,source)
                SELECT sid,?2,CASE WHEN ?4 THEN decided_at ELSE ?3 END,
                    CASE WHEN ?4 THEN 'gate_policy' ELSE 'provider_solution' END
                FROM sessions WHERE sid=?1 AND kind='direct' AND (
                    NOT ?4 AND status='pending' AND created_at<=?3 AND expires_at>?3 OR
                    ?4 AND status='failed' AND reason GLOB 'risk:*' AND decided_at>=created_at AND decided_at<expires_at)",
                params![sid, attempt_key, at, source == RejectionSource::GatePolicy],
            )?;
            Ok(())
        })
        .await
    }
    pub(crate) async fn session_env(&self, sid: &str) -> Result<Option<ClientEnv>, DbError> {
        let sid = sid.to_owned();
        self.call(move |conn| {
            let env: Option<String> = conn
                .query_row("SELECT env FROM session_meta WHERE sid=?", [sid], |row| row.get(0))
                .optional()?
                .flatten();
            Ok(env.and_then(|env| serde_json::from_str(&env).ok()))
        })
        .await
    }

    /// Issue a page token and record the open evidence while the session is still active.
    pub async fn open_page_with_env(
        &self,
        sid: &str,
        token_hash: &str,
        bucket: &str,
        ua: &str,
        env: Option<String>,
        now: i64,
    ) -> Result<bool, DbError> {
        let sid = sid.to_owned();
        let token_hash = token_hash.to_owned();
        let bucket = bucket.to_owned();
        let ua: String = ua.chars().take(300).collect();
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !write_page_token(&tx, &sid, &token_hash, &bucket, &ua, env.as_deref(), Some(now))? {
                return Ok(false);
            }
            append_ip(&tx, &sid, &bucket, "open", now)?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    pub async fn reserve_challenge(&self, sid: &str, bucket: &str, now: i64, limit: i64) -> Result<CapSlot, DbError> {
        let sid = sid.to_owned();
        let bucket = bucket.to_owned();
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let count: Option<i64> = tx
                .query_one(
                    "UPDATE sessions SET challenges=challenges+1 \
                     WHERE sid=? AND status='pending' AND expires_at>? RETURNING challenges",
                    params![sid, now],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(count) = count else {
                return Ok(CapSlot::Inactive);
            };
            let result = if count <= limit {
                append_ip(&tx, &sid, &bucket, "challenge", now)?;
                CapSlot::Allowed
            } else {
                CapSlot::Limit
            };
            tx.commit()?;
            Ok(result)
        })
        .await
    }

    /// Reserve a redeem before forwarding to capd. A repeat with a bound challenge costs another slot.
    pub async fn reserve_redeem(
        &self,
        sid: &str,
        challenge_hash: &str,
        bucket: &str,
        now: i64,
        limit: i64,
    ) -> Result<CapSlot, DbError> {
        let sid = sid.to_owned();
        let challenge_hash = challenge_hash.to_owned();
        let bucket = bucket.to_owned();
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let bound: Option<bool> = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM cap_bindings AS binding \
                       WHERE binding.sid=session.sid AND binding.kind='challenge' AND binding.digest=?1) \
                     FROM sessions AS session WHERE sid=?2 AND status='pending' AND expires_at>?3",
                    params![challenge_hash, sid, now],
                    |row| row.get(0),
                )
                .optional()?;
            match bound {
                None => return Ok(CapSlot::Inactive),
                Some(false) => return Ok(CapSlot::Unbound),
                Some(true) => {}
            }
            let updated = tx.execute(
                "INSERT INTO session_meta (sid, redeems) SELECT ?1, 1 WHERE ?2>0 \
                 ON CONFLICT(sid) DO UPDATE SET redeems=redeems+1 WHERE redeems<?2",
                params![sid, limit],
            )?;
            if updated == 0 {
                return Ok(CapSlot::Limit);
            }
            append_ip(&tx, &sid, &bucket, "redeem", now)?;
            tx.commit()?;
            Ok(CapSlot::Allowed)
        })
        .await
    }

    /// Consume a proof token and record the attempt and IP together.
    pub async fn consume_completion(
        &self,
        sid: &str,
        token_hash: &str,
        bucket: &str,
        now: i64,
    ) -> Result<Option<i64>, DbError> {
        let sid = sid.to_owned();
        let token_hash = token_hash.to_owned();
        let bucket = bucket.to_owned();
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let removed = tx.execute(
                "DELETE FROM cap_bindings WHERE sid=?1 AND digest=?2 AND kind='token' \
                 AND EXISTS(SELECT 1 FROM sessions WHERE sid=?1 AND status='pending' AND expires_at>?3)",
                params![sid, token_hash, now],
            )?;
            if removed == 0 {
                return Ok(None);
            }
            let attempts = tx.query_one(
                "UPDATE sessions SET attempts=attempts+1 WHERE sid=? RETURNING attempts",
                [&sid],
                |row| row.get(0),
            )?;
            append_ip(&tx, &sid, &bucket, "complete", now)?;
            tx.commit()?;
            Ok(Some(attempts))
        })
        .await
    }

    /// Return the largest per-bucket count across all IP buckets touched by this session.
    pub async fn max_recent_redeemers(&self, sid: &str, since: i64) -> Result<i64, DbError> {
        let sid = sid.to_owned();
        self.call(move |conn| {
            conn.query_row(
                "SELECT coalesce(MAX(users), 0) FROM (\
                     SELECT COUNT(DISTINCT session.user_id) AS users \
                     FROM session_ips AS ip JOIN sessions AS session USING(sid) \
                     WHERE ip.bucket IN (SELECT DISTINCT bucket FROM session_ips WHERE sid=?1) \
                       AND ip.stage='redeem' AND ip.at>=?2 \
                     GROUP BY ip.bucket\
                 )",
                params![sid, since],
                |row| row.get(0),
            )
        })
        .await
    }

    /// Admit a pending session to review and reserve its card's chat quota in the same transaction.
    pub async fn begin_review(&self, sid: &str, request: ReviewRequest<'_>) -> Result<ReviewClaim, DbError> {
        let sid = sid.to_owned();
        let ReviewRequest {
            reason,
            flags,
            now,
            manual,
            limit,
            timeout,
        } = request;
        let reason = reason.to_owned();
        let flags = encode_flags(flags)?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let review: Option<(i64, bool)> = tx
                .query_row(
                    "SELECT chat_id, kind='direct' FROM sessions WHERE sid=? AND status='pending' AND expires_at>? \
                     AND (NOT ? OR (page_token_hash IS NOT NULL AND review_requested=0))",
                    params![sid, now, manual],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((chat_id, direct)) = review else {
                return Ok(ReviewClaim::Inactive);
            };
            if direct {
                let count: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM review_prompts WHERE chat_id=? AND at>? AND at<=?",
                    [chat_id, now.saturating_sub(REVIEW_WINDOW_SECS), now],
                    |row| row.get(0),
                )?;
                if count >= limit {
                    return Ok(ReviewClaim::Busy);
                }
                tx.execute("INSERT INTO review_prompts(chat_id, at) VALUES (?, ?)", [chat_id, now])?;
            }
            let status = if direct { "review" } else { "handed_off" };
            let decided_at = (!direct).then_some(now);
            let review_until = (direct && !manual).then_some(now.saturating_add(timeout));
            tx.execute(
                "UPDATE sessions SET status=?, reason=?, flags=?, decided_at=coalesce(?, decided_at), \
                 review_requested=CASE WHEN ? THEN 1 ELSE review_requested END, \
                 expires_at=CASE WHEN ?2='profile_review' THEN ?6 ELSE MAX(expires_at,COALESCE(?6,expires_at)) END WHERE sid=?7",
                params![status, reason, flags, decided_at, manual, review_until, sid],
            )?;
            tx.commit()?;
            Ok(ReviewClaim::Started)
        })
        .await
    }
}
