use rusqlite::{Connection, params};
use zeta_gate::clock::Clock;
use zeta_gate::tg::types::User;

use super::learner::{admin_command, wait_for};
use super::*;

const ACCOUNT: i64 = 8_000_000_001;
const HOLDOUT: i64 = ACCOUNT + 1; // Enforced by rule 1, sampled by rule 2.
const IDENTITY: &str = "latin_name+new_account+premium";
const PROFILE: &str = "bio_destination+premium";
const OTHER_CHAT: i64 = -100_456;
const HOUR: i64 = 3_600;
const IDLE: i64 = 14 * 24 * HOUR;
const HOLDOUT_REASON: &str = "保留對照的成員通過了驗證";

async fn setup() -> (tempfile::TempDir, Fixture, Connection) {
    let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = temp.path().join("join-rule-safety.db");
    let fixture = Fixture::open_at(
        "enforce",
        true,
        &[("LEARNER_MODE", "on"), ("ALLOWED_CHAT_IDS", "-100123,-100999,-100456")],
        &path,
    )
    .await;
    let conn = Connection::open(path).unwrap();
    (temp, fixture, conn)
}

fn seed_rule(conn: &Connection, traits: &str, shadow_since: i64, activated: i64) -> i64 {
    conn.execute(
        "INSERT INTO join_rules(traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
         VALUES (?1,?2,'moderator_removal','active',?3,?3,?4,'{}')",
        params![traits, ACCOUNT, shadow_since, activated],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn seed_hit(conn: &Connection, rule: i64, chat: i64, user: i64, action: &str, first: i64, last: i64) {
    conn.execute(
        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(?1,?2,?3,?4,?5,?6)",
        params![rule, chat, user, action, first, last],
    )
    .unwrap();
}

fn state(conn: &Connection, rule: i64) -> (String, Option<String>, i64) {
    conn.query_row(
        "SELECT state,suspension_reason,shadow_since FROM join_rules WHERE id=?1",
        [rule],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

async fn join(fixture: &Fixture, chat: i64, id: i64) {
    let mut account = user(id);
    account["is_premium"] = json!(true);
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(chat),"from":account,"date":fixture.clock.unix_seconds(),
                "old_chat_member":{"status":"left","user":account},
                "new_chat_member":{"status":"member","user":account}
            }),
        )
        .await;
}

#[tokio::test]
async fn a_matching_holdout_overrides_other_bans_and_all_pass_paths_suspend_its_rule() {
    for pass in ["proof", "bot admin", "native"] {
        let (_temp, fixture, conn) = setup().await;
        let enforcing = seed_rule(&conn, IDENTITY, NOW - HOUR, NOW - 1);
        let sampled = seed_rule(&conn, "latin_name+no_username+premium", NOW - HOUR, NOW - 1);
        assert_eq!((enforcing, sampled), (1, 2));

        join(&fixture, CHAT, HOLDOUT).await;
        assert!(fixture.calls("banChatMember").is_empty());
        let session = fixture.db.active_session(CHAT, HOLDOUT).await.unwrap().unwrap();
        assert!(session.prompt_message_id.is_some());
        let hit: (i64, String, i64, String) = conn
            .query_row(
                "SELECT rule_id,action,last_at,holdout_sid FROM join_rule_hits",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(hit, (sampled, "holdout".into(), NOW, session.sid.clone()));

        fixture.clock.advance(Duration::from_secs(1));
        if pass == "native" {
            fixture
                .dispatch(
                    "chat_member",
                    json!({
                        "chat":group(CHAT),"from":user(ADMIN),"date":NOW+1,
                        "old_chat_member":{"status":"restricted","user":user(HOLDOUT),"is_member":true},
                        "new_chat_member":{"status":"member","user":user(HOLDOUT)}
                    }),
                )
                .await;
        } else {
            let admin = (pass == "bot admin").then(|| serde_json::from_value::<User>(user(ADMIN)).unwrap());
            assert!(
                fixture
                    .verifier
                    .finalize_pass(&session, None, admin.as_ref())
                    .await
                    .unwrap()
            );
        }
        assert_eq!(
            fixture.db.get_session(&session.sid).await.unwrap().unwrap().status,
            "passed",
            "{pass}"
        );
        assert_eq!(state(&conn, enforcing).0, "active", "{pass}");
        assert_eq!(
            state(&conn, sampled),
            ("suspended".into(), Some(HOLDOUT_REASON.into()), NOW - HOUR)
        );
        assert!(
            fixture.calls("sendMessage").iter().any(|body| {
                body["chat_id"] == CARD_CHAT && body["text"].as_str().is_some_and(|text| text.contains(HOLDOUT_REASON))
            }),
            "{pass}"
        );
    }
}

#[tokio::test]
async fn a_confirmed_profile_holdout_also_overrides_an_identity_ban() {
    let (_temp, mut fixture, conn) = setup().await;
    seed_rule(&conn, IDENTITY, NOW - HOUR, NOW - 1);
    let rule = seed_rule(&conn, PROFILE, NOW - HOUR, NOW - 1);
    let (dispatcher, worker) = fixture.bot.clone().launch_profile_worker_for_lab();
    fixture.bot = dispatcher;
    fixture.api.wire.push_result(
        "getChat",
        Ok(json!({"id":HOLDOUT,"type":"private","first_name":"Example","bio":"t.me/example_seller"})),
    );

    join(&fixture, CHAT, HOLDOUT).await;

    assert_eq!(fixture.calls("getChat").len(), 1);
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.db.active_session(CHAT, HOLDOUT).await.unwrap().is_some());
    let hit: (i64, String) = conn
        .query_row("SELECT rule_id,action FROM join_rule_hits", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(hit, (rule, "holdout".into()));
    worker.unwrap().abort();
}

#[tokio::test]
async fn a_pass_for_a_different_session_cannot_suspend_a_previously_matching_rule() {
    let (_temp, fixture, conn) = setup().await;
    let rule = seed_rule(&conn, IDENTITY, NOW - HOUR, NOW - 1);
    let account = ACCOUNT + 4; // Rule 1 samples this account.
    join(&fixture, CHAT, account).await;
    let session = fixture.db.active_session(CHAT, account).await.unwrap().unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE join_rule_hits SET holdout_sid='fixture-prior-episode' WHERE action='holdout'",
            [],
        )
        .unwrap(),
        1
    );

    assert!(fixture.verifier.finalize_pass(&session, None, None).await.unwrap());
    assert_eq!(state(&conn, rule).0, "active");
}

#[tokio::test]
async fn spike_breaker_counts_recent_distinct_accounts_across_groups_and_blocks_the_next_ban() {
    for (bans, shadow, expected) in [(11, 2, true), (11, 4, false), (9, 1, false)] {
        let (_temp, fixture, conn) = setup().await;
        let start = NOW - 2 * HOUR;
        let activated = start + HOUR;
        let rule = seed_rule(&conn, IDENTITY, start, activated);
        for user in 1..=shadow {
            seed_hit(&conn, rule, CHAT, user, "shadow", start + 1, start + 1);
            seed_hit(&conn, rule, OTHER_CHAT, user, "shadow", start + 2, start + 2);
        }
        seed_hit(&conn, rule, CHAT, 7, "shadow", start - 1, start - 1);
        seed_hit(&conn, rule, CHAT, 8, "shadow", activated + 1, activated + 1);
        for user in 21..21 + bans - 1 {
            let chat = if user % 2 == 0 { OTHER_CHAT } else { CHAT };
            seed_hit(&conn, rule, chat, user, "ban", NOW - HOUR - 30, NOW - 30);
        }
        seed_hit(&conn, rule, OTHER_CHAT, 21, "ban", NOW - 10, NOW - 10);
        seed_hit(&conn, rule, CHAT, 51, "ban", NOW - HOUR - 1, NOW - HOUR - 1);

        if expected {
            tokio::join!(join(&fixture, CHAT, ACCOUNT), join(&fixture, OTHER_CHAT, ACCOUNT + 2));
            let sends = fixture.calls("sendMessage");
            let reason = "封鎖速度異常（每小時 11 個，影子期間平均 2.0 個）";
            assert_eq!(state(&conn, rule), ("suspended".into(), Some(reason.into()), start));
            assert!(
                sends.iter().any(|body| body["chat_id"] == CARD_CHAT
                    && body["text"].as_str().is_some_and(|text| text.contains(reason)))
            );
        } else {
            join(&fixture, CHAT, ACCOUNT).await;
            assert_eq!(state(&conn, rule), ("active".into(), None, start));
        }
        assert_eq!(fixture.calls("banChatMember").len(), 1, "bans={bans}, shadow={shadow}");
    }
}

async fn digest(fixture: &Fixture, id: i64) -> String {
    fixture
        .dispatch("message", admin_command(id, CENTER_ADMIN, "/digest"))
        .await;
    wait_for(|| {
        fixture.calls("sendMessage").into_iter().find_map(|body| {
            (body["reply_parameters"]["message_id"] == id).then(|| body["text"].as_str().unwrap().to_owned())
        })
    })
    .await
}

#[tokio::test]
async fn idle_rules_return_to_a_fresh_shadow_period_while_recent_activity_in_any_chat_delays_it() {
    let (_temp, mut fixture, conn) = setup().await;
    let activated = NOW - IDLE + 1;
    let dismissed = seed_rule(&conn, IDENTITY, activated - HOUR, activated);
    seed_hit(&conn, dismissed, CHAT, ACCOUNT, "shadow", activated - 1, activated - 1);
    let mut live = Vec::new();
    for (trait_rule, action) in [
        (PROFILE, "shadow"),
        ("no_username+premium+styled_name", "holdout"),
        ("bio_destination+latin_name", "ban"),
    ] {
        let id = seed_rule(&conn, trait_rule, activated - HOUR, activated);
        seed_hit(&conn, id, OTHER_CHAT, ACCOUNT, action, NOW - HOUR, NOW - HOUR);
        live.push(id);
    }

    let (dispatcher, worker) = fixture.bot.clone().launch_learner_for_lab("http://127.0.0.1:1");
    fixture.bot = dispatcher;
    digest(&fixture, 701).await;
    assert_eq!(state(&conn, dismissed).0, "active");
    fixture.clock.advance(Duration::from_secs(1));
    digest(&fixture, 702).await;
    assert_eq!(state(&conn, dismissed).0, "active", "lifecycle runs hourly");
    fixture.clock.advance(Duration::from_secs((HOUR - 1) as u64));
    let first_check = digest(&fixture, 703).await;
    assert_eq!(state(&conn, dismissed), ("shadow".into(), None, NOW + HOUR));
    for id in live {
        assert_eq!(state(&conn, id).0, "active");
    }
    assert!(first_check.contains("shadow_age=0s | hits=0"));
    let notice = format!("💤 入群規則 #{dismissed} 已 14 天沒有命中，回到影子模式。");
    assert!(
        fixture
            .calls("sendMessage")
            .iter()
            .any(|body| body["chat_id"] == CARD_CHAT && body["text"] == notice)
    );
    fixture
        .dispatch(
            "callback_query",
            callback(
                &format!("jr:a:{dismissed}"),
                CENTER_ADMIN,
                CARD_CHAT,
                fixture.last_sent_id(),
            ),
        )
        .await;
    assert_eq!(fixture.calls("answerCallbackQuery").last().unwrap()["show_alert"], true);
    assert_eq!(state(&conn, dismissed).0, "shadow");

    fixture.clock.advance(Duration::from_secs(1));
    join(&fixture, CHAT, ACCOUNT).await;
    let hit: (i64, i64) = conn
        .query_row(
            "SELECT first_at,last_at FROM join_rule_hits WHERE rule_id=? AND chat_id=? AND action='shadow'",
            [dismissed, CHAT],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(hit, (NOW + HOUR + 1, NOW + HOUR + 1));
    fixture.clock.advance(Duration::from_secs((72 * HOUR - 1) as u64));
    let renewed = digest(&fixture, 704).await;
    assert!(renewed.contains("shadow_age=259200s | hits=1"));
    assert_eq!(state(&conn, dismissed).0, "shadow");
    worker.unwrap().abort();
}
