//! Local attack lab: the real gate (router, verifier, database and capd client) with an
//! in-memory Telegram client, plus two `/lab/*` endpoints that mint signed Mini App sessions.
//!
//! The lab plays an attacker who already holds a signed Mini App launch URL (an MTProto userbot
//! can obtain one), so browser automation can be pointed straight at the verification page. It
//! binds 127.0.0.1 only, never calls the Telegram Bot API, and refuses to start when `BOT_TOKEN`
//! is set. Port of `scripts/attack_lab.py`; see `lab/README.md`.
//!
//! ```text
//! POST /lab/session {"platform"?, "user_id"?} -> {"sid", "url", "initData", "user_id"}
//! GET  /lab/result?sid=...                    -> {"status", "reason", "flags", "attempts", "challenges"}
//! ```

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use std::{env, fs};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::http::header::CACHE_CONTROL;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;
use url::Url;

use zeta_gate::clock::{Clock, SystemClock};
use zeta_gate::config::Settings;
use zeta_gate::db::{Db, NewSession};
use zeta_gate::gate::capd::{CapClient, CapConfig};
use zeta_gate::gate::verifier::Verifier;
use zeta_gate::tg::Bot;
use zeta_gate::tg::testing::FakeTelegram;

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type LabResult<T> = Result<T, BoxError>;

const DEFAULT_PORT: u16 = 8090;
const DEFAULT_CAP_URL: &str = "http://127.0.0.1:3300";
const LAB_CHAT_ID: i64 = -1001;
const LAB_CHAT_TITLE: &str = "攻擊實驗群";
const LAB_VERIFY_TIMEOUT: &str = "900";
const DEFAULT_PLATFORM: &str = "android";
const MAX_PLATFORM_CHARS: usize = 64;
/// Fail prefixes of the original Python bot, before the behaviour markers were added.
const LEGACY_FAIL_PREFIXES: &[&str] = &[
    "cdp_",
    "stealth_descriptors",
    "attach_shadow_patched",
    "document_intercepted",
    "html_automation_attr",
    "agent:",
];
/// capd's own per-IP limit sees every lab client as 127.0.0.1; `--open` lifts it on the lab key.
const OPEN_CAP_RATELIMIT_MAX: u32 = 10_000;
const OPEN_CAP_RATELIMIT_DURATION_MS: u32 = 5_000;
const CAP_ADMIN_TIMEOUT: Duration = Duration::from_secs(20);

const USAGE: &str = "\
Usage: zeta-gate-lab [--port <port>] [--open] [--legacy-markers] [--key-name <name>]

Local attack lab for your own zeta-gate deployment: the real verification web app and
verifier with a fake Telegram client, bound to 127.0.0.1 only.

Options:
  --port <port>       TCP port on 127.0.0.1 (default 8090, 0 picks a free port)
  --open              disable the gate's per-IP rate limits and the per-IP farm rule,
                      and raise capd's per-IP rate limit on the lab site key
  --legacy-markers    fail only on the original Python marker prefixes
  --key-name <name>   capd site key name (default attack-lab-open / attack-lab-prod)
  -h, --help          show this help

Environment:
  CAP_ADMIN_KEY       capd admin key (required)
  CAP_INTERNAL_URL    capd base URL (default http://127.0.0.1:3300)
  BOT_TOKEN           must NOT be set: the lab refuses to start next to a real bot token
  RUST_LOG            log filter (default zeta_gate=info,zeta_gate_lab=info), logs go to stderr

Prints `LAB_READY port=<port>` on stdout once it accepts requests.
";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Options {
    port: u16,
    open: bool,
    legacy_markers: bool,
    key_name: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            open: false,
            legacy_markers: false,
            key_name: None,
        }
    }
}

impl Options {
    fn key_name(&self) -> String {
        self.key_name.clone().unwrap_or_else(|| {
            if self.open {
                "attack-lab-open"
            } else {
                "attack-lab-prod"
            }
            .to_owned()
        })
    }
}

enum Command {
    Run(Options),
    Help,
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut options = Options::default();
    let mut args = args.into_iter();
    let unicode = |arg: OsString| {
        arg.into_string()
            .map_err(|arg| format!("argument {arg:?} is not valid Unicode"))
    };
    while let Some(arg) = args.next() {
        let arg = unicode(arg)?;
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag.to_owned(), Some(value.to_owned())),
            _ => (arg, None),
        };
        match flag.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--open" | "--legacy-markers" if inline.is_some() => return Err(format!("{flag} takes no value")),
            "--open" => options.open = true,
            "--legacy-markers" => options.legacy_markers = true,
            "--port" | "--key-name" => {
                let value = match inline {
                    Some(value) => value,
                    None => unicode(args.next().ok_or_else(|| format!("{flag} needs a value"))?)?,
                };
                if flag == "--port" {
                    options.port = value
                        .parse()
                        .map_err(|_| format!("--port expects a TCP port from 0 to 65535, got {value:?}"))?;
                } else if value.trim().is_empty() {
                    return Err("--key-name must not be empty".to_owned());
                } else {
                    options.key_name = Some(value);
                }
            }
            _ => return Err(format!("unknown argument {flag:?}")),
        }
    }
    Ok(Command::Run(options))
}

fn main() -> ExitCode {
    // Checked before anything else: a process that holds a real bot token is not a lab.
    if env::var_os("BOT_TOKEN").is_some() {
        eprintln!(
            "zeta-gate-lab: BOT_TOKEN is set; refusing to start. The lab mints its own random token \
             and never talks to the Telegram Bot API. Unset BOT_TOKEN and run it on your own machine."
        );
        return ExitCode::FAILURE;
    }
    let options = match parse_args(env::args_os().skip(1)) {
        Ok(Command::Run(options)) => options,
        Ok(Command::Help) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("zeta-gate-lab: {message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(4)
        .build()
        .map_err(BoxError::from)
        .and_then(|runtime| runtime.block_on(run(options)));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("zeta-gate-lab: {error}");
            ExitCode::FAILURE
        }
    }
}

struct LabEnv {
    admin_key: String,
    cap_url: String,
}

impl LabEnv {
    fn from_env() -> LabResult<Self> {
        let read = |name: &'static str| -> LabResult<Option<String>> {
            match env::var(name) {
                Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
                Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
                Err(env::VarError::NotUnicode(_)) => Err(format!("{name} is not valid Unicode").into()),
            }
        };
        Ok(Self {
            admin_key: read("CAP_ADMIN_KEY")?
                .ok_or("CAP_ADMIN_KEY is required: set it to the admin key of your local capd")?,
            cap_url: read("CAP_INTERNAL_URL")?.unwrap_or_else(|| DEFAULT_CAP_URL.to_owned()),
        })
    }
}

async fn run(options: Options) -> LabResult<()> {
    let lab_env = LabEnv::from_env()?;
    init_logging();
    tracing::warn!("attack lab: for testing your own gate on this machine only, never deploy it");

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, options.port)).await?;
    let port = listener.local_addr()?.port();
    let dir = lab_dir()?;
    let db_path = dir.join("lab.db");
    let settings = Arc::new(lab_settings(
        &options,
        &lab_env,
        port,
        &random_bot_token()?,
        &db_path.to_string_lossy(),
    )?);

    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .no_proxy()
        .build()?;
    let cap = Arc::new(CapClient::new(http.clone(), cap_config(&settings))?);
    let site_key = match prepare_cap(&cap, &http, &settings, options.open).await {
        Ok(site_key) => site_key,
        Err(error) => {
            // Nothing was written yet: leave no empty lab directory behind.
            let _ = fs::remove_dir(&dir);
            return Err(error);
        }
    };

    let db = Db::open(&db_path).await?;
    let telegram = Arc::new(FakeTelegram::default());
    let identity = Bot::new(telegram.clone(), 0, "").get_me().await?;
    let bot = Bot::new(telegram, identity.id, identity.username.unwrap_or_default());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let verifier = Arc::new(Verifier::new(
        bot,
        db.clone(),
        cap.clone(),
        settings.clone(),
        clock.clone(),
    ));
    let gate = zeta_gate::web::router(settings.clone(), verifier.clone(), cap, db.clone(), clock.clone());
    let app = lab_routes(Arc::new(LabState {
        settings: settings.clone(),
        db: db.clone(),
        clock,
    }))
    .merge(gate);
    let sweeper = tokio::spawn({
        let verifier = verifier.clone();
        async move { verifier.run_sweeper(Duration::from_secs(5)).await }
    });

    tracing::info!(
        port,
        open = options.open,
        legacy_markers = options.legacy_markers,
        key_name = %settings.cap_site_key_name,
        site_key = %site_key,
        fail_prefixes = ?settings.risk_fail_prefixes,
        db = %db_path.display(),
        "attack lab ready"
    );
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "LAB_READY port={port}")?;
    stdout.flush()?;
    drop(stdout);

    let served = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    sweeper.abort();
    let _ = sweeper.await;
    verifier.cancel_background().await;
    let closed = db.close().await;
    served?;
    closed?;
    tracing::info!(db = %db_path.display(), "attack lab stopped, the database is kept");
    Ok(())
}

/// Fail fast on an absent capd, then bootstrap the lab key like the bot does.
async fn prepare_cap(cap: &CapClient, http: &reqwest::Client, settings: &Settings, open: bool) -> LabResult<String> {
    if cap.wait_healthy(5, Duration::from_secs(1)).await.is_err() {
        return Err(format!(
            "capd is not reachable at {}; start it as described in lab/README.md or set CAP_INTERNAL_URL",
            settings.cap_internal_url
        )
        .into());
    }
    cap.bootstrap().await?;
    let site_key = cap.site_key().await.ok_or("capd bootstrap returned no site key")?;
    if open {
        raise_cap_rate_limit(http, settings, &site_key).await?;
    }
    Ok(site_key)
}

fn init_logging() {
    let filter = env::var("RUST_LOG")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "zeta_gate=info,zeta_gate_lab=info".to_owned());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(filter))
        .with_ansi(io::stderr().is_terminal())
        .with_writer(io::stderr)
        .try_init();
}

/// Production defaults, except what the lab needs to run locally and what the flags change.
fn lab_settings(options: &Options, lab_env: &LabEnv, port: u16, bot_token: &str, db_path: &str) -> LabResult<Settings> {
    let public_base_url = format!("http://127.0.0.1:{port}");
    let port = port.to_string();
    let key_name = options.key_name();
    let legacy_prefixes = LEGACY_FAIL_PREFIXES.join(",");
    let mut pairs = vec![
        ("BOT_TOKEN", bot_token),
        ("PUBLIC_BASE_URL", public_base_url.as_str()),
        ("CAP_ADMIN_KEY", lab_env.admin_key.as_str()),
        ("CAP_INTERNAL_URL", lab_env.cap_url.as_str()),
        ("CAP_SITE_KEY_NAME", key_name.as_str()),
        ("DB_PATH", db_path),
        ("WEB_HOST", "127.0.0.1"),
        ("WEB_PORT", port.as_str()),
        ("TRUST_CLOUDFLARE", "false"),
        ("REQUIRE_CLOUDFLARE", "false"),
        ("VERIFY_TIMEOUT", LAB_VERIFY_TIMEOUT),
    ];
    if options.open {
        pairs.push(("IP_MAX_USERS_PER_HOUR", "0"));
    }
    if options.legacy_markers {
        pairs.push(("RISK_FAIL_DEFAULTS", "false"));
        pairs.push(("RISK_FAIL_PREFIXES", legacy_prefixes.as_str()));
    }
    let mut settings = Settings::from_pairs(pairs)?;
    if options.open {
        // A limiter with no key capacity tracks no IP or session window, so only the route-wide
        // safety ceilings remain. The environment parser rejects 0, which is why it is set here.
        settings.rate_limit_max_keys = 0;
    }
    Ok(settings)
}

fn cap_config(settings: &Settings) -> CapConfig {
    CapConfig {
        base_url: settings.cap_internal_url.clone(),
        admin_key: settings.cap_admin_key.clone(),
        key_name: settings.cap_site_key_name.clone(),
        public_origin: settings.public_origin().to_owned(),
        hashwx_difficulty: settings.cap_hashwx_difficulty,
        block_agents: settings.cap_block_agents.clone(),
        behavior: settings.cap_behavior.clone(),
        detect_automated_interactions: settings.cap_detect_automated_interactions,
    }
}

/// The key config `CapClient` applies on bootstrap, plus a high per-IP rate limit.
///
/// `CapClient` keeps its key config private, so this mirrors it field by field; the lab smoke
/// test compares both requests so that any drift fails CI.
fn open_key_config(settings: &Settings) -> Value {
    json!({
        "name": settings.cap_site_key_name,
        "protocol": "hashwx",
        "hashwxDifficulty": settings.cap_hashwx_difficulty,
        "instrumentation": true,
        "blockAutomatedBrowsers": true,
        "detectAutomatedInteractions": settings.cap_detect_automated_interactions,
        "blockAutomatedInteractions": false,
        "behavior": settings.cap_behavior,
        "blockAgents": settings.cap_block_agents,
        "allowVerifiedAgents": false,
        "corsOrigins": [settings.public_origin()],
        "ratelimitMax": OPEN_CAP_RATELIMIT_MAX,
        "ratelimitDuration": OPEN_CAP_RATELIMIT_DURATION_MS,
    })
}

/// Repeat the capd admin round trip of `CapClient::bootstrap` to apply [`open_key_config`].
async fn raise_cap_rate_limit(http: &reqwest::Client, settings: &Settings, site_key: &str) -> LabResult<()> {
    let base = Url::parse(settings.cap_internal_url.trim_end_matches('/'))?;
    let endpoint = |path: &[&str]| -> LabResult<Url> {
        let mut url = base.clone();
        url.path_segments_mut()
            .map_err(|()| "CAP_INTERNAL_URL cannot be a base URL")?
            .pop_if_empty()
            .extend(path);
        Ok(url)
    };
    let login: Value = http
        .post(endpoint(&["auth", "login"])?)
        .timeout(CAP_ADMIN_TIMEOUT)
        .json(&json!({"admin_key": settings.cap_admin_key}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let field = |name: &str| login[name].as_str().filter(|value| !value.is_empty());
    let (Some(token), Some(hash), true) = (field("session_token"), field("hashed_token"), login["success"] == true)
    else {
        return Err("capd admin login failed".into());
    };
    #[derive(Serialize)]
    struct AdminSession<'a> {
        token: &'a str,
        hash: &'a str,
    }
    let bearer = STANDARD.encode(serde_json::to_vec(&AdminSession { token, hash })?);
    let applied = http
        .put(endpoint(&["server", "keys", site_key, "config"])?)
        .timeout(CAP_ADMIN_TIMEOUT)
        .bearer_auth(&bearer)
        .json(&open_key_config(settings))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status);
    // The admin session is short-lived and logout remains best effort.
    if let Ok(logout) = endpoint(&["server", "logout"]) {
        let _ = http
            .post(logout)
            .timeout(CAP_ADMIN_TIMEOUT)
            .bearer_auth(&bearer)
            .send()
            .await;
    }
    applied.map_err(|error| format!("capd rejected the open-mode rate limit: {}", error.without_url()))?;
    tracing::info!(
        ratelimit_max = OPEN_CAP_RATELIMIT_MAX,
        ratelimit_duration_ms = OPEN_CAP_RATELIMIT_DURATION_MS,
        "raised capd's per-IP rate limit on the lab key"
    );
    Ok(())
}

struct LabState {
    settings: Arc<Settings>,
    db: Db,
    clock: Arc<dyn Clock>,
}

fn lab_routes(state: Arc<LabState>) -> Router {
    Router::new()
        .route("/lab/session", post(lab_session))
        .route("/lab/result", get(lab_result))
        .with_state(state)
}

fn reply(status: StatusCode, body: Value) -> Response {
    (status, [(CACHE_CONTROL, "no-store")], axum::Json(body)).into_response()
}

fn bad_request(message: &str) -> Response {
    reply(StatusCode::BAD_REQUEST, json!({"error": message}))
}

struct SessionRequest {
    user_id: Option<i64>,
    platform: String,
}

impl SessionRequest {
    /// An empty body, `null`, a missing field or a falsy field all fall back to the defaults.
    fn parse(body: &[u8]) -> Result<Self, &'static str> {
        let body: Value = if body.iter().all(u8::is_ascii_whitespace) {
            Value::Null
        } else {
            serde_json::from_slice(body).map_err(|_| "body must be a JSON object")?
        };
        if !body.is_null() && !body.is_object() {
            return Err("body must be a JSON object");
        }
        let user_id = match &body["user_id"] {
            Value::Null => None,
            Value::Number(number) if number.as_i64() == Some(0) => None,
            Value::String(text) if text.trim().is_empty() => None,
            Value::Number(number) => Some(number.as_i64().filter(|id| *id > 0)),
            Value::String(text) => Some(text.trim().parse().ok().filter(|id: &i64| *id > 0)),
            _ => Some(None),
        }
        .map(|id| id.ok_or("user_id must be a positive integer"))
        .transpose()?;
        let platform = match &body["platform"] {
            Value::Null => DEFAULT_PLATFORM,
            Value::String(text) if text.is_empty() => DEFAULT_PLATFORM,
            Value::String(text) if text.chars().count() <= MAX_PLATFORM_CHARS => text,
            _ => return Err("platform must be a string of at most 64 characters"),
        };
        Ok(Self {
            user_id,
            platform: platform.to_owned(),
        })
    }
}

async fn lab_session(State(state): State<Arc<LabState>>, body: Bytes) -> Response {
    let request = match SessionRequest::parse(&body) {
        Ok(request) => request,
        Err(message) => return bad_request(message),
    };
    match mint_session(&state, request).await {
        Ok(session) => reply(StatusCode::OK, session),
        Err(error) => {
            tracing::warn!(%error, "lab session failed");
            reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "could not create the session"}),
            )
        }
    }
}

/// Create a pending direct session in the lab chat and the launch URL a Telegram client would open.
async fn mint_session(state: &LabState, request: SessionRequest) -> LabResult<Value> {
    let user_id = match request.user_id {
        Some(user_id) => user_id,
        None => 10_000_000 + i64::try_from(getrandom::u64()? % 100_000_000)?,
    };
    let now = state.clock.unix_seconds();
    let sid = URL_SAFE_NO_PAD.encode(random_bytes::<18>()?);
    let name = format!("lab{user_id}");
    state
        .db
        .create_session(NewSession {
            sid: &sid,
            kind: "direct",
            chat_id: LAB_CHAT_ID,
            chat_title: LAB_CHAT_TITLE,
            user_id,
            user_name: &name,
            now,
            expires_at: now.saturating_add(state.settings.verify_timeout),
            query_id: None,
            user_chat_id: None,
            restore_perms: None,
        })
        .await?;
    let user = json!({"id": user_id, "first_name": name}).to_string();
    let auth_date = now.to_string();
    let query_id = format!("AA{}", hex::encode(random_bytes::<6>()?));
    let init_data = sign_init_data(
        &state.settings.bot_token,
        &[("user", &user), ("auth_date", &auth_date), ("query_id", &query_id)],
    );
    let url = format!(
        "{}/v?sid={sid}#tgWebAppData={}&tgWebAppVersion=9.6&tgWebAppPlatform={}&tgWebAppThemeParams=%7B%7D",
        state.settings.public_origin(),
        encode_component(&init_data),
        encode_component(&request.platform),
    );
    tracing::info!(user_id, platform = %request.platform, "lab session minted");
    Ok(json!({"sid": sid, "url": url, "initData": init_data, "user_id": user_id}))
}

#[derive(Deserialize)]
struct ResultQuery {
    #[serde(default)]
    sid: String,
}

async fn lab_result(State(state): State<Arc<LabState>>, Query(query): Query<ResultQuery>) -> Response {
    match state.db.get_session(&query.sid).await {
        Ok(Some(session)) => {
            let flags = session
                .flags
                .as_deref()
                .and_then(|flags| serde_json::from_str::<Value>(flags).ok())
                .unwrap_or_else(|| json!([]));
            reply(
                StatusCode::OK,
                json!({
                    "status": session.status,
                    "reason": session.reason,
                    "flags": flags,
                    "attempts": session.attempts,
                    "challenges": session.challenges,
                }),
            )
        }
        Ok(None) => reply(StatusCode::NOT_FOUND, json!({"error": "no such session"})),
        Err(error) => {
            tracing::warn!(%error, "lab result failed");
            reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "could not read the session"}),
            )
        }
    }
}

/// Telegram's Mini App signature: HMAC-SHA256 over the sorted `key=value` lines, keyed with
/// HMAC-SHA256("WebAppData", bot token), appended as a lowercase hex `hash` field.
fn sign_init_data(bot_token: &str, fields: &[(&str, &str)]) -> String {
    let mut sorted = fields.to_vec();
    sorted.sort_unstable();
    let check = sorted
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut secret = Hmac::<Sha256>::new_from_slice(b"WebAppData").expect("HMAC accepts keys of any length");
    secret.update(bot_token.as_bytes());
    let mut mac =
        Hmac::<Sha256>::new_from_slice(&secret.finalize().into_bytes()).expect("HMAC accepts keys of any length");
    mac.update(check.as_bytes());
    let hash = hex::encode(mac.finalize().into_bytes());
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter().copied())
        .append_pair("hash", &hash)
        .finish()
}

fn encode_component(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn random_bytes<const N: usize>() -> Result<[u8; N], getrandom::Error> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)?;
    Ok(bytes)
}

/// A fresh token per run, shaped like a real one, so initData from another run never validates.
fn random_bot_token() -> Result<String, getrandom::Error> {
    Ok(format!(
        "{}:lab-{}",
        getrandom::u32()? % 1_000_000_000,
        hex::encode(random_bytes::<8>()?)
    ))
}

/// A private directory under the system temp dir; it is kept after exit for inspection.
fn lab_dir() -> LabResult<PathBuf> {
    let base = env::temp_dir();
    for _ in 0..8 {
        let dir = base.join(format!("zeta-gate-lab-{}", hex::encode(random_bytes::<6>()?)));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("could not create {}: {error}", dir.display()).into()),
        }
    }
    Err(format!("could not create a lab directory in {}", base.display()).into())
}
