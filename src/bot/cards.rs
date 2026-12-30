mod central;

use std::time::Duration;

use crate::config::ModerationMode;
use crate::db::DbError;
use crate::db::moderation::Case;
use crate::learner_features::Event;
use crate::model::Authored;
use crate::moderation::profile_pointer::ProfileCandidateSource;
use crate::moderation::{Action, Observed};
use crate::tg::types::{CallbackQuery, Chat, ChatMember, InlineKeyboardMarkup, Message, SendMessageOptions, User};
use crate::tg::{TgError, extract, rich_format_rejected};

use super::commands::{accessible_callback_message, callback_button};
use super::dispatch::{Dispatcher, HandlerError, HandlerResult};
use super::probe::{ordinary_probe_member, private_admin_chat};
use super::{targets, texts};

const DAY: i64 = 86_400;
const PROCESSING: &str = "processing";
const LEARNING_UNAVAILABLE: &str = "已封鎖來源，但原始訊息資料已不在，未更新廣告特徵。";
const LEARNING_FAILED: &str = "已封鎖來源，但寫入廣告特徵失敗。";
const PROFILE_LEARNING_SKIPPED: &str = "已處置來源。個人檔案帳號未加入學習。";
const PROFILE_CARD_CHAT_TIMEOUT: Duration = Duration::from_millis(750);

fn card_cannot_be_edited(error: &TgError) -> bool {
    let reason = error.description.to_ascii_lowercase();
    let reason = reason.strip_prefix("bad request: ").unwrap_or(&reason);
    error.code == 400
        && [
            "message to edit not found",
            "message can't be edited",
            "message can not be edited",
            "message cannot be edited",
            "message_id_invalid",
        ]
        .iter()
        .any(|s| reason.starts_with(s))
}

enum CardSource<'a> {
    Post(&'a Message),
    Departure(&'a Chat, &'a User),
}

#[derive(Clone, Copy)]
enum CardAction {
    Confirm,
    Legit,
    Delete,
    Mute,
    Undo(Option<i64>),
}

impl CardAction {
    fn parse(data: &str) -> Option<(i64, Self, Option<&str>)> {
        let (id, action) = data.strip_prefix("mc:")?.split_once(':')?;
        let id = id.parse::<i64>().ok().filter(|id| *id > 0)?;
        if let Some(handle) = action.strip_prefix("profile:") {
            return Some((id, Self::Confirm, Some(handle)));
        }
        let action = match action {
            "confirm" => Self::Confirm,
            "legit" => Self::Legit,
            "delete" => Self::Delete,
            "mute" => Self::Mute,
            "undo" => Self::Undo(None),
            value if value.starts_with("v2:") => {
                let stamp = value.strip_prefix("v2:")?.strip_suffix(":undo")?;
                let version = stamp.parse::<i64>().ok()?;
                if stamp != version.to_string() {
                    return None;
                }
                Self::Undo(Some(version))
            }
            _ => return None,
        };
        Some((id, action, None))
    }

    fn button(self) -> (&'static str, &'static str) {
        match self {
            Self::Confirm => (texts::MOD_CONFIRM, "confirm"),
            Self::Legit => (texts::MOD_LEGIT, "legit"),
            Self::Delete => (texts::MOD_DELETE, "delete"),
            Self::Mute => (texts::MOD_MUTE, "mute"),
            Self::Undo(_) => (texts::MOD_UNDO, "undo"),
        }
    }

    fn supports(self, case: &Case) -> bool {
        match self {
            Self::Undo(_) => case.state == "banned",
            Self::Mute => case.user_id > 0 && matches!(case.state.as_str(), "open" | "muted"),
            _ => matches!(case.state.as_str(), "open" | "muted"),
        }
    }

    fn completed(self) -> &'static str {
        match self {
            Self::Confirm => "confirmed",
            Self::Legit => "legit",
            Self::Delete => "deleted",
            Self::Mute => "manual_mute",
            Self::Undo(_) => "undone",
        }
    }
}

fn markup(case: &Case, audit: bool, profile_handle: Option<&str>, ban_stamp: Option<i64>) -> InlineKeyboardMarkup {
    let row = |actions: &[CardAction]| {
        actions
            .iter()
            .map(|&action| {
                let (label, key) = action.button();
                let data = match action {
                    CardAction::Undo(Some(stamp)) => format!("mc:{}:v2:{stamp}:{key}", case.id),
                    _ => format!("mc:{}:{key}", case.id),
                };
                callback_button(label, data)
            })
            .collect()
    };
    let mut inline_keyboard = if audit {
        vec![row(&[CardAction::Undo(ban_stamp)])]
    } else {
        let actions: &[_] = if case.user_id > 0 {
            &[CardAction::Delete, CardAction::Mute]
        } else {
            &[CardAction::Delete]
        };
        vec![row(&[CardAction::Confirm, CardAction::Legit]), row(actions)]
    };
    if !audit && let Some(handle) = profile_handle {
        inline_keyboard.push(vec![callback_button(
            format!("確認廣告並學習 @{handle}"),
            format!("mc:{}:profile:{handle}", case.id),
        )]);
    }
    InlineKeyboardMarkup { inline_keyboard }
}

impl Dispatcher {
    pub(super) async fn observe_moderation(
        &self,
        message: &Message,
        authored: &Authored,
        edited: bool,
    ) -> Result<Option<i64>, HandlerError> {
        if message.is_automatic_forward || message.from.as_ref().is_some_and(|user| user.id == self.bot.id) {
            return Ok(None);
        }
        let chat_id = message.chat.id;
        let sender = match &message.sender_chat {
            Some(sender) if sender.id < 0 && sender.id != chat_id => sender.id,
            Some(_) => return Ok(None),
            None => match message.from.as_ref().filter(|user| user.id > 0) {
                Some(user) => user.id,
                None => return Ok(None),
            },
        };
        let now = self.clock.unix_seconds();
        if self.settings.moderation_mode_for(chat_id) == ModerationMode::Off {
            self.moderation
                .observe_authored(
                    message,
                    authored,
                    edited,
                    &self.bot.username,
                    std::future::ready(None),
                    now,
                )
                .await?;
            return Ok(None);
        }
        let _guard = self.verifier.user_lock(chat_id, sender).await;
        if message.edit_date.is_some()
            && message.sender_chat.is_none()
            && self.db.has_post_leave_ban(chat_id, sender, message.message_id).await?
        {
            return Ok(None);
        }
        if sender > 0
            && (self.verifier.is_joining(chat_id, sender)
                || self.db.active_session(chat_id, sender).await?.is_some()
                || self.verifier.is_admin(chat_id, sender).await)
        {
            return Ok(None);
        }
        let contact_admin_status = async {
            match authored.contact_user_id {
                Some(id) if id == sender => Some(false),
                Some(id) => self.verifier.admin_status(chat_id, id).await,
                None => Some(false),
            }
        };
        let observation_time = self.clock.unix_seconds();
        let candidate = !edited
            && message.edit_date.is_none()
            && self.settings.probe_delete_enabled_for(chat_id)
            && message.sender_chat.is_none()
            && message.from.as_ref().is_some_and(|user| !user.is_bot)
            && crate::spam::probe_question::matches_probe_question(authored)
            && self.db.observation_history(chat_id, message.message_id).await?.1 == 0;
        let (observed, review) = self
            .moderation
            .observe_authored(
                message,
                authored,
                edited,
                &self.bot.username,
                contact_admin_status,
                observation_time,
            )
            .await?;
        if message.sender_chat.is_none()
            && message.from.as_ref().is_some_and(|user| !user.is_bot)
            && self
                .moderate_post_leave(
                    &message.chat,
                    sender,
                    Some(message.message_id),
                    None,
                    observed.as_ref().map(|item| item.case.id),
                )
                .await?
        {
            return Ok(None);
        }
        if let Some(observed) = observed {
            let (audit, note) = self.apply_moderation(message, &observed).await?;
            let authored = extract::authored(&message.raw);
            self.send_moderation_card(CardSource::Post(message), &authored, &observed, audit, note)
                .await?;
        } else if review.is_none() && candidate {
            self.db
                .create_probe(chat_id, sender, message.message_id, message.date, observation_time)
                .await?;
        }
        Ok(review)
    }

    pub(super) async fn moderate_departure(&self, chat: &Chat, user_id: i64, left_at: i64) -> HandlerResult {
        self.moderate_post_leave(chat, user_id, None, Some(left_at), None)
            .await?;
        Ok(())
    }

    // Both callers hold the sender lock, including through the Telegram action.
    async fn moderate_post_leave(
        &self,
        chat: &Chat,
        user_id: i64,
        message_id: Option<i64>,
        departure_at: Option<i64>,
        new_case_id: Option<i64>,
    ) -> Result<bool, HandlerError> {
        let chat_id = chat.id;
        if self.settings.moderation_mode_for(chat_id) == ModerationMode::Off {
            return Ok(false);
        }
        let Some((revision, left_at)) = self
            .db
            .post_leave_observation(chat_id, user_id, message_id, departure_at)
            .await?
        else {
            return Ok(false);
        };
        let now = self.clock.unix_seconds();
        let Some(tenure) = self
            .moderation
            .post_leave_tenure(chat_id, user_id, revision.date, now)
            .await?
        else {
            return Ok(false);
        };
        if !self
            .db
            .can_claim_post_leave(&revision, new_case_id, Some(self.bot.id))
            .await?
        {
            return Ok(false);
        }
        let member = match self.bot.get_chat_member(chat_id, user_id).await {
            Ok(member) if member.user.id == user_id && matches!(member.status.as_str(), "left" | "kicked") => member,
            _ => return Ok(false),
        };
        let Some(observed) = self
            .moderation
            .claim_post_leave(&revision, left_at, tenure, now, new_case_id)
            .await?
        else {
            return Ok(false);
        };
        if !observed.enforced {
            return Ok(true);
        }
        let case = &observed.case;
        let audit = self.ban_case(case, None, Some(&member.user), self.bot.id).await?;
        let state = if audit { "banned" } else { "open" };
        self.db
            .claim_case(case.id, PROCESSING, state, self.bot.id, self.clock.unix_seconds())
            .await?;
        if audit {
            self.announce_automatic_ban(case, revision.score >= 4.0).await;
        }
        let note = (!audit).then_some(texts::MOD_AUTO_FAILED);
        let authored = Authored {
            text: revision.excerpt.unwrap_or_default(),
            ..Authored::default()
        };
        self.send_moderation_card(
            CardSource::Departure(chat, &member.user),
            &authored,
            &observed,
            audit,
            note,
        )
        .await?;
        Ok(true)
    }

    async fn apply_moderation(
        &self,
        message: &Message,
        observed: &Observed,
    ) -> Result<(bool, Option<&'static str>), DbError> {
        if !observed.enforced || matches!(observed.action, Action::Review | Action::None) {
            return Ok((false, None));
        }
        let case = &observed.case;
        let mut member = None;
        if case.user_id > 0 {
            // Refresh the role before any automatic Telegram mutation.
            member = self
                .bot
                .get_chat_member(case.chat_id, case.user_id)
                .await
                .ok()
                .filter(|member| {
                    member.user.id == case.user_id && matches!(member.status.as_str(), "member" | "restricted" | "left")
                });
            if member.is_none() {
                return Ok((false, Some(texts::MOD_AUTO_FAILED)));
            }
        }
        // An unban can downgrade an automatic Teach row without changing its ID.
        // Keep the reader from this final score check through the Telegram action.
        let teaching_guard = if case.is_manual_sample() {
            let guard = self.db.teaching_guard.read().await;
            let Some(sample) = case.reasons.first().and_then(|r| r.evidence.parse::<i64>().ok()) else {
                return Ok((false, Some(texts::TEACHING_WITHDRAWN)));
            };
            if !self.db.teaching_ban_active(&self.settings, case.chat_id, sample).await {
                return Ok((false, Some(texts::TEACHING_WITHDRAWN)));
            }
            Some(guard)
        } else {
            None
        };
        let now = self.clock.unix_seconds();
        if !self
            .db
            .claim_case(case.id, "open", PROCESSING, self.bot.id, now)
            .await?
        {
            return Ok((false, None));
        }
        let (state, note) = match observed.action {
            Action::Ban if self.ban_case(case, Some(message), None, self.bot.id).await? => ("banned", None),
            Action::DeleteMute(seconds) => {
                let deleted = self.delete_case_message(case).await;
                let muted = if let Some(member) = member
                    .as_ref()
                    .filter(|member| may_replace_restriction(member, self.clock.unix_seconds().saturating_add(seconds)))
                {
                    !matches!(member.status.as_str(), "left") && self.mute_case(case, seconds).await?
                } else {
                    false
                };
                if deleted || muted {
                    self.capture_feature(case.chat_id, case.user_id, now, Event::Action { freeze: false })
                        .await;
                }
                match (deleted, muted) {
                    (true, true) => ("muted", Some(texts::MOD_AUTO_DELETED_MUTED)),
                    (false, true) => ("muted", Some(texts::MOD_AUTO_MUTED)),
                    (true, false) => ("open", Some(texts::MOD_AUTO_DELETED)),
                    (false, false) => ("open", Some(texts::MOD_AUTO_FAILED)),
                }
            }
            _ => ("open", Some(texts::MOD_AUTO_FAILED)),
        };
        drop(teaching_guard);
        self.db
            .claim_case(case.id, PROCESSING, state, self.bot.id, self.clock.unix_seconds())
            .await?;
        let audit = state == "banned";
        if audit {
            self.announce_automatic_ban(case, true).await;
        }
        Ok((audit, note))
    }

    async fn announce_automatic_ban(&self, case: &Case, learn: bool) {
        if learn
            && let Err(error) = self
                .moderation
                .learn_automatic_ban(case, self.clock.unix_seconds())
                .await
        {
            tracing::warn!(case_id = case.id, %error, "could not record moderation learning from automatic ban");
        }
        let locale = self.settings.group_language_for(case.chat_id);
        match self
            .bot
            .send_message(
                case.chat_id,
                texts::group(locale).mod_auto_ban_notice,
                SendMessageOptions::default(),
            )
            .await
        {
            Ok(notice) => self.verifier.delete_later(case.chat_id, vec![notice.message_id], 60),
            Err(error) => tracing::warn!(
                case_id = case.id,
                code = error.code,
                "could not send moderation ban notice"
            ),
        }
    }

    fn moderation_card_destination(&self, case: &Case, mode: ModerationMode, audit: bool) -> Option<i64> {
        let fallback = (mode == ModerationMode::Enforce
            || (audit
                && case
                    .reasons
                    .first()
                    .is_some_and(|reason| reason.code == "post_and_leave")))
        .then_some(case.chat_id);
        self.settings.admin_chat_id.or(fallback)
    }

    async fn send_moderation_card(
        &self,
        source: CardSource<'_>,
        authored: &Authored,
        observed: &Observed,
        audit: bool,
        note: Option<&str>,
    ) -> HandlerResult {
        let case = &observed.case;
        let mode = self.settings.moderation_mode_for(case.chat_id);
        let Some(destination) = self.moderation_card_destination(case, mode, audit) else {
            return Ok(());
        };
        let attribution_test = self.settings.is_profile_attribution_test_chat(case.chat_id);
        if attribution_test
            && (!self.private_attribution_test_source(case.chat_id).await
                || !self.private_profile_card_chat(case.chat_id, destination).await)
        {
            return Ok(());
        }
        let heading = if audit {
            texts::MOD_AUDIT_HEADER
        } else if mode != ModerationMode::Enforce && !observed.enforced {
            texts::MOD_SHADOW_HEADER
        } else {
            texts::MOD_REVIEW_HEADER
        };
        let identity = match source {
            CardSource::Post(message) => {
                texts::CardIdentity::from_message(&self.db, &self.bot, case.chat_id, case.user_id, Some(message)).await
            }
            CardSource::Departure(chat, user) => texts::CardIdentity::new(
                case.chat_id,
                chat.title.as_deref().unwrap_or_default(),
                case.user_id,
                &targets::full_name(user),
            )
            .with_group_username(chat.username.as_deref()),
        };
        let profile_candidate = if !audit
            && observed.profile_candidate.as_ref().is_some_and(|candidate| {
                !attribution_test || matches!(candidate.source, ProfileCandidateSource::PersonalChannel(_))
            })
            && (attribution_test || self.private_profile_card_chat(case.chat_id, destination).await)
        {
            observed.profile_candidate.as_ref()
        } else {
            None
        };
        let profile_handle = profile_candidate.map(|candidate| candidate.handle.as_str());
        let markup = if attribution_test {
            InlineKeyboardMarkup {
                inline_keyboard: profile_handle
                    .into_iter()
                    .map(|handle| {
                        vec![callback_button(
                            format!("測試：只記錄 @{handle}"),
                            format!("pt:{}:{handle}", case.id),
                        )]
                    })
                    .collect(),
            }
        } else {
            // The caller still holds the member lock for this automatic ban.
            let stamp = if audit && case.user_id > 0 {
                self.db
                    .automatic_ban_stamp(case.chat_id, case.user_id, self.bot.id)
                    .await?
            } else {
                None
            };
            markup(case, audit, profile_handle, stamp)
        };
        // The separate pt: attribution-test callback edits card.text in place.
        // Keep its original HTML body until that callback understands rich messages.
        let mut rich =
            !attribution_test && destination != case.chat_id && self.settings.admin_chat_id == Some(destination);
        let mut edit = case.card_message_id.filter(|_| case.card_chat_id == Some(destination));
        // Keep the original evidence ID for enforcement and show the same number as /teachall list.
        let mut display = std::borrow::Cow::Borrowed(case);
        if case.is_manual_sample()
            && let Ok(sample) = case.reasons[0].evidence.parse::<i64>()
        {
            display.to_mut().reasons[0].evidence = match self.db.teaching_material_id(sample).await {
                Ok(Some(id)) => id.to_string(),
                Ok(None) => "已撤回".to_owned(),
                Err(_) => "暫時無法查詢".to_owned(),
            };
        }
        // Each retry retires one option permanently: rich formatting or an
        // existing card Telegram has confirmed can no longer be edited.
        loop {
            let render = if rich {
                texts::rich_moderation_card
            } else {
                texts::moderation_card
            };
            let mut body = render(
                &display,
                &identity,
                authored,
                observed.tenure,
                observed.edit_age_secs,
                heading,
                note,
            );
            if let Some(candidate) = profile_candidate {
                let kind = match candidate.source {
                    ProfileCandidateSource::Bio => "簡介",
                    ProfileCandidateSource::PersonalChannel(_) => "個人頻道",
                };
                let handle = texts::escape(&candidate.handle);
                let label = format!("發文時觀察到的{kind}目的地：<code>@{handle}</code>");
                if rich {
                    body.push_str(&format!("\n\n<p>{label}</p>"));
                } else {
                    body.push('\n');
                    body.push_str(&label);
                }
            }
            let result = match (edit, rich, &source) {
                (Some(id), true, _) => self.bot.edit_rich_message(destination, id, &body, &markup).await,
                (Some(id), false, _) => self.bot.edit_message_text(destination, id, &body, Some(&markup)).await,
                (None, true, _) => {
                    self.bot
                        .send_rich_message(
                            destination,
                            &body,
                            SendMessageOptions {
                                reply_markup: Some(&markup),
                                ..Default::default()
                            },
                        )
                        .await
                }
                (None, false, CardSource::Post(message)) if destination == case.chat_id && !audit => {
                    // The original can already have been deleted by the lower action tier.
                    self.send_moderation_reply(message, &body, &markup).await
                }
                (None, false, _) => {
                    self.bot
                        .send_message(
                            destination,
                            &body,
                            SendMessageOptions {
                                reply_markup: Some(&markup),
                                ..Default::default()
                            },
                        )
                        .await
                }
            };
            match result {
                Ok(sent) => {
                    if edit.is_none() {
                        self.db.set_case_card(case.id, destination, sent.message_id).await?;
                    }
                    return Ok(());
                }
                Err(error)
                    if edit.is_some() && error.code == 400 && error.description.contains("message is not modified") =>
                {
                    return Ok(());
                }
                Err(error) if rich && rich_format_rejected(&error) => rich = false,
                Err(error) if edit.is_some() && card_cannot_be_edited(&error) => edit = None,
                Err(error) => return Err(error.into()),
            }
        }
    }

    async fn send_moderation_reply(
        &self,
        message: &Message,
        text: &str,
        markup: &InlineKeyboardMarkup,
    ) -> Result<Message, crate::tg::TgError> {
        use crate::tg::types::ReplyParameters;
        self.bot
            .send_message(
                message.chat.id,
                text,
                SendMessageOptions {
                    reply_markup: Some(markup),
                    reply_parameters: Some(ReplyParameters {
                        message_id: message.message_id,
                        allow_sending_without_reply: Some(true),
                    }),
                    message_thread_id: if message.raw["is_topic_message"].as_bool() == Some(true) {
                        message.raw["message_thread_id"].as_i64()
                    } else {
                        None
                    },
                },
            )
            .await
    }

    pub(super) async fn on_moderation_button(&self, query: &CallbackQuery, data: &str) -> HandlerResult {
        let (Some((id, action, profile_handle)), Some(message)) =
            (CardAction::parse(data), accessible_callback_message(query))
        else {
            return self.answer_moderation_button(query, texts::DONE, false).await;
        };
        let bound = |case: &Case| {
            self.settings.moderation_mode_for(case.chat_id) != ModerationMode::Off
                && self.settings.chat_allowed(case.chat_id)
                && !self.settings.is_profile_attribution_test_chat(case.chat_id)
                && case.card_chat_id == Some(message.chat.id)
                && case.card_message_id == Some(message.message_id)
                && action.supports(case)
        };
        let Some(observed) = self.db.get_case(id).await?.filter(bound) else {
            return self.answer_moderation_button(query, texts::DONE, false).await;
        };
        let actor = query.from.id;
        // CallbackQuery identifies the clicking user. sender_chat identifies the card sender,
        // never the operator, so only a real user's live role in the originating chat can authorize.
        if actor <= 0 || query.from.is_bot {
            return self
                .answer_moderation_button(query, texts::ADMIN_ONLY_COMMAND, true)
                .await;
        }
        let _guard = self.verifier.user_lock(observed.chat_id, observed.user_id).await;
        // A refresh may have replaced the card while this callback waited for the member lock.
        let Some(case) = self.db.get_case(id).await?.filter(bound).filter(|case| {
            case.chat_id == observed.chat_id
                && case.user_id == observed.user_id
                && case.message_id == observed.message_id
                && case.revision == observed.revision
                && case.state == observed.state
        }) else {
            return self.answer_moderation_button(query, texts::DONE, false).await;
        };
        let moderator = self.has_current_moderation_rights(case.chat_id, actor).await;
        if !moderator
            && !(matches!(action, CardAction::Undo(_))
                && case.user_id > 0
                && query.from.raw["is_bot"].as_bool() == Some(false)
                && self.settings.admin_chat_id == Some(message.chat.id)
                && self.owner_can_unban(actor, case.chat_id).await)
        {
            return self
                .answer_moderation_button(query, texts::ADMIN_ONLY_COMMAND, true)
                .await;
        }
        let stale = if let CardAction::Undo(stamp) = action {
            if let Some(stamp) = stamp {
                if self
                    .db
                    .automatic_ban_stamp(case.chat_id, case.user_id, self.bot.id)
                    .await?
                    != Some(stamp)
                {
                    return self
                        .answer_moderation_button(query, texts::OWNER_UNBAN_STALE, true)
                        .await;
                }
            } else if !moderator {
                return self
                    .answer_moderation_button(query, texts::OWNER_UNBAN_STALE, true)
                    .await;
            }
            self.db
                .latest_ban_case(case.chat_id, case.user_id)
                .await?
                .is_some_and(|latest| latest.id != case.id)
        } else {
            self.db.case_is_superseded(&case).await?
        };
        if stale {
            return self.answer_moderation_button(query, texts::DONE, false).await;
        }
        if !moderator {
            let CardAction::Undo(Some(stamp)) = action else {
                return self
                    .answer_moderation_button(query, texts::OWNER_UNBAN_STALE, true)
                    .await;
            };
            let Some(member) = self.release_target_member(case.chat_id, case.user_id).await else {
                return self
                    .answer_moderation_button(query, texts::OWNER_UNBAN_FAILED, true)
                    .await;
            };
            if !self
                .owner_card_ban_is_current(case.chat_id, case.user_id, stamp, &member)
                .await?
            {
                return self
                    .answer_moderation_button(query, texts::OWNER_UNBAN_STALE, true)
                    .await;
            }
        }
        if let Some(handle) = profile_handle
            && (!self.moderation.matches_profile_handle(&case, handle).await?
                || !self.private_profile_card_chat(case.chat_id, message.chat.id).await)
        {
            return self.answer_moderation_button(query, texts::DONE, false).await;
        }
        let feedback_target = if case.is_feedback_review()
            && matches!(action, CardAction::Confirm | CardAction::Delete | CardAction::Mute)
        {
            let target = self.bot.get_chat_member(case.chat_id, case.user_id).await;
            let Ok(member) = target else {
                return self.answer_moderation_button(query, texts::LEARNER_STALE, true).await;
            };
            if !ordinary_probe_member(&member, case.user_id)
                || !self
                    .moderation
                    .feedback_card_current(&case, self.clock.unix_seconds())
                    .await
            {
                return self.answer_moderation_button(query, texts::LEARNER_STALE, true).await;
            }
            Some(member.user)
        } else {
            None
        };
        let now = self.clock.unix_seconds();
        let claimed = if feedback_target.is_some() {
            self.db.claim_review_card(&case, actor, now).await?
        } else {
            self.db.claim_case(case.id, &case.state, PROCESSING, actor, now).await?
        };
        if !claimed {
            return self.answer_moderation_button(query, texts::DONE, false).await;
        }
        if !self
            .execute_moderation_button(&case, action, actor, feedback_target.as_ref())
            .await?
        {
            self.db
                .claim_case(case.id, PROCESSING, &case.state, actor, self.clock.unix_seconds())
                .await?;
            return self
                .answer_moderation_button(query, texts::MOD_ACTION_FAILED, true)
                .await;
        }
        let (_, learning_note) = self
            .record_moderation_decision(&case, action, actor, profile_handle, now)
            .await?;
        if let Err(error) = self
            .answer_moderation_button(query, learning_note.unwrap_or(texts::DONE), learning_note.is_some())
            .await
        {
            tracing::debug!(case_id = case.id, %error, "could not acknowledge moderation callback");
        }
        self.complete_moderation_card(message, &case, action, learning_note)
            .await;
        Ok(())
    }

    // The caller holds the member lock, owns the processing claim, and has
    // already received confirmation of the requested Telegram action.
    async fn record_moderation_decision(
        &self,
        case: &Case,
        action: CardAction,
        actor: i64,
        profile_handle: Option<&str>,
        now: i64,
    ) -> Result<(bool, Option<&'static str>), DbError> {
        let mut learning_note = if matches!(action, CardAction::Confirm) {
            match self.moderation.learn_case(case, actor, now).await {
                Ok(true) => None,
                Ok(false) => Some(LEARNING_UNAVAILABLE),
                Err(error) => {
                    tracing::warn!(case_id = case.id, %error, "could not learn from the confirmed moderation case");
                    Some(LEARNING_FAILED)
                }
            }
        } else {
            None
        };
        if let Some(handle) = profile_handle {
            match self.db.learn_profile_handle(case, handle, actor, now).await {
                Ok(true) => {}
                Ok(false) => learning_note = learning_note.or(Some(PROFILE_LEARNING_SKIPPED)),
                Err(error) => {
                    tracing::warn!(case_id = case.id, %error, "could not learn a confirmed profile destination");
                    learning_note = learning_note.or(Some(PROFILE_LEARNING_SKIPPED));
                }
            }
        }
        let decided_at = self.clock.unix_seconds();
        let decided = self
            .db
            .claim_case(case.id, PROCESSING, action.completed(), actor, decided_at)
            .await?;
        if decided {
            let feature = match action {
                CardAction::Confirm => Some(Event::Outcome("confirmed_ad")),
                CardAction::Legit => Some(Event::Legit),
                CardAction::Delete | CardAction::Mute => Some(Event::Action { freeze: false }),
                CardAction::Undo(_) => None,
            };
            if let Some(feature) = feature {
                self.capture_feature(case.chat_id, case.user_id, decided_at, feature)
                    .await;
            }
        }
        if decided && matches!(action, CardAction::Confirm | CardAction::Legit | CardAction::Undo(_)) {
            self.moderation.record_learner_case(case, decided_at).await;
        }
        if decided && matches!(action, CardAction::Legit) {
            self.revoke_status_evidence(case.chat_id, case.user_id, decided_at)
                .await;
            self.suspend_join_rules_for_human(case.chat_id, case.user_id, decided_at, texts::JOIN_RULE_LEGIT_REASON)
                .await;
        }
        Ok((decided, learning_note))
    }

    async fn complete_moderation_card(
        &self,
        message: &Message,
        case: &Case,
        action: CardAction,
        learning_note: Option<&str>,
    ) {
        let original = message.text.as_deref().unwrap_or_default();
        // A bound card may still be actionable after the admin chat has changed.
        let mode = self.settings.moderation_mode_for(case.chat_id);
        let audit = case.state == "banned" && mode == ModerationMode::Confirmed;
        let current = self.moderation_card_destination(case, mode, audit) == Some(message.chat.id);
        let empty = InlineKeyboardMarkup::default();
        if !message.raw["rich_message"].is_null() {
            if current
                && self.settings.admin_chat_id == Some(message.chat.id)
                && message.chat.id != case.chat_id
                && let Some(body) = texts::completed_rich_moderation_card(
                    message,
                    case,
                    matches!(action, CardAction::Legit | CardAction::Mute),
                    learning_note,
                )
                && self
                    .bot
                    .edit_rich_message(message.chat.id, message.message_id, &body, &empty)
                    .await
                    .is_ok()
            {
                return;
            }
            // Never overwrite an unrecognized rich body with an empty text completion.
            let _ = self
                .bot
                .clear_message_keyboard(message.chat.id, message.message_id)
                .await;
            return;
        }
        let mut completed = if current && let Some((heading, tail)) = texts::legacy_moderation_body(original, case) {
            let identity = texts::CardIdentity::resolve(&self.db, &self.bot, case.chat_id, "", case.user_id, "").await;
            texts::legacy_moderation_done(heading, tail, case.message_id, &identity)
        } else if current
            && let Some(named) =
                texts::named_moderation_done(message, case, matches!(action, CardAction::Legit | CardAction::Mute))
        {
            named
        } else {
            texts::moderation_done(original)
        };
        if let Some(note) = learning_note {
            completed.push('\n');
            completed.push_str(note);
        }
        let _ = self
            .bot
            .edit_message_text(message.chat.id, message.message_id, &completed, Some(&empty))
            .await;
    }

    pub(super) async fn private_profile_card_chat(&self, source: i64, destination: i64) -> bool {
        source != destination
            && self.settings.admin_chat_id == Some(destination)
            && tokio::time::timeout(PROFILE_CARD_CHAT_TIMEOUT, self.bot.get_chat(destination))
                .await
                .is_ok_and(|result| result.is_ok_and(|chat| chat.id == destination && private_admin_chat(&chat)))
    }

    async fn answer_moderation_button(&self, query: &CallbackQuery, text: &str, alert: bool) -> HandlerResult {
        self.bot.answer_callback_query(&query.id, Some(text), alert).await?;
        Ok(())
    }

    async fn execute_moderation_button(
        &self,
        case: &Case,
        action: CardAction,
        actor: i64,
        target: Option<&User>,
    ) -> Result<bool, DbError> {
        let now = self.clock.unix_seconds();
        match action {
            CardAction::Confirm => return self.ban_case(case, None, target, actor).await,
            CardAction::Legit => {
                self.verifier
                    .restore_moderation_mute(case.id, case.chat_id, case.user_id, false)
                    .await?;
                self.moderation.retract_case(case, now).await?;
            }
            CardAction::Delete => return Ok(self.delete_case_message(case).await),
            CardAction::Mute => return self.mute_case(case, DAY).await,
            CardAction::Undo(_) => {
                if !self.unban_target(case.chat_id, case.user_id).await? {
                    return Ok(false);
                }
                self.verifier
                    .restore_moderation_mute(case.id, case.chat_id, case.user_id, true)
                    .await?;
                self.moderation.retract_case(case, now).await?;
            }
        }
        Ok(true)
    }

    async fn ban_case(
        &self,
        case: &Case,
        message: Option<&Message>,
        live_user: Option<&User>,
        actor: i64,
    ) -> Result<bool, DbError> {
        let anchor = Some(case.message_id).filter(|&id| id != 0);
        let result = if case.user_id < 0 {
            let title = message
                .and_then(|message| message.sender_chat.as_ref())
                .and_then(|channel| channel.title.as_deref());
            self.ban_sender_and_purge(case.chat_id, case.user_id, title, anchor, Some(actor))
                .await?
        } else {
            let target = match message
                .and_then(|message| message.from.as_ref())
                .filter(|user| user.id == case.user_id)
                .or(live_user)
            {
                Some(user) => user.clone(),
                None => targets::member_user(&self.bot, case.chat_id, case.user_id).await,
            };
            self.ban_and_purge(case.chat_id, &target, anchor, Some(actor), false)
                .await?
        };
        Ok(result.is_some())
    }

    async fn delete_case_message(&self, case: &Case) -> bool {
        match self.bot.delete_message(case.chat_id, case.message_id).await {
            Ok(deleted) => deleted,
            Err(error) if error.code == 400 && error.description.contains("message to delete not found") => true,
            Err(error) => {
                tracing::warn!(case_id = case.id, code = error.code, "moderation deletion failed");
                false
            }
        }
    }

    async fn mute_case(&self, case: &Case, seconds: i64) -> Result<bool, DbError> {
        self.verifier
            .mute_for_moderation(case.id, case.chat_id, case.user_id, seconds)
            .await
    }
}

fn may_replace_restriction(member: &ChatMember, until: i64) -> bool {
    member.status != "restricted" || member.until_date.is_some_and(|expiry| expiry > 0 && expiry <= until)
}

#[test]
fn only_explicit_rejections_allow_a_card_retry() {
    for (code, description) in [
        (400, "Bad Request: can't parse rich message"),
        (400, "RICH_MESSAGE_INVALID"),
        (400, "Bad Request: can't parse entities"),
        (404, "Method not found"),
    ] {
        let error = TgError::new(code, description);
        assert!(rich_format_rejected(&error));
        assert!(!card_cannot_be_edited(&error));
    }
    for (code, description) in [
        (0, "timeout"),
        (429, "too many requests"),
        (503, "invalid rich message"),
        (400, "message is not modified"),
        (400, "chat not found"),
        (404, "Not Found"),
        (400, "Bad Request: failed to parse button: message can't be edited"),
    ] {
        let error = TgError::new(code, description);
        assert!(!rich_format_rejected(&error));
        assert!(!card_cannot_be_edited(&error));
    }
    for description in ["Bad Request: message to edit not found", "message can't be edited"] {
        let error = TgError::new(400, description);
        assert!(card_cannot_be_edited(&error));
        assert!(!rich_format_rejected(&error));
    }
}
