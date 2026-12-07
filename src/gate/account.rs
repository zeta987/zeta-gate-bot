//! Check personal profile text against the current group's confirmed destinations.

use crate::db::ConfirmedDestinations;
use crate::model::Authored;
use crate::spam;
use crate::tg::Bot;
use crate::tg::types::Chat;

const PERSONAL_CHAT_MESSAGES: u8 = 5;
const CONFIRMED_DESTINATION_FLAG: &str = "confirmed_destination";

pub async fn account_flag(
    bot: &Bot,
    registry: &impl ConfirmedDestinations,
    chat_id: i64,
    user_id: i64,
) -> Option<&'static str> {
    account_flag_with_profile(bot, registry, chat_id, user_id).await.0
}

pub(super) async fn account_flag_with_profile(
    bot: &Bot,
    registry: &impl ConfirmedDestinations,
    chat_id: i64,
    user_id: i64,
) -> (Option<&'static str>, Option<Chat>) {
    let profile = match bot.get_chat(user_id).await {
        Ok(profile) => profile,
        Err(error) => {
            tracing::warn!(code = error.code, "Telegram account profile unavailable");
            return (None, None);
        }
    };
    let has_personal_chat = profile.personal_chat.is_some();
    let (title, username) = profile
        .personal_chat
        .as_deref()
        .map(|personal| (personal.title.as_deref(), personal.username.as_deref()))
        .unwrap_or_default();
    let username = username.map(|name| format!("@{}", name.trim_start_matches('@')));
    let mut confirmed = false;
    for text in [profile.bio.as_deref(), title, username.as_deref()]
        .into_iter()
        .flatten()
    {
        let authored = Authored {
            text: text.to_owned(),
            ..Default::default()
        };
        if matches_confirmed(registry, chat_id, &authored).await {
            confirmed = true;
            break;
        }
    }
    if confirmed {
        return (Some(CONFIRMED_DESTINATION_FLAG), Some(profile));
    }
    if !has_personal_chat {
        return (None, Some(profile));
    }

    let messages = match bot
        .get_user_personal_chat_messages(user_id, PERSONAL_CHAT_MESSAGES)
        .await
    {
        Ok(messages) => messages,
        Err(error) => {
            tracing::warn!(code = error.code, "Telegram personal chat messages unavailable");
            return (None, Some(profile));
        }
    };
    for message in messages.into_iter().take(usize::from(PERSONAL_CHAT_MESSAGES)) {
        let (text, entities) = match (message.text, message.caption) {
            (Some(text), _) => (text, message.entities),
            (None, Some(caption)) => (caption, message.caption_entities),
            (None, None) => continue,
        };
        let authored = Authored {
            text,
            entities,
            ..Default::default()
        };
        if matches_confirmed(registry, chat_id, &authored).await {
            return (Some(CONFIRMED_DESTINATION_FLAG), Some(profile));
        }
    }
    (None, Some(profile))
}

async fn matches_confirmed(registry: &impl ConfirmedDestinations, chat_id: i64, authored: &Authored) -> bool {
    for destination in spam::prepare(authored).destinations {
        if registry.confirmed_destination_with_alias(chat_id, &destination).await {
            return true;
        }
    }
    false
}
