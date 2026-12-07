use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderValue, USER_AGENT};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde_json::{Map, Value, json};

use crate::bot::texts;
use crate::db::{CapSlot, DbError};
use crate::gate::capd::{CapError, ProxyResult};
use crate::gate::verifier::{VerifierError, WebError, digest};
use crate::locale::Locale;
use crate::model::ClientEnv;

use super::rate::Route;
use super::{Client, MAX_BODY, WebState};

const SID_LEN: usize = 24;
const PAGE_TOKEN_LEN: usize = 32;
const MAX_INIT_DATA_CHARS: usize = 8192;
const MAX_CAP_PROOF_CHARS: usize = 200;
const HEADER_GATE_LANG: &str = "x-gate-lang";

fn request_lang(headers: &HeaderMap) -> Option<Locale> {
    headers
        .get(HEADER_GATE_LANG)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| Locale::parse_config(raw).ok())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CapAction {
    Challenge,
    Redeem,
}

impl CapAction {
    fn name(self) -> &'static str {
        match self {
            Self::Challenge => "challenge",
            Self::Redeem => "redeem",
        }
    }

    fn route(self) -> Route {
        match self {
            Self::Challenge => Route::CapChallenge,
            Self::Redeem => Route::CapRedeem,
        }
    }
}

pub(super) enum Failure {
    Json(WebError),
    Plain(StatusCode, String),
}

impl Failure {
    fn request(status: StatusCode, code: &'static str, message: &'static str) -> Self {
        Self::Json(WebError {
            status,
            code,
            message: message.to_owned(),
        })
    }

    fn bad_json(locale: Locale) -> Self {
        Self::request(StatusCode::BAD_REQUEST, "bad_json", texts::group(locale).web_bad_json)
    }

    fn server(error: impl std::fmt::Display) -> Self {
        tracing::warn!(%error, "web handler failed");
        Self::Plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "500 Internal Server Error\n\nServer got itself in trouble".to_owned(),
        )
    }
}

impl From<VerifierError> for Failure {
    fn from(error: VerifierError) -> Self {
        match error {
            VerifierError::Web(error) => Self::Json(error),
            error => Self::server(error),
        }
    }
}

impl From<DbError> for Failure {
    fn from(error: DbError) -> Self {
        Self::server(error)
    }
}

impl From<CapError> for Failure {
    fn from(error: CapError) -> Self {
        Self::server(error)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        match self {
            Self::Json(error) => (
                error.status,
                Json(json!({"error": error.code, "message": error.message})),
            )
                .into_response(),
            Self::Plain(status, message) => (status, message).into_response(),
        }
    }
}

fn rate_limited(locale: Locale) -> Failure {
    Failure::request(StatusCode::TOO_MANY_REQUESTS, "rate", texts::group(locale).web_rate)
}

fn limit(state: &WebState, route: Route, client: &Client, locale: Locale) -> Result<(), Failure> {
    if state.limiter.allow(route, &client.rate_bucket) {
        Ok(())
    } else {
        Err(rate_limited(locale))
    }
}

async fn read_body(request: Request, locale: Locale) -> Result<Bytes, Failure> {
    let content_length = request
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    Bytes::from_request(request, &()).await.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            let actual = content_length.unwrap_or(MAX_BODY);
            Failure::Plain(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("Maximum request body size {MAX_BODY} exceeded, actual body size {actual}"),
            )
        } else {
            Failure::bad_json(locale)
        }
    })
}

async fn read_json(request: Request, locale: Locale) -> Result<Map<String, Value>, Failure> {
    json_object(&read_body(request, locale).await?, locale)
}

fn json_object(body: &[u8], locale: Locale) -> Result<Map<String, Value>, Failure> {
    serde_json::from_slice(body).map_err(|_| Failure::bad_json(locale))
}

fn token_format(token: &str, length: usize) -> bool {
    token.len() == length
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn page_token(value: Option<&str>, locale: Locale) -> Result<&str, Failure> {
    value
        .filter(|token| token_format(token, PAGE_TOKEN_LEN))
        .ok_or_else(|| Failure::request(StatusCode::FORBIDDEN, "token", texts::group(locale).web_page_token))
}

fn required_string(value: Option<&Value>, max_chars: usize) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty() && text.chars().take(max_chars + 1).count() <= max_chars)
}

fn client_env(mut value: Value) -> Option<ClientEnv> {
    let fields = value.as_object_mut()?;
    if let Some(bridge) = fields.get_mut("bridge").filter(|bridge| !bridge.is_null()) {
        let fields = bridge.as_object_mut()?;
        for name in ["proxy", "external_notify", "webkit"] {
            fields.entry(name).or_insert(Value::Bool(false));
        }
    }
    serde_json::from_value(value).ok()
}

pub(super) async fn health(State(state): State<Arc<WebState>>, Extension(client): Extension<Client>) -> Json<Value> {
    let edge = if client.via_cloudflare { "cloudflare" } else { "direct" };
    Json(json!({"ok": true, "cap": state.cap.ready().await, "edge": edge}))
}

fn record_proxy_health(state: &WebState, result: Result<ProxyResult, CapError>) -> Result<ProxyResult, Failure> {
    if result.as_ref().is_err_and(CapError::is_unreachable) {
        state.verifier.record_cap_outage();
    }
    result.map_err(Failure::from)
}

pub(super) async fn cap_asset(
    State(state): State<Arc<WebState>>,
    Path(name): Path<String>,
) -> Result<Response, Failure> {
    let asset = record_proxy_health(&state, state.cap.asset(&name).await)?;
    let mut response = Response::new(Body::from(asset.body));
    *response.status_mut() = asset.status;
    let content_type = asset
        .content_type
        .to_str()
        .ok()
        .and_then(|value| HeaderValue::from_str(value.split(';').next()?.trim()).ok())
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
    response.headers_mut().insert(CONTENT_TYPE, content_type);
    let cache = if asset.status == StatusCode::OK {
        "public, max-age=3600"
    } else {
        "no-store"
    };
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static(cache));
    Ok(response)
}

pub(super) async fn session(
    State(state): State<Arc<WebState>>,
    Extension(client): Extension<Client>,
    request: Request,
) -> Result<Json<Value>, Failure> {
    let client_lang = request_lang(request.headers());
    let fallback = client_lang.unwrap_or(state.settings.group_language);
    let user_agent = request
        .headers()
        .get(USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let mut body = read_json(request, fallback).await?;
    let env = body.remove("env");
    let sid = body
        .get("sid")
        .and_then(Value::as_str)
        .filter(|sid| token_format(sid, SID_LEN))
        .ok_or_else(|| Failure::request(StatusCode::BAD_REQUEST, "sid", texts::group(fallback).web_sid))?;
    let init_data = required_string(body.get("initData"), MAX_INIT_DATA_CHARS)
        .ok_or_else(|| Failure::request(StatusCode::FORBIDDEN, "auth", texts::group(fallback).web_auth))?;
    limit(&state, Route::Session, &client, fallback)?;
    Ok(Json(
        state
            .verifier
            .open_page_with_lang(
                sid,
                init_data,
                &client.farm_bucket,
                &user_agent,
                env.and_then(client_env),
                client_lang,
            )
            .await?,
    ))
}

pub(super) async fn complete(
    State(state): State<Arc<WebState>>,
    Extension(client): Extension<Client>,
    request: Request,
) -> Result<Json<Value>, Failure> {
    let client_lang = request_lang(request.headers());
    let fallback = client_lang.unwrap_or(state.settings.group_language);
    let body = read_json(request, fallback).await?;
    let pt = page_token(body.get("pt").and_then(Value::as_str), fallback)?;
    let cap_token = required_string(body.get("token"), MAX_CAP_PROOF_CHARS).ok_or_else(|| {
        Failure::request(
            StatusCode::BAD_REQUEST,
            "token",
            texts::group(fallback).web_missing_cap_token,
        )
    })?;
    if !state.limiter.allows_completion_lookup(&client.rate_bucket) {
        return Err(rate_limited(fallback));
    }
    let session = state.verifier.session_for_page_with_lang(pt, client_lang).await;
    let sid = session.as_ref().ok().map(|session| session.sid.as_str());
    let rate_locale = client_lang.unwrap_or_else(|| {
        session.as_ref().ok().map_or(state.settings.group_language, |session| {
            state.settings.group_language_for(session.chat_id)
        })
    });
    if !state.limiter.allow_completion(&client.rate_bucket, sid) {
        return Err(rate_limited(rate_locale));
    }
    let session = session?;
    Ok(Json(
        state
            .verifier
            .complete_session(&session, cap_token, &client.farm_bucket, client_lang)
            .await?,
    ))
}

pub(super) async fn state(
    State(state): State<Arc<WebState>>,
    Extension(client): Extension<Client>,
    request: Request,
) -> Result<Json<Value>, Failure> {
    let client_lang = request_lang(request.headers());
    let fallback = client_lang.unwrap_or(state.settings.group_language);
    let body = read_json(request, fallback).await?;
    let pt = page_token(body.get("pt").and_then(Value::as_str), fallback)?;
    limit(&state, Route::State, &client, fallback)?;
    let session = state.verifier.session_for_page_with_lang(pt, client_lang).await?;
    let remaining = session.expires_at.saturating_sub(state.clock.unix_seconds()).max(0);
    Ok(Json(json!({"status": session.status, "expiresIn": remaining})))
}

pub(super) async fn review(
    State(state): State<Arc<WebState>>,
    Extension(client): Extension<Client>,
    request: Request,
) -> Result<Json<Value>, Failure> {
    let client_lang = request_lang(request.headers());
    let fallback = client_lang.unwrap_or(state.settings.group_language);
    let body = read_json(request, fallback).await?;
    let pt = page_token(body.get("pt").and_then(Value::as_str), fallback)?;
    limit(&state, Route::Review, &client, fallback)?;
    Ok(Json(state.verifier.request_review_with_lang(pt, client_lang).await?))
}

pub(super) async fn cap_proxy(
    State(state): State<Arc<WebState>>,
    Extension(client): Extension<Client>,
    Extension(action): Extension<CapAction>,
    Path(pt): Path<String>,
    request: Request,
) -> Result<Response, Failure> {
    let client_lang = request_lang(request.headers());
    let fallback = client_lang.unwrap_or(state.settings.group_language);
    let pt = page_token(Some(&pt), fallback)?;
    let headers = request.headers().clone();
    let body = read_body(request, fallback).await?;
    if body.len() > MAX_BODY {
        return Err(Failure::request(
            StatusCode::PAYLOAD_TOO_LARGE,
            "size",
            texts::group(fallback).web_size,
        ));
    }
    let challenge_token = match action {
        CapAction::Challenge => {
            if !body.is_empty() {
                json_object(&body, fallback)?;
            }
            None
        }
        CapAction::Redeem => {
            if body.is_empty() {
                return Err(unbound_challenge(fallback));
            }
            let mut payload = json_object(&body, fallback)?;
            let token = match payload.remove("token") {
                Some(Value::String(token)) if !token.is_empty() => token,
                _ => return Err(unbound_challenge(fallback)),
            };
            if !payload.get("solutions").is_some_and(Value::is_array) {
                return Err(Failure::bad_json(fallback));
            }
            Some(token)
        }
    };
    limit(&state, action.route(), &client, fallback)?;
    let session = state.verifier.session_for_page_with_lang(pt, client_lang).await?;
    let session_locale = client_lang.unwrap_or_else(|| state.settings.group_language_for(session.chat_id));
    if session.status != "pending" {
        return Err(cap_not_pending(session_locale));
    }
    let now = state.clock.unix_seconds();
    let challenge_key = challenge_token.as_deref().map(digest);
    let (slot, binding_kind) = match challenge_key.as_deref() {
        None => {
            let slot = state
                .db
                .reserve_challenge(
                    &session.sid,
                    &client.farm_bucket,
                    now,
                    state.settings.max_challenges_per_session,
                )
                .await?;
            (slot, "challenge")
        }
        Some(key) => {
            let slot = state
                .db
                .reserve_redeem(
                    &session.sid,
                    key,
                    &client.farm_bucket,
                    now,
                    state.settings.max_redeems_per_session,
                )
                .await?;
            (slot, "token")
        }
    };
    match slot {
        CapSlot::Allowed => {}
        CapSlot::Inactive => {
            state.verifier.session_for_page_with_lang(pt, client_lang).await?;
            return Err(cap_not_pending(session_locale));
        }
        CapSlot::Unbound => {
            tracing::warn!("cap redeem with an unbound challenge");
            return Err(unbound_challenge(session_locale));
        }
        CapSlot::Limit => {
            let code = match action {
                CapAction::Challenge => "challenges",
                CapAction::Redeem => "redeems",
            };
            return Err(Failure::request(
                StatusCode::TOO_MANY_REQUESTS,
                code,
                texts::group(session_locale).web_challenges,
            ));
        }
    };
    let result = record_proxy_health(
        &state,
        state.cap.forward(action.name(), body, &headers, &client.ip).await,
    )?;
    let data = (result.status == StatusCode::OK).then(|| result.json()).flatten();
    if let Some(token) = data.as_ref().and_then(|data| data.get("token")).and_then(Value::as_str) {
        state
            .db
            .bind(&digest(token), binding_kind, &session.sid, state.clock.unix_seconds())
            .await?;
    } else if action == CapAction::Redeem {
        if crate::learner_features::enabled(&state.settings, session.chat_id)
            && let Some(key) = challenge_key.as_deref()
            && matches!(
                result.status,
                StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
            )
            && result.json().is_some_and(|body| {
                body["token"].is_null()
                    && body["success"] != true
                    && matches!(body["error"].as_str(), Some("Invalid solution" | "Invalid solutions"))
            })
            && let Err(error) = state
                .db
                .record_verification_rejection(
                    &session.sid,
                    key,
                    state.clock.unix_seconds(),
                    crate::db::RejectionSource::ProviderSolution,
                )
                .await
        {
            tracing::warn!(%error, "could not record rejected verification proof");
        }
        tracing::info!(status = %result.status, "cap redeem rejected");
    }
    Ok((result.status, [(CONTENT_TYPE, "application/json")], result.body).into_response())
}

fn cap_not_pending(locale: Locale) -> Failure {
    Failure::request(StatusCode::CONFLICT, "state", texts::group(locale).web_waiting_admin)
}

fn unbound_challenge(locale: Locale) -> Failure {
    Failure::request(StatusCode::FORBIDDEN, "unbound", texts::group(locale).web_unbound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_lang_parses_strict_canonical_tags_and_ignores_invalid_values() {
        let mut headers = HeaderMap::new();
        assert_eq!(request_lang(&headers), None);

        for (raw, expected) in [
            ("zh-TW", Some(Locale::ZhTw)),
            ("zh-tw", Some(Locale::ZhTw)),
            ("ZH-CN", Some(Locale::ZhCn)),
            (" en ", Some(Locale::En)),
            ("ja", Some(Locale::Ja)),
            ("RU", Some(Locale::Ru)),
            ("zh-Hans", None),
            ("en-US", None),
            ("zh_TW", None),
            ("fr", None),
            ("", None),
            ("   ", None),
        ] {
            headers.insert(HEADER_GATE_LANG, HeaderValue::from_str(raw).unwrap());
            assert_eq!(request_lang(&headers), expected, "unexpected result for {raw:?}");
        }

        // Non-UTF-8 header values are ignored rather than failing.
        headers.insert(HEADER_GATE_LANG, HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap());
        assert_eq!(request_lang(&headers), None);
    }
}
