//! A moderator removal selects an account, never an unconditional list of examples.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::time::Duration;

use tokio::time::timeout;

use super::Dispatcher;
use super::kick_teaching::KickAuthor;
use crate::db::KickJob;
use crate::gate::verifier::digest;
use crate::judge::{self, JudgeInput, JudgeOutcome, Supplement};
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

// A profile decision sees only extracted offer terms. Require the stricter teaching
// parser to identify exactly the same direct Telegram address as the offer parser.
fn profile_sample(
    authored: &Authored,
    prepared: &Prepared,
    registry: &RegistrySnapshot,
) -> Option<(JudgeInput, Authored)> {
    let offer = spam::profile_offer::candidate(prepared, registry)?;
    let [target]: [String; 1] = teaching::destinations(authored).try_into().ok()?;
    let expected = match prepared.destinations.first()?.kind {
        spam::DestKind::Handle => format!("@{}", offer.destination),
        spam::DestKind::Tme => offer.destination,
        _ => return None,
    };
    if target != expected {
        return None;
    }
    Some((
        JudgeInput {
            text: offer.text,
            ..Default::default()
        },
        Authored {
            text: target,
            ..Default::default()
        },
    ))
}

fn can_learn_text(prepared: &Prepared, registry: &RegistrySnapshot) -> bool {
    if spam::explicit_offer(prepared, registry) || spam::profile_offer::candidate(prepared, registry).is_some() {
        return true;
    }
    // Reject unrelated conversation and standalone destinations even if a judge
    // misclassifies them. Terms inside a URL or handle are not authored prose.
    let spans = spam::visible_destination_ranges(&prepared.original, &prepared.destinations);
    let prose = spam::normalization::normalize(&spam::strip_ranges(&prepared.original, spans));
    let substantive = prose.chars().filter(|c| c.is_alphanumeric()).take(6).count() == 6;
    spam::seller_context(&prose)
        && (substantive && !prepared.destinations.is_empty()
            || spam::profile_ad_lexicon(&prose) && (substantive || !prepared.destinations.is_empty()))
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
        let Ok(key) = self.db.teaching_key(scope, self.clock.unix_seconds()).await else {
            return;
        };
        let mut allowed = moderation::allowlist(chat.username.as_deref(), &self.bot.username);
        for name in &author.aliases {
            allowed.insert(name.trim_start_matches('@').to_ascii_lowercase());
        }
        let current = |id| self.db.kick_teaching_current(scope, job, self.clock.unix_seconds(), id);
        let deadline = judge::call_timeout(&self.settings) + Duration::from_millis(250);
        let cache_scope = digest(&format!("join-profile:{}", chat.id));
        let mut seen = HashSet::new();
        // Spend the bounded job's time on likely promotions and recent evidence first.
        items.sort_by_cached_key(|item| {
            let text = &item.authored.text;
            let ad = spam::profile_ad_lexicon(&spam::normalization::normalize(text));
            let route = !teaching::destinations(&item.authored).is_empty();
            Reverse((ad, route || item.file.is_some(), item.at, item.message_id))
        });
        let profile = author
            .bio
            .as_ref()
            .filter(|_| self.settings.llm_bio_enabled_for(chat.id))
            .map(|text| Authored {
                text: text.clone(),
                ..Default::default()
            });
        let media_enabled = self.settings.llm_media_enabled_for(chat.id);
        let posts = items.iter().map(|item| (&item.authored, Some(item)));
        for (authored, item) in profile.iter().map(|bio| (bio, None)).chain(posts) {
            let is_bio = item.is_none();
            let file = item.and_then(|i| i.file.as_ref());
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
                continue;
            }
            let prepared = spam::prepare(authored);
            let snapshot = || {
                self.db
                    .registry_snapshot(chat.id, &prepared, allowed.clone(), self.clock.unix_seconds(), None)
            };
            let Ok(registry) = snapshot().await else { return };
            if exempt(&prepared, &registry) {
                continue;
            }
            let (input, target) = if is_bio {
                let Some((input, target)) = profile_sample(authored, &prepared, &registry) else {
                    continue;
                };
                (input, Some(target))
            } else {
                (
                    JudgeInput {
                        text: authored.text.clone(),
                        destinations: teaching::destinations(authored),
                        ..Default::default()
                    },
                    None,
                )
            };
            let Some(signature) = Signature::build(&key, authored, file, None) else {
                continue;
            };
            // A redacted profile and a message require independent verdicts.
            let identity = (is_bio, signature.identity());
            if signature.format == teaching::Format::Destination || seen.contains(&identity) {
                continue;
            }
            let version = item.map(|i| self.moderation.kick_history.version(chat.id, author.id, i));
            let message_id = version.as_ref().map(|v| v.message_id);
            if !current(message_id).await.unwrap_or(false) {
                // A human release may apply to only this message. A revoked job
                // or a later membership episode cancels the entire batch.
                if message_id.is_some() && current(None).await.unwrap_or(false) {
                    continue;
                }
                return;
            }
            let latest = || version.as_ref().is_none_or(|v| v.current());
            if !latest() {
                continue;
            }
            let bytes = if let Some(media) = file {
                let Ok(Ok(bytes)) = timeout(Duration::from_secs(4), media.download(&self.bot)).await else {
                    continue;
                };
                if !current(message_id).await.unwrap_or(false) || !latest() {
                    continue;
                }
                Some(bytes)
            } else {
                None
            };
            seen.insert(identity);
            let assessment = if is_bio {
                judge.assess_supplement(&input, Supplement::Profile { scope: &cache_scope })
            } else {
                judge.assess_teaching(&input, file.map(MediaRef::mime_type).zip(bytes.as_deref()))
            };
            let Ok(verdict @ JudgeOutcome::Verdict { p_spam, .. }) = timeout(deadline, assessment).await else {
                continue;
            };
            if !moderation::strong_decision(&self.settings, &verdict)
                || !is_bio && file.is_none() && !can_learn_text(&prepared, &registry)
            {
                continue;
            }
            if !prepared.destinations.is_empty() && !snapshot().await.is_ok_and(|current| !exempt(&prepared, &current))
            {
                continue;
            }
            let signature = if file.is_some() {
                let Some(signature) =
                    teaching::prepare_signature(key.clone(), authored.clone(), file.cloned(), bytes).await
                else {
                    continue;
                };
                signature
            } else {
                signature
            };
            let destination = target.and_then(|target| Signature::build(&key, &target, None, None));
            for sample in std::iter::once(signature).chain(destination) {
                if !latest() {
                    break;
                }
                if self
                    .db
                    .save_kick_teaching(scope, job, sample, p_spam, self.clock.unix_seconds(), version.clone())
                    .await
                    .is_err()
                {
                    return;
                }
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
    use crate::db::Db;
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
        posts: Mutex<Vec<JudgeInput>>,
        profiles: Mutex<Vec<JudgeInput>>,
        started: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    impl Judge for Recorder {
        fn assess<'a>(&'a self, _: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
            panic!("no ordinary text assessment or fallback")
        }

        fn assess_teaching<'a>(
            &'a self,
            input: &'a JudgeInput,
            media: Option<(&'static str, &'a [u8])>,
        ) -> BoxFuture<'a, JudgeOutcome> {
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

        fn assess_supplement<'a>(
            &'a self,
            input: &'a JudgeInput,
            extra: Supplement<'a>,
        ) -> BoxFuture<'a, JudgeOutcome> {
            assert!(matches!(extra, Supplement::Profile { .. }));
            self.profiles.lock().unwrap().push(input.clone());
            Box::pin(std::future::ready(JudgeOutcome::Verdict {
                provider: "gemini".into(),
                p_spam: 1.0,
            }))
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
            };
            self.d
                .judge_kick_samples(&self.scope, self.job, &chat, &author, items)
                .await;
        }
    }

    #[tokio::test]
    async fn author_aliases_exempt_own_routes_without_adding_metadata_to_other_assessments() {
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
        assert!(f.judge.profiles.lock().unwrap().is_empty());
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
        assert_eq!(samples.len(), 4);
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

    #[test]
    fn profile_never_promotes_a_bare_handle_generic_host_or_ambiguous_target() {
        for text in [
            "@example_seller",
            "出售 API key，請私訊 https://example.org/shop",
            "出售 API key，請私訊 @example_seller 或 @example_other",
            "出售 API key，請私訊 https://t.me/example_seller?start=1",
        ] {
            let item = post(text);
            let authored = crate::tg::extract::head_authored(&item.raw);
            assert!(profile_sample(&authored, &spam::prepare(&authored), &RegistrySnapshot::default()).is_none());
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
