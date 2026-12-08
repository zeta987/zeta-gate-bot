use crate::config::JoinRulesMode;
use crate::db::join_rules::{ActivationResult, JoinRuleBanSource, ListedRule};
use crate::gate::verifier::resolve_private_locale;
use crate::tg::types::{CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, Message, SendMessageOptions};

use super::commands::{accessible_callback_message, callback_button};
use super::dispatch::{Dispatcher, HandlerError, HandlerResult};
use super::unban::join_rule_appeal_unban_data;
use super::{targets, texts};

pub(crate) fn append_join_rule_buttons(rows: &mut Vec<Vec<InlineKeyboardButton>>, rule: &ListedRule) {
    let id = rule.id;
    let mut row = Vec::new();
    if rule.can_approve_early {
        row.push(callback_button(texts::JOIN_RULE_APPROVE_BUTTON, format!("jr:a:{id}")));
    }
    if rule.can_reobserve {
        row.push(callback_button(texts::JOIN_RULE_REOBSERVE_BUTTON, format!("jr:s:{id}")));
    }
    row.push(callback_button(texts::JOIN_RULE_DISABLE_BUTTON, format!("jr:d:{id}")));
    row.push(callback_button(texts::JOIN_RULE_BULK_UNBAN_BUTTON, format!("jb:{id}")));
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
                ActivationResult::NotShadow | ActivationResult::Reobserve => {
                    return self.join_rule_callback(query, texts::LEARNER_STALE).await;
                }
            },
            "d" if self.db.disable_join_rule(rule_id, now).await? => texts::join_rule_disabled(rule_id),
            "s" if self.db.reobserve_join_rule(rule_id, now).await? => {
                return self
                    .join_rule_callback(query, &texts::join_rule_reobserved(rule_id))
                    .await;
            }
            _ => return self.join_rule_callback(query, texts::LEARNER_STALE).await,
        };
        let answer = self.join_rule_callback(query, &response).await;
        crate::learner::check_join_rule_lifecycle(&self.settings, &self.db, &self.bot, now, true).await;
        answer
    }

    pub(super) async fn join_rule_callback(&self, query: &CallbackQuery, text: &str) -> HandlerResult {
        self.bot.answer_callback_query(&query.id, Some(text), true).await?;
        Ok(())
    }

    pub(super) async fn on_join_rule_appeal(&self, message: &Message) -> Result<bool, HandlerError> {
        let Some(user) = message.from.as_ref().filter(|user| user.id > 0 && !user.is_bot) else {
            return Ok(false);
        };
        let Some(admin_chat) = self.settings.admin_chat_id.filter(|&id| id != 0 && id != user.id) else {
            return Ok(false);
        };
        let now = self.clock.unix_seconds();
        for appeal in self.db.join_rule_appeals_for(user.id, now).await? {
            let ban = appeal.ban;
            if admin_chat == ban.chat || !self.settings.chat_allowed(ban.chat) {
                continue;
            }
            let guard = self.verifier.user_lock(ban.chat, ban.user).await;
            if self.db.join_rule_ban_source(ban).await? != JoinRuleBanSource::Rule
                || self.target_is_banned(ban.chat, user.id).await != Some(true)
            {
                continue;
            }
            let now = self.clock.unix_seconds();
            let claimed = self.db.claim_join_rule_appeal(ban, now).await?;
            drop(guard);
            let locale = resolve_private_locale(
                user.language_code.as_deref(),
                self.settings.group_language_for(ban.chat),
            );
            let catalog = texts::group(locale);
            if claimed {
                let text = texts::join_rule_appeal(
                    ban.rule_id,
                    &texts::mention(user.id, &targets::full_name(user)),
                    ban.chat,
                    &appeal.rule.label(),
                );
                let markup = InlineKeyboardMarkup {
                    inline_keyboard: vec![vec![callback_button(
                        texts::JOIN_RULE_APPEAL_UNBAN_BUTTON,
                        join_rule_appeal_unban_data(ban.rule_id, ban.chat, ban.user, ban.banned_at),
                    )]],
                };
                let sent = self
                    .bot
                    .send_message(
                        admin_chat,
                        &text,
                        SendMessageOptions {
                            reply_markup: Some(&markup),
                            ..SendMessageOptions::default()
                        },
                    )
                    .await;
                if let Err(error) = sent {
                    // A definitive API rejection can be retried. An ambiguous
                    // transport failure might already have delivered the card.
                    if (400..500).contains(&error.code) {
                        self.db.release_join_rule_appeal(ban, now).await?;
                    }
                    return Err(error.into());
                }
                self.send_to_message(message, catalog.appeal_received, None, false)
                    .await?;
            } else {
                self.send_to_message(message, catalog.appeal_repeat, None, false)
                    .await?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) async fn suspend_join_rules_for_human(&self, chat: i64, user: i64, at: i64, reason: &'static str) {
        self.suspend_join_rules_for_human_except(chat, user, at, reason, &[])
            .await;
    }

    pub(super) async fn suspend_join_rules_for_human_except(
        &self,
        chat: i64,
        user: i64,
        at: i64,
        reason: &'static str,
        except: &[i64],
    ) {
        if user <= 0 {
            return;
        }
        let ids = match self
            .db
            .suspend_join_rules_for_member(chat, user, at, reason, except)
            .await
        {
            Ok(ids) => ids,
            Err(error) => {
                tracing::warn!(chat, user, %error, "could not suspend join rules after human decision");
                return;
            }
        };
        self.announce_join_rule_suspensions(ids, reason).await;
    }

    pub(super) async fn announce_join_rule_suspensions(&self, ids: impl IntoIterator<Item = i64>, reason: &str) {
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
