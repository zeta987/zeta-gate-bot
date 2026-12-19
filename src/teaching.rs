//! Explicit examples selected by the owner of one private review group.
//! The registry keeps keyed evidence, never the original text, URLs or media.

mod media;
mod text;

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{ModerationMode, Settings};
use crate::db::Db;
use crate::learner_features::hashed;
use crate::model::Authored;
use crate::spam::{self, RegistrySnapshot};
use crate::tg::media::MediaRef;

pub(crate) use text::destinations;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Scope {
    pub admin: i64,
    pub chats: Vec<i64>,
}

impl Scope {
    pub(crate) fn configured(settings: &Settings) -> Option<Self> {
        let admin = settings.admin_chat_id.filter(|&id| id < 0)?;
        // The command has no pool selector. Never merge unrelated communities.
        let [pool] = settings.shared_confirmation_groups.as_slice() else {
            return None;
        };
        if pool.len() < 2
            || pool
                .iter()
                .any(|&id| id >= 0 || id == admin || !settings.allowed_chat_ids.contains(&id))
        {
            return None;
        }
        let mut chats = pool.clone();
        chats.sort_unstable();
        Some(Self { admin, chats })
    }

    pub(crate) fn source(settings: &Settings, chat: i64) -> Option<Self> {
        Self::configured(settings)
            .filter(|scope| scope.chats.contains(&chat) && settings.moderation_mode_for(chat) != ModerationMode::Off)
    }

    pub(crate) fn key(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(b"teacher-pool-v1");
        digest.update(self.admin.to_be_bytes());
        for chat in &self.chats {
            digest.update(chat.to_be_bytes());
        }
        hex::encode(digest.finalize())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Blacklist,
    Teach,
}

impl Mode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Blacklist => "blacklist",
            Self::Teach => "teach",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Format {
    Text,
    Destination,
    Image,
    Video,
    Audio,
}

impl Format {
    fn of(file: &MediaRef) -> Self {
        match file.mime_type().split_once('/').map(|(kind, _)| kind) {
            Some("image") => Self::Image,
            Some("video") => Self::Video,
            _ => Self::Audio,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Signature {
    pub format: Format,
    exact: String,
    destination: Option<String>,
    links: Vec<String>,
    grams: Vec<u64>,
    attachment: Option<String>,
    content: Option<String>,
    chunks: Vec<u64>,
}

impl Signature {
    pub(crate) fn build(
        key: &[u8],
        authored: &Authored,
        file: Option<&MediaRef>,
        bytes: Option<&[u8]>,
    ) -> Option<Self> {
        if key.is_empty() || file.is_none() && authored.text.trim().is_empty() && authored.button_urls.is_empty() {
            return None;
        }
        let text = text::features(key, authored);
        let destination = text.destination.filter(|_| file.is_none() && !authored.has_media);
        let format = match file {
            Some(file) => Format::of(file),
            None if destination.is_some() => Format::Destination,
            None => Format::Text,
        };
        let attachment = file.map(|file| hashed(key, b"manual-file-v1", file.identity()));
        let (content, chunks) = match bytes {
            Some(bytes) if file.is_some() && !bytes.is_empty() => {
                let (hash, chunks) = media::contents(key, bytes);
                (Some(hash), chunks)
            }
            Some(_) => return None,
            None => (None, vec![]),
        };
        Some(Self {
            format,
            exact: text.exact,
            destination,
            links: text.links,
            grams: text.grams,
            attachment,
            content,
            chunks,
        })
    }

    pub(crate) fn identity(&self) -> String {
        let key = (
            &self.format,
            &self.exact,
            self.content.as_ref().or(self.attachment.as_ref()),
        );
        hex::encode(Sha256::digest(serde_json::to_vec(&key).expect("typed sample key")))
    }

    fn compare(&self, post: &Self) -> Option<Quality> {
        let same_file = match (&self.content, &post.content) {
            (Some(a), Some(b)) => a == b,
            _ => self.attachment == post.attachment,
        };
        if self.format == post.format && self.exact == post.exact && same_file {
            return Some(Quality::Exact);
        }
        if let Some(destination) = &self.destination {
            return post.links.contains(destination).then_some(Quality::Destination);
        }
        let reused_media = self.attachment.is_some()
            && self.format == post.format
            && (same_file || media::similar(&self.chunks, &post.chunks));
        let reused_copy = self.grams.len() >= 15
            && post.grams.len() >= 15
            && self
                .grams
                .iter()
                .filter(|g| post.grams.binary_search(g).is_ok())
                .count()
                * 5
                >= self.grams.len().max(post.grams.len()) * 4;
        (reused_media || reused_copy).then_some(Quality::Similar)
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self::build(
            b"test",
            &Authored {
                text: "Example offer".into(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap()
    }
}

pub(crate) async fn prepare_signature(
    key: Vec<u8>,
    authored: Authored,
    file: Option<MediaRef>,
    bytes: Option<Vec<u8>>,
) -> Option<Signature> {
    tokio::task::spawn_blocking(move || Signature::build(&key, &authored, file.as_ref(), bytes.as_deref()))
        .await
        .ok()
        .flatten()
}

#[derive(Debug, Clone)]
pub(crate) struct Sample {
    pub id: i64,
    pub mode: Mode,
    pub signature: Signature,
    pub score: Option<f32>,
    pub created_at: i64,
    pub command_id: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Quality {
    Similar,
    Destination,
    Exact,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Hit {
    pub id: i64,
    pub mode: Mode,
    pub quality: Quality,
    pub score: Option<f32>,
}

pub(crate) fn strong_score(settings: &Settings, score: Option<f32>) -> bool {
    strong_at(settings.llm_delete_threshold, score)
}

fn strong_at(delete_threshold: f32, score: Option<f32>) -> bool {
    score.is_some_and(|p| (delete_threshold.max(crate::moderation::BAN_FLOOR)..=1.0).contains(&p))
}

impl Hit {
    pub(crate) fn can_ban(self, settings: &Settings) -> bool {
        self.can_ban_at(settings.llm_delete_threshold)
    }

    fn can_ban_at(self, threshold: f32) -> bool {
        match self.mode {
            Mode::Blacklist => self.quality != Quality::Similar,
            Mode::Teach => self.quality == Quality::Exact && strong_at(threshold, self.score),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Matcher {
    samples: Arc<Vec<Sample>>,
    key: Vec<u8>,
    threshold: f32,
}

impl Matcher {
    pub(crate) async fn load(db: &Db, settings: &Settings, chat: i64, now: i64) -> Option<Self> {
        let scope = Scope::source(settings, chat)?;
        let samples = db.teaching_samples(&scope).await.ok()?;
        if samples.is_empty() {
            return None;
        }
        let key = db.teaching_key(&scope, now).await.ok()?;
        Some(Self {
            samples,
            key,
            threshold: settings.llm_delete_threshold,
        })
    }

    pub(crate) fn has_media(&self, file: &MediaRef) -> bool {
        self.samples.iter().any(|s| s.signature.format == Format::of(file))
    }

    pub(crate) fn inspect(&self, authored: &Authored, file: Option<&MediaRef>) -> Option<Hit> {
        self.find(&Signature::build(&self.key, authored, file, None)?)
    }

    pub(crate) async fn inspect_bytes(
        &self,
        authored: &Authored,
        file: &MediaRef,
        bytes: Vec<u8>,
    ) -> (Option<Hit>, Vec<u8>) {
        let (matcher, authored, file) = (self.clone(), authored.clone(), file.clone());
        tokio::task::spawn_blocking(move || {
            let hit = Signature::build(&matcher.key, &authored, Some(&file), Some(&bytes))
                .and_then(|signature| matcher.find(&signature));
            (hit, bytes)
        })
        .await
        .unwrap_or_default()
    }

    fn find(&self, post: &Signature) -> Option<Hit> {
        self.samples
            .iter()
            .filter_map(|s| {
                let quality = s.signature.compare(post)?;
                Some(Hit {
                    id: s.id,
                    mode: s.mode,
                    quality,
                    score: s.score,
                })
            })
            .max_by_key(|hit| {
                (
                    hit.can_ban_at(self.threshold),
                    hit.quality,
                    hit.mode == Mode::Blacklist,
                    hit.id,
                )
            })
    }
}

/// The caller holds the read guard across this final check and the Telegram ban.
pub(crate) async fn still_active(db: &Db, settings: &Settings, chat: i64, id: i64) -> bool {
    let Some(scope) = Scope::source(settings, chat) else {
        return false;
    };
    db.teaching_active(&scope, id).await.unwrap_or(false)
}

fn bio_scope(settings: &Settings, chat: i64) -> Option<Scope> {
    (settings.account_scan
        && matches!(
            settings.moderation_mode_for(chat),
            ModerationMode::Enforce | ModerationMode::Confirmed
        ))
    .then(|| Scope::source(settings, chat))
    .flatten()
}

pub(crate) async fn has_bio_rules(db: &Db, settings: &Settings, chat: i64) -> bool {
    let Some(scope) = bio_scope(settings, chat) else {
        return false;
    };
    db.teaching_samples(&scope).await.is_ok_and(|samples| {
        samples
            .iter()
            .any(|s| s.mode == Mode::Blacklist && s.signature.destination.is_some())
    })
}

pub(crate) async fn blacklisted_bio(
    db: &Db,
    settings: &Settings,
    chat: i64,
    bio: &str,
    registry: &RegistrySnapshot,
    now: i64,
) -> Option<i64> {
    let scope = bio_scope(settings, chat)?;
    let samples = db.teaching_samples(&scope).await.ok()?;
    if !samples
        .iter()
        .any(|s| s.mode == Mode::Blacklist && s.signature.destination.is_some())
    {
        return None;
    }
    let key = db.teaching_key(&scope, now).await.ok()?;
    for link in destinations(&Authored {
        text: bio.to_owned(),
        ..Default::default()
    }) {
        let target = hashed(&key, b"manual-destination-v1", &link);
        if let Some(sample) = samples
            .iter()
            .find(|s| s.mode == Mode::Blacklist && s.signature.destination.as_ref() == Some(&target))
        {
            let endpoint = spam::prepare(&Authored {
                text: link,
                ..Default::default()
            });
            if !endpoint.destinations.iter().any(|d| registry.exempts(d)) {
                return Some(sample.id);
            }
        }
    }
    None
}
