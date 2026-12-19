//! One owner-requested proposal, with no command route and no automatic action.

use std::collections::HashSet;

use super::{Dispatcher, NewSweep, SendMessageOptions, SweepCandidate, card, texts};
use crate::db::sweep_state::MAX_SWEEP_CANDIDATES;

impl Dispatcher {
    /// Return the batch and Telegram message IDs only after binding the card.
    pub(crate) async fn send_nominated_sweep(
        &self,
        actor: i64,
        chat: i64,
        group: char,
        targets: &[(u8, i64)],
    ) -> Result<(i64, i64), String> {
        let destination = self.settings.admin_chat_id.ok_or("missing review group")?;
        let mut numbers = HashSet::new();
        let mut users = HashSet::new();
        if !matches!(group, 'A' | 'B')
            || !(1..=MAX_SWEEP_CANDIDATES).contains(&targets.len())
            || targets.iter().any(|&(number, user)| {
                number == 0
                    || user <= 0
                    || user == actor
                    || user == self.bot.id
                    || !numbers.insert(number)
                    || !users.insert(user)
            })
        {
            return Err("invalid or duplicate nomination".into());
        }
        if !self.sweep_enabled(chat, destination) || self.settings.is_profile_attribution_test_chat(chat) {
            return Err("source unavailable".into());
        }
        let snapshot = self
            .db
            .nomination_snapshot(chat, targets)
            .await
            .map_err(|_| "member snapshot unavailable")?;
        if !self.is_review_owner(actor, true).await || !self.sweep_authorized(chat, actor).await {
            return Err("review owner or source authorization unavailable".into());
        }
        let source = self
            .owner_unban_target(chat)
            .await
            .filter(|source| source.kind == "supergroup")
            .ok_or("source supergroup or bot permissions unavailable")?;
        let mut candidates = Vec::with_capacity(targets.len());
        for &(number, user) in targets {
            let member = self
                .sweep_member(chat, actor, user)
                .await
                .map_err(|_| format!("{group}{number} membership lookup failed"))?
                .ok_or_else(|| format!("{group}{number} is not an ordinary member"))?;
            if self.verifier.is_joining(chat, user) {
                return Err(format!("{group}{number} is verifying"));
            }
            candidates.push(SweepCandidate {
                user_id: user,
                name: super::super::targets::full_name(&member.user),
                username: card::profile_username(member.user.username.as_deref()).map(str::to_owned),
                // The creation transaction retrieves the actual membership and generation.
                joined_at: None,
                generation: 0,
                // The required legacy columns carry no signals for a nomination.
                score: 0,
                reasons: 0,
                nomination: Some((group, number)),
            });
        }
        if !self.sweep_authorized(chat, actor).await || !self.is_review_owner(actor, true).await {
            return Err("authorization changed before creating nominations".into());
        }
        let batch = self
            .db
            .create_sweep(NewSweep {
                source_chat_id: chat,
                actor_id: actor,
                card_chat_id: destination,
                now: self.clock.unix_seconds(),
                candidates,
                nomination_snapshot: Some(snapshot),
            })
            .await
            .map_err(|_| "batch not created: protected, duplicate, stale or unavailable")?;
        let title = texts::card_chat_plain(chat, source.title.as_deref().unwrap_or_default());
        let (body, markup, entities) = card::render(
            &batch,
            &title,
            source.username.as_deref(),
            Some(self.clock.unix_seconds()),
        );
        let sent = self
            .bot
            .send_plain_card(
                destination,
                &body,
                SendMessageOptions {
                    reply_markup: Some(&markup),
                    ..Default::default()
                },
                entities,
                false,
            )
            .await
            .map_err(|err| format!("sweep {} delivery unconfirmed (code {})", batch.id, err.code))?;
        if sent.chat.id != destination
            || sent.message_id <= 0
            || !self
                .db
                .anchor_sweep(batch.id, destination, sent.message_id, self.clock.unix_seconds())
                .await
                .unwrap_or(false)
        {
            return Err(format!(
                "sweep {} message {} binding unconfirmed",
                batch.id, sent.message_id
            ));
        }
        Ok((batch.id, sent.message_id))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};

    use serde_json::json;

    use super::*;
    use crate::clock::TestClock;
    use crate::config::Settings;
    use crate::db::Db;
    use crate::gate::capd::{CapClient, CapConfig};
    use crate::gate::verifier::Verifier;
    use crate::tg::{Bot, testing::FakeTelegram};

    const SOURCE: i64 = -100111;
    const HQ: i64 = -100999;
    const ACTOR: i64 = 7;
    const NOW: i64 = 1_800_000_000;

    async fn fixture() -> (Dispatcher, Arc<FakeTelegram>) {
        let settings = Arc::new(
            Settings::from_pairs([
                ("BOT_TOKEN", "42:TEST"),
                ("CAP_ADMIN_KEY", "test-admin-key"),
                ("PUBLIC_BASE_URL", "https://gate.example.test"),
                ("ALLOWED_CHAT_IDS", "-100111"),
                ("ADMIN_CHAT_ID", "-100999"),
                ("MODERATION_MODE", "confirmed"),
            ])
            .unwrap(),
        );
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), 42, "fixture_gate_bot");
        let clock = Arc::new(TestClock::new(UNIX_EPOCH + Duration::from_secs(NOW as u64)));
        let db = Db::open(":memory:").await.unwrap();
        let cap = Arc::new(
            CapClient::new(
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
            .unwrap(),
        );
        let verifier = Arc::new(Verifier::new(
            bot.clone(),
            db.clone(),
            cap,
            settings.clone(),
            clock.clone(),
        ));
        (Dispatcher::new(verifier, bot, db, settings, clock), api)
    }

    fn authorize(api: &FakeTelegram, users: &[i64], restricted: Option<bool>) {
        for id in [HQ, SOURCE, HQ] {
            api.push_result(
                "getChat",
                Ok(json!({"id":id,"type":"supergroup","title":"Example Group"})),
            );
        }
        for _ in 0..2 {
            api.push_result(
                "getChatAdministrators",
                Ok(json!([
                    {"status":"creator","user":{"id":ACTOR,"is_bot":false}}
                ])),
            );
        }
        for id in [ACTOR, 42].into_iter().chain(users.iter().copied()).chain([ACTOR]) {
            let admin = id == ACTOR || id == 42;
            let username = match id {
                51 => Some("Example_User"),
                53 => Some("other?start=link"),
                _ => None,
            };
            api.push_result(
                "getChatMember",
                Ok(json!({
                    "user":{"id":id,"is_bot":id==42,"first_name":"🦉 Alice https://example.org","username":username},
                    "status":if admin { "administrator" } else if restricted.is_some() { "restricted" } else { "member" },
                    "is_member":restricted,
                    "can_restrict_members": admin
                })),
            );
        }
    }

    #[tokio::test]
    async fn creation_records_only_verified_observations_and_binds_an_unselected_card_once() {
        let (d, api) = fixture().await;
        for (group, targets) in [
            ('C', [(1, 51), (2, 52)]),
            ('A', [(1, 51), (1, 52)]),
            ('B', [(1, 51), (2, 51)]),
            ('A', [(1, ACTOR), (2, 42)]),
        ] {
            assert!(d.send_nominated_sweep(ACTOR, SOURCE, group, &targets).await.is_err());
        }
        assert!(api.calls().is_empty());
        authorize(&api, &[51, 52], None);
        let (id, card) = d
            .send_nominated_sweep(ACTOR, SOURCE, 'B', &[(2, 51), (8, 52)])
            .await
            .unwrap();
        let batch = d.db.sweep_status(id, ACTOR, HQ).await.unwrap().unwrap();
        assert_eq!(batch.card_message_id, Some(card));
        assert_eq!(batch.expires_at, NOW + 900);
        assert_eq!(batch.entries.len(), 2);
        assert!(
            batch
                .entries
                .iter()
                .all(|e| !e.selected && !e.attempted && e.result.is_none())
        );
        assert_eq!(batch.entries[1].candidate.nomination, Some(('B', 8)));
        let member = d.db.get_member(SOURCE, 51).await.unwrap().unwrap();
        assert_eq!((member.joined_at, member.source.as_deref()), (None, Some("seen")));
        authorize(&api, &[51], None);
        assert!(d.send_nominated_sweep(ACTOR, SOURCE, 'A', &[(1, 51)]).await.is_err());
        let calls = api.calls();
        assert!(
            !calls
                .iter()
                .any(|(method, _)| matches!(method.as_str(), "banChatMember" | "restrictChatMember"))
        );
        let mut cards = calls.iter().filter(|(method, _)| method == "sendMessage");
        let body = &cards.next().unwrap().1;
        assert!(cards.next().is_none());
        let text = body["text"].as_str().unwrap();
        for label in [
            "B 待核實",
            "人工提名，未裁定",
            "未自動處分",
            "15 分鐘",
            "B2.",
            "B8.",
            "已選 0 位",
        ] {
            assert!(text.contains(label), "{label}");
        }
        assert!(!text.contains("0 分 ·"));
        let markup = &body["reply_markup"]["inline_keyboard"];
        assert_eq!(markup[0][0]["callback_data"], format!("sw:{id}:0:n:t0,1"));
        assert!(!markup.to_string().contains(":ban") && !markup.to_string().contains(":kick"));
    }

    #[tokio::test]
    async fn both_nomination_tiers_link_verified_profiles_without_using_display_names_as_urls() {
        for tier in ['A', 'B'] {
            let (d, api) = fixture().await;
            authorize(&api, &[51, 52, 53], None);
            let (id, _) = d
                .send_nominated_sweep(ACTOR, SOURCE, tier, &[(1, 51), (2, 52), (3, 53)])
                .await
                .unwrap();
            let batch = d.db.sweep_status(id, ACTOR, HQ).await.unwrap().unwrap();
            assert_eq!(batch.entries[0].candidate.username.as_deref(), Some("Example_User"));
            assert!(
                batch.entries[1..]
                    .iter()
                    .all(|entry| entry.candidate.username.is_none())
            );
            let (_, body) = api
                .calls()
                .into_iter()
                .find(|(method, _)| method == "sendMessage")
                .unwrap();
            let links = body["entities"].as_array().unwrap();
            assert_eq!(links.len(), 4);
            assert_eq!(links[0]["url"], "https://web.telegram.org/k/#-100111");
            assert_eq!(links[1]["url"], "https://t.me/Example_User?profile");
            assert_eq!(links[2]["url"], "tg://user?id=52");
            assert_eq!(links[3]["url"], "tg://user?id=53");
            assert!(!body.to_string().contains("https://example.org"));
            for entity in &links[1..] {
                let display = crate::tg::extract::utf16_slice(
                    body["text"].as_str().unwrap(),
                    entity["offset"].as_u64().unwrap() as usize,
                    entity["length"].as_u64().unwrap() as usize,
                );
                assert_eq!(display, Some("🦉 Alice https：//example．org"));
            }
        }
    }

    #[tokio::test]
    async fn restricted_nominees_must_still_be_members() {
        for is_member in [false, true] {
            let (d, api) = fixture().await;
            authorize(&api, &[51], Some(is_member));
            let result = d.send_nominated_sweep(ACTOR, SOURCE, 'A', &[(1, 51)]).await;
            assert_eq!(result.is_ok(), is_member, "{result:?}");
            assert_eq!(d.db.get_member(SOURCE, 51).await.unwrap().is_some(), is_member);
            assert_eq!(api.calls().iter().any(|(method, _)| method == "sendMessage"), is_member);
        }
    }

    #[tokio::test]
    async fn unconfirmed_delivery_leaves_no_active_card_and_no_automatic_resend() {
        let (d, api) = fixture().await;
        authorize(&api, &[51], None);
        api.push_result("sendMessage", Err(crate::tg::TgError::new(503, "unconfirmed")));
        let error = d
            .send_nominated_sweep(ACTOR, SOURCE, 'A', &[(1, 51)])
            .await
            .unwrap_err();
        assert!(error.contains("delivery unconfirmed"));
        assert!(d.db.sweep_status(1, ACTOR, HQ).await.unwrap().is_none());
        authorize(&api, &[51], None);
        assert!(d.send_nominated_sweep(ACTOR, SOURCE, 'A', &[(1, 51)]).await.is_err());
        assert_eq!(
            api.calls().iter().filter(|(method, _)| method == "sendMessage").count(),
            1
        );
    }

    #[tokio::test]
    async fn no_partial_card_or_partial_observation_when_a_candidate_is_protected() {
        let (d, api) = fixture().await;
        d.db.approve_member(SOURCE, 52).await.unwrap();
        authorize(&api, &[51, 52], None);
        assert!(
            d.send_nominated_sweep(ACTOR, SOURCE, 'A', &[(1, 51), (2, 52)])
                .await
                .is_err()
        );
        assert!(d.db.get_member(SOURCE, 51).await.unwrap().is_none());
        assert!(d.db.get_member(SOURCE, 52).await.unwrap().is_none());
        assert!(!api.calls().iter().any(|(method, _)| method == "sendMessage"));
    }
}
