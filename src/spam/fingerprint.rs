use std::cmp::Ordering;
use std::iter::once;
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use xxhash_rust::xxh3::xxh3_64_with_seed;

use super::{
    Prepared,
    normalization::{dense, normalize},
};

const HASH_SEED: u64 = 0x5A47;
const MIN_DENSE_LEN: usize = 20;
const MIN_GRAMS: usize = 15;
const MIN_OMITTED_LINE_LEN: usize = 4;
const OMISSION_LINES_PER_EDGE: usize = 3;

static HANDLE_ONLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[^\p{L}\p{N}@_]*@[a-z][a-z0-9_]{3,31}[^\p{L}\p{N}@_]*\z").expect("valid handle-only line regex")
});

fn dense_line(line: &str) -> String {
    if HANDLE_ONLY.is_match(line) {
        return String::new();
    }
    dense(line)
}

pub(super) fn grams(norm: &str) -> Vec<u64> {
    hash_grams(&dense_text(norm))
}

pub(super) fn dense_text(norm: &str) -> String {
    norm.lines().map(dense_line).collect()
}

pub(super) fn dense_len(norm: &str) -> usize {
    norm.lines().map(dense_line).map(|line| line.chars().count()).sum()
}

pub(super) fn eligible(dense_len: usize, grams: &[u64]) -> bool {
    dense_len >= MIN_DENSE_LEN && grams.len() >= MIN_GRAMS
}

/// Keeps the whole message's handle-only line filtering when hashing excerpts.
pub(super) struct OriginalLines<'a> {
    text: &'a str,
    retained: Vec<Range<usize>>,
}

impl<'a> OriginalLines<'a> {
    pub(super) fn new(prepared: &'a Prepared) -> Self {
        let text = &prepared.original;
        let mut retained = Vec::new();
        let mut offset = 0;
        // Normalization preserves newlines, as also used by fingerprint variants.
        for (original, norm) in text.split_inclusive('\n').zip(prepared.norm.split('\n')) {
            let end = offset + original.len();
            if !HANDLE_ONLY.is_match(norm) {
                retained.push(offset..end);
            }
            offset = end;
        }
        Self { text, retained }
    }

    pub(super) fn dense(&self, range: Range<usize>) -> String {
        let first = self.retained.partition_point(|line| line.end <= range.start);
        let mut result = String::new();
        for line in self.retained[first..].iter().take_while(|line| line.start < range.end) {
            let overlap = range.start.max(line.start)..range.end.min(line.end);
            result.push_str(&dense(&normalize(&self.text[overlap])));
        }
        result
    }
}

pub(super) fn hash_grams(dense: &str) -> Vec<u64> {
    let mut hashes = ordered_grams(dense);
    hashes.sort_unstable();
    hashes.dedup();
    hashes
}

pub(super) fn ordered_grams(dense: &str) -> Vec<u64> {
    let boundaries: Vec<_> = dense
        .char_indices()
        .map(|(index, _)| index)
        .chain(once(dense.len()))
        .collect();
    boundaries
        .windows(4)
        .map(|window| xxh3_64_with_seed(&dense.as_bytes()[window[0]..window[3]], HASH_SEED))
        .collect()
}

pub(super) fn variants(prepared: &Prepared) -> Vec<Vec<u64>> {
    // Normalization preserves newline boundaries, so use the original lines to locate the omission windows.
    let lines: Vec<_> = prepared
        .original
        .split('\n')
        .zip(prepared.norm.split('\n'))
        .filter(|(original, _)| !original.trim().is_empty())
        .map(|(_, norm)| dense_line(norm))
        .collect();
    let total: usize = lines.iter().map(|line| line.chars().count()).sum();
    let mut variants = Vec::new();
    if eligible(total, &prepared.grams) {
        variants.push(prepared.grams.clone());
    }

    let first_end = lines.len().min(OMISSION_LINES_PER_EDGE);
    let last_start = lines.len().saturating_sub(OMISSION_LINES_PER_EDGE).max(first_end);
    for index in (0..first_end).chain(last_start..lines.len()) {
        let length = lines[index].chars().count();
        let remaining = total - length;
        if length < MIN_OMITTED_LINE_LEN || remaining < MIN_DENSE_LEN {
            continue;
        }
        let body: String = lines[..index]
            .iter()
            .chain(&lines[index + 1..])
            .map(String::as_str)
            .collect();
        let grams = hash_grams(&body);
        if eligible(remaining, &grams) && !variants.contains(&grams) {
            variants.push(grams);
        }
    }

    variants
}

pub(super) fn body_variants(stripped: &str) -> Vec<Vec<u64>> {
    let norm = normalize(stripped);
    let lines: Vec<_> = norm.lines().map(dense_line).filter(|line| !line.is_empty()).collect();
    let total: usize = lines.iter().map(|line| line.chars().count()).sum();
    let full = hash_grams(&lines.concat());
    if !eligible(total, &full) {
        return Vec::new();
    }
    let mut variants = vec![full];
    let first_end = lines.len().min(OMISSION_LINES_PER_EDGE);
    let last_start = lines.len().saturating_sub(OMISSION_LINES_PER_EDGE).max(first_end);
    for index in (0..first_end).chain(last_start..lines.len()) {
        let length = lines[index].chars().count();
        let remaining = total - length;
        if length < MIN_OMITTED_LINE_LEN || remaining < MIN_DENSE_LEN {
            continue;
        }
        let body: String = lines[..index]
            .iter()
            .chain(&lines[index + 1..])
            .map(String::as_str)
            .collect();
        let grams = hash_grams(&body);
        if eligible(remaining, &grams) && !variants.contains(&grams) {
            variants.push(grams);
        }
    }
    variants
}

pub(super) fn containment(mut new: &[u64], mut stored: &[u64]) -> f32 {
    let total = stored.len();
    if total == 0 {
        return 0.0;
    }

    let mut matches = 0;
    while let (Some((&left, rest_new)), Some((&right, rest_stored))) = (new.split_first(), stored.split_first()) {
        match left.cmp(&right) {
            Ordering::Less => new = rest_new,
            Ordering::Greater => stored = rest_stored,
            Ordering::Equal => {
                matches += 1;
                new = rest_new;
                stored = rest_stored;
            }
        }
    }
    matches as f32 / total as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_drop_handle_only_lines_and_hash_character_triples() {
        assert_eq!(
            grams("甲\n➡ @campaign_bot ⬅\r\n乙丙"),
            vec![xxh3_64_with_seed("甲乙丙".as_bytes(), 0x5A47)]
        );
        assert_eq!(grams("aaaaa").len(), 1);
        assert!(grams("甲乙").is_empty());
        assert!(!grams("@campaign_bot 123").is_empty());
    }

    #[test]
    fn omitted_line_variants_require_twenty_remaining_characters() {
        let body = "甲乙丙丁戊己庚辛壬癸一二三四五六七八九十";
        let norm = format!("{body}\n填充文字\n➡ @campaign_bot ⬅\n\n🎊");
        let prepared = Prepared {
            grams: grams(&norm),
            original: norm.clone(),
            norm,
            ..Prepared::default()
        };
        assert_eq!(variants(&prepared), vec![prepared.grams, grams(body)]);
    }

    #[test]
    fn containment_uses_the_stored_set_as_denominator() {
        assert_eq!(containment(&[1, 2, 4, 5, 7, 8, 9], &[2, 3, 4, 5, 7]), 0.8);
        assert_eq!(containment(&[1, 2], &[1]), 1.0);
        assert_eq!(containment(&[1], &[1, 2]), 0.5);
        assert_eq!(containment(&[1], &[]), 0.0);
    }

    #[test]
    fn body_variants_omit_dense_edge_lines_even_when_decorations_surround_them() {
        let dense_lines = [
            "priority allocation",
            "predictable delivery",
            "dedicated capacity",
            "flexible reservations",
            "scheduled renewals",
            "regional inventory",
            "available throughout the week",
        ];
        let text = format!("✨\n!!!\n🎉\n{}\n...\n🥳\n???", dense_lines.join("\n"));
        let variants = super::super::body_variants(&text, &[]);
        assert_eq!(variants.len(), 7);
        for index in [0, 1, 2, 4, 5, 6] {
            let mut omitted = dense_lines.to_vec();
            omitted.remove(index);
            assert!(variants.contains(&grams(&omitted.join("\n"))));
        }
        let mut omitted = dense_lines.to_vec();
        omitted.remove(3);
        assert!(!variants.contains(&grams(&omitted.join("\n"))));
    }

    #[test]
    fn body_variants_strip_inline_destinations_and_require_twenty_dense_characters() {
        let prepare = |text: &str| {
            super::super::prepare(&crate::model::Authored {
                text: text.into(),
                ..Default::default()
            })
        };
        let original = prepare("Priority allocation @original_seller includes dedicated capacity for reservations");
        let variants = super::super::body_variants(&original.original, &original.destinations);
        assert_eq!(variants.len(), 1);
        for text in [
            "Priority allocation @original_seller includes dedicated capacity for reservations",
            "Priority allocation https://reserved.example.net/profile includes dedicated capacity for reservations",
            "Priority allocation includes dedicated capacity for reservations",
        ] {
            let copy = prepare(text);
            assert_eq!(
                super::super::body_variants(&copy.original, &copy.destinations),
                variants
            );
            assert_eq!(super::super::authored_grams(&copy), variants[0]);
        }
        let short = prepare("Flexible @original_seller renewals");
        assert!(!super::super::fingerprint_variants(&short).is_empty());
        assert!(super::super::body_variants(&short.original, &short.destinations).is_empty());
    }
}
