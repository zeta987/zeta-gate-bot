use rusqlite::{Connection, params};
use zeta_gate::clock::Clock;
use zeta_gate::locale::Locale;

use super::join_rule_actions::SECOND_SOURCE;
use super::learner::admin_command;
use super::*;

const DAY: u64 = 86_400;

// These synthetic accounts fall outside the holdout for CHAT and the fixture's learner key.
const ACCOUNTS: [i64; 15] = [
    8_000_000_102,
    8_000_000_103,
    8_000_000_104,
    8_000_000_105,
    8_000_000_108,
    8_000_000_109,
    8_000_000_110,
    8_000_000_111,
    8_000_000_114,
    8_000_000_116,
    8_000_000_117,
    8_000_000_118,
    8_000_000_120,
    8_000_000_121,
    8_000_000_122,
];

async fn join(fixture: &Fixture, user_id: i64) {
    let mut account = user(user_id);
    account["is_premium"] = json!(true);
    join_account(fixture, CHAT, account).await;
}

async fn join_account(fixture: &Fixture, chat: i64, account: Value) {
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat": group(chat), "from": account, "date": fixture.clock.unix_seconds(),
                "old_chat_member": {"status": "left", "user": account},
                "new_chat_member": {"status": "member", "user": account}
            }),
        )
        .await;
}

async fn raid_fixture(ceiling: &str, trigger: &str) -> (tempfile::TempDir, Fixture, Connection) {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("join-rule-raid.db");
    let chats = format!("{CHAT},{SECOND_SOURCE},{CARD_CHAT}");
    let mut fixture = Fixture::open_at(
        "enforce",
        true,
        &[
            ("ALLOWED_CHAT_IDS", &chats),
            ("LEARNER_MODE", "on"),
            ("JOIN_RULES", "auto"),
            ("JOIN_RULE_RAID_BAN_CEILING", ceiling),
            ("RAID_JOINS_PER_MINUTE", trigger),
            ("RAID_JOINS_PER_5_MINUTES", "50"),
            ("RAID_MIN_SECONDS", "10"),
        ],
        &path,
    )
    .await;
    let conn = Connection::open(path).unwrap();
    seed_raid_test_rule(&conn, 1, "latin_name+new_account+premium");
    fixture.start_join_rule_learner();
    (dir, fixture, conn)
}

fn seed_raid_test_rule(conn: &Connection, id: i64, traits: &str) {
    conn.execute(
        "INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
         VALUES(?1,?2,8000000000,'moderator_removal','active',?3,?3,?4,'{}')",
        params![id, traits, NOW - 3_600, NOW - 1],
    )
    .unwrap();
}

async fn join_premium_with_username(fixture: &Fixture, chat: i64, user_id: i64) {
    let mut account = user(user_id);
    account["is_premium"] = json!(true);
    account["username"] = json!("fixture_joiner");
    join_account(fixture, chat, account).await;
}

fn buttons_with_prefix<'a>(message: &'a Value, prefix: &str) -> Vec<&'a Value> {
    message["reply_markup"]["inline_keyboard"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|row| row.as_array().unwrap())
        .filter(|button| {
            button["callback_data"]
                .as_str()
                .is_some_and(|data| data.starts_with(prefix))
        })
        .collect()
}

fn assert_bans(fixture: &Fixture, expected: &[(i64, i64, Option<i64>)], context: &str) {
    let actual = fixture
        .calls("banChatMember")
        .into_iter()
        .map(|call| {
            (
                call["chat_id"].as_i64().unwrap(),
                call["user_id"].as_i64().unwrap(),
                call["until_date"].as_i64(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(actual, expected, "{context}");
}

fn fail_rule_ban_lookup(fixture: &Fixture) {
    fixture.api.wire.push_result(
        "getChatMember",
        Err(TgError::new(0, "fixture membership response lost")),
    );
}

async fn join_with_ambiguous_raid_rule_ban(fixture: &Fixture, account: i64) {
    fixture.verifier.raid_on(CHAT).await.unwrap();
    fixture.clock.advance(Duration::from_secs(1));
    fixture
        .api
        .wire
        .push_result("banChatMember", Err(TgError::new(0, "fixture ban response lost")));
    fail_rule_ban_lookup(fixture);
    join(fixture, account).await;
}

#[tokio::test]
async fn raid_rule_ceiling_is_global_per_rule_and_counts_distinct_accounts() {
    let (_dir, fixture, conn) = raid_fixture("2", "50").await;
    seed_raid_test_rule(&conn, 2, "latin_name+new_account+no_username");
    fixture.verifier.raid_on(CHAT).await.unwrap();
    fixture.verifier.raid_on(SECOND_SOURCE).await.unwrap();
    // These synthetic accounts are outside the holdout in both groups.
    let repeated = ACCOUNTS[1];
    let second = ACCOUNTS[2];
    let overflow = ACCOUNTS[3];
    let other_rule = ACCOUNTS[4];

    join_premium_with_username(&fixture, CHAT, repeated).await;
    // FakeTelegram stores banned status by user ID. The second group has never banned this user.
    fixture.api.banned.lock().unwrap().remove(&repeated);
    join_premium_with_username(&fixture, SECOND_SOURCE, repeated).await;
    assert_eq!(state_and_counts(&conn), ("active".into(), 2, 0));
    join_premium_with_username(&fixture, CHAT, second).await;
    assert_eq!(
        state_and_counts(&conn),
        ("suspended".into(), 3, 0),
        "the ban reaching the cross-group distinct-account ceiling must suspend this rule"
    );
    assert!(fixture.calls("sendMessage").iter().any(|body| {
        body["chat_id"] == CARD_CHAT
            && body["text"]
                .as_str()
                .is_some_and(|text| text.contains("#1") && text.contains("上限"))
    }));
    join_premium_with_username(&fixture, SECOND_SOURCE, overflow).await;
    join_account(&fixture, SECOND_SOURCE, user(other_rule)).await;

    assert_bans(
        &fixture,
        &[
            (CHAT, repeated, None),
            (SECOND_SOURCE, repeated, None),
            (CHAT, second, None),
            (SECOND_SOURCE, overflow, Some(NOW + 60)),
            (SECOND_SOURCE, other_rule, None),
        ],
        "one account uses one spot across groups, a third distinct match gets a 60-second removal, and another rule retains its own ceiling",
    );
    assert_eq!(
        state_and_counts(&conn),
        ("suspended".into(), 3, 0),
        "the other rule still enforces and raid-time bans stay outside ordinary spike accounting"
    );
}

#[tokio::test]
async fn raid_rule_ceiling_releases_capacity_as_bans_age_out() {
    let (_dir, fixture, conn) = raid_fixture("2", "50").await;
    fixture.verifier.raid_on(CHAT).await.unwrap();
    join(&fixture, ACCOUNTS[0]).await;
    fixture.clock.advance(Duration::from_secs(3_600));
    join(&fixture, ACCOUNTS[1]).await;
    assert_eq!(
        state_and_counts(&conn),
        ("active".into(), 2, 0),
        "a ban exactly 60 minutes old no longer occupies a ceiling spot"
    );
    join(&fixture, ACCOUNTS[2]).await;
    join(&fixture, ACCOUNTS[3]).await;

    assert_bans(
        &fixture,
        &[
            (CHAT, ACCOUNTS[0], None),
            (CHAT, ACCOUNTS[1], None),
            (CHAT, ACCOUNTS[2], None),
            (CHAT, ACCOUNTS[3], Some(NOW + 3_600 + 60)),
        ],
        "an accepted raid ban occupies a spot for 60 minutes, and a temporary raid removal takes no spot",
    );
}

#[tokio::test]
async fn raid_rule_bans_do_not_send_or_queue_per_member_notices() {
    let (_dir, fixture, _conn) = raid_fixture("2", "50").await;
    fixture.verifier.raid_on(CHAT).await.unwrap();
    join(&fixture, ACCOUNTS[0]).await;
    let has_notice = |body: &Value| !buttons_with_prefix(body, "ju:").is_empty();
    assert!(
        !fixture.calls("sendMessage").iter().any(has_notice),
        "an accepted raid ban must not send its own admin notice"
    );

    fixture.clock.advance(Duration::from_secs(300));
    fixture.verifier.sweep_once().await.unwrap();
    assert!(fixture.verifier.raid_off(CHAT).await.unwrap());
    fixture.verifier.sweep_once().await.unwrap();
    assert!(
        !fixture.calls("sendMessage").iter().any(has_notice),
        "the notice sweeper must not send an individual raid-ban notice during or after the raid"
    );

    join(&fixture, ACCOUNTS[1]).await;
    fixture.verifier.sweep_once().await.unwrap();
    let notices = fixture
        .calls("sendMessage")
        .into_iter()
        .filter(has_notice)
        .collect::<Vec<_>>();
    assert_eq!(
        notices.len(),
        1,
        "only the ordinary permanent ban sends a per-member notice"
    );
    assert_eq!(
        notices[0]["chat_id"], CARD_CHAT,
        "the normal ban notice reaches the admin chat"
    );
}

#[tokio::test]
async fn manual_and_automatic_raid_end_cards_include_rule_labels_counts_and_bulk_unban() {
    for manual in [true, false] {
        let trigger = if manual { "50" } else { "1" };
        let (_dir, fixture, conn) = raid_fixture("3", trigger).await;
        seed_raid_test_rule(&conn, 2, "latin_name+new_account+no_username");
        if manual {
            fixture.verifier.raid_on(CHAT).await.unwrap();
        }
        join_premium_with_username(&fixture, CHAT, ACCOUNTS[0]).await;
        join_premium_with_username(&fixture, CHAT, ACCOUNTS[1]).await;
        join_account(&fixture, CHAT, user(ACCOUNTS[2])).await;
        let raid = fixture.verifier.active_raids().await.unwrap().pop().unwrap();
        fixture.clock.advance(Duration::from_secs(300));
        if manual {
            assert!(fixture.verifier.raid_off(CHAT).await.unwrap());
        } else {
            fixture.verifier.sweep_once().await.unwrap();
        }

        assert!(
            fixture.verifier.active_raids().await.unwrap().is_empty(),
            "raid must have ended"
        );
        let summary = fixture
            .calls("sendMessage")
            .into_iter()
            .find(|body| body["chat_id"] == CARD_CHAT && body["text"].as_str().unwrap().contains("結束突襲模式"))
            .expect("raid end sends a summary to the admin chat");
        let text = summary["text"].as_str().unwrap();
        assert!(text.contains("加入 3 人｜靜默移出 0 人｜規則封鎖 3 人"), "{text}");
        for (id, label, count) in [
            (1, "純拉丁字母姓名＋新帳號＋Premium", 2),
            (2, "純拉丁字母姓名＋新帳號＋沒有使用者名稱", 1),
        ] {
            let rule = format!("#{id}");
            let count = format!("{count} 次");
            assert!(
                text.lines()
                    .any(|line| line.contains(&rule) && line.contains(label) && line.contains(&count)),
                "raid end must show #{id}'s label and its own ban count: {text}"
            );
            let data = format!("jb:{id}:{}:{}", raid.id, raid.started_at);
            assert!(
                buttons_with_prefix(&summary, "jb:").iter().any(|button| {
                    button["callback_data"] == data && button["text"].as_str().unwrap().contains("本次突襲")
                }),
                "raid end must offer raid-scoped bulk unban for rule #{id}"
            );
        }
        assert_eq!(
            buttons_with_prefix(&summary, "jb:").len(),
            2,
            "one bulk-unban button per rule"
        );
        fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
        let data = format!("jb:1:{}:{}", raid.id, raid.started_at);
        fixture
            .dispatch(
                "callback_query",
                callback(&data, CENTER_ADMIN, CARD_CHAT, fixture.last_sent_id()),
            )
            .await;
        assert_eq!(
            fixture.calls("unbanChatMember").len(),
            2,
            "the raid summary button releases this rule's bans from that raid"
        );
    }
}

#[tokio::test]
async fn raid_end_card_caps_the_rule_list_and_reports_omitted_rules() {
    let (_dir, fixture, conn) = raid_fixture("50", "50").await;
    fixture.verifier.raid_on(CHAT).await.unwrap();
    // Keep exactly one active rule per join, using different persisted keys with matching traits.
    let keys = [
        "latin_name+new_account+premium",
        "latin_name+premium+new_account",
        "premium+latin_name+new_account",
        "premium+new_account+latin_name",
        "new_account+latin_name+premium",
        "new_account+premium+latin_name",
        "latin_name+no_username+premium",
        "latin_name+premium+no_username",
        "premium+latin_name+no_username",
        "premium+no_username+latin_name",
        "no_username+latin_name+premium",
        "no_username+premium+latin_name",
    ];
    for (index, traits) in keys.into_iter().enumerate() {
        if index != 0 {
            conn.execute("UPDATE join_rules SET state='disabled' WHERE state='active'", [])
                .unwrap();
            seed_raid_test_rule(&conn, index as i64 + 1, traits);
        }
        join(&fixture, ACCOUNTS[index]).await;
    }
    assert_eq!(fixture.calls("banChatMember").len(), keys.len());
    assert!(fixture.verifier.raid_off(CHAT).await.unwrap());
    let summary = fixture
        .calls("sendMessage")
        .into_iter()
        .find(|body| body["chat_id"] == CARD_CHAT && body["text"].as_str().unwrap().contains("結束突襲模式"))
        .unwrap();
    let text = summary["text"].as_str().unwrap();
    assert!(
        text.contains("另有 2 條規則未列出"),
        "raid end must say how many rules were omitted from the capped list"
    );
    assert!(text.encode_utf16().count() <= 4_096);
    assert_eq!(buttons_with_prefix(&summary, "jb:").len(), 10);
}

#[tokio::test]
async fn raid_rule_bans_are_recoverable_through_learned_and_appeals_while_raid_is_open() {
    let (_dir, fixture, conn) = raid_fixture("2", "50").await;
    seed_raid_test_rule(&conn, 2, "latin_name+new_account+no_username");
    let bulk_user = ACCOUNTS[0];
    let appeal_user = ACCOUNTS[1];
    fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
    fixture.verifier.raid_on(CHAT).await.unwrap();
    join_premium_with_username(&fixture, CHAT, bulk_user).await;
    join_account(&fixture, CHAT, user(appeal_user)).await;

    fixture
        .dispatch("message", admin_command(301, CENTER_ADMIN, "/learned"))
        .await;
    let learned_id = fixture.last_sent_id();
    assert_eq!(
        Fixture::callback_data(&fixture.card(), "jb:1"),
        "jb:1",
        "/learned exposes the existing bulk-unban control before raid end"
    );
    fixture
        .dispatch("callback_query", callback("jb:1", CENTER_ADMIN, CARD_CHAT, learned_id))
        .await;

    fixture
        .dispatch(
            "message",
            json!({"message_id": 401, "date": NOW, "chat": {"id": appeal_user, "type": "private"},
                "from": user(appeal_user), "text": "/start"}),
        )
        .await;
    let sends = fixture.calls("sendMessage");
    assert!(
        sends.iter().any(|body| {
            body["chat_id"] == appeal_user && body["text"] == texts::group(Locale::ZhTw).appeal_received
        }),
        "a raid-banned user may open an appeal before raid end"
    );
    let appeal = sends
        .iter()
        .filter(|body| body["chat_id"] == CARD_CHAT)
        .flat_map(|body| buttons_with_prefix(body, "jp:"))
        .find_map(|button| button["callback_data"].as_str())
        .expect("raid appeal provides the normal per-user release control");
    fixture
        .dispatch(
            "callback_query",
            callback(appeal, CENTER_ADMIN, CARD_CHAT, fixture.last_sent_id() - 1),
        )
        .await;
    let unbanned = fixture
        .calls("unbanChatMember")
        .iter()
        .map(|body| (body["chat_id"].as_i64().unwrap(), body["user_id"].as_i64().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(
        unbanned,
        [(CHAT, bulk_user), (CHAT, appeal_user)],
        "both recovery controls release their targets"
    );
    assert_eq!(
        fixture.verifier.active_raids().await.unwrap().len(),
        1,
        "recovery works during the open raid"
    );
}

#[tokio::test]
async fn old_raid_end_control_releases_only_current_bans_attributed_to_that_raid() {
    let (_dir, fixture, _conn) = raid_fixture("10", "50").await;
    fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
    fixture.verifier.raid_on(CHAT).await.unwrap();
    let original_raid = fixture.verifier.active_raids().await.unwrap().pop().unwrap();
    let [still_from_raid, rebanned, overridden, ordinary, other_raid] = ACCOUNTS[..5].try_into().unwrap();
    for account in [still_from_raid, rebanned, overridden] {
        join(&fixture, account).await;
    }
    fixture.clock.advance(Duration::from_secs(DAY + 1));
    assert!(fixture.verifier.raid_off(CHAT).await.unwrap());

    let summary = fixture.card();
    let summary_id = fixture.last_sent_id();
    let buttons = buttons_with_prefix(&summary, "jb:");
    assert_eq!(
        buttons.len(),
        1,
        "raid end shows one recovery button for the matching rule"
    );
    let data = buttons[0]["callback_data"].as_str().unwrap();

    fixture.clock.advance(Duration::from_secs(1));
    join(&fixture, ordinary).await;
    fixture
        .db
        .record_ban(
            CHAT,
            overridden,
            "Test",
            None,
            fixture.clock.unix_seconds(),
            Some(ADMIN),
        )
        .await
        .unwrap();
    // Model the previous ban having been lifted. The next raid applies a fresh ban with the same rule.
    fixture.db.remove_ban(CHAT, rebanned).await.unwrap();
    assert!(fixture.api.banned.lock().unwrap().remove(&rebanned));
    fixture.verifier.raid_on(CHAT).await.unwrap();
    join(&fixture, rebanned).await;
    join(&fixture, other_raid).await;
    assert!(
        fixture
            .db
            .ban_record(CHAT, rebanned)
            .await
            .unwrap()
            .is_some_and(|ban| ban.banned_at == fixture.clock.unix_seconds()),
        "the repeated account really has a newer ban from the second raid"
    );
    assert_eq!(
        fixture.calls("banChatMember").len(),
        6,
        "all six rule bans were accepted"
    );

    fixture
        .dispatch("callback_query", callback(data, CENTER_ADMIN, CARD_CHAT, summary_id))
        .await;
    let releases = fixture.calls("unbanChatMember");
    assert_eq!(
        releases
            .iter()
            .map(|body| body["user_id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [still_from_raid],
        "raid-end recovery lifts the older-than-24h ban and preserves the ordinary, moderator, and later raid bans"
    );
    assert_eq!(
        data,
        format!("jb:1:{}:{}", original_raid.id, original_raid.started_at),
        "the button carries the specific raid ID"
    );
    assert_eq!(
        *fixture.api.banned.lock().unwrap(),
        HashSet::from([rebanned, overridden, ordinary, other_raid])
    );
}

#[tokio::test]
async fn stage7_recovered_ban_from_ended_raid_gets_its_own_notice() {
    let (_dir, fixture, _conn) = raid_fixture("10", "50").await;
    let account = ACCOUNTS[0];
    *fixture.api.apply_ban_before_error.lock().unwrap() = Some(account);
    join_with_ambiguous_raid_rule_ban(&fixture, account).await;
    assert!(fixture.verifier.raid_off(CHAT).await.unwrap());
    fixture.clock.advance(Duration::from_secs(10 * 60));
    fixture.verifier.sweep_once().await.unwrap();
    assert!(fixture.db.ban_record(CHAT, account).await.unwrap().is_some());
    assert!(
        fixture
            .calls("sendMessage")
            .iter()
            .any(|body| body["chat_id"] == CARD_CHAT && !buttons_with_prefix(body, "ju:").is_empty()),
        "a confirmed permanent ban must be reachable after the raid card was sent"
    );
}

#[tokio::test]
async fn stage7_raid_reclick_cannot_suspend_a_rule_without_live_bans() {
    let (_dir, fixture, conn) = raid_fixture("10", "50").await;
    fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
    fixture.verifier.raid_on(CHAT).await.unwrap();
    join(&fixture, ACCOUNTS[0]).await;
    assert!(fixture.verifier.raid_off(CHAT).await.unwrap());
    let summary = fixture.card();
    let summary_id = fixture.last_sent_id();
    let buttons = buttons_with_prefix(&summary, "jb:");
    let data = buttons[0]["callback_data"].as_str().unwrap();
    fixture
        .dispatch("callback_query", callback(data, CENTER_ADMIN, CARD_CHAT, summary_id))
        .await;
    assert_eq!(fixture.calls("unbanChatMember").len(), 1);
    assert!(fixture.db.ban_record(CHAT, ACCOUNTS[0]).await.unwrap().is_none());
    conn.execute("UPDATE join_rules SET state='shadow' WHERE id=1", [])
        .unwrap();
    fixture
        .dispatch("callback_query", callback(data, CENTER_ADMIN, CARD_CHAT, summary_id))
        .await;
    assert_eq!(
        state_and_counts(&conn).0,
        "shadow",
        "a raid reclick with no live bans must not suspend the rule"
    );
}

#[tokio::test]
async fn open_manual_raid_sends_daily_rule_summaries_with_actionable_recovery_for_old_bans() {
    let (_dir, fixture, conn) = raid_fixture("10", "50").await;
    seed_raid_test_rule(&conn, 2, "latin_name+new_account+no_username");
    fixture.api.chat_admins.lock().unwrap().insert((CHAT, CENTER_ADMIN));
    fixture.verifier.raid_on(CHAT).await.unwrap();
    let raid = fixture.verifier.active_raids().await.unwrap().pop().unwrap();
    let old_user = ACCOUNTS[0];
    let recent_user = ACCOUNTS[1];
    join_premium_with_username(&fixture, CHAT, old_user).await;

    let summaries = || {
        fixture
            .calls("sendMessage")
            .into_iter()
            .filter(|body| body["chat_id"] == CARD_CHAT && !buttons_with_prefix(body, "jb:").is_empty())
            .collect::<Vec<_>>()
    };
    fixture.clock.advance(Duration::from_secs(DAY - 1));
    fixture.verifier.sweep_once().await.unwrap();
    assert!(summaries().is_empty(), "no periodic card before the first 24 hours");

    fixture.clock.advance(Duration::from_secs(1));
    fixture.verifier.sweep_once().await.unwrap();
    let first = summaries();
    assert_eq!(first.len(), 1, "the 24-hour sweep sends the first raid summary");
    let first_text = first[0]["text"].as_str().unwrap();
    assert!(
        first_text.lines().any(|line| line.contains("#1")
            && line.contains("純拉丁字母姓名＋新帳號＋Premium")
            && line.contains("1 次")),
        "the first summary includes the rule label and its accepted ban count: {first_text}"
    );

    join_account(&fixture, CHAT, user(recent_user)).await;
    fixture.clock.advance(Duration::from_secs(DAY - 1));
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(summaries().len(), 1, "the next summary waits a full day");

    fixture.clock.advance(Duration::from_secs(1));
    fixture.verifier.sweep_once().await.unwrap();
    let second = summaries();
    assert_eq!(second.len(), 2, "the 48-hour sweep sends a second raid summary");
    let second_text = second[1]["text"].as_str().unwrap();
    for (id, label) in [
        (1, "純拉丁字母姓名＋新帳號＋Premium"),
        (2, "純拉丁字母姓名＋新帳號＋沒有使用者名稱"),
    ] {
        assert!(
            second_text
                .lines()
                .any(|line| line.contains(&format!("#{id}")) && line.contains(label) && line.contains("1 次")),
            "the second summary includes each rule's total accepted bans: {second_text}"
        );
    }
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(
        summaries().len(),
        2,
        "sweeping twice at the same time sends one summary"
    );

    let data = format!("jb:1:{}:{}", raid.id, raid.started_at);
    assert_eq!(Fixture::callback_data(&second[1], &data), data);
    fixture
        .dispatch(
            "callback_query",
            callback(&data, CENTER_ADMIN, CARD_CHAT, fixture.last_sent_id()),
        )
        .await;
    let releases = fixture.calls("unbanChatMember");
    assert_eq!(
        releases.len(),
        1,
        "the interim summary releases a ban far older than 24 hours"
    );
    assert_eq!(
        releases[0]["user_id"], old_user,
        "the interim control releases only its own rule's ban"
    );
    assert!(fixture.api.banned.lock().unwrap().contains(&recent_user));
    assert_eq!(
        fixture.verifier.active_raids().await.unwrap()[0].id,
        raid.id,
        "the original raid stays open"
    );
}

fn state_and_counts(conn: &Connection) -> (String, i64, i64) {
    conn.query_row(
        "SELECT state, count(h.user_id), count(h.last_non_raid_ban_at)
         FROM join_rules r LEFT JOIN join_rule_hits h ON r.id=h.rule_id AND h.action='ban'
         WHERE r.id=1 GROUP BY r.id",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

#[tokio::test]
async fn raid_rule_bans_do_not_count_toward_the_spike_breaker() {
    for during_raid in [true, false] {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = dir.path().join("join-rule-spike-raid.db");
        let mut fixture = Fixture::open_at(
            "enforce",
            true,
            &[
                ("LEARNER_MODE", "on"),
                ("RAID_JOINS_PER_MINUTE", "50"),
                ("RAID_JOINS_PER_5_MINUTES", "50"),
            ],
            &path,
        )
        .await;
        let conn = Connection::open(path).unwrap();
        conn.execute(
            "INSERT INTO join_rules(id,traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
             VALUES(1,'latin_name+new_account+premium',8000000000,'moderator_removal','active',?1,?1,?2,'{}')",
            params![NOW - 3_600, NOW - 1],
        )
        .unwrap();
        fixture.start_join_rule_learner();
        if during_raid {
            fixture.verifier.raid_on(CHAT).await.unwrap();
        }

        for account in ACCOUNTS {
            join(&fixture, account).await;
        }

        let expected_bans = if during_raid { 15 } else { 11 };
        let bans = fixture.calls("banChatMember");
        assert_eq!(bans.len(), expected_bans);
        assert!(bans.iter().all(|ban| ban.get("until_date").is_none()));
        if during_raid {
            assert_eq!(state_and_counts(&conn), ("active".into(), 15, 0));
            assert!(fixture.verifier.raid_off(CHAT).await.unwrap());
            fixture.clock.advance(Duration::from_secs(1));
            join(&fixture, 8_000_000_119).await;
            assert_eq!(state_and_counts(&conn), ("active".into(), 16, 1));
        } else {
            assert_eq!(state_and_counts(&conn), ("suspended".into(), 11, 11));
            assert!(fixture.db.active_session(CHAT, ACCOUNTS[11]).await.unwrap().is_some());
        }
    }
}
