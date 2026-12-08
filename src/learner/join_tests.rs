use std::time::UNIX_EPOCH;

use rusqlite::{Connection, params};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::bot::Dispatcher;
use crate::clock::TestClock;
use crate::config::JoinRulesMode;
use crate::db::join_rules::{ActivationResult, LiveJoinRuleState, MINING_INTERVAL as JOIN_MINING_INTERVAL};
use crate::gate::capd::{CapClient, CapConfig};
use crate::gate::verifier::Verifier;
use crate::learner_features::{BIO_DEST, Behaviour, Bio, Event, HAS_BIO, Identity, Profile, Request};
use crate::tg::testing::FakeTelegram;
use crate::tg::types::User;
use crate::tg::update::Update;

const NOW: i64 = 1_800_000_000;
const CHAT: i64 = -1001234567890;
const ADMIN_CHAT: i64 = -1001234567891;
const CUTOFF: i64 = 8_000_000_000;
const PASSER: i64 = 42;

struct Fixture {
    _dir: tempfile::TempDir,
    sql: Connection,
    service: Service,
    clock: Arc<TestClock>,
    telegram: Arc<FakeTelegram>,
}

impl Fixture {
    async fn open(base_url: &str, with_credential: bool) -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = dir.path().join("join-rules.db");
        let db = Db::open(&path).await.unwrap();
        let sql = Connection::open(path).unwrap();
        let mut pairs = vec![
            ("BOT_TOKEN", "123456:replace-me"),
            ("CAP_ADMIN_KEY", "replace-me-with-a-long-random-key"),
            ("PUBLIC_BASE_URL", "https://example.com"),
            ("MODERATION_MODE", "shadow"),
            ("ADMIN_CHAT_ID", "-1001234567891"),
            ("LEARNER_MODE", "on"),
            ("LEARNER_DAILY_CALLS", "1"),
            ("LEARNER_TRUSTED_SAMPLE_PER_DAY", "0"),
            ("LEARNER_PROFILE_LOOKUPS_PER_HOUR", "36000"),
            ("RAID_JOINS_PER_MINUTE", "100"),
            ("RAID_JOINS_PER_5_MINUTES", "100"),
        ];
        if with_credential {
            pairs.push(("OPENAI_API_KEY", "test-only"));
        }
        let settings = Arc::new(Settings::from_pairs(pairs).unwrap());
        let clock = Arc::new(TestClock::new(UNIX_EPOCH + Duration::from_secs(NOW as u64)));
        let telegram = Arc::new(FakeTelegram::default());
        let service = Service {
            api: settings
                .learner_credentials()
                .and_then(|(_, key)| Responses::connect(base_url, key)),
            settings,
            db,
            clock: clock.clone(),
            bot: Bot::new(telegram.clone(), 1000001, "example_bot"),
            chat: ADMIN_CHAT,
            profile_queue: None,
            join_language: Arc::default(),
        };
        Self {
            _dir: dir,
            sql,
            service,
            clock,
            telegram,
        }
    }

    async fn capture(&self, user: i64, at: i64, event: Event) {
        learner_features::capture(&self.service.settings, &self.service.db, None, CHAT, user, at, event).await;
    }

    async fn seed_episode(&self, user: i64, joined: i64, positive: bool) {
        let request = self.start_episode(user, joined).await;
        let flags = if positive { HAS_BIO | BIO_DEST } else { HAS_BIO };
        self.service
            .db
            .store_profile(
                request,
                joined + 1,
                joined + 2,
                Profile {
                    bio: Some(Bio { flags, hmac: None }),
                    channel_flags: Some(0),
                    confirmed: Some(false),
                    photo_bucket: Some("0"),
                    complete: true,
                    ..Profile::default()
                },
                false,
                CUTOFF,
            )
            .await
            .unwrap();
    }

    async fn start_episode(&self, user: i64, joined: i64) -> Request {
        self.capture(
            user,
            joined,
            Event::Join {
                identity: identity(user),
                admin: false,
            },
        )
        .await;
        let request = self
            .service
            .db
            .record_direct_gate(CHAT, user, joined, false, Some(joined))
            .await
            .unwrap()
            .unwrap();
        self.service
            .db
            .claim_profile(request, joined + 1, true)
            .await
            .unwrap()
            .unwrap();
        request
    }

    async fn remove(&self, user: i64, at: i64) {
        self.capture(user, at, Event::Outcome("admin_kick")).await;
    }

    fn trust(&self, user: i64) {
        self.sql
            .execute(
                "INSERT INTO member_meta(chat_id,user_id,approved) VALUES (?1,?2,1)",
                params![CHAT, user],
            )
            .unwrap();
    }

    fn seed_shadow_rule(&self, shadow_since: i64) {
        self.sql.execute(
            "INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
             VALUES(1,'bio_destination+new_account',?1,'moderator_removal','shadow',?2,?2,?2,'{}')",
            params![CUTOFF, shadow_since],
        ).unwrap();
    }

    fn seed_pass(&self, user: i64, joined: i64, decided: i64) {
        self.sql
            .execute(
                "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
                 VALUES(?1,'direct',?2,?3,'passed',?4,?4+60,?5,'cap_ok')",
                params![format!("example-pass-{user}"), CHAT, user, joined, decided],
            )
            .unwrap();
    }

    async fn controls(&self) {
        let joined = NOW - 2 * DAY;
        for user in (6..=30).chain([PASSER]) {
            self.seed_episode(user, joined, false).await;
            if user == PASSER {
                self.sql
                    .execute(
                        "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
                     VALUES('example-passer','direct',?1,?2,'passed',?3,?3+60,?3+10,'cap_ok')",
                        params![CHAT, user, joined],
                    )
                    .unwrap();
                continue;
            }
            self.capture(user, joined + 10, Event::Verified).await;
            self.capture(
                user,
                joined + 20,
                Event::Post {
                    identity: identity(user),
                    behaviour: Behaviour {
                        post_at: joined + 20,
                        edit_age: None,
                        flags: 0,
                        pointer: false,
                        flagged: false,
                        silent: false,
                    },
                },
            )
            .await;
            if user > 25 {
                self.sql
                    .execute(
                        "INSERT INTO member_meta(chat_id,user_id,clean_msgs) VALUES (?1,?2,3)",
                        params![CHAT, user],
                    )
                    .unwrap();
            }
        }
    }

    async fn positives(&self, users: std::ops::RangeInclusive<i64>) {
        for user in users {
            let joined = NOW - (2 + user.rem_euclid(2)) * DAY;
            self.seed_episode(user, joined, true).await;
            self.remove(user, joined + 60).await;
        }
    }

    fn seed_phrase_example(&self) {
        self.sql
            .execute(
                "INSERT INTO learner_examples(chat_id,user_id,message_id,source,label,created_at,text)
             VALUES(?1,1,1,'backfill',1,?2,'example seller')",
                params![CHAT, NOW - 1],
            )
            .unwrap();
    }

    async fn replay(&self) {
        let service = &self.service;
        let cap = Arc::new(
            CapClient::new(
                reqwest::Client::new(),
                CapConfig {
                    base_url: "http://127.0.0.1:1".into(),
                    admin_key: "replace-me".into(),
                    key_name: service.settings.cap_site_key_name.clone(),
                    public_origin: service.settings.public_origin().to_owned(),
                    hashwx_difficulty: service.settings.cap_hashwx_difficulty,
                    block_agents: service.settings.cap_block_agents.clone(),
                    behavior: service.settings.cap_behavior.clone(),
                    detect_automated_interactions: false,
                },
            )
            .unwrap(),
        );
        let verifier = Arc::new(Verifier::new(
            service.bot.clone(),
            service.db.clone(),
            cap,
            service.settings.clone(),
            self.clock.clone(),
        ));
        let (queue, worker) = learner_features::launch(
            service.settings.clone(),
            service.db.clone(),
            service.bot.clone(),
            verifier.clone(),
            self.clock.clone(),
        )
        .unwrap();
        let dispatcher = Dispatcher::new(
            verifier,
            service.bot.clone(),
            service.db.clone(),
            service.settings.clone(),
            self.clock.clone(),
        )
        .with_profile_queue(queue);
        let replayed_at = self.clock.unix_seconds();
        for user in (1..=4).chain(26..=30).chain([PASSER, 5]) {
            let bio = if user <= 5 { "t.me/example_seller" } else { "alice" };
            self.telegram.push_result(
                "getChat",
                Ok(json!({"id":user, "type":"private", "first_name":"alice", "bio":bio})),
            );
            let account = account(user);
            let update = Update::from_raw(json!({"update_id":user,"chat_member":{
                "chat":{"id":CHAT,"type":"supergroup","title":"Example Group"},
                "from":account,"date":replayed_at,
                "old_chat_member":{"status":"left","user":account},
                "new_chat_member":{"status":"member","user":account}
            }}));
            dispatcher.dispatch(update).await;
            assert!(
                service.db.active_session(CHAT, user).await.unwrap().is_some(),
                "gate for {user}"
            );
            // Wait for the profile callback before letting the next account consume the fake response.
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let complete: bool = self
                        .sql
                        .query_row(
                            "SELECT EXISTS (SELECT 1 FROM learner_member_features WHERE chat_id=?1 AND user_id=?2
                         AND joined_at=?3 AND join_profile_fetched_at IS NOT NULL)",
                            params![CHAT, user, replayed_at],
                            |row| row.get(0),
                        )
                        .unwrap();
                    if complete {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|error| {
                let states: Vec<_> = self
                    .sql
                    .prepare(
                        "SELECT episode,joined_at,direct_gate_at,join_profile_claimed_at,join_profile_fetched_at
                     FROM learner_member_features WHERE user_id=?1 ORDER BY episode",
                    )
                    .unwrap()
                    .query_map([user], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, Option<i64>>(1)?,
                            row.get::<_, Option<i64>>(2)?,
                            row.get::<_, Option<i64>>(3)?,
                            row.get::<_, Option<i64>>(4)?,
                        ))
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                let methods: Vec<_> = self.telegram.calls().into_iter().map(|(method, _)| method).collect();
                panic!("join lookup for {user} timed out: {error}; episodes={states:?}; calls={methods:?}");
            });
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let observed: i64 = self
                    .sql
                    .query_row(
                        "SELECT count(DISTINCT user_id) FROM join_rule_hits WHERE action='shadow'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                if observed >= 5 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        // The final positive hit confirms that the worker processed every preceding control.
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
    }
}

fn account(user: i64) -> Value {
    json!({"id":user,"is_bot":false,"first_name":"alice","username":"alice","is_premium":true})
}

fn identity(user: i64) -> Identity {
    Identity::from(&serde_json::from_value::<User>(account(user)).unwrap())
}

#[tokio::test]
async fn scheduled_local_mining_announces_and_matches_replayed_joins_with_no_model_requests() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let fixture = Fixture::open(&server.uri(), true).await;
    fixture.controls().await;
    fixture.positives(1..=5).await;
    fixture.service.db.learner_controls(None, Some(true)).await.unwrap();

    let (send, mut recv) = mpsc::channel(1);
    let guard = Mutex::new(());
    tokio::select! {
        _ = fixture.service.tick(&send, &guard) => unreachable!("the tick runs until cancelled"),
        result = tokio::time::timeout(Duration::from_secs(5), recv.recv()) => {
            assert!(matches!(result.unwrap(), Some(Trigger::Scheduled)));
        }
    }

    let rules = fixture.service.db.shadow_join_rules().await.unwrap();
    assert!(!rules.is_empty());
    let stored_implied_pair: bool = fixture
        .sql
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM join_rules WHERE traits='bio_destination+has_bio')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!stored_implied_pair);
    for rule in rules.iter() {
        assert_eq!(rule.rule.cutoff, CUTOFF);
        let expected = format!(
            "🧪 入群規則 #{} 進入影子模式\n條件：{}\n證據：管理員移出｜5 個帳號、2 天｜相對一般組 38.50 倍\n對照：通過驗證與可信任 6 人命中 0｜一般 0/20\n影子模式只記錄可能命中的入群，不會封鎖任何人。",
            rule.id,
            rule.rule.label(),
        );
        let announcements = fixture
            .telegram
            .calls()
            .iter()
            .filter(|(method, body)| {
                method == "sendMessage" && body["chat_id"] == ADMIN_CHAT && body["text"] == expected
            })
            .count();
        assert_eq!(announcements, 1, "{expected}");
    }
    fixture.replay().await;
    for rule in rules.iter() {
        let users = fixture
            .sql
            .prepare("SELECT user_id FROM join_rule_hits WHERE rule_id=?1 AND action='shadow' ORDER BY user_id")
            .unwrap()
            .query_map([rule.id], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(users, [1, 2, 3, 4, 5]);
    }
    assert!(
        fixture
            .telegram
            .calls()
            .iter()
            .all(|(method, _)| method != "banChatMember")
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn mining_suppresses_overlaps_with_suspended_and_disabled_rules() {
    for (state, key) in [
        ("suspended", "bio_destination+latin_name+premium"),
        ("disabled", "bio_confirmed+latin_name"),
    ] {
        let fixture = Fixture::open("http://127.0.0.1:1", false).await;
        fixture.controls().await;
        fixture.positives(1..=5).await;
        let service = &fixture.service;
        let inputs = service
            .db
            .join_rule_inputs(service.settings.clone(), since(&service.settings, NOW), NOW)
            .await
            .unwrap();
        let (without_stored, _) = join_rules::mine(&inputs.episodes, CUTOFF, &inputs.existing, &inputs.stored);
        let stored = join_rules::JoinRule::parse(key, CUTOFF).unwrap();
        assert!(without_stored.iter().any(|proposal| proposal.rule.overlaps(stored)));
        fixture
            .sql
            .execute(
                "INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
                 VALUES(1,?1,?2,'moderator_removal',?3,1,1,1,'{}')",
                params![key, CUTOFF, state],
            )
            .unwrap();

        let created = service.mine_join_rules().await.unwrap();
        assert!(created.iter().all(|entry| !entry.proposal.rule.overlaps(stored)));
        assert!(
            service
                .db
                .live_join_rules()
                .await
                .unwrap()
                .iter()
                .all(|rule| rule.id != 1)
        );
        assert_eq!(
            service.db.join_rule_page(0, 10).await.unwrap().last().unwrap().state,
            state
        );
    }
}

#[tokio::test]
async fn unchanged_inputs_still_defer_the_next_full_query_for_an_hour() {
    let fixture = Fixture::open("http://127.0.0.1:1", false).await;
    fixture.controls().await;
    fixture.positives(1..=5).await;
    let service = &fixture.service;
    let db = &service.db;
    assert!(!service.mine_join_rules().await.unwrap().is_empty());
    let mined = db.join_rule_mining_state().await.unwrap().unwrap();
    let check_times = || {
        fixture
            .sql
            .query_row(
                "SELECT join_rules_mined_at,join_rules_checked_at FROM learner_state WHERE id=1",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap()
    };
    assert_eq!(check_times(), (NOW, NOW));

    fixture.clock.advance(Duration::from_secs(JOIN_MINING_INTERVAL as u64));
    assert!(service.mine_join_rules().await.unwrap().is_empty());
    let checked = db.join_rule_mining_state().await.unwrap().unwrap();
    assert_eq!(check_times(), (NOW, NOW + JOIN_MINING_INTERVAL));
    assert_eq!(checked.fingerprint, mined.fingerprint);
    assert_eq!(checked.diagnostics, mined.diagnostics);

    // Reading this eligible episode would fail on the wrong SQLite type. Each early tick must avoid that query.
    fixture
        .sql
        .execute(
            "UPDATE learner_member_features SET join_bio_flags='invalid' WHERE chat_id=?1 AND user_id=1",
            [CHAT],
        )
        .unwrap();
    fixture.clock.advance(Duration::from_secs(60));
    assert!(service.mine_join_rules().await.unwrap().is_empty());
    fixture
        .clock
        .advance(Duration::from_secs((JOIN_MINING_INTERVAL - 61) as u64));
    assert!(service.mine_join_rules().await.unwrap().is_empty());
    fixture.clock.advance(Duration::from_secs(1));
    assert!(service.mine_join_rules().await.is_err());
    assert_eq!(check_times(), (NOW, NOW + 2 * JOIN_MINING_INTERVAL));

    fixture
        .sql
        .execute(
            "UPDATE learner_member_features SET join_bio_flags=?1 WHERE chat_id=?2 AND user_id=1",
            params![HAS_BIO | BIO_DEST, CHAT],
        )
        .unwrap();
    fixture.positives(31..=31).await;
    assert!(service.mine_join_rules().await.unwrap().is_empty());
    fixture.clock.advance(Duration::from_secs(JOIN_MINING_INTERVAL as u64));
    service.mine_join_rules().await.unwrap();
    let refreshed = db.join_rule_mining_state().await.unwrap().unwrap();
    assert_eq!(
        check_times(),
        (NOW + 3 * JOIN_MINING_INTERVAL, NOW + 3 * JOIN_MINING_INTERVAL)
    );
    assert_ne!(refreshed.fingerprint, checked.fingerprint);
}

#[tokio::test]
async fn mining_runs_on_the_tick_when_the_configured_model_errors() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = Fixture::open(&server.uri(), true).await;
    fixture.controls().await;
    fixture.positives(1..=5).await;
    fixture.seed_phrase_example();
    let service = &fixture.service;
    let (sender, worker) = launch(
        service.settings.clone(),
        service.db.clone(),
        fixture.clock.clone(),
        service.bot.clone(),
        &server.uri(),
        None,
        Arc::default(),
    )
    .unwrap();
    // The configured phrase budget allows one failing call. The local miner needs none of it.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let state = service.db.join_rule_mining_state().await.unwrap();
            let requests = server.received_requests().await.unwrap();
            let phrase_failed: bool = fixture
                .sql
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM learner_runs WHERE state='failed')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            if state.is_some() && requests.len() == 1 && phrase_failed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    drop(sender);
    assert!(service.db.shadow_join_rule_count().await.unwrap() > 0);
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn learner_without_openai_key_captures_and_mines_without_ai_proposals() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let fixture = Fixture::open(&server.uri(), false).await;
    fixture.controls().await;
    fixture.positives(1..=5).await;
    fixture.seed_phrase_example();
    let service = &fixture.service;
    let (sender, worker) = launch(
        service.settings.clone(),
        service.db.clone(),
        fixture.clock.clone(),
        service.bot.clone(),
        &server.uri(),
        None,
        Arc::default(),
    )
    .unwrap();
    sender
        .send(Trigger::Manual(Reply {
            message_id: 42,
            thread_id: None,
        }))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if fixture
                .telegram
                .calls()
                .iter()
                .any(|(_, body)| body["reply_parameters"]["message_id"] == 42)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(service.db.shadow_join_rule_count().await.unwrap() > 0);
    let runs: i64 = fixture
        .sql
        .query_row("SELECT count(*) FROM learner_runs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(runs, 0);
    assert!(server.received_requests().await.unwrap().is_empty());
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn persisted_gate_outcomes_propose_independently_and_a_join_rule_ban_removes_support() {
    for (kind, banned) in [("unstarted_timeout", false), ("raid_join", false), ("raid_join", true)] {
        let fixture = Fixture::open("http://127.0.0.1:1", false).await;
        fixture.controls().await;
        let db = &fixture.service.db;
        let raid = if kind == "raid_join" {
            Some(db.open_raid(CHAT, NOW - 4 * DAY, "manual", None).await.unwrap())
        } else {
            None
        };
        for user in 1..=5_i64 {
            let joined = NOW - (2 + user % 2) * DAY;
            fixture.seed_episode(user, joined, true).await;
            if let Some(raid) = &raid {
                db.record_raid_join(raid.id, CHAT, user, joined).await.unwrap();
            } else {
                let sid = format!("example-{user}");
                db.create_session(crate::db::NewSession {
                    sid: &sid,
                    kind: "direct",
                    chat_id: CHAT,
                    chat_title: "Example Group",
                    user_id: user,
                    user_name: "alice",
                    now: joined,
                    expires_at: joined + 60,
                    query_id: None,
                    user_chat_id: None,
                    restore_perms: None,
                })
                .await
                .unwrap();
                assert_eq!(
                    db.expire_with_gate_strike(&sid, joined + 60).await.unwrap(),
                    Some(false)
                );
            }
        }
        if banned {
            fixture.sql.execute(
                "INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
                 VALUES(1,'latin_name+new_account+premium',?1,'moderator_removal','disabled',?2,?2,?2,'{}')",
                params![CUTOFF, NOW - DAY],
            ).unwrap();
            fixture
                .sql
                .execute(
                    "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(1,?1,1,'ban',?2,?2)",
                    params![ADMIN_CHAT, NOW - DAY],
                )
                .unwrap();
        }
        let created = fixture.service.mine_join_rules().await.unwrap();
        if banned {
            assert!(created.is_empty());
        } else {
            assert!(!created.is_empty(), "{kind}");
            for rule in created {
                assert_eq!(rule.proposal.group.key(), kind);
                assert_eq!((rule.proposal.counts.accounts, rule.proposal.counts.days), (5, 2));
            }
        }
    }
}

#[tokio::test]
async fn join_rule_activation_uses_fixed_windows_frozen_traits_and_all_automatic_thresholds() {
    let mut fixture = Fixture::open("http://127.0.0.1:1", false).await;
    let settings = Arc::make_mut(&mut fixture.service.settings);
    settings.learner_new_account_id_cutoff = CUTOFF + 1000;
    settings.learner_lookback_days = 1;
    let shadow = NOW - 3 * DAY + 1;
    fixture.seed_shadow_rule(shadow);
    fixture.positives(CUTOFF + 1..=CUTOFF + 5).await;
    let db = &fixture.service.db;
    // The fifth removed account has ban provenance in a different group.
    fixture
        .sql
        .execute(
            "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(1,?1,?2,'ban',?3,?3)",
            params![ADMIN_CHAT, CUTOFF + 5, NOW - DAY],
        )
        .unwrap();
    let old = NOW - 31 * DAY;
    fixture.seed_episode(CUTOFF + 6, old, true).await;
    fixture.remove(CUTOFF + 6, old + 60).await;
    fixture
        .sql
        .execute(
            "UPDATE learner_member_features SET expires_at=?2 WHERE user_id=?1",
            params![CUTOFF + 6, NOW + DAY],
        )
        .unwrap();
    let joined = NOW - 2 * DAY;
    fixture.seed_episode(CUTOFF + 8, joined, true).await;
    let raid = db.open_raid(CHAT, joined - 1, "manual", None).await.unwrap();
    db.record_raid_join(raid.id, CHAT, CUTOFF + 8, joined).await.unwrap();
    for user in 100..129 {
        fixture.seed_episode(user, joined, false).await;
        fixture.trust(user);
    }
    let recent_join = NOW - 60;
    fixture.seed_episode(133, recent_join, false).await;
    fixture.seed_pass(133, recent_join, recent_join + 10);
    fixture
        .capture(
            130,
            joined,
            Event::Join {
                identity: identity(130),
                admin: false,
            },
        )
        .await;
    fixture
        .sql
        .execute(
            "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
             VALUES('unknown-profile-passer','direct',?1,130,'passed',?2,?2+60,?2+10,'cap_ok')",
            params![CHAT, joined],
        )
        .unwrap();
    fixture.seed_episode(131, joined, false).await;
    fixture.trust(131);
    fixture
        .sql
        .execute(
            "UPDATE learner_member_features SET join_profile_fetched_at=direct_gate_at+181 WHERE user_id=131",
            [],
        )
        .unwrap();
    // A repeated hit across chats does not add a new account. A pre-shadow first hit in the same chat stays old.
    fixture
        .sql
        .execute(
            "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(1,?1,220,'shadow',?2,?2)",
            params![CHAT, shadow - 1],
        )
        .unwrap();
    for user in (200..209).chain([220]) {
        db.record_join_rule_hits(vec![1], CHAT, user, shadow + 10)
            .await
            .unwrap();
    }
    db.record_join_rule_hits(vec![1], ADMIN_CHAT, 200, shadow + 11)
        .await
        .unwrap();
    assert_eq!(db.live_join_rules().await.unwrap()[0].state, LiveJoinRuleState::Shadow);
    check_join_rule_lifecycle(&fixture.service.settings, db, &fixture.service.bot, NOW, false).await;
    let waiting = db.join_rule_activation_status().await.unwrap().pop().unwrap();
    assert_eq!((waiting.hits, waiting.removed, waiting.controls), (9, 4, 29));
    assert_eq!(
        waiting.blocking_reasons().collect::<Vec<_>>(),
        ["shadow_time", "shadow_hits", "moderator_removals", "known_controls"],
    );
    assert!(fixture.telegram.calls().is_empty());

    fixture.seed_episode(132, joined, false).await;
    // Include a mature ordinary passer who never posted, rather than requiring a trusted rank.
    fixture
        .sql
        .execute(
            "INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
         VALUES('activation-passer','direct',?1,132,'passed',?2,?2+60,?2+10,'cap_ok')",
            params![CHAT, joined],
        )
        .unwrap();
    fixture.positives(CUTOFF + 7..=CUTOFF + 7).await;
    db.record_join_rule_hits(vec![1], CHAT, 209, NOW).await.unwrap();
    check_join_rule_lifecycle(&fixture.service.settings, db, &fixture.service.bot, NOW + 1, false).await;
    assert_eq!(db.join_rule_activation_status().await.unwrap()[0].hits, 9);

    let mut shadow_settings = fixture.service.settings.clone();
    Arc::make_mut(&mut shadow_settings).join_rules = JoinRulesMode::Shadow;
    check_join_rule_lifecycle(&shadow_settings, db, &fixture.service.bot, NOW + 1, true).await;
    let ready = db.join_rule_activation_status().await.unwrap().pop().unwrap();
    assert_eq!((ready.hits, ready.removed, ready.controls), (10, 5, 30));
    assert!(ready.blocking_reasons().next().is_none());
    assert!(fixture.telegram.calls().is_empty());

    fixture.seed_episode(CUTOFF + 9, joined, true).await;
    fixture.trust(CUTOFF + 9);
    check_join_rule_lifecycle(&fixture.service.settings, db, &fixture.service.bot, NOW + 1, true).await;
    let veto = db.join_rule_activation_status().await.unwrap().pop().unwrap();
    assert_eq!(veto.blocking_reasons().collect::<Vec<_>>(), ["control_match"]);
    assert!(fixture.telegram.calls().is_empty());
    fixture
        .sql
        .execute(
            "DELETE FROM member_meta WHERE chat_id=?1 AND user_id=?2",
            params![CHAT, CUTOFF + 9],
        )
        .unwrap();

    // The verified pass is still recent at NOW + 1 even though the user joined more than a day ago.
    let recent_match = CUTOFF + 10;
    let decision = NOW + 2 - DAY;
    fixture.seed_episode(recent_match, decision - 10, true).await;
    fixture.seed_pass(recent_match, decision - 10, decision);
    check_join_rule_lifecycle(&fixture.service.settings, db, &fixture.service.bot, NOW + 1, true).await;
    let recent = db.join_rule_activation_status().await.unwrap().pop().unwrap();
    assert_eq!((recent.controls, recent.matching_controls), (30, 1));
    assert_eq!(recent.blocking_reasons().collect::<Vec<_>>(), ["control_match"]);
    assert!(matches!(
        db.early_activate_join_rule(fixture.service.settings.clone(), 1, NOW + 1)
            .await
            .unwrap(),
        ActivationResult::ControlMatched,
    ));
    assert_eq!(db.live_join_rules().await.unwrap()[0].state, LiveJoinRuleState::Shadow);
    check_join_rule_lifecycle(&fixture.service.settings, db, &fixture.service.bot, NOW + 2, true).await;
    let mature = db.join_rule_activation_status().await.unwrap().pop().unwrap();
    assert_eq!((mature.controls, mature.matching_controls), (31, 1));
    assert!(fixture.telegram.calls().is_empty());

    fixture
        .sql
        .execute(
            "UPDATE learner_member_features SET join_profile_fetched_at=direct_gate_at+181 WHERE user_id=?1",
            [recent_match],
        )
        .unwrap();
    check_join_rule_lifecycle(&fixture.service.settings, db, &fixture.service.bot, NOW + 2, true).await;
    let rule = db.live_join_rules().await.unwrap()[0];
    assert_eq!(rule.state, LiveJoinRuleState::Active);
    assert_eq!(rule.rule.cutoff, CUTOFF);
    assert!(db.join_rule_activation_status().await.unwrap().is_empty());
    let calls = fixture.telegram.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "sendMessage");
    assert_eq!(calls[0].1["chat_id"], ADMIN_CHAT);
    assert_eq!(
        calls[0].1["text"],
        texts::join_rule_activated(1, &rule.rule.label(), 10, 5, 30)
    );
}

async fn assert_join_rule_activation_blocked(
    shadow_age: i64,
    hits: i64,
    removed: i64,
    controls: i64,
    control_matches: bool,
    reason: &str,
) {
    let fixture = Fixture::open("http://127.0.0.1:1", false).await;
    let db = &fixture.service.db;
    let shadow = NOW - shadow_age;
    let joined = NOW - 2 * DAY;
    fixture.seed_shadow_rule(shadow);
    fixture.positives(CUTOFF + 1..=CUTOFF + removed).await;
    if removed == 4 {
        fixture.seed_episode(CUTOFF + 5, joined, true).await;
        let raid = db.open_raid(CHAT, joined - 1, "manual", None).await.unwrap();
        db.record_raid_join(raid.id, CHAT, CUTOFF + 5, joined).await.unwrap();
    }
    for user in 100..100 + controls {
        fixture.seed_episode(user, joined, false).await;
        fixture.trust(user);
    }
    if control_matches {
        fixture.seed_episode(CUTOFF + 10, joined, true).await;
        fixture.trust(CUTOFF + 10);
    }
    for user in 200..200 + hits {
        db.record_join_rule_hits(vec![1], CHAT, user, shadow + 1).await.unwrap();
    }
    if hits == 9 {
        for offset in 2..20 {
            db.record_join_rule_hits(vec![1], CHAT, 200, shadow + offset)
                .await
                .unwrap();
        }
    }

    check_join_rule_lifecycle(&fixture.service.settings, db, &fixture.service.bot, NOW, false).await;
    assert_eq!(db.live_join_rules().await.unwrap()[0].state, LiveJoinRuleState::Shadow);
    let check = db.join_rule_activation_status().await.unwrap().pop().unwrap();
    assert_eq!(check.blocking_reasons().collect::<Vec<_>>(), [reason]);
    assert!(fixture.telegram.calls().is_empty());
}

#[tokio::test]
async fn join_rule_activation_requires_full_72_hours_in_shadow() {
    assert_join_rule_activation_blocked(71 * 3600, 10, 5, 30, false, "shadow_time").await;
}

#[tokio::test]
async fn join_rule_activation_requires_ten_distinct_shadow_accounts() {
    assert_join_rule_activation_blocked(3 * DAY, 9, 5, 30, false, "shadow_hits").await;
}

#[tokio::test]
async fn join_rule_activation_requires_five_moderator_removals_even_with_raid_evidence() {
    assert_join_rule_activation_blocked(3 * DAY, 10, 4, 30, false, "moderator_removals").await;
}

#[tokio::test]
async fn join_rule_activation_requires_thirty_known_controls() {
    assert_join_rule_activation_blocked(3 * DAY, 10, 5, 29, false, "known_controls").await;
}

#[tokio::test]
async fn join_rule_activation_refuses_one_matching_control() {
    assert_join_rule_activation_blocked(3 * DAY, 10, 5, 30, true, "control_match").await;
}

#[tokio::test]
async fn early_join_rule_activation_only_bypasses_thresholds_and_retains_any_known_control_veto() {
    let fixture = Fixture::open("http://127.0.0.1:1", false).await;
    fixture.seed_shadow_rule(NOW - 60);
    let db = &fixture.service.db;
    let settings = &fixture.service.settings;
    for mode in [JoinRulesMode::Off, JoinRulesMode::Shadow] {
        let mut configured = settings.clone();
        Arc::make_mut(&mut configured).join_rules = mode;
        assert!(matches!(
            db.early_activate_join_rule(configured.clone(), 1, NOW).await.unwrap(),
            ActivationResult::ModeDisabled,
        ));
        if mode == JoinRulesMode::Off {
            check_join_rule_lifecycle(&configured, db, &fixture.service.bot, NOW, true).await;
            assert!(db.join_rule_activation_status().await.unwrap().is_empty());
        }
    }
    let user = CUTOFF + 1;
    fixture.seed_episode(user, NOW - 3 * DAY, true).await;
    fixture.seed_episode(user, NOW - 2 * DAY, false).await;
    fixture.trust(user);
    assert!(matches!(
        db.early_activate_join_rule(settings.clone(), 1, NOW).await.unwrap(),
        ActivationResult::ControlMatched,
    ));
    let evidence = db.join_rule_activation_status().await.unwrap().pop().unwrap();
    assert_eq!((evidence.controls, evidence.matching_controls), (1, 1));
    assert!(evidence.blocking_reasons().any(|reason| reason == "control_match"));

    fixture.sql.execute(
        "UPDATE learner_member_features SET join_profile_fetched_at=direct_gate_at+181 WHERE user_id=?1 AND episode=1",
        [user],
    ).unwrap();
    let result = db.early_activate_join_rule(settings.clone(), 1, NOW).await.unwrap();
    let ActivationResult::Activated(evidence) = result else {
        panic!("{result:?}")
    };
    assert_eq!(
        (evidence.shadow_age, evidence.hits, evidence.removed, evidence.controls),
        (60, 0, 0, 1)
    );
    assert!(matches!(
        db.early_activate_join_rule(settings.clone(), 1, NOW).await.unwrap(),
        ActivationResult::NotShadow,
    ));
}
