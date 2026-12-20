//! Spam content engine: pure functions, no Telegram or database access.
//!
//! The moderation layer calls [`prepare`] on a message, loads a [`RegistrySnapshot`]
//! for the destinations and grams it found, then calls [`analyze`].
//! Types in this file are the interface to the moderation layer.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::model::Authored;

pub(crate) use destinations::{contact_link, contact_text, is_button_destination};
pub(crate) use lexicon::seller_context;
pub(crate) use scoring::{body_edit_text_allowed, excluded_offer, explicit_offer};

pub(crate) const MIN_BODY_GRAMS: usize = 30;

mod casefold;
mod destinations;
mod fingerprint;
pub mod learned;
mod lexicon;
pub(crate) mod normalization;
pub mod probe_question;
pub(crate) mod profile_offer;
pub(crate) mod profile_pointer;
mod public_suffix;
mod quotes;
mod scoring;
mod t2s;

#[cfg(test)]
mod review_tests;

/// Where a message points readers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DestKind {
    /// Public Telegram username from a mention, link or forward origin, lowercased without `@`.
    Handle,
    /// Telegram invite, encoded as `t.me/+HASH` with the original hash case.
    Tme,
    /// Fully lowercased URL key, including the host, path and any retained query.
    /// Shared platforms retain selected identity parameters. Custom schemes remain explicit
    /// and fragments are excluded.
    Url,
    /// Registrable domain in a contact message, with the `host:` prefix.
    Host,
    /// Telegram user ID taken from the shared contact object.
    Contact,
}

/// One destination found in or attached to the authored message.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Destination {
    pub kind: DestKind,
    /// Canonical value used as the registry key (see [`DestKind`]).
    pub value: String,
    /// A public Telegram username ending in `bot`.
    pub is_bot: bool,
    /// Wrapped by arrows or emoji pointers on both sides.
    pub framed: bool,
}

/// Normalised views and extracted features of one message revision.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Prepared {
    /// Authored text as sent (for cards and logs).
    pub original: String,
    /// Source of fallback text, when present.
    pub carrier: Option<String>,
    /// NFKC, invisible characters removed, case-folded, confusables and T→S folded.
    pub norm: String,
    /// `norm` keeping only letters, digits, `@` and `_`.
    pub dense: String,
    pub destinations: Vec<Destination>,
    /// Sorted, de-duplicated xxh3 hashes of character 3-grams of `dense` (handle-only lines removed).
    pub grams: Vec<u64>,
    /// Length of `dense` in characters.
    pub dense_len: usize,
}

impl Prepared {
    pub(crate) fn allows_fingerprints(&self) -> bool {
        !matches!(self.carrier.as_deref(), Some("contact" | "poll" | "venue"))
    }
}

/// A stored fingerprint returned by the registry for the grams of a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredFp {
    pub id: i64,
    pub confirmed: bool,
    /// Sorted, de-duplicated gram hashes of the stored variant.
    pub grams: Vec<u64>,
    /// Dense characters that produced these grams, excluding handle-only lines.
    pub dense_len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RegistryAsset {
    Destination,
    Fingerprint,
    BodyFingerprint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SharedHit {
    pub source_chat_id: i64,
    pub kind: RegistryAsset,
    pub ref_id: i64,
}

#[derive(Default)]
pub(crate) struct ConfirmationMatches {
    pub(crate) shared: Vec<SharedHit>,
    pub(crate) local_confirmed: bool,
}

/// Source rows for shared candidates, keyed by destination value or fingerprint ID.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SharedConfirmations {
    pub(crate) destinations: HashMap<String, Vec<SharedHit>>,
    pub(crate) fingerprints: HashMap<i64, SharedHit>,
    pub(crate) body: Option<SharedHit>,
}

/// Registry facts relevant to one message, loaded by the moderation layer.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RegistrySnapshot {
    /// Destination values or [`url_host_key`] aliases confirmed as spam by an admin.
    pub confirmed_destinations: HashSet<String>,
    /// Destination values or [`url_host_key`] aliases with provisional labels.
    pub provisional_destinations: HashSet<String>,
    /// For each destination value in the message: distinct non-tenured accounts that promoted
    /// it with lexicon >= 4 in the last 24 h (including this sender).
    pub campaign_accounts: HashMap<String, u32>,
    /// Candidate fingerprints sharing grams with the message.
    pub fingerprints: Vec<StoredFp>,
    /// Confirmed body candidates eligible for the edit-only rule.
    pub confirmed_body_fingerprints: Vec<StoredFp>,
    /// Handles of known group members (never treated as promoted destinations).
    pub member_handles: HashSet<String>,
    /// Telegram user destinations of known group members.
    pub member_contacts: HashSet<String>,
    /// Values that must never count as destinations (e.g. `botfather`).
    pub allowlist: HashSet<String>,
    pub shared: SharedConfirmations,
}

impl RegistrySnapshot {
    pub(crate) fn exempts(&self, destination: &Destination) -> bool {
        let value = &destination.value;
        self.allowlist.contains(value)
            || if destination.kind == DestKind::Contact {
                self.member_contacts.contains(value)
            } else {
                self.member_handles.contains(value)
            }
    }
}

pub(crate) fn contact_key(user_id: i64) -> String {
    format!("contact:{user_id}")
}

pub(crate) fn contact_destination(user_id: i64) -> Destination {
    Destination {
        kind: DestKind::Contact,
        value: contact_key(user_id),
        is_bot: false,
        framed: false,
    }
}

/// How long the bot has known the sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tenure {
    /// Observed join < 24 h ago, or fewer than 3 clean substantive messages.
    New,
    /// Observed join < 7 days ago.
    Recent,
    /// Observed join 7 to 30 days ago.
    Established,
    /// Observed join >= 30 days ago, or marked approved by an admin.
    Veteran,
    /// Joined before the bot was watching.
    Unknown,
}

/// Facts about the sender and the revision being scored.
#[derive(Debug, Clone, PartialEq)]
pub struct Context {
    pub tenure: Tenure,
    /// Seconds since the original message was sent, for edits.
    pub edit_age_secs: Option<i64>,
    /// The sender's bio or personal channel contains a confirmed destination.
    pub account_scan_hit: bool,
}

/// Strength of campaign evidence behind a score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CampaignEvidence {
    None,
    Provisional,
    Confirmed,
}

/// One scoring rule that fired, with evidence for admin cards.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reason {
    /// Stable machine code, e.g. `lexicon`, `dest_bot`, `frame`, `confirmed_dest`, `fp_confirmed`,
    /// `campaign`, `quoted_campaign`, `edit_introduced`, `tenure_new`, `tenure_veteran`, `account_scan`, `warning_cap`.
    pub code: String,
    pub points: f32,
    /// Short human-readable evidence (already defanged is not required; cards defang).
    pub evidence: String,
}

/// Result of scoring one revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Analysis {
    /// Lexicon score as in `proto.py` (gated, buyer-capped).
    pub lexicon: f32,
    pub categories: Vec<String>,
    /// Final points after every rule and cap.
    pub score: f32,
    pub reasons: Vec<Reason>,
    pub campaign: CampaignEvidence,
    /// The warning-context cap applied.
    pub warning_context: bool,
    /// Ids of stored fingerprints that matched (containment >= 0.80), including quoted matches.
    pub fp_hits: Vec<i64>,
    /// A matched fingerprint still meets the containment threshold after removing visible destinations and quotes.
    #[serde(default)]
    pub fp_content: bool,
    /// Confirmed body fingerprint matching the sender's authored text.
    #[serde(default)]
    pub fp_confirmed_body: Option<i64>,
    /// Destination values that hit a confirmed or provisional key, including quoted matches and host aliases.
    pub dest_hits: Vec<String>,
}

/// The additional `host:<registrable domain>` registry key for an eligible URL.
/// Store and look up this key alongside the destination's canonical value.
/// Shared platforms and URLs without a registrable domain have no host key.
pub fn url_host_key(destination: &Destination) -> Option<String> {
    destinations::url_host_key(destination)
}

pub(crate) fn profile_ad_lexicon(norm: &str) -> bool {
    lexicon::has_ad_term(norm)
}

/// Normalise a message revision, including forwards, without an origin username.
pub fn prepare(authored: &Authored) -> Prepared {
    prepare_with_origin(authored, None)
}

/// Normalise a message revision and extract its destinations and grams.
///
/// For a forward, pass the origin's public username without `@` to include it as a
/// handle destination. The username contributes only destination evidence.
/// Telegram reply quotes and external reply previews are excluded from preparation.
pub fn prepare_with_origin(authored: &Authored, forward_origin_username: Option<&str>) -> Prepared {
    let original = authored.text.clone();
    let mut destinations = destinations::extract(authored);
    if authored.carrier.as_deref() == Some("contact") {
        destinations.extend(authored.contact_user_id.map(contact_destination));
    }
    if authored.forwarded
        && let Some((kind, value, is_bot)) = forward_origin_username.and_then(destinations::handle_username)
        && !destinations.iter().any(|dest| dest.kind == kind && dest.value == value)
    {
        destinations.push(Destination {
            kind,
            value,
            is_bot,
            framed: false,
        });
    }
    let norm = normalization::normalize(&original);
    let dense = normalization::dense(&norm);
    let dense_len = dense.chars().count();
    let mut prepared = Prepared {
        original,
        carrier: authored.carrier.clone(),
        norm,
        dense,
        destinations,
        grams: Vec::new(),
        dense_len,
    };
    if prepared.allows_fingerprints() {
        prepared.grams = fingerprint::grams(&prepared.norm);
    }
    prepared
}

/// Score a prepared revision. `previous` is the prior revision of the same message, for edits.
pub fn analyze(
    current: &Prepared,
    previous: Option<&Prepared>,
    registry: &RegistrySnapshot,
    ctx: &Context,
) -> Analysis {
    analyze_with_shared(current, previous, registry, ctx, &mut ConfirmationMatches::default())
}

pub(crate) use scoring::analyze as analyze_with_shared;

/// Up to seven distinct gram sets to store when a revision is labelled spam.
/// Includes the full set and eligible variants that omit one of the first or last
/// three non-empty lines. Omitted lines need at least four dense characters.
/// Each set needs at least 20 dense characters and 15 distinct grams.
pub fn fingerprint_variants(prepared: &Prepared) -> Vec<Vec<u64>> {
    if prepared.allows_fingerprints() {
        fingerprint::variants(prepared)
    } else {
        Vec::new()
    }
}

/// Body variants for a retained non-carrier snapshot, after removing visible destinations.
pub(crate) fn body_variants(text: &str, destinations: &[Destination]) -> Vec<Vec<u64>> {
    fingerprint::body_variants(&strip_ranges(text, visible_destination_ranges(text, destinations)))
}

pub(crate) fn authored_grams(current: &Prepared) -> Vec<u64> {
    let dense = authored_dense(current);
    let grams = fingerprint::hash_grams(&dense);
    if fingerprint::eligible(dense.chars().count(), &grams) {
        grams
    } else {
        Vec::new()
    }
}

fn authored_dense(current: &Prepared) -> String {
    let text = &current.original;
    let mut excluded = quotes::spans(text);
    excluded.extend(visible_destination_ranges(text, &current.destinations));
    let norm = normalization::normalize(&strip_ranges(text, excluded));
    fingerprint::dense_text(&norm)
}

pub(crate) fn visible_destination_ranges(text: &str, destinations: &[Destination]) -> Vec<Range<usize>> {
    destinations::visible_occurrences(text, destinations)
        .into_iter()
        .map(|(range, _)| range)
        .collect()
}

pub(crate) fn strip_ranges(text: &str, mut excluded: Vec<Range<usize>>) -> String {
    excluded.sort_unstable_by_key(|range| range.start);
    let mut authored = String::new();
    let mut offset = 0;
    for range in excluded {
        if range.start > offset {
            authored.push_str(&text[offset..range.start]);
        }
        offset = offset.max(range.end);
    }
    authored.push_str(&text[offset..]);
    authored
}
