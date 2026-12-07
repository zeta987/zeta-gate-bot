use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;
use unicode_properties::{GeneralCategory, GeneralCategoryGroup, UnicodeGeneralCategory};

use super::{casefold, t2s};

const CONFUSABLES: &str = "аеорсухкмтвніјѕԁɡοανρτκιυ";
const LATIN_EQUIVALENTS: &str = "aeopcyxkmtbhijsdgoavptkiu";
static LATIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Latin}").unwrap());
static LATIN_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"[\p{{Latin}}0-9_{CONFUSABLES}]+")).unwrap());

fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{115f}' | '\u{1160}' | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{ffa0}' | '\u{e0000}'..='\u{e0fff}'
    ) || matches!(
        c.general_category(),
        GeneralCategory::NonspacingMark | GeneralCategory::EnclosingMark | GeneralCategory::Format
    )
}

pub(crate) fn normalize(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    for c in text.nfkc().filter(|&c| !invisible(c)) {
        casefold::push_folded(&mut folded, c);
    }
    if folded.is_ascii() {
        return folded;
    }
    LATIN_RUN
        .replace_all(&folded, |captures: &regex::Captures<'_>| {
            let run = &folded[captures.get(0).unwrap().range()];
            if run.is_ascii() || !LATIN.is_match(run) {
                return Cow::Borrowed(run);
            }
            Cow::Owned(
                run.chars()
                    .map(|c| {
                        CONFUSABLES
                            .chars()
                            .zip(LATIN_EQUIVALENTS.chars())
                            .find_map(|(from, to)| (c == from).then_some(to))
                            .unwrap_or(c)
                    })
                    .collect(),
            )
        })
        .chars()
        .map(t2s::t2s)
        .collect()
}

fn alnum(c: char) -> bool {
    matches!(
        c.general_category_group(),
        GeneralCategoryGroup::Letter | GeneralCategoryGroup::Number
    )
}

fn dense_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '@' | '_') || alnum(c)
}

pub(super) fn dense(text: &str) -> String {
    text.chars().filter(|&c| dense_char(c)).collect()
}

pub(super) fn lexview(text: &str) -> String {
    let mut view = String::with_capacity(text.len());
    let mut previous = None;
    let mut separator = false;
    for c in text.chars() {
        if dense_char(c) {
            if separator && c.is_ascii() && previous.is_some_and(|last: char| last.is_ascii()) {
                view.push(' ');
            }
            view.push(c);
            previous = Some(c);
            separator = false;
        } else {
            separator = true;
        }
    }
    view
}

#[cfg(test)]
mod tests {
    use super::normalize;

    #[test]
    fn confusables_match_python_prototype() {
        // Expected pairs from the Python prototype's CONFUSABLE table.
        let pairs = [
            ('а', 'a'),
            ('е', 'e'),
            ('о', 'o'),
            ('р', 'p'),
            ('с', 'c'),
            ('у', 'y'),
            ('х', 'x'),
            ('к', 'k'),
            ('м', 'm'),
            ('т', 't'),
            ('в', 'b'),
            ('н', 'h'),
            ('і', 'i'),
            ('ј', 'j'),
            ('ѕ', 's'),
            ('ԁ', 'd'),
            ('ɡ', 'g'),
            ('ο', 'o'),
            ('α', 'a'),
            ('ν', 'v'),
            ('ρ', 'p'),
            ('τ', 't'),
            ('κ', 'k'),
            ('ι', 'i'),
            ('υ', 'u'),
        ];
        for (from, to) in pairs {
            // An ASCII prefix puts the character inside a Latin-containing run.
            assert_eq!(
                normalize(&format!("a{from}")),
                format!("a{to}"),
                "U+{:04X}",
                from as u32
            );
        }
    }
}
