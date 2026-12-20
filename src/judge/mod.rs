//! Optional decision-AI second opinion (Gemini and OpenAI).
//!
//! The trait and data types connect moderation to the provider adapters.

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};

/// Untrusted assessment data. No separate account identifiers, names or chat titles.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct JudgeInput {
    /// Authored text as sent. Only the OpenAI adapter limits it to 1,000 characters.
    pub text: String,
    /// Previous revision for edits.
    pub previous_text: Option<String>,
    /// Literal targets for Gemini or canonical destination values for the limited input.
    pub destinations: Vec<String>,
    pub hours_since_join: Option<f32>,
    pub group_messages: u32,
}

/// Auxiliary evidence for a single post or profile after a removal.
/// The scope is opaque and local to the cache. Account identifiers, names
/// and previous revisions are excluded from the context.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KickContext {
    pub scope: String,
    pub is_bio: bool,
    /// Complete current bio of the post's author. Absent for a profile subject.
    pub bio: Option<String>,
    pub account_features: Vec<&'static str>,
    pub reply_target: bool,
    pub edited_within_60s: bool,
    pub trusted_edit_pattern: bool,
    /// The selected bio matched an active owner sample. The sample and its ID stay local.
    pub owner_copy_match: bool,
}

/// Additional context for a single Gemini assessment. The opaque, chat-specific scope
/// is local to the cache.
#[derive(Clone, Copy)]
pub enum Supplement<'a> {
    /// The caller supplies the complete current bio.
    Profile { scope: &'a str },
    /// Only after matching an active, manually blocked template with a changed
    /// destination. The input must contain only the complete current bio.
    RotatedProfile { scope: &'a str },
    /// The account currently has an owner-selected emoji status and a visible
    /// contact route in its bio. Supply only the complete current bio.
    StatusProfile { scope: &'a str },
    Media {
        scope: &'a str,
        mime_type: &'static str,
        bytes: &'a [u8],
    },
}

/// The judge's answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum JudgeOutcome {
    /// A calibrated spam probability in [0, 1].
    Verdict { provider: String, p_spam: f32 },
    /// The provider refused or a safety filter blocked the input: route to admin review.
    Refused { provider: String },
    /// Timeout, transport error, rate limit, budget exhausted or breaker open: rules decide.
    NoOpinion { reason: String },
}

/// A decision-AI provider or a combination of providers.
pub trait Judge: Send + Sync + 'static {
    fn assess<'a>(&'a self, input: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>>;

    /// Use the original revision only for Gemini. Other judges retain their usual input and scope.
    fn assess_revision<'a>(
        &'a self,
        input: &'a JudgeInput,
        _original: &'a JudgeInput,
        offer_scope: Option<&'a str>,
    ) -> provider::BoxFuture<'a, JudgeOutcome> {
        match offer_scope {
            Some(scope) => self.assess_offer(input, scope),
            None => self.assess(input),
        }
    }

    /// Score only the selected post or profile. A judge without this exact
    /// context boundary must abstain instead of using the manual teaching path.
    fn assess_kick<'a>(
        &'a self,
        _input: &'a JudgeInput,
        _context: &'a KickContext,
        _media: Option<(&'static str, &'a [u8])>,
    ) -> provider::BoxFuture<'a, JudgeOutcome> {
        Box::pin(std::future::ready(JudgeOutcome::NoOpinion {
            reason: "kick assessment unsupported".into(),
        }))
    }

    /// One owner-selected sample after command removal. Only its current text, explicit
    /// destinations and optional attachment may be sent, and only to a Gemini primary.
    fn assess_teaching<'a>(
        &'a self,
        _input: &'a JudgeInput,
        _media: Option<(&'static str, &'a [u8])>,
    ) -> provider::BoxFuture<'a, JudgeOutcome> {
        Box::pin(std::future::ready(JudgeOutcome::NoOpinion {
            reason: "teaching samples unsupported".into(),
        }))
    }

    /// Opted-in commercial offers require an exact, chat-scoped verdict. A judge without
    /// this cache boundary must abstain, even if it can assess ordinary messages.
    fn assess_offer<'a>(&'a self, _input: &'a JudgeInput, _scope: &'a str) -> provider::BoxFuture<'a, JudgeOutcome> {
        Box::pin(std::future::ready(JudgeOutcome::NoOpinion {
            reason: "scoped offer assessment unsupported".into(),
        }))
    }

    /// Supplemental evidence must never fall back to the ordinary text path.
    fn assess_supplement<'a>(
        &'a self,
        _input: &'a JudgeInput,
        _supplement: Supplement<'a>,
    ) -> provider::BoxFuture<'a, JudgeOutcome> {
        Box::pin(std::future::ready(JudgeOutcome::NoOpinion {
            reason: "supplemental evidence unsupported".into(),
        }))
    }

    /// The full carrier view may use a judge that keeps its state independent of authored messages.
    fn assess_carrier<'a>(&'a self, _input: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
        Box::pin(std::future::ready(JudgeOutcome::NoOpinion {
            reason: "carrier view has no independent judge".into(),
        }))
    }
}

// ---- Adapters and wiring.

pub mod combine;
pub mod gemini;
pub mod guard;
pub mod openai;
pub mod prompt;
pub mod provider;

use std::sync::Arc;
use std::time::Duration;

use crate::clock::Clock;
use crate::config::{LlmCombine, LlmMode, LlmProvider, Settings};
use crate::db::Db;

use self::combine::{Fallback, Single};
use self::guard::{Guard, Limits};
use self::provider::Provider;

/// Operating cuts on a verdict's `p_spam`: delete at or above `delete`, clean below `review`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cuts {
    pub delete: f32,
    pub review: f32,
}

impl Cuts {
    /// The provider's default cuts without any primary overrides.
    pub fn vendor_default(provider: LlmProvider) -> Self {
        let (delete, review) = provider.default_cuts();
        Self { delete, review }
    }
}

/// The cuts for the provider named in a [`JudgeOutcome::Verdict`]: the configured
/// `LLM_DELETE_THRESHOLD` / `LLM_REVIEW_THRESHOLD` for the primary, the provider's defaults for the
/// fallback, `None` for any other name.
pub fn cuts_for(settings: &Settings, provider: &str) -> Option<Cuts> {
    if provider == settings.llm_provider.name() {
        return Some(Cuts {
            delete: settings.llm_delete_threshold,
            review: settings.llm_review_threshold,
        });
    }
    settings
        .llm_fallback_provider
        .filter(|fallback| fallback.name() == provider)
        .map(Cuts::vendor_default)
}

/// Per-call deadline from `LLM_TIMEOUT_MS`, kept within 1 ms to 60 s.
pub fn call_timeout(settings: &Settings) -> Duration {
    Duration::from_millis(settings.llm_timeout_ms.clamp(1, 60_000) as u64)
}

/// Upper bound for one `assess` call, for callers that add their own timeout: one call per
/// provider (primary, then fallback) plus a small margin for the cache and usage queries.
pub fn assess_deadline(settings: &Settings) -> Duration {
    let calls = 1 + u32::from(settings.llm_fallback_provider.is_some());
    call_timeout(settings) * calls + Duration::from_millis(250)
}

fn adapter(settings: &Settings, provider: LlmProvider, http: &reqwest::Client) -> Option<Arc<dyn Provider>> {
    match provider {
        LlmProvider::OpenAi => {
            let key = settings.openai_api_key.as_deref()?;
            openai::OpenAi::new(http.clone(), openai::BASE_URL, key).map(|p| Arc::new(p) as Arc<dyn Provider>)
        }
        LlmProvider::Gemini => {
            let key = settings.gemini_api_key.as_deref()?;
            gemini::Gemini::new(http.clone(), gemini::BASE_URL, key).map(|p| Arc::new(p) as Arc<dyn Provider>)
        }
    }
}

/// Build the configured judge. `None` (logged) when `LLM_MODE=off` or the primary provider's
/// key is missing or unusable; a fallback without a usable key is dropped with a warning.
pub fn build(settings: &Settings, db: Db, clock: Arc<dyn Clock>, http: reqwest::Client) -> Option<Arc<dyn Judge>> {
    if settings.llm_mode == LlmMode::Off {
        return None;
    }
    let primary = settings.llm_provider;
    let Some(primary_adapter) = adapter(settings, primary, &http) else {
        tracing::warn!(
            provider = primary.name(),
            "LLM_MODE is on but the provider API key is missing or invalid; the decision judge stays off"
        );
        return None;
    };
    if settings.llm_combine != LlmCombine::Single {
        tracing::warn!(
            combine = ?settings.llm_combine,
            "LLM_COMBINE ensembles are not implemented; running a single provider (plus LLM_FALLBACK_PROVIDER)"
        );
    }
    let limits = Limits {
        timeout: call_timeout(settings),
        daily_calls: settings.llm_daily_calls,
    };
    let guard = |adapter: Arc<dyn Provider>| {
        let cuts = cuts_for(settings, adapter.name()).expect("configured providers have cuts");
        Guard::new(adapter, cuts, db.clone(), clock.clone(), limits)
    };
    let fallback = settings.llm_fallback_provider.and_then(|fallback| {
        let adapter = adapter(settings, fallback, &http);
        if adapter.is_none() {
            tracing::warn!(
                provider = fallback.name(),
                "LLM_FALLBACK_PROVIDER key is missing or invalid; running without a fallback"
            );
        }
        adapter
    });
    tracing::info!(
        mode = ?settings.llm_mode,
        provider = primary.name(),
        model = primary_adapter.model(),
        fallback = fallback.as_ref().map(|adapter| adapter.name()),
        fallback_model = fallback.as_ref().map(|adapter| adapter.model()),
        delete = settings.llm_delete_threshold,
        review = settings.llm_review_threshold,
        daily_calls = settings.llm_daily_calls,
        timeout_ms = limits.timeout.as_millis() as u64,
        "decision judge enabled"
    );
    let primary_guard = guard(primary_adapter);
    Some(match fallback {
        Some(secondary) => Arc::new(Fallback::new(primary_guard, guard(secondary))),
        None => Arc::new(Single::new(primary_guard)),
    })
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;
    use crate::clock::TestClock;

    fn settings(pairs: &[(&'static str, &'static str)]) -> Settings {
        let base = [
            ("BOT_TOKEN", "test-token"),
            ("PUBLIC_BASE_URL", "https://example.test"),
            ("CAP_ADMIN_KEY", "test-key"),
        ];
        Settings::from_pairs(base.iter().chain(pairs).copied()).unwrap()
    }

    async fn built(pairs: &[(&'static str, &'static str)]) -> Option<Arc<dyn Judge>> {
        let db = Db::open(":memory:").await.unwrap();
        build(
            &settings(pairs),
            db,
            Arc::new(TestClock::new(UNIX_EPOCH)),
            reqwest::Client::new(),
        )
    }

    #[tokio::test]
    async fn the_judge_is_built_only_when_enabled_with_the_primary_key() {
        let gemini = ("GEMINI_API_KEY", "g-example");
        let openai = ("OPENAI_API_KEY", "sk-example");
        assert!(built(&[gemini, openai]).await.is_none());
        assert!(built(&[("LLM_MODE", "assist")]).await.is_none());
        assert!(built(&[("LLM_MODE", "assist"), openai]).await.is_none());
        assert!(
            built(&[("LLM_MODE", "assist"), ("GEMINI_API_KEY", "bad\nkey")])
                .await
                .is_none()
        );
        assert!(built(&[("LLM_MODE", "shadow"), gemini]).await.is_some());
        assert!(built(&[("LLM_MODE", "assist"), gemini, openai]).await.is_some());
        let invalid_openai_primary = [
            ("LLM_MODE", "assist"),
            ("LLM_PROVIDER", "openai"),
            ("OPENAI_API_KEY", "bad\nkey"),
        ];
        assert!(built(&invalid_openai_primary).await.is_none());
        let fallback_without_key = [
            ("LLM_MODE", "assist"),
            ("LLM_FALLBACK_PROVIDER", "gemini"),
            openai,
            ("LLM_COMBINE", "mean"),
        ];
        assert!(built(&fallback_without_key).await.is_some());
        let gemini_primary = [
            ("LLM_MODE", "assist"),
            ("LLM_PROVIDER", "gemini"),
            ("LLM_FALLBACK_PROVIDER", "openai"),
            openai,
            gemini,
        ];
        assert!(built(&gemini_primary).await.is_some());
    }

    #[test]
    fn verdict_cuts_follow_the_provider_that_answered() {
        let single = settings(&[("LLM_PROVIDER", "openai")]);
        assert_eq!(
            cuts_for(&single, "openai"),
            Some(Cuts {
                delete: 0.72,
                review: 0.60
            })
        );
        assert_eq!(cuts_for(&single, "gemini"), None);
        assert_eq!(cuts_for(&single, "fake"), None);
        let defaults = settings(&[("LLM_DELETE_THRESHOLD", "0.8"), ("LLM_REVIEW_THRESHOLD", "0.5")]);
        assert_eq!(
            cuts_for(&defaults, "gemini"),
            Some(Cuts {
                delete: 0.8,
                review: 0.5
            })
        );
        assert_eq!(cuts_for(&defaults, "openai"), cuts_for(&single, "openai"));
        let fallback = settings(&[("LLM_FALLBACK_PROVIDER", "gemini"), ("LLM_DELETE_THRESHOLD", "0.8")]);
        assert_eq!(
            cuts_for(&fallback, "openai"),
            Some(Cuts {
                delete: 0.8,
                review: 0.60
            })
        );
        assert_eq!(
            cuts_for(&fallback, "gemini"),
            Some(Cuts {
                delete: 0.794_214_2,
                review: 0.60
            })
        );
        assert_eq!(assess_deadline(&single), Duration::from_millis(1_750));
        assert_eq!(assess_deadline(&fallback), Duration::from_millis(3_250));
        assert_eq!(
            call_timeout(&settings(&[("LLM_TIMEOUT_MS", "0")])),
            Duration::from_millis(1)
        );
    }
}
