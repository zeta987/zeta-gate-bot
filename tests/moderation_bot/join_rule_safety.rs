use rusqlite::{Connection, params};
use zeta_gate::clock::Clock;

use super::learner::{admin_command, wait_for};
use super::*;

const ACCOUNT: i64 = 8_000_000_001;
const HOLDOUT: i64 = 8_000_000_004; // v2 fixture: held out in CHAT, enforced in OTHER_CHAT.
const IDENTITY: &str = "latin_name+new_account+premium";
const PROFILE: &str = "bio_destination+premium";
const OTHER_CHAT: i64 = -100_456;
const HOUR: i64 = 3_600;
const REVIEW: u64 = 24 * HOUR as u64;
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
        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at,last_non_raid_ban_at)
         VALUES(?1,?2,?3,?4,?5,?6,CASE WHEN ?4='ban' THEN ?6 END)",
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
async fn shared_holdout_records_both_active_matches_and_sends_a_verification_prompt() {
    let (_temp, mut fixture, conn) = setup().await;
    let first = seed_rule(&conn, IDENTITY, NOW - HOUR, NOW - 1);
    let second = seed_rule(&conn, "latin_name+no_username+premium", NOW - HOUR, NOW - 1);
    fixture.start_join_rule_learner();

    join(&fixture, CHAT, HOLDOUT).await;
    assert!(
        fixture.calls("banChatMember").is_empty(),
        "neither matching rule can ban the shared holdout"
    );
    let session = fixture.db.active_session(CHAT, HOLDOUT).await.unwrap().unwrap();
    assert!(
        session.prompt_message_id.is_some(),
        "the shared holdout must receive the ordinary gate prompt"
    );
    let hits = conn
        .prepare(
            "SELECT rule_id,holdout_sid FROM join_rule_hits WHERE chat_id=?1 AND action='holdout' ORDER BY rule_id",
        )
        .unwrap()
        .query_map([CHAT], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(hits, [(first, session.sid.clone()), (second, session.sid)]);

    join(&fixture, OTHER_CHAT, HOLDOUT).await;
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert_eq!(fixture.calls("banChatMember")[0]["chat_id"], OTHER_CHAT);
}

fn seed_activation_support(conn: &Connection, rule: i64) {
    let joined = NOW - 4 * HOUR * 24;
    for user in 100..110 {
        seed_hit(conn, rule, CHAT, user, "shadow", NOW - 12 * HOUR, NOW - 12 * HOUR);
    }
    for user in ACCOUNT + 100..ACCOUNT + 105 {
        conn.execute(
            "INSERT INTO learner_member_features
                 (chat_id,user_id,episode,joined_at,join_is_premium,join_name_script,join_has_username,
                  actioned_at,outcome,outcome_at,updated_at,expires_at)
             VALUES(?1,?2,1,?3,1,'latin_only',0,?3+1,'admin_kick',?3+1,?3+1,?4)",
            params![CHAT, user, joined, NOW + IDLE],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO learner_feature_removals VALUES(?1,?2,1,?3+1)",
            params![CHAT, user, joined],
        )
        .unwrap();
    }
    for user in 200..230 {
        conn.execute(
            "INSERT INTO learner_member_features
                 (chat_id,user_id,episode,joined_at,join_is_premium,join_name_script,join_has_username,updated_at,expires_at)
             VALUES(?1,?2,1,?3,0,'latin_only',0,?3,?4)",
            params![CHAT, user, joined, NOW + IDLE],
        ).unwrap();
        conn.execute(
            "INSERT INTO learner_passer_history(chat_id,user_id,created_at,decided_at,has_session_risk)
             VALUES(?1,?2,?3,?3+1,0)",
            params![CHAT, user, joined],
        )
        .unwrap();
    }
}

fn active_rule_with_support(conn: &Connection) -> i64 {
    let rule = seed_rule(conn, IDENTITY, NOW - 24 * HOUR, NOW - HOUR);
    seed_activation_support(conn, rule);
    rule
}

async fn held_session(fixture: &Fixture, conn: &Connection, rules: &[i64], account: i64) -> zeta_gate::db::Session {
    // Seed the exact session hits to exercise review handling independently of the holdout assignment.
    join(fixture, CHAT, account).await;
    let session = fixture.db.active_session(CHAT, account).await.unwrap().unwrap();
    let at = fixture.clock.unix_seconds();
    for &rule in rules {
        conn.execute(
            "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at,holdout_sid)
             VALUES(?1,?2,?3,'holdout',?4,?4,?5)",
            params![rule, CHAT, account, at, session.sid],
        )
        .unwrap();
    }
    session
}

async fn pass(fixture: &Fixture, session: &zeta_gate::db::Session) {
    assert!(fixture.verifier.finalize_pass(session, None, None).await.unwrap());
}

async fn moderation_transition(fixture: &Fixture, chat: i64, account: i64, from: &str, to: &str) {
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(chat),"from":user(ADMIN),"date":fixture.clock.unix_seconds(),
                "old_chat_member":{"status":from,"is_member":true,"user":user(account)},
                "new_chat_member":{"status":to,"user":user(account)}
            }),
        )
        .await;
}

fn holdout_notice(fixture: &Fixture, rule: i64, expected: &str) -> bool {
    fixture.calls("sendMessage").iter().any(|body| {
        body["chat_id"] == CARD_CHAT
            && body["text"].as_str().is_some_and(|text| {
                text.contains(&format!("#{rule} ")) && text.contains(HOLDOUT_REASON) && text.contains(expected)
            })
    })
}

#[tokio::test]
async fn gate_button_approval_suspends_all_holdout_matches_without_review() {
    let (_temp, fixture, conn) = setup().await;
    let first = seed_rule(&conn, IDENTITY, NOW - HOUR, NOW - 1);
    let second = seed_rule(&conn, "latin_name+no_username+premium", NOW - HOUR, NOW - 1);
    let session = held_session(&fixture, &conn, &[first, second], HOLDOUT).await;
    fixture.clock.advance(Duration::from_secs(1));
    fixture
        .dispatch(
            "callback_query",
            callback(
                &format!("g:p:{}", session.sid),
                ADMIN,
                CHAT,
                session.prompt_message_id.unwrap(),
            ),
        )
        .await;
    assert_human_approval_suspends_holdout_matches(&fixture, &conn, &[first, second], "gate button");
}

#[tokio::test]
async fn native_admin_release_suspends_all_holdout_matches_without_review() {
    let (_temp, fixture, conn) = setup().await;
    let first = seed_rule(&conn, IDENTITY, NOW - HOUR, NOW - 1);
    let second = seed_rule(&conn, "latin_name+no_username+premium", NOW - HOUR, NOW - 1);
    let _session = held_session(&fixture, &conn, &[first, second], HOLDOUT).await;
    fixture.clock.advance(Duration::from_secs(1));
    native_holdout_release(&fixture, 401, NOW + 1, true).await;
    assert_human_approval_suspends_holdout_matches(&fixture, &conn, &[first, second], "native release");
}

fn assert_human_approval_suspends_holdout_matches(fixture: &Fixture, conn: &Connection, rules: &[i64], path: &str) {
    let legitimacy = "它命中的帳號後來被判定為正常";
    for &rule in rules {
        let (phase, reason, _) = state(conn, rule);
        assert_eq!(phase, "suspended", "{path} must suspend every held-out rule match");
        assert_eq!(reason.as_deref(), Some(legitimacy));
        assert!(fixture.calls("sendMessage").iter().any(|body| {
            body["chat_id"] == CARD_CHAT && body["text"] == format!("⏸️ 入群規則 #{rule} 已暫停：{legitimacy}")
        }));
        assert!(!holdout_notice(fixture, rule, "24 小時"));
    }
    let count: i64 = conn
        .query_row("SELECT count(*) FROM join_rule_holdout_reviews", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn replayed_native_admin_release_does_not_resuspend_an_owner_reobserved_rule() {
    let (_temp, fixture, conn) = setup().await;
    let rule = active_rule_with_support(&conn);
    let _session = held_session(&fixture, &conn, &[rule], HOLDOUT).await;
    fixture.clock.advance(Duration::from_secs(1));
    native_holdout_release(&fixture, 401, NOW + 1, true).await;
    assert_eq!(state(&conn, rule).0, "suspended");

    fixture.clock.advance(Duration::from_secs(1));
    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jr:s:{rule}"), CENTER_ADMIN, CARD_CHAT, 501),
        )
        .await;
    assert_eq!(state(&conn, rule).0, "shadow");
    native_holdout_release(&fixture, 401, NOW + 1, true).await;
    assert_eq!(
        state(&conn, rule).0,
        "shadow",
        "the same human release must not suspend a reobserved rule again"
    );

    conn.execute(
        "UPDATE join_rule_hits SET last_at=?2 WHERE rule_id=?1 AND action='holdout'",
        [rule, NOW + 3],
    )
    .unwrap();
    fixture.clock.advance(Duration::from_secs(1));
    native_holdout_release(&fixture, 402, NOW + 3, true).await;
    assert_eq!(state(&conn, rule).0, "suspended");
}

#[tokio::test]
async fn holdout_pass_moves_both_matched_rules_to_shadow_and_notifies() {
    let (_temp, fixture, conn) = setup().await;
    let first = seed_rule(&conn, IDENTITY, NOW - HOUR, NOW - 1);
    let second = seed_rule(&conn, "latin_name+no_username+premium", NOW - HOUR, NOW - 1);
    let session = held_session(&fixture, &conn, &[first, second], HOLDOUT).await;
    fixture.clock.advance(Duration::from_secs(1));
    pass(&fixture, &session).await;
    for rule in [first, second] {
        assert_eq!(
            state(&conn, rule).0,
            "shadow",
            "a holdout pass must send every matched rule to shadow (proof)"
        );
        assert!(
            holdout_notice(&fixture, rule, "24 小時"),
            "the admin notice must describe the review deadline"
        );
    }
}

#[tokio::test]
async fn audited_removal_of_the_same_group_and_account_resumes_a_holdout_rule() {
    let (temp, fixture, conn) = setup().await;
    let rule = active_rule_with_support(&conn);
    let session = held_session(&fixture, &conn, &[rule], HOLDOUT).await;
    pass(&fixture, &session).await;
    fixture.clock.advance(Duration::from_secs(1));
    moderation_transition(&fixture, CHAT, HOLDOUT, "member", "kicked").await;

    let restarted = Fixture::open_at(
        "enforce",
        true,
        &[("LEARNER_MODE", "on"), ("ALLOWED_CHAT_IDS", "-100123,-100999,-100456")],
        &temp.path().join("join-rule-safety.db"),
    )
    .await;
    restarted.clock.advance(Duration::from_secs(2));
    restarted.verifier.sweep_once().await.unwrap();
    assert_eq!(
        state(&conn, rule).0,
        "active",
        "the same-account moderator removal must let the rule resume after restart"
    );
}

#[tokio::test]
async fn other_group_or_other_account_removal_does_not_confirm_a_holdout() {
    for (chat, account) in [(OTHER_CHAT, HOLDOUT), (CHAT, ACCOUNT + 202)] {
        let (_temp, fixture, conn) = setup().await;
        let rule = active_rule_with_support(&conn);
        let session = held_session(&fixture, &conn, &[rule], HOLDOUT).await;
        pass(&fixture, &session).await;
        fixture.clock.advance(Duration::from_secs(1));
        if chat == CHAT {
            // An outside-group removal eliminates the held account's control veto.
            // The later removal in the source group still has to belong to the held account.
            moderation_transition(&fixture, OTHER_CHAT, HOLDOUT, "member", "kicked").await;
        }
        moderation_transition(&fixture, chat, account, "member", "kicked").await;
        fixture.verifier.sweep_once().await.unwrap();
        assert_eq!(
            state(&conn, rule).0,
            "shadow",
            "unrelated moderator removals must leave the review open"
        );
        fixture.clock.advance(Duration::from_secs(REVIEW - 1));
        fixture.verifier.sweep_once().await.unwrap();
        assert_eq!(state(&conn, rule).0, "suspended");
    }
}

#[tokio::test]
async fn holdout_confirmation_still_requires_zero_control_hits_and_activation_support() {
    for blocked in ["matching control", "lost support"] {
        let (_temp, fixture, conn) = setup().await;
        let rule = active_rule_with_support(&conn);
        let session = held_session(&fixture, &conn, &[rule], HOLDOUT).await;
        pass(&fixture, &session).await;
        if blocked == "matching control" {
            let control = ACCOUNT + 200;
            conn.execute(
                "INSERT INTO learner_member_features
                    (chat_id,user_id,episode,joined_at,join_is_premium,join_name_script,join_has_username,expires_at,updated_at)
                 VALUES(?1,?2,1,?3,1,'latin_only',0,?4,?3)", params![CHAT, control, NOW-100, NOW+IDLE],
            ).unwrap();
            conn.execute(
                "INSERT INTO member_meta(chat_id,user_id,approved) VALUES(?1,?2,1)",
                params![CHAT, control],
            )
            .unwrap();
        } else {
            conn.execute(
                "DELETE FROM join_rule_hits WHERE rule_id=?1 AND action='shadow'",
                [rule],
            )
            .unwrap();
        }
        fixture.clock.advance(Duration::from_secs(1));
        moderation_transition(&fixture, CHAT, HOLDOUT, "member", "kicked").await;
        fixture.verifier.sweep_once().await.unwrap();
        assert_eq!(
            state(&conn, rule).0,
            "shadow",
            "confirmed removal with {blocked} must leave the rule in shadow"
        );
        fixture.clock.advance(Duration::from_secs(REVIEW - 1));
        fixture.verifier.sweep_once().await.unwrap();
        assert_eq!(state(&conn, rule).0, "suspended");
        assert!(holdout_notice(&fixture, rule, "已暫停"));
    }
}

#[tokio::test]
async fn unconfirmed_holdout_expires_at_twenty_four_hours() {
    let (_temp, fixture, conn) = setup().await;
    let rule = active_rule_with_support(&conn);
    let session = held_session(&fixture, &conn, &[rule], HOLDOUT).await;
    pass(&fixture, &session).await;
    fixture.clock.advance(Duration::from_secs(REVIEW - 1));
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(
        state(&conn, rule).0,
        "shadow",
        "an unconfirmed holdout must remain under observation before the deadline"
    );
    fixture.clock.advance(Duration::from_secs(1));
    fixture.verifier.sweep_once().await.unwrap();
    let (state, reason, _) = state(&conn, rule);
    assert_eq!((state.as_str(), reason.as_deref()), ("suspended", Some(HOLDOUT_REASON)));
    assert!(holdout_notice(&fixture, rule, "已暫停"));
}

#[tokio::test]
async fn human_unban_or_disable_cancels_open_holdout_reviews() {
    for cancel in ["unban", "disable"] {
        let (_temp, fixture, conn) = setup().await;
        let rule = active_rule_with_support(&conn);
        let session = held_session(&fixture, &conn, &[rule], HOLDOUT).await;
        pass(&fixture, &session).await;
        assert_eq!(
            state(&conn, rule).0,
            "shadow",
            "the pending review must still be open before {cancel}"
        );
        fixture.clock.advance(Duration::from_secs(1));
        moderation_transition(&fixture, CHAT, HOLDOUT, "member", "kicked").await;
        fixture.clock.advance(Duration::from_secs(10));
        let expected = if cancel == "unban" {
            moderation_transition(&fixture, CHAT, HOLDOUT, "kicked", "left").await;
            "suspended"
        } else {
            fixture
                .dispatch(
                    "callback_query",
                    callback(&format!("jr:d:{rule}"), CENTER_ADMIN, CARD_CHAT, 501),
                )
                .await;
            "disabled"
        };
        fixture.verifier.sweep_once().await.unwrap();
        assert_eq!(state(&conn, rule).0, expected);
        let reviews: i64 = conn
            .query_row("SELECT count(*) FROM join_rule_holdout_reviews", [], |row| row.get(0))
            .unwrap();
        assert_eq!(reviews, 0);
    }
}

#[tokio::test]
async fn early_approval_cannot_bypass_review_and_owner_reobserve_discards_it() {
    let (_temp, fixture, conn) = setup().await;
    let rule = active_rule_with_support(&conn);
    let session = held_session(&fixture, &conn, &[rule], HOLDOUT).await;
    pass(&fixture, &session).await;
    fixture.clock.advance(Duration::from_secs(1));
    moderation_transition(&fixture, CHAT, HOLDOUT, "member", "kicked").await;
    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jr:a:{rule}"), CENTER_ADMIN, CARD_CHAT, 501),
        )
        .await;
    assert_eq!(
        state(&conn, rule).0,
        "shadow",
        "an early-approval callback cannot end a pending holdout review"
    );
    fixture
        .dispatch(
            "callback_query",
            callback(&format!("jr:s:{rule}"), CENTER_ADMIN, CARD_CHAT, 501),
        )
        .await;
    assert_eq!(state(&conn, rule), ("shadow".into(), None, NOW + 1));
    fixture.clock.advance(Duration::from_secs(REVIEW));
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(state(&conn, rule).0, "shadow");
    let reviews: i64 = conn
        .query_row("SELECT count(*) FROM join_rule_holdout_reviews", [], |row| row.get(0))
        .unwrap();
    assert_eq!(reviews, 0);
}

#[tokio::test]
async fn overlapping_holdout_reviews_require_both_removals_and_honor_the_first_unconfirmed_deadline() {
    for confirm_first in [true, false] {
        let (_temp, fixture, conn) = setup().await;
        let rule = active_rule_with_support(&conn);
        let first = held_session(&fixture, &conn, &[rule], HOLDOUT).await;
        let second_account = HOLDOUT + 23;
        let second = held_session(&fixture, &conn, &[rule], second_account).await;
        pass(&fixture, &first).await;
        fixture.clock.advance(Duration::from_secs(10));
        pass(&fixture, &second).await;
        fixture.clock.advance(Duration::from_secs(1));
        let confirmed_account = if confirm_first { HOLDOUT } else { second_account };
        moderation_transition(&fixture, CHAT, confirmed_account, "member", "kicked").await;
        fixture.verifier.sweep_once().await.unwrap();
        assert_eq!(
            state(&conn, rule).0,
            "shadow",
            "one verified removal cannot close two holdout reviews"
        );
        fixture.clock.advance(Duration::from_secs(REVIEW - 11));
        fixture.verifier.sweep_once().await.unwrap();
        if confirm_first {
            assert_eq!(state(&conn, rule).0, "shadow", "the second review still has time");
            moderation_transition(&fixture, CHAT, second_account, "member", "kicked").await;
            fixture.verifier.sweep_once().await.unwrap();
            assert_eq!(
                state(&conn, rule).0,
                "active",
                "both reviews now have timely confirmations"
            );
        } else {
            assert_eq!(
                state(&conn, rule).0,
                "suspended",
                "the first unconfirmed review expired before the second deadline"
            );
        }
    }
}

#[tokio::test]
async fn a_holdout_session_can_pass_after_a_different_holdout_review_resumes_the_rule() {
    let (_temp, fixture, conn) = setup().await;
    let rule = active_rule_with_support(&conn);
    let first = held_session(&fixture, &conn, &[rule], HOLDOUT).await;
    let second = held_session(&fixture, &conn, &[rule], HOLDOUT + 23).await;
    pass(&fixture, &first).await;
    fixture.clock.advance(Duration::from_secs(1));
    moderation_transition(&fixture, CHAT, HOLDOUT, "member", "kicked").await;
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(state(&conn, rule).0, "active");

    fixture.clock.advance(Duration::from_secs(1));
    pass(&fixture, &second).await;
    assert_eq!(
        state(&conn, rule).0,
        "shadow",
        "a review pause must not invalidate a different session that was held out before the pause"
    );
}

#[tokio::test]
async fn native_release_from_before_the_join_cannot_pass_the_new_session() {
    let (_temp, fixture, conn) = setup().await;
    let rule = active_rule_with_support(&conn);
    let session = held_session(&fixture, &conn, &[rule], HOLDOUT).await;
    native_holdout_release(&fixture, 401, NOW - 1, true).await;
    assert_eq!(
        fixture.db.get_session(&session.sid).await.unwrap().unwrap().status,
        "pending",
        "a native release from before this session cannot pass the new join"
    );
    assert_eq!(state(&conn, rule).0, "active");
    let reviews: i64 = conn
        .query_row("SELECT count(*) FROM join_rule_holdout_reviews", [], |row| row.get(0))
        .unwrap();
    assert_eq!(reviews, 0);
}

#[tokio::test]
async fn native_release_review_uses_the_event_time_when_updates_arrive_late() {
    let (_temp, fixture, conn) = setup().await;
    let rule = active_rule_with_support(&conn);
    let _session = held_session(&fixture, &conn, &[rule], HOLDOUT).await;
    fixture.clock.advance(Duration::from_secs(120));
    native_holdout_release(&fixture, 401, NOW + 1, false).await;
    fixture
        .bot
        .dispatch(Update::from_raw(json!({
            "update_id":402,"chat_member":{
                "chat":group(CHAT),"from":user(ADMIN),"date":NOW+2,
                "old_chat_member":{"status":"administrator","user":user(HOLDOUT)},
                "new_chat_member":{"status":"kicked","user":user(HOLDOUT)}
            }
        })))
        .await;
    fixture.verifier.sweep_once().await.unwrap();
    assert_eq!(
        state(&conn, rule).0,
        "active",
        "a delayed release and removal must be ordered by their event times"
    );
}

async fn native_holdout_release(fixture: &Fixture, update_id: i64, at: i64, human: bool) {
    let mut actor = user(ADMIN);
    actor["is_bot"] = json!(!human);
    // Promotions still open an untrusted-release review when the actor is a bot.
    let status = if human { "member" } else { "administrator" };
    fixture
        .bot
        .dispatch(Update::from_raw(json!({
            "update_id":update_id,"chat_member":{
                "chat":group(CHAT),"from":actor,"date":at,
                "old_chat_member":{"status":"restricted","is_member":true,"user":user(HOLDOUT)},
                "new_chat_member":{"status":status,"user":user(HOLDOUT)}
            }
        })))
        .await;
}

#[tokio::test]
async fn native_release_redelivery_does_not_cancel_its_own_holdout_review() {
    let (_temp, fixture, conn) = setup().await;
    let rule = active_rule_with_support(&conn);
    let _session = held_session(&fixture, &conn, &[rule], HOLDOUT).await;
    fixture.clock.advance(Duration::from_secs(1));
    native_holdout_release(&fixture, 401, NOW + 1, false).await;
    native_holdout_release(&fixture, 401, NOW + 1, false).await;
    assert_eq!(
        state(&conn, rule).0,
        "shadow",
        "a redelivered release must not cancel the review it originally opened"
    );
    fixture.clock.advance(Duration::from_secs(1));
    native_holdout_release(&fixture, 402, NOW + 2, true).await;
    assert_eq!(
        state(&conn, rule).0,
        "suspended",
        "a separate later human release still cancels the review"
    );
}

#[tokio::test]
async fn holdout_from_a_real_join_opens_a_review() {
    let (_temp, mut fixture, conn) = setup().await;
    let rule = seed_rule(&conn, IDENTITY, NOW - HOUR, NOW - 1);
    fixture.start_join_rule_learner();
    join(&fixture, CHAT, HOLDOUT).await;
    let session = fixture.db.active_session(CHAT, HOLDOUT).await.unwrap().unwrap();
    pass(&fixture, &session).await;
    assert_eq!(state(&conn, rule), ("shadow".into(), None, NOW - HOUR));
    assert!(holdout_notice(&fixture, rule, "24 小時"));
}

#[tokio::test]
async fn a_matching_holdout_keeps_its_verification_session_instead_of_opening_name_review() {
    for premium in [false, true] {
        let (_temp, mut fixture, conn) = setup().await;
        let rule = seed_rule(&conn, "premium+promo_name", NOW - HOUR, NOW - 1);
        fixture.api.chat_admins.lock().unwrap().insert((CHAT, BOT));
        fixture.start_join_rule_learner();
        let mut account = user(HOLDOUT);
        account["is_premium"] = json!(premium);
        account["first_name"] = json!("77X 黑充渠道 89");
        fixture
            .dispatch(
                "chat_member",
                json!({
                    "chat":group(CHAT),"from":account,"date":NOW,
                    "old_chat_member":{"status":"left","user":account},
                    "new_chat_member":{"status":"member","user":account}
                }),
            )
            .await;

        assert!(fixture.calls("banChatMember").is_empty());
        let session = fixture.db.active_session(CHAT, HOLDOUT).await.unwrap().unwrap();
        if !premium {
            // Sampling alone must not bypass ordinary name review when the rule did not match.
            assert!(recorded_actions(&conn).is_empty());
            assert_eq!(session.status, "review");
            assert_eq!(session.reason.as_deref(), Some("profile_review"));
            continue;
        }
        assert_eq!(session.status, "pending");
        assert!(session.prompt_message_id.is_some());
        let sid: String = conn
            .query_row(
                "SELECT holdout_sid FROM join_rule_hits WHERE rule_id=? AND chat_id=? AND user_id=? AND action='holdout'",
                params![rule, CHAT, HOLDOUT],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sid, session.sid);
        pass(&fixture, &session).await;
        assert_eq!(state(&conn, rule).0, "shadow");
        assert!(holdout_notice(&fixture, rule, "24 小時"));
    }
}

#[tokio::test]
async fn an_identity_ban_records_shadow_hits_for_other_matching_rules() {
    let (_temp, mut fixture, conn) = setup().await;
    let enforcing = seed_rule(&conn, IDENTITY, NOW - HOUR, NOW - 1);
    let sampled = seed_rule(&conn, "latin_name+no_username+premium", NOW - HOUR, NOW - 1);
    let also_sampled = seed_rule(&conn, "new_account+no_username+premium", NOW - HOUR, NOW - 1);
    fixture.start_join_rule_learner();

    join(&fixture, CHAT, ACCOUNT).await;

    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert!(fixture.db.last_session(CHAT, ACCOUNT).await.unwrap().is_none());
    assert_eq!(
        recorded_actions(&conn),
        [
            (enforcing, "ban".into()),
            (sampled, "shadow".into()),
            (also_sampled, "shadow".into()),
        ]
    );
}

fn recorded_actions(conn: &Connection) -> Vec<(i64, String)> {
    conn.prepare("SELECT rule_id,action FROM join_rule_hits ORDER BY rule_id,action")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn mixed_identity_and_profile_matches_check_the_profile_for_a_shared_holdout() {
    for (account, held) in [(HOLDOUT, true), (ACCOUNT, false)] {
        let (_temp, mut fixture, conn) = setup().await;
        let identity = seed_rule(&conn, IDENTITY, NOW - HOUR, NOW - 1);
        let profile = seed_rule(&conn, PROFILE, NOW - HOUR, NOW - 1);
        fixture.start_join_rule_learner();
        let (dispatcher, worker) = fixture.bot.clone().launch_profile_worker_for_lab();
        fixture.bot = dispatcher;
        fixture.api.wire.push_result(
            "getChat",
            Ok(json!({"id":account,"type":"private","first_name":"Example","bio":"t.me/example_seller"})),
        );

        join(&fixture, CHAT, account).await;

        if held {
            assert_eq!(fixture.calls("getChat").len(), 1);
            assert!(fixture.calls("banChatMember").is_empty());
            let session = fixture.db.active_session(CHAT, account).await.unwrap().unwrap();
            assert!(session.prompt_message_id.is_some());
            assert_eq!(
                recorded_actions(&conn),
                [(identity, "holdout".into()), (profile, "holdout".into())]
            );
        } else {
            assert_eq!(fixture.calls("banChatMember").len(), 1);
            assert!(fixture.db.last_session(CHAT, account).await.unwrap().is_none());
            let actions = recorded_actions(&conn);
            assert!(actions.contains(&(identity, "ban".into())));
            assert!(actions.iter().all(|(_, action)| action != "holdout"));
        }
        worker.unwrap().abort();
    }
}

#[tokio::test]
async fn an_unavailable_or_malformed_holdout_key_leaves_the_match_in_shadow() {
    for corrupt in [false, true] {
        let (_temp, mut fixture, conn) = setup().await;
        let rule = seed_rule(&conn, IDENTITY, NOW - HOUR, NOW - 1);
        if corrupt {
            conn.execute_batch("PRAGMA ignore_check_constraints = ON").unwrap();
            conn.execute(
                "UPDATE learner_feature_chat_keys SET secret=X'00' WHERE chat_id=?1",
                [CARD_CHAT],
            )
            .unwrap();
        } else {
            conn.execute("DELETE FROM learner_feature_chat_keys WHERE chat_id=?1", [CARD_CHAT])
                .unwrap();
            conn.execute_batch(&format!(
                "CREATE TRIGGER reject_holdout_key BEFORE INSERT ON learner_feature_chat_keys WHEN NEW.chat_id={CARD_CHAT}
                 BEGIN SELECT RAISE(ABORT, 'fixture cannot store the holdout key'); END;"
            ))
            .unwrap();
        }
        fixture.start_join_rule_learner();

        join(&fixture, CHAT, ACCOUNT).await;

        assert!(fixture.calls("banChatMember").is_empty());
        let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
        assert!(session.prompt_message_id.is_some());
        assert_eq!(recorded_actions(&conn), [(rule, "shadow".into())]);
    }
}

#[tokio::test]
async fn a_pass_for_a_different_session_cannot_open_a_holdout_review() {
    let (_temp, mut fixture, conn) = setup().await;
    let rule = seed_rule(&conn, IDENTITY, NOW - HOUR, NOW - 1);
    fixture.start_join_rule_learner();
    let account = HOLDOUT;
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
async fn bot_admin_pass_suspends_recorded_shadow_matches_but_proof_does_not() {
    let (_temp, fixture, conn) = setup().await;
    let rule = seed_rule(&conn, IDENTITY, NOW - HOUR, NOW - 1);
    conn.execute("UPDATE join_rules SET state='shadow' WHERE id=?", [rule])
        .unwrap();

    join(&fixture, CHAT, ACCOUNT).await;
    let proof = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
    assert!(fixture.verifier.finalize_pass(&proof, None, None).await.unwrap());
    assert_eq!(state(&conn, rule).0, "shadow");

    let approved = ACCOUNT + 1;
    join(&fixture, CHAT, approved).await;
    let session = fixture.db.active_session(CHAT, approved).await.unwrap().unwrap();
    fixture
        .dispatch(
            "callback_query",
            callback(
                &format!("g:p:{}", session.sid),
                ADMIN,
                CHAT,
                session.prompt_message_id.unwrap(),
            ),
        )
        .await;

    assert_eq!(
        fixture.db.get_session(&session.sid).await.unwrap().unwrap().status,
        "passed"
    );
    let (state, reason, _) = state(&conn, rule);
    assert_eq!(state, "suspended");
    assert_eq!(reason.as_deref(), Some("它命中的帳號後來被判定為正常"));
}

#[tokio::test]
async fn spike_breaker_counts_recent_distinct_accounts_across_groups_and_blocks_the_next_ban() {
    for (bans, shadow, expected) in [(11, 2, true), (11, 4, false), (9, 1, false)] {
        let (_temp, mut fixture, conn) = setup().await;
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
        fixture.start_join_rule_learner();

        if expected {
            tokio::join!(join(&fixture, CHAT, ACCOUNT), join(&fixture, OTHER_CHAT, ACCOUNT + 1));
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
