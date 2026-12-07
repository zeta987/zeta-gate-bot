use std::collections::BTreeMap;
use std::sync::LazyLock;

use aho_corasick::AhoCorasick;
use regex::Regex;
use serde::Deserialize;
use unicode_normalization::UnicodeNormalization;

use super::{destinations::POINTERS, normalization::lexview};

#[derive(Deserialize)]
struct Category {
    weight: f32,
    gating: bool,
    cap: Option<f32>,
    terms: Vec<String>,
}

struct Lexicon {
    categories: Vec<(String, Category)>,
    // A term may contribute independently to several categories.
    terms: Vec<(String, Vec<usize>)>,
    matcher: AhoCorasick,
}

static LEXICON: LazyLock<Lexicon> = LazyLock::new(|| {
    let table: BTreeMap<String, Category> =
        toml::from_str(include_str!("../../data/lexicon.toml")).expect("embedded lexicon must be valid TOML");
    let categories: Vec<_> = table.into_iter().collect();
    let mut terms = BTreeMap::<String, Vec<usize>>::new();
    for (index, (_, category)) in categories.iter().enumerate() {
        for term in &category.terms {
            terms.entry(term.clone()).or_default().push(index);
        }
    }
    let terms: Vec<_> = terms.into_iter().collect();
    let matcher = AhoCorasick::new(terms.iter().map(|(term, _)| term)).expect("embedded terms must build a matcher");
    Lexicon {
        categories,
        terms,
        matcher,
    }
});

static HANDLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"@([a-z][a-z0-9_]{3,31})").unwrap());
static TME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:t\.me|telegram\.me|telegram\.dog)/\+?[a-z0-9_]{4,}").unwrap());
static FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"[{POINTERS}][\s️]*(?:@[A-Za-z0-9_]{{4,}}|t\.me/\S+)[\s️]*[{POINTERS}]"
    ))
    .unwrap()
});
static BUYER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"哪里|哪儿|去哪|怎么买|有人知道|推荐|请问|有人在卖|想买|有人用过").unwrap());
const CLAUSE_SEPARATORS: [char; 10] = ['\n', '。', '！', '？', '!', '?', '；', ';', '，', ','];

fn ascii_word(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

pub(super) fn word_edges(view: &str, start: usize, end: usize) -> bool {
    let view = view.as_bytes();
    let before = start.checked_sub(1).map(|index| view[index]);
    let after = view.get(end).copied();
    !(ascii_word(view[start]) && before.is_some_and(ascii_word)
        || ascii_word(view[end - 1]) && after.is_some_and(ascii_word))
}

pub(super) fn categories() -> impl Iterator<Item = (&'static str, &'static [String])> {
    LEXICON
        .categories
        .iter()
        .map(|(name, category)| (name.as_str(), category.terms.as_slice()))
}

impl Lexicon {
    fn hits<'a>(&'a self, view: &'a str) -> impl Iterator<Item = usize> + 'a {
        // The prototype checks each distinct term independently. A longer match may hide
        // another category or fail an edge check that a nested term passes.
        self.matcher.find_overlapping_iter(view).filter_map(|hit| {
            let index = hit.pattern().as_usize();
            word_edges(view, hit.start(), hit.end()).then_some(index)
        })
    }

    fn buyer_only(&self, norm: &str) -> bool {
        let mut has_gating_clause = false;
        for clause in norm.split(CLAUSE_SEPARATORS) {
            let view = lexview(clause);
            let has_gating_term = self.hits(&view).any(|term| {
                self.terms[term]
                    .1
                    .iter()
                    .any(|&category| self.categories[category].1.gating)
            });
            if has_gating_term {
                has_gating_clause = true;
                let unqualified_qiu = clause
                    .match_indices('求')
                    .any(|(offset, _)| !clause[..offset].ends_with(['需', '要', '请', '追']));
                if !unqualified_qiu && !BUYER.is_match(clause) {
                    return false;
                }
            }
        }
        has_gating_clause
    }
}

pub(super) fn has_ad_term(norm: &str) -> bool {
    let lexicon = &*LEXICON;
    let view = lexview(norm);
    lexicon.hits(&view).any(|term| {
        lexicon.terms[term]
            .1
            .iter()
            .any(|&category| lexicon.categories[category].1.gating)
    })
}

pub(super) fn score(norm: &str, original: &str) -> (f32, Vec<String>) {
    let lexicon = &*LEXICON;
    let view = lexview(norm);
    let mut found = vec![false; lexicon.terms.len()];
    let mut counts = vec![0; lexicon.categories.len()];
    for term in lexicon.hits(&view) {
        if !std::mem::replace(&mut found[term], true) {
            for &category in &lexicon.terms[term].1 {
                counts[category] += 1;
            }
        }
    }

    let mut total = 0.0_f32;
    let mut categories = Vec::new();
    for ((name, category), count) in lexicon.categories.iter().zip(counts).filter(|(_, count)| *count > 0) {
        if category.gating {
            total += category.weight;
            categories.push(name.clone());
        } else {
            total += (category.weight * count as f32).min(category.cap.expect("weak category must have a cap"));
        }
    }

    // These are the prototype's comparison-text features, independent of the
    // exact destination identities extracted from the original text and entities.
    let mut handles = HANDLE.captures_iter(norm).peekable();
    let has_handle = handles.peek().is_some();
    let bot = handles.any(|handle| handle[1].ends_with("bot"));
    if bot {
        total += 2.0;
    } else if has_handle {
        total += 1.0;
    }
    let tme = TME.is_match(norm);
    if tme {
        total += 2.0;
    }
    if bot || tme {
        categories.push("link".into());
    }
    let frame = FRAME.is_match(&original.nfkc().collect::<String>());
    if frame {
        total += 2.0;
        categories.push("frame".into());
    }

    let cta = categories.iter().any(|category| category == "cta");
    if categories.len() < 2 || (!cta && !bot && !tme && !frame && lexicon.buyer_only(norm)) {
        total = total.min(3.9);
    }
    categories.sort_unstable();
    (total, categories)
}
