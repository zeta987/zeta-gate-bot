//! Explicit examples selected by the owner of one private review group.
//! Matching uses keyed evidence. Accepted source text lives separately from the matcher.

mod media;
mod text;

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{ModerationMode, Settings};
use crate::db::{Db, DbError};
use crate::learner_features::hashed;
use crate::model::Authored;
use crate::spam::{self, RegistrySnapshot};
use crate::tg::media::MediaRef;

pub(crate) use text::{decision_destinations, destinations};

pub(crate) const MATCH_FLOOR: f32 = 0.60;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) template: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    plain_bio_review: bool,
    destination: Option<String>,
    links: Vec<String>,
    grams: Vec<u64>,
    attachment: Option<String>,
    content: Option<String>,
    chunks: Vec<u64>,
}

/// Only selected, admitted content. Never put originals into signatures, logs or matcher caches.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Original {
    pub kind: String,
    pub body: String,
    pub urls: Vec<String>,
}

impl Original {
    pub(crate) fn new(authored: &Authored, format: Format, is_bio: bool) -> Option<Self> {
        let mut urls = decision_destinations(authored);
        for url in &authored.button_urls {
            if !url.is_empty() && !urls.contains(url) {
                urls.push(url.clone());
            }
        }
        if authored.text.trim().is_empty() && urls.is_empty() {
            return None;
        }
        let kind = match format {
            Format::Destination => "destination",
            Format::Text if is_bio => "bio",
            Format::Text => "text",
            Format::Image | Format::Video | Format::Audio => "caption",
        };
        Some(Self {
            kind: kind.to_owned(),
            body: authored.text.clone(),
            urls,
        })
    }
}

pub(crate) struct Submission {
    pub signature: Signature,
    pub original: Option<Original>,
}

impl Submission {
    pub(crate) fn new(signature: Signature, authored: &Authored, is_bio: bool) -> Self {
        let original = Original::new(authored, signature.format, is_bio);
        Self { signature, original }
    }
}

impl From<Signature> for Submission {
    fn from(signature: Signature) -> Self {
        Self {
            signature,
            original: None,
        }
    }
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
            template: text.template.filter(|_| format == Format::Text),
            plain_bio_review: false,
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

    pub(crate) fn has_links(&self) -> bool {
        !self.links.is_empty()
    }

    /// An old sample can prove an exact match or contain a complete shared destination.
    /// This is for search only. A hit never changes the rules for moderation.
    pub(crate) fn matches_query(&self, query: &Signature) -> bool {
        self.same_material(query) || query.destination.as_ref().is_some_and(|link| self.links.contains(link))
    }

    /// Only the owner's explicit /teachall submission can opt the selected text in.
    /// Unlinked text has an inactive template only if its presentation is trusted.
    pub(crate) fn enable_plain_bio_review(&mut self, authored: &Authored) {
        self.plain_bio_review = self.format == Format::Text
            && !self.has_links()
            && self.template.is_some()
            && text::plain_bio_offer(authored);
    }

    pub(crate) fn plain_bio_review(&self) -> bool {
        self.plain_bio_review && self.format == Format::Text && !self.has_links()
    }

    pub(crate) fn has_active_template(&self) -> bool {
        self.format == Format::Text
            && self.template.as_deref().is_some_and(|digest| {
                digest.len() == 32 && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
    }

    pub(crate) fn same_template(&self, other: &Self) -> bool {
        self.has_active_template() && other.format == Format::Text && self.template == other.template
    }

    pub(crate) fn rotated_copy(&self, other: &Self) -> bool {
        self.same_template(other) && !self.links.is_empty() && !other.links.is_empty() && self.links != other.links
    }

    pub(crate) fn contains_destination(&self, destination: &Self) -> bool {
        self.format == Format::Text
            && destination.format == Format::Destination
            && destination
                .destination
                .as_ref()
                .is_some_and(|link| self.links.as_slice() == std::slice::from_ref(link))
    }

    /// For display only. A shared destination alone is not a copy of the same post.
    pub(crate) fn variant_of(&self, other: &Self) -> bool {
        self.format != Format::Destination
            && self.format == other.format
            && !self.same_material(other)
            && (self.same_template(other) || self.links == other.links && self.overlaps(other, 9))
    }

    /// A reused pitch or attachment must not authorize a change of contact.
    pub(crate) fn conflicting_route(&self, other: &Self) -> bool {
        self.format == other.format
            && self.format != Format::Destination
            && self.links != other.links
            && (self.same_template(other)
                || self.overlaps(other, 9)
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
    #[cfg(test)]
    pub created_at: i64,
    pub command_id: i64,
    pub rapid_edit: bool,
    pub copy_source: bool,
}

impl Sample {
    fn owner_copy(&self) -> bool {
        self.command_id > 0
            && self.signature.format == Format::Text
            && (self.signature.template.is_none() || self.signature.has_active_template())
            && (self.mode == Mode::Blacklist || strong_at(crate::moderation::BAN_FLOOR, self.score))
    }

    fn bio_copy_source(&self) -> bool {
        match self.mode {
            Mode::Blacklist => {
                self.command_id > 0
                    && self.signature.format == Format::Text
                    && (self.signature.has_links() || self.signature.plain_bio_review())
            }
            Mode::Teach => self.signature.has_links() && self.owner_copy(),
        }
    }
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
    pub template_only: bool,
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
                // A template alone may add a review, but must leave independent
                // moderation available. Preserve the priority of existing matches.
                let (quality, template_only) = match s.signature.compare(post) {
                    Some(quality) => (quality, false),
                    None if s.owner_copy() && s.signature.same_template(post) => (Quality::Similar, true),
                    None => return None,
                };
                let weak_kick =
                    s.command_id == 0 && s.mode == Mode::Teach && !strong_at(crate::moderation::BAN_FLOOR, s.score);
                // A short offer may lack enough grams to corroborate a different
                // example. Only an owner-backed copy gets the lower repeat floor.
                let repeat_floor = if s.copy_source { MATCH_FLOOR } else { INDEPENDENT_FLOOR };
                let exact_offer = quality == Quality::Exact
                    && post.format == Format::Text
                    && !post.links.is_empty()
                    && s.signature.links == post.links
                    && s.score
                        .is_some_and(|p| (repeat_floor..crate::moderation::BAN_FLOOR).contains(&p));
                if weak_kick && !exact_offer && !s.signature.corroborates(post) {
                    return None;
                }
                weak_match |= weak_kick;
                Some(Hit {
                    id: s.id,
                    mode: s.mode,
                    quality,
                    score: s.score,
                    supplemental: weak_kick || template_only,
                    template_only,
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
            .any(|s| s.mode == Mode::Blacklist && s.signature.destination.is_some() || s.bio_copy_source())
    })
}

fn owner_matches(samples: &[Sample], candidate: &Signature) -> (Option<i64>, Option<i64>) {
    if !candidate.has_active_template() || candidate.links.is_empty() {
        return (None, None);
    }
    let matches = samples
        .iter()
        .filter(|s| s.owner_copy() && (s.signature.same_material(candidate) || s.signature.same_template(candidate)));
    let owner = matches
        .clone()
        .max_by_key(|s| (s.mode == Mode::Blacklist, s.signature.same_material(candidate), s.id))
        .map(|s| s.id);
    // A known route does not cancel a different trusted route. The writer
    // separately protects existing manual rows from replacement.
    let rotated = matches
        .filter(|s| s.signature.rotated_copy(candidate))
        .max_by_key(|s| (s.mode == Mode::Blacklist, s.id))
        .map(|s| s.id);
    (owner, rotated)
}

/// Both IDs must reflect the same owner decisions, including concurrent removals.
pub(crate) async fn owner_copy_context(
    db: &Db,
    scope: &Scope,
    candidate: &Signature,
) -> Result<(Option<i64>, Option<i64>), DbError> {
    let samples = db.teaching_samples(scope).await?;
    Ok(owner_matches(&samples, candidate))
}

pub(crate) async fn rotated_owner(db: &Db, scope: &Scope, candidate: &Signature) -> Option<i64> {
    owner_copy_context(db, scope, candidate).await.ok()?.1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BioCopyKind {
    Exact,
    Rotated,
    Review,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BioCopy {
    pub id: i64,
    pub kind: BioCopyKind,
}

/// A full-text match never makes its embedded destinations separate blacklist entries.
pub(crate) async fn bio_copy_match(
    db: &Db,
    settings: &Settings,
    chat: i64,
    bio: &str,
    registry: &RegistrySnapshot,
    now: i64,
) -> Option<BioCopy> {
    let scope = bio_scope(settings, chat)?;
    let samples = db.teaching_samples(&scope).await.ok()?;
    let authored = Authored {
        text: bio.to_owned(),
        ..Default::default()
    };
    let prepared = spam::prepare(&authored);
    let linked = !prepared.destinations.is_empty();
    if !samples
        .iter()
        .any(|s| s.bio_copy_source() && s.signature.has_links() == linked)
        || prepared.destinations.iter().any(|d| {
            registry.exempts(d) || spam::url_host_key(d).is_some_and(|host| registry.allowlist.contains(&host))
        })
    {
        return None;
    }
    let key = db.teaching_key(&scope, now).await.ok()?;
    let candidate = Signature::build(&key, &authored, None, None)?;
    let mut blocked = samples
        .iter()
        .filter(|s| s.mode == Mode::Blacklist && s.bio_copy_source() && s.signature.has_links() == linked);
    // Plain offers never enter the exact-ban, rotation or template paths.
    if !linked {
        return blocked
            .find(|s| !candidate.has_links() && s.signature.same_material(&candidate))
            .map(|s| BioCopy {
                id: s.id,
                kind: BioCopyKind::Review,
            });
    }
    if let Some(sample) = blocked
        .clone()
        .find(|s| s.signature.same_material(&candidate) && s.signature.links == candidate.links)
    {
        return Some(BioCopy {
            id: sample.id,
            kind: BioCopyKind::Exact,
        });
    }
    // A formatting change on a known route is not a rotation from another blocked example.
    if let Some(sample) = blocked
        .filter(|s| s.signature.same_template(&candidate))
        .max_by_key(|s| (s.signature.links == candidate.links, s.id))
    {
        return Some(BioCopy {
            id: sample.id,
            kind: if sample.signature.rotated_copy(&candidate) {
                BioCopyKind::Rotated
            } else {
                BioCopyKind::Review
            },
        });
    }
    owner_matches(&samples, &candidate).0.map(|id| BioCopy {
        id,
        kind: BioCopyKind::Review,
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
            assert_eq!(linked.variant_of(&other), route == "@example_other");
            assert_eq!(other.variant_of(&linked), route == "@example_other");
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
    fn inactive_fingerprints_are_not_template_matches_or_owner_anchors() {
        let a = text("大家好 @example_seller");
        let b = text("大家好 @example_other");
        assert!(a.template.as_deref().unwrap().starts_with("inactive-v1:"));
        assert_eq!(a.template, b.template);
        assert!(!a.has_active_template());
        assert!(!a.same_template(&b));
        assert!(!a.variant_of(&b));
        assert!(!a.corroborates(&b));
        assert!(!a.conflicting_route(&b));
        let row = Sample {
            id: 1,
            command_id: 1,
            created_at: 1,
            score: None,
            mode: Mode::Blacklist,
            signature: a,
            rapid_edit: false,
            copy_source: false,
        };
        assert!(!row.owner_copy());
        let matcher = Matcher {
            samples: Arc::new(vec![row]),
            key: vec![],
            threshold: 0.8,
        };
        assert!(matcher.find(&b).is_none());
    }

    #[test]
    fn templates_do_not_change_legacy_identity_or_authorize_a_changed_destination() {
        let source = text("招募兼職每天三百元 https://example.com/one");
        let other = text("招募兼職每天三百元 https://example.org/two");
        assert!(source.same_template(&other));
        assert!(source.variant_of(&other));
        assert!(!source.corroborates(&other));
        assert!(source.conflicting_route(&other));
        assert!(!source.same_material(&other));
        let mut old = serde_json::to_value(&source).unwrap();
        let digest = old.as_object_mut().unwrap().remove("template").unwrap();
        assert_eq!(digest.as_str(), source.template.as_deref());
        let legacy: Signature = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(legacy.identity(), source.identity());
        assert!(legacy.same_material(&source));
        assert!(!legacy.same_template(&other));
        assert_eq!(serde_json::to_value(legacy).unwrap(), old);
        let source = Sample {
            id: 7,
            mode: Mode::Blacklist,
            signature: source,
            score: None,
            created_at: 42,
            command_id: 10,
            rapid_edit: false,
            copy_source: false,
        };
        let matcher = |row| Matcher {
            samples: Arc::new(vec![row]),
            key: vec![],
            threshold: 0.8,
        };
        let hit = matcher(source.clone()).find(&other).unwrap();
        assert_eq!(hit.quality, Quality::Similar);
        assert!(hit.supplemental && hit.template_only);
        assert!(!hit.can_ban_at(0.8));
        assert!(
            matcher(Sample {
                command_id: 0,
                ..source.clone()
            })
            .find(&other)
            .is_none()
        );
        for (score, expected) in [(None, false), (Some(0.97), false), (Some(0.98), true)] {
            let result = matcher(Sample {
                mode: Mode::Teach,
                score,
                ..source.clone()
            })
            .find(&other);
            assert_eq!(result.is_some(), expected);
            assert!(result.is_none_or(|hit| hit.supplemental && hit.template_only));
            assert!(!result.is_some_and(|hit| hit.can_ban_at(0.8)));
        }
    }

    #[test]
    fn template_only_review_defers_to_exact_and_does_not_demote_ordinary_similarity() {
        let row = |id, signature| Sample {
            id,
            signature,
            mode: Mode::Blacklist,
            score: None,
            created_at: 42,
            command_id: 7,
            rapid_edit: false,
            copy_source: false,
        };
        let matcher = |samples| Matcher {
            samples: Arc::new(samples),
            key: vec![],
            threshold: 0.8,
        };
        let source = text("招募兼職每天三百元 https://example.com/one");
        let post = text("招募兼職每天三百元 https://example.org/two");
        assert_eq!(source.compare(&post), None);
        let selected = matcher(vec![row(2, source), row(1, post.clone())]).find(&post).unwrap();
        assert_eq!((selected.id, selected.quality), (1, Quality::Exact));
        assert!(!selected.supplemental && !selected.template_only && selected.can_ban_at(0.8));

        let body = "陽光星球提供雲端服務和會員帳號，各種方案歡迎聯繫客服詢問";
        let source = text(&format!("{body} @example_seller"));
        let post = text(&format!("{body} @example_other"));
        assert!(source.same_template(&post));
        assert_eq!(source.compare(&post), Some(Quality::Similar));
        let ordinary = matcher(vec![row(3, source)]).find(&post).unwrap();
        assert!(!ordinary.supplemental && !ordinary.template_only && !ordinary.can_ban_at(0.8));
    }

    fn bio_settings() -> Settings {
        Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222,-100333"),
            ("SHARED_CONFIRMATION_GROUPS", "-100111,-100222"),
            ("MODERATION_MODE", "confirmed"),
        ])
        .unwrap()
    }

    #[test]
    fn plain_bio_opt_in_requires_an_unquoted_full_offer_and_preserves_identity() {
        let offer = "招募兼職每天三百元";
        let mut signature = text(offer);
        let old = serde_json::to_value(&signature).unwrap();
        assert!(old.get("plain_bio_review").is_none());
        let legacy: Signature = serde_json::from_value(old.clone()).unwrap();
        assert!(!legacy.plain_bio_review());
        let authored = Authored {
            text: offer.into(),
            ..Default::default()
        };
        signature.enable_plain_bio_review(&authored);
        assert!(signature.plain_bio_review());
        assert_eq!(signature.identity(), legacy.identity());
        assert!(signature.same_material(&legacy));
        assert_eq!(signature.compare(&legacy), Some(Quality::Exact));
        assert!(!signature.has_active_template());
        let mut marked = serde_json::to_value(&signature).unwrap();
        assert_eq!(
            marked.as_object_mut().unwrap().remove("plain_bio_review"),
            Some(true.into())
        );
        assert_eq!(marked, old);

        for body in [
            "大家好謝謝大家支持",
            "明天去公園散步欣賞沿途的風景",
            "小心詐騙，招募兼職每天三百元",
            "「招募兼職每天三百元」",
            "招募兼職每天三百元 @example_seller",
            "招募兼職每天三百元 ftp://example.org",
        ] {
            let mut candidate = text(body);
            candidate.enable_plain_bio_review(&Authored {
                text: body.into(),
                ..Default::default()
            });
            assert!(!candidate.plain_bio_review(), "{body}");
        }
        for kind in ["text_link", "text_mention", "blockquote", "code", "spoiler"] {
            let mut post = authored.clone();
            post.entities.push(crate::model::TextEntity {
                kind: kind.into(),
                offset: 0,
                length: 2,
                url: None,
                user_id: None,
            });
            let mut candidate = Signature::build(b"test", &post, None, None).unwrap();
            candidate.enable_plain_bio_review(&post);
            assert!(!candidate.plain_bio_review(), "{kind}");
        }
    }

    #[tokio::test]
    async fn plain_bio_only_reviews_an_exact_match_while_the_manual_blacklist_is_active() {
        let db = Db::open(":memory:").await.unwrap();
        let mut settings = bio_settings();
        let scope = Scope::configured(&settings).unwrap();
        let key = db.teaching_key(&scope, 90).await.unwrap();
        let offer = "招募兼職每天三百元，彈性工作時間，自由接單，每週結算薪資";
        let authored = Authored {
            text: offer.into(),
            ..Default::default()
        };
        let mut signature = Signature::build(&key, &authored, None, None).unwrap();
        signature.enable_plain_bio_review(&authored);
        let [(blocked, _), _] = db
            .teaching_change()
            .await
            .save_teaching_pair(&scope, 1, 100, signature, Some(1.0))
            .await
            .unwrap()
            .unwrap();
        let registry = RegistrySnapshot::default();
        let chat = -100111;
        assert!(has_bio_rules(&db, &settings, chat).await);
        assert_eq!(
            bio_copy_match(&db, &settings, chat, offer, &registry, 101).await,
            Some(BioCopy {
                id: blocked,
                kind: BioCopyKind::Review
            })
        );
        for body in [
            format!("{offer}！"),
            offer.replace("三百", "五百"),
            format!("{offer} @example_seller"),
        ] {
            assert_eq!(bio_copy_match(&db, &settings, chat, &body, &registry, 101).await, None);
        }
        assert_eq!(
            bio_copy_match(&db, &settings, -100333, offer, &registry, 101).await,
            None
        );
        settings.account_scan = false;
        assert_eq!(bio_copy_match(&db, &settings, chat, offer, &registry, 101).await, None);
        settings.account_scan = true;
        settings.moderation_mode = ModerationMode::Shadow;
        assert_eq!(bio_copy_match(&db, &settings, chat, offer, &registry, 101).await, None);
        settings.moderation_mode = ModerationMode::Confirmed;
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Blacklist, blocked, 2)
                .await
                .unwrap()
        );
        assert!(!has_bio_rules(&db, &settings, chat).await);
        assert_eq!(bio_copy_match(&db, &settings, chat, offer, &registry, 101).await, None);
    }

    #[tokio::test]
    async fn bio_copy_matches_only_trusted_owner_text_in_the_active_pool() {
        let db = Db::open(":memory:").await.unwrap();
        let mut settings = bio_settings();
        let scope = Scope::configured(&settings).unwrap();
        let key = db.teaching_key(&scope, 90).await.unwrap();
        let original = "招募兼職每天三百元 @example_seller";
        let changed = "招募兼職每天三百元 @example_other";
        let chat = -100111;
        let registry = RegistrySnapshot::default();
        let save = async |body: &str, mode, command, score| {
            let signature = Signature::build(
                &key,
                &Authored {
                    text: body.into(),
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();
            db.teaching_change()
                .await
                .save_teaching(&scope, mode, command, 100, signature, score)
                .await
                .unwrap()
                .unwrap()
                .0
        };
        let weak = save(original, Mode::Teach, 1, Some(0.97)).await;
        assert!(!has_bio_rules(&db, &settings, chat).await);
        assert_eq!(
            bio_copy_match(&db, &settings, chat, original, &registry, 101).await,
            None
        );
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Teach, weak, 2)
                .await
                .unwrap()
        );
        let greeting = "大家好 https://example.org/info";
        let inactive = save(greeting, Mode::Blacklist, 3, None).await;
        assert!(has_bio_rules(&db, &settings, chat).await);
        assert_eq!(
            bio_copy_match(&db, &settings, chat, greeting, &registry, 101).await,
            Some(BioCopy {
                id: inactive,
                kind: BioCopyKind::Exact,
            })
        );
        let mut exempt = RegistrySnapshot::default();
        exempt.allowlist.insert("host:example.org".into());
        assert_eq!(bio_copy_match(&db, &settings, chat, greeting, &exempt, 101).await, None);
        for bio in ["大家好 https://example.com/info", "https://example.org/info"] {
            assert_eq!(bio_copy_match(&db, &settings, chat, bio, &registry, 101).await, None);
        }
        let blacklist = save(original, Mode::Blacklist, 4, None).await;
        let strong = save(original, Mode::Teach, 5, Some(0.98)).await;
        for (bio, kind) in [(original, BioCopyKind::Exact), (changed, BioCopyKind::Rotated)] {
            assert_eq!(
                bio_copy_match(&db, &settings, chat, bio, &registry, 101).await,
                Some(BioCopy { id: blacklist, kind })
            );
        }
        assert_eq!(
            bio_copy_match(&db, &settings, -100333, changed, &registry, 101).await,
            None
        );
        exempt.member_handles.insert("example_other".into());
        assert_eq!(bio_copy_match(&db, &settings, chat, changed, &exempt, 101).await, None);
        let second = save(changed, Mode::Blacklist, 6, None).await;
        let reformatted = "招募兼職每天三百元 @EXAMPLE_SELLER";
        for (bio, kind) in [(original, BioCopyKind::Exact), (reformatted, BioCopyKind::Review)] {
            assert_eq!(
                bio_copy_match(&db, &settings, chat, bio, &registry, 101).await,
                Some(BioCopy { id: blacklist, kind })
            );
        }
        for (id, command) in [(blacklist, 7), (second, 8)] {
            assert!(
                db.teaching_change()
                    .await
                    .remove_teaching(&scope, Mode::Blacklist, id, command)
                    .await
                    .unwrap()
            );
        }
        for bio in [original, changed] {
            assert_eq!(
                bio_copy_match(&db, &settings, chat, bio, &registry, 101).await,
                Some(BioCopy {
                    id: strong,
                    kind: BioCopyKind::Review,
                })
            );
        }
        settings.account_scan = false;
        assert_eq!(
            bio_copy_match(&db, &settings, chat, changed, &registry, 101).await,
            None
        );
        settings.account_scan = true;
        settings.moderation_mode = ModerationMode::Shadow;
        assert_eq!(
            bio_copy_match(&db, &settings, chat, changed, &registry, 101).await,
            None
        );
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
    fn rotation_requires_a_live_template_and_two_different_route_sets() {
        let source = text("招募兼職每天三百元 @example_seller");
        let other = text("招募兼職每天三百元 @example_other");
        assert!(source.rotated_copy(&other) && other.rotated_copy(&source));
        assert!(!source.rotated_copy(&source));
        assert!(!source.rotated_copy(&text("招募兼職每天三百元 @EXAMPLE_SELLER")));
        assert!(!source.rotated_copy(&text("招募兼職每天三百元 https://example.org")));
        assert!(!source.rotated_copy(&text("招募兼職每天五百元 @example_other")));
        assert!(!text("大家好 @example_seller").rotated_copy(&text("大家好 @example_other")));
        let mut missing = other.clone();
        missing.links.clear();
        assert!(!source.rotated_copy(&missing));
        assert!(!missing.rotated_copy(&source));
        let first = text("招募兼職每天三百元 @example_seller @example_other");
        let reordered = text("招募兼職每天三百元 @example_other @example_seller");
        assert!(first.same_template(&reordered));
        assert!(!first.rotated_copy(&reordered));
    }

    #[tokio::test]
    async fn owner_context_preserves_rotation_even_when_the_candidate_is_already_known() {
        let db = Db::open(":memory:").await.unwrap();
        let scope = Scope {
            admin: -100999,
            chats: vec![-100222, -100111],
        };
        let pitch = |route: &str| text(&format!("招募兼職每天三百元 @{route}"));
        let candidate = pitch("example_other");
        let save = async |command, mode, sample, score| {
            db.teaching_change()
                .await
                .save_teaching(&scope, mode, command, 90, sample, score)
                .await
                .unwrap()
                .unwrap()
                .0
        };
        let job = db.begin_kick_teaching(&scope, -100111, 42, 100).await.unwrap().unwrap();
        assert!(
            db.save_kick_teaching(&scope, job, pitch("example_auto"), 1.0, 101, None)
                .await
                .unwrap()
        );
        save(1, Mode::Teach, pitch("example_weak"), Some(0.97)).await;
        assert_eq!(rotated_owner(&db, &scope, &candidate).await, None);
        let blocked = save(2, Mode::Blacklist, pitch("example_seller"), None).await;
        let original = pitch("example_seller");
        assert_eq!(
            owner_copy_context(&db, &scope, &original).await.unwrap(),
            (Some(blocked), None)
        );
        let strong = save(3, Mode::Teach, pitch("example_owner"), Some(0.98)).await;
        assert_eq!(
            owner_copy_context(&db, &scope, &original).await.unwrap(),
            (Some(blocked), Some(strong))
        );
        assert_eq!(rotated_owner(&db, &scope, &candidate).await, Some(blocked));
        let peer = Scope {
            admin: -100888,
            ..scope.clone()
        };
        assert_eq!(rotated_owner(&db, &peer, &candidate).await, None);
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Blacklist, blocked, 4)
                .await
                .unwrap()
        );
        assert_eq!(rotated_owner(&db, &scope, &candidate).await, Some(strong));
        save(5, Mode::Teach, pitch("EXAMPLE_OTHER"), None).await;
        assert_eq!(rotated_owner(&db, &scope, &candidate).await, Some(strong));
        let weak = pitch("example_weak");
        assert_eq!(
            owner_copy_context(&db, &scope, &weak).await.unwrap(),
            (Some(strong), Some(strong))
        );
        assert!(
            db.teaching_change()
                .await
                .remove_teaching(&scope, Mode::Teach, strong, 6)
                .await
                .unwrap()
        );
        assert_eq!(owner_copy_context(&db, &scope, &weak).await.unwrap(), (None, None));
    }

    #[test]
    fn exact_repeats_of_short_rotated_offers_only_add_supplemental_review() {
        let original = text("招募兼職每天三百元 https://example.org/apply");
        assert!(!original.corroborates(&original));
        for (copy_source, score, expected) in [
            (true, 0.599, false),
            (true, 0.60, true),
            (true, 0.849, true),
            (false, 0.849, false),
        ] {
            let sample = Sample {
                id: 11,
                mode: Mode::Teach,
                signature: original.clone(),
                score: Some(score),
                created_at: 100,
                command_id: 0,
                rapid_edit: false,
                copy_source,
            };
            assert!(!sample.owner_copy());
            let matcher = Matcher {
                samples: Arc::new(vec![sample]),
                key: vec![],
                threshold: 0.8,
            };
            let hit = matcher.find(&original);
            assert_eq!(hit.is_some(), expected);
            if let Some(hit) = hit {
                assert_eq!(hit.quality, Quality::Exact);
                assert!(hit.supplemental && !hit.template_only && !hit.can_ban_at(0.8));
            }
            assert!(
                matcher
                    .find(&text("招募兼職每天三百元 https://example.com/apply"))
                    .is_none()
            );
            assert!(matcher.find(&text("https://example.org/apply")).is_none());
        }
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
                    copy_source: false,
                }]),
                key: vec![],
                threshold: 0.8,
            };
            let hit = matcher.find(&original);
            assert_eq!(hit.is_some(), score == 0.85);
            if let Some(hit) = hit {
                assert!(hit.supplemental && !hit.template_only && !hit.can_ban_at(0.8));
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
            copy_source: false,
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
