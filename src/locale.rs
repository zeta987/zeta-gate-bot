//! Supported group-facing locales and strict configuration tag parsing.

use std::fmt;

/// All supported locales in canonical order.
pub const ALL: [Locale; 5] = [Locale::ZhTw, Locale::ZhCn, Locale::En, Locale::Ja, Locale::Ru];

/// Canonical BCP-47 tags for all supported locales.
pub const ALL_TAGS: [&str; 5] = ["zh-TW", "zh-CN", "en", "ja", "ru"];

/// Human-readable list of accepted configuration tags for error messages and docs.
pub const ACCEPTED_TAGS: &str = "zh-TW, zh-CN, en, ja, ru";

/// Locale for group-facing bot messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Locale {
    #[default]
    ZhTw,
    ZhCn,
    En,
    Ja,
    Ru,
}

impl Locale {
    /// All supported locales in canonical order.
    pub const ALL: [Self; 5] = ALL;

    /// Canonical BCP-47 tags for all supported locales.
    pub const ALL_TAGS: [&'static str; 5] = ALL_TAGS;

    /// Human-readable list of accepted configuration tags.
    pub const ACCEPTED_TAGS: &'static str = ACCEPTED_TAGS;

    /// Canonical BCP-47 language tag for this locale.
    pub const fn tag(self) -> &'static str {
        match self {
            Self::ZhTw => "zh-TW",
            Self::ZhCn => "zh-CN",
            Self::En => "en",
            Self::Ja => "ja",
            Self::Ru => "ru",
        }
    }

    /// Parse a configured locale tag strictly (case-insensitive, trimmed).
    ///
    /// Accepts only the five canonical tags (`zh-TW`, `zh-CN`, `en`, `ja`, `ru`).
    /// Rejects aliases, regional subtags, underscore variants, and empty input.
    pub fn parse_config(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "zh-tw" => Ok(Self::ZhTw),
            "zh-cn" => Ok(Self::ZhCn),
            "en" => Ok(Self::En),
            "ja" => Ok(Self::Ja),
            "ru" => Ok(Self::Ru),
            _ => Err(format!(
                "unsupported locale {trimmed:?}; expected one of {ACCEPTED_TAGS}"
            )),
        }
    }
}

impl fmt::Display for Locale {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.tag())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_locale_is_zh_tw() {
        assert_eq!(Locale::default(), Locale::ZhTw);
    }

    #[test]
    fn tags_and_display_match_canonical_values() {
        let expected = [
            (Locale::ZhTw, "zh-TW"),
            (Locale::ZhCn, "zh-CN"),
            (Locale::En, "en"),
            (Locale::Ja, "ja"),
            (Locale::Ru, "ru"),
        ];
        assert_eq!(ALL.len(), expected.len());
        assert_eq!(ALL_TAGS.len(), expected.len());
        assert_eq!(ACCEPTED_TAGS, ALL_TAGS.join(", "));
        for ((locale, tag), (&all_locale, &all_tag)) in expected.iter().zip(ALL.iter().zip(ALL_TAGS.iter())) {
            assert_eq!(*locale, all_locale);
            assert_eq!(*tag, all_tag);
            assert_eq!(locale.tag(), *tag);
            assert_eq!(locale.to_string(), *tag);
            assert_eq!(Locale::parse_config(tag), Ok(*locale));
        }
    }

    #[test]
    fn parse_config_accepts_canonical_tags_case_insensitively() {
        let cases = [
            ("zh-TW", Locale::ZhTw),
            ("zh-tw", Locale::ZhTw),
            ("ZH-TW", Locale::ZhTw),
            (" Zh-Tw \t", Locale::ZhTw),
            ("zh-CN", Locale::ZhCn),
            ("zh-cn", Locale::ZhCn),
            ("ZH-CN", Locale::ZhCn),
            (" en ", Locale::En),
            ("EN", Locale::En),
            ("En", Locale::En),
            ("ja", Locale::Ja),
            ("JA", Locale::Ja),
            ("ru", Locale::Ru),
            ("Ru", Locale::Ru),
        ];
        for (raw, expected) in cases {
            assert_eq!(Locale::parse_config(raw), Ok(expected), "failed for {raw:?}");
        }
    }

    #[test]
    fn parse_config_rejects_non_canonical_and_unknown_values() {
        for raw in [
            "", "   ", "zh", "zh-Hans", "zh-Hant", "zh-HK", "zh_TW", "zh_CN", "zh - TW", "en-US", "en-GB", "en_US",
            "ja-JP", "jp", "ru-RU", "fr", "ko", "en,ja",
        ] {
            let err = Locale::parse_config(raw).expect_err(&format!("unexpectedly accepted {raw:?}"));
            assert!(err.contains(ACCEPTED_TAGS), "error {err:?} did not list accepted tags");
        }
    }
}
