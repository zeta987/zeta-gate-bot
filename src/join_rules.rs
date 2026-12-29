//! Join-time conjunctions and local proposal selection.

use std::collections::{BTreeMap, HashMap, HashSet};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::feature_rules::{
    Cells, Cohort, MAX_BASELINE_RATE, MIN_ACCOUNTS, MIN_BASELINE, MIN_LIFT, MIN_TRUSTED, PREDICATES, PROPOSALS,
    new_account, smoothed_frequency,
};
use crate::learner_features::{BIO_AD, BIO_DEST, CHANNEL_DEST, DAY, HAS_BIO, HAS_CHANNEL};

const MODIFIER_ACCOUNTS: usize = 10;
const MODIFIER_DAYS: usize = 3;
const MODIFIER_LIFT: f64 = 5.0;

/// Pooled rules and unobserved chats retain the original requirements.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ControlFloors {
    pub baseline: usize,
    pub mature: usize,
}

impl Default for ControlFloors {
    fn default() -> Self {
        Self {
            baseline: MIN_BASELINE,
            mature: 30,
        }
    }
}

impl ControlFloors {
    /// Require one distinct live shadow account per three required mature controls.
    /// The fixed mature floor of 30 preserves the pooled and fallback threshold.
    pub(crate) fn shadow_accounts(self) -> usize {
        self.mature.div_ceil(3).clamp(3, 10)
    }

    pub(crate) fn for_rule(rule: JoinRule, activity: &BTreeMap<i64, ChatActivity>) -> Self {
        rule.emoji
            .and_then(|(chat, _)| activity.get(&chat))
            .map(|a| a.enforced)
            .unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ChatActivity {
    pub speakers: usize,
    pub passers: usize,
    /// New shadow candidates can begin observation at the current target.
    pub target: ControlFloors,
    /// Enforcement can require more evidence during initial observation or a gap.
    pub enforced: ControlFloors,
    /// Retained activity supports the initial floors but never adds hours or live hits.
    pub history_since: Option<i64>,
    pub hours: usize,
}

/// The persisted admin-chat key keeps each group/account assignment stable across rules and restarts.
pub(crate) fn is_holdout(key: &[u8; 32], chat: i64, user: i64) -> bool {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(b"zeta-gate/join-rule-holdout/v2\0");
    mac.update(&chat.to_be_bytes());
    mac.update(&user.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let bucket = u64::from_be_bytes(digest[..8].try_into().expect("SHA-256 has a fixed-size digest"));
    bucket.is_multiple_of(10)
}

#[derive(Clone, Copy)]
enum Trait {
    BioAd,
    BioConfirmed,
    BioDestination,
    ChannelDestination,
    HasBio,
    HasChannel,
    LatinName,
    NewAccount,
    NoAvatar,
    NoUsername,
    Premium,
    SharedAvatar,
    StyledName,
    LatinCaps,
    LatinWords,
    PromoName,
}

impl Trait {
    const fn bit(self) -> u32 {
        1 << self as u32
    }
}

// The persisted key and the label use this order.
const TRAITS: [(Trait, &str); 16] = [
    (Trait::BioAd, "bio_ad"),
    (Trait::BioConfirmed, "bio_confirmed"),
    (Trait::BioDestination, "bio_destination"),
    (Trait::ChannelDestination, "channel_destination"),
    (Trait::HasBio, "has_bio"),
    (Trait::HasChannel, "has_channel"),
    (Trait::LatinCaps, "latin_caps"),
    (Trait::LatinName, "latin_name"),
    (Trait::LatinWords, "latin_words"),
    (Trait::NewAccount, "new_account"),
    (Trait::NoAvatar, "no_avatar"),
    (Trait::NoUsername, "no_username"),
    (Trait::Premium, "premium"),
    (Trait::PromoName, "promo_name"),
    (Trait::SharedAvatar, "shared_avatar"),
    (Trait::StyledName, "styled_name"),
];

const LATIN_SHAPES: u32 = Trait::LatinCaps.bit() | Trait::LatinWords.bit();
const NAME_KINDS: u32 = LATIN_SHAPES | Trait::PromoName.bit();
const NAME_TRAITS: u32 = NAME_KINDS | Trait::LatinName.bit() | Trait::StyledName.bit();
const LATIN_SUPPORT: u32 = Trait::BioAd.bit() | Trait::BioConfirmed.bit() | Trait::SharedAvatar.bit();
const PROFILE_ANCHORS: u32 = LATIN_SUPPORT | Trait::BioDestination.bit() | Trait::ChannelDestination.bit();
const ANCHORS: u32 = PROFILE_ANCHORS | Trait::PromoName.bit();
const PROFILE_TRAITS: u32 = PROFILE_ANCHORS | Trait::HasBio.bit() | Trait::HasChannel.bit() | Trait::NoAvatar.bit();

// Each entry includes any traits implied transitively.
const IMPLICATIONS: [(Trait, u32); 4] = [
    (Trait::BioAd, Trait::HasBio.bit()),
    (Trait::BioConfirmed, Trait::BioDestination.bit() | Trait::HasBio.bit()),
    (Trait::BioDestination, Trait::HasBio.bit()),
    (Trait::ChannelDestination, Trait::HasChannel.bit()),
];
const AVATAR_TRAITS: u32 = Trait::NoAvatar.bit() | Trait::SharedAvatar.bit();

fn implied_traits(mask: u32) -> u32 {
    IMPLICATIONS
        .iter()
        .filter(|(member, _)| member.bit() & mask != 0)
        .fold(0, |implied, (_, traits)| implied | traits)
}

#[derive(Clone, Copy, Default)]
pub(crate) struct JoinIdentity<'a> {
    pub premium: Option<bool>,
    pub script: Option<&'a str>,
    pub name_kind: Option<&'a str>,
    pub styled: Option<bool>,
    pub username: Option<bool>,
}

/// Supplied by a completed join-time lookup or an observed trusted control profile.
#[derive(Clone, Copy, Default)]
pub(crate) struct JoinProfile<'a> {
    pub photo_bucket: Option<&'a str>,
    pub bio: Option<u8>,
    pub channel: Option<u8>,
    pub bio_confirmed: Option<bool>,
    pub shared_avatar: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum EmojiKey {
    Name([u8; 16]),
    Status(i64),
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(crate) struct JoinTraits {
    cells: Cells,
    chat: i64,
    name: Option<[u8; 16]>,
    status: Option<i64>,
    human: bool,
    emoji_only: bool,
}

impl JoinTraits {
    pub(crate) fn with_emoji(self, chat: i64, name: Option<[u8; 16]>, status: Option<i64>, human: bool) -> Self {
        Self {
            chat,
            name,
            status: status.filter(|&id| id >= 0),
            human,
            ..self
        }
    }

    pub(crate) fn emoji_only(self) -> Self {
        Self {
            emoji_only: true,
            ..self
        }
    }
}

pub(crate) fn derive_traits(
    identity: JoinIdentity<'_>,
    profile: Option<JoinProfile<'_>>,
    user: i64,
    cutoff: i64,
) -> JoinTraits {
    let profile = profile.unwrap_or_default();
    let name_kind = identity
        .name_kind
        .filter(|&kind| matches!(kind, "promo" | "words" | "caps" | "other"));
    let values = [
        (Trait::Premium, identity.premium),
        (
            Trait::LatinName,
            identity
                .script
                .filter(|&script| script != "unknown")
                .map(|script| script == "latin_only"),
        ),
        (Trait::StyledName, identity.styled),
        (Trait::PromoName, name_kind.map(|kind| kind == "promo")),
        (Trait::LatinWords, name_kind.map(|kind| kind == "words")),
        (Trait::LatinCaps, name_kind.map(|kind| kind == "caps")),
        (Trait::NoUsername, identity.username.map(|has| !has)),
        (Trait::NoAvatar, profile.photo_bucket.map(|bucket| bucket == "0")),
        (Trait::HasBio, profile.bio.map(|bio| bio & HAS_BIO != 0)),
        (
            Trait::HasChannel,
            profile.channel.map(|channel| channel & HAS_CHANNEL != 0),
        ),
        (Trait::NewAccount, Some(new_account(user, cutoff))),
        (Trait::BioDestination, profile.bio.map(|bio| bio & BIO_DEST != 0)),
        (Trait::BioConfirmed, profile.bio_confirmed),
        (Trait::BioAd, profile.bio.map(|bio| bio & BIO_AD != 0)),
        (
            Trait::ChannelDestination,
            profile.channel.map(|channel| channel & CHANNEL_DEST != 0),
        ),
        (Trait::SharedAvatar, profile.shared_avatar),
    ];
    let mut cells = Cells::default();
    for (member, value) in values {
        cells.set(member as usize, value);
    }
    JoinTraits {
        cells,
        ..Default::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct JoinRule {
    mask: u32,
    pub cutoff: i64,
    pub(crate) emoji: Option<(i64, EmojiKey)>,
}

impl JoinRule {
    fn new(mask: u32, cutoff: i64, emoji: Option<(i64, EmojiKey)>) -> Option<Self> {
        if mask & AVATAR_TRAITS == AVATAR_TRAITS
            || (mask & NAME_TRAITS).count_ones() > 1
            || (mask & LATIN_SHAPES != 0 && mask & LATIN_SUPPORT == 0)
        {
            return None;
        }
        let independent = mask & !implied_traits(mask);
        let valid = if let Some((chat, key)) = emoji {
            let related = match key {
                EmojiKey::Name(digest) if digest != [0; 16] => NAME_TRAITS,
                EmojiKey::Status(id) if id > 0 => Trait::Premium.bit(),
                _ => return None,
            };
            chat < 0 && mask & !related != 0 && mask.count_ones() <= 2 && mask == independent
        } else {
            let minimum = if independent & ANCHORS == 0 { 3 } else { 2 };
            mask.count_ones() <= 3 && independent.count_ones() >= minimum
        };
        valid.then_some(Self { mask, cutoff, emoji })
    }

    pub(crate) fn parse(key: &str, cutoff: i64) -> Option<Self> {
        let (emoji, modifiers) = if let Some(rest) = key.strip_prefix("emoji_v1:") {
            let (anchor, modifiers) = rest.split_once('+')?;
            let (chat, value) = anchor.split_once(':')?;
            let (kind, value) = value.split_once(':')?;
            let emoji = match kind {
                "name" => {
                    let mut digest = [0; 16];
                    hex::decode_to_slice(value, &mut digest).ok()?;
                    EmojiKey::Name(digest)
                }
                "status" => EmojiKey::Status(value.parse().ok()?),
                _ => return None,
            };
            (Some((chat.parse().ok()?, emoji)), modifiers)
        } else {
            (None, key)
        };
        let mask = modifiers.split('+').try_fold(0, |mask, key| {
            let bit = TRAITS.iter().find(|(_, id)| *id == key)?.0.bit();
            (mask & bit == 0).then_some(mask | bit)
        })?;
        Self::new(mask, cutoff, emoji).filter(|rule| emoji.is_none() || rule.key() == key)
    }

    fn keys(self) -> impl Iterator<Item = &'static str> {
        TRAITS
            .iter()
            .filter(move |(member, _)| self.mask & member.bit() != 0)
            .map(|(_, key)| *key)
    }

    pub(crate) fn key(self) -> String {
        let modifiers = self.keys().collect::<Vec<_>>().join("+");
        match self.emoji {
            Some((chat, EmojiKey::Name(digest))) => format!("emoji_v1:{chat}:name:{}+{modifiers}", hex::encode(digest)),
            Some((chat, EmojiKey::Status(id))) => format!("emoji_v1:{chat}:status:{id}+{modifiers}"),
            None => modifiers,
        }
    }

    pub(crate) fn label(self) -> String {
        let anchor = self.emoji.map(|(_, key)| match key {
            EmojiKey::Name(_) => "姓名含相同的表情符號組合",
            EmojiKey::Status(_) => "使用相同的狀態表情符號",
        });
        anchor
            .into_iter()
            .chain(self.keys().map(|key| {
                match key {
                    "promo_name" => "姓名含高風險廣告詞組",
                    "latin_words" => "姓名由多個英文單字組成",
                    "latin_caps" => "姓名為全大寫英文長單字",
                    _ => {
                        PREDICATES
                            .iter()
                            .find(|predicate| predicate.id == key)
                            .expect("feature predicate")
                            .label
                    }
                }
            }))
            .collect::<Vec<_>>()
            .join("＋")
    }

    pub(crate) fn needs_profile(self) -> bool {
        self.mask & PROFILE_TRAITS != 0 || matches!(self.emoji, Some((_, EmojiKey::Status(_))))
    }

    pub(crate) fn identity_matches(&self, traits: &JoinTraits) -> bool {
        let eligible = match self.emoji {
            Some((chat, EmojiKey::Name(name))) => traits.chat == chat && traits.name == Some(name),
            Some((chat, EmojiKey::Status(_))) => traits.chat == chat,
            None => !traits.emoji_only,
        };
        eligible && traits.cells.matches_mask(self.mask & !PROFILE_TRAITS) == Some(true)
    }

    pub(crate) fn matches(&self, traits: &JoinTraits) -> Option<bool> {
        let modifiers = traits.cells.matches_mask(self.mask)?;
        let Some((chat, emoji)) = self.emoji else {
            return (!traits.emoji_only).then_some(modifiers);
        };
        if traits.chat != chat {
            return None;
        }
        let exact = match emoji {
            EmojiKey::Name(name) => traits.name? == name,
            EmojiKey::Status(id) => traits.status? == id,
        };
        Some(exact && modifiers)
    }

    pub(crate) fn overlaps(self, other: Self) -> bool {
        if self.emoji != other.emoji {
            return false;
        }
        let left = self.mask | implied_traits(self.mask);
        let right = other.mask | implied_traits(other.mask);
        let intersection = left & right;
        intersection == left || intersection == right
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum EvidenceGroup {
    Moderator,
    Verification,
    UnstartedTimeout,
    RaidJoin,
}

impl EvidenceGroup {
    const ALL: [Self; 4] = [
        Self::Moderator,
        Self::Verification,
        Self::UnstartedTimeout,
        Self::RaidJoin,
    ];

    pub(crate) fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|group| group.key() == key)
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Moderator => "moderator_removal",
            Self::Verification => "verification_rejected",
            Self::UnstartedTimeout => "unstarted_timeout",
            Self::RaidJoin => "raid_join",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Moderator => "管理員移出",
            Self::Verification => "反覆驗證失敗",
            Self::UnstartedTimeout => "逾時未開始驗證",
            Self::RaidJoin => "突襲期間加入",
        }
    }

    fn for_episode(episode: &Episode) -> Option<(Self, i64)> {
        match episode.cohort {
            Cohort::Positive => Some((Self::Moderator, episode.at)),
            Cohort::VerificationRejected { at } => Some((Self::Verification, at)),
            Cohort::UnstartedTimeout { at } => Some((Self::UnstartedTimeout, at)),
            Cohort::RaidJoin { at } => Some((Self::RaidJoin, at)),
            Cohort::Baseline | Cohort::Trusted | Cohort::Passer => None,
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
pub(crate) struct Episode {
    pub chat: i64,
    pub user: i64,
    pub at: i64,
    pub cohort: Cohort,
    pub veto_only_passer: bool,
    pub traits: JoinTraits,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Counts {
    pub accounts: usize,
    pub days: usize,
    pub lift: f64,
    pub evidence_known: usize,
    pub controls: usize,
    pub trusted_known: usize,
    pub baseline_hits: usize,
    pub baseline_known: usize,
}

pub(crate) struct Proposal {
    pub rule: JoinRule,
    pub group: EvidenceGroup,
    pub counts: Counts,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Diagnostics {
    pub candidates: usize,
    pub passed: usize,
    pub g_control: usize,
    pub g_support: usize,
    pub g_lift: usize,
    pub g_baseline: usize,
    pub g_trusted: usize,
}

#[derive(Default)]
struct EvidenceCounts {
    known: usize,
    hits: usize,
    accounts: HashSet<i64>,
    days: HashSet<i64>,
}

#[derive(Default)]
struct Observations {
    evidence: [EvidenceCounts; 4],
    baseline_hits: usize,
    baseline_known: usize,
    controls: usize,
    mature_passers: usize,
    trusted_known: usize,
    matching_controls: usize,
}

fn measure<'a>(rule: JoinRule, episodes: impl IntoIterator<Item = &'a Episode>) -> Observations {
    let mut observations = Observations::default();
    let mut controls = HashSet::new();
    let mut mature_passers = HashSet::new();
    let mut trusted = HashSet::new();
    let mut matching_controls = HashSet::new();
    let mut first_removals = HashMap::new();
    let mut baseline = HashMap::new();
    for (episode, hit) in episodes
        .into_iter()
        .filter_map(|episode| rule.matches(&episode.traits).map(|hit| (episode, hit)))
    {
        if let Some((chat, _)) = rule.emoji {
            if episode.chat != chat {
                continue;
            }
            match episode.cohort {
                Cohort::Positive if episode.traits.human => {
                    // Repeat joins must not manufacture another day of support.
                    // On a tie prefer the miss, independent of input order.
                    let record = (episode.at, hit);
                    let first = first_removals.entry(episode.user).or_insert(record);
                    *first = (*first).min(record);
                    continue;
                }
                Cohort::Baseline => {
                    // A wider reference population may improve the frequency
                    // estimate, but cannot dilute even one exact counterexample.
                    if hit {
                        matching_controls.insert(episode.user);
                    }
                    *baseline.entry(episode.user).or_insert(false) |= hit;
                    continue;
                }
                Cohort::Trusted | Cohort::Passer => {}
                _ => continue,
            }
        }
        if let Some((group, at)) = EvidenceGroup::for_episode(episode) {
            let counts = &mut observations.evidence[group as usize];
            counts.known += 1;
            if hit {
                counts.hits += 1;
                counts.accounts.insert(episode.user);
                counts.days.insert(at.div_euclid(DAY));
            }
        } else if episode.cohort == Cohort::Baseline {
            observations.baseline_known += 1;
            observations.baseline_hits += usize::from(hit);
        } else {
            if episode.cohort == Cohort::Trusted {
                trusted.insert(episode.user);
                controls.insert(episode.user);
            } else if !episode.veto_only_passer {
                mature_passers.insert(episode.user);
                controls.insert(episode.user);
            }
            if hit {
                matching_controls.insert(episode.user);
            }
        }
    }
    if rule.emoji.is_some() {
        let counts = &mut observations.evidence[EvidenceGroup::Moderator as usize];
        counts.known = first_removals.len();
        for (user, (at, hit)) in first_removals {
            if hit {
                counts.accounts.insert(user);
                counts.days.insert(at.div_euclid(DAY));
            }
        }
        counts.hits = counts.accounts.len();
        observations.baseline_known = baseline.len();
        observations.baseline_hits = baseline.values().filter(|&&hit| hit).count();
    }
    observations.controls = controls.len();
    observations.mature_passers = mature_passers.len();
    observations.trusted_known = trusted.len();
    observations.matching_controls = matching_controls.len();
    observations
}

impl Observations {
    fn qualify(self, rule: JoinRule, floors: ControlFloors, diagnostics: &mut Diagnostics) -> Option<Proposal> {
        let (accounts, days, lift) = if rule.emoji.is_none() && rule.mask & ANCHORS == 0 {
            (MODIFIER_ACCOUNTS, MODIFIER_DAYS, MODIFIER_LIFT)
        } else {
            (MIN_ACCOUNTS, 2, MIN_LIFT)
        };
        let baseline_frequency = smoothed_frequency(self.baseline_hits, self.baseline_known);
        let mut supported = EvidenceGroup::ALL
            .into_iter()
            .zip(self.evidence.iter())
            .filter(|(_, counts)| counts.accounts.len() >= accounts && counts.days.len() >= days);
        let has_support = supported.clone().next().is_some();
        let evidence = supported.find_map(|(group, counts)| {
            let measured = smoothed_frequency(counts.hits, counts.known) / baseline_frequency;
            (measured >= lift).then_some((group, counts, measured))
        });
        let baseline_ok = self.baseline_known >= floors.baseline
            && (self.baseline_hits as f64) < MAX_BASELINE_RATE * self.baseline_known as f64;
        let trusted_ok = self.trusted_known >= MIN_TRUSTED;
        diagnostics.g_control += usize::from(self.matching_controls != 0);
        diagnostics.g_support += usize::from(!has_support);
        diagnostics.g_lift += usize::from(has_support && evidence.is_none());
        diagnostics.g_baseline += usize::from(!baseline_ok);
        diagnostics.g_trusted += usize::from(!trusted_ok);
        let (group, positive, lift) = evidence?;
        if self.matching_controls != 0 || !baseline_ok || !trusted_ok {
            return None;
        }
        diagnostics.passed += 1;
        Some(Proposal {
            rule,
            group,
            counts: Counts {
                accounts: positive.accounts.len(),
                days: positive.days.len(),
                lift,
                evidence_known: positive.known,
                controls: self.controls,
                trusted_known: self.trusted_known,
                baseline_hits: self.baseline_hits,
                baseline_known: self.baseline_known,
            },
        })
    }
}

pub(crate) fn activation_support(rule: JoinRule, episodes: &[Episode]) -> (usize, usize, usize) {
    let observations = measure(rule, episodes);
    (
        observations.evidence[EvidenceGroup::Moderator as usize].accounts.len(),
        observations.mature_passers,
        observations.matching_controls,
    )
}

pub(crate) fn emoji_supported_at(rule: JoinRule, episodes: &[Episode], floors: ControlFloors) -> bool {
    rule.emoji.is_none()
        || measure(rule, episodes)
            .qualify(rule, floors, &mut Diagnostics::default())
            .is_some()
}

/// Per-anchor coverage before a modifier is chosen. Never use these figures
/// to qualify a rule: the full conjunction has its own known denominators.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct EmojiProgress {
    pub accounts: usize,
    pub days: usize,
    pub baseline: usize,
    pub trusted: usize,
    pub mature: usize,
}

pub(crate) fn emoji_progress(episodes: &[Episode], chat: i64) -> [Option<EmojiProgress>; 2] {
    [true, false].map(|name| {
        let mut first = HashMap::new();
        let mut baseline = HashSet::new();
        let mut trusted = HashSet::new();
        let mut mature = HashSet::new();
        for row in episodes
            .iter()
            .filter(|row| row.chat == chat && row.traits.chat == chat)
        {
            let key = if name {
                row.traits.name.map(EmojiKey::Name)
            } else {
                row.traits.status.map(EmojiKey::Status)
            };
            let Some(key) = key else { continue };
            match row.cohort {
                Cohort::Positive if row.traits.human => {
                    // Same earliest-known policy as measure(). If the earliest
                    // snapshots disagree, no individual key has a reliable hit.
                    let (at, value) = first.entry(row.user).or_insert((row.at, Some(key)));
                    if row.at < *at {
                        (*at, *value) = (row.at, Some(key));
                    } else if row.at == *at && *value != Some(key) {
                        *value = None;
                    }
                }
                Cohort::Baseline => {
                    baseline.insert(row.user);
                }
                Cohort::Trusted => {
                    trusted.insert(row.user);
                }
                Cohort::Passer if !row.veto_only_passer => {
                    mature.insert(row.user);
                }
                _ => {}
            }
        }
        if first.is_empty() && baseline.is_empty() && trusted.is_empty() && mature.is_empty() {
            return None;
        }
        let mut patterns = HashMap::<_, (usize, HashSet<i64>)>::new();
        for (at, key) in first.into_values() {
            let Some(key) = key else { continue };
            if key == EmojiKey::Name([0; 16]) || key == EmojiKey::Status(0) {
                continue;
            }
            let (accounts, days) = patterns.entry(key).or_default();
            *accounts += 1;
            days.insert(at.div_euclid(DAY));
        }
        let (accounts, days) = patterns
            .into_values()
            .map(|(n, days)| (n, days.len()))
            .max()
            .unwrap_or_default();
        Some(EmojiProgress {
            accounts,
            days,
            baseline: baseline.len(),
            trusted: trusted.len(),
            mature: mature.len(),
        })
    })
}

fn distinct_gate_episodes(episodes: &[Episode]) -> Vec<&Episode> {
    let mut latest = HashMap::new();
    let mut distinct = Vec::with_capacity(episodes.len());
    for episode in episodes.iter().filter(|episode| !episode.traits.emoji_only) {
        match EvidenceGroup::for_episode(episode) {
            None | Some((EvidenceGroup::Moderator, _)) => distinct.push(episode),
            Some((group, at)) => {
                let order = (at, episode.chat);
                let chosen = latest.entry((episode.user, group)).or_insert((order, episode));
                if order > chosen.0 {
                    *chosen = (order, episode);
                }
            }
        }
    }
    distinct.extend(latest.into_values().map(|(_, episode)| episode));
    distinct
}

fn emoji_candidates(episodes: &[Episode], cutoff: i64) -> Vec<JoinRule> {
    let mut anchors = HashMap::<_, Vec<&Episode>>::new();
    for row in episodes {
        let traits = row.traits;
        if row.cohort != Cohort::Positive || !traits.human || traits.chat != row.chat || row.chat >= 0 {
            continue;
        }
        if let Some(name) = traits.name.filter(|name| *name != [0; 16]) {
            anchors.entry((row.chat, EmojiKey::Name(name))).or_default().push(row);
        }
        if let Some(status) = traits.status.filter(|&id| id > 0) {
            anchors
                .entry((row.chat, EmojiKey::Status(status)))
                .or_default()
                .push(row);
        }
    }

    let mut rules = Vec::new();
    for ((chat, key), rows) in anchors {
        if rows.len() < MIN_ACCOUNTS || rows.iter().map(|r| r.user).collect::<HashSet<_>>().len() < MIN_ACCOUNTS {
            continue;
        }
        for (idx, (first, _)) in TRAITS.iter().enumerate() {
            let pairs = TRAITS[idx + 1..].iter().map(|(second, _)| first.bit() | second.bit());
            for mask in std::iter::once(first.bit()).chain(pairs) {
                if let Some(rule) = JoinRule::new(mask, cutoff, Some((chat, key)))
                    && rows
                        .iter()
                        .filter(|row| row.traits.cells.matches_mask(mask) == Some(true))
                        .take(MIN_ACCOUNTS)
                        .count()
                        == MIN_ACCOUNTS
                {
                    rules.push(rule);
                }
            }
        }
    }
    rules
}

pub(crate) fn mine(
    episodes: &[Episode],
    cutoff: i64,
    existing: &HashSet<String>,
    stored: &[JoinRule],
    activity: &BTreeMap<i64, ChatActivity>,
) -> (Vec<Proposal>, Diagnostics) {
    let ordinary = distinct_gate_episodes(episodes);
    let mut diagnostics = Diagnostics::default();
    let mut candidates = Vec::new();
    let mut consider = |rule: JoinRule, rows: &[&Episode]| {
        diagnostics.candidates += 1;
        let floors = rule
            .emoji
            .and_then(|(chat, _)| activity.get(&chat))
            .map(|a| a.target)
            .unwrap_or_default();
        if let Some(proposal) = measure(rule, rows.iter().copied()).qualify(rule, floors, &mut diagnostics) {
            let key = rule.key();
            if !existing.contains(&key) && !stored.iter().any(|other| rule.overlaps(*other)) {
                candidates.push((key, proposal));
            }
        }
    };
    for (i, (first, _)) in TRAITS.iter().enumerate() {
        for (j, (second, _)) in TRAITS.iter().enumerate().skip(i + 1) {
            let pair = first.bit() | second.bit();
            for mask in std::iter::once(pair).chain(TRAITS[j + 1..].iter().map(|(third, _)| pair | third.bit())) {
                // The simpler equivalent rule already represents candidates with an implied trait.
                if mask & implied_traits(mask) == 0
                    && let Some(rule) = JoinRule::new(mask, cutoff, None)
                {
                    consider(rule, &ordinary);
                }
            }
        }
    }
    let mut by_chat = HashMap::<_, Vec<_>>::new();
    for rule in emoji_candidates(episodes, cutoff) {
        let (chat, _) = rule.emoji.expect("emoji candidate");
        let rows = by_chat
            .entry(chat)
            .or_insert_with(|| episodes.iter().filter(|row| row.chat == chat).collect());
        consider(rule, rows);
    }
    candidates.sort_by(|(left_key, left), (right_key, right)| {
        let size = |rule: JoinRule| rule.mask.count_ones() + u32::from(rule.emoji.is_some());
        size(left.rule)
            .cmp(&size(right.rule))
            .then_with(|| left.group.cmp(&right.group))
            .then_with(|| right.counts.lift.total_cmp(&left.counts.lift))
            .then_with(|| right.counts.accounts.cmp(&left.counts.accounts))
            .then_with(|| left_key.cmp(right_key))
    });
    let mut selected: Vec<Proposal> = Vec::new();
    for (_, candidate) in candidates {
        if selected.iter().all(|other| !candidate.rule.overlaps(other.rule)) {
            selected.push(candidate);
            if selected.len() == PROPOSALS {
                break;
            }
        }
    }
    (selected, diagnostics)
}

#[cfg(test)]
mod tests;
