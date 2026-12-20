use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use unicode_properties::UnicodeEmoji;
use unicode_segmentation::UnicodeSegmentation;
use url::{Host, Url};

use super::public_suffix::registrable_domain;
use super::{DestKind, Destination, normalization};
use crate::model::Authored;

pub(super) const POINTERS: &str = "➡→⇒⟹▶►👉☞⬅←⇐◀◄👈☜⬇⬆↓↑🔥✅☎📞";

type Identity = (DestKind, String, bool);

static TEXT_DESTINATION: LazyLock<Regex> =
    LazyLock::new(|| destination_regex(r"(?:[A-Za-z0-9][A-Za-z0-9_-]*\.)+[A-Za-z]{2,}"));

static VISIBLE_DESTINATION: LazyLock<Regex> =
    LazyLock::new(|| destination_regex(r"(?:[\p{L}\p{N}][\p{L}\p{N}\p{M}-]*[.。．｡])+[\p{L}\p{N}][\p{L}\p{N}\p{M}-]*"));

static CONTACT_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?x) \b(?:tel|sms|smsto|callto|sip|sips|fax|mailto|xmpp|tg|whatsapp|viber):[^\s<>"“”‘’]+
           | @[\p{{L}}\p{{N}}_]+
           | {}"#,
        VISIBLE_DESTINATION.as_str()
    ))
    .expect("contact token regex")
});

fn destination_regex(bare_domain: &str) -> Regex {
    Regex::new(&format!(
        r#"(?x)
        @[A-Za-z][A-Za-z0-9_]{{3,31}}
        | [A-Za-z][A-Za-z0-9+.-]*://[^\s<>"“”‘’…，。！？；：、（）「」『』【】]+
        | {bare_domain}
          (?::[0-9]+)?(?:[/\?\#][^\s<>"“”‘’…，。！？；：、（）「」『』【】]*)?
        "#,
    ))
    .expect("destination regex")
}

static HANDLE_NEIGHBOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}\p{M}\p{Cf}_&&[^\p{Han}]]").expect("handle boundary regex"));

static URL_NEIGHBOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}\p{M}\p{Cf}_-]").expect("URL boundary regex"));

static HAN_PROSE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{Han}+$").expect("Han prose regex"));

const BARE_TLDS: &[&str] = &[
    "com", "net", "org", "io", "me", "ai", "app", "dev", "xyz", "top", "vip", "cc", "co", "shop", "site", "online",
    "store", "link", "click", "live", "tk", "ml", "ga", "cf", "gq", "pw", "ru", "cn", "hk", "tw", "jp", "kr", "sg",
    "uk", "de", "us", "info", "biz",
];

const TELEGRAM_WEB_HOSTS: &[&str] = &[
    "t.me",
    "www.t.me",
    "telegram.me",
    "www.telegram.me",
    "telegram.dog",
    "www.telegram.dog",
];

const TELEGRAM_SYSTEM_SEGMENTS: &[&str] = &[
    "addstickers",
    "addemoji",
    "addtheme",
    "addlist",
    "setlanguage",
    "share",
    "iv",
    "proxy",
    "socks",
    "c",
    "boost",
    "login",
    "confirmphone",
    "bg",
    "invoice",
    "giftcode",
    "nft",
    "m",
    "contact",
    "stars",
    "premium_offer",
];

pub(super) fn extract(authored: &Authored) -> Vec<Destination> {
    let text = &authored.text;
    let mut found = Vec::new();
    let mut entity_spans = Vec::new();
    if !authored.entities.is_empty() {
        let offsets = utf16_boundaries(text);
        for entity in &authored.entities {
            let Some(end) = entity.offset.checked_add(entity.length) else {
                continue;
            };
            let (Some(start), Some(end)) = (
                offsets.get(entity.offset).copied().flatten(),
                offsets.get(end).copied().flatten(),
            ) else {
                continue;
            };
            if start == end {
                continue;
            }
            let span = start..end;
            let visible = &text[span.clone()];
            let identities = match entity.kind.as_str() {
                "mention" => handle(visible).into_iter().collect(),
                "url" => {
                    let identities = link(visible, true).unwrap_or_default();
                    if !identities.is_empty() {
                        // The entity has an explicit boundary. A shorter plain-text
                        // interpretation could assign it a different registry key.
                        entity_spans.push((span.clone(), false));
                    }
                    identities
                }
                "text_mention" => {
                    entity_spans.push((span, false));
                    continue;
                }
                "text_link" => {
                    entity_spans.push((span.clone(), true));
                    entity
                        .url
                        .as_deref()
                        .and_then(|url| link(url, true))
                        .unwrap_or_default()
                }
                _ => continue,
            };
            if !identities.is_empty() {
                let framed = pointer_adjacent(text, &span);
                found.extend(
                    identities
                        .into_iter()
                        .map(|identity| (span.start, destination(identity, framed))),
                );
            }
        }
    }

    for (span, destination) in text_occurrences(text) {
        if entity_spans.iter().any(|(label, allows_handle)| {
            span.start < label.end
                && label.start < span.end
                && !(*allows_handle
                    && label.start <= span.start
                    && span.end <= label.end
                    && text[span.clone()].starts_with('@'))
        }) {
            continue;
        }
        found.push((span.start, destination));
    }

    found.sort_by_key(|(start, _)| *start);
    if authored.carrier.is_some() {
        found.retain_mut(|(_, destination)| {
            if authored.carrier.as_deref() == Some("contact") && destination.kind == DestKind::Url {
                let Some(key) = contact_host_key(destination) else {
                    return false;
                };
                destination.kind = DestKind::Host;
                destination.value = key;
            }
            !destination.value.contains(char::is_numeric)
        });
    }
    if authored.via_bot.is_some() {
        found.extend(
            authored
                .button_urls
                .iter()
                .filter_map(|url| link(url, true))
                .flatten()
                .map(|identity| (text.len(), destination(identity, false))),
        );
    }
    let mut indices: HashMap<(DestKind, String), usize> = HashMap::new();
    let mut destinations: Vec<Destination> = Vec::new();
    for (_, destination) in found {
        match indices.entry((destination.kind, destination.value.clone())) {
            Entry::Occupied(entry) => destinations[*entry.get()].framed |= destination.framed,
            Entry::Vacant(entry) => {
                entry.insert(destinations.len());
                destinations.push(destination);
            }
        }
    }
    destinations
}

pub(super) fn text_occurrences(text: &str) -> Vec<(Range<usize>, Destination)> {
    occurrences(text, &TEXT_DESTINATION, false)
}

/// Normalize before identifying links, then remove numeric characters from the remaining prose.
pub(crate) fn contact_text(raw: &str) -> String {
    // Preserve numeric status even when NFKC would turn a character into letters.
    let marked = raw.replace(char::is_numeric, "0");
    let normalized = normalization::normalize(&marked);
    let mut safe = CONTACT_TOKEN
        .replace_all(&normalized, |capture: &regex::Captures<'_>| {
            let matched = capture.get(0).unwrap();
            let token = trim_prose_punctuation(matched.as_str());
            // Removing digits from an identifier could point to a different account.
            if token.contains(char::is_numeric) {
                return String::new();
            }
            if token.starts_with('@') {
                return matched.as_str().to_owned();
            }
            let retained = contact_link_normalized(token).unwrap_or_default();
            retained + &matched.as_str()[token.len()..]
        })
        .into_owned();
    safe.retain(|c| !c.is_numeric());
    safe
}

pub(crate) fn contact_link(raw: &str) -> Option<String> {
    if raw.contains(char::is_numeric) {
        return None;
    }
    contact_link_normalized(normalization::normalize(raw).trim())
}

fn contact_link_normalized(raw: &str) -> Option<String> {
    if raw.contains(char::is_numeric) {
        return None;
    }
    if let Some((_, name, _)) = handle(raw) {
        return (!name.contains(char::is_numeric)).then(|| format!("@{name}"));
    }
    if raw.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\') {
        return None;
    }
    let (scheme, rest) = split_scheme(raw).unwrap_or(("https", raw));
    if !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        || !scheme
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'.' | b'-'))
    {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    if authority.is_empty() || authority.contains(['%', '@']) {
        return None;
    }
    // Parse the authority alone. The path is inspected literally for Telegram
    // usernames, and never enters a URL parser or query decoder.
    let url = Url::parse(&format!("https://{authority}")).ok()?;
    let host = url.host_str()?.trim_end_matches('.');
    let path = tail.split(['?', '#']).next()?;
    if matches!(scheme, "http" | "https")
        && url.port().is_none()
        && authority == host
        && let Some((DestKind::Handle, name, _)) = telegram_web_link(host, path)
        && !name.contains(char::is_numeric)
    {
        return Some(format!("@{name}"));
    }
    let domain = registrable_domain(host)?;
    (!domain.contains(char::is_numeric)).then(|| format!("https://{domain}"))
}

fn contact_host_key(destination: &Destination) -> Option<String> {
    let domain = destination.value.strip_suffix('/')?;
    (registrable_domain(domain) == Some(domain)).then(|| format!("host:{domain}"))
}

// Only used to locate an already extracted identity in the original text.
// Entity metadata may have identified a bare domain with any TLD.
pub(super) fn visible_occurrences(text: &str, prepared: &[Destination]) -> Vec<(Range<usize>, Destination)> {
    let known: HashSet<_> = prepared.iter().map(|dest| (dest.kind, dest.value.as_str())).collect();
    let mut visible = occurrences(text, &VISIBLE_DESTINATION, true);
    visible.retain_mut(|(_, dest)| {
        if known.contains(&(dest.kind, dest.value.as_str())) {
            return true;
        }
        if dest.kind == DestKind::Url
            && let Some(key) = contact_host_key(dest)
            && known.contains(&(DestKind::Host, &key))
        {
            dest.kind = DestKind::Host;
            dest.value = key;
            return true;
        }
        false
    });
    let exact_count = visible.len();

    // Plain-text Telegram and Han prose boundaries can differ from exact URL
    // boundaries. Prefer a complete known URL over an overlapping inferred one.
    for (span, dest) in text_occurrences(text) {
        if !known.contains(&(dest.kind, dest.value.as_str())) {
            continue;
        }
        let exact = &visible[..exact_count];
        let index = exact.partition_point(|(existing, _)| existing.end <= span.start);
        if exact.get(index).is_none_or(|(existing, _)| existing.start >= span.end) {
            visible.push((span, dest));
        }
    }
    visible
}

fn occurrences(text: &str, pattern: &Regex, exact_urls: bool) -> Vec<(Range<usize>, Destination)> {
    let mut found = Vec::new();
    let mut start = 0;
    if text.chars().any(is_pointer) {
        for (end, grapheme) in text
            .grapheme_indices(true)
            .filter(|(_, grapheme)| pointer_grapheme(grapheme))
        {
            scan_text(text, start..end, pattern, exact_urls, &mut found);
            start = end + grapheme.len();
        }
    }
    scan_text(text, start..text.len(), pattern, exact_urls, &mut found);
    found
}

fn scan_text(
    text: &str,
    segment: Range<usize>,
    pattern: &Regex,
    exact_urls: bool,
    found: &mut Vec<(Range<usize>, Destination)>,
) {
    let segment_start = segment.start;
    let content = &text[segment];
    for matched in pattern.find_iter(content) {
        let raw = matched.as_str();
        let token = trim_prose_punctuation(raw);
        let before = &content[..matched.start()];
        let after = &content[matched.start() + token.len()..];
        let (token, identities) = if raw.starts_with('@') {
            if before.char_indices().next_back().is_some_and(|(index, c)| {
                matches!(c, '@' | '_' | '.' | '+' | '-')
                    || (c.is_alphanumeric() && HANDLE_NEIGHBOR.is_match(&before[index..]))
            }) || HANDLE_NEIGHBOR.is_match(after)
            {
                continue;
            }
            (token, handle(token).into_iter().collect())
        } else {
            if before.char_indices().next_back().is_some_and(|(index, c)| {
                matches!(c, '@' | '.' | '/' | '\\' | '-') || HANDLE_NEIGHBOR.is_match(&before[index..])
            }) {
                continue;
            }
            if token.len() == raw.len() && URL_NEIGHBOR.is_match(after) {
                continue;
            }
            if exact_urls {
                (token, link(token, true).unwrap_or_default())
            } else {
                plain_link(token)
            }
        };
        if !identities.is_empty() {
            let start = segment_start + matched.start();
            let span = start..start + token.len();
            let framed = pointer_adjacent(text, &span);
            found.extend(
                identities
                    .into_iter()
                    .map(|identity| (span.clone(), destination(identity, framed))),
            );
        }
    }
}

fn destination((kind, value, is_bot): Identity, framed: bool) -> Destination {
    Destination {
        kind,
        value,
        is_bot,
        framed,
    }
}

fn utf16_boundaries(text: &str) -> Vec<Option<usize>> {
    let mut offsets = vec![Some(0)];
    for (start, ch) in text.char_indices() {
        if ch.len_utf16() == 2 {
            offsets.push(None);
        }
        offsets.push(Some(start + ch.len_utf8()));
    }
    offsets
}

fn handle(raw: &str) -> Option<Identity> {
    handle_username(raw.strip_prefix('@')?)
}

pub(super) fn handle_username(username: &str) -> Option<Identity> {
    if !(4..=32).contains(&username.len())
        || !username.starts_with(|c: char| c.is_ascii_alphabetic())
        || !username.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return None;
    }
    let value = username.to_ascii_lowercase();
    let is_bot = value.ends_with("bot");
    Some((DestKind::Handle, value, is_bot))
}

fn plain_link(raw: &str) -> (&str, Vec<Identity>) {
    let identities = link(raw, false).unwrap_or_default();
    // Plain text can run a Telegram web path straight into CJK prose or an emoji.
    if matches!(identities.as_slice(), [(DestKind::Url, value, _)] if !value.starts_with("tg://"))
        && let Some((start, _)) = raw.char_indices().find(|(_, c)| !c.is_ascii())
        && (HAN_PROSE.is_match(&raw[start..])
            || raw[start..].graphemes(true).all(|cluster| {
                cluster
                    .chars()
                    .next()
                    .is_some_and(|c| !c.is_ascii() && c.is_emoji_char())
            }))
        && let Some(handles) = link(&raw[..start], false)
        && matches!(handles.first(), Some((DestKind::Handle, ..)))
    {
        return (&raw[..start], handles);
    }
    (raw, identities)
}

fn split_scheme(raw: &str) -> Option<(&str, &str)> {
    raw.split_once("://")
        .filter(|(scheme, _)| !scheme.contains(['/', '?', '#']))
}

pub(crate) fn is_button_destination(raw: &str) -> bool {
    link(raw, true).is_some_and(|items| !items.is_empty())
}

fn link(raw: &str, allow_unlisted_bare_host: bool) -> Option<Vec<Identity>> {
    if raw.contains(|c: char| c.is_control() || c.is_whitespace() || c == '\\') {
        return None;
    }
    let explicit = split_scheme(raw);
    let (url, authority_and_path) = match explicit {
        Some((_, rest)) => (Url::parse(raw).ok()?, rest),
        None => (Url::parse(&format!("https://{raw}")).ok()?, raw),
    };
    let path_start = authority_and_path
        .find(['/', '?', '#'])
        .unwrap_or(authority_and_path.len());
    let (authority, path_query_fragment) = authority_and_path.split_at(path_start);
    let has_userinfo = authority.contains('@');
    let host_and_port = authority.rsplit('@').next()?;
    let raw_host = if host_and_port.starts_with('[') {
        &host_and_port[..=host_and_port.find(']')?]
    } else {
        host_and_port.split(':').next()?
    };
    let literal_host = raw_host.to_lowercase();
    let without_fragment = path_query_fragment.split('#').next()?;
    let (path, query) = without_fragment.split_once('?').unwrap_or((without_fragment, ""));
    let web = matches!(url.scheme(), "http" | "https");
    if web && raw_host.is_empty() {
        return None;
    }
    if explicit.is_none()
        && !allow_unlisted_bare_host
        && !literal_host
            .rsplit_once('.')
            .is_some_and(|(_, tld)| BARE_TLDS.contains(&tld))
    {
        return None;
    }

    // Inspect the literal authority and path before assigning a Telegram identity.
    // URL parsing can map non-ASCII hosts or simplify dot segments.
    if raw_host.is_ascii() && !has_userinfo && url.port().is_none() {
        if web
            && url.host_str() == Some(literal_host.as_str())
            && let Some(identity) = telegram_web_link(&literal_host, path)
        {
            return Some(vec![identity]);
        }
        if url.scheme() == "tg" && matches!(path, "" | "/") {
            let identities = telegram_deep_links(&url, &literal_host);
            if !identities.is_empty() {
                return Some(identities);
            }
        }
    }

    if explicit.is_none() && !allow_unlisted_bare_host && raw_host.contains('_') {
        return None;
    }
    let canonical_host = url
        .host_str()
        .and_then(|host| Host::parse(host).ok())
        .map(|host| host.to_string());
    let host = match canonical_host.as_deref() {
        // A lookalike or escaped Telegram authority that the URL parser maps to
        // Telegram must also stay distinct from its literal generic URL key.
        Some(host) if url.scheme() != "tg" && !telegram_host(host) => host,
        _ => &literal_host,
    };
    let mut key = String::new();
    if !web {
        key.push_str(url.scheme());
        key.push_str("://");
    }
    key.push_str(host);
    if let Some(port) = url.port() {
        key.push(':');
        key.push_str(&port.to_string());
    }
    key.push_str(if web && path.is_empty() { "/" } else { path });
    if url.scheme() == "tg" {
        append_telegram_query(&mut key, query);
    } else if let Some(identity_fields) = platform_identity_fields(host, path) {
        append_platform_query(&mut key, query, identity_fields);
    }
    Some(vec![(DestKind::Url, key.to_lowercase(), false)])
}

fn telegram_web_link(host: &str, path: &str) -> Option<Identity> {
    if !TELEGRAM_WEB_HOSTS.contains(&host) {
        return if matches!(path, "" | "/") {
            handle_username(host.strip_suffix(".t.me")?)
        } else {
            None
        };
    }

    let path = path.strip_prefix('/')?;
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut parts = path.split('/');
    let first = parts.next()?;
    if telegram_system_segment(first) {
        return None;
    }
    match (first, parts.next(), parts.next(), parts.next()) {
        (slug, None, None, None) => match slug.strip_prefix('+') {
            Some(hash) => invite(hash),
            None => handle_username(slug),
        },
        ("joinchat", Some(hash), None, None) => invite(hash),
        ("s", Some(username), None, None) => handle_username(username),
        (username, Some(post), None, None) | ("s", Some(username), Some(post), None)
            if !post.is_empty() && post.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            handle_username(username)
        }
        _ => None,
    }
}

fn telegram_system_segment(segment: &str) -> bool {
    TELEGRAM_SYSTEM_SEGMENTS
        .iter()
        .any(|reserved| segment.eq_ignore_ascii_case(reserved))
}

fn telegram_deep_links(url: &Url, host: &str) -> Vec<Identity> {
    let (field, parse): (_, fn(&str) -> Option<Identity>) = match host {
        "resolve" => ("domain", handle_username),
        "join" => ("invite", invite),
        _ => return Vec::new(),
    };
    url.query_pairs()
        .filter(|(name, _)| name.eq_ignore_ascii_case(field))
        .filter_map(|(_, value)| parse(&value))
        .collect()
}

fn invite(hash: &str) -> Option<Identity> {
    (!hash.is_empty()
        && hash
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')))
    .then(|| (DestKind::Tme, format!("t.me/+{hash}"), false))
}

pub(super) fn url_host_key(destination: &Destination) -> Option<String> {
    if destination.kind != DestKind::Url {
        return None;
    }
    let value = &destination.value;
    let parsed = if let Some((scheme, _)) = split_scheme(value) {
        if scheme == "tg" {
            return None;
        }
        Url::parse(value)
    } else {
        Url::parse(&format!("https://{value}"))
    }
    .ok()?;
    let Host::Domain(host) = Host::parse(parsed.host_str()?).ok()? else {
        return None;
    };
    let host = host.trim_end_matches('.');
    // Inspect the literal key because parsing the URL can erase dot segments or decode its host.
    if TELEGRAM_WEB_HOSTS.contains(&host)
        && value.split_once('/').is_some_and(|(literal_host, path)| {
            literal_host == host && path.split('/').next().is_some_and(telegram_system_segment)
        })
    {
        return None;
    }
    if platform_identity_fields(host, parsed.path()).is_some() {
        return None;
    }
    registrable_domain(host).map(|domain| format!("host:{domain}"))
}

fn in_domain(host: &str, domain: &str) -> bool {
    host == domain || host.strip_suffix(domain).is_some_and(|prefix| prefix.ends_with('.'))
}

fn telegram_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    ["t.me", "telegram.me", "telegram.dog"]
        .iter()
        .any(|domain| in_domain(host, domain))
}

const SHARED_PLATFORMS: &[(&str, &[&str])] = &[
    ("youtube.com", &["v", "list"]),
    ("youtu.be", &["v", "list"]),
    ("github.com", &[]),
    ("google.com", &["id", "formkey", "gid", "cid", "query_place_id"]),
    ("x.com", &["tweet_id", "user_id", "screen_name"]),
    ("twitter.com", &["tweet_id", "user_id", "screen_name"]),
    ("facebook.com", &["id", "story_fbid", "fbid", "v", "set"]),
    ("instagram.com", &[]),
    ("telegra.ph", &[]),
    ("medium.com", &[]),
    ("notion.so", &[]),
    ("notion.site", &[]),
    ("reddit.com", &[]),
    ("discord.gg", &[]),
    ("discord.com", &[]),
    ("bilibili.com", &["bvid", "aid", "cid", "ep_id", "season_id", "p"]),
    ("zhihu.com", &[]),
    ("weibo.com", &["id", "mid", "uid"]),
    ("apple.com", &["id", "i"]),
    ("microsoft.com", &["id", "productid"]),
    ("openai.com", &[]),
    ("anthropic.com", &[]),
    ("claude.ai", &[]),
    ("chatgpt.com", &[]),
];

fn platform_identity_fields(host: &str, path: &str) -> Option<&'static [&'static str]> {
    let host = host.trim_end_matches('.');
    let path = path.trim_end_matches('/');
    match host {
        "google.com" | "www.google.com" | "m.google.com" if path.eq_ignore_ascii_case("/search") => {
            return Some(&["q"]);
        }
        "google.com" | "www.google.com" | "maps.google.com" if path.eq_ignore_ascii_case("/maps/search") => {
            return Some(&["query", "query_place_id"]);
        }
        _ => {}
    }
    SHARED_PLATFORMS
        .iter()
        .find_map(|(domain, fields)| in_domain(host, domain).then_some(*fields))
}

fn append_platform_query(key: &mut String, query: &str, identity_fields: &[&str]) {
    if identity_fields.is_empty() {
        return;
    }
    let mut parameters: Vec<_> = url::form_urlencoded::parse(query.as_bytes())
        .filter(|(name, _)| identity_fields.contains(&name.as_ref()))
        .collect();
    // Repeated fields can affect which value a platform selects.
    parameters.sort_by(|(left, _), (right, _)| left.cmp(right));
    if !parameters.is_empty() {
        key.push('?');
        let start = key.len();
        url::form_urlencoded::Serializer::for_suffix(key, start).extend_pairs(parameters);
    }
}

fn query_name(parameter: &str) -> &str {
    parameter.split_once('=').map_or(parameter, |(name, _)| name)
}

fn append_telegram_query(key: &mut String, query: &str) {
    let mut parameters: Vec<_> = query
        .split('&')
        .filter(|parameter| !parameter.is_empty())
        .filter(|parameter| {
            let name = query_name(parameter);
            let decoded = url::form_urlencoded::parse(name.as_bytes()).next();
            let lower = decoded
                .as_ref()
                .map_or(name, |(name, _)| name.as_ref())
                .to_ascii_lowercase();
            !lower.starts_with("utm_") && !matches!(lower.as_str(), "fbclid" | "gclid" | "si" | "feature")
        })
        .collect();
    // Preserve the relative order of repeated keys, which may affect the selected value.
    parameters.sort_by_key(|parameter| query_name(parameter));
    if !parameters.is_empty() {
        key.push('?');
        key.push_str(&parameters.join("&"));
    }
}

fn trim_prose_punctuation(mut token: &str) -> &str {
    while let Some(ch) = token.chars().next_back() {
        let opener = match ch {
            ')' => '(',
            ']' => '[',
            '}' => '{',
            '.' | ',' | '!' | '?' | ';' | ':' | '\'' => {
                token = &token[..token.len() - 1];
                continue;
            }
            _ => break,
        };
        let closers = token.bytes().filter(|&byte| byte == ch as u8).count();
        let openers = token.bytes().filter(|&byte| byte == opener as u8).count();
        if closers <= openers {
            break;
        }
        token = &token[..token.len() - 1];
    }
    token
}

fn is_pointer(ch: char) -> bool {
    POINTERS.contains(ch)
}

fn pointer_grapheme(grapheme: &str) -> bool {
    grapheme.chars().any(is_pointer)
}

pub(super) fn pointer_adjacent(text: &str, span: &Range<usize>) -> bool {
    let space_or_selector = |c: char| c.is_whitespace() || matches!(c, '\u{fe0e}' | '\u{fe0f}');
    let left = text[..span.start].trim_end_matches(space_or_selector);
    let right = text[span.end..].trim_start_matches(space_or_selector);
    left.graphemes(true).next_back().is_some_and(pointer_grapheme)
        && right.graphemes(true).next().is_some_and(pointer_grapheme)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TextEntity;

    fn entity(text: &str, label: &str, kind: &str, target: Option<&str>) -> TextEntity {
        let start = text.find(label).unwrap();
        TextEntity {
            kind: kind.into(),
            offset: text[..start].encode_utf16().count(),
            length: label.encode_utf16().count(),
            url: target.map(String::from),
            ..TextEntity::default()
        }
    }

    #[test]
    fn utf16_entities_keep_text_link_handles_and_ignore_mention_labels() {
        let text = "🎊➡️ @Shown_bot ⬅️ @Named_bot Example.ORG/Path";
        let destinations = extract(&Authored {
            text: text.into(),
            entities: vec![
                entity(
                    text,
                    "@Shown_bot",
                    "text_link",
                    Some("https://Telegram.Dog/Actual_Bot?start=1#other"),
                ),
                entity(text, "@Named_bot", "text_mention", None),
                entity(text, "Example.ORG/Path", "url", None),
            ],
            quote_text: Some("@Quoted_bot".into()),
            external_reply_text: Some("@Preview_bot".into()),
            ..Authored::default()
        });
        assert_eq!(
            destinations,
            [
                Destination {
                    kind: DestKind::Handle,
                    value: "actual_bot".into(),
                    is_bot: true,
                    framed: true,
                },
                Destination {
                    kind: DestKind::Handle,
                    value: "shown_bot".into(),
                    is_bot: true,
                    framed: true,
                },
                Destination {
                    kind: DestKind::Url,
                    value: "example.org/path".into(),
                    is_bot: false,
                    framed: false,
                },
            ]
        );
    }

    #[test]
    fn plain_text_finds_links_and_merges_frame_evidence() {
        let text = "(@Contact_bot) 👉️@CONTACT_BOT👈 t.me/News_Channel \
                    →TELEGRAM.ME/NEWS_CHANNEL#post⬅ https://Example.org/Path?q=1), \
                    mail user@otherbot.example";
        let destinations = extract(&Authored {
            text: text.into(),
            entities: vec![entity(text, "@Contact_bot", "mention", None)],
            ..Authored::default()
        });
        let identities: Vec<_> = destinations
            .iter()
            .map(|d| (d.kind, d.value.as_str(), d.is_bot, d.framed))
            .collect();
        assert_eq!(
            identities,
            [
                (DestKind::Handle, "contact_bot", true, true),
                (DestKind::Handle, "news_channel", false, true),
                (DestKind::Url, "example.org/path", false, false),
            ]
        );
    }

    #[test]
    fn telegram_system_paths_are_urls_without_host_keys() {
        for (raw, key) in [
            ("https://T.ME/AdDStIcKeRs/123", "t.me/addstickers/123"),
            ("t.me/GIFTCODE/AbC", "t.me/giftcode/abc"),
            ("t.me/PREMIUM_OFFER/", "t.me/premium_offer/"),
            (
                "https://www.Telegram.Me/AdDStIcKeRs/123",
                "www.telegram.me/addstickers/123",
            ),
            ("https://telegram.dog/AdDStIcKeRs/123", "telegram.dog/addstickers/123"),
        ] {
            let destinations = extract(&Authored {
                text: raw.into(),
                ..Authored::default()
            });
            let [destination] = destinations.as_slice() else {
                panic!("expected one destination for {raw}, got {destinations:?}");
            };
            assert_eq!(destination.kind, DestKind::Url, "{raw}");
            assert_eq!(destination.value, key, "{raw}");
            assert_eq!(url_host_key(destination), None, "{raw}");
        }

        assert_eq!(
            link("t.me/AdDStIcKeRs_Fan/123", false),
            Some(vec![(DestKind::Handle, "addstickers_fan".into(), false)])
        );

        for (raw, key) in [
            ("https://%74.me/AddStickers/123", "%74.me/addstickers/123"),
            ("https://t.me/../AddStickers/123", "t.me/../addstickers/123"),
        ] {
            let destinations = extract(&Authored {
                text: raw.into(),
                ..Authored::default()
            });
            let [destination] = destinations.as_slice() else {
                panic!("expected one destination for {raw}, got {destinations:?}");
            };
            assert_eq!(destination.kind, DestKind::Url, "{raw}");
            assert_eq!(destination.value, key, "{raw}");
            assert_eq!(url_host_key(destination).as_deref(), Some("host:t.me"), "{raw}");
        }
    }

    #[test]
    fn raw_lookalikes_do_not_inherit_identity() {
        let destinations = extract(&Authored {
            text: "＠Sample_bot @Ｓample_bot @Sample_bot\u{200b} @Sample_bоt \
                   https://ｔ.me/Sample_bot https://%74.me/Sample_bot \
                   https://t.me/../Sample_bot https://t.me.evil/Sample_bot"
                .into(),
            ..Authored::default()
        });
        assert!(
            destinations
                .iter()
                .all(|d| d.value != "sample_bot" && d.value != "t.me/sample_bot")
        );
    }

    #[test]
    fn malformed_entities_do_not_hide_valid_text() {
        let authored = Authored {
            text: "🎊 @Contact_bot".into(),
            entities: vec![
                TextEntity {
                    kind: "text_link".into(),
                    offset: 1,
                    length: 1,
                    url: Some("https://t.me/Hidden_bot".into()),
                    ..TextEntity::default()
                },
                TextEntity {
                    kind: "text_mention".into(),
                    offset: usize::MAX,
                    length: 2,
                    ..TextEntity::default()
                },
            ],
            ..Authored::default()
        };
        let destinations = extract(&authored);
        assert_eq!(destinations.len(), 1);
        assert_eq!(destinations[0].value, "contact_bot");
    }
}
