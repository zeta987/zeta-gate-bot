//! A match is local evidence for this revision, never a new registry confirmation.

use std::sync::LazyLock;

use regex::Regex;

use super::{Action, Authored, Message, Prepared, RegistrySnapshot, Settings, spam};
use crate::teaching::{Hit, Mode, Quality};

/// Also protect commands addressed to another bot and old, normalized revisions.
pub(crate) fn is_command(text: &str) -> bool {
    let Some(token) = text.split_whitespace().next() else {
        return false;
    };
    let Some(command) = token.strip_prefix('/') else {
        return false;
    };
    let name = command.split_once('@').map_or(command, |(name, _)| name);
    ["black", "blacklist", "teach", "teachall", "teachstatus"]
        .iter()
        .chain(crate::bot::targets::TEACHING_ALIASES.iter())
        .any(|cmd| name.eq_ignore_ascii_case(cmd))
}

pub(super) fn reason(hit: Hit) -> &'static str {
    match (hit.quality, hit.mode) {
        (Quality::Similar, _) => "manual_similar",
        (_, Mode::Blacklist) => "manual_blacklist",
        (_, Mode::Teach) => "manual_teach",
    }
}

pub(super) fn action(
    hit: Hit,
    settings: &Settings,
    message: &Message,
    authored: &Authored,
    prepared: &Prepared,
    registry: &RegistrySnapshot,
) -> Action {
    if !hit.can_ban(settings)
        || hit.mode == Mode::Teach && !settings.llm_ban_enabled_for(message.chat.id)
        || message.from.as_ref().is_none_or(|user| user.raw["is_bot"] != false)
        || crate::bot::targets::explicit_reply(message).is_some()
        || !authored.button_urls.is_empty()
        || [
            "sender_business_bot",
            "forward_from",
            "forward_from_chat",
            "forward_sender_name",
            "forward_date",
            "via_bot",
            "quote",
            "external_reply",
            "reply_markup",
        ]
        .iter()
        .any(|key| !message.raw[*key].is_null())
        || prepared.destinations.iter().any(|d| {
            registry.exempts(d) || spam::url_host_key(d).is_some_and(|host| registry.allowlist.contains(&host))
        })
    {
        return Action::Review;
    }
    // Never interpret an instruction (or a question mark) inside a URL as prose.
    let spans = spam::visible_destination_ranges(&prepared.original, &prepared.destinations);
    let visible = spans.len();
    let prose = spam::normalization::normalize(&spam::strip_ranges(&prepared.original, spans));
    if caution_in_prose(&prose) {
        return Action::Review;
    }
    if hit.quality == Quality::Destination {
        let hidden = authored.entities.iter().filter(|e| e.kind == "text_link").count();
        let standalone = visible == 1 && prose.trim().is_empty() && !authored.has_media;
        if visible + hidden != 1
            || prepared.destinations.len() != 1
            || crate::teaching::destinations(authored).len() != 1
            || !standalone && !promotion(&prose) && !spam::explicit_offer(prepared, registry)
        {
            return Action::Review;
        }
    }
    Action::Ban
}

pub(crate) fn caution(text: &str) -> bool {
    let prepared = spam::prepare(&Authored {
        text: text.to_owned(),
        ..Default::default()
    });
    let spans = spam::visible_destination_ranges(text, &prepared.destinations);
    caution_in_prose(&spam::normalization::normalize(&spam::strip_ranges(text, spans)))
}

fn caution_in_prose(prose: &str) -> bool {
    static REPORT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"禁止|严禁|禁售|不得|不许|不准|不允许|违规|违者|冒充|冒用|投诉|别加|勿加|不要|黑名单",
            r"|反诈|防诈|诈骗|小心|请勿|检举|举报|假冒|警告|警示|当心|慎防|钓鱼",
            r"|(?:不|别|勿)(?:要|可|能|再)?(?:联系|联络|私聊|私信|私讯|点|买|下单|加入)",
            r"|(?-u:\b(?:beware|warning|avoid|report(?:ed|ing)?|scam(?:mer)?|spam|phishing|fake|never|don't|not|prohibited|forbidden|banned)\b)",
        )).unwrap()
    });
    REPORT.is_match(prose)
        || spam::excluded_offer(&Prepared {
            norm: prose.to_owned(),
            ..Default::default()
        })
}

fn promotion(prose: &str) -> bool {
    static ROUTE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:请|欢迎|有意|业务|详情)(?:联系|联络|咨询|洽询|私聊|私信|私讯|加我|找我)",
            r"|(?:联系|联络|私聊|私信|私讯)我|(?:请|欢迎|立即|马上|点击)(?:下单|订购)|下单请|购买链接|限时优惠|立即购买|点击购买|进群领取",
            r"|(?:^|[\s，。:!])(?:下单|订购)(?:\s|[:!]|$)",
            r"|(?-u:\b(?:contact me|dm me|order now|buy now|place your order|click to buy)\b)",
        )).unwrap()
    });
    spam::seller_context(prose) && ROUTE.is_match(prose)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::db::Db;
    use crate::judge::{Judge, JudgeInput, JudgeOutcome, provider::BoxFuture};
    use crate::moderation::Moderation;
    use crate::teaching::{Scope, Signature};
    use crate::tg::{extract, media::MediaRef};

    const CHAT: i64 = -100111;

    fn settings() -> Settings {
        Settings::from_pairs([
            ("BOT_TOKEN", "test-token"),
            ("PUBLIC_BASE_URL", "https://example.test"),
            ("CAP_ADMIN_KEY", "test-key"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222,-100333,-100444"),
            ("SHARED_CONFIRMATION_GROUPS", "-100111,-100222,-100333,-100444"),
            ("MODERATION_MODE", "enforce"),
            ("LLM_MODE", "assist"),
            ("LLM_PROVIDER", "gemini"),
            ("LLM_BAN_CHAT_IDS", "-100111"),
        ])
        .unwrap()
    }

    fn message(text: &str) -> Message {
        Message::from_raw(json!({
            "message_id": 3, "date": 50, "text": text,
            "from": {"id": 42, "is_bot": false}, "chat": {"id": CHAT, "type": "supergroup"}
        }))
    }

    #[test]
    fn teaching_menu_aliases_stay_local_even_when_addressed_to_another_bot() {
        for name in crate::bot::targets::TEACHING_ALIASES {
            assert!(is_command(&format!("/{}@other_bot example", name.to_ascii_uppercase())));
        }
        assert!(!is_command("/teachall_listed example"));
        assert!(!is_command("/raid_status"));
    }

    #[test]
    fn only_prose_outside_a_destination_can_warn_about_that_destination() {
        let url = "https://example.org/scam?report=warning";
        assert!(!caution(url));
        assert!(!caution(&format!("下單 {url}")));
        for warning in ["小心詐騙", "请勿联络", "檢舉", "反詐", "冒用", "不要點", "Beware"] {
            assert!(caution(&format!("{warning} {url}")), "{warning}");
        }
    }

    #[tokio::test]
    async fn commands_stay_local_and_do_not_leak_as_context_for_a_later_edit() {
        #[derive(Default)]
        struct Recorder(std::sync::Mutex<Vec<JudgeInput>>);
        impl Judge for Recorder {
            fn assess<'a>(&'a self, input: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
                self.0.lock().unwrap().push(input.clone());
                Box::pin(std::future::ready(JudgeOutcome::NoOpinion { reason: "test".into() }))
            }
        }

        let mut settings = settings();
        settings.llm_media_chats.insert(CHAT);
        let db = Db::open(":memory:").await.unwrap();
        let judge = Arc::new(Recorder::default());
        let telegram = Arc::new(crate::tg::testing::FakeTelegram::default());
        let observer = Moderation::new(db, Arc::new(settings))
            .with_judge(judge.clone())
            .with_profile_lookup(crate::tg::Bot::new(telegram.clone(), 5, "gate_bot"));
        let initial = message("/teach 出售官key @example_seller_bot");
        let review = observer.observe(&initial, "gate_bot", 50).await.unwrap().unwrap();
        assert_eq!(review.action, Action::Review);
        let mut raw = initial.raw;
        raw.as_object_mut().unwrap().remove("text");
        raw["caption"] = json!("/blacklist@GATE_BOT 出售官key @example_seller_bot");
        raw["photo"] = json!([{"file_id":"photo","file_unique_id":"selected"}]);
        raw["edit_date"] = json!(51);
        let edited = Message::from_raw(raw);
        let review = observer.observe(&edited, "gate_bot", 51).await.unwrap().unwrap();
        assert_eq!(review.action, Action::Review);
        assert!(observer.observe(&edited, "gate_bot", 52).await.unwrap().is_none());
        assert!(judge.0.lock().unwrap().is_empty());
        assert!(telegram.calls().is_empty());

        let mut plain = message("出售官key @example_seller_bot").raw;
        plain["edit_date"] = json!(53);
        observer
            .observe(&Message::from_raw(plain), "gate_bot", 53)
            .await
            .unwrap();
        let seen = judge.0.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].previous_text.is_none());
    }

    #[test]
    fn a_link_inside_prose_requires_an_unambiguous_route_to_order() {
        let settings = settings();
        let hit = Hit {
            id: 1,
            mode: Mode::Blacklist,
            quality: Quality::Destination,
            score: None,
            supplemental: false,
            template_only: false,
        };
        let registry = RegistrySnapshot::default();
        let decide = |text| {
            let message = message(text);
            let authored = extract::authored(&message.raw);
            action(
                hit,
                &settings,
                &message,
                &authored,
                &spam::prepare(&authored),
                &registry,
            )
        };
        for text in [
            "立即下單 https://example.org/Offer?item=3",
            "聯絡我 @example_seller",
            "下單 @example_seller",
        ] {
            assert_eq!(decide(text), Action::Ban, "{text}");
        }
        for text in [
            "我已下單，謝謝 @example_seller",
            "有人認識 @example_seller 嗎",
            "禁止聯絡我 @example_seller",
            "小心，請勿下單 @example_seller",
            "「立即下單 @example_seller」",
            "Do not contact me @example_seller",
            "歡迎下單 @example_seller 和 @example_other",
            "看看 https://example.org/Offer?item=3",
        ] {
            assert_eq!(decide(text), Action::Review, "{text}");
        }
    }

    #[tokio::test]
    async fn a_teaching_review_gives_neither_clean_credit_nor_a_repeat_penalty() {
        let settings = Arc::new(settings());
        let db = Db::open(":memory:").await.unwrap();
        let scope = Scope::configured(&settings).unwrap();
        let observer = Moderation::new(db.clone(), settings);
        let post = message("今天沿著河岸散步，河畔樹木長出新芽，涼風輕拂著水面。");
        let key = db.teaching_key(&scope, 40).await.unwrap();
        let sample = Signature::build(&key, &extract::authored(&post.raw), None, None).unwrap();
        let (id, _) = db
            .teaching_change()
            .await
            .save_teaching(&scope, Mode::Teach, 1, 40, sample, None)
            .await
            .unwrap()
            .unwrap();
        let observed = observer.observe(&post, "gate_bot", 50).await.unwrap().unwrap();
        assert_eq!(observed.action, Action::Review);
        assert_eq!(observed.case.reasons[0].code, "manual_teach");
        assert_eq!(observed.case.reasons[0].evidence, id.to_string());
        assert_eq!(db.member_meta(CHAT, 42).await.unwrap().clean_msgs, 0);
        assert!(!db.recent_actionable(CHAT, 42, 4, 51).await.unwrap());
        let revision = db.case_revision(&observed.case).await.unwrap().unwrap();
        assert!(
            !db.can_claim_post_leave(&revision, Some(observed.case.id), None)
                .await
                .unwrap()
        );
        assert!(
            db.claim_case(observed.case.id, "open", "confirmed", 7, 55)
                .await
                .unwrap()
        );
        assert!(db.recent_actionable(CHAT, 42, 4, 56).await.unwrap());
    }

    #[tokio::test]
    async fn weak_automatic_teaching_adds_review_without_suppressing_an_independent_offer_ban() {
        struct Seller;
        impl Judge for Seller {
            fn assess<'a>(&'a self, _: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
                Box::pin(std::future::ready(JudgeOutcome::NoOpinion { reason: "test".into() }))
            }

            fn assess_offer<'a>(&'a self, _: &'a JudgeInput, _: &'a str) -> BoxFuture<'a, JudgeOutcome> {
                Box::pin(std::future::ready(JudgeOutcome::Verdict {
                    provider: crate::judge::gemini::NAME.into(),
                    p_spam: 0.99,
                }))
            }
        }

        for (body, expected) in [
            ("今天沿著河岸散步，河畔樹木長出新芽，涼風輕拂著水面。", Action::Review),
            (
                "🧰 雲端模型 API k\u{e01ab}ey 現貨供應\n@example_seller ← 業務詳情，本帳號不回覆",
                Action::Ban,
            ),
        ] {
            let config = Arc::new(settings());
            let scope = Scope::configured(&config).unwrap();
            let db = Db::open(":memory:").await.unwrap();
            db.record_join(CHAT, 42, 35, "join", None, "alice").await.unwrap();
            let post = message(body);
            let key = db.teaching_key(&scope, 40).await.unwrap();
            let sample = Signature::build(&key, &extract::authored(&post.raw), None, None).unwrap();
            assert!(sample.corroborates(&sample));
            if expected == Action::Ban {
                let owner_post = message(&format!("{body}！"));
                let anchor = Signature::build(&key, &extract::authored(&owner_post.raw), None, None).unwrap();
                assert!(anchor.variant_of(&sample) && anchor.corroborates(&sample));
                db.teaching_change()
                    .await
                    .save_teaching(&scope, Mode::Blacklist, 9, 39, anchor, None)
                    .await
                    .unwrap()
                    .unwrap();
            }
            db.teaching_change()
                .await
                .save_teaching(&scope, Mode::Teach, 0, 40, sample, Some(0.9))
                .await
                .unwrap()
                .unwrap();
            let observer = Moderation::new(db.clone(), config).with_judge(Arc::new(Seller));
            let observed = observer.observe(&post, "gate_bot", 50).await.unwrap().unwrap();
            assert_eq!(observed.action, expected);
            if expected == Action::Ban {
                assert!(observed.enforced);
                assert_eq!(observed.case.reasons[0].code, "decision_ban");
                assert!(!observed.case.reasons.iter().any(|r| r.code.starts_with("manual_")));
            } else {
                assert!(!observed.enforced);
                assert!(observed.case.is_manual_sample());
                assert_eq!(db.member_meta(CHAT, 42).await.unwrap().clean_msgs, 0);
                assert!(!db.recent_actionable(CHAT, 42, 4, 51).await.unwrap());
            }
        }
    }

    #[tokio::test]
    async fn weak_media_does_not_claim_an_independent_media_or_profile_review() {
        const JPEG: &[u8] = b"\xff\xd8\xff\xe0";
        struct MediaJudge;
        impl Judge for MediaJudge {
            fn assess<'a>(&'a self, _: &'a JudgeInput) -> BoxFuture<'a, JudgeOutcome> {
                Box::pin(std::future::ready(JudgeOutcome::NoOpinion { reason: "test".into() }))
            }
            fn assess_supplement<'a>(
                &'a self,
                _: &'a JudgeInput,
                extra: crate::judge::Supplement<'a>,
            ) -> BoxFuture<'a, JudgeOutcome> {
                assert!(matches!(extra, crate::judge::Supplement::Media { bytes, .. } if bytes == JPEG));
                Box::pin(std::future::ready(JudgeOutcome::Verdict {
                    provider: crate::judge::gemini::NAME.into(),
                    p_spam: 0.99,
                }))
            }
        }

        for (caption, reason) in [("", "media_only"), ("⬅️⬅️看這", "profile_pointer_review_only")] {
            let mut config = settings();
            if caption.is_empty() {
                config.llm_media_chats.insert(CHAT);
            }
            let db = Db::open(":memory:").await.unwrap();
            let scope = Scope::configured(&config).unwrap();
            let mut raw = message("").raw;
            raw.as_object_mut().unwrap().remove("text");
            raw["photo"] = json!([{"file_id":"photo","file_unique_id":"selected"}]);
            raw["caption"] = json!(caption);
            let file = MediaRef::from_message(&raw).unwrap();
            let key = db.teaching_key(&scope, 40).await.unwrap();
            let sample = Signature::build(&key, &extract::authored(&raw), Some(&file), Some(JPEG)).unwrap();
            db.teaching_change()
                .await
                .save_teaching(&scope, Mode::Teach, 0, 40, sample, Some(0.9))
                .await
                .unwrap()
                .unwrap();
            let api = Arc::new(crate::tg::testing::FakeTelegram::default());
            api.push_result(
                "getFile",
                Ok(json!({"file_unique_id":"selected","file_path":"photos/test.jpg"})),
            );
            api.push_download(Some(JPEG.to_vec()));
            api.push_result(
                "getChatMember",
                Ok(json!({"user":{"id":42,"is_bot":false},"status":"member"})),
            );
            api.push_result("getChat", Ok(json!({"id":42,"type":"private","bio":"@example_seller"})));
            let observer = Moderation::new(db, Arc::new(config))
                .with_judge(Arc::new(MediaJudge))
                .with_profile_lookup(crate::tg::Bot::new(api.clone(), 5, "gate_bot"));
            let observed = observer
                .observe(&Message::from_raw(raw), "gate_bot", 50)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(observed.action, Action::Review);
            assert_eq!(observed.case.reasons[0].code, reason);
            assert!(!observed.case.is_manual_sample());
            assert_eq!(api.calls().iter().filter(|(name, _)| name == "getFile").count(), 1);
        }
    }

    #[tokio::test]
    async fn replacing_an_attachment_without_a_judge_rechecks_the_same_caption_once() {
        let settings = Arc::new(settings());
        let db = Db::open(":memory:").await.unwrap();
        let scope = Scope::configured(&settings).unwrap();
        let observer = Moderation::new(db.clone(), settings);
        let mut raw = message("").raw;
        raw.as_object_mut().unwrap().remove("text");
        raw["photo"] = json!([{"file_id":"photo","file_unique_id":"selected"}]);
        let key = db.teaching_key(&scope, 40).await.unwrap();
        let file = MediaRef::from_message(&raw).unwrap();
        let sample = Signature::build(&key, &extract::authored(&raw), Some(&file), None).unwrap();
        db.teaching_change()
            .await
            .save_teaching(&scope, Mode::Blacklist, 1, 40, sample, None)
            .await
            .unwrap()
            .unwrap();
        raw["photo"][0]["file_unique_id"] = json!("other");
        assert!(
            observer
                .observe(&Message::from_raw(raw.clone()), "gate_bot", 50)
                .await
                .unwrap()
                .is_none()
        );
        raw["photo"][0]["file_unique_id"] = json!("selected");
        raw["edit_date"] = json!(60);
        let edited = Message::from_raw(raw);
        let observed = observer.observe(&edited, "gate_bot", 60).await.unwrap().unwrap();
        assert_eq!(
            (observed.case.revision, observed.action, observed.enforced),
            (2, Action::Ban, true)
        );
        assert!(observer.observe(&edited, "gate_bot", 61).await.unwrap().is_none());
        // Revoked before enforcement, then reopened after a failed Telegram call.
        let id = observed.case.id;
        assert!(!db.recent_actionable(CHAT, 42, 4, 61).await.unwrap());
        assert!(!db.has_other_case(CHAT, 42, 4).await.unwrap());
        assert!(db.claim_case(id, "open", "processing", 5, 62).await.unwrap());
        assert!(db.claim_case(id, "processing", "open", 5, 63).await.unwrap());
        assert!(!db.recent_actionable(CHAT, 42, 4, 64).await.unwrap());
        assert!(!db.has_other_case(CHAT, 42, 4).await.unwrap());
        assert!(db.claim_case(id, "open", "banned", 5, 65).await.unwrap());
        assert!(db.recent_actionable(CHAT, 42, 4, 66).await.unwrap());
        assert!(db.has_other_case(CHAT, 42, 4).await.unwrap());
    }
}
