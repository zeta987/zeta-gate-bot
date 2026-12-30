//! Post-join moderation: score revisions and record decisions for the bot to apply.

mod decision;
mod media;
pub(crate) mod profile_pointer;
mod teaching;

pub use self::decision::{Action, decide, decide_with};
pub(crate) use self::teaching::{caution as manual_caution, is_command as is_teaching_command};

use std::borrow::Cow;
use std::collections::HashSet;
use std::future::{Future, ready};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::config::{LlmMode, LlmProvider, ModerationMode, Settings};
use crate::db::learner::{HitStamp, ReviewDraft};
use crate::db::moderation::{Case, MemberMeta, REVISION_RETENTION, Revision};
use crate::db::registry::RegistrySignal;
use crate::db::{Db, DbError};
use crate::gate::verifier::digest;
use crate::judge::{Judge, JudgeInput, JudgeOutcome};
use crate::model::Authored;
use crate::spam::{
    self, Analysis, CampaignEvidence, ConfirmationMatches, Context, DestKind, Destination, Prepared, Reason,
    RegistryAsset, RegistrySnapshot, Tenure,
};
use crate::teaching::Matcher;
use crate::tg::{extract, types::Message};

use self::decision::{apply_judgment, body_edit_fingerprint, cap_action, judge_eligible, young};

const DAY: i64 = 86_400;
pub(crate) const BAN_FLOOR: f32 = 0.98;

#[derive(Clone, Copy)]
enum JudgeView {
    Text,
    Carrier,
    CentralReview,
    Seller(i64),
}

/// A permanent action also needs independent local evidence and per-chat opt-in.
pub(crate) fn strong_decision(settings: &Settings, outcome: &JudgeOutcome) -> bool {
    matches!(outcome, JudgeOutcome::Verdict { provider, p_spam }
        if provider == crate::judge::gemini::NAME
            && (settings.llm_delete_threshold.max(BAN_FLOOR)..=1.0).contains(p_spam))
}

/// Private learning data for a flagged revision.
#[derive(Serialize, Deserialize)]
pub struct RevisionSnapshot {
    pub norm: String,
    pub original: Option<String>,
    pub variants: Vec<Vec<u64>>,
    #[serde(default)]
    pub allowlist: HashSet<String>,
    /// Telegram metadata for explicit admin learning from a pure contact card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_user_id: Option<i64>,
    /// The part of a carrier revision that also exists in HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carrier_context: Option<CarrierContext>,
}

#[derive(Serialize, Deserialize)]
pub struct CarrierContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(default)]
    score: f32,
    judge_text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reasons: Vec<Reason>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    carrier_destinations: Vec<Destination>,
}

impl RevisionSnapshot {
    pub(crate) fn body_variants(&self, destinations: &[Destination]) -> Vec<Vec<u64>> {
        if self.carrier_context.is_some() {
            return Vec::new();
        }
        spam::body_variants(self.original.as_deref().unwrap_or(&self.norm), destinations)
    }

    fn capture(
        value: &Prepared,
        allowlist: HashSet<String>,
        contact_user_id: Option<i64>,
        carrier_context: Option<CarrierContext>,
    ) -> Self {
        Self {
            original: (value.original != value.norm).then(|| value.original.clone()),
            norm: value.norm.clone(),
            variants: spam::fingerprint_variants(value),
            allowlist,
            contact_user_id,
            carrier_context,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct CleanSnapshot {
    categories: Vec<String>,
    // Already-retained destination values that are excluded from later manual learning.
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    allowlist: HashSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    carrier_context: Option<CarrierContext>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredSnapshot {
    Flagged(RevisionSnapshot),
    Clean(CleanSnapshot),
}

impl StoredSnapshot {
    fn carrier_context(&self) -> Option<&CarrierContext> {
        match self {
            Self::Flagged(snapshot) => snapshot.carrier_context.as_ref(),
            Self::Clean(snapshot) => snapshot.carrier_context.as_ref(),
        }
    }

    fn head_judge_text(&self) -> Option<&str> {
        match self.carrier_context() {
            Some(context) => context.judge_text.as_deref(),
            None => match self {
                Self::Flagged(snapshot) => Some(&snapshot.norm),
                Self::Clean(_) => None,
            },
        }
    }
}

#[derive(Clone)]
pub struct Moderation {
    db: Db,
    settings: Arc<Settings>,
    pub(crate) judge: Option<Arc<dyn Judge>>,
    pub(crate) kick_history: crate::kick_history::History,
    media_slots: Arc<tokio::sync::Semaphore>,
    bot_id: Option<i64>,
    learner_enabled: bool,
    pub(crate) profile_queue: Option<Arc<crate::learner_features::ProfileQueue>>,
    profile_lookup: Option<(crate::tg::Bot, profile_pointer::ProfileLookup)>,
}

pub struct Observed {
    pub case: Case,
    pub action: Action,
    pub enforced: bool,
    pub tenure: Tenure,
    pub edit_age_secs: Option<i64>,
    pub(crate) profile_candidate: Option<profile_pointer::ProfileCandidate>,
}

#[derive(Deserialize, Serialize)]
struct ProfileObservation {
    is_premium: bool,
    bio_has_destination: Option<bool>,
    handle_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test_channel_digest: Option<String>,
    #[serde(default)]
    clean_before_pointer: bool,
}

#[derive(Serialize)]
struct Snapshot<'a, T> {
    #[serde(flatten)]
    message: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile_pointer: Option<ProfileObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    media_hmac: Option<&'a str>,
}

#[derive(Deserialize)]
struct ProfileMarker {
    profile_pointer: Option<ProfileObservation>,
}

fn profile_handle_digest(chat_id: i64, message_id: i64, revision: i64, handle: &str) -> String {
    digest(&format!("profile:{chat_id}:{message_id}:{revision}:{handle}"))
}

fn profile_test_channel_digest(chat: i64, message: i64, revision: i64, channel: i64, handle: &str) -> String {
    digest(&format!("profile-test:{chat}:{message}:{revision}:{channel}:{handle}"))
}

#[derive(Clone, Copy)]
pub(crate) struct KickReply<'a> {
    pub(crate) id: i64,
    pub(crate) message: Option<&'a Message>,
    pub(crate) unban_epoch: Option<i64>,
}

impl Moderation {
    pub fn new(db: Db, settings: Arc<Settings>) -> Self {
        let learner_enabled = settings.learner_credentials().is_some();
        Self {
            db,
            settings,
            judge: None,
            kick_history: Default::default(),
            media_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            bot_id: None,
            learner_enabled,
            profile_queue: None,
            profile_lookup: None,
        }
    }

    pub(crate) fn with_bot_id(mut self, bot_id: i64) -> Self {
        self.bot_id = Some(bot_id);
        self
    }

    pub fn with_judge(mut self, judge: Arc<dyn Judge>) -> Self {
        self.judge = Some(judge);
        self
    }

    pub(crate) fn with_profile_lookup(mut self, bot: crate::tg::Bot) -> Self {
        self.profile_lookup = Some((bot, profile_pointer::ProfileLookup::default()));
        self
    }

    pub(crate) async fn matches_profile_handle(&self, case: &Case, handle: &str) -> Result<bool, DbError> {
        let valid_handle = (4..=32).contains(&handle.len())
            && handle
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !valid_handle {
            return Ok(false);
        }
        let Some(revision) = self.db.case_revision(case).await? else {
            return Ok(false);
        };
        Ok(serde_json::from_str::<ProfileMarker>(&revision.snapshot)?
            .profile_pointer
            .and_then(|profile| profile.handle_digest)
            .is_some_and(|expected| {
                expected == profile_handle_digest(case.chat_id, case.message_id, case.revision, handle)
            }))
    }

    pub(crate) async fn matches_test_profile_channel(
        &self,
        case: &Case,
        channel: i64,
        handle: &str,
    ) -> Result<bool, DbError> {
        let Some(revision) = self.db.case_revision(case).await? else {
            return Ok(false);
        };
        let expected = profile_test_channel_digest(case.chat_id, case.message_id, case.revision, channel, handle);
        Ok(serde_json::from_str::<ProfileMarker>(&revision.snapshot)?
            .profile_pointer
            .is_some_and(|profile| profile.test_channel_digest.as_ref() == Some(&expected)))
    }

    /// The dispatcher holds the sender lock and performs the administrative and gate checks.
    pub async fn observe(&self, message: &Message, bot_username: &str, now: i64) -> Result<Option<Observed>, DbError> {
        let authored = extract::authored(&message.raw);
        self.observe_authored(message, &authored, false, bot_username, ready(Some(false)), now)
            .await
            .map(|(observed, _)| observed)
    }

    pub(crate) async fn observe_authored(
        &self,
        message: &Message,
        authored: &Authored,
        edited_update: bool,
        bot_username: &str,
        contact_admin_status: impl Future<Output = Option<bool>>,
        now: i64,
    ) -> Result<(Option<Observed>, Option<i64>), DbError> {
        let chat_id = message.chat.id;
        // Privacy, buttons and the downloadable file can change without changing the score digest.
        if self.judge.is_some() {
            self.kick_history.observe(&self.settings, message, now);
        }
        let mode = self.settings.moderation_mode_for(chat_id);
        if message.chat.kind != "supergroup"
            || !self.settings.chat_allowed(chat_id)
            || message.is_automatic_forward
            || message.sender_chat.as_ref().is_some_and(|chat| chat.id == chat_id)
        {
            return Ok((None, None));
        }
        let Some(sender) = message
            .sender_chat
            .as_ref()
            .map(|chat| chat.id)
            .or_else(|| message.from.as_ref().map(|user| user.id))
            .filter(|id| *id != 0)
        else {
            return Ok((None, None));
        };
        let origin = &message.raw["forward_origin"];
        let username = origin["chat"]["username"]
            .as_str()
            .or_else(|| origin["sender_user"]["username"].as_str());
        let prepared = spam::prepare_with_origin(authored, username);
        if mode == ModerationMode::Off {
            // Moderation-off chats have no core revision to attach to.
            let stamp = HitStamp {
                chat: chat_id,
                message: message.message_id,
                revision: 0,
                date: message.edit_date.unwrap_or(message.date),
                digest: &digest(&prepared.norm),
            };
            self.record_learner_hit(stamp, None, &prepared.norm, None, now, || Ok(None))
                .await;
            return Ok((None, None));
        }
        // Only the owner command handler may submit a selected teaching example.
        // Everywhere else these messages still pass through local moderation.
        let carrier = authored.carrier.as_deref();
        let local_only = carrier.is_none() && is_teaching_command(&authored.text);
        let head_authored = carrier.map(|_| extract::head_authored(&message.raw));
        let head = head_authored
            .as_ref()
            .map(|body| spam::prepare_with_origin(body, username));
        let head_view = head.as_ref().unwrap_or(&prepared);
        let profile_sender = self
            .profile_lookup
            .as_ref()
            .filter(|_| self.settings.admin_chat_id.is_some_and(|admin| admin != chat_id))
            .and_then(|_| profile_pointer::eligible_sender(message, authored));
        let (previous, last_number) = self.db.observation_history(chat_id, message.message_id).await?;
        let revision_number = last_number.saturating_add(1);
        let matcher = if carrier.is_none()
            && !authored.has_rich_message
            && message.sender_chat.is_none()
            && message.from.as_ref().is_some_and(|user| user.id > 0 && !user.is_bot)
            && !message.is_service()
        {
            Matcher::load(&self.db, &self.settings, chat_id, now).await
        } else {
            None
        };
        let head_identity = (&head_view.original, &head_view.destinations);
        // The registry folds URL paths and omits fragments. Retain the distinction
        // in the digest for edits to hidden links or quotation boundaries.
        let mut head_digest = if matcher.is_some()
            && authored.entities.iter().any(|e| {
                matches!(
                    e.kind.as_str(),
                    "text_link" | "text_mention" | "blockquote" | "expandable_blockquote" | "code" | "pre"
                )
            }) {
            digest(&serde_json::to_string(&(head_identity, &authored.entities))?)
        } else if profile_sender.is_some() {
            digest(&serde_json::to_string(&(head_identity, "profile_pointer"))?)
        } else {
            digest(&serde_json::to_string(&head_identity)?)
        };
        let body = head_authored.as_ref().unwrap_or(authored);
        let button_urls = || {
            body.button_urls
                .iter()
                .filter(|url| body.via_bot.is_some() && spam::is_button_destination(url))
        };
        // Literal targets can change without changing the registry keys. Preserve the
        // existing digest for destination-free posts, including clean-message credit.
        if !head_view.destinations.is_empty()
            && !local_only
            && self.judge.is_some()
            && self.settings.llm_mode != LlmMode::Off
            && (self.settings.llm_provider == LlmProvider::Gemini
                || self.settings.llm_fallback_provider == Some(LlmProvider::Gemini)
                    && self.settings.gemini_api_key.is_some())
        {
            // The matcher already includes all entities in the digest above.
            let hidden: Vec<_> = body
                .entities
                .iter()
                .filter(|e| {
                    matcher.is_none()
                        && e.kind == "text_link"
                        && e.length > 0
                        && extract::utf16_slice(&body.text, e.offset, e.length).is_some()
                })
                .filter_map(|e| e.url.as_deref().filter(|url| !url.trim().is_empty()))
                .collect();
            let buttons: Vec<_> = button_urls().collect();
            if !hidden.is_empty() || !buttons.is_empty() {
                head_digest = digest(&serde_json::to_string(&(&head_digest, hidden, buttons))?);
            }
        }
        let mut attachment = if carrier.is_none() && authored.has_media {
            self.attachment(message, now, matcher.is_some()).await
        } else {
            None
        };
        let tag = attachment.as_ref().map(|media| media.tag.clone());
        let media_hmac = tag.as_deref();
        if let Some(old) = &previous
            && (message.edit_date.unwrap_or(message.date) < old.edit_date.unwrap_or(old.date)
                || matcher.is_some() && message.edit_date.is_none()
                || old.digest == head_digest
                    && (matcher.is_none() && !self.settings.llm_media_enabled_for(chat_id)
                        || media::same_attachment(&old.snapshot, media_hmac)))
        {
            // Formatting can change without producing a new scored revision.
            if edited_update
                && crate::learner_features::enabled(&self.settings, chat_id)
                && old.digest == head_digest
                && old.sender_chat_id.is_none()
                && old.user_id == Some(sender)
                && old.date == message.date
                && message.date > 0
                && message.sender_chat.is_none()
                && message
                    .from
                    .as_ref()
                    .is_some_and(|user| user.id > 0 && user.raw["is_bot"] == false)
                && !message.is_service()
                && !authored.forwarded
                && message.raw["via_bot"].is_null()
                && message.raw["sender_business_bot"].is_null()
                && let Err(error) = self
                    .db
                    .block_control_edit(chat_id, sender, message.date, message.edit_date.unwrap_or(now))
                    .await
            {
                tracing::warn!(%error, "could not record a formatting edit for control activity");
            }
            return Ok((None, None));
        }
        let contact_admin_status = contact_admin_status.await;
        let joined_at = self
            .db
            .get_member(chat_id, sender)
            .await?
            .and_then(|member| member.joined_at);
        let mut member = self.db.member_meta(chat_id, sender).await?;
        if member.first_seen.is_none() {
            self.db.observe_member(chat_id, sender, now).await?;
            member = self.db.member_meta(chat_id, sender).await?;
        }
        let (tenure, scoring_tenure) = classify(joined_at, &member, now);
        let first_seen_age = member.first_seen.map(|first_seen| now.saturating_sub(first_seen));
        let edit_age_secs = message.edit_date.map(|date| date.saturating_sub(message.date));
        let ctx = Context {
            tenure: scoring_tenure,
            edit_age_secs,
            account_scan_hit: self.db.member_account_flag(chat_id, sender).await?,
        };
        let mut allowlist = allowlist(message.chat.username.as_deref(), bot_username);
        let contact_id = authored.contact_user_id;
        let previous_snapshot = previous
            .as_ref()
            .map(|old| serde_json::from_str::<StoredSnapshot>(&old.snapshot))
            .transpose()?;
        let previous_context = previous_snapshot.as_ref().and_then(StoredSnapshot::carrier_context);
        let previous_head = previous.as_ref().map(|old| (old.lexicon, old.destinations.as_slice()));
        let previous_full = previous_head.map(|(lexicon, head_destinations)| {
            let mut destinations = head_destinations.to_vec();
            if let Some(context) = previous_context {
                destinations.extend_from_slice(&context.carrier_destinations);
            }
            (lexicon, destinations)
        });
        if let Some(id) = contact_id.filter(|&id| self.bot_id == Some(id) || contact_admin_status == Some(true)) {
            allowlist.insert(spam::contact_key(id));
        }
        let mut registry_view = Cow::Borrowed(&prepared);
        if let Some(head) = &head {
            for destination in &head.destinations {
                if !prepared
                    .destinations
                    .iter()
                    .any(|full| full.kind == destination.kind && full.value == destination.value)
                {
                    registry_view.to_mut().destinations.push(destination.clone());
                }
            }
        }
        let preliminary = spam::analyze(&prepared, None, &RegistrySnapshot::default(), &ctx);
        let registry = self
            .db
            .pooled_registry_snapshot(
                chat_id,
                &registry_view,
                allowlist.clone(),
                now,
                (carrier.is_none() && young(tenure) && preliminary.lexicon >= 4.0).then_some(sender),
                &self.settings.shared_confirmation_peers(chat_id),
            )
            .await?;
        let mut floor_confirmations = ConfirmationMatches::default();
        let mut floor_analysis = head
            .as_ref()
            .map(|view| analyze_revision(view, previous_head, &registry, &ctx, &mut floor_confirmations));
        let prior = if carrier.is_some() {
            previous_full
                .as_ref()
                .map(|(lexicon, destinations)| (*lexicon, destinations.as_slice()))
        } else {
            previous_head
        };
        let mut confirmations = ConfirmationMatches::default();
        let mut analysis = analyze_revision(&prepared, prior, &registry, &ctx, &mut confirmations);
        let is_edit = message.edit_date.is_some();
        let previous_was_clean = matches!(previous_snapshot, Some(StoredSnapshot::Clean(_)))
            || previous
                .as_ref()
                .filter(|revision| {
                    revision
                        .reasons
                        .iter()
                        .any(|reason| reason.code == "profile_pointer_review_only")
                })
                .and_then(|revision| {
                    serde_json::from_str::<ProfileMarker>(&revision.snapshot)
                        .ok()?
                        .profile_pointer
                })
                .is_some_and(|profile| profile.clean_before_pointer);
        let body_edit = is_edit
            && carrier.is_none()
            && !authored.has_rich_message
            && previous_was_clean
            && first_seen_age.is_some_and(|age| (0..=REVISION_RETENTION).contains(&age))
            && member
                .first_seen
                .is_some_and(|first_seen| first_seen >= message.date.saturating_sub(120))
            && member.clean_msgs <= 1
            && edit_age_secs.is_some_and(|age| (0..=60).contains(&age))
            && !authored.forwarded
            && authored.via_bot.is_none()
            && message.sender_chat.is_none()
            && !authored.entities.iter().any(|entity| {
                matches!(
                    entity.kind.as_str(),
                    "blockquote" | "expandable_blockquote" | "code" | "pre"
                )
            })
            && !authored
                .text
                .lines()
                .any(|line| line.trim_start().starts_with(['>', '＞']))
            && previous.as_ref().is_some_and(|old| {
                old.revision == 1
                    && old.edit_date.is_none()
                    && old.score < 4.0
                    && registry.confirmed_body_fingerprints.iter().any(|fp| {
                        let min_growth = (4 * (fp.grams.len() + 2)).div_ceil(5).max(20);
                        Some(fp.id) == analysis.fp_confirmed_body
                            && head_view.dense_len.saturating_sub(old.dense_len) >= min_growth
                            && spam::body_edit_text_allowed(&prepared, fp)
                    })
            })
            && !self
                .db
                .has_other_authored_message_or_any_case(chat_id, sender, message.message_id)
                .await?;
        let body_ban = body_edit_fingerprint(&analysis, tenure, body_edit);
        let recent_matters = |analysis: &Analysis| {
            decide(analysis, tenure, false) == Action::Review && young(tenure) && !analysis.warning_context
        };
        let recent = if recent_matters(&analysis) || floor_analysis.as_ref().is_some_and(recent_matters) {
            self.db
                .recent_actionable(chat_id, sender, message.message_id, now)
                .await?
        } else {
            false
        };
        let hours_since_join = joined_at.map(|date| now.saturating_sub(date).max(0) as f32 / 3600.0);
        let judge_input = |view: &Prepared, previous_text: Option<&str>| JudgeInput {
            text: view.norm.chars().take(1000).collect(),
            previous_text: previous_text
                .filter(|text| !is_teaching_command(text))
                .map(|text| text.chars().take(1000).collect()),
            destinations: view
                .destinations
                .iter()
                .filter(|d| d.kind != DestKind::Contact)
                .map(|destination| destination.value.clone())
                .collect(),
            hours_since_join,
            group_messages: member.clean_msgs,
        };
        let previous_head_text = previous_snapshot.as_ref().and_then(StoredSnapshot::head_judge_text);
        let previous_full_text = match &previous_snapshot {
            Some(StoredSnapshot::Flagged(snapshot)) if carrier.is_some() => Some(snapshot.norm.as_str()),
            _ => previous_head_text,
        };
        let original_input = || {
            let mut destinations = crate::teaching::decision_destinations(body);
            destinations.extend(button_urls().cloned());
            if body.forwarded
                && let Some(origin) = username
                && head_view
                    .destinations
                    .iter()
                    .any(|d| d.kind == DestKind::Handle && d.value.eq_ignore_ascii_case(origin))
            {
                destinations.push(origin.to_owned());
            }
            // Carrier snapshots retain the entire fallback subject. Never reuse it as authored text.
            let previous_text = match &previous_snapshot {
                Some(StoredSnapshot::Flagged(snapshot)) if snapshot.carrier_context.is_none() => {
                    let text = snapshot.original.as_deref().unwrap_or(&snapshot.norm);
                    (!is_teaching_command(&snapshot.norm) && !is_teaching_command(text)).then(|| text.to_owned())
                }
                _ => None,
            };
            JudgeInput {
                text: body.text.clone(),
                previous_text,
                destinations,
                hours_since_join,
                group_messages: member.clean_msgs,
            }
        };
        let own_post = message.sender_chat.is_none()
            && message.from.as_ref().is_some_and(|user| !user.is_bot)
            && !authored.forwarded
            && authored.via_bot.is_none()
            && authored.carrier.is_none()
            && authored.quote_text.is_none()
            && authored.external_reply_text.is_none()
            && !authored
                .entities
                .iter()
                .any(|e| matches!(e.kind.as_str(), "blockquote" | "expandable_blockquote" | "code" | "pre"));
        let managed = self.settings.llm_ban_enabled_for(chat_id);
        let can_ban = managed
            && tenure == Tenure::New
            && joined_at.is_some_and(|at| at > 0 && at <= message.date)
            && member.clean_msgs < 3
            && own_post
            && !analysis.warning_context;
        let text_view = if managed {
            JudgeView::CentralReview
        } else {
            JudgeView::Text
        };
        let view = if carrier.is_some() {
            JudgeView::Carrier
        } else if can_ban && spam::explicit_offer(&prepared, &registry) {
            JudgeView::Seller(chat_id)
        } else {
            text_view
        };
        let rules = decide_with(&analysis, tenure, recent, body_edit);
        // Keep independent human-confirmed bans. For a sample-led decision the
        // stored assessment is authoritative, including a refusal or missing answer.
        let matched = if let Some(matcher) = matcher
            && !member.approved
            && rules != Action::Ban
        {
            self.inspect_sample(&matcher, authored, attachment.as_mut()).await
        } else {
            None
        };
        // A low-scoring automatic example must not suppress independent text, media or profile checks.
        let mut manual = matched.filter(|hit| !hit.supplemental);
        let mut action = if let Some(hit) = manual {
            if own_post && !analysis.warning_context && (!authored.has_media || attachment.is_some()) {
                teaching::action(hit, &self.settings, message, authored, &prepared, &registry)
            } else {
                Action::Review
            }
        } else if local_only {
            if spam::explicit_offer(&prepared, &registry) {
                rules.max(Action::Review)
            } else {
                rules
            }
        } else {
            self.judge_revision(
                rules,
                &mut analysis,
                tenure,
                view,
                || judge_input(&prepared, previous_full_text),
                original_input,
            )
            .await
        };
        if !own_post && analysis.reasons.iter().any(|reason| reason.code == "cloud_offer") {
            action = action.min(Action::Review);
        }
        let mut media_only = false;
        if !local_only
            && manual.is_none()
            && action <= Action::Review
            && young(tenure)
            && !analysis.warning_context
            && let Some(file) = attachment.take()
            && let Some(proposed) = self
                .judge_media(
                    file,
                    &original_input(),
                    message,
                    now,
                    &mut analysis,
                    can_ban && prepared.norm.is_empty(),
                )
                .await
        {
            media_only = action == Action::None;
            if media_only {
                prepend_reason(&mut analysis, None, "media_only", "Gemini".into());
            }
            action = action.max(proposed);
        }
        drop(attachment);
        let mut uses_floor = false;
        if let (Some(kind), Some(floor)) = (carrier, &mut floor_analysis) {
            let floor = self
                .judge_revision(
                    decide(floor, tenure, recent),
                    floor,
                    tenure,
                    text_view,
                    || judge_input(head_view, previous_head_text),
                    original_input,
                )
                .await;
            action = floor.max(action.min(Action::Review));
            uses_floor = floor != Action::None;
            if floor == Action::None && action == Action::Review {
                analysis.reasons.push(Reason {
                    code: "carrier_only".into(),
                    points: 0.0,
                    evidence: kind.into(),
                });
            }
        }
        if managed && matches!(action, Action::DeleteMute(_)) {
            action = Action::Review;
        }
        let enforced_before = action.enforced(mode);
        let edit_introduced = floor_analysis
            .as_ref()
            .unwrap_or(&analysis)
            .reasons
            .iter()
            .any(|reason| reason.code == "edit_introduced");
        let reply = message.reply_to_message.as_deref().filter(|reply| {
            member.clean_msgs >= 1
                && reply.chat.id == chat_id
                && reply.message_id > 0
                && reply
                    .sender_chat
                    .as_ref()
                    .map(|chat| chat.id)
                    .or_else(|| reply.from.as_ref().map(|user| user.id))
                    .is_some_and(|id| id != 0 && id != sender)
        });
        let active_member =
            member.clean_msgs >= 3 && (joined_at.is_none() || first_seen_age.is_some_and(|age| age >= DAY));
        let (reply_discussion, active_member) = if enforced_before
            && message.sender_chat.is_none()
            && !is_edit
            && !edit_introduced
            && (reply.is_some() || active_member)
            && !self.db.has_other_case(chat_id, sender, message.message_id).await?
        {
            let reply_discussion = match reply {
                Some(reply) => self.db.is_discussion_target(chat_id, reply.message_id).await?,
                None => false,
            };
            (reply_discussion, active_member)
        } else {
            (false, false)
        };
        let mut action = cap_action(
            action,
            enforced_before,
            reply_discussion || active_member,
            is_edit,
            edit_introduced,
        );
        let enforced = action.enforced(mode);
        let guard_applied = enforced_before && !enforced;
        let mut profile = None;
        let mut profile_candidate = None;
        if !local_only
            && manual.is_none()
            && !analysis.warning_context
            && young(tenure)
            && let Some((bot, lookup)) = &self.profile_lookup
            && let Some(user) = profile_sender
        {
            let evidence = lookup.lookup(bot, user).await;
            let clean_before_pointer = !flagged_analysis(&analysis);
            if let Some(candidate) = evidence.candidate {
                let destination = Destination {
                    kind: DestKind::Handle,
                    is_bot: candidate.handle.ends_with("bot"),
                    framed: false,
                    value: candidate.handle.clone(),
                };
                let candidate_view = Prepared {
                    destinations: vec![destination.clone()],
                    ..Default::default()
                };
                if self
                    .db
                    .registry_snapshot(chat_id, &candidate_view, allowlist.clone(), now, None)
                    .await
                    .is_ok_and(|registry| !registry.exempts(&destination))
                {
                    profile_candidate = Some(candidate);
                }
            }
            if action == Action::None {
                action = Action::Review;
                prepend_reason(
                    &mut analysis,
                    None,
                    "profile_pointer_review_only",
                    "引導查看個人檔案".into(),
                );
            } else {
                analysis.add_profile_pointer();
            }
            profile = Some(ProfileObservation {
                is_premium: evidence.is_premium,
                bio_has_destination: evidence.bio_has_destination,
                handle_digest: profile_candidate.as_ref().map(|candidate| {
                    profile_handle_digest(chat_id, message.message_id, revision_number, &candidate.handle)
                }),
                test_channel_digest: profile_candidate.as_ref().and_then(|candidate| {
                    let profile_pointer::ProfileCandidateSource::PersonalChannel(channel) = candidate.source else {
                        return None;
                    };
                    self.settings.is_profile_attribution_test_chat(chat_id).then(|| {
                        profile_test_channel_digest(
                            chat_id,
                            message.message_id,
                            revision_number,
                            channel,
                            &candidate.handle,
                        )
                    })
                }),
                clean_before_pointer,
            });
        }
        // Only attribute the case to the sample when it actually added a review. Independent
        // enforcement must not depend on that sample still being active when the bot acts.
        if action == Action::None
            && let Some(hit) = matched.filter(|hit| hit.supplemental)
        {
            action = Action::Review;
            manual = Some(hit);
        }
        // Put guard reasons first so they fit within the card's reason limit.
        if guard_applied && active_member {
            let mut evidence = format!("{} clean messages", member.clean_msgs);
            if let Some(age) = first_seen_age.filter(|_| joined_at.is_some()) {
                evidence += &format!(", first seen {} h ago", age / 3600);
            }
            prepend_reason(&mut analysis, floor_analysis.as_mut(), "active_member", evidence);
        }
        if guard_applied && reply_discussion {
            prepend_reason(
                &mut analysis,
                floor_analysis.as_mut(),
                "reply_discussion",
                "Reply to a flagged message".into(),
            );
        }
        let shared_body = registry.shared.body.filter(|hit| Some(hit.ref_id) == body_ban);
        let case_hits = if let Some(id) = body_ban {
            prepend_reason(
                &mut analysis,
                None,
                "fp_confirmed_body",
                format!("Fingerprint {id} in edited text"),
            );
            shared_body.as_slice()
        } else {
            let (tier, matches) = if uses_floor {
                (floor_analysis.as_ref().unwrap_or(&analysis), &floor_confirmations)
            } else {
                (&analysis, &confirmations)
            };
            if tier.campaign == CampaignEvidence::Confirmed && !matches.local_confirmed {
                matches.shared.as_slice()
            } else {
                &[]
            }
        };
        if let Some(hit) = case_hits.last() {
            let evidence = match hit.kind {
                RegistryAsset::Destination => "Destination confirmed in another group",
                RegistryAsset::Fingerprint => "Fingerprint confirmed in another group",
                RegistryAsset::BodyFingerprint => "Body fingerprint confirmed in another group",
            };
            prepend_reason(&mut analysis, None, "shared_confirmation", evidence.into());
        }
        if let Some(hit) = manual {
            prepend_reason(&mut analysis, None, teaching::reason(hit), hit.id.to_string());
        } else if action == Action::Review
            && let Some(hit) = matched.filter(|hit| hit.template_only)
        {
            // Preserve the independent review reason and keep the template visible on the card.
            analysis.reasons.insert(
                analysis.reasons.len().min(9),
                Reason {
                    code: teaching::reason(hit).into(),
                    points: 0.0,
                    evidence: hit.id.to_string(),
                },
            );
        }
        // Only reuse the current text decision. Feedback cannot request an
        // assessment, change its score, or override another review or action.
        let feedback = action == Action::None
            && crate::feedback::enabled(&self.settings, chat_id)
            && young(tenure)
            && !member.approved
            && member.clean_msgs < 3
            && own_post
            && !local_only
            && !analysis.warning_context
            && !authored.has_media
            && !authored.has_rich_message
            && !message.is_service()
            && message.raw["sender_business_bot"].is_null()
            && message.raw["via_bot"].is_null()
            && message.raw["external_reply"].is_null()
            && message.raw["reply_to_story"].is_null()
            && message.raw["from"]["is_bot"] == false
            && crate::bot::targets::explicit_reply(message).is_none()
            && !authored.text.trim_start().starts_with('/')
            && !prepared.norm.is_empty()
            && !spam::excluded_offer(&prepared)
            && spam::seller_context(&prepared.norm)
            && !prepared.destinations.iter().any(|d| registry.exempts(d))
            && self
                .feedback_review(chat_id, sender, &prepared.norm, &analysis.reasons, now)
                .await;
        let head_analysis = floor_analysis.as_ref().unwrap_or(&analysis);
        let head_flagged = flagged_analysis(head_analysis);
        let flagged = local_only && action != Action::None
            || manual.is_some()
            || profile.is_some()
            || media_only
            || managed && action != Action::None
            || body_ban.is_some()
            || (carrier.is_some() && action != Action::None)
            || flagged_analysis(&analysis)
            || head_flagged;
        let learnable_contact = contact_id.filter(|&id| !registry.exempts(&spam::contact_destination(id)));
        if let Some(id) = contact_id {
            allowlist.remove(&spam::contact_key(id));
        }
        let carrier_context = |include_destinations| {
            carrier.map(|kind| CarrierContext {
                kind: Some(kind.to_owned()),
                score: head_analysis.score,
                judge_text: head_flagged.then(|| head_view.norm.clone()),
                reasons: if head_flagged {
                    head_analysis.reasons.clone()
                } else {
                    Vec::new()
                },
                carrier_destinations: prepared
                    .destinations
                    .iter()
                    .filter(|destination| {
                        include_destinations
                            && destination.kind != DestKind::Contact
                            && !head_view
                                .destinations
                                .iter()
                                .any(|head| head.kind == destination.kind && head.value == destination.value)
                    })
                    .cloned()
                    .collect(),
            })
        };
        let snapshot = if flagged {
            let message = RevisionSnapshot::capture(
                &prepared,
                allowlist.clone(),
                learnable_contact,
                carrier_context(flagged),
            );
            serde_json::to_string(&Snapshot {
                message,
                profile_pointer: profile,
                media_hmac,
            })?
        } else {
            let message = CleanSnapshot {
                categories: head_analysis.categories.clone(),
                allowlist: allowlist
                    .iter()
                    .filter(|allowed| {
                        head_view
                            .destinations
                            .iter()
                            .any(|destination| &destination.value == *allowed)
                    })
                    .cloned()
                    .collect(),
                carrier_context: carrier_context(flagged),
            };
            serde_json::to_string(&Snapshot {
                message,
                profile_pointer: None,
                media_hmac,
            })?
        };
        let mut rev = Revision {
            chat_id,
            message_id: message.message_id,
            revision: revision_number,
            user_id: message.from.as_ref().map(|user| user.id),
            sender_chat_id: message.sender_chat.as_ref().map(|chat| chat.id),
            date: message.date,
            edit_date: message.edit_date,
            digest: head_digest,
            dense_len: head_view.dense_len,
            destinations: head_view.destinations.clone(),
            score: analysis.score,
            reasons: analysis.reasons.clone(),
            excerpt: flagged.then(|| excerpt(authored)),
            snapshot,
            lexicon: head_analysis.lexicon,
            non_tenured: carrier.is_none() && young(tenure) && !guard_applied,
        };
        let case = (action != Action::None).then(|| case_for(&rev, sender, action.name(), "open", now));
        if !flagged {
            rev.reasons.clear();
        }
        let Some(id) = self
            .db
            .save_observation_with_evidence(&rev, case.as_ref(), body_ban, case_hits)
            .await?
        else {
            return Ok((None, None));
        };
        // Keep the original revision unchanged for subsequent edits and
        // Gemini inputs. Only a bound review gets the evidence it needs.
        let review_revision = || -> Result<Revision, DbError> {
            let mut captured = rev.clone();
            captured.excerpt = Some(excerpt(authored));
            captured.reasons.clone_from(&analysis.reasons);
            captured.snapshot = serde_json::to_string(&RevisionSnapshot::capture(
                &prepared,
                allowlist.clone(),
                learnable_contact,
                carrier_context(true),
            ))?;
            Ok(captured)
        };
        let trusted = member.approved || tenure == Tenure::Veteran;
        let review = self
            .record_learner_hit((&rev).into(), id, &prepared.norm, Some(trusted), now, || {
                if !self.learner_enabled
                    || action != Action::None
                    || trusted
                    || analysis.warning_context
                    || message.sender_chat.is_some()
                {
                    return Ok(None);
                }
                Ok(Some(ReviewDraft {
                    revision: review_revision()?,
                    sender,
                    cap: self.settings.learner_cards_per_hour,
                }))
            })
            .await;
        let mut head_shared_hits = if head.is_some() {
            floor_confirmations.shared
        } else {
            confirmations.shared
        };
        head_shared_hits.extend(
            registry
                .shared
                .body
                .filter(|hit| Some(hit.ref_id) == head_analysis.fp_confirmed_body),
        );
        self.db
            .touch_observation_hits(chat_id, head_view, head_analysis, now, &head_shared_hits)
            .await?;
        let credited = if message.edit_date.is_none()
            && previous.is_none()
            && !media_only
            && manual.is_none()
            && !local_only
            && message.sender_chat.is_none()
            && head_view.dense_len >= 20
            && head_analysis.score < 2.0
            && head_view.destinations.is_empty()
        {
            self.db
                .credit_clean_revision(chat_id, sender, message.message_id, &rev.digest, now)
                .await?
        } else {
            false
        };
        if crate::learner_features::enabled(&self.settings, chat_id) {
            // Short, original posts can establish activity across days without granting clean-message credit.
            // A link can survive in Telegram metadata even when it has no canonical registry destination.
            let control_post = if edited_update
                || is_edit
                || rev.revision != 1
                || flagged
                || action != Action::None
                || review.is_some()
                || ctx.account_scan_hit
                || head_analysis.warning_context
                || !head_analysis.categories.is_empty()
                || head_analysis.score >= 2.0
                || rev.score >= 2.0
                || !rev.destinations.is_empty()
                || !prepared.destinations.is_empty()
                || !authored.button_urls.is_empty()
                || authored.entities.iter().any(|entity| {
                    matches!(
                        entity.kind.as_str(),
                        "url" | "text_link" | "mention" | "text_mention" | "email" | "phone_number"
                    )
                }) {
                Some(false)
            } else {
                (own_post
                    && !local_only
                    && !media_only
                    && head_view.dense_len > 0
                    && head_analysis.score < 2.0
                    && message.raw["via_bot"].is_null()
                    && message.raw["sender_business_bot"].is_null()
                    && message.from.as_ref().is_some_and(|user| user.raw["is_bot"] == false))
                .then_some(true)
            };
            self.capture_post(
                message,
                authored,
                action != Action::None,
                !member.approved && member.clean_msgs == 0,
                control_post,
                credited,
            )
            .await;
        }
        let mut observed = id.zip(case);
        if feedback && review.is_none() {
            let result = async {
                let mut captured = review_revision()?;
                captured.reasons.insert(
                    0,
                    Reason {
                        code: "feedback_review_only".into(),
                        points: 0.0,
                        evidence: crate::bot::texts::feedback_message_reason(),
                    },
                );
                let case = case_for(&captured, sender, Action::Review.name(), "open", now);
                self.db.create_feedback_review(case, &captured).await
            }
            .await;
            match result {
                Ok(Some(review_case)) => {
                    observed = Some(review_case);
                    action = Action::Review;
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(chat_id, %error, "could not save local feedback review"),
            }
        }
        if let Some((id, mut case)) = observed {
            case.id = id;
            tracing::info!(
                case_id = id,
                chat_id,
                tenure = ?tenure,
                mode = ?mode,
                score = analysis.score,
                tier = action.name(),
                enforced,
                "moderation decision"
            );
            return Ok((
                Some(Observed {
                    case,
                    action,
                    enforced,
                    tenure,
                    edit_age_secs,
                    profile_candidate,
                }),
                review,
            ));
        }
        Ok((None, review))
    }

    async fn feedback_review(&self, chat: i64, user: i64, norm: &str, reasons: &[Reason], now: i64) -> bool {
        // In shadow mode a judge verdict is diagnostic only. Local text
        // evidence can still independently qualify for a review.
        let reasons = if self.settings.llm_mode == LlmMode::Assist {
            reasons
        } else {
            &[]
        };
        let result = async {
            if self.db.feedback_protected(chat, user, now).await? {
                return Ok(false);
            }
            self.db.feedback_message_match(chat, user, norm, reasons, now).await
        }
        .await;
        result.unwrap_or_else(|error| {
            tracing::warn!(chat, %error, "could not evaluate local feedback");
            false
        })
    }

    pub(crate) async fn feedback_card_current(&self, case: &Case, now: i64) -> bool {
        if !case.is_feedback_review() {
            return true;
        }
        if !crate::feedback::enabled(&self.settings, case.chat_id)
            || case.card_chat_id != self.settings.admin_chat_id
            || case.action != "review"
            || case.user_id <= 0
            || case.message_id <= 0
            || case.revision <= 0
        {
            return false;
        }
        let Ok(Some(rev)) = self.db.feedback_card_revision(case, now).await else {
            return false;
        };
        let Ok(snapshot) = serde_json::from_str::<RevisionSnapshot>(&rev.snapshot) else {
            return false;
        };
        // Use only the original text verdict. Never submit a card to a judge again.
        snapshot.carrier_context.is_none()
            && snapshot.contact_user_id.is_none()
            && self
                .feedback_review(case.chat_id, case.user_id, &snapshot.norm, &rev.reasons, now)
                .await
    }

    pub(crate) async fn post_leave_tenure(
        &self,
        chat_id: i64,
        user_id: i64,
        posted_at: i64,
        now: i64,
    ) -> Result<Option<Tenure>, DbError> {
        let member = self.db.member_meta(chat_id, user_id).await?;
        if member.clean_msgs > 1
            || !member.first_seen.is_some_and(|first_seen| {
                (0..=REVISION_RETENTION).contains(&now.saturating_sub(first_seen))
                    && first_seen >= posted_at.saturating_sub(120)
            })
        {
            return Ok(None);
        }
        let joined_at = self
            .db
            .get_member(chat_id, user_id)
            .await?
            .and_then(|member| member.joined_at);
        let (tenure, _) = classify(joined_at, &member, now);
        Ok(young(tenure).then_some(tenure))
    }

    pub(crate) async fn claim_post_leave(
        &self,
        revision: &Revision,
        left_at: i64,
        tenure: Tenure,
        now: i64,
        new_case_id: Option<i64>,
    ) -> Result<Option<Observed>, DbError> {
        let Some(user_id) = revision.user_id else {
            return Ok(None);
        };
        let action = Action::Ban;
        let enforced = action.enforced(self.settings.moderation_mode_for(revision.chat_id));
        let state = if enforced { "processing" } else { "open" };
        let reason = Reason {
            code: "post_and_leave".into(),
            points: 0.0,
            evidence: format!("left {} s after posting", left_at.saturating_sub(revision.date)),
        };
        let case = case_for(revision, user_id, action.name(), state, now);
        Ok(self
            .db
            .claim_post_leave(case, reason, new_case_id, self.bot_id)
            .await?
            .map(|case| Observed {
                case,
                action,
                enforced,
                tenure,
                edit_age_secs: revision.edit_date.map(|date| date.saturating_sub(revision.date)),
                profile_candidate: None,
            }))
    }

    async fn capture_post(
        &self,
        message: &Message,
        authored: &Authored,
        flagged: bool,
        silent: bool,
        control_post: Option<bool>,
        credited: bool,
    ) {
        use crate::learner_features as features;
        let Some(user) = message.from.as_ref().filter(|user| {
            user.id > 0
                && !user.is_bot
                && user.raw.is_object()
                && message.sender_chat.is_none()
                && message.date > 0
                && !message.is_service()
        }) else {
            return;
        };
        let text = message
            .text
            .as_deref()
            .or(message.caption.as_deref())
            .unwrap_or(&authored.text);
        let pointer = features::profile_pointer(text);
        let flags = [
            (crate::bot::targets::explicit_reply(message).is_some(), features::REPLY),
            (authored.quote_text.is_some(), features::QUOTE),
            (authored.external_reply_text.is_some(), features::EXTERNAL_REPLY),
            (authored.carrier.is_some(), features::CARRIER),
            (pointer, features::POINTER),
            (features::emoji_tail(text), features::EMOJI_TAIL),
        ]
        .into_iter()
        .filter(|(present, _)| *present)
        .fold(0, |flags, (_, flag)| flags | flag);
        let adverse =
            features::QUOTE | features::EXTERNAL_REPLY | features::CARRIER | features::POINTER | features::EMOJI_TAIL;
        features::capture(
            &self.settings,
            &self.db,
            self.profile_queue.as_deref(),
            message.chat.id,
            user.id,
            message.edit_date.unwrap_or(message.date),
            features::Event::Post {
                identity: user.into(),
                behaviour: features::Behaviour {
                    post_at: message.date,
                    control_post: if flags & adverse != 0 {
                        Some(false)
                    } else {
                        control_post
                    },
                    credited,
                    edit_age: message
                        .edit_date
                        .and_then(|edit| edit.checked_sub(message.date))
                        .filter(|&age| age >= 0),
                    flags,
                    silent,
                    pointer,
                    flagged,
                },
            },
        )
        .await;
    }

    async fn record_learner_hit(
        &self,
        stamp: HitStamp<'_>,
        case_id: Option<i64>,
        norm: &str,
        trusted: Option<bool>,
        now: i64,
        build_review: impl Fn() -> Result<Option<ReviewDraft>, DbError>,
    ) -> Option<i64> {
        let result = async {
            loop {
                let Some(matched) = self
                    .db
                    .learner_match(norm, self.learner_enabled && trusted.is_some())
                    .await?
                else {
                    return Ok::<_, DbError>(None);
                };
                let draft = if matched.has_active { build_review()? } else { None };
                if let Some(review) = self
                    .db
                    .learner_record_hits(&stamp, case_id, now, trusted.unwrap_or_default(), matched, draft)
                    .await?
                {
                    return Ok(review);
                }
            }
        }
        .await;
        match result {
            Ok(review) => review,
            Err(error) => {
                tracing::warn!(chat_id=stamp.chat, message_id=stamp.message, %error, "could not record learner hits");
                None
            }
        }
    }

    async fn judge_revision(
        &self,
        action: Action,
        analysis: &mut Analysis,
        tenure: Tenure,
        view: JudgeView,
        input: impl FnOnce() -> JudgeInput,
        original: impl FnOnce() -> JudgeInput,
    ) -> Action {
        let seller = matches!(view, JudgeView::Seller(_));
        let central = seller || matches!(view, JudgeView::CentralReview);
        if central && action == Action::Ban || !seller && !judge_eligible(analysis, tenure) {
            return action;
        }
        let fallback = if seller || central && analysis.lexicon >= 4.0 {
            action.max(Action::Review)
        } else {
            action
        };
        let Some(judge) = self.judge.as_ref().filter(|_| self.settings.llm_mode != LlmMode::Off) else {
            return fallback;
        };
        let input = input();
        let original_input;
        let scope;
        let assessment = match view {
            JudgeView::Carrier => judge.assess_carrier(&input),
            _ => {
                original_input = original();
                scope = match view {
                    JudgeView::Seller(chat) => Some(digest(&format!("cloud-offer:{chat}"))),
                    _ => None,
                };
                judge.assess_revision(&input, &original_input, scope.as_deref())
            }
        };
        let Ok(outcome) = tokio::time::timeout(crate::judge::assess_deadline(&self.settings), assessment).await else {
            return fallback;
        };
        let ban = seller && strong_decision(&self.settings, &outcome);
        let review = central
            && match &outcome {
                JudgeOutcome::Verdict { provider, p_spam } => crate::judge::cuts_for(&self.settings, provider)
                    .is_some_and(|cuts| (cuts.review..=1.0).contains(p_spam)),
                JudgeOutcome::Refused { .. } => true,
                JudgeOutcome::NoOpinion { .. } => return fallback,
            };
        let judged = apply_judgment(action, analysis, &self.settings, outcome);
        if ban {
            prepend_reason(analysis, None, "decision_ban", "Gemini + seller offer".into());
            return Action::Ban;
        }
        if central && (seller || review || matches!(judged, Action::DeleteMute(_))) {
            return Action::Review;
        }
        judged
    }

    pub async fn learn_kick(
        &self,
        chat_id: i64,
        user_id: i64,
        anchor: Option<i64>,
        actor_id: i64,
        signal: RegistrySignal,
        now: i64,
    ) -> Result<(), DbError> {
        let anchor = anchor.map(|id| KickReply {
            id,
            message: None,
            unban_epoch: None,
        });
        self.learn_kick_with_reply(chat_id, user_id, anchor, actor_id, signal, now)
            .await
    }

    pub(crate) async fn learn_kick_with_reply(
        &self,
        chat_id: i64,
        user_id: i64,
        anchor: Option<KickReply<'_>>,
        actor_id: i64,
        signal: RegistrySignal,
        now: i64,
    ) -> Result<(), DbError> {
        let reply = anchor.and_then(|reply| reply.message);
        let reply_norm = reply
            .filter(|_| signal == RegistrySignal::AdminConfirmation)
            .and_then(|reply| {
                let authored = extract::authored(&reply.raw);
                (authored.carrier.is_none() || !extract::head_authored(&reply.raw).text.trim().is_empty())
                    .then(|| spam::prepare(&authored).norm)
            });
        if self.settings.moderation_mode_for(chat_id) == ModerationMode::Off {
            self.record_kick_example(None, chat_id, user_id, anchor, reply_norm.as_deref(), now)
                .await;
            return Ok(());
        }
        let by_anchor = match anchor {
            Some(reply) => self
                .db
                .latest_revision(chat_id, reply.id)
                .await?
                .filter(|rev| rev.sender_chat_id.or(rev.user_id) == Some(user_id)),
            None => None,
        };
        let (revision, explicit_revision) = match by_anchor {
            Some(value) => (Some(value), true),
            None => (self.db.latest_user_revision(chat_id, user_id).await?, false),
        };
        if let Some(rev) = revision {
            let mut case = case_for(&rev, user_id, "ban", "learned_ban", now);
            let snapshot: StoredSnapshot = serde_json::from_str(&rev.snapshot)?;
            if let Some(context) = snapshot.carrier_context() {
                case.score = context.score;
                case.reasons.clone_from(&context.reasons);
            }
            case.id = self.db.create_case(&case).await?;
            let learned = self
                .learn(case.id, &rev, explicit_revision, actor_id, signal, now)
                .await;
            if explicit_revision
                && admin_signal(signal)
                && let Err(error) = self
                    .db
                    .learner_case_outcome(
                        &case,
                        Some(&rev),
                        reply_norm.as_deref(),
                        "admin_kick",
                        now,
                        anchor.and_then(|reply| reply.unban_epoch),
                    )
                    .await
            {
                tracing::warn!(case_id=case.id,%error,"could not record learner outcome");
            }
            if !explicit_revision {
                self.record_kick_example(Some(case.id), chat_id, user_id, anchor, reply_norm.as_deref(), now)
                    .await;
            }
            learned?;
        } else {
            self.record_kick_example(None, chat_id, user_id, anchor, reply_norm.as_deref(), now)
                .await;
        }
        Ok(())
    }

    async fn record_kick_example(
        &self,
        case_id: Option<i64>,
        chat_id: i64,
        user_id: i64,
        reply: Option<KickReply<'_>>,
        norm: Option<&str>,
        now: i64,
    ) {
        if let (Some(reply), Some(norm)) = (reply.filter(|reply| reply.message.is_some()), norm)
            && let Err(error) = self
                .db
                .learner_kick_example(case_id, (chat_id, reply.id), user_id, norm, now, reply.unban_epoch)
                .await
        {
            tracing::warn!(chat_id,%error,"could not record learner example from admin kick");
        }
    }

    pub(crate) async fn record_learner_case(&self, case: &Case, now: i64) {
        self.record_learner_case_from(case, now, "case").await;
    }

    pub(crate) async fn record_native_learner_unban(&self, chat: i64, user: i64, at: i64) {
        let result = async {
            if self
                .db
                .ban_record(chat, user)
                .await?
                .is_some_and(|ban| ban.banned_at > at)
            {
                return Ok::<_, DbError>(());
            }
            self.db.learner_relabel_kicks(chat, user, at).await?;
            if let Some(case) = self.db.latest_ban_case(chat, user).await?
                && case.decided_at.unwrap_or(case.created_at) <= at
            {
                self.record_learner_case_from(&case, at, "native_unban").await;
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(chat,user,%error,"could not record native unban for learner");
        }
    }

    async fn record_learner_case_from(&self, case: &Case, now: i64, source: &'static str) {
        let revision = match self.db.case_revision(case).await {
            Ok(revision) => revision,
            Err(error) => {
                tracing::warn!(case_id=case.id,%error,"could not load learner outcome revision");
                None
            }
        };
        if let Err(error) = self
            .db
            .learner_case_outcome(case, revision.as_ref(), None, source, now, None)
            .await
        {
            tracing::warn!(case_id=case.id,%error,"could not record learner outcome");
        }
    }

    pub async fn learn_case(&self, case: &Case, actor_id: i64, now: i64) -> Result<bool, DbError> {
        self.learn_case_with_signal(case, actor_id, RegistrySignal::AdminConfirmation, now)
            .await
    }

    pub async fn learn_automatic_ban(&self, case: &Case, now: i64) -> Result<(), DbError> {
        if case.is_manual_sample() {
            return Ok(());
        }
        self.learn_case_with_signal(case, 0, RegistrySignal::Automatic, now)
            .await
            .map(|_| ())
    }

    async fn learn_case_with_signal(
        &self,
        case: &Case,
        actor_id: i64,
        signal: RegistrySignal,
        now: i64,
    ) -> Result<bool, DbError> {
        if let Some(rev) = self.db.case_revision(case).await? {
            self.learn(case.id, &rev, true, actor_id, signal, now).await?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn learn(
        &self,
        id: i64,
        rev: &Revision,
        explicit_revision: bool,
        actor_id: i64,
        signal: RegistrySignal,
        now: i64,
    ) -> Result<(), DbError> {
        if rev.reasons.iter().any(|reason| reason.code == "media_only") {
            return Ok(());
        }
        let mut revision = Cow::Borrowed(rev);
        let explicit_admin = explicit_revision && admin_signal(signal);
        let allowlist = match serde_json::from_str(&rev.snapshot)? {
            StoredSnapshot::Flagged(snapshot) => {
                if explicit_admin {
                    if let Some(context) = snapshot.carrier_context {
                        revision.to_mut().destinations.extend(context.carrier_destinations);
                    }
                    if let Some(id) = snapshot.contact_user_id
                        && rev.reasons.iter().any(|reason| reason.code == "contact_card")
                    {
                        revision.to_mut().destinations.push(spam::contact_destination(id));
                    }
                }
                snapshot.allowlist
            }
            StoredSnapshot::Clean(snapshot) => {
                revision.to_mut().snapshot = serde_json::to_string(&RevisionSnapshot {
                    norm: String::new(),
                    original: None,
                    variants: Vec::new(),
                    allowlist: HashSet::new(),
                    contact_user_id: None,
                    carrier_context: None,
                })?;
                snapshot.allowlist
            }
        };
        self.db
            .learn_revision(id, &revision, actor_id, signal, &allowlist, now)
            .await
    }

    pub async fn retract_case(&self, case: &Case, now: i64) -> Result<(), DbError> {
        self.db.retract_case_labels(case.id, now).await?;
        if !case.is_carrier_only() || case.state == "confirmed" {
            self.db.approve_member(case.chat_id, case.user_id).await?;
        }
        Ok(())
    }

    pub async fn unban_learn(&self, chat_id: i64, user_id: i64, case: Option<&Case>, now: i64) -> Result<(), DbError> {
        let case = case.filter(|case| case.chat_id == chat_id && case.user_id == user_id);
        self.db
            .retract_unban_labels(chat_id, user_id, case.map(|case| case.id), now)
            .await?;
        if case.is_none_or(|case| !case.is_carrier_only() || case.state == "confirmed") {
            self.db.approve_member(chat_id, user_id).await?;
        }
        if let Some(case) = case {
            // This is the normal unban command's post-action hook. Its caller
            // has already authorized and completed the reversal in Telegram.
            if self.db.claim_case(case.id, &case.state, "undone", 0, now).await? {
                self.record_learner_case(case, now).await;
            }
        }
        Ok(())
    }
}

fn admin_signal(signal: RegistrySignal) -> bool {
    matches!(signal, RegistrySignal::AdminConfirmation | RegistrySignal::AdminVote)
}

fn prepend_reason(full: &mut Analysis, floor: Option<&mut Analysis>, code: &str, evidence: String) {
    let reason = Reason {
        code: code.into(),
        points: 0.0,
        evidence,
    };
    if let Some(floor) = floor {
        floor.reasons.insert(0, reason.clone());
    }
    full.reasons.insert(0, reason);
}

fn analyze_revision(
    current: &Prepared,
    previous: Option<(f32, &[Destination])>,
    registry: &RegistrySnapshot,
    ctx: &Context,
    confirmations: &mut ConfirmationMatches,
) -> Analysis {
    let previous_view = previous
        .filter(|(lexicon, destinations)| {
            // A text-free prior view has zero lexicon points in the scorer. Supply it only
            // when a lexicon crossing is possible or a newly promoted destination takes precedence.
            *lexicon < 4.0
                || current.destinations.iter().any(|destination| {
                    destination.kind != DestKind::Contact
                        && !registry.exempts(destination)
                        && !destinations
                            .iter()
                            .any(|prior| prior.kind == destination.kind && prior.value == destination.value)
                })
        })
        .map(|(_, destinations)| Prepared {
            destinations: destinations.to_vec(),
            ..Prepared::default()
        });
    spam::analyze_with_shared(current, previous_view.as_ref(), registry, ctx, confirmations)
}

fn flagged_analysis(analysis: &Analysis) -> bool {
    analysis.score >= 4.0
        || analysis.campaign != CampaignEvidence::None
        || !analysis.fp_hits.is_empty()
        || !analysis.dest_hits.is_empty()
}

fn case_for(revision: &Revision, user_id: i64, action: &str, state: &str, now: i64) -> Case {
    Case {
        id: 0,
        chat_id: revision.chat_id,
        user_id,
        message_id: revision.message_id,
        revision: revision.revision,
        score: revision.score,
        reasons: revision.reasons.clone(),
        action: action.to_owned(),
        state: state.to_owned(),
        card_chat_id: None,
        card_message_id: None,
        created_at: now,
        decided_by: None,
        decided_at: None,
    }
}

pub(crate) fn confirmed_learner_case(revision: &Revision, user_id: i64, actor: i64, now: i64) -> Case {
    let mut case = case_for(revision, user_id, "ban", "confirmed", now);
    case.reasons = vec![Reason {
        code: "learned_rule".into(),
        points: 0.0,
        evidence: String::new(),
    }];
    case.decided_by = Some(actor);
    case.decided_at = Some(now);
    case
}

fn classify(joined_at: Option<i64>, meta: &MemberMeta, now: i64) -> (Tenure, Tenure) {
    if meta.approved {
        return (Tenure::Veteran, Tenure::Veteran);
    }
    let age = |date| now.saturating_sub(date).max(0);
    let observed_age = joined_at.map(age);
    let inferred_age = meta.first_seen.map_or(0, age);
    let graduated = observed_age.unwrap_or(inferred_age) >= DAY && meta.clean_msgs >= 3;
    let tenure = match observed_age {
        Some(age) if age >= 30 * DAY => Tenure::Veteran,
        Some(age) if age >= 7 * DAY => Tenure::Established,
        Some(_) if graduated => Tenure::Recent,
        None if inferred_age >= 7 * DAY => Tenure::Unknown,
        _ => Tenure::New,
    };
    // Age protects established senders from automatic actions. Scoring still
    // requires both a day of history and three clean credits to graduate.
    (tenure, if graduated { tenure } else { Tenure::New })
}

pub(crate) fn allowlist(group: Option<&str>, bot: &str) -> HashSet<String> {
    ["botfather", "stickers", "gif", "vote", group.unwrap_or_default(), bot]
        .into_iter()
        .map(|name| name.trim_start_matches('@'))
        .filter(|name| !name.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn excerpt(authored: &Authored) -> String {
    let mut text = authored.text.clone();
    for context in [&authored.quote_text, &authored.external_reply_text]
        .into_iter()
        .flatten()
    {
        text.push('\n');
        text.push_str(context);
    }
    text.chars().take(300).collect()
}
