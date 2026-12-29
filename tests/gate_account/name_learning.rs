use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, UNIX_EPOCH};

use super::*;
use rusqlite::Connection;
use zeta_gate::bot::Dispatcher;
use zeta_gate::clock::{Clock, TestClock};
use zeta_gate::config::Settings;
use zeta_gate::db::Session;
use zeta_gate::gate::capd::{CapClient, CapConfig};
use zeta_gate::gate::verifier::Verifier;
use zeta_gate::tg::{TelegramApi, update::Update};

const BOT: i64 = 91;
const MODERATOR: i64 = 7;
const ADMIN_CHAT: i64 = -100_999;
const OFFER: &str = "77X 黑充渠道 89";
const SHARED: &str = "EXAMPLE CEDAR RIVER";

#[derive(Default)]
struct Telegram {
    wire: FakeTelegram,
    names: Mutex<HashMap<i64, String>>,
    avatars: Mutex<HashMap<i64, &'static str>>,
}

impl TelegramApi for Telegram {
    fn call_raw<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
        Box::pin(async move {
            let result = self.wire.call_raw(method, body.clone()).await?;
            let names = self.names.lock().unwrap();
            match method {
                "getChatMember" => {
                    let id = body["user_id"].as_i64().unwrap();
                    if matches!(id, MODERATOR | BOT) {
                        return Ok(json!({
                            "status":"administrator","can_restrict_members":true,
                            "user":{"id":id,"is_bot":id == BOT}
                        }));
                    }
                    Ok(json!({
                        "status":"restricted","is_member":true,"can_send_messages":false,"until_date":0,
                        "user":{"id":id,"first_name":names[&id],"is_bot":false}
                    }))
                }
                "getChat" => {
                    let id = body["chat_id"].as_i64().unwrap();
                    if id < 0 {
                        return Ok(json!({"id":id,"type":"supergroup","title":"Example Group"}));
                    }
                    Ok(json!({"id":id,"type":"private","first_name":names[&id]}))
                }
                "getUserProfilePhotos" => {
                    let id = body["user_id"].as_i64().unwrap();
                    let Some(&avatar) = self.avatars.lock().unwrap().get(&id) else {
                        return Ok(result);
                    };
                    Ok(json!({"total_count":1,"photos":[[{
                        "file_id":format!("file-{id}"),"file_unique_id":avatar,"width":160,"height":160
                    }]]}))
                }
                _ => Ok(result),
            }
        })
    }
}

struct Fixture {
    db: Db,
    api: Arc<Telegram>,
    clock: Arc<TestClock>,
    bot: Dispatcher,
}

impl Fixture {
    async fn new(mode: &str, learner: &str, rules: &str) -> Self {
        Self::with_db(Db::open(":memory:").await.unwrap(), mode, learner, rules)
    }

    fn with_db(db: Db, mode: &str, learner: &str, rules: &str) -> Self {
        let settings = Arc::new(
            Settings::from_pairs([
                ("BOT_TOKEN", "91:TEST"),
                ("CAP_ADMIN_KEY", "test-admin-key"),
                ("PUBLIC_BASE_URL", "https://gate.example.test"),
                ("ALLOWED_CHAT_IDS", "-100123"),
                ("ADMIN_CHAT_ID", "-100999"),
                ("MODERATION_MODE", mode),
                ("LEARNER_MODE", learner),
                ("JOIN_RULES", rules),
                // The worker's rate limit uses Tokio time, independent of the fixture clock.
                ("LEARNER_PROFILE_LOOKUPS_PER_HOUR", "36000"),
            ])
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
        let api = Arc::new(Telegram::default());
        let bot = Bot::new(api.clone(), BOT, "gate_bot");
        let clock = Arc::new(TestClock::new(UNIX_EPOCH + Duration::from_secs(NOW as u64)));
        let verifier = Arc::new(Verifier::new(
            bot.clone(),
            db.clone(),
            Arc::new(cap),
            settings.clone(),
            clock.clone(),
        ));
        Self {
            bot: Dispatcher::new(verifier, bot, db.clone(), settings, clock.clone()),
            db,
            api,
            clock,
        }
    }

    async fn with_profiles(dir: &tempfile::TempDir) -> (Self, Connection, tokio::task::JoinHandle<()>) {
        let path = dir.path().join("gate.db");
        let mut f = Self::with_db(Db::open(&path).await.unwrap(), "enforce", "on", "auto");
        let (bot, worker) = f.bot.launch_profile_worker_for_lab();
        f.bot = bot;
        (f, Connection::open(path).unwrap(), worker.unwrap())
    }

    async fn remove_after_lookup(&self, conn: &Connection, id: i64, name: &str) {
        let gate = self.join(id, name).await;
        assert_eq!(gate.status, "pending");
        // The Telegram response can precede the worker's commit. Wait for the original join's frozen photo.
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut query = conn
                .prepare(
                    "SELECT EXISTS (SELECT 1 FROM learner_member_features
                     WHERE chat_id=?1 AND user_id=?2 AND joined_at=?3 AND direct_gate_at=?3
                       AND join_profile_fetched_at IS NOT NULL AND join_avatar_hmac IS NOT NULL)",
                )
                .unwrap();
            while !query
                .query_row([CHAT_ID, id, gate.created_at], |row| row.get::<_, bool>(0))
                .unwrap()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("missing join profile");
        self.press(CHAT_ID, &format!("g:k:{}", gate.sid)).await;
        assert!(self.db.ban_record(CHAT_ID, id).await.unwrap().is_some());
    }

    async fn join(&self, id: i64, name: &str) -> Session {
        self.api.names.lock().unwrap().insert(id, name.to_owned());
        let user = json!({"id":id,"is_bot":false,"first_name":name});
        let now = self.clock.unix_seconds();
        self.bot
            .dispatch(Update::from_raw(json!({
                "update_id":now,"chat_member":{
                    "chat":{"id":CHAT_ID,"type":"supergroup","title":"Example Group"},
                    "date":now,"from":user,
                    "old_chat_member":{"status":"left","user":user},
                    "new_chat_member":{"status":"member","user":user}
                }
            })))
            .await;
        self.clock.advance(Duration::from_secs(1));
        let session = self.db.active_session(CHAT_ID, id).await.unwrap().unwrap();
        assert_eq!(session.kind, "direct");
        assert!(!self.bans().contains(&id));
        session
    }

    fn bans(&self) -> Vec<i64> {
        self.api
            .wire
            .calls()
            .into_iter()
            .filter(|(method, _)| method == "banChatMember")
            .map(|(_, body)| body["user_id"].as_i64().unwrap())
            .collect()
    }

    fn card(&self, chat: i64) -> Value {
        self.api
            .wire
            .calls()
            .into_iter()
            .rev()
            .find(|(method, body)| method == "sendMessage" && body["chat_id"] == chat)
            .unwrap()
            .1
    }

    fn button(&self, chat: i64, data: &str) -> String {
        let card = self.card(chat);
        if chat == ADMIN_CHAT {
            assert!(card["text"].as_str().unwrap().contains("入群名稱待審核"), "{card}");
        }
        card["reply_markup"]["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| row.as_array().unwrap())
            .filter_map(|button| button["callback_data"].as_str())
            .find(|value| *value == data)
            .unwrap()
            .to_owned()
    }

    async fn press(&self, chat: i64, data: &str) {
        let now = self.clock.unix_seconds();
        self.bot
            .dispatch(Update::from_raw(json!({
                "update_id":now,"callback_query":{
                    "id":now.to_string(),"from":{"id":MODERATOR,"first_name":"alice","is_bot":false},
                    "data":self.button(chat, data),
                    "message":{"message_id":1,"date":now,"chat":{"id":chat,"type":"supergroup"}}
                }
            })))
            .await;
        self.clock.advance(Duration::from_secs(1));
    }

    async fn review(&self, id: i64, name: &str) -> Session {
        let session = self.join(id, name).await;
        assert_eq!(session.status, "review");
        assert_eq!(session.reason.as_deref(), Some("profile_review"));
        assert_eq!(session.prompt_message_id, None);
        for action in ["p", "k"] {
            self.button(ADMIN_CHAT, &format!("g:{action}:bio:{}", session.sid));
        }
        session
    }
}

#[tokio::test]
async fn commercial_name_alone_requires_a_human_and_release_closes_the_card() {
    let f = Fixture::new("enforce", "on", "auto").await;
    let review = f.review(USER_ID, OFFER).await;
    f.press(ADMIN_CHAT, &format!("g:p:bio:{}", review.sid)).await;
    assert_eq!(f.db.get_session(&review.sid).await.unwrap().unwrap().status, "passed");
    f.press(ADMIN_CHAT, &format!("g:k:bio:{}", review.sid)).await;
    assert!(f.bans().is_empty());
}

#[tokio::test]
async fn two_distinct_gate_removals_trigger_review_without_a_photo_or_bio() {
    let f = Fixture::new("confirmed", "on", "auto").await;
    for id in [51, 52] {
        let gate = f.join(id, SHARED).await;
        assert_eq!(gate.status, "pending");
        f.press(CHAT_ID, &format!("g:k:{}", gate.sid)).await;
        assert!(f.db.ban_record(CHAT_ID, id).await.unwrap().is_some());
    }
    assert_eq!(f.join(53, "Example Maple River").await.status, "pending");
    assert_eq!(f.join(55, "EXAMPLE").await.status, "pending");
    let review = f.review(54, SHARED).await;
    assert_eq!(f.bans(), [51, 52]);
    f.press(ADMIN_CHAT, &format!("g:k:bio:{}", review.sid)).await;
    assert_eq!(f.bans(), [51, 52, 54]);
    assert!(f.db.ban_record(CHAT_ID, 54).await.unwrap().is_some());
}

#[tokio::test]
async fn one_gate_removal_requires_a_matching_avatar_to_review_the_same_name() {
    let dir = tempfile::tempdir().unwrap();
    let (f, conn, worker) = Fixture::with_profiles(&dir).await;
    *f.api.avatars.lock().unwrap() = HashMap::from([(51, "cedar"), (52, "maple"), (53, "cedar")]);
    f.remove_after_lookup(&conn, 51, SHARED).await;

    assert_eq!(f.join(52, SHARED).await.status, "pending");
    assert!(
        f.api
            .wire
            .calls()
            .iter()
            .any(|(method, body)| method == "getUserProfilePhotos" && body["user_id"] == 52)
    );
    f.review(53, SHARED).await;
    assert!(f.card(ADMIN_CHAT)["text"].as_str().unwrap().contains("大頭貼"));
    assert_eq!(f.bans(), [51]);
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn five_gate_removals_across_days_review_a_new_name_and_photo_with_the_same_profile_traits() {
    let dir = tempfile::tempdir().unwrap();
    let (f, conn, worker) = Fixture::with_profiles(&dir).await;
    // Twenty trusted controls with complete, nonmatching join observations.
    conn.execute(
        "WITH RECURSIVE ids(id) AS (VALUES(101) UNION ALL SELECT id+1 FROM ids WHERE id<120)
         INSERT INTO learner_member_features(
             chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,join_profile_fetched_at,
             join_name_kind,join_has_username,join_photo_bucket,join_bio_flags,expires_at,updated_at)
         SELECT ?1,id,1,?2,?2,0,?2+5,'other',0,'1',0,?3,?2+5 FROM ids",
        [CHAT_ID, NOW - 86_400, NOW + 7 * 86_400],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO member_meta(chat_id,user_id,approved)
         SELECT chat_id,user_id,1 FROM learner_member_features WHERE chat_id=?1 AND user_id BETWEEN 101 AND 120",
        [CHAT_ID],
    )
    .unwrap();
    for (id, name, avatar) in [
        (51, "Example Cedar", "cedar"),
        (52, "Example Maple", "maple"),
        (53, "Example Pine", "pine"),
        (54, "Example Ash", "ash"),
        (55, "Example Birch", "birch"),
    ] {
        if id == 55 {
            f.clock.advance(Duration::from_secs(86_400));
        }
        f.api.avatars.lock().unwrap().insert(id, avatar);
        f.remove_after_lookup(&conn, id, name).await;
    }
    f.api.avatars.lock().unwrap().insert(56, "oak");
    let review = f.review(56, "Silver Oak").await;
    let card = f.card(ADMIN_CHAT);
    let text = card["text"].as_str().unwrap();
    assert!(text.contains("5 個帳號") && text.contains("多個英文單字"), "{text}");
    assert_eq!(f.bans(), [51, 52, 53, 54, 55]);
    f.db.remove_ban(CHAT_ID, 51).await.unwrap();
    f.press(ADMIN_CHAT, &format!("g:k:bio:{}", review.sid)).await;
    assert_eq!(f.bans(), [51, 52, 53, 54, 55]);
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn withdrawing_a_peer_ban_invalidates_an_open_name_review() {
    let f = Fixture::new("enforce", "on", "auto").await;
    for id in [51, 52] {
        let gate = f.join(id, SHARED).await;
        f.press(CHAT_ID, &format!("g:k:{}", gate.sid)).await;
    }
    let review = f.review(53, SHARED).await;
    f.db.remove_ban(CHAT_ID, 51).await.unwrap();
    f.press(ADMIN_CHAT, &format!("g:k:bio:{}", review.sid)).await;
    assert_eq!(f.bans(), [51, 52]);
    assert_eq!(f.join(54, SHARED).await.status, "pending");
}

#[tokio::test]
async fn unsuccessful_and_old_gate_removals_do_not_reach_the_threshold() {
    let f = Fixture::new("enforce", "on", "auto").await;
    for id in [51, 52, 53] {
        let gate = f.join(id, SHARED).await;
        assert_eq!(gate.status, "pending");
        if id == 52 {
            f.api.wire.push_result("banChatMember", Ok(json!(false)));
        }
        f.press(CHAT_ID, &format!("g:k:{}", gate.sid)).await;
        assert_eq!(f.db.ban_record(CHAT_ID, id).await.unwrap().is_some(), id != 52);
    }
    f.clock.advance(Duration::from_secs(31 * 86_400));
    assert_eq!(f.join(54, SHARED).await.status, "pending");
}

#[tokio::test]
async fn renamed_or_expired_name_review_cannot_ban() {
    for expired in [false, true] {
        let f = Fixture::new("enforce", "on", "auto").await;
        let review = f.review(USER_ID, OFFER).await;
        if expired {
            f.clock.set(UNIX_EPOCH + Duration::from_secs(review.expires_at as u64));
        } else {
            // Even another name that matches the same signal needs a fresh decision.
            f.api.names.lock().unwrap().insert(USER_ID, "88Y 黑充渠道 77".into());
        }
        f.press(ADMIN_CHAT, &format!("g:k:bio:{}", review.sid)).await;
        assert!(f.bans().is_empty());
        assert!(f.db.ban_record(CHAT_ID, USER_ID).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn name_review_stays_disabled_outside_active_learning_and_enforcement() {
    for (mode, learner, rules) in [
        ("off", "on", "auto"),
        ("shadow", "on", "auto"),
        ("enforce", "off", "auto"),
        ("enforce", "on", "shadow"),
        ("enforce", "on", "off"),
    ] {
        let f = Fixture::new(mode, learner, rules).await;
        let gate = f.join(USER_ID, OFFER).await;
        assert_eq!(gate.status, "pending", "{mode}/{learner}/{rules}");
        assert!(gate.prompt_message_id.is_some());
    }
}
