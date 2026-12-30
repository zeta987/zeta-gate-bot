//! A review and ranking model for one chat. The database supplies the current
//! 30-day window of verified labels. Rebuild from that window after a reversal.

mod runtime;

pub(crate) use runtime::{enabled, profile_assessment, profile_signals};

use std::cmp::Reverse;
use std::collections::HashMap;

use crate::feature_rules::{MIN_ACCOUNTS, MIN_LIFT, smoothed_frequency};
use crate::learner_features::DAY;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Signal {
    Premium,
    Latin,
    Styled,
    NoUsername,
    NoAvatar,
    HasBio,
    HasChannel,
    BioDestination,
    BioAd,
    ChannelDestination,
    SharedAvatar,
    NameEmoji,
    Status,
    PromoName,
}

impl Signal {
    const ALL: [Self; 14] = [
        Self::Premium,
        Self::Latin,
        Self::Styled,
        Self::NoUsername,
        Self::NoAvatar,
        Self::HasBio,
        Self::HasChannel,
        Self::BioDestination,
        Self::BioAd,
        Self::ChannelDestination,
        Self::SharedAvatar,
        Self::NameEmoji,
        Self::Status,
        Self::PromoName,
    ];

    fn bit(self) -> u16 {
        1 << self as u8
    }

    // Neither two descriptions of a name nor an attribute and its implication
    // (e.g. a destination and the presence of a bio) are independent evidence.
    fn source(self) -> Self {
        match self {
            Self::Latin | Self::Styled | Self::NameEmoji | Self::PromoName => Self::Latin,
            Self::HasBio | Self::BioDestination | Self::BioAd => Self::HasBio,
            Self::HasChannel | Self::ChannelDestination => Self::HasChannel,
            Self::SharedAvatar | Self::NoAvatar => Self::NoAvatar,
            Self::Premium | Self::Status => Self::Premium,
            Self::NoUsername => Self::NoUsername,
        }
    }

    fn anchor(self) -> bool {
        matches!(
            self,
            Self::BioDestination | Self::BioAd | Self::ChannelDestination | Self::SharedAvatar | Self::PromoName
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Signals {
    known: u16,
    yes: u16,
}

impl Signals {
    pub(crate) fn set(&mut self, signal: Signal, value: Option<bool>) {
        let bit = signal.bit();
        self.known = (self.known & !bit) | if value.is_some() { bit } else { 0 };
        self.yes = (self.yes & !bit) | if value == Some(true) { bit } else { 0 };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Label {
    Removed,
    Released,
    Regular,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Sample {
    pub user: i64,
    pub at: i64,
    pub label: Label,
    pub signals: Signals,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rule {
    pub pair: [Signal; 2],
    pub removed: usize,
    pub controls: usize,
    pub points: i16,
}

impl Rule {
    fn rank(self) -> (Reverse<i16>, Reverse<usize>, Reverse<usize>, [Signal; 2]) {
        (
            Reverse(self.points),
            Reverse(self.removed),
            Reverse(self.controls),
            self.pair,
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Assessment {
    pub points: i16,
    pub rule: Option<Rule>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    pub removed: usize,
    pub released: usize,
    pub regular: usize,
    pub rules: Vec<Rule>,
    pub weights: Vec<(Signal, i16)>,
}

// Each bit represents a complete observation of one signal or pair. With 14
// signals even all 91 possible pairs and the 14 singletons fit in two u128s.
#[derive(Clone, Copy)]
struct Account {
    label: Label,
    at: i64,
    known: u128,
    hits: u128,
}

impl Account {
    fn new(sample: &Sample) -> Self {
        Self {
            label: sample.label,
            at: sample.at,
            known: 0,
            hits: 0,
        }
    }

    fn observe(&mut self, sample: &Sample, patterns: &[Pattern]) {
        // A clearance supersedes removal. Retain every control observation for
        // vetoes. Repeated removals cannot give one account two supporting days.
        match (self.label, sample.label) {
            (Label::Removed, Label::Removed) if self.at == sample.at => {}
            (Label::Removed, Label::Removed) if self.at < sample.at => return,
            (Label::Removed, _) => *self = Self::new(sample),
            (_, Label::Removed) => return,
            (_, Label::Released) => self.label = Label::Released,
            _ => {}
        }
        for p in patterns {
            if sample.signals.known & p.mask == p.mask {
                self.known |= p.bit;
                if sample.signals.yes & p.mask == p.mask {
                    self.hits |= p.bit;
                }
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Frequency {
    hits: usize,
    known: usize,
}

#[derive(Default)]
struct Pattern {
    bit: u128,
    mask: u16,
    pair: Option<[Signal; 2]>,
    removed: Frequency,
    controls: Frequency,
    days: HashMap<i64, usize>,
}

impl Pattern {
    fn observe(&mut self, account: Account) {
        if account.known & self.bit == 0 {
            return;
        }
        let hit = account.hits & self.bit != 0;
        let freq = if account.label == Label::Removed {
            if hit && self.pair.is_some() {
                *self.days.entry(account.at.div_euclid(DAY)).or_default() += 1;
            }
            &mut self.removed
        } else {
            &mut self.controls
        };
        freq.known += 1;
        freq.hits += usize::from(hit);
    }

    // One lookup and a subtraction suffice for leave-one-account-out scores.
    fn evaluate(&self, subject: Option<&Account>) -> (i16, Option<Rule>) {
        let (mut removed, mut controls, mut days) = (self.removed, self.controls, self.days.len());
        if let Some(a) = subject.filter(|a| a.known & self.bit != 0) {
            let hit = a.hits & self.bit != 0;
            let freq = if a.label == Label::Removed {
                if hit && self.days.get(&a.at.div_euclid(DAY)) == Some(&1) {
                    days -= 1;
                }
                &mut removed
            } else {
                &mut controls
            };
            freq.known -= 1;
            freq.hits -= usize::from(hit);
        }
        if removed.known < MIN_ACCOUNTS || controls.known < MIN_ACCOUNTS {
            return (0, None);
        }
        let positive = smoothed_frequency(removed.hits, removed.known);
        let control = smoothed_frequency(controls.hits, controls.known);
        let ratio = positive / control;
        let points = (100.0 * ratio.log10()).round().clamp(-100.0, 100.0) as i16;
        if let Some(pair) = self.pair {
            // Excluding a target's vote must never lift their own release veto.
            if self.controls.hits != 0 || removed.hits < MIN_ACCOUNTS || days < 2 || ratio < MIN_LIFT {
                return (0, None);
            }
            return (
                points,
                Some(Rule {
                    pair,
                    removed: removed.hits,
                    controls: controls.known,
                    points,
                }),
            );
        }
        // Ignore a direction that one changed observation could reverse.
        if (positive - control).abs() <= 1.0 / (removed.known.min(controls.known) as f64 + 1.0) + f64::EPSILON {
            return (0, None);
        }
        (points, None)
    }
}

#[derive(Default)]
pub(crate) struct Model {
    accounts: HashMap<i64, Account>,
    patterns: Vec<Pattern>,
    summary: Summary,
}

impl Model {
    pub(crate) fn learn(samples: &[Sample]) -> Self {
        let mut model = Self::default();
        // Presence alone is useful for ranking. Only the separate exact emoji
        // rules can use a name sequence or status to open a review.
        let ranking_only = Signal::NameEmoji.bit() | Signal::Status.bit();
        for (i, first) in Signal::ALL.into_iter().enumerate() {
            for &second in &Signal::ALL[i..] {
                let mask = first.bit() | second.bit();
                let pair = if first == second {
                    None
                } else if mask & ranking_only == 0
                    && first.source() != second.source()
                    && (first.anchor() || second.anchor())
                {
                    Some(if first.anchor() {
                        [first, second]
                    } else {
                        [second, first]
                    })
                } else {
                    continue;
                };
                model.patterns.push(Pattern {
                    bit: 1u128 << model.patterns.len(),
                    mask,
                    pair,
                    ..Default::default()
                });
            }
        }
        for sample in samples.iter().filter(|s| s.user > 0) {
            model
                .accounts
                .entry(sample.user)
                .or_insert_with(|| Account::new(sample))
                .observe(sample, &model.patterns);
        }
        for &account in model.accounts.values() {
            match account.label {
                Label::Removed => model.summary.removed += 1,
                Label::Released => model.summary.released += 1,
                Label::Regular => model.summary.regular += 1,
            }
            for p in &mut model.patterns {
                p.observe(account);
            }
        }
        for p in &model.patterns {
            let (points, rule) = p.evaluate(None);
            if let Some(rule) = rule {
                model.summary.rules.push(rule);
            } else if points != 0 {
                model
                    .summary
                    .weights
                    .push((Signal::ALL[p.mask.trailing_zeros() as usize], points));
            }
        }
        model.summary.rules.sort_by_key(|rule| rule.rank());
        model
            .summary
            .weights
            .sort_by_key(|&(signal, points)| (Reverse(points.abs()), signal));
        model
    }

    pub(crate) fn assess(&self, user: i64, signals: Signals) -> Assessment {
        let subject = self.accounts.get(&user);
        let mut result = Assessment::default();
        let (mut high, mut low) = (0, 0);
        for p in &self.patterns {
            if signals.yes & p.mask != p.mask {
                continue;
            }
            let (points, rule) = p.evaluate(subject);
            if let Some(rule) = rule
                && result.rule.is_none_or(|current| rule.rank() < current.rank())
            {
                result.rule = Some(rule);
            }
            high = high.max(points);
            low = low.min(points);
        }
        // Correlated evidence cannot accumulate. Allow the strongest contrary
        // observation to offset the strongest evidence in the other direction.
        result.points = high + low;
        result
    }

    pub(crate) fn summary(&self) -> Summary {
        self.summary.clone()
    }
}

#[cfg(test)]
mod tests;
