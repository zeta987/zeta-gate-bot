//! Vendor adapter contract and the typed failures below the [`super::Judge`] seam.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use reqwest::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use serde_json::Value;

use super::prompt::Evidence;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A provider's usable answer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Answer {
    /// The v2 combined spam probability in [0, 1].
    Spam(f32),
    /// A refusal or a safety block: no decision was made.
    Refused,
}

/// Why a provider produced no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The call exceeded `LLM_TIMEOUT_MS` (or was dropped by the caller).
    Timeout,
    /// Connection, TLS or body-read error.
    Transport,
    /// A non-success HTTP status that is not a documented safety block.
    Status(u16),
    /// HTTP 2xx whose body lacks the expected answers.
    Malformed,
    /// Five consecutive failures opened the 10-minute breaker.
    BreakerOpen,
    /// `LLM_DAILY_CALLS` reached for the UTC day (all providers together).
    Budget,
    /// The usage table could not be read or written, so no call was made.
    Storage,
}

impl Failure {
    /// Whether the fallback provider may be asked instead.
    pub fn fallback_eligible(self) -> bool {
        match self {
            Self::Timeout | Self::Transport | Self::BreakerOpen => true,
            Self::Status(status) => status == 429 || (500..=599).contains(&status),
            Self::Malformed | Self::Budget | Self::Storage => false,
        }
    }

    /// Whether this outcome counts toward opening the breaker.
    pub fn trips_breaker(self) -> bool {
        matches!(
            self,
            Self::Timeout | Self::Transport | Self::Status(_) | Self::Malformed
        )
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("timeout"),
            Self::Transport => f.write_str("transport error"),
            Self::Status(status) => write!(f, "http {status}"),
            Self::Malformed => f.write_str("malformed response"),
            Self::BreakerOpen => f.write_str("breaker open"),
            Self::Budget => f.write_str("daily call cap reached"),
            Self::Storage => f.write_str("usage storage unavailable"),
        }
    }
}

/// One decision API.
pub trait Provider: Send + Sync + 'static {
    /// Provider name used in verdicts, cache keys and usage rows (`openai`, `gemini`).
    fn name(&self) -> &'static str;
    fn model(&self) -> &'static str;
    /// Cache identity of the question set sent by this adapter.
    fn prompt_version(&self) -> &'static str {
        super::prompt::PROMPT_VERSION
    }
    /// One HTTP call without timeout, cache, budget or breaker (the guard adds those).
    fn call<'a>(&'a self, evidence: &'a Evidence) -> BoxFuture<'a, Result<Answer, Failure>>;

    /// One selected subject plus bounded context, without the local cache scope.
    fn call_kick<'a>(
        &'a self,
        _sample: &'a str,
        _media: Option<(&'static str, &'a [u8])>,
    ) -> Option<BoxFuture<'a, Result<Answer, Failure>>> {
        None
    }

    /// The guard has already isolated the selected sample from sender and revision data.
    fn call_teaching<'a>(
        &'a self,
        _sample: &'a str,
        _media: Option<(&'static str, &'a [u8])>,
    ) -> Option<BoxFuture<'a, Result<Answer, Failure>>> {
        None
    }

    /// Only the current full bio may be sent for a manually blocked template
    /// with a changed destination. Never reuse the ordinary profile prompt.
    fn call_rotated_profile<'a>(&'a self, _bio: &'a str) -> Option<BoxFuture<'a, Result<Answer, Failure>>> {
        None
    }

    /// Only the complete current bio. The selected emoji status and cache scope stay local.
    fn call_status_profile<'a>(&'a self, _bio: &'a str) -> Option<BoxFuture<'a, Result<Answer, Failure>>> {
        None
    }

    /// Prepare a lazy call for a complete profile bio (None) or inline media. No cache scope
    /// crosses this boundary. Unsupported inputs must be rejected before reserving a call.
    fn call_supplement<'a>(
        &'a self,
        _evidence: &'a Evidence,
        _media: Option<(&'static str, &'a [u8])>,
    ) -> Option<BoxFuture<'a, Result<Answer, Failure>>> {
        None
    }
}

/// An API key header value marked sensitive; it has no `Debug` output of its own.
#[derive(Clone)]
pub struct AuthHeader {
    name: HeaderName,
    value: HeaderValue,
}

impl AuthHeader {
    /// `None` when the key cannot be sent as a header value.
    pub fn new(name: &'static str, value: &str) -> Option<Self> {
        let mut header = HeaderValue::from_str(value).ok()?;
        header.set_sensitive(true);
        Some(Self {
            name: HeaderName::from_static(name),
            value: header,
        })
    }
}

impl fmt::Debug for AuthHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: [redacted]", self.name)
    }
}

/// HTTP status and JSON body (`None` when the body is not JSON) of one POST.
pub(crate) async fn post_json(
    http: &reqwest::Client,
    url: &str,
    auth: &AuthHeader,
    body: &Value,
) -> Result<(u16, Option<Value>), Failure> {
    let transport = |error: reqwest::Error| {
        if error.is_timeout() {
            Failure::Timeout
        } else {
            Failure::Transport
        }
    };
    let response = http
        .post(url)
        .header(auth.name.clone(), auth.value.clone())
        .header(CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(body).expect("JSON values always serialise"))
        .send()
        .await
        .map_err(transport)?;
    let status = response.status().as_u16();
    let bytes = response.bytes().await.map_err(transport)?;
    Ok((status, serde_json::from_slice(&bytes).ok()))
}
