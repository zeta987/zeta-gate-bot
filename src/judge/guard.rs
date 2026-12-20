//! Per-provider protection around every call: cache, breaker, daily budget and timeout.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;
use xxhash_rust::xxh3::xxh3_128;

use super::prompt::{Evidence, cache_texts};
use super::provider::{Answer, BoxFuture, Failure, Provider};
use super::{Cuts, JudgeInput, KickContext, Supplement, gemini};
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

/// A message prepared for one provider and its cache policy.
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

    pub(super) fn gemini(evidence: Evidence) -> Self {
        let material = serde_json::to_vec(&evidence).expect("serialising judge cache material cannot fail");
        Self {
            evidence,
            namespace: "gemini-full-v1",
            cache_full: exact_key(&material),
            cache_body: None,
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
            cache_full: exact_key(&material),
            cache_body: None,
        })
    }
}

/// Reproduce a Gemini profile key without creating a provider or reserving a
/// call. The complete original bio must match the live assessment.
pub(crate) fn cached_profile_key(prepared: &crate::spam::Prepared, context: &KickContext) -> Option<String> {
    if !context.is_bio || prepared.carrier.is_some() || prepared.original.trim().is_empty() {
        return None;
    }
    let input = JudgeInput {
        text: prepared.original.clone(),
        ..Default::default()
    };
    let (_, material) = Guard::kick_request(
        &input,
        context,
        None,
        gemini::NAME,
        gemini::MODEL,
        gemini::PROMPT_VERSION,
    )?;
    Some(exact_key(&material))
}

fn exact_key(material: &[u8]) -> String {
    hex::encode(Sha256::digest(material))
}

type Assessment = OnceCell<Result<Answer, Failure>>;

/// One provider with its cuts, breaker, cache and budget.
pub struct Guard {
    provider: Arc<dyn Provider>,
    cuts: Cuts,
    db: Db,
    clock: Arc<dyn Clock>,
    limits: Limits,
    breaker: Breaker,
    in_flight: Mutex<HashMap<String, Weak<Assessment>>>,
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
            in_flight: Mutex::default(),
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

    pub(super) async fn assess_kick(
        &self,
        input: &JudgeInput,
        context: &KickContext,
        media: Option<(&'static str, &[u8])>,
    ) -> Option<Result<Answer, Failure>> {
        let (sample, key) = Self::kick_request(
            input,
            context,
            media,
            self.name(),
            self.provider.model(),
            self.provider.prompt_version(),
        )?;
        let call = self.provider.call_kick(&sample, media)?;
        Some(self.assess_exact(key, call).await)
    }

    fn kick_request(
        input: &JudgeInput,
        context: &KickContext,
        media: Option<(&'static str, &[u8])>,
        provider: &str,
        model: &str,
        prompt_version: &str,
    ) -> Option<(String, Vec<u8>)> {
        const FEATURES: [&str; 6] = [
            "display_name_commercial",
            "username_commercial",
            "has_username",
            "premium",
            "emoji_status",
            "personal_channel",
        ];
        if provider != gemini::NAME
            || context.scope.trim().is_empty()
            || context.account_features.len() > FEATURES.len()
            || context
                .account_features
                .iter()
                .any(|feature| !FEATURES.contains(feature))
            || context
                .bio
                .as_deref()
                .is_some_and(|bio| bio.trim().is_empty() || bio.chars().count() > 4096)
            || context.owner_copy_match && !context.is_bio
            || media.is_none() && input.text.trim().is_empty()
            || input.text.chars().count() > 4096
            || context.is_bio && (media.is_some() || !input.destinations.is_empty() || context.bio.is_some())
        {
            return None;
        }
        let sample = serde_json::json!({
            "subject": if context.is_bio { "profile" } else { "post" },
            "message": input.text,
            "destinations": input.destinations,
            "context": {
                "bio": context.bio,
                "account_features": context.account_features,
                "reply_target": context.reply_target,
                "edited_within_60s": context.edited_within_60s,
                "trusted_edit_pattern": context.trusted_edit_pattern,
                "owner_copy_match": context.owner_copy_match,
            },
        })
        .to_string();
        if sample.len() > 64 * 1024 {
            return None;
        }
        let key = serde_json::to_vec(&(
            gemini::KICK_VERSION,
            provider,
            model,
            prompt_version,
            gemini::SUPPLEMENT_VERSION,
            &context.scope,
            &sample,
            media.map(|(mime, bytes)| (mime, hex::encode(Sha256::digest(bytes)))),
        ))
        .expect("serialising kick cache material cannot fail");
        Some((sample, key))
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
        Some(self.assess_exact(key, call).await)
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
            Supplement::RotatedProfile { scope } | Supplement::StatusProfile { scope } => {
                if scope.trim().is_empty()
                    || input.text.trim().is_empty()
                    || input.previous_text.is_some()
                    || !input.destinations.is_empty()
                    || input.hours_since_join.is_some()
                    || input.group_messages != 0
                {
                    return None;
                }
                // The same bio needs a separate verdict for each trusted context.
                let (version, call) = if matches!(supplement, Supplement::StatusProfile { .. }) {
                    (
                        gemini::STATUS_PROFILE_VERSION,
                        self.provider.call_status_profile(&input.text)?,
                    )
                } else {
                    (
                        gemini::ROTATED_PROFILE_VERSION,
                        self.provider.call_rotated_profile(&input.text)?,
                    )
                };
                let key = serde_json::to_vec(&(
                    version,
                    self.name(),
                    self.provider.model(),
                    self.provider.prompt_version(),
                    gemini::SUPPLEMENT_VERSION,
                    scope,
                    &input.text,
                ))
                .expect("serialising profile cache material cannot fail");
                return Some(self.assess_exact(key, call).await);
            }
            Supplement::Media {
                scope,
                mime_type,
                bytes,
            } => (scope, Some((mime_type, bytes))),
        };
        if scope.trim().is_empty() || media.is_none() && input.text.trim().is_empty() {
            return None;
        }
        let evidence = Evidence::from_gemini_input(input);
        let call = self.provider.call_supplement(&evidence, media)?;
        // A typed tuple separates profile (null) from media and preserves exact evidence,
        // including sender context. Only the digest is persisted and there is no body key.
        let key = serde_json::to_vec(&(
            gemini::PROFILE_MEDIA_VERSION,
            self.name(),
            self.provider.model(),
            self.provider.prompt_version(),
            gemini::SUPPLEMENT_VERSION,
            scope,
            &evidence,
            media.map(|(mime, bytes)| (mime, hex::encode(Sha256::digest(bytes)))),
        ))
        .expect("serialising judge cache material cannot fail");
        Some(self.assess_exact(key, call).await)
    }

    // Share only identical provider inputs. Each caller still applies its own
    // authorization, evidence and withdrawal checks after receiving the verdict.
    async fn assess_exact(
        &self,
        material: Vec<u8>,
        call: BoxFuture<'_, Result<Answer, Failure>>,
    ) -> Result<Answer, Failure> {
        let key = exact_key(&material);
        let flight = {
            let mut active = self.in_flight.lock().expect("assessment map poisoned");
            active.retain(|_, cell| cell.strong_count() != 0);
            active.get(&key).and_then(Weak::upgrade).unwrap_or_else(|| {
                let cell = Arc::new(OnceCell::new());
                active.insert(key.clone(), Arc::downgrade(&cell));
                cell
            })
        };
        // Cancellation leaves the cell uninitialized. A remaining caller can
        // take over with its own request. No refusal or error outlives the flight.
        let mut joined = true;
        let answer = *flight
            .get_or_init(|| {
                joined = false;
                self.guarded(key, None, || call)
            })
            .await;
        if joined {
            tracing::info!(provider = self.name(), "decision judge shared in-flight assessment");
        }
        answer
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::TestClock;
    use crate::model::Authored;

    fn profile(raw: &str) -> crate::spam::Prepared {
        crate::spam::prepare(&Authored {
            text: raw.into(),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn cached_profile_key_is_the_live_gemini_key_with_no_provider_budget() {
        let db = Db::open(":memory:").await.unwrap();
        let guard = Guard::new(
            Arc::new(gemini::Gemini::new(reqwest::Client::new(), "offline", "fixture").unwrap()),
            Cuts::vendor_default(crate::config::LlmProvider::Gemini),
            db.clone(),
            Arc::new(TestClock::new(std::time::UNIX_EPOCH)),
            Limits {
                timeout: Duration::from_secs(1),
                daily_calls: 0,
            },
        );
        let context = KickContext {
            scope: "synthetic-scope".into(),
            is_bio: true,
            account_features: vec!["has_username", "premium"],
            owner_copy_match: true,
            ..Default::default()
        };
        let prepared = profile("Alice 代開 VIP 會員 @example_shop");
        let key = cached_profile_key(&prepared, &context).unwrap();
        assert_eq!(key.len(), 64);
        assert_ne!(
            Some(key.clone()),
            cached_profile_key(&profile("Alice 代開 VIP 會員 @example_store"), &context)
        );
        db.judge_cache_put(vec![key], gemini::NAME, CachedVerdict { spam: true, p: 0.93 }, 0, 60)
            .await
            .unwrap();
        let input = JudgeInput {
            text: prepared.original.clone(),
            ..Default::default()
        };
        assert_eq!(
            guard.assess_kick(&input, &context, None).await,
            Some(Ok(Answer::Spam(0.93)))
        );
        for changed in [
            KickContext {
                scope: "different".into(),
                ..context.clone()
            },
            KickContext {
                owner_copy_match: false,
                ..context.clone()
            },
            KickContext {
                account_features: vec!["premium"],
                ..context.clone()
            },
        ] {
            let missing = cached_profile_key(&prepared, &changed).unwrap();
            assert!(db.judge_cache_get(missing, 0, false).await.unwrap().is_none());
            assert_eq!(
                guard.assess_kick(&input, &changed, None).await,
                Some(Err(Failure::Budget))
            );
        }
        assert!(db.judge_usage(0).await.unwrap().is_empty());
    }

    #[test]
    fn cached_profile_key_rejects_other_subjects_and_invalid_context() {
        let profile_only = KickContext {
            scope: "local".into(),
            is_bio: true,
            ..Default::default()
        };
        let prepared = profile("出售會員");
        for invalid in [
            KickContext {
                is_bio: false,
                ..profile_only.clone()
            },
            KickContext {
                scope: String::new(),
                ..profile_only.clone()
            },
            KickContext {
                account_features: vec!["unknown"],
                ..profile_only.clone()
            },
            KickContext {
                bio: Some("@example_shop".into()),
                ..profile_only.clone()
            },
        ] {
            assert!(cached_profile_key(&prepared, &invalid).is_none());
        }
        assert!(cached_profile_key(&profile(" "), &profile_only).is_none());
        let mut carrier = prepared;
        carrier.carrier = Some("contact".into());
        assert!(cached_profile_key(&carrier, &profile_only).is_none());
    }
}
