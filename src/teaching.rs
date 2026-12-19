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

pub(crate) const INDEPENDENT_FLOOR: f32 = 0.85;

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

    fn identity_parts(&self) -> (Format, &str, Option<&str>) {
        (
            self.format,
            &self.exact,
            self.content.as_deref().or(self.attachment.as_deref()),
        )
    }

    pub(crate) fn identity(&self) -> String {
        hex::encode(Sha256::digest(
            serde_json::to_vec(&self.identity_parts()).expect("typed sample key"),
        ))
    }

    pub(crate) fn same_material(&self, other: &Self) -> bool {
        self.identity_parts() == other.identity_parts()
    }

    /// For display only. A shared destination alone is not a copy of the same post.
    pub(crate) fn variant_of(&self, other: &Self) -> bool {
        self.format != Format::Destination
            && self.format == other.format
            && !self.same_material(other)
            && self.links == other.links
            && self.overlaps(other, 9)
    }

    /// A reused pitch or attachment must not authorize a change of contact.
    pub(crate) fn conflicting_route(&self, other: &Self) -> bool {
        self.format == other.format
            && self.format != Format::Destination
            && self.links != other.links
            && (self.overlaps(other, 9)
                || self.content.is_some() && self.content == other.content
                || self.attachment.is_some() && self.attachment == other.attachment)
    }

    /// A weaker assessment requires the same complete set of routes as a trusted example.
    /// The caller also checks provenance and local commercial intent before admitting a sample.
    pub(crate) fn corroborates(&self, other: &Self) -> bool {
        if self.format != other.format || self.links != other.links {
            return false;
        }
        match self.format {
            Format::Destination => false,
            Format::Text => {
                if self.links.is_empty() && self.exact != other.exact {
                    return false;
                }
                self.overlaps(other, 9)
            }
            Format::Image | Format::Video | Format::Audio => {
                self.exact == other.exact && self.content.is_some() && self.content == other.content
            }
        }
    }

    fn overlaps(&self, other: &Self, tenths: usize) -> bool {
        self.grams.len() >= 15
            && other.grams.len() >= 15
            && self
                .grams
                .iter()
                .filter(|g| other.grams.binary_search(g).is_ok())
                .count()
                * 10
                >= self.grams.len().max(other.grams.len()) * tenths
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
        (reused_media || self.overlaps(post, 8)).then_some(Quality::Similar)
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

#[derive(Debug, Clone)]
pub(crate) struct Sample {
    pub id: i64,
    pub mode: Mode,
    pub signature: Signature,
    pub score: Option<f32>,
    pub created_at: i64,
    pub command_id: i64,
    pub rapid_edit: bool,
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
    pub supplemental: bool,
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
        let mut weak_match = false;
        let mut best = self
            .samples
            .iter()
            .filter_map(|s| {
                let quality = s.signature.compare(post)?;
                let weak_kick =
                    s.command_id == 0 && s.mode == Mode::Teach && !strong_at(crate::moderation::BAN_FLOOR, s.score);
                // A short independent offer can recur verbatim without enough grams to
                // corroborate a different example. Never relax media or route matching.
                let exact_offer = quality == Quality::Exact
                    && post.format == Format::Text
                    && !post.links.is_empty()
                    && s.signature.links == post.links
                    && s.score
                        .is_some_and(|p| (INDEPENDENT_FLOOR..crate::moderation::BAN_FLOOR).contains(&p));
                if weak_kick && !exact_offer && !s.signature.corroborates(post) {
                    return None;
                }
                weak_match |= weak_kick;
                Some(Hit {
                    id: s.id,
                    mode: s.mode,
                    quality,
                    score: s.score,
                    supplemental: weak_kick,
                })
            })
            .max_by_key(|hit| {
                (
                    !hit.supplemental,
                    hit.can_ban_at(self.threshold),
                    hit.quality,
                    hit.mode == Mode::Blacklist,
                    hit.id,
                )
            })?;
        // A corroborating owner sample will commonly match as Similar too. Keep its ID for
        // review, but do not let that indirect match suppress independent moderation.
        if weak_match && best.quality != Quality::Exact && !best.can_ban_at(self.threshold) {
            best.supplemental = true;
        }
        Some(best)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn text(body: &str) -> Signature {
        Signature::build(
            b"test",
            &Authored {
                text: body.into(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap()
    }

    #[test]
    fn ordinary_similarity_starts_at_eighty_percent_and_direct_variants_at_ninety() {
        let mut original = text("Example offer @example_seller");
        let mut other = text("Example promotion @example_seller");
        original.grams = (0..20).collect();
        assert!(!original.variant_of(&original));
        for (overlap, similar, trusted) in [
            (15, false, false),
            (16, true, false),
            (17, true, false),
            (18, true, true),
        ] {
            other.grams = (0..overlap).collect();
            assert_eq!(
                original.compare(&other) == Some(Quality::Similar),
                similar,
                "overlap {overlap}"
            );
            assert_eq!(original.variant_of(&other), trusted, "overlap {overlap}");
            assert_eq!(other.variant_of(&original), trusted, "reverse overlap {overlap}");
            assert_eq!(original.corroborates(&other), trusted, "overlap {overlap}");
            assert_eq!(other.corroborates(&original), trusted, "reverse overlap {overlap}");
            assert!(!original.conflicting_route(&other));
            let mut redirected = other.clone();
            redirected.links.clear();
            assert_eq!(original.conflicting_route(&redirected), trusted);
            assert_eq!(redirected.conflicting_route(&original), trusted);
        }
        original.grams = (0..15).collect();
        other.grams = (0..14).collect();
        assert!(!original.corroborates(&other));
        assert!(!original.variant_of(&other));
        other.grams.push(14);
        assert!(original.corroborates(&other));
        assert!(original.variant_of(&other));
        other.format = Format::Video;
        assert!(!original.corroborates(&other));
        assert!(!original.variant_of(&other));
    }

    #[test]
    fn corroboration_binds_every_route_and_requires_exact_unlinked_copy() {
        let body = "陽光星球提供雲端服務和會員帳號，各種方案歡迎聯繫客服詢問";
        let unlinked = text(body);
        assert!(unlinked.corroborates(&unlinked));
        assert!(unlinked.variant_of(&text(&format!("{body}！"))));
        assert!(!unlinked.corroborates(&text(&format!("{body}！"))));
        let linked = text(&format!("{body} @example_seller"));
        assert!(linked.corroborates(&text(&format!("{body}！ @example_seller"))));
        for route in ["@example_other", "@example_seller https://example.org", ""] {
            let other = text(&format!("{body} {route}"));
            assert!(!linked.variant_of(&other));
            assert!(!other.variant_of(&linked));
            assert!(!linked.corroborates(&other));
            assert!(linked.conflicting_route(&other));
        }
        for short in ["@example_seller", "優惠 @example_seller", "https://example.org"] {
            let short = text(short);
            assert!(!short.corroborates(&short));
            assert!(!linked.variant_of(&short));
            assert!(!short.variant_of(&linked));
            assert!(!linked.conflicting_route(&short));
        }
    }

    #[test]
    fn media_requires_content_and_caption_even_when_the_file_identifier_matches() {
        let file = MediaRef::from_message(&serde_json::json!({
            "photo":[{"file_id":"photo", "file_unique_id":"example"}]
        }))
        .unwrap();
        let build = |caption: &str, bytes: Option<&[u8]>| {
            Signature::build(
                b"test",
                &Authored {
                    text: caption.into(),
                    ..Default::default()
                },
                Some(&file),
                bytes,
            )
            .unwrap()
        };
        let original = build("Offer @example_seller", Some(b"first"));
        assert!(original.corroborates(&original));
        let other = build("Offer @example_other", Some(b"first"));
        assert!(!original.variant_of(&other));
        assert!(!original.corroborates(&other));
        assert!(original.conflicting_route(&other));
        assert!(original.conflicting_route(&build("Offer @example_other", None)));
        assert!(!original.conflicting_route(&build("New offer @example_seller", Some(b"first"))));
        let mut reuploaded = other;
        reuploaded.attachment = None;
        assert!(original.conflicting_route(&reuploaded));
        reuploaded.content = None;
        assert!(!original.conflicting_route(&reuploaded));
        assert!(!original.corroborates(&build("New offer @example_seller", Some(b"first"))));
        assert!(!original.corroborates(&build("Offer @example_seller", Some(b"second"))));
        assert!(!original.corroborates(&build("Offer @example_seller", None)));
    }

    #[test]
    fn a_short_independent_offer_can_only_add_review_on_an_exact_repeat() {
        let original = text("出售 API key，請私訊 @example_seller");
        assert!(!original.corroborates(&original));
        for score in [0.849, 0.85] {
            let matcher = Matcher {
                samples: Arc::new(vec![Sample {
                    id: 1,
                    mode: Mode::Teach,
                    signature: original.clone(),
                    score: Some(score),
                    created_at: 1,
                    command_id: 0,
                    rapid_edit: false,
                }]),
                key: vec![],
                threshold: 0.8,
            };
            let hit = matcher.find(&original);
            assert_eq!(hit.is_some(), score == 0.85);
            if let Some(hit) = hit {
                assert!(hit.supplemental && !hit.can_ban_at(0.8));
            }
            assert!(matcher.find(&text("出售 API key，請私訊 @example_other")).is_none());
            assert!(matcher.find(&text("出售會員，請私訊 @example_seller")).is_none());
            assert!(matcher.find(&text("@example_seller")).is_none());
        }
    }

    #[test]
    fn weak_samples_defer_indirect_reviews_but_respect_exact_owner_and_enforceable_hits() {
        let body = "陽光星球提供雲端服務和會員帳號，各種方案歡迎聯繫客服詢問";
        let post = text(&format!("{body} @example_seller"));
        let automatic = Sample {
            id: 2,
            mode: Mode::Teach,
            signature: post.clone(),
            score: Some(0.979),
            created_at: 1,
            command_id: 0,
            rapid_edit: false,
        };
        let matcher = |samples| Matcher {
            samples: Arc::new(samples),
            key: vec![],
            threshold: 0.8,
        };
        let weak = matcher(vec![automatic.clone()]);
        assert!(weak.find(&post).unwrap().supplemental);
        assert!(weak.find(&text(&format!("{body} @example_other"))).is_none());
        let owner = Sample {
            id: 1,
            signature: text(&format!("{body} @example_other")),
            command_id: 9,
            score: Some(0.3),
            ..automatic.clone()
        };
        assert!(!matcher(vec![owner.clone()]).find(&post).unwrap().supplemental);
        let mixed = matcher(vec![automatic.clone(), owner.clone()]);
        let selected = mixed.find(&post).unwrap();
        assert_eq!(selected.id, 1);
        assert!(selected.supplemental);
        let exact_owner = Sample {
            signature: post.clone(),
            ..owner.clone()
        };
        let exact = matcher(vec![automatic.clone(), exact_owner]).find(&post).unwrap();
        assert_eq!(exact.id, 1);
        assert!(!exact.supplemental && !exact.can_ban_at(0.8));
        let blocked = Sample {
            mode: Mode::Blacklist,
            signature: text("@example_seller"),
            ..owner
        };
        let hit = matcher(vec![automatic.clone(), blocked]).find(&post).unwrap();
        assert!(hit.can_ban_at(0.8) && !hit.supplemental);
        let strong = matcher(vec![Sample {
            score: Some(0.98),
            ..automatic
        }]);
        let hit = strong.find(&post).unwrap();
        assert!(!hit.supplemental && hit.can_ban_at(0.8));
    }
}
