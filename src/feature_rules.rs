//! Learned episode predicates. This module has no message, moderation or Telegram dependencies.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;

use serde::Serialize;

pub(crate) const MIN_ACCOUNTS: usize = 5;
pub(crate) const MIN_BASELINE: usize = 20;
pub(crate) const MIN_TRUSTED: usize = 5;
pub(crate) const MIN_LIFT: f64 = 3.0;
pub(crate) const MAX_BASELINE_RATE: f64 = 0.02;
pub(crate) const PROPOSALS: usize = 3;
pub(crate) const DEFAULT_NEW_ACCOUNT_ID_CUTOFF: i64 = 8_000_000_000;

pub(crate) fn new_account(user_id: i64, cutoff: i64) -> bool {
    user_id >= cutoff
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Modifier,
    Anchor,
}

#[derive(Serialize)]
pub(crate) struct Predicate {
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
    kind: Kind,
    #[serde(skip)]
    weak: bool,
}

impl Predicate {
    const fn modifier(id: &'static str, label: &'static str) -> Self {
        Self {
            id,
            label,
            kind: Kind::Modifier,
            weak: false,
        }
    }

    const fn anchor(id: &'static str, label: &'static str, weak: bool) -> Self {
        Self {
            id,
            label,
            kind: Kind::Anchor,
            weak,
        }
    }
}

// The order is useful only for in-memory masks. Persistence uses the stable string IDs.
pub(crate) const PREDICATES: [Predicate; 20] = [
    Predicate::modifier("premium", "Premium"),
    Predicate::modifier("latin_name", "純拉丁字母姓名"),
    Predicate::modifier("styled_name", "特殊字體姓名"),
    Predicate::modifier("no_avatar", "沒有大頭貼"),
    Predicate::modifier("no_username", "沒有使用者名稱"),
    Predicate::modifier("has_bio", "有簡介"),
    Predicate::modifier("has_channel", "有個人頻道"),
    Predicate::anchor("bio_destination", "簡介含宣傳連結或帳號", false),
    Predicate::anchor("bio_confirmed", "簡介含已確認的宣傳連結或帳號", false),
    Predicate::anchor("bio_ad", "簡介含廣告詞彙", false),
    Predicate::anchor("bio_changed", "簡介曾變更", false),
    Predicate::anchor("channel_destination", "個人頻道含宣傳連結或帳號", false),
    Predicate::anchor("shared_avatar", "大頭貼與至少兩筆被踢紀錄相同", false),
    Predicate::anchor("quick_edit", "發文後 60 秒內編輯", true),
    Predicate::anchor("quick_leave", "發文後 60 秒內離群", false),
    Predicate::anchor("quick_first_post", "入群後 10 分鐘內首次發文", true),
    Predicate::anchor("profile_pointer", "引導查看個人檔案", false),
    Predicate::anchor("emoji_tail", "短訊息以連續表情符號結尾", true),
    Predicate::anchor("carrier", "名片、投票或地點訊息", false),
    Predicate::modifier("new_account", "新帳號"),
];

pub(crate) struct Facts {
    pub premium: Option<bool>,
    pub script: Option<String>,
    pub styled: Option<bool>,
    pub username: Option<bool>,
    pub photo_bucket: Option<String>,
    pub bio: Option<u8>,
    pub channel: Option<u8>,
    pub bio_confirmed: Option<bool>,
    pub bio_changed: Option<bool>,
    pub posted: bool,
    pub edit_bucket: Option<u8>,
    pub leave_bucket: Option<u8>,
    pub join_bucket: Option<u8>,
    pub flags: u8,
    pub approved: bool,
    pub joined_at: Option<i64>,
    pub clean: i64,
}

impl Facts {
    fn veteran(&self, now: i64) -> bool {
        self.joined_at.is_some_and(|at| at <= now.saturating_sub(30 * 86400))
    }

    pub(crate) fn trusted(&self, now: i64) -> bool {
        self.approved || self.veteran(now) || self.clean >= 3
    }

    pub(crate) fn cells(&self, now: i64, shared_avatar: Option<bool>, new_account: bool) -> Cells {
        use crate::learner_features::{
            BIO_AD, BIO_DEST, CARRIER, CHANNEL_DEST, EMOJI_TAIL, HAS_BIO, HAS_CHANNEL, POINTER,
        };
        let mut cells = Cells::new(!self.approved && !self.veteran(now) && self.clean == 0);
        let values: [_; PREDICATES.len()] = [
            self.premium,
            self.script
                .as_deref()
                .filter(|script| *script != "unknown")
                .map(|script| script == "latin_only"),
            self.styled,
            self.photo_bucket.as_deref().map(|bucket| bucket == "0"),
            self.username.map(|has| !has),
            self.bio.map(|bio| bio & HAS_BIO != 0),
            self.channel.map(|channel| channel & HAS_CHANNEL != 0),
            self.bio.map(|bio| bio & BIO_DEST != 0),
            self.bio_confirmed,
            self.bio.map(|bio| bio & BIO_AD != 0),
            self.bio_changed,
            self.channel.map(|channel| channel & CHANNEL_DEST != 0),
            shared_avatar,
            self.posted.then_some(self.edit_bucket == Some(1)),
            self.posted.then_some(self.leave_bucket == Some(1)),
            self.join_bucket.map(|bucket| bucket == 1),
            self.posted.then_some(self.flags & POINTER != 0),
            self.posted.then_some(self.flags & EMOJI_TAIL != 0),
            self.posted.then_some(self.flags & CARRIER != 0),
            Some(new_account),
        ];
        for (i, value) in values.into_iter().enumerate() {
            cells.set(i, value);
        }
        cells
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Conjunction {
    mask: u32,
    weak: bool,
}

impl Conjunction {
    fn new(mask: u32) -> Option<Self> {
        let mut members = PREDICATES.iter().enumerate().filter(|(i, _)| mask & (1 << i) != 0);
        if mask >> PREDICATES.len() != 0
            || !matches!(mask.count_ones(), 2 | 3)
            || !members.clone().any(|(_, p)| matches!(p.kind, Kind::Anchor))
        {
            return None;
        }
        Some(Self {
            mask,
            weak: members.any(|(_, p)| p.weak),
        })
    }

    pub(crate) fn parse(key: &str) -> Option<Self> {
        let mask = key.split('+').try_fold(0, |mask, id| {
            let bit = 1 << PREDICATES.iter().position(|p| p.id == id)?;
            (mask & bit == 0).then_some(mask | bit)
        })?;
        Self::new(mask)
    }

    fn parts(self) -> impl Iterator<Item = &'static Predicate> {
        PREDICATES
            .iter()
            .enumerate()
            .filter(move |(i, _)| self.mask & (1 << i) != 0)
            .map(|(_, p)| p)
    }

    pub(crate) fn key(self) -> String {
        self.parts().map(|p| p.id).collect::<Vec<_>>().join("+")
    }

    pub(crate) fn label(self) -> String {
        self.parts().map(|p| p.label).collect::<Vec<_>>().join(" ＋ ")
    }

    fn subset_of(self, other: Self) -> bool {
        self.mask & other.mask == self.mask
    }

    pub(crate) fn known(self, row: &Cells) -> bool {
        row.known & self.mask == self.mask
    }

    pub(crate) fn hits(self, row: &Cells) -> bool {
        row.yes & self.mask == self.mask && (!self.weak || row.weak_eligible)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(crate) struct Cells {
    known: u32,
    yes: u32,
    weak_eligible: bool,
}

impl Cells {
    fn new(weak_eligible: bool) -> Self {
        Self {
            weak_eligible,
            ..Self::default()
        }
    }

    pub(crate) fn set(&mut self, i: usize, value: Option<bool>) {
        if let Some(value) = value {
            self.known |= 1 << i;
            if value {
                self.yes |= 1 << i;
            }
        }
    }

    pub(crate) fn matches_mask(&self, mask: u32) -> Option<bool> {
        (self.known & mask == mask).then_some(self.yes & mask == mask)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Cohort {
    Positive,
    VerificationRejected { at: i64 },
    UnstartedTimeout { at: i64 },
    RaidJoin { at: i64 },
    Baseline,
    Trusted,
    Passer,
}

impl Cohort {
    fn gate_dedup_group(&self) -> Option<(u8, i64)> {
        match *self {
            Self::VerificationRejected { at } => Some((0, at)),
            Self::UnstartedTimeout { at } => Some((1, at)),
            Self::RaidJoin { at } => Some((2, at)),
            Self::Positive | Self::Baseline | Self::Trusted | Self::Passer => None,
        }
    }
}

pub(crate) struct Episode {
    pub chat: i64,
    pub user: i64,
    pub at: i64,
    pub cohort: Cohort,
    pub cells: Cells,
}

#[derive(Default, Serialize)]
pub(crate) struct EvidenceCounts {
    pub hits: usize,
    pub known: usize,
    pub days: usize,
    pub lift: f64,
    #[serde(skip)]
    pub chats: BTreeMap<i64, usize>,
}

impl EvidenceCounts {
    fn is_empty(&self) -> bool {
        self.known == 0
    }

    fn count(&mut self, row: &Episode, hit: bool, days: &mut HashSet<i64>) {
        self.known += 1;
        if hit {
            self.hits += 1;
            days.insert(row.at.div_euclid(crate::learner_features::DAY));
            *self.chats.entry(row.chat).or_default() += 1;
        }
    }
}

#[derive(Default, Serialize)]
pub(crate) struct Counts {
    pub positive_hits: usize,
    pub positive_known: usize,
    pub accounts: usize,
    pub positive_days: usize,
    pub baseline_hits: usize,
    pub baseline_known: usize,
    pub trusted_hits: usize,
    pub trusted_known: usize,
    pub lift: f64,
    #[serde(skip_serializing_if = "EvidenceCounts::is_empty")]
    pub verification: EvidenceCounts,
    #[serde(skip_serializing_if = "EvidenceCounts::is_empty")]
    pub unstarted_timeout: EvidenceCounts,
    #[serde(skip_serializing_if = "EvidenceCounts::is_empty")]
    pub raid_join: EvidenceCounts,
    #[serde(skip)]
    pub chats: BTreeMap<i64, (usize, usize, usize)>,
}

impl Counts {
    fn qualification(&self) -> ([bool; 7], [Option<f64>; 4]) {
        let moderator = self.accounts >= MIN_ACCOUNTS && self.positive_days >= 2;
        let evidence = [&self.verification, &self.unstarted_timeout, &self.raid_join];
        let [verification, timeout, raid] = evidence.map(|counts| counts.hits >= MIN_ACCOUNTS && counts.days >= 2);
        let lifts = [
            (moderator && self.lift >= MIN_LIFT).then_some(self.lift),
            (verification && self.verification.lift >= MIN_LIFT).then_some(self.verification.lift),
            (timeout && self.unstarted_timeout.lift >= MIN_LIFT).then_some(self.unstarted_timeout.lift),
            (raid && self.raid_join.lift >= MIN_LIFT).then_some(self.raid_join.lift),
        ];
        let gates = [
            true,
            moderator || verification || timeout || raid,
            self.baseline_known >= MIN_BASELINE,
            self.trusted_known >= MIN_TRUSTED,
            lifts.iter().any(Option::is_some),
            self.trusted_hits == 0,
            (self.baseline_hits as f64) < MAX_BASELINE_RATE * self.baseline_known as f64,
        ];
        (gates, lifts)
    }
}

pub(crate) struct Candidate {
    pub rule: Conjunction,
    pub counts: Counts,
}

pub(crate) struct Proposal {
    pub candidate: Candidate,
    pub rationale: String,
}

#[derive(Default)]
pub(crate) struct Diagnostics {
    positive_episodes: usize,
    positive_accounts: usize,
    verification_accounts: usize,
    max_baseline: usize,
    max_trusted: usize,
    gates: [usize; 9],
    pub api: Option<String>,
}

impl Diagnostics {
    pub(crate) fn append(&self, text: &mut String) {
        let [
            total,
            support,
            baseline,
            trusted,
            lift,
            no_trusted_hits,
            rate,
            unique,
            nonredundant,
        ] = self.gates;
        let _ = write!(
            text,
            "\n\n特徵規則診斷\n有已知特徵的被踢紀錄 {} 筆、{} 人，反覆驗證失敗 {} 人\n每類各自需命中至少 {MIN_ACCOUNTS} 人，分布於至少 2 天\n單一組合最多涵蓋：已知一般 {} 筆（至少 {MIN_BASELINE} 筆）、已知可信任 {} 筆（至少 {MIN_TRUSTED} 筆）\n逐關通過的組合：列舉 {total}、人數與天數達標 {support}、一般分母 {baseline}、可信任分母 {trusted}、提升倍數 {lift}、可信任零命中 {no_trusted_hits}、一般命中率 {rate}、去除既有規則 {unique}、移除多餘組合 {nonredundant}",
            self.positive_episodes,
            self.positive_accounts,
            self.verification_accounts,
            self.max_baseline,
            self.max_trusted
        );
        if let Some(api) = &self.api {
            let _ = write!(text, "\n特徵提案 API：{api}");
        }
    }
}

fn measure(rule: Conjunction, episodes: &[Episode]) -> Counts {
    let mut counts = Counts::default();
    let mut accounts = HashSet::new();
    let mut days = HashSet::new();
    let mut verification_days = HashSet::new();
    let mut unstarted_days = HashSet::new();
    let mut raid_days = HashSet::new();
    let mut known_controls = HashMap::<i64, &Episode>::new();
    let control_order = |row: &Episode| (row.at, row.cohort == Cohort::Passer, row.chat);
    for row in episodes.iter().filter(|row| rule.known(&row.cells)) {
        let hit = rule.hits(&row.cells);
        match row.cohort {
            Cohort::Positive => {
                counts.positive_known += 1;
                if hit {
                    counts.positive_hits += 1;
                    accounts.insert(row.user);
                    days.insert(row.at.div_euclid(crate::learner_features::DAY));
                    counts.chats.entry(row.chat).or_default().0 += 1;
                }
            }
            Cohort::VerificationRejected { .. } => {
                counts.verification.count(row, hit, &mut verification_days);
            }
            Cohort::UnstartedTimeout { .. } => {
                counts.unstarted_timeout.count(row, hit, &mut unstarted_days);
            }
            Cohort::RaidJoin { .. } => {
                counts.raid_join.count(row, hit, &mut raid_days);
            }
            Cohort::Baseline => {
                counts.baseline_known += 1;
                counts.baseline_hits += usize::from(hit);
                counts.chats.entry(row.chat).or_default().1 += usize::from(hit);
            }
            Cohort::Trusted | Cohort::Passer => {
                known_controls
                    .entry(row.user)
                    .and_modify(|previous| {
                        if control_order(row) >= control_order(previous) {
                            *previous = row;
                        }
                    })
                    .or_insert(row);
            }
        }
    }
    counts.trusted_known = known_controls.len();
    for row in known_controls.into_values().filter(|row| rule.hits(&row.cells)) {
        counts.trusted_hits += 1;
        counts.chats.entry(row.chat).or_default().2 += 1;
    }
    counts.accounts = accounts.len();
    counts.positive_days = days.len();
    counts.verification.days = verification_days.len();
    counts.unstarted_timeout.days = unstarted_days.len();
    counts.raid_join.days = raid_days.len();
    let baseline_frequency = smoothed_frequency(counts.baseline_hits, counts.baseline_known);
    if counts.positive_known > 0 {
        counts.lift = smoothed_frequency(counts.positive_hits, counts.positive_known) / baseline_frequency;
    }
    for evidence in [
        &mut counts.verification,
        &mut counts.unstarted_timeout,
        &mut counts.raid_join,
    ] {
        if !evidence.is_empty() {
            evidence.lift = smoothed_frequency(evidence.hits, evidence.known) / baseline_frequency;
        }
    }
    counts
}

pub(crate) fn smoothed_frequency(hits: usize, known: usize) -> f64 {
    (hits as f64 + 0.5) / (known as f64 + 1.0)
}

pub(crate) fn dedup_gate_evidence(episodes: Vec<Episode>) -> Vec<Episode> {
    // Gate evidence uses one latest episode per account and group. Controls are selected per conjunction.
    let mut latest = BTreeMap::new();
    for (index, row) in episodes.iter().enumerate() {
        if let Some((group, at)) = row.cohort.gate_dedup_group() {
            let current = (at, row.chat, index);
            latest
                .entry((row.user, group))
                .and_modify(|previous| *previous = current.max(*previous))
                .or_insert(current);
        }
    }
    episodes
        .into_iter()
        .enumerate()
        .filter(|(index, row)| {
            row.cohort
                .gate_dedup_group()
                .is_none_or(|(group, _)| latest[&(row.user, group)].2 == *index)
        })
        .map(|(_, row)| row)
        .collect()
}

pub(crate) fn still_supported(rule: Conjunction, episodes: &[Episode]) -> bool {
    measure(rule, episodes).qualification().0.into_iter().all(|ok| ok)
}

pub(crate) fn mine(episodes: Vec<Episode>, existing: HashSet<String>) -> (Vec<Candidate>, Diagnostics) {
    let episodes = dedup_gate_evidence(episodes);
    let known_positive = episodes
        .iter()
        .filter(|row| row.cohort == Cohort::Positive && row.cells.known != 0);
    let mut info = Diagnostics {
        positive_episodes: known_positive.clone().count(),
        positive_accounts: known_positive.map(|row| row.user).collect::<HashSet<_>>().len(),
        verification_accounts: episodes
            .iter()
            .filter(|row| matches!(row.cohort, Cohort::VerificationRejected { .. }) && row.cells.known != 0)
            .count(),
        ..Default::default()
    };
    let mut measured = Vec::new();
    for i in 0..PREDICATES.len() {
        for j in i + 1..PREDICATES.len() {
            let pair = (1 << i) | (1 << j);
            for mask in std::iter::once(pair).chain((j + 1..PREDICATES.len()).map(|k| pair | (1 << k))) {
                if let Some(rule) = Conjunction::new(mask) {
                    measured.push(Candidate {
                        rule,
                        counts: measure(rule, &episodes),
                    });
                }
            }
        }
    }
    let mut pairs = BTreeMap::new();
    let eligible: Vec<_> = measured
        .into_iter()
        .filter_map(|candidate| {
            let rule = candidate.rule;
            let c = &candidate.counts;
            info.max_baseline = info.max_baseline.max(c.baseline_known);
            info.max_trusted = info.max_trusted.max(c.trusted_known);
            let (statistical_gates, lifts) = c.qualification();
            let qualified = statistical_gates.into_iter().all(|ok| ok);
            if qualified && rule.mask.count_ones() == 2 {
                pairs.insert(rule.mask, (lifts, c.baseline_hits));
            }
            let unique = qualified && !existing.contains(&rule.key());
            let passed = statistical_gates.into_iter().chain([unique]);
            for (count, _) in info.gates.iter_mut().zip(passed.take_while(|&ok| ok)) {
                *count += 1;
            }
            unique.then_some((candidate, lifts))
        })
        .collect();
    let candidates: Vec<_> = eligible
        .into_iter()
        .filter_map(|(candidate, lifts)| {
            let mask = candidate.rule.mask;
            if mask.count_ones() == 2 {
                return Some(candidate);
            }
            let subsets = (0..PREDICATES.len())
                .filter(|i| mask & (1 << i) != 0)
                .filter_map(|i| pairs.get(&(mask ^ (1 << i))))
                .filter(|&&(_, baseline_hits)| candidate.counts.baseline_hits >= baseline_hits);
            let nonredundant = lifts.into_iter().enumerate().any(|(cohort, lift)| {
                lift.is_some_and(|lift| {
                    !subsets
                        .clone()
                        .any(|(pair_lifts, _)| pair_lifts[cohort].is_some_and(|pair_lift| pair_lift >= lift))
                })
            });
            nonredundant.then_some(candidate)
        })
        .collect();
    info.gates[8] = candidates.len();
    (candidates, info)
}

pub(crate) fn select(candidates: Vec<Candidate>, choices: Vec<(String, String)>) -> Vec<Proposal> {
    let mut candidates: BTreeMap<_, _> = candidates.into_iter().map(|c| (c.rule.key(), c)).collect();
    let mut selected: Vec<Proposal> = Vec::new();
    for (key, rationale) in choices {
        let Some(candidate) = candidates.remove(&key) else {
            continue;
        };
        if selected.iter().any(|other| {
            let other = other.candidate.rule;
            candidate.rule.subset_of(other) || other.subset_of(candidate.rule)
        }) {
            continue;
        }
        selected.push(Proposal {
            candidate,
            rationale: rationale.chars().take(120).collect(),
        });
        if selected.len() == PROPOSALS {
            break;
        }
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learner_features::DAY;

    fn row(cohort: Cohort, user: i64, day: i64, values: &[(&str, bool)], eligible: bool) -> Episode {
        let mut cells = Cells::new(eligible);
        for (id, value) in values {
            cells.set(PREDICATES.iter().position(|p| p.id == *id).unwrap(), Some(*value));
        }
        Episode {
            chat: -1 - (user % 2),
            user,
            at: day * DAY,
            cohort,
            cells,
        }
    }

    #[test]
    fn feature_invariant_rejects_modifier_only_and_requires_weak_eligibility() {
        for mask in 0..(1 << 7) {
            assert!(Conjunction::new(mask).is_none());
        }
        for anchor in ["quick_edit", "quick_first_post", "emoji_tail"] {
            let rule = Conjunction::parse(&format!("premium+{anchor}")).unwrap();
            for eligible in [false, true] {
                let episode = row(Cohort::Positive, 1, 1, &[("premium", true), (anchor, true)], eligible);
                assert!(rule.known(&episode.cells));
                assert_eq!(rule.hits(&episode.cells), eligible);
            }
        }
        let rule = Conjunction::parse("premium+profile_pointer").unwrap();
        let episode = row(
            Cohort::Trusted,
            1,
            1,
            &[("premium", true), ("profile_pointer", true)],
            false,
        );
        assert!(rule.hits(&episode.cells));
        assert!(Conjunction::parse("premium+profile_pointer+profile_pointer").is_none());
    }

    fn fixture(baseline: i64, trusted: i64, trusted_hit: bool, one_day: bool) -> Vec<Episode> {
        let mut data = Vec::new();
        for i in 1..=6 {
            data.push(row(
                Cohort::Positive,
                i,
                if one_day { 1 } else { i % 2 },
                &[("premium", true), ("bio_destination", i < 6), ("styled_name", true)],
                true,
            ));
        }
        for i in 0..baseline {
            data.push(row(
                Cohort::Baseline,
                100 + i,
                1,
                &[("premium", true), ("bio_destination", false), ("styled_name", true)],
                true,
            ));
        }
        for i in 0..trusted {
            data.push(row(
                Cohort::Trusted,
                200 + i,
                1,
                &[
                    ("premium", true),
                    ("bio_destination", trusted_hit && i == 0),
                    ("styled_name", true),
                ],
                false,
            ));
        }
        for i in 0..95 {
            for cohort in [Cohort::Positive, Cohort::Baseline, Cohort::Trusted] {
                data.push(row(cohort, 500 + i, 1, &[("premium", true)], true));
            }
        }
        data
    }

    #[test]
    fn feature_mining_uses_known_cells_exact_lift_control_floors_and_trusted_veto() {
        let key = "premium+bio_destination";
        let (candidates, report) = mine(fixture(20, 5, false, false), HashSet::new());
        let counts = &candidates.iter().find(|c| c.rule.key() == key).unwrap().counts;
        assert_eq!(
            (
                counts.positive_hits,
                counts.positive_known,
                counts.accounts,
                counts.positive_days
            ),
            (5, 6, 5, 2)
        );
        assert_eq!(
            (
                counts.baseline_hits,
                counts.baseline_known,
                counts.trusted_hits,
                counts.trusted_known
            ),
            (0, 20, 0, 5)
        );
        assert!((counts.lift - (5.5 / 7.0) / (0.5 / 21.0)).abs() < 1e-12);
        assert_eq!(counts.chats.values().map(|(p, _, _)| p).sum::<usize>(), 5);
        assert_eq!((report.max_baseline, report.max_trusted), (20, 5));
        for data in [
            fixture(19, 5, false, false),
            fixture(20, 4, false, false),
            fixture(20, 5, true, false),
            fixture(20, 5, false, true),
        ] {
            assert!(mine(data, HashSet::new()).0.is_empty());
        }
        for (baseline, allowed) in [(50, false), (51, true)] {
            let mut data = fixture(baseline, 5, false, false);
            // Replace one known control with a hit so 1/50 is exactly the cutoff.
            data[6] = row(
                Cohort::Baseline,
                100,
                1,
                &[("premium", true), ("bio_destination", true), ("styled_name", true)],
                true,
            );
            let found = mine(data, HashSet::new())
                .0
                .iter()
                .any(|candidate| candidate.rule.key() == key);
            assert_eq!(found, allowed);
        }
        let (candidates, _) = mine(fixture(20, 5, false, false), HashSet::from([key.into()]));
        assert!(!candidates.iter().any(|c| c.rule.key() == key));
    }

    #[test]
    fn feature_mining_trims_redundant_superset_and_requires_distinct_accounts() {
        let (candidates, _) = mine(fixture(20, 5, false, false), HashSet::new());
        assert_eq!(candidates.len(), 2);
        assert!(candidates.iter().all(|c| c.rule.mask.count_ones() == 2));
        let mut repeated = fixture(20, 5, false, false);
        for row in repeated.iter_mut().filter(|r| r.cohort == Cohort::Positive) {
            row.user = 1;
        }
        assert!(mine(repeated, HashSet::new()).0.is_empty());
    }

    #[test]
    fn passers_share_the_trusted_floor_and_veto_without_changing_baseline_lift() {
        let rule = Conjunction::parse("premium+bio_destination").unwrap();
        let clean = [("premium", true), ("bio_destination", false)];
        let hit = [("premium", true), ("bio_destination", true)];
        let mut episodes = fixture(20, 4, false, false);
        let mut passer = row(Cohort::Passer, 200, 2, &clean, false);
        passer.chat = -3;
        episodes.push(passer);
        episodes.push(row(Cohort::Passer, 204, 2, &[("premium", true)], false));
        let counts = measure(rule, &episodes);
        assert_eq!(
            (counts.baseline_hits, counts.baseline_known, counts.trusted_known),
            (0, 20, 4)
        );
        assert!(!still_supported(rule, &episodes));

        episodes.push(row(Cohort::Passer, 204, 3, &clean, false));
        assert!(still_supported(rule, &episodes));
        assert_eq!(measure(rule, &episodes).lift, counts.lift);

        episodes.push(row(Cohort::Passer, 204, 4, &hit, false));
        let counts = measure(rule, &episodes);
        assert_eq!((counts.trusted_hits, counts.trusted_known), (1, 5));
        assert!(!still_supported(rule, &episodes));

        episodes.push(row(Cohort::Trusted, 204, 5, &clean, false));
        assert!(still_supported(rule, &episodes));

        episodes.push(row(Cohort::Trusted, 200, 6, &hit, false));
        let counts = measure(rule, &episodes);
        assert_eq!((counts.trusted_hits, counts.trusted_known), (1, 5));
        assert!(!still_supported(rule, &episodes));
    }

    #[test]
    fn an_older_known_control_keeps_its_veto_when_the_latest_episode_is_unknown() {
        let rule = Conjunction::parse("premium+bio_destination").unwrap();
        let other_rule = Conjunction::parse("premium+profile_pointer").unwrap();
        for passed in [false, true] {
            let cohort = || if passed { Cohort::Passer } else { Cohort::Trusted };
            let mut known = row(
                cohort(),
                1_000_001,
                1,
                &[("premium", true), ("bio_destination", true)],
                false,
            );
            known.chat = -1001234567890;
            let mut unknown = row(
                cohort(),
                known.user,
                2,
                &[("premium", true), ("styled_name", true), ("profile_pointer", true)],
                false,
            );
            unknown.chat = -1001234567891;
            let controls = [unknown, known];
            let counts = measure(rule, &controls);
            assert_eq!((counts.trusted_hits, counts.trusted_known), (1, 1));
            assert_eq!(counts.chats[&-1001234567890].2, 1);
            let counts = measure(other_rule, &controls);
            assert_eq!((counts.trusted_hits, counts.trusted_known), (1, 1));
            assert_eq!(counts.chats[&-1001234567891].2, 1);

            let mut episodes = fixture(20, 5, false, false);
            episodes.extend(controls);
            assert!(
                !mine(episodes, HashSet::new())
                    .0
                    .iter()
                    .any(|candidate| candidate.rule == rule)
            );
        }
    }

    #[test]
    fn new_account_modifier_accepts_the_cutoff_and_still_requires_an_anchor() {
        let cutoff = DEFAULT_NEW_ACCOUNT_ID_CUTOFF;
        assert!(!new_account(cutoff - 1, cutoff));
        assert!(new_account(cutoff, cutoff));
        assert!(new_account(cutoff + 1, cutoff));
        assert!(Conjunction::parse("premium+new_account").is_none());
        assert!(Conjunction::parse("new_account+bio_destination").is_some());
    }

    #[test]
    fn feature_mining_preserves_qualified_triple_when_trusted_hits_veto_its_subsets() {
        let triple = "premium+styled_name+bio_destination";
        for verification in [false, true] {
            let mut episodes = fixture(20, 5, false, false);
            for episode in &mut episodes {
                if verification && episode.cohort == Cohort::Positive {
                    episode.cohort = Cohort::VerificationRejected { at: episode.at };
                }
                if matches!(episode.user, 200 | 201) {
                    *episode = row(
                        Cohort::Trusted,
                        episode.user,
                        episode.at.div_euclid(DAY),
                        &[
                            ("premium", episode.user == 200),
                            ("styled_name", episode.user == 201),
                            ("bio_destination", true),
                        ],
                        false,
                    );
                }
            }
            let (candidates, _) = mine(episodes, HashSet::new());
            let keys: Vec<_> = candidates.iter().map(|candidate| candidate.rule.key()).collect();
            assert_eq!(keys, [triple]);
        }
    }

    #[test]
    fn verification_support_has_independent_gates_and_one_episode_per_account() {
        let data = |trusted_hit| {
            let mut data = fixture(20, 5, trusted_hit, false);
            for row in data.iter_mut().filter(|r| r.cohort == Cohort::Positive) {
                row.cohort = Cohort::VerificationRejected { at: row.at + 1 };
            }
            let mut duplicate = row(
                Cohort::VerificationRejected { at: -DAY },
                1,
                -1,
                &[("premium", true), ("bio_destination", true)],
                true,
            );
            duplicate.chat = -77;
            data.push(duplicate);
            data
        };
        let (candidates, report) = mine(data(false), HashSet::new());
        let candidate = candidates
            .iter()
            .find(|c| c.rule.key() == "premium+bio_destination")
            .unwrap();
        let counts = &candidate.counts;
        assert_eq!(
            (
                counts.accounts,
                counts.positive_hits,
                counts.positive_known,
                counts.lift
            ),
            (0, 0, 0, 0.0)
        );
        assert_eq!(
            (
                counts.verification.hits,
                counts.verification.known,
                counts.verification.days
            ),
            (5, 6, 2)
        );
        assert!((counts.verification.lift - (5.5 / 7.0) / (0.5 / 21.0)).abs() < 1e-12);
        assert_eq!(counts.verification.chats.values().sum::<usize>(), 5);
        assert!(!counts.verification.chats.contains_key(&-77));
        assert_eq!((report.positive_accounts, report.verification_accounts), (0, 101));
        assert!(mine(data(true), HashSet::new()).0.is_empty());

        let mut mixed = data(false);
        for row in mixed.iter_mut().filter(|r| r.user == 4 || r.user == 5) {
            row.cohort = Cohort::Positive;
        }
        assert!(mine(mixed, HashSet::new()).0.is_empty());
    }
}
