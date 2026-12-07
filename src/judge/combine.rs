//! Judges built from guarded providers: one provider, or a primary with a fallback.
//!
//! No ensembles: the v2 eval found no combination that beats a single provider.

use super::guard::{Guard, Prepared};
use super::prompt::Evidence;
use super::provider::{Answer, BoxFuture, Failure};
use super::{Judge, JudgeInput, JudgeOutcome};

fn outcome(provider: &str, result: Result<Answer, Failure>) -> JudgeOutcome {
    match result {
        Ok(Answer::Spam(p_spam)) => JudgeOutcome::Verdict {
            provider: provider.to_owned(),
            p_spam,
        },
        Ok(Answer::Refused) => JudgeOutcome::Refused {
            provider: provider.to_owned(),
        },
        Err(failure) => JudgeOutcome::NoOpinion {
            reason: format!("{provider}: {failure}"),
        },
    }
}

/// One provider.
pub struct Single {
    guard: Guard,
}

impl Single {
    pub fn new(guard: Guard) -> Self {
        Self { guard }
    }
}

impl Judge for Single {
    fn assess<'a>(&'a self, input: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
        Box::pin(async move {
            let prepared = Prepared::new(Evidence::from_input(input));
            outcome(self.guard.name(), self.guard.assess(&prepared).await)
        })
    }
}

/// A primary provider; the secondary is asked only when the primary timed out, failed in
/// transport, answered 5xx or 429, or has its breaker open. A refusal, a malformed answer,
/// another 4xx or an exhausted daily budget never reaches the secondary.
pub struct Fallback {
    primary: Guard,
    secondary: Guard,
}

impl Fallback {
    pub fn new(primary: Guard, secondary: Guard) -> Self {
        Self { primary, secondary }
    }
}

impl Judge for Fallback {
    fn assess<'a>(&'a self, input: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
        Box::pin(async move {
            let prepared = Prepared::new(Evidence::from_input(input));
            match self.primary.assess(&prepared).await {
                Err(first) if first.fallback_eligible() => {
                    tracing::info!(
                        primary = self.primary.name(),
                        secondary = self.secondary.name(),
                        %first,
                        "decision judge falling back"
                    );
                    match self.secondary.assess(&prepared).await {
                        Err(second) => JudgeOutcome::NoOpinion {
                            reason: format!("{}: {first}; {}: {second}", self.primary.name(), self.secondary.name()),
                        },
                        result => outcome(self.secondary.name(), result),
                    }
                }
                result => outcome(self.primary.name(), result),
            }
        })
    }
}
