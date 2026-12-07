//! Supported group-facing locales, strict configuration tag parsing, and Telegram language mapping.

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

    /// Map a Telegram `language_code` string to a supported [`Locale`].
    ///
    /// Matching is ASCII case-insensitive and treats `_` as `-`.
    /// For Chinese tags (`zh`), script subtags (`hans`/`hant`) take precedence over region subtags
    /// (`cn`/`sg` vs `tw`/`hk`/`mo`); bare `zh` and other `zh-*` tags follow `group` when `group`
    /// is [`Locale::ZhCn`], otherwise defaulting to [`Locale::ZhTw`].
    /// Any other recognized primary subtag (`en`, `ja`, `ru`) maps directly; everything else
    /// (including empty input) falls back to [`Locale::En`].
    ///
    /// Absence of a Telegram `language_code` (`Option<&str>::None`) is handled by callers.
    pub fn from_telegram(code: &str, group: Self) -> Self {
        let mut parts = code.trim().split(['-', '_']);
        let Some(primary) = parts.next() else {
            return Self::En;
        };
        if primary.eq_ignore_ascii_case("zh") {
            let mut region: Option<Self> = None;
            for subtag in parts {
                if subtag.len() == 1 {
                    break;
                }
                if subtag.eq_ignore_ascii_case("hans") {
                    return Self::ZhCn;
                }
                if subtag.eq_ignore_ascii_case("hant") {
                    return Self::ZhTw;
                }
                if region.is_none() {
                    if subtag.eq_ignore_ascii_case("cn") || subtag.eq_ignore_ascii_case("sg") {
                        region = Some(Self::ZhCn);
                    } else if subtag.eq_ignore_ascii_case("tw")
                        || subtag.eq_ignore_ascii_case("hk")
                        || subtag.eq_ignore_ascii_case("mo")
                    {
                        region = Some(Self::ZhTw);
                    }
                }
            }
            return region.unwrap_or(if group == Self::ZhCn { Self::ZhCn } else { Self::ZhTw });
        }
        if primary.eq_ignore_ascii_case("en") {
            Self::En
        } else if primary.eq_ignore_ascii_case("ja") {
            Self::Ja
        } else if primary.eq_ignore_ascii_case("ru") {
            Self::Ru
        } else {
            Self::En
        }
    }

    /// Resolve a Mini App locale from an optional Telegram `initData` `language_code` and the
    /// session group's configured locale.
    ///
    /// If `code` is present and its trimmed primary subtag (split on `-` or `_`) is one of the
    /// supported primary subtags (`zh`, `en`, `ja`, `ru`, ASCII case-insensitive), this delegates
    /// to [`Self::from_telegram`]. Otherwise (missing, empty, or an unsupported primary subtag)
    /// it falls back to `group`.
    pub fn from_mini_app(code: Option<&str>, group: Self) -> Self {
        let Some(raw) = code.map(str::trim).filter(|s| !s.is_empty()) else {
            return group;
        };
        let primary = raw.split(['-', '_']).next().unwrap_or("");
        if primary.eq_ignore_ascii_case("zh")
            || primary.eq_ignore_ascii_case("en")
            || primary.eq_ignore_ascii_case("ja")
            || primary.eq_ignore_ascii_case("ru")
        {
            Self::from_telegram(raw, group)
        } else {
            group
        }
    }
}

/// Map a Telegram `language_code` string to a supported [`Locale`].
///
/// Alias for [`Locale::from_telegram`].
pub fn from_telegram(code: &str, group: Locale) -> Locale {
    Locale::from_telegram(code, group)
}

/// Resolve a Mini App locale from an optional Telegram `language_code` and a group [`Locale`].
///
/// Alias for [`Locale::from_mini_app`].
pub fn from_mini_app(code: Option<&str>, group: Locale) -> Locale {
    Locale::from_mini_app(code, group)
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

    #[test]
    fn from_telegram_maps_zh_script_subtags_before_region() {
        for group in ALL {
            for code in [
                "zh-hans",
                "zh-Hans",
                "ZH-HANS",
                "zh_hans",
                "zh-Hans-CN",
                "zh-Hans-SG",
                "zh-Hans-TW",
                "zh-Hans-HK",
                "zh-Hans-MO",
                "zh_Hans_TW",
                "zh-cmn-Hans-TW",
                " zh-hans-hk ",
            ] {
                assert_eq!(Locale::from_telegram(code, group), Locale::ZhCn, "{code:?} in {group}");
                assert_eq!(from_telegram(code, group), Locale::ZhCn, "{code:?} in {group}");
            }

            for code in [
                "zh-hant",
                "zh-Hant",
                "ZH-HANT",
                "zh_hant",
                "zh-Hant-TW",
                "zh-Hant-HK",
                "zh-Hant-MO",
                "zh-Hant-CN",
                "zh-Hant-SG",
                "zh_Hant_CN",
                "zh-cmn-Hant-CN",
            ] {
                assert_eq!(Locale::from_telegram(code, group), Locale::ZhTw, "{code:?} in {group}");
                assert_eq!(from_telegram(code, group), Locale::ZhTw, "{code:?} in {group}");
            }
        }
    }

    #[test]
    fn from_telegram_maps_zh_region_subtags_regardless_of_group() {
        for group in ALL {
            for code in ["zh-CN", "zh-cn", "ZH_CN", "zh-SG", "zh_SG", "zh-sg", "zh-Latn-CN"] {
                assert_eq!(Locale::from_telegram(code, group), Locale::ZhCn, "{code:?} in {group}");
            }
            for code in [
                "zh-TW",
                "zh-tw",
                "ZH_TW",
                "zh-HK",
                "zh_hk",
                "zh-MO",
                "zh_MO",
                "zh-Latn-HK",
                "zh-tw-x-hans",
            ] {
                assert_eq!(Locale::from_telegram(code, group), Locale::ZhTw, "{code:?} in {group}");
            }
        }
    }

    #[test]
    fn from_telegram_bare_and_other_zh_follows_zh_cn_group_or_defaults_to_zh_tw() {
        for code in [
            "zh", "ZH", "zh-MY", "zh_my", "zh-US", "zh-Latn", "zh-yue", "zh-", "zh-x-cn",
        ] {
            assert_eq!(Locale::from_telegram(code, Locale::ZhCn), Locale::ZhCn, "{code:?}");
            for group in [Locale::ZhTw, Locale::En, Locale::Ja, Locale::Ru] {
                assert_eq!(Locale::from_telegram(code, group), Locale::ZhTw, "{code:?} in {group}");
            }
        }
    }

    #[test]
    fn from_telegram_maps_non_zh_primary_subtags_and_falls_back_to_en() {
        for group in ALL {
            for code in ["en", "EN", "en-US", "en_GB", "en-AU", " en-us "] {
                assert_eq!(Locale::from_telegram(code, group), Locale::En, "{code:?} in {group}");
            }
            for code in ["ja", "JA", "ja-JP", "ja_jp"] {
                assert_eq!(Locale::from_telegram(code, group), Locale::Ja, "{code:?} in {group}");
            }
            for code in ["ru", "RU", "ru-RU", "ru_RU", "ru-BY"] {
                assert_eq!(Locale::from_telegram(code, group), Locale::Ru, "{code:?} in {group}");
            }
            for code in ["", "   ", "fr", "fr-FR", "de", "ko", "pt-BR", "jp", "zhcn", "-zh-CN"] {
                assert_eq!(Locale::from_telegram(code, group), Locale::En, "{code:?} in {group}");
            }
        }
    }

    #[test]
    fn from_mini_app_maps_supported_primary_subtags_and_delegates_zh_rules() {
        for group in ALL {
            for code in ["zh-Hans", "zh-hans-TW", "zh_CN", "zh-sg", " zh-CN "] {
                assert_eq!(
                    Locale::from_mini_app(Some(code), group),
                    Locale::ZhCn,
                    "{code:?} in {group}"
                );
                assert_eq!(from_mini_app(Some(code), group), Locale::ZhCn, "{code:?} in {group}");
            }
            for code in ["zh-Hant", "zh-hant-CN", "zh_TW", "zh-HK", "zh-mo"] {
                assert_eq!(
                    Locale::from_mini_app(Some(code), group),
                    Locale::ZhTw,
                    "{code:?} in {group}"
                );
            }
            for code in ["en", "EN", "en-US", "en_GB", " en-au "] {
                assert_eq!(
                    Locale::from_mini_app(Some(code), group),
                    Locale::En,
                    "{code:?} in {group}"
                );
            }
            for code in ["ja", "JA", "ja-JP", "ja_jp", "\tja\n"] {
                assert_eq!(
                    Locale::from_mini_app(Some(code), group),
                    Locale::Ja,
                    "{code:?} in {group}"
                );
            }
            for code in ["ru", "RU", "ru-RU", "ru_BY"] {
                assert_eq!(
                    Locale::from_mini_app(Some(code), group),
                    Locale::Ru,
                    "{code:?} in {group}"
                );
            }
        }

        // Bare and ambiguous `zh` subtags follow a `zh-CN` group or default to `zh-TW`.
        for code in ["zh", "ZH", "zh-MY", "zh_my", "zh-yue", "zh-"] {
            assert_eq!(
                Locale::from_mini_app(Some(code), Locale::ZhCn),
                Locale::ZhCn,
                "{code:?}"
            );
            for group in [Locale::ZhTw, Locale::En, Locale::Ja, Locale::Ru] {
                assert_eq!(
                    Locale::from_mini_app(Some(code), group),
                    Locale::ZhTw,
                    "{code:?} in {group}"
                );
            }
        }
    }

    #[test]
    fn from_mini_app_falls_back_to_group_for_missing_blank_or_unsupported_codes() {
        for group in ALL {
            assert_eq!(Locale::from_mini_app(None, group), group);
            assert_eq!(from_mini_app(None, group), group);
            for code in [
                "", "   ", "\t\n", "fr", "fr-FR", "ko", "ko-KR", "de", "de_DE", "jp", "pt-BR", "zhcn", "-zh-CN", "_en",
            ] {
                assert_eq!(
                    Locale::from_mini_app(Some(code), group),
                    group,
                    "{code:?} should fall back to {group}"
                );
            }
        }
    }
}
