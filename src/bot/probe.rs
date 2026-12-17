use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::time::Instant;

use crate::config::{ProbeDeleteAction, ProbeDeleteMethod};
use crate::db::probe::{PROBE_KICK_SECONDS, Probe, ProbeAction, ProbeCopy, ProbeOutcome};
use crate::tg::TgError;
use crate::tg::types::{CallbackQuery, Chat, ChatMember, InlineKeyboardMarkup, SendMessageOptions};

use super::commands::{accessible_callback_message, callback_button};
use super::dispatch::{Dispatcher, HandlerResult};
use super::texts;

const KICK_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const KICK_CLOCK_FRESHNESS: Duration = Duration::from_secs(5);
const STALE: &str = "這張審核卡已失效或已處理。";
const PASSED: &str = "已放行。";
const KICKED: &str = "已移出群組，60 秒後可重新加入。";
const KICK_CLOCK_UNVERIFIED: &str = "無法核對 Telegram 與機器人的時間，移出請求未送出。";
const KICK_NOT_ATTEMPTED: &str = "移出請求已逾時，未送出。";
const KICK_UNCONFIRMED: &str = "無法確認是否已移出群組，請檢查成員狀態。";
const KICK_NOTE: &str = "Kick 會移出成員 60 秒。Telegram 也會移除該成員在超級群組的訊息。";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceCheck {
    Present,
    Unavailable,
    Unsupported,
    MessageIdInvalid,
    Indeterminate,
}

impl SourceCheck {
    fn outcome(self) -> ProbeOutcome {
        match self {
            Self::Present => ProbeOutcome::Present,
            Self::Unavailable => ProbeOutcome::Unavailable,
            Self::Unsupported | Self::MessageIdInvalid | Self::Indeterminate => ProbeOutcome::Indeterminate,
        }
    }

    fn log_label(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Unavailable => "unavailable",
            Self::Unsupported => "unsupported",
            Self::MessageIdInvalid => "message_id_invalid",
            Self::Indeterminate => "indeterminate",
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum KickResult {
    Stale,
    Accepted,
    ClockUnverified,
    NotAttempted,
    Unconfirmed,
}

impl Dispatcher {
    pub(crate) async fn sweep_probes(&self) {
        if let Err(error) = self.sweep_probe_copies().await {
            tracing::warn!(%error, "could not sweep probe copy cleanup");
        }
        let probes = match self.db.due_probes(self.clock.unix_seconds()).await {
            Ok(probes) => probes,
            Err(error) => {
                tracing::warn!(%error, "could not read due deletion probes");
                return;
            }
        };
        if probes.is_empty() {
            return;
        }
        let destination = self.probe_admin_chat().await;
        for probe in probes {
            let result = if !self.settings.probe_delete_enabled_for(probe.chat_id) {
                self.db.retire_probe(probe.id).await.map(|_| ()).map_err(Into::into)
            } else if let Some(destination) = destination {
                self.process_probe(probe, destination).await
            } else {
                Ok(())
            };
            if let Err(error) = result {
                tracing::warn!(%error, "could not process deletion probe");
            }
        }
    }

    async fn probe_admin_chat(&self) -> Option<i64> {
        let id = self.settings.admin_chat_id?;
        let chat = self.bot.get_chat(id).await.ok()?;
        (chat.id == id && private_admin_chat(&chat)).then_some(id)
    }

    async fn process_probe(&self, probe: Probe, destination: i64) -> HandlerResult {
        let now = self.clock.unix_seconds();
        let (probe, outcome, name) = if let Some(outcome) = probe.outcome {
            (probe, outcome, String::new())
        } else {
            let Some(probe) = self.db.claim_probe_check(probe.id, now).await? else {
                return Ok(());
            };
            let Some(name) = self.probe_member_name(probe.chat_id, probe.user_id).await else {
                self.db.retire_probe(probe.id).await?;
                return Ok(());
            };
            let outcome = self.check_probe_source(&probe, destination).await?;
            if !self
                .db
                .publish_probe_result(probe.id, outcome, self.clock.unix_seconds())
                .await?
            {
                return Ok(());
            }
            (probe, outcome, name)
        };
        match outcome {
            ProbeOutcome::Unavailable
                if self.settings.probe_delete_action == ProbeDeleteAction::Kick
                    && self.settings.probe_delete_method != ProbeDeleteMethod::Verify =>
            {
                let result = self.kick_probe(&probe, ProbeAction::AutoKick, None).await?;
                let notice = match result {
                    KickResult::Stale => return Ok(self.db.retire_probe(probe.id).await?),
                    KickResult::Accepted => KICKED,
                    KickResult::ClockUnverified => {
                        self.db.retire_probe(probe.id).await?;
                        KICK_CLOCK_UNVERIFIED
                    }
                    KickResult::NotAttempted => KICK_NOT_ATTEMPTED,
                    KickResult::Unconfirmed => KICK_UNCONFIRMED,
                };
                let (mut text, username) = self.probe_card_text(&probe, outcome, &name).await;
                text.push_str(&format!("\n\n{notice}"));
                let entity = texts::group_link_entity(&text, probe.chat_id, username.as_deref(), None);
                self.bot
                    .send_plain_card(destination, &text, SendMessageOptions::default(), entity, false)
                    .await?;
            }
            ProbeOutcome::Present | ProbeOutcome::Unavailable | ProbeOutcome::UnavailableForReview => {
                self.send_probe_card(&probe, outcome, destination, &name).await?;
            }
            ProbeOutcome::Indeterminate => {}
        }
        Ok(())
    }

    async fn check_probe_source(&self, probe: &Probe, destination: i64) -> Result<ProbeOutcome, crate::db::DbError> {
        let method = self.settings.probe_delete_method;
        if method == ProbeDeleteMethod::Copy {
            let copy = self.copy_probe_source(probe, destination).await?;
            if copy == SourceCheck::MessageIdInvalid {
                return Ok(corroborate(self.react_to_probe_source(probe).await, copy));
            }
            return Ok(copy.outcome());
        }

        let reaction = self.react_to_probe_source(probe).await;
        if method == ProbeDeleteMethod::Reaction
            && !matches!(reaction, SourceCheck::Unsupported | SourceCheck::MessageIdInvalid)
        {
            return Ok(reaction.outcome());
        }
        if reaction == SourceCheck::Indeterminate {
            tracing::info!(
                reaction = "indeterminate",
                copy = "skipped",
                "deletion probe comparison"
            );
            return Ok(ProbeOutcome::Indeterminate);
        }
        let copy = self.copy_probe_source(probe, destination).await?;
        if method == ProbeDeleteMethod::Verify {
            tracing::info!(
                reaction = reaction.log_label(),
                copy = copy.log_label(),
                "deletion probe comparison"
            );
        }
        Ok(corroborate(reaction, copy))
    }

    async fn react_to_probe_source(&self, probe: &Probe) -> SourceCheck {
        match self.bot.probe_empty_reaction(probe.chat_id, probe.message_id).await {
            Ok(true) => SourceCheck::Present,
            Err(error) if bad_request(&error) => match description(&error).as_str() {
                "message not found" | "message to react not found" => SourceCheck::Unavailable,
                "message_id_invalid" => SourceCheck::MessageIdInvalid,
                "reaction_empty"
                | "reactions_not_available"
                | "reactions_disabled"
                | "reactions are disabled in the chat"
                | "reactions are not available for this message" => SourceCheck::Unsupported,
                _ => SourceCheck::Indeterminate,
            },
            _ => SourceCheck::Indeterminate,
        }
    }

    async fn copy_probe_source(&self, probe: &Probe, destination: i64) -> Result<SourceCheck, crate::db::DbError> {
        match self
            .bot
            .probe_copy_message(destination, probe.chat_id, probe.message_id)
            .await
        {
            Ok(message_id) if message_id > 0 => {
                let saved = self.db.remember_probe_copy(probe.id, destination, message_id).await;
                let deleted = self.delete_probe_copy(destination, message_id).await;
                if deleted {
                    if saved.is_ok() {
                        self.db.forget_probe_copy(probe.id, destination, message_id).await?;
                    }
                } else if saved.is_err() {
                    self.db.remember_probe_copy(probe.id, destination, message_id).await?;
                }
                Ok(SourceCheck::Present)
            }
            Err(error) if bad_request(&error) => Ok(match description(&error).as_str() {
                "message to copy not found" => SourceCheck::Unavailable,
                "message_id_invalid" => SourceCheck::MessageIdInvalid,
                _ => SourceCheck::Indeterminate,
            }),
            _ => Ok(SourceCheck::Indeterminate),
        }
    }

    async fn sweep_probe_copies(&self) -> HandlerResult {
        for ProbeCopy {
            probe_id,
            chat_id,
            message_id,
        } in self.db.pending_probe_copies().await?
        {
            if self.delete_probe_copy(chat_id, message_id).await {
                self.db.forget_probe_copy(probe_id, chat_id, message_id).await?;
            }
        }
        Ok(())
    }

    async fn delete_probe_copy(&self, destination: i64, message_id: i64) -> bool {
        match self.bot.delete_message(destination, message_id).await {
            Ok(true) => true,
            Err(error) if bad_request(&error) && description(&error) == "message to delete not found" => true,
            Err(error) => {
                tracing::warn!(code = error.code, "deletion probe copy cleanup needs retry");
                false
            }
            Ok(false) => {
                tracing::warn!("deletion probe copy cleanup needs retry");
                false
            }
        }
    }

    async fn probe_card_text(&self, probe: &Probe, outcome: ProbeOutcome, name: &str) -> (String, Option<String>) {
        let identity = texts::CardIdentity::resolve(&self.db, &self.bot, probe.chat_id, "", probe.user_id, name).await;
        let header = match outcome {
            ProbeOutcome::Present => "🔎 低優先審核｜首則產品提問仍在群組",
            ProbeOutcome::UnavailableForReview => "🛡️ 審核｜目前無法存取首則產品提問，原因未確認",
            ProbeOutcome::Unavailable | ProbeOutcome::Indeterminate => "🛡️ 審核｜找不到首則產品提問",
        };
        let chat = identity.chat_plain();
        let user = identity.user_plain();
        let message = probe.message_id;
        let mut text = format!("{header}\n來源群組 {chat}\n成員 {user}\n訊息 {message}");
        if outcome == ProbeOutcome::Present
            && let Some(chat) = probe.chat_id.to_string().strip_prefix("-100")
        {
            text.push_str(&format!("\nhttps://t.me/c/{chat}/{message}"));
        }
        (text, identity.group_username)
    }

    async fn send_probe_card(
        &self,
        probe: &Probe,
        outcome: ProbeOutcome,
        destination: i64,
        name: &str,
    ) -> HandlerResult {
        let (mut text, username) = self.probe_card_text(probe, outcome, name).await;
        text.push_str(&format!("\n\n{KICK_NOTE}"));
        if self
            .db
            .claim_probe_card(probe.id, self.clock.unix_seconds())
            .await?
            .is_none()
        {
            return Ok(());
        }
        let mut buttons = vec![callback_button("Kick", format!("pd:{}:k", probe.id))];
        if outcome == ProbeOutcome::Present {
            buttons.push(callback_button("✅ 正常放行", format!("pd:{}:p", probe.id)));
        }
        let markup = InlineKeyboardMarkup {
            inline_keyboard: vec![buttons],
        };
        let options = SendMessageOptions {
            reply_markup: Some(&markup),
            ..SendMessageOptions::default()
        };
        let present = outcome == ProbeOutcome::Present;
        let entity = texts::group_link_entity(
            &text,
            probe.chat_id,
            username.as_deref(),
            present.then_some(probe.message_id),
        );
        let sent = self
            .bot
            .send_plain_card(destination, &text, options, entity, present)
            .await;
        let anchor = sent
            .as_ref()
            .ok()
            .filter(|message| message.message_id > 0 && message.chat.id == destination)
            .map(|message| (destination, message.message_id));
        let bound = self
            .db
            .finish_probe_card(probe.id, anchor, self.clock.unix_seconds())
            .await;
        if let Some((chat, message)) = anchor
            && !matches!(bound, Ok(true))
        {
            // A newer post or membership event can retire the probe while the card is in flight.
            let _ = self.bot.delete_message(chat, message).await;
        }
        bound?;
        sent?;
        Ok(())
    }

    pub(super) async fn on_probe_button(&self, query: &CallbackQuery, data: &str) -> HandlerResult {
        let (Some((id, action)), Some(card)) = (parse_callback(data), accessible_callback_message(query)) else {
            return self.answer_probe_button(query, STALE, false).await;
        };
        if Some(card.chat.id) != self.settings.admin_chat_id || !private_admin_chat(&card.chat) {
            return self.answer_probe_button(query, STALE, false).await;
        }
        let Some(probe) = self.db.probe(id).await?.filter(|probe| {
            self.settings.probe_delete_enabled_for(probe.chat_id)
                && match action {
                    ProbeAction::Kick => {
                        matches!(
                            probe.outcome,
                            Some(
                                ProbeOutcome::Present | ProbeOutcome::Unavailable | ProbeOutcome::UnavailableForReview
                            )
                        )
                    }
                    ProbeAction::Pass => probe.outcome == Some(ProbeOutcome::Present),
                    ProbeAction::AutoKick => false,
                }
        }) else {
            return self.answer_probe_button(query, STALE, false).await;
        };
        if query.from.id <= 0
            || query.from.is_bot
            || !self.has_current_moderation_rights(probe.chat_id, query.from.id).await
        {
            return self.answer_probe_button(query, texts::ADMIN_ONLY_COMMAND, true).await;
        }
        if self.probe_admin_chat().await != Some(card.chat.id) {
            return self.answer_probe_button(query, STALE, false).await;
        }
        let anchor = Some((card.chat.id, card.message_id));
        let (note, alert) = if action == ProbeAction::Pass {
            let claimed = {
                let _guard = self.verifier.user_lock(probe.chat_id, probe.user_id).await;
                self.db
                    .claim_probe_action(id, action, anchor, self.clock.unix_seconds())
                    .await?
            };
            if claimed.is_none() {
                return self.answer_probe_button(query, STALE, false).await;
            }
            (PASSED, false)
        } else {
            match self.kick_probe(&probe, action, anchor).await? {
                KickResult::Stale => return self.answer_probe_button(query, STALE, false).await,
                KickResult::Accepted => (KICKED, false),
                KickResult::ClockUnverified => {
                    return self.answer_probe_button(query, KICK_CLOCK_UNVERIFIED, true).await;
                }
                KickResult::NotAttempted => (KICK_NOT_ATTEMPTED, true),
                KickResult::Unconfirmed => (KICK_UNCONFIRMED, true),
            }
        };
        let answered = self.answer_probe_button(query, note, alert).await;
        let mut text = card.text.clone().unwrap_or_default();
        let mut username = None;
        // Only upgrade the ID-only header of the already authorized, bound probe.
        let legacy = format!(
            "來源群組 {}\n成員 {}\n訊息 {}",
            probe.chat_id, probe.user_id, probe.message_id
        );
        if text.trim().is_empty()
            && let Some(outcome) = probe.outcome
        {
            (text, username) = self.probe_card_text(&probe, outcome, "").await;
        } else if let Some((header, body)) = text.split_once('\n')
            && let Some(rest) = body.strip_prefix(&legacy)
            && (rest.is_empty() || rest.starts_with('\n'))
        {
            let identity =
                texts::CardIdentity::resolve(&self.db, &self.bot, probe.chat_id, "", probe.user_id, "").await;
            text = format!(
                "{header}\n來源群組 {}\n成員 {}\n訊息 {}{rest}",
                identity.chat_plain(),
                identity.user_plain(),
                probe.message_id
            );
            username = identity.group_username;
        }
        text.push_str(&format!("\n\n{note}"));
        // A kick can revoke the original post even if the API response was lost.
        if action == ProbeAction::Kick
            && probe.outcome == Some(ProbeOutcome::Present)
            && let Some(chat) = probe.chat_id.to_string().strip_prefix("-100")
        {
            let post = format!("\nhttps://t.me/c/{chat}/{}\n", probe.message_id);
            text = text.replacen(&post, "\n", 1);
        }
        let entity = texts::group_link_entity(
            &text,
            probe.chat_id,
            username.as_deref(),
            (action == ProbeAction::Pass && probe.outcome == Some(ProbeOutcome::Present)).then_some(probe.message_id),
        );
        let _ = self
            .bot
            .edit_plain_card(
                card.chat.id,
                card.message_id,
                &text,
                &InlineKeyboardMarkup::default(),
                entity,
            )
            .await;
        answered
    }

    async fn kick_probe(
        &self,
        probe: &Probe,
        action: ProbeAction,
        anchor: Option<(i64, i64)>,
    ) -> Result<KickResult, crate::db::DbError> {
        let (chat, user) = (probe.chat_id, probe.user_id);
        let _guard = self.verifier.user_lock(chat, user).await;
        if user <= 0 || self.verifier.is_joining(chat, user) || self.db.active_session(chat, user).await?.is_some() {
            return Ok(KickResult::Stale);
        }
        let membership_started = Instant::now();
        let (member, server_date) =
            match tokio::time::timeout(KICK_CLOCK_FRESHNESS, self.bot.probe_kick_member(chat, user)).await {
                Ok(Ok(response)) => response,
                Ok(Err(_)) => return Ok(KickResult::Stale),
                Err(_) => return Ok(KickResult::ClockUnverified),
            };
        if !ordinary_probe_member(&member, user) {
            return Ok(KickResult::Stale);
        }
        let Some(claimed_at) = verified_kick_time(server_date, self.clock.now(), membership_started.elapsed()) else {
            return Ok(KickResult::ClockUnverified);
        };
        let Some(until) = claimed_at.checked_add(PROBE_KICK_SECONDS) else {
            return Ok(KickResult::Stale);
        };
        if self
            .db
            .claim_probe_action(probe.id, action, anchor, claimed_at)
            .await?
            .is_none()
        {
            return Ok(KickResult::Stale);
        }
        // Telegram treats a ban with less than 30 seconds remaining as indefinite.
        let send_time = verified_kick_time(server_date, self.clock.now(), membership_started.elapsed());
        if send_time.is_none_or(|now| until.saturating_sub(now) <= 30 + KICK_REQUEST_TIMEOUT.as_secs() as i64) {
            return Ok(KickResult::NotAttempted);
        }
        match tokio::time::timeout(KICK_REQUEST_TIMEOUT, self.bot.ban_chat_member(chat, user, Some(until))).await {
            Ok(Ok(true)) => Ok(KickResult::Accepted),
            Ok(Err(error)) => {
                tracing::warn!(code = error.code, "could not confirm deletion probe kick");
                Ok(KickResult::Unconfirmed)
            }
            _ => Ok(KickResult::Unconfirmed),
        }
    }

    async fn probe_member_name(&self, chat: i64, user: i64) -> Option<String> {
        if self.verifier.is_joining(chat, user) || user <= 0 {
            return None;
        }
        let member = self.bot.get_chat_member(chat, user).await.ok()?;
        ordinary_probe_member(&member, user).then(|| super::targets::full_name(&member.user))
    }

    async fn answer_probe_button(&self, query: &CallbackQuery, note: &str, alert: bool) -> HandlerResult {
        self.bot.answer_callback_query(&query.id, Some(note), alert).await?;
        Ok(())
    }
}

pub(super) fn ordinary_probe_member(member: &ChatMember, user: i64) -> bool {
    member.user.id == user
        && member.user.raw["is_bot"].as_bool() == Some(false)
        && (member.status == "member" || (member.status == "restricted" && member.is_member))
}

pub(super) fn verified_kick_time(
    server_date: Option<SystemTime>,
    local_now: SystemTime,
    elapsed: Duration,
) -> Option<i64> {
    let skew = local_now
        .duration_since(server_date?)
        .unwrap_or_else(|error| error.duration());
    if elapsed > KICK_CLOCK_FRESHNESS || skew > KICK_CLOCK_FRESHNESS {
        return None;
    }
    local_now.duration_since(UNIX_EPOCH).ok()?.as_secs().try_into().ok()
}

pub(super) fn private_admin_chat(chat: &Chat) -> bool {
    chat.kind == "private"
        || (matches!(chat.kind.as_str(), "group" | "supergroup")
            && chat.username.is_none()
            && chat.raw["active_usernames"].as_array().is_none_or(Vec::is_empty))
}

fn parse_callback(data: &str) -> Option<(i64, ProbeAction)> {
    let (id, action) = data.strip_prefix("pd:")?.split_once(':')?;
    let id = id.parse::<i64>().ok().filter(|&id| id > 0)?;
    let action = match action {
        "k" => ProbeAction::Kick,
        "p" => ProbeAction::Pass,
        _ => return None,
    };
    Some((id, action))
}

fn bad_request(error: &TgError) -> bool {
    error.code == 400 && error.migrate_to_chat_id.is_none()
}

fn description(error: &TgError) -> String {
    let description = error.description.trim().to_ascii_lowercase();
    description
        .strip_prefix("bad request: ")
        .unwrap_or(&description)
        .to_owned()
}

fn corroborate(reaction: SourceCheck, copy: SourceCheck) -> ProbeOutcome {
    match (reaction, copy) {
        // Telegram used this generic error for a removed message in both APIs.
        // A matching pair still leaves the reason for inaccessibility unconfirmed.
        (SourceCheck::MessageIdInvalid, SourceCheck::MessageIdInvalid) => ProbeOutcome::UnavailableForReview,
        (SourceCheck::Unsupported, _) => copy.outcome(),
        _ if reaction == copy => copy.outcome(),
        _ => ProbeOutcome::Indeterminate,
    }
}

#[cfg(test)]
#[path = "probe_tests.rs"]
mod tests;
