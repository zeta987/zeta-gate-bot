use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use crate::clock::Clock;
use crate::config::Settings;
use crate::db::{Db, DbError};
use crate::gate::verifier::{Verifier, VerifierError, resolve_private_locale};
use crate::learner_features::{self, Event, ProfileQueue};
use crate::locale::Locale;
use crate::model::Authored;
use crate::moderation::Moderation;
use crate::tg::extract::{self, utf16_slice};
use crate::tg::types::{Chat, InlineKeyboardMarkup, Message, ReplyParameters, SendMessageOptions};
use crate::tg::update::{Update, UpdateKind};
use crate::tg::{Bot, TgError};

use super::commands::CommandThrottle;
use super::join::JoinOrigins;
use super::profile_attribution_test::TestAttribution;
use super::{targets, texts};

#[derive(Debug, thiserror::Error)]
pub(super) enum HandlerError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Telegram(#[from] TgError),
    #[error(transparent)]
    Verifier(#[from] VerifierError),
    #[error("could not generate a kick prompt id")]
    Random,
}

pub(super) type HandlerResult = Result<(), HandlerError>;

#[derive(Clone)]
pub struct Dispatcher {
    pub(super) verifier: Arc<Verifier>,
    pub(super) bot: Bot,
    pub(super) db: Db,
    pub(super) settings: Arc<Settings>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) moderation: Arc<Moderation>,
    seen: Arc<Mutex<HashMap<(i64, i64), Instant>>>,
    pub(super) join_origins: Arc<Mutex<JoinOrigins>>,
    pub(super) throttle: Arc<Mutex<CommandThrottle>>,
    pub(super) teaching_removals: Arc<Mutex<CommandThrottle>>,
    pub(super) learner_throttle: Arc<Mutex<CommandThrottle>>,
    pub(super) learner: Option<tokio::sync::mpsc::Sender<crate::learner::Trigger>>,
    pub(super) learner_edits: Arc<tokio::sync::Mutex<()>>,
    pub(super) kick_tasks: Arc<Mutex<tokio::task::JoinSet<()>>>,
    pub(super) kick_pickers: Arc<Mutex<Vec<super::kick_picker::Picker>>>,
    pub(super) sweep_slot: Arc<tokio::sync::Semaphore>,
    pub(super) sweep_edits: Arc<tokio::sync::Mutex<()>>,
    pub(super) sweep_choices: Arc<Mutex<HashMap<i64, super::sweep::SweepChoices>>>,
    pub(super) profile_attribution_test: Arc<Mutex<Option<TestAttribution>>>,
}

impl Dispatcher {
    pub fn new(verifier: Arc<Verifier>, bot: Bot, db: Db, settings: Arc<Settings>, clock: Arc<dyn Clock>) -> Self {
        let moderation = Arc::new(
            Moderation::new(db.clone(), Arc::clone(&settings))
                .with_bot_id(bot.id)
                .with_profile_lookup(bot.clone()),
        );
        Self {
            verifier,
            bot,
            db,
            settings,
            clock,
            moderation,
            seen: Arc::default(),
            join_origins: Arc::default(),
            throttle: Arc::default(),
            teaching_removals: Arc::default(),
            learner_throttle: Arc::default(),
            learner: None,
            learner_edits: Arc::default(),
            kick_tasks: Arc::default(),
            kick_pickers: Arc::default(),
            sweep_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            sweep_edits: Arc::default(),
            sweep_choices: Arc::default(),
            profile_attribution_test: Arc::default(),
        }
    }

    /// Give post-join moderation the optional decision judge.
    pub fn with_judge(mut self, judge: Arc<dyn crate::judge::Judge>) -> Self {
        self.moderation = Arc::new(Moderation::clone(&self.moderation).with_judge(judge));
        self
    }

    pub(crate) fn with_learner(mut self, learner: tokio::sync::mpsc::Sender<crate::learner::Trigger>) -> Self {
        self.learner = Some(learner);
        self
    }

    pub(crate) fn with_profile_queue(mut self, queue: Arc<ProfileQueue>) -> Self {
        Arc::make_mut(&mut self.moderation).profile_queue = Some(queue);
        self
    }

    pub(super) async fn capture_feature(&self, chat: i64, user: i64, at: i64, event: Event) {
        learner_features::capture(
            &self.settings,
            &self.db,
            self.moderation.profile_queue.as_deref(),
            chat,
            user,
            at,
            event,
        )
        .await;
    }

    #[cfg(feature = "lab")]
    pub fn launch_learner_for_lab(self, base_url: &str) -> (Self, Option<tokio::task::JoinHandle<()>>) {
        match crate::learner::launch(
            self.settings.clone(),
            self.db.clone(),
            self.clock.clone(),
            self.bot.clone(),
            base_url,
            None,
            self.verifier.join_language_counter(),
        ) {
            Some((sender, task)) => (self.with_learner(sender), Some(task)),
            None => (self, None),
        }
    }

    #[cfg(feature = "lab")]
    pub fn launch_profile_worker_for_lab(self) -> (Self, Option<tokio::task::JoinHandle<()>>) {
        match learner_features::launch(
            self.settings.clone(),
            self.db.clone(),
            self.bot.clone(),
            self.verifier.clone(),
            self.clock.clone(),
        ) {
            Some((queue, task)) => (self.with_profile_queue(queue), Some(task)),
            None => (self, None),
        }
    }

    pub async fn dispatch(&self, update: Update) {
        let result = match update.kind {
            UpdateKind::Message(message) => self.on_message(&message, false).await,
            UpdateKind::EditedMessage(message) => self.on_message(&message, true).await,
            UpdateKind::CallbackQuery(query) => match query.data.as_deref().unwrap_or_default() {
                data if data.starts_with("g:") => self.on_prompt_button(&query, data).await,
                data if data.starts_with("k:") => self.on_kick_button(&query, data).await,
                data if data.starts_with("kp:") => self.on_pick_button(&query, data).await,
                data if data.starts_with("ub:") => self.on_unban_button(&query, data).await,
                data if data.starts_with("ju:") || data.starts_with("jp:") => {
                    self.on_rule_member_action(&query, data, &data[..3]).await
                }
                data if data.starts_with("jb:") => self.on_join_rule_bulk_unban(&query, data).await,
                data if data.starts_with("jx:b:") || data.starts_with("jx:r:") => {
                    self.on_rule_member_action(&query, data, &data[..5]).await
                }
                data if data.starts_with("jr:") => self.on_join_rule_button(&query, data).await,
                data if data.starts_with("mc:") => self.on_moderation_button(&query, data).await,
                data if data.starts_with("pd:") => self.on_probe_button(&query, data).await,
                data if data.starts_with("pt:") => self.on_profile_attribution_test_button(&query, data).await,
                data if data.starts_with("sw:") => self.on_sweep_button(&query, data).await,
                data if data.starts_with("lv:") => {
                    self.on_learner_review(&query, data).await;
                    Ok(())
                }
                data if data.starts_with("ls:") || data.starts_with("la:") || data.starts_with("lw:") => {
                    self.on_learner_button(&query, data).await;
                    Ok(())
                }
                _ => Ok(()),
            },
            UpdateKind::ChatMember(event) => {
                self.on_chat_member(*event, super::join::JoinSignal::ChatMember(update.update_id))
                    .await
            }
            UpdateKind::MyChatMember(event) => self.on_my_chat_member(&event).await,
            UpdateKind::ChatJoinRequest(event) => self.on_join_request(&event).await,
            UpdateKind::Other => Ok(()),
        };
        if let Err(error) = result {
            tracing::warn!(update_id = ?update.update_id, %error, "Telegram update handler failed");
        }
    }

    async fn on_message(&self, message: &Message, edited: bool) -> HandlerResult {
        if edited && self.moderation.judge.is_some() {
            self.moderation
                .kick_history
                .invalidate_edit(&self.settings, message, self.clock.unix_seconds());
        }
        if message.chat.id == 0 || message.message_id == 0 {
            return Ok(());
        }
        if message.chat.kind == "private" && !message.raw["users_shared"].is_null() {
            return if edited {
                Ok(())
            } else {
                self.share_kick_user(message).await
            };
        }
        let raw_command = targets::command(message, &self.bot.username);
        // Only expand known menu entries. Keep the original argument slice for
        // moderation offsets and never treat an incomplete emoji command as Add.
        let expanded;
        let command = if let Some((name, args)) = raw_command
            && (targets::TEACHING_ALIASES.contains(&name) || matches!(name, "raid_status" | "raid_on" | "raid_off"))
            && let Some((base, verb)) = name.split_once('_')
        {
            expanded = if verb == "emoji" && args.is_empty() {
                "help".to_owned()
            } else {
                format!("{verb} {args}")
            };
            Some((base, expanded.as_str()))
        } else {
            raw_command
        };
        if self.settings.admin_chat_id == Some(message.chat.id)
            && let Some((name @ ("black" | "blacklist" | "teach" | "teachall" | "teachstatus"), args)) = command
        {
            // Never let a rejected or edited teaching command enter the ordinary judge.
            if edited {
                return Ok(());
            }
            return self.cmd_teaching(message, name, args).await;
        }
        if !edited
            && self.settings.admin_chat_id == Some(message.chat.id)
            && let Some(("raid", args)) = command
        {
            return self.cmd_raid(message, args).await;
        }
        if !edited
            && self.settings.admin_chat_id == Some(message.chat.id)
            && let Some((name @ ("sweep" | "sweepstatus"), args)) = command
        {
            return if name == "sweep" {
                self.cmd_sweep(message, args).await
            } else {
                self.cmd_sweep_status(message, args).await
            };
        }
        let group = is_group(&message.chat);
        let command = if edited { None } else { command };
        let admin_help = matches!(command, Some(("help", _)))
            && self.settings.admin_chat_id == Some(message.chat.id)
            && super::probe::private_admin_chat(&message.chat)
            && (group && message.chat.id < 0
                || message.chat.kind == "private"
                    && message.chat.id > 0
                    && message
                        .from
                        .as_ref()
                        .is_some_and(|user| user.id == message.chat.id && !user.is_bot));
        // A dedicated review group need not be a managed source group. Managed
        // groups still pass through the normal gate and moderation below.
        if admin_help && group && !self.settings.chat_allowed(message.chat.id) {
            return self.cmd_admin_help(message).await;
        }
        if group
            && self.settings.admin_chat_id == Some(message.chat.id)
            && !self.settings.chat_allowed(message.chat.id)
            && let Some(("kick", args)) = command
        {
            return self.cmd_central_kick(message, args).await;
        }
        // Only the explicit owner command can originate outside the managed groups.
        // Managed groups still go through the gate and normal moderation below.
        if (message.chat.kind == "private" || (group && !self.settings.chat_allowed(message.chat.id)))
            && let Some(("unban", args)) = command
        {
            return self.cmd_unban(message, args).await;
        }
        if group {
            if !edited && !message.new_chat_members.is_empty() {
                self.on_service_joins(message).await?;
            }
            let probing = self.settings.probe_delete_enabled_for(message.chat.id);
            let sweeps = self.settings.admin_chat_id.is_some()
                && self.settings.chat_allowed(message.chat.id)
                && self.settings.moderation_mode_for(message.chat.id) != crate::config::ModerationMode::Off;
            if probing || sweeps {
                for user in message.new_chat_members.iter().chain(message.left_chat_member.iter()) {
                    let _guard = self.verifier.user_lock(message.chat.id, user.id).await;
                    if probing {
                        self.db.retire_member_probes(message.chat.id, user.id).await?;
                    }
                    if sweeps && user.id > 0 {
                        self.db
                            .observe_sweep_member_transition(message.chat.id, user.id)
                            .await?;
                    }
                }
            }
            // Order the first durable observation of a later post/edit against a pending kick.
            let _guard = if probing
                && message.sender_chat.is_none()
                && let Some(user) = message.from.as_ref().filter(|user| !user.is_bot)
            {
                let guard = self.verifier.user_lock(message.chat.id, user.id).await;
                if edited {
                    self.db.retire_member_probes(message.chat.id, user.id).await?;
                }
                Some(guard)
            } else {
                None
            };
            if !self.group_message(message).await? {
                return Ok(());
            }
        }
        let moderation_command = command.zip(raw_command).map(|((name, _), (_, args))| (name, args));
        if message.chat.kind == "supergroup"
            && let Some(authored) = moderation_authored(
                message,
                moderation_command,
                self.settings.llm_media_enabled_for(message.chat.id),
            )
        {
            match self.observe_moderation(message, &authored, edited).await {
                Ok(Some(id)) => self.sync_learner_review(id, Some(message)).await,
                Ok(None) => {}
                Err(error) => tracing::warn!(chat_id = message.chat.id, message_id = message.message_id, %error,
                    "could not process moderation observation"),
            }
        }
        // Edits are indexed and can be removed while verification is pending.
        // Only freshly delivered messages execute commands.
        if edited {
            return Ok(());
        }
        match (group, message.chat.kind.as_str(), command) {
            (_, _, Some((name @ ("digest" | "learned"), args)))
                if self.learner.is_some() && self.settings.admin_chat_id == Some(message.chat.id) =>
            {
                self.cmd_learner(message, name, args).await;
                Ok(())
            }
            (true, _, Some(("kick", args))) if self.settings.admin_chat_id == Some(message.chat.id) => {
                self.cmd_central_kick(message, args).await
            }
            (true, _, Some(("kick", args))) => self.cmd_kick(message, args).await,
            (true, _, Some(("unban", args))) => self.cmd_unban(message, args).await,
            (true, "supergroup", Some(("raid", args))) => self.cmd_raid(message, args).await,
            (_, _, Some(("help", _))) if admin_help => self.cmd_admin_help(message).await,
            (true, _, Some(("help", _))) => {
                if self.command_allowed(message) {
                    let locale = self.settings.group_language_for(message.chat.id);
                    self.send_help(message, texts::group(locale).help_group).await?;
                }
                Ok(())
            }
            (false, "private", Some(("start", args))) => {
                if let Some(token) = args.strip_prefix("pick_") {
                    self.start_kick_picker(message, token).await
                } else if let Some(id) = args.strip_prefix("material_") {
                    self.start_teaching_material(message, id).await
                } else {
                    self.on_private_start(message, args).await
                }
            }
            (false, "private", Some(("help", _))) => {
                let locale = self.private_fallback_locale(message);
                self.send_help(message, texts::group(locale).help_private).await
            }
            (false, "private", None)
                if message
                    .text
                    .as_deref()
                    .filter(|text| !text.is_empty())
                    .or(message.caption.as_deref())
                    .is_none_or(|text| !text.trim_start().starts_with('/')) =>
            {
                self.on_join_rule_appeal(message).await?;
                Ok(())
            }
            _ => {
                if group && (!message.new_chat_members.is_empty() || message.left_chat_member.is_some()) {
                    self.on_service_message(message).await;
                }
                Ok(())
            }
        }
    }

    async fn cmd_admin_help(&self, message: &Message) -> HandlerResult {
        if message.edit_date.is_some() || !self.command_allowed(message) {
            return Ok(());
        }
        let group = is_group(&message.chat);
        let scope = crate::teaching::Scope::configured(&self.settings);
        let auto_teaching = self.moderation.judge.is_some()
            && scope.as_ref().is_some_and(|scope| {
                scope
                    .chats
                    .iter()
                    .any(|&chat| crate::kick_history::enabled(&self.settings, chat))
            });
        let learner = self.learner.is_some() && self.settings.chat_allowed(message.chat.id);
        let text = texts::admin_help(group, scope.is_some(), learner, auto_teaching);
        self.send_help(message, &text).await
    }

    async fn group_message(&self, message: &Message) -> Result<bool, DbError> {
        let chat_id = message.chat.id;
        if !self.settings.chat_allowed(chat_id) {
            return Ok(false);
        }
        let service = message.left_chat_member.is_some() || !message.new_chat_members.is_empty();
        if let Some(channel) = &message.sender_chat {
            if channel.id != chat_id && channel.id != 0 {
                self.db
                    .index_message(chat_id, message.message_id, channel.id, message.date, service)
                    .await?;
            }
            return Ok(true);
        }
        let Some(user) = message.from.as_ref().filter(|user| !user.is_bot && user.id > 0) else {
            return Ok(true);
        };
        let now = Instant::now();
        let record_seen = {
            let mut cache = self.seen.lock().expect("group seen cache poisoned");
            let key = (chat_id, user.id);
            if cache.get(&key).is_some_and(|expiry| *expiry >= now) {
                false
            } else {
                cache.insert(key, now + Duration::from_secs(600));
                if cache.len() > 50_000 {
                    cache.clear();
                }
                true
            }
        };
        if record_seen {
            let observed_at = self.clock.unix_seconds();
            self.db
                .record_seen(
                    chat_id,
                    user.id,
                    user.username.as_deref(),
                    &targets::full_name(user),
                    observed_at,
                )
                .await?;
            self.record_first_seen(&message.chat, user.id, observed_at).await;
        }
        self.db
            .index_message(chat_id, message.message_id, user.id, message.date, service)
            .await?;
        if self.verifier.is_joining(chat_id, user.id) || self.db.active_session(chat_id, user.id).await?.is_some() {
            if let Err(error) = self.bot.delete_message(chat_id, message.message_id).await {
                tracing::warn!(
                    chat_id,
                    user_id = user.id,
                    code = error.code,
                    "cannot delete pending member message"
                );
            }
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) async fn record_first_seen(&self, chat: &Chat, user_id: i64, observed_at: i64) {
        if chat.kind == "supergroup"
            && let Err(error) = self.db.observe_member(chat.id, user_id, observed_at).await
        {
            tracing::warn!(chat_id = chat.id, user_id, %error, "could not record initial member observation");
        }
    }

    pub(super) fn private_fallback_locale(&self, message: &Message) -> Locale {
        resolve_private_locale(
            message.from.as_ref().and_then(|user| user.language_code.as_deref()),
            self.settings.group_language,
        )
    }

    pub(super) fn command_allowed(&self, message: &Message) -> bool {
        self.throttle.lock().expect("command throttle poisoned").allow(message)
    }

    pub(super) async fn send_to_message(
        &self,
        message: &Message,
        text: &str,
        markup: Option<&InlineKeyboardMarkup>,
        reply: bool,
    ) -> Result<Message, TgError> {
        self.bot
            .send_message(message.chat.id, text, message_options(message, markup, reply))
            .await
    }

    pub(super) async fn send_help(&self, message: &Message, text: &str) -> HandlerResult {
        let group = is_group(&message.chat);
        let options = message_options(message, None, group);
        let result = match self.bot.send_rich_message(message.chat.id, text, options.clone()).await {
            Err(error) if crate::tg::rich_format_rejected(&error) => {
                self.bot
                    .send_plain_message(message.chat.id, &texts::plain_help(text), options)
                    .await
            }
            result => result,
        };
        if group {
            self.expire_reply(message, result, 60);
        } else {
            result?;
        }
        Ok(())
    }

    pub(super) async fn reply_temp(&self, message: &Message, text: &str, ttl: u64) {
        let result = self.send_to_message(message, text, None, true).await;
        self.expire_reply(message, result, ttl);
    }

    fn expire_reply(&self, message: &Message, result: Result<Message, TgError>, ttl: u64) {
        match result {
            Ok(sent) => self
                .verifier
                .delete_later(message.chat.id, vec![message.message_id, sent.message_id], ttl),
            Err(error) => tracing::warn!(chat_id = message.chat.id, code = error.code, "Telegram reply failed"),
        }
    }
}

fn message_options<'a>(
    message: &Message,
    markup: Option<&'a InlineKeyboardMarkup>,
    reply: bool,
) -> SendMessageOptions<'a> {
    SendMessageOptions {
        reply_markup: markup,
        reply_parameters: reply.then_some(ReplyParameters {
            message_id: message.message_id,
            allow_sending_without_reply: None,
        }),
        message_thread_id: if message.raw["is_topic_message"] == true {
            message.raw["message_thread_id"].as_i64()
        } else {
            None
        },
    }
}

pub(super) fn is_group(chat: &Chat) -> bool {
    matches!(chat.kind.as_str(), "group" | "supergroup")
}

fn moderation_authored(message: &Message, command: Option<(&str, &str)>, check_media: bool) -> Option<Authored> {
    let mut authored = extract::authored(&message.raw);
    let Some((name @ ("kick" | "unban" | "help" | "start" | "raid"), args)) = command else {
        return Some(authored);
    };
    let Some(prefix) = authored.text.strip_suffix(args) else {
        return Some(authored);
    };
    let remaining = if matches!(name, "kick" | "unban") {
        let offset = prefix.encode_utf16().count();
        args[target_bytes(&authored, args, offset)..].trim_start()
    } else {
        args
    };
    if remaining.is_empty() && !(check_media && crate::tg::media::MediaRef::from_message(&message.raw).is_some()) {
        return None;
    }
    let removed_bytes = authored.text.len() - remaining.len();
    let removed_units = authored.text[..removed_bytes].encode_utf16().count();
    authored.text.drain(..removed_bytes);
    authored.entities.retain_mut(|entity| {
        entity.length = entity
            .length
            .saturating_sub(removed_units.saturating_sub(entity.offset));
        entity.offset = entity.offset.saturating_sub(removed_units);
        entity.length != 0
    });
    Some(authored)
}

fn target_bytes(authored: &Authored, args: &str, offset: usize) -> usize {
    if let Some(target) = authored
        .entities
        .iter()
        .filter(|entity| entity.offset == offset && entity.length > 0)
        .find_map(|entity| {
            let label = utf16_slice(args, 0, entity.length)?;
            match entity.kind.as_str() {
                "mention" if is_username(label) => Some(label),
                "text_mention" if entity.user_id.is_some_and(|id| id > 0) => Some(label),
                _ => None,
            }
        })
    {
        return target.len();
    }
    let token = args.split_whitespace().next().unwrap_or_default();
    if targets::numeric_id(token).is_some_and(|id| id != 0) || is_username(token) {
        return token.len();
    }
    0
}

fn is_username(token: &str) -> bool {
    token.strip_prefix('@').is_some_and(|handle| {
        (4..=32).contains(&handle.len())
            && handle.starts_with(|ch: char| ch.is_ascii_alphabetic())
            && handle.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}
