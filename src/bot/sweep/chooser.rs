use std::time::Duration;

use tokio::time::timeout;

use crate::bot::card_identity::clean_name;
use crate::bot::dispatch::is_group;
use crate::tg::TgError;
use crate::tg::types::{
    ButtonAction, CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, Message, SendMessageOptions,
};

use super::{BUSY, Dispatcher, HandlerResult, STALE, SWEEP_LOOKUP_TIMEOUT, sweep_lookup, sweep_moderator, texts};

const MAX_SOURCES: usize = 32;
const MAX_BUTTONS: usize = 12;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(8);
const CHOICE_TTL: i64 = 300;

/// Only the latest menu sent for each actor can start a scan.
pub(in crate::bot) struct SweepChoices {
    destination: i64,
    message_id: i64,
    expires_at: i64,
    sources: Vec<i64>,
}

impl Dispatcher {
    async fn sweep_source_title(&self, source: i64, actor: i64, destination: i64) -> Result<Option<String>, TgError> {
        if !self.sweep_enabled(source, destination) {
            return Ok(None);
        }
        let lookup = timeout(SWEEP_LOOKUP_TIMEOUT, self.bot.probe_kick_member(source, actor)).await;
        if !sweep_lookup(lookup)?.is_some_and(|(member, _)| sweep_moderator(&member, actor)) {
            return Ok(None);
        }
        let chat = sweep_lookup(timeout(SWEEP_LOOKUP_TIMEOUT, self.bot.profile_chat(source)).await)?;
        Ok(chat
            .filter(|chat| chat.id == source && is_group(chat))
            .and_then(|chat| chat.title)
            .filter(|title| !title.trim().is_empty()))
    }

    pub(super) async fn search_sweep_sources(&self, destination: i64, actor: i64, term: &str) -> HandlerResult {
        let allowed = &self.settings.allowed_chat_ids;
        let candidates = if allowed.is_empty() {
            self.db.sweep_source_ids(destination, MAX_SOURCES).await?
        } else {
            allowed
                .iter()
                .copied()
                .filter(|&id| self.sweep_enabled(id, destination))
                .take(MAX_SOURCES)
                .collect()
        };
        self.choose_sweep_source(destination, actor, term, candidates).await
    }

    pub(super) async fn choose_sweep_source(
        &self,
        destination: i64,
        actor: i64,
        term: &str,
        candidates: Vec<i64>,
    ) -> HandlerResult {
        let term = term.to_lowercase();
        let mut sources = Vec::new();
        let mut markup = InlineKeyboardMarkup::default();
        // Retain already verified choices on timeout. Stop the whole search on a flood limit.
        let _ = timeout(SEARCH_TIMEOUT, async {
            for id in candidates {
                let title = match self.sweep_source_title(id, actor, destination).await {
                    Ok(Some(title)) if title.to_lowercase().contains(&term) => title,
                    Ok(_) => continue,
                    Err(_) => break,
                };
                let label = clean_name(&title, id);
                if label.is_empty() {
                    continue;
                }
                sources.push(id);
                markup.inline_keyboard.push(vec![InlineKeyboardButton {
                    text: format!("{id}  {label}"),
                    action: ButtonAction::CallbackData(format!("sw:source:{id}")),
                }]);
                if sources.len() == MAX_BUTTONS {
                    break;
                }
            }
        })
        .await;
        if !self.sweep_admin_chat_is_private(destination).await {
            return Ok(());
        }
        if sources.is_empty() {
            return self.sweep_notice(destination, texts::SWEEP_SOURCE_NOT_FOUND).await;
        }
        let sent = self
            .bot
            .send_plain_message(
                destination,
                texts::SWEEP_CHOOSE_SOURCE,
                SendMessageOptions {
                    reply_markup: Some(&markup),
                    ..Default::default()
                },
            )
            .await?;
        if sent.chat.id == destination && sent.message_id > 0 {
            let now = self.clock.unix_seconds();
            let mut menus = self.sweep_choices.lock().unwrap();
            menus.retain(|_, menu| menu.expires_at > now);
            if menus.get(&actor).is_some_and(|menu| menu.message_id >= sent.message_id) {
                return Ok(());
            }
            menus.insert(
                actor,
                SweepChoices {
                    destination,
                    message_id: sent.message_id,
                    expires_at: now.saturating_add(CHOICE_TTL),
                    sources,
                },
            );
        }
        Ok(())
    }

    pub(super) async fn on_sweep_source(&self, query: &CallbackQuery, message: &Message, raw: &str) -> HandlerResult {
        let actor = query.from.id;
        let destination = message.chat.id;
        let Ok(source) = raw.parse::<i64>() else {
            return self.answer_sweep(query, STALE).await;
        };
        let bound = |menu: &SweepChoices| {
            menu.destination == destination
                && menu.message_id == message.message_id
                && menu.expires_at > self.clock.unix_seconds()
                && menu.sources.contains(&source)
        };
        let valid = self.sweep_choices.lock().unwrap().get(&actor).is_some_and(bound);
        if !valid
            || raw != source.to_string()
            || !self.sweep_admin_chat_is_private(destination).await
            || !matches!(self.sweep_source_title(source, actor, destination).await, Ok(Some(_)))
        {
            return self.answer_sweep(query, STALE).await;
        }
        // Another click or a newer menu may have won during the live checks.
        let reply = {
            let mut menus = self.sweep_choices.lock().unwrap();
            match menus.get_mut(&actor).filter(|menu| bound(menu)) {
                None => STALE,
                Some(menu) if self.start_sweep(source, actor, destination, 0) => {
                    // Keep the message ID until expiry so a late older send cannot revive the menu.
                    menu.sources.clear();
                    texts::SWEEP_SOURCE_SELECTED
                }
                Some(_) => BUSY,
            }
        };
        self.answer_sweep(query, reply).await
    }
}
