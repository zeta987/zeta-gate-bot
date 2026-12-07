use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderValue, USER_AGENT};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde_json::{Map, Value, json};

use crate::bot::texts;
use crate::db::{CapSlot, DbError};
use crate::gate::capd::{CapError, ProxyResult};
use crate::gate::verifier::{VerifierError, WebError, digest};
use crate::model::ClientEnv;

use super::rate::Route;
use super::{Client, MAX_BODY, WebState};

const SID_LEN: usize = 24;
const PAGE_TOKEN_LEN: usize = 32;
const MAX_INIT_DATA_CHARS: usize = 8192;
const MAX_CAP_PROOF_CHARS: usize = 200;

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

    fn bad_json() -> Self {
        Self::request(StatusCode::BAD_REQUEST, "bad_json", texts::WEB_BAD_JSON)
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

fn rate_limited() -> Failure {
    Failure::request(StatusCode::TOO_MANY_REQUESTS, "rate", texts::WEB_RATE)
}

fn limit(state: &WebState, route: Route, client: &Client) -> Result<(), Failure> {
    if state.limiter.allow(route, &client.rate_bucket) {
        Ok(())
    } else {
        Err(rate_limited())
    }
}

async fn read_body(request: Request) -> Result<Bytes, Failure> {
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
            Failure::bad_json()
        }
    })
}

async fn read_json(request: Request) -> Result<Map<String, Value>, Failure> {
    json_object(&read_body(request).await?)
}

fn json_object(body: &[u8]) -> Result<Map<String, Value>, Failure> {
    serde_json::from_slice(body).map_err(|_| Failure::bad_json())
}

fn token_format(token: &str, length: usize) -> bool {
    token.len() == length
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn page_token(value: Option<&str>) -> Result<&str, Failure> {
    value
        .filter(|token| token_format(token, PAGE_TOKEN_LEN))
        .ok_or_else(|| Failure::request(StatusCode::FORBIDDEN, "token", texts::WEB_PAGE_TOKEN))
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
    if result
        .as_ref()
        .map_or_else(CapError::is_outage, |result| result.status.is_server_error())
    {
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
    let user_agent = request
        .headers()
        .get(USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let mut body = read_json(request).await?;
    let env = body.remove("env");
    let sid = body
        .get("sid")
        .and_then(Value::as_str)
        .filter(|sid| token_format(sid, SID_LEN))
        .ok_or_else(|| Failure::request(StatusCode::BAD_REQUEST, "sid", texts::WEB_SID))?;
    let init_data = required_string(body.get("initData"), MAX_INIT_DATA_CHARS)
        .ok_or_else(|| Failure::request(StatusCode::FORBIDDEN, "auth", texts::WEB_AUTH))?;
    limit(&state, Route::Session, &client)?;
    Ok(Json(
        state
            .verifier
            .open_page(
                sid,
                init_data,
                &client.farm_bucket,
                &user_agent,
                env.and_then(client_env),
            )
            .await?,
    ))
}

pub(super) async fn complete(
    State(state): State<Arc<WebState>>,
    Extension(client): Extension<Client>,
    request: Request,
) -> Result<Json<Value>, Failure> {
    let body = read_json(request).await?;
    let pt = page_token(body.get("pt").and_then(Value::as_str))?;
    let cap_token = required_string(body.get("token"), MAX_CAP_PROOF_CHARS)
        .ok_or_else(|| Failure::request(StatusCode::BAD_REQUEST, "token", texts::WEB_MISSING_CAP_TOKEN))?;
    if !state.limiter.allows_completion_lookup(&client.rate_bucket) {
        return Err(rate_limited());
    }
    let session = state.verifier.session_for_page(pt).await;
    let sid = session.as_ref().ok().map(|session| session.sid.as_str());
    if !state.limiter.allow_completion(&client.rate_bucket, sid) {
        return Err(rate_limited());
    }
    let session = session?;
    Ok(Json(
        state
            .verifier
            .complete_session(&session, cap_token, &client.farm_bucket)
            .await?,
    ))
}

pub(super) async fn state(
    State(state): State<Arc<WebState>>,
    Extension(client): Extension<Client>,
    request: Request,
) -> Result<Json<Value>, Failure> {
    let body = read_json(request).await?;
    let pt = page_token(body.get("pt").and_then(Value::as_str))?;
    limit(&state, Route::State, &client)?;
    let session = state.verifier.session_for_page(pt).await?;
    let remaining = session.expires_at.saturating_sub(state.clock.unix_seconds()).max(0);
    Ok(Json(json!({"status": session.status, "expiresIn": remaining})))
}

pub(super) async fn review(
    State(state): State<Arc<WebState>>,
    Extension(client): Extension<Client>,
    request: Request,
) -> Result<Json<Value>, Failure> {
    let body = read_json(request).await?;
    let pt = page_token(body.get("pt").and_then(Value::as_str))?;
    limit(&state, Route::Review, &client)?;
    Ok(Json(state.verifier.request_review(pt).await?))
}

pub(super) async fn cap_proxy(
    State(state): State<Arc<WebState>>,
    Extension(client): Extension<Client>,
    Extension(action): Extension<CapAction>,
    Path(pt): Path<String>,
    request: Request,
) -> Result<Response, Failure> {
    let pt = page_token(Some(&pt))?;
    let headers = request.headers().clone();
    let body = read_body(request).await?;
    if body.len() > MAX_BODY {
        return Err(Failure::request(StatusCode::PAYLOAD_TOO_LARGE, "size", texts::WEB_SIZE));
    }
    let challenge_token = match action {
        CapAction::Challenge => {
            if !body.is_empty() {
                json_object(&body)?;
            }
            None
        }
        CapAction::Redeem => {
            if body.is_empty() {
                return Err(unbound_challenge());
            }
            let mut payload = json_object(&body)?;
            let token = match payload.remove("token") {
                Some(Value::String(token)) if !token.is_empty() => token,
                _ => return Err(unbound_challenge()),
            };
            if !payload.get("solutions").is_some_and(Value::is_array) {
                return Err(Failure::bad_json());
            }
            Some(token)
        }
    };
    limit(&state, action.route(), &client)?;
    let session = state.verifier.session_for_page(pt).await?;
    if session.status != "pending" {
        return Err(cap_not_pending());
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
            state.verifier.session_for_page(pt).await?;
            return Err(cap_not_pending());
        }
        CapSlot::Unbound => {
            tracing::warn!("cap redeem with an unbound challenge");
            return Err(unbound_challenge());
        }
        CapSlot::Limit => {
            let code = match action {
                CapAction::Challenge => "challenges",
                CapAction::Redeem => "redeems",
            };
            return Err(Failure::request(
                StatusCode::TOO_MANY_REQUESTS,
                code,
                texts::WEB_CHALLENGES,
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

fn cap_not_pending() -> Failure {
    Failure::request(StatusCode::CONFLICT, "state", texts::WEB_WAITING_ADMIN)
}

fn unbound_challenge() -> Failure {
    Failure::request(StatusCode::FORBIDDEN, "unbound", texts::WEB_UNBOUND)
}
