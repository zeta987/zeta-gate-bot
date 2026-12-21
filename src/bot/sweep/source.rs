//! Parse one sweep source. A link only identifies a chat, never a scan cursor or permission.

use crate::bot::targets::{numeric_id, valid_public_handle};
use crate::tg::Bot;

const OFFSET: i64 = 1_000_000_000_000;
const MAX_PEER: i64 = 997_852_516_352;
const MAX_DIALOG: i64 = OFFSET + MAX_PEER;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Source<'a> {
    Id(i64),
    // Web K uses the same signed peer notation for groups and supergroups.
    WebPeer(i64),
    Handle(&'a str),
    Search(&'a str),
}

pub(super) fn parse(args: &str) -> Option<(Source<'_>, i64)> {
    let args = args.trim();
    let mut words = args.split_whitespace();
    let Some(first) = words.next() else {
        return Some((Source::Search(""), 0));
    };
    let source = if let Some(handle) = first.strip_prefix('@') {
        valid_public_handle(handle).then_some(Source::Handle(handle))?
    } else if first.contains('/') {
        link(first)?
    } else if first.starts_with('-') || first.starts_with(char::is_numeric) {
        let digits = first.strip_prefix('-').unwrap_or(first);
        if digits.starts_with('0') {
            return None;
        }
        let id = numeric_id(first)?;
        Source::Id(match id {
            // Never reinterpret an explicit negative ID as a peer number.
            id if (-MAX_DIALOG..0).contains(&id) && id != -OFFSET => id,
            1..=MAX_PEER => -OFFSET - id,
            id if (OFFSET + 1..=MAX_DIALOG).contains(&id) => -id,
            _ => return None,
        })
    } else {
        // A title can contain spaces and end in digits. Never fall back to a
        // title search for commands, malformed links or multiple targets.
        if args.contains(['/', '\\', ':', '.', '@', '#', '?', '%'])
            || args.split_whitespace().any(|s| s.starts_with(['+', '-']))
        {
            return None;
        }
        return Some((Source::Search(args), 0));
    };
    let after = match words.next() {
        Some(cursor) if !matches!(source, Source::WebPeer(_)) && !cursor.starts_with('-') => numeric_id(cursor)?,
        Some(_) => return None,
        None => 0,
    };
    words.next().is_none().then_some((source, after))
}

fn link(token: &str) -> Option<Source<'_>> {
    let address = match token.split_once("://") {
        Some((scheme, address)) if scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http") => {
            address
        }
        Some(_) => return None,
        None => token,
    };
    let (host, path) = address.split_once('/')?;
    if host.eq_ignore_ascii_case("web.telegram.org") {
        return peer_id(path.strip_prefix("k/#-")?).map(Source::WebPeer);
    }
    if !host.eq_ignore_ascii_case("t.me") {
        return None;
    }
    let mut parts = path.strip_suffix('/').unwrap_or(path).split('/').peekable();
    let name = parts.next()?;
    let source = if name == "c" {
        let peer = peer_id(parts.next()?)?;
        parts.peek()?;
        Source::Id(-OFFSET - peer)
    } else {
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "joinchat" | "share" | "login" | "boost"
        ) {
            return None;
        }
        valid_public_handle(name).then_some(Source::Handle(name))?
    };
    // A post or a topic/post pair. Reject query strings, fragments and redirects.
    for (index, part) in parts.enumerate() {
        if index >= 2 || part.starts_with('0') || numeric_id(part)? <= 0 {
            return None;
        }
    }
    Some(source)
}

fn peer_id(peer: &str) -> Option<i64> {
    let id = numeric_id(peer)?;
    (!peer.starts_with('0') && (1..=MAX_PEER).contains(&id)).then_some(id)
}

pub(super) async fn resolve_handle(bot: &Bot, handle: &str) -> Option<i64> {
    let chat = tokio::time::timeout(super::SWEEP_LOOKUP_TIMEOUT, bot.public_chat_once(handle))
        .await
        .ok()?
        .ok()?;
    if chat.kind != "supergroup" || !(-MAX_DIALOG..0).contains(&chat.id) || chat.id == -OFFSET {
        return None;
    }
    let matches = |name: &str| name.eq_ignore_ascii_case(handle);
    let primary = chat.username.as_deref().is_some_and(matches);
    let alias = chat.raw["active_usernames"]
        .as_array()
        .is_some_and(|names| names.iter().any(|name| name.as_str().is_some_and(matches)));
    (primary || alias).then_some(chat.id)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::Source::*;
    use super::*;
    use crate::tg::{TgError, testing::FakeTelegram};

    const GROUP: i64 = -1001234567890;

    #[test]
    fn distinguishes_dialog_ids_peer_numbers_and_cursors() {
        for input in ["-1001234567890", "1001234567890", "1234567890"] {
            assert_eq!(parse(input), Some((Id(GROUP), 0)));
        }
        assert_eq!(parse("-42 123"), Some((Id(-42), 123)));
        assert_eq!(parse("123456 0"), Some((Id(-1000000123456), 0)));
        assert_eq!(parse("1"), Some((Id(-OFFSET - 1), 0)));
        assert_eq!(parse("1000000000001"), Some((Id(-OFFSET - 1), 0)));
        for input in ["997852516352", "1997852516352", "-1997852516352"] {
            assert_eq!(parse(input), Some((Id(-MAX_DIALOG), 0)));
        }
        assert_eq!(parse(&(-OFFSET).to_string()), None);
        for input in [
            "0",
            "-0",
            "-001",
            "0123",
            "+123",
            "997852516353",
            "1000000000000",
            "1997852516353",
            "-1997852516353",
            "9223372036854775808",
            "-9223372036854775809",
            "123abc",
            "123 -1",
            "-42 +2",
            "123 9223372036854775808",
            "42 1 2",
            "-42 @example_group",
        ] {
            assert_eq!(parse(input), None, "{input}");
        }
    }

    #[test]
    fn titles_keep_their_trailing_numbers() {
        assert_eq!(parse(" \t"), Some((Search(""), 0)));
        assert_eq!(parse("  Example Group 42 "), Some((Search("Example Group 42"), 0)));
        assert_eq!(parse("測試 群組"), Some((Search("測試 群組"), 0)));
    }

    #[test]
    fn links_use_only_the_chat_not_the_post_or_topic() {
        for input in [
            "@Example_Group",
            "https://t.me/Example_Group/",
            "t.me/Example_Group/123",
            "HTTPS://T.ME/Example_Group/42/123",
        ] {
            assert_eq!(parse(&format!("{input} 7")), Some((Handle("Example_Group"), 7)));
        }
        for input in ["https://t.me/c/1234567890/42", "t.me/c/1234567890/123/42/"] {
            assert_eq!(parse(&format!("{input} 7")), Some((Id(GROUP), 7)));
        }
    }

    #[test]
    fn web_k_leaves_the_group_type_open_for_confirmation() {
        assert_eq!(parse("https://web.telegram.org/k/#-42"), Some((WebPeer(42), 0)));
        assert_eq!(parse("https://web.telegram.org/k/#-42 7"), None);
        assert_eq!(parse("web.telegram.org/k/#-42 0"), None);
        assert_eq!(parse("web.telegram.org/k/#-1234567890"), Some((WebPeer(1234567890), 0)));
        assert_eq!(parse("-42"), Some((Id(-42), 0)));
        assert_eq!(parse("t.me/c/42/7"), Some((Id(-OFFSET - 42), 0)));
    }

    #[test]
    fn rejects_ambiguous_and_malformed_sources_without_title_fallback() {
        for input in [
            "@",
            "@12345",
            "@wrong-name",
            "@example_group @example_other",
            "@example_group -1",
            "/sweep",
            "Example /command",
            "Example @example_group",
            "+invite",
            "t.me/+invite",
            "t.me/joinchat/123",
            "https://t.me.example.org/example_group",
            "t.me@example.org/example_group",
            "example.org/t.me/example_group",
            "tg://resolve?domain=example_group",
            "t.me/example_group/1?comment=2",
            "t.me/example_group/1#example",
            "t.me/example_group/1/2/3",
            "t.me/example_group/../1",
            "t.me/example_group//1",
            "t.me/c/1234567890",
            "t.me/c/1001234567890/42",
            "t.me/c/0/1",
            "t.me/c/1/0",
            "t.me/c/9223372036854775807/42",
            "web.telegram.org/k/#1234567890",
            "web.telegram.org/k/#-1?x=2",
            "web.telegram.org/k/#-0",
            "web.telegram.org/k/#-042",
            "web.telegram.org/k/#-997852516353",
        ] {
            assert_eq!(parse(input), None, "{input}");
        }
    }

    #[tokio::test]
    async fn only_current_supergroup_handles_resolve() {
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 1, "test");
        for chat in [
            json!({"id":GROUP, "type":"supergroup", "username":"Example_Group"}),
            json!({"id":GROUP, "type":"supergroup", "username":"other", "active_usernames":["Example_Group"]}),
        ] {
            api.push_result("getChat", Ok(chat));
            assert_eq!(resolve_handle(&bot, "example_group").await, Some(GROUP));
        }
        for result in [
            Ok(json!({"id":GROUP, "type":"channel", "username":"example_group"})),
            Ok(json!({"id":42, "type":"supergroup", "username":"example_group"})),
            Ok(json!({"id":GROUP, "type":"supergroup", "username":"other"})),
            Ok(json!({"id":GROUP, "type":"supergroup", "active_usernames":"example_group"})),
            Err(TgError::new(429, "busy")),
        ] {
            api.push_result("getChat", result);
            assert_eq!(resolve_handle(&bot, "example_group").await, None);
        }
        assert_eq!(
            api.calls(),
            vec![("getChat".to_owned(), json!({"chat_id":"@example_group"})); 7]
        );
    }
}
