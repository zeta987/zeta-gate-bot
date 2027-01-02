//! Local display-name traits. Only the bucket or a chat-keyed digest may be stored.

pub(crate) mod learned;

use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use crate::spam::normalization::normalize;

fn visible(name: &str) -> String {
    name.nfkc()
        .filter(|&c| c.general_category() != GeneralCategory::Format && !matches!(c, '\u{fe00}'..='\u{fe0f}'))
        .collect()
}

// Keep the spam engine's broader folds (including traditional to simplified)
// confined to complete promotional phrases, never ordinary name equality.
fn promo(name: &str) -> bool {
    static PHRASE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[a-z0-9]*(?:一手|上游|资源|渠道)*黑[充冲](?:一手|上游|资源|渠道)*[a-z0-9]*$").unwrap()
    });
    if !name.contains('黑') {
        return false;
    }
    let dense: String = normalize(name).chars().filter(|c| c.is_alphanumeric()).collect();
    ["上游", "资源", "渠道"].into_iter().any(|word| dense.contains(word)) && PHRASE.is_match(&dense)
}

pub(crate) fn classify(name: &str) -> &'static str {
    let visible = visible(name);
    let name = visible.trim();
    if promo(name) {
        return "promo";
    }
    if name.len() >= 6 && name.bytes().all(|b| b.is_ascii_uppercase()) {
        return "caps";
    }
    let mut count = 0;
    for word in name.split_whitespace() {
        if word.len() < 2 || !word.bytes().all(|b| b.is_ascii_alphabetic()) {
            return "other";
        }
        count += 1;
    }
    if count >= 2 { "words" } else { "other" }
}

/// Transient input for same-name review. Keep word boundaries and ordinary digits.
pub(crate) fn key(name: &str) -> Option<String> {
    let name = visible(name);
    let key = name
        .split(|c: char| c.is_whitespace() || matches!(c, '_' | '-' | '.' | '·' | '•' | '・' | '–' | '—' | '|'))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let dense: String = key.chars().filter(|c| c.is_alphanumeric()).collect();
    if dense.chars().count() < 4 || !dense.chars().any(char::is_alphabetic) {
        return None;
    }
    match dense.as_str() {
        "deletedaccount" | "deleteduser" | "telegram" | "telegramuser" | "unknown" | "anonymous" | "unnamed"
        | "noname" | "user" | "admin" | "support" | "test" | "guest" | "null" | "none" | "已刪除帳號"
        | "已删除账号" | "已刪除帳戶" | "已删除账户" | "匿名使用者" | "匿名用户" | "匿名用戶" => {
            None
        }
        _ => Some(key),
    }
}

#[cfg(test)]
mod tests {
    use super::{classify, key};

    #[test]
    fn promo_needs_both_terms_and_rejects_discussion() {
        for name in ["黑沖上游", "黑充渠道", "上游黑衝資源", "Ａ７ 黑\u{200b}冲·一手资源 ２x"] {
            assert_eq!(classify(name), "promo", "{name}");
        }
        for name in [
            "黑沖",
            "黑充一手",
            "AI",
            "代理",
            "客服",
            "上游資源渠道",
            "AI資源代理",
            "討論黑充渠道的風險",
        ] {
            assert_eq!(classify(name), "other", "{name}");
        }
    }

    #[test]
    fn ascii_shapes_require_whole_names() {
        for name in ["Example Cloud", "Blue  Sky Lab", " Ｂｌｕｅ\u{200b}　Sky ", "BLUE SKY"] {
            assert_eq!(classify(name), "words", "{name}");
        }
        for name in ["ABCDEF", " ＡＢＣ\u{2060}ＤＥＦＧ "] {
            assert_eq!(classify(name), "caps", "{name}");
        }
        for name in [
            "ABCDE",
            "ABCDef",
            "ABCDEF1",
            "ABC-DEF",
            "Example",
            "A B",
            "Sky X",
            "Blue 42",
            "Blue 天空",
            "Café Sky",
        ] {
            assert_eq!(classify(name), "other", "{name}");
        }
    }

    #[test]
    fn serial_changes_keep_the_promo_category_but_preserve_ordinary_name_digits() {
        assert_eq!(classify("Ａ７黑\u{200b}充·資源１２"), "promo");
        assert_eq!(classify("a123 黑衝资源 3"), "promo");
        assert_eq!(classify("9R Ai 黑充上游資源 8"), "promo");
        assert_ne!(key("Example 01"), key("Example 02"));
    }

    #[test]
    fn ordinary_keys_keep_word_boundaries_and_distinct_letters() {
        assert_eq!(key("  Ｂlue\u{200d} ·_ Sky  ").as_deref(), Some("blue sky"));
        assert_eq!(key("BLUE-SKY"), key("Blue   Sky"));
        assert_ne!(key("Blue Sky"), key("Blues Ky"));
        assert_ne!(key("Cafe Sky"), key("Café Sky"));
        assert_ne!(key("Example"), key("Ex\u{0430}mple")); // Cyrillic a
    }

    #[test]
    fn no_key_for_missing_short_numeric_or_generic_names() {
        for name in [
            "",
            " \u{200b}",
            "🌐",
            "Abc",
            "小鳥",
            "１２３４５",
            "12-34",
            "Ｄｅｌｅｔｅｄ Account",
            "anonymous",
            "匿名使用者",
        ] {
            assert_eq!(key(name), None, "{name}");
        }
    }
}
