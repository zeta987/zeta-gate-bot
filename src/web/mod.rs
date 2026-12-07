//! Verification pages, Mini App API and the same-origin Cap proxy.

mod assets;
mod handlers;
mod rate;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderValue};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};

use crate::clock::Clock;
use crate::config::Settings;
use crate::db::Db;
use crate::gate::capd::CapClient;
use crate::gate::netutil::{ip_bucket, rate_ip_bucket, resolve_client};
use crate::gate::verifier::Verifier;

use self::handlers::CapAction;
use self::rate::RateLimiter;

// aiohttp rejects a request as soon as its buffered body reaches this size.
const MAX_BODY: usize = 256 * 1024;

struct WebState {
    settings: Arc<Settings>,
    verifier: Arc<Verifier>,
    cap: Arc<CapClient>,
    db: Db,
    clock: Arc<dyn Clock>,
    limiter: Arc<RateLimiter>,
}

#[derive(Clone)]
struct Client {
    ip: String,
    farm_bucket: String,
    rate_bucket: String,
    via_cloudflare: bool,
}

/// Serve with `into_make_service_with_connect_info::<SocketAddr>()` to use the actual peer address.
pub fn router(
    settings: Arc<Settings>,
    verifier: Arc<Verifier>,
    cap: Arc<CapClient>,
    db: Db,
    clock: Arc<dyn Clock>,
) -> Router {
    router_and_limiter(settings, verifier, cap, db, clock).0
}

pub(crate) fn router_and_limiter(
    settings: Arc<Settings>,
    verifier: Arc<Verifier>,
    cap: Arc<CapClient>,
    db: Db,
    clock: Arc<dyn Clock>,
) -> (Router, Arc<RateLimiter>) {
    let max_keys = usize::try_from(settings.rate_limit_max_keys.max(0)).unwrap_or(usize::MAX);
    let limiter = Arc::new(RateLimiter::new(max_keys));
    let state = Arc::new(WebState {
        settings,
        verifier,
        cap,
        db,
        clock,
        limiter: Arc::clone(&limiter),
    });

    let router = Router::new()
        .route("/", get(|| async { "ZETA Gate" }))
        .route("/healthz", get(handlers::health))
        .route("/v", get(assets::page))
        .route("/help", get(assets::help_page))
        .route("/static/{name}", get(assets::static_asset))
        .route("/cap-assets/{name}", get(handlers::cap_asset))
        .route("/api/session", post(handlers::session))
        .route("/api/complete", post(handlers::complete))
        .route("/api/review", post(handlers::review))
        .route("/api/state", post(handlers::state))
        .route(
            "/cap/{pt}/challenge",
            post(handlers::cap_proxy).layer(Extension(CapAction::Challenge)),
        )
        .route(
            "/cap/{pt}/redeem",
            post(handlers::cap_proxy).layer(Extension(CapAction::Redeem)),
        )
        .fallback(|| async { (StatusCode::NOT_FOUND, "404: Not Found") })
        .method_not_allowed_fallback(|| async { (StatusCode::METHOD_NOT_ALLOWED, "405: Method Not Allowed") })
        .layer(DefaultBodyLimit::max(MAX_BODY - 1))
        .layer(middleware::from_fn_with_state(Arc::clone(&state), client_middleware))
        .with_state(state);
    (router, limiter)
}

async fn client_middleware(State(state): State<Arc<WebState>>, mut request: Request, next: Next) -> Response {
    let socket = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip().to_string());
    let resolved = resolve_client(
        request.headers(),
        socket.as_deref(),
        state.settings.trust_cloudflare,
        &state.settings.trusted_proxy_cidrs,
    );
    let path = request.uri().path();
    if state.settings.require_cloudflare && !resolved.via_cloudflare && path != "/healthz" {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    let cap_asset = path.starts_with("/cap-assets/");
    request.extensions_mut().insert(Client {
        farm_bucket: ip_bucket(&resolved.ip),
        rate_bucket: rate_ip_bucket(&resolved.ip),
        ip: resolved.ip,
        via_cloudflare: resolved.via_cloudflare,
    });
    let mut response = next.run(request).await;
    // aiohttp's routing failures and uncaught handler errors bypass header decoration.
    if matches!(
        response.status(),
        StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::NOT_FOUND
            | StatusCode::PAYLOAD_TOO_LARGE
    ) && !response.headers().contains_key(CACHE_CONTROL)
        && response
            .headers()
            .get(CONTENT_TYPE)
            .is_none_or(|value| value != "application/json")
    {
        return response;
    }
    let headers = response.headers_mut();
    if !cap_asset {
        headers
            .entry(CACHE_CONTROL)
            .or_insert(HeaderValue::from_static("no-store"));
    }
    for (name, value) in [
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("permissions-policy", "camera=(), microphone=(), geolocation=()"),
    ] {
        headers.entry(name).or_insert(HeaderValue::from_static(value));
    }
    response
}
