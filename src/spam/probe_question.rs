use unicode_properties::UnicodeEmoji;
use unicode_properties::emoji::{EmojiStatus, is_regional_indicator};
use unicode_segmentation::UnicodeSegmentation;

use crate::model::Authored;

use super::normalization;

const PRODUCT_TERMS: &[&str] = &[
    "gpt", "claude", "gemini", "kimi", "az", "awsb", "oai", "vt", "plus", "美东", "独享", "key", "中转",
];

/// Matches a short, authored product question with a contiguous tail of distinct emoji.
/// The caller decides whether the sender and message are eligible for a probe.
pub fn matches_probe_question(authored: &Authored) -> bool {
    if authored.forwarded
        || authored.via_bot.is_some()
        || authored.has_media
        || authored.carrier.is_some()
        || authored.from_rich_message
        || authored.has_rich_message
        || authored.quote_text.is_some()
        || authored.external_reply_text.is_some()
        || !authored.button_urls.is_empty()
        || authored.entities.iter().any(|entity| {
            entity.url.is_some()
                || entity.user_id.is_some()
                || !matches!(entity.kind.as_str(), "bold" | "italic" | "underline" | "strikethrough")
        })
    {
        return false;
    }

    let text = &authored.text;
    if text.chars().take(31).count() > 30
        || text.contains(['\n', '\r', '\x0b', '\x0c', '\u{85}', '\u{2028}', '\u{2029}'])
    {
        return false;
    }

    let text = text.trim_end();
    let mut tail = text
        .grapheme_indices(true)
        .rev()
        .take_while(|&(_, cluster)| is_emoji(cluster));
    let Some((mut tail_start, last)) = tail.next() else {
        return false;
    };
    let mut distinct = false;
    for (offset, cluster) in tail {
        tail_start = offset;
        distinct |= cluster.trim_end_matches('\u{fe0f}') != last.trim_end_matches('\u{fe0f}');
    }
    if !distinct {
        return false;
    }

    let body = normalization::normalize(&text[..tail_start]);
    let body = body.trim();
    let question = body.strip_suffix('?').unwrap_or(body).trim_end();
    question.strip_suffix("多少钱").is_some_and(|product| {
        let product = product.trim_end();
        is_product(product.strip_suffix("现在").unwrap_or(product))
    }) || question.strip_suffix("有吗").is_some_and(is_product)
        || question.strip_prefix("谁有").is_some_and(is_product)
}

fn is_product(text: &str) -> bool {
    let text = text.trim();
    PRODUCT_TERMS.iter().any(|term| {
        text.strip_prefix(term).is_some_and(|rest| {
            let second = rest.trim_start();
            second.is_empty() || PRODUCT_TERMS.contains(&second)
        })
    })
}

fn is_emoji(cluster: &str) -> bool {
    let mut chars = cluster.chars();
    let Some(base) = chars.next() else {
        return false;
    };
    if is_regional_indicator(base) {
        return chars.next().is_some_and(is_regional_indicator) && chars.next().is_none();
    }
    // Ignore ASCII keycaps, unattached modifiers and plain text symbols such as ©.
    let presented_as_emoji = matches!(
        base.emoji_status(),
        EmojiStatus::EmojiPresentation | EmojiStatus::EmojiPresentationAndModifierBase
    ) || (base.is_emoji_char() && !base.is_emoji_component() && cluster.contains('\u{fe0f}'));
    presented_as_emoji && !cluster.contains('\u{fe0e}') && chars.all(UnicodeEmoji::is_emoji_char_or_emoji_component)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TextEntity;

    fn authored(text: &str) -> Authored {
        Authored {
            text: text.into(),
            ..Authored::default()
        }
    }

    #[test]
    fn matches_the_complete_normalized_product_question() {
        for text in ["ＧＰＴ Plus 現在多少錢？ 🦩🚀", "gemini有吗🧩🍇", "誰有AZ美東 ? 🇹🇼👩🏽‍🔧 "]
        {
            assert!(matches_probe_question(&authored(text)), "{text:?}");
        }
    }

    #[test]
    fn rejects_prose_and_unlisted_or_extra_product_terms() {
        for text in [
            "請問gpt多少錢？ 🦩🚀",
            "gpt有嗎？回覆我 🦩🚀",
            "gpt你現在多少錢？ 🦩🚀",
            "gpt plus key 多少錢？ 🦩🚀",
            "notgpt多少錢？ 🦩🚀",
            "gpt，有嗎？ 🦩🚀",
            "gpt\n有嗎？ 🦩🚀",
        ] {
            assert!(!matches_probe_question(&authored(text)), "{text:?}");
        }
    }

    #[test]
    fn requires_a_short_contiguous_tail_of_distinct_emoji() {
        for text in [
            "gemini有嗎？",
            "gemini有嗎？ 🧩",
            "gemini有嗎？ 🧩🧩",
            "gemini有嗎？ 🧩 🍇",
            "gemini🧩有嗎？ 🍇",
            "gemini有嗎？ 🧩🍇!",
            "gemini有嗎？ 12",
            "gemini有嗎？ 1️⃣2️⃣",
            "gemini有嗎？ ©®",
            "gemini有嗎？ 🧩🏽",
        ] {
            assert!(!matches_probe_question(&authored(text)), "{text:?}");
        }
        assert!(!matches_probe_question(&authored(&format!(
            "gemini有嗎？ {}🧩🍇",
            " ".repeat(30)
        ))));
    }

    #[test]
    fn refuses_visible_and_structured_links_and_quotes() {
        for text in [
            "「gpt有嗎？」 🦩🚀",
            "> gpt有嗎？ 🦩🚀",
            "gpt有嗎？ https://example.test 🦩🚀",
        ] {
            assert!(!matches_probe_question(&authored(text)), "{text:?}");
        }
        for kind in ["text_link", "blockquote", "expandable_blockquote"] {
            let mut message = authored("gpt有嗎？ 🦩🚀");
            message.entities.push(TextEntity {
                kind: kind.into(),
                length: 3,
                ..TextEntity::default()
            });
            assert!(!matches_probe_question(&message), "{kind}");
        }
        assert!(!matches_probe_question(&Authored {
            quote_text: Some("Sample quoted text".into()),
            ..authored("gpt有嗎？ 🦩🚀")
        }));
    }

    #[test]
    fn requires_authored_text_without_media() {
        let message = authored("kimi有嗎？ 🌽🎷");
        assert!(!matches_probe_question(&Authored {
            forwarded: true,
            ..message.clone()
        }));
        assert!(!matches_probe_question(&Authored {
            has_media: true,
            ..message.clone()
        }));
        assert!(matches_probe_question(&Authored {
            entities: vec![TextEntity {
                kind: "bold".into(),
                length: 4,
                ..TextEntity::default()
            }],
            ..message
        }));
    }
}
