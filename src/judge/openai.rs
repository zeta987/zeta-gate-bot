//! OpenAI Decisions API (`POST /v1/decisions`, `gpt-6-luna`).
//!
//! The shared context goes in one trusted `developer` message; the evidence is the untrusted
//! `input_json` part of the user message (the only role that accepts it).

use serde_json::{Value, json};

use super::prompt::{
    COMMERCIAL_OFFER, CONTACT_REDIRECT, CONTEXT, Evidence, INTENT, INTENT_CHOICES, Q_COMMERCIAL_OFFER,
    Q_CONTACT_REDIRECT, Q_INTENT, Q_SPAM_LEVEL, SPAM_INTENTS, SPAM_LEVEL, SPAM_LEVELS, spam_probability,
};
use super::provider::{Answer, AuthHeader, BoxFuture, Failure, Provider, post_json};

pub const NAME: &str = "openai";
pub const MODEL: &str = "gpt-6-luna";
pub const BASE_URL: &str = "https://api.openai.com/v1";

pub struct OpenAi {
    http: reqwest::Client,
    url: String,
    auth: AuthHeader,
}

impl OpenAi {
    /// `base_url` is [`BASE_URL`] in production; `None` when the key cannot be sent as a header.
    pub fn new(http: reqwest::Client, base_url: &str, api_key: &str) -> Option<Self> {
        Some(Self {
            http,
            url: format!("{}/decisions", base_url.trim_end_matches('/')),
            auth: AuthHeader::new("authorization", &format!("Bearer {api_key}"))?,
        })
    }
}

/// The request body for one message.
pub fn request_body(evidence: &Evidence) -> Value {
    json!({
        "model": MODEL,
        "input": [
            {"role": "developer", "content": CONTEXT},
            {"role": "user", "content": [{"type": "input_json", "data": evidence}]},
        ],
        "questions": [
            {"type": "predicate", "name": COMMERCIAL_OFFER, "instructions": Q_COMMERCIAL_OFFER},
            {"type": "predicate", "name": CONTACT_REDIRECT, "instructions": Q_CONTACT_REDIRECT},
            {
                "type": "choice",
                "name": INTENT,
                "instructions": Q_INTENT,
                "choices": INTENT_CHOICES
                    .iter()
                    .map(|(value, description)| json!({"value": value, "description": description}))
                    .collect::<Vec<_>>(),
            },
            {
                "type": "score",
                "name": SPAM_LEVEL,
                "instructions": Q_SPAM_LEVEL,
                "levels": SPAM_LEVELS
                    .iter()
                    .map(|(label, description)| json!({"label": label, "description": description}))
                    .collect::<Vec<_>>(),
            },
        ],
    })
}

/// Parse a 200 response. Any refusal answer (named or not) makes the whole decision a refusal.
pub fn parse_response(body: &Value) -> Result<Answer, Failure> {
    let answers = body
        .get("answers")
        .and_then(Value::as_array)
        .ok_or(Failure::Malformed)?;
    if answers
        .iter()
        .any(|answer| answer.get("type").and_then(Value::as_str) == Some("refusal"))
    {
        return Ok(Answer::Refused);
    }
    let named = |name: &str| {
        answers
            .iter()
            .find(|answer| answer.get("name").and_then(Value::as_str) == Some(name))
    };
    let probability = |name: &str| {
        named(name)
            .and_then(|answer| answer.get("probability"))
            .and_then(Value::as_f64)
            .ok_or(Failure::Malformed)
    };
    let offer = probability(COMMERCIAL_OFFER)?;
    let redirect = probability(CONTACT_REDIRECT)?;
    let mut ad_or_scam = 0.0;
    for entry in named(INTENT)
        .and_then(|answer| answer.get("probabilities"))
        .and_then(Value::as_array)
        .ok_or(Failure::Malformed)?
    {
        let value = entry.get("value").and_then(Value::as_str);
        if value.is_some_and(|value| SPAM_INTENTS.contains(&value)) {
            ad_or_scam += entry
                .get("probability")
                .and_then(Value::as_f64)
                .ok_or(Failure::Malformed)?;
        }
    }
    spam_probability(offer, redirect, ad_or_scam)
        .map(Answer::Spam)
        .ok_or(Failure::Malformed)
}

impl Provider for OpenAi {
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
                (status, _) => Err(Failure::Status(status)),
            }
        })
    }
}
