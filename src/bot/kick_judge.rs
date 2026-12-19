//! A moderator removal selects an account, never an unconditional list of examples.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::time::Duration;

use tokio::time::timeout;
use tracing::Instrument;

use super::Dispatcher;
use super::kick_teaching::KickAuthor;
use crate::db::{Db, KickJob};
use crate::gate::verifier::digest;
use crate::judge::{self, JudgeInput, JudgeOutcome, KickContext};
use crate::kick_history::{self, Item};
use crate::model::Authored;
use crate::moderation;
use crate::spam::{self, Prepared, RegistrySnapshot};
use crate::teaching::{self, Scope, Signature};
use crate::tg::media::MediaRef;
use crate::tg::types::Chat;

fn exempt(prepared: &Prepared, registry: &RegistrySnapshot) -> bool {
    prepared.destinations.iter().any(|dest| {
        registry.exempts(dest) || spam::url_host_key(dest).is_some_and(|host| registry.allowlist.contains(&host))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Evidence {
    Insufficient,
    Commercial,
    RoutedOffer,
    PaidImageRequest,
}

impl Evidence {
    fn supports_rotation(self) -> bool {
        matches!(self, Self::RoutedOffer | Self::PaidImageRequest)
    }
}

// Admission runs after assessment. Only a standalone destination requires both parsers
// to identify exactly the same single Telegram address.
fn profile_sample(
    authored: &Authored,
    prepared: &Prepared,
    registry: &RegistrySnapshot,
    redacted: &str,
) -> Option<(Option<Authored>, Evidence)> {
    if !authored.entities.is_empty()
        || !authored.button_urls.is_empty()
        || authored.has_media
        || authored.has_rich_message
        || matches!(redacted, "[no recognized content]" | "[sensitive content omitted]")
        || authored.text.trim_start().starts_with('/')
        || moderation::manual_caution(&authored.text)
        || exempt(prepared, registry)
    {
        return None;
    }
    let offer = spam::profile_offer::kick_candidate(prepared, registry)?;
    if offer.paid_image_request && !offer.independent_offer {
        // Pricing and a call for submissions can corroborate an owner example,
        // but never authorize a standalone destination or a strong pair.
        return Some((None, Evidence::PaidImageRequest));
    }
    let external = prepared.destinations.iter().any(|d| d.kind == spam::DestKind::Url);
    let target = offer.target.filter(|target| {
        !external
            && prepared.destinations.len() == 1
            && teaching::destinations(authored).as_slice() == std::slice::from_ref(target)
    });
    Some((
        target.map(|text| Authored {
            text,
            ..Default::default()
        }),
        if !offer.can_learn || external && !offer.independent_offer {
            Evidence::Insufficient
        } else if offer.independent_offer {
            Evidence::RoutedOffer
        } else {
            Evidence::Commercial
        },
    ))
}

/// The backfill caller supplies the same source-specific exemptions as a live removal.
/// Only the review-only writer may use the returned owner ID, and must recheck it.
pub(crate) async fn rotated_bio_sample(
    db: &Db,
    scope: &Scope,
    bio: &str,
    registry: &RegistrySnapshot,
    now: i64,
) -> Option<(Signature, i64)> {
    let authored = Authored {
        text: bio.to_owned(),
        ..Default::default()
    };
    let prepared = spam::prepare(&authored);
    let redacted = spam::profile_offer::redact_kick_bio(&prepared);
    let (_, evidence) = profile_sample(&authored, &prepared, registry, &redacted)?;
    if !evidence.supports_rotation() {
        return None;
    }
    let key = db.teaching_key(scope, now).await.ok()?;
    let signature = Signature::build(&key, &authored, None, None)?;
    let owner = teaching::rotated_owner(db, scope, &signature).await?;
    Some((signature, owner))
}

fn text_evidence(prepared: &Prepared, registry: &RegistrySnapshot) -> Evidence {
    if spam::profile_offer::buyer_update(prepared) || spam::excluded_offer(prepared) {
        return Evidence::Insufficient;
    }
    if spam::explicit_offer(prepared, registry) {
        return Evidence::RoutedOffer;
    }
    if let Some(offer) = spam::profile_offer::kick_candidate(prepared, registry) {
        if offer.independent_offer {
            return Evidence::RoutedOffer;
        }
        if offer.paid_image_request {
            return Evidence::PaidImageRequest;
        }
        if offer.can_learn {
            return Evidence::Commercial;
        }
    }
    // A route or a long greeting alone cannot establish a promotion. Require
    // an actual solicitation outside the URL or handle, even for a perfect score.
    let spans = spam::visible_destination_ranges(&prepared.original, &prepared.destinations);
    let prose = spam::normalization::normalize(&spam::strip_ranges(&prepared.original, spans));
    if !prepared.destinations.is_empty()
        && spam::seller_context(&prose)
        && [
            "立即领取",
            "免费领取",
            "限时领取",
            "点击领取",
            "进群领取",
            "量大从优",
            "有量来谈",
            "有量私聊",
        ]
        .iter()
        .any(|term| prose.contains(term))
    {
        Evidence::Commercial
    } else {
        Evidence::Insufficient
    }
}

impl Dispatcher {
    pub(super) async fn judge_kick_samples(
        &self,
        scope: &Scope,
        job: KickJob,
        chat: &Chat,
        author: &KickAuthor,
        mut items: Vec<Item>,
    ) {
        if !kick_history::enabled(&self.settings, chat.id) || !scope.chats.contains(&chat.id) {
            return;
        }
        let Some(judge) = &self.moderation.judge else { return };
        let key = self.db.teaching_key(scope, self.clock.unix_seconds()).await;
        let mut allowed = moderation::allowlist(chat.username.as_deref(), &self.bot.username);
        for name in &author.aliases {
            allowed.insert(name.trim_start_matches('@').to_ascii_lowercase());
        }
        let current = |id| self.db.kick_teaching_current(scope, job, self.clock.unix_seconds(), id);
        let deadline = judge::call_timeout(&self.settings) + Duration::from_millis(250);
        let cache_scope = digest(&format!("kick-assessment-v1:{}", chat.id));
        let mut seen = HashSet::new();
        let version_of = |item: &Item| self.moderation.kick_history.version(chat.id, author.id, item);
        // Review the moderator's selection first, then the profile and likely promotions.
        items.sort_by_cached_key(|item| {
            let text = &item.authored.text;
            let ad = spam::profile_ad_lexicon(&spam::normalization::normalize(text));
            let route = !teaching::destinations(&item.authored).is_empty();
            Reverse((
                item.explicit_reply,
                version_of(item).rapid_edit,
                ad,
                route || item.file.is_some(),
                item.at,
                item.message_id,
            ))
        });
        let profile = author
            .bio
            .as_ref()
            .filter(|text| self.settings.llm_bio_enabled_for(chat.id) && !text.trim().is_empty())
            .map(|text| Authored {
                text: text.clone(),
                ..Default::default()
            });
        // The same extract is the sole profile text permitted as a subject or as context.
        let redacted_bio = profile
            .as_ref()
            .map(|bio| spam::profile_offer::redact_kick_bio(&spam::prepare(bio)));
        let media_enabled = self.settings.llm_media_enabled_for(chat.id);
        if profile.is_none() {
            tracing::info!(kind = "bio", reason = "no_eligible_bio", "kick sample skipped");
        }
        let (selected, history) = items.split_at(items.partition_point(|item| item.explicit_reply));
        let candidates = selected
            .iter()
            .map(|item| (&item.authored, Some(item)))
            .chain(profile.iter().map(|bio| (bio, None)))
            .chain(history.iter().map(|item| (&item.authored, Some(item))));
        for (index, (authored, item)) in candidates.enumerate() {
            let is_bio = item.is_none();
            let file = item.and_then(|i| i.file.as_ref());
            let kind = if is_bio {
                "bio"
            } else if file.is_some() {
                "media"
            } else {
                "text"
            };
            let span = tracing::info_span!("kick_assessment", kind, ordinal = index + 1);
            let skip = |reason: &'static str| tracing::info!(parent: &span, reason, "kick sample skipped");
            let prepared = spam::prepare(authored);
            let snapshot = || {
                self.db
                    .registry_snapshot(chat.id, &prepared, allowed.clone(), self.clock.unix_seconds(), None)
            };
            let mut version = item.map(version_of);
            let message_id = version.as_ref().map(|v| v.message_id);
            let (input, post, bytes) = if let Some(item) = item {
                if file.is_some() && !media_enabled
                    || file.is_none() && authored.text.trim().is_empty()
                    || authored
                        .entities
                        .iter()
                        .any(|e| matches!(e.kind.as_str(), "code" | "pre" | "email" | "phone_number"))
                    || !authored.button_urls.is_empty()
                    || authored.text.trim_start().starts_with('/')
                    || moderation::manual_caution(&authored.text)
                {
                    skip("ineligible_content");
                    continue;
                }
                let Ok(registry) = snapshot().await else {
                    skip("registry_unavailable");
                    continue;
                };
                if exempt(&prepared, &registry) {
                    skip("exempt");
                    continue;
                }
                let Ok(key) = &key else {
                    skip("teaching_key_unavailable");
                    continue;
                };
                let Some(signature) = Signature::build(key, authored, file, None) else {
                    skip("invalid_signature");
                    continue;
                };
                let identity = signature.identity();
                if signature.format == teaching::Format::Destination || seen.contains(&identity) {
                    skip("bare_route_or_duplicate");
                    continue;
                }
                // A selected, unedited reply remains the judged subject. A separate
                // current version may attest to an edit of the very same material.
                if let Some(primary) = &mut version
                    && item.explicit_reply
                    && !primary.rapid_edit
                    && file.is_none()
                {
                    for other in history {
                        let duplicate = version_of(other);
                        if duplicate.rapid_edit
                            && duplicate.message_id != primary.message_id
                            && duplicate.current()
                            && Signature::build(key, &other.authored, other.file.as_ref(), None)
                                .is_some_and(|candidate| candidate.same_material(&signature))
                            && current(Some(duplicate.message_id)).await.unwrap_or(false)
                        {
                            primary.rapid_duplicate = Some(Box::new(duplicate));
                            break;
                        }
                    }
                }
                let (signature, bytes) = if let Some(media) = file {
                    if !current(message_id).await.unwrap_or(false) || version.as_ref().is_some_and(|v| !v.current()) {
                        skip("stale_media");
                        continue;
                    }
                    let Ok(Ok(bytes)) = timeout(Duration::from_secs(4), media.download(&self.bot)).await else {
                        skip("media_unavailable");
                        continue;
                    };
                    // Compare the same full-content signature that will be saved. Move the
                    // download through the blocking task to avoid a second copy of the file.
                    let (key, authored, media) = (key.clone(), authored.clone(), media.clone());
                    let Ok((Some(signature), bytes)) = tokio::task::spawn_blocking(move || {
                        (Signature::build(&key, &authored, Some(&media), Some(&bytes)), bytes)
                    })
                    .await
                    else {
                        skip("media_signature_failed");
                        continue;
                    };
                    (signature, Some(bytes))
                } else {
                    (signature, None)
                };
                let input = JudgeInput {
                    text: authored.text.clone(),
                    destinations: teaching::destinations(authored),
                    ..Default::default()
                };
                (
                    input,
                    Some((identity, signature, text_evidence(&prepared, &registry))),
                    bytes,
                )
            } else {
                let Some(text) = &redacted_bio else { continue };
                (
                    JudgeInput {
                        text: text.clone(),
                        ..Default::default()
                    },
                    None,
                    None,
                )
            };
            let latest = || version.as_ref().is_none_or(|v| v.current());
            // Both owner IDs must describe the same snapshot. A failed lookup
            // permits redacted assessment, but cannot establish a safe write.
            let bio_signature = if is_bio {
                key.as_ref()
                    .ok()
                    .and_then(|key| Signature::build(key, authored, None, None))
            } else {
                None
            };
            let candidate = post
                .as_ref()
                .map(|(_, signature, _)| signature)
                .or(bio_signature.as_ref());
            let prior_copy = if let Some(candidate) = candidate
                && (!is_bio || snapshot().await.is_ok_and(|registry| !exempt(&prepared, &registry)))
            {
                teaching::owner_copy_context(&self.db, scope, candidate).await.ok()
            } else {
                None
            };
            let context = KickContext {
                scope: cache_scope.clone(),
                is_bio,
                owner_copy_match: is_bio
                    && !prepared.destinations.is_empty()
                    && prior_copy.is_some_and(|(owner, _)| owner.is_some()),
                redacted_bio: if is_bio { None } else { redacted_bio.clone() },
                account_features: author.account_features.clone(),
                reply_target: item.is_some_and(|i| i.explicit_reply),
                edited_within_60s: version.as_ref().is_some_and(|v| v.rapid_edit),
                trusted_edit_pattern: match &post {
                    Some((_, signature, _)) => self.db.has_rapid_edit(scope, signature).await.unwrap_or(false),
                    None => false,
                },
            };
            let Ok(active) = current(message_id).await else {
                skip("job_check_failed");
                continue;
            };
            if !active {
                // A human release may apply to only this message. A revoked job
                // or a later membership episode cancels the entire batch.
                if message_id.is_some() && !matches!(current(None).await, Ok(false)) {
                    skip("message_ineligible");
                    continue;
                }
                skip("job_inactive");
                return;
            }
            if !latest() {
                skip("superseded");
                continue;
            }
            if let Some((identity, _, _)) = &post {
                seen.insert(identity.clone());
            }
            let assessment = judge.assess_kick(&input, &context, file.map(MediaRef::mime_type).zip(bytes.as_deref()));
            tracing::info!(parent: &span, "kick assessment started");
            let (verdict, p_spam) = match timeout(deadline, assessment.instrument(span.clone())).await {
                Ok(verdict @ JudgeOutcome::Verdict { p_spam, .. }) => (verdict, p_spam),
                Ok(JudgeOutcome::Refused { .. }) => {
                    skip("refused");
                    continue;
                }
                Ok(JudgeOutcome::NoOpinion { .. }) => {
                    skip("no_opinion");
                    continue;
                }
                Err(_) => {
                    skip("timeout");
                    continue;
                }
            };
            let strong = moderation::strong_decision(&self.settings, &verdict);
            tracing::info!(parent: &span, p_spam, strong, "kick assessment completed");
            let Ok(key) = &key else {
                skip("teaching_key_unavailable");
                continue;
            };
            let (signature, target, evidence) = if let Some((_, signature, evidence)) = post {
                (signature, None, evidence)
            } else {
                // A valid opt-in bio is assessed even if it cannot supply a reusable sample.
                let Ok(registry) = snapshot().await else {
                    skip("registry_unavailable");
                    continue;
                };
                let Some((target, evidence)) = profile_sample(authored, &prepared, &registry, &input.text) else {
                    skip("no_eligible_bio");
                    continue;
                };
                let Some(signature) = bio_signature else {
                    skip("invalid_signature");
                    continue;
                };
                if signature.format == teaching::Format::Destination {
                    skip("bare_route");
                    continue;
                }
                (signature, target, evidence)
            };
            // Below the strong tier a file match still needs an explicit offer and a route in the caption.
            let can_learn = if file.is_some() {
                strong || evidence == Evidence::RoutedOffer
            } else {
                evidence != Evidence::Insufficient
            };
            if !can_learn {
                skip("weak_local_evidence");
                continue;
            }
            if !prepared.destinations.is_empty() && !snapshot().await.is_ok_and(|current| !exempt(&prepared, &current))
            {
                skip("exempt_or_registry_unavailable");
                continue;
            }
            let Some((owner_sample, rotation)) = prior_copy else {
                skip("owner_copy_unavailable");
                continue;
            };
            let Ok(current_copy) = teaching::owner_copy_context(&self.db, scope, &signature).await else {
                skip("owner_copy_unavailable");
                continue;
            };
            if !latest() {
                skip("superseded");
                continue;
            }
            if (owner_sample, rotation) != current_copy {
                skip("owner_copy_changed");
                continue;
            }
            if rotation.is_some() && !evidence.supports_rotation() {
                skip("weak_rotated_offer");
                continue;
            }
            let copy = if let Some(owner) = rotation {
                Some((owner, teaching::MATCH_FLOOR))
            } else if evidence == Evidence::PaidImageRequest {
                let Some(owner) = owner_sample.filter(|_| is_bio) else {
                    skip("no_owner_copy");
                    continue;
                };
                Some((owner, teaching::INDEPENDENT_FLOOR))
            } else {
                None
            };
            if let Some((owner_id, floor)) = copy {
                if !matches!(&verdict, JudgeOutcome::Verdict { provider, .. }
                    if provider == judge::gemini::NAME
                        && (self.settings.llm_review_threshold.max(floor)..=1.0).contains(&p_spam))
                {
                    skip("insufficient_verdict");
                    continue;
                }
                match self
                    .db
                    .save_copy_teaching(
                        scope,
                        job,
                        signature,
                        (p_spam, owner_id),
                        self.clock.unix_seconds(),
                        version,
                    )
                    .await
                {
                    Ok(saved) => {
                        tracing::info!(parent: &span, route = "owner_copy_teach_only", saved, "kick teaching result")
                    }
                    Err(_) => skip("storage_error"),
                }
                continue;
            }
            // A higher configured deletion threshold must not reclassify scores at or above the ban floor.
            if !strong
                && !matches!(&verdict, JudgeOutcome::Verdict { provider, .. }
                    if provider == judge::gemini::NAME
                        && (self.settings.llm_review_threshold.max(teaching::MATCH_FLOOR)..moderation::BAN_FLOOR).contains(&p_spam))
            {
                skip("insufficient_verdict");
                continue;
            }
            let independent = !strong && evidence == Evidence::RoutedOffer && p_spam >= teaching::INDEPENDENT_FLOOR;
            // Only the strong tier can promote a standalone profile route.
            let destination = target
                .filter(|_| strong)
                .and_then(|target| Signature::build(key, &target, None, None));
            let now = self.clock.unix_seconds();
            let (route, result) = if let Some(destination) = destination {
                // Both writes must see the same owner templates and withdrawal fences.
                (
                    "strong_bio_pair",
                    self.db
                        .save_kick_bio(scope, job, signature, destination, p_spam, now)
                        .await,
                )
            } else if strong {
                (
                    "strong_pair",
                    self.db
                        .save_kick_teaching(scope, job, signature, p_spam, now, version)
                        .await,
                )
            } else if independent {
                (
                    "independent_teach_only",
                    self.db
                        .save_independent_teaching(scope, job, signature, p_spam, now, version)
                        .await,
                )
            } else {
                (
                    "matched_teach_only",
                    self.db
                        .save_matched_teaching(scope, job, signature, p_spam, now, version)
                        .await,
                )
            };
            match result {
                Ok(saved) => tracing::info!(parent: &span, route, saved, "kick teaching result"),
                Err(_) => skip("storage_error"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::UNIX_EPOCH;

    use serde_json::json;

    use super::*;
    use crate::clock::TestClock;
    use crate::config::Settings;
    use crate::gate::capd::{CapClient, CapConfig};
    use crate::gate::verifier::Verifier;
    use crate::judge::{Judge, provider::BoxFuture};
    use crate::teaching::{Format, Mode};
    use crate::tg::types::Message;
    use crate::tg::{Bot, testing::FakeTelegram};

    const CHAT: i64 = -100111;
    const SALE: &str = "出售官key，請聯絡 @example_seller";

    fn post(text: &str) -> Message {
        Message::from_raw(json!({
            "message_id": 1, "date": 90, "chat":{"id":CHAT,"type":"supergroup"},
            "from":{"id":43,"is_bot":false}, "text":text
        }))
    }

    #[derive(Default)]
    struct Recorder {
        contexts: Mutex<Vec<KickContext>>,
        posts: Mutex<Vec<JudgeInput>>,
        profiles: Mutex<Vec<JudgeInput>>,
        profile_outcome: Mutex<Option<JudgeOutcome>>,
        started: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    impl Judge for Recorder {
        fn assess<'a>(&'a self, _: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
            panic!("no ordinary text assessment or fallback")
        }

        fn assess_kick<'a>(
            &'a self,
            input: &'a JudgeInput,
            context: &'a KickContext,
            media: Option<(&'static str, &'a [u8])>,
        ) -> BoxFuture<'a, JudgeOutcome> {
            assert_eq!(context.scope, digest(&format!("kick-assessment-v1:{CHAT}")));
            self.contexts.lock().unwrap().push(context.clone());
            if context.is_bio {
                assert!(media.is_none() && input.destinations.is_empty() && context.redacted_bio.is_none());
                self.profiles.lock().unwrap().push(input.clone());
                let verdict = self
                    .profile_outcome
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or_else(|| JudgeOutcome::Verdict {
                        provider: "gemini".into(),
                        p_spam: 1.0,
                    });
                return Box::pin(std::future::ready(verdict));
            }
            self.posts.lock().unwrap().push(input.clone());
            if let Some((mime, bytes)) = media {
                assert_eq!(mime, "image/jpeg");
                assert_eq!(bytes, b"\xff\xd8\xffsample");
            }
            Box::pin(async move {
                if input.text.starts_with("hold") {
                    self.started.notify_one();
                    self.resume.notified().await;
                }
                if input.text.starts_with("timeout") {
                    std::future::pending::<()>().await;
                }
                if input.text.starts_with("refuse") {
                    return JudgeOutcome::Refused {
                        provider: "gemini".into(),
                    };
                }
                JudgeOutcome::Verdict {
                    provider: if input.text.starts_with("other") {
                        "openai"
                    } else {
                        "gemini"
                    }
                    .into(),
                    p_spam: if input.text.starts_with("weak") { 0.90 } else { 1.0 },
                }
            })
        }
    }

    struct Fixture {
        d: Dispatcher,
        api: Arc<FakeTelegram>,
        judge: Arc<Recorder>,
        scope: Scope,
        job: KickJob,
    }

    impl Fixture {
        async fn new() -> Self {
            let settings = Arc::new(
                Settings::from_pairs([
                    ("BOT_TOKEN", "42:TEST"),
                    ("CAP_ADMIN_KEY", "test-admin-key"),
                    ("PUBLIC_BASE_URL", "https://gate.example.test"),
                    ("ADMIN_CHAT_ID", "-100999"),
                    ("ALLOWED_CHAT_IDS", "-100111,-100222"),
                    ("SHARED_CONFIRMATION_GROUPS", "-100111,-100222"),
                    ("LLM_MODE", "assist"),
                    ("LLM_PROVIDER", "gemini"),
                    ("LLM_TIMEOUT_MS", "5"),
                    ("LLM_BIO_CHAT_IDS", "-100111"),
                    ("LLM_MEDIA_CHAT_IDS", "-100111"),
                    ("MODERATION_MODE", "confirmed"),
                ])
                .unwrap(),
            );
            let api = Arc::new(FakeTelegram::default());
            let bot = Bot::new(api.clone(), 42, "gate_bot");
            let db = Db::open(":memory:").await.unwrap();
            let scope = Scope::configured(&settings).unwrap();
            let job = db.begin_kick_teaching(&scope, CHAT, 43, 100).await.unwrap().unwrap();
            let clock = Arc::new(TestClock::new(UNIX_EPOCH + Duration::from_secs(100)));
            let cap = Arc::new(
                CapClient::new(
                    reqwest::Client::new(),
                    CapConfig {
                        base_url: "http://127.0.0.1:1".into(),
                        admin_key: settings.cap_admin_key.clone(),
                        key_name: settings.cap_site_key_name.clone(),
                        public_origin: settings.public_origin().to_owned(),
                        hashwx_difficulty: settings.cap_hashwx_difficulty,
                        block_agents: settings.cap_block_agents.clone(),
                        behavior: settings.cap_behavior.clone(),
                        detect_automated_interactions: settings.cap_detect_automated_interactions,
                    },
                )
                .unwrap(),
            );
            let judge = Arc::new(Recorder::default());
            let verifier = Arc::new(Verifier::new(
                bot.clone(),
                db.clone(),
                cap,
                settings.clone(),
                clock.clone(),
            ));
            let d = Dispatcher::new(verifier, bot, db, settings, clock).with_judge(judge.clone());
            Self {
                d,
                api,
                judge,
                scope,
                job,
            }
        }

        async fn run(&self, bio: Option<&str>, messages: Vec<Message>) {
            for (i, mut message) in messages.into_iter().enumerate() {
                message.message_id = i as i64 + 1;
                message.raw["message_id"] = json!(message.message_id);
                self.d.moderation.kick_history.observe(&self.d.settings, &message, 100);
            }
            let items = self.d.moderation.kick_history.recent(CHAT, 43, 100);
            let chat = Chat::from_raw(json!({"id":CHAT,"type":"supergroup","username":"example_group"}));
            let author = KickAuthor {
                id: 43,
                aliases: vec!["alice".into(), "@Example_Primary".into(), "Example_Alias".into()],
                bio: bio.map(str::to_owned),
                account_features: vec![],
            };
            self.d
                .judge_kick_samples(&self.scope, self.job, &chat, &author, items)
                .await;
        }

        async fn blacklist(&self, text: &str) -> i64 {
            let key = self.d.db.teaching_key(&self.scope, 100).await.unwrap();
            let authored = Authored {
                text: text.into(),
                ..Default::default()
            };
            let signature = Signature::build(&key, &authored, None, None).unwrap();
            self.d
                .db
                .teaching_change()
                .await
                .save_teaching(&self.scope, Mode::Blacklist, 7, 100, signature, None)
                .await
                .unwrap()
                .unwrap()
                .0
        }
    }

    #[tokio::test]
    async fn selected_post_precedes_the_redacted_profile_and_duplicates_are_not_reassessed() {
        let f = Fixture::new().await;
        let history = &f.d.moderation.kick_history;
        let selected = post("今天的天氣很好，明天一起去看花。");
        history.observe(&f.d.settings, &selected, 100);
        let mut other = post(SALE).raw;
        other["message_id"] = json!(2);
        history.observe(&f.d.settings, &Message::from_raw(other), 100);
        let mut items = history.recent(CHAT, 43, 100);
        items.push(history.reply(&f.d.settings, &selected, 100).unwrap());
        let chat = Chat::from_raw(json!({"id":CHAT,"type":"supergroup"}));
        let author = KickAuthor {
            id: 43,
            aliases: vec!["alice".into()],
            bio: Some("Example Person 代開會員，請聯絡 @example_store".into()),
            account_features: vec!["premium", "has_username"],
        };
        f.d.judge_kick_samples(&f.scope, f.job, &chat, &author, items).await;

        let bio = "代开 会员 联络 [Telegram contact]";
        let contexts = f.judge.contexts.lock().unwrap().clone();
        assert_eq!(contexts.len(), 3);
        assert!(contexts[0].reply_target && !contexts[0].is_bio);
        assert!(contexts[1].is_bio && !contexts[1].reply_target);
        assert!(!contexts[2].reply_target && !contexts[2].is_bio);
        for context in contexts {
            assert_eq!(context.account_features, author.account_features);
            assert_eq!(context.redacted_bio.as_deref(), (!context.is_bio).then_some(bio));
            assert!(!context.edited_within_60s && !context.trusted_edit_pattern);
        }
        assert_eq!(f.judge.profiles.lock().unwrap()[0].text, bio);
        assert_eq!(f.judge.posts.lock().unwrap()[0].text, selected.text.unwrap());
        // The perfect profile score cannot teach the ordinary reply target.
        let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
        assert_eq!(samples.len(), 6);
    }

    #[tokio::test]
    async fn repeated_greetings_and_event_links_are_not_ads_even_with_perfect_scores() {
        let f = Fixture::new().await;
        let greeting = "大家早安大家早安 @example_friend";
        f.run(
            None,
            vec![
                post(greeting),
                post(greeting),
                post("明天下午公園集合，活動時間詳見 https://example.org/events"),
                post("讀書會每週三晚上舉行 https://example.org/立即领取"),
                post("VIP 會員 請聯絡 @example_friend"),
                post(SALE),
            ],
        )
        .await;
        let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
        let key = f.d.db.teaching_key(&f.scope, 100).await.unwrap();
        let sale = Signature::build(&key, &crate::tg::extract::head_authored(&post(SALE).raw), None, None).unwrap();
        assert_eq!(samples.len(), 2);
        assert!(samples.iter().all(|s| s.signature.same_material(&sale)));
        let posts = f.judge.posts.lock().unwrap();
        assert_eq!(posts.len(), 5);
        assert_eq!(posts.iter().filter(|p| p.text == greeting).count(), 1);
    }

    #[tokio::test]
    async fn duplicate_posts_keep_live_rapid_edit_evidence_without_reassigning_the_reply() {
        for (reply, withdraw_duplicate) in [(false, false), (true, false), (true, true)] {
            let f = Fixture::new().await;
            let history = &f.d.moderation.kick_history;
            history.observe(&f.d.settings, &post("今天天氣很好，明天一起去看花。"), 90);
            let mut edited = post(&format!("hold {SALE}")).raw;
            edited["edit_date"] = json!(95);
            let mut edited = Message::from_raw(edited);
            history.invalidate_edit(&f.d.settings, &edited, 95);
            history.observe(&f.d.settings, &edited, 95);
            let mut newer = post(&format!("hold {SALE}")).raw;
            newer["date"] = json!(99);
            newer["message_id"] = json!(2);
            let newer = Message::from_raw(newer);
            history.observe(&f.d.settings, &newer, 99);
            let mut items = history.recent(CHAT, 43, 100);
            if reply {
                items.retain(|item| item.message_id != 2);
                items.push(history.reply(&f.d.settings, &newer, 100).unwrap());
            }
            let chat = Chat::from_raw(json!({"id":CHAT,"type":"supergroup"}));
            let author = KickAuthor {
                id: 43,
                aliases: vec![],
                bio: None,
                account_features: vec![],
            };
            let work = f.d.judge_kick_samples(&f.scope, f.job, &chat, &author, items);
            tokio::pin!(work);
            tokio::select! {
                _ = &mut work => panic!("assessment did not start"),
                _ = f.judge.started.notified() => {},
            }
            if withdraw_duplicate {
                edited.edit_date = Some(100);
                history.invalidate_edit(&f.d.settings, &edited, 100);
            }
            f.judge.resume.notify_one();
            work.await;
            let contexts = f.judge.contexts.lock().unwrap().clone();
            assert_eq!(contexts.len(), 1);
            assert_eq!(contexts[0].reply_target, reply);
            assert_eq!(contexts[0].edited_within_60s, !reply);
            let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
            assert_eq!(samples.len(), 2);
            assert!(samples.iter().all(|s| s.rapid_edit != withdraw_duplicate));
        }
    }

    #[tokio::test]
    async fn rapid_edits_are_auxiliary_evidence_only_for_matching_future_offers() {
        let f = Fixture::new().await;
        let history = &f.d.moderation.kick_history;
        let mut plain = post("明天會有太陽，適合全家一起出遊。").raw;
        plain["date"] = json!(40);
        history.observe(&f.d.settings, &Message::from_raw(plain), 40);
        let offer = "weak 春季限定出售會員，從今天起提供多種方案供選擇，詳細清單與開通流程請私訊 @example_shop";
        let mut edited = post(offer).raw;
        edited["date"] = json!(40);
        edited["edit_date"] = json!(100);
        let edited = Message::from_raw(edited);
        history.invalidate_edit(&f.d.settings, &edited, 100);
        f.run(None, vec![edited]).await;
        let first = f.judge.contexts.lock().unwrap()[0].clone();
        assert!(first.edited_within_60s && !first.trusted_edit_pattern);
        let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
        assert_eq!(samples.len(), 1);
        assert!(samples[0].rapid_edit && samples[0].mode == Mode::Teach);

        let mut later = post(&offer.replace('春', "秋")).raw;
        later["message_id"] = json!(2);
        later["date"] = json!(100);
        later["from"]["id"] = json!(44);
        history.observe(&f.d.settings, &Message::from_raw(later), 100);
        let items = history.recent(CHAT, 44, 100);
        let job =
            f.d.db
                .begin_kick_teaching(&f.scope, CHAT, 44, 100)
                .await
                .unwrap()
                .unwrap();
        let chat = Chat::from_raw(json!({"id":CHAT,"type":"supergroup"}));
        let author = KickAuthor {
            id: 44,
            aliases: vec![],
            bio: None,
            account_features: vec![],
        };
        f.d.judge_kick_samples(&f.scope, job, &chat, &author, items).await;
        let second = f.judge.contexts.lock().unwrap()[1].clone();
        assert!(!second.edited_within_60s && second.trusted_edit_pattern);
        let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
        assert_eq!(samples.len(), 2);
        assert!(samples.iter().all(|s| s.mode == Mode::Teach && s.score == Some(0.90)));
        assert_eq!(samples.iter().filter(|s| s.rapid_edit).count(), 1);
    }

    #[tokio::test]
    async fn opt_in_bios_are_redacted_for_each_subject_before_local_admission() {
        for (raw, expected) in [
            ("Example Person 🪴", "[no recognized content]"),
            (
                "出售會員 密碼 example，請聯絡 @example_shop",
                "[sensitive content omitted]",
            ),
            ("@example_shop", "[Telegram contact]"),
            ("我不出售 API key，只交流", "不 出售 api key 只交流"),
            ("已下單，等待收貨 @example_store", "已下单 等待收货 [Telegram contact]"),
            (
                "Example Person 提供服務，接單 @example_shop",
                "提供服务 接单 [Telegram contact]",
            ),
            (
                "/start 出售會員 請聯絡 @example_shop",
                "出售 会员 联络 [Telegram contact]",
            ),
        ] {
            let f = Fixture::new().await;
            f.run(Some(raw), vec![post("今天的天氣很好，一起去散步。")]).await;
            assert_eq!(
                *f.judge.profiles.lock().unwrap(),
                [JudgeInput {
                    text: expected.into(),
                    ..Default::default()
                }],
                "{raw}"
            );
            let contexts = f.judge.contexts.lock().unwrap().clone();
            assert_eq!(contexts.len(), 2);
            assert!(contexts[0].is_bio && !contexts[1].is_bio);
            assert_eq!(contexts[1].redacted_bio.as_deref(), Some(expected));
            assert!(f.d.db.teaching_samples(&f.scope).await.unwrap().is_empty(), "{raw}");
        }
    }

    #[tokio::test]
    async fn empty_disabled_and_superseded_bios_do_not_reach_the_judge() {
        let mut f = Fixture::new().await;
        f.run(Some("  "), vec![]).await;
        Arc::make_mut(&mut f.d.settings).llm_bio_chats.clear();
        f.run(Some(SALE), vec![post("今天天氣很好")]).await;
        assert!(f.judge.contexts.lock().unwrap()[0].redacted_bio.is_none());
        Arc::make_mut(&mut f.d.settings).llm_bio_chats.insert(CHAT);
        f.d.db.begin_kick_teaching(&f.scope, CHAT, 43, 101).await.unwrap();
        f.run(Some(SALE), vec![]).await;
        assert!(f.judge.profiles.lock().unwrap().is_empty());
        assert!(f.d.db.teaching_samples(&f.scope).await.unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_reply_timeout_does_not_suppress_the_separate_profile_assessment() {
        let f = Fixture::new().await;
        let selected = post("timeout");
        let reply =
            f.d.moderation
                .kick_history
                .reply(&f.d.settings, &selected, 100)
                .unwrap();
        let chat = Chat::from_raw(json!({"id": CHAT, "type": "supergroup"}));
        let author = KickAuthor {
            id: 43,
            aliases: vec![],
            bio: Some(SALE.into()),
            account_features: vec![],
        };
        f.d.judge_kick_samples(&f.scope, f.job, &chat, &author, vec![reply])
            .await;
        let contexts = f.judge.contexts.lock().unwrap().clone();
        assert_eq!(contexts.len(), 2);
        assert!(contexts[0].reply_target && contexts[1].is_bio);
        assert_eq!(f.d.db.teaching_samples(&f.scope).await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn author_aliases_are_redacted_before_review_and_exempt_from_teaching() {
        let f = Fixture::new().await;
        f.run(
            Some("出售 API key，請私訊 @example_alias"),
            vec![
                post("出售官key，請聯絡 @example_primary"),
                post("出售官key，請聯絡 https://t.me/EXAMPLE_ALIAS"),
                post(SALE),
            ],
        )
        .await;
        let redacted = "出售 api key 私讯 [Telegram contact]";
        assert_eq!(f.judge.profiles.lock().unwrap()[0].text, redacted);
        assert_eq!(
            f.judge.contexts.lock().unwrap()[1].redacted_bio.as_deref(),
            Some(redacted)
        );
        assert_eq!(
            *f.judge.posts.lock().unwrap(),
            [JudgeInput {
                text: SALE.into(),
                destinations: vec!["@example_seller".into()],
                ..Default::default()
            }]
        );
        assert_eq!(f.d.db.teaching_samples(&f.scope).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn human_clearance_skips_only_the_specific_message_before_submission() {
        let f = Fixture::new().await;
        f.d.db
            .create_case(&crate::db::moderation::Case {
                id: 0,
                chat_id: CHAT,
                user_id: 43,
                message_id: 2,
                revision: 1,
                score: 4.0,
                reasons: vec![],
                action: "review".into(),
                state: "legit".into(),
                card_chat_id: None,
                card_message_id: None,
                created_at: 90,
                decided_by: Some(50),
                decided_at: Some(95),
            })
            .await
            .unwrap();
        f.run(None, vec![post(SALE), post("出售官key，請聯絡 @example_other")])
            .await;
        assert_eq!(f.d.db.teaching_samples(&f.scope).await.unwrap().len(), 2);
        let requests = f.judge.posts.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].text, SALE);
    }

    #[tokio::test]
    async fn absent_judge_skips_profile_and_media_download() {
        let mut f = Fixture::new().await;
        Arc::make_mut(&mut f.d.moderation).judge = None;
        let mut raw = post("").raw;
        raw.as_object_mut().unwrap().remove("text");
        raw["photo"] = json!([{"file_id":"p","file_unique_id":"fixture"}]);
        f.run(Some(SALE), vec![Message::from_raw(raw)]).await;
        assert!(f.api.calls().is_empty());
        assert!(f.d.db.teaching_samples(&f.scope).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn superseded_text_is_not_saved_after_the_assessment_returns() {
        let f = Fixture::new().await;
        let work = f.run(None, vec![post(&format!("hold {SALE}"))]);
        tokio::pin!(work);
        tokio::select! {
            _ = &mut work => panic!("assessment did not start"),
            _ = f.judge.started.notified() => {},
        }
        let mut edited = post("updated");
        edited.edit_date = Some(95);
        f.d.moderation.kick_history.observe(&f.d.settings, &edited, 100);
        f.judge.resume.notify_one();
        work.await;
        assert!(f.d.db.teaching_samples(&f.scope).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_unique_strong_primary_ads_become_shared_pairs() {
        let f = Fixture::new().await;
        let mut items = vec![
            post(SALE),
            post(SALE),
            post("今天天氣很好，明天一起去散步。"),
            post("你好"),
            post("https://example.org/shop"),
            post("請勿相信出售官key，請聯絡 @example_seller"),
            post("「出售官key，請聯絡 @example_seller」"),
            post("出售官key，請聯絡 @gate_bot"),
            post("出售官key，請聯絡 @example_group"),
            post("出售官key，請聯絡 @alice"),
            post("立即領取限量試用邀請，詳情點這裡 https://example.org/offer"),
        ];
        for prefix in ["refuse", "timeout", "weak", "other"] {
            items.push(post(&format!("{prefix} {SALE}")));
        }
        f.run(None, items).await;
        let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
        assert_eq!(samples.len(), 5);
        assert_eq!(
            samples
                .iter()
                .filter(|s| s.mode == Mode::Teach && s.score == Some(0.90))
                .count(),
            1
        );
        assert_eq!(
            samples
                .iter()
                .filter(|s| s.mode == Mode::Teach && s.score == Some(1.0))
                .count(),
            2
        );
        let calls = f.judge.posts.lock().unwrap();
        assert_eq!(calls.iter().filter(|i| i.text == SALE).count(), 1);
        assert!(calls.iter().any(|i| i.text.starts_with("今天")));
        assert!(
            !calls
                .iter()
                .any(|i| i.text.contains("請勿") || i.text.contains('「') || i.text.contains("@gate_bot"))
        );
    }

    #[tokio::test]
    async fn redacted_profile_teaches_its_exact_telegram_target_and_copy() {
        let f = Fixture::new().await;
        let bio = "Example Person 出售 API key，請私訊 @Example_Seller";
        f.run(Some(bio), vec![post(bio)]).await;
        assert_eq!(f.judge.posts.lock().unwrap().len(), 1);
        assert_eq!(
            *f.judge.profiles.lock().unwrap(),
            [JudgeInput {
                text: "出售 api key 私讯 [Telegram contact]".into(),
                ..Default::default()
            }]
        );
        let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
        assert_eq!(samples.len(), 4);
        assert_eq!(
            samples
                .iter()
                .filter(|s| s.signature.format == Format::Destination)
                .count(),
            2
        );
        let registry = RegistrySnapshot::default();
        let matches = |text| teaching::blacklisted_bio(&f.d.db, &f.d.settings, -100222, text, &registry, 100);
        assert!(matches("另一段簡介 https://t.me/example_seller").await.is_some());
        assert!(matches("另一段簡介 https://t.me/example_else").await.is_none());
    }

    #[tokio::test]
    async fn kick_without_posts_can_teach_promotional_bios_but_never_their_individual_contacts() {
        let f = Fixture::new().await;
        for bio in [
            "代开会员 请联系 @example_shop 或 @example_store",
            "代开 @example_shop @example_store",
            "購買聯繫客服",
        ] {
            f.run(Some(bio), vec![]).await;
        }
        let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
        assert_eq!(samples.len(), 6);
        assert!(samples.iter().all(|s| s.signature.format == Format::Text));
        assert!(!teaching::has_bio_rules(&f.d.db, &f.d.settings, CHAT).await);
        let profiles = f.judge.profiles.lock().unwrap();
        assert_eq!(profiles.len(), 3);
        for input in profiles.iter() {
            assert!(!input.text.contains("example"));
            assert!(input.destinations.is_empty());
        }
    }

    #[tokio::test]
    async fn a_perfect_score_cannot_promote_ordinary_receipt_words_or_their_contact() {
        let f = Fixture::new().await;
        let weak = [
            "收貨",
            "收購",
            "下單 @example_shop",
            "收購 @example_store",
            "客服",
            "下單",
            "購買",
        ];
        for bio in weak {
            f.run(Some(bio), vec![]).await;
        }
        let updates = [
            "已下單，等待收貨 @example_shop",
            "已經購買會員，等候收貨 @example_shop",
            "取貨通知，請聯絡客服 @example_shop",
            "已 購 買，訂單查詢 @example_shop",
        ];
        for bio in updates {
            f.run(Some(bio), vec![]).await;
        }
        f.run(None, updates.into_iter().map(post).collect()).await;
        assert_eq!(f.judge.profiles.lock().unwrap().len(), weak.len() + updates.len());
        assert_eq!(f.judge.posts.lock().unwrap().len(), updates.len());
        assert!(f.d.db.teaching_samples(&f.scope).await.unwrap().is_empty());
        f.run(Some("徵集貨源 @example_shop"), vec![]).await;
        assert_eq!(f.d.db.teaching_samples(&f.scope).await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn weak_local_signals_and_unconfirmed_profile_decisions_do_not_write() {
        let f = Fixture::new().await;
        for bio in ["交流群 @example_shop", "官key @example_store"] {
            f.run(Some(bio), vec![]).await;
        }
        for verdict in [
            JudgeOutcome::Refused {
                provider: "gemini".into(),
            },
            JudgeOutcome::Verdict {
                provider: "gemini".into(),
                p_spam: 0.5,
            },
            JudgeOutcome::Verdict {
                provider: "openai".into(),
                p_spam: 1.0,
            },
            JudgeOutcome::NoOpinion {
                reason: "unavailable".into(),
            },
        ] {
            *f.judge.profile_outcome.lock().unwrap() = Some(verdict);
            f.run(Some("購買聯繫客服"), vec![]).await;
        }
        assert_eq!(f.judge.profiles.lock().unwrap().len(), 6);
        assert!(f.d.db.teaching_samples(&f.scope).await.unwrap().is_empty());
    }

    #[test]
    fn profile_never_promotes_a_bare_handle_or_a_bot_parameter() {
        for text in [
            "@example_seller",
            "出售 API key，請私訊 https://t.me/example_seller?start=1",
        ] {
            let item = post(text);
            let authored = crate::tg::extract::head_authored(&item.raw);
            let prepared = spam::prepare(&authored);
            let redacted = spam::profile_offer::redact_kick_bio(&prepared);
            assert!(profile_sample(&authored, &prepared, &RegistrySnapshot::default(), &redacted).is_none());
        }
    }

    #[tokio::test]
    async fn owner_copy_corroborates_paid_image_requests_but_cannot_blacklist_a_changed_route() {
        const TEMPLATE: &str = "徵集高畫質圖片，每幅報價壹佰元 https://example.org/album";
        for (owner, provider, score, floor, accepted) in [
            (false, "gemini", 1.0, 0.60, false),
            (true, "openai", 1.0, 0.60, false),
            (true, "gemini", 0.599, 0.50, false),
            (true, "gemini", 0.60, 0.50, true),
            (true, "gemini", 0.78, 0.78, true),
            (true, "gemini", 0.84, 0.60, true),
            (true, "gemini", 0.85, 0.60, true),
            (true, "gemini", 0.90, 0.91, false),
            (true, "gemini", 1.0, 0.60, true),
        ] {
            let mut f = Fixture::new().await;
            let settings = Arc::make_mut(&mut f.d.settings);
            settings.llm_review_threshold = floor;
            settings.llm_delete_threshold = 0.98;
            if owner {
                f.blacklist(TEMPLATE).await;
            }
            *f.judge.profile_outcome.lock().unwrap() = Some(JudgeOutcome::Verdict {
                provider: provider.into(),
                p_spam: score,
            });
            f.run(Some(&TEMPLATE.replace("album", "gallery")), vec![]).await;
            assert_eq!(f.judge.contexts.lock().unwrap()[0].owner_copy_match, owner);
            assert_eq!(
                *f.judge.profiles.lock().unwrap(),
                [JudgeInput {
                    text: "[high-resolution image request] [per-image price] [quoted amount] [external link]".into(),
                    ..Default::default()
                }]
            );
            let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
            let automatic: Vec<_> = samples.iter().filter(|s| s.command_id == 0).collect();
            assert_eq!(
                automatic.len(),
                usize::from(accepted),
                "{owner} {provider} {score} {floor}"
            );
            assert!(
                automatic
                    .iter()
                    .all(|s| s.mode == Mode::Teach && s.signature.format == Format::Text)
            );
        }
    }

    #[tokio::test]
    async fn backfill_and_live_removal_require_the_same_commercial_rotation() {
        for (body, eligible) in [
            ("春季募集作品，徵集高畫質圖片，每幅報價壹佰元", true),
            ("春季限時特惠，代開會員，請聯絡", true),
            ("城市攝影社本月戶外活動，歡迎加入交流群", false),
            ("春季商品目錄僅供大家參考，會員請聯絡", false),
            ("已經購買會員，正在等待收貨", false),
            ("請勿相信春季特惠代開會員，請聯絡", false),
        ] {
            let f = Fixture::new().await;
            let anchor = format!("{body} https://example.org/spring");
            let owner = f.blacklist(&anchor).await;
            let variant = format!("{body} https://example.org/autumn");
            let registry = RegistrySnapshot::default();
            let sample = |bio| rotated_bio_sample(&f.d.db, &f.scope, bio, &registry, 100);
            assert!(sample(&anchor).await.is_none());
            assert_eq!(
                sample(&variant).await.map(|(_, id)| id),
                eligible.then_some(owner),
                "{body}"
            );
            f.run(Some(&variant), vec![post(&variant)]).await;
            let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
            assert_eq!(samples.len(), 1 + usize::from(eligible), "{body}");
            assert!(
                samples
                    .iter()
                    .all(|s| s.id == owner || s.mode == Mode::Teach && s.copy_source && s.score.unwrap() < 0.98)
            );
        }
    }

    #[tokio::test]
    async fn same_route_image_request_retains_the_higher_threshold() {
        let f = Fixture::new().await;
        let bio = "徵集高畫質圖片，每幅報價壹佰元 https://example.org/album";
        f.blacklist(bio).await;
        for (score, count) in [(0.78, 1), (0.85, 2)] {
            *f.judge.profile_outcome.lock().unwrap() = Some(JudgeOutcome::Verdict {
                provider: "gemini".into(),
                p_spam: score,
            });
            f.run(Some(bio), vec![]).await;
            assert_eq!(f.d.db.teaching_samples(&f.scope).await.unwrap().len(), count);
        }
    }

    #[tokio::test]
    async fn silent_members_mixed_routes_are_redacted_and_only_the_whole_offer_is_taught() {
        let f = Fixture::new().await;
        let bio = concat!(
            "Example Person 代開 VIP 會員，請聯絡 @example_shop @example_store https://t.me/example_dealer ",
            "https://example.org/shop?plan=gold#private https://example.org/shop?plan=silver"
        );
        *f.judge.profile_outcome.lock().unwrap() = Some(JudgeOutcome::Verdict {
            provider: "gemini".into(),
            p_spam: 0.85,
        });
        f.run(Some(bio), vec![]).await;
        assert!(f.judge.posts.lock().unwrap().is_empty());
        assert_eq!(*f.judge.profiles.lock().unwrap(), [JudgeInput {
            text: "代开 vip 会员 联络 [Telegram contact] [Telegram contact] [Telegram contact] [external link] [external link]".into(),
            ..Default::default()
        }]);
        let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
        assert_eq!(samples.len(), 1);
        let sample = &samples[0];
        assert_eq!(
            (sample.mode, sample.signature.format, sample.score, sample.command_id),
            (Mode::Teach, Format::Text, Some(0.85), 0)
        );
        assert!(!teaching::has_bio_rules(&f.d.db, &f.d.settings, CHAT).await);
    }

    #[tokio::test]
    async fn a_strong_external_profile_still_needs_an_offer_and_cannot_blacklist_a_url() {
        let f = Fixture::new().await;
        f.run(Some("購買聯繫客服 https://example.org/shop"), vec![]).await;
        assert!(f.d.db.teaching_samples(&f.scope).await.unwrap().is_empty());
        f.run(Some("出售 API key，請私訊 https://example.org/shop"), vec![])
            .await;
        let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
        assert_eq!(samples.len(), 2);
        assert!(samples.iter().all(|s| s.signature.format == Format::Text));
        let profiles = f.judge.profiles.lock().unwrap();
        assert_eq!(profiles.len(), 2);
        assert!(
            profiles
                .iter()
                .all(|p| p.destinations.is_empty() && p.text.ends_with("[external link]"))
        );
    }

    #[tokio::test]
    async fn independent_offer_needs_the_configured_floor_and_never_promotes_the_contact() {
        for (review, score, expected) in [
            (0.60, 0.849, 0),
            (0.60, 0.85, 1),
            (0.91, 0.90, 0),
            (0.91, 0.91, 1),
            (0.91, 0.979, 1),
            (0.91, 0.98, 4),
        ] {
            let mut f = Fixture::new().await;
            let settings = Arc::make_mut(&mut f.d.settings);
            settings.llm_review_threshold = review;
            settings.llm_delete_threshold = 0.95;
            *f.judge.profile_outcome.lock().unwrap() = Some(JudgeOutcome::Verdict {
                provider: "gemini".into(),
                p_spam: score,
            });
            f.run(Some(SALE), vec![]).await;
            let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
            assert_eq!(samples.len(), expected, "configured review {review}, score {score}");
            if expected == 1 {
                assert_eq!(
                    (samples[0].mode, samples[0].signature.format, samples[0].score),
                    (Mode::Teach, Format::Text, Some(score))
                );
            }
        }
    }

    #[tokio::test]
    async fn elevated_scores_do_not_turn_chatter_customer_updates_or_repeats_into_offers() {
        let f = Fixture::new().await;
        let mut messages = vec![
            post("weak 今天去散步，下午再一起喝茶 @example_friend"),
            post("weak 今天去散步，下午再一起喝茶 @example_friend"),
            post("weak VIP 會員 請聯絡 @example_shop"),
            post("weak 已經購買會員，等待收貨 @example_shop"),
            post("weak 請勿相信出售官key，請聯絡 @example_shop"),
            post("weak 「出售官key，請聯絡 @example_shop」"),
            post("weak 代開會員 代開會員 代開會員"),
            post("weak 代開會員 請聯絡 @example_alias"),
        ];
        let mut forwarded = post("weak 代開會員 請聯絡 @example_shop").raw;
        forwarded["forward_origin"] = json!({"type":"hidden_user", "sender_user_name":"Example", "date":80});
        messages.push(Message::from_raw(forwarded));
        f.run(None, messages).await;
        assert!(!f.judge.posts.lock().unwrap().is_empty());
        assert!(f.d.db.teaching_samples(&f.scope).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_media_caption_must_itself_establish_an_independent_offer() {
        for (caption, expected) in [
            ("weak 代開會員，歡迎諮詢", 0),
            ("weak VIP 會員 請聯絡 @example_shop", 0),
            ("weak 代開會員，請聯絡 @example_shop", 1),
        ] {
            let f = Fixture::new().await;
            let mut raw = post("").raw;
            raw.as_object_mut().unwrap().remove("text");
            raw["caption"] = json!(caption);
            raw["photo"] = json!([{"file_id":"p","file_unique_id":"fixture"}]);
            f.api.push_result(
                "getFile",
                Ok(json!({"file_unique_id":"fixture","file_path":"photos/fixture.jpg"})),
            );
            f.api.push_download(Some(b"\xff\xd8\xffsample".to_vec()));
            f.run(None, vec![Message::from_raw(raw)]).await;
            assert_eq!(f.judge.posts.lock().unwrap().len(), 1);
            let samples = f.d.db.teaching_samples(&f.scope).await.unwrap();
            assert_eq!(samples.len(), expected, "{caption}");
            assert!(
                samples
                    .iter()
                    .all(|s| s.mode == Mode::Teach && s.signature.format == Format::Image && s.score == Some(0.90))
            );
        }
    }

    #[tokio::test]
    async fn media_is_downloaded_once_and_a_superseded_job_stops_before_another_call() {
        let f = Fixture::new().await;
        let mut raw = post("").raw;
        raw.as_object_mut().unwrap().remove("text");
        raw["photo"] = json!([{"file_id":"p","file_unique_id":"fixture"}]);
        let item = Message::from_raw(raw);
        f.api.push_result(
            "getFile",
            Ok(json!({"file_unique_id":"fixture","file_path":"photos/fixture.jpg"})),
        );
        f.api.push_download(Some(b"\xff\xd8\xffsample".to_vec()));
        f.run(None, vec![item.clone(), item]).await;
        assert_eq!(f.api.calls().len(), 1);
        assert_eq!(f.d.db.teaching_samples(&f.scope).await.unwrap().len(), 2);
        f.d.db.begin_kick_teaching(&f.scope, CHAT, 43, 101).await.unwrap();
        f.run(None, vec![post(SALE)]).await;
        assert_eq!(f.judge.posts.lock().unwrap().len(), 1);
    }
}
