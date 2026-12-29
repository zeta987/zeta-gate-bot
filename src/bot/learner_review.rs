use crate::clock::Clock;
use crate::config::{ModerationMode, Settings};
use crate::db::Db;
use crate::db::learner::ReviewClaim;
use crate::db::moderation::Revision;
use crate::gate::verifier::Verifier;
use crate::learner_features::Event;
use crate::moderation::confirmed_learner_case;
use crate::tg::Bot;
use crate::tg::types::{CallbackQuery, InlineKeyboardMarkup, Message, SendMessageOptions};

use super::commands::{accessible_callback_message, callback_button};
use super::dispatch::{Dispatcher, HandlerError};
use super::texts;

const ALREADY_HANDLED: &str = "此發言者已被封鎖，審查已結束。";
const CONFIRMED: &str = "已確認為廣告並封鎖發言者。";
type ReviewResponse = (&'static str, bool, Vec<i64>);

/// Called after observation returns, and by the periodic sender for queued cards.
pub(crate) async fn flush_learner_reviews(
    verifier: &Verifier,
    bot: &Bot,
    db: &Db,
    settings: &Settings,
    clock: &dyn Clock,
    single: Option<(i64, Option<&Message>)>,
) {
    let (id, source) = single.map_or((None, None), |(id, message)| (Some(id), message));
    if let Err(error) = deliver(verifier, bot, db, settings, clock, id, source).await {
        tracing::warn!(%error, "could not synchronize learner review cards");
    }
}

async fn deliver(
    verifier: &Verifier,
    bot: &Bot,
    db: &Db,
    settings: &Settings,
    clock: &dyn Clock,
    id: Option<i64>,
    source: Option<&Message>,
) -> Result<(), HandlerError> {
    let Ok(_delivery) = db.learner_delivery.try_lock() else {
        // The periodic sender will pick up rows that arrived while Telegram was busy.
        return Ok(());
    };
    let destination = settings.learner_credentials().map(|(chat, _)| chat);
    let mut after = 0;
    loop {
        let now = clock.unix_seconds();
        let Some(mut card) = db.learner_next_card(id, after, now, destination.is_some()).await? else {
            return Ok(());
        };
        after = card.id;
        // A row can be visible to the periodic sender before its observer releases the lock.
        let Some(sender) = verifier.try_user_lock(card.chat_id, card.user_id) else {
            continue;
        };
        drop(sender);
        // A previously bound card still needs status and expiry edits at its
        // original location, but may no longer be entitled to display names.
        let may_name = settings.chat_allowed(card.chat_id)
            && settings.moderation_mode_for(card.chat_id) != ModerationMode::Off
            && destination.is_some_and(|chat| card.binding.is_none_or(|(bound, _)| bound == chat));
        if card.binding.is_none()
            && (!card.retained
                || !may_name
                || !db
                    .learner_review_has_capacity(card.chat_id, now, settings.learner_cards_per_hour)
                    .await?)
        {
            continue;
        }
        let mut entity = None;
        if card.retained && may_name {
            let source =
                source.filter(|message| message.chat.id == card.chat_id && message.message_id == card.message_id);
            let identity = texts::CardIdentity::from_message(db, bot, card.chat_id, card.user_id, source).await;
            // A lookup can outlive the snapshot. Read the current outbox row before
            // rendering names, and never revive an expired body or its buttons.
            let Some(fresh) = db
                .learner_next_card(Some(card.id), 0, clock.unix_seconds(), destination.is_some())
                .await?
            else {
                continue;
            };
            if fresh.binding != card.binding || (fresh.retained && fresh.version != card.version) {
                continue;
            }
            card = fresh;
            if card.retained {
                card.rendered = texts::named_learner_card(&identity, card.message_id, &card.rendered);
                entity = texts::group_link_entity(
                    &card.rendered,
                    card.chat_id,
                    identity.group_username.as_deref(),
                    card.pending.then_some(card.message_id),
                );
            }
        }
        let mut markup = InlineKeyboardMarkup::default();
        if card.pending {
            markup.inline_keyboard.push(vec![
                callback_button("確認廣告", format!("lv:{}:c", card.id)),
                callback_button("不是廣告", format!("lv:{}:n", card.id)),
            ]);
        }
        let result = if let Some((chat, message)) = card.binding {
            match bot
                .edit_plain_card(chat, message, &card.rendered, &markup, entity)
                .await
            {
                Ok(()) => {
                    db.learner_card_synced(card.id, card.version).await?;
                    Ok(())
                }
                Err(error) => Err(error),
            }
        } else if let Some(chat) = destination {
            let options = SendMessageOptions {
                reply_markup: Some(&markup),
                ..Default::default()
            };
            match bot.send_plain_card(chat, &card.rendered, options, entity, false).await {
                Ok(sent) if sent.message_id > 0 => {
                    db.learner_bind_card(card.id, card.version, chat, sent.message_id, clock.unix_seconds())
                        .await?;
                    Ok(())
                }
                Ok(_) => {
                    tracing::warn!(review_id = card.id, "learner card response had no message id");
                    db.learner_card_synced(card.id, card.version).await?;
                    Ok(())
                }
                Err(error) => Err(error),
            }
        } else {
            continue;
        };
        if let Err(error) = result {
            tracing::warn!(
                review_id = card.id,
                code = error.code,
                "could not deliver learner review card"
            );
            if error.code == 429 {
                let retry = i64::try_from(error.retry_after.unwrap_or(1)).unwrap_or(i64::MAX);
                db.learner_backoff_cards(clock.unix_seconds().saturating_add(retry.max(1)))
                    .await?;
                return Ok(());
            }
            // A failed send may already have reached Telegram. Avoid resending it automatically.
            if card.binding.is_none() || error.code == 400 || error.code == 403 {
                db.learner_card_synced(card.id, card.version).await?;
            }
        }
    }
}

impl Dispatcher {
    pub(super) async fn sync_learner_review(&self, id: i64, source: Option<&Message>) {
        flush_learner_reviews(
            &self.verifier,
            &self.bot,
            &self.db,
            &self.settings,
            self.clock.as_ref(),
            Some((id, source)),
        )
        .await;
    }

    pub(super) async fn on_learner_review(&self, query: &CallbackQuery, data: &str) {
        let (text, alert, edits) = match self.handle_learner_review(query, data).await {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(%error, "could not process learner review button");
                (texts::MOD_ACTION_FAILED, true, Vec::new())
            }
        };
        if let Err(error) = self.bot.answer_callback_query(&query.id, Some(text), alert).await {
            tracing::warn!(code = error.code, "could not answer learner review callback");
        }
        for id in edits {
            self.sync_learner_review(id, None).await;
        }
    }

    async fn handle_learner_review(&self, query: &CallbackQuery, data: &str) -> Result<ReviewResponse, HandlerError> {
        let stale = (texts::LEARNER_STALE, false, Vec::new());
        if self.settings.learner_credentials().is_none() {
            return Ok((texts::LEARNER_OFF, true, Vec::new()));
        }
        let Some((id, action)) = data.strip_prefix("lv:").and_then(|value| value.split_once(':')) else {
            return Ok(stale);
        };
        let (Ok(id), Some(card)) = (id.parse::<i64>(), accessible_callback_message(query)) else {
            return Ok(stale);
        };
        if id <= 0 || !matches!(action, "c" | "n") {
            return Ok(stale);
        }
        let confirm = action == "c";
        let Some((chat, user)) = self
            .db
            .learner_review_target(id, (card.chat.id, card.message_id), confirm)
            .await?
        else {
            return Ok(stale);
        };
        if !self.settings.chat_allowed(chat) || self.settings.moderation_mode_for(chat) == ModerationMode::Off {
            return Ok(stale);
        }
        let actor = query.from.id;
        if actor <= 0 || query.from.is_bot || !self.has_current_moderation_rights(chat, actor).await {
            return Ok((texts::ADMIN_ONLY_COMMAND, true, Vec::new()));
        }
        let (now, claim) = {
            let _sender = self.verifier.user_lock(chat, user).await;
            let now = self.clock.unix_seconds();
            (now, self.db.learner_claim_review(id, now, confirm).await?)
        };
        let (rev, first_hit_at) = match claim {
            Some(ReviewClaim::Claimed { revision, first_hit_at }) => (revision, first_hit_at),
            Some(ReviewClaim::AlreadyHandled) => return Ok(("此審查已處理。", false, Vec::new())),
            None => return Ok(stale),
        };
        if !confirm {
            self.db.learner_review_not_ad(id, user, &rev, now).await?;
            self.revoke_status_evidence(chat, user, now).await;
            self.suspend_join_rules_for_human(chat, user, now, texts::JOIN_RULE_LEGIT_REASON)
                .await;
            self.capture_feature(chat, user, now, Event::NotAd).await;
            return Ok(("已標記為非廣告。", false, vec![id]));
        }
        self.confirm_learner_review(id, user, actor, &rev, now, first_hit_at)
            .await
    }

    async fn confirm_learner_review(
        &self,
        id: i64,
        user: i64,
        actor: i64,
        rev: &Revision,
        claimed_at: i64,
        first_hit_at: i64,
    ) -> Result<ReviewResponse, HandlerError> {
        let chat = rev.chat_id;
        let target = if self.db.has_ban_case_after(chat, user, first_hit_at).await? {
            None
        } else {
            match self.bot.get_chat_member(chat, user).await {
                Ok(member) if member.user.id == user => (member.status != "kicked").then_some(member.user),
                _ => return self.retry_learner_review(id, claimed_at).await,
            }
        };
        let Some(target) = target else {
            let edits = self
                .db
                .learner_confirm_result(id, claimed_at, "already_handled", ALREADY_HANDLED)
                .await?;
            return Ok((ALREADY_HANDLED, false, edits));
        };
        let banned = self.ban_member(chat, &target, Some(actor)).await;
        if !matches!(banned, Ok(Some(_))) {
            if let Err(error) = banned {
                tracing::warn!(%error, review_id=id, "could not record learner ban");
            }
            return self.retry_learner_review(id, claimed_at).await;
        }
        let now = self.clock.unix_seconds();
        let mut case = confirmed_learner_case(rev, user, actor, now);
        if !target.is_bot {
            self.capture_feature(chat, user, now, Event::Action { freeze: true })
                .await;
        }
        case.id = self.db.create_case_with_revision(&case, rev).await?;
        if let Err(error) = self
            .purge_banned_member(case.chat_id, case.user_id, Some(case.message_id))
            .await
        {
            tracing::warn!(case_id=case.id, %error, "could not purge messages after learner confirmation");
        }
        let note = match self.moderation.learn_case(&case, actor, now).await {
            Ok(true) => CONFIRMED,
            _ => "已確認為廣告並封鎖發言者，未能更新廣告特徵。",
        };
        self.moderation.record_learner_case(&case, now).await;
        let edits = self
            .db
            .learner_confirm_result(id, claimed_at, "confirmed", note)
            .await?;
        if !target.is_bot && edits.contains(&id) {
            self.capture_feature(chat, user, self.clock.unix_seconds(), Event::Outcome("confirmed_ad"))
                .await;
        }
        Ok((note, false, edits))
    }

    async fn retry_learner_review(&self, id: i64, claimed_at: i64) -> Result<ReviewResponse, HandlerError> {
        self.db.learner_confirm_result(id, claimed_at, "pending", "").await?;
        Ok((texts::MOD_ACTION_FAILED, true, Vec::new()))
    }
}
