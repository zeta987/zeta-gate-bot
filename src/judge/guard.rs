//! Per-provider protection around every call: cache, breaker, daily budget and timeout.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use xxhash_rust::xxh3::xxh3_128;

use super::prompt::{Evidence, cache_texts};
use super::provider::{Answer, BoxFuture, Failure, Provider};
use super::{Cuts, JudgeInput, Supplement, gemini};
use crate::clock::Clock;
use crate::db::Db;
use crate::db::judge::CachedVerdict;

/// Consecutive failures that open the breaker.
pub const BREAKER_THRESHOLD: u32 = 5;
/// How long an open breaker rejects calls.
pub const BREAKER_OPEN_SECS: i64 = 10 * 60;
/// Cache lifetime of a verdict at or above the review cut.
pub const SPAM_TTL_SECS: i64 = 7 * 86_400;
/// Cache lifetime of a verdict below the review cut.
pub const CLEAN_TTL_SECS: i64 = 86_400;

/// Limits shared by all providers of one judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Deadline of one HTTP call (`LLM_TIMEOUT_MS`).
    pub timeout: Duration,
    /// Outbound calls per UTC day over all providers (`LLM_DAILY_CALLS`).
    pub daily_calls: i64,
}

/// A message prepared once for every provider of a judge.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub evidence: Evidence,
    namespace: &'static str,
    cache_full: String,
    cache_body: Option<String>,
}

impl Prepared {
    pub fn new(evidence: Evidence) -> Self {
        let (cache_full, cache_body) = cache_texts(&evidence);
        Self {
            evidence,
            namespace: "full",
            cache_full,
            cache_body,
        }
    }

    pub(super) fn offer(evidence: Evidence, scope: &str) -> Option<Self> {
        if scope.is_empty() {
            return None;
        }
        // Serialize the exact provider evidence, including both sender fields. Keep the
        // opaque scope out of the prepared input and the provider request.
        let material = serde_json::to_vec(&(scope, &evidence)).expect("serialising judge cache material cannot fail");
        Some(Self {
            evidence,
            namespace: "offer-v1",
            cache_full: hex::encode(Sha256::digest(material)),
            cache_body: None,
        })
    }
}

/// One provider with its cuts, breaker, cache and budget.
pub struct Guard {
    provider: Arc<dyn Provider>,
    cuts: Cuts,
    db: Db,
    clock: Arc<dyn Clock>,
    limits: Limits,
    breaker: Breaker,
}

impl Guard {
    pub fn new(provider: Arc<dyn Provider>, cuts: Cuts, db: Db, clock: Arc<dyn Clock>, limits: Limits) -> Self {
        Self {
            provider,
            cuts,
            db,
            clock,
            limits,
            breaker: Breaker::default(),
        }
    }

    pub fn name(&self) -> &'static str {
        self.provider.name()
    }

    pub fn cuts(&self) -> Cuts {
        self.cuts
    }

    fn key(&self, namespace: &str, text: &str) -> String {
        let material = format!(
            "{}|{}|{}|{}|{}",
            self.provider.name(),
            self.provider.model(),
            self.provider.prompt_version(),
            namespace,
            text
        );
        format!("{:032x}", xxh3_128(material.as_bytes()))
    }

    /// Cache, then breaker, then budget, then one timed call.
    pub async fn assess(&self, prepared: &Prepared) -> Result<Answer, Failure> {
        let full_key = self.key(prepared.namespace, &prepared.cache_full);
        let body_key = prepared.cache_body.as_deref().map(|body| self.key("body", body));
        self.guarded(full_key, body_key, || self.provider.call(&prepared.evidence))
            .await
    }

    pub(super) async fn assess_teaching(
        &self,
        input: &JudgeInput,
        media: Option<(&'static str, &[u8])>,
    ) -> Option<Result<Answer, Failure>> {
        if self.name() != gemini::NAME
            || (media.is_none() && input.text.trim().is_empty())
            || input.text.chars().count() > 4_096
        {
            return None;
        }
        // Do not build ordinary Evidence: it includes sender history and truncates both
        // text and destinations. Reject an oversized sample instead of judging a prefix.
        let sample = serde_json::json!({"message": input.text, "destinations": input.destinations}).to_string();
        if sample.len() > 64 * 1024 {
            return None;
        }
        let call = self.provider.call_teaching(&sample, media)?;
        let key = serde_json::to_vec(&(
            "teaching-v1",
            self.name(),
            self.provider.model(),
            self.provider.prompt_version(),
            gemini::SUPPLEMENT_VERSION,
            &sample,
            media.map(|(mime, bytes)| (mime, hex::encode(Sha256::digest(bytes)))),
        ))
        .expect("serialising teaching cache material cannot fail");
        Some(self.guarded(hex::encode(Sha256::digest(key)), None, || call).await)
    }

    pub(super) async fn assess_supplement(
        &self,
        input: &JudgeInput,
        supplement: Supplement<'_>,
    ) -> Option<Result<Answer, Failure>> {
        if self.name() != gemini::NAME {
            return None;
        }
        let (scope, media) = match supplement {
            Supplement::Profile { scope } => (scope, None),
            Supplement::Media {
                scope,
                mime_type,
                bytes,
            } => (scope, Some((mime_type, bytes))),
        };
        if scope.is_empty() {
            return None;
        }
        let evidence = Evidence::from_input(input);
        let call = self.provider.call_supplement(&evidence, media)?;
        // A typed tuple separates profile (null) from media and preserves exact evidence,
        // including sender context. Only the digest is persisted and there is no body key.
        let key = serde_json::to_vec(&(
            self.name(),
            self.provider.model(),
            self.provider.prompt_version(),
            gemini::SUPPLEMENT_VERSION,
            scope,
            &evidence,
            media.map(|(mime, bytes)| (mime, hex::encode(Sha256::digest(bytes)))),
        ))
        .expect("serialising judge cache material cannot fail");
        Some(self.guarded(hex::encode(Sha256::digest(key)), None, || call).await)
    }

    async fn guarded<'a>(
        &self,
        full_key: String,
        body_key: Option<String>,
        call: impl FnOnce() -> BoxFuture<'a, Result<Answer, Failure>>,
    ) -> Result<Answer, Failure> {
        let name = self.provider.name();
        let now = self.clock.unix_seconds();
        if let Some((hit, from_body)) = self.cached(&full_key, body_key.as_deref(), now).await {
            // A body-key hit reuses another message's verdict (only its last line differed),
            // so it may raise a message to review but never reach the delete cut on its own.
            let p = if from_body {
                hit.p.min((self.cuts.delete - 0.01).max(self.cuts.review))
            } else {
                hit.p
            };
            tracing::info!(
                provider = name,
                p_spam = p,
                spam = hit.spam,
                from_body,
                "decision judge cache hit"
            );
            return Ok(Answer::Spam(p));
        }
        if !self.breaker.allow(now) {
            tracing::info!(provider = name, reason = "breaker_open", "decision judge call skipped");
            return Err(Failure::BreakerOpen);
        }
        match self.db.judge_reserve_call(name, now, self.limits.daily_calls).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::info!(provider = name, reason = "budget", "decision judge call skipped");
                return Err(Failure::Budget);
            }
            Err(error) => {
                tracing::warn!(provider = name, %error, "decision judge usage table unavailable");
                return Err(Failure::Storage);
            }
        }

        // A caller that drops this future mid-call still counts as a breaker failure.
        let mut pending = Pending {
            breaker: &self.breaker,
            clock: &*self.clock,
            armed: true,
        };
        let started = Instant::now();
        let result = tokio::time::timeout(self.limits.timeout, call())
            .await
            .unwrap_or(Err(Failure::Timeout));
        pending.armed = false;
        let latency_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(Answer::Spam(p)) => {
                self.breaker.success();
                tracing::info!(provider = name, p_spam = p, latency_ms, "decision judge verdict");
                self.store(full_key, body_key, p, now).await;
            }
            Ok(Answer::Refused) => {
                self.breaker.success();
                tracing::info!(
                    provider = name,
                    latency_ms,
                    "decision judge refused or blocked the input"
                );
            }
            Err(failure) => {
                if failure.trips_breaker() && self.breaker.failure(self.clock.unix_seconds()) {
                    tracing::warn!(provider = name, "decision judge breaker opened for 10 minutes");
                }
                tracing::warn!(provider = name, %failure, latency_ms, "decision judge call failed");
            }
        }
        result
    }

    /// Exact matches may return either verdict; the body key (last line removed) only spam.
    /// The flag says whether the hit came from the body key.
    async fn cached(&self, full_key: &str, body_key: Option<&str>, now: i64) -> Option<(CachedVerdict, bool)> {
        let lookups = std::iter::once((full_key, false)).chain(body_key.map(|key| (key, true)));
        for (key, spam_only) in lookups {
            match self.db.judge_cache_get(key.to_owned(), now, spam_only).await {
                Ok(Some(hit)) => return Some((hit, spam_only)),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(provider = self.provider.name(), %error, "decision judge cache read failed");
                    return None;
                }
            }
        }
        None
    }

    async fn store(&self, full_key: String, body_key: Option<String>, p: f32, now: i64) {
        let spam = p >= self.cuts.review;
        let mut keys = vec![full_key];
        if spam {
            keys.extend(body_key);
        }
        let ttl = if spam { SPAM_TTL_SECS } else { CLEAN_TTL_SECS };
        if let Err(error) = self
            .db
            .judge_cache_put(keys, self.provider.name(), CachedVerdict { spam, p }, now, ttl)
            .await
        {
            tracing::warn!(provider = self.provider.name(), %error, "decision judge cache write failed");
        }
    }
}

struct Pending<'a> {
    breaker: &'a Breaker,
    clock: &'a dyn Clock,
    armed: bool,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self.armed && self.breaker.failure(self.clock.unix_seconds()) {
            tracing::warn!("decision judge breaker opened for 10 minutes after cancelled calls");
        }
    }
}

/// Opens for [`BREAKER_OPEN_SECS`] after [`BREAKER_THRESHOLD`] consecutive failures; once that
/// time has passed, one more failure opens it again.
#[derive(Debug, Default)]
struct Breaker {
    state: Mutex<BreakerState>,
}

#[derive(Debug, Default)]
struct BreakerState {
    failures: u32,
    open_until: Option<i64>,
}

impl Breaker {
    fn allow(&self, now: i64) -> bool {
        let mut state = self.state.lock().expect("breaker lock poisoned");
        match state.open_until {
            Some(until) if now < until => false,
            Some(_) => {
                state.open_until = None;
                state.failures = BREAKER_THRESHOLD - 1;
                true
            }
            None => true,
        }
    }

    fn success(&self) {
        *self.state.lock().expect("breaker lock poisoned") = BreakerState::default();
    }

    /// Record a failure; `true` when this one opened the breaker.
    fn failure(&self, now: i64) -> bool {
        let mut state = self.state.lock().expect("breaker lock poisoned");
        state.failures = state.failures.saturating_add(1);
        if state.failures >= BREAKER_THRESHOLD && state.open_until.is_none() {
            state.open_until = Some(now.saturating_add(BREAKER_OPEN_SECS));
            return true;
        }
        false
    }
}
