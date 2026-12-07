//! Gemini Decisions API (`POST /v1beta/decisions`, `gemini-decision-1`).
//!
//! The API has no system field and no JSON part: the shared context is prefixed to each
//! question, and the evidence is serialised into the untrusted text `input`. The key goes in
//! the `x-goog-api-key` header, never in a `?key=` query.

use serde_json::{Map, Value, json};

use super::prompt::{
    COMMERCIAL_OFFER, CONTACT_REDIRECT, CONTEXT, Evidence, INTENT, INTENT_CHOICES, Q_COMMERCIAL_OFFER,
    Q_CONTACT_REDIRECT, Q_INTENT, Q_SPAM_LEVEL, SPAM_INTENTS, SPAM_LEVEL, SPAM_LEVELS, spam_probability,
};
use super::provider::{Answer, AuthHeader, BoxFuture, Failure, Provider, post_json};

pub const NAME: &str = "gemini";
pub const MODEL: &str = "gemini-decision-1";
pub const BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

/// Error codes of an HTTP 400 input-safety block (decisions guide).
pub const BLOCK_CODES: [&str; 5] = [
    "safety",
    "prohibited_content",
    "blocklist",
    "image_safety",
    "content_blocked",
];

pub struct Gemini {
    http: reqwest::Client,
    url: String,
    auth: AuthHeader,
}

impl Gemini {
    /// `base_url` is [`BASE_URL`] in production; `None` when the key cannot be sent as a header.
    pub fn new(http: reqwest::Client, base_url: &str, api_key: &str) -> Option<Self> {
        Some(Self {
            http,
            url: format!("{}/decisions", base_url.trim_end_matches('/')),
            auth: AuthHeader::new("x-goog-api-key", api_key)?,
        })
    }
}

/// The trusted instructions of one question: context, blank line, question.
pub fn instructions(question: &str) -> String {
    format!("{CONTEXT}\n\n{question}")
}

/// The request body for one message.
pub fn request_body(evidence: &Evidence) -> Value {
    let intent: Map<String, Value> = INTENT_CHOICES
        .iter()
        .map(|(value, description)| ((*value).to_owned(), Value::from(*description)))
        .collect();
    let levels: Vec<String> = SPAM_LEVELS
        .iter()
        .map(|(label, description)| format!("{label}: {description}"))
        .collect();
    json!({
        "model": MODEL,
        "input": evidence.to_text(),
        "questions": {
            COMMERCIAL_OFFER: {"type": "noul", "instructions": instructions(Q_COMMERCIAL_OFFER)},
            CONTACT_REDIRECT: {"type": "noul", "instructions": instructions(Q_CONTACT_REDIRECT)},
            INTENT: {"type": "choice", "instructions": instructions(Q_INTENT), "criteria": intent},
            SPAM_LEVEL: {"type": "score", "instructions": instructions(Q_SPAM_LEVEL), "criteria": levels},
        },
    })
}

/// Parse a 200 response. A set `prompt_feedback.block_reason` means no decision was evaluated.
pub fn parse_response(body: &Value) -> Result<Answer, Failure> {
    let feedback = body.get("prompt_feedback").or_else(|| body.get("promptFeedback"));
    let block_reason = feedback
        .and_then(|feedback| feedback.get("block_reason").or_else(|| feedback.get("blockReason")))
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty() && !reason.eq_ignore_ascii_case("block_reason_unspecified"));
    if block_reason.is_some() {
        return Ok(Answer::Refused);
    }
    let answers = body
        .get("answers")
        .and_then(Value::as_object)
        .ok_or(Failure::Malformed)?;
    let noul = |name: &str| {
        answers
            .get(name)
            .and_then(|answer| answer.get("noul"))
            .and_then(Value::as_f64)
            .ok_or(Failure::Malformed)
    };
    let offer = noul(COMMERCIAL_OFFER)?;
    let redirect = noul(CONTACT_REDIRECT)?;
    let intent = answers
        .get(INTENT)
        .and_then(|answer| answer.get("probabilities"))
        .and_then(Value::as_object)
        .ok_or(Failure::Malformed)?;
    let mut ad_or_scam = 0.0;
    for value in SPAM_INTENTS {
        if let Some(probability) = intent.get(value) {
            ad_or_scam += probability.as_f64().ok_or(Failure::Malformed)?;
        }
    }
    spam_probability(offer, redirect, ad_or_scam)
        .map(Answer::Spam)
        .ok_or(Failure::Malformed)
}

/// Whether an HTTP 400 body is the documented input-safety block.
pub fn is_block(body: &Value) -> bool {
    let Some(error) = body.get("error") else {
        return false;
    };
    ["code", "status"].iter().any(|field| {
        error
            .get(*field)
            .and_then(Value::as_str)
            .is_some_and(|code| BLOCK_CODES.iter().any(|block| block.eq_ignore_ascii_case(code)))
    })
}

impl Provider for Gemini {
    fn name(&self) -> &'static str {
        NAME
    }

    fn model(&self) -> &'static str {
        MODEL
    }

    fn call<'a>(&'a self, evidence: &'a Evidence) -> BoxFuture<'a, Result<Answer, Failure>> {
        Box::pin(async move {
            let (status, body) = post_json(&self.http, &self.url, &self.auth, &request_body(evidence)).await?;
            match (status, body) {
                (200..=299, Some(body)) => parse_response(&body),
                (200..=299, None) => Err(Failure::Malformed),
                (400, Some(body)) if is_block(&body) => Ok(Answer::Refused),
                (status, _) => Err(Failure::Status(status)),
            }
        })
    }
}
