use crate::config::JoinRulesMode;
use crate::db::join_rules::{ActivationResult, ListedRule};
use crate::tg::types::{CallbackQuery, InlineKeyboardButton};

use super::commands::{accessible_callback_message, callback_button};
use super::dispatch::{Dispatcher, HandlerResult};
use super::texts;

pub(crate) fn append_join_rule_buttons(rows: &mut Vec<Vec<InlineKeyboardButton>>, rule: &ListedRule) {
    let id = rule.id;
    let mut row = Vec::new();
    if rule.state == "shadow" {
        row.push(callback_button(texts::JOIN_RULE_APPROVE_BUTTON, format!("jr:a:{id}")));
    }
    row.push(callback_button(texts::JOIN_RULE_DISABLE_BUTTON, format!("jr:d:{id}")));
    rows.push(row);
}

impl Dispatcher {
    pub(super) async fn on_join_rule_button(&self, query: &CallbackQuery, data: &str) -> HandlerResult {
        let Some(message) = accessible_callback_message(query) else {
            return self.join_rule_callback(query, texts::LEARNER_STALE).await;
        };
        if self.settings.admin_chat_id != Some(message.chat.id)
            || query.from.id <= 0
            || query.from.is_bot
            || !self.learner_admin(message.chat.id, query.from.id).await
        {
            return self.join_rule_callback(query, texts::ADMIN_ONLY_COMMAND).await;
        }
        let Some((action, rule_id)) = data.strip_prefix("jr:").and_then(|rest| rest.split_once(':')) else {
            return self.join_rule_callback(query, texts::LEARNER_STALE).await;
        };
        let Ok(rule_id) = rule_id.parse::<i64>() else {
            return self.join_rule_callback(query, texts::LEARNER_STALE).await;
        };
        if rule_id <= 0 {
            return self.join_rule_callback(query, texts::LEARNER_STALE).await;
        }
        if action == "a" && !self.settings.learner_on && self.settings.join_rules != JoinRulesMode::Shadow {
            return self.join_rule_callback(query, texts::LEARNER_OFF).await;
        }

        let now = self.clock.unix_seconds();
        let response = match action {
            "a" => match self
                .db
                .early_activate_join_rule(self.settings.clone(), rule_id, now)
                .await?
            {
                ActivationResult::Activated(evidence) => texts::join_rule_approved(evidence.id),
                ActivationResult::ModeDisabled | ActivationResult::ControlMatched => {
                    return self
                        .join_rule_callback(query, &texts::join_rule_approval_refused(rule_id))
                        .await;
                }
                ActivationResult::NotShadow => return self.join_rule_callback(query, texts::LEARNER_STALE).await,
            },
            "d" if self.db.disable_join_rule(rule_id, now).await? => texts::join_rule_disabled(rule_id),
            _ => return self.join_rule_callback(query, texts::LEARNER_STALE).await,
        };
        let answer = self.join_rule_callback(query, &response).await;
        crate::learner::check_join_rule_lifecycle(&self.settings, &self.db, &self.bot, now, true).await;
        answer
    }

    async fn join_rule_callback(&self, query: &CallbackQuery, text: &str) -> HandlerResult {
        self.bot.answer_callback_query(&query.id, Some(text), true).await?;
        Ok(())
    }

    pub(super) async fn suspend_join_rules_for_human(&self, chat: i64, user: i64, at: i64, reason: &str) {
        if user <= 0 {
            return;
        }
        let ids = match self.db.suspend_join_rules_for_member(chat, user, at).await {
            Ok(ids) => ids,
            Err(error) => {
                tracing::warn!(chat, user, %error, "could not suspend join rules after human decision");
                return;
            }
        };
        if let Some(admin_chat) = self.settings.admin_chat_id {
            for id in ids {
                let text = texts::join_rule_suspended(id, reason);
                if let Err(error) = self.bot.send_plain_message(admin_chat, &text, Default::default()).await {
                    tracing::warn!(id, error = %error.code, "could not announce join rule suspension");
                }
            }
        }
    }
}
