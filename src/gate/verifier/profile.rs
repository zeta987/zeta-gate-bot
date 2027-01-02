//! The member lock covers assessment, the one-shot ban and reconciliation. A ban
//! intent is deliberately outside ACTIVE so a crash cannot turn it into a strike.

use std::time::Duration;

use tokio::time::{Instant, timeout, timeout_at};

use super::{
    Chat, ChatMember, ChatMemberUpdated, DbError, NewSession, Session, TgError, Transition, User, Verifier,
    VerifierError, digest, is_verification_mute, random_token, safe, texts, user_name,
};
use crate::config::LlmProvider;
use crate::db::name_history::NameMatch;
use crate::db::{ReviewClaim, ReviewRequest};
use crate::judge::{Judge, JudgeInput, JudgeOutcome, Supplement};
use crate::learner_features::name::learned;
use crate::model::Authored;
use crate::teaching::{BioCopy, BioCopyKind};
use crate::tg::types::CallbackQuery;
use crate::{learner_features, moderation, spam, status, teaching};

pub(super) const PENDING: &str = "profile_ban_pending";
const JUDGE_TIMEOUT: Duration = Duration::from_secs(3);
const CHECK_TIMEOUT: Duration = Duration::from_secs(4);
const RECHECK_SECS: i64 = 30;
const DENIED: &str = "profile_denylist";
const LEARNED_NAME: &str = "profile_name_pattern";
const REVIEW: &str = "profile_review";
const MAX_AVATAR_REVIEWS: usize = 128;

// Keep only the already-sent card, and only during the join lookup window.
pub(super) struct AvatarReview {
    sid: String,
    admin: i64,
    message: i64,
    joined: i64,
    text: String,
    markup: super::InlineKeyboardMarkup,
}

impl AvatarReview {
    pub(super) fn fresh(&self, now: i64, review_timeout: i64) -> bool {
        now < self
            .joined
            .saturating_add(review_timeout.min(crate::db::join_rules::JOIN_PROFILE_MAX_AGE))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ProfileChecks<'a> {
    pub bio: bool,
    pub judge: Option<&'a dyn Judge>,
    pub name: bool,
    pub feedback: bool,
    pub held_status: Option<i64>,
}

enum Decision {
    Verify,
    Changed,
    Review(texts::ProfileSignal, ReviewContext),
    LearnedName(learned::Match),
    Ban {
        sample: Option<i64>,
    },
    StatusBan {
        rule: i64,
        guard: tokio::sync::OwnedRwLockReadGuard<()>,
        expires: Option<i64>,
    },
    Denylist {
        sample: Option<i64>,
    },
}

enum ReviewContext {
    Bio,
    Feedback {
        with_profile: bool,
        fingerprint: String,
    },
    SamePack,
    ListedReference {
        sample: i64,
        fingerprint: String,
        same_pack: bool,
    },
    Rule {
        _guard: tokio::sync::OwnedRwLockReadGuard<()>,
        same_pack: bool,
    },
}

pub(super) fn muted(member: &ChatMember) -> bool {
    member.is_member && member.raw["can_send_messages"] == false && is_verification_mute(member)
}

pub(super) struct ReviewBinding {
    admin: i64,
    message: i64,
    joined: i64,
    status_rule: Option<i64>,
    sample: Option<i64>,
    reference: Option<String>,
    name_tag: Option<&'static str>,
    feedback: Option<(bool, String)>,
}

fn name_tag(reason: NameMatch) -> &'static str {
    match reason {
        NameMatch::Promo => "name:promo",
        NameMatch::Repeated => "name:repeated",
        NameMatch::SameAvatar => "name:avatar",
        NameMatch::Pattern(_) => "name:pattern",
    }
}

fn feedback_fingerprint(
    key: &[u8],
    rule: crate::feedback::Rule,
    chat: i64,
    user: &User,
    joined: i64,
    profile: Option<&Chat>,
) -> String {
    let identity = (&user.first_name, &user.last_name, &user.username, user.is_premium);
    let details = profile.map(|p| {
        (
            &p.bio,
            p.personal_chat.as_ref().map(|c| (c.id, &c.username, &c.title)),
            &p.raw["emoji_status_custom_emoji_id"],
            &p.raw["emoji_status_expiration_date"],
        )
    });
    learner_features::hashed(
        key,
        b"profile-feedback-v1",
        &format!("{chat}:{}:{joined}:{:?}:{identity:?}:{details:?}", user.id, rule.pair),
    )
}

pub(super) fn review_binding(session: &Session) -> Option<ReviewBinding> {
    let [kind, chat, message, joined] = serde_json::from_str::<[String; 4]>(session.flags.as_deref()?).ok()?;
    let number = |value: &str| value.parse::<i64>().ok().filter(|id| *id > 0);
    let name_tag = ["name:promo", "name:repeated", "name:avatar", "name:pattern"]
        .into_iter()
        .find(|tag| *tag == kind);
    let mut feedback = None;
    let (sample, status_rule, reference) = match kind.split(':').collect::<Vec<_>>().as_slice() {
        [REVIEW] => (None, None, None),
        ["name", _] if name_tag.is_some() => (None, None, None),
        ["feedback", mode @ ("p" | "u"), tag]
            if tag.len() == 32 && tag.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
        {
            feedback = Some((*mode == "p", (*tag).to_owned()));
            (None, None, None)
        }
        ["status", rule] => (None, Some(number(rule)?), None),
        ["sample", id] => (Some(number(id)?), None, None),
        ["sample", id, rule] => (Some(number(id)?), Some(number(rule)?), None),
        ["reference", id, tag] => {
            let sample = number(id)?;
            if sample.to_string() != *id
                || tag.len() != 32
                || !tag.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || !chat.starts_with('-')
                || number(&message)?.to_string() != message
                || number(&joined)?.to_string() != joined
            {
                return None;
            }
            (Some(sample), None, Some((*tag).to_owned()))
        }
        _ => return None,
    };
    Some(ReviewBinding {
        admin: chat.parse().ok()?,
        message: message.parse().ok()?,
        joined: joined.parse().ok()?,
        status_rule,
        sample,
        reference,
        name_tag,
        feedback,
    })
}

impl Verifier {
    pub(crate) fn name_review_enabled(&self, chat: i64) -> bool {
        self.settings.join_rule_enforcement_destination(chat).is_some()
            && learner_features::enabled(&self.settings, chat)
    }

    async fn assess_join_profile(
        &self,
        chat: &Chat,
        user: &User,
        at: i64,
        checks: ProfileChecks<'_>,
    ) -> Result<Decision, DbError> {
        let mut profile = None;
        let mut review = None;
        if checks.bio {
            let decision = self.assess_bio_and_status(chat, user, at, checks, &mut profile).await?;
            match decision {
                Decision::Verify => {}
                Decision::Review(..) => review = Some(decision),
                _ => return Ok(decision),
            }
        }
        if checks.feedback
            && checks.held_status.is_none()
            && let Some(hit) = self.learned_name_match(chat.id, user, at).await
        {
            if let Some(skip) = self.check_profile_member(chat.id, user.id, at, Some(user)).await? {
                return Ok(skip);
            }
            return Ok(Decision::LearnedName(hit));
        }
        if let Some(review) = review {
            return Ok(review);
        }
        if checks.name
            && let Some(reason) = self
                .db
                .join_name_match(chat.id, user.id, at, self.clock.unix_seconds(), &user_name(user))
                .await?
        {
            if let Some(skip) = self.check_profile_member(chat.id, user.id, at, None).await? {
                return Ok(skip);
            }
            return Ok(Decision::Review(texts::ProfileSignal::Name(reason), ReviewContext::Bio));
        }
        if checks.feedback
            && checks.held_status.is_none()
            && !self.db.join_rule_exempt(chat.id, user.id, at).await?
            && let Some((rule, fingerprint)) = self.feedback_match(chat.id, user, at, profile.as_ref()).await?
        {
            if let Some(skip) = self.check_profile_member(chat.id, user.id, at, Some(user)).await? {
                return Ok(skip);
            }
            return Ok(Decision::Review(
                texts::ProfileSignal::Feedback(rule),
                ReviewContext::Feedback {
                    with_profile: profile.is_some(),
                    fingerprint,
                },
            ));
        }
        Ok(Decision::Verify)
    }

    async fn learned_name_match(&self, chat: i64, user: &User, joined: i64) -> Option<learned::Match> {
        if !self.name_review_enabled(chat)
            || !self.settings.learner_profile_signals
            || !crate::feedback::enabled(&self.settings, chat)
            || user.id <= 0
            || user.is_bot
            || user.first_name.trim().is_empty()
        {
            return None;
        }
        let name = user_name(user);
        if !learned::can_match(&name) {
            return None;
        }
        self.db
            .learned_name(
                chat,
                user.id,
                joined,
                self.clock.unix_seconds(),
                &name,
                user.username.as_deref().is_some_and(|alias| !alias.is_empty()),
            )
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "could not check learned name evidence");
                None
            })
    }

    // A card permits a moderator to act only on the same account presentation and signal pair.
    // Evidence counts may change while an independently supported rule remains active.
    async fn feedback_match(
        &self,
        chat: i64,
        user: &User,
        joined: i64,
        profile: Option<&Chat>,
    ) -> Result<Option<(crate::feedback::Rule, String)>, DbError> {
        if user.raw["is_bot"] != false {
            return Ok(None);
        }
        let now = self.clock.unix_seconds();
        let Some(rule) = crate::feedback::profile_assessment(&self.db, &self.settings, chat, user, profile, now)
            .await
            .and_then(|assessment| assessment.rule)
        else {
            return Ok(None);
        };
        let mut proposed = [0; 32];
        if getrandom::fill(&mut proposed).is_err() {
            return Ok(None);
        }
        let key = self.db.feature_key(chat, now, proposed).await?;
        let fingerprint = feedback_fingerprint(&key, rule, chat, user, joined, profile);
        Ok(Some((rule, fingerprint)))
    }

    async fn assess_bio_and_status(
        &self,
        chat: &Chat,
        user: &User,
        at: i64,
        checks: ProfileChecks<'_>,
        observed: &mut Option<Chat>,
    ) -> Result<Decision, DbError> {
        let judge = checks.judge;
        // Reserve a second for live profile, rights and teaching checks.
        let deadline = Instant::now() + (CHECK_TIMEOUT - Duration::from_secs(1)).min(JUDGE_TIMEOUT);
        let (group, id) = (chat.id, user.id);
        if self.db.join_rule_exempt(group, id, at).await? {
            return Ok(Decision::Verify);
        }
        let Ok(profile) = self.bot.profile_chat(id).await else {
            return Ok(Decision::Verify);
        };
        if profile.id != id || profile.kind != "private" {
            return Ok(Decision::Verify);
        }
        // Reuse this lookup for the local assessment, including any refresh by the judge path.
        let profile = observed.insert(profile);
        // Independent destination and full-copy rules take precedence.
        let copy = self.profile_copy_match(chat, user, profile).await?;
        let manual = copy.filter(|hit| hit.kind != BioCopyKind::Review);
        let mut bio = self
            .assess_join_bio(chat, user, at, (judge, deadline), profile, manual)
            .await?;
        if !matches!(bio, Decision::Verify | Decision::Review(..)) {
            return Ok(bio);
        }
        // A weak or unavailable decision still leaves the owner sample for review.
        if copy.is_some() {
            if matches!(bio, Decision::Verify)
                && let Some(skip) = self.check_profile_member(group, id, at, None).await?
            {
                return Ok(skip);
            }
            let guard = self.db.teaching_guard.clone().read_owned().await;
            // A newer matching example can own a review, never the earlier example's verdict.
            if let Some(sample) = self.profile_copy_match(chat, user, profile).await?
                && let Some(material) = self.db.teaching_material_id(sample.id).await?
            {
                let status = self.profile_status_rule(group, id, profile).await.ok().flatten();
                let now = self.clock.unix_seconds();
                let same_pack = if status.is_none()
                    && let Some(emoji) = status::emoji(profile, id, now)
                {
                    status::same_pack(&self.db, &self.settings, group, emoji, now)
                        .await
                        .unwrap_or(false)
                } else {
                    false
                };
                return Ok(Decision::Review(
                    texts::ProfileSignal::Sample {
                        id: sample.id,
                        material,
                        status,
                    },
                    ReviewContext::Rule {
                        _guard: guard,
                        same_pack,
                    },
                ));
            }
        }
        let now = self.clock.unix_seconds();
        let Some(emoji) = status::emoji(profile, id, now) else {
            return Ok(bio);
        };
        let Ok(rule) = status::active_rule(&self.db, &self.settings, group, id, emoji, now).await else {
            return Ok(bio);
        };
        let Some(rule) = rule else {
            if let Decision::Review(_, context) = &mut bio
                && status::same_pack(&self.db, &self.settings, group, emoji, now)
                    .await
                    .unwrap_or(false)
            {
                if let ReviewContext::ListedReference { same_pack, .. } = context {
                    *same_pack = true;
                } else {
                    *context = ReviewContext::SamePack;
                }
            }
            return Ok(bio);
        };
        // A held status must not create a second review for the same signal.
        // Keep independent bio decisions, including a listed reference.
        if checks.held_status == Some(rule) {
            return Ok(bio);
        }
        let warning = match bio {
            Decision::Verify => false,
            Decision::Review(texts::ProfileSignal::ListedReference, _) => true,
            _ => return Ok(bio),
        };
        if !warning && let Some(skip) = self.check_profile_member(group, id, at, None).await? {
            return Ok(skip);
        }
        let guard = self.db.teaching_guard.clone().read_owned().await;
        if self.profile_status_rule(group, id, profile).await.ok() != Some(Some(rule)) {
            return Ok(bio);
        }
        Ok(Decision::Review(
            texts::ProfileSignal::Status { rule, warning },
            ReviewContext::Rule {
                _guard: guard,
                same_pack: false,
            },
        ))
    }

    async fn profile_status_rule(&self, group: i64, user: i64, profile: &Chat) -> Result<Option<i64>, DbError> {
        let now = self.clock.unix_seconds();
        let Some(emoji) = status::emoji(profile, user, now) else {
            return Ok(None);
        };
        status::active_rule(&self.db, &self.settings, group, user, emoji, now).await
    }

    fn profile_allowlist(&self, chat: &Chat, user: &User, profile: &Chat) -> std::collections::HashSet<String> {
        let mut allowed = moderation::allowlist(chat.username.as_deref(), &self.bot.username);
        for name in user.username.iter().chain(&profile.username).map(String::as_str).chain(
            [chat, profile].into_iter().flat_map(|source| {
                source.raw["active_usernames"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str())
            }),
        ) {
            allowed.insert(name.trim_start_matches('@').to_ascii_lowercase());
        }
        allowed
    }

    // A moderator's decision is about this complete warning or quotation. A
    // different text mentioning the same destination needs a separate review.
    async fn reference_fingerprint(
        &self,
        group: i64,
        user: i64,
        joined: i64,
        sample: i64,
        bio: &str,
    ) -> Result<Option<String>, DbError> {
        let Some(scope) = teaching::Scope::source(&self.settings, group) else {
            return Ok(None);
        };
        let key = self.db.teaching_key(&scope, self.clock.unix_seconds()).await?;
        Ok(Some(learner_features::hashed(
            &key,
            b"profile-reference-v1",
            &format!("{group}:{user}:{joined}:{sample}:{bio}"),
        )))
    }

    async fn reference_matches(
        &self,
        chat: &Chat,
        user: &User,
        profile: &Chat,
        joined: i64,
        sample: i64,
        fingerprint: &str,
    ) -> Result<bool, DbError> {
        let Some(bio) = profile.bio.as_deref() else {
            return Ok(false);
        };
        if profile.id != user.id
            || profile.kind != "private"
            || !moderation::manual_caution(bio)
            || self
                .reference_fingerprint(chat.id, user.id, joined, sample, bio)
                .await?
                .as_deref()
                != Some(fingerprint)
        {
            return Ok(false);
        }
        let prepared = spam::prepare(&Authored {
            text: bio.to_owned(),
            ..Default::default()
        });
        let now = self.clock.unix_seconds();
        let registry = self
            .db
            .pooled_registry_snapshot(
                chat.id,
                &prepared,
                self.profile_allowlist(chat, user, profile),
                now,
                None,
                &self.settings.shared_confirmation_peers(chat.id),
            )
            .await?;
        Ok(!spam::profile_offer::has_exempt_route(&prepared, &registry)
            && teaching::blacklisted_bio(&self.db, &self.settings, chat.id, bio, &registry, now).await == Some(sample))
    }

    async fn profile_copy_match(&self, chat: &Chat, user: &User, profile: &Chat) -> Result<Option<BioCopy>, DbError> {
        let Some(bio) = profile.bio.as_deref().filter(|bio| !bio.trim().is_empty()) else {
            return Ok(None);
        };
        if profile.id != user.id
            || profile.kind != "private"
            || chat.kind != "supergroup"
            || !teaching::has_bio_rules(&self.db, &self.settings, chat.id).await
        {
            return Ok(None);
        }
        let prepared = spam::prepare(&Authored {
            text: bio.to_owned(),
            ..Default::default()
        });
        let now = self.clock.unix_seconds();
        let registry = self
            .db
            .registry_snapshot(
                chat.id,
                &prepared,
                self.profile_allowlist(chat, user, profile),
                now,
                None,
            )
            .await?;
        Ok(teaching::bio_copy_match(&self.db, &self.settings, chat.id, bio, &registry, now).await)
    }

    async fn judge_profile(
        judge: Option<&dyn Judge>,
        supplement: Supplement<'_>,
        prepared: &spam::Prepared,
        deadline: Instant,
    ) -> Option<JudgeOutcome> {
        if Instant::now() >= deadline || !spam::profile_offer::can_send_join_bio(prepared) {
            return None;
        }
        let input = JudgeInput {
            text: prepared.original.clone(),
            ..Default::default()
        };
        timeout_at(deadline, judge?.assess_supplement(&input, supplement))
            .await
            .ok()
    }

    async fn assess_join_bio(
        &self,
        chat: &Chat,
        user: &User,
        at: i64,
        (judge, deadline): (Option<&dyn Judge>, Instant),
        profile: &mut Chat,
        manual: Option<BioCopy>,
    ) -> Result<Decision, DbError> {
        let (group, id) = (chat.id, user.id);
        let Some(bio) = profile.bio.as_ref().filter(|s| !s.trim().is_empty()) else {
            return Ok(Decision::Verify);
        };
        let prepared = spam::prepare(&Authored {
            text: bio.clone(),
            ..Default::default()
        });
        let denied: Vec<_> = prepared
            .destinations
            .iter()
            .filter(|d| {
                matches!(d.kind, spam::DestKind::Handle | spam::DestKind::Tme)
                    && self.settings.denied_bio_destination(group, &d.value)
            })
            .collect();
        let enabled = self.settings.llm_bio_enabled_for(group);
        let judge_candidate = enabled && prepared.destinations.len() == 1;
        let now = self.clock.unix_seconds();
        let emoji = status::emoji(profile, id, now).filter(|_| {
            chat.kind == "supergroup"
                && enabled
                && self.settings.llm_ban_enabled_for(group)
                && !prepared.destinations.is_empty()
        });
        if denied.is_empty()
            && !judge_candidate
            && emoji.is_none()
            && !teaching::has_bio_rules(&self.db, &self.settings, group).await
        {
            return Ok(Decision::Verify);
        }
        let allowed = self.profile_allowlist(chat, user, profile);
        let peers = self.settings.shared_confirmation_peers(group);
        let snapshot = |allowlist| {
            self.db
                .pooled_registry_snapshot(group, &prepared, allowlist, self.clock.unix_seconds(), None, &peers)
        };
        let registry = snapshot(allowed.clone()).await?;
        let listed = denied.iter().any(|dest| !registry.exempts(dest));
        // Match the original text before the single-destination model gate. The
        // registry's URL keys may discard the path or query of a specific page.
        let sample = if listed {
            None
        } else {
            teaching::blacklisted_bio(
                &self.db,
                &self.settings,
                group,
                &prepared.original,
                &registry,
                self.clock.unix_seconds(),
            )
            .await
        };
        let scope = &digest(&format!("join-profile:{group}"));
        let floor = self
            .settings
            .llm_delete_threshold
            .max(LlmProvider::Gemini.default_cuts().0);
        let high = |verdict| {
            matches!(verdict,
                Some(JudgeOutcome::Verdict { provider, p_spam })
                    if provider == crate::judge::gemini::NAME && (floor..=1.0).contains(&p_spam)
            )
        };
        // Never ask Gemini twice or treat a rotated route as blacklisted.
        if !listed
            && sample.is_none()
            && let Some(copy) = manual
        {
            if moderation::manual_caution(bio) {
                return Ok(Decision::Verify);
            }
            if copy.kind == BioCopyKind::Rotated {
                if !self.settings.llm_bio_enabled_for(group) || !self.settings.llm_ban_enabled_for(group) {
                    return Ok(Decision::Verify);
                }
                if !high(Self::judge_profile(judge, Supplement::RotatedProfile { scope }, &prepared, deadline).await) {
                    return Ok(Decision::Verify);
                }
            }
            if let Some(skip) = self.check_profile_member(group, id, at, None).await? {
                return Ok(skip);
            }
            if self.profile_copy_match(chat, user, profile).await? != Some(copy) {
                return Ok(Decision::Verify);
            }
            let sample = Some(copy.id);
            return Ok(if copy.kind == BioCopyKind::Exact {
                Decision::Denylist { sample }
            } else {
                Decision::Ban { sample }
            });
        }
        let learning = learner_features::enabled(&self.settings, group);
        let candidate = if !listed && sample.is_none() && judge_candidate {
            spam::profile_offer::candidate(&prepared, &registry)
        } else {
            None
        };
        if learning && let Some(candidate) = &candidate {
            self.db
                .remember_join_destination(group, id, at, &candidate.destination)
                .await?;
        }
        // A trade discussion alone still needs the ordinary independent evidence,
        // including live human confirmations or the historical removal quorum.
        let supported = async |current: &spam::RegistrySnapshot| -> Result<bool, DbError> {
            let Some(candidate) = &candidate else {
                return Ok(false);
            };
            let destination = &candidate.destination;
            Ok(candidate.explicit_sale
                || current.confirmed_destinations.contains(destination)
                    && self
                        .db
                        .confirmed_profile_destination(group, id, self.clock.unix_seconds(), destination, &peers)
                        .await?
                || learning
                    && self
                        .db
                        .known_join_destination(group, id, at, destination, &peers)
                        .await?)
        };
        let offer = if !listed && sample.is_none() {
            // Only an exact owner rule opens the wider route assessment. Weak
            // evidence falls through to the ordinary status card, never a second call.
            if let Some(emoji) = emoji
                && let Some(rule) = status::explicit_rule(&self.db, &self.settings, group, id, emoji, now).await?
            {
                if moderation::manual_caution(bio)
                    || spam::excluded_offer(&prepared)
                    || spam::profile_offer::has_exempt_route(&prepared, &registry)
                {
                    return Ok(Decision::Verify);
                }
                let verdict =
                    Self::judge_profile(judge, Supplement::StatusProfile { scope }, &prepared, deadline).await;
                let strong = verdict
                    .as_ref()
                    .is_some_and(|outcome| moderation::strong_decision(&self.settings, outcome));
                let commercial = spam::profile_offer::kick_candidate(&prepared, &registry)
                    .is_some_and(|offer| offer.paid_image_request || offer.independent_offer || offer.solicitation);
                if !high(verdict) || !commercial && (!strong || !supported(&registry).await?) {
                    return Ok(Decision::Verify);
                }
                let Ok(Ok(live)) = timeout_at(deadline, self.bot.profile_chat(id)).await else {
                    return Ok(Decision::Verify);
                };
                // A changed profile may still qualify for review on its own.
                let unchanged =
                    live.bio == profile.bio && status::emoji(&live, id, self.clock.unix_seconds()) == Some(emoji);
                *profile = live;
                if !unchanged {
                    return Ok(Decision::Verify);
                }
                if let Some(skip) = self.check_profile_member(group, id, at, None).await? {
                    return Ok(skip);
                }
                let current = snapshot(self.profile_allowlist(chat, user, profile)).await?;
                let guard = self.db.teaching_guard.clone().read_owned().await;
                let now = self.clock.unix_seconds();
                if !spam::profile_offer::has_exempt_route(&prepared, &current)
                    && (commercial || supported(&current).await?)
                    && let Some(emoji) = status::emoji(profile, id, now)
                    && status::explicit_rule(&self.db, &self.settings, group, id, emoji, now).await? == Some(rule)
                {
                    return Ok(Decision::StatusBan {
                        rule,
                        guard,
                        expires: profile.raw["emoji_status_expiration_date"].as_i64(),
                    });
                }
                return Ok(Decision::Verify);
            }
            let Some(candidate) = &candidate else {
                return Ok(Decision::Verify);
            };
            let verdict = Self::judge_profile(
                judge,
                Supplement::Profile { scope },
                &prepared,
                Instant::now() + JUDGE_TIMEOUT,
            )
            .await;
            if !self.settings.llm_ban_enabled_for(group) || !candidate.explicit_sale && !candidate.recruitment {
                return Ok(Decision::Verify);
            }
            let strong = match &verdict {
                Some(outcome @ JudgeOutcome::Verdict { provider, p_spam })
                    if provider == crate::judge::gemini::NAME
                        && (self.settings.llm_review_threshold..=1.0).contains(p_spam) =>
                {
                    moderation::strong_decision(&self.settings, outcome)
                }
                Some(JudgeOutcome::Refused { .. } | JudgeOutcome::NoOpinion { .. }) | None
                    if candidate.explicit_sale =>
                {
                    false
                }
                _ => return Ok(Decision::Verify),
            };
            Some((candidate.explicit_sale, strong))
        } else {
            None
        };
        if let Some(skip) = self.check_profile_member(group, id, at, None).await? {
            return Ok(skip);
        }
        let current = snapshot(allowed).await?;
        if let Some((explicit_sale, strong)) = offer {
            if current.exempts(&prepared.destinations[0]) {
                return Ok(Decision::Verify);
            }
            if strong && supported(&current).await? {
                return Ok(Decision::Ban { sample: None });
            }
            return Ok(Decision::Review(
                if explicit_sale {
                    texts::ProfileSignal::Sale
                } else {
                    texts::ProfileSignal::Recruitment
                },
                ReviewContext::Bio,
            ));
        }
        if listed && denied.into_iter().any(|destination| !current.exempts(destination)) {
            return Ok(Decision::Denylist { sample: None });
        }
        if let Some(sample) = sample
            && teaching::blacklisted_bio(
                &self.db,
                &self.settings,
                group,
                &prepared.original,
                &current,
                self.clock.unix_seconds(),
            )
            .await
                == Some(sample)
        {
            if moderation::manual_caution(&prepared.original) {
                let Some(fingerprint) = self
                    .reference_fingerprint(group, id, at, sample, &prepared.original)
                    .await?
                else {
                    return Ok(Decision::Verify);
                };
                return Ok(Decision::Review(
                    texts::ProfileSignal::ListedReference,
                    ReviewContext::ListedReference {
                        sample,
                        fingerprint,
                        same_pack: false,
                    },
                ));
            }
            return Ok(Decision::Denylist { sample: Some(sample) });
        }
        Ok(Decision::Verify)
    }

    // Bypass cached administrator checks. Never let a lost permission or a
    // release during the lookup turn into a ban or a review hold.
    async fn check_profile_member(
        &self,
        group: i64,
        id: i64,
        at: i64,
        expected: Option<&User>,
    ) -> Result<Option<Decision>, DbError> {
        let (rights, live) = tokio::join!(
            self.bot.get_chat_member(group, self.bot.id),
            self.bot.get_chat_member(group, id)
        );
        let Ok(member) = live else {
            return Ok(Some(Decision::Verify));
        };
        if member.user.id != id || member.user.is_bot || member.user.raw["is_bot"] != false {
            return Ok(Some(Decision::Verify));
        }
        match member.status.as_str() {
            "restricted" if member.raw["is_member"].as_bool().is_none() => return Ok(Some(Decision::Verify)),
            "restricted" if member.is_member && is_verification_mute(&member) => {}
            "member" | "restricted" | "administrator" | "creator" | "left" | "kicked" => {
                return Ok(Some(Decision::Changed));
            }
            _ => return Ok(Some(Decision::Verify)),
        }
        if !muted(&member)
            || expected.is_some_and(|user| {
                member.user.first_name != user.first_name
                    || member.user.last_name != user.last_name
                    || member.user.username != user.username
                    || member.user.is_premium != user.is_premium
            })
            || !rights
                .is_ok_and(|me| me.user.id == self.bot.id && me.status == "administrator" && me.can_restrict_members)
            || self.db.join_rule_exempt(group, id, at).await?
        {
            return Ok(Some(Decision::Verify));
        }
        Ok(None)
    }

    /// True when the member no longer needs a gate prompt, or a pending
    /// one-shot ban owns it until Telegram can confirm the result.
    pub(crate) async fn apply_profile_gate(
        &self,
        chat: &Chat,
        user: &User,
        at: i64,
        checks: ProfileChecks<'_>,
        restore: Option<&str>,
        gate: Option<&Session>,
    ) -> Result<bool, VerifierError> {
        let decision = match timeout(CHECK_TIMEOUT, self.assess_join_profile(chat, user, at, checks)).await {
            Ok(Ok(Decision::Verify)) | Err(_) => return Ok(false),
            Ok(Ok(Decision::Changed)) => {
                if let Some(gate) = gate {
                    self.db
                        .transition(
                            &gate.sid,
                            super::transition_at("cancelled", self.clock.unix_seconds(), "profile_changed"),
                        )
                        .await?;
                    self.delete_prompt(gate).await;
                }
                return Ok(true);
            }
            Ok(Err(error)) => {
                tracing::warn!(chat_id=chat.id, user_id=user.id, %error, "profile gate unavailable");
                return Ok(false);
            }
            Ok(Ok(decision)) => decision,
        };
        let denied = matches!(decision, Decision::Denylist { .. });
        let reason = match &decision {
            Decision::Denylist { .. } => DENIED,
            Decision::LearnedName(_) => LEARNED_NAME,
            _ => "profile_ban",
        };
        let (group, id) = (chat.id, user.id);
        let sid = match gate {
            Some(gate) => gate.sid.clone(),
            None => random_token::<18>()?,
        };
        let name = user_name(user);
        let intent = NewSession {
            sid: &sid,
            kind: "direct",
            chat_id: group,
            chat_title: chat.title.as_deref().unwrap_or_default(),
            user_id: id,
            user_name: &name,
            now: at,
            expires_at: self.clock.unix_seconds().saturating_add(RECHECK_SECS),
            query_id: None,
            user_chat_id: None,
            restore_perms: restore,
        };
        let identity = texts::CardIdentity::new(group, intent.chat_title, id, intent.user_name)
            .with_group_username(chat.username.as_deref());
        // Withdrawal and enforcement serialize here. A withdrawn match leaves
        // the ordinary gate untouched, including a service-first prompt.
        use texts::ProfileBanSource;
        let (guard, status_expiry, source) = match decision {
            Decision::Review(signal, context) => {
                return Ok(self
                    .request_profile_review(intent, gate, signal, context, &identity)
                    .await?);
            }
            Decision::StatusBan { rule, guard, expires } => (Some(guard), expires, ProfileBanSource::Status(rule)),
            Decision::LearnedName(hit) => (None, None, ProfileBanSource::LearnedName(hit)),
            Decision::Denylist { sample: Some(sample) } | Decision::Ban { sample: Some(sample) } => {
                let guard = self.db.teaching_guard.clone().read_owned().await;
                if !teaching::still_active(&self.db, &self.settings, group, sample).await {
                    return Ok(false);
                }
                // Resolve the public material number under the same guard as the match.
                // A missing display number must never affect enforcement or expose the private row ID.
                let material = self.db.teaching_material_id(sample).await.ok().flatten();
                let source = ProfileBanSource::Shared {
                    material,
                    rotated: !denied,
                };
                (Some(guard), None, source)
            }
            Decision::Denylist { sample: None } => (None, None, ProfileBanSource::Configured),
            Decision::Ban { sample: None } => (None, None, ProfileBanSource::Offer),
            Decision::Verify | Decision::Changed => return Ok(false),
        };
        {
            let state = self.raid_chat(group);
            let _joins = state.joins.lock().await;
            if self.db.active_raid(group).await?.is_some() {
                return Ok(false);
            }
            if gate.is_some() {
                if !self
                    .db
                    .claim_profile_gate(&sid, at, self.clock.unix_seconds(), intent.expires_at, reason)
                    .await?
                {
                    return Ok(false);
                }
            } else if let Err(error) = self.db.create_session_with_reason(intent, PENDING, Some(reason)).await {
                tracing::warn!(chat_id=group, user_id=id, %error, "profile ban intent unavailable");
                return Ok(false);
            }
        }
        // Persisting the intent can outlast a temporary emoji. A skipped call
        // has the same safe recovery path as a definitive Telegram refusal.
        // A moderator can withdraw another account's evidence during the live member check.
        // Recompute after reserving the intent. A stale or unavailable match resumes verification.
        let withdrawn = if let ProfileBanSource::LearnedName(hit) = &source {
            self.learned_name_match(group, user, at).await.as_ref() != Some(hit)
        } else {
            false
        };
        let result = if withdrawn || status_expiry.is_some_and(|expiry| expiry <= self.clock.unix_seconds()) {
            Ok(false)
        } else {
            self.bot.ban_and_revoke(group, id).await
        };
        drop(guard);
        match result {
            Ok(true) => {}
            Ok(false)
            | Err(TgError {
                code: 400 | 403 | 429, ..
            }) => {
                if let Some(gate) = gate {
                    self.db
                        .resume_profile_gate(&sid, gate.created_at, gate.expires_at, false)
                        .await?;
                } else {
                    self.finish_profile_intent(&sid, "cancelled", "profile_ban_refused")
                        .await?;
                }
                return Ok(false);
            }
            Err(_) => {
                if let Some(gate) = gate {
                    self.delete_prompt(gate).await;
                }
                self.profile_notice(group, &identity, false, source).await;
                // Membership can prove a ban exists but cannot identify who issued it.
                if self.bot.get_chat_member(group, id).await.is_ok_and(|m| {
                    m.user.id == id && m.user.raw["is_bot"] == false && m.status == "kicked" && m.until_date == Some(0)
                }) {
                    self.finish_profile_intent(&sid, "cancelled", "profile_ban_unattributed")
                        .await?;
                }
                return Ok(true);
            }
        }
        if let Some(gate) = gate {
            self.delete_prompt(gate).await;
        }
        self.confirm_profile_ban(intent, user, reason, &identity, source)
            .await?;
        Ok(true)
    }

    async fn request_profile_review(
        &self,
        intent: NewSession<'_>,
        gate: Option<&Session>,
        signal: texts::ProfileSignal,
        context: ReviewContext,
        identity: &texts::CardIdentity,
    ) -> Result<bool, DbError> {
        let (chat, sid) = (intent.chat_id, intent.sid);
        let Some(admin) = self.settings.admin_chat_id.filter(|&id| id != 0 && id != chat) else {
            return Ok(false);
        };
        // Do not hold this reader during assessment, which can itself look up
        // status and full-copy rules. Serialize card creation with withdrawal.
        let _reference_guard = if let ReviewContext::ListedReference { sample, .. } = &context {
            let guard = self.db.teaching_guard.clone().read_owned().await;
            if !teaching::still_active(&self.db, &self.settings, chat, *sample).await {
                return Ok(false);
            }
            Some(guard)
        } else {
            None
        };
        let now = self.clock.unix_seconds();
        let claim = {
            let state = self.raid_chat(chat);
            let _joins = state.joins.lock().await;
            if self.db.active_raid(chat).await?.is_some() {
                return Ok(false);
            }
            if gate.is_none() {
                self.db.create_session(intent).await?;
            }
            self.db
                .begin_review(
                    sid,
                    ReviewRequest {
                        reason: REVIEW,
                        flags: &[],
                        now,
                        manual: false,
                        limit: self.settings.review_cards_per_chat_per_10min,
                        timeout: self.settings.review_timeout,
                    },
                )
                .await?
        };
        if claim == ReviewClaim::Started {
            let kind = match (&signal, &context) {
                (
                    texts::ProfileSignal::Feedback(_),
                    ReviewContext::Feedback {
                        with_profile,
                        fingerprint,
                    },
                ) => {
                    let mode = if *with_profile { "p" } else { "u" };
                    format!("feedback:{mode}:{fingerprint}")
                }
                (texts::ProfileSignal::Name(reason), _) => name_tag(*reason).to_owned(),
                (texts::ProfileSignal::Status { rule, .. }, _) => format!("status:{rule}"),
                (
                    texts::ProfileSignal::Sample {
                        id, status: Some(rule), ..
                    },
                    _,
                ) => format!("sample:{id}:{rule}"),
                (texts::ProfileSignal::Sample { id, status: None, .. }, _) => format!("sample:{id}"),
                (
                    texts::ProfileSignal::ListedReference,
                    ReviewContext::ListedReference {
                        sample, fingerprint, ..
                    },
                ) => {
                    format!("reference:{sample}:{fingerprint}")
                }
                _ => REVIEW.to_owned(),
            };
            let mut text = texts::profile_review_card(
                identity,
                signal,
                matches!(
                    context,
                    ReviewContext::SamePack
                        | ReviewContext::Rule { same_pack: true, .. }
                        | ReviewContext::ListedReference { same_pack: true, .. }
                ),
                self.settings.review_timeout,
            );
            let profiles = self.profile_queue.get().map(AsRef::as_ref);
            let hint = crate::avatar::review_hint(&self.db, profiles, chat, intent.user_id, intent.now, now).await;
            if let Some(hint) = &hint {
                text.push('\n');
                text.push_str(&texts::escape(hint));
            }
            let action = |key| super::ButtonAction::CallbackData(format!("g:{key}:bio:{sid}"));
            let markup = super::InlineKeyboardMarkup {
                inline_keyboard: vec![vec![
                    super::button(texts::JOIN_REVIEW_RELEASE, action("p")),
                    super::button(texts::JOIN_REVIEW_BAN, action("k")),
                ]],
            };
            if let Ok(card) = self
                .bot
                .send_message(admin, &text, super::prompt_options(&markup))
                .await
                && card.chat.id == admin
                && card.message_id > 0
            {
                // The source prompt and headquarters card belong to different chats.
                let binding = [
                    kind,
                    admin.to_string(),
                    card.message_id.to_string(),
                    intent.now.to_string(),
                ];
                if self
                    .db
                    .transition(
                        sid,
                        Transition {
                            allowed_from: &["review"],
                            flags: Some(&binding),
                            ..Transition::to("review")
                        },
                    )
                    .await?
                {
                    if hint.is_none()
                        && !matches!(context, ReviewContext::Feedback { .. })
                        && profiles.is_some_and(|queue| queue.avatar.get().is_some())
                        && crate::avatar::enabled(&self.settings, chat)
                    {
                        let pending = AvatarReview {
                            sid: sid.to_owned(),
                            admin,
                            message: card.message_id,
                            joined: intent.now,
                            text,
                            markup,
                        };
                        let mut cards = self.avatar_reviews.lock().expect("avatar reviews lock poisoned");
                        let key = (chat, intent.user_id);
                        cards.remove(&key);
                        if cards.len() < MAX_AVATAR_REVIEWS
                            && pending.fresh(self.clock.unix_seconds(), self.settings.review_timeout)
                        {
                            cards.insert(key, pending);
                        }
                    }
                    if let Some(gate) = gate {
                        self.delete_prompt(gate).await;
                    }
                    return Ok(true);
                }
            }
        }
        if let Some(gate) = gate {
            if claim == ReviewClaim::Started {
                self.db
                    .resume_profile_gate(sid, gate.created_at, gate.expires_at, false)
                    .await?;
            }
        } else {
            // The caller creates a fresh PoW session with its full timeout.
            self.db
                .transition(
                    sid,
                    super::transition_at("cancelled", now, "profile_review_unavailable"),
                )
                .await?;
        }
        Ok(false)
    }

    pub(crate) async fn refresh_avatar_review(&self, chat: i64, user: i64) {
        // The classifier can finish while sendMessage or its binding is still in flight.
        let _guard = self.user_lock(chat, user).await;
        let Some(card) = self
            .avatar_reviews
            .lock()
            .expect("avatar reviews lock poisoned")
            .remove(&(chat, user))
        else {
            return;
        };
        let now = self.clock.unix_seconds();
        if !card.fresh(now, self.settings.review_timeout) {
            return;
        }
        let profiles = self.profile_queue.get().map(AsRef::as_ref);
        if let Some(hint) = crate::avatar::review_hint(&self.db, profiles, chat, user, card.joined, now).await
            && let Err(error) = self.apply_avatar_hint(chat, user, card, &hint).await
        {
            tracing::warn!(%error, "could not check pending avatar review");
        }
    }

    // Caller holds the member lock through the edit, just like the decision and expiry paths.
    async fn apply_avatar_hint(&self, chat: i64, user: i64, mut card: AvatarReview, hint: &str) -> Result<(), DbError> {
        let Some(session) = self.db.active_session(chat, user).await?.filter(|s| {
            s.sid == card.sid
                && s.profile_review()
                && s.decided_at.is_none()
                && s.expires_at > self.clock.unix_seconds()
        }) else {
            return Ok(());
        };
        let Some(binding) = review_binding(&session) else {
            return Ok(());
        };
        let now = self.clock.unix_seconds();
        if (binding.admin, binding.message, binding.joined) != (card.admin, card.message, card.joined)
            || self.settings.admin_chat_id != Some(card.admin)
            || !crate::avatar::enabled(&self.settings, chat)
            || !self
                .db
                .get_member(chat, user)
                .await?
                .is_some_and(|m| m.joined_at == Some(card.joined) && m.source.as_deref() != Some("left"))
            || self.db.card_names(chat, user).await?.1 != session.user_name.trim()
            || self.db.join_rule_exempt(chat, user, card.joined).await?
        {
            return Ok(());
        }
        if let Some(tag) = binding.name_tag {
            if !self.name_review_enabled(chat)
                || self
                    .db
                    .join_name_match(chat, user, card.joined, now, &session.user_name)
                    .await?
                    .map(name_tag)
                    != Some(tag)
            {
                return Ok(());
            }
        } else if binding.sample.is_none()
            && binding.status_rule.is_none()
            && !(self.settings.llm_bio_enabled_for(chat) && self.settings.llm_ban_enabled_for(chat))
        {
            return Ok(());
        }
        if let Some(sample) = binding.sample
            && !teaching::still_active(&self.db, &self.settings, chat, sample).await
        {
            return Ok(());
        }
        if binding.status_rule.is_some() && !status::enabled(&self.db, &self.settings, chat, now).await? {
            return Ok(());
        }
        if session.expires_at <= self.clock.unix_seconds().saturating_add(2) {
            return Ok(());
        }
        card.text.push('\n');
        card.text.push_str(&texts::escape(hint));
        let _ = timeout(
            Duration::from_secs(2),
            self.bot
                .edit_message_text(card.admin, card.message, &card.text, Some(&card.markup)),
        )
        .await;
        Ok(())
    }

    pub(crate) async fn profile_review_action<F>(
        &self,
        sid: &str,
        query: &CallbackQuery,
        approve: bool,
        after_ban: impl FnOnce(i64, User, i64, Option<Chat>) -> F,
    ) -> Result<&'static str, DbError>
    where
        F: std::future::Future<Output = ()>,
    {
        let Some(card) = query.message.as_ref() else {
            return Ok(texts::SESSION_GONE);
        };
        let Some(session) = self.db.get_session(sid).await?.filter(Session::profile_review) else {
            return Ok(texts::SESSION_GONE);
        };
        let (chat, user) = (session.chat_id, session.user_id);
        let _guard = self.user_lock(chat, user).await;
        let Some(session) = self
            .db
            .active_session(chat, user)
            .await?
            .filter(|s| s.sid == sid && s.profile_review())
        else {
            return Ok(texts::SESSION_GONE);
        };
        let Some(ReviewBinding {
            admin,
            message,
            joined,
            status_rule,
            sample,
            reference,
            name_tag: expected_name_tag,
            feedback,
        }) = review_binding(&session)
        else {
            return Ok(texts::SESSION_GONE);
        };
        if (expected_name_tag.is_none()
            && feedback.is_none()
            && sample.is_none()
            && status_rule.is_none()
            && !(self.settings.llm_bio_enabled_for(chat) && self.settings.llm_ban_enabled_for(chat)))
            || !self.settings.chat_allowed(chat)
            || self.settings.admin_chat_id != Some(admin)
            || admin == 0
            || admin == chat
            || card.chat.id != admin
            || card.message_id != message
            || session.expires_at <= self.clock.unix_seconds()
            || self.db.get_member(chat, user).await?.and_then(|m| m.joined_at) != Some(joined)
        {
            return Ok(texts::SESSION_GONE);
        }
        let actor = &query.from;
        if actor.id == user || actor.raw["is_bot"] != false || !self.gate_moderator(chat, actor).await {
            return Ok(texts::group(self.settings.group_language_for(chat)).admin_only);
        }
        // A sample may be withdrawn while the member is waiting. An authorized
        // release remains possible. A ban requires all of the original rules.
        let needs_profile = !approve && feedback.as_ref().is_some_and(|(with_profile, _)| *with_profile);
        let bound_profile =
            if needs_profile || sample.is_some() && !approve || sample.is_none() && status_rule.is_some() {
                if status_rule.is_some()
                    && !status::enabled(&self.db, &self.settings, chat, self.clock.unix_seconds()).await?
                {
                    return Ok(texts::SESSION_GONE);
                }
                let (rights, profile) =
                    tokio::join!(self.bot.get_chat_member(chat, self.bot.id), self.bot.profile_chat(user));
                let (Ok(me), Ok(profile)) = (rights, profile) else {
                    return Ok(texts::SESSION_GONE);
                };
                if me.user.id != self.bot.id || me.status != "administrator" || !me.can_restrict_members {
                    return Ok(texts::SESSION_GONE);
                }
                Some(profile)
            } else {
                None
            };
        let source = if sample.is_some() && !approve {
            let Ok(Ok(source)) = timeout(CHECK_TIMEOUT, self.bot.get_chat(chat)).await else {
                return Ok(texts::SESSION_GONE);
            };
            if source.id != chat || source.kind != "supergroup" {
                return Ok(texts::SESSION_GONE);
            }
            Some(source)
        } else {
            None
        };
        let Ok(live) = self.bot.get_chat_member(chat, user).await else {
            return Ok(texts::SESSION_GONE);
        };
        if live.user.id != user
            || live.user.raw["is_bot"] != false
            || !muted(&live)
            || session.expires_at <= self.clock.unix_seconds()
        {
            return Ok(texts::SESSION_GONE);
        }
        // Never let a stale name card authorize a ban after a rename,
        // a peer's release, or a change to the group's learning mode.
        if !approve && let Some(reason) = expected_name_tag {
            let name = user_name(&live.user);
            if !self.name_review_enabled(chat)
                || name != session.user_name
                || !self.bot.get_chat_member(chat, self.bot.id).await.is_ok_and(|me| {
                    me.user.id == self.bot.id && me.status == "administrator" && me.can_restrict_members
                })
                || self
                    .db
                    .join_name_match(chat, user, joined, self.clock.unix_seconds(), &name)
                    .await?
                    .map(name_tag)
                    != Some(reason)
                || session.expires_at <= self.clock.unix_seconds()
            {
                return Ok(texts::SESSION_GONE);
            }
        }
        if !approve
            && let Some((with_profile, expected)) = feedback
            && (!crate::feedback::enabled(&self.settings, chat)
                || user_name(&live.user) != session.user_name
                || !with_profile
                    && !self.bot.get_chat_member(chat, self.bot.id).await.is_ok_and(|me| {
                        me.user.id == self.bot.id && me.status == "administrator" && me.can_restrict_members
                    })
                || self
                    .feedback_match(chat, &live.user, joined, bound_profile.as_ref())
                    .await?
                    .is_none_or(|(_, actual)| actual != expected)
                || session.expires_at <= self.clock.unix_seconds())
        {
            return Ok(texts::SESSION_GONE);
        }
        let guard = if let Some(profile) = bound_profile {
            let guard = self.db.teaching_guard.clone().read_owned().await;
            if let Some(source) = &source {
                let matches = if let Some(fingerprint) = &reference {
                    let Some(id) = sample else {
                        return Ok(texts::SESSION_GONE);
                    };
                    self.reference_matches(source, &live.user, &profile, joined, id, fingerprint)
                        .await?
                } else {
                    self.profile_copy_match(source, &live.user, &profile)
                        .await?
                        .map(|hit| hit.id)
                        == sample
                };
                if !matches {
                    return Ok(texts::SESSION_GONE);
                }
            }
            if status_rule.is_some() && self.profile_status_rule(chat, user, &profile).await? != status_rule
                || session.expires_at <= self.clock.unix_seconds()
            {
                return Ok(texts::SESSION_GONE);
            }
            Some(guard)
        } else {
            None
        };
        let result = if approve {
            if !self.finalize_pass_locked(&session, None, Some(actor), true).await? {
                return Ok(texts::SESSION_GONE);
            }
            drop(guard);
            if let Err(error) = status::revoke(&self.db, &self.settings, chat, user, self.clock.unix_seconds()).await {
                tracing::warn!(%error, "could not retract status evidence");
            }
            if self.db.verification_action_unapplied(chat, user, sid).await? {
                texts::PROFILE_RELEASE_QUEUED
            } else {
                texts::DONE
            }
        } else {
            let now = self.clock.unix_seconds();
            if self.db.join_rule_exempt(chat, user, joined).await?
                || !self
                    .db
                    .claim_profile_gate(sid, joined, now, now.saturating_add(RECHECK_SECS), "profile_manual")
                    .await?
            {
                return Ok(texts::SESSION_GONE);
            }
            let result = self.bot.ban_and_revoke(chat, user).await;
            drop(guard);
            match result {
                Ok(true) => {
                    let at = self.clock.unix_seconds();
                    self.db
                        .record_ban(
                            chat,
                            user,
                            &user_name(&live.user),
                            live.user.username.as_deref(),
                            at,
                            Some(actor.id),
                        )
                        .await?;
                    // The confirmed ban and its learning evidence must share the same decision timestamp.
                    let recorded = self
                        .finish_profile_intent_at(sid, "failed", &format!("admin:{}", actor.id), at)
                        .await?;
                    self.capture_gate(&session, at, learner_features::Event::Outcome("admin_kick"))
                        .await;
                    // Still under the member lock, after both durable writes and
                    // after dropping the reader that would block status learning.
                    if recorded {
                        after_ban(chat, live.user, at, source).await;
                    }
                    self.purge_profile_posts(chat, user, joined).await?;
                    texts::DONE
                }
                Ok(false)
                | Err(TgError {
                    code: 400 | 403 | 429, ..
                }) => {
                    self.db
                        .transition(
                            sid,
                            Transition {
                                allowed_from: &[PENDING],
                                reason: Some(REVIEW),
                                expires_at: Some(session.expires_at),
                                ..Transition::to("review")
                            },
                        )
                        .await?;
                    return Ok(texts::JOIN_REVIEW_DECLINED);
                }
                Err(_) => texts::JOIN_REVIEW_UNKNOWN,
            }
        };
        let identity = texts::CardIdentity::new(chat, &session.chat_title, user, &session.user_name);
        let text = texts::profile_decision_result(&identity, result);
        safe(
            self.bot.edit_message_text(admin, message, &text, None),
            "close profile review",
        )
        .await;
        Ok(result)
    }

    pub(super) async fn expire_profile_review(&self, session: &Session) -> Result<(), DbError> {
        let (chat, user) = (session.chat_id, session.user_id);
        if !self.settings.chat_allowed(chat) || self.db.active_raid(chat).await?.is_some() {
            return Ok(());
        }
        let Ok(member) = self.bot.get_chat_member(chat, user).await else {
            return Ok(());
        };
        if member.user.id != user || member.user.raw["is_bot"] != false {
            return Ok(());
        }
        if !muted(&member) {
            if matches!(
                member.status.as_str(),
                "left" | "kicked" | "administrator" | "creator" | "member" | "restricted"
            ) {
                self.db
                    .transition(
                        &session.sid,
                        super::transition_at("cancelled", self.clock.unix_seconds(), "profile_changed"),
                    )
                    .await?;
            }
            return Ok(());
        }
        if let Some(ReviewBinding {
            admin, message: card, ..
        }) = review_binding(session)
            && self.settings.admin_chat_id == Some(admin)
        {
            safe(self.bot.delete_message(admin, card), "expire profile review").await;
        }
        let now = self.clock.unix_seconds();
        if self
            .db
            .resume_profile_gate(
                &session.sid,
                now,
                now.saturating_add(self.settings.verify_timeout),
                true,
            )
            .await?
        {
            self.send_direct_prompt(session.chat_id, session.user_id, &session.user_name, &session.sid, None)
                .await?;
        }
        Ok(())
    }

    async fn profile_notice(
        &self,
        group: i64,
        identity: &texts::CardIdentity,
        confirmed: bool,
        source: texts::ProfileBanSource,
    ) {
        if let Some(admin) = self
            .settings
            .admin_chat_id
            .filter(|&admin| admin != 0 && admin != group)
        {
            let text = texts::profile_decision_notice(identity, confirmed, source);
            safe(
                self.bot.send_message(admin, &text, Default::default()),
                "profile ban notice",
            )
            .await;
        }
    }

    async fn finish_profile_intent(&self, sid: &str, status: &str, reason: &str) -> Result<bool, DbError> {
        self.finish_profile_intent_at(sid, status, reason, self.clock.unix_seconds())
            .await
    }

    async fn finish_profile_intent_at(&self, sid: &str, status: &str, reason: &str, at: i64) -> Result<bool, DbError> {
        self.db
            .transition(
                sid,
                Transition {
                    allowed_from: &[PENDING],
                    ..super::transition_at(status, at, reason)
                },
            )
            .await
    }

    async fn confirm_profile_ban(
        &self,
        intent: NewSession<'_>,
        user: &User,
        reason: &str,
        identity: &texts::CardIdentity,
        source: texts::ProfileBanSource,
    ) -> Result<(), DbError> {
        self.db
            .record_ban(
                intent.chat_id,
                user.id,
                intent.user_name,
                user.username.as_deref(),
                self.clock.unix_seconds(),
                None,
            )
            .await?;
        self.finish_profile_intent(intent.sid, "failed", reason).await?;
        self.profile_notice(intent.chat_id, identity, true, source).await;
        self.purge_profile_posts(intent.chat_id, user.id, intent.now).await
    }

    async fn purge_profile_posts(&self, chat: i64, user: i64, at: i64) -> Result<(), DbError> {
        let posts = self.db.user_messages(chat, user, at, 100).await?;
        if !posts.is_empty() && safe(self.bot.delete_messages(chat, &posts), "purge profile spam").await == Some(true) {
            self.db.forget_messages(chat, &posts).await?;
        }
        Ok(())
    }

    /// Never attribute a later human ban to a pending API call. A later join
    /// also owns its own mute, even if the permissions happen to be identical.
    pub(crate) async fn observe_profile_event(
        &self,
        event: &ChatMemberUpdated,
        joining: bool,
    ) -> Result<bool, DbError> {
        let (chat, user) = (event.chat.id, event.new_chat_member.user.id);
        if !joining && (event.from.id == self.bot.id || event.old_chat_member.user.id != user) {
            return Ok(false);
        }
        let Some(last) = self.db.last_session(chat, user).await? else {
            return Ok(false);
        };
        if joining
            && event.date <= last.created_at
            && (last.status == PENDING
                || matches!(
                    last.reason.as_deref(),
                    Some("profile_ban_unconfirmed" | "profile_ban" | DENIED | LEARNED_NAME)
                ))
        {
            return Ok(true);
        }
        if last.status == PENDING && event.date >= last.created_at {
            self.finish_profile_intent(&last.sid, "cancelled", "profile_ban_superseded")
                .await?;
        }
        Ok(false)
    }

    pub(super) async fn reconcile_profile_ban(&self, intent: &Session) -> Result<(), DbError> {
        let (chat, user, sid) = (intent.chat_id, intent.user_id, &intent.sid);
        let Some(latest) = self.db.last_session(chat, user).await? else {
            return Ok(());
        };
        if latest.sid != *sid || !self.settings.chat_allowed(chat) {
            return self
                .finish_profile_intent(sid, "cancelled", "profile_ban_superseded")
                .await
                .map(|_| ());
        }
        let now = self.clock.unix_seconds();
        if latest.status != PENDING || latest.expires_at > now {
            return Ok(());
        }
        self.db
            .transition(
                sid,
                Transition {
                    allowed_from: &[PENDING],
                    expires_at: Some(now.saturating_add(RECHECK_SECS)),
                    ..Transition::to(PENDING)
                },
            )
            .await?;
        let Ok(member) = self.bot.get_chat_member(chat, user).await else {
            return Ok(());
        };
        if member.user.id != user || member.user.is_bot || member.user.raw["is_bot"] != false {
            return Ok(());
        }
        if member.status == "kicked" && member.until_date == Some(0) {
            return self
                .finish_profile_intent(sid, "cancelled", "profile_ban_unattributed")
                .await
                .map(|_| ());
        }
        if !muted(&member) {
            if matches!(
                member.status.as_str(),
                "member" | "left" | "creator" | "administrator" | "restricted"
            ) || member.status == "kicked" && member.until_date.is_some_and(|until| until > 0)
            {
                self.finish_profile_intent(sid, "cancelled", "profile_ban_superseded")
                    .await?;
            }
            return Ok(());
        }
        if self.db.get_member(chat, user).await?.and_then(|m| m.joined_at) != Some(intent.created_at) {
            return self
                .finish_profile_intent(sid, "cancelled", "profile_ban_superseded")
                .await
                .map(|_| ());
        }
        {
            let state = self.raid_chat(chat);
            let _joins = state.joins.lock().await;
            if self.db.active_raid(chat).await?.is_some() {
                return Ok(());
            }
            let now = self.clock.unix_seconds();
            if !self
                .db
                .resume_profile_gate(sid, now, now.saturating_add(self.settings.verify_timeout), true)
                .await?
            {
                return Ok(());
            }
        }
        self.send_direct_prompt(chat, user, &intent.user_name, sid, member.user.language_code.as_deref())
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::UNIX_EPOCH;

    use super::*;
    use crate::clock::TestClock;
    use crate::config::Settings;
    use crate::db::Db;
    use crate::gate::capd::{CapClient, CapConfig};
    use crate::gate::verifier::button;
    use crate::tg::Bot;
    use crate::tg::testing::FakeTelegram;
    use crate::tg::types::{ButtonAction, InlineKeyboardMarkup};

    fn fixture(db: Db, options: &[(&str, &str)]) -> (Verifier, Arc<FakeTelegram>, Arc<TestClock>) {
        let settings = Arc::new(
            Settings::from_pairs(
                [
                    ("BOT_TOKEN", "91:TEST"),
                    ("CAP_ADMIN_KEY", "test-admin-key"),
                    ("PUBLIC_BASE_URL", "https://gate.example.test"),
                    ("ADMIN_CHAT_ID", "-100999"),
                    ("MODERATION_MODE", "enforce"),
                    ("LEARNER_MODE", "on"),
                    ("JOIN_RULES", "auto"),
                ]
                .into_iter()
                .chain(options.iter().copied()),
            )
            .unwrap(),
        );
        let cap = CapClient::new(
            reqwest::Client::new(),
            CapConfig {
                base_url: "http://127.0.0.1:1".to_owned(),
                admin_key: settings.cap_admin_key.clone(),
                key_name: settings.cap_site_key_name.clone(),
                public_origin: settings.public_origin().to_owned(),
                hashwx_difficulty: settings.cap_hashwx_difficulty,
                block_agents: settings.cap_block_agents.clone(),
                behavior: settings.cap_behavior.clone(),
                detect_automated_interactions: settings.cap_detect_automated_interactions,
            },
        )
        .unwrap();
        let wire = Arc::new(FakeTelegram::default());
        let clock = Arc::new(TestClock::new(UNIX_EPOCH + Duration::from_secs(100)));
        let bot = Bot::new(wire.clone(), 91, "fixture_gate_bot");
        let verifier = Verifier::new(bot, db, Arc::new(cap), settings, clock.clone());
        (verifier, wire, clock)
    }

    fn bio_profile() -> Chat {
        Chat::from_raw(serde_json::json!({"id":42,"type":"private","first_name":"範例","bio":"出售代充"}))
    }

    fn feedback_rule() -> crate::feedback::Rule {
        use crate::feedback::Signal;
        crate::feedback::Rule {
            pair: [Signal::BioAd, Signal::NoUsername],
            removed: 12,
            controls: 20,
            points: 80,
        }
    }

    #[test]
    fn feedback_card_binds_the_rule_and_observed_identity_but_not_changing_counts() {
        use serde_json::json;
        let user = User::from_raw(json!({"id":42,"is_bot":false,"first_name":"範例"}));
        let mut profile = bio_profile();
        let rule = feedback_rule();
        let signature = |rule, user: &User, profile: Option<&Chat>| {
            feedback_fingerprint(&[3; 32], rule, -100123, user, 100, profile)
        };
        let original = signature(rule, &user, Some(&profile));
        assert_eq!(original.len(), 32);
        assert_eq!(
            original,
            signature(crate::feedback::Rule { removed: 13, ..rule }, &user, Some(&profile))
        );
        let mut changed = rule;
        changed.pair[1] = crate::feedback::Signal::Premium;
        assert_ne!(original, signature(changed, &user, Some(&profile)));
        assert_ne!(original, signature(rule, &user, None));
        let mut renamed = user.clone();
        renamed.username = Some("alice".to_owned());
        assert_ne!(original, signature(rule, &renamed, Some(&profile)));
        profile.bio = None;
        assert_ne!(original, signature(rule, &user, Some(&profile)));
    }

    #[tokio::test]
    async fn local_rule_opens_only_a_review_and_disappears_when_its_history_is_reversed() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synthetic.db");
        let db = Db::open(&path).await.unwrap();
        // An unrelated configured denylist enables the ordinary bio lookup without any AI call.
        let (verifier, wire, clock) = fixture(
            db.clone(),
            &[
                ("ALLOWED_CHAT_IDS", "-100123"),
                ("GATE_BIO_DENYLIST", &digest("gate-bio-v1:example_seller")),
            ],
        );
        let now = 4_000_000;
        clock.set(UNIX_EPOCH + Duration::from_secs(now as u64));
        let chat = Chat::from_raw(json!({"id":-100123,"type":"supergroup","title":"Example Group"}));
        let user = User::from_raw(json!({"id":42,"is_bot":false,"first_name":"範例"}));
        let profile = bio_profile();
        assert!(verifier.settings.bio_denylist_enabled_for(chat.id));
        let observed = learner_features::sweep_profile(&db, chat.id, &user, now, Some(&profile), None).await;
        assert_eq!(
            observed.bio.unwrap().flags,
            learner_features::HAS_BIO | learner_features::BIO_AD
        );
        db.record_join(chat.id, user.id, now, "join", None, &user.first_name)
            .await
            .unwrap();
        db.feature_key(chat.id, now, [3; 32]).await.unwrap();
        let sql = rusqlite::Connection::open(&path).unwrap();
        sql.execute_batch(
            "WITH RECURSIVE users(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM users WHERE id<20)
             INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,
                 join_profile_fetched_at,join_bio_flags,join_has_username,join_name_kind,join_name_script,join_name_styled,join_is_premium,
                 updated_at,expires_at)
             SELECT -100123,id,1,3700000,3700000,0,3700001,CASE WHEN id<=10 THEN 5 ELSE 0 END,
                 id>10,'other','cjk',0,0,3999900,4100000 FROM users;
             UPDATE learner_member_features SET outcome='admin_kick',outcome_at=3800000+user_id%2*90000,
                 actioned_at=3800000+user_id%2*90000,frozen_at=3800000+user_id%2*90000 WHERE user_id<=10;
             INSERT INTO bans(chat_id,user_id,banned_at,by_id)
                 SELECT chat_id,user_id,outcome_at,81 FROM learner_member_features WHERE user_id<=10;
             INSERT INTO learner_feature_removals SELECT chat_id,user_id,episode,outcome_at
                 FROM learner_member_features WHERE user_id<=10;
             INSERT INTO members(chat_id,user_id,source,joined_at,updated_at)
                 SELECT chat_id,user_id,'join',joined_at,updated_at FROM learner_member_features WHERE user_id BETWEEN 11 AND 20;
             INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
                 SELECT 'control-'||user_id,'direct',chat_id,user_id,'passed',joined_at,joined_at+60,joined_at+30,'cap_ok'
                 FROM learner_member_features WHERE user_id BETWEEN 11 AND 20;"
        ).unwrap();
        let summary =
            async || crate::feedback::Model::learn(&db.feedback_samples(chat.id, now).await.unwrap()).summary();
        let before = summary().await;
        assert_eq!((before.removed, before.regular, before.released), (10, 10, 0));
        assert!(
            verifier
                .feedback_match(chat.id, &user, now, None)
                .await
                .unwrap()
                .is_none()
        );
        let rule = verifier
            .feedback_match(chat.id, &user, now, Some(&profile))
            .await
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(rule.pair, feedback_rule().pair);
        assert_eq!((rule.removed, rule.controls), (10, 10));
        let checks = ProfileChecks {
            bio: true,
            judge: None,
            name: false,
            held_status: None,
            feedback: true,
        };
        let assess = async || verifier.assess_join_profile(&chat, &user, now, checks).await.unwrap();
        let live = |current: &User| {
            wire.push_result("getChat", Ok(profile.raw.clone()));
            wire.push_result(
                "getChatMember",
                Ok(json!({"status":"administrator","can_restrict_members":true,
                "user":{"id":91,"is_bot":true}})),
            );
            wire.push_result(
                "getChatMember",
                Ok(json!({"status":"restricted","is_member":true,
                "can_send_messages":false,"until_date":0,"user":current.raw})),
            );
        };
        live(&User::from_raw(json!({"id":42,"is_bot":false,"first_name":"changed"})));
        assert!(matches!(assess().await, Decision::Verify));
        live(&user);
        assert!(matches!(
            assess().await,
            Decision::Review(
                texts::ProfileSignal::Feedback(_),
                ReviewContext::Feedback { with_profile: true, .. }
            )
        ));
        sql.execute(
            "INSERT INTO member_meta(chat_id,user_id,approved) VALUES(-100123,42,1)",
            [],
        )
        .unwrap();
        assert!(matches!(assess().await, Decision::Verify));
        sql.execute_batch(
            "UPDATE member_meta SET approved=0 WHERE user_id=42;
            UPDATE learner_member_features SET reversed_at=4000000 WHERE user_id<=10;",
        )
        .unwrap();
        let after = summary().await;
        assert_eq!((after.removed, after.regular, after.released), (0, 10, 0));
        assert!(after.rules.is_empty());
        assert!(
            verifier
                .feedback_match(chat.id, &user, now, Some(&profile))
                .await
                .unwrap()
                .is_none()
        );
        wire.push_result("getChat", Ok(profile.raw.clone()));
        assert!(matches!(assess().await, Decision::Verify));
        assert_eq!(wire.calls().len(), 7);
        assert_eq!(
            wire.calls()
                .iter()
                .filter(|(method, _)| method == "getChatMember")
                .count(),
            4
        );
        assert_eq!(wire.calls().iter().filter(|(method, _)| method == "getChat").count(), 3);
    }

    #[tokio::test]
    async fn withdrawn_feedback_review_refuses_a_ban_but_still_allows_manual_release() {
        use serde_json::json;
        let db = Db::open(":memory:").await.unwrap();
        let (verifier, wire, _) = fixture(db.clone(), &[]);
        let chat = -100123;
        let user = User::from_raw(json!({"id":42,"is_bot":false,"first_name":"範例"}));
        let profile = bio_profile();
        let name = user_name(&user);
        let rule = feedback_rule();
        db.record_join(chat, user.id, 100, "join", None, &name).await.unwrap();
        let intent = NewSession {
            sid: "feedback-review",
            kind: "direct",
            chat_id: chat,
            chat_title: "Example Group",
            user_id: user.id,
            user_name: &name,
            now: 100,
            expires_at: 130,
            query_id: None,
            user_chat_id: None,
            restore_perms: None,
        };
        let key = db.feature_key(chat, 100, [3; 32]).await.unwrap();
        let fingerprint = feedback_fingerprint(&key, rule, chat, &user, 100, Some(&profile));
        assert!(
            verifier
                .request_profile_review(
                    intent,
                    None,
                    texts::ProfileSignal::Feedback(rule),
                    ReviewContext::Feedback {
                        with_profile: true,
                        fingerprint: fingerprint.clone()
                    },
                    &texts::CardIdentity::new(chat, "Example Group", user.id, &name),
                )
                .await
                .unwrap()
        );
        let session = db.get_session(intent.sid).await.unwrap().unwrap();
        assert_eq!(review_binding(&session).unwrap().feedback, Some((true, fingerprint)));
        let flags = session.flags.unwrap();
        assert!(!flags.contains(&name));
        assert!(!flags.contains(profile.bio.as_deref().unwrap()));
        let query = CallbackQuery::from_raw(json!({
            "from":{"id":7,"is_bot":false,"first_name":"moderator"},
            "message":{"message_id":1,"chat":{"id":-100999}}
        }));
        for approve in [false, true] {
            wire.push_result("getChatMember", Ok(json!({"status":"creator","user":query.from.raw})));
            if !approve {
                wire.push_result("getChat", Ok(profile.raw.clone()));
                wire.push_result(
                    "getChatMember",
                    Ok(json!({"status":"administrator","can_restrict_members":true,
                    "user":{"id":91,"is_bot":true}})),
                );
            }
            wire.push_result(
                "getChatMember",
                Ok(json!({"status":"restricted","is_member":true,
                "can_send_messages":false,"until_date":0,"user":user.raw})),
            );
            let result = verifier
                .profile_review_action(intent.sid, &query, approve, |_, _, _, _| async {
                    panic!("a withdrawn rule must not authorize a ban")
                })
                .await
                .unwrap();
            assert_eq!(result, if approve { texts::DONE } else { texts::SESSION_GONE });
        }
        assert_eq!(db.get_session(intent.sid).await.unwrap().unwrap().status, "passed");
        assert!(!wire.calls().iter().any(|(method, _)| method == "banChatMember"));
        assert_eq!(wire.calls().iter().filter(|(method, _)| method == "getChat").count(), 1);
    }

    #[tokio::test]
    async fn late_avatar_hint_only_edits_the_original_open_review() {
        let db = Db::open(":memory:").await.unwrap();
        let (verifier, wire, clock) = fixture(db.clone(), &[]);
        let settings = &verifier.settings;
        let (chat, user, joined) = (-100123, 42, 100);
        let _guard = verifier.user_lock(chat, user).await;
        let name = "77X 黑充渠道 89";
        db.record_join(chat, user, joined, "join", None, name).await.unwrap();
        let intent = NewSession {
            sid: "review",
            kind: "direct",
            chat_id: chat,
            chat_title: "Example Group",
            user_id: user,
            user_name: name,
            now: joined,
            expires_at: joined + 30,
            query_id: None,
            user_chat_id: None,
            restore_perms: None,
        };
        let identity = texts::CardIdentity::new(chat, intent.chat_title, user, name);
        assert!(
            verifier
                .request_profile_review(
                    intent,
                    None,
                    texts::ProfileSignal::Name(NameMatch::Promo),
                    ReviewContext::Bio,
                    &identity,
                )
                .await
                .unwrap()
        );
        assert!(verifier.avatar_reviews.lock().unwrap().is_empty());
        let sent = &wire.calls()[0].1;
        let card = |sid: &str, message| AvatarReview {
            sid: sid.to_owned(),
            admin: -100999,
            message,
            joined,
            text: sent["text"].as_str().unwrap().to_owned(),
            markup: InlineKeyboardMarkup {
                inline_keyboard: vec![vec![
                    button(
                        texts::JOIN_REVIEW_RELEASE,
                        ButtonAction::CallbackData("g:p:bio:review".into()),
                    ),
                    button(
                        texts::JOIN_REVIEW_BAN,
                        ButtonAction::CallbackData("g:k:bio:review".into()),
                    ),
                ]],
            },
        };
        let edit = |sid, message| verifier.apply_avatar_hint(chat, user, card(sid, message), "<hint>");
        edit("review", 1).await.unwrap();
        let calls = wire.calls();
        assert_eq!(calls.len(), 2);
        let (method, body) = &calls[1];
        assert_eq!(method, "editMessageText");
        assert_eq!(body["chat_id"], sent["chat_id"]);
        assert_eq!(body["message_id"], 1);
        assert_eq!(body["reply_markup"], sent["reply_markup"]);
        assert_eq!(
            body["text"],
            format!("{}\n&lt;hint&gt;", sent["text"].as_str().unwrap())
        );
        edit("old", 1).await.unwrap();
        edit("review", 2).await.unwrap();
        db.record_seen(chat, user, None, "alice", joined + 1).await.unwrap();
        edit("review", 1).await.unwrap();
        db.record_seen(chat, user, None, name, joined + 2).await.unwrap();
        clock.advance(Duration::from_secs(settings.review_timeout as u64));
        edit("review", 1).await.unwrap();
        clock.set(UNIX_EPOCH + Duration::from_secs(103));
        assert!(db.transition("review", Transition::to("passed")).await.unwrap());
        edit("review", 1).await.unwrap();
        assert_eq!(wire.calls().len(), 2);
    }
}
