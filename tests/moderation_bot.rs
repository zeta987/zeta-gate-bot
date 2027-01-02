#![cfg(feature = "lab")]

use std::collections::{HashMap, HashSet};
use std::future::{Future, ready};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use zeta_gate::bot::{Dispatcher, texts};
use zeta_gate::clock::TestClock;
use zeta_gate::config::Settings;
use zeta_gate::db::registry::RegistrySignal;
use zeta_gate::db::{ConfirmedDestinations, Db, NewSession};
use zeta_gate::gate::capd::{CapClient, CapConfig};
use zeta_gate::gate::verifier::Verifier;
use zeta_gate::judge::{Judge, JudgeInput, JudgeOutcome};
use zeta_gate::model::Authored;
use zeta_gate::moderation::{Action, Moderation, RevisionSnapshot};
use zeta_gate::spam;
use zeta_gate::tg::testing::FakeTelegram;
use zeta_gate::tg::types::Message;
use zeta_gate::tg::update::Update;
use zeta_gate::tg::{Bot, DatedTelegramResponse, TelegramApi, TgError};

#[path = "moderation_bot/bio_gate.rs"]
mod bio_gate;
#[path = "moderation_bot/body_edits.rs"]
mod body_edits;
#[path = "moderation_bot/carrier_differential.rs"]
mod carrier_differential;
#[path = "moderation_bot/central_kick.rs"]
mod central_kick;
#[path = "moderation_bot/decision_posts.rs"]
mod decision_posts;
#[path = "moderation_bot/feedback.rs"]
mod feedback;
#[path = "moderation_bot/feedback_admin.rs"]
mod feedback_admin;
#[path = "moderation_bot/join_emoji.rs"]
mod join_emoji;
#[path = "moderation_bot/join_rule_actions.rs"]
mod join_rule_actions;
#[path = "moderation_bot/join_rule_buttons.rs"]
mod join_rule_buttons;
#[path = "moderation_bot/join_rule_native_review.rs"]
mod join_rule_native_review;
#[path = "moderation_bot/join_rule_pending.rs"]
mod join_rule_pending;
#[path = "moderation_bot/join_rule_recovery.rs"]
mod join_rule_recovery;
#[path = "moderation_bot/join_rule_safety.rs"]
mod join_rule_safety;
#[path = "moderation_bot/join_rule_spike_raid.rs"]
mod join_rule_spike_raid;
#[path = "moderation_bot/join_rules.rs"]
mod join_rules;
#[path = "moderation_bot/kick_teaching.rs"]
mod kick_teaching;
#[path = "moderation_bot/learned_names.rs"]
mod learned_names;
#[path = "moderation_bot/learner.rs"]
mod learner;
#[path = "moderation_bot/learner_reviews.rs"]
mod learner_reviews;
#[path = "moderation_bot/owner_cards.rs"]
mod owner_cards;
#[path = "moderation_bot/post_leave.rs"]
mod post_leave;
#[path = "moderation_bot/profile_pointer.rs"]
mod profile_pointer;
#[path = "moderation_bot/profile_sweep.rs"]
mod profile_sweep;
#[path = "moderation_bot/shared_confirmations.rs"]
mod shared_confirmations;
#[path = "moderation_bot/sweep.rs"]
mod sweep;
#[path = "moderation_bot/teaching.rs"]
mod teaching;

const CHAT: i64 = -100_123;
const CARD_CHAT: i64 = -100_999;
const ADMIN: i64 = 7;
const CENTER_ADMIN: i64 = 8;
const BOT: i64 = 42;
const SENDER: i64 = 50;
const CHANNEL: i64 = -100_321;
const NOW: i64 = 1_700_000_000;
const FIXTURE_SENT_ID_BASE: i64 = 100_000;
const PITCH: &str = "出售官key @example_seller_bot";
const OFFER: &str =
    "出售 AI 大額官key，可跑付，有量來談，私聊我\n➡️ @fixture_deals_bot ⬅️ t.me/fixture_deals_bot <test>";

type PausedCall = (tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>);

#[derive(Default)]
struct FixtureTelegram {
    wire: FakeTelegram,
    banned: Mutex<HashSet<i64>>,
    left: Mutex<HashSet<i64>>,
    admins: Mutex<HashSet<i64>>,
    chat_admins: Mutex<HashSet<(i64, i64)>>,
    chat_overrides: Mutex<HashMap<i64, Value>>,
    member_overrides: Mutex<HashMap<(i64, i64), Result<Value, TgError>>>,
    review_owner: Mutex<Option<i64>>,
    restrict_revoked: Mutex<HashSet<i64>>,
    restrictions: Mutex<HashMap<i64, Value>>,
    sends: AtomicI64,
    review_sends: AtomicI64,
    card_lock_probe: Mutex<Option<Arc<Verifier>>>,
    pause_ban: Mutex<Option<PausedCall>>,
    pause_bulk_delete: Mutex<Option<PausedCall>>,
    pause_member_check: Mutex<Option<PausedCall>>,
    pause_profile_photos: Mutex<Option<PausedCall>>,
    member_lookup_delays: Mutex<HashMap<i64, Duration>>,
    pause_send: Mutex<Option<PausedCall>>,
    dated_member_lookups: Mutex<HashMap<i64, SystemTime>>,
    banned_until: Mutex<HashMap<i64, Option<i64>>>,
    apply_ban_before_error: Mutex<Option<i64>>,
}

impl TelegramApi for FixtureTelegram {
    fn upload_sweep_html(
        &self,
        chat: i64,
        html: String,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + '_>> {
        // Only this integration fixture keeps the synthetic document for assertions.
        self.wire.call_raw("sendDocument", json!({"chat_id":chat,"html":html}))
    }

    fn download_file<'a>(&'a self, path: &'a str) -> Pin<Box<dyn Future<Output = Option<Vec<u8>>> + Send + 'a>> {
        self.wire.download_file(path)
    }

    fn call_once_dated<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<DatedTelegramResponse, TgError>> + Send + 'a>> {
        Box::pin(async move {
            let user_id = body["user_id"].as_i64().filter(|_| method == "getChatMember");
            let value = self.call_once(method, body).await?;
            let server_date = user_id.and_then(|id| self.dated_member_lookups.lock().unwrap().remove(&id));
            Ok(DatedTelegramResponse { value, server_date })
        })
    }

    fn call_raw<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
        Box::pin(async move {
            if method == "getChatMember" {
                let delay = body["user_id"]
                    .as_i64()
                    .and_then(|user| self.member_lookup_delays.lock().unwrap().get(&user).copied());
                if let Some(delay) = delay {
                    tokio::time::sleep(delay).await;
                }
            }
            let learner_card = method == "sendMessage"
                && body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                    .as_str()
                    .is_some_and(|data| data.starts_with("lv:"));
            if learner_card {
                let probe = self.card_lock_probe.lock().unwrap().take();
                if let Some(verifier) = probe {
                    let _sender = tokio::time::timeout(Duration::from_secs(2), verifier.user_lock(CHAT, SENDER))
                        .await
                        .expect("learner send held the sender lock");
                }
            }
            let pause = match method {
                "banChatMember" => self.pause_ban.lock().unwrap().take(),
                "deleteMessages" => self.pause_bulk_delete.lock().unwrap().take(),
                "getChatMember" => self.pause_member_check.lock().unwrap().take(),
                "getUserProfilePhotos" => self.pause_profile_photos.lock().unwrap().take(),
                "sendMessage" | "sendRichMessage" => self.pause_send.lock().unwrap().take(),
                _ => None,
            };
            if let Some((entered, release)) = pause {
                entered.send(()).unwrap();
                release.await.unwrap();
            }
            let response = self.wire.call_raw(method, body.clone()).await;
            if method == "banChatMember" && response.is_err() {
                let mut apply = self.apply_ban_before_error.lock().unwrap();
                if apply.is_some() && *apply == body["user_id"].as_i64() {
                    let id = apply.take().unwrap();
                    self.banned.lock().unwrap().insert(id);
                    self.banned_until.lock().unwrap().insert(id, Some(0));
                }
            }
            let mut result = response?;
            if let Some(chat) = body["chat_id"].as_i64() {
                if method == "getChat"
                    && let Some(value) = self.chat_overrides.lock().unwrap().get(&chat)
                {
                    return Ok(value.clone());
                }
                if method == "getChatMember"
                    && let Some(user) = body["user_id"].as_i64()
                    && let Some(value) = self.member_overrides.lock().unwrap().get(&(chat, user))
                {
                    return value.clone();
                }
            }
            if let Some(owner) = *self.review_owner.lock().unwrap() {
                match (method, body["chat_id"].as_i64()) {
                    ("getChat", Some(chat @ (CHAT | CARD_CHAT))) => return Ok(group(chat)),
                    ("getChatAdministrators", Some(CARD_CHAT)) => {
                        return Ok(json!([
                            {"status":"administrator","user":user(BOT)},
                            {"status":"creator","user":user(owner)}
                        ]));
                    }
                    _ => {}
                }
            }
            if matches!(method, "sendMessage" | "sendRichMessage") && result.is_object() {
                let id = if learner_card {
                    2 * FIXTURE_SENT_ID_BASE + self.review_sends.fetch_add(1, Ordering::Relaxed) + 1
                } else {
                    FIXTURE_SENT_ID_BASE + self.sends.fetch_add(1, Ordering::Relaxed) + 1
                };
                if result["message_id"].as_i64() != Some(0) {
                    result["message_id"] = json!(id);
                }
            }
            if let Some(id) = body["user_id"].as_i64() {
                let mut banned = self.banned.lock().unwrap();
                match method {
                    "getChatMember" => {
                        let chat = body["chat_id"].as_i64().unwrap();
                        let privileged = (chat == CHAT && (id == ADMIN || self.admins.lock().unwrap().contains(&id)))
                            || (id == CENTER_ADMIN && chat == CARD_CHAT)
                            || self.chat_admins.lock().unwrap().contains(&(chat, id));
                        let restrictions = self.restrictions.lock().unwrap();
                        let status = if privileged {
                            "administrator"
                        } else if banned.contains(&id) {
                            "kicked"
                        } else if self.left.lock().unwrap().contains(&id) {
                            "left"
                        } else if let Some(restriction) = restrictions.get(&id) {
                            let mut member = restriction["permissions"].clone();
                            member["status"] = json!("restricted");
                            member["is_member"] = json!(true);
                            member["until_date"] = restriction["until_date"].clone();
                            member["user"] = user(id);
                            return Ok(member);
                        } else {
                            "member"
                        };
                        let can_restrict = privileged && !self.restrict_revoked.lock().unwrap().contains(&id);
                        let mut result = json!({"status":status,"can_restrict_members":can_restrict,"user":user(id)});
                        if status == "kicked"
                            && let Some(until) = self.banned_until.lock().unwrap().get(&id).copied().unwrap_or(Some(0))
                        {
                            result["until_date"] = json!(until);
                        }
                        return Ok(result);
                    }
                    "banChatMember" if result == true => {
                        banned.insert(id);
                        self.banned_until
                            .lock()
                            .unwrap()
                            .insert(id, Some(body["until_date"].as_i64().unwrap_or(0)));
                    }
                    "unbanChatMember" if result == true => {
                        banned.remove(&id);
                        self.banned_until.lock().unwrap().remove(&id);
                        self.restrictions.lock().unwrap().remove(&id);
                    }
                    "restrictChatMember" if result == true => {
                        let mut restrictions = self.restrictions.lock().unwrap();
                        if body["until_date"].is_null() && body["permissions"]["can_send_messages"] == true {
                            restrictions.remove(&id);
                        } else {
                            restrictions.insert(id, body);
                        }
                    }
                    _ => {}
                }
            }
            Ok(result)
        })
    }
}

struct Fixture {
    bot: Dispatcher,
    verifier: Arc<Verifier>,
    moderation: Moderation,
    db: Db,
    api: Arc<FixtureTelegram>,
    clock: Arc<TestClock>,
    join_rule_learner: Option<AbortLearner>,
}

struct AbortLearner(tokio::task::AbortHandle);

impl Drop for AbortLearner {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Fixture {
    fn enable_review_owner(&self, owner: i64) {
        *self.api.review_owner.lock().unwrap() = Some(owner);
        self.api.chat_admins.lock().unwrap().insert((CHAT, BOT));
    }

    async fn open(mode: &str, central: bool) -> Self {
        Self::open_with(mode, central, &[]).await
    }

    async fn open_with(mode: &str, central: bool, extra: &[(&str, &str)]) -> Self {
        Self::open_at(mode, central, extra, Path::new(":memory:")).await
    }

    async fn open_at(mode: &str, central: bool, extra: &[(&str, &str)], path: &Path) -> Self {
        let settings = Arc::new(
            Settings::from_pairs(
                [
                    ("BOT_TOKEN", "42:TEST"),
                    ("CAP_ADMIN_KEY", "test-admin-key"),
                    ("PUBLIC_BASE_URL", "https://gate.example.test"),
                    ("ALLOWED_CHAT_IDS", "-100123"),
                    ("MODERATION_MODE", mode),
                ]
                .into_iter()
                .chain(central.then_some(("ADMIN_CHAT_ID", "-100999")))
                .chain(extra.iter().copied()),
            )
            .unwrap(),
        );
        let db = Db::open(path).await.unwrap();
        if path != Path::new(":memory:")
            && let Some(chat) = settings.admin_chat_id
        {
            rusqlite::Connection::open(path)
                .unwrap()
                .execute(
                    "INSERT OR IGNORE INTO learner_feature_chat_keys(chat_id,secret,created_at) VALUES(?1,?2,?3)",
                    rusqlite::params![chat, &[0x42_u8; 32][..], NOW],
                )
                .unwrap();
        }
        let api = Arc::new(FixtureTelegram::default());
        let bot = Bot::new(api.clone(), BOT, "fixture_gate_bot");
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
        Self {
            moderation: Moderation::new(db.clone(), settings.clone()),
            bot: Dispatcher::new(verifier.clone(), bot, db.clone(), settings, clock.clone()),
            verifier,
            db,
            api,
            clock,
            join_rule_learner: None,
        }
    }

    fn start_join_rule_learner(&mut self) -> tokio::task::AbortHandle {
        let (dispatcher, task) = self.bot.clone().launch_learner_for_lab("http://127.0.0.1:1");
        let abort = task.expect("join-rule learner enabled in fixture").abort_handle();
        self.bot = dispatcher;
        self.join_rule_learner = Some(AbortLearner(abort.clone()));
        abort
    }

    async fn dispatch(&self, kind: &str, payload: Value) {
        self.bot
            .dispatch(Update::from_raw(json!({"update_id":1,(kind):payload})))
            .await;
    }

    async fn seed_confirmed(&self) {
        self.seed_confirmed_from(80).await;
    }

    async fn seed_confirmed_from(&self, sender: i64) {
        self.seed_confirmed_handle(sender, "fixture_deals_bot").await;
    }

    async fn seed_confirmed_handle(&self, sender: i64, handle: &str) {
        let sample = Message::from_raw(message(99, sender, &format!("@{handle}")));
        self.moderation.observe(&sample, "fixture_gate_bot", NOW).await.unwrap();
        self.moderation
            .learn_kick(CHAT, sender, Some(99), ADMIN, RegistrySignal::AdminConfirmation, NOW)
            .await
            .unwrap();
        assert!(self.db.confirmed_destination(CHAT, handle).await);
    }

    async fn seed_clean_credits(&self, sender: i64, first_id: i64, hours: i64, count: u32) {
        for offset in 0..i64::from(count) {
            let id = first_id + offset;
            let time = NOW - hours * 3600 + offset * 600;
            self.clock.set(UNIX_EPOCH + Duration::from_secs(time as u64));
            let mut post = message(
                id,
                sender,
                &format!("A longer ordinary message about the weather, number {id}"),
            );
            post["date"] = json!(time);
            self.dispatch("message", post).await;
        }
        self.clock.set(UNIX_EPOCH + Duration::from_secs(NOW as u64));
        let member = self.db.member_meta(CHAT, sender).await.unwrap();
        assert_eq!(member.clean_msgs, count);
        assert_eq!(member.first_seen, Some(NOW - hours * 3600));
    }

    async fn assert_guarded_review(&self, message_id: i64, code: &str, evidence: &str) {
        let card = self.card();
        let case = self.case_for(&Self::callback_data(&card, ":confirm")).await;
        assert_eq!(case.message_id, message_id);
        assert_eq!(case.action, "review");
        assert_eq!(case.state, "open");
        assert!(
            case.reasons
                .iter()
                .any(|reason| reason.code == code && reason.points == 0.0 && reason.evidence == evidence)
        );
        assert!(rich_markdown(&card).contains(evidence));
        for method in [
            "banChatMember",
            "banChatSenderChat",
            "deleteMessage",
            "deleteMessages",
            "restrictChatMember",
        ] {
            assert!(self.calls(method).is_empty(), "unexpected {method}");
        }
    }

    async fn assert_unguarded_ban(&self, message_id: i64) -> zeta_gate::db::moderation::Case {
        let bans = self.calls("banChatMember");
        assert_eq!(bans.len(), 1);
        assert_eq!(bans[0]["user_id"], SENDER);
        let case = self.case_for(&Self::callback_data(&self.card(), ":undo")).await;
        assert_eq!(case.message_id, message_id);
        assert_eq!(case.action, "ban");
        assert_eq!(case.state, "banned");
        assert!(
            !case
                .reasons
                .iter()
                .any(|reason| matches!(reason.code.as_str(), "reply_discussion" | "active_member"))
        );
        case
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        self.api
            .wire
            .calls()
            .into_iter()
            .filter_map(|(name, body)| (name == method).then_some(body))
            .collect()
    }

    fn last_sent_id(&self) -> i64 {
        FIXTURE_SENT_ID_BASE + self.api.sends.load(Ordering::Relaxed)
    }

    fn card(&self) -> Value {
        self.api
            .wire
            .calls()
            .into_iter()
            .rev()
            .find_map(|(method, body)| {
                (matches!(method.as_str(), "sendMessage" | "sendRichMessage") && body["reply_markup"].is_object())
                    .then_some(body)
            })
            .unwrap()
    }

    fn callback_data(card: &Value, action: &str) -> String {
        card["reply_markup"]["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| row.as_array().unwrap())
            .find_map(|button| button["callback_data"].as_str().filter(|data| data.ends_with(action)))
            .unwrap()
            .to_owned()
    }

    /// Select the emitted button by its full target, including the source group. The
    /// final eight bytes are the random stamp of the particular ban being reversed.
    fn stamped_button<const N: usize>(card: &Value, action: &str, target: [i64; N]) -> String {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

        let prefix = format!("{action}:2:");
        let expected = target.map(i64::to_be_bytes);
        let data = card["reply_markup"]["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| row.as_array().unwrap())
            .filter_map(|button| button["callback_data"].as_str())
            .find(|data| {
                data.strip_prefix(&prefix)
                    .and_then(|payload| URL_SAFE_NO_PAD.decode(payload).ok())
                    .is_some_and(|bytes| bytes.len() == (N + 1) * 8 && bytes.starts_with(expected.as_flattened()))
            })
            .unwrap_or_else(|| panic!("missing {action} button for {target:?}"));
        assert!(data.len() <= 64);
        data.to_owned()
    }

    async fn case_for(&self, data: &str) -> zeta_gate::db::moderation::Case {
        let id = data.split(':').nth(1).unwrap().parse().unwrap();
        self.db.get_case(id).await.unwrap().unwrap()
    }
}

fn rich_markdown(body: &Value) -> &str {
    assert!(body.get("text").is_none() && body.get("parse_mode").is_none(), "{body}");
    assert_eq!(body["rich_message"]["skip_entity_detection"], true);
    body["rich_message"]["markdown"].as_str().unwrap()
}

fn user(id: i64) -> Value {
    json!({"id":id,"is_bot":id == BOT || id == 1087968824,"first_name":"Test"})
}

fn group(chat_id: i64) -> Value {
    json!({"id":chat_id,"type":"supergroup","title":"Test"})
}

fn message(mid: i64, sender: i64, text: &str) -> Value {
    json!({"message_id":mid,"date":NOW,"chat":group(CHAT),"from":user(sender),"text":text})
}

fn contact_message(mid: i64, sender: i64, contact: i64, name: &str) -> Value {
    json!({"message_id":mid,"date":NOW,"chat":group(CHAT),"from":user(sender),
        "contact":{"first_name":name,"user_id":contact,"phone_number":"+12025550100"}})
}

fn reply_to(mut post: Value, target: Value) -> Value {
    post["reply_to_message"] = target;
    post
}

fn callback(data: &str, actor: i64, chat: i64, message_id: i64) -> Value {
    json!({"id":"fixture-callback","from":user(actor),"data":data,"message":{
        "date":NOW,"chat":group(chat),"message_id":message_id,"text":"Fixture card"
    }})
}

#[tokio::test]
async fn shadow_cards_are_central_defanged_and_do_not_apply_automatic_actions() {
    let fixture = Fixture::open("shadow", true).await;
    let mut original = message(101, SENDER, OFFER);
    original["edit_date"] = json!(NOW + 25);
    original["quote"] = json!({"text":"<q> @QuotedFixture"});
    fixture.dispatch("edited_message", original).await;
    let sends = fixture.calls("sendRichMessage");
    assert_eq!(sends.len(), 1);
    assert!(fixture.calls("sendMessage").is_empty());
    let card = fixture.card();
    assert_eq!(card, sends[0]);
    assert_eq!(card["chat_id"], CARD_CHAT);
    let text = rich_markdown(&card);
    for expected in [
        "影子模式",
        "| 指標 | 數值 |\n| --- | ---: |",
        "| 編輯時間 | 發出後 25 秒 |",
        "| 訊息編號 | 101 |",
        "<details><summary>審核內容</summary>",
        "<details><summary>判斷依據</summary>",
        "<p><b>引用</b></p>\n<pre>&lt;q&gt; ＠QuotedFixture</pre>",
        "＠fixture_deals_bot",
        "t[.]me/fixture_deals_bot",
        "&lt;test&gt;",
        "引用",
        "&lt;q&gt; ＠QuotedFixture",
    ] {
        assert!(text.contains(expected), "{expected}: {text}");
    }
    assert_eq!(
        fixture.case_for(&Fixture::callback_data(&card, ":confirm")).await.state,
        "open"
    );
    assert!(fixture.calls("deleteMessage").is_empty());
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.calls("restrictChatMember").is_empty());
}

#[tokio::test]
async fn per_chat_enforce_override_applies_spam_action_only_to_the_overridden_group() {
    let shadow_chat = -100_456;
    let fixture = Fixture::open_with(
        "shadow",
        true,
        &[
            ("ALLOWED_CHAT_IDS", "-100123,-100456"),
            ("MODERATION_MODE_OVERRIDES", "-100123:enforce,-100999:off"),
        ],
    )
    .await;
    fixture.dispatch("message", message(101, SENDER, OFFER)).await;
    let enforced_card = fixture.card();
    let mut shadow_message = message(101, SENDER, OFFER);
    shadow_message["chat"] = group(shadow_chat);
    fixture.dispatch("message", shadow_message).await;
    let shadow_card = fixture.card();

    for method in ["deleteMessage", "restrictChatMember"] {
        let actions = fixture.calls(method);
        assert_eq!(actions.len(), 1, "{method}");
        assert_eq!(actions[0]["chat_id"], CHAT);
    }
    for (card, chat_id, shadow) in [(enforced_card, CHAT, false), (shadow_card, shadow_chat, true)] {
        assert_eq!(card["chat_id"], CARD_CHAT);
        assert_eq!(rich_markdown(&card).contains("影子模式"), shadow);
        let data = Fixture::callback_data(&card, ":legit");
        let case = fixture.case_for(&data).await;
        assert_eq!(case.chat_id, chat_id);
        assert_eq!(case.action, "delete_mute");
        assert_eq!(case.state, if shadow { "open" } else { "muted" });
    }
}

#[tokio::test]
async fn per_chat_enforce_override_observes_and_enforces_with_global_mode_off() {
    let off_chat = -100_456;
    let fixture = Fixture::open_with(
        "off",
        true,
        &[
            ("ALLOWED_CHAT_IDS", "-100123,-100456"),
            ("MODERATION_MODE_OVERRIDES", "-100123:enforce"),
        ],
    )
    .await;
    fixture.dispatch("message", message(101, SENDER, OFFER)).await;
    let mut off_message = message(101, SENDER, OFFER);
    off_message["chat"] = group(off_chat);
    fixture.dispatch("message", off_message).await;

    assert!(fixture.db.latest_revision(CHAT, 101).await.unwrap().is_some());
    assert!(fixture.db.latest_revision(off_chat, 101).await.unwrap().is_none());
    for method in ["deleteMessage", "restrictChatMember"] {
        let actions = fixture.calls(method);
        assert_eq!(actions.len(), 1, "{method}");
        assert_eq!(actions[0]["chat_id"], CHAT);
    }
    let cards = fixture.calls("sendRichMessage");
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["chat_id"], CARD_CHAT);
    let action = Fixture::callback_data(&cards[0], ":legit");
    let case = fixture.case_for(&action).await;
    assert_eq!(case.chat_id, CHAT);
    assert_eq!(case.state, "muted");

    fixture
        .dispatch(
            "callback_query",
            callback(&action, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(fixture.case_for(&action).await.state, "legit");
    let restrictions = fixture.calls("restrictChatMember");
    assert_eq!(restrictions.len(), 2);
    assert_eq!(restrictions[1]["chat_id"], CHAT);
    assert_eq!(restrictions[1]["user_id"], SENDER);
    assert_eq!(restrictions[1]["permissions"]["can_send_messages"], true);
}

#[tokio::test]
async fn recognised_command_prefix_keeps_trailing_content_visible_to_moderation() {
    let fixture = Fixture::open("shadow", true).await;
    let mut help = message(101, SENDER, "/help Fixture note for the group.");
    help["entities"] = json!([{"type":"bot_command","offset":0,"length":5}]);
    fixture.dispatch("message", help).await;
    let command = fixture.db.latest_revision(CHAT, 101).await.unwrap().unwrap();
    fixture
        .dispatch("message", message(102, SENDER, "Fixture note for the group."))
        .await;
    let plain = fixture.db.latest_revision(CHAT, 102).await.unwrap().unwrap();
    assert_eq!(command.digest, plain.digest);
    let help = fixture.calls("sendRichMessage");
    assert_eq!(help.len(), 1);
    assert_eq!(help[0]["chat_id"], CHAT);
    assert_eq!(help[0]["rich_message"]["markdown"], texts::HELP_GROUP);
    assert!(help[0].get("reply_markup").is_none());
}

#[tokio::test]
async fn command_targets_are_excluded_from_fresh_text_and_captions_only() {
    let fixture = Fixture::open("shadow", true).await;
    fixture.seed_confirmed().await;
    for (id, text) in [(101, "/kick @fixture_deals_bot"), (102, "/unban 80")] {
        fixture.dispatch("message", message(id, SENDER, text)).await;
        assert!(fixture.db.latest_revision(CHAT, id).await.unwrap().is_none());
    }

    let mut kick = message(103, SENDER, "/kick @fixture_deals_bot Fixture note for the group.");
    kick["entities"] = json!([
        {"type":"bot_command","offset":0,"length":5},
        {"type":"mention","offset":6,"length":18}
    ]);
    fixture.dispatch("message", kick.clone()).await;
    let revision = fixture.db.latest_revision(CHAT, 103).await.unwrap().unwrap();
    assert!(revision.destinations.is_empty());

    let group_replies = || {
        fixture
            .calls("sendMessage")
            .iter()
            .filter(|body| body["chat_id"] == CHAT)
            .count()
    };
    let before_edit = group_replies();
    kick["edit_date"] = json!(NOW + 1);
    fixture.dispatch("edited_message", kick).await;
    let revision = fixture.db.latest_revision(CHAT, 103).await.unwrap().unwrap();
    assert!(
        revision
            .destinations
            .iter()
            .any(|dest| dest.value == "fixture_deals_bot")
    );
    assert_eq!(group_replies(), before_edit);

    let prefix = "/unban@Fixture_Gate_Bot ";
    let target = "\u{1f9d1} Fixture User";
    let trailing_prefix = " \u{1f4dd} ";
    let label = "Open the handbook";
    let target_offset = prefix.encode_utf16().count();
    let target_length = target.encode_utf16().count();
    let mut caption = message(104, SENDER, "");
    caption.as_object_mut().unwrap().remove("text");
    caption["caption"] = json!(format!("{prefix}{target}{trailing_prefix}{label}"));
    caption["caption_entities"] = json!([
        {"type":"bot_command","offset":0,"length":prefix.trim_end().len()},
        {"type":"text_mention","offset":target_offset,"length":target_length,"user":user(80)},
        {"type":"text_link","offset":target_offset + target_length + trailing_prefix.encode_utf16().count(),
         "length":label.encode_utf16().count(),
         "url":"https://handbook.example.test/guide"}
    ]);
    fixture.dispatch("message", caption).await;
    let revision = fixture.db.latest_revision(CHAT, 104).await.unwrap().unwrap();
    assert_eq!(revision.dense_len, "Openthehandbook".len());
    assert_eq!(
        revision
            .destinations
            .iter()
            .map(|dest| dest.value.as_str())
            .collect::<Vec<_>>(),
        ["handbook.example.test/guide"]
    );

    for (id, token) in [(105, "/help@other_bot"), (106, "/unknown")] {
        let mut unhandled = message(id, SENDER, &format!("{token} ordinary note"));
        unhandled["entities"] = json!([{"type":"bot_command","offset":0,"length":token.len()}]);
        fixture.dispatch("message", unhandled).await;
        assert!(fixture.db.latest_revision(CHAT, id).await.unwrap().is_some());
    }
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.calls("restrictChatMember").is_empty());
}

#[tokio::test]
async fn confirm_requires_the_bound_card_and_live_original_chat_authorization() {
    let fixture = Fixture::open("shadow", true).await;
    fixture.dispatch("message", message(101, SENDER, OFFER)).await;
    let card = fixture.card();
    let action = Fixture::callback_data(&card, ":confirm");
    let case = fixture.case_for(&action).await;
    let card_id = case.card_message_id.unwrap();
    // Unrecognized rich content must not be replaced or used for authorization.
    let click = |actor, chat, mid| {
        let mut query = callback(&action, actor, chat, mid);
        query["message"].as_object_mut().unwrap().remove("text");
        query["message"]["rich_message"] = json!({"blocks":[{"type":"paragraph","text":"Unknown card"}]});
        query
    };
    for (actor, chat, mid, reply) in [
        (ADMIN, CHAT, card_id, texts::DONE),
        (ADMIN, CARD_CHAT, card_id + 1, texts::DONE),
        (CENTER_ADMIN, CARD_CHAT, card_id, texts::ADMIN_ONLY_COMMAND),
        (1087968824, CARD_CHAT, card_id, texts::ADMIN_ONLY_COMMAND),
    ] {
        fixture.dispatch("callback_query", click(actor, chat, mid)).await;
        assert_eq!(fixture.calls("answerCallbackQuery").last().unwrap()["text"], reply);
    }
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.calls("editMessageReplyMarkup").is_empty());
    let good = click(ADMIN, CARD_CHAT, card_id);
    tokio::join!(
        fixture.dispatch("callback_query", good.clone()),
        fixture.dispatch("callback_query", good)
    );
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert_eq!(fixture.case_for(&action).await.state, "confirmed");
    assert!(fixture.db.confirmed_destination(CHAT, "fixture_deals_bot").await);
    assert!(fixture.calls("editMessageText").is_empty());
    assert_eq!(
        fixture.calls("editMessageReplyMarkup"),
        [json!({
            "chat_id":CARD_CHAT, "message_id":card_id, "reply_markup":{"inline_keyboard":[]}
        })]
    );
}

#[tokio::test]
async fn a_card_for_a_superseded_revision_cannot_delete_the_current_message() {
    let fixture = Fixture::open("shadow", true).await;
    fixture.dispatch("message", message(101, SENDER, OFFER)).await;
    let card = fixture.card();
    let action = Fixture::callback_data(&card, ":delete");
    let case = fixture.case_for(&action).await;
    let mut edit = message(101, SENDER, "A revised ordinary test message.");
    edit["edit_date"] = json!(NOW + 1);
    fixture.dispatch("edited_message", edit).await;
    let latest = fixture.db.latest_revision(CHAT, 101).await.unwrap().unwrap();
    assert!(latest.revision > case.revision);
    fixture.clock.advance(Duration::from_secs(49 * 3_600));
    fixture.db.prune(NOW + 49 * 3_600).await.unwrap();
    assert!(fixture.db.latest_revision(CHAT, 101).await.unwrap().is_none());
    fixture
        .dispatch(
            "callback_query",
            callback(&action, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(
        fixture.calls("answerCallbackQuery").last().unwrap()["text"],
        texts::DONE
    );
    assert!(fixture.calls("deleteMessage").is_empty());
    assert_eq!(fixture.case_for(&action).await.state, "open");
}

#[tokio::test]
async fn confirms_older_card_from_archived_evidence_and_expires_it_with_the_case() {
    let fixture = Fixture::open("shadow", true).await;
    fixture.dispatch("message", message(101, SENDER, OFFER)).await;
    let action = Fixture::callback_data(&fixture.card(), ":confirm");
    let case = fixture.case_for(&action).await;
    fixture.clock.advance(Duration::from_secs(49 * 3_600));
    fixture.db.prune(NOW + 49 * 3_600).await.unwrap();
    assert!(fixture.db.latest_revision(CHAT, 101).await.unwrap().is_none());
    fixture
        .dispatch(
            "callback_query",
            callback(&action, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(fixture.case_for(&action).await.state, "confirmed");
    let prepared = spam::prepare(&Authored {
        text: OFFER.to_owned(),
        ..Authored::default()
    });
    let registry = fixture
        .db
        .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW + 49 * 3_600, None)
        .await
        .unwrap();
    assert!(registry.confirmed_destinations.contains("fixture_deals_bot"));
    assert!(registry.fingerprints.iter().any(|fingerprint| fingerprint.confirmed));
    fixture.db.prune(NOW + 30 * 86_400 + 1).await.unwrap();
    assert!(fixture.db.get_case(case.id).await.unwrap().is_none());
    assert!(fixture.db.case_revision(&case).await.unwrap().is_none());
}

#[tokio::test]
async fn confirmation_reports_missing_legacy_case_evidence() {
    let fixture = Fixture::open("shadow", true).await;
    let case = zeta_gate::db::moderation::Case {
        id: 0,
        chat_id: CHAT,
        user_id: SENDER,
        message_id: 101,
        revision: 1,
        score: 7.0,
        reasons: Vec::new(),
        action: "review".to_owned(),
        state: "open".to_owned(),
        card_chat_id: Some(CARD_CHAT),
        card_message_id: Some(1),
        created_at: NOW,
        decided_by: None,
        decided_at: None,
    };
    let id = fixture.db.create_case(&case).await.unwrap();
    let action = format!("mc:{id}:confirm");
    fixture
        .dispatch("callback_query", callback(&action, ADMIN, CARD_CHAT, 1))
        .await;
    assert_eq!(fixture.case_for(&action).await.state, "confirmed");
    let answer = &fixture.calls("answerCallbackQuery")[0];
    assert_eq!(answer["show_alert"], true);
    assert!(answer["text"].as_str().unwrap().contains("未更新廣告特徵"));
    let edit = &fixture.calls("editMessageText")[0];
    assert!(edit["text"].as_str().unwrap().contains("未更新廣告特徵"));
}

#[tokio::test]
async fn confirmed_campaign_uses_ban_cleanup_and_undo_retracts_only_its_labels() {
    let fixture = Fixture::open("confirmed", true).await;
    fixture.seed_confirmed().await;
    fixture
        .dispatch("message", message(101, SENDER, "ordinary earlier post"))
        .await;
    fixture
        .dispatch(
            "message",
            message(102, SENDER, &format!("{OFFER}\n@collateral_fixture")),
        )
        .await;
    assert_eq!(fixture.calls("banChatMember")[0]["user_id"], SENDER);
    let purged = fixture.calls("deleteMessages");
    assert_eq!(purged[0]["message_ids"], json!([101, 102]));
    assert!(
        fixture
            .calls("sendMessage")
            .iter()
            .any(|body| body["chat_id"] == CHAT && body["reply_markup"].is_null())
    );
    let card = fixture.card();
    assert_eq!(card["reply_markup"]["inline_keyboard"][0].as_array().unwrap().len(), 1);
    let action = Fixture::callback_data(&card, ":undo");
    let case = fixture.case_for(&action).await;
    assert_eq!(case.state, "banned");
    fixture
        .dispatch(
            "callback_query",
            callback(&action, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(fixture.calls("unbanChatMember")[0]["only_if_banned"], true);
    assert_eq!(fixture.case_for(&action).await.state, "undone");
    assert!(fixture.db.member_meta(CHAT, SENDER).await.unwrap().approved);
    assert!(fixture.db.confirmed_destination(CHAT, "fixture_deals_bot").await);
    let prepared = spam::prepare(&Authored {
        text: "@collateral_fixture".to_owned(),
        ..Authored::default()
    });
    let registry = fixture
        .db
        .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
        .await
        .unwrap();
    assert!(registry.provisional_destinations.is_empty());
}

#[tokio::test]
async fn credited_member_replying_to_another_members_case_is_reviewed() {
    let fixture = Fixture::open_with("off", true, &[("MODERATION_MODE_OVERRIDES", "-100123:confirmed")]).await;
    fixture.seed_confirmed().await;
    fixture.seed_clean_credits(SENDER, 90, 2, 1).await;
    // The target qualifies through its decided case alone.
    assert!(fixture.db.latest_revision(CHAT, 99).await.unwrap().unwrap().score < 4.0);
    let target = message(99, 80, "@fixture_deals_bot");
    fixture
        .dispatch("message", reply_to(message(101, SENDER, OFFER), target))
        .await;
    fixture
        .assert_guarded_review(101, "reply_discussion", "Reply to a flagged message")
        .await;
    assert!(rich_markdown(&fixture.card()).contains("回覆討論"));
}

#[tokio::test]
async fn reply_to_flagged_message_without_clean_credit_is_banned() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.seed_confirmed().await;
    let target = message(99, 80, "@fixture_deals_bot");
    fixture
        .dispatch("message", reply_to(message(101, SENDER, OFFER), target))
        .await;
    assert_eq!(fixture.db.member_meta(CHAT, SENDER).await.unwrap().clean_msgs, 0);
    fixture.assert_unguarded_ban(101).await;
}

#[tokio::test]
async fn reply_to_own_flagged_message_is_banned() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.seed_confirmed_from(SENDER).await;
    fixture.seed_clean_credits(SENDER, 90, 2, 1).await;
    let target = message(99, SENDER, "@fixture_deals_bot");
    fixture
        .dispatch("message", reply_to(message(101, SENDER, OFFER), target))
        .await;
    fixture.assert_unguarded_ban(101).await;
}

#[tokio::test]
async fn reply_to_a_guard_capped_case_is_banned_even_with_a_high_scoring_revision() {
    const OTHER: i64 = 81;
    for (code, count, evidence) in [
        ("reply_discussion", 1, "Reply to a flagged message"),
        ("active_member", 3, "3 clean messages"),
    ] {
        let fixture = Fixture::open("enforce", true).await;
        fixture.seed_confirmed().await;
        fixture.seed_clean_credits(OTHER, 90, 2, count).await;
        fixture.seed_clean_credits(SENDER, 94, 2, 1).await;
        let mut target = message(101, OTHER, OFFER);
        if code == "reply_discussion" {
            target = reply_to(target, message(99, 80, "@fixture_deals_bot"));
        }
        fixture.dispatch("message", target.clone()).await;
        fixture.assert_guarded_review(101, code, evidence).await;
        assert!(fixture.db.latest_revision(CHAT, 101).await.unwrap().unwrap().score >= 4.0);
        fixture
            .dispatch("message", reply_to(message(102, SENDER, OFFER), target))
            .await;
        fixture.assert_unguarded_ban(102).await;
    }
}

#[tokio::test]
async fn reply_edit_introducing_a_confirmed_handle_bypasses_both_guards() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.seed_confirmed().await;
    fixture.seed_clean_credits(SENDER, 90, 2, 3).await;
    let target = message(99, 80, "@fixture_deals_bot");
    fixture
        .dispatch(
            "message",
            reply_to(message(101, SENDER, "Ordinary reply"), target.clone()),
        )
        .await;
    let mut edited = reply_to(message(101, SENDER, OFFER), target);
    fixture.clock.advance(Duration::from_secs(6));
    edited["edit_date"] = json!(NOW + 6);
    fixture.dispatch("edited_message", edited).await;
    let case = fixture.assert_unguarded_ban(101).await;
    assert!(case.reasons.iter().any(|reason| reason.code == "edit_introduced"));
}

#[tokio::test]
async fn reply_edited_after_ten_minutes_is_banned_despite_both_guards() {
    let fixture = Fixture::open("confirmed", true).await;
    fixture.seed_confirmed().await;
    fixture.seed_clean_credits(SENDER, 90, 2, 2).await;
    assert_eq!(
        fixture.db.get_member(CHAT, SENDER).await.unwrap().unwrap().joined_at,
        None
    );
    let target = message(99, 80, "@fixture_deals_bot");
    let original = message(101, SENDER, "An ordinary reply about the weather later this week");
    fixture.dispatch("message", reply_to(original, target.clone())).await;
    assert_eq!(fixture.db.member_meta(CHAT, SENDER).await.unwrap().clean_msgs, 3);
    assert!(fixture.calls("banChatMember").is_empty());

    let mut edited = reply_to(message(101, SENDER, OFFER), target);
    fixture.clock.advance(Duration::from_secs(601));
    edited["edit_date"] = json!(NOW + 601);
    fixture.dispatch("edited_message", edited).await;
    let case = fixture.assert_unguarded_ban(101).await;
    assert!(!case.reasons.iter().any(|reason| reason.code == "edit_introduced"));
    assert_eq!(fixture.db.member_meta(CHAT, SENDER).await.unwrap().clean_msgs, 3);
}

#[tokio::test]
async fn pre_existing_member_with_three_clean_credits_gets_review_without_mutation() {
    let fixture = Fixture::open("confirmed", true).await;
    fixture.seed_confirmed().await;
    fixture.seed_clean_credits(SENDER, 90, 2, 3).await;
    assert_eq!(
        fixture.db.get_member(CHAT, SENDER).await.unwrap().unwrap().joined_at,
        None
    );
    fixture.dispatch("message", message(101, SENDER, OFFER)).await;
    fixture
        .assert_guarded_review(101, "active_member", "3 clean messages")
        .await;
}

#[tokio::test]
async fn observed_join_requires_24_hours_since_first_seen() {
    for hours in [2, 24] {
        let fixture = Fixture::open("enforce", true).await;
        fixture.seed_confirmed().await;
        fixture
            .db
            .record_join(CHAT, SENDER, NOW - hours * 3600, "join", None, "Test")
            .await
            .unwrap();
        fixture.seed_clean_credits(SENDER, 90, hours, 3).await;
        fixture.dispatch("message", message(101, SENDER, OFFER)).await;
        if hours == 24 {
            fixture
                .assert_guarded_review(101, "active_member", "3 clean messages, first seen 24 h ago")
                .await;
        } else {
            fixture.assert_unguarded_ban(101).await;
        }
    }
}

#[tokio::test]
async fn both_guards_allow_only_one_pass_even_when_the_next_message_id_is_lower() {
    for (code, count, evidence) in [
        ("reply_discussion", 1, "Reply to a flagged message"),
        ("active_member", 3, "3 clean messages"),
    ] {
        let fixture = Fixture::open("confirmed", true).await;
        fixture.seed_confirmed().await;
        fixture.seed_clean_credits(SENDER, 90, 2, count).await;
        for id in [102, 101] {
            let mut post = message(id, SENDER, OFFER);
            if code == "reply_discussion" {
                post = reply_to(post, message(99, 80, "@fixture_deals_bot"));
            }
            fixture.dispatch("message", post).await;
            if id == 102 {
                fixture.assert_guarded_review(id, code, evidence).await;
            } else {
                fixture.assert_unguarded_ban(id).await;
            }
        }
    }
}

#[tokio::test]
async fn three_short_clean_scored_messages_earn_no_credits_and_do_not_prevent_ban() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.seed_confirmed().await;
    fixture.db.observe_member(CHAT, SENDER, NOW - 25 * 3600).await.unwrap();
    for (id, line) in [(90, "Hi"), (91, "Good day"), (92, "Thanks")] {
        fixture.dispatch("message", message(id, SENDER, line)).await;
        assert!(fixture.db.latest_revision(CHAT, id).await.unwrap().unwrap().score < 2.0);
        fixture.clock.advance(Duration::from_secs(600));
    }
    assert_eq!(fixture.db.member_meta(CHAT, SENDER).await.unwrap().clean_msgs, 0);
    fixture.dispatch("message", message(101, SENDER, OFFER)).await;
    fixture.assert_unguarded_ban(101).await;
}

#[tokio::test]
async fn guard_caps_do_not_feed_repeat_offense_or_campaign_counts() {
    for (code, count, evidence) in [
        ("reply_discussion", 1, "Reply to a flagged message"),
        ("active_member", 3, "3 clean messages"),
    ] {
        let fixture = Fixture::open("enforce", true).await;
        fixture.seed_confirmed().await;
        fixture.seed_clean_credits(SENDER, 90, 2, count).await;
        let mut post = message(101, SENDER, OFFER);
        if code == "reply_discussion" {
            post = reply_to(post, message(99, 80, "@fixture_deals_bot"));
        }
        fixture.dispatch("message", post).await;
        fixture.assert_guarded_review(101, code, evidence).await;
        let revision = fixture.db.latest_revision(CHAT, 101).await.unwrap().unwrap();
        assert!(revision.lexicon >= 4.0);
        assert!(!revision.non_tenured);
        assert!(!fixture.db.recent_actionable(CHAT, SENDER, 102, NOW).await.unwrap());

        fixture.dispatch("message", message(102, SENDER, PITCH)).await;
        let next = fixture
            .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
            .await;
        assert_eq!(next.message_id, 102);
        assert!((4.0..7.0).contains(&next.score));
        assert_eq!(next.action, "review");
        assert!(fixture.calls("restrictChatMember").is_empty());
    }
}

#[tokio::test]
async fn reply_to_a_target_marked_legit_is_guarded() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.seed_confirmed().await;
    fixture.seed_clean_credits(SENDER, 90, 2, 1).await;
    fixture.dispatch("message", message(98, 80, PITCH)).await;
    let action = Fixture::callback_data(&fixture.card(), ":legit");
    let case = fixture.case_for(&action).await;
    assert_eq!((case.message_id, case.action.as_str()), (98, "review"));
    fixture
        .dispatch(
            "callback_query",
            callback(&action, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(fixture.case_for(&action).await.state, "legit");
    fixture
        .dispatch("message", reply_to(message(101, SENDER, OFFER), message(98, 80, PITCH)))
        .await;
    fixture
        .assert_guarded_review(101, "reply_discussion", "Reply to a flagged message")
        .await;
}

#[tokio::test]
async fn deleting_a_guard_capped_case_does_not_escalate_the_next_message() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.seed_confirmed().await;
    fixture.seed_clean_credits(SENDER, 90, 2, 3).await;
    fixture.dispatch("message", message(101, SENDER, OFFER)).await;
    fixture
        .assert_guarded_review(101, "active_member", "3 clean messages")
        .await;
    let action = Fixture::callback_data(&fixture.card(), ":delete");
    let case = fixture.case_for(&action).await;
    fixture
        .dispatch(
            "callback_query",
            callback(&action, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(fixture.case_for(&action).await.state, "deleted");

    fixture.clock.advance(Duration::from_secs(600));
    let mut next = message(102, SENDER, PITCH);
    next["date"] = json!(NOW + 600);
    fixture.dispatch("message", next).await;
    let case = fixture
        .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
        .await;
    assert_eq!((case.message_id, case.action.as_str()), (102, "review"));
    assert!((4.0..7.0).contains(&case.score));
    assert!(case.reasons.iter().any(|reason| reason.code == "lexicon"));
    assert!(fixture.calls("restrictChatMember").is_empty());
}

#[tokio::test]
async fn sleeper_first_message_edited_into_a_confirmed_ad_after_six_seconds_is_banned() {
    let fixture = Fixture::open("confirmed", true).await;
    fixture.seed_confirmed().await;
    fixture.db.observe_member(CHAT, SENDER, NOW - 2 * 3600).await.unwrap();
    fixture
        .dispatch(
            "message",
            message(101, SENDER, "Hi everyone, glad to join the discussion"),
        )
        .await;
    let original = fixture.db.latest_revision(CHAT, 101).await.unwrap().unwrap();
    assert!(original.score < 2.0);
    assert_eq!(fixture.db.member_meta(CHAT, SENDER).await.unwrap().clean_msgs, 1);
    assert!(fixture.calls("banChatMember").is_empty());
    let mut edited = message(101, SENDER, OFFER);
    fixture.clock.advance(Duration::from_secs(6));
    edited["edit_date"] = json!(NOW + 6);
    fixture.dispatch("edited_message", edited).await;
    let case = fixture.assert_unguarded_ban(101).await;
    assert!(case.reasons.iter().any(|reason| reason.code == "edit_introduced"));
}

#[tokio::test]
async fn contact_text_is_digit_free_from_extraction_through_observation_and_card_rendering() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[derive(Default)]
    struct RecordingJudge(Mutex<Vec<JudgeInput>>);

    impl Judge for RecordingJudge {
        fn assess_carrier<'a>(
            &'a self,
            input: &'a JudgeInput,
        ) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
            self.assess(input)
        }

        fn assess<'a>(&'a self, input: &'a JudgeInput) -> Pin<Box<dyn Future<Output = JudgeOutcome> + Send + 'a>> {
            self.0.lock().unwrap().push(input.clone());
            Box::pin(ready(JudgeOutcome::Refused {
                provider: "fixture".into(),
            }))
        }
    }

    let judge = Arc::new(RecordingJudge::default());
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let database = directory.path().join("learner-contacts.db");
    let options: Vec<_> = learner::ENABLED.into_iter().chain([("LLM_MODE", "assist")]).collect();
    let mut fixture = Fixture::open_at("shadow", true, &options, &database).await;
    let conn = rusqlite::Connection::open(&database).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(learner::response(json!([]))))
        .expect(1)
        .mount(&server)
        .await;
    let task = learner::start(&mut fixture, &conn, &server).await;
    fixture.bot = fixture.bot.with_judge(judge.clone());
    let observer = fixture.moderation.clone().with_judge(judge.clone());
    let spellings = [
        "0312345678 and 03（1234）5678",
        "202：555：0100",
        "WhatsApp 2️⃣0️⃣2️⃣5️⃣5️⃣5️⃣0️⃣1️⃣0️⃣0️⃣",
        "202\u{200b}555\u{200b}0100",
        "202\u{ad}555\u{ad}0100",
        "²⁰²⁵⁵⁵⁰¹⁰⁰ and ②⓪②⑤⑤⑤⓪①⓪⓪",
        "٢٠٢٥٥٥٠١٠٠ and ２０２５５５０１００",
        "030/123456",
        "202•555•0100",
        "Ada 202\u{3164}555\u{3164}0100",
        "202\u{ffa0}555\u{115f}01\u{1160}00",
    ];
    let fields = spellings.into_iter().map(|value| {
        json!({
            "first_name": format!("Ada {value}"),
            "last_name": value,
            "vcard": format!("NOTE:keep this note {value}\nORG:keep this organization {value}")
        })
    });
    let cases = fields.chain([
        json!({"vcard": concat!(
            "NOTE;CHARSET=\"UTF-8\";ENCODING=\"QUOTED-PRINTABLE\":keep =32=30=32=\r\n=35=35=35=30=31=30=30\r\n",
            "item1.T\r\n EL;TYPE=WORK:+1202\r\n\t5550101\r\n",
            "ORG:keep this organization"
        )}),
        json!({"vcard": concat!(
            "URL:https://wa.me/12025550100\n",
            "URL:t.me/+442079460000\n",
            "URL:https://api.whatsapp.com/send?phone=2025550100\n",
            "URL:sms:+2025550100\nURL:tel:+2025550100\n",
            "NOTE:WhatsApp 2️⃣0️⃣2️⃣5️⃣5️⃣5️⃣0️⃣1️⃣0️⃣0️⃣"
        )}),
        json!({"first_name":"https:1//@例え.jp", "vcard":"URL:https://例え.jp"}),
    ]);
    for (index, fields) in cases.enumerate() {
        let mid = i64::try_from(index).unwrap() * 2 + 101;
        let mut raw = contact_message(mid, SENDER, 111, "Ada");
        raw["contact"]
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        raw["contact"]["phone_number"] = json!("0312345678");
        let vcard = raw["contact"]["vcard"].as_str().unwrap_or_default();
        raw["contact"]["vcard"] = json!(format!(
            "{vcard}\nURL:https://www.google.com/search\nURL:https://www.example.com/search?q=202%2D555%2D0100"
        ));
        let view = zeta_gate::tg::extract::authored(&raw);
        let assert_safe = |text: &str| {
            assert!(!text.contains(char::is_numeric), "case {index}: {text:?}");
            assert!(!text.contains("[phone]"), "case {index}: {text:?}");
        };
        assert_safe(&view.text);

        let observed = observer
            .observe(&Message::from_raw(raw.clone()), "fixture_gate_bot", NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.action, Action::Review);
        raw["message_id"] = json!(mid + 1);
        fixture.dispatch("message", raw.clone()).await;
        for id in [mid, mid + 1] {
            let rev = fixture.db.latest_revision(CHAT, id).await.unwrap().unwrap();
            let snapshot: RevisionSnapshot = serde_json::from_str(&rev.snapshot).unwrap();
            assert_safe(rev.excerpt.as_deref().unwrap());
            assert_safe(snapshot.original.as_deref().unwrap_or(&snapshot.norm));
            assert_safe(&snapshot.norm);
            assert_safe(&serde_json::to_string(&rev.destinations).unwrap());
            let mut json: Value = serde_json::from_str(&rev.snapshot).unwrap();
            // These are generated Telegram and scoring metadata, never strings from the card.
            assert_eq!(
                json.as_object_mut().unwrap().remove("contact_user_id"),
                Some(json!(111))
            );
            let context = json["carrier_context"].as_object_mut().unwrap();
            assert_eq!(context.remove("score"), Some(json!(1.0)));
            assert_safe(&json.to_string());
            assert!(rev.destinations.is_empty());
            let destinations = json["carrier_context"]["carrier_destinations"].as_array().unwrap();
            assert!(destinations.iter().any(|d| d["value"] == "host:google.com"));
            assert!(!destinations.iter().any(|d| d["value"] == "host:example.com"));
        }
        let card = fixture.card();
        let body = rich_markdown(&card);
        assert!(body.contains("聯絡人名片"), "{body}");
        // Check the author explicitly: the attached contact must never supply the name.
        let mut lines = body.lines().filter(|line| !line.is_empty()).skip(1);
        assert_eq!(
            lines.next().unwrap(),
            format!("<p>群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Test</a> <code>{CHAT}</code></p>")
        );
        assert_eq!(
            lines.next().unwrap(),
            format!("<p>對象 {} <code>{SENDER}</code></p>", texts::mention(SENDER, "Test"))
        );
        let (_, score) = lines.next().unwrap().split_once(" · ").unwrap();
        assert!(
            score
                .strip_suffix(" 分</b></p>")
                .unwrap()
                .parse::<f64>()
                .unwrap()
                .is_finite()
        );
        assert!(body.contains(&format!("| 訊息編號 | {} |", mid + 1)));
        let tenure = lines.find_map(|line| line.strip_prefix("| 成員狀態 | ")).unwrap();
        assert_safe(tenure);
        // Only the fixed headings/table carry generated numbers. Check every full excerpt.
        assert!(body.contains("<pre>"));
        for section in body.split("<pre>").skip(1) {
            assert_safe(section.split_once("</pre>").unwrap().0);
        }
        let inputs = std::mem::take(&mut *judge.0.lock().unwrap());
        assert_eq!(inputs.len(), 2, "case {index}");
        for input in inputs {
            assert_safe(&input.text);
            assert!(input.previous_text.is_none());
            for destination in &input.destinations {
                assert_safe(destination);
            }
            assert!(input.destinations.contains(&"host:google.com".to_owned()));
        }
        // Carrier-only reviews are excluded. A reply kick with authored text can
        // supply an example, and its raw contact payload still cannot reach it.
        let mut case_with_caption = raw.clone();
        let id = 600 + index as i64 * 2;
        let actor = id + 1000;
        case_with_caption["message_id"] = json!(id);
        case_with_caption["from"] = user(id + 2000);
        fixture.api.admins.lock().unwrap().insert(actor);
        let expected = "authored text that accompanies the contact";
        let mut kick = reply_to(message(id + 1, actor, "/kick"), case_with_caption.clone());
        fixture.dispatch("message", kick.clone()).await;
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM learner_examples WHERE message_id=?",
                [id],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        case_with_caption["caption"] = json!(expected);
        case_with_caption["message_id"] = json!(id + 100);
        kick["message_id"] = json!(id + 101);
        kick["reply_to_message"] = case_with_caption;
        fixture.dispatch("message", kick).await;
        let saved: String = conn
            .query_one(
                "SELECT text FROM learner_examples WHERE message_id=?",
                [id + 100],
                |row| row.get(0),
            )
            .unwrap();
        assert_safe(&saved);
        assert_eq!(saved, expected);
    }
    learner::run_manual(&fixture, 899).await;
    let requests = server.received_requests().await.unwrap();
    let body: Value = requests[0].body_json().unwrap();
    let input: Value = serde_json::from_str(body["input"][0]["content"][0]["text"].as_str().unwrap()).unwrap();
    let positives = input["positives"].as_array().unwrap();
    assert_eq!(positives.len(), 14);
    assert!(
        positives
            .iter()
            .all(|example| example["text"] == "authored text that accompanies the contact")
    );
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn confirming_a_contact_card_does_not_confirm_contacts_linked_in_its_note() {
    let fixture = Fixture::open("enforce", true).await;
    let mut card = contact_message(101, 80, 111, "Ada");
    card["contact"]["vcard"] = json!("NOTE:tg://user?id=222 contact:333 contact://333");
    fixture.dispatch("message", card).await;
    let action = Fixture::callback_data(&fixture.card(), ":confirm");
    let case = fixture.case_for(&action).await;
    fixture
        .dispatch(
            "callback_query",
            callback(&action, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert!(fixture.db.confirmed_destination(CHAT, "contact:111").await);
    assert!(!fixture.db.confirmed_destination(CHAT, "tg://user?id=222").await);
    assert!(!fixture.db.confirmed_destination(CHAT, "contact:222").await);
    assert!(!fixture.db.confirmed_destination(CHAT, "contact:333").await);

    fixture
        .dispatch("message", contact_message(102, SENDER, 222, "Grace"))
        .await;
    let case = fixture
        .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
        .await;
    assert_eq!((case.message_id, case.action.as_str()), (102, "review"));
    let bans = fixture.calls("banChatMember");
    assert_eq!(bans.len(), 1);
    assert_eq!(bans[0]["user_id"], 80);
}

#[tokio::test]
async fn confirmed_venue_and_poll_ads_do_not_store_or_match_fingerprints() {
    let address = "The next building across from the central railway station";
    let option = "This option includes a catalogue with several independent examples";
    for (mid, sender, carrier, ad, ordinary, shared) in [
        (
            101,
            80,
            "venue",
            json!({"title": OFFER, "address": address}),
            json!({"title": "@fixture_deals_bot", "address": address}),
            address,
        ),
        (
            103,
            81,
            "poll",
            json!({"question": OFFER, "options": [{"text": option}]}),
            json!({"question": "@fixture_deals_bot", "options": [{"text": option}]}),
            option,
        ),
    ] {
        let fixture = Fixture::open("enforce", true).await;
        let ad = json!({"message_id":mid,"date":NOW,"chat":group(CHAT),"from":user(sender),(carrier):ad});
        fixture.dispatch("message", ad).await;
        let action = Fixture::callback_data(&fixture.card(), ":confirm");
        let case = fixture.case_for(&action).await;
        assert_eq!(case.message_id, mid);
        assert_eq!(case.action, "review");
        assert!(case.reasons.iter().any(|reason| reason.code == "lexicon"));
        fixture
            .dispatch(
                "callback_query",
                callback(&action, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
            )
            .await;
        assert!(fixture.db.confirmed_destination(CHAT, "fixture_deals_bot").await);

        let revision = fixture.db.latest_revision(CHAT, mid).await.unwrap().unwrap();
        let snapshot: zeta_gate::moderation::RevisionSnapshot = serde_json::from_str(&revision.snapshot).unwrap();
        assert!(snapshot.variants.is_empty());
        let prepared = spam::prepare(&Authored {
            text: shared.into(),
            ..Authored::default()
        });
        let registry = fixture
            .db
            .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
            .await
            .unwrap();
        assert!(registry.fingerprints.is_empty());

        let ordinary =
            json!({"message_id":mid + 1,"date":NOW,"chat":group(CHAT),"from":user(sender + 10),(carrier):ordinary});
        let view = zeta_gate::tg::extract::authored(&ordinary);
        let prepared_carrier = spam::prepare(&view);
        let analysis = spam::analyze(
            &prepared_carrier,
            None,
            &spam::RegistrySnapshot {
                fingerprints: vec![spam::StoredFp {
                    id: 1,
                    confirmed: true,
                    grams: prepared.grams,
                    dense_len: prepared.dense_len,
                }],
                ..spam::RegistrySnapshot::default()
            },
            &spam::Context {
                tenure: spam::Tenure::New,
                edit_age_secs: None,
                account_scan_hit: false,
            },
        );
        assert!(analysis.fp_hits.is_empty());
        fixture.dispatch("message", ordinary).await;
        let case = fixture
            .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
            .await;
        assert_eq!((case.message_id, case.action.as_str()), (mid + 1, "review"));
        let bans = fixture.calls("banChatMember");
        assert_eq!(bans.len(), 1);
        assert_eq!(bans[0]["user_id"], sender);
    }
}

#[tokio::test]
async fn open_contact_only_review_neither_escalates_nor_disables_guards() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.seed_confirmed().await;
    fixture.seed_clean_credits(SENDER, 90, 2, 3).await;
    let mut contact = contact_message(101, SENDER, 111, "Ada");
    contact["contact"]["vcard"] = json!("NOTE:@fixture_deals_bot");
    fixture.dispatch("message", contact).await;
    let case = fixture
        .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
        .await;
    assert_eq!((case.message_id, case.action.as_str()), (101, "review"));
    assert!(case.reasons.iter().any(|reason| reason.code == "confirmed_dest"));
    assert!(!fixture.db.recent_actionable(CHAT, SENDER, 102, NOW).await.unwrap());
    fixture.dispatch("message", message(102, SENDER, OFFER)).await;
    fixture
        .assert_guarded_review(102, "active_member", "3 clean messages")
        .await;

    fixture
        .dispatch("message", contact_message(103, 51, 222, "Grace"))
        .await;
    fixture.dispatch("message", message(104, 51, PITCH)).await;
    let case = fixture
        .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
        .await;
    assert_eq!((case.message_id, case.action.as_str()), (104, "review"));
    assert!(fixture.calls("restrictChatMember").is_empty());
}

#[tokio::test]
async fn poll_quiz_review_does_not_escalate_a_later_promotion() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.seed_confirmed_handle(80, "demo_bot").await;
    let poll = json!({
        "message_id":101,"date":NOW,"chat":group(CHAT),"from":user(SENDER),
        "poll":{"type":"quiz","question":"Which bot translates 出售 correctly?",
            "options":[{"text":"@demo_bot"},{"text":"Neither"}]}
    });
    fixture.dispatch("message", poll).await;
    let case = fixture
        .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
        .await;
    assert_eq!((case.message_id, case.action.as_str()), (101, "review"));
    assert!(
        case.reasons
            .iter()
            .any(|r| r.code == "carrier_only" && r.evidence == "poll")
    );
    assert!(!fixture.db.recent_actionable(CHAT, SENDER, 102, NOW).await.unwrap());

    fixture.dispatch("message", message(102, SENDER, PITCH)).await;
    let case = fixture
        .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
        .await;
    assert_eq!((case.message_id, case.action.as_str()), (102, "review"));
    assert!((4.0..7.0).contains(&case.score));
    assert!(case.reasons.iter().any(|r| r.code == "lexicon"));
    assert!(fixture.calls("restrictChatMember").is_empty());
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn contact_attachment_does_not_normalize_a_fullwidth_caption() {
    let caption = "出售官key ＠ｅｘａｍｐｌｅ＿ｓｅｌｌｅｒ＿ｂｏｔ";
    let plain = json!({"message_id":100,"date":NOW,"chat":group(CHAT),"from":user(SENDER),"caption":caption});
    let mut attached = contact_message(101, SENDER, 111, "Ada");
    attached["caption"] = json!(caption);
    let mut outcomes = Vec::new();
    for raw in [plain, attached] {
        let fixture = Fixture::open("enforce", true).await;
        fixture.seed_confirmed_handle(80, "example_seller_bot").await;
        let observed = fixture
            .moderation
            .observe(&Message::from_raw(raw), "fixture_gate_bot", NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.action, Action::Review);
        outcomes.push((observed.action, observed.case.score, observed.case.reasons));
    }
    assert_eq!(outcomes[0], outcomes[1]);
}

#[tokio::test]
async fn contact_attachment_keeps_a_confirmed_digit_handle_in_a_caption() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.seed_confirmed_handle(80, "sale7_bot").await;
    let caption = "出售 @sale7_bot";
    let plain = json!({"message_id":100,"date":NOW,"chat":group(CHAT),"from":user(SENDER),"caption":caption});
    let mut attached = contact_message(101, SENDER, 111, "Ada");
    attached["caption"] = json!(caption);
    for raw in [plain, attached] {
        let observed = fixture
            .moderation
            .observe(&Message::from_raw(raw), "fixture_gate_bot", NOW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.action, Action::Ban);
    }
}

#[tokio::test]
async fn carriers_do_not_shelter_a_confirmed_inline_button_added_by_an_edit() {
    for carrier in [None, Some("contact"), Some("poll"), Some("venue")] {
        let fixture = Fixture::open("enforce", true).await;
        fixture.seed_confirmed().await;
        let mut edited = json!({"message_id":101,"date":NOW,"chat":group(CHAT),"from":user(SENDER)});
        edited["forward_origin"] = json!({"type":"user","sender_user":{"username":"origin9_bot"}});
        let carrier_text = "@fixture_deals_bot @carrier_only_bot";
        match carrier {
            Some("contact") => edited["contact"] = json!({"first_name":carrier_text,"user_id":111}),
            Some("poll") => edited["poll"] = json!({"question":"Choose one","options":[{"text":carrier_text}]}),
            Some("venue") => edited["venue"] = json!({"title":"City hall","address":carrier_text}),
            _ => {}
        }
        fixture.dispatch("message", edited.clone()).await;
        fixture.clock.advance(Duration::from_secs(5));
        edited["edit_date"] = json!(NOW + 5);
        edited["via_bot"] = json!({"username":"inline8_bot"});
        edited["reply_markup"] = json!({"inline_keyboard":[[
            {"text":"Open","url":"https://t.me/fixture_deals_bot"},
            {"text":"Call","url":"tel:+12025550100"}
        ]]});
        edited["quote"] = json!({"text":"Quote 123"});
        edited["external_reply"] = json!({"text":"Preview 456"});
        let extracted = zeta_gate::tg::extract::authored(&edited);
        assert_eq!(extracted.via_bot.as_deref(), Some("inline8_bot"));
        assert_eq!(extracted.quote_text.as_deref(), Some("Quote 123"));
        assert_eq!(extracted.external_reply_text.as_deref(), Some("Preview 456"));
        fixture.dispatch("edited_message", edited).await;
        let case = fixture.assert_unguarded_ban(101).await;
        assert!(!case.reasons.iter().any(|r| r.code == "carrier_only"));
        let revision = fixture.db.latest_revision(CHAT, 101).await.unwrap().unwrap();
        let destinations: Vec<_> = revision.destinations.iter().map(|d| d.value.as_str()).collect();
        assert_eq!(destinations, ["fixture_deals_bot", "origin9_bot"], "{carrier:?}");
        let prepared = spam::prepare(&Authored {
            text: "@carrier_only_bot @origin9_bot".into(),
            ..Authored::default()
        });
        let registry = fixture
            .db
            .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW + 5, None)
            .await
            .unwrap();
        assert!(registry.provisional_destinations.contains("origin9_bot"));
        assert!(!registry.provisional_destinations.contains("carrier_only_bot"));
        assert!(!registry.confirmed_destinations.contains("carrier_only_bot"));
    }
}

#[tokio::test]
async fn carrier_only_cases_do_not_count_as_prior_cases_in_any_review_state() {
    for state in ["open", "deleted", "muted", "manual_mute", "confirmed"] {
        let fixture = Fixture::open("enforce", true).await;
        fixture.seed_confirmed().await;
        fixture.seed_clean_credits(SENDER, 90, 2, 3).await;
        fixture
            .dispatch("message", contact_message(101, SENDER, 111, "Ada"))
            .await;
        let case = fixture
            .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
            .await;
        assert!(
            case.reasons
                .iter()
                .any(|r| r.code == "carrier_only" && r.evidence == "contact")
        );
        assert!(
            !fixture
                .db
                .latest_revision(CHAT, 101)
                .await
                .unwrap()
                .unwrap()
                .non_tenured
        );
        if state != "open" {
            assert!(fixture.db.claim_case(case.id, "open", state, ADMIN, NOW).await.unwrap());
        }
        assert!(
            !fixture.db.recent_actionable(CHAT, SENDER, 102, NOW).await.unwrap(),
            "{state}"
        );
        fixture.dispatch("message", message(102, SENDER, OFFER)).await;
        fixture
            .assert_guarded_review(102, "active_member", "3 clean messages")
            .await;
    }
}

#[tokio::test]
async fn a_long_clean_venue_earns_no_clean_message_credit() {
    let fixture = Fixture::open("enforce", true).await;
    let venue = json!({
        "message_id":101,"date":NOW,"chat":group(CHAT),"from":user(SENDER),
        "venue":{"title":"Community reference library","address":"Across from the central railway station"}
    });
    assert!(spam::prepare(&zeta_gate::tg::extract::authored(&venue)).dense_len >= 20);
    fixture.dispatch("message", venue).await;
    let revision = fixture.db.latest_revision(CHAT, 101).await.unwrap().unwrap();
    assert!(revision.dense_len == 0 && revision.score < 2.0 && revision.destinations.is_empty());
    let snapshot: Value = serde_json::from_str(&revision.snapshot).unwrap();
    assert_eq!(snapshot["carrier_context"]["score"], json!(1.0));
    assert!(snapshot["carrier_context"]["carrier_destinations"].is_null());
    assert!(!revision.non_tenured);
    assert_eq!(fixture.db.member_meta(CHAT, SENDER).await.unwrap().clean_msgs, 0);
}

#[tokio::test]
async fn a_carrier_only_review_preserves_known_member_destination_exemptions() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.seed_confirmed().await;
    fixture
        .db
        .record_join(CHAT, SENDER, NOW - 86400, "join", Some("longtime_member"), "Fixture")
        .await
        .unwrap();
    fixture.db.approve_member(CHAT, SENDER).await.unwrap();
    let poll = json!({
        "message_id":101,"date":NOW,"chat":group(CHAT),
        "from":{"id":SENDER,"is_bot":false,"first_name":"Fixture","username":"longtime_member"},
        "poll":{"question":OFFER,"options":[{"text":"Yes"}]}
    });
    fixture.dispatch("message", poll).await;
    let case = fixture
        .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
        .await;
    assert!(case.reasons.iter().any(|reason| reason.code == "carrier_only"));
    let prepared = spam::prepare(&Authored {
        text: "@longtime_member".into(),
        ..Authored::default()
    });
    let registry = fixture
        .db
        .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
        .await
        .unwrap();
    assert!(registry.member_handles.contains("longtime_member"));
}

#[tokio::test]
async fn two_unconfirmed_contact_cards_from_a_new_member_stay_in_review() {
    let fixture = Fixture::open("enforce", true).await;
    fixture
        .dispatch("message", contact_message(101, SENDER, 71, "Ada"))
        .await;
    let mut second = contact_message(102, SENDER, 72, "Grace");
    second["date"] = json!(NOW + 60);
    fixture.clock.set(UNIX_EPOCH + Duration::from_secs((NOW + 60) as u64));
    fixture.dispatch("message", second).await;

    let cards = fixture.calls("sendRichMessage");
    assert_eq!(cards.len(), 2);
    for (card, mid) in cards.iter().zip([101, 102]) {
        let case = fixture.case_for(&Fixture::callback_data(card, ":confirm")).await;
        assert_eq!(case.message_id, mid);
        assert_eq!(case.action, "review");
        assert!(case.reasons.iter().any(|reason| reason.code == "tenure_new"));
    }
    for method in ["restrictChatMember", "deleteMessage", "deleteMessages", "banChatMember"] {
        assert!(fixture.calls(method).is_empty(), "unexpected {method}");
    }
}

#[tokio::test]
async fn admin_mention_kick_does_not_learn_the_latest_clean_contact() {
    let fixture = Fixture::open("enforce", true).await;
    let member = 80;
    fixture.db.approve_member(CHAT, member).await.unwrap();
    let contact = contact_message(101, member, 71, "Ada");
    fixture.dispatch("message", contact.clone()).await;
    let revision = fixture.db.latest_revision(CHAT, 101).await.unwrap().unwrap();
    assert!(revision.excerpt.is_none());

    let mut kick = message(102, ADMIN, "/kick Example Member");
    kick["entities"] = json!([
        {"type":"bot_command","offset":0,"length":5},
        {"type":"text_mention","offset":6,"length":14,"user":user(member)}
    ]);
    fixture.dispatch("message", kick).await;
    assert_eq!(fixture.calls("banChatMember")[0]["user_id"], member);

    let prepared = spam::prepare(&zeta_gate::tg::extract::authored(&contact));
    let registry = fixture
        .db
        .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
        .await
        .unwrap();
    assert!(registry.provisional_destinations.is_empty());
    assert!(registry.confirmed_destinations.is_empty());

    fixture
        .dispatch("message", contact_message(103, SENDER, 71, "Ada"))
        .await;
    let case = fixture
        .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
        .await;
    assert_eq!((case.message_id, case.action.as_str()), (103, "review"));
    assert_eq!(fixture.calls("banChatMember").len(), 1);
}

#[tokio::test]
async fn native_admin_kick_does_not_learn_the_latest_flagged_contact() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.dispatch("message", contact_message(101, 80, 71, "Ada")).await;
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT),"from":user(ADMIN),"date":NOW,
                "old_chat_member":{"status":"member","user":user(80)},
                "new_chat_member":{"status":"kicked","user":user(80)}
            }),
        )
        .await;

    fixture
        .dispatch("message", contact_message(102, SENDER, 71, "Ada"))
        .await;
    let case = fixture
        .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
        .await;
    assert_eq!(case.message_id, 102);
    assert_eq!(case.score, 4.0);
    assert_eq!(case.action, "review");
    for method in ["restrictChatMember", "deleteMessage", "deleteMessages", "banChatMember"] {
        assert!(fixture.calls(method).is_empty(), "unexpected {method}");
    }
}

#[tokio::test]
async fn established_member_bot_and_cold_admin_contacts_are_exempt_from_scoring_and_learning() {
    let fixture = Fixture::open("shadow", false).await;
    let established = 70;
    fixture
        .db
        .record_join(CHAT, established, NOW - 8 * 86_400, "join", None, "Member")
        .await
        .unwrap();
    fixture.seed_clean_credits(established, 90, 2, 3).await;
    assert!(
        fixture
            .calls("getChatMember")
            .iter()
            .all(|body| body["user_id"] != ADMIN)
    );

    for (mid, sender, contact, exempt) in [
        (101, SENDER, established, true),
        (102, 51, BOT, true),
        (103, 52, ADMIN, true),
        (104, 53, 71, false),
    ] {
        fixture
            .dispatch("message", contact_message(mid, sender, contact, "Ada"))
            .await;

        let key = format!("contact:{contact}");
        let revision = fixture.db.latest_revision(CHAT, mid).await.unwrap().unwrap();
        assert!(!revision.non_tenured);
        assert!(revision.destinations.is_empty());
        assert_eq!(revision.score, if exempt { 3.0 } else { 4.0 });
        assert_eq!(
            revision.reasons.iter().any(|reason| reason.code == "destination"),
            !exempt
        );
        fixture
            .moderation
            .learn_kick(CHAT, sender, Some(mid), ADMIN, RegistrySignal::AdminConfirmation, NOW)
            .await
            .unwrap();
        assert_eq!(fixture.db.confirmed_destination(CHAT, &key).await, !exempt);
    }
    assert_eq!(
        fixture
            .calls("getChatMember")
            .iter()
            .filter(|body| body["user_id"] == ADMIN)
            .count(),
        1
    );
}

#[tokio::test]
async fn confirmed_pure_cards_stay_in_review_during_lookup_failure_success_and_stale_cache() {
    for mode in ["confirmed", "enforce", "shadow"] {
        let fixture = Fixture::open(mode, true).await;
        let sample = Message::from_raw(contact_message(99, 80, 111, "Ada"));
        fixture
            .moderation
            .observe(&sample, "fixture_gate_bot", NOW)
            .await
            .unwrap();
        fixture
            .moderation
            .learn_kick(CHAT, 80, Some(99), ADMIN, RegistrySignal::AdminConfirmation, NOW)
            .await
            .unwrap();
        assert!(fixture.db.confirmed_destination(CHAT, "contact:111").await);
        assert!(!fixture.verifier.is_admin(CHAT, SENDER).await);
        fixture
            .api
            .wire
            .push_result("getChatMember", Err(TgError::new(400, "lookup failed")));

        for (mid, expected_lookups) in [(101, 1), (102, 2), (103, 2)] {
            if mid == 103 {
                // Telegram's role changed while the successful non-admin response is cached.
                fixture.api.admins.lock().unwrap().insert(111);
            }
            fixture
                .dispatch("message", contact_message(mid, SENDER, 111, "Ada"))
                .await;
            let case = fixture
                .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
                .await;
            assert_eq!(
                (case.message_id, case.action.as_str(), case.state.as_str(), case.score),
                (mid, "review", "open", 9.0)
            );
            assert!(case.reasons.iter().any(|reason| reason.code == "confirmed_dest"));
            assert_eq!(
                fixture
                    .calls("getChatMember")
                    .iter()
                    .filter(|body| body["user_id"] == 111)
                    .count(),
                expected_lookups
            );
        }
        for method in ["banChatMember", "restrictChatMember", "deleteMessage", "deleteMessages"] {
            assert!(fixture.calls(method).is_empty(), "{mode}: unexpected {method}");
        }
    }
}

#[tokio::test]
async fn confirmed_contact_attachment_does_not_change_the_captions_decision() {
    let fixture = Fixture::open("enforce", true).await;
    for (mid, sample, key) in [
        (98, contact_message(98, 80, 111, "Ada"), "contact:111"),
        (99, message(99, 80, "@example_seller_bot"), "example_seller_bot"),
    ] {
        fixture
            .moderation
            .observe(&Message::from_raw(sample), "fixture_gate_bot", NOW)
            .await
            .unwrap();
        fixture
            .moderation
            .learn_kick(CHAT, 80, Some(mid), ADMIN, RegistrySignal::AdminConfirmation, NOW)
            .await
            .unwrap();
        assert!(fixture.db.confirmed_destination(CHAT, key).await);
    }
    let caption_only = fixture
        .moderation
        .observe(&Message::from_raw(message(100, SENDER, PITCH)), "fixture_gate_bot", NOW)
        .await
        .unwrap()
        .unwrap();
    let mut attached = contact_message(101, SENDER, 111, "Ada");
    attached["caption"] = json!(PITCH);
    fixture.dispatch("message", attached).await;
    let enforced = fixture.assert_unguarded_ban(101).await;
    assert_eq!(caption_only.action, Action::Ban);
    assert_eq!(caption_only.case.score, enforced.score);
    assert_eq!(caption_only.case.reasons, enforced.reasons);
    assert!(
        enforced
            .reasons
            .iter()
            .any(|r| r.code == "confirmed_dest" && r.evidence == "example_seller_bot")
    );
    let revision = fixture.db.latest_revision(CHAT, 101).await.unwrap().unwrap();
    assert_eq!(revision.destinations.len(), 1);
    assert_eq!(revision.destinations[0].kind, spam::DestKind::Handle);
    assert!(fixture.calls("getChatMember").iter().all(|body| body["user_id"] != 111));
}

#[tokio::test]
async fn a_url_with_a_contact_prefix_never_counts_as_a_contact_key() {
    const URL: &str = "https://contact:8443/help";
    let fixture = Fixture::open("enforce", true).await;
    let ordinary = Message::from_raw(message(101, 80, URL));
    fixture
        .moderation
        .observe(&ordinary, "fixture_gate_bot", NOW)
        .await
        .unwrap();
    fixture
        .moderation
        .learn_kick(CHAT, 80, Some(101), ADMIN, RegistrySignal::AdminConfirmation, NOW)
        .await
        .unwrap();
    assert!(fixture.db.confirmed_destination(CHAT, "contact:8443/help").await);
    assert!(!fixture.db.confirmed_destination(CHAT, "contact:8443").await);

    let url_review = fixture
        .moderation
        .observe(&Message::from_raw(message(102, SENDER, URL)), "fixture_gate_bot", NOW)
        .await
        .unwrap()
        .unwrap();
    let revision = fixture.db.latest_revision(CHAT, 102).await.unwrap().unwrap();
    assert_eq!(revision.destinations[0].kind, spam::DestKind::Url);
    assert_eq!(url_review.action, Action::Review);
    assert!(fixture.db.recent_actionable(CHAT, SENDER, 103, NOW).await.unwrap());

    let mut raw = contact_message(103, 51, 111, "Ada");
    raw["contact"]["vcard"] = json!(format!("NOTE:Help at {URL}"));
    fixture.dispatch("message", raw).await;
    let card = fixture
        .case_for(&Fixture::callback_data(&fixture.card(), ":confirm"))
        .await;
    assert_eq!((card.message_id, card.action.as_str()), (103, "review"));
    let revision = fixture.db.latest_revision(CHAT, 103).await.unwrap().unwrap();
    assert!(revision.destinations.is_empty());
    assert!(!card.reasons.iter().any(|reason| reason.code == "confirmed_dest"));

    // Older open reviews could contain the URL key with its port and path.
    let mut legacy_card = card;
    legacy_card.id = 0;
    legacy_card.message_id = 104;
    legacy_card.reasons.extend(
        url_review
            .case
            .reasons
            .into_iter()
            .filter(|r| r.code == "confirmed_dest"),
    );
    fixture.db.create_case(&legacy_card).await.unwrap();
    assert!(!fixture.db.recent_actionable(CHAT, 51, 105, NOW).await.unwrap());
}

#[tokio::test]
async fn enforce_mutes_members_and_only_deletes_lower_tier_channel_posts() {
    let fixture = Fixture::open("enforce", false).await;
    fixture.dispatch("message", message(101, SENDER, OFFER)).await;
    let mute = &fixture.calls("restrictChatMember")[0];
    assert_eq!(mute["user_id"], SENDER);
    assert_eq!(mute["until_date"], NOW + 86_400);
    assert_eq!(mute["permissions"]["can_send_messages"], false);
    assert_eq!(mute["use_independent_chat_permissions"], true);
    let mut channel_post = message(102, 136_817_688, OFFER);
    channel_post["sender_chat"] = json!({"id":CHANNEL,"type":"channel"});
    fixture.dispatch("message", channel_post).await;
    assert_eq!(fixture.calls("restrictChatMember").len(), 1);
    assert!(fixture.calls("banChatSenderChat").is_empty());
    assert_eq!(
        fixture
            .calls("deleteMessage")
            .iter()
            .map(|body| body["message_id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [101, 102]
    );
    let card = fixture.card();
    assert_eq!(card["chat_id"], CHAT);
    assert!(fixture.calls("sendRichMessage").is_empty());
    assert_eq!(card["parse_mode"], "HTML");
    assert_eq!(card["reply_parameters"]["message_id"], 102);
    assert!(!card["reply_markup"].to_string().contains(":mute"));
}

#[tokio::test]
async fn legit_card_restores_permissions_after_moderation_mute() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.dispatch("message", message(101, SENDER, OFFER)).await;
    let action = Fixture::callback_data(&fixture.card(), ":legit");
    let case = fixture.case_for(&action).await;
    assert_eq!(case.state, "muted");
    fixture
        .dispatch(
            "callback_query",
            callback(&action, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(fixture.case_for(&action).await.state, "legit");
    let restrictions = fixture.calls("restrictChatMember");
    assert_eq!(restrictions.len(), 2);
    assert_eq!(restrictions[1]["user_id"], SENDER);
    assert_eq!(restrictions[1]["permissions"]["can_send_messages"], true);
    assert!(restrictions[1]["until_date"].is_null());
}

#[tokio::test]
async fn moderation_card_reversal_preserves_probation_and_retries() {
    for undo in [false, true] {
        let fixture = Fixture::open("enforce", true).await;
        let prior = json!({
            "permissions":{"can_send_messages":true,"can_send_photos":true},
            "until_date":NOW+3600
        });
        fixture.api.restrictions.lock().unwrap().insert(SENDER, prior);
        fixture.dispatch("message", message(101, SENDER, OFFER)).await;
        let action = if undo {
            fixture.seed_confirmed().await;
            fixture.dispatch("message", message(102, SENDER, OFFER)).await;
            Fixture::callback_data(&fixture.card(), ":undo")
        } else {
            Fixture::callback_data(&fixture.card(), ":legit")
        };
        let case = fixture.case_for(&action).await;
        fixture
            .api
            .wire
            .push_result("restrictChatMember", Err(TgError::new(500, "fixture")));
        fixture
            .dispatch(
                "callback_query",
                callback(&action, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
            )
            .await;
        assert_eq!(
            fixture.case_for(&action).await.state,
            if undo { "undone" } else { "legit" }
        );
        let actions = fixture.db.due_permission_actions(NOW + 30).await.unwrap();
        assert!(
            actions
                .iter()
                .any(|action| action.kind == "moderation_restore" && action.attempts == 1)
        );
        fixture.clock.advance(Duration::from_secs(30));
        fixture.verifier.sweep_once().await.unwrap();
        assert!(fixture.db.due_permission_actions(NOW + 30).await.unwrap().is_empty());
        let applied = fixture.calls("restrictChatMember").pop().unwrap();
        assert_eq!(applied["permissions"]["can_send_messages"], true);
        assert_eq!(applied["permissions"]["can_send_photos"], true);
        assert_eq!(applied["permissions"]["can_add_web_page_previews"], false);
        assert_eq!(applied["until_date"], NOW + 3600);
    }
}

#[tokio::test]
async fn observer_skips_admins_own_bot_linked_forwards_and_pending_members() {
    let fixture = Fixture::open("enforce", false).await;
    fixture
        .db
        .create_session(NewSession {
            sid: "fixture-pending",
            kind: "direct",
            chat_id: CHAT,
            chat_title: "Test",
            user_id: SENDER,
            user_name: "Test",
            now: NOW,
            expires_at: NOW + 300,
            query_id: None,
            user_chat_id: None,
            restore_perms: None,
        })
        .await
        .unwrap();
    let mut anonymous = message(103, 1087968824, OFFER);
    anonymous["sender_chat"] = group(CHAT);
    let mut linked = message(104, 136_817_688, OFFER);
    linked["sender_chat"] = json!({"id":CHANNEL,"type":"channel"});
    linked["is_automatic_forward"] = json!(true);
    let mut basic = message(105, 61, OFFER);
    basic["chat"]["type"] = json!("group");
    let mut disallowed = message(106, 61, OFFER);
    disallowed["chat"]["id"] = json!(-100_234);
    for payload in [
        message(101, ADMIN, OFFER),
        message(102, BOT, OFFER),
        anonymous,
        linked,
        basic,
        disallowed,
        message(107, SENDER, OFFER),
    ] {
        fixture.dispatch("message", payload).await;
    }
    for id in 101..=107 {
        assert!(fixture.db.latest_revision(CHAT, id).await.unwrap().is_none());
    }
    assert!(fixture.calls("sendMessage").is_empty());
    assert!(fixture.calls("sendRichMessage").is_empty());
    assert!(fixture.calls("banChatMember").is_empty());
    let deleted = fixture.calls("deleteMessage");
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0]["message_id"], 107);
}

#[tokio::test]
async fn kick_unban_and_native_admin_ban_extend_and_retract_learning() {
    let fixture = Fixture::open("shadow", true).await;
    let bad = message(101, SENDER, OFFER);
    fixture.dispatch("message", bad.clone()).await;
    let mut command = message(102, ADMIN, "/kick");
    command["reply_to_message"] = bad;
    fixture.dispatch("message", command).await;
    assert!(fixture.db.confirmed_destination(CHAT, "fixture_deals_bot").await);
    assert!(fixture.db.latest_revision(CHAT, 102).await.unwrap().is_none());

    fixture.dispatch("message", message(103, ADMIN, "/unban 50")).await;
    assert!(!fixture.db.confirmed_destination(CHAT, "fixture_deals_bot").await);
    assert!(fixture.db.member_meta(CHAT, SENDER).await.unwrap().approved);

    fixture
        .dispatch("message", message(104, 51, "@native_fixture_bot"))
        .await;
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT),"from":user(ADMIN),"date":NOW,
                "old_chat_member":{"status":"member","user":user(51)},
                "new_chat_member":{"status":"kicked","user":user(51)}
            }),
        )
        .await;
    let prepared = spam::prepare(&Authored {
        text: "@native_fixture_bot".to_owned(),
        ..Authored::default()
    });
    let registry = fixture
        .db
        .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
        .await
        .unwrap();
    assert!(registry.provisional_destinations.contains("native_fixture_bot"));
}

#[tokio::test]
async fn two_member_kick_confirmations_remain_provisional_until_a_direct_admin_kick() {
    let fixture = Fixture::open("shadow", false).await;
    for (voter, sender, mid) in [(60, 70, 110), (61, 71, 120)] {
        fixture
            .db
            .record_join(CHAT, voter, NOW - 100 * 86_400, "join", None, "Member")
            .await
            .unwrap();
        fixture
            .db
            .record_join(CHAT, sender, NOW - 3_600, "join", None, "Sender")
            .await
            .unwrap();
        let post = message(mid, sender, "@shared_fixture_bot");
        fixture.dispatch("message", post.clone()).await;
        let mut command = message(mid + 1, voter, "/kick");
        command["reply_to_message"] = post;
        fixture.dispatch("message", command).await;
        let prompt = fixture.card();
        let data = prompt["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .unwrap();
        assert!(data.starts_with("k:c:"));
        fixture
            .dispatch("callback_query", callback(data, voter, CHAT, fixture.last_sent_id()))
            .await;
    }
    assert_eq!(fixture.calls("banChatMember").len(), 2);
    let prepared = spam::prepare(&Authored {
        text: "@shared_fixture_bot".to_owned(),
        ..Authored::default()
    });
    let registry = fixture
        .db
        .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
        .await
        .unwrap();
    assert!(registry.provisional_destinations.contains("shared_fixture_bot"));
    assert!(!registry.confirmed_destinations.contains("shared_fixture_bot"));

    let post = message(130, 72, "@shared_fixture_bot");
    fixture.dispatch("message", post.clone()).await;
    let mut command = message(131, ADMIN, "/kick");
    command["reply_to_message"] = post;
    fixture.dispatch("message", command).await;
    assert_eq!(fixture.calls("banChatMember").len(), 3);
    assert!(fixture.db.confirmed_destination(CHAT, "shared_fixture_bot").await);
}

#[tokio::test]
async fn anonymous_origin_kicks_still_ban_but_only_add_provisional_evidence() {
    let fixture = Fixture::open("shadow", false).await;
    fixture.api.wire.push_result(
        "getChatAdministrators",
        Ok(json!([{
            "status":"administrator","user":user(ADMIN),
            "is_anonymous":true,"can_restrict_members":true
        }])),
    );
    let mut channel_post = message(120, 136_817_688, "@anonymous_channel_fixture_bot");
    channel_post["sender_chat"] = json!({"id":CHANNEL,"type":"channel"});
    for (mid, post, handle) in [
        (
            111,
            message(110, SENDER, "@anonymous_user_fixture_bot"),
            "anonymous_user_fixture_bot",
        ),
        (121, channel_post, "anonymous_channel_fixture_bot"),
    ] {
        fixture.dispatch("message", post.clone()).await;
        let mut command = message(mid, 1087968824, "/kick");
        command["sender_chat"] = group(CHAT);
        command["reply_to_message"] = post;
        fixture.dispatch("message", command).await;
        let prepared = spam::prepare(&Authored {
            text: format!("@{handle}"),
            ..Authored::default()
        });
        let registry = fixture
            .db
            .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
            .await
            .unwrap();
        assert!(registry.provisional_destinations.contains(handle));
        assert!(!registry.confirmed_destinations.contains(handle));
    }
    assert_eq!(fixture.calls("banChatMember")[0]["user_id"], SENDER);
    assert_eq!(fixture.calls("banChatSenderChat")[0]["sender_chat_id"], CHANNEL);
}

#[tokio::test]
async fn native_ban_learning_rechecks_restriction_rights_after_revocation() {
    let fixture = Fixture::open("shadow", true).await;
    for (sender, id, handle, revoked) in [
        (60, 110, "authorized_fixture_bot", false),
        (61, 111, "title_only_fixture_bot", true),
    ] {
        if revoked {
            fixture.api.restrict_revoked.lock().unwrap().insert(ADMIN);
        }
        fixture
            .dispatch("message", message(id, sender, &format!("@{handle}")))
            .await;
        fixture
            .dispatch(
                "chat_member",
                json!({
                    "chat":group(CHAT),"from":user(ADMIN),"date":NOW,
                    "old_chat_member":{"status":"member","user":user(sender)},
                    "new_chat_member":{"status":"kicked","user":user(sender)}
                }),
            )
            .await;
        let prepared = spam::prepare(&Authored {
            text: format!("@{handle}"),
            ..Authored::default()
        });
        let registry = fixture
            .db
            .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
            .await
            .unwrap();
        assert_eq!(registry.provisional_destinations.contains(handle), !revoked);
    }
    let fresh_reads = fixture
        .calls("getChatMember")
        .iter()
        .filter(|body| body["chat_id"] == CHAT && body["user_id"] == ADMIN)
        .count();
    assert_eq!(fresh_reads, 2);
}

#[tokio::test]
async fn absent_account_bans_do_not_train_from_unanchored_message_history() {
    let fixture = Fixture::open("shadow", false).await;
    let handle = "absent_account_fixture_bot";
    let post = message(101, SENDER, &format!("@{handle}"));
    fixture.dispatch("message", post.clone()).await;
    fixture.api.left.lock().unwrap().insert(SENDER);
    let prepared = spam::prepare(&Authored {
        text: format!("@{handle}"),
        ..Authored::default()
    });
    for mid in [102, 103] {
        fixture
            .dispatch("message", message(mid, ADMIN, &format!("/kick {SENDER}")))
            .await;
        let registry = fixture
            .db
            .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
            .await
            .unwrap();
        assert!(!registry.confirmed_destinations.contains(handle));
        assert!(!registry.provisional_destinations.contains(handle));
    }
    for old_status in ["left", "administrator", "creator"] {
        fixture
            .dispatch(
                "chat_member",
                json!({
                    "chat":group(CHAT),"from":user(ADMIN),"date":NOW,
                    "old_chat_member":{"status":old_status,"user":user(SENDER)},
                    "new_chat_member":{"status":"kicked","user":user(SENDER)}
                }),
            )
            .await;
        let registry = fixture
            .db
            .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
            .await
            .unwrap();
        assert!(!registry.confirmed_destinations.contains(handle));
        assert!(!registry.provisional_destinations.contains(handle));
    }
    fixture
        .dispatch("message", reply_to(message(104, ADMIN, "/kick"), post))
        .await;
    assert!(fixture.db.confirmed_destination(CHAT, handle).await);
    assert_eq!(fixture.calls("banChatMember").len(), 3);
}

#[tokio::test]
async fn third_party_bot_bans_do_not_supply_human_registry_votes() {
    let fixture = Fixture::open("shadow", false).await;
    let handle = "native_vote_fixture_bot";
    fixture.api.admins.lock().unwrap().extend([11, 12, 13]);
    for (index, (actor, bot, confirmed)) in [
        (11, true, false),
        (12, true, false),
        (ADMIN, false, false),
        (13, false, true),
    ]
    .into_iter()
    .enumerate()
    {
        let sender = SENDER + index as i64;
        fixture
            .dispatch("message", message(101 + index as i64, sender, &format!("@{handle}")))
            .await;
        let mut actor = user(actor);
        actor["is_bot"] = json!(bot);
        fixture
            .dispatch(
                "chat_member",
                json!({
                    "chat":group(CHAT),"from":actor,"date":NOW,
                    "old_chat_member":{"status":"member","user":user(sender)},
                    "new_chat_member":{"status":"kicked","user":user(sender)}
                }),
            )
            .await;
        let prepared = spam::prepare(&Authored {
            text: format!("@{handle}"),
            ..Authored::default()
        });
        let registry = fixture
            .db
            .registry_snapshot(CHAT, &prepared, HashSet::new(), NOW, None)
            .await
            .unwrap();
        assert_eq!(registry.confirmed_destinations.contains(handle), confirmed);
        assert_eq!(registry.provisional_destinations.contains(handle), !bot && !confirmed);
    }
}

#[tokio::test]
async fn first_seen_records_joins_messages_and_edits_without_refreshing() {
    let fixture = Fixture::open("off", false).await;
    let join = json!({
        "chat":group(CHAT),"from":user(70),"date":NOW - 900,"via_join_request":true,
        "old_chat_member":{"status":"left","user":user(70)},
        "new_chat_member":{"status":"member","user":user(70)}
    });
    fixture.dispatch("chat_member", join.clone()).await;
    let mut post = message(101, 71, "First observation");
    post["date"] = json!(NOW - 600);
    fixture.dispatch("message", post).await;
    assert_eq!(fixture.db.member_meta(CHAT, 70).await.unwrap().first_seen, Some(NOW));
    assert_eq!(fixture.db.member_meta(CHAT, 71).await.unwrap().first_seen, Some(NOW));

    fixture.clock.advance(Duration::from_secs(601));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(601)).await;
    let mut edit = message(101, 71, "Later edited message");
    edit["edit_date"] = json!(NOW + 601);
    fixture.dispatch("edited_message", edit).await;
    fixture
        .dispatch("edited_message", message(102, 72, "First observed as an edit"))
        .await;
    fixture.dispatch("chat_member", join).await;
    tokio::time::resume();
    assert_eq!(fixture.db.member_meta(CHAT, 70).await.unwrap().first_seen, Some(NOW));
    assert_eq!(fixture.db.member_meta(CHAT, 71).await.unwrap().first_seen, Some(NOW));
    assert_eq!(
        fixture.db.member_meta(CHAT, 72).await.unwrap().first_seen,
        Some(NOW + 601)
    );
}
