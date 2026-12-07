use std::time::Duration;

use crate::learner_features::linked_channel;
use crate::tg::types::{CallbackQuery, InlineKeyboardMarkup};

use super::commands::accessible_callback_message;
use super::dispatch::{Dispatcher, HandlerResult};
use super::probe::{ordinary_probe_member, private_admin_chat};

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
const TTL: i64 = 15 * 60;
const STALE: &str = "測試歸因已失效，或目前無法確認頻道與權限。";
const RECORDED: &str = "已記錄測試頻道歸因，有效 15 分鐘。";

#[derive(Clone, PartialEq, Eq)]
pub(super) struct TestAttribution {
    pub source: i64,
    pub channel: i64,
    pub handle: String,
    pub expires_at: i64,
}

impl Dispatcher {
    pub(super) async fn private_attribution_test_source(&self, source: i64) -> bool {
        self.settings.is_profile_attribution_test_chat(source)
            && tokio::time::timeout(LOOKUP_TIMEOUT, self.bot.get_chat(source))
                .await
                .is_ok_and(|result| {
                    result.is_ok_and(|chat| chat.id == source && chat.kind == "supergroup" && private_admin_chat(&chat))
                })
    }

    pub(super) async fn on_profile_attribution_test_button(&self, query: &CallbackQuery, data: &str) -> HandlerResult {
        if let Some(card) = accessible_callback_message(query)
            && let Some((case_id, handle)) = data.strip_prefix("pt:").and_then(|data| data.split_once(':'))
            && let Ok(case_id) = case_id.parse::<i64>()
            && query.from.id > 0
            && !query.from.is_bot
            && let Some(case) = self.db.get_case(case_id).await?
            && self.settings.is_profile_attribution_test_chat(case.chat_id)
            && case.card_chat_id == Some(card.chat.id)
            && case.card_message_id == Some(card.message_id)
            && case.user_id > 0
            && case.user_id != query.from.id
        {
            let _guard = self.verifier.user_lock(case.chat_id, case.user_id).await;
            let now = self.clock.unix_seconds();
            let still_open = self.db.get_case(case.id).await?.is_some_and(|current| {
                current.state == "open"
                    && current.card_message_id == Some(card.message_id)
                    && current.card_chat_id == Some(card.chat.id)
                    && current.revision == case.revision
            });
            if still_open
                && (0..TTL).contains(&now.saturating_sub(case.created_at))
                && !self.db.case_is_superseded(&case).await?
                && tokio::time::timeout(
                    LOOKUP_TIMEOUT,
                    self.has_current_moderation_rights(case.chat_id, query.from.id),
                )
                .await
                .is_ok_and(|authorized| authorized)
            {
                let (source_private, admin_private, member, profile) = tokio::join!(
                    self.private_attribution_test_source(case.chat_id),
                    self.private_profile_card_chat(case.chat_id, card.chat.id),
                    tokio::time::timeout(LOOKUP_TIMEOUT, self.bot.get_chat_member(case.chat_id, case.user_id)),
                    tokio::time::timeout(LOOKUP_TIMEOUT, self.bot.profile_chat(case.user_id)),
                );
                if source_private
                    && admin_private
                    && let Ok(Ok(member)) = member
                    && ordinary_probe_member(&member, case.user_id)
                    && let Ok(Ok(profile)) = profile
                    && let Some(channel) =
                        linked_channel(&profile, &member.user).filter(|channel| channel.handle == handle)
                    && self
                        .moderation
                        .matches_test_profile_channel(&case, channel.id, handle)
                        .await?
                {
                    *self.profile_attribution_test.lock().unwrap() = Some(TestAttribution {
                        source: case.chat_id,
                        channel: channel.id,
                        handle: channel.handle,
                        expires_at: now.saturating_add(TTL),
                    });
                    let body = format!("{}\n\n{RECORDED}", card.text.as_deref().unwrap_or_default());
                    let _ = self
                        .bot
                        .edit_plain_message(card.chat.id, card.message_id, &body, &InlineKeyboardMarkup::default())
                        .await;
                    self.bot.answer_callback_query(&query.id, Some(RECORDED), false).await?;
                    return Ok(());
                }
            }
        }
        self.bot.answer_callback_query(&query.id, Some(STALE), true).await?;
        Ok(())
    }
}
