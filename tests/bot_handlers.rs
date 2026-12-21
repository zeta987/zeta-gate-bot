#![cfg(feature = "lab")]

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use zeta_gate::bot::{Dispatcher, texts};
use zeta_gate::clock::TestClock;
use zeta_gate::config::Settings;
use zeta_gate::db::Db;
use zeta_gate::gate::capd::{CapClient, CapConfig};
use zeta_gate::gate::policy::DAY;
use zeta_gate::gate::verifier::Verifier;
use zeta_gate::tg::{Bot, TelegramApi, TgError, testing::FakeTelegram, update::Update};

#[path = "bot_handlers/help.rs"]
mod help;
#[path = "bot_handlers/join_gate.rs"]
mod join_gate;
#[path = "bot_handlers/kick_picker.rs"]
mod kick_picker;
#[path = "bot_handlers/owner_unban.rs"]
mod owner_unban;
#[path = "bot_handlers/status_events.rs"]
mod status_events;
#[path = "bot_handlers/teaching.rs"]
mod teaching;

const CHAT: i64 = -100111;
const ADMIN: i64 = 7;
const VETERAN: i64 = 20;
const NEWBIE: i64 = 30;
const OLDTIMER: i64 = 40;
const ANON: i64 = 1087968824;
const NOW: i64 = 1_700_000_000;

#[derive(Default)]
struct TestTelegram {
    transport: FakeTelegram,
    file_requested: tokio::sync::Notify,
    release_file: tokio::sync::Notify,
    statuses: Mutex<HashMap<i64, &'static str>>,
    members: Mutex<HashMap<(i64, i64), Value>>,
    banned_until: Mutex<HashMap<i64, Option<i64>>>,
    chats: Mutex<HashMap<i64, Value>>,
}

impl TelegramApi for TestTelegram {
    fn download_file<'a>(&'a self, path: &'a str) -> Pin<Box<dyn Future<Output = Option<Vec<u8>>> + Send + 'a>> {
        self.transport.download_file(path)
    }

    fn call_raw<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
        Box::pin(async move {
            if method == "getFile" && body["file_id"] == "paused_fixture" {
                self.file_requested.notify_one();
                self.release_file.notified().await;
            }
            let user_id = body["user_id"].as_i64();
            let chat_id = body["chat_id"].as_i64();
            let result = self.transport.call_raw(method, body).await?;
            if let ("getChat", Some(id)) = (method, chat_id)
                && let Some(chat) = self.chats.lock().unwrap().get(&id)
            {
                return Ok(chat.clone());
            }
            if let ("getChatMember", Some(id)) = (method, user_id) {
                if let Some(chat) = chat_id
                    && let Some(member) = self.members.lock().unwrap().get(&(chat, id))
                {
                    return Ok(member.clone());
                }
                let status = self.statuses.lock().unwrap().get(&id).copied().unwrap_or("member");
                let mut response = member(id, status);
                if status == "kicked" {
                    response["is_member"] = json!(false);
                    if let Some(until) = self.banned_until.lock().unwrap().get(&id).copied().unwrap_or(Some(0)) {
                        response["until_date"] = json!(until);
                    }
                }
                return Ok(response);
            }
            Ok(result)
        })
    }
}

struct Harness {
    dispatcher: Dispatcher,
    db: Db,
    api: Arc<TestTelegram>,
    clock: Arc<TestClock>,
    id: i64,
}

impl Harness {
    async fn new() -> Self {
        Self::with_config(Db::open(":memory:").await.unwrap(), &[]).await
    }

    async fn with_config(db: Db, overrides: &[(&str, &str)]) -> Self {
        let settings = Arc::new(
            Settings::from_pairs(
                [
                    ("BOT_TOKEN", "42:TEST"),
                    ("CAP_ADMIN_KEY", "test-admin-key"),
                    ("PUBLIC_BASE_URL", "https://gate.example.test"),
                    ("ALLOWED_CHAT_IDS", &CHAT.to_string()),
                ]
                .into_iter()
                .chain(overrides.iter().copied()),
            )
            .unwrap(),
        );
        let api = Arc::new(TestTelegram::default());
        api.statuses.lock().unwrap().insert(ADMIN, "administrator");
        let bot = Bot::new(api.clone(), 42, "gate_bot");
        let clock = Arc::new(TestClock::new(UNIX_EPOCH + Duration::from_secs(NOW as u64)));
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
        let dispatcher = Dispatcher::new(verifier, bot, db.clone(), settings, clock.clone());
        for (id, days, handle) in [
            (VETERAN, 100, Some("veteran")),
            (NEWBIE, 2, Some("adguy")),
            (OLDTIMER, 400, Some("old")),
        ] {
            db.record_join(
                CHAT,
                id,
                NOW - days * DAY,
                "join",
                handle,
                user(id)["first_name"].as_str().unwrap(),
            )
            .await
            .unwrap();
        }
        Self {
            dispatcher,
            db,
            api,
            clock,
            id: 100,
        }
    }

    fn message(&mut self, sender: i64, text: &str) -> Value {
        self.id += 1;
        let mut offset = 0;
        let mut entities = Vec::new();
        for part in text.split(' ') {
            if (offset == 0 && part.starts_with('/')) || (part.starts_with('@') && part.len() > 1) {
                let kind = if offset == 0 { "bot_command" } else { "mention" };
                entities.push(json!({"type":kind,"offset":offset,"length":part.encode_utf16().count()}));
            }
            offset += part.encode_utf16().count() + 1;
        }
        json!({
            "message_id": self.id, "date": NOW, "chat": chat(), "from": user(sender),
            "text": text, "entities": entities
        })
    }

    async fn update(&mut self, kind: &str, event: Value) {
        self.id += 1;
        self.dispatcher
            .dispatch(Update::from_raw(json!({"update_id":self.id,(kind):event})))
            .await;
    }

    async fn send(&mut self, actor: i64, text: &str) {
        let command = self.message(actor, text);
        self.update("message", command).await;
    }

    async fn send_anonymously(&mut self, text: &str) {
        let mut command = self.message(ANON, text);
        command["sender_chat"] = chat();
        self.update("message", command).await;
    }

    async fn reply(&mut self, actor: i64, text: &str, target: Value) {
        let mut command = self.message(actor, text);
        command["reply_to_message"] = target;
        self.update("message", command).await;
    }

    async fn callback(&mut self, actor: i64, data: &str, message: Value) {
        self.update(
            "callback_query",
            json!({
                "id":self.id.to_string(), "from":user(actor), "chat_instance":"test",
                "data":data, "message":message
            }),
        )
        .await;
    }

    async fn membership(&mut self, id: i64, old: &str, new: &str) {
        self.update(
            "chat_member",
            json!({
                "chat": chat(), "from": user(id), "date": NOW,
                "old_chat_member": member(id, old), "new_chat_member": member(id, new)
            }),
        )
        .await;
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        self.api
            .transport
            .calls()
            .into_iter()
            .filter_map(|(name, body)| (name == method).then_some(body))
            .collect()
    }

    fn ids(&self, method: &str, name: &str) -> Vec<i64> {
        self.calls(method)
            .into_iter()
            .map(|body| body[name].as_i64().unwrap())
            .collect()
    }

    fn texts(&self) -> String {
        self.calls("sendMessage")
            .iter()
            .filter_map(|call| call["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn button(&self) -> Value {
        self.calls("sendMessage")
            .into_iter()
            .rev()
            .find_map(|body| {
                body["reply_markup"]["inline_keyboard"][0][0]
                    .as_object()
                    .map(|button| json!(button))
            })
            .unwrap()
    }

    fn mark_banned(&self, id: i64) {
        self.api.statuses.lock().unwrap().insert(id, "kicked");
    }

    fn unban_picker(&mut self) -> (String, Value) {
        let sent = self.calls("sendMessage").pop().unwrap();
        let data = sent["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .unwrap();
        assert_eq!(data.len(), 37);
        let bytes = URL_SAFE_NO_PAD.decode(data.strip_prefix("ub:2:").unwrap()).unwrap();
        let ([source, target, _stamp], []) = bytes.as_chunks::<8>() else {
            panic!("expected exactly three signed 64-bit fields");
        };
        assert_eq!(i64::from_be_bytes(*source), CHAT);
        assert_eq!(i64::from_be_bytes(*target), NEWBIE);
        let mut picker = self.message(42, sent["text"].as_str().unwrap());
        picker["message_id"] = json!(1);
        picker["reply_markup"] = sent["reply_markup"].clone();
        (data.to_owned(), picker)
    }
}

fn chat() -> Value {
    json!({"id":CHAT,"type":"supergroup","title":"Example Group"})
}

fn user(id: i64) -> Value {
    let (name, username) = match id {
        ADMIN => ("管理員", None),
        VETERAN => ("老群友", Some("veteran")),
        NEWBIE => ("廣告哥", Some("adguy")),
        OLDTIMER => ("元老", None),
        ANON => ("Group", Some("GroupAnonymousBot")),
        _ => ("群友", None),
    };
    json!({"id":id,"is_bot":matches!(id, ANON | 42),"first_name":name,"username":username})
}

fn member(id: i64, status: &str) -> Value {
    json!({
        "status":status,"user":user(id),"is_member":true,
        "can_restrict_members":status == "administrator"
    })
}

fn admin(id: i64, anonymous: bool, can_restrict: bool) -> Value {
    json!({"status":"administrator","user":user(id),"is_anonymous":anonymous,"can_restrict_members":can_restrict})
}

#[tokio::test]
async fn admin_kick_bans_and_purges() {
    let mut h = Harness::new().await;
    let post = h.message(NEWBIE, "sample");
    h.update("message", post.clone()).await;
    h.reply(ADMIN, "/kick", post.clone()).await;
    assert_eq!(h.ids("banChatMember", "user_id"), [NEWBIE]);
    assert_eq!(h.calls("deleteMessages")[0]["message_ids"], json!([post["message_id"]]));
}

#[tokio::test]
async fn member_kick_needs_confirmation_and_only_the_actor_can_confirm_once() {
    let mut h = Harness::new().await;
    let post = h.message(NEWBIE, "sample");
    h.update("message", post.clone()).await;
    h.reply(VETERAN, "/kick", post).await;
    assert!(h.calls("banChatMember").is_empty());
    let button = h.button();
    let data = button["callback_data"].as_str().unwrap();
    assert!(data.starts_with("k:c:"));
    assert_eq!(data.split(':').count(), 3);
    let mut prompt = h.message(42, "Confirm");
    prompt["reply_to_message"] = h.message(VETERAN, "/kick");
    h.callback(NEWBIE, data, prompt.clone()).await;
    assert!(h.calls("banChatMember").is_empty());
    let alert = &h.calls("answerCallbackQuery")[0];
    assert_eq!(alert["show_alert"], true);
    assert_eq!(alert["text"], texts::KICK_NOT_YOURS);
    h.callback(VETERAN, data, prompt.clone()).await;
    h.callback(VETERAN, data, prompt).await;
    assert_eq!(h.ids("banChatMember", "user_id"), [NEWBIE]);
}

#[tokio::test]
async fn kick_buttons_require_a_server_side_pending_id() {
    let mut h = Harness::new().await;
    let prompt = h.message(42, "Confirm");
    h.callback(VETERAN, "k:c:invalid:extra", prompt.clone()).await;
    h.callback(VETERAN, "k:c:unknown", prompt).await;
    assert!(h.calls("banChatMember").is_empty());
    assert_eq!(h.calls("answerCallbackQuery")[1]["text"], texts::KICK_STALE);
}

#[tokio::test]
async fn member_cannot_kick_an_old_or_unknown_member() {
    let mut h = Harness::new().await;
    let old = h.message(OLDTIMER, "hello");
    h.update("message", old.clone()).await;
    h.reply(VETERAN, "/kick", old).await;
    let unknown = h.message(55, "hello");
    h.update("message", unknown.clone()).await;
    h.reply(VETERAN, "/kick", unknown).await;
    assert!(h.calls("banChatMember").is_empty());
    assert!(h.texts().contains("無法擊落"));
    assert!(h.texts().contains(texts::KICK_TARGET_UNKNOWN_TENURE));
}

#[tokio::test]
async fn newbie_cannot_kick() {
    let mut h = Harness::new().await;
    h.db.record_join(CHAT, 31, NOW - DAY, "join", None, "Other")
        .await
        .unwrap();
    let target = h.message(NEWBIE, "sample");
    h.reply(31, "/kick", target).await;
    assert!(h.calls("banChatMember").is_empty());
    assert!(h.texts().contains("入群滿"));
}

#[tokio::test]
async fn anonymous_admin_can_kick_by_reply() {
    let mut h = Harness::new().await;
    h.api.transport.push_result(
        "getChatAdministrators",
        Ok(json!([
            admin(ADMIN, true, true),
            admin(12, true, true),
            admin(13, false, false)
        ])),
    );
    let mut command = h.message(ANON, "/kick");
    command["sender_chat"] = chat();
    command["reply_to_message"] = h.message(NEWBIE, "sample");
    h.update("message", command).await;
    assert_eq!(h.ids("banChatMember", "user_id"), [NEWBIE]);
}

#[tokio::test]
async fn anonymous_commands_require_restriction_rights_for_every_anonymous_admin() {
    let mut h = Harness::new().await;
    h.api.transport.push_result(
        "getChatAdministrators",
        Ok(json!([admin(ADMIN, true, true), admin(12, true, false),])),
    );
    h.mark_banned(OLDTIMER);
    h.send_anonymously(&format!("/kick {NEWBIE}")).await;
    h.send_anonymously(&format!("/unban {OLDTIMER}")).await;
    assert!(h.calls("banChatMember").is_empty());
    assert!(h.calls("unbanChatMember").is_empty());
    assert_eq!(
        h.texts().lines().collect::<Vec<_>>(),
        [
            "匿名管理員中有人沒有封鎖權限，請改用本人帳號操作。",
            "匿名管理員中有人沒有封鎖權限，請改用本人帳號操作。",
        ]
    );
    assert_eq!(h.calls("getChatAdministrators").len(), 1);
}

#[tokio::test]
async fn anonymous_creator_can_kick_and_unban_without_an_explicit_restriction_flag() {
    let mut h = Harness::new().await;
    h.api.transport.push_result(
        "getChatAdministrators",
        Ok(json!([
            {"status":"creator","user":user(ADMIN),"is_anonymous":true},
            admin(12, false, false),
        ])),
    );
    h.mark_banned(OLDTIMER);
    h.send_anonymously(&format!("/kick {NEWBIE}")).await;
    h.send_anonymously(&format!("/unban {OLDTIMER}")).await;
    assert_eq!(h.ids("banChatMember", "user_id"), [NEWBIE]);
    assert_eq!(h.ids("unbanChatMember", "user_id"), [OLDTIMER]);
    assert_eq!(h.calls("getChatAdministrators").len(), 1);
}

#[tokio::test(start_paused = true)]
async fn anonymous_authorization_expires_and_denies_when_refresh_fails() {
    let mut h = Harness::new().await;
    h.api
        .transport
        .push_result("getChatAdministrators", Ok(json!([admin(ADMIN, true, true)])));
    h.api
        .transport
        .push_result("getChatAdministrators", Err(TgError::new(503, "fixture unavailable")));
    h.send_anonymously(&format!("/kick {NEWBIE}")).await;
    assert_eq!(h.ids("banChatMember", "user_id"), [NEWBIE]);
    tokio::time::advance(Duration::from_secs(60)).await;
    h.mark_banned(OLDTIMER);
    h.send_anonymously(&format!("/unban {OLDTIMER}")).await;
    assert!(h.calls("unbanChatMember").is_empty());
    assert_eq!(h.calls("getChatAdministrators").len(), 2);
}

#[tokio::test]
async fn anonymous_commands_require_a_well_formed_roster_with_an_anonymous_admin() {
    for roster in [
        json!([admin(ADMIN, false, true)]),
        json!([admin(ADMIN, true, true), {"status":"administrator","user":user(12),"can_restrict_members":false}]),
    ] {
        let mut h = Harness::new().await;
        h.api.transport.push_result("getChatAdministrators", Ok(roster));
        h.send_anonymously(&format!("/kick {NEWBIE}")).await;
        assert!(h.calls("banChatMember").is_empty());
        assert!(h.texts().contains("請改用本人帳號操作"));
    }
}

#[tokio::test]
async fn anonymous_admin_post_is_protected() {
    let mut h = Harness::new().await;
    let mut post = h.message(ANON, "notice");
    post["sender_chat"] = chat();
    h.update("message", post.clone()).await;
    h.reply(ADMIN, "/kick", post).await;
    assert!(h.calls("banChatMember").is_empty());
    assert!(h.calls("banChatSenderChat").is_empty());
    assert!(h.texts().contains(texts::KICK_TARGET_ADMIN));
}

#[tokio::test]
async fn ban_command_is_gone() {
    let mut h = Harness::new().await;
    h.send(ADMIN, "/ban @adguy").await;
    assert!(h.calls("banChatMember").is_empty());
    assert!(h.calls("sendMessage").is_empty());
}

#[tokio::test]
async fn admin_kick_by_user_and_channel_id() {
    let mut h = Harness::new().await;
    h.send(ADMIN, "/kick 30").await;
    h.send(ADMIN, "/kick -100555").await;
    assert_eq!(h.ids("banChatMember", "user_id"), [NEWBIE]);
    assert_eq!(h.ids("banChatSenderChat", "sender_chat_id"), [-100555]);
}

#[tokio::test]
async fn unban_only_banned_users() {
    let mut h = Harness::new().await;
    h.send(ADMIN, "/unban 30").await;
    assert!(h.calls("unbanChatMember").is_empty());
    h.mark_banned(NEWBIE);
    h.send(ADMIN, "/unban @adguy").await;
    assert_eq!(h.ids("unbanChatMember", "user_id"), [NEWBIE]);
    assert_eq!(h.calls("unbanChatMember")[0]["only_if_banned"], true);
}

#[tokio::test]
async fn stale_username_mapping_is_refused() {
    let mut h = Harness::new().await;
    h.send(ADMIN, "/kick @old").await;
    assert!(h.calls("banChatMember").is_empty());
    assert!(h.texts().contains("找不到"));
}

#[tokio::test]
async fn pending_member_messages_are_deleted() {
    let mut h = Harness::new().await;
    h.membership(NEWBIE, "left", "member").await;
    let post = h.message(NEWBIE, "sample while pending");
    h.update("message", post.clone()).await;
    assert_eq!(
        h.ids("deleteMessage", "message_id"),
        [post["message_id"].as_i64().unwrap()]
    );
}

#[tokio::test]
async fn help_and_throttle() {
    let mut h = Harness::new().await;
    for _ in 0..8 {
        h.send(VETERAN, "/help").await;
    }
    assert_eq!(
        h.calls("sendRichMessage")
            .iter()
            .filter(|body| body["rich_message"]["markdown"] == texts::HELP_GROUP)
            .count(),
        5
    );
    assert!(h.calls("editMessageText").is_empty());
}

#[tokio::test]
async fn admin_kick_by_username_mention() {
    let mut h = Harness::new().await;
    h.send(ADMIN, "/kick 😀 @adguy").await;
    assert_eq!(h.ids("banChatMember", "user_id"), [NEWBIE]);
}

#[tokio::test]
async fn admin_can_kick_a_selected_member_without_username() {
    let mut h = Harness::new().await;
    let mut command = h.message(ADMIN, "/kick 群友");
    command["entities"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"text_mention","offset":6,"length":2,"user":user(33)}));
    h.update("message", command).await;
    assert_eq!(h.ids("banChatMember", "user_id"), [33]);
}

#[tokio::test]
async fn member_kick_by_mention_asks_for_confirmation() {
    let mut h = Harness::new().await;
    h.send(VETERAN, "/kick @adguy").await;
    assert!(h.button()["callback_data"].as_str().unwrap().starts_with("k:c:"));
    assert!(h.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn unban_list_and_button() {
    let mut h = Harness::new().await;
    h.send(ADMIN, "/kick @adguy").await;
    h.mark_banned(NEWBIE);
    h.send(ADMIN, "/unban").await;
    let button = h.button();
    assert!(button["text"].as_str().unwrap().contains("廣告哥"));
    let (data, picker) = h.unban_picker();
    h.callback(VETERAN, &data, picker.clone()).await;
    assert!(h.calls("unbanChatMember").is_empty());
    h.callback(ADMIN, &data, picker).await;
    assert_eq!(h.ids("unbanChatMember", "user_id"), [NEWBIE]);
    assert!(h.db.ban_record(CHAT, NEWBIE).await.unwrap().is_none());
}

#[tokio::test]
async fn unban_by_name() {
    let mut h = Harness::new().await;
    h.send(ADMIN, "/kick @adguy").await;
    h.mark_banned(NEWBIE);
    h.send(ADMIN, "/unban 廣告").await;
    assert_eq!(h.ids("unbanChatMember", "user_id"), [NEWBIE]);
}

#[tokio::test]
async fn quick_rejoin_after_pass_is_verified_again() {
    let mut h = Harness::new().await;
    h.membership(77, "left", "member").await;
    let first = h.db.active_session(CHAT, 77).await.unwrap().unwrap();
    let prompt = h.message(42, "Verify");
    h.callback(ADMIN, &format!("g:p:{}", first.sid), prompt).await;
    assert_eq!(h.db.get_session(&first.sid).await.unwrap().unwrap().status, "passed");
    h.membership(77, "member", "left").await;
    h.membership(77, "left", "member").await;
    let second = h.db.active_session(CHAT, 77).await.unwrap().unwrap();
    assert_ne!(second.sid, first.sid);
}

#[tokio::test]
async fn edited_posts_are_screened_without_reexecuting_commands() {
    let mut h = Harness::new().await;
    h.membership(NEWBIE, "left", "member").await;
    let edited = h.message(NEWBIE, "changed while pending");
    let modified_command = h.message(ADMIN, "/kick 30");
    h.update("edited_message", edited.clone()).await;
    h.update("edited_message", modified_command).await;
    assert_eq!(
        h.ids("deleteMessage", "message_id"),
        [edited["message_id"].as_i64().unwrap()]
    );
    assert!(h.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn malformed_membership_status_cannot_start_verification_or_a_kick_prompt() {
    let mut h = Harness::new().await;
    h.membership(NEWBIE, "", "member").await;
    assert!(h.calls("restrictChatMember").is_empty());

    h.api.statuses.lock().unwrap().insert(VETERAN, "");
    h.send(VETERAN, "/kick @adguy").await;
    assert_eq!(h.calls("sendMessage")[0]["text"], texts::KICK_NOT_MEMBER);
    assert!(h.calls("sendMessage")[0]["reply_markup"].is_null());
}

#[tokio::test]
async fn service_messages_are_deleted_and_disallowed_groups_are_left() {
    let mut h = Harness::new().await;
    let mut notice = h.message(42, "");
    notice["new_chat_members"] = json!([user(NEWBIE)]);
    h.update("message", notice.clone()).await;
    assert_eq!(
        h.ids("deleteMessage", "message_id"),
        [notice["message_id"].as_i64().unwrap()]
    );

    let joined = json!({
        "chat":{"id":-100765,"type":"group","title":"Other"},
        "from":user(ADMIN),"date":NOW,
        "old_chat_member":member(42,"left"),"new_chat_member":member(42,"member")
    });
    h.update("my_chat_member", joined).await;
    assert_eq!(h.ids("leaveChat", "chat_id"), [-100765]);
    assert_eq!(h.calls("sendMessage").last().unwrap()["text"], texts::NOT_ALLOWED_CHAT);
}

#[tokio::test]
async fn join_request_and_private_start_deliver_the_verification_button() {
    let mut h = Harness::new().await;
    h.update(
        "chat_join_request",
        json!({
            "chat":chat(),"from":user(NEWBIE),"user_chat_id":3030,"date":NOW
        }),
    )
    .await;
    let session = h.db.active_session(CHAT, NEWBIE).await.unwrap().unwrap();
    assert_eq!(session.kind, "classic");
    assert_eq!(h.calls("sendMessage")[0]["chat_id"], 3030);
    assert_eq!(
        h.button()["web_app"]["url"],
        format!("https://gate.example.test/v?sid={}", session.sid)
    );
    let mut start = h.message(NEWBIE, &format!("/start v_{}", session.sid));
    start["chat"] = json!({"id":NEWBIE,"type":"private"});
    h.update("message", start).await;
    assert_eq!(h.calls("sendMessage")[1]["chat_id"], NEWBIE);
    assert_eq!(h.calls("sendMessage")[1]["parse_mode"], "HTML");
    assert!(h.calls("sendRichMessage").is_empty());
    assert_eq!(
        h.button()["web_app"]["url"],
        format!("https://gate.example.test/v?sid={}", session.sid)
    );
}

#[tokio::test]
async fn channel_posts_can_be_purged_and_forum_replies_stay_in_the_topic() {
    let mut h = Harness::new().await;
    let mut post = h.message(42, "posted as channel");
    post["sender_chat"] = json!({"id":-100555,"type":"channel"});
    h.update("message", post.clone()).await;
    let mut command = h.message(ADMIN, "/kick -100555");
    command["is_topic_message"] = json!(true);
    command["message_thread_id"] = json!(90);
    h.update("message", command.clone()).await;
    assert_eq!(h.calls("deleteMessages")[0]["message_ids"], json!([post["message_id"]]));
    let message = &h.calls("sendMessage")[0];
    assert_eq!(message["reply_parameters"]["message_id"], command["message_id"]);
    assert_eq!(message["message_thread_id"], 90);
}
