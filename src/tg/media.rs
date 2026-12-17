//! A single attachment from the current message. Never fetch previews, linked URLs or nested messages.

use serde_json::{Value, json};

use super::Bot;

pub(super) const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_SECONDS: u64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadError {
    Invalid,
    /// The transport returned no file, including when it refused the stream.
    Unavailable,
}

/// Short-lived Telegram identifiers. Deliberately omit Debug and serialization.
#[derive(Clone)]
pub struct MediaRef {
    file_id: String,
    unique_id: String,
    mime: &'static str,
}

impl MediaRef {
    pub fn from_message(raw: &Value) -> Option<Self> {
        if raw
            .get("has_protected_content")
            .is_some_and(|v| v.as_bool() != Some(false))
        {
            return None;
        }
        if let Some(photos) = raw.get("photo") {
            return photos
                .as_array()?
                .iter()
                .filter_map(|photo| {
                    let media = Self::attachment("photo", photo)?;
                    let area = photo["width"]
                        .as_u64()
                        .unwrap_or_default()
                        .saturating_mul(photo["height"].as_u64().unwrap_or_default());
                    Some((area, media))
                })
                .max_by_key(|(area, _)| *area)
                .map(|(_, media)| media);
        }
        // Telegram duplicates animations in document. Do not reinterpret a rejected animation.
        let kind = ["video", "video_note", "audio", "voice", "animation", "document"]
            .into_iter()
            .find(|key| raw.get(*key).is_some())?;
        Self::attachment(kind, &raw[kind])
    }

    fn attachment(kind: &str, file: &Value) -> Option<Self> {
        if !valid_size(file) || (!matches!(kind, "photo" | "document") && file["duration"].as_u64()? > MAX_SECONDS) {
            return None;
        }
        let mime = match file.get("mime_type") {
            Some(value) => value.as_str()?.trim().to_ascii_lowercase(),
            None => match kind {
                "photo" => "image/jpeg",
                "video" | "video_note" => "video/mp4",
                "voice" => "audio/ogg",
                _ => return None,
            }
            .to_owned(),
        };
        let mime = match (kind, mime.as_str()) {
            ("photo" | "document", "image/jpeg") => "image/jpeg",
            ("photo" | "document", "image/png") => "image/png",
            ("photo" | "document", "image/webp") => "image/webp",
            ("photo" | "document" | "animation", "image/gif") => "image/gif",
            ("video" | "video_note" | "animation", "video/mp4") => "video/mp4",
            ("video" | "animation", "video/webm") => "video/webm",
            ("voice" | "audio", "audio/ogg") => "audio/ogg",
            ("voice" | "audio", "audio/mpeg" | "audio/mp3") => "audio/mpeg",
            ("voice" | "audio", "audio/mp4" | "audio/m4a" | "audio/x-m4a") => "audio/m4a",
            ("audio", "audio/wav" | "audio/x-wav") => "audio/wav",
            ("audio", "audio/aac") => "audio/aac",
            ("audio", "audio/flac" | "audio/x-flac") => "audio/flac",
            _ => return None,
        };
        Some(Self {
            file_id: identifier(&file["file_id"])?,
            unique_id: identifier(&file["file_unique_id"])?,
            mime,
        })
    }

    /// Use only as input to the deduplication digest.
    pub fn identity(&self) -> &str {
        &self.unique_id
    }

    pub fn mime_type(&self) -> &'static str {
        self.mime
    }

    /// The caller supplies a deadline covering both requests.
    pub async fn download(&self, bot: &Bot) -> Result<Vec<u8>, DownloadError> {
        let file = bot
            .api
            .call_once("getFile", json!({"file_id": self.file_id}))
            .await
            .map_err(|_| DownloadError::Unavailable)?;
        if !valid_size(&file) || file["file_unique_id"].as_str() != Some(self.identity()) {
            return Err(DownloadError::Invalid);
        }
        let path = file["file_path"]
            .as_str()
            .filter(|path| valid_file_path(path))
            .ok_or(DownloadError::Invalid)?;
        let bytes = bot.api.download_file(path).await.ok_or(DownloadError::Unavailable)?;
        if bytes.len() > MAX_BYTES
            || file["file_size"]
                .as_u64()
                .is_some_and(|size| size != bytes.len() as u64)
            || !matches_signature(self.mime, &bytes)
        {
            return Err(DownloadError::Invalid);
        }
        Ok(bytes)
    }
}

fn identifier(value: &Value) -> Option<String> {
    let id = value.as_str()?;
    (!id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'=')))
    .then(|| id.to_owned())
}

fn valid_size(file: &Value) -> bool {
    file.get("file_size")
        .is_none_or(|v| v.as_u64().is_some_and(|n| n > 0 && n <= MAX_BYTES as u64))
}

pub(super) fn valid_file_path(path: &str) -> bool {
    path.split('/').all(|part| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
    })
}

// Container signatures only. No local decoding of untrusted media.
fn matches_signature(mime: &str, bytes: &[u8]) -> bool {
    match mime {
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "video/mp4" | "audio/m4a" => bytes.get(4..8) == Some(b"ftyp"),
        "video/webm" => bytes.starts_with(b"\x1a\x45\xdf\xa3"),
        "audio/ogg" => bytes.starts_with(b"OggS"),
        "audio/mpeg" => {
            bytes.starts_with(b"ID3") || matches!(bytes, [0xff, head, ..] if head & 0xe0 == 0xe0 && head & 6 != 0)
        }
        "audio/aac" => matches!(bytes, [0xff, head, ..] if head & 0xf6 == 0xf0),
        "audio/wav" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE"),
        "audio/flac" => bytes.starts_with(b"fLaC"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::tg::testing::FakeTelegram;

    #[test]
    fn only_selects_current_unprotected_media_in_bounds() {
        let file = json!({"file_id":"a", "file_unique_id":"b", "duration":120, "file_size":MAX_BYTES});
        for raw in [
            json!({"voice":file, "has_protected_content":true}),
            json!({"reply_to_message":{"photo":[file]}}),
            json!({"forward_origin":{"audio":file}}),
            json!({"video":{"thumbnail":file}}),
            json!({"new_chat_photo":[file]}),
            json!({"document":file}),
            json!({"video":{"file_id":"a","file_unique_id":"b"}}),
            json!({"voice":{"file_id":"https://example.org/file","file_unique_id":"b","duration":1}}),
        ] {
            assert!(MediaRef::from_message(&raw).is_none());
        }
        let raw = json!({"voice":file});
        assert_eq!(MediaRef::from_message(&raw).unwrap().identity(), "b");
        for (key, value) in [
            ("file_id", json!("")),
            ("file_unique_id", Value::Null),
            ("file_size", json!(MAX_BYTES + 1)),
            ("file_size", json!(-1)),
            ("file_size", json!("100")),
            ("duration", json!(121)),
            ("duration", Value::Null),
            ("mime_type", json!("video/mp4")),
            ("mime_type", json!("audio/unknown")),
        ] {
            let mut invalid = raw.clone();
            invalid["voice"][key] = value;
            assert!(MediaRef::from_message(&invalid).is_none());
        }
    }

    #[tokio::test]
    async fn accepts_supported_signatures_and_refuses_mislabeled_bytes() {
        let fake = Arc::new(FakeTelegram::default());
        let bot = Bot::new(fake.clone(), 1, "test");
        let cases: &[(&str, &str, &[u8])] = &[
            ("document", "image/jpeg", b"\xff\xd8\xff"),
            ("document", "image/png", b"\x89PNG\r\n\x1a\n"),
            ("document", "image/webp", b"RIFF0000WEBP"),
            ("animation", "image/gif", b"GIF89a"),
            ("video_note", "video/mp4", b"\0\0\0\x18ftypisom"),
            ("video", "video/webm", b"\x1a\x45\xdf\xa3"),
            ("voice", "audio/ogg", b"OggS"),
            ("audio", "audio/mpeg", b"ID3"),
            ("audio", "audio/mpeg", b"\xff\xfb"),
            ("audio", "audio/m4a", b"\0\0\0\x18ftypM4A "),
            ("audio", "audio/wav", b"RIFF0000WAVE"),
            ("audio", "audio/aac", b"\xff\xf1"),
            ("audio", "audio/flac", b"fLaC"),
        ];
        for &(kind, mime, bytes) in cases {
            let raw = json!({(kind):{"file_id":"a","file_unique_id":"b","duration":1,"mime_type":mime}});
            let media = MediaRef::from_message(&raw).unwrap();
            assert_eq!(media.mime_type(), mime);
            for (data, expected) in [
                (bytes, Ok(bytes.to_vec())),
                (b"invalid".as_slice(), Err(DownloadError::Invalid)),
            ] {
                fake.push_result("getFile", Ok(json!({"file_unique_id":"b","file_path":"files/file_1"})));
                fake.push_download(Some(data.to_vec()));
                assert_eq!(media.download(&bot).await, expected);
            }
        }
        assert!(
            fake.calls()
                .iter()
                .all(|(method, body)| method == "getFile" && body.is_null())
        );
    }

    #[tokio::test]
    async fn invalid_metadata_never_consumes_a_download() {
        let fake = Arc::new(FakeTelegram::default());
        let bot = Bot::new(fake.clone(), 1, "test");
        let media =
            MediaRef::from_message(&json!({"voice":{"file_id":"a","file_unique_id":"b","duration":1}})).unwrap();
        fake.push_download(Some(b"OggS".to_vec()));
        for file in [
            json!({"file_unique_id":"other","file_path":"voice/a.ogg"}),
            json!({"file_unique_id":"b","file_path":"voice/a.ogg","file_size":MAX_BYTES + 1}),
            json!({"file_unique_id":"b"}),
            json!({"file_path":"voice/a.ogg"}),
        ] {
            fake.push_result("getFile", Ok(file));
            assert_eq!(media.download(&bot).await, Err(DownloadError::Invalid));
        }
        for path in [
            "",
            ".",
            "voice/../a",
            "voice/%2e%2e/a",
            "//example.org/a",
            "/a",
            "a\\b",
            "a#b",
            "a?b",
            "https://example.org",
        ] {
            fake.push_result("getFile", Ok(json!({"file_unique_id":"b","file_path":path})));
            assert_eq!(media.download(&bot).await, Err(DownloadError::Invalid));
        }
        fake.push_result("getFile", Ok(json!({"file_unique_id":"b","file_path":"voice/a.ogg"})));
        assert_eq!(media.download(&bot).await, Ok(b"OggS".to_vec()));
    }

    #[tokio::test]
    async fn distinguishes_missing_download_from_invalid_size() {
        let fake = Arc::new(FakeTelegram::default());
        let bot = Bot::new(fake.clone(), 1, "test");
        let media =
            MediaRef::from_message(&json!({"voice":{"file_id":"a","file_unique_id":"b","duration":1}})).unwrap();
        let file = json!({"file_unique_id":"b","file_path":"voice/a.ogg","file_size":5});
        fake.push_result("getFile", Ok(file.clone()));
        fake.push_download(None);
        assert_eq!(media.download(&bot).await, Err(DownloadError::Unavailable));
        fake.push_result("getFile", Ok(file));
        fake.push_download(Some(b"OggS".to_vec()));
        assert_eq!(media.download(&bot).await, Err(DownloadError::Invalid));
    }
}
