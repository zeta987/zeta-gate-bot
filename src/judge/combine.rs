//! Judges built from guarded providers: one provider, or a primary with a fallback.
//!
//! No ensembles: the v2 eval found no combination that beats a single provider.

use super::guard::{Guard, Prepared};
use super::prompt::Evidence;
use super::provider::{Answer, BoxFuture, Failure};
use super::{Judge, JudgeInput, JudgeOutcome, KickContext, Supplement};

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

fn assess_kick<'a>(
    primary: &'a Guard,
    input: &'a JudgeInput,
    context: &'a KickContext,
    media: Option<(&'static str, &'a [u8])>,
) -> BoxFuture<'a, JudgeOutcome> {
    Box::pin(async move {
        match primary.assess_kick(input, context, media).await {
            Some(result) => outcome(primary.name(), result),
            None => JudgeOutcome::NoOpinion {
                reason: "kick assessment unsupported".into(),
            },
        }
    })
}

fn assess_teaching<'a>(
    primary: &'a Guard,
    input: &'a JudgeInput,
    media: Option<(&'static str, &'a [u8])>,
) -> BoxFuture<'a, JudgeOutcome> {
    Box::pin(async move {
        match primary.assess_teaching(input, media).await {
            Some(result) => outcome(primary.name(), result),
            None => JudgeOutcome::NoOpinion {
                reason: "teaching sample unsupported".into(),
            },
        }
    })
}

fn assess_supplement<'a>(
    primary: &'a Guard,
    input: &'a JudgeInput,
    supplement: Supplement<'a>,
) -> BoxFuture<'a, JudgeOutcome> {
    Box::pin(async move {
        match primary.assess_supplement(input, supplement).await {
            Some(result) => outcome(primary.name(), result),
            None => JudgeOutcome::NoOpinion {
                reason: "supplemental evidence unsupported".into(),
            },
        }
    })
}

fn assess_text<'a>(
    primary: &'a Guard,
    secondary: Option<&'a Guard>,
    input: &'a JudgeInput,
    original: &'a JudgeInput,
    offer_scope: Option<&'a str>,
) -> BoxFuture<'a, JudgeOutcome> {
    Box::pin(async move {
        // A fallback must build its own evidence and cache key, even for the same revision.
        let prepare = |guard: &Guard| {
            let gemini = guard.name() == super::gemini::NAME;
            let evidence = if gemini {
                Evidence::from_gemini_input(original)
            } else {
                Evidence::from_input(input)
            };
            match offer_scope {
                Some(scope) => Prepared::offer(evidence, scope),
                None if gemini => Some(Prepared::gemini(evidence)),
                None => Some(Prepared::new(evidence)),
            }
        };
        let Some(prepared) = prepare(primary) else {
            return JudgeOutcome::NoOpinion {
                reason: "missing offer scope".into(),
            };
        };
        match (primary.assess(&prepared).await, secondary) {
            (Err(first), Some(secondary)) if first.fallback_eligible() => {
                tracing::info!(
                    primary = primary.name(),
                    secondary = secondary.name(),
                    %first,
                    "decision judge falling back"
                );
                let prepared = prepare(secondary).expect("the primary validated the same offer scope");
                match secondary.assess(&prepared).await {
                    Err(second) => JudgeOutcome::NoOpinion {
                        reason: format!("{}: {first}; {}: {second}", primary.name(), secondary.name()),
                    },
                    result => outcome(secondary.name(), result),
                }
            }
            (result, _) => outcome(primary.name(), result),
        }
    })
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
    fn assess_kick<'a>(
        &'a self,
        input: &'a JudgeInput,
        context: &'a KickContext,
        media: Option<(&'static str, &'a [u8])>,
    ) -> BoxFuture<'a, JudgeOutcome> {
        assess_kick(&self.guard, input, context, media)
    }

    fn assess_teaching<'a>(
        &'a self,
        input: &'a JudgeInput,
        media: Option<(&'static str, &'a [u8])>,
    ) -> BoxFuture<'a, JudgeOutcome> {
        assess_teaching(&self.guard, input, media)
    }

    fn assess_supplement<'a>(
        &'a self,
        input: &'a JudgeInput,
        supplement: Supplement<'a>,
    ) -> BoxFuture<'a, JudgeOutcome> {
        assess_supplement(&self.guard, input, supplement)
    }

    fn assess<'a>(&'a self, input: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
        self.assess_revision(input, input, None)
    }

    fn assess_offer<'a>(&'a self, input: &'a JudgeInput, scope: &'a str) -> BoxFuture<'a, JudgeOutcome> {
        self.assess_revision(input, input, Some(scope))
    }

    fn assess_revision<'a>(
        &'a self,
        input: &'a JudgeInput,
        original: &'a JudgeInput,
        offer_scope: Option<&'a str>,
    ) -> BoxFuture<'a, JudgeOutcome> {
        assess_text(&self.guard, None, input, original, offer_scope)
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
    fn assess_kick<'a>(
        &'a self,
        input: &'a JudgeInput,
        context: &'a KickContext,
        media: Option<(&'static str, &'a [u8])>,
    ) -> BoxFuture<'a, JudgeOutcome> {
        assess_kick(&self.primary, input, context, media)
    }

    fn assess_teaching<'a>(
        &'a self,
        input: &'a JudgeInput,
        media: Option<(&'static str, &'a [u8])>,
    ) -> BoxFuture<'a, JudgeOutcome> {
        assess_teaching(&self.primary, input, media)
    }

    fn assess_supplement<'a>(
        &'a self,
        input: &'a JudgeInput,
        supplement: Supplement<'a>,
    ) -> BoxFuture<'a, JudgeOutcome> {
        assess_supplement(&self.primary, input, supplement)
    }

    fn assess<'a>(&'a self, input: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
        self.assess_revision(input, input, None)
    }

    fn assess_offer<'a>(&'a self, input: &'a JudgeInput, scope: &'a str) -> BoxFuture<'a, JudgeOutcome> {
        self.assess_revision(input, input, Some(scope))
    }

    fn assess_revision<'a>(
        &'a self,
        input: &'a JudgeInput,
        original: &'a JudgeInput,
        offer_scope: Option<&'a str>,
    ) -> BoxFuture<'a, JudgeOutcome> {
        assess_text(&self.primary, Some(&self.secondary), input, original, offer_scope)
    }
}
