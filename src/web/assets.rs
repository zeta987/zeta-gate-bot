use std::borrow::Cow;
use std::ops::Range;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::Path;
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderName, HeaderValue, IF_MATCH,
    IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE, IF_UNMODIFIED_SINCE, LAST_MODIFIED, RANGE,
};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "static/"]
struct Files;

pub(super) async fn page(headers: HeaderMap) -> Response {
    embedded("verify.html", false, &headers)
}

pub(super) async fn help_page(headers: HeaderMap) -> Response {
    embedded("help.html", true, &headers)
}

pub(super) async fn static_asset(Path(name): Path<String>, headers: HeaderMap) -> Response {
    if matches!(name.as_str(), "verify.js" | "verify.css" | "i18n.json") {
        embedded(&name, true, &headers)
    } else {
        (StatusCode::NOT_FOUND, "404: Not Found").into_response()
    }
}

fn embedded(name: &str, revalidate: bool, request: &HeaderMap) -> Response {
    let Some(asset) = Files::get(name) else {
        return (StatusCode::NOT_FOUND, "404: Not Found").into_response();
    };
    let etag = format!("\"{}\"", hex::encode(asset.metadata.sha256_hash()));
    let last_modified = asset
        .metadata
        .last_modified()
        .and_then(|stamp| UNIX_EPOCH.checked_add(Duration::from_secs(stamp)));
    let mut response = Response::new(Body::empty());
    let headers = response.headers_mut();
    if revalidate {
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    if let Some(tags) = header_str(request, IF_MATCH) {
        if !matches_etag(tags, &etag, false) {
            *response.status_mut() = StatusCode::PRECONDITION_FAILED;
            return response;
        }
    } else if last_modified
        .zip(request_date(request, IF_UNMODIFIED_SINCE))
        .is_some_and(|(modified, limit)| modified > limit)
    {
        *response.status_mut() = StatusCode::PRECONDITION_FAILED;
        return response;
    }

    headers.insert(ETAG, header_value(&etag));
    if let Some(modified) = last_modified {
        headers.insert(LAST_MODIFIED, header_value(&httpdate::fmt_http_date(modified)));
    }
    let not_modified = match header_str(request, IF_NONE_MATCH) {
        Some(tags) => matches_etag(tags, &etag, true),
        None => last_modified
            .zip(request_date(request, IF_MODIFIED_SINCE))
            .is_some_and(|(modified, limit)| modified <= limit),
    };
    if not_modified {
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        return response;
    }

    let bytes = match asset.data {
        Cow::Borrowed(bytes) => Bytes::from_static(bytes),
        Cow::Owned(bytes) => Bytes::from(bytes),
    };
    let size = bytes.len();
    let mut status = StatusCode::OK;
    let range_applies = last_modified
        .zip(request_date(request, IF_RANGE))
        .is_none_or(|(modified, limit)| modified <= limit);
    let content = if let Some(requested) = header_str(request, RANGE).filter(|_| range_applies) {
        let Some(range) = byte_range(requested, size) else {
            headers.insert(CONTENT_RANGE, header_value(&format!("bytes */{size}")));
            *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            return response;
        };
        headers.insert(
            CONTENT_RANGE,
            header_value(&format!("bytes {}-{}/{size}", range.start, range.end - 1)),
        );
        status = StatusCode::PARTIAL_CONTENT;
        bytes.slice(range)
    } else {
        bytes
    };
    let mime = mime_guess::from_path(name).first_or_octet_stream();
    headers.insert(CONTENT_TYPE, header_value(mime.essence_str()));
    headers.insert(CONTENT_LENGTH, header_value(&content.len().to_string()));
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    *response.status_mut() = status;
    *response.body_mut() = Body::from(content);
    response
}

fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).expect("generated ASCII response header")
}

fn header_str(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    headers.get(name)?.to_str().ok()
}

fn request_date(headers: &HeaderMap, name: HeaderName) -> Option<SystemTime> {
    httpdate::parse_http_date(header_str(headers, name)?).ok()
}

fn matches_etag(tags: &str, expected: &str, weak: bool) -> bool {
    tags.split(',').map(str::trim).any(|tag| {
        let tag = if weak {
            tag.strip_prefix("W/").unwrap_or(tag)
        } else {
            tag
        };
        tag == "*" || tag == expected
    })
}

fn byte_range(header: &str, size: usize) -> Option<Range<usize>> {
    let (first, last) = header.strip_prefix("bytes=")?.split_once('-')?;
    let decimal = |value: &str| {
        (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| value.parse::<usize>().ok())
            .flatten()
    };
    let (start, end) = if first.is_empty() {
        (size.saturating_sub(decimal(last)?), size)
    } else {
        let end = if last.is_empty() {
            size
        } else {
            decimal(last)?.saturating_add(1).min(size)
        };
        (decimal(first)?, end)
    };
    (start < end).then_some(start..end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn static_asset_serves_i18n_json_with_json_content_type_and_no_cache() {
        let response = static_asset(Path("i18n.json".to_owned()), HeaderMap::new()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(
            response.headers().get(CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        assert!(response.headers().contains_key(ETAG));
        let body = axum::body::to_bytes(response.into_body(), 256 * 1024).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(parsed.is_object());

        let missing = static_asset(Path("verify.html".to_owned()), HeaderMap::new()).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }
}
