mod control;
mod control_activity;
mod name_controls;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::UNIX_EPOCH;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::*;
use crate::bot::Dispatcher;
use crate::clock::TestClock;
use crate::gate::capd::{CapClient, CapConfig};
use crate::tg::TelegramApi;
use crate::tg::testing::FakeTelegram;
use crate::tg::update::Update;

const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;
const CHAT: i64 = -1001234;
const OFF: i64 = -1001235;
const USER: i64 = 42;
const ADMIN: i64 = 90;
const NAME: &str = "PrivateNameFixture";
const USERNAME: &str = "fixture_username_42";
const BIO: &str = "PrivateBioFixture 出售 @destination_abc";
const CHANNEL: &str = "PrivateChannelTitleFixture";
const AVATAR: &str = "PrivateUniquePhotoFixture";

struct Fixture {
    db: Db,
    settings: Arc<Settings>,
    clock: Arc<TestClock>,
    api: Arc<FakeTelegram>,
    bot: Bot,
    verifier: Arc<Verifier>,
    dispatch: Dispatcher,
}

impl Fixture {
    async fn open(path: &Path, capture: bool, limit: &str) -> Self {
        Self::with_api(path, capture, limit, "on", None).await
    }

    async fn with_api(
        path: &Path,
        capture: bool,
        limit: &str,
        signals: &str,
        purge_checks: Option<Arc<Mutex<Vec<i64>>>>,
    ) -> Self {
        let mut settings = Settings::from_pairs([
            ("BOT_TOKEN", "1:TEST"),
            ("CAP_ADMIN_KEY", "fake"),
            ("PUBLIC_BASE_URL", "https://gate.example.test"),
            ("MODERATION_MODE", "shadow"),
            ("MODERATION_MODE_OVERRIDES", "-1001235:off"),
            ("LEARNER_MODE", "on"),
            ("ACCOUNT_SCAN", "true"),
            ("OPENAI_API_KEY", "fake"),
            ("ADMIN_CHAT_ID", "-100999"),
            ("LEARNER_PROFILE_LOOKUPS_PER_HOUR", limit),
            ("LEARNER_PROFILE_SIGNALS", signals),
        ])
        .unwrap();
        settings.test_disable_feature_capture = !capture;
        let settings = Arc::new(settings);
        let clock = Arc::new(TestClock::new(UNIX_EPOCH + Duration::from_secs(NOW as u64)));
        let api = Arc::new(FakeTelegram::default());
        let transport: Arc<dyn TelegramApi> = match purge_checks {
            Some(seen) => Arc::new(WatchPurge {
                inner: api.clone(),
                path: path.to_owned(),
                seen,
            }),
            None => api.clone(),
        };
        let bot = Bot::new(transport, 1, "fixture_gate_bot");
        let db = Db::open(path).await.unwrap();
        let cap = Arc::new(
            CapClient::new(
                reqwest::Client::new(),
                CapConfig {
                    base_url: "http://127.0.0.1:1".to_owned(),
                    admin_key: "fake".to_owned(),
                    key_name: settings.cap_site_key_name.clone(),
                    public_origin: settings.public_origin().to_owned(),
                    hashwx_difficulty: settings.cap_hashwx_difficulty,
                    block_agents: settings.cap_block_agents.clone(),
                    behavior: settings.cap_behavior.clone(),
                    detect_automated_interactions: false,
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
        let dispatch = Dispatcher::new(
            verifier.clone(),
            bot.clone(),
            db.clone(),
            settings.clone(),
            clock.clone(),
        );
        Self {
            db,
            settings,
            clock,
            api,
            bot,
            verifier,
            dispatch,
        }
    }

    fn worker(&self, rate: u64) -> Worker {
        Worker {
            queue: Arc::default(),
            db: self.db.clone(),
            bot: self.bot.clone(),
            verifier: self.verifier.clone(),
            clock: self.clock.clone(),
            limit: Limit::new(rate, self.settings.learner_trusted_sample_per_day),
            settings: self.settings.clone(),
        }
    }
}

struct WatchPurge {
    inner: Arc<FakeTelegram>,
    path: PathBuf,
    seen: Arc<Mutex<Vec<i64>>>,
}

impl TelegramApi for WatchPurge {
    fn call_raw<'a>(
        &'a self,
        method: &'a str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
        Box::pin(async move {
            if method == "deleteMessages" {
                let conn = Connection::open(&self.path).unwrap();
                let frozen = conn
                    .query_row(
                        "SELECT frozen_at FROM learner_member_features
                    WHERE chat_id=? AND user_id=? AND outcome='admin_kick'",
                        [CHAT, USER],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap();
                self.seen.lock().unwrap().push(frozen);
            }
            self.inner.call_raw(method, body).await
        })
    }
}

fn person(id: i64) -> Value {
    json!({"id":id,"is_bot":false,"first_name":NAME,"username":USERNAME,"is_premium":true})
}

fn membership(chat: i64, user: i64, actor: i64, at: i64, old: &str, new: &str) -> Update {
    Update::from_raw(json!({"chat_member":{
        "chat":{"id":chat,"type":"supergroup"},"from":person(actor),"date":at,"via_join_request":true,
        "old_chat_member":{"status":old,"user":person(user)}, "new_chat_member":{"status":new,"user":person(user)}
    }}))
}

fn direct_join(chat: i64, user: i64, at: i64) -> Update {
    let mut raw = membership(chat, user, user, at, "left", "member").raw;
    raw["chat_member"]["via_join_request"] = json!(false);
    Update::from_raw(raw)
}

fn profile_results(api: &FakeTelegram) {
    api.push_result(
        "getChat",
        Ok(json!({"id":USER,"username":USERNAME,"first_name":NAME,"bio":BIO,
        "personal_chat":{"id":-100770,"title":CHANNEL,"username":"fixture_channel"}})),
    );
    api.push_result(
        "getUserProfilePhotos",
        Ok(json!({"total_count":2,"photos":[[
        {"file_unique_id":AVATAR,"file_id":"PrivateFileFixture","width":400,"height":400,"file_size":10},
        {"file_unique_id":"invalid","width":null},
        {"file_unique_id":"smaller","width":80,"height":80,"file_size":300}
    ], [{"file_unique_id":"another_avatar","width":800,"height":800}]]})),
    );
}

fn dump(path: &Path) -> BTreeMap<String, Vec<String>> {
    let conn = Connection::open(path).unwrap();
    let mut tables = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")
        .unwrap();
    tables
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|table| {
            let table = table.unwrap();
            let stmt = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
            let values = stmt
                .column_names()
                .map(|name| {
                    if table == "revisions" && name == "snapshot" {
                        // The legacy snapshot serializes an unordered HashSet into this one JSON array.
                        "quote(CASE WHEN json_type(snapshot,'$.allowlist')='array' THEN
                            json_set(snapshot,'$.allowlist',json((SELECT json_group_array(value)
                                FROM (SELECT value FROM json_each(snapshot,'$.allowlist') ORDER BY value))))
                            ELSE snapshot END)"
                            .to_owned()
                    } else {
                        format!("quote(\"{name}\")")
                    }
                })
                .collect::<Vec<_>>()
                .join("||'|'||");
            let mut stmt = conn
                .prepare(&format!("SELECT {values} FROM \"{table}\" ORDER BY 1"))
                .unwrap();
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            (table, rows)
        })
        .collect()
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Sequence {
    dump: BTreeMap<String, Vec<String>>,
    calls: Vec<(String, Value)>,
    logs: String,
}

async fn scripted_sequence(c1: bool) -> Sequence {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("capture.sqlite");
    let mut f = Fixture::open(&path, c1, "3600").await;
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || writer.clone())
        .finish();
    let _logs = tracing::subscriber::set_default(subscriber);
    let mut worker = f.worker(3600);
    f.dispatch = f.dispatch.with_profile_queue(worker.queue.clone());
    f.dispatch
        .dispatch(membership(CHAT, USER, USER, NOW - 30, "left", "member"))
        .await;
    f.dispatch
        .dispatch(Update::from_raw(json!({"message":{
            "chat":{"id":CHAT,"type":"supergroup"},"from":person(USER),"message_id":10,"date":NOW-10,
            "text":"看我主页 👆👆"
        }})))
        .await;
    f.dispatch
        .dispatch(Update::from_raw(json!({"edited_message":{
            "chat":{"id":CHAT,"type":"supergroup"},"from":person(USER),"message_id":10,
            "date":NOW-10,"edit_date":NOW-8,"text":"看簡介 👆👆"
        }})))
        .await;
    profile_results(&f.api);
    if let Some(request) = worker.queue.pop() {
        assert!(c1);
        worker.fetch(request).await;
    } else {
        assert!(!c1);
    }
    let ad = json!({"chat":{"id":CHAT,"type":"supergroup"},"from":person(USER),"message_id":11,"date":NOW-3,
        "text":"出售低價帳號 API Key 現貨供應 秒發包換 有需要的私信我 @spam_fixturezz"});
    f.dispatch
        .dispatch(Update::from_raw(json!({"message":ad.clone()})))
        .await;
    f.api.push_result(
        "getChatMember",
        Ok(json!({"status":"administrator","can_restrict_members":true,"user":person(ADMIN)})),
    );
    f.dispatch
        .dispatch(Update::from_raw(json!({"message":{
            "chat":{"id":CHAT,"type":"supergroup"},"from":person(ADMIN),"message_id":12,"date":NOW,
            "text":"/kick","reply_to_message":ad
        }})))
        .await;
    f.api.push_result(
        "getChatMember",
        Ok(json!({"status":"administrator","can_restrict_members":true,"user":person(ADMIN)})),
    );
    f.dispatch
        .dispatch(membership(CHAT, USER, ADMIN, NOW, "member", "kicked"))
        .await;
    let trusted = USER + 1;
    Connection::open(&path)
        .unwrap()
        .execute(
            "INSERT INTO member_meta(chat_id,user_id,approved,last_clean_at) VALUES(?1,?2,1,?3)",
            params![CHAT, trusted, NOW - 1],
        )
        .unwrap();
    worker.queue.sample(&f.db, f.settings.clone(), NOW).await.unwrap();
    while let Some(request) = worker.queue.pop() {
        if request.kind.is_sample() {
            assert!(c1);
            assert_eq!(request.user, trusted);
            worker.fetch(request).await;
        }
    }
    assert_eq!(f.db.profile_lookup_counts(NOW).await.unwrap().1, i64::from(c1));
    if c1 {
        let check = Connection::open(&path).unwrap();
        let key: Vec<u8> = check
            .query_row(
                "SELECT secret FROM learner_feature_chat_keys WHERE chat_id=?",
                [CHAT],
                |r| r.get(0),
            )
            .unwrap();
        let got: (String, String, String, String, i64, i64, i64, i64, String, String) = check
            .query_row(
                "SELECT outcome,avatar_hmac,bio_hmac,photo_bucket,bio_flags,pchat_flags,msg_flags,min_edit_age_bkt,
                    name_script,dest_hmacs FROM learner_member_features WHERE chat_id=? AND user_id=?",
                [CHAT, USER],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            got,
            (
                "admin_kick".into(),
                hashed(&key, b"avatar", AVATAR),
                hashed(&key, b"bio", BIO),
                "2+".into(),
                7,
                1,
                48,
                1,
                "latin_only".into(),
                hashed(&key, b"dest", "destination_abc")
            )
        );
    }
    let calls = f.api.calls();
    f.verifier.cancel_background().await;
    f.db.close().await.unwrap();
    let captured_logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    Sequence {
        dump: dump(&path),
        calls,
        logs: captured_logs,
    }
}

#[tokio::test]
async fn c1_capture_is_private_and_differentially_invisible() {
    let with = scripted_sequence(true).await;
    let without = scripted_sequence(false).await;
    for table in ["member_meta", "cases", "revisions", "destinations", "learner_examples"] {
        assert!(!with.dump[table].is_empty(), "{table}");
    }
    for (table, rows) in &with.dump {
        if matches!(
            table.as_str(),
            "learner_feature_chat_keys"
                | "learner_member_features"
                | "learner_control_activity"
                | "learner_profile_lookups"
                | "learner_feature_removals"
        ) {
            assert!(!rows.is_empty());
            for value in [NAME, USERNAME, BIO, CHANNEL, AVATAR, "PrivateFileFixture"] {
                assert!(rows.iter().all(|row| !row.contains(value)), "{table}");
            }
        } else {
            assert_eq!(rows, &without.dump[table], "{table}");
        }
        for value in [BIO, CHANNEL, AVATAR, "PrivateFileFixture"] {
            assert!(rows.iter().all(|row| !row.contains(value)), "{table}");
        }
    }
    assert!(
        with.dump["members"]
            .iter()
            .any(|row| row.contains(NAME) && row.contains(USERNAME))
    );
    for value in [NAME, USERNAME, BIO, CHANNEL, AVATAR, "PrivateFileFixture"] {
        assert!(!with.logs.contains(value));
    }
    let mut calls = with.calls;
    for user in [USER, USER + 1] {
        // Remove exactly the profile worker's three calls, leaving every moderation
        // lookup in order even when it checks the same user later.
        let start = calls
            .windows(3)
            .position(|seq| {
                seq[0].0 == "getChatMember"
                    && seq[0].1["user_id"] == user
                    && seq[1].0 == "getChat"
                    && seq[1].1["chat_id"] == user
                    && seq[2].0 == "getUserProfilePhotos"
                    && seq[2].1["user_id"] == user
            })
            .expect("expected profile worker membership check and profile lookups");
        calls.drain(start..start + 3);
    }
    assert_eq!(calls, without.calls);
}

#[tokio::test]
async fn c1_named_reply_kick_freezes_before_purge_and_failed_ban_does_not_freeze() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("purge.sqlite");
    let frozen = Arc::new(Mutex::new(Vec::new()));
    let f = Fixture::with_api(&path, true, "0", "on", Some(frozen.clone())).await;
    assert!(
        launch(
            f.settings.clone(),
            f.db.clone(),
            f.bot.clone(),
            f.verifier.clone(),
            f.clock.clone()
        )
        .is_none()
    );
    f.dispatch
        .dispatch(membership(CHAT, USER, USER, NOW - 10, "left", "member"))
        .await;
    let reply = json!({"message_id":42,"date":NOW-5,"from":person(USER),"chat":{"id":CHAT,"type":"supergroup"},"text":"normal"});
    f.dispatch
        .dispatch(Update::from_raw(json!({"message":reply.clone()})))
        .await;
    f.api.push_result("banChatMember", Ok(json!(false)));
    for command_id in [43, 44] {
        f.api.push_result(
            "getChatMember",
            Ok(json!({"status":"administrator","can_restrict_members":true,"user":person(ADMIN)})),
        );
        f.dispatch
            .dispatch(Update::from_raw(json!({"message":{
                "message_id":command_id,"date":NOW,"chat":{"id":CHAT,"type":"supergroup"},"from":person(ADMIN),
                "text":"/kick","entities":[{"type":"bot_command","offset":0,"length":5}],"reply_to_message":reply
            }})))
            .await;
        if command_id == 43 {
            let conn = Connection::open(&path).unwrap();
            let stored = conn
                .query_row(
                    "SELECT frozen_at,outcome FROM learner_member_features WHERE chat_id=? AND user_id=?",
                    [CHAT, USER],
                    |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, String>(1)?)),
                )
                .unwrap();
            assert_eq!(stored, (None, "none".into()));
            assert!(frozen.lock().unwrap().is_empty());
        }
        f.clock.advance(Duration::from_secs(5));
    }
    assert_eq!(*frozen.lock().unwrap(), [NOW + 5]);
    f.verifier.cancel_background().await;
}

fn identity() -> Identity {
    Identity::from(&User::from_raw(person(USER)))
}

#[tokio::test]
async fn c1_gate_prompt_admin_kick_fetches_profile() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("gate-prompt-profile.sqlite");
    let mut f = Fixture::open(&path, true, "3600").await;
    let (queue, worker) = launch(
        f.settings.clone(),
        f.db.clone(),
        f.bot.clone(),
        f.verifier.clone(),
        f.clock.clone(),
    )
    .unwrap();
    f.dispatch = f.dispatch.with_profile_queue(queue);
    f.dispatch
        .dispatch(Update::from_raw(json!({"chat_member":{
            "chat":{"id":CHAT,"type":"supergroup"},"from":person(USER),"date":NOW-10,
            "old_chat_member":{"status":"left","user":person(USER)},
            "new_chat_member":{"status":"member","user":person(USER)}
        }})))
        .await;
    let session = f.db.active_session(CHAT, USER).await.unwrap().unwrap();
    assert_eq!(session.kind, "direct");
    assert!(session.prompt_message_id.is_some());
    f.api.push_result(
        "getChatMember",
        Ok(json!({"status":"administrator","can_restrict_members":true,"user":person(ADMIN)})),
    );
    f.api
        .push_result("getChatMember", Ok(json!({"status":"member","user":person(USER)})));
    profile_results(&f.api);
    profile_results(&f.api);
    f.dispatch
        .dispatch(Update::from_raw(json!({"callback_query":{
            "id":"gate-button","from":person(ADMIN),"data":format!("g:k:{}", session.sid)
        }})))
        .await;

    let conn = Connection::open(&path).unwrap();
    let read_features = || {
        conn.query_row(
            "SELECT outcome,profile_fetched_at,bio_hmac,avatar_hmac FROM learner_member_features
             WHERE chat_id=? AND user_id=?",
            [CHAT, USER],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .unwrap()
    };
    let outcome = read_features().0;
    let fetched = timeout(Duration::from_secs(2), async {
        loop {
            let features = read_features();
            if features.1.is_some() {
                break features;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    f.verifier.cancel_background().await;
    assert_eq!(outcome, "admin_kick");
    let (_, fetched_at, bio, avatar) = fetched.expect("gate kick should trigger a profile lookup");
    assert_eq!(fetched_at, Some(NOW));
    assert!(bio.is_some_and(|hash| !hash.is_empty()));
    assert!(avatar.is_some_and(|hash| !hash.is_empty()));
    assert_eq!(f.db.profile_lookup_counts(NOW).await.unwrap().0, [0, 0, 1, 0]);
}

#[tokio::test]
async fn join_burst_leaves_same_hour_capacity_for_gate_removal_lookup() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("gate-removal-reserve.sqlite");
    let mut f = Fixture::open(&path, true, "6").await;
    let mut worker = f.worker(6);
    worker.queue = f.verifier.profile_lookup_queue();
    f.dispatch = f.dispatch.with_profile_queue(worker.queue.clone());
    tokio::time::pause();
    let start = Instant::now();
    for user in USER..USER + 5 {
        f.dispatch.dispatch(direct_join(CHAT, user, NOW - 10)).await;
    }
    let session = f.db.active_session(CHAT, USER).await.unwrap().unwrap();
    assert!(session.prompt_message_id.is_some());
    f.api.push_result(
        "getChatMember",
        Ok(json!({"status":"administrator","can_restrict_members":true,"user":person(ADMIN)})),
    );
    f.api
        .push_result("getChatMember", Ok(json!({"status":"member","user":person(USER)})));
    f.dispatch
        .dispatch(Update::from_raw(json!({"callback_query":{
            "id":"gate-button","from":person(ADMIN),"data":format!("g:k:{}", session.sid)
        }})))
        .await;

    for user in USER..USER + 4 {
        let QueueStep::Fetch(request) = worker.next_request() else {
            panic!("join lookup should have capacity");
        };
        assert_eq!((request.kind, request.user), (LookupKind::Join, user));
        profile_results(&f.api);
        worker.fetch(request).await;
        tokio::time::advance(Duration::from_secs(600)).await;
        f.clock.advance(Duration::from_secs(600));
    }

    let QueueStep::Fetch(request) = worker.next_request() else {
        panic!("outcome lookup should have reserved capacity");
    };
    assert_eq!((request.kind, request.user), (LookupKind::Outcome, USER));
    assert_eq!(worker.queue.join_dropped(), 1);
    profile_results(&f.api);
    worker.fetch(request).await;
    assert!(Instant::now() - start < Duration::from_secs(3600));
    let sql = Connection::open(path).unwrap();
    assert!(
        sql.query_row(
            "SELECT profile_fetch_kind IS 'outcome' AND bio_flags IS NOT NULL AND avatar_hmac IS NOT NULL
            FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
            params![CHAT, USER],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    );
    assert!(
        sql.query_row(
            "SELECT join_profile_claimed_at IS NULL AND join_profile_fetched_at IS NULL
            FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
            params![CHAT, USER + 4],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    );
}

#[tokio::test]
async fn direct_join_profile_fetch_precedes_ordinary_lookup_and_exhaustion_preserves_gate() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("direct-lookup.sqlite");
    let mut f = Fixture::open(&path, true, "1").await;
    let mut worker = f.worker(1);
    f.dispatch = f.dispatch.with_profile_queue(worker.queue.clone());
    worker.queue.push(Request {
        chat: CHAT,
        user: 50,
        episode: 1,
        kind: LookupKind::FirstPost,
    });
    f.dispatch.dispatch(direct_join(CHAT, USER, NOW - 10)).await;
    let session = f.db.active_session(CHAT, USER).await.unwrap().unwrap();
    assert!(session.prompt_message_id.is_some());
    assert_eq!(
        f.api.calls().iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
        ["restrictChatMember", "sendMessage"]
    );

    let QueueStep::Fetch(join) = worker.next_request() else {
        panic!("join lookup is ready")
    };
    assert_eq!(
        (join.user, join.kind, join.kind.name()),
        (USER, LookupKind::Join, "join")
    );
    profile_results(&f.api);
    worker.fetch(join).await;
    let key = f.db.feature_key(CHAT, NOW, [0; 32]).await.unwrap();
    let sql = Connection::open(path).unwrap();
    let facts = sql
        .query_row(
            "SELECT direct_gate_at,join_profile_claimed_at,join_profile_fetched_at,join_avatar_hmac,join_bio_flags,
                join_pchat_flags,profile_fetch_kind IS NULL AND avatar_hmac IS NULL
                    AND profile_claimed_at IS NULL AND profile_fetched_at IS NULL
                FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
            params![CHAT, USER],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .unwrap();
    let avatar = hashed(&key, b"avatar", AVATAR);
    assert_eq!(
        facts,
        (
            NOW - 10,
            NOW,
            NOW,
            avatar,
            HAS_BIO | BIO_DEST | BIO_AD,
            HAS_CHANNEL,
            true
        )
    );

    let dropped_user = USER + 1;
    f.dispatch.dispatch(direct_join(CHAT, dropped_user, NOW)).await;
    assert!(matches!(worker.next_request(), QueueStep::WaitUntil(_)));
    assert_eq!(worker.queue.dropped(), 0);
    assert_eq!(worker.queue.join_dropped(), 1);
    let second = f.db.active_session(CHAT, dropped_user).await.unwrap().unwrap();
    assert!(second.prompt_message_id.is_some());
    let unknown: bool = sql
        .query_row(
            "SELECT join_profile_fetched_at IS NULL AND join_avatar_hmac IS NULL AND join_bio_flags IS NULL
            AND join_pchat_flags IS NULL AND join_profile_claimed_at IS NULL
        FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
            params![CHAT, dropped_user],
            |r| r.get(0),
        )
        .unwrap();
    assert!(unknown);
    assert_eq!(
        f.api.calls().iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
        [
            "restrictChatMember",
            "sendMessage",
            "getChat",
            "getUserProfilePhotos",
            "restrictChatMember",
            "sendMessage"
        ]
    );

    sql.execute(
        "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at)
        VALUES('legacy','direct',?1,44,'passed',?4,?4),
              ('duplicate','direct',?2,42,'passed',?4,?4),
              ('disabled','direct',?3,45,'passed',?4,?4),
              ('request','classic',?1,46,'passed',?4,?4),
              ('older','direct',?1,47,'passed',?5,?5)",
        params![CHAT, CHAT - 7, OFF, NOW - 60, NOW - 30 * DAY - 1],
    )
    .unwrap();
    assert_eq!(
        f.db.learner_join_profile_accounts(f.settings.clone(), NOW)
            .await
            .unwrap(),
        [1, 3]
    );
}

#[tokio::test]
async fn join_profile_and_ordinary_profile_lookups_store_independent_facts() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("independent-join-lookup.sqlite");
    let f = Fixture::open(&path, true, "180").await;
    let sql = Connection::open(path).unwrap();
    let mut worker = f.worker(180);
    let key = f.db.feature_key(CHAT, NOW, [71; 32]).await.unwrap();
    const JOIN_BIO: &str = "Contact @destination_abc";
    const NEW_BIO: &str = "Updated ordinary profile";

    for (user, join_first, kind) in [
        (USER, true, LookupKind::Pointer),
        (USER + 1, true, LookupKind::Outcome),
        (USER + 2, false, LookupKind::Pointer),
    ] {
        join(&f.db, user, NOW - 30, false).await;
        let join =
            f.db.record_direct_gate(CHAT, user, NOW - 30, false, Some(NOW))
                .await
                .unwrap()
                .unwrap();
        if join_first {
            f.api.push_result("getChat", Ok(json!({"id":user,"bio":JOIN_BIO})));
            worker.fetch(join).await;
        }
        let ordinary = if kind == LookupKind::Outcome {
            event(&f.db, user, NOW - 5, Event::Outcome("admin_kick")).await.unwrap()
        } else {
            post(&f.db, user, NOW - 15, 0, None).await.unwrap();
            post(&f.db, user, NOW - 10, POINTER, None).await.unwrap()
        };
        assert_eq!(ordinary.kind, kind);
        f.api.push_result("getChat", Ok(json!({"id":user,"bio":NEW_BIO})));
        worker.fetch(ordinary).await;
        if !join_first {
            f.api.push_result("getChat", Ok(json!({"id":user,"bio":JOIN_BIO})));
            worker.fetch(join).await;
        }

        let facts = sql
            .query_row(
                "SELECT join_bio_flags,bio_flags,bio_hmac,profile_fetch_kind,
                join_profile_claimed_at=profile_claimed_at AND join_profile_fetched_at=profile_fetched_at
            FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
                params![CHAT, user],
                |r| {
                    Ok((
                        r.get::<_, u8>(0)?,
                        r.get::<_, u8>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, bool>(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            facts,
            (
                HAS_BIO | BIO_DEST,
                HAS_BIO,
                hashed(&key, b"bio", NEW_BIO),
                kind.name().into(),
                true
            )
        );
    }
    let join_attempts = sql
        .query_row(
            "SELECT count(*) FROM learner_profile_lookups WHERE kind='join' AND attempted_at=?1",
            [NOW],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(join_attempts, 3);
    assert_eq!(f.db.profile_lookup_counts(NOW).await.unwrap(), ([0, 2, 1, 0], 0));
}

#[tokio::test]
async fn partial_join_profile_keeps_known_bio_without_marking_lookup_complete() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("partial-join-lookup.sqlite");
    let mut f = Fixture::open(&path, true, "60").await;
    let mut worker = f.worker(60);
    f.dispatch = f.dispatch.with_profile_queue(worker.queue.clone());
    f.dispatch.dispatch(direct_join(CHAT, USER, NOW)).await;
    f.api
        .push_result("getUserProfilePhotos", Err(TgError::new(500, "test error")));
    profile_results(&f.api);
    let request = worker.queue.pop().unwrap();
    worker.fetch(request).await;

    let sql = Connection::open(path).unwrap();
    let facts = sql
        .query_row(
            "SELECT join_profile_fetched_at,join_photo_bucket,join_bio_flags,join_pchat_flags
                FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
            params![CHAT, USER],
            |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, u8>(2)?,
                    r.get::<_, u8>(3)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(facts, (None, None, HAS_BIO | BIO_DEST | BIO_AD, HAS_CHANNEL));
    assert_eq!(
        f.db.learner_join_profile_accounts(f.settings.clone(), NOW)
            .await
            .unwrap(),
        [0, 1]
    );
}

#[tokio::test]
async fn raid_profile_queue_samples_only_modulo_five_and_caps_each_chat_minute() {
    let f = Fixture::open(Path::new(":memory:"), true, "60").await;
    let worker = f.worker(60);
    let dispatch = f.dispatch.with_profile_queue(worker.queue.clone());
    let other = CHAT - 7;
    f.verifier.raid_on(CHAT).await.unwrap();
    f.verifier.raid_on(other).await.unwrap();
    for id in (1000..=1060).step_by(5).chain([1001]) {
        dispatch.dispatch(direct_join(CHAT, id, NOW)).await;
    }
    dispatch.dispatch(direct_join(other, 1060, NOW)).await;
    f.clock.advance(Duration::from_secs(60));
    dispatch.dispatch(direct_join(CHAT, 1065, NOW + 60)).await;

    let mut expected = (1000..1060).step_by(5).map(|user| (CHAT, user)).collect::<Vec<_>>();
    expected.extend([(other, 1060), (CHAT, 1065)]);
    let mut requests = Vec::new();
    while let Some(request) = worker.queue.pop() {
        assert_eq!(request.kind, LookupKind::Join);
        requests.push((request.chat, request.user));
        assert!(f.db.claim_profile(request, NOW + 60, false).await.unwrap().is_some());
    }
    assert_eq!(requests, expected);
    let calls = f.api.calls();
    assert_eq!(calls.iter().filter(|(name, _)| name == "banChatMember").count(), 16);
    assert!(calls.iter().all(|(name, _)| name != "restrictChatMember"));
    assert!(calls.iter().all(|(name, _)| name != "getChat"));
    assert_eq!(
        f.db.learner_join_profile_accounts(f.settings.clone(), NOW + 60)
            .await
            .unwrap(),
        [0, 0]
    );
}

#[tokio::test]
async fn raid_profile_queue_respects_the_minute_cap_after_reopening() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("raid-lookup.sqlite");
    {
        let fixture = Fixture::open(&path, true, "60").await;
        let queue = Arc::new(ProfileQueue::default());
        let dispatch = fixture.dispatch.with_profile_queue(queue.clone());
        fixture.verifier.raid_on(CHAT).await.unwrap();
        for user in (1000..1060).step_by(5) {
            dispatch.dispatch(direct_join(CHAT, user, NOW)).await;
        }
        assert_eq!(std::iter::from_fn(|| queue.pop()).count(), 12);
        fixture.db.close().await.unwrap();
    }
    let fixture = Fixture::open(&path, true, "60").await;
    let queue = Arc::new(ProfileQueue::default());
    let dispatch = fixture.dispatch.with_profile_queue(queue.clone());
    fixture.clock.advance(Duration::from_secs(59));
    dispatch.dispatch(direct_join(CHAT, 1060, NOW + 59)).await;
    assert!(queue.pop().is_none());
    fixture.clock.advance(Duration::from_secs(1));
    dispatch.dispatch(direct_join(CHAT, 1065, NOW + 60)).await;
    assert_eq!(queue.pop().unwrap().user, 1065);
}

#[tokio::test]
async fn trusted_sample_persists_member_identity_when_profile_calls_fail() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("trusted-identity.sqlite");
    let f = Fixture::open(&path, true, "180").await;
    let user = f.settings.learner_new_account_id_cutoff + 1;
    join(&f.db, user, NOW - 10, false).await;
    let prior_join =
        f.db.record_direct_gate(CHAT, user, NOW - 10, false, Some(NOW))
            .await
            .unwrap()
            .unwrap();
    f.worker(180).fetch(prior_join).await;
    let sql = Connection::open(path).unwrap();
    sql.execute(
        "INSERT INTO member_meta(chat_id,user_id,approved,last_clean_at) VALUES(?1,?2,1,?3)",
        params![CHAT, user, NOW - 1],
    )
    .unwrap();
    let mut worker = f.worker(180);
    worker.queue.sample(&f.db, f.settings.clone(), NOW).await.unwrap();
    f.api.push_result(
        "getChatMember",
        Ok(json!({"status":"member","user":{"id":user,"first_name":"𝒜lice","is_premium":true}})),
    );
    f.api
        .push_result("getChat", Err(TgError::new(500, "test profile error")));
    f.api
        .push_result("getUserProfilePhotos", Err(TgError::new(500, "test photos error")));
    let QueueStep::Fetch(sample) = worker.next_request() else {
        panic!("trusted sample is ready")
    };
    worker.fetch(sample).await;
    let identity = sql
        .query_row(
            "SELECT name_script,is_premium,name_styled,has_username,is_new_account,profile_sampled_at,
                avatar_hmac IS NULL AND bio_flags IS NULL AND pchat_flags IS NULL
         FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
            params![CHAT, user],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        identity,
        (String::from("styled_latin"), true, true, false, true, NOW, true)
    );
    assert_eq!(
        f.api.calls().iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
        [
            "getChat",
            "getUserProfilePhotos",
            "getChatMember",
            "getChat",
            "getUserProfilePhotos"
        ]
    );
}

#[tokio::test]
async fn trusted_sample_releases_its_claim_when_either_profile_read_starts_backoff() {
    for method in ["getChat", "getUserProfilePhotos"] {
        let temp = tempfile::tempdir_in("target").unwrap();
        let path = temp.path().join("claimed-sample-backoff.sqlite");
        let mut f = Fixture::open(&path, true, "2").await;
        let mut join_worker = f.worker(2);
        f.dispatch = f.dispatch.with_profile_queue(join_worker.queue.clone());
        f.dispatch.dispatch(direct_join(CHAT, USER, NOW - 60)).await;
        let join = join_worker.queue.pop().unwrap();
        join_worker.fetch(join).await;

        let old = NOW - 31 * DAY;
        let key = f.db.feature_key(CHAT, NOW, [0; 32]).await.unwrap();
        let sql = Connection::open(path).unwrap();
        sql.execute(
            "UPDATE learner_member_features SET profile_claimed_at=?3,profile_sampled_at=?3,
                profile_fetched_at=?3,profile_fetch_kind='sample' WHERE chat_id=?1 AND user_id=?2",
            params![CHAT, USER, old],
        )
        .unwrap();
        sql.execute(
            "INSERT INTO learner_profile_lookups VALUES(?1,?2,'sample')",
            params![hashed(&key, b"profile-member", &USER.to_string()), old],
        )
        .unwrap();
        sql.execute(
            "UPDATE member_meta SET approved=1,last_clean_at=?3 WHERE chat_id=?1 AND user_id=?2",
            params![CHAT, USER, NOW - 1],
        )
        .unwrap();

        let mut worker = f.worker(2);
        worker.queue.sample(&f.db, f.settings.clone(), NOW).await.unwrap();
        let QueueStep::Fetch(sample) = worker.next_request() else {
            panic!("sample should be ready for {method}");
        };
        f.api.push_result(
            "getChatMember",
            Ok(json!({"status":"member","user":{"id":USER,"first_name":"Other"}})),
        );
        if method == "getUserProfilePhotos" {
            f.api
                .push_result("getChat", Ok(json!({"id":USER,"bio":"New but incomplete sample"})));
        }
        f.api
            .push_result(method, Err(TgError::new(429, "test backoff after claim")));
        worker.fetch(sample).await;

        let facts = sql
            .query_row(
                "SELECT profile_claimed_at,profile_sampled_at,profile_fetched_at,identity_at,bio_flags IS NULL
             FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
                params![CHAT, USER],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, bool>(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(facts, (old, old, old, NOW - 60, true), "{method}");
        let attempts = sql
            .prepare("SELECT kind,attempted_at FROM learner_profile_lookups ORDER BY attempted_at")
            .unwrap()
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(attempts, [("sample".into(), old), ("join".into(), NOW)], "{method}");
        let now = Instant::now();
        assert!(worker.limit.pause > now, "{method}");
        assert!(
            worker.limit.capacity_at(now, sample.kind).is_some_and(|at| at > now),
            "{method}"
        );
        assert!(
            f.db.claim_profile(sample, NOW, true).await.unwrap().is_some(),
            "{method}"
        );
    }
}

#[tokio::test]
async fn slow_successful_trusted_membership_check_does_not_claim_profile_during_backoff() {
    struct SlowMembership(Arc<FakeTelegram>);
    impl TelegramApi for SlowMembership {
        fn call_raw<'a>(
            &'a self,
            method: &'a str,
            body: Value,
        ) -> Pin<Box<dyn Future<Output = Result<Value, TgError>> + Send + 'a>> {
            Box::pin(async move {
                if method == "getChatMember" {
                    sleep(Duration::from_secs(6)).await;
                }
                self.0.call_raw(method, body).await
            })
        }
    }

    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("trusted-backoff.sqlite");
    let f = Fixture::open(&path, true, "180").await;
    let sql = Connection::open(path).unwrap();
    sql.execute(
        "INSERT INTO member_meta(chat_id,user_id,approved,last_clean_at) VALUES(?1,?2,1,?3)",
        params![CHAT, USER, NOW - 1],
    )
    .unwrap();
    let mut worker = f.worker(180);
    worker.bot = Bot::new(Arc::new(SlowMembership(f.api.clone())), 1, "fixture_gate_bot");
    worker.queue.sample(&f.db, f.settings.clone(), NOW).await.unwrap();
    let request = worker.queue.pop().unwrap();
    tokio::time::pause();
    worker.fetch(request).await;

    let untouched = sql
        .query_row(
            "SELECT profile_claimed_at IS NULL AND profile_sampled_at IS NULL AND identity_at IS NULL
         FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
            params![CHAT, USER],
            |row| row.get::<_, bool>(0),
        )
        .unwrap();
    assert!(untouched);
    assert!(worker.limit.pause > Instant::now());
    assert!(f.db.claim_profile(request, NOW, false).await.unwrap().is_some());
    assert_eq!(f.db.profile_lookup_counts(NOW).await.unwrap(), ([0; 4], 0));
    assert_eq!(
        f.api.calls().iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
        ["getChatMember"]
    );
}

#[tokio::test]
async fn c1_join_request_private_start_and_pass_share_one_episode() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("join-request.sqlite");
    let f = Fixture::open(&path, true, "60").await;
    f.dispatch
        .dispatch(Update::from_raw(json!({"chat_join_request":{
            "chat":{"id":CHAT,"type":"supergroup"},"from":person(USER),"user_chat_id":USER,"date":NOW-20,
            "bio":"earlier bio"
        }})))
        .await;
    let session = f.db.active_session(CHAT, USER).await.unwrap().unwrap();
    let conn = Connection::open(&path).unwrap();
    let key: Vec<u8> = conn
        .query_row("SELECT secret FROM learner_feature_chat_keys", [], |r| r.get(0))
        .unwrap();
    let expected = hashed(&key, b"bio", "earlier bio");
    assert_eq!(
        conn.query_row("SELECT joined_at,join_bio_hmac FROM learner_member_features", [], |r| {
            Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, String>(1)?))
        })
        .unwrap(),
        (None, expected.clone())
    );
    f.api.push_result("getChat", Ok(json!({"id":USER,"bio":BIO})));
    f.verifier
        .private_start(&session.sid, &User::from_raw(person(USER)), USER)
        .await
        .unwrap();
    assert_eq!(
        f.api.calls().iter().filter(|(method, _)| method == "getChat").count(),
        1
    );
    assert!(!f.api.calls().iter().any(|(method, _)| method == "getUserProfilePhotos"));
    assert!(f.verifier.finalize_pass(&session, None, None).await.unwrap());
    f.dispatch
        .dispatch(membership(CHAT, USER, USER, NOW, "left", "member"))
        .await;
    let req = post(&f.db, USER, NOW, POINTER, None).await.unwrap();
    profile_results(&f.api);
    f.worker(60).fetch(req).await;
    assert_eq!(
        conn.query_row(
            "SELECT count(*),requested_at,joined_at,verified,join_bio_hmac,bio_changed_since_join
        FROM learner_member_features",
            [],
            |r| Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, bool>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, bool>(5)?
            ))
        )
        .unwrap(),
        (1, NOW - 20, NOW, true, expected, true)
    );
}

async fn event(db: &Db, user: i64, at: i64, event: Event) -> Option<Request> {
    db.feature_event(
        CHAT,
        user,
        at,
        event,
        true,
        crate::feature_rules::DEFAULT_NEW_ACCOUNT_ID_CUTOFF,
    )
    .await
    .unwrap()
}

async fn join(db: &Db, user: i64, at: i64, admin: bool) {
    event(
        db,
        user,
        at,
        Event::Join {
            identity: identity(),
            admin,
        },
    )
    .await;
}

async fn post(db: &Db, user: i64, at: i64, flags: u8, edit_age: Option<i64>) -> Option<Request> {
    event(
        db,
        user,
        at,
        Event::Post {
            identity: identity(),
            behaviour: Behaviour {
                post_at: at,
                control_post: None,
                credited: false,
                edit_age,
                flags,
                pointer: flags & POINTER != 0,
                flagged: false,
                silent: true,
            },
        },
    )
    .await
}

#[tokio::test]
async fn c1_episodes_first_outcome_freeze_reversal_and_retention() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("episodes.sqlite");
    let db = Db::open(&path).await.unwrap();
    let req = post(&db, USER, NOW - 50, POINTER, None).await.unwrap();
    join(&db, USER, NOW - 60, false).await; // the first message reached SQLite before its join
    event(&db, USER, NOW - 48, Event::Verified).await;
    assert_eq!(req.kind, LookupKind::FirstPost);
    assert!(db.claim_profile(req, NOW - 40, true).await.unwrap().is_some());
    event(
        &db,
        USER,
        NOW - 38,
        Event::Leave {
            kind: "left",
            detail: "voluntary",
            admin: false,
        },
    )
    .await;
    event(&db, USER, NOW - 30, Event::Action { freeze: true }).await;
    post(&db, USER, NOW - 39, EMOJI_TAIL, Some(1)).await;
    event(&db, USER, NOW - 29, Event::Outcome("confirmed_ad")).await;
    event(&db, USER, NOW - 28, Event::Outcome("admin_ban")).await;
    db.store_profile(
        req,
        NOW - 40,
        NOW - 25,
        Profile {
            photo_bucket: Some("1"),
            confirmed: Some(true),
            ..Default::default()
        },
        true,
        crate::feature_rules::DEFAULT_NEW_ACCOUNT_ID_CUTOFF,
    )
    .await
    .unwrap();
    event(&db, USER, NOW - 22, Event::Reverse { min_age: 0 }).await;
    join(&db, USER, NOW - 21, false).await;
    let second = post(&db, USER, NOW - 10, EMOJI_TAIL, None).await.unwrap();
    assert_ne!(req.episode, second.episode);
    let other = USER + 1;
    join(&db, other, NOW - 51, false).await;
    let old_episode = post(&db, other, NOW - 50, 0, None).await.unwrap().episode;
    join(&db, other, NOW - 20, false).await;
    let rejoined = post(&db, other, NOW - 19, 0, None).await.unwrap();
    event(
        &db,
        other,
        NOW - 30,
        Event::Leave {
            kind: "left",
            detail: "voluntary",
            admin: false,
        },
    )
    .await;
    assert_ne!(old_episode, rejoined.episode);
    assert!(db.claim_profile(rejoined, NOW, true).await.unwrap().is_some());
    let conn = Connection::open(&path).unwrap();
    for (episode, left) in [(old_episode, Some(NOW - 30)), (rejoined.episode, None)] {
        assert_eq!(
            conn.query_row(
                "SELECT left_at FROM learner_member_features WHERE user_id=? AND episode=?",
                [other, episode],
                |r| r.get::<_, Option<i64>>(0)
            )
            .unwrap(),
            left
        );
    }
    let frozen = conn
        .query_row(
            "SELECT joined_at,first_post_at,left_at,outcome,outcome_at,frozen_at,reversed_at,expires_at,
        photo_bucket,bio_has_confirmed_destination,msg_flags,post_leave_bkt,join_post_bkt,verified
        FROM learner_member_features WHERE episode=1 AND user_id=?",
            [USER],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, Option<i64>>(9)?,
                    r.get::<_, i64>(10)?,
                    r.get::<_, i64>(11)?,
                    r.get::<_, i64>(12)?,
                    r.get::<_, i64>(13)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(frozen.0, NOW - 60);
    assert_eq!(
        (frozen.1, frozen.2, frozen.3, frozen.4, frozen.5, frozen.6),
        (NOW - 50, NOW - 38, "confirmed_ad".into(), NOW - 29, NOW - 30, NOW - 22)
    );
    assert_eq!(
        (frozen.7, frozen.8, frozen.9, frozen.10, frozen.11, frozen.12, frozen.13),
        (NOW - 22 + 30 * DAY, "1".into(), None, 16, 1, 1, 1)
    );
    db.prune(NOW - 22 + 30 * DAY).await.unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT episode FROM learner_member_features WHERE user_id=?",
            [USER],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        second.episode
    );
}

#[tokio::test]
async fn delayed_removal_cannot_restore_reversed_evidence() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("late-removal.sqlite");
    let db = Db::open(&path).await.unwrap();
    join(&db, USER, NOW - 40, false).await;
    join(&db, USER, NOW - 10, false).await;
    event(&db, USER, NOW - 5, Event::Reverse { min_age: 0 }).await;
    event(&db, USER + 1, NOW - 5, Event::Reverse { min_age: 0 }).await;
    db.close().await.unwrap();

    let db = Db::open(&path).await.unwrap();
    for id in [USER, USER + 1] {
        assert!(event(&db, id, NOW - 20, Event::Outcome("admin_kick")).await.is_none());
    }
    // A second outcome cannot overwrite a reversed removal without a new membership.
    assert!(
        event(&db, USER + 1, NOW - 1, Event::Outcome("admin_ban"))
            .await
            .is_none()
    );
    let later = event(&db, USER, NOW - 1, Event::Outcome("admin_ban")).await.unwrap();
    assert_eq!(later.episode, 2);
    let conn = Connection::open(path).unwrap();
    for (id, episode, expected) in [(USER, 1, Some(NOW - 5)), (USER, 2, None), (USER + 1, 1, Some(NOW - 5))] {
        assert_eq!(
            conn.query_row(
                "SELECT reversed_at FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 AND episode=?3",
                params![CHAT, id, episode],
                |r| r.get::<_, Option<i64>>(0)
            )
            .unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn unrelated_message_verdict_does_not_reverse_a_removal() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("message-verdict.sqlite");
    let db = Db::open(&path).await.unwrap();
    let sql = Connection::open(path).unwrap();
    for (id, verdict_first, verdict, outcome) in [
        (71, false, Event::Legit, "admin_kick"),
        (72, true, Event::Legit, "confirmed_ad"),
        (73, false, Event::NotAd, "confirmed_ad"),
        (74, true, Event::NotAd, "admin_kick"),
    ] {
        join(&db, id, NOW - 40, false).await;
        join(&db, id, NOW - 10, false).await;
        if verdict_first {
            event(&db, id, NOW - 1, verdict).await;
            assert!(event(&db, id, NOW - 20, Event::Outcome(outcome)).await.is_some());
        } else {
            assert!(event(&db, id, NOW - 20, Event::Outcome(outcome)).await.is_some());
            event(&db, id, NOW - 1, verdict).await;
        }
        assert!(
            sql.query_row(
                "SELECT outcome=?3 AND reversed_at IS NULL
                 FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 AND episode=1",
                params![CHAT, id, outcome],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        );
    }
}

#[tokio::test]
async fn native_unban_age_boundary_is_independent_of_delivery_order() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("unban-order.sqlite");
    let db = Db::open(&path).await.unwrap();
    let sql = Connection::open(path).unwrap();
    for (id, reverse_first, gap, join_offset) in [
        (71, true, 4, 0),
        (72, false, 4, 0),
        (73, true, 5, 0),
        (74, false, 5, 0),
        (75, true, 5, -1),
        (76, false, 5, -1),
    ] {
        join(&db, id, NOW - 40, false).await;
        let reversed_at = NOW - 1;
        let outcome_at = reversed_at - gap;
        join(&db, id, reversed_at + join_offset, false).await;
        if reverse_first {
            event(&db, id, reversed_at, Event::Reverse { min_age: 5 }).await;
        }
        let outcome = event(&db, id, outcome_at, Event::Outcome("admin_ban")).await;
        if !reverse_first {
            event(&db, id, reversed_at, Event::Reverse { min_age: 5 }).await;
        }
        let reverses_prior_episode = gap >= 5 && join_offset == 0;
        assert_eq!(outcome.is_some(), !reverse_first || !reverses_prior_episode);
        assert_eq!(
            sql.query_row(
                "SELECT reversed_at FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 AND episode=1",
                params![CHAT, id],
                |r| r.get::<_, Option<i64>>(0)
            )
            .unwrap(),
            reverses_prior_episode.then_some(reversed_at)
        );
        assert!(
            sql.query_row(
                "SELECT outcome='none' AND reversed_at IS NULL
                 FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 AND episode=2",
                params![CHAT, id],
                |row| row.get::<_, bool>(0)
            )
            .unwrap()
        );
    }
}

#[tokio::test]
async fn native_unban_leaves_older_unrelated_removals_unchanged() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("prior-removals.sqlite");
    let db = Db::open(&path).await.unwrap();
    for (joined_at, removed_at) in [(NOW - 90, NOW - 80), (NOW - 40, NOW - 10)] {
        join(&db, USER, joined_at, false).await;
        assert!(
            event(&db, USER, removed_at, Event::Outcome("admin_ban"))
                .await
                .is_some()
        );
    }
    join(&db, USER, NOW, false).await;
    event(&db, USER, NOW, Event::Reverse { min_age: 5 }).await;
    let sql = Connection::open(path).unwrap();
    let mut statement = sql
        .prepare("SELECT reversed_at FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 ORDER BY episode")
        .unwrap();
    let reversals = statement
        .query_map(params![CHAT, USER], |row| row.get::<_, Option<i64>>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(reversals, [None, Some(NOW), None]);
}

#[tokio::test]
async fn c1_profile_eligibility_cooldown_and_sender_lock() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("eligibility.sqlite");
    let f = Fixture::open(&path, true, "60").await;
    for id in 10..=15 {
        if id != 10 {
            join(&f.db, id, if id == 11 { NOW - 8 * DAY } else { NOW - 20 }, id == 12).await;
        }
        post(&f.db, id, NOW - 1, 0, None).await;
    }
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO member_meta(chat_id,user_id,approved,clean_msgs) VALUES(?1,13,1,0),(?1,14,0,3)",
        [CHAT],
    )
    .unwrap();
    f.dispatch
        .dispatch(membership(OFF, USER, USER, NOW - 10, "left", "member"))
        .await;
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM learner_member_features WHERE chat_id=?",
            [OFF],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    let mut worker = f.worker(60);
    for user in 10..=14 {
        worker
            .fetch(Request {
                chat: CHAT,
                user,
                episode: 1,
                kind: LookupKind::Pointer,
            })
            .await;
    }
    assert!(f.api.calls().is_empty());
    let request = Request {
        chat: CHAT,
        user: 15,
        episode: 1,
        kind: LookupKind::Pointer,
    };
    let lock = f.verifier.user_lock(CHAT, 15).await;
    worker.fetch(request).await;
    assert!(f.api.calls().is_empty());
    drop(lock);
    assert!(worker.queue.pop() == Some(request));
    worker.fetch(request).await;
    assert_eq!(
        f.api.calls().iter().map(|(m, _)| m.as_str()).collect::<Vec<_>>(),
        ["getChat", "getUserProfilePhotos"]
    );
    worker.fetch(request).await;
    f.clock.advance(Duration::from_secs((DAY - 1) as u64));
    worker.fetch(request).await;
    assert_eq!(f.api.calls().len(), 2);
    f.clock.advance(Duration::from_secs(1));
    worker.fetch(request).await;
    assert_eq!(f.api.calls().len(), 4);
}

#[tokio::test]
async fn c1_outcome_profile_lookup_needs_no_observed_join() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let f = Fixture::open(&temp.path().join("sleeper.sqlite"), true, "60").await;
    let mut worker = f.worker(60);
    for user in [10, 11] {
        if user == 11 {
            join(&f.db, user, NOW - 8 * DAY, false).await;
        }
        let post = post(&f.db, user, NOW - 10, POINTER, None).await.unwrap();
        let outcome = event(&f.db, user, NOW - 1, Event::Outcome("admin_kick")).await.unwrap();
        assert_eq!(outcome.kind, LookupKind::Outcome);
        assert!(f.db.claim_profile(post, NOW, true).await.unwrap().is_none());
        worker.fetch(outcome).await;
        assert!(f.db.claim_profile(outcome, NOW + DAY, true).await.unwrap().is_none());
    }
    join(&f.db, 12, NOW - 30, true).await;
    let admin = event(&f.db, 12, NOW - 11, Event::Outcome("admin_kick")).await.unwrap();
    assert!(f.db.claim_profile(admin, NOW, true).await.unwrap().is_none());
    let reversed = event(&f.db, 13, NOW - 11, Event::Outcome("admin_kick")).await.unwrap();
    event(&f.db, 13, NOW - 10, Event::Reverse { min_age: 0 }).await;
    assert!(f.db.claim_profile(reversed, NOW, true).await.unwrap().is_none());
    let recent = event(&f.db, 14, NOW - 11, Event::Outcome("admin_kick")).await.unwrap();
    assert!(f.db.claim_profile(recent, NOW - 10, true).await.unwrap().is_some());
    join(&f.db, 14, NOW - 9, false).await;
    let next = event(&f.db, 14, NOW - 1, Event::Outcome("admin_kick")).await.unwrap();
    assert_ne!(recent.episode, next.episode);
    assert!(f.db.claim_profile(next, NOW, true).await.unwrap().is_none());
    assert_eq!(
        f.api
            .calls()
            .iter()
            .map(|(method, _)| method.as_str())
            .collect::<Vec<_>>(),
        ["getChat", "getUserProfilePhotos", "getChat", "getUserProfilePhotos"]
    );
}

fn member_message(chat: i64, user: i64, message: i64, date: i64, channel: bool) -> Update {
    let mut raw = json!({"chat":{"id":chat,"type":"supergroup"},"from":person(user),
        "message_id":message,"date":date,"text":"Today I finished reading a book about mountain birds."});
    if channel {
        raw["sender_chat"] = json!({"id":-10077,"type":"channel"});
    }
    Update::from_raw(json!({"message":raw}))
}

#[tokio::test]
async fn first_post_without_join_checks_membership_and_cooldown_across_episodes() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("first-post.sqlite");
    let mut f = Fixture::open(&path, true, "60").await;
    let sql = Connection::open(path).unwrap();
    let mut worker = f.worker(60);
    f.dispatch = f.dispatch.with_profile_queue(worker.queue.clone());
    sql.execute(
        "INSERT INTO member_meta(chat_id,user_id,approved,clean_msgs) VALUES(?1,43,1,0),(?1,44,0,3)",
        [CHAT],
    )
    .unwrap();
    f.dispatch.dispatch(member_message(CHAT, USER, 1, NOW - 3, false)).await;
    let first = worker.queue.pop().unwrap();
    assert_eq!(first.kind, LookupKind::FirstPost);
    assert_eq!(f.db.member_meta(CHAT, USER).await.unwrap().clean_msgs, 1);
    worker.fetch(first).await;
    f.dispatch.dispatch(member_message(CHAT, USER, 2, NOW - 2, false)).await;
    f.dispatch.dispatch(member_message(CHAT, 43, 3, NOW - 2, false)).await;
    f.dispatch.dispatch(member_message(CHAT, 44, 4, NOW - 2, false)).await;
    f.api
        .push_result("getChatMember", Ok(json!({"status":"administrator","user":person(45)})));
    f.dispatch.dispatch(member_message(CHAT, 45, 5, NOW - 2, false)).await;
    f.dispatch.dispatch(member_message(CHAT, 46, 6, NOW - 2, true)).await;
    f.dispatch.dispatch(member_message(OFF, 47, 7, NOW - 2, false)).await;
    while let Some(request) = worker.queue.pop() {
        worker.fetch(request).await;
    }
    event(
        &f.db,
        USER,
        NOW + 1,
        Event::Leave {
            kind: "left",
            detail: "voluntary",
            admin: false,
        },
    )
    .await;
    f.clock.advance(Duration::from_secs(2 * DAY as u64));
    let later = f.clock.unix_seconds();
    join(&f.db, USER, later - 2, false).await;
    sql.execute(
        "UPDATE member_meta SET clean_msgs=0 WHERE chat_id=?1 AND user_id=?2",
        [CHAT, USER],
    )
    .unwrap();
    let next = post(&f.db, USER, later - 1, 0, None).await.unwrap();
    assert_ne!(next.episode, first.episode);
    assert_eq!(next.kind, LookupKind::FirstPost);
    worker.fetch(next).await;
    assert_eq!(
        f.api.calls().iter().filter(|(method, _)| method == "getChat").count(),
        1
    );
    assert_eq!(
        f.api
            .calls()
            .iter()
            .filter(|(method, _)| method == "getUserProfilePhotos")
            .count(),
        1
    );
    assert_eq!(f.db.profile_lookup_counts(NOW).await.unwrap(), ([1, 0, 0, 0], 0));
}

#[tokio::test]
async fn trusted_profile_sample_is_daily_stable_bounded_and_trusted_only() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("trusted-sample.sqlite");
    let f = Fixture::open(&path, true, "60").await;
    let sql = Connection::open(&path).unwrap();
    let queue = ProfileQueue::default();
    let mut settings = (*f.settings).clone();
    settings.learner_trusted_sample_per_day = 0;
    queue.sample(&f.db, Arc::new(settings.clone()), NOW).await.unwrap();
    assert!(queue.pop().is_none());
    sql.execute(
        "INSERT INTO member_meta(chat_id,user_id,approved,clean_msgs,last_clean_at)
        VALUES(?1,10,1,0,?3),(?1,11,0,3,?3),(?1,12,0,0,?3),(?1,13,1,0,?3),
        (?1,14,0,3,?3),(?1,15,1,0,?4),(?2,16,1,0,?3),(?1,-17,1,0,?3)",
        params![CHAT, OFF, NOW - 1, NOW - 15 * DAY],
    )
    .unwrap();
    f.db.record_join(CHAT, 12, NOW - 31 * DAY, "join", None, "Veteran")
        .await
        .unwrap();
    join(&f.db, 13, NOW - 10, true).await;
    join(&f.db, 14, NOW - 10, false).await;
    sql.execute(
        "UPDATE learner_member_features SET profile_fetched_at=?1 WHERE user_id=14",
        [NOW - 29 * DAY],
    )
    .unwrap();
    let key = f.db.feature_key(CHAT, NOW, [61; 32]).await.unwrap();
    let day = NOW.div_euclid(DAY);
    let mut expected = [10, 11, 12];
    expected.sort_by_key(|user| hashed(&key, b"trusted-sample", &format!("{day}:{user}")));
    settings.learner_trusted_sample_per_day = 2;
    let settings = Arc::new(settings);
    queue.sample(&f.db, settings.clone(), NOW).await.unwrap();
    let requests = [queue.pop().unwrap(), queue.pop().unwrap()];
    assert!(queue.pop().is_none());
    assert_eq!(requests.map(|request| request.user), expected[..2]);
    queue.sample(&f.db, settings, NOW + 1).await.unwrap();
    assert!(queue.pop().is_none());
    let mut worker = f.worker(60);
    for request in requests {
        worker.fetch(request).await;
        assert_eq!(
            sql.query_row(
                "SELECT profile_fetch_kind, verified, first_post_at FROM learner_member_features WHERE user_id=?1",
                [request.user],
                |r| Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, bool>(1)?,
                    r.get::<_, Option<i64>>(2)?
                ))
            )
            .unwrap(),
            ("sample".into(), false, None)
        );
    }
    let outcome = event(&f.db, requests[0].user, NOW + 5, Event::Outcome("admin_kick"))
        .await
        .unwrap();
    assert_eq!(outcome.episode, requests[0].episode);
    let episodes = f.db.feature_episodes(NOW - 14 * DAY, NOW + 5).await.unwrap();
    assert_eq!(episodes.len(), 2);
    assert!(
        episodes
            .iter()
            .all(|row| row.cohort == crate::feature_rules::Cohort::Trusted)
    );
    let stats =
        f.db.feature_stats(Window {
            since: NOW - 14 * DAY,
            now: NOW + 5,
        })
        .await
        .unwrap();
    assert_eq!(stats.trusted, 2);
    assert!(stats.positive.iter().all(|&cell| cell == (0, 0)));
    assert!(stats.baseline.iter().all(|&cell| cell == (0, 0)));
    assert_eq!(f.db.profile_lookup_counts(NOW + 5).await.unwrap(), ([0, 0, 0, 2], 2));
    let mut diagnostics = String::new();
    append_lookup_counts(&f.db, NOW + 5, &mut diagnostics).await;
    assert!(diagnostics.contains("今日對照抽樣（UTC，含姓名審核補抽）：2"));
}

#[tokio::test]
async fn native_bans_of_administrators_and_creators_never_fetch_profiles() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("admin-ban.sqlite");
    let mut f = Fixture::open(&path, true, "60").await;
    let sql = Connection::open(path).unwrap();
    let mut worker = f.worker(60);
    f.dispatch = f.dispatch.with_profile_queue(worker.queue.clone());
    for (user, status) in [(USER, "administrator"), (USER + 1, "creator")] {
        f.api.push_result(
            "getChatMember",
            Ok(json!({"status":"administrator","can_restrict_members":true,"user":person(ADMIN)})),
        );
        f.dispatch
            .dispatch(membership(CHAT, user, ADMIN, NOW - 1, status, "kicked"))
            .await;
        let (admin, outcome): (bool, String) = sql
            .query_row(
                "SELECT is_admin,outcome FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
                [CHAT, user],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(admin);
        assert_eq!(outcome, "admin_ban");
        if let Some(request) = worker.queue.pop() {
            worker.fetch(request).await;
        }
    }
    assert!(
        f.api
            .calls()
            .iter()
            .all(|(method, _)| !matches!(method.as_str(), "getChat" | "getUserProfilePhotos"))
    );
}

#[tokio::test]
async fn legacy_moderator_outcomes_need_independent_removal_provenance() {
    use crate::feature_rules::Conjunction;

    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("legacy-outcomes.sqlite");
    Db::open(&path).await.unwrap().close().await.unwrap();
    let at = NOW - 10;
    {
        let sql = Connection::open(&path).unwrap();
        sql.execute_batch("DROP VIEW learner_feature_positive_evidence; DROP TABLE learner_feature_removals;")
            .unwrap();
        for (user, outcome, left_at, leave_kind, leave_detail, avatar) in [
            (
                71,
                "admin_ban",
                Some(at),
                Some("kicked"),
                Some("admin_ban"),
                "actual-admin",
            ),
            (
                72,
                "admin_kick",
                Some(at),
                Some("kicked"),
                Some("bot_ban"),
                "actual-bot",
            ),
            (73, "admin_ban", None, None, None, "repeated"),
            (74, "admin_kick", Some(at), Some("left"), Some("voluntary"), "repeated"),
            (
                75,
                "admin_ban",
                Some(at - 20),
                Some("kicked"),
                Some("admin_ban"),
                "repeated",
            ),
            (76, "confirmed_ad", None, None, None, "confirmed"),
        ] {
            sql.execute(
                "INSERT INTO learner_member_features
                 (chat_id,user_id,episode,joined_at,outcome,outcome_at,actioned_at,
                  left_at,leave_kind,leave_detail,avatar_hmac,is_premium,photo_bucket,updated_at,expires_at)
                 VALUES(?1,?2,1,?3,?4,?5,?5,?6,?7,?8,?9,1,'1',?5,?10)",
                params![
                    CHAT,
                    user,
                    NOW - 40,
                    outcome,
                    at,
                    left_at,
                    leave_kind,
                    leave_detail,
                    avatar,
                    NOW + DAY
                ],
            )
            .unwrap();
        }
    }

    let db = Db::open(&path).await.unwrap();
    join(&db, 77, NOW - 40, false).await;
    let sql = Connection::open(path).unwrap();
    sql.execute(
        "UPDATE learner_member_features SET avatar_hmac='repeated',is_premium=1,photo_bucket='1'
         WHERE chat_id=?1 AND user_id=77",
        [CHAT],
    )
    .unwrap();
    let fresh = event(&db, 77, at, Event::Outcome("admin_kick")).await.unwrap();
    assert!(db.claim_profile(fresh, NOW, false).await.unwrap().is_some());
    assert!(
        db.claim_profile(Request { user: 73, ..fresh }, NOW, false)
            .await
            .unwrap()
            .is_none()
    );

    let episodes = db.feature_episodes(NOW - DAY, NOW).await.unwrap();
    let mut positive = episodes.iter().map(|row| row.user).collect::<Vec<_>>();
    positive.sort_unstable();
    assert_eq!(positive, [71, 72, 76, 77]);
    let fresh = episodes.iter().find(|row| row.user == 77).unwrap();
    assert!(!Conjunction::parse("premium+shared_avatar").unwrap().hits(&fresh.cells));
    let counts = db
        .feature_stats(Window {
            since: NOW - DAY,
            now: NOW,
        })
        .await
        .unwrap();
    assert_eq!(counts.positive[0], (4, 4));
    assert_eq!(
        sql.query_row(
            "SELECT count(*) FROM learner_member_features WHERE user_id IN (73,74,75) AND outcome<>'none'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        3,
    );
}

#[tokio::test]
async fn native_unban_does_not_reverse_an_independent_content_verdict() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("content-unban.sqlite");
    let db = Db::open(&path).await.unwrap();
    let sql = Connection::open(path).unwrap();
    for (user, reverse_first, witnessed_removal) in [
        (71, false, false),
        (72, true, false),
        (73, false, true),
        (74, true, true),
    ] {
        join(&db, user, NOW - 40, false).await;
        if witnessed_removal {
            event(
                &db,
                user,
                NOW - 10,
                Event::Leave {
                    kind: "kicked",
                    detail: "bot_ban",
                    admin: false,
                },
            )
            .await;
        }
        if reverse_first {
            event(&db, user, NOW - 1, Event::Reverse { min_age: 5 }).await;
        }
        assert!(
            event(&db, user, NOW - 15, Event::Outcome("confirmed_ad"))
                .await
                .is_some()
        );
        if !reverse_first {
            event(&db, user, NOW - 1, Event::Reverse { min_age: 5 }).await;
        }
        let reversed_at = || {
            sql.query_row(
                "SELECT reversed_at FROM learner_member_features WHERE chat_id=?1 AND user_id=?2 AND outcome='confirmed_ad'",
                params![CHAT, user],
                |row| row.get::<_, Option<i64>>(0),
            )
            .unwrap()
        };
        assert_eq!(reversed_at(), None);
        event(&db, user, NOW, Event::Reverse { min_age: 0 }).await;
        assert_eq!(reversed_at(), Some(NOW));
    }
}

#[tokio::test]
async fn privileged_removals_do_not_train_or_supply_shared_avatar_evidence() {
    use crate::feature_rules::{Cohort, Conjunction};

    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("privileged-evidence.sqlite");
    let db = Db::open(&path).await.unwrap();
    let sql = Connection::open(path).unwrap();
    sql.execute(
        "INSERT INTO learner_feature_rules (id,predicates,state,created_at) VALUES(1,'premium+shared_avatar','shadow',?1)",
        [NOW - 60],
    )
    .unwrap();
    for (user, admin) in [(USER, true), (USER + 1, true), (USER + 2, false)] {
        sql.execute(
            "INSERT INTO learner_member_features
             (chat_id,user_id,episode,joined_at,is_admin,is_premium,avatar_hmac,photo_bucket,updated_at,expires_at)
             VALUES(?1,?2,1,?3,?4,1,'avatar','1',?3,?5)",
            params![CHAT, user, NOW - 40, admin, NOW + DAY],
        )
        .unwrap();
        if admin {
            sql.execute(
                "INSERT INTO learner_feature_hits (rule_id,chat_id,user_id,episode,hit_at,trusted) VALUES(1,?1,?2,1,?3,0)",
                params![CHAT, user, NOW - 20],
            )
            .unwrap();
        }
        event(&db, user, NOW - 10, Event::Outcome("admin_ban")).await;
    }
    db.flush_features().await;

    let counts = db
        .feature_stats(Window {
            since: NOW - DAY,
            now: NOW,
        })
        .await
        .unwrap();
    assert_eq!(counts.positive[0], (1, 1));
    let cohort = db.feature_episodes(NOW - DAY, NOW).await.unwrap();
    assert_eq!(cohort.len(), 1);
    assert_eq!(cohort[0].user, USER + 2);
    assert!(cohort[0].cohort == Cohort::Positive);
    assert!(
        !Conjunction::parse("premium+shared_avatar")
            .unwrap()
            .hits(&cohort[0].cells)
    );
    assert_eq!(
        sql.query_row(
            "SELECT count(*) FROM learner_feature_hits WHERE chat_id=?1 AND user_id IN (?2,?3) AND positive_at IS NOT NULL",
            params![CHAT, USER, USER + 1],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        0,
    );
}

#[test]
fn trusted_samples_yield_queue_and_use_only_their_hourly_reserve() {
    let queue = ProfileQueue::default();
    let sample = Request {
        chat: CHAT,
        user: USER,
        episode: 1,
        kind: LookupKind::Sample(1),
    };
    let first = Request {
        kind: LookupKind::FirstPost,
        ..sample
    };
    let outcome = Request {
        kind: LookupKind::Outcome,
        ..sample
    };
    for user in 1..=QUEUE_CAPACITY as i64 {
        queue.push(Request { user, ..sample });
    }
    queue.push(outcome);
    queue.push(first);
    assert_eq!(queue.pop(), Some(outcome));
    assert_eq!(queue.pop(), Some(first));
    assert_eq!(queue.dropped(), 2);
    queue.pending.lock().unwrap().expire_samples(2);
    assert!(queue.pop().is_none());
    for user in 1..=QUEUE_CAPACITY as i64 {
        queue.push(Request { user, ..outcome });
    }
    queue.push(sample);
    assert_eq!(queue.pop().unwrap().user, 1);
    assert_eq!(queue.dropped(), 3);

    let mut limit = Limit::new(6, 20);
    let start = Instant::now();
    let step = Duration::from_secs(600);
    assert_eq!(limit.ready(start, outcome.kind), Some(start));
    limit.consume(start, outcome.kind);
    assert_eq!(limit.ready(start + step, sample.kind), Some(start + step));
    limit.consume(start + step, sample.kind);
    for elapsed in 2..=5 {
        let now = start + elapsed * step;
        assert_eq!(limit.ready(now, sample.kind), Some(start + 7 * step));
        assert_eq!(limit.ready(now, first.kind), Some(now));
        limit.consume(now, first.kind);
    }
    assert_eq!(
        limit.capacity_at(start + 5 * step, outcome.kind),
        Some(start + 6 * step)
    );
    assert_eq!(limit.ready(start + 6 * step, outcome.kind), Some(start + 6 * step));
    assert_eq!(Limit::new(1, 20).ready(Instant::now(), LookupKind::Sample(1)), None);
    assert_eq!(
        [0, 1, 2, 5, 6, 11, 12].map(|rate| trusted_reserve(rate, 20)),
        [0, 0, 1, 1, 1, 1, 2]
    );
    assert_eq!(trusted_reserve(180, 0), 0);
    assert_eq!(trusted_reserve(180, 1), 1);
    assert_eq!(trusted_reserve(180, 20), 20);
}

#[test]
fn rolling_join_share_leaves_learning_and_sample_capacity_at_small_rates() {
    for (rate, daily_samples, join_share, has_learning, has_sample) in [
        (1, 20, 1, false, false),
        (2, 20, 1, false, true),
        (3, 20, 1, true, true),
        (6, 20, 4, true, true),
        (6, 0, 5, true, false),
    ] {
        let mut limit = Limit::new(rate, daily_samples);
        let start = Instant::now();
        let hour = Duration::from_secs(3600);
        let step = hour / rate as u32;
        for used in 0..join_share {
            let now = start + step * used;
            assert_eq!(limit.ready(now, LookupKind::Join), Some(now));
            limit.consume(now, LookupKind::Join);
        }
        let before_boundary = start + hour - Duration::from_secs(1);
        assert_eq!(limit.capacity_at(before_boundary, LookupKind::Join), Some(start + hour));
        assert_eq!(
            limit.capacity_at(before_boundary, LookupKind::Outcome) == Some(before_boundary),
            has_learning
        );
        assert_eq!(
            limit.capacity_at(before_boundary, LookupKind::Sample(1)) == Some(before_boundary),
            has_sample
        );
        assert_eq!(limit.capacity_at(start + hour, LookupKind::Join), Some(start + hour));
    }
}

#[tokio::test]
async fn continuous_join_backlog_still_schedules_an_outcome_and_a_sample() {
    let fixture = Fixture::open(Path::new(":memory:"), true, "6").await;
    let mut worker = fixture.worker(6);
    tokio::time::pause();
    let sample = LookupKind::Sample(NOW.div_euclid(DAY));
    worker.queue.push(Request {
        chat: CHAT,
        user: USER,
        episode: 1,
        kind: LookupKind::Outcome,
    });
    worker.queue.push(Request {
        chat: CHAT,
        user: USER + 1,
        episode: 1,
        kind: sample,
    });
    for (offset, kind) in [
        LookupKind::Join,
        LookupKind::Join,
        LookupKind::Join,
        LookupKind::Join,
        LookupKind::Outcome,
        sample,
    ]
    .into_iter()
    .enumerate()
    {
        // Keep a Join ahead of the waiting work on every scheduling step.
        worker.queue.push(Request {
            chat: CHAT,
            user: 1_000_001 + offset as i64,
            episode: 1,
            kind: LookupKind::Join,
        });
        let QueueStep::Fetch(request) = worker.next_request() else {
            panic!("expected {kind:?}");
        };
        assert_eq!(request.kind, kind);
        worker.limit.consume(Instant::now(), request.kind);
        tokio::time::advance(Duration::from_secs(600)).await;
        fixture.clock.advance(Duration::from_secs(600));
    }
    assert_eq!(worker.queue.join_dropped(), 2);
    assert_eq!(worker.queue.dropped(), 0);
}

#[test]
fn a_full_join_queue_admits_learning_and_sample_work() {
    let queue = ProfileQueue::default();
    let join = Request {
        chat: CHAT,
        user: 1_000_001,
        episode: 1,
        kind: LookupKind::Join,
    };
    for offset in 0..QUEUE_CAPACITY as i64 {
        queue.push(Request {
            user: join.user + offset,
            ..join
        });
    }
    let outcome = Request {
        kind: LookupKind::Outcome,
        ..join
    };
    let sample = Request {
        kind: LookupKind::Sample(1),
        ..join
    };
    queue.push(outcome);
    queue.push(sample);
    queue.push(Request {
        user: join.user + QUEUE_CAPACITY as i64,
        ..join
    });
    let requests = std::iter::from_fn(|| queue.pop()).collect::<Vec<_>>();
    assert_eq!(&requests[QUEUE_CAPACITY - 2..], &[outcome, sample]);
    assert_eq!(queue.join_dropped(), 3);
}

const LAB_ADMIN_CHAT: i64 = -100999;

async fn click_feature(f: &Fixture, data: &str, msg: i64) {
    f.api.push_result(
        "getChatMember",
        Ok(json!({"status":"administrator","user":person(ADMIN)})),
    );
    f.dispatch
        .dispatch(Update::from_raw(json!({"callback_query":{
            "id":data, "from":person(ADMIN), "data":data, "message":{
                "chat":{"id":LAB_ADMIN_CHAT,"type":"supergroup"}, "message_id":msg, "date":NOW, "text":"摘要"
            }
        }})))
        .await;
}

fn seed_feature_apply_controls(conn: &Connection) {
    use crate::feature_rules::{MIN_BASELINE, MIN_TRUSTED};

    for index in 0..MIN_BASELINE + MIN_TRUSTED {
        let sampled = (index >= MIN_BASELINE).then_some(NOW - 10);
        conn.execute(
            "INSERT INTO learner_member_features
             (chat_id,user_id,episode,joined_at,is_premium,bio_flags,expires_at,updated_at,verified,first_post_at,profile_sampled_at)
             VALUES(?1,?2,1,?3-10,1,0,?4,?3,1,?3,?5)",
            params![CHAT, 1000 + index as i64, NOW - 10, NOW + DAY, sampled],
        ).unwrap();
    }
}

#[tokio::test]
async fn feature_digest_apply_shadow_trusted_later_outcomes_and_disable() {
    use crate::feature_rules::{Candidate, Conjunction, Counts, MIN_ACCOUNTS, Proposal};

    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("shadow.sqlite");
    let mut f = Fixture::open(&path, true, "0").await;
    let (sender, _receiver) = tokio::sync::mpsc::channel(1);
    f.dispatch = f.dispatch.with_learner(sender);
    let conn = Connection::open(&path).unwrap();
    seed_feature_apply_controls(&conn);
    for index in 0..MIN_ACCOUNTS {
        let at = NOW - 100 - i64::from(index == 0) * DAY;
        conn.execute(
            "INSERT INTO learner_member_features
             (chat_id,user_id,episode,joined_at,is_premium,first_post_at,msg_flags,outcome,actioned_at,outcome_at,expires_at,updated_at)
             VALUES(?1,?2,1,?3-20,1,?3-10,?4,'admin_kick',?3,?3,?5,?3)",
            params![CHAT, 500 + index as i64, at, POINTER, NOW + DAY],
        ).unwrap();
        conn.execute(
            "INSERT INTO learner_feature_removals(chat_id,user_id,episode,at) VALUES(?1,?2,1,?3)",
            params![CHAT, 500 + index as i64, at],
        )
        .unwrap();
    }
    let (run, _) =
        f.db.learner_begin_run(LAB_ADMIN_CHAT, NOW - 1, None)
            .await
            .unwrap()
            .unwrap();
    let candidate = |key| Proposal {
        candidate: Candidate {
            rule: Conjunction::parse(key).unwrap(),
            counts: Counts::default(),
        },
        rationale: "@example.test https://example.test".into(),
    };
    let proposals = vec![candidate("premium+profile_pointer"), candidate("premium+quick_leave")];
    let metrics = f.db.learner_metrics(NOW).await.unwrap();
    let rendered = crate::bot::texts::learner_digest("", &[], &proposals, &metrics, [0; 4], [0; 3], [0; 2]);
    assert!(rendered.contains("特徵規則提案"));
    assert!(rendered.contains("Premium ＋ 引導查看個人檔案"));
    assert!(!rendered.contains("@example.test"));
    let digest =
        f.db.learner_finish_run(run, Some(0), rendered, Vec::new(), proposals, NOW)
            .await
            .unwrap()
            .unwrap();
    let markup = crate::bot::learner_digest_markup(&digest);
    assert_eq!(markup.inline_keyboard.len(), 3);
    assert_eq!(markup.inline_keyboard[0].len(), 1);
    assert!(
        f.db.learner_finish_delivery(run, LAB_ADMIN_CHAT, Some((8, 0)))
            .await
            .unwrap()
    );
    click_feature(&f, "ls:-1", 8).await;
    click_feature(&f, &format!("la:{run}:a"), 8).await;
    click_feature(&f, "ls:-2", 8).await;
    click_feature(&f, &format!("la:{run}:r"), 8).await;
    assert_eq!(
        f.db.feature_rule_page(0, 5)
            .await
            .unwrap()
            .iter()
            .map(|r| r.state.as_str())
            .collect::<Vec<_>>(),
        ["rejected", "shadow"]
    );
    let future = NOW + f.settings.learner_shadow_hours * 3600 + 1;
    f.db.prune(future).await.unwrap();
    for id in [USER, USER + 1, USER + 2] {
        join(&f.db, id, future, id == USER + 2).await;
        if id == USER + 1 {
            f.db.approve_member(CHAT, id).await.unwrap();
        }
        post(&f.db, id, future + 1, 0, None).await;
        post(&f.db, id, future + 2, POINTER, Some(1)).await;
    }
    capture(
        &f.settings,
        &f.db,
        None,
        OFF,
        USER,
        future + 2,
        Event::Post {
            identity: identity(),
            behaviour: Behaviour {
                post_at: future + 2,
                control_post: None,
                credited: false,
                edit_age: None,
                flags: POINTER,
                pointer: true,
                flagged: false,
                silent: true,
            },
        },
    )
    .await;
    f.db.flush_features().await;
    let rule = f.db.feature_rule_page(0, 5).await.unwrap().pop().unwrap();
    assert_eq!((rule.state.as_str(), rule.hits, rule.trusted), ("shadow", 2, 1));
    // Outcome attribution is by member even if another episode has started.
    event(&f.db, USER, future + 4, Event::Outcome("admin_kick")).await;
    join(&f.db, USER, future + 5, false).await;
    event(&f.db, USER, future + 6, Event::NotAd).await;
    f.db.flush_features().await;
    let rule = f.db.feature_rule_page(0, 5).await.unwrap().pop().unwrap();
    assert_eq!((rule.state.as_str(), rule.positive, rule.cleared), ("suspended", 1, 1));
    assert_eq!(
        conn.query_row(
            "SELECT (SELECT count(*) FROM cases)+(SELECT count(*) FROM learner_reviews)",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    let page = f.db.learner_rule_page(0).await.unwrap();
    assert_eq!(page.features.len(), 2);
    for _ in 0..2 {
        f.api.push_result(
            "getChatMember",
            Ok(json!({"status":"administrator","user":person(ADMIN)})),
        );
    }
    f.dispatch
        .dispatch(Update::from_raw(json!({"message":{
            "chat":{"id":LAB_ADMIN_CHAT,"type":"supergroup"}, "from":person(ADMIN), "message_id":30,
            "date":NOW, "text":"/learned", "entities":[{"type":"bot_command","offset":0,"length":8}]
        }})))
        .await;
    let list = f
        .api
        .calls()
        .into_iter()
        .find(|(method, _)| method == "sendMessage")
        .unwrap()
        .1;
    assert!(list["text"].as_str().unwrap().contains("影子命中 2 筆（可信任 1 筆）"));
    assert!(list["text"].as_str().unwrap().contains("個人檔案強訊號"));
    click_feature(&f, "lw:d:-1:0", 1).await;
    assert_eq!(
        f.db.feature_rule_page(0, 5).await.unwrap().last().unwrap().state,
        "disabled"
    );
}

#[tokio::test]
async fn feature_digest_apply_rechecks_verification_support_after_admission() {
    use crate::feature_rules::{self, MIN_ACCOUNTS, Proposal};

    let temp = tempfile::tempdir_in("target").unwrap();
    for (admitted, legacy) in [(false, false), (true, false), (true, true)] {
        let path = temp.path().join(format!("recheck-{admitted}-{legacy}.sqlite"));
        let mut f = Fixture::open(&path, true, "0").await;
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        f.dispatch = f.dispatch.with_learner(sender);
        let conn = Connection::open(&path).unwrap();
        for index in 0..MIN_ACCOUNTS {
            let user = USER + index as i64;
            let decided = NOW - 100 - i64::from(index == 0) * DAY;
            conn.execute(
                "INSERT INTO learner_member_features
                 (chat_id,user_id,episode,joined_at,is_premium,bio_flags,expires_at,updated_at)
                 VALUES(?1,?2,1,?3,1,?4,?5,?6)",
                params![CHAT, user, decided - 20, BIO_DEST, NOW + DAY, decided],
            )
            .unwrap();
            let sid = format!("rejected-{user}");
            conn.execute(
                "INSERT INTO sessions (sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
                 VALUES(?1,'direct',?2,?3,'failed',?4-10,?4+10,?4,'cap_failed:Invalid solution')",
                params![sid, CHAT, user, decided],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO verification_rejections(sid,attempt_key,at) VALUES (?1,'first',?2-2),(?1,'second',?2-1)",
                params![sid, decided],
            )
            .unwrap();
        }
        seed_feature_apply_controls(&conn);

        let episodes = f.db.feature_episodes(NOW - 14 * DAY, NOW - 1).await.unwrap();
        let (candidates, _) = feature_rules::mine(episodes, Default::default());
        let candidate = candidates
            .into_iter()
            .find(|candidate| candidate.rule.key() == "premium+bio_destination")
            .unwrap();
        let (run, _) =
            f.db.learner_begin_run(LAB_ADMIN_CHAT, NOW - 1, None)
                .await
                .unwrap()
                .unwrap();
        let candidate_id = if legacy {
            // A card from a prior version can already have a selected pending proposal.
            conn.execute("UPDATE learner_runs SET rendered='摘要' WHERE id=?", [run])
                .unwrap();
            conn.query_row(
                "INSERT INTO learner_feature_candidates(id,run_id,predicates,selected)
                 VALUES(37,?1,?2,1) RETURNING -id",
                params![run, candidate.rule.key()],
                |row| row.get(0),
            )
            .unwrap()
        } else {
            let proposals = vec![Proposal {
                candidate,
                rationale: "測試".into(),
            }];
            let digest =
                f.db.learner_finish_run(run, Some(0), "摘要".into(), Vec::new(), proposals, NOW - 1)
                    .await
                    .unwrap()
                    .unwrap();
            digest.candidates[0].id
        };
        assert!(
            f.db.learner_finish_delivery(run, LAB_ADMIN_CHAT, Some((8, 0)))
                .await
                .unwrap()
        );
        if legacy {
            let offered =
                f.db.learner_digest(LAB_ADMIN_CHAT, 8, Some(run), None, false)
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(
                (
                    offered.rendered.as_str(),
                    offered.candidates[0].id,
                    offered.candidates[0].selected
                ),
                ("摘要", -37, true)
            );
        } else {
            click_feature(&f, &format!("ls:{candidate_id}"), 8).await;
        }

        if admitted {
            conn.execute(
                "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
                 VALUES('admitted','classic',?1,?2,'admitted',?3-5,?3+60,?3,'joined')",
                params![CHAT, USER, NOW],
            )
            .unwrap();
        }
        click_feature(&f, &format!("la:{run}:a"), 8).await;
        let updated =
            f.db.learner_digest(LAB_ADMIN_CHAT, 8, Some(run), None, false)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(updated.candidates[0].state, if admitted { "vetoed" } else { "shadow" });
        assert_eq!(f.db.feature_rule_count().await.unwrap(), i64::from(!admitted));
    }
}

fn seed_confirmed_destination(conn: &Connection, value: &str) {
    conn.execute(
        "INSERT INTO destinations(chat_id,kind,value,state,source,created_at)
         VALUES(?1,'handle',?2,'confirmed','fixture',?3)",
        params![CHAT, value, NOW - 500],
    )
    .unwrap();
}

#[tokio::test]
async fn sweep_profile_only_recognizes_valid_confirmed_linked_channel_handles() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("linked-chat.sqlite");
    let db = Db::open(&path).await.unwrap();
    let conn = Connection::open(&path).unwrap();
    seed_confirmed_destination(&conn, "linked_channel");
    let user = User::from_raw(json!({"id":USER,"username":"Member_Name"}));
    seed_confirmed_destination(&conn, "member_name");
    let raw = json!({
        "id":USER,"type":"private","username":"profile_name","active_usernames":[],
        "personal_chat":{"id":-100770,"type":"channel","username":"Linked_Channel"}
    });
    let profile = Chat::from_raw(raw.clone());
    let existing = existing_profile(&db, CHAT, USER, NOW, &profile).await;
    assert!(!existing.confirmed_signal);
    assert_eq!(existing.channel_flags, Some(HAS_CHANNEL));

    let sweep = sweep_profile(&db, CHAT, &user, NOW, Some(&profile), None).await;
    assert!(sweep.confirmed_signal);
    assert_eq!(sweep.channel_flags, Some(HAS_CHANNEL | CHANNEL_DEST));
    assert_eq!(sweep.destinations.as_deref(), Some(""));
    assert!(
        !sweep_profile(&db, OFF, &user, NOW, Some(&profile), None)
            .await
            .confirmed_signal
    );

    for (path, value) in [
        ("/id", json!(USER + 1)),
        ("/type", json!("group")),
        ("/username", json!("linked_CHANNEL")),
        ("/active_usernames", json!(["@linked_channel"])),
        ("/personal_chat/id", json!(100770)),
        ("/personal_chat/type", json!("supergroup")),
        ("/personal_chat/username", json!("unconfirmed_channel")),
        ("/personal_chat/username", json!("text @linked_channel")),
        ("/personal_chat/username", json!("MEMBER_NAME")),
    ] {
        let mut invalid = raw.clone();
        *invalid.pointer_mut(path).unwrap() = value;
        let invalid = Chat::from_raw(invalid);
        let evidence = sweep_profile(&db, CHAT, &user, NOW, Some(&invalid), None).await;
        assert!(!evidence.confirmed_signal, "fixture {path}");
        assert_eq!(evidence.channel_flags.map(|flags| flags & CHANNEL_DEST).unwrap_or(0), 0);
    }

    db.record_join(CHAT, 99, NOW - 300, "join", Some("linked_channel"), "fixture")
        .await
        .unwrap();
    db.approve_member(CHAT, 99).await.unwrap();
    assert!(
        !sweep_profile(&db, CHAT, &user, NOW, Some(&profile), None)
            .await
            .confirmed_signal
    );
}

async fn seed_shared_avatars(f: &Fixture, conn: &Connection) {
    let key = f.db.feature_key(CHAT, NOW, [17; 32]).await.unwrap();
    for (chat, id, reversed) in [(CHAT, 65, false), (CHAT, 66, false), (CHAT, 67, true), (OFF, 68, false)] {
        conn.execute(
            "INSERT INTO learner_member_features (chat_id,user_id,episode,avatar_hmac,photo_bucket,outcome,
                 actioned_at,outcome_at,reversed_at,expires_at,updated_at)
             VALUES(?1,?2,1,?3,'1','admin_kick',?4,?4,?5,?6,?4)",
            params![
                chat,
                id,
                hashed(&key, b"avatar", AVATAR),
                NOW - 50,
                reversed.then_some(NOW - 49),
                NOW + DAY
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO learner_feature_removals(chat_id,user_id,episode,at) VALUES(?1,?2,1,?3)",
            params![chat, id, NOW - 50],
        )
        .unwrap();
    }
}

async fn profile_signal_sequence(enabled: bool, with_rule: bool) -> (Sequence, (i64, i64)) {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("signals.sqlite");
    let mut f = Fixture::with_api(&path, true, "60", if enabled { "on" } else { "off" }, None).await;
    let conn = Connection::open(&path).unwrap();
    seed_shared_avatars(&f, &conn).await;
    seed_confirmed_destination(&conn, "destination_abc");
    if with_rule {
        conn.execute(
            "INSERT INTO learner_feature_rules(predicates,state,created_at,shadow_until)
            VALUES('premium+bio_destination','shadow',?1,?1)",
            [NOW - 500],
        )
        .unwrap();
    }
    let mut worker = f.worker(60);
    f.dispatch = f.dispatch.with_profile_queue(worker.queue.clone());
    f.dispatch
        .dispatch(membership(CHAT, USER, USER, NOW - 30, "left", "member"))
        .await;
    f.dispatch
        .dispatch(Update::from_raw(json!({"message":{
            "chat":{"id":CHAT,"type":"supergroup"},"from":person(USER),"message_id":10,"date":NOW-10,
            "text":"今天整理了一些關於自然語言處理和測試的筆記。"
        }})))
        .await;
    profile_results(&f.api);
    let request = worker.queue.pop().unwrap();
    worker.fetch(request).await;
    f.db.flush_features().await;
    let counts = f.db.profile_signal_counts().await.unwrap();
    assert_eq!(
        f.db.feature_rule_page(0, 5).await.unwrap().first().map(|r| r.hits),
        with_rule.then_some(1)
    );
    (
        Sequence {
            dump: dump(&path),
            calls: f.api.calls(),
            logs: String::new(),
        },
        counts,
    )
}

#[tokio::test]
async fn feature_shadow_observes_first_post_edit_and_leave_and_clears_by_member() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("row-changes.sqlite");
    let db = Db::open(&path).await.unwrap();
    let sql = Connection::open(path).unwrap();
    for predicates in ["premium+quick_first_post", "premium+quick_edit", "premium+quick_leave"] {
        sql.execute(
            "INSERT INTO learner_feature_rules(predicates,state,created_at) VALUES(?1,'shadow',?2)",
            params![predicates, NOW - 100],
        )
        .unwrap();
    }
    let counts = || {
        let mut query = sql
            .prepare(
                "SELECT count(h.rule_id) FROM learner_feature_rules r
                LEFT JOIN learner_feature_hits h ON h.rule_id=r.id GROUP BY r.id ORDER BY r.id",
            )
            .unwrap();
        query
            .query_map([], |r| r.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    join(&db, USER, NOW - 30, false).await;
    post(&db, USER, NOW - 20, 0, None).await;
    db.flush_features().await;
    assert_eq!(counts(), [1, 0, 0]);
    post(&db, USER, NOW - 15, 0, Some(5)).await;
    db.flush_features().await;
    assert_eq!(counts(), [1, 1, 0]);
    event(
        &db,
        USER,
        NOW - 4,
        Event::Leave {
            kind: "left",
            detail: "voluntary",
            admin: false,
        },
    )
    .await;
    db.flush_features().await;
    assert_eq!(counts(), [1, 1, 1]);
    db.feature_event(
        CHAT - 100,
        USER,
        NOW - 3,
        Event::Legit,
        true,
        crate::feature_rules::DEFAULT_NEW_ACCOUNT_ID_CUTOFF,
    )
    .await
    .unwrap();
    db.flush_features().await;
    assert!(
        db.feature_rule_page(0, 5)
            .await
            .unwrap()
            .iter()
            .all(|r| r.state == "shadow")
    );
    // An unban can match a hit even when there is no positive C1 outcome in the episode.
    event(&db, USER, NOW - 2, Event::Reverse { min_age: 0 }).await;
    db.flush_features().await;
    assert!(
        db.feature_rule_page(0, 5)
            .await
            .unwrap()
            .iter()
            .all(|r| r.state == "suspended" && r.cleared == 1)
    );
    sql.execute(
        "UPDATE learner_member_features SET expires_at=? WHERE chat_id=?",
        [NOW, CHAT],
    )
    .unwrap();
    db.prune(NOW).await.unwrap();
    assert_eq!(counts(), [0, 0, 0]);
}

#[tokio::test]
async fn feature_rules_and_signals_leave_all_other_tables_and_telegram_calls_identical() {
    let (with, on) = profile_signal_sequence(true, true).await;
    let (without, off) = profile_signal_sequence(false, false).await;
    assert_eq!(on, (1, 1));
    assert_eq!(off, (0, 0));
    assert_eq!(with.calls, without.calls);
    for (name, rows) in with.dump {
        if !name.starts_with("learner_") {
            assert_eq!(rows, without.dump[&name], "{name}");
        }
    }
}

#[tokio::test]
async fn feature_profile_signals_check_channel_and_member_exemptions_and_ignore_reversed_avatars() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("exempt.sqlite");
    let f = Fixture::open(&path, true, "60").await;
    let conn = Connection::open(&path).unwrap();
    seed_shared_avatars(&f, &conn).await;
    conn.execute(
        "UPDATE learner_member_features SET reversed_at=?1 WHERE user_id=66",
        [NOW - 1],
    )
    .unwrap();
    for value in ["exempt_member", "channel_advert"] {
        seed_confirmed_destination(&conn, value);
    }
    f.db.record_join(CHAT, 99, NOW - 300, "join", Some("exempt_member"), "fixture")
        .await
        .unwrap();
    f.db.approve_member(CHAT, 99).await.unwrap();
    let mut worker = f.worker(60);
    for (id, title, expect_confirmed) in [
        (USER, "Read @exempt_member", false),
        (USER + 1, "Read @channel_advert", true),
    ] {
        join(&f.db, id, NOW - 30, false).await;
        let req = post(&f.db, id, NOW - 10, POINTER, None).await.unwrap();
        f.api.push_result(
            "getChat",
            Ok(json!({"id":id,"bio":"Read @exempt_member",
            "personal_chat":{"id":-100770,"title":title,"username":"fixture_channel"}})),
        );
        f.api.push_result(
            "getUserProfilePhotos",
            Ok(json!({"total_count":1,"photos":[[
                {"file_unique_id":AVATAR,"file_id":"fixture","width":80,"height":80}
            ]]})),
        );
        worker.fetch(req).await;
        f.db.flush_features().await;
        let (dest, shared) = f.db.profile_signal_counts().await.unwrap();
        assert_eq!((dest, shared), (i64::from(expect_confirmed), 0));
    }
}

#[tokio::test]
async fn c1_rate_limit_429_slow_call_and_drop_oldest() {
    let f = Fixture::open(Path::new(":memory:"), true, "60").await;
    let mut worker = f.worker(60);
    let request = Request {
        chat: CHAT,
        user: USER,
        episode: 1,
        kind: LookupKind::Pointer,
    };
    let now = Instant::now();
    assert_eq!(worker.limit.ready(now, request.kind), Some(now));
    worker.limit.tokens = 0.0;
    assert_eq!(
        worker.limit.ready(now + Duration::from_secs(20), request.kind),
        Some(now + Duration::from_secs(60))
    );
    assert_eq!(
        worker.limit.ready(now + Duration::from_secs(60), request.kind),
        Some(now + Duration::from_secs(60))
    );
    tokio::time::pause();
    let now = Instant::now();
    f.api.push_result(
        "getChat",
        Err(TgError {
            retry_after: Some(90),
            ..TgError::new(429, "hidden response")
        }),
    );
    assert!(worker.call(request, false, f.bot.profile_chat(USER)).await.is_none());
    assert_eq!(f.api.calls().len(), 1);
    assert_eq!(worker.limit.pause, now + Duration::from_secs(90));
    let start = Instant::now();
    let timed_out = worker.call::<()>(request, false, std::future::pending()).await;
    assert!(timed_out.is_none());
    assert!((Duration::from_secs(10)..=Duration::from_millis(10_010)).contains(&start.elapsed()));
    assert!(worker.limit.pause >= Instant::now() + Duration::from_secs(60));
    for user in 1..=257 {
        worker.queue.push(Request { user, ..request });
    }
    assert_eq!(worker.queue.dropped(), 1);
    assert_eq!(worker.queue.pop().unwrap().user, 2);
}

#[tokio::test]
async fn c1_stats_window_known_denominators_percentages_and_digest_fit() {
    let temp = tempfile::tempdir_in("target").unwrap();
    let path = temp.path().join("stats.sqlite");
    let db = Db::open(&path).await.unwrap();
    let conn = Connection::open(&path).unwrap();
    for user in 1..=16 {
        let positive = user <= 7;
        conn.execute("INSERT INTO learner_member_features
            (chat_id,user_id,episode,first_post_at,verified,outcome,outcome_at,reversed_at,is_premium,photo_bucket,expires_at,updated_at)
            VALUES(?1,?2,1,?3,1,?4,?5,?6,?7,?8,?9,?9)",
            params![CHAT,user,if user==16 {NOW-DAY-5} else {NOW-5},
            if positive {"admin_ban"} else {"none"},positive.then_some(NOW-4),(user==7).then_some(NOW-1),
            user<=3 || (8..=9).contains(&user),(user<=4).then_some("0"),NOW+DAY]).unwrap();
        if positive {
            conn.execute(
                "INSERT INTO learner_feature_removals(chat_id,user_id,episode,at) VALUES(?1,?2,1,?3)",
                params![CHAT, user, NOW - 4],
            )
            .unwrap();
        }
    }
    conn.execute(
        "INSERT INTO member_meta(chat_id,user_id,clean_msgs) VALUES(?1,15,3)",
        [CHAT],
    )
    .unwrap();
    let stats = db
        .feature_stats(Window {
            since: NOW - DAY,
            now: NOW,
        })
        .await
        .unwrap();
    assert_eq!(
        (stats.positive[0], stats.baseline[0], stats.trusted),
        ((3, 6), (2, 7), 1)
    );
    let mut text = String::new();
    stats.append(&mut text, 1, 4096);
    assert!(text.contains("被踢帳號特徵（近 1 天）"));
    assert!(text.contains("Premium　被踢 3/6（50%）｜一般 2/7（29%）"));
    assert!(text.contains("沒有大頭貼　被踢 樣本不足｜一般 樣本不足"));
    let mut long = "📝".repeat(2000);
    stats.append(&mut long, 1, 4096);
    assert!(long.encode_utf16().count() <= 4096);
    assert!(long.contains("Premium"));
    assert!(!long.contains("短訊息"));
}

#[test]
fn join_identity_classifies_first_and_last_names_together() {
    let user = User::from_raw(json!({"id":42,"first_name":"EXAMPLE","last_name":"CLOUD"}));
    let identity = Identity::from(&user);
    assert_eq!(identity.script, "latin_only");
    assert_eq!(identity.join_snapshot().name_kind, Some("words"));
    let single = User::from_raw(json!({"id":42,"first_name":"EXAMPLE"}));
    assert_eq!(Identity::from(&single).join_snapshot().name_kind, Some("caps"));
}

#[test]
fn c1_wire_photo_and_local_probes() {
    let u = User::from_raw(json!({"id":1,"first_name":"𝖠ｌｉｃｅ","is_premium":true}));
    let i = Identity::from(&u);
    assert_eq!(i.script, "styled_latin");
    assert!(i.styled && i.premium);
    assert!(profile_pointer("看我主頁"));
    assert!(profile_pointer("主页进群"));
    assert!(profile_pointer("↑ 簡介"));
    assert!(!profile_pointer("這是說明文字 ➡"));
    assert!(emoji_tail("Hi 🇹🇼👋🏽"));
    assert!(!emoji_tail("Hi 👍 and 🥳"));
    assert!(!emoji_tail(&format!("{}😀😀", "a".repeat(29))));
    assert_ne!(hashed(&[1; 32], b"bio", "same"), hashed(&[1; 32], b"avatar", "same"));
    assert_ne!(hashed(&[1; 32], b"bio", "same"), hashed(&[2; 32], b"bio", "same"));
}
