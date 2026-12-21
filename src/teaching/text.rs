//! Manual examples have stricter URL identity than the campaign registry.
//! Decision inputs retain literal targets. Local matching uses canonical identities.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;
use url::Url;

use crate::learner_features::hashed;
use crate::model::Authored;
use crate::spam;
use crate::tg::extract::utf16_slice;

pub(super) struct TextFeatures {
    pub(super) exact: String,
    pub(super) template: Option<String>,
    pub(super) destination: Option<String>,
    pub(super) links: Vec<String>,
    pub(super) grams: Vec<u64>,
}

// Consume a complete URI (including a nested @handle or redirect URL) before
// looking for individual mentions. Explicit entity boundaries take precedence.
static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"[a-zA-Z][a-zA-Z0-9+.-]*://[^\s<>"“”‘’「」『』，。！？；、]+"#,
        r"|(?:[A-Za-z0-9][A-Za-z0-9_-]*\.)+[A-Za-z]{2,}",
        r#"(?::[0-9]+)?(?:[/?#][^\s<>"“”‘’「」『』，。！？；、]*)?"#,
        r"|@[a-zA-Z][a-zA-Z0-9_]{3,31}",
    ))
    .unwrap()
});
static TELEGRAM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\A(?:(?i:(?:https?://)?(?:www\.)?(?:t\.me|telegram\.me|telegram\.dog))/",
        r"(?:[a-zA-Z][a-zA-Z0-9_]{3,31}|(?:\+|joinchat/)[a-zA-Z0-9_-]+)/?",
        r"|(?i:(?:https?://)?[a-z][a-z0-9_]{3,31}\.t\.me/?)",
        r"|tg://resolve\?domain=[a-zA-Z][a-zA-Z0-9_]{3,31}|tg://join\?invite=[a-zA-Z0-9_-]+)\z",
    ))
    .unwrap()
});

fn target(raw: &str) -> Option<String> {
    if raw.contains(|c: char| c.is_control() || c.is_whitespace() || c == '\\') {
        return None;
    }
    if raw.starts_with('@') {
        return TOKEN
            .find(raw)
            .filter(|m| m.as_str() == raw)
            .map(|_| raw.to_ascii_lowercase());
    }
    // Only a direct Telegram profile or invite may use the registry's aliases.
    // In particular, never reduce a post, a fragment, or a bot start parameter.
    if TELEGRAM.is_match(raw) {
        let prepared = spam::prepare(&Authored {
            text: if raw.contains("://") {
                raw.to_owned()
            } else {
                format!("https://{raw}")
            },
            ..Authored::default()
        });
        if let [dest] = prepared.destinations.as_slice() {
            match dest.kind {
                spam::DestKind::Handle => return Some(format!("@{}", dest.value)),
                spam::DestKind::Tme => return Some(dest.value.clone()),
                _ => {}
            }
        }
    }
    let (scheme, rest) = raw
        .split_once("://")
        .filter(|(scheme, _)| !scheme.contains(['/', '?', '#']))
        .unwrap_or(("https", raw));
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "https" | "http" | "tg") {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, suffix) = rest.split_at(end);
    if authority.is_empty() || authority.contains('@') || (scheme != "tg" && !authority.contains('.')) {
        return None;
    }
    // Validate, but keep the literal suffix: URL serialization can erase dot
    // segments and change escaping. Query order and fragments are significant.
    let url = format!("{scheme}://{}{suffix}", authority.to_ascii_lowercase());
    Url::parse(&url).ok()?.host_str()?;
    Some(url)
}

fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n").nfc().collect()
}

struct Parsed {
    links: Vec<(Range<usize>, String)>,
    // Normalized position, label and hidden identity, in source order.
    hidden: Vec<(usize, String, String)>,
}

fn independent(text: &str, span: &Range<usize>) -> bool {
    // Reject partial identifiers, including a handle interrupted by zero-width
    // marks. Han prose may directly precede or follow a Telegram mention.
    static ATTACHED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}\p{M}\p{Cf}@_+/.%#?=\-&&[^\p{Han}]]").unwrap());
    !text[..span.start]
        .char_indices()
        .next_back()
        .is_some_and(|(i, _)| ATTACHED.is_match(&text[i..]))
        && !ATTACHED.is_match(&text[span.end..])
}

fn parse(authored: &Authored, resolve: fn(&str) -> Option<String>) -> Parsed {
    let text = &authored.text;
    let mut hidden = Vec::new();
    let mut links = Vec::new();
    let mut covered: Vec<Range<usize>> = Vec::new();
    for entity in &authored.entities {
        if !matches!(entity.kind.as_str(), "text_link" | "text_mention" | "url" | "email") {
            continue;
        }
        let Some(label) = utf16_slice(text, entity.offset, entity.length).filter(|s| !s.is_empty()) else {
            continue;
        };
        let start = utf16_slice(text, 0, entity.offset).unwrap().len();
        let span = start..start + label.len();
        covered.push(span.clone());
        let raw = match entity.kind.as_str() {
            "url" if independent(text, &span) => label,
            "text_link" | "text_mention" => {
                let position = normalize(text[..start].trim_start()).len();
                let identity = if entity.kind == "text_mention" {
                    format!("user:{}", entity.user_id.unwrap_or_default())
                } else {
                    format!("link:{}", entity.url.as_deref().unwrap_or_default())
                };
                hidden.push((position, normalize(label), identity));
                let Some(url) = entity.url.as_deref().filter(|_| entity.kind == "text_link") else {
                    continue;
                };
                url
            }
            _ => continue,
        };
        if let Some(value) = resolve(raw) {
            links.push((span, value));
        }
    }
    for token in TOKEN.find_iter(text) {
        let span = token.range();
        if covered
            .iter()
            .any(|other| other.start < span.end && span.start < other.end)
        {
            continue;
        }
        if independent(text, &span)
            && let Some(value) = resolve(token.as_str())
        {
            links.push((span, value));
        }
    }
    links.sort_by_key(|(span, _)| span.start);
    hidden.sort_unstable();
    Parsed { links, hidden }
}

/// Preserve the order and spelling of visible links and hidden text-link targets.
pub(crate) fn decision_destinations(authored: &Authored) -> Vec<String> {
    parse(authored, |raw| (!raw.trim().is_empty()).then(|| raw.to_owned()))
        .links
        .into_iter()
        .map(|(_, value)| value)
        .collect()
}

pub(crate) fn destinations(authored: &Authored) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    parse(authored, target)
        .links
        .into_iter()
        .map(|(_, value)| value)
        .filter(|value| seen.insert(value.clone()))
        .collect()
}

// Generic invitations and labels are too common to identify an advertisement
// after the destination has been removed. Keep the full prose in the digest.
fn distinctive(prose: &str, has_links: bool) -> bool {
    static GENERIC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"大家好|你们好|你好|您好|各位|大家|朋友们?|欢迎|加入|一起|交流|聊天|讨论|群组?|频道|社群",
            r"|这是|我的|我们|个人|主页|网站|网址|连结|链接|以下|这里|这边|点击|按此|查看|更多|详细|详情",
            r"|信息|资讯|内容|请|谢谢|感谢|支持|分享|多多|指教|关注|联系|联络|私信|私讯|加我",
        ))
        .unwrap()
    });
    static HAN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Han}").unwrap());
    static OFFER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"付费|收费|有偿|报酬|薪资|佣金|日结|招募|招收|招代理|招聘|招商|出售|代充|限时|优惠|[0-9一二三四五六七八九十百千万]+[元块]").unwrap()
    });
    let dense: String = prose.chars().filter(|c| c.is_alphanumeric()).collect();
    let len = dense.chars().count();
    if len < 9 || dense.chars().collect::<std::collections::HashSet<_>>().len() < 5 {
        return false;
    }
    let substantive = GENERIC.replace_all(&dense, "");
    let distinct = HAN.find_iter(&substantive).take(6).count() >= 6 || substantive.chars().count() >= 16;
    // Without a route, length alone supplies no evidence of an offer.
    (has_links && distinct || OFFER.is_match(&dense) || spam::profile_ad_lexicon(prose))
        && spam::seller_context(prose)
        && !crate::moderation::manual_caution(prose)
}

// The caller also requires the existing template eligibility checks, including
// visible text only, no buttons, no quoted entities and no malformed links.
pub(super) fn plain_bio_offer(authored: &Authored) -> bool {
    if authored.quote_text.is_some()
        || authored
            .entities
            .iter()
            .any(|entity| matches!(entity.kind.as_str(), "url" | "mention" | "phone_number" | "spoiler"))
    {
        return false;
    }
    let prepared = spam::prepare(authored);
    prepared.destinations.is_empty() && distinctive(&prepared.norm, false)
}

fn template(key: &[u8], authored: &Authored, parsed: &Parsed) -> Option<String> {
    if !parsed.hidden.is_empty()
        || parsed.links.is_empty() && TOKEN.is_match(&authored.text)
        || !authored.button_urls.is_empty()
        || authored.has_media
        || authored.has_rich_message
        || authored.from_rich_message
        || authored.carrier.is_some()
        || authored.forwarded
        || authored.via_bot.is_some()
        || authored.external_reply_text.is_some()
        || authored.entities.iter().any(|e| {
            matches!(
                e.kind.as_str(),
                "text_link"
                    | "text_mention"
                    | "email"
                    | "blockquote"
                    | "expandable_blockquote"
                    | "pre"
                    | "code"
                    | "bot_command"
            )
        })
    {
        return None;
    }
    let normalize_part = |s: &str| {
        spam::normalization::normalize(s)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut parts = Vec::with_capacity(parsed.links.len() + 1);
    let mut cursor = 0;
    for (span, value) in &parsed.links {
        let before = authored.text.get(cursor..span.start)?;
        let kind = if value.starts_with('@') {
            "handle"
        } else if value.starts_with("t.me/+") {
            "invite"
        } else if value.starts_with("https://") || value.starts_with("http://") {
            "url"
        } else {
            return None;
        };
        parts.push((normalize_part(before), kind));
        cursor = span.end;
    }
    parts.push((normalize_part(&authored.text[cursor..]), ""));
    let prose = parts
        .iter()
        .map(|(part, _)| part.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    if !prose.chars().any(char::is_alphanumeric) {
        return None;
    }
    // Typed fields prevent literal marker text, adjacent links or rearranged
    // fragments from impersonating a different sequence of visible spans.
    let encoded = serde_json::to_string(&parts).ok()?;
    if !parsed.links.is_empty() && distinctive(&prose, true) {
        Some(hashed(key, b"manual-template-v1", &encoded))
    } else {
        // Retain a separately keyed record without granting matching authority.
        let digest = hashed(key, b"manual-template-inactive-v1", &encoded);
        Some(format!("inactive-v1:{digest}"))
    }
}

pub(super) fn features(key: &[u8], authored: &Authored) -> TextFeatures {
    let parsed = parse(authored, target);
    let template = template(key, authored, &parsed);
    let text = normalize(authored.text.trim());
    let single = match parsed.links.as_slice() {
        [(span, value)]
            if parsed.hidden.is_empty()
                && authored.button_urls.is_empty()
                && &authored.text[span.clone()] == authored.text.trim() =>
        {
            Some(value)
        }
        _ => None,
    };
    let exact_text = single
        .filter(|value| value.starts_with('@') || value.starts_with("t.me/+"))
        .unwrap_or(&text);
    // Buttons can have signed URLs. They affect local identity but are never
    // returned by destinations(), which supplies the model's text evidence.
    let encoded = serde_json::to_string(&(exact_text, parsed.hidden, &authored.button_urls)).unwrap();
    let exact = hashed(key, b"manual-exact-v1", &encoded);
    let link = |value: &str| hashed(key, b"manual-destination-v1", value);
    let destination = single.map(|value| link(value));
    let mut links: Vec<_> = parsed.links.iter().map(|(_, value)| link(value)).collect();
    links.extend(
        authored
            .button_urls
            .iter()
            .filter_map(|url| target(url))
            .map(|value| link(&value)),
    );
    links.sort_unstable();
    links.dedup();

    let mut grams = Vec::new();
    if destination.is_none() {
        // Keep link labels, but do not let two long URLs alone make a body.
        // Deliberately omit forward metadata, buttons and reply context.
        let prepared = spam::prepare(&Authored {
            text: TOKEN.replace_all(&authored.text, " ").into_owned(),
            ..Authored::default()
        });
        for gram in spam::authored_grams(&prepared) {
            let digest = hashed(key, b"manual-gram-v1", &gram.to_string());
            grams.push(u64::from_str_radix(&digest[..16], 16).unwrap());
        }
        // Bottom-k sampling retains evidence throughout long messages.
        grams.sort_unstable();
        grams.dedup();
        grams.truncate(512);
    }
    TextFeatures {
        exact,
        template,
        destination,
        links,
        grams,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TextEntity;

    const KEY: &[u8] = b"fixture teaching key";

    fn message(text: &str) -> Authored {
        Authored {
            text: text.into(),
            ..Authored::default()
        }
    }

    fn sample(text: &str) -> TextFeatures {
        features(KEY, &message(text))
    }

    #[test]
    fn decisions_preserve_literal_links_without_changing_matching_keys() {
        let mut post = message("🦀 Link @Example_Shop @EXAMPLE_SHOP");
        let url = "https://EXAMPLE.org/A?A=%2F&b=1#Section";
        post.entities.push(crate::model::TextEntity {
            kind: "text_link".into(),
            offset: 3,
            length: 4,
            url: Some(url.into()),
            ..Default::default()
        });
        assert_eq!(decision_destinations(&post), [url, "@Example_Shop", "@EXAMPLE_SHOP"]);
        assert_eq!(
            destinations(&post),
            ["https://example.org/A?A=%2F&b=1#Section", "@example_shop"]
        );
        post.entities[0].url = Some("example-app://Shop/Item?Case=A".into());
        assert_eq!(decision_destinations(&post)[0], "example-app://Shop/Item?Case=A");
        assert_eq!(destinations(&post), ["@example_shop"]);
    }

    #[test]
    fn templates_bind_each_visible_route_kind_and_position_without_retaining_the_copy() {
        let original = "招募兼職每天三百元 https://example.com/one";
        let digest = sample(original).template.unwrap();
        assert_eq!(digest.len(), 32);
        assert_eq!(
            sample("招募兼职每天三百元  https://example.org/b?q=3")
                .template
                .as_ref(),
            Some(&digest)
        );
        assert_ne!(
            features(b"another key", &message(original)).template.as_ref(),
            Some(&digest)
        );
        for unrelated in [
            "招募兼職每天五百元 https://example.org",
            "招募兼職每天三百元 @example_seller",
            "招募兼職每天三百元 https://t.me/+ExampleInvite",
            "招募兼職每天三百元 https://example.com https://example.org",
            "招募兼職 https://example.com 每天三百元",
            "https://example.org 招募兼職每天三百元",
            "招募兼職每天三百元 [url] https://example.com",
        ] {
            let other = sample(unrelated).template.unwrap();
            assert_ne!(digest, other, "{unrelated}");
        }
        let two = sample("招募兼職每天三百元 @example_seller https://example.org")
            .template
            .unwrap();
        assert_eq!(
            sample("招募兼職每天三百元 @another_seller https://example.com")
                .template
                .unwrap(),
            two
        );
        assert_ne!(
            sample("招募兼職每天三百元 https://example.com @another_seller")
                .template
                .unwrap(),
            two
        );
    }

    #[test]
    fn generic_copy_is_archived_but_routes_without_prose_and_untrusted_links_are_excluded() {
        for text in [
            "歡迎大家加入交流群 https://example.org",
            "官方網站請點擊這裡 https://example.org",
            "大家好謝謝大家支持 https://example.org",
            "聯絡我 @example_seller",
            "招募兼職每天三百元",
            "小心詐騙，招募兼職每天三百元 https://example.org",
            "請勿聯絡，招募兼職每天三百元 @example_seller",
        ] {
            assert!(sample(text).template.unwrap().starts_with("inactive-v1:"), "{text}");
        }
        for text in [
            "https://example.org",
            "https://example.org https://example.com",
            "📢 https://example.org",
            "招募兼職每天三百元 https://alice@example.org",
            "招募兼職每天三百元 ftp://example.org",
        ] {
            assert!(sample(text).template.is_none(), "{text}");
        }
        let mut post = message("招募兼職每天三百元 https://example.org");
        post.entities.push(TextEntity {
            kind: "text_link".into(),
            offset: 0,
            length: 2,
            url: Some("https://example.com".into()),
            user_id: None,
        });
        assert!(features(KEY, &post).template.is_none());
        post.entities.clear();
        post.button_urls.push("https://example.com".into());
        assert!(features(KEY, &post).template.is_none());
        post.button_urls.clear();
        post.has_media = true;
        assert!(features(KEY, &post).template.is_none());
    }

    #[test]
    fn exact_preserves_case_and_internal_spacing_but_normalizes_nfc_and_lines() {
        let exact = sample("  Cafe\u{301}\r\n代充  方案 \n").exact;
        assert_eq!(exact, sample("Café\n代充  方案").exact);
        for other in ["café\n代充  方案", "Café\n代充 方案", "Café\n代充  方\u{200b}案"] {
            assert_ne!(exact, sample(other).exact);
        }
    }

    #[test]
    fn only_direct_telegram_links_alias_the_handle() {
        let handle = sample("@Example_Seller");
        assert!(handle.destination.is_some());
        assert_ne!(handle.exact, handle.links[0]);
        for raw in [
            "https://t.me/example_seller",
            "t.me/EXAMPLE_SELLER/",
            "https://telegram.me/Example_Seller",
            "https://example_seller.t.me/",
            "tg://resolve?domain=Example_Seller",
        ] {
            let direct = sample(raw);
            assert_eq!(direct.destination, handle.destination, "{raw}");
            assert_eq!(direct.exact, handle.exact, "{raw}");
        }
        for raw in [
            "https://t.me/example_seller/123",
            "t.me/example_seller?start=Demo",
            "https://t.me/example_seller#Offer",
            "tg://resolve?domain=Example_Seller&post=123",
        ] {
            let specific = sample(raw);
            assert!(specific.destination.is_some(), "{raw}");
            assert_ne!(specific.destination, handle.destination);
            assert_ne!(specific.exact, handle.exact);
            assert_eq!(specific.links.len(), 1);
            assert!(specific.grams.is_empty());
        }
        let embedded = sample("詳情 @example_seller");
        assert!(embedded.destination.is_none());
        assert_eq!(embedded.links, handle.links);
        assert_ne!(embedded.exact, handle.exact);
        let repeated = sample("@example_seller t.me/example_seller");
        assert!(repeated.destination.is_none());
        assert_eq!(repeated.links, handle.links);
    }

    #[test]
    fn full_paths_queries_fragments_and_invite_case_stay_distinct() {
        let full = sample("https://example.org/A/File?a=One&b=Two#Section");
        for raw in [
            "https://example.org",
            "https://example.org/A",
            "https://example.org/a/File?a=One&b=Two#Section",
            "https://example.org/A/File?a=one&b=Two#Section",
            "https://example.org/A/File?b=Two&a=One#Section",
            "https://example.org/A/File?a=One&b=Two#section",
            "https://example.org/A/File?a=One&b=Two",
        ] {
            let other = sample(raw);
            assert!(other.destination.is_some(), "{raw}");
            assert_ne!(full.exact, other.exact);
            assert_ne!(full.destination, other.destination);
        }
        let invite = sample("t.me/+Example_LiNk");
        assert_eq!(invite.exact, sample("https://t.me/joinchat/Example_LiNk").exact);
        assert_ne!(invite.destination, sample("t.me/+example_link").destination);
    }

    #[test]
    fn hidden_links_bind_the_label_and_utf16_position_without_leaking_other_context() {
        let mut post = message("🦉前往，前往");
        post.entities.push(TextEntity {
            kind: "text_link".into(),
            offset: 2,
            length: 2,
            url: Some("https://example.org/Offer?x=One#ABC".into()),
            ..Default::default()
        });
        let first = features(KEY, &post);
        assert!(first.destination.is_none());
        assert_eq!(destinations(&post), ["https://example.org/Offer?x=One#ABC"]);
        assert_eq!(first.links, sample("https://example.org/Offer?x=One#ABC").links);
        post.quote_text = Some("@quoted_contact".into());
        post.external_reply_text = Some("https://example.org/reply".into());
        post.forwarded = true;
        post.via_bot = Some("fixture_inline_bot".into());
        assert_eq!(destinations(&post), ["https://example.org/Offer?x=One#ABC"]);
        assert_eq!(first.exact, features(KEY, &post).exact);
        post.entities[0].offset = 5;
        assert_ne!(first.exact, features(KEY, &post).exact);
        post.entities[0].offset = 2;
        post.entities[0].url = Some("https://example.org/Offer?x=Two#ABC".into());
        assert_ne!(first.exact, features(KEY, &post).exact);
        post.entities[0].offset = 1;
        assert!(destinations(&post).is_empty());
        post.entities[0].offset = usize::MAX;
        assert!(destinations(&post).is_empty());
    }

    #[test]
    fn buttons_and_mentions_affect_local_identity_only() {
        let mut post = message("@fixture_seller");
        let plain = features(KEY, &post);
        post.button_urls.push("https://example.org/button?ticket=Red".into());
        let red = features(KEY, &post);
        assert!(red.destination.is_none());
        assert_eq!(red.links.len(), 2);
        assert_ne!(red.exact, plain.exact);
        post.button_urls[0] = "https://example.org/button?ticket=Blue".into();
        let blue = features(KEY, &post);
        assert_ne!(red.exact, blue.exact);
        assert_ne!(red.links, blue.links);
        assert_eq!(destinations(&post), ["@fixture_seller"]);
        post.entities.push(TextEntity {
            kind: "text_mention".into(),
            length: post.text.encode_utf16().count(),
            user_id: Some(42),
            ..Default::default()
        });
        let mention = features(KEY, &post);
        assert!(destinations(&post).is_empty());
        post.entities[0].user_id = Some(43);
        assert_ne!(mention.exact, features(KEY, &post).exact);
    }

    #[test]
    fn no_aliases_from_email_redirects_or_deceptive_labels() {
        for text in [
            "user@example.com",
            "@example_seller\u{200b}suffix",
            "@example_seller/123",
        ] {
            assert!(destinations(&message(text)).is_empty(), "{text}");
        }
        let redirect = "https://example.org/go/@nested_handle?url=https://t.me/fixture_bot#Section";
        let mut post = message(&format!("user@example.com {redirect} @fixture_sales"));
        assert_eq!(destinations(&post), [redirect, "@fixture_sales"]);
        assert!(features(KEY, &post).destination.is_none());
        assert!(features(KEY, &post).grams.is_empty());
        post = message("@decoy_contact");
        post.entities.push(TextEntity {
            kind: "text_link".into(),
            offset: 0,
            length: post.text.encode_utf16().count(),
            url: Some("https://t.me/fixture_sales".into()),
            ..Default::default()
        });
        assert_eq!(destinations(&post), ["@fixture_sales"]);
        let linked = features(KEY, &post);
        assert!(linked.destination.is_none());
        assert_ne!(linked.exact, sample("@decoy_contact").exact);
    }

    #[test]
    fn similarity_uses_substantive_normalized_text_and_a_keyed_bounded_set() {
        let original = message("陽光星球提供雲端服務和會員帳號，各種方案歡迎聯繫客服詢問 @fixture_sales");
        let other = sample("阳光星球提供云端服务和会员帐号，各种方案欢迎联系客服询问 @other_contact");
        let first = features(KEY, &original);
        assert_ne!(first.exact, other.exact);
        assert!(first.grams.len() >= 15);
        assert_eq!(first.grams, other.grams);
        let changed_key = features(b"another synthetic key", &original);
        assert_ne!(first.grams, changed_key.grams);
        assert_ne!(first.exact, changed_key.exact);
        assert_ne!(first.links, changed_key.links);
        assert!(sample("短文 @fixture_sales").grams.is_empty());
        assert!(sample(&"重複".repeat(64)).grams.is_empty());
        let long: String = (0x4e00..0x5200).filter_map(char::from_u32).collect();
        let grams = sample(&long).grams;
        assert_eq!(grams.len(), 512);
        assert!(grams.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
