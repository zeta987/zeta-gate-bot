//! Transient input to a chat-keyed digest. Never store the name or its emoji sequence.

use unicode_properties::UnicodeEmoji;
use unicode_properties::emoji::{EmojiStatus, is_regional_indicator};
use unicode_segmentation::UnicodeSegmentation;

use crate::config::Settings;
use crate::db::Db;
use crate::tg::types::{Chat, User};

pub(super) fn observed_name(user: &User) -> Option<String> {
    if user.id <= 0
        || user.is_bot
        || user.first_name.trim().is_empty()
        || user.raw.get("last_name").is_some_and(|value| !value.is_string())
    {
        return None;
    }
    Some(name_sequence(&user.first_name, user.last_name.as_deref()).unwrap_or_default())
}

pub(crate) fn name_digest(key: &[u8], sequence: &str) -> String {
    if sequence.is_empty() {
        String::new()
    } else {
        super::hashed(key, b"join-name-emoji-v1", sequence)
    }
}

pub(super) async fn status_rule(
    db: &Db,
    settings: &Settings,
    chat: i64,
    user: i64,
    profile: &Chat,
    now: i64,
) -> Option<i64> {
    if user <= 0 || profile.id != user || profile.kind != "private" {
        return None;
    }
    let expiry = profile.raw.get("emoji_status_expiration_date");
    let Some(value) = profile.raw.get("emoji_status_custom_emoji_id") else {
        return expiry.is_none().then_some(0);
    };
    let id = value.as_str().filter(|id| crate::status::valid_id(id))?;
    if let Some(expiry) = expiry {
        let end = expiry.as_i64().filter(|end| *end > 0)?;
        if end <= now {
            return Some(0);
        }
    }
    crate::status::active_rule(db, settings, chat, user, id, now)
        .await
        .ok()
        .flatten()
        .filter(|rule| *rule > 0)
}

pub(crate) fn name_sequence(first: &str, last: Option<&str>) -> Option<String> {
    let mut sequence = String::new();
    // Segment each field separately so two incomplete flags cannot form a pair across the boundary.
    for cluster in first.graphemes(true).chain(last.unwrap_or_default().graphemes(true)) {
        if is_emoji(cluster) {
            // Check presentation first, then fold optional VS16 even inside keycaps and ZWJ sequences.
            sequence.extend(cluster.chars().filter(|&c| c != '\u{fe0f}'));
        }
    }
    (!sequence.is_empty()).then_some(sequence)
}

fn is_emoji(cluster: &str) -> bool {
    let mut chars = cluster.chars();
    let Some(base) = chars.next() else {
        return false;
    };
    if matches!(base, '0'..='9' | '#' | '*') {
        return matches!(chars.as_str(), "\u{20e3}" | "\u{fe0f}\u{20e3}");
    }
    if is_regional_indicator(base) {
        return chars.next().is_some_and(is_regional_indicator) && chars.next().is_none();
    }
    if !base.is_emoji_char()
        || base.is_emoji_component()
        || cluster.contains('\u{fe0e}')
        || cluster.ends_with('\u{200d}')
    {
        return false;
    }
    // A text-default base needs explicit emoji presentation or a sequence such as a toned hand.
    let presented = matches!(
        base.emoji_status(),
        EmojiStatus::EmojiPresentation | EmojiStatus::EmojiPresentationAndModifierBase
    ) || chars.as_str().starts_with(['\u{fe0f}', '\u{200d}'])
        || matches!(chars.clone().next(), Some('\u{1f3fb}'..='\u{1f3ff}'));
    presented && chars.all(UnicodeEmoji::is_emoji_char_or_emoji_component)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn a_status_requires_a_matching_profile_and_an_exact_active_rule() {
        let db = Db::open(":memory:").await.unwrap();
        let settings = Settings::from_pairs([
            ("BOT_TOKEN", "123456:replace-me"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222"),
            ("SHARED_CONFIRMATION_GROUPS", "-100111,-100222"),
            ("MODERATION_MODE", "enforce"),
        ])
        .unwrap();
        let scope = crate::teaching::Scope::configured(&settings).unwrap();
        let id = crate::status::teach(&db, &scope, 1, "123", &[], 99).await.unwrap();
        let check = async |raw| status_rule(&db, &settings, -100111, 42, &Chat::from_raw(raw), 100).await;
        let mut raw = json!({"id":42,"type":"private"});
        assert_eq!(check(raw.clone()).await, Some(0));
        raw["emoji_status_custom_emoji_id"] = json!("123");
        assert_eq!(check(raw.clone()).await, Some(id));
        raw["emoji_status_expiration_date"] = json!(100);
        assert_eq!(check(raw.clone()).await, Some(0));
        raw["emoji_status_expiration_date"] = json!("100");
        assert_eq!(check(raw).await, None);
        for invalid in [
            json!({"id":42,"bio":"Example"}),
            json!({"id":42,"type":"supergroup"}),
            json!({"id":43,"type":"private"}),
            json!({"id":42,"type":"private","emoji_status_custom_emoji_id":"321"}),
            json!({"id":42,"type":"private","emoji_status_custom_emoji_id":null}),
            json!({"id":42,"type":"private","emoji_status_expiration_date":150}),
        ] {
            assert_eq!(check(invalid).await, None);
        }
    }

    #[test]
    fn keeps_order_repetitions_and_complete_sequences_across_names() {
        let sequence = name_sequence("alice 🚀🇹🇼🚀", Some("例 👩🏽‍💻 👨‍👩‍👧‍👦 ☝🏾"));
        assert_eq!(sequence.as_deref(), Some("🚀🇹🇼🚀👩🏽‍💻👨‍👩‍👧‍👦☝🏾"));
        assert_eq!(name_sequence("", Some("例 🍇")).as_deref(), Some("🍇"));
        assert_ne!(name_sequence("🍇🚀", None), name_sequence("🚀🍇", None));
        assert_ne!(name_sequence("👩🏽‍💻", None), name_sequence("👩‍💻", None));
    }

    #[test]
    fn folds_optional_emoji_selectors_without_losing_keycaps_or_joiners() {
        let sequence = name_sequence("1️⃣ #️⃣ *️⃣ 🏳️‍🌈 🚀️", None);
        assert_eq!(sequence.as_deref(), Some("1\u{20e3}#\u{20e3}*\u{20e3}🏳‍🌈🚀"));
        assert_eq!(sequence, name_sequence("1\u{20e3}#\u{20e3}*\u{20e3}🏳‍🌈🚀", None));
        assert_eq!(name_sequence("©️", None).as_deref(), Some("©"));
    }

    #[test]
    fn skips_text_presentation_and_unattached_components() {
        for text in [
            "",
            "alice 123 #* ©®™ ‼⁉",
            "1️ #️ *️",
            "🚀\u{fe0e} ❤\u{fe0e}",
            "🏽 🦰 🇹",
            "\u{fe0f} \u{200d} \u{20e3}",
            "🚀\u{200d}",
        ] {
            assert_eq!(name_sequence(text, None), None);
        }
        assert_eq!(name_sequence("🇹", Some("🇼")), None);
        assert_eq!(name_sequence("1", Some("\u{20e3}")), None);
    }
}
