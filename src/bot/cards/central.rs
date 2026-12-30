//! A direct reply to the original, bound single-member review card.

use super::{
    CardAction, Case, DbError, Dispatcher, HandlerResult, Message, ModerationMode, PROCESSING, targets, texts,
};
use crate::bot::commands::{CentralKick, central_fresh};

impl Dispatcher {
    // The command entry point authenticated the owner and checked both Telegram
    // senders and forwarding metadata. Only the persisted binding identifies a case.
    pub(in crate::bot) async fn cmd_case_kick(&self, message: &Message, actor: i64) -> HandlerResult {
        let admin = message.chat.id;
        let result = if let Some(card) = targets::explicit_reply(message)
            && card.chat.id == admin
            && let Some(case) = self.db.case_by_card(admin, card.message_id).await?
            && self
                .db
                .claim_central_kick(admin, message.message_id, self.clock.unix_seconds())
                .await?
        {
            self.kick_bound_case(message, actor, card, &case).await?
        } else {
            None
        };
        self.send_to_message(
            message,
            result.as_deref().unwrap_or(texts::CENTRAL_KICK_DENIED),
            None,
            true,
        )
        .await?;
        Ok(())
    }

    async fn kick_bound_case(
        &self,
        command: &Message,
        actor: i64,
        card: &Message,
        case: &Case,
    ) -> Result<Option<String>, DbError> {
        let (source, user) = (case.chat_id, case.user_id);
        if source >= 0
            || source == card.chat.id
            || !self.settings.allowed_chat_ids.contains(&source)
            || self.settings.moderation_mode_for(source) == ModerationMode::Off
            || self.settings.is_profile_attribution_test_chat(source)
            || user <= 0
            || user == actor
            || user == self.bot.id
            || case.message_id <= 0
            || case.created_at <= 0
            || !matches!(case.action.as_str(), "review" | "delete_mute" | "ban")
            || !CardAction::Confirm.supports(case)
        {
            return Ok(None);
        }
        let guard = self.verifier.user_lock(source, user).await;
        if !self.case_kick_current(card, case).await? {
            return Ok(None);
        }
        let now = self.clock.unix_seconds();
        if !central_fresh(command, now) || !self.db.claim_review_card(case, actor, now).await? {
            return Ok(None);
        }
        // After the live Telegram lookups, revalidate the original binding and our
        // processing claim without claiming the case a second time.
        let pending = Case {
            state: PROCESSING.into(),
            decided_by: Some(actor),
            decided_at: Some(now),
            ..case.clone()
        };
        let current = async { self.case_kick_current(card, &pending).await.unwrap_or(false) };
        let deleted = match self
            .central_kick_locked(command, actor, source, user, Some(case), current)
            .await
        {
            CentralKick::Rejected => {
                self.db
                    .claim_case(case.id, PROCESSING, &case.state, actor, self.clock.unix_seconds())
                    .await?;
                return Ok(None);
            }
            CentralKick::Uncertain => return Ok(Some(texts::central_kick_result(source, user, None))),
            CentralKick::Banned(deleted) => deleted,
        };
        let (decided, note) = self
            .record_moderation_decision(case, CardAction::Confirm, actor, None, now)
            .await?;
        drop(guard);
        if decided {
            self.complete_moderation_card(card, case, CardAction::Confirm, note)
                .await;
        }
        Ok(Some(texts::central_kick_result(source, user, Some(deleted))))
    }

    async fn case_kick_current(&self, card: &Message, case: &Case) -> Result<bool, DbError> {
        let (source, user) = (case.chat_id, case.user_id);
        Ok(
            self.db.case_by_card(card.chat.id, card.message_id).await?.as_ref() == Some(case)
                && !self.db.case_is_superseded(case).await?
                && !self.verifier.is_joining(source, user)
                && self.db.active_session(source, user).await?.is_none()
                && !self.db.member_meta(source, user).await?.approved
                && !self.db.get_member(source, user).await?.is_some_and(|member| {
                    member.source.as_deref() == Some("left") || member.joined_at.is_some_and(|at| at > case.created_at)
                })
                && !self.db.sweep_has_clearance_since(source, user, case.created_at).await?
                && self
                    .moderation
                    .feedback_card_current(case, self.clock.unix_seconds())
                    .await,
        )
    }
}
