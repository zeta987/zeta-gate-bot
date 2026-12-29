//! Join-time conjunctions and local proposal selection.

use std::collections::{HashMap, HashSet};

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

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct JoinTraits(Cells);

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
    JoinTraits(cells)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct JoinRule {
    mask: u32,
    pub cutoff: i64,
}

impl JoinRule {
    fn new(mask: u32, cutoff: i64) -> Option<Self> {
        let independent = mask & !implied_traits(mask);
        let minimum = if independent & ANCHORS == 0 { 3 } else { 2 };
        (mask.count_ones() <= 3
            && independent.count_ones() >= minimum
            && mask & AVATAR_TRAITS != AVATAR_TRAITS
            && (mask & NAME_TRAITS).count_ones() <= 1
            && (mask & LATIN_SHAPES == 0 || mask & LATIN_SUPPORT != 0))
            .then_some(Self { mask, cutoff })
    }

    pub(crate) fn parse(key: &str, cutoff: i64) -> Option<Self> {
        let mask = key.split('+').try_fold(0, |mask, key| {
            let bit = TRAITS.iter().find(|(_, id)| *id == key)?.0.bit();
            (mask & bit == 0).then_some(mask | bit)
        })?;
        Self::new(mask, cutoff)
    }

    fn keys(self) -> impl Iterator<Item = &'static str> {
        TRAITS
            .iter()
            .filter(move |(member, _)| self.mask & member.bit() != 0)
            .map(|(_, key)| *key)
    }

    pub(crate) fn key(self) -> String {
        self.keys().collect::<Vec<_>>().join("+")
    }

    pub(crate) fn label(self) -> String {
        self.keys()
            .map(|key| match key {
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
            })
            .collect::<Vec<_>>()
            .join("＋")
    }

    pub(crate) fn needs_profile(self) -> bool {
        self.mask & PROFILE_TRAITS != 0
    }

    pub(crate) fn identity_matches(&self, traits: &JoinTraits) -> bool {
        traits.0.matches_mask(self.mask & !PROFILE_TRAITS) == Some(true)
    }

    pub(crate) fn matches(&self, traits: &JoinTraits) -> Option<bool> {
        traits.0.matches_mask(self.mask)
    }

    pub(crate) fn overlaps(self, other: Self) -> bool {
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
    for (episode, hit) in episodes
        .into_iter()
        .filter_map(|episode| rule.matches(&episode.traits).map(|hit| (episode, hit)))
    {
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
    observations.controls = controls.len();
    observations.mature_passers = mature_passers.len();
    observations.trusted_known = trusted.len();
    observations.matching_controls = matching_controls.len();
    observations
}

impl Observations {
    fn qualify(self, rule: JoinRule, diagnostics: &mut Diagnostics) -> Option<Proposal> {
        let (accounts, days, lift) = if rule.mask & ANCHORS == 0 {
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
        let baseline_ok = self.baseline_known >= MIN_BASELINE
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

fn distinct_gate_episodes(episodes: &[Episode]) -> Vec<&Episode> {
    let mut latest = HashMap::new();
    let mut distinct = Vec::with_capacity(episodes.len());
    for episode in episodes {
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

pub(crate) fn mine(
    episodes: &[Episode],
    cutoff: i64,
    existing: &HashSet<String>,
    stored: &[JoinRule],
) -> (Vec<Proposal>, Diagnostics) {
    let episodes = distinct_gate_episodes(episodes);
    let mut diagnostics = Diagnostics::default();
    let mut candidates = Vec::new();
    for (i, (first, _)) in TRAITS.iter().enumerate() {
        for (j, (second, _)) in TRAITS.iter().enumerate().skip(i + 1) {
            let pair = first.bit() | second.bit();
            for mask in std::iter::once(pair).chain(TRAITS[j + 1..].iter().map(|(third, _)| pair | third.bit())) {
                // The simpler equivalent rule already represents candidates with an implied trait.
                if mask & implied_traits(mask) == 0
                    && let Some(rule) = JoinRule::new(mask, cutoff)
                {
                    diagnostics.candidates += 1;
                    if let Some(proposal) = measure(rule, episodes.iter().copied()).qualify(rule, &mut diagnostics) {
                        let key = rule.key();
                        if !existing.contains(&key) && !stored.iter().any(|other| rule.overlaps(*other)) {
                            candidates.push((key, proposal));
                        }
                    }
                }
            }
        }
    }
    candidates.sort_by(|(left_key, left), (right_key, right)| {
        left.rule
            .mask
            .count_ones()
            .cmp(&right.rule.mask.count_ones())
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
