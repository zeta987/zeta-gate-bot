use crate::db::{Db, DbError};
use crate::locale::Locale;
use crate::tg::Bot;
use crate::tg::extract::utf16_slice;
use crate::tg::types::{Message, User};

use super::texts;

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
    },
    Channel {
        id: i64,
        title: Option<String>,
        anchor: Option<i64>,
    },
    AnonymousPost,
    Unresolved(String),
}

pub(super) async fn resolve_kick_target(
    message: &Message,
    args: &str,
    bot: &Bot,
    db: &Db,
    locale: Locale,
) -> Result<KickTarget, DbError> {
    let chat_id = message.chat.id;
    match first_mention(message) {
        Some(Mention::User(user)) => return Ok(KickTarget::User { user, anchor: None }),
        Some(Mention::Handle(handle)) => {
            return Ok(match lookup_handle(bot, db, chat_id, handle).await? {
                Some(id) => KickTarget::User {
                    user: member_user(bot, chat_id, id).await,
                    anchor: None,
                },
                None => KickTarget::Unresolved(texts::unban_unknown(handle)),
            });
        }
        None => {}
    }
    if let Some(arg) = args.split_whitespace().next() {
        return Ok(match numeric_id(arg) {
            Some(id) if id < 0 => KickTarget::Channel {
                id,
                title: None,
                anchor: None,
            },
            Some(id) if id > 0 => KickTarget::User {
                user: member_user(bot, chat_id, id).await,
                anchor: None,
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
        Some(user) => KickTarget::User { user, anchor },
        None => KickTarget::Unresolved(texts::group(locale).kick_unknown_target.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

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
