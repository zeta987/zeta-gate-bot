//! Literal patterns shared by proposal backtests and the global shadow matcher.

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use aho_corasick::AhoCorasick;
use serde::{Deserialize, Serialize};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use super::{
    lexicon,
    normalization::{lexview, normalize},
};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Pattern {
    Term { term: String },
    Template { tokens: Vec<String>, max_gap: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternError {
    Validity,
    Stoplist,
}

pub fn canonical(raw: &str) -> String {
    lexview(&normalize(raw))
}

pub(crate) fn view(norm: &str) -> String {
    lexview(norm)
}

pub(crate) fn lexicon_terms() -> BTreeMap<&'static str, Vec<String>> {
    lexicon::categories()
        .map(|(name, terms)| (name, terms.iter().map(|term| canonical(term)).collect()))
        .collect()
}

pub(crate) fn ad_categories() -> impl Iterator<Item = &'static str> {
    lexicon::categories()
        .map(|(name, _)| name)
        .filter(|name| !matches!(*name, "ai_noun" | "contact"))
}

static STOPLIST: LazyLock<HashSet<String>> = LazyLock::new(|| {
    let fixed = [
        "gpt", "claude", "gemini", "api", "key", "token", "額度", "價格", "官方", "帳號", "模型", "訂閱",
    ];
    lexicon::categories()
        .filter(|(name, _)| matches!(*name, "ai_noun" | "contact"))
        .flat_map(|(_, terms)| terms.iter().map(String::as_str))
        .chain(fixed)
        .map(canonical)
        .filter(|word| !word.is_empty())
        .collect()
});

fn stoplisted(token: &str) -> bool {
    let mut reachable = vec![false; token.len() + 1];
    reachable[0] = true;
    for (start, ch) in token.char_indices() {
        if !reachable[start] {
            continue;
        }
        if ch == ' ' {
            reachable[start + 1] = true;
        }
        for word in &*STOPLIST {
            let end = start + word.len();
            if token[start..].starts_with(word) && lexicon::word_edges(token, start, end) {
                reachable[end] = true;
            }
        }
    }
    reachable[token.len()]
}

fn valid_token(token: &str) -> bool {
    let len = token.chars().count();
    let ascii = token.chars().filter(|ch| ch.is_ascii_graphic()).count();
    let cjk = token
        .chars()
        .filter(|ch| {
            matches!(u32::from(*ch),
        0x3040..=0x30ff | 0x31f0..=0x31ff | 0x3400..=0x4dbf | 0x4e00..=0x9fff |
        0xac00..=0xd7ff | 0xf900..=0xfaff | 0x20000..=0x323af)
        })
        .count();
    len <= 24
        && (cjk >= 2 || ascii >= 4)
        && !token
            .chars()
            .all(|ch| ch == ' ' || ch.general_category() == GeneralCategory::DecimalNumber)
}

impl Pattern {
    pub fn validate(self) -> Result<Self, PatternError> {
        let pattern = match self {
            Self::Term { term } => Self::Term { term: canonical(&term) },
            Self::Template { tokens, max_gap } if (2..=3).contains(&tokens.len()) && max_gap <= 24 => Self::Template {
                tokens: tokens.iter().map(|token| canonical(token)).collect(),
                max_gap,
            },
            Self::Template { .. } => return Err(PatternError::Validity),
        };
        if !pattern
            .tokens()
            .iter()
            .all(|token| valid_token(token) && canonical(token) == *token)
        {
            return Err(PatternError::Validity);
        }
        if pattern.tokens().iter().all(|token| stoplisted(token)) {
            return Err(PatternError::Stoplist);
        }
        Ok(pattern)
    }

    fn tokens(&self) -> &[String] {
        match self {
            Self::Term { term } => std::slice::from_ref(term),
            Self::Template { tokens, .. } => tokens,
        }
    }

    pub fn display(&self) -> String {
        match self {
            Self::Term { term } => term.clone(),
            Self::Template { tokens, max_gap } => format!("{}（間隔 ≤ {max_gap} 字）", tokens.join(" → ")),
        }
    }
}

struct CompiledRule {
    id: i64,
    tokens: Vec<usize>,
    max_gap: usize,
}

#[derive(Default)]
pub(crate) struct Matcher {
    terms: Option<AhoCorasick>,
    token_count: usize,
    rules: Vec<CompiledRule>,
}

impl Matcher {
    pub(crate) fn new(patterns: impl IntoIterator<Item = (i64, Pattern)>) -> Self {
        let mut terms = BTreeMap::new();
        let mut rules = Vec::new();
        for (id, pattern) in patterns {
            let tokens = pattern
                .tokens()
                .iter()
                .map(|token| {
                    let next = terms.len();
                    *terms.entry(token.clone()).or_insert(next)
                })
                .collect();
            let max_gap = match pattern {
                Pattern::Term { .. } => 0,
                Pattern::Template { max_gap, .. } => usize::from(max_gap),
            };
            rules.push(CompiledRule { id, tokens, max_gap });
        }
        let mut ordered = vec![String::new(); terms.len()];
        for (term, index) in terms {
            ordered[index] = term;
        }
        Self {
            terms: (!ordered.is_empty()).then(|| AhoCorasick::new(&ordered).expect("literal patterns fit a DFA")),
            token_count: ordered.len(),
            rules,
        }
    }

    pub(crate) fn hits(&self, text: &str) -> Vec<i64> {
        let Some(terms) = &self.terms else { return Vec::new() };
        let mut positions = vec![Vec::new(); self.token_count];
        for hit in terms.find_overlapping_iter(text) {
            if hit.start() < hit.end() && lexicon::word_edges(text, hit.start(), hit.end()) {
                positions[hit.pattern().as_usize()].push((hit.start(), hit.end()));
            }
        }
        self.rules
            .iter()
            .filter_map(|rule| {
                let (first, rest) = rule.tokens.split_first()?;
                if rest.is_empty() {
                    return (!positions[*first].is_empty()).then_some(rule.id);
                }
                let mut ends: Vec<_> = positions[*first].iter().map(|&(_, end)| end).collect();
                for &next in rest {
                    ends = positions[next]
                        .iter()
                        .filter_map(|&(start, end)| {
                            let index = ends.partition_point(|&previous_end| previous_end <= start);
                            let previous_end = *ends.get(index.checked_sub(1)?)?;
                            (text[previous_end..start].chars().take(rule.max_gap + 1).count() <= rule.max_gap)
                                .then_some(end)
                        })
                        .collect();
                }
                (!ends.is_empty()).then_some(rule.id)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learned_terms_and_templates_share_lexicon_edges_and_character_gaps() {
        let matcher = Matcher::new([
            (1, Pattern::Term { term: "gpt".into() }),
            (
                2,
                Pattern::Term {
                    term: canonical("獨家供應"),
                },
            ),
            (
                3,
                Pattern::Template {
                    tokens: vec![canonical("獨家"), canonical("供應"), "bulk".into()],
                    max_gap: 2,
                },
            ),
            (
                4,
                Pattern::Template {
                    tokens: vec!["甲乙".into(), "乙丙".into()],
                    max_gap: 0,
                },
            ),
        ]);
        assert!(matcher.hits("chatgpt gpt4o").is_empty());
        assert_eq!(matcher.hits("聊gpt"), [1]);
        assert_eq!(matcher.hits(&canonical("本月獨家供應商")), [2]);
        assert_eq!(matcher.hits(&canonical("獨家新貨供應bulk")), [3]);
        assert!(matcher.hits(&canonical("獨家最新貨供應bulk")).is_empty());
        assert!(matcher.hits("甲乙丙").is_empty());
        assert_eq!(matcher.hits("甲乙乙丙"), [4]);
    }

    #[test]
    fn learned_pattern_validation_canonicalizes_traditional_chinese_and_checks_stopwords() {
        let term = |term: &str| Pattern::Term { term: term.into() }.validate();
        assert_eq!(
            term("獨．家供應"),
            Ok(Pattern::Term {
                term: "独家供应".into()
            })
        );
        for text in ["...", "abc", "全", "７１２３", "abcdefghijklmnopqrstuvwxy"] {
            assert_eq!(term(text), Err(PatternError::Validity));
        }
        assert_eq!(term("額度 ＧＰＴ 訂閱"), Err(PatternError::Stoplist));
        let tokens = vec!["claude".into(), "訂閱".into()];
        assert_eq!(
            Pattern::Template { tokens, max_gap: 24 }.validate(),
            Err(PatternError::Stoplist)
        );
    }
}
