use crate::db::{Db, DbError};
use crate::locale::Locale;
use crate::tg::Bot;
use crate::tg::extract::utf16_slice;
use crate::tg::types::{Message, User};

use super::texts;

pub(crate) const TEACHING_ALIASES: [&str; 6] = [
    "teachall_list",
    "teachall_remove",
    "teachall_help",
    "teachstatus_list",
    "teachstatus_remove",
    "teachstatus_emoji",
];

pub(super) fn full_name(user: &User) -> String {
    if let Some(last_name) = user.last_name.as_deref().filter(|name| !name.is_empty()) {
        format!("{} {last_name}", user.first_name)
    } else {
        user.first_name.clone()
    }
}

pub(super) fn command<'a>(message: &'a Message, bot_username: &str) -> Option<(&'a str, &'a str)> {
    let text = message
        .text
        .as_deref()
        .filter(|text| !text.is_empty())
        .or(message.caption.as_deref())?;
    let mut parts = text.trim_start().splitn(2, char::is_whitespace);
    let token = parts.next()?.strip_prefix('/')?;
    let args = parts.next().unwrap_or_default().trim_start();
    if let Some((name, mention)) = token.split_once('@') {
        mention.eq_ignore_ascii_case(bot_username).then_some((name, args))
    } else {
        Some((token, args))
    }
}

pub(super) fn is_anonymous_admin(message: &Message) -> bool {
    message
        .sender_chat
        .as_ref()
        .is_some_and(|sender| sender.id == message.chat.id)
}

pub(super) fn actor_link(message: &Message) -> String {
    match &message.from {
        Some(user) if !is_anonymous_admin(message) => texts::mention(user.id, &full_name(user)),
        _ => texts::ANONYMOUS_ADMIN.to_owned(),
    }
}

pub(crate) fn explicit_reply(message: &Message) -> Option<&Message> {
    let reply = message.reply_to_message.as_deref()?;
    let topic_root = message.raw["is_topic_message"].as_bool() == Some(true)
        && message.raw["message_thread_id"].as_i64() == Some(reply.message_id);
    (!topic_root && !reply.is_automatic_forward && reply.raw["forum_topic_created"].is_null()).then_some(reply)
}

pub(super) enum Mention<'a> {
    User(User),
    Handle(&'a str),
}

pub(super) fn first_mention(message: &Message) -> Option<Mention<'_>> {
    let text = message
        .text
        .as_deref()
        .filter(|text| !text.is_empty())
        .or(message.caption.as_deref())
        .unwrap_or_default();
    for entity in message.raw["entities"].as_array()? {
        match entity["type"].as_str() {
            Some("text_mention") if entity["user"]["id"].as_i64().is_some_and(|id| id > 0) => {
                return Some(Mention::User(User::from_raw(entity["user"].clone())));
            }
            Some("mention") => {
                let offset = entity["offset"]
                    .as_u64()
                    .and_then(|offset| usize::try_from(offset).ok());
                let length = entity["length"]
                    .as_u64()
                    .and_then(|length| usize::try_from(length).ok());
                if let (Some(offset), Some(length)) = (offset, length)
                    && let Some(handle) = utf16_slice(text, offset, length).filter(|handle| !handle.is_empty())
                {
                    return Some(Mention::Handle(handle));
                }
            }
            _ => {}
        }
    }
    None
}

pub(super) fn numeric_id(token: &str) -> Option<i64> {
    let digits = token.strip_prefix('-').unwrap_or(token);
    if !(1..=20).contains(&digits.len()) || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    token.parse().ok()
}

pub(super) async fn member_user(bot: &Bot, chat_id: i64, user_id: i64) -> User {
    match bot.get_chat_member(chat_id, user_id).await {
        Ok(member) if member.user.id == user_id => member.user,
        _ => User {
            id: user_id,
            first_name: user_id.to_string(),
            ..User::default()
        },
    }
}

pub(super) async fn lookup_handle(bot: &Bot, db: &Db, chat_id: i64, handle: &str) -> Result<Option<i64>, DbError> {
    let candidate = match db.resolve_username(handle).await? {
        Some(id) => Some(id),
        None => db.banned_username(chat_id, handle).await?,
    };
    let Some(user_id) = candidate else {
        return Ok(None);
    };
    let confirmed = bot.get_chat_member(chat_id, user_id).await.is_ok_and(|member| {
        member.user.id == user_id
            && member
                .user
                .username
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(handle.trim().trim_start_matches('@')))
    });
    Ok(confirmed.then_some(user_id))
}

pub(super) enum KickTarget {
    User {
        user: User,
        anchor: Option<i64>,
        handle: Option<String>,
    },
    Channel {
        id: i64,
        title: Option<String>,
        anchor: Option<i64>,
    },
    AnonymousPost,
    UnknownHandle(String),
    Unresolved(String),
}

pub(super) fn valid_public_handle(handle: &str) -> bool {
    (4..=32).contains(&handle.len())
        && handle.starts_with(|c: char| c.is_ascii_alphabetic())
        && handle.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(super) fn kick_handle(args: &str) -> Option<&str> {
    let token = args.trim();
    let handle = token
        .strip_prefix('@')
        .or_else(|| token.strip_prefix("https://t.me/"))
        .or_else(|| token.strip_prefix("t.me/"))?;
    valid_public_handle(handle).then_some(handle)
}

// A text_mention binds an ID to arbitrary visible text. An apparent second
// identity must never silently resolve to the hidden account.
fn misleading_kick_label(label: &str) -> bool {
    label.contains(['@', '＠', '/'])
        || label.split(|c: char| !c.is_alphanumeric() && c != '.').any(|word| {
            let word = word.trim_matches('.');
            numeric_id(word).is_some()
                || word.rsplit_once('.').is_some_and(|(host, suffix)| {
                    !host.is_empty() && suffix.len() >= 2 && suffix.chars().all(char::is_alphabetic)
                })
        })
}

pub(super) async fn resolve_kick_target(
    message: &Message,
    args: &str,
    bot: &Bot,
    db: &Db,
    locale: Locale,
) -> Result<KickTarget, DbError> {
    let chat_id = message.chat.id;
    let ambiguous = || KickTarget::Unresolved(texts::group(locale).kick_unknown_target.to_owned());
    let mut identities = message.raw["entities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entity| {
            matches!(
                entity["type"].as_str(),
                Some("mention" | "text_mention" | "text_link" | "url")
            )
        });
    let identity = identities.next();
    if identities.next().is_some() {
        return Ok(ambiguous());
    }
    if let Some(entity) = identity {
        let kind = entity["type"].as_str();
        if kind == Some("text_link") {
            return Ok(ambiguous());
        }
        if kind != Some("mention") {
            let prefix = message.text.as_deref().and_then(|text| text.strip_suffix(args));
            if args.trim_end().is_empty()
                || !prefix.is_some_and(|s| entity["offset"] == s.encode_utf16().count())
                || entity["length"] != args.trim_end().encode_utf16().count()
                || (kind == Some("text_mention") && misleading_kick_label(args))
                || (kind == Some("url") && !args.contains('/'))
            {
                return Ok(ambiguous());
            }
        }
    }
    let handle = match first_mention(message) {
        Some(Mention::User(user)) => {
            return Ok(KickTarget::User {
                user,
                anchor: None,
                handle: None,
            });
        }
        Some(Mention::Handle(label)) => {
            // Retain a leading emoji on an existing mention, but never choose
            // one of several targets or reinterpret extra arguments.
            let prefix = args.trim_end().strip_suffix(label);
            if !label.starts_with('@')
                || !prefix.is_some_and(|s| !s.contains(|c: char| c.is_alphanumeric() || matches!(c, '@' | '/')))
            {
                return Ok(ambiguous());
            }
            kick_handle(label)
        }
        None if identity.is_some_and(|entity| entity["type"] != "url") => return Ok(ambiguous()),
        None => kick_handle(args),
    };
    if let Some(handle) = handle {
        return Ok(match lookup_handle(bot, db, chat_id, handle).await? {
            Some(id) => KickTarget::User {
                user: member_user(bot, chat_id, id).await,
                anchor: None,
                handle: Some(handle.to_owned()),
            },
            None => KickTarget::UnknownHandle(handle.to_owned()),
        });
    }
    let arg = args.trim();
    if !arg.is_empty() {
        return Ok(match numeric_id(arg) {
            Some(id) if id < 0 => KickTarget::Channel {
                id,
                title: None,
                anchor: None,
            },
            Some(id) if id > 0 => KickTarget::User {
                user: member_user(bot, chat_id, id).await,
                anchor: None,
                handle: None,
            },
            _ => KickTarget::Unresolved(texts::unban_unknown(arg)),
        });
    }
    let Some(reply) = explicit_reply(message) else {
        return Ok(KickTarget::Unresolved(texts::group(locale).kick_need_reply.to_owned()));
    };
    let anchor = (reply.message_id != 0).then_some(reply.message_id);
    if let Some(channel) = &reply.sender_chat {
        return Ok(if channel.id == chat_id {
            KickTarget::AnonymousPost
        } else {
            KickTarget::Channel {
                id: channel.id,
                title: channel.title.clone(),
                anchor,
            }
        });
    }
    Ok(match reply.from.clone().filter(|user| user.id > 0) {
        Some(user) => KickTarget::User {
            user,
            anchor,
            handle: None,
        },
        None => KickTarget::Unresolved(texts::group(locale).kick_unknown_target.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn selected_member_labels_cannot_supply_a_different_target() {
        for label in [
            "@example",
            "Alice @example",
            "t.me/example",
            "https://example.org",
            "example.org",
            "42",
            "Alice (-42)",
            "Alice（42）",
        ] {
            assert!(misleading_kick_label(label), "{label}");
        }
        for label in ["Alice Example", "小明 🧭", "J. R. Example"] {
            assert!(!misleading_kick_label(label), "{label}");
        }
    }

    #[test]
    fn kick_handle_accepts_only_one_public_username() {
        for token in ["@Example_user", "t.me/Example_user", "https://t.me/Example_user"] {
            assert_eq!(kick_handle(token), Some("Example_user"));
        }
        for token in [
            "@abc",
            "@1account",
            "@example-name",
            "@example @another",
            "42 @example",
            "t.me/example/1",
            "https://t.me/example?start=1",
            "https://t.me/example#fragment",
            "https://t.me.example.org/example",
            "t.me/+example",
            "@example\u{200b}",
        ] {
            assert_eq!(kick_handle(token), None, "{token}");
        }
    }

    #[test]
    fn anonymous_admin_is_detected_from_sender_chat() {
        for (sender_chat, expected) in [
            (json!({"id":-1007}), true),
            (json!({"id":-1008}), false),
            (json!(null), false),
        ] {
            let message = Message::from_raw(json!({
                "chat":{"id":-1007}, "sender_chat":sender_chat,
                "from":{"id":1087968824,"is_bot":true,"first_name":"Group"}
            }));
            assert_eq!(is_anonymous_admin(&message), expected);
        }
    }

    #[test]
    fn forum_topic_roots_and_automatic_forwards_are_not_reply_targets() {
        for (reply, expected) in [
            (json!({"message_id":10,"forum_topic_created":{"name":"Topic"}}), None),
            (json!({"message_id":10}), None),
            (json!({"message_id":8,"is_automatic_forward":true}), None),
            (json!({"message_id":9}), Some(9)),
        ] {
            let message = Message::from_raw(json!({
                "message_id":12,"is_topic_message":true,"message_thread_id":10,"reply_to_message":reply
            }));
            assert_eq!(explicit_reply(&message).map(|reply| reply.message_id), expected);
        }
    }
}
