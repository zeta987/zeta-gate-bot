//! Client for the private capd service: bootstrap, browser proxy, siteverify and assets.

use std::collections::HashMap;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::{Mutex, RwLock};
use url::Url;

const FORWARD_HEADERS: &[&str] = &[
    "user-agent",
    "accept",
    "accept-language",
    "content-type",
    "origin",
    "referer",
    "sec-ch-ua",
    "sec-ch-ua-mobile",
    "sec-ch-ua-platform",
    "sec-ch-ua-platform-version",
    "sec-ch-ua-model",
    "sec-ch-ua-full-version-list",
    "sec-fetch-site",
    "sec-fetch-mode",
    "sec-fetch-dest",
    "signature",
    "signature-input",
    "signature-agent",
];
pub const CLIENT_IP_HEADER: &str = "X-Gate-Client-IP";
const ASSET_FILES: &[&str] = &[
    "widget.js",
    "floating.js",
    "cap_wasm.js",
    "cap_wasm_bg.wasm",
    "hashwx.wasm",
];
// Widget and WASM versions tested with capd 4.0.23.
const WIDGET_VERSION: &str = "0.1.65";
const WASM_VERSION: &str = "0.0.8";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Error)]
pub enum CapError {
    #[error("invalid capd base URL")]
    InvalidBaseUrl,
    #[error("capd did not become healthy")]
    Unhealthy,
    #[error("capd {operation} failed ({status})")]
    Rejected {
        operation: &'static str,
        status: StatusCode,
    },
    #[error("capd {0} returned a malformed response")]
    Malformed(&'static str),
    #[error("capd HTTP request failed")]
    Http(#[source] reqwest::Error),
    #[error("capd is not ready")]
    NotReady,
    #[error("invalid capd proxy action")]
    InvalidAction,
    #[error("invalid capd client IP header")]
    InvalidClientIp,
}

impl CapError {
    pub(crate) fn is_unreachable(&self) -> bool {
        match self {
            Self::NotReady => true,
            // Reqwest can classify a connect timeout as both a connect error and a timeout.
            Self::Http(error) => error.is_connect() && !error.is_timeout(),
            _ => false,
        }
    }
}

impl From<reqwest::Error> for CapError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(error.without_url())
    }
}

#[derive(Clone)]
pub struct ProxyResult {
    pub status: StatusCode,
    pub body: Bytes,
    pub content_type: HeaderValue,
}

impl ProxyResult {
    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }
}

pub struct CapConfig {
    pub base_url: String,
    pub admin_key: String,
    pub key_name: String,
    pub public_origin: String,
    pub hashwx_difficulty: i64,
    pub block_agents: String,
    pub behavior: String,
    pub detect_automated_interactions: bool,
}

#[derive(Clone)]
struct Credentials {
    site_key: String,
    secret: String,
}

pub struct CapClient {
    http: Client,
    base_url: Url,
    admin_key: String,
    key_name: String,
    desired: Value,
    bootstrap_lock: Mutex<()>,
    credentials: RwLock<Option<Credentials>>,
    assets: RwLock<HashMap<&'static str, ProxyResult>>,
}

impl CapClient {
    /// The shared HTTP client supplies the design's five-second connect timeout.
    pub fn new(http: Client, config: CapConfig) -> Result<Self, CapError> {
        let base_url = Url::parse(config.base_url.trim_end_matches('/')).map_err(|_| CapError::InvalidBaseUrl)?;
        if !matches!(base_url.scheme(), "http" | "https") || base_url.query().is_some() || base_url.fragment().is_some()
        {
            return Err(CapError::InvalidBaseUrl);
        }
        let desired = json!({
            "name": config.key_name,
            "protocol": "hashwx",
            "hashwxDifficulty": config.hashwx_difficulty,
            "instrumentation": true,
            "blockAutomatedBrowsers": true,
            "detectAutomatedInteractions": config.detect_automated_interactions,
            "blockAutomatedInteractions": false,
            "behavior": config.behavior,
            "blockAgents": config.block_agents,
            "allowVerifiedAgents": false,
            "corsOrigins": [config.public_origin],
        });
        Ok(Self {
            http,
            base_url,
            admin_key: config.admin_key,
            key_name: config.key_name,
            desired,
            bootstrap_lock: Mutex::new(()),
            credentials: RwLock::default(),
            assets: RwLock::default(),
        })
    }

    pub async fn ready(&self) -> bool {
        self.credentials.read().await.is_some()
    }

    pub async fn site_key(&self) -> Option<String> {
        self.credentials
            .read()
            .await
            .as_ref()
            .map(|credentials| credentials.site_key.clone())
    }

    fn request(&self, method: Method, path: &[&str]) -> RequestBuilder {
        let mut url = self.base_url.clone();
        url.path_segments_mut()
            .expect("HTTP URLs have a path")
            .pop_if_empty()
            .extend(path);
        self.http.request(method, url).timeout(REQUEST_TIMEOUT)
    }

    pub async fn health_ok(&self) -> bool {
        self.request(Method::GET, &["health"])
            .send()
            .await
            .is_ok_and(|resp| resp.status() == StatusCode::OK)
    }

    pub async fn wait_healthy(&self, attempts: usize, delay: Duration) -> Result<(), CapError> {
        for _ in 0..attempts {
            if self.health_ok().await {
                return Ok(());
            }
            tokio::time::sleep(delay).await;
        }
        Err(CapError::Unhealthy)
    }

    /// Create or reuse the site key and apply instance and key settings.
    pub async fn bootstrap(&self) -> Result<(), CapError> {
        let _lock = self.bootstrap_lock.lock().await;
        self.wait_healthy(90, Duration::from_secs(2)).await?;
        let login = self
            .request(Method::POST, &["auth", "login"])
            .json(&json!({"admin_key":self.admin_key}))
            .send()
            .await?;
        let login: Value = read_json(require_ok(login, "login")?, "login").await?;
        if login["success"] != true {
            return Err(CapError::Rejected {
                operation: "login",
                status: StatusCode::OK,
            });
        }
        let token = field(&login, "session_token", "login")?;
        let hash = field(&login, "hashed_token", "login")?;
        #[derive(serde::Serialize)]
        struct Session<'a> {
            token: &'a str,
            hash: &'a str,
        }
        let bearer = STANDARD.encode(serde_json::to_vec(&Session { token, hash }).expect("strings serialize to JSON"));
        let result = self.configure(&bearer).await;
        // The admin session is short-lived and logout remains best effort.
        let _ = self
            .request(Method::POST, &["server", "logout"])
            .bearer_auth(&bearer)
            .send()
            .await;
        let credentials = result?;
        *self.credentials.write().await = Some(credentials);
        Ok(())
    }

    async fn configure(&self, bearer: &str) -> Result<Credentials, CapError> {
        for (name, body) in [
            ("headers", json!({"ipHeader": CLIENT_IP_HEADER})),
            (
                "assets",
                json!({"enabled": true, "widget": WIDGET_VERSION, "wasm": WASM_VERSION}),
            ),
            ("analytics", json!({"retentionDays": 30, "anonymizeDays": 7})),
        ] {
            let response = self
                .request(Method::PUT, &["server", "settings", name])
                .bearer_auth(bearer)
                .json(&body)
                .send()
                .await?;
            require_ok(response, name)?;
        }
        let response = self
            .request(Method::GET, &["server", "keys"])
            .bearer_auth(bearer)
            .send()
            .await?;
        let keys: Vec<Value> = read_json(require_ok(response, "key list")?, "key list").await?;
        let credentials = match keys.iter().find(|key| key["name"].as_str() == Some(&self.key_name)) {
            Some(existing) => {
                let site_key = site_key(existing, "key list")?;
                let secret = self.read_secret(bearer, &site_key).await?;
                Credentials { site_key, secret }
            }
            None => {
                let response = self
                    .request(Method::POST, &["server", "keys"])
                    .bearer_auth(bearer)
                    .json(&self.desired)
                    .send()
                    .await?;
                let body: Value = read_json(require_ok(response, "key create")?, "key create").await?;
                Credentials {
                    site_key: site_key(&body, "key create")?,
                    secret: field(&body, "secretKey", "key create")?.to_owned(),
                }
            }
        };
        let response = self
            .request(Method::PUT, &["server", "keys", &credentials.site_key, "config"])
            .bearer_auth(bearer)
            .json(&self.desired)
            .send()
            .await?;
        require_ok(response, "key config")?;
        Ok(credentials)
    }

    async fn read_secret(&self, bearer: &str, site_key: &str) -> Result<String, CapError> {
        let response = self
            .request(Method::GET, &["server", "keys", site_key, "secret"])
            .bearer_auth(bearer)
            .send()
            .await?;
        if response.status() == StatusCode::CONFLICT {
            // Existing secrets were sealed with a different admin key.
            let response = self
                .request(Method::POST, &["server", "keys", site_key, "rotate-secret"])
                .bearer_auth(bearer)
                .send()
                .await?;
            let data: Value = read_json(require_ok(response, "secret rotation")?, "secret rotation").await?;
            let secret = field(&data, "secretKey", "secret rotation")?.to_owned();
            tracing::warn!("capd site key secret was unreadable and was rotated");
            return Ok(secret);
        }
        let data: Value = read_json(require_ok(response, "secret read")?, "secret read").await?;
        Ok(field(&data, "secretKey", "secret read")?.to_owned())
    }

    pub async fn forward(
        &self,
        action: &str,
        body: Bytes,
        headers: &HeaderMap,
        client_ip: &str,
    ) -> Result<ProxyResult, CapError> {
        if !matches!(action, "challenge" | "redeem") {
            return Err(CapError::InvalidAction);
        }
        let site_key = self.site_key().await.ok_or(CapError::NotReady)?;
        let mut outgoing = HeaderMap::new();
        for &name in FORWARD_HEADERS {
            if let Some(value) = headers.get(name) {
                outgoing.insert(name, value.clone());
            }
        }
        outgoing
            .entry(CONTENT_TYPE)
            .or_insert(HeaderValue::from_static("application/octet-stream"));
        let ip = HeaderValue::from_str(client_ip).map_err(|_| CapError::InvalidClientIp)?;
        outgoing.insert("x-gate-client-ip", ip);
        let response = self
            .request(Method::POST, &[&site_key, action])
            .body(body)
            .headers(outgoing)
            .send()
            .await?;
        read_proxy(response, "application/json").await
    }

    pub async fn siteverify(&self, token: &str) -> Result<Value, CapError> {
        Ok(self.siteverify_response(token).await?.1)
    }

    pub(crate) async fn siteverify_response(&self, token: &str) -> Result<(StatusCode, Value), CapError> {
        let credentials = self.credentials.read().await.clone().ok_or(CapError::NotReady)?;
        let response = self
            .request(Method::POST, &[&credentials.site_key, "siteverify"])
            .json(&json!({"secret":credentials.secret,"response":token}))
            .send()
            .await?;
        let status = response.status();
        let data: Value = read_json(response, "siteverify").await.map_err(|error| {
            if status.is_server_error() && matches!(error, CapError::Malformed(_)) {
                CapError::Rejected {
                    operation: "siteverify",
                    status,
                }
            } else {
                error
            }
        })?;
        if !data.is_object() {
            return Ok((
                status,
                json!({"success":false,"error":format!("bad response {}", status.as_u16())}),
            ));
        }
        Ok((status, data))
    }

    pub async fn asset(&self, name: &str) -> Result<ProxyResult, CapError> {
        let Some(&name) = ASSET_FILES.iter().find(|&&file| file == name) else {
            return Ok(ProxyResult {
                status: StatusCode::NOT_FOUND,
                body: Bytes::from_static(b"not found"),
                content_type: HeaderValue::from_static("text/plain"),
            });
        };
        if let Some(cached) = self.assets.read().await.get(name) {
            return Ok(cached.clone());
        }
        let response = self.request(Method::GET, &["assets", name]).send().await?;
        let asset = read_proxy(response, "application/octet-stream").await?;
        if asset.status == StatusCode::OK {
            self.assets.write().await.insert(name, asset.clone());
        }
        Ok(asset)
    }
}

fn require_ok(response: Response, operation: &'static str) -> Result<Response, CapError> {
    let status = response.status();
    if status == StatusCode::OK {
        Ok(response)
    } else {
        Err(CapError::Rejected { operation, status })
    }
}

async fn read_json<T: DeserializeOwned>(response: Response, operation: &'static str) -> Result<T, CapError> {
    response.json().await.map_err(|error| {
        if error.is_decode() {
            CapError::Malformed(operation)
        } else {
            error.into()
        }
    })
}

fn field<'a>(data: &'a Value, key: &str, operation: &'static str) -> Result<&'a str, CapError> {
    data[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or(CapError::Malformed(operation))
}

fn site_key(data: &Value, operation: &'static str) -> Result<String, CapError> {
    let key = field(data, "siteKey", operation)?;
    // URL segment setters skip dot segments. A site key must identify a real segment.
    if matches!(key, "." | "..") {
        return Err(CapError::Malformed(operation));
    }
    Ok(key.to_owned())
}

async fn read_proxy(response: Response, default_type: &'static str) -> Result<ProxyResult, CapError> {
    let status = response.status();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static(default_type));
    let body = response.bytes().await?;
    Ok(ProxyResult {
        status,
        body,
        content_type,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn only_not_ready_is_unreachable_among_cap_errors_without_a_transport_error() {
        for (error, expected) in [
            (CapError::InvalidBaseUrl, false),
            (CapError::Unhealthy, false),
            (
                CapError::Rejected {
                    operation: "siteverify",
                    status: StatusCode::SERVICE_UNAVAILABLE,
                },
                false,
            ),
            (CapError::Malformed("siteverify"), false),
            (CapError::NotReady, true),
            (CapError::InvalidAction, false),
            (CapError::InvalidClientIp, false),
        ] {
            assert_eq!(error.is_unreachable(), expected, "{error:?}");
        }
    }

    #[tokio::test]
    async fn a_refused_connection_is_unreachable() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let client = Client::builder().no_proxy().build().unwrap();
        let error = client
            .get(format!("http://{address}"))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .unwrap_err();
        assert!(error.is_connect());
        assert!(CapError::from(error).is_unreachable());
    }

    #[tokio::test]
    async fn timeouts_status_errors_and_decode_errors_do_not_count_as_unreachable() {
        let server = MockServer::start().await;
        for (route, response) in [
            ("/slow", ResponseTemplate::new(200).set_delay(Duration::from_secs(1))),
            ("/status", ResponseTemplate::new(503)),
            ("/decode", ResponseTemplate::new(200).set_body_string("invalid JSON")),
        ] {
            Mock::given(path(route)).respond_with(response).mount(&server).await;
        }
        let client = Client::builder().no_proxy().build().unwrap();

        let timeout = client
            .get(format!("{}/slow", server.uri()))
            .timeout(Duration::from_millis(100))
            .send()
            .await
            .unwrap_err();
        assert!(timeout.is_timeout());
        assert!(!CapError::from(timeout).is_unreachable());

        let status = client
            .get(format!("{}/status", server.uri()))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap_err();
        assert_eq!(status.status(), Some(StatusCode::SERVICE_UNAVAILABLE));
        assert!(!CapError::from(status).is_unreachable());

        let decode = client
            .get(format!("{}/decode", server.uri()))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap_err();
        assert!(decode.is_decode());
        assert!(!CapError::from(decode).is_unreachable());
    }

    #[tokio::test]
    async fn a_truncated_response_body_does_not_count_as_unreachable() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let request = client.get(format!("http://{address}")).timeout(Duration::from_secs(5));
        let (response, ()) = tokio::join!(request.send(), async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nx")
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
        });
        let body_error = response.unwrap().bytes().await.unwrap_err();
        assert!(body_error.is_body() || body_error.is_decode());
        assert!(!CapError::from(body_error).is_unreachable());
    }
}
