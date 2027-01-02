//! Transient, per-group evidence for the incoming display name only.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::{normalize, visible};
use crate::learner_features::DAY;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Profile {
    pub username: bool,
    pub photos: u8,
    pub bio: u8,
}

pub(crate) struct Example {
    pub user: i64,
    pub name: String,
    pub profile: Option<Profile>,
    pub removed_at: Option<i64>,
    pub trusted: bool,
    pub control: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Fragment,
    Shape,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Match {
    pub kind: Kind,
    pub accounts: usize,
    pub days: usize,
}

// A single uppercase block, or two or three words in one script. Zeroes
// preserve the word count, and the lengths distinguish word order.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Shape {
    script: usize,
    lengths: [u8; 3],
    casing: [Case; 3],
}

impl Shape {
    fn word_count(self) -> usize {
        self.lengths.into_iter().filter(|&n| n != 0).count()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Upper,
    Lower,
    Title,
    Mixed,
    Uncased,
}

fn shape(name: &str) -> Option<Shape> {
    static SCRIPTS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            "Latin",
            "Cyrillic",
            "Greek",
            "Arabic",
            "Hebrew",
            "Armenian",
            "Georgian",
            "Devanagari",
            "Thai",
            "Bengali",
            "Hangul",
            "Katakana",
            "Hiragana",
        ]
        .map(|script| Regex::new(&format!(r"^\p{{{script}}}+$")).unwrap())
        .into()
    });
    let name = visible(name);
    if name.chars().any(char::is_numeric) {
        return None;
    }
    let mut lengths = [0; 3];
    let mut casing = [Case::Uncased; 3];
    let mut letters = String::new();
    let words = name.split(|c: char| !c.is_alphabetic()).filter(|word| !word.is_empty());
    for (i, word) in words.enumerate() {
        *lengths.get_mut(i)? = match word.chars().count() {
            2..=4 => 1,
            5..=8 => 2,
            9..=16 => 3,
            _ => return None,
        };
        casing[i] = if word.chars().all(char::is_uppercase) {
            Case::Upper
        } else if word.chars().all(char::is_lowercase) {
            Case::Lower
        } else if word.starts_with(char::is_uppercase) && word.chars().skip(1).all(char::is_lowercase) {
            Case::Title
        } else if word.chars().any(|c| c.is_uppercase() || c.is_lowercase()) {
            Case::Mixed
        } else {
            Case::Uncased
        };
        letters.push_str(word);
    }
    if lengths[1] == 0 && (letters.chars().count() < 6 || casing[0] != Case::Upper) {
        return None;
    }
    let script = SCRIPTS.iter().position(|script| script.is_match(&letters))?;
    Some(Shape {
        script,
        lengths,
        casing,
    })
}

pub(crate) fn has_shape(name: &str) -> bool {
    shape(name).is_some()
}

// Skip rebuilding the group's history when neither matcher could use this name.
pub(crate) fn can_match(name: &str) -> bool {
    let folded = normalize(name);
    !fragments(&folded, &dense(&folded)).is_empty() || has_shape(name)
}

fn dense(folded: &str) -> String {
    folded.chars().filter(|c| c.is_alphanumeric()).collect()
}

// Only a few fixed widths. Long names contribute both ends, never a quadratic
// list of all substrings. Keep serial numbers in full-name diversity only.
fn fragments<'a>(folded: &'a str, name: &'a str) -> Vec<&'a str> {
    static HAN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{Han}{2,4}$").unwrap());
    let mut parts = Vec::new();
    let mut offsets: Vec<_> = name.char_indices().map(|(i, _)| i).collect();
    let n = offsets.len();
    offsets.push(name.len());
    for i in (0..n.min(16)).chain(n.saturating_sub(16).max(16)..n) {
        for width in 2..=4.min(n - i) {
            let part = &name[offsets[i]..offsets[i + width]];
            if HAN.is_match(part) {
                parts.push(part);
            }
        }
    }
    for width in [6, 7, 8, 10, 12] {
        if n >= width {
            parts.extend([&name[..offsets[width]], &name[offsets[n - width]..]]);
        }
    }
    parts.extend(
        [folded, name]
            .into_iter()
            .flat_map(|s| s.split(|c: char| !c.is_alphabetic()))
            .filter(|word| word.chars().count() >= 6)
            .take(8),
    );
    parts.retain(|part| {
        let mut chars = part.chars();
        let first = chars.next().unwrap();
        part.chars().all(char::is_alphabetic) && chars.any(|c| c != first)
    });
    parts.sort_unstable();
    parts.dedup();
    parts
}

struct Vote {
    name: String,
    day: i64,
    same_shape: bool,
}

fn support<'a>(kind: Kind, votes: impl Iterator<Item = &'a Vote>) -> Option<Match> {
    let (min_accounts, min_names, min_days) = match kind {
        Kind::Fragment => (5, 3, 2),
        Kind::Shape => (10, 5, 3),
    };
    let mut accounts = 0;
    let mut names = HashSet::new();
    let mut days = HashSet::new();
    for vote in votes {
        accounts += 1;
        names.insert(&vote.name);
        days.insert(vote.day);
    }
    (accounts >= min_accounts && names.len() >= min_names && days.len() >= min_days).then_some(Match {
        kind,
        accounts,
        days: days.len(),
    })
}

fn shared_letters(a: impl Iterator<Item = char>, b: impl Iterator<Item = char>) -> usize {
    a.zip(b)
        .take_while(|(x, y)| x == y && x.is_alphabetic())
        .map(|(x, _)| x.len_utf8())
        .sum()
}

// A short seed must carry its entire shared context. For example, if every
// removal ends in the same four letters, their last two alone prove nothing.
fn fragment(seed: &str, full: &str, votes: &[Vote], negatives: &[String]) -> Option<Match> {
    let mut hits = votes.iter().filter_map(|v| Some((v, v.name.split_once(seed)?)));
    let (first, (before, after)) = hits.next()?;
    let (mut left, mut right) = (before, after);
    let mut matching = vec![first];
    for (vote, (a, b)) in hits {
        left = &left[left.len() - shared_letters(left.chars().rev(), a.chars().rev())..];
        right = &right[..shared_letters(right.chars(), b.chars())];
        matching.push(vote);
    }
    if matching.len() < 5 {
        return None;
    }
    let phrase = &first.name[before.len() - left.len()..before.len() + seed.len() + right.len()];
    if !full.contains(phrase) || negatives.iter().any(|other| other.contains(phrase)) {
        return None;
    }
    let position = |name: &str| {
        if name == phrase {
            3
        } else if name.starts_with(phrase) {
            0
        } else if name.ends_with(phrase) {
            1
        } else {
            2
        }
    };
    let mut counts = [0; 4];
    for v in &matching {
        counts[position(&v.name)] += 1;
    }
    // One outlier cannot turn a fixed suffix into a free-floating fragment.
    let requested = position(full);
    let mixed = counts[requested] >= 2 && counts.iter().filter(|&&n| n >= 2).count() >= 2;
    support(
        Kind::Fragment,
        matching.into_iter().filter(|v| mixed || position(&v.name) == requested),
    )
}

pub(crate) fn learn(name: &str, profile: Option<Profile>, examples: &[Example]) -> Option<Match> {
    let folded = normalize(name);
    let full = dense(&folded);
    let parts = fragments(&folded, &full);
    let mut target = profile.and_then(|_| shape(name));
    let mut controls = HashSet::new();
    let mut trusted = HashSet::new();
    let mut sampled = HashSet::new();
    let mut comparable_control = false;
    let mut vetoed = HashSet::new();
    let mut negatives = Vec::new();
    let mut first = HashMap::<i64, &Example>::new();
    for e in examples {
        if parts.is_empty() && target.is_none() {
            return None;
        }
        if e.removed_at.is_some() {
            // Each day counted must introduce a distinct account, even on
            // the final day. Repeated removals never extend the date span.
            let prev = first.entry(e.user).or_insert(e);
            if e.removed_at < prev.removed_at {
                *prev = e;
            }
            continue;
        }
        vetoed.insert(e.user);
        if let Some(wanted) = target
            && (e.profile.is_none() || e.profile == profile)
            && let Some(actual) = shape(&e.name)
        {
            if actual == wanted {
                target = None;
            } else if e.control
                && e.profile.is_some()
                && actual.script == wanted.script
                && actual.word_count() == wanted.word_count()
            {
                comparable_control = true;
            }
        }
        if e.control {
            controls.insert(e.user);
            if e.trusted {
                trusted.insert(e.user);
            }
            // Older names without profiles still count towards name coverage.
            if target.is_some() && e.profile.is_some() {
                sampled.insert(e.user);
            }
        }
        negatives.push(dense(&normalize(&e.name)));
    }
    if controls.len() < 20 || trusted.len() < 5 {
        return None;
    }
    let use_shape = target.is_some() && sampled.len() >= 10 && comparable_control;
    let votes: Vec<_> = first
        .into_values()
        .filter(|e| !vetoed.contains(&e.user))
        .map(|e| Vote {
            name: dense(&normalize(&e.name)),
            day: e.removed_at.unwrap().div_euclid(DAY),
            same_shape: use_shape && e.profile == profile && shape(&e.name) == target,
        })
        .collect();
    parts
        .iter()
        .filter_map(|part| fragment(part, &full, &votes, &negatives))
        .max_by_key(|hit| (hit.accounts, hit.days))
        .or_else(|| support(Kind::Shape, votes.iter().filter(|v| v.same_shape)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROFILE: Profile = Profile {
        username: true,
        photos: 0,
        bio: 1,
    };
    const HAN: [&str; 5] = ["奇雲甲", "乙奇云", "丙·奇雲·２", "奇\u{200b}云丁", "戊奇 雲己"];
    const WORDS: [&str; 10] = [
        "Alphe Brava",
        "Cedra Dorin",
        "Emila Floru",
        "Gavio Helia",
        "Ivara Junoq",
        "Kalen Luria",
        "Monet Nivar",
        "Olive Petru",
        "Quina Rovel",
        "Silvia Tamir",
    ];

    fn fixture(names: &[&str]) -> Vec<Example> {
        let mut examples: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(i, name)| Example {
                user: i as i64,
                name: name.to_string(),
                profile: Some(PROFILE),
                removed_at: Some((i as i64 % 3) * DAY),
                trusted: false,
                control: false,
            })
            .collect();
        examples.extend((0..20).map(|i| Example {
            user: 100 + i,
            name: format!("青鳥{i}"),
            profile: Some(PROFILE),
            removed_at: None,
            trusted: i < 5,
            control: true,
        }));
        examples
    }

    #[test]
    fn names_without_a_candidate_do_not_need_a_history_lookup() {
        for name in ["", "12345678", "小", "Eli", "Mika"] {
            assert!(!can_match(name));
        }
        for name in ["森林", "Al Bo", "Лазурит", "Ｚｅｒｖｏｘ"] {
            assert!(can_match(name));
        }
    }

    #[test]
    fn folded_interior_han_pair_learns_without_profiles_or_a_vocabulary() {
        let mut examples = fixture(&HAN);
        for e in &mut examples {
            e.profile = None;
        }
        assert_eq!(
            learn("Ａ奇☆云９", None, &examples),
            Some(Match {
                kind: Kind::Fragment,
                accounts: 5,
                days: 3
            })
        );
        assert_eq!(learn("Ａ奇９", None, &examples), None);
        assert_eq!(learn("奇雲", None, &examples), None);
        examples[0].name = "天空".into();
        assert_eq!(learn("Ａ奇云９", None, &examples), None);
    }

    #[test]
    fn mixed_edges_do_not_teach_a_standalone_or_unseen_middle_position() {
        let examples = fixture(&["奇雲甲", "奇雲乙", "奇雲丙", "丁奇雲", "戊奇雲"]);
        for incoming in ["奇雲庚", "辛奇雲"] {
            assert!(learn(incoming, None, &examples).is_some());
        }
        for incoming in ["奇雲", "庚奇雲辛"] {
            assert_eq!(learn(incoming, None, &examples), None);
        }
        let interior = fixture(&["甲奇雲一", "乙奇雲二", "丙奇雲三", "丁奇雲四", "戊奇雲五"]);
        assert!(learn("庚奇雲辛", None, &interior).is_some());
        assert_eq!(learn("奇雲", None, &interior), None);
    }

    #[test]
    fn one_fixed_suffix_does_not_teach_its_parts_or_a_different_position() {
        let mut examples = fixture(&["甲雲帆書院", "乙雲帆書院", "丙雲帆書院", "丁雲帆書院", "戊雲帆書院"]);
        examples[5].name = "其他書院".into();
        assert!(learn("彩虹云·帆书院", None, &examples).is_some());
        examples[5].name = "青鳥".into();
        for incoming in ["彩虹書院", "書院小組", "雲帆書院", "雲帆書院小組", "彩虹雲帆書"] {
            assert_eq!(learn(incoming, None, &examples), None);
        }
    }

    #[test]
    fn joined_foreign_affixes_keep_their_position_and_full_common_spelling() {
        let prefixes = fixture(&["ZervoxA", "ZervoxB", "ZervoxC", "ZervoxD", "ZervoxE"]);
        assert!(learn("ZervoxBlue", None, &prefixes).is_some());
        assert_eq!(learn("Zervox", None, &prefixes), None);
        assert_eq!(learn("BlueZervox", None, &prefixes), None);
        let suffixes = fixture(&["ACobalta", "BCobalta", "CCobalta", "DCobalta", "ECobalta"]);
        assert!(learn("BlueCobalta", None, &suffixes).is_some());
        assert_eq!(learn("BlueObalta", None, &suffixes), None);
        assert_eq!(learn("CobaltaBlue", None, &suffixes), None);
    }

    #[test]
    fn foreign_fragments_ignore_case_symbols_and_serials_but_skip_short_stems() {
        for (part, incoming) in [
            ("Cobalta", "Ｃo·BＡLTA７"),
            ("Лазурит", "Ла☆ЗУРИт-42"),
            ("AlphaNova", "alphanovaSky"),
            ("Ωκεανός", "ΩΚΕΑΝΌΣ 7"),
        ] {
            let mut examples = fixture(&HAN);
            for (i, e) in examples[..5].iter_mut().enumerate() {
                e.name = format!("{part}{i}");
            }
            assert_eq!(learn(incoming, None, &examples).unwrap().kind, Kind::Fragment);
        }
        let examples = fixture(&["Alice A", "Alice B", "Alice C", "Alice D", "Alice E"]);
        assert_eq!(learn("Alice Smith", Some(PROFILE), &examples), None);
        assert_eq!(learn("1234567890", None, &examples), None);
    }

    #[test]
    fn repeated_users_and_cosmetic_variants_do_not_manufacture_support() {
        let mut examples = fixture(&HAN);
        examples[4].user = 0;
        assert_eq!(learn("奇雲庚", None, &examples), None);
        let mut examples = fixture(&HAN);
        for e in &mut examples[..5] {
            e.removed_at = Some(DAY - 1);
        }
        assert_eq!(learn("奇雲庚", None, &examples), None);
        examples.push(Example {
            removed_at: Some(DAY),
            ..fixture(&["奇雲己"]).remove(0)
        });
        assert_eq!(learn("奇雲庚", None, &examples), None);
        examples.last_mut().unwrap().user = 42;
        assert_eq!(learn("奇雲庚", None, &examples).unwrap().days, 2);
        let examples = fixture(&["奇雲Ａ", "奇雲a", "奇·云 A", "奇雲b", "奇云Ｂ"]);
        assert_eq!(learn("奇雲庚", None, &examples), None);
    }

    #[test]
    fn require_distinct_controls_trusted_subset_and_no_conflicting_history() {
        let mut examples = fixture(&HAN);
        assert!(learn("奇雲庚", None, &examples).is_some());
        examples[24].user = 100;
        assert_eq!(learn("奇雲庚", None, &examples), None);
        examples[24].user = 119;
        examples[5].trusted = false;
        assert_eq!(learn("奇雲庚", None, &examples), None);
        examples[5].trusted = true;
        examples[24].control = false;
        assert_eq!(learn("奇雲庚", None, &examples), None);
        examples[24].control = true;
        examples.push(Example {
            user: 42,
            name: "晴奇雲".into(),
            profile: None,
            removed_at: None,
            trusted: false,
            control: false,
        });
        assert_eq!(learn("奇雲庚", None, &examples), None);
        let reversal = examples.last_mut().unwrap();
        reversal.user = 0;
        reversal.name = "其他".into();
        examples.reverse();
        assert_eq!(learn("奇雲庚", None, &examples), None);
    }

    #[test]
    fn word_shape_needs_exact_known_profile_and_distinct_structure() {
        let mut examples = fixture(&WORDS);
        examples[29].name = "Lea Zorin".into();
        let incoming = "Velia Zanor";
        assert_eq!(
            learn(incoming, Some(PROFILE), &examples),
            Some(Match {
                kind: Kind::Shape,
                accounts: 10,
                days: 3
            })
        );
        for profile in [
            None,
            Some(Profile {
                username: false,
                ..PROFILE
            }),
            Some(Profile { photos: 1, ..PROFILE }),
            Some(Profile { bio: 0, ..PROFILE }),
        ] {
            assert_eq!(learn(incoming, profile, &examples), None);
        }
        for other in [
            "Olga",
            "Eve Smith",
            "Marie Jones Smith",
            "Ирина Белова",
            "冰雪山峰",
            "velia zanor",
            "VELIA ZANOR",
            "VeLia ZaNoR",
            "Velia zanor",
        ] {
            assert_eq!(learn(other, Some(PROFILE), &examples), None);
        }
        assert!(has_shape("Ирина Белова"));
        assert!(has_shape("ΑΝΕΜΟΣ"));
        assert!(has_shape("שמש ירח"));
        assert!(!has_shape("Alice"));
        assert!(!has_shape("Alice 茉莉"));
    }

    #[test]
    fn non_latin_shape_requires_three_days_and_five_distinct_names() {
        let names = [
            "Ларин Борис",
            "Велис Мария",
            "Селин Павел",
            "Илона Антон",
            "Фария Дорин",
        ];
        let mut examples = fixture(&names.repeat(2));
        examples[29].name = "Яна Горина".into();
        let check = |rows: &[Example]| learn("Ирина Белова", Some(PROFILE), rows);
        assert_eq!(check(&examples).unwrap().kind, Kind::Shape);
        for (i, e) in examples[..10].iter_mut().enumerate() {
            e.removed_at = Some((i as i64 % 2) * DAY);
        }
        assert_eq!(check(&examples), None);
        examples[9].removed_at = Some(2 * DAY);
        examples[4].name = names[0].into();
        examples[9].name = names[1].into();
        assert_eq!(check(&examples), None);
    }

    #[test]
    fn profile_controls_need_a_comparable_name_in_the_same_script() {
        let mut examples = fixture(&WORDS);
        let check = |rows: &[Example]| learn("Velia Zanor", Some(PROFILE), rows);
        for (i, e) in examples[10..].iter_mut().enumerate() {
            e.name = format!("Example{i}");
        }
        assert_eq!(check(&examples), None);
        for other in ["Яна Горина", "Lea Zorin Glenn", "EXAMPLE"] {
            examples[29].name = other.into();
            assert_eq!(check(&examples), None);
        }
        examples[29].name = "Lea Zorin".into();
        examples[29].profile = Some(Profile { photos: 1, ..PROFILE });
        assert_eq!(check(&examples), None);
        examples[29].profile = Some(PROFILE);
        assert!(check(&examples).is_some());
    }

    #[test]
    fn shape_checks_sample_coverage_and_vetoes_unknown_profile_matches() {
        let mut examples = fixture(&WORDS);
        examples[29].name = "Lea Zorin".into();
        let incoming = "Velia Zanor";
        let check = |rows: &[Example]| learn(incoming, Some(PROFILE), rows);
        examples[0].profile = None;
        assert_eq!(check(&examples), None);
        examples[0].profile = Some(PROFILE);
        for e in &mut examples[10..20] {
            e.profile = None;
        }
        assert!(check(&examples).is_some());
        examples[20].profile = None;
        assert_eq!(check(&examples), None);
        examples[20].profile = Some(PROFILE);
        examples[10].name = "Rovia Velma".into();
        assert_eq!(check(&examples), None);
        examples[10].name = "rovia velma".into();
        assert!(check(&examples).is_some());
        for e in &mut examples[10..] {
            e.profile = Some(Profile { photos: 2, ..PROFILE });
        }
        assert_eq!(check(&examples), None);
        examples[10].profile = Some(PROFILE);
        examples[11].name = "Ulysa Zemir".into();
        assert!(check(&examples).is_some());
        examples.push(Example {
            user: 42,
            name: "Rovia Velma".into(),
            profile: None,
            removed_at: None,
            trusted: false,
            control: false,
        });
        assert_eq!(check(&examples), None);
        examples.last_mut().unwrap().profile = Some(PROFILE);
        assert_eq!(check(&examples), None);
    }
}
