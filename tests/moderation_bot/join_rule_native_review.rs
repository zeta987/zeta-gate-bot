use rusqlite::{Connection, OptionalExtension, params};

use super::join_rule_actions::{fixture, seed_rule, state};
use super::*;

const DAY: i64 = 86_400;

async fn native_change(fixture: &Fixture, actor: i64, account: i64, from: &str, to: &str, at: i64) {
    fixture
        .bot
        .dispatch(Update::from_raw(json!({
            "update_id": at,
            "chat_member": {
                "chat":group(CHAT),"from":user(actor),"date":at,
                "old_chat_member":{"status":from,"until_date":0,"user":user(account)},
                "new_chat_member":{"status":to,"until_date":0,"user":user(account)}
            }
        })))
        .await;
}

fn hit(conn: &Connection, rule: i64, account: i64, action: &str, at: i64) {
    conn.execute(
        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES(?1,?2,?3,?4,?5,?5)",
        params![rule, CHAT, account, action, at],
    )
    .unwrap();
}

fn exemption(conn: &Connection, rule: i64, account: i64) -> Option<i64> {
    conn.query_row(
        "SELECT until FROM join_rule_exemptions WHERE (rule_id,chat_id,user_id)=(?1,?2,?3)",
        params![rule, CHAT, account],
        |row| row.get(0),
    )
    .optional()
    .unwrap()
}

fn seed_features(conn: &Connection, account: i64, joined: i64, premium: bool) {
    conn.execute(
        "INSERT INTO learner_member_features
             (chat_id,user_id,episode,joined_at,join_is_premium,join_name_script,join_has_username,updated_at,expires_at)
         VALUES(?1,?2,1,?3,?4,'latin_only',0,?3,?5)",
        params![CHAT, account, joined, premium, NOW + 14 * DAY],
    )
    .unwrap();
}

#[tokio::test]
async fn immediate_same_actor_native_kick_keeps_the_shadow_rule_and_learner_evidence() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let rule = seed_rule(&conn, "shadow", SENDER);
    hit(&conn, rule, SENDER, "shadow", NOW);
    seed_features(&conn, SENDER, NOW - 30, true);

    native_change(&fixture, ADMIN, SENDER, "member", "kicked", NOW + 1).await;
    fixture.clock.advance(Duration::from_secs(6));
    native_change(&fixture, ADMIN, SENDER, "kicked", "left", NOW + 6).await;
    native_change(&fixture, ADMIN, SENDER, "kicked", "left", NOW + 6).await;

    assert_eq!(
        state(&conn, rule),
        "shadow",
        "an immediate kick must leave shadow observation intact"
    );
    assert_eq!(
        exemption(&conn, rule, SENDER),
        None,
        "a kick must not exempt the removed member"
    );
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM learner_feature_removals WHERE (chat_id,user_id)=(?1,?2)",
            [CHAT, SENDER],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        1,
        "the kick must still count as a verified moderator removal"
    );
    assert!(
        conn.query_row(
            "SELECT 1 FROM learner_unbans WHERE (chat_id,user_id)=(?1,?2)",
            [CHAT, SENDER],
            |_| Ok(())
        )
        .optional()
        .unwrap()
        .is_none(),
        "the kick must not relabel the account's learner evidence as an unban"
    );
}

#[tokio::test]
async fn stage7_poll_batch_preserves_native_kick_under_current_thread_runtime() {
    for preceding in [0, 32, 80] {
        let (_dir, fixture, conn) = fixture("enforce", "auto").await;
        let rule = seed_rule(&conn, "shadow", SENDER);
        hit(&conn, rule, SENDER, "shadow", NOW);
        fixture.clock.advance(Duration::from_secs(2));
        let event = |id, from: &str, to: &str, at| {
            json!({
                "update_id":id,"chat_member": {
                    "chat":group(CHAT),"from":user(ADMIN),"date":at,
                    "old_chat_member":{"status":from,"until_date":0,"user":user(SENDER)},
                    "new_chat_member":{"status":to,"until_date":0,"user":user(SENDER)}
                }
            })
        };
        let mut batch = (1..=preceding).map(|id| json!({"update_id":id})).collect::<Vec<_>>();
        batch.push(event(preceding + 1, "member", "kicked", NOW + 1));
        batch.push(event(preceding + 2, "kicked", "left", NOW + 2));
        fixture.api.wire.push_result("getUpdates", Ok(json!(batch)));
        fixture
            .api
            .wire
            .push_result("getUpdates", Err(TgError::new(503, "fixture batch drained")));
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let bot = Bot::new(fixture.api.clone(), BOT, "fixture_gate_bot");
        let dispatcher = fixture.bot.clone();
        tokio::time::timeout(
            Duration::from_secs(5),
            zeta_gate::tg::poll::run(&bot, 30, shutdown, move |update| {
                let dispatcher = dispatcher.clone();
                let stop = stop.clone();
                async move {
                    let is_unban = update.update_id == Some(preceding + 2);
                    dispatcher.dispatch(update).await;
                    if is_unban {
                        let _ = stop.send(true);
                    }
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            state(&conn, rule),
            "shadow",
            "poll dispatch must recognize the ban-then-unban kick"
        );
    }
}

#[tokio::test]
async fn native_release_after_five_seconds_still_suspends_a_current_match() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let rule = seed_rule(&conn, "shadow", SENDER);
    hit(&conn, rule, SENDER, "shadow", NOW);
    seed_features(&conn, SENDER, NOW - 30, true);

    native_change(&fixture, ADMIN, SENDER, "member", "kicked", NOW + 1).await;
    fixture.clock.advance(Duration::from_secs(7));
    native_change(&fixture, ADMIN, SENDER, "kicked", "left", NOW + 7).await;

    assert_eq!(
        state(&conn, rule),
        "suspended",
        "an unban after five seconds must qualify for human review"
    );
    assert_eq!(
        conn.query_row(
            "SELECT reversed_at FROM learner_member_features WHERE (chat_id,user_id)=(?1,?2)",
            [CHAT, SENDER],
            |row| row.get::<_, Option<i64>>(0),
        )
        .unwrap(),
        Some(NOW + 7),
        "the learner must still reverse evidence for a later unban"
    );
}

#[tokio::test]
async fn native_kick_confirms_a_pending_holdout_review() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let rule = seed_rule(&conn, "shadow", SENDER);
    conn.execute(
        "UPDATE join_rules SET shadow_since=?2 WHERE id=?1",
        [rule, NOW - 3 * DAY],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO join_rule_holdout_reviews(rule_id,session_id,chat_id,user_id,passed_at,active_since)
         VALUES(?1,'native-review-fixture',?2,?3,?4,?5)",
        params![rule, CHAT, SENDER, NOW, NOW - 3_600],
    )
    .unwrap();
    hit(&conn, rule, SENDER, "holdout", NOW);
    seed_features(&conn, SENDER, NOW - 30, true);

    let joined = NOW - 4 * DAY;
    for account in 100..110 {
        hit(&conn, rule, account, "shadow", NOW - DAY);
    }
    for account in 100..105 {
        seed_features(&conn, account, joined, true);
        conn.execute(
            "UPDATE learner_member_features SET actioned_at=?3,outcome='admin_kick',outcome_at=?3
             WHERE (chat_id,user_id)=(?1,?2)",
            params![CHAT, account, joined + 1],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO learner_feature_removals VALUES(?1,?2,1,?3)",
            params![CHAT, account, joined + 1],
        )
        .unwrap();
    }
    for account in 200..230 {
        seed_features(&conn, account, joined, false);
        conn.execute(
            "INSERT INTO learner_passer_history(chat_id,user_id,created_at,decided_at,has_session_risk)
             VALUES(?1,?2,?3,?3+1,0)",
            params![CHAT, account, joined],
        )
        .unwrap();
    }

    native_change(&fixture, ADMIN, SENDER, "member", "kicked", NOW + 1).await;
    fixture.clock.advance(Duration::from_secs(5));
    native_change(&fixture, ADMIN, SENDER, "kicked", "left", NOW + 5).await;
    conn.execute(
        "INSERT OR IGNORE INTO learner_feature_reversals(chat_id,user_id,at,min_age) VALUES (?1,?2,?3,5)",
        params![CHAT, SENDER, NOW + 5],
    )
    .unwrap();
    fixture.verifier.sweep_once().await.unwrap();

    assert_eq!(
        state(&conn, rule),
        "active",
        "the verified native kick must let the holdout rule resume"
    );
    assert_eq!(
        exemption(&conn, rule, SENDER),
        None,
        "the holdout kick must leave no exemption"
    );
}

#[tokio::test]
async fn untrusted_native_unban_of_an_independent_ban_ignores_an_old_rule_hit() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let rule = seed_rule(&conn, "active", SENDER);
    hit(&conn, rule, SENDER, "ban", NOW);
    fixture
        .db
        .record_ban(CHAT, SENDER, "Test", None, NOW + DAY, Some(ADMIN))
        .await
        .unwrap();
    fixture.clock.advance(Duration::from_secs((DAY + 60) as u64));

    native_change(&fixture, 1087968824, SENDER, "kicked", "left", NOW + DAY + 60).await;

    assert_eq!(
        state(&conn, rule),
        "active",
        "an unrelated unban must not suspend a rule from an old hit"
    );
    assert_eq!(
        exemption(&conn, rule, SENDER),
        None,
        "an unrelated unban must not grant a rule exemption"
    );
}

#[tokio::test]
async fn verified_native_unban_suspends_the_current_hit_after_owner_reobservation() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let old = seed_rule(&conn, "shadow", SENDER);
    let current = seed_rule(&conn, "shadow", SENDER);
    conn.execute("UPDATE join_rules SET shadow_since=?1,state_changed_at=?1", [NOW + 10])
        .unwrap();
    hit(&conn, old, SENDER, "ban", NOW);
    hit(&conn, current, SENDER, "shadow", NOW + 11);
    fixture.clock.advance(Duration::from_secs(20));

    native_change(&fixture, ADMIN, SENDER, "kicked", "left", NOW + 20).await;

    assert_eq!(
        state(&conn, old),
        "shadow",
        "hits before the new shadow period must not suspend the rule"
    );
    assert_eq!(
        state(&conn, current),
        "suspended",
        "a verified human unban must still suspend a current match"
    );
}

#[tokio::test]
async fn stage7_reobserve_excludes_same_second_from_both_release_checks() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let recorded = seed_rule(&conn, "shadow", SENDER);
    let sibling = seed_rule(&conn, "shadow", SENDER + 1);
    let pending = seed_rule(&conn, "shadow", SENDER + 2);
    conn.execute("UPDATE join_rules SET shadow_since=?1, owner_reobserved=1", [NOW])
        .unwrap();
    hit(&conn, recorded, SENDER, "ban", NOW);
    hit(&conn, sibling, SENDER, "shadow", NOW);
    conn.execute(
        "INSERT INTO bans(chat_id,user_id,banned_at,join_rule_id) VALUES(?1,?2,?3,?4)",
        params![CHAT, SENDER, NOW, recorded],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO join_rule_pending_bans(chat_id,user_id,rule_id,requested_at,observed_at,siblings,retry_at)
         VALUES(?1,?2,?3,?4,?4,'[]',?4)",
        params![CHAT, SENDER + 2, pending, NOW],
    )
    .unwrap();
    fixture.clock.advance(Duration::from_secs(1));
    for account in [SENDER, SENDER + 2] {
        native_change(&fixture, ADMIN, account, "kicked", "left", NOW + 1).await;
    }
    for rule in [recorded, sibling, pending] {
        assert_eq!(
            state(&conn, rule),
            "shadow",
            "re-observation excludes evidence in its first second for rule {rule}"
        );
    }
}

#[tokio::test]
async fn untrusted_native_release_of_a_current_rule_ban_or_pending_ban_still_suspends() {
    let (_dir, fixture, conn) = fixture("enforce", "auto").await;
    let recorded = seed_rule(&conn, "active", SENDER);
    let pending = seed_rule(&conn, "active", SENDER + 1);
    let sibling = seed_rule(&conn, "shadow", SENDER + 1);
    hit(&conn, recorded, SENDER, "ban", NOW + 1);
    conn.execute(
        "INSERT INTO bans(chat_id,user_id,banned_at,join_rule_id) VALUES(?1,?2,?3,?4)",
        params![CHAT, SENDER, NOW + 1, recorded],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO join_rule_pending_bans(chat_id,user_id,rule_id,requested_at,observed_at,siblings,retry_at)
         VALUES(?1,?2,?3,?4,?4,'[]',?4+60)",
        params![CHAT, SENDER + 1, pending, NOW + 1],
    )
    .unwrap();
    hit(&conn, sibling, SENDER + 1, "shadow", NOW + 1);
    fixture.clock.advance(Duration::from_secs(10));

    native_change(&fixture, 1087968824, SENDER, "kicked", "left", NOW + 9).await;
    native_change(&fixture, 1087968824, SENDER + 1, "kicked", "left", NOW + 10).await;

    for (rule, account) in [(recorded, SENDER), (pending, SENDER + 1)] {
        assert_eq!(
            state(&conn, rule),
            "suspended",
            "an attributed rule release must still suspend the rule"
        );
        assert_eq!(exemption(&conn, rule, account), Some(NOW + 10 + DAY));
    }
    assert_eq!(
        state(&conn, sibling),
        "suspended",
        "the pending rule's matching sibling must also suspend"
    );
    assert!(fixture.db.ban_record(CHAT, SENDER).await.unwrap().is_none());
    assert_eq!(
        conn.query_row("SELECT count(*) FROM join_rule_pending_bans", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}
