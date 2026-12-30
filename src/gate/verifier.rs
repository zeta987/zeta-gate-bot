//! Join verification lifecycle and Telegram side effects.

mod delayed_delete;
mod join_rules;
mod profile;
mod raid;

pub(crate) use self::join_rules::JoinObservation;
pub(crate) use self::profile::ProfileChecks;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::http::StatusCode;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use self::join_rules::{JoinRuleGate, JoinRuleOutcome};
use self::raid::RaidChat;
use super::account::account_flag_with_profile;
use super::capd::{CapClient, CapError};
use super::health::CapHealth;
use super::permissions::{
    ALL_PERMISSIONS, NO_PERMISSIONS, PermissionPayload, TELEGRAM_MIN_UNTIL_SECS, apply_permission, choose_restore,
    is_our_mute, is_verification_mute, permission_changed, plan_permissions, restriction_after, restriction_snapshot,
    retry_delay, user_name,
};
use super::policy::{CapPolicy, Outcome, decide, fail_ban_seconds, unstarted_strike};
use super::tgauth::validate_init_data;
use crate::bot::texts;
use crate::clock::Clock;
use crate::config::{AttestMode, Settings};
use crate::db::join_rules::NativeHoldoutRelease;
use crate::db::{
    Db, DbError, NewSession, PermissionAction, PermissionActionResult, ReviewClaim, ReviewRequest, Session, Transition,
};
use crate::learner_features::{self, Event, ProfileQueue};
use crate::locale::Locale;
use crate::model::ClientEnv;
use crate::tg::types::{
    ButtonAction, Chat, ChatAdministrator, ChatJoinRequest, ChatMember, ChatMemberUpdated, InlineKeyboardButton,
    InlineKeyboardMarkup, JoinRequestResult, SendMessageOptions, User,
};
use crate::tg::{Bot, TgError};

const NOTICE_TTL: u64 = 20;
const ADMIN_CACHE_TTL: Duration = Duration::from_secs(60);
const FAILURE_WINDOW: i64 = 86_400;
const PROMPT_DELIVERY_WINDOW: i64 = 5;
const PRUNE_INTERVAL: Duration = Duration::from_secs(600);

type MemberKey = (i64, i64);

#[derive(Deserialize)]
struct ModerationRestore {
    muted_until: i64,
    restore: Option<String>,
    after_unban: bool,
}

pub fn digest(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn random_token<const N: usize>() -> Result<String, VerifierError> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| VerifierError::Random)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[derive(Debug, thiserror::Error)]
#[error("{code}")]
pub struct WebError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, thiserror::Error)]
pub enum VerifierError {
    #[error(transparent)]
    Web(#[from] WebError),
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Cap(#[from] CapError),
    #[error("could not generate verification token")]
    Random,
}

pub(crate) enum DirectJoin {
    Gate(String),
    Raid,
    ProfileHandled,
    RuleBanned,
    RuleBanUnknown,
    RestrictionFailed,
}

fn web_error(status: StatusCode, code: &'static str, message: impl Into<String>) -> VerifierError {
    WebError {
        status,
        code,
        message: message.into(),
    }
    .into()
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum AdminCheck {
    IsAdmin,
    CanModerate,
    ContactIsAdmin,
}

fn anonymous_admins_can_restrict(administrators: &[ChatAdministrator]) -> bool {
    let mut found_anonymous_admin = false;
    for admin in administrators {
        match admin {
            ChatAdministrator::Creator { is_anonymous: true }
            | ChatAdministrator::Administrator {
                is_anonymous: true,
                can_restrict_members: true,
            } => {
                found_anonymous_admin = true;
            }
            ChatAdministrator::Administrator {
                is_anonymous: true,
                can_restrict_members: false,
            } => return false,
            _ => {}
        }
    }
    found_anonymous_admin
}

struct Joining<'a> {
    members: &'a Mutex<HashSet<MemberKey>>,
    key: MemberKey,
}

impl Drop for Joining<'_> {
    fn drop(&mut self) {
        self.members
            .lock()
            .expect("joining members lock poisoned")
            .remove(&self.key);
    }
}

/// In-memory counter of gated direct joins with a non-empty `language_code` vs total gated joins.
#[derive(Default)]
pub struct JoinLanguageCounter {
    with_language: AtomicU64,
    total: AtomicU64,
}

impl JoinLanguageCounter {
    pub fn record(&self, has_language: bool) {
        self.total.fetch_add(1, Ordering::Release);
        if has_language {
            self.with_language.fetch_add(1, Ordering::Release);
        }
    }

    pub fn snapshot(&self) -> (u64, u64) {
        let with = self.with_language.load(Ordering::Acquire);
        let total = self.total.load(Ordering::Acquire);
        (with, total)
    }
}

pub(crate) fn normalize_language_code(code: Option<&str>) -> Option<&str> {
    code.map(str::trim).filter(|code| !code.is_empty())
}

pub(crate) fn resolve_private_locale(language_code: Option<&str>, fallback_group: Locale) -> Locale {
    match normalize_language_code(language_code) {
        Some(code) => Locale::from_telegram(code, fallback_group),
        None => fallback_group,
    }
}

pub struct Verifier {
    bot: Bot,
    db: Db,
    cap: Arc<CapClient>,
    cap_health: Mutex<CapHealth>,
    cap_probe_lock: AsyncMutex<()>,
    settings: Arc<Settings>,
    clock: Arc<dyn Clock>,
    join_language: Arc<JoinLanguageCounter>,
    profile_queue: OnceLock<Arc<ProfileQueue>>,
    avatar_reviews: Mutex<HashMap<MemberKey, profile::AvatarReview>>,
    admin_cache: Mutex<HashMap<(MemberKey, AdminCheck), (Instant, bool)>>,
    chat_administrators: Mutex<HashMap<i64, (Instant, Vec<ChatAdministrator>)>>,
    locks: Mutex<HashMap<MemberKey, Arc<AsyncMutex<()>>>>,
    join_rule_ban_locks: Mutex<HashMap<i64, Arc<AsyncMutex<()>>>>,
    joining: Mutex<HashSet<MemberKey>>,
    raids: Mutex<HashMap<i64, Arc<RaidChat>>>,
    delayed_deletes: Mutex<HashMap<i64, delayed_delete::ChatSlot>>,
    background: Mutex<Vec<JoinHandle<()>>>,
}

impl Verifier {
    pub fn new(bot: Bot, db: Db, cap: Arc<CapClient>, settings: Arc<Settings>, clock: Arc<dyn Clock>) -> Self {
        Self {
            bot,
            db,
            cap,
            cap_health: Mutex::default(),
            cap_probe_lock: AsyncMutex::default(),
            settings,
            clock,
            join_language: Arc::default(),
            profile_queue: OnceLock::new(),
            avatar_reviews: Mutex::default(),
            admin_cache: Mutex::default(),
            chat_administrators: Mutex::default(),
            locks: Mutex::default(),
            join_rule_ban_locks: Mutex::default(),
            joining: Mutex::default(),
            raids: Mutex::default(),
            delayed_deletes: Mutex::default(),
            background: Mutex::default(),
        }
    }

    pub async fn bootstrap_cap(&self) -> Result<(), CapError> {
        let _guard = self.cap_probe_lock.lock().await;
        self.cap.bootstrap().await?;
        self.cap_health
            .lock()
            .expect("cap health lock poisoned")
            .bootstrapped(self.clock.unix_seconds());
        Ok(())
    }

    pub async fn probe_cap_health(&self) {
        let Ok(_guard) = self.cap_probe_lock.try_lock() else {
            return;
        };
        let generation = self
            .cap_health
            .lock()
            .expect("cap health lock poisoned")
            .start_probe(self.clock.unix_seconds());
        if let Some(generation) = generation {
            let healthy = self.cap.health_ok().await;
            self.cap_health.lock().expect("cap health lock poisoned").finish_probe(
                self.clock.unix_seconds(),
                healthy,
                generation,
            );
        }
    }

    pub(crate) fn record_cap_outage(&self) {
        self.cap_health
            .lock()
            .expect("cap health lock poisoned")
            .outage(self.clock.unix_seconds());
    }

    pub fn join_language_counts(&self) -> (u64, u64) {
        self.join_language.snapshot()
    }

    pub(crate) fn join_language_counter(&self) -> Arc<JoinLanguageCounter> {
        Arc::clone(&self.join_language)
    }

    pub(crate) fn profile_lookup_queue(&self) -> Arc<ProfileQueue> {
        Arc::clone(self.profile_queue.get_or_init(Arc::default))
    }

    pub fn app_url(&self, sid: &str) -> String {
        format!("{}/v?sid={sid}", self.settings.public_origin())
    }

    pub fn deep_link(&self, sid: &str) -> String {
        format!("https://t.me/{}?start=v_{sid}", self.bot.username)
    }

    pub async fn can_moderate(&self, chat_id: i64, user_id: i64) -> bool {
        self.check_admin(chat_id, user_id, AdminCheck::CanModerate)
            .await
            .unwrap_or(false)
    }

    pub async fn is_admin(&self, chat_id: i64, user_id: i64) -> bool {
        self.check_admin(chat_id, user_id, AdminCheck::IsAdmin)
            .await
            .unwrap_or(false)
    }

    pub(crate) async fn admin_status(&self, chat_id: i64, user_id: i64) -> Option<bool> {
        self.check_admin(chat_id, user_id, AdminCheck::ContactIsAdmin).await
    }

    async fn check_admin(&self, chat_id: i64, user_id: i64, check: AdminCheck) -> Option<bool> {
        let key = ((chat_id, user_id), check);
        if let Some(&(expires, result)) = self.admin_cache.lock().expect("admin cache lock poisoned").get(&key)
            && expires > Instant::now()
        {
            return Some(result);
        }
        let result = match self.bot.get_chat_member(chat_id, user_id).await {
            Ok(member) => {
                member.status == "creator"
                    || (member.status == "administrator"
                        && (check != AdminCheck::CanModerate || member.can_restrict_members))
            }
            Err(_) if check == AdminCheck::ContactIsAdmin => return None,
            Err(_) => false,
        };
        self.admin_cache
            .lock()
            .expect("admin cache lock poisoned")
            .insert(key, (Instant::now() + ADMIN_CACHE_TTL, result));
        Some(result)
    }

    pub(crate) async fn can_moderate_anonymously(&self, chat_id: i64) -> bool {
        let started_at = Instant::now();
        if let Some((expires, admins)) = self
            .chat_administrators
            .lock()
            .expect("administrator cache poisoned")
            .get(&chat_id)
            && *expires > Instant::now()
        {
            return anonymous_admins_can_restrict(admins);
        }
        let admins = match self.bot.get_chat_administrators(chat_id).await {
            Ok(admins) => admins,
            Err(error) => {
                tracing::warn!(
                    chat_id,
                    code = error.code,
                    "could not verify anonymous administrator rights"
                );
                return false;
            }
        };
        let expires = started_at + ADMIN_CACHE_TTL;
        let mut cache = self.chat_administrators.lock().expect("administrator cache poisoned");
        let now = Instant::now();
        cache.retain(|_, (expires, _)| *expires > now);
        if let Some((cached_expiry, cached_admins)) = cache.get(&chat_id)
            && *cached_expiry > expires
        {
            return anonymous_admins_can_restrict(cached_admins);
        }
        if expires <= now {
            return false;
        }
        let allowed = anonymous_admins_can_restrict(&admins);
        cache.insert(chat_id, (expires, admins));
        allowed
    }

    /// Serialize chat membership updates for one member. Retain queued locks while pruning idle keys.
    pub async fn user_lock(&self, chat_id: i64, user_id: i64) -> OwnedMutexGuard<()> {
        self.user_mutex(chat_id, user_id).lock_owned().await
    }

    pub(crate) fn try_user_lock(&self, chat_id: i64, user_id: i64) -> Option<OwnedMutexGuard<()>> {
        self.user_mutex(chat_id, user_id).try_lock_owned().ok()
    }

    pub(crate) async fn join_rule_ban_lock(&self, rule_id: i64) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.join_rule_ban_locks.lock().expect("join rule ban locks poisoned");
            Arc::clone(locks.entry(rule_id).or_default())
        };
        lock.lock_owned().await
    }

    fn user_mutex(&self, chat_id: i64, user_id: i64) -> Arc<AsyncMutex<()>> {
        let mut locks = self.locks.lock().expect("user lock map poisoned");
        let key = (chat_id, user_id);
        if locks.len() > 10_000 && !locks.contains_key(&key) {
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        Arc::clone(locks.entry(key).or_default())
    }

    pub fn is_joining(&self, chat_id: i64, user_id: i64) -> bool {
        self.joining
            .lock()
            .expect("joining members lock poisoned")
            .contains(&(chat_id, user_id))
    }

    pub async fn cancel_background(&self) {
        let tasks = std::mem::take(&mut *self.background.lock().expect("background tasks lock poisoned"));
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
    }

    async fn notice(&self, chat_id: i64, text: &str, ttl_secs: u64) {
        if let Some(message) = safe(
            self.bot.send_message(chat_id, text, SendMessageOptions::default()),
            "notice",
        )
        .await
        {
            self.delete_later(chat_id, vec![message.message_id], ttl_secs);
        }
    }

    fn prompt_markup(
        &self,
        group_locale: Locale,
        member_locale: Locale,
        sid: &str,
        with_verify: bool,
    ) -> InlineKeyboardMarkup {
        let mut rows = Vec::new();
        if with_verify {
            rows.push(vec![button(
                &texts::btn_verify_for(group_locale, member_locale),
                ButtonAction::Url(self.deep_link(sid)),
            )]);
        }
        rows.push(vec![
            button(texts::BTN_ADMIN_PASS, ButtonAction::CallbackData(format!("g:p:{sid}"))),
            button(texts::BTN_ADMIN_KICK, ButtonAction::CallbackData(format!("g:k:{sid}"))),
        ]);
        InlineKeyboardMarkup { inline_keyboard: rows }
    }

    fn app_markup(&self, locale: Locale, sid: &str) -> InlineKeyboardMarkup {
        InlineKeyboardMarkup {
            inline_keyboard: vec![vec![button(
                texts::group(locale).btn_open_app,
                ButtonAction::WebApp { url: self.app_url(sid) },
            )]],
        }
    }

    /// Mute a direct join before sending the prompt. A failed prompt leaves the mute until timeout.
    pub async fn start_direct(
        &self,
        chat: &Chat,
        user: &User,
        member: Option<&ChatMember>,
    ) -> Result<(), VerifierError> {
        self.start_direct_with_language(chat, user, member, user.language_code.as_deref())
            .await
    }

    /// Mute a direct join before sending the prompt, using an explicitly extracted member language code.
    pub async fn start_direct_with_language(
        &self,
        chat: &Chat,
        user: &User,
        member: Option<&ChatMember>,
        member_language: Option<&str>,
    ) -> Result<(), VerifierError> {
        self.start_direct_with_outcome(chat, user, member, member_language, None, None)
            .await
            .map(|_| ())
    }

    pub(crate) async fn start_direct_with_outcome(
        &self,
        chat: &Chat,
        user: &User,
        member: Option<&ChatMember>,
        member_language: Option<&str>,
        observation: Option<JoinObservation<'_>>,
        superseded_restore: Option<String>,
    ) -> Result<DirectJoin, VerifierError> {
        let restrict = || self.bot.restrict_chat_member(chat.id, user.id, &NO_PERMISSIONS, None);
        if self.db.has_pending_join_rule_ban(chat.id, user.id).await? {
            return Ok(DirectJoin::RuleBanUnknown);
        }
        let sid = random_token::<18>()?;
        let member_language = normalize_language_code(member_language);
        let key = (chat.id, user.id);
        self.joining.lock().expect("joining members lock poisoned").insert(key);
        let _joining = Joining {
            members: &self.joining,
            key,
        };
        let raid_chat = self.raid_chat(chat.id);
        let settlement = raid_chat.settlement.read().await;
        let (mut raid, threshold) = self.admit_raid_join(&raid_chat, chat.id, user.id).await?;
        let (mut now, mut starts_in_baseline_second) = {
            let health = self.cap_health.lock().expect("cap health lock poisoned");
            let now = self.clock.unix_seconds();
            (now, health.starts_in_baseline_second(now))
        };
        let moderation_mute = self
            .db
            .moderation_mute(chat.id, user.id)
            .await?
            .filter(|(until, _)| *until > now);
        let queued_restore = if member.is_some_and(is_verification_mute) {
            self.db.queued_join_rule_restore(chat.id, user.id).await?
        } else {
            None
        };
        // The old verification's action must never release this new membership episode.
        self.cancel_pending_permissions(chat.id, user.id, i64::MAX).await?;
        let old = self.db.active_session(chat.id, user.id).await?;
        let previous = if old.is_none() {
            self.db.last_session(chat.id, user.id).await?
        } else {
            None
        };
        let unapplied = match previous.as_ref().filter(|session| {
            session.kind == "direct"
                && matches!(session.status.as_str(), "passed" | "expired")
                && member.is_none_or(is_verification_mute)
        }) {
            Some(session) => {
                self.db
                    .verification_action_unapplied(chat.id, user.id, &session.sid)
                    .await?
            }
            None => false,
        };
        let own = old.as_ref().or_else(|| previous.as_ref().filter(|_| unapplied));
        let restore = match &moderation_mute {
            Some((_, restore)) => restore.clone(),
            None => match superseded_restore.or(queued_restore) {
                Some(restore) => (restore != "null").then_some(restore),
                None => choose_restore(old.as_ref().or(previous.as_ref()), own, member),
            },
        };
        if let Some(old) = old
            && self
                .db
                .transition(&old.sid, transition_at("cancelled", now, "rejoined"))
                .await?
            && let Some(prompt) = old.prompt_message_id.filter(|id| *id != 0)
        {
            safe(self.bot.delete_message(chat.id, prompt), "delete old prompt").await;
        }
        let mut restricted = None;
        if raid.is_none() {
            restricted = Some(restrict().await);
            self.attach_new_raid(&mut raid, chat.id, user.id).await?;
        }
        if let Some(observation) = observation
            && restricted.as_ref().is_none_or(|result| matches!(result, Ok(true)))
        {
            let wait_for_profile = self.waits_for_join_rule_profile(chat.id, user, observation).await.unwrap_or_else(
                |error| {
                    tracing::warn!(chat_id = chat.id, user_id = user.id, %error, "could not check join rule profile wait");
                    false
                },
            );
            if restricted.is_none() && wait_for_profile {
                restricted = Some(restrict().await);
            }
            if restricted.as_ref().is_none_or(|result| matches!(result, Ok(true))) {
                let outcome = self
                    .apply_join_rules(
                        chat.id,
                        user,
                        observation,
                        JoinRuleGate {
                            sid: &sid,
                            wait_for_profile,
                            restricted: &mut restricted,
                            restore: restore.as_deref(),
                        },
                        &mut raid,
                    )
                    .await;
                match outcome {
                    JoinRuleOutcome::Continue | JoinRuleOutcome::Holdout(_) => {
                        if let Some(mut checks) = observation.profile
                            && raid.is_none()
                            && matches!(restricted, Some(Ok(true)))
                        {
                            if let JoinRuleOutcome::Holdout(status) = outcome {
                                checks.name = false;
                                checks.feedback = false;
                                checks.held_status = status;
                            }
                            self.attach_new_raid(&mut raid, chat.id, user.id).await?;
                            if raid.is_none()
                                && self
                                    .apply_profile_gate(chat, user, observation.at, checks, restore.as_deref(), None)
                                    .await?
                            {
                                return Ok(DirectJoin::ProfileHandled);
                            }
                            // The optional profile check must not consume any of the member's PoW window.
                            let health = self.cap_health.lock().expect("cap health lock poisoned");
                            now = self.clock.unix_seconds();
                            starts_in_baseline_second = health.starts_in_baseline_second(now);
                        }
                    }
                    JoinRuleOutcome::RolledBack => {
                        // A Telegram ban may have removed the original verification mute.
                        restricted = if raid.is_none() { Some(restrict().await) } else { None };
                    }
                    JoinRuleOutcome::Unknown => {
                        if let (Some(raid), Some(count)) = (&raid, threshold) {
                            self.announce_raid_start_admin(raid, Some(count)).await;
                        }
                        return Ok(DirectJoin::RuleBanUnknown);
                    }
                    JoinRuleOutcome::Banned(_) | JoinRuleOutcome::RollbackFailed(_) => {
                        if let (Some(raid), Some(count)) = (&raid, threshold) {
                            // The next raid sweep can publish the group-level notice.
                            self.announce_raid_start_admin(raid, Some(count)).await;
                        }
                        drop(settlement);
                        match outcome {
                            JoinRuleOutcome::Banned(rule) => {
                                if let Err(error) = self.send_join_rule_notice(rule, chat.id, user.id, Some(chat)).await
                                {
                                    tracing::warn!(chat_id = chat.id, user_id = user.id, %error, "join rule ban notice failed");
                                }
                            }
                            JoinRuleOutcome::RollbackFailed(rule) => {
                                self.send_join_rule_rollback_alert(rule, chat, user).await;
                            }
                            _ => unreachable!(),
                        }
                        return Ok(DirectJoin::RuleBanned);
                    }
                }
            }
        }
        let joins = raid_chat.joins.lock().await;
        self.attach_new_raid(&mut raid, chat.id, user.id).await?;
        let name = user_name(user);
        let new_session = NewSession {
            sid: &sid,
            kind: "direct",
            chat_id: chat.id,
            chat_title: chat.title.as_deref().unwrap_or_default(),
            user_id: user.id,
            user_name: &name,
            now,
            expires_at: now.saturating_add(self.settings.verify_timeout),
            query_id: None,
            user_chat_id: None,
            restore_perms: restore.as_deref(),
        };
        if let Some(raid) = &raid {
            drop(joins);
            let remove_or_mute = async {
                if !self.ban_raid_joiner(raid, user.id, None).await? {
                    let persisted = self.db.create_raid_removal_session(new_session).await;
                    if !matches!(restricted, Some(Ok(true))) {
                        match restrict().await {
                            Ok(true) => {}
                            Ok(false) => {
                                tracing::warn!(chat_id = chat.id, user_id = user.id, "Telegram declined raid mute");
                            }
                            Err(error) => {
                                tracing::warn!(chat_id = chat.id, user_id = user.id, %error, "raid mute failed");
                            }
                        }
                    }
                    persisted?;
                }
                Ok::<(), DbError>(())
            };
            if let Some(count) = threshold {
                let (removal, announcement) = tokio::join!(remove_or_mute, self.announce_raid_start(raid, Some(count)));
                if let Err(error) = announcement {
                    tracing::warn!(chat_id = chat.id, %error, "could not record raid announcement");
                }
                removal?;
            } else {
                remove_or_mute.await?;
            }
            return Ok(DirectJoin::Raid);
        }
        match restricted.expect("a join outside a raid attempts a verification mute") {
            Ok(true) => {}
            Ok(false) => {
                tracing::error!(
                    chat_id = chat.id,
                    user_id = user.id,
                    "Telegram declined to restrict new member"
                );
                return Ok(DirectJoin::RestrictionFailed);
            }
            Err(error) => {
                tracing::error!(chat_id = chat.id, user_id = user.id, %error, "cannot restrict new member");
                return Ok(DirectJoin::RestrictionFailed);
            }
        }
        self.db.create_session(new_session).await?;
        drop(joins);
        drop(settlement);
        if starts_in_baseline_second {
            self.cap_health
                .lock()
                .expect("cap health lock poisoned")
                .remember_start(sid.clone(), now);
        }
        self.send_direct_prompt(chat.id, user.id, &name, &sid, member_language)
            .await?;
        Ok(DirectJoin::Gate(sid))
    }

    async fn send_direct_prompt(
        &self,
        chat: i64,
        user: i64,
        name: &str,
        sid: &str,
        member_language: Option<&str>,
    ) -> Result<(), DbError> {
        self.join_language.record(member_language.is_some());
        let group_locale = self.settings.group_language_for(chat);
        let member_locale = match member_language {
            Some(code) => Locale::from_telegram(code, group_locale),
            None => Locale::En,
        };
        let text = texts::join_prompt_for(
            group_locale,
            member_locale,
            &texts::mention(user, name),
            self.settings.verify_timeout,
        );
        let markup = self.prompt_markup(group_locale, member_locale, sid, true);
        match self.bot.send_message(chat, &text, prompt_options(&markup)).await {
            Ok(prompt) => {
                let prompt_at = self.clock.unix_seconds();
                self.db.set_delivered_prompt(sid, prompt.message_id, prompt_at).await?;
                tracing::info!(
                    chat_id = chat,
                    user_id = user,
                    sid = sid_prefix(sid),
                    kind = "direct",
                    "verification started"
                );
            }
            Err(error) if error.code == 429 => self.start_rate_limited_raid(chat, user).await?,
            Err(error) => tracing::warn!(chat_id = chat, user_id = user, %error, "verification prompt failed"),
        }
        Ok(())
    }

    pub async fn start_join_request(&self, req: &ChatJoinRequest) -> Result<(), VerifierError> {
        let now = self.clock.unix_seconds();
        let chat = &req.chat;
        let user = &req.from;
        let query_id = req.query_id.as_deref();
        let kind = if query_id.is_some() { "guard" } else { "classic" };
        let recent = self
            .db
            .failures_since(chat.id, user.id, now.saturating_sub(FAILURE_WINDOW))
            .await?;
        if recent != 0 {
            let last_window = fail_ban_seconds(recent - 1);
            if self
                .db
                .failures_since(chat.id, user.id, now.saturating_sub(last_window))
                .await?
                != 0
            {
                tracing::info!(
                    chat_id = chat.id,
                    user_id = user.id,
                    "join request declined during cooldown"
                );
                self.decline_request(chat.id, user.id, query_id).await;
                return Ok(());
            }
        }
        if let Some(old) = self.db.active_session(chat.id, user.id).await? {
            self.db
                .transition(&old.sid, transition_at("cancelled", now, "new_request"))
                .await?;
        }
        let sid = random_token::<18>()?;
        let title = chat.title.as_deref().unwrap_or_default();
        self.db
            .create_session(NewSession {
                sid: &sid,
                kind,
                chat_id: chat.id,
                chat_title: title,
                user_id: user.id,
                user_name: &user_name(user),
                now,
                expires_at: now.saturating_add(self.settings.verify_timeout),
                query_id,
                user_chat_id: Some(req.user_chat_id),
                restore_perms: None,
            })
            .await?;
        if let Some(query_id) = query_id {
            let shown = safe(
                self.bot.send_chat_join_request_web_app(query_id, &self.app_url(&sid)),
                "sendChatJoinRequestWebApp",
            )
            .await;
            if shown.is_none() {
                // The query still needs an answer when the Mini App cannot be shown.
                if let Some(session) = self.db.get_session(&sid).await? {
                    self.to_review(&session, "guard_webapp_failed", &[], false).await?;
                }
                return Ok(());
            }
        } else {
            let text = texts::private_join_request(title, self.settings.verify_timeout);
            safe(
                self.bot.send_message(
                    req.user_chat_id,
                    &text,
                    prompt_options(&self.app_markup(Locale::ZhTw, &sid)),
                ),
                "join request DM",
            )
            .await;
        }
        tracing::info!(
            chat_id = chat.id,
            user_id = user.id,
            sid = sid_prefix(&sid),
            kind,
            "verification started"
        );
        Ok(())
    }

    pub async fn close_request_sessions(&self, chat_id: i64, user_id: i64) -> Result<(), DbError> {
        if let Some(session) = self.db.active_session(chat_id, user_id).await?
            && session.kind != "direct"
        {
            self.db
                .transition(
                    &session.sid,
                    transition_at("admitted", self.clock.unix_seconds(), "joined"),
                )
                .await?;
        }
        Ok(())
    }

    /// Called while the dispatcher holds the same member lock used by permission delivery.
    pub(crate) async fn observe_permission_change(&self, event: &ChatMemberUpdated) -> Result<(), DbError> {
        let new = &event.new_chat_member;
        let left = matches!(new.status.as_str(), "left" | "kicked") || (new.status == "restricted" && !new.is_member);
        let old = &event.old_chat_member;
        let joined = (matches!(old.status.as_str(), "left" | "kicked")
            || (old.status == "restricted" && !old.is_member))
            && !left;
        // For a change made by someone other than the member, Telegram has already
        // enforced the actor's permission to change the affected member.
        if event.date > 0
            && event.from.id > 0
            && event.from.id != self.bot.id
            && (left || joined || event.from.id != new.user.id)
            && permission_changed(old, new)
        {
            self.cancel_pending_permissions(event.chat.id, new.user.id, event.date)
                .await?;
            if !left && !joined {
                self.db
                    .disown_pending_gate_mute(event.chat.id, new.user.id, event.date)
                    .await?;
                self.db
                    .forget_moderation_mute(event.chat.id, new.user.id, event.date)
                    .await?;
            }
            // An admin's changed all-false restriction can look like our mute.
            // Retain it while verification is active so a pass restores the admin's choice.
            if !left
                && !joined
                && is_our_mute(new)
                && let Some(session) = self.db.last_session(event.chat.id, new.user.id).await?
                && session.kind == "direct"
                && (session.active() || matches!(session.status.as_str(), "passed" | "expired"))
                && event.date >= session.created_at
            {
                self.db
                    .set_restore(&session.sid, restriction_snapshot(new).as_deref())
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn on_member_changed(
        &self,
        chat_id: i64,
        member: &ChatMember,
        by_user_id: Option<i64>,
        human_release: bool,
    ) -> Result<(), DbError> {
        self.on_member_changed_with_holdout_reviews(chat_id, member, by_user_id, human_release, None)
            .await
            .map(|_| ())
    }

    pub(crate) async fn on_member_changed_with_holdout_reviews(
        &self,
        chat_id: i64,
        member: &ChatMember,
        by_user_id: Option<i64>,
        human_release: bool,
        native_release: Option<NativeHoldoutRelease>,
    ) -> Result<bool, DbError> {
        if by_user_id == Some(self.bot.id) {
            return Ok(false);
        }
        let user_id = member.user.id;
        if let Some(release) = native_release.filter(|release| release.update_id.is_some())
            && matches!(member.status.as_str(), "member" | "administrator" | "creator")
            && self
                .db
                .native_release_already_settled(chat_id, user_id, release)
                .await?
        {
            return Ok(true);
        }
        let Some(session) = self
            .db
            .active_session(chat_id, user_id)
            .await?
            .filter(|session| session.kind == "direct")
        else {
            return Ok(false);
        };
        match member.status.as_str() {
            "member" | "administrator" | "creator" => {
                if native_release.is_some_and(|release| release.at < session.created_at) {
                    return Ok(false);
                }
                if member.status == "member" && !human_release {
                    match self.bot.get_chat_member(chat_id, user_id).await {
                        Ok(live) if live.user.id == user_id && live.status == "member" => {
                            self.db
                                .set_restore(&session.sid, restriction_snapshot(&live).as_deref())
                                .await?;
                        }
                        Ok(_) => return Ok(false),
                        // Keep the last known restore permissions if the live lookup fails.
                        Err(_) => {}
                    }
                    match self
                        .bot
                        .restrict_chat_member(chat_id, user_id, &NO_PERMISSIONS, None)
                        .await
                    {
                        Ok(true) => tracing::info!(
                            chat_id,
                            user_id,
                            ?by_user_id,
                            sid = sid_prefix(&session.sid),
                            "verification mute reapplied after non-human release"
                        ),
                        result => tracing::warn!(
                            chat_id,
                            user_id,
                            ?by_user_id,
                            sid = sid_prefix(&session.sid),
                            ?result,
                            "could not reapply verification mute after non-human release"
                        ),
                    }
                    return Ok(false);
                }
                let actor = by_user_id.map_or_else(|| "None".to_owned(), |id| id.to_string());
                let reason = format!("admin_ui:{actor}");
                let raid_chat = self.raid_chat(chat_id);
                let mut activity = raid_chat.joins.lock().await;
                let now = self.clock.unix_seconds();
                let released_at = native_release.map_or(now, |release| release.at);
                let native_release = native_release.map(|release| NativeHoldoutRelease {
                    at: release.at.min(now),
                    ..release
                });
                let human = native_release.is_some_and(|release| release.human);
                let (passed, reviews) = self
                    .db
                    .transition_with_holdouts(&session.sid, transition_at("passed", now, &reason), native_release)
                    .await?;
                if passed {
                    activity.record_outcome(&session, now, true);
                    drop(activity);
                    if human_release {
                        self.revoke_status_evidence(&session, released_at).await;
                    }
                    self.handle_join_rules_after_pass(&reviews, human).await;
                    self.delete_prompt(&session).await;
                    self.db.clear_failures(chat_id, user_id).await?;
                    self.db.clear_gate_strikes(chat_id, user_id).await?;
                    self.capture_gate(&session, self.clock.unix_seconds(), Event::Verified)
                        .await;
                    tracing::info!(
                        chat_id,
                        user_id,
                        ?by_user_id,
                        "pending verification released in Telegram"
                    );
                    return Ok(true);
                }
            }
            "restricted" if !is_our_mute(member) => {
                self.db
                    .set_restore(&session.sid, restriction_snapshot(member).as_deref())
                    .await?;
            }
            _ => {}
        }
        Ok(false)
    }

    pub async fn private_start(
        &self,
        sid: &str,
        user: &User,
        chat_id: i64,
    ) -> Result<(String, Option<InlineKeyboardMarkup>), DbError> {
        self.private_start_at(sid, user, chat_id, self.clock.unix_seconds())
            .await
    }

    pub(crate) async fn private_start_at(
        &self,
        sid: &str,
        user: &User,
        chat_id: i64,
        at: i64,
    ) -> Result<(String, Option<InlineKeyboardMarkup>), DbError> {
        let global_locale = resolve_private_locale(user.language_code.as_deref(), self.settings.group_language);
        let Some(session) = self.db.get_session(sid).await? else {
            return Ok((texts::group(global_locale).link_invalid.to_owned(), None));
        };
        let session_locale = resolve_private_locale(
            user.language_code.as_deref(),
            self.settings.group_language_for(session.chat_id),
        );
        if session.user_id != user.id {
            return Ok((texts::group(session_locale).link_not_yours.to_owned(), None));
        }
        let _guard = self.user_lock(session.chat_id, session.user_id).await;
        let Some(session) = self.db.get_session(sid).await? else {
            return Ok((texts::group(global_locale).link_invalid.to_owned(), None));
        };
        let session_locale = resolve_private_locale(
            user.language_code.as_deref(),
            self.settings.group_language_for(session.chat_id),
        );
        if session.status == "passed" {
            return Ok((texts::group(session_locale).already_passed.to_owned(), None));
        }
        if session.profile_review() {
            return Ok((texts::group(session_locale).web_waiting_review.to_owned(), None));
        }
        if !session.active() || session.expires_at <= self.clock.unix_seconds() {
            return Ok((texts::group(global_locale).link_invalid.to_owned(), None));
        }
        {
            let raid_chat = self.raid_chat(session.chat_id);
            let _joins = raid_chat.joins.lock().await;
            if self.waits_for_raid_removal(&session).await? {
                return Ok((texts::group(session_locale).link_invalid.to_owned(), None));
            }
            self.db.set_user_chat(sid, chat_id).await?;
        }
        let (flag, profile) = if self.settings.account_scan {
            account_flag_with_profile(&self.bot, &self.db, session.chat_id, session.user_id).await
        } else {
            (None, None)
        };
        if session.expires_at <= self.clock.unix_seconds() {
            return Ok((texts::group(global_locale).link_invalid.to_owned(), None));
        }
        if let Some(flag) = flag {
            self.db.set_account_flag(sid, flag).await?;
        }
        if at > 0 && !user.is_bot && user.raw.is_object() && learner_features::enabled(&self.settings, session.chat_id)
        {
            let profile = match profile.filter(|p| p.id == user.id) {
                Some(profile) => {
                    Some(learner_features::existing_profile(&self.db, session.chat_id, user.id, at, &profile).await)
                }
                None => None,
            };
            self.capture_gate(
                &session,
                at,
                Event::Refresh {
                    identity: user.into(),
                    profile,
                },
            )
            .await;
        }
        let remaining = session.expires_at.saturating_sub(self.clock.unix_seconds());
        Ok((
            texts::private_verify_in(session_locale, &session.chat_title, remaining),
            Some(self.app_markup(session_locale, sid)),
        ))
    }

    async fn capture_gate(&self, session: &Session, at: i64, event: Event) {
        learner_features::capture(
            &self.settings,
            &self.db,
            self.profile_queue.get().map(Arc::as_ref),
            session.chat_id,
            session.user_id,
            at,
            event,
        )
        .await;
    }

    fn live_session(&self, session: Option<Session>, client_lang: Option<Locale>) -> Result<Session, VerifierError> {
        let Some(session) = session else {
            let locale = client_lang.unwrap_or(self.settings.group_language);
            return Err(web_error(StatusCode::GONE, "gone", texts::group(locale).web_gone));
        };
        let locale = client_lang.unwrap_or_else(|| self.settings.group_language_for(session.chat_id));
        if !session.active() {
            return Err(web_error(StatusCode::GONE, "gone", texts::group(locale).web_gone));
        }
        if session.expires_at <= self.clock.unix_seconds() {
            return Err(web_error(StatusCode::GONE, "expired", texts::group(locale).web_expired));
        }
        Ok(session)
    }

    async fn current_session(&self, sid: &str, client_lang: Option<Locale>) -> Result<Session, VerifierError> {
        let session = self.db.get_session(sid).await?;
        if let Some(session) = session.as_ref().filter(|session| !session.active()) {
            let locale = client_lang.unwrap_or_else(|| self.settings.group_language_for(session.chat_id));
            return Err(web_error(
                StatusCode::GONE,
                "gone",
                texts::web_already_decided_in(locale, &session.status),
            ));
        }
        self.live_session(session, client_lang)
    }

    pub async fn open_page(
        &self,
        sid: &str,
        init_data: &str,
        ip_bucket: &str,
        ua: &str,
        env: Option<ClientEnv>,
    ) -> Result<Value, VerifierError> {
        self.open_page_with_lang(sid, init_data, ip_bucket, ua, env, None).await
    }

    pub async fn open_page_with_lang(
        &self,
        sid: &str,
        init_data: &str,
        ip_bucket: &str,
        ua: &str,
        env: Option<ClientEnv>,
        client_lang: Option<Locale>,
    ) -> Result<Value, VerifierError> {
        let session = self.live_session(self.db.get_session(sid).await?, client_lang)?;
        let group_locale = self.settings.group_language_for(session.chat_id);
        let pre_auth_locale = client_lang.unwrap_or(group_locale);
        let data = validate_init_data(
            &self.settings.bot_token,
            init_data,
            self.settings.initdata_max_age,
            self.clock.now(),
        )
        .map_err(|error| {
            tracing::info!(sid = sid_prefix(sid), %error, "initData rejected");
            web_error(StatusCode::FORBIDDEN, "auth", texts::group(pre_auth_locale).web_auth)
        })?;
        let page_locale = Locale::from_mini_app(data.language_code.as_deref(), group_locale);
        let msg_locale = client_lang.unwrap_or(page_locale);
        let catalog = texts::group(msg_locale);
        if data.user_id != session.user_id {
            return Err(web_error(StatusCode::FORBIDDEN, "not_yours", catalog.web_not_yours));
        }
        if data.auth_date < session.created_at.saturating_sub(60) {
            return Err(web_error(StatusCode::FORBIDDEN, "stale", catalog.web_stale));
        }
        if session.kind == "guard" && data.chat_join_request_query_id != session.query_id {
            return Err(web_error(StatusCode::FORBIDDEN, "query", catalog.web_query));
        }
        if data.chat_id.is_some_and(|chat_id| chat_id != session.chat_id) {
            return Err(web_error(StatusCode::FORBIDDEN, "chat", catalog.web_chat));
        }
        let _guard = self.user_lock(session.chat_id, session.user_id).await;
        let session = self.current_session(sid, Some(msg_locale)).await?;
        if !self.cap.ready().await {
            self.record_cap_outage();
            return Err(web_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "cap_down",
                catalog.web_cap_down,
            ));
        }
        let page_token = random_token::<24>()?;
        let env = env
            .filter(|_| self.settings.attest_mode == AttestMode::Log)
            .and_then(encode_env);
        let opened = {
            let raid_chat = self.raid_chat(session.chat_id);
            let _joins = raid_chat.joins.lock().await;
            !self.waits_for_raid_removal(&session).await?
                && self
                    .db
                    .open_page_with_env(
                        &session.sid,
                        &digest(&page_token),
                        ip_bucket,
                        ua,
                        env,
                        self.clock.unix_seconds(),
                    )
                    .await?
        };
        if !opened {
            self.current_session(sid, Some(msg_locale)).await?;
            return Err(web_error(StatusCode::GONE, "gone", catalog.web_gone));
        }
        let display = data.full_name();
        let display = if display.is_empty() {
            &session.user_name
        } else {
            &display
        };
        Ok(json!({
            "pt": page_token,
            "chatTitle": session.chat_title,
            "userName": display,
            "expiresIn": session.expires_at.saturating_sub(self.clock.unix_seconds()).max(0),
            "status": session.status,
            "lang": page_locale.tag(),
        }))
    }

    pub async fn session_for_page(&self, pt: &str) -> Result<Session, VerifierError> {
        self.session_for_page_with_lang(pt, None).await
    }

    pub async fn session_for_page_with_lang(
        &self,
        pt: &str,
        client_lang: Option<Locale>,
    ) -> Result<Session, VerifierError> {
        if pt.is_empty() || pt.chars().take(65).count() > 64 {
            let locale = client_lang.unwrap_or(self.settings.group_language);
            return Err(web_error(
                StatusCode::FORBIDDEN,
                "token",
                texts::group(locale).web_page_token,
            ));
        }
        self.live_session(self.db.session_by_page_token(&digest(pt)).await?, client_lang)
    }

    pub async fn complete(&self, pt: &str, cap_token: &str, ip_bucket: &str) -> Result<Value, VerifierError> {
        self.complete_with_lang(pt, cap_token, ip_bucket, None).await
    }

    pub async fn complete_with_lang(
        &self,
        pt: &str,
        cap_token: &str,
        ip_bucket: &str,
        client_lang: Option<Locale>,
    ) -> Result<Value, VerifierError> {
        let session = self.session_for_page_with_lang(pt, client_lang).await?;
        self.complete_session(&session, cap_token, ip_bucket, client_lang).await
    }

    pub(crate) async fn complete_session(
        &self,
        session: &Session,
        cap_token: &str,
        ip_bucket: &str,
        client_lang: Option<Locale>,
    ) -> Result<Value, VerifierError> {
        let locale = client_lang.unwrap_or_else(|| self.settings.group_language_for(session.chat_id));
        let catalog = texts::group(locale);
        if session.status != "pending" {
            return Ok(json!({"status":session.status,"message":catalog.web_waiting_review}));
        }
        if cap_token.is_empty() || cap_token.chars().take(201).count() > 200 {
            return Err(web_error(
                StatusCode::BAD_REQUEST,
                "token",
                catalog.web_missing_cap_token,
            ));
        }
        let Some(attempts) = self
            .db
            .consume_completion(&session.sid, &digest(cap_token), ip_bucket, self.clock.unix_seconds())
            .await?
        else {
            let current = self.current_session(&session.sid, Some(locale)).await?;
            if current.status != "pending" {
                return Ok(json!({"status":current.status,"message":catalog.web_waiting_review}));
            }
            tracing::warn!(sid = sid_prefix(&session.sid), "unbound Cap result");
            return Err(web_error(StatusCode::FORBIDDEN, "unbound", catalog.web_result_unbound));
        };
        let response = self.cap.siteverify_response(cap_token).await;
        if response.as_ref().is_err_and(CapError::is_unreachable) {
            self.record_cap_outage();
        }
        let (cap_status, result) = response?;
        let since = self.clock.unix_seconds().saturating_sub(3600);
        let ip_users = self.db.max_recent_redeemers(&session.sid, since).await?;
        let decision = decide(
            &result,
            CapPolicy {
                fail_prefixes: &self.settings.risk_fail_prefixes,
                review_prefixes: &self.settings.risk_review_prefixes,
                attempts,
                max_attempts: self.settings.max_cap_attempts,
                ip_users,
                ip_max_users: self.settings.ip_max_users_per_hour,
            },
        );
        // Expiry, credential errors and unavailable services say nothing about the account.
        let proof_rejected = cap_status.is_success()
            && result["success"] == false
            && matches!(result["error"].as_str(), Some("Invalid solution" | "Invalid solutions"));
        if learner_features::enabled(&self.settings, session.chat_id)
            && proof_rejected
            && let Err(error) = self
                .db
                .record_verification_rejection(
                    &session.sid,
                    &digest(cap_token),
                    self.clock.unix_seconds(),
                    crate::db::RejectionSource::ProviderSolution,
                )
                .await
        {
            tracing::warn!(%error, "could not record rejected verification proof");
        }
        let env = if self.settings.attest_mode == AttestMode::Log {
            match self.db.session_env(&session.sid).await {
                Ok(env) => env.unwrap_or_default(),
                Err(error) => {
                    tracing::warn!(%error, "could not read verification attestation");
                    ClientEnv::default()
                }
            }
        } else {
            ClientEnv::default()
        };
        tracing::info!(sid = sid_prefix(&session.sid), user_id = session.user_id, chat_id = session.chat_id,
            outcome = ?decision.outcome, reason = decision.reason, markers = ?decision.flags, ip_users,
            platform = env.platform.as_deref(), bridge = ?env.bridge,
            theme_rt_ms = env.theme_rt_ms, viewport_rt_ms = env.viewport_rt_ms, "cap verdict");
        match decision.outcome {
            Outcome::Pass => {
                let _guard = self.user_lock(session.chat_id, session.user_id).await;
                if self.db.account_flag(&session.sid).await?.is_some() {
                    return self
                        .review_page(session, "account_flag", &decision.flags, false, locale)
                        .await;
                }
                if self
                    .finalize_pass_locked(session, Some(&decision.flags), None, cap_status.is_success())
                    .await?
                {
                    return Ok(json!({"status":"passed"}));
                }
                Ok(json!({"status":self.current_session(&session.sid, Some(locale)).await?.status}))
            }
            Outcome::Retry => Ok(json!({"status":"retry","message":catalog.web_retry})),
            Outcome::Review => {
                let _guard = self.user_lock(session.chat_id, session.user_id).await;
                self.review_page(session, &decision.reason, &decision.flags, false, locale)
                    .await
            }
            Outcome::Fail => {
                let deliberate_rejection = proof_rejected || (cap_status.is_success() && result["success"] == true);
                let ban = self
                    .fail_session(
                        session,
                        &decision.reason,
                        Some(&decision.flags),
                        false,
                        None,
                        deliberate_rejection,
                    )
                    .await?;
                if ban == 0 {
                    return Ok(json!({"status":self.current_session(&session.sid, Some(locale)).await?.status}));
                }
                if learner_features::enabled(&self.settings, session.chat_id)
                    && cap_status.is_success()
                    && result["success"] == true
                    && decision.reason.starts_with("risk:")
                    && let Err(error) = self
                        .db
                        .record_verification_rejection(
                            &session.sid,
                            &digest(cap_token),
                            self.clock.unix_seconds(),
                            crate::db::RejectionSource::GatePolicy,
                        )
                        .await
                {
                    tracing::warn!(%error, "could not record terminal gate policy rejection");
                }
                Ok(json!({"status":"failed","message":texts::web_failed_in(locale, ban)}))
            }
        }
    }

    pub async fn request_review(&self, pt: &str) -> Result<Value, VerifierError> {
        self.request_review_with_lang(pt, None).await
    }

    pub async fn request_review_with_lang(
        &self,
        pt: &str,
        client_lang: Option<Locale>,
    ) -> Result<Value, VerifierError> {
        let session = self.session_for_page_with_lang(pt, client_lang).await?;
        if session.status != "pending" {
            return Ok(json!({"status":session.status}));
        }
        let locale = client_lang.unwrap_or_else(|| self.settings.group_language_for(session.chat_id));
        let _guard = self.user_lock(session.chat_id, session.user_id).await;
        self.review_page(&session, "user_request", &[], true, locale).await
    }

    async fn review_page(
        &self,
        session: &Session,
        reason: &str,
        flags: &[String],
        manual: bool,
        locale: Locale,
    ) -> Result<Value, VerifierError> {
        match self.to_review(session, reason, flags, manual).await? {
            ReviewClaim::Started => Ok(json!({
                "status": "review",
                "message": texts::web_review_message_in(locale, &session.kind),
            })),
            ReviewClaim::Busy => Err(web_error(
                StatusCode::TOO_MANY_REQUESTS,
                "review_busy",
                texts::group(locale).web_review_busy,
            )),
            ReviewClaim::Inactive => {
                Ok(json!({"status":self.current_session(&session.sid, Some(locale)).await?.status}))
            }
        }
    }

    async fn revoke_status_evidence(&self, session: &Session, at: i64) {
        if let Err(error) = crate::status::revoke(&self.db, &self.settings, session.chat_id, session.user_id, at).await
        {
            tracing::warn!(%error, "could not retract status evidence");
        }
    }

    pub async fn finalize_pass(
        &self,
        session: &Session,
        flags: Option<&[String]>,
        admin: Option<&User>,
    ) -> Result<bool, DbError> {
        let _guard = self.user_lock(session.chat_id, session.user_id).await;
        self.finalize_pass_locked(session, flags, admin, true).await
    }

    async fn finalize_pass_locked(
        &self,
        session: &Session,
        flags: Option<&[String]>,
        admin: Option<&User>,
        count_outcome: bool,
    ) -> Result<bool, DbError> {
        let now = self.clock.unix_seconds();
        let reason = admin.map_or_else(|| "cap_ok".to_owned(), |admin| format!("admin:{}", admin.id));
        if session.kind == "direct" {
            let Some(current) = self.db.get_session(&session.sid).await?.filter(Session::active) else {
                return Ok(false);
            };
            // A service prompt may already have an in-flight proof when the
            // native join changes this session into a headquarters review.
            if current.profile_review() && (!session.profile_review() || admin.is_none()) {
                return Ok(false);
            }
            let (mut kind, mut payload) = plan_permissions(
                &current,
                admin,
                now,
                self.settings.probation_seconds,
                self.settings.probation_allow_photos,
            );
            if let Some((until, restore)) = self.db.moderation_mute(current.chat_id, current.user_id).await?
                && until > now
            {
                kind = "moderation_hold";
                (payload.permissions, payload.until_date) =
                    restriction_after(restore.as_deref(), now).unwrap_or((ALL_PERMISSIONS, None));
            }
            let payload = serde_json::to_string(&payload).expect("permission payload consists of primitive types");
            let raid_chat = self.raid_chat(current.chat_id);
            let mut activity = raid_chat.joins.lock().await;
            let (permission, reviews) = self
                .db
                .pass_and_enqueue_permission_with_holdouts(&current.sid, now, &reason, flags, kind, &payload)
                .await?;
            let Some(id) = permission else {
                return Ok(false);
            };
            if count_outcome {
                activity.record_outcome(&current, now, true);
            }
            drop(activity);
            // Profile callbacks do this after releasing the teaching read lock.
            if admin.is_some() && !current.profile_review() {
                self.revoke_status_evidence(&current, now).await;
            }
            self.handle_join_rules_after_pass(&reviews, admin.is_some()).await;
            self.apply_pending_permission(id).await?;
            if !current.profile_review() {
                self.capture_gate(session, now, Event::Verified).await;
            }
            return Ok(true);
        }
        let transition = Transition {
            flags,
            ..transition_at("passed", now, &reason)
        };
        let (passed, reviews) = self.db.transition_with_holdouts(&session.sid, transition, None).await?;
        if !passed {
            return Ok(false);
        }
        if admin.is_some() {
            self.revoke_status_evidence(session, now).await;
        }
        self.handle_join_rules_after_pass(&reviews, admin.is_some()).await;
        if let Some(query_id) = guard_query(session) {
            safe(
                self.bot
                    .answer_chat_join_request_query(query_id, JoinRequestResult::Approve),
                "guard approve",
            )
            .await;
        } else {
            // The temporary private chat is only available before the request is processed.
            if let Some(chat_id) = session.user_chat_id.filter(|id| *id != 0) {
                let text = texts::private_request_passed(&session.chat_title);
                safe(
                    self.bot.send_message(chat_id, &text, SendMessageOptions::default()),
                    "approve DM",
                )
                .await;
            }
            safe(
                self.bot.approve_chat_join_request(session.chat_id, session.user_id),
                "approve request",
            )
            .await;
        }
        self.db.clear_failures(session.chat_id, session.user_id).await?;
        self.db.clear_gate_strikes(session.chat_id, session.user_id).await?;
        self.capture_gate(session, now, Event::Verified).await;
        tracing::info!(chat_id = session.chat_id, user_id = session.user_id, sid = sid_prefix(&session.sid), %reason, "verification passed");
        Ok(true)
    }

    /// Execute under the member lock. Keep the action pending during the Telegram
    /// call so an interrupted process can retry the same permissions after restart.
    async fn apply_pending_permission(&self, id: i64) -> Result<(), DbError> {
        let now = self.clock.unix_seconds();
        let Some(action) = self.db.pending_permission_action(id, now).await? else {
            return Ok(());
        };
        let restoration = match action.kind.as_str() {
            "moderation_restore" | "moderation_expiry_restore" => {
                Some(self.apply_moderation_restore(&action, now).await)
            }
            "join_rule_restore" => Some(self.apply_join_rule_restore(&action, now).await?),
            // Older versions queued an unmute after removal failed.
            "raid_restore" => Some(PermissionActionResult::Cancelled),
            _ => None,
        };
        if let Some(outcome) = restoration {
            if self.db.finish_permission_action(id, action.attempts, outcome).await?
                && outcome == PermissionActionResult::Succeeded
                && action.kind == "join_rule_restore"
                && restriction_after(Some(&action.payload), now)
                    .is_none_or(|(permissions, _)| permissions.can_send_messages)
                && let Err(error) = self.db.confirm_review_restore(&action, self.clock.unix_seconds()).await
            {
                tracing::warn!(%error, "could not confirm pending review feedback");
            }
            return Ok(());
        }
        let mut payload: PermissionPayload = match serde_json::from_str(&action.payload) {
            Ok(payload) => payload,
            Err(error) => {
                tracing::error!(id, %error, "invalid stored permission action");
                self.db
                    .finish_permission_action(id, action.attempts, PermissionActionResult::Failed)
                    .await?;
                return Ok(());
            }
        };
        let raid_lift = matches!(action.kind.as_str(), "raid_lift" | "raid_moderation_hold");
        let expected_status = if raid_lift { "expired" } else { "passed" };
        let Some(session) = self
            .db
            .last_session(action.chat_id, action.user_id)
            .await?
            .filter(|session| session.sid == payload.sid && session.status == expected_status)
        else {
            if self
                .db
                .finish_permission_action(id, action.attempts, PermissionActionResult::Cancelled)
                .await?
                && !raid_lift
                && let Some(session) = self
                    .db
                    .get_session(&payload.sid)
                    .await?
                    .filter(|s| s.status == "passed")
            {
                self.delete_prompt(&session).await;
            }
            return Ok(());
        };
        let now = self.clock.unix_seconds();
        let active_mute = self
            .db
            .moderation_mute(action.chat_id, action.user_id)
            .await?
            .map(|(until, _)| until)
            .filter(|&until| until > now);
        if let Some(until) = active_mute {
            if !matches!(action.kind.as_str(), "moderation_hold" | "raid_moderation_hold") {
                if self
                    .db
                    .finish_permission_action(id, action.attempts, PermissionActionResult::Cancelled)
                    .await?
                    && !raid_lift
                {
                    self.delete_prompt(&session).await;
                }
                return Ok(());
            }
            payload.permissions = NO_PERMISSIONS;
            payload.until_date = Some(until);
        }
        if let Some(due_at) = payload
            .until_date
            .filter(|until| (1..TELEGRAM_MIN_UNTIL_SECS).contains(&until.saturating_sub(now)))
        {
            // Telegram would make this short restriction permanent. Keep the
            // existing mute until the intended finite restriction expires.
            self.db
                .finish_permission_action(id, action.attempts, PermissionActionResult::Deferred { due_at })
                .await?;
            return Ok(());
        }
        match apply_permission(&self.bot, action.chat_id, action.user_id, &payload, now).await {
            Ok(true) => {
                if self
                    .db
                    .finish_permission_action(id, action.attempts, PermissionActionResult::Succeeded)
                    .await?
                {
                    if raid_lift {
                        tracing::info!(
                            chat_id = session.chat_id,
                            user_id = session.user_id,
                            sid = sid_prefix(&session.sid),
                            "raid removal refused; verification mute lifted"
                        );
                    } else {
                        if payload.admin.is_some() && profile::review_binding(&session).is_some() {
                            self.capture_gate(&session, now, Event::Verified).await;
                            self.capture_gate(&session, now, Event::Reverse { min_age: 0 }).await;
                        }
                        self.announce_direct_pass(&session, &payload).await;
                    }
                }
                return Ok(());
            }
            Ok(false) => tracing::warn!(id, kind = action.kind, "Telegram declined a permission action"),
            Err(error) => tracing::warn!(id, kind = action.kind, %error, "Telegram permission action failed"),
        }
        if let Some(delay) = retry_delay(action.attempts) {
            let due_at = self.clock.unix_seconds().saturating_add(delay);
            let due_at = active_mute.map_or(due_at, |until| due_at.min(until));
            self.db
                .finish_permission_action(id, action.attempts, PermissionActionResult::Retry { due_at })
                .await?;
        } else if let Some(due_at) = active_mute {
            // A failed reapplication can leave the verification mute in place. The
            // same action must still restore the baseline at the moderation deadline.
            self.db
                .finish_permission_action(id, action.attempts, PermissionActionResult::Deferred { due_at })
                .await?;
        } else if self
            .db
            .finish_permission_action(id, action.attempts, PermissionActionResult::Failed)
            .await?
        {
            tracing::error!(
                id,
                chat_id = session.chat_id,
                user_id = session.user_id,
                "permission action exhausted retries"
            );
            if !raid_lift {
                self.delete_prompt(&session).await;
                let user_link = texts::mention(session.user_id, &session.user_name);
                let locale = self.settings.group_language_for(session.chat_id);
                self.notice(session.chat_id, &texts::lift_failed_in(locale, &user_link), 3600)
                    .await;
            }
        }
        Ok(())
    }

    // The dispatcher holds the same member lock for card actions and verification.
    pub(crate) async fn mute_for_moderation(
        &self,
        case_id: i64,
        chat_id: i64,
        user_id: i64,
        seconds: i64,
    ) -> Result<bool, DbError> {
        if self.db.active_session(chat_id, user_id).await?.is_some()
            || self.db.has_pending_join_rule_ban(chat_id, user_id).await?
        {
            return Ok(false);
        }
        let Some(member) = safe(self.bot.get_chat_member(chat_id, user_id), "read moderation member").await else {
            return Ok(false);
        };
        if member.user.id != user_id || !matches!(member.status.as_str(), "member" | "restricted") {
            return Ok(false);
        }
        let now = self.clock.unix_seconds();
        let until = now.saturating_add(seconds);
        let restore = match self.db.moderation_mute(chat_id, user_id).await? {
            Some((muted_until, restore))
                if muted_until > now && is_our_mute(&member) && member.until_date == Some(muted_until) =>
            {
                restore
            }
            _ => self.snapshot_before_moderation(chat_id, user_id, &member).await?,
        };
        let muted = safe(
            self.bot
                .restrict_chat_member(chat_id, user_id, &NO_PERMISSIONS, Some(until)),
            "moderation mute",
        )
        .await
        .unwrap_or(false);
        if muted {
            let cancelled = self
                .db
                .record_moderation_mute(chat_id, user_id, case_id, now, until, restore)
                .await?;
            self.delete_cancelled_prompts(cancelled).await?;
        }
        Ok(muted)
    }

    async fn snapshot_before_moderation(
        &self,
        chat_id: i64,
        user_id: i64,
        member: &ChatMember,
    ) -> Result<Option<String>, DbError> {
        if is_verification_mute(member)
            && let Some(previous) = self.db.last_session(chat_id, user_id).await?
            && matches!(previous.status.as_str(), "passed" | "expired")
            && previous.kind == "direct"
            && self
                .db
                .verification_action_unapplied(chat_id, user_id, &previous.sid)
                .await?
        {
            return Ok(previous.restore_perms);
        }
        Ok(restriction_snapshot(member))
    }

    pub(crate) async fn restore_moderation_mute(
        &self,
        case_id: i64,
        chat_id: i64,
        user_id: i64,
        after_unban: bool,
    ) -> Result<(), DbError> {
        if let Some(id) = self
            .db
            .enqueue_moderation_restore(
                chat_id,
                user_id,
                (!after_unban).then_some(case_id),
                self.clock.unix_seconds(),
            )
            .await?
        {
            self.apply_pending_permission(id).await?;
        }
        Ok(())
    }

    async fn apply_moderation_restore(&self, action: &PermissionAction, now: i64) -> PermissionActionResult {
        use PermissionActionResult::{Cancelled, Deferred, Failed, Retry, Succeeded};
        let Ok(payload) = serde_json::from_str::<ModerationRestore>(&action.payload) else {
            tracing::error!(id = action.id, "invalid stored moderation restoration");
            return Failed;
        };
        let retry = || match retry_delay(action.attempts) {
            Some(delay) => Retry {
                due_at: self.clock.unix_seconds().saturating_add(delay),
            },
            None => {
                tracing::error!(id = action.id, "moderation restoration exhausted retries");
                Failed
            }
        };
        let Some(member) = safe(
            self.bot.get_chat_member(action.chat_id, action.user_id),
            "check moderation mute",
        )
        .await
        else {
            return retry();
        };
        let own_mute = member.is_member && is_our_mute(&member) && member.until_date == Some(payload.muted_until);
        let released = (payload.after_unban || action.kind == "moderation_expiry_restore") && member.status == "member";
        if member.user.id != action.user_id || !(own_mute || released) {
            return Cancelled;
        }
        let previous = restriction_after(payload.restore.as_deref(), now);
        if released && previous.is_none() {
            return Succeeded;
        }
        let (permissions, until) = previous.unwrap_or((ALL_PERMISSIONS, None));
        if let Some(due_at) = until.filter(|until| (1..TELEGRAM_MIN_UNTIL_SECS).contains(&until.saturating_sub(now))) {
            return Deferred { due_at };
        }
        match safe(
            self.bot
                .restrict_chat_member(action.chat_id, action.user_id, &permissions, until),
            "restore moderation permissions",
        )
        .await
        {
            Some(true) => Succeeded,
            _ => retry(),
        }
    }

    async fn announce_direct_pass(&self, session: &Session, payload: &PermissionPayload) {
        self.delete_prompt(session).await;
        let user_link = texts::mention(session.user_id, &session.user_name);
        let locale = self.settings.group_language_for(session.chat_id);
        let text = if let Some(admin) = &payload.admin {
            texts::admin_passed_notice_in(locale, &texts::mention(admin.id, &admin.name), &user_link)
        } else {
            texts::passed_notice_in(locale, &user_link)
        };
        self.notice(session.chat_id, &text, NOTICE_TTL).await;
        if let Some(chat_id) = session.user_chat_id.filter(|id| *id != 0) {
            let text = texts::private_passed_in(locale, &session.chat_title);
            safe(
                self.bot.send_message(chat_id, &text, SendMessageOptions::default()),
                "pass DM",
            )
            .await;
        }
        tracing::info!(
            chat_id = session.chat_id,
            user_id = session.user_id,
            sid = sid_prefix(&session.sid),
            "verification passed and permissions applied"
        );
    }

    pub async fn finalize_fail(
        &self,
        session: &Session,
        reason: &str,
        flags: Option<&[String]>,
        expired: bool,
        admin: Option<&User>,
    ) -> Result<i64, DbError> {
        self.fail_session(session, reason, flags, expired, admin, !expired)
            .await
    }

    async fn fail_session(
        &self,
        session: &Session,
        reason: &str,
        flags: Option<&[String]>,
        expired: bool,
        admin: Option<&User>,
        deliberate_rejection: bool,
    ) -> Result<i64, DbError> {
        let _guard = self.user_lock(session.chat_id, session.user_id).await;
        let Some(session) = self.db.get_session(&session.sid).await?.filter(Session::active) else {
            return Ok(0);
        };
        if session.profile_review() {
            return Ok(0);
        }
        self.finalize_fail_locked(&session, reason, flags, expired, admin, deliberate_rejection)
            .await
    }

    fn cap_healthy_whole_window(&self, session: &Session, now: i64) -> bool {
        self.cap_health
            .lock()
            .expect("cap health lock poisoned")
            .healthy_whole_window(&session.sid, session.created_at, now)
    }

    async fn eligible_for_unstarted_strike(&self, session: &Session, now: i64, healthy: bool) -> Result<bool, DbError> {
        let delivered = prompt_delivered_in_time(session);
        let started = session.user_chat_id.is_some() || session.page_token_hash.is_some();
        let raid_overlap =
            delivered && !started && healthy && self.db.raid_overlaps(session.chat_id, session.created_at, now).await?;
        Ok(unstarted_strike(delivered, started, healthy, raid_overlap))
    }

    async fn enqueue_raid_removal_lift(&self, session: &Session, now: i64) -> Result<i64, DbError> {
        let (kind, permissions, until_date) = if let Some((until, restore)) =
            self.db.moderation_mute(session.chat_id, session.user_id).await?
            && until > now
        {
            let (permissions, until_date) =
                restriction_after(restore.as_deref(), now).unwrap_or((ALL_PERMISSIONS, None));
            ("raid_moderation_hold", permissions, until_date)
        } else {
            let (permissions, until_date) =
                restriction_after(session.restore_perms.as_deref(), now).unwrap_or((ALL_PERMISSIONS, None));
            ("raid_lift", permissions, until_date)
        };
        let payload = PermissionPayload {
            sid: session.sid.clone(),
            permissions,
            until_date,
            admin: None,
        };
        let payload = serde_json::to_string(&payload).expect("permission payload consists of primitive types");
        self.db
            .enqueue_permission_action(session.chat_id, session.user_id, kind, &payload, now)
            .await
    }

    async fn finalize_fail_locked(
        &self,
        session: &Session,
        reason: &str,
        flags: Option<&[String]>,
        expired: bool,
        admin: Option<&User>,
        deliberate_rejection: bool,
    ) -> Result<i64, DbError> {
        let now = self.clock.unix_seconds();
        let status = if expired { "expired" } else { "failed" };
        let transition = Transition {
            flags,
            ..transition_at(status, now, reason)
        };
        let second_strike = if session.kind == "direct" {
            let timeout = expired && reason == "timeout";
            let raid_chat = self.raid_chat(session.chat_id);
            let _settlement = raid_chat.settlement.read().await;
            let mut activity = raid_chat.joins.lock().await;
            if timeout && self.waits_for_raid_removal(session).await? {
                // The raid sweep owns removal retries, including after the gate deadline.
                return Ok(0);
            }
            let healthy_timeout = timeout && session.expires_at <= now && self.cap_healthy_whole_window(session, now);
            let repeat = if healthy_timeout
                && flags.is_none()
                && admin.is_none()
                && !session.raid_removal_pending()
                && self
                    .eligible_for_unstarted_strike(session, now, healthy_timeout)
                    .await?
            {
                let Some(repeat) = self.db.expire_with_gate_strike(&session.sid, now).await? else {
                    return Ok(0);
                };
                repeat
            } else {
                if !self.db.transition(&session.sid, transition).await? {
                    return Ok(0);
                }
                false
            };
            if healthy_timeout || deliberate_rejection {
                activity.record_outcome(session, now, false);
            }
            repeat
        } else {
            if !self.db.transition(&session.sid, transition).await? {
                return Ok(0);
            }
            false
        };
        // Failure to deliver the prompt, or an expiring raid-pending session, must not count against the member.
        let no_prompt = session.kind == "direct" && session.prompt_message_id.unwrap_or(0) == 0;
        let raid_pending_expiry = session.kind == "direct" && expired && session.raid_removal_pending();
        let uncounted = no_prompt || raid_pending_expiry;
        let permanent_admin = admin.filter(|_| session.kind == "direct" && !expired);
        let permanent = permanent_admin.is_some() || second_strike;
        let previous = self
            .db
            .failures_since(session.chat_id, session.user_id, now.saturating_sub(FAILURE_WINDOW))
            .await?;
        let ban = if permanent {
            0
        } else {
            fail_ban_seconds(if uncounted { 0 } else { previous })
        };
        if !uncounted {
            self.db.add_failure(session.chat_id, session.user_id, now).await?;
        }
        if session.kind == "direct" {
            let target = if permanent_admin.is_some() {
                self.bot
                    .get_chat_member(session.chat_id, session.user_id)
                    .await
                    .ok()
                    .filter(|member| member.user.id == session.user_id)
            } else {
                None
            };
            let admin_kick = !expired
                && learner_features::enabled(&self.settings, session.chat_id)
                && admin.is_some_and(|actor| {
                    !actor.is_bot && actor.id > 0 && actor.id != self.bot.id && actor.id != session.user_id
                })
                && target.as_ref().is_some_and(|member| {
                    !member.user.is_bot
                        && (member.status == "member" || (member.status == "restricted" && member.is_member))
                });
            let until = (!permanent).then(|| now.saturating_add(ban));
            let banned = safe(
                self.bot.ban_chat_member(session.chat_id, session.user_id, until),
                if permanent { "permanent ban" } else { "temporary ban" },
            )
            .await;
            if banned == Some(true) {
                let event = if admin_kick {
                    Event::Outcome("admin_kick")
                } else {
                    Event::Action { freeze: true }
                };
                self.capture_gate(session, now, event).await;
                if permanent {
                    let name = target
                        .as_ref()
                        .map(|member| user_name(&member.user))
                        .filter(|name| !name.is_empty());
                    let username = target.as_ref().and_then(|member| member.user.username.as_deref());
                    if let Err(error) = self
                        .db
                        .record_ban(
                            session.chat_id,
                            session.user_id,
                            name.as_deref().unwrap_or(&session.user_name),
                            username,
                            now,
                            permanent_admin.map(|admin| admin.id),
                        )
                        .await
                    {
                        tracing::warn!(
                            chat_id = session.chat_id,
                            user_id = session.user_id,
                            %error,
                            "gate ban record failed"
                        );
                    }
                }
            }
            if second_strike && banned == Some(false) {
                tracing::warn!(sid = sid_prefix(&session.sid), "Telegram declined second-strike ban");
            }
            let posted = self
                .db
                .user_messages(
                    session.chat_id,
                    session.user_id,
                    session.created_at.saturating_sub(120),
                    100,
                )
                .await?;
            if !posted.is_empty() {
                safe(
                    self.bot.delete_messages(session.chat_id, &posted),
                    "purge pending posts",
                )
                .await;
                self.db.forget_messages(session.chat_id, &posted).await?;
            }
            self.delete_prompt(session).await;
            if raid_pending_expiry && banned != Some(true) {
                let id = self.enqueue_raid_removal_lift(session, now).await?;
                self.apply_pending_permission(id).await?;
                if let Some(chat) = self.settings.admin_chat_id.filter(|&chat| chat != 0) {
                    let identity = texts::CardIdentity::new(
                        session.chat_id,
                        &session.chat_title,
                        session.user_id,
                        &session.user_name,
                    );
                    let text = texts::raid_removal_review(&identity);
                    safe(
                        self.bot.send_message(chat, &text, SendMessageOptions::default()),
                        "raid removal failed notice",
                    )
                    .await;
                }
            }
            let suppressed = (expired || second_strike) && self.db.active_raid(session.chat_id).await?.is_some();
            if ((!permanent && !raid_pending_expiry) || banned == Some(true)) && !suppressed {
                let user_link = texts::mention(session.user_id, &session.user_name);
                let locale = self.settings.group_language_for(session.chat_id);
                let text = if let Some(admin) = permanent_admin {
                    texts::admin_kicked_notice_in(locale, &texts::mention(admin.id, &user_name(admin)), &user_link)
                } else if second_strike {
                    texts::second_strike_notice_in(locale, &user_link)
                } else if expired {
                    texts::expired_notice_in(locale, &user_link, ban)
                } else {
                    texts::failed_notice_in(locale, &user_link, ban)
                };
                self.notice(session.chat_id, &text, NOTICE_TTL).await;
            }
        }
        if admin.is_none()
            && let Some(chat_id) = session.user_chat_id.filter(|id| *id != 0)
        {
            let locale = self.settings.group_language_for(session.chat_id);
            let text = texts::private_failed_in(locale, &session.chat_title, ban);
            safe(
                self.bot.send_message(chat_id, &text, SendMessageOptions::default()),
                "fail DM",
            )
            .await;
        }
        if session.kind != "direct" {
            self.decline_request(session.chat_id, session.user_id, guard_query(session))
                .await;
        }
        tracing::info!(
            chat_id = session.chat_id,
            user_id = session.user_id,
            sid = sid_prefix(&session.sid),
            status,
            reason,
            ban,
            permanent,
            "verification ended"
        );
        Ok(ban)
    }

    async fn decline_request(&self, chat_id: i64, user_id: i64, query_id: Option<&str>) {
        if let Some(query_id) = query_id.filter(|id| !id.is_empty()) {
            safe(
                self.bot
                    .answer_chat_join_request_query(query_id, JoinRequestResult::Decline),
                "guard decline",
            )
            .await;
        } else {
            safe(self.bot.decline_chat_join_request(chat_id, user_id), "decline request").await;
        }
    }

    async fn delete_prompt(&self, session: &Session) {
        if let Some(prompt) = session.prompt_message_id.filter(|id| *id != 0) {
            safe(self.bot.delete_message(session.chat_id, prompt), "delete prompt").await;
        }
    }

    async fn cancel_pending_permissions(&self, chat_id: i64, user_id: i64, through: i64) -> Result<(), DbError> {
        let cancelled = self.db.cancel_pending_permissions(chat_id, user_id, through).await?;
        self.delete_cancelled_prompts(cancelled).await
    }

    async fn delete_cancelled_prompts(&self, cancelled: Vec<String>) -> Result<(), DbError> {
        for sid in cancelled {
            if let Some(session) = self.db.get_session(&sid).await?.filter(|s| s.status == "passed") {
                self.delete_prompt(&session).await;
            }
        }
        Ok(())
    }

    async fn to_review(
        &self,
        session: &Session,
        reason: &str,
        flags: &[String],
        manual: bool,
    ) -> Result<ReviewClaim, DbError> {
        let claim = self
            .db
            .begin_review(
                &session.sid,
                ReviewRequest {
                    reason,
                    flags,
                    now: self.clock.unix_seconds(),
                    manual,
                    limit: self.settings.review_cards_per_chat_per_10min,
                    timeout: self.settings.review_timeout,
                },
            )
            .await?;
        if claim != ReviewClaim::Started {
            return Ok(claim);
        }
        if session.kind == "direct" {
            let locale = self.settings.group_language_for(session.chat_id);
            let text = texts::join_prompt_review_in(locale, &texts::mention(session.user_id, &session.user_name));
            let markup = self.prompt_markup(locale, locale, &session.sid, false);
            if let Some(prompt) = session.prompt_message_id.filter(|id| *id != 0)
                && safe(
                    self.bot
                        .edit_message_text(session.chat_id, prompt, &text, Some(&markup)),
                    "edit prompt",
                )
                .await
                .is_some()
            {
                return Ok(claim);
            }
            if let Some(message) = safe(
                self.bot.send_message(session.chat_id, &text, prompt_options(&markup)),
                "review prompt",
            )
            .await
            {
                self.db.set_prompt(&session.sid, message.message_id).await?;
            }
        } else {
            if let Some(query_id) = guard_query(session) {
                safe(
                    self.bot
                        .answer_chat_join_request_query(query_id, JoinRequestResult::Queue),
                    "guard queue",
                )
                .await;
            }
            tracing::info!(
                chat_id = session.chat_id,
                user_id = session.user_id,
                reason,
                "join request handed to admins"
            );
        }
        Ok(claim)
    }

    async fn gate_moderator(&self, chat: i64, admin: &User) -> bool {
        admin.id > 0
            && !admin.is_bot
            && admin.id != self.bot.id
            && self.bot.get_chat_member(chat, admin.id).await.is_ok_and(|member| {
                member.user.id == admin.id
                    && !member.user.is_bot
                    && (member.status == "creator" || (member.status == "administrator" && member.can_restrict_members))
            })
    }

    pub async fn admin_action(&self, sid: &str, admin: &User, approve: bool) -> Result<&'static str, DbError> {
        let Some(session) = self
            .db
            .get_session(sid)
            .await?
            .filter(|s| s.active() && !s.profile_review())
        else {
            return Ok(texts::SESSION_GONE);
        };
        if !self.gate_moderator(session.chat_id, admin).await {
            return Ok(texts::group(self.settings.group_language_for(session.chat_id)).admin_only);
        }
        if approve {
            if !self.finalize_pass(&session, None, Some(admin)).await? {
                return Ok(texts::SESSION_GONE);
            }
        } else {
            self.finalize_fail(&session, &format!("admin:{}", admin.id), None, false, Some(admin))
                .await?;
        }
        Ok(texts::DONE)
    }

    pub async fn cancel_for_departure(&self, chat_id: i64, user_id: i64) -> Result<(), DbError> {
        if let Some(session) = self
            .db
            .active_session(chat_id, user_id)
            .await?
            .filter(|session| session.kind == "direct")
        {
            let now = self.clock.unix_seconds();
            if self
                .db
                .transition(&session.sid, transition_at("cancelled", now, "left"))
                .await?
            {
                if !session.raid_removal_pending() {
                    self.db.add_failure(chat_id, user_id, now).await?;
                }
                self.delete_prompt(&session).await;
            }
        }
        Ok(())
    }

    pub async fn sweep_once(&self) -> Result<usize, DbError> {
        let now = self.clock.unix_seconds();
        self.avatar_reviews
            .lock()
            .expect("avatar reviews lock poisoned")
            .retain(|_, card| card.fresh(now, self.settings.review_timeout));
        if let Err(error) = self.sweep_pending_join_rule_bans().await {
            tracing::warn!(%error, "could not sweep pending join rule bans");
        }
        self.sweep_raids().await?;
        let due = self.db.due_sessions(self.clock.unix_seconds()).await?;
        for session in &due {
            if let Err(error) = self.expire_if_due(session).await {
                tracing::error!(sid = sid_prefix(&session.sid), %error, "verification timeout handling failed");
            }
        }
        self.sweep_raid_triggers().await?;
        for action in self.db.due_permission_actions(self.clock.unix_seconds()).await? {
            let _guard = self.user_lock(action.chat_id, action.user_id).await;
            if let Err(error) = self.apply_pending_permission(action.id).await {
                tracing::error!(id = action.id, %error, "permission retry could not be recorded");
            }
        }
        self.sweep_join_rule_holdout_reviews().await?;
        self.sweep_join_rule_notices().await?;
        Ok(due.len())
    }

    async fn expire_if_due(&self, session: &Session) -> Result<(), DbError> {
        let _guard = self.user_lock(session.chat_id, session.user_id).await;
        if session.status == profile::PENDING {
            return self.reconcile_profile_ban(session).await;
        }
        if let Some(session) = self.db.get_session(&session.sid).await?.filter(Session::active)
            && session.expires_at <= self.clock.unix_seconds()
        {
            if session.profile_review() {
                return self.expire_profile_review(&session).await;
            }
            self.finalize_fail_locked(&session, "timeout", None, true, None, false)
                .await?;
        }
        Ok(())
    }

    pub async fn run_sweeper(&self, interval: Duration) {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            tokio::join!(
                self.sweep_loop(interval),
                self.cap_probe_loop(interval),
                self.learner_card_loop(interval),
                trim_memory_loop()
            );
        }
        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        {
            tokio::join!(
                self.sweep_loop(interval),
                self.cap_probe_loop(interval),
                self.learner_card_loop(interval)
            );
        }
    }

    async fn learner_card_loop(&self, interval: Duration) {
        loop {
            crate::bot::flush_learner_reviews(self, &self.bot, &self.db, &self.settings, self.clock.as_ref(), None)
                .await;
            tokio::time::sleep(interval).await;
        }
    }

    async fn sweep_loop(&self, interval: Duration) {
        let mut last_prune: Option<Instant> = None;
        loop {
            match self.sweep_once().await {
                Ok(_) if last_prune.is_none_or(|last| last.elapsed() > PRUNE_INTERVAL) => {
                    let now = self.clock.unix_seconds();
                    match self.db.prune(now).await {
                        Ok(()) => last_prune = Some(Instant::now()),
                        Err(error) => tracing::error!(%error, "verification prune failed"),
                    }
                    if !self.settings.learner_on && self.settings.join_rules != crate::config::JoinRulesMode::Off {
                        // Existing active rules can still enforce when learning is disabled.
                        crate::learner::check_join_rule_lifecycle(&self.settings, &self.db, &self.bot, now, false)
                            .await;
                    }
                }
                Ok(_) => {}
                Err(error) => tracing::error!(%error, "verification sweeper failed"),
            }
            tokio::time::sleep(interval).await;
        }
    }

    async fn cap_probe_loop(&self, interval: Duration) {
        loop {
            self.probe_cap_health().await;
            tokio::time::sleep(interval).await;
        }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
async fn trim_memory_loop() {
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> std::ffi::c_int;
    }

    let period = Duration::from_secs(300);
    let mut ticks = tokio::time::interval_at(Instant::now() + period, period);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        // SAFETY: glibc provides this thread-safe function. The argument is a
        // size in bytes, and zero requests a trim with no padding.
        unsafe { malloc_trim(0) };
    }
}

fn guard_query(session: &Session) -> Option<&str> {
    session
        .query_id
        .as_deref()
        .filter(|id| session.kind == "guard" && !id.is_empty())
}

fn encode_env(mut env: ClientEnv) -> Option<String> {
    for value in [&mut env.platform, &mut env.version, &mut env.ua, &mut env.ancestor]
        .into_iter()
        .flatten()
    {
        if let Some((index, _)) = value.char_indices().nth(200) {
            value.truncate(index);
        }
    }
    serde_json::to_string(&env).ok()
}

async fn safe<T>(operation: impl Future<Output = Result<T, TgError>>, what: &'static str) -> Option<T> {
    match operation.await {
        Ok(result) => Some(result),
        Err(error) => {
            tracing::warn!(what, %error, "Telegram operation failed");
            None
        }
    }
}

fn button(text: &str, action: ButtonAction) -> InlineKeyboardButton {
    InlineKeyboardButton {
        text: text.to_owned(),
        action,
    }
}

fn sid_prefix(sid: &str) -> &str {
    &sid[..sid.char_indices().nth(6).map_or(sid.len(), |(index, _)| index)]
}

fn prompt_options(markup: &InlineKeyboardMarkup) -> SendMessageOptions<'_> {
    SendMessageOptions {
        reply_markup: Some(markup),
        ..SendMessageOptions::default()
    }
}

fn prompt_delivered_in_time(session: &Session) -> bool {
    session.prompt_message_id.is_some_and(|id| id != 0)
        && session
            .prompt_at
            .is_some_and(|at| (0..=PROMPT_DELIVERY_WINDOW).contains(&at.saturating_sub(session.created_at)))
}

fn transition_at<'a>(status: &'a str, now: i64, reason: &'a str) -> Transition<'a> {
    Transition {
        now: Some(now),
        reason: Some(reason),
        ..Transition::to(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_language_counter_tracks_present_and_total() {
        let counter = JoinLanguageCounter::default();
        assert_eq!(counter.snapshot(), (0, 0));
        counter.record(true);
        counter.record(false);
        counter.record(true);
        assert_eq!(counter.snapshot(), (2, 3));
    }

    #[test]
    fn normalize_language_code_trims_and_ignores_blank() {
        assert_eq!(normalize_language_code(None), None);
        assert_eq!(normalize_language_code(Some("")), None);
        assert_eq!(normalize_language_code(Some("  \t\n ")), None);
        assert_eq!(normalize_language_code(Some(" ja-JP ")), Some("ja-JP"));
    }

    #[test]
    fn resolve_private_locale_uses_code_or_fallback_group() {
        assert_eq!(resolve_private_locale(Some("ja"), Locale::ZhTw), Locale::Ja);
        assert_eq!(resolve_private_locale(Some("zh"), Locale::ZhCn), Locale::ZhCn);
        assert_eq!(resolve_private_locale(Some("fr"), Locale::ZhTw), Locale::En);
        assert_eq!(resolve_private_locale(Some("   "), Locale::Ja), Locale::Ja);
        assert_eq!(resolve_private_locale(None, Locale::Ru), Locale::Ru);
    }
}
