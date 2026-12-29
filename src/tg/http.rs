//! HTTP transport for the Telegram Bot API.

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use reqwest::{
    Client, RequestBuilder, StatusCode,
    header::{AGE, DATE, HeaderMap, RETRY_AFTER},
    multipart::{Form, Part},
};
use serde_json::Value;

use super::{DatedTelegramResponse, TelegramApi, TgError, media};

const BOT_API_URL: &str = "https://api.telegram.org";
pub(super) const MAX_RETRY_AFTER_SECONDS: u64 = 30;

pub struct HttpTelegram {
    client: Client,
    file_client: Option<Client>,
    token: String,
    base_url: String,
}

impl HttpTelegram {
    /// The caller configures the shared client's 5-second connect timeout.
    pub fn new(client: Client, token: impl Into<String>) -> Self {
        Self::with_base_url(client, token, BOT_API_URL)
    }

    pub fn with_base_url(client: Client, token: impl Into<String>, base_url: &str) -> Self {
        Self {
            client,
            // The shared client's redirect policy cannot be changed per request.
            // Fail closed for all file operations if this client is unavailable.
            file_client: Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .build()
                .ok(),
            token: token.into(),
            base_url: base_url.trim_end_matches('/').to_owned(),
        }
    }

    fn request(&self, method: &str, body: &Value) -> Result<RequestBuilder, TgError> {
        let timeout = if method.eq_ignore_ascii_case("getUpdates") {
            body["timeout"].as_u64().unwrap_or_default().saturating_add(10)
        } else {
            60
        };
        let client = if method.eq_ignore_ascii_case("getFile") {
            self.file_client
                .as_ref()
                .ok_or_else(|| TgError::new(0, "file downloads unavailable"))?
        } else {
            &self.client
        };
        Ok(client
            .post(format!("{}/bot{}/{method}", self.base_url, self.token))
            .timeout(Duration::from_secs(timeout))
            .json(body))
    }

    async fn send(&self, method: &str, body: &Value, capture_date: bool) -> Result<DatedTelegramResponse, TgError> {
        let response = self.request(method, body)?.send().await.map_err(transport_error)?;
        self.decode(response, capture_date).await
    }

    async fn decode(&self, response: reqwest::Response, capture_date: bool) -> Result<DatedTelegramResponse, TgError> {
        let status = response.status();
        let server_date = if capture_date {
            official_response_date(response.url(), response.headers())
        } else {
            None
        };
        let retry_header = retry_after(response.headers());
        match response.json::<Value>().await {
            Ok(mut envelope) => {
                if status.is_success() && envelope["ok"].as_bool() == Some(true) {
                    return envelope
                        .as_object_mut()
                        .and_then(|object| object.remove("result"))
                        .map(|value| DatedTelegramResponse { value, server_date })
                        .ok_or_else(|| TgError::new(0, "missing Telegram API result"));
                }
                let code = if status == StatusCode::TOO_MANY_REQUESTS {
                    i32::from(status.as_u16())
                } else {
                    envelope["error_code"]
                        .as_i64()
                        .and_then(|code| i32::try_from(code).ok())
                        .unwrap_or_else(|| status_code(status))
                };
                let description = envelope["description"]
                    .as_str()
                    .unwrap_or("unexpected Telegram response");
                let description = if self.token.is_empty() {
                    description.to_owned()
                } else {
                    description.replace(&self.token, "[redacted]")
                };
                Err(TgError {
                    code,
                    description,
                    retry_after: envelope["parameters"]["retry_after"].as_u64().or(retry_header),
                    migrate_to_chat_id: envelope["parameters"]["migrate_to_chat_id"].as_i64(),
                })
            }
            Err(error) if status.is_success() => Err(transport_error(error)),
            Err(_) => Err(TgError {
                retry_after: retry_header,
                ..TgError::new(status_code(status), "non-JSON Telegram response")
            }),
        }
    }

    async fn download(&self, path: &str, limit: usize) -> Result<Vec<u8>, TgError> {
        let invalid = || TgError::new(0, "invalid Telegram file");
        if !media::valid_file_path(path) {
            return Err(invalid());
        }
        let mut response = self
            .file_client
            .as_ref()
            .ok_or_else(|| TgError::new(0, "file downloads unavailable"))?
            .get(format!("{}/file/bot{}/{path}", self.base_url, self.token))
            .send()
            .await
            .map_err(transport_error)?;
        if response.status() != StatusCode::OK {
            return Err(TgError {
                retry_after: retry_after(response.headers()),
                ..TgError::new(status_code(response.status()), "Telegram file unavailable")
            });
        }
        if response.content_length().is_some_and(|size| size > limit as u64) {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            if chunk.len() > limit - bytes.len() {
                return Err(invalid());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

impl TelegramApi for HttpTelegram {
    fn upload_sweep_html(
        &self,
        chat: i64,
        html: String,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + '_>> {
        Box::pin(async move {
            if html.len() > super::MAX_SWEEP_HTML_BYTES {
                return Err(TgError::new(0, "sweep report too large"));
            }
            let document = Part::bytes(html.into_bytes())
                .file_name("sweep.html")
                .mime_str("text/html")
                .map_err(transport_error)?;
            let form = Form::new().text("chat_id", chat.to_string()).part("document", document);
            let response = self
                .file_client
                .as_ref()
                .ok_or_else(|| TgError::new(0, "file uploads unavailable"))?
                .post(format!("{}/bot{}/sendDocument", self.base_url, self.token))
                .timeout(Duration::from_secs(60))
                .multipart(form)
                .send()
                .await
                .map_err(transport_error)?;
            // A server error could echo report contents. Keep only structured error metadata.
            self.decode(response, false)
                .await
                .map(|response| response.value)
                .map_err(|error| TgError {
                    description: "sweep upload failed".to_owned(),
                    ..error
                })
        })
    }

    fn download_file<'a>(&'a self, path: &'a str) -> Pin<Box<dyn Future<Output = Option<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move { self.download(path, media::MAX_BYTES).await.ok() })
    }

    fn download_avatar<'a>(&'a self, path: &'a str) -> super::AvatarDownload<'a> {
        Box::pin(self.download(path, media::MAX_AVATAR_BYTES))
    }

    fn call_once<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
        Box::pin(async move { self.send(method, &body, false).await.map(|response| response.value) })
    }

    fn call_once_dated<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<DatedTelegramResponse, TgError>> + Send + 'a>> {
        Box::pin(async move { self.send(method, &body, true).await })
    }

    fn call_raw<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
        Box::pin(async move {
            let can_retry = [
                "getMe",
                "getChat",
                "getChatMember",
                "getUserProfilePhotos",
                "getUserPersonalChatMessages",
                "getUpdates",
            ]
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(method));
            let mut retries = 0;
            loop {
                let result = self.send(method, &body, false).await;
                if let Err(TgError {
                    code: 429,
                    retry_after: Some(seconds),
                    ..
                }) = &result
                    && can_retry
                    && *seconds <= MAX_RETRY_AFTER_SECONDS
                    && retries < 3
                {
                    retries += 1;
                    tokio::time::sleep(Duration::from_secs(*seconds)).await;
                } else {
                    return result.map(|response| response.value);
                }
            }
        })
    }
}

fn retry_after(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

fn official_response_date(url: &reqwest::Url, headers: &HeaderMap) -> Option<SystemTime> {
    if url.origin().ascii_serialization() != BOT_API_URL {
        return None;
    }
    let mut ages = headers.get_all(AGE).iter();
    if let Some(age) = ages.next() {
        let age = age.to_str().ok()?;
        if ages.next().is_some() || age.is_empty() || !age.bytes().all(|byte| byte == b'0') {
            return None;
        }
    }
    let mut dates = headers.get_all(DATE).iter();
    let date = dates.next()?.to_str().ok()?;
    if dates.next().is_some() {
        return None;
    }
    httpdate::parse_http_date(date).ok()
}

fn status_code(status: StatusCode) -> i32 {
    if status.is_success() {
        0
    } else {
        i32::from(status.as_u16())
    }
}

fn transport_error(error: reqwest::Error) -> TgError {
    let description = if error.is_timeout() {
        "Telegram request timed out"
    } else if error.is_connect() {
        "could not connect to Telegram"
    } else if error.is_decode() {
        "invalid Telegram API response"
    } else {
        "Telegram transport failed"
    };
    // reqwest errors retain the request URL, which contains the bot token.
    TgError::new(0, description)
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use reqwest::header::HeaderValue;
    use serde_json::json;

    use super::*;

    #[test]
    fn only_an_unambiguous_uncached_date_from_telegram_https_is_trusted() {
        let official = reqwest::Url::parse("https://api.telegram.org/bottest/getChatMember").unwrap();
        let valid_date = HeaderValue::from_static("Sun, 06 Nov 1994 08:49:37 GMT");
        let expected = Some(UNIX_EPOCH + Duration::from_secs(784_111_777));
        let mut headers = HeaderMap::new();
        assert_eq!(official_response_date(&official, &headers), None);
        headers.insert(DATE, HeaderValue::from_static("malformed"));
        assert_eq!(official_response_date(&official, &headers), None);
        headers.insert(DATE, valid_date.clone());
        assert_eq!(official_response_date(&official, &headers), expected);

        for url in [
            "http://api.telegram.org/bottest/getChatMember",
            "https://api.telegram.org:444/bottest/getChatMember",
            "https://example.org/bottest/getChatMember",
        ] {
            assert_eq!(
                official_response_date(&reqwest::Url::parse(url).unwrap(), &headers),
                None
            );
        }

        for age in ["1", "99", "", "unknown", "-1", "0, 4"] {
            headers.insert(AGE, HeaderValue::from_str(age).unwrap());
            assert_eq!(official_response_date(&official, &headers), None, "Age {age:?}");
        }
        headers.insert(AGE, HeaderValue::from_static("0"));
        assert_eq!(official_response_date(&official, &headers), expected);
        headers.append(AGE, HeaderValue::from_static("0"));
        assert_eq!(official_response_date(&official, &headers), None);
        headers.remove(AGE);
        headers.append(DATE, valid_date);
        assert_eq!(official_response_date(&official, &headers), None);
    }

    #[test]
    fn request_deadlines_are_set_per_method_instead_of_inheriting_the_client_timeout() {
        let injected_client = Client::builder().timeout(Duration::from_secs(2)).build().unwrap();
        let http = HttpTelegram::new(injected_client, "test");
        for (method, body, seconds) in [
            ("getChat", json!({"chat_id":1}), 60),
            ("sendMessage", json!({"chat_id":1,"text":"test"}), 60),
            ("getUpdates", json!({"timeout":32}), 42),
            ("getupdates", json!({}), 10),
        ] {
            let request = http.request(method, &body).unwrap().build().unwrap();
            assert_eq!(request.timeout(), Some(&Duration::from_secs(seconds)), "{method}");
        }
    }
}
