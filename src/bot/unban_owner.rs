//! Live authorization for the review group owner and cross-group unban targets.

use std::time::Duration;

use tokio::time::timeout;

use super::{Dispatcher, dispatch::is_group};
use crate::db::DbError;
use crate::tg::types::{Chat, ChatMember};

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

impl Dispatcher {
    async fn unban_group(&self, chat_id: i64) -> Option<Chat> {
        if chat_id >= 0 {
            return None;
        }
        let chat = timeout(LOOKUP_TIMEOUT, self.bot.get_chat(chat_id)).await.ok()?.ok()?;
        (chat.id == chat_id && is_group(&chat)).then_some(chat)
    }

    pub(super) async fn is_unban_owner(&self, actor_id: i64) -> bool {
        self.is_review_owner(actor_id, false).await
    }

    pub(super) async fn is_review_owner(&self, actor_id: i64, require_private: bool) -> bool {
        let Some(review) = self.settings.admin_chat_id else {
            return false;
        };
        actor_id > 0
            && actor_id != self.bot.id
            && self
                .unban_group(review)
                .await
                .is_some_and(|chat| !require_private || super::probe::private_admin_chat(&chat))
            && matches!(
                timeout(LOOKUP_TIMEOUT, self.bot.get_chat_owner(review)).await,
                Ok(Ok(Some(owner))) if owner == actor_id
            )
    }

    pub(super) async fn owner_unban_target(&self, chat_id: i64) -> Option<Chat> {
        if self.settings.admin_chat_id == Some(chat_id) || !self.settings.chat_allowed(chat_id) || self.bot.id <= 0 {
            return None;
        }
        let chat = self.unban_group(chat_id).await?;
        let member = timeout(LOOKUP_TIMEOUT, self.bot.get_chat_member(chat_id, self.bot.id))
            .await
            .ok()?
            .ok()?;
        (member.user.id == self.bot.id
            && member.user.is_bot
            && member.status == "administrator"
            && member.can_restrict_members)
            .then_some(chat)
    }

    pub(super) async fn owner_can_unban(&self, actor_id: i64, chat_id: i64) -> bool {
        self.is_unban_owner(actor_id).await && self.owner_unban_target(chat_id).await.is_some()
    }

    /// A previously observed release or replacement retires this button, not the member's history.
    pub(super) async fn owner_card_ban_is_current(
        &self,
        chat_id: i64,
        user_id: i64,
        stamp: i64,
        member: &ChatMember,
    ) -> Result<bool, DbError> {
        if member.user.id != user_id || super::join::membership(member).is_none() {
            return Ok(false);
        }
        if member.status == "kicked" && member.until_date == Some(0) {
            return Ok(self.db.ban_stamp(chat_id, user_id).await? == Some(stamp));
        }
        if member.status != "kicked" || member.until_date.is_some_and(|end| end > 0) {
            self.db.retire_unban_button(chat_id, user_id, stamp).await?;
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};

    use super::*;
    use crate::clock::SystemClock;
    use crate::config::Settings;
    use crate::db::Db;
    use crate::gate::capd::{CapClient, CapConfig};
    use crate::gate::verifier::Verifier;
    use crate::tg::testing::FakeTelegram;
    use crate::tg::{Bot, TgError};

    const REVIEW: i64 = -100111;
    const TARGET: i64 = -100222;
    const BOT: i64 = 42;

    async fn fixture() -> (Dispatcher, Arc<FakeTelegram>) {
        let settings = Arc::new(
            Settings::from_pairs([
                ("BOT_TOKEN", "42:TEST"),
                ("CAP_ADMIN_KEY", "test-admin-key"),
                ("PUBLIC_BASE_URL", "https://gate.example.test"),
                ("ADMIN_CHAT_ID", "-100111"),
            ])
            .unwrap(),
        );
        let db = Db::open(":memory:").await.unwrap();
        let api = Arc::new(FakeTelegram::default());
        let bot = Bot::new(api.clone(), BOT, "fixture_gate_bot");
        let clock = Arc::new(SystemClock);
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

    fn owner(id: i64) -> Value {
        json!({"status":"creator", "user":{"id":id,"is_bot":false}, "is_anonymous":true})
    }

    fn bot_admin() -> Value {
        json!({"status":"administrator", "user":{"id":BOT,"is_bot":true}, "can_restrict_members":true})
    }

    #[tokio::test]
    async fn teaching_requires_a_private_review_group_without_changing_unban_rights() {
        let (d, api) = fixture().await;
        let public = json!({"id":REVIEW,"type":"supergroup","username":"example_group"});
        for chat in [
            public.clone(),
            json!({"id":REVIEW,"type":"supergroup","active_usernames":["example_group"]}),
            json!({"id":REVIEW,"type":"private"}),
        ] {
            api.push_result("getChat", Ok(chat));
            assert!(!d.is_review_owner(7, true).await);
        }
        assert!(api.calls().iter().all(|(method, _)| method == "getChat"));
        api.push_result("getChat", Ok(public));
        api.push_result("getChatAdministrators", Ok(json!([owner(7)])));
        assert!(d.is_unban_owner(7).await);
        api.push_result("getChat", Ok(json!({"id":REVIEW,"type":"group"})));
        api.push_result("getChatAdministrators", Ok(json!([owner(7)])));
        assert!(d.is_review_owner(7, true).await);
    }

    #[tokio::test]
    async fn ownership_transfer_is_immediate_and_denied_actors_never_query_the_target() {
        let (d, api) = fixture().await;
        for (creator, actor, allowed) in [(7, 7, true), (8, 7, false), (8, 8, true)] {
            let start = api.calls().len();
            api.push_result("getChat", Ok(json!({"id":REVIEW,"type":"group"})));
            api.push_result("getChatAdministrators", Ok(json!([bot_admin(), owner(creator)])));
            if allowed {
                api.push_result("getChat", Ok(json!({"id":TARGET,"type":"supergroup"})));
                api.push_result("getChatMember", Ok(bot_admin()));
            }
            assert_eq!(d.owner_can_unban(actor, TARGET).await, allowed);
            let calls = api.calls();
            let calls = &calls[start..];
            assert_eq!(calls.len(), if allowed { 4 } else { 2 });
            assert_eq!(calls[0].1["chat_id"], REVIEW);
            assert_eq!(calls[1].1["chat_id"], REVIEW);
            if allowed {
                assert_eq!(calls[2].1["chat_id"], TARGET);
                assert_eq!(calls[3].1, json!({"chat_id":TARGET,"user_id":BOT}));
            }
        }
    }

    #[tokio::test]
    async fn invalid_review_chat_or_ambiguous_owner_never_authorizes() {
        let (mut d, api) = fixture().await;
        for actor in [0, -1, BOT] {
            assert!(!d.is_unban_owner(actor).await);
        }
        for id in [None, Some(0), Some(9)] {
            Arc::make_mut(&mut d.settings).admin_chat_id = id;
            assert!(!d.is_unban_owner(7).await);
        }
        assert!(api.calls().is_empty());
        Arc::make_mut(&mut d.settings).admin_chat_id = Some(REVIEW);
        for chat in [
            Err(TgError::new(403, "unavailable")),
            Ok(json!({"id":REVIEW,"type":"channel"})),
            Ok(json!({"id":TARGET,"type":"group"})),
        ] {
            api.push_result("getChat", chat);
            assert!(!d.is_unban_owner(7).await);
        }
        assert!(api.calls().iter().all(|(method, _)| method == "getChat"));
        for roster in [
            Err(TgError::new(503, "unavailable")),
            Ok(json!([])),
            Ok(json!([{"status":"administrator","user":{"id":7,"is_bot":false}}])),
            Ok(json!([owner(7), owner(7)])),
            Ok(json!([owner(7), owner(8)])),
            Ok(json!([{"status":"creator","user":{"id":7,"is_bot":true}}])),
            Ok(json!([{"status":"creator","user":{"id":7}}])),
            Ok(json!([owner(7), {"status":"creator"}])),
            Ok(json!([owner(7), {"status":"unknown"}])),
        ] {
            api.push_result("getChat", Ok(json!({"id":REVIEW,"type":"supergroup"})));
            api.push_result("getChatAdministrators", roster);
            assert!(!d.is_unban_owner(7).await);
        }
    }

    #[tokio::test]
    async fn target_requires_a_permitted_group_and_current_bot_restriction_rights() {
        let (mut d, api) = fixture().await;
        for chat in [0, 7, REVIEW] {
            assert!(d.owner_unban_target(chat).await.is_none());
        }
        Arc::make_mut(&mut d.settings).allowed_chat_ids.insert(TARGET);
        assert!(d.owner_unban_target(-100333).await.is_none());
        assert!(api.calls().is_empty());
        for chat in [
            Err(TgError::new(403, "unavailable")),
            Ok(json!({"id":TARGET,"type":"channel"})),
            Ok(json!({"id":REVIEW,"type":"supergroup"})),
        ] {
            api.push_result("getChat", chat);
            assert!(d.owner_unban_target(TARGET).await.is_none());
        }
        assert!(api.calls().iter().all(|(method, _)| method == "getChat"));
        let group = json!({"id":TARGET,"type":"group","title":"Example Group"});
        api.push_result("getChat", Ok(group.clone()));
        api.push_result("getChatMember", Ok(bot_admin()));
        let target = d.owner_unban_target(TARGET).await.unwrap();
        assert_eq!(target.title.as_deref(), Some("Example Group"));
        for member in [
            Err(TgError::new(503, "unavailable")),
            Ok(json!({"status":"administrator","user":{"id":BOT,"is_bot":true}})),
            Ok(json!({"status":"administrator","user":{"id":BOT,"is_bot":true},"can_restrict_members":false})),
            Ok(json!({"status":"administrator","user":{"id":8,"is_bot":true},"can_restrict_members":true})),
            Ok(json!({"status":"administrator","user":{"id":BOT,"is_bot":false},"can_restrict_members":true})),
            Ok(json!({"status":"member","user":{"id":BOT,"is_bot":true},"can_restrict_members":true})),
        ] {
            api.push_result("getChat", Ok(group.clone()));
            api.push_result("getChatMember", member);
            assert!(d.owner_unban_target(TARGET).await.is_none());
        }
    }
}
