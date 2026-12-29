use rusqlite::{Connection, OptionalExtension, params};

use super::join_rule_actions::{SECOND_SOURCE, native_change};
use super::*;

const DAY: i64 = 86_400;
const ACCOUNT: i64 = 8_000_000_001;
const HOLDOUT: i64 = 8_000_000_004; // Stable assignment with the fixture's admin-chat key.
const NAME: &str = "Example 🧭🌙";
// join-name-emoji-v1, sequence 🧭🌙, with the synthetic source-chat key [0x23; 32].
const DIGEST: &str = "81b8e33e1d38acdb60141f5d06e33297";

fn seed_active_rule(conn: &Connection, status: Option<i64>) -> i64 {
    let tx = conn.unchecked_transaction().unwrap();
    let anchor = status.map_or_else(|| format!("name:{DIGEST}"), |id| format!("status:{id}"));
    tx.execute(
        "INSERT INTO join_rules(traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
         VALUES(?1,?2,'moderator_removal','active',?3,?3,?4,'{}')",
        params![
            format!("emoji_v1:{CHAT}:{anchor}+no_username"),
            ACCOUNT,
            NOW - 3 * DAY - 3600,
            NOW - 3600
        ],
    )
    .unwrap();
    let rule = tx.last_insert_rowid();
    for id in 100..110 {
        tx.execute(
            "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at)
             VALUES(?1,?2,?3,'shadow',?4,?4)",
            params![rule, CHAT, id, NOW - DAY],
        )
        .unwrap();
    }
    for id in 200..205 {
        let at = NOW - (5 + id % 2) * DAY;
        tx.execute(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,is_admin,join_has_username,
                join_name_emoji_hmac,join_status_rule,direct_gate_at,join_profile_fetched_at,
                actioned_at,outcome,outcome_at,updated_at,expires_at)
             VALUES(?1,?2,1,?3-60,0,0,?4,?5,?3-60,?3-59,?3,'admin_kick',?3,?3,?6)",
            params![
                CHAT,
                id,
                at,
                if status.is_some() { "" } else { DIGEST },
                status.unwrap_or(0),
                NOW + DAY
            ],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO learner_feature_removals(chat_id,user_id,episode,at) VALUES(?1,?2,1,?3)",
            params![CHAT, id, at],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO bans(chat_id,user_id,banned_at,by_id) VALUES(?1,?2,?3,?4)",
            params![CHAT, id, at, ADMIN],
        )
        .unwrap();
    }
    // Separate cohorts of 20 ordinary posters, 5 trusted members and 30 mature passers.
    // The default fixture has recent posts only, so it cannot bootstrap a 72-hour history.
    for id in 300..355 {
        let joined = NOW - 7 * DAY;
        tx.execute(
            "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,is_admin,join_has_username,
                join_name_emoji_hmac,join_status_rule,direct_gate_at,join_profile_fetched_at,verified,
                first_post_at,profile_sampled_at,updated_at,expires_at)
             VALUES(?1,?2,1,?3,0,0,'',0,?3,?3+1,1,?4,?5,coalesce(?4,?3+60),?6)",
            params![
                CHAT,
                id,
                joined,
                (id < 320).then_some(NOW - 2 * 3600),
                (320..325).contains(&id).then_some(joined + 60),
                NOW + DAY
            ],
        )
        .unwrap();
        if id >= 325 {
            tx.execute(
                "INSERT INTO learner_passer_history(chat_id,user_id,created_at,decided_at,has_session_risk)
                 VALUES(?1,?2,?3,?3+30,0)",
                params![CHAT, id, joined],
            )
            .unwrap();
        }
    }
    tx.execute(
        "INSERT INTO join_rule_activation_checks(rule_id,shadow_age,hits,removed,controls,mature_passers,
             matching_controls,emoji_supported,required_baseline,required_mature)
         SELECT r.id,r.state_changed_at-r.shadow_since,count(DISTINCT h.user_id),5,0,30,0,1,20,30
         FROM join_rules r JOIN join_rule_hits h ON h.rule_id=r.id
         WHERE r.id=?1 AND h.chat_id=?2 AND h.action='shadow'
           AND h.first_at BETWEEN r.shadow_since AND r.state_changed_at GROUP BY r.id",
        params![rule, CHAT],
    )
    .unwrap();
    tx.commit().unwrap();
    rule
}

async fn name_fixture() -> (tempfile::TempDir, Fixture, Connection, i64) {
    let (dir, mut fixture, conn) = join_rule_actions::fixture("enforce", "auto").await;
    // Even identical digests in two groups must not broaden the rule's scope.
    for chat in [CHAT, SECOND_SOURCE] {
        conn.execute(
            "INSERT INTO learner_feature_chat_keys(chat_id,secret,created_at) VALUES(?1,?2,?3)",
            params![chat, &[0x23_u8; 32][..], NOW - 10 * DAY],
        )
        .unwrap();
        fixture.api.chat_admins.lock().unwrap().insert((chat, BOT));
    }
    let rule = seed_active_rule(&conn, None);
    fixture.start_join_rule_learner();
    (dir, fixture, conn, rule)
}

async fn returning_posters(count: i64) -> (tempfile::TempDir, Fixture, Connection, i64) {
    let (dir, fixture, conn, rule) = name_fixture().await;
    // The learner checks active rules immediately on startup. Let that transaction
    // finish before replacing the controls, so it never sees a half-built cohort.
    learner::wait_for(|| {
        conn.query_row(
            "SELECT join_rule_lifecycle_at FROM learner_state WHERE id=1",
            [],
            |row| row.get::<_, Option<i64>>(0),
        )
        .unwrap()
    })
    .await;
    assert_eq!(join_rule_actions::state(&conn, rule), "active");
    // Keep the 30 mature, silent passers. Replace the original verified
    // posters and sampled trusted members with actual messages from older members.
    conn.execute(
        "DELETE FROM learner_member_features WHERE chat_id=?1 AND user_id BETWEEN 300 AND 324",
        [CHAT],
    )
    .unwrap();
    for id in 400..400 + count {
        fixture
            .db
            .record_join(CHAT, id, NOW - 10 * DAY, "join", None, "Test")
            .await
            .unwrap();
        fixture
            .seed_clean_credits(id, 10 * id, 2, if id < 405 { 3 } else { 1 })
            .await;
    }
    let credited: (i64, i64) = conn
        .query_row(
            "SELECT count(*),count(*) FILTER (WHERE m.clean_msgs>=3)
             FROM learner_member_features f JOIN member_meta m USING(chat_id,user_id)
             JOIN members member USING(chat_id,user_id)
             WHERE f.chat_id=?1 AND f.user_id>=400 AND f.verified=0 AND m.clean_msgs>0
               AND f.first_post_at>=member.joined_at AND f.last_post_at>=f.first_post_at
               AND m.last_clean_at=f.last_post_at AND f.flagged_at IS NULL AND f.actioned_at IS NULL",
            [CHAT],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        credited,
        (count, 5),
        "expected current unflagged posters and five trusted members"
    );
    // Include a second observation for the same ordinary poster. It must never
    // supply another person, but an older counterexample must still count.
    let inserted = conn
        .execute(
            "INSERT INTO learner_control_profiles(chat_id,user_id,episode,observed_at,name_emoji_hmac,status_rule,
                 has_username,is_premium,name_kind,name_script,name_styled,photo_bucket,bio_flags,pchat_flags,
                 bio_has_confirmed_destination)
             SELECT chat_id,user_id,episode,?2-age,'',0,0,0,'other','latin_only',0,'0',0,0,0
             FROM learner_member_features CROSS JOIN (SELECT 0 AS age UNION ALL SELECT 60)
             WHERE chat_id=?1 AND (age=0 OR user_id=405) AND (user_id BETWEEN 325 AND 354
               OR (user_id>=400 AND verified=0 AND first_post_at IS NOT NULL))",
            params![CHAT, NOW - 60],
        )
        .unwrap();
    assert_eq!(inserted as i64, 30 + count + 1);
    assert_eq!(join_rule_actions::state(&conn, rule), "active");
    (dir, fixture, conn, rule)
}

#[tokio::test]
async fn twenty_current_posters_including_five_trusted_members_support_a_link_free_name_ban() {
    let (_dir, fixture, conn, rule) = returning_posters(20).await;
    // The joiner's own same-second message must not turn the matching
    // direct-join snapshot into a normal counterexample against itself.
    fixture.seed_clean_credits(ACCOUNT, 5001, 0, 1).await;
    let before = fixture.calls("sendMessage").len();
    join(&fixture, CHAT, ACCOUNT, NAME, NAME).await;
    assert_ban(&fixture, &conn, rule, before).await;
}

#[tokio::test]
async fn repeated_observations_silent_passers_and_the_joiner_cannot_supply_a_twentieth_poster() {
    for include_joiner in [false, true] {
        let (_dir, fixture, conn, _) = returning_posters(19).await;
        if include_joiner {
            // The message and its snapshot arrived before the native join update
            // for the same Telegram second. The account has no prior direct pass.
            fixture.seed_clean_credits(ACCOUNT, 5001, 0, 1).await;
            conn.execute(
                "INSERT INTO learner_control_profiles(chat_id,user_id,episode,observed_at,name_emoji_hmac,
                    has_username,is_premium,name_kind,name_script,name_styled)
                 VALUES(?1,?2,1,?3,'',0,0,'other','latin_only',0)",
                params![CHAT, ACCOUNT, NOW],
            )
            .unwrap();
        }
        join(&fixture, CHAT, ACCOUNT, NAME, NAME).await;
        assert_verification(&fixture, &conn).await;
    }
}

#[tokio::test]
async fn one_ordinary_counterexample_vetoes_a_ban_even_below_two_percent_and_after_resampling() {
    let (_dir, fixture, conn, _) = returning_posters(51).await;
    let changed = conn
        .execute(
            "UPDATE learner_control_profiles SET name_emoji_hmac=?1
             WHERE chat_id=?2 AND user_id=405 AND observed_at=?3",
            params![DIGEST, CHAT, NOW - 120],
        )
        .unwrap();
    assert_eq!(changed, 1);
    join(&fixture, CHAT, ACCOUNT, NAME, NAME).await;
    assert_verification(&fixture, &conn).await;
}

async fn small_group() -> (tempfile::TempDir, Fixture, Connection, i64) {
    let (dir, fixture, conn, rule) = returning_posters(13).await;
    // The 30 mature passes count towards the population. Only nine are risk-free.
    let tx = conn.unchecked_transaction().unwrap();
    let risky = tx
        .execute(
            "UPDATE learner_passer_history SET has_session_risk=1 WHERE chat_id=?1 AND user_id>=334",
            [CHAT],
        )
        .unwrap();
    assert_eq!(risky, 21);
    // A prior peak of 51 speakers and 51 passers requires 13 ordinary and
    // nine mature controls, even though today's population is smaller.
    let sampled = tx
        .execute(
            "WITH RECURSIVE hours(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM hours WHERE n<72)
             INSERT OR REPLACE INTO join_rule_activity(chat_id,hour,sampled_at,speakers,passers)
             SELECT ?1,?2/3600-n,?2-3600*n,CASE WHEN n=0 THEN 13 ELSE 51 END,
                    CASE WHEN n=0 THEN 30 ELSE 51 END FROM hours",
            params![CHAT, NOW],
        )
        .unwrap();
    assert_eq!(sampled, 73);
    tx.commit().unwrap();
    (dir, fixture, conn, rule)
}

#[tokio::test]
async fn dynamic_floors_allow_a_name_ban_but_preserve_a_prior_local_pass_after_restart() {
    let (dir, fixture, conn, rule) = small_group().await;
    let passer = ACCOUNT + 1;
    join(&fixture, CHAT, passer, "Test", "Test").await;
    let gate = fixture.db.active_session(CHAT, passer).await.unwrap().unwrap();
    assert!(fixture.verifier.finalize_pass(&gate, None, None).await.unwrap());
    fixture.db.record_leave(CHAT, passer).await.unwrap();
    drop(fixture);

    let mut restarted = Fixture::open_at(
        "enforce",
        true,
        &[
            ("LEARNER_MODE", "on"),
            ("JOIN_RULES", "auto"),
            ("ALLOWED_CHAT_IDS", "-100123,-100456,-100999"),
        ],
        &dir.path().join("join-rule-actions.db"),
    )
    .await;
    restarted.api.chat_admins.lock().unwrap().insert((CHAT, BOT));
    restarted.start_join_rule_learner();
    join(&restarted, CHAT, passer, NAME, NAME).await;
    assert!(restarted.calls("banChatMember").is_empty());
    let session = restarted.db.active_session(CHAT, passer).await.unwrap().unwrap();
    assert!(session.prompt_message_id.is_some());
    assert_eq!(join_rule_actions::state(&conn, rule), "active");

    let before = restarted.calls("sendMessage").len();
    join(&restarted, CHAT, ACCOUNT, NAME, NAME).await;
    assert_ban(&restarted, &conn, rule, before).await;
}

#[tokio::test]
async fn dynamic_floors_recheck_both_cohorts_and_continuity_before_banning() {
    for sql in [
        "DELETE FROM learner_control_profiles WHERE chat_id=?1 AND user_id=412",
        "UPDATE learner_passer_history SET has_session_risk=1 WHERE chat_id=?1 AND user_id=333",
        "DELETE FROM join_rule_activity WHERE chat_id=?1 AND hour=(SELECT max(hour)-36 FROM join_rule_activity)",
    ] {
        let (_dir, fixture, conn, rule) = small_group().await;
        assert_eq!(conn.execute(sql, [CHAT]).unwrap(), 1);
        let before = fixture.calls("getChatMember").len();
        join(&fixture, CHAT, ACCOUNT, NAME, NAME).await;
        assert!(
            fixture.calls("getChatMember")[before..]
                .iter()
                .any(|body| body["user_id"] == ACCOUNT),
            "{sql}"
        );
        assert_verification(&fixture, &conn).await;
        assert_eq!(join_rule_actions::state(&conn, rule), "active");
    }
}

#[tokio::test]
async fn dynamic_emoji_bans_require_three_distinct_shadow_hits_in_the_activation_assessment() {
    for hits in [Some(3), Some(2), None] {
        let (_dir, fixture, conn, rule) = small_group().await;
        // Later hits on the same rule must not supplement the activation assessment.
        if let Some(hits) = hits {
            conn.execute(
                "UPDATE join_rule_hits SET first_at=?1,last_at=?1
                 WHERE rule_id=?2 AND action='shadow' AND user_id>=100+?3",
                params![NOW - 60, rule, hits],
            )
            .unwrap();
            conn.execute(
                "UPDATE join_rule_activation_checks SET hits=?1,required_baseline=13,required_mature=9,
                     mature_passers=9 WHERE rule_id=?2",
                params![hits, rule],
            )
            .unwrap();
        } else {
            conn.execute("DELETE FROM join_rule_activation_checks WHERE rule_id=?1", [rule])
                .unwrap();
        }
        let before = fixture.calls("sendMessage").len();
        join(&fixture, CHAT, ACCOUNT, NAME, NAME).await;
        if hits == Some(3) {
            assert_ban(&fixture, &conn, rule, before).await;
        } else {
            assert_verification(&fixture, &conn).await;
        }
    }
}

#[tokio::test]
async fn dynamic_floors_never_count_the_joiner_as_the_thirteenth_poster() {
    let (_dir, fixture, conn, _) = small_group().await;
    conn.execute(
        "DELETE FROM learner_control_profiles WHERE chat_id=?1 AND user_id=412",
        [CHAT],
    )
    .unwrap();
    fixture.seed_clean_credits(ACCOUNT, 5001, 0, 1).await;
    conn.execute(
        "INSERT INTO learner_control_profiles(chat_id,user_id,episode,observed_at,name_emoji_hmac,
             has_username,is_premium,name_kind,name_script,name_styled)
         VALUES(?1,?2,1,?3,'',0,0,'other','latin_only',0)",
        params![CHAT, ACCOUNT, NOW],
    )
    .unwrap();
    join(&fixture, CHAT, ACCOUNT, NAME, NAME).await;
    assert_verification(&fixture, &conn).await;
}

#[tokio::test]
async fn dynamic_floors_keep_ordinary_trusted_mature_and_risk_only_counterexamples() {
    for id in [410, 400, 325, 334] {
        let (_dir, fixture, conn, _) = small_group().await;
        let sql = if id >= 400 {
            "UPDATE learner_control_profiles SET name_emoji_hmac=?1 WHERE chat_id=?2 AND user_id=?3"
        } else {
            "UPDATE learner_member_features SET join_name_emoji_hmac=?1 WHERE chat_id=?2 AND user_id=?3"
        };
        let changed = conn.execute(sql, params![DIGEST, CHAT, id]).unwrap();
        assert_eq!(changed, 1);
        join(&fixture, CHAT, ACCOUNT, NAME, NAME).await;
        assert_verification(&fixture, &conn).await;
    }
}

#[tokio::test]
async fn dynamic_floors_do_not_enforce_a_shadow_rule_or_override_an_approval() {
    for approved in [false, true] {
        let (_dir, fixture, conn, rule) = small_group().await;
        if approved {
            fixture.db.approve_member(CHAT, ACCOUNT).await.unwrap();
        } else {
            conn.execute(
                "UPDATE join_rules SET state='shadow',shadow_since=?1,state_changed_at=?1 WHERE id=?2",
                params![NOW - 3600, rule],
            )
            .unwrap();
        }
        join(&fixture, CHAT, ACCOUNT, NAME, NAME).await;
        assert_verification(&fixture, &conn).await;
    }
}

#[tokio::test]
async fn a_dynamic_rule_returns_to_shadow_when_a_holdout_passes() {
    let (_dir, fixture, conn, rule) = small_group().await;
    join(&fixture, CHAT, HOLDOUT, NAME, NAME).await;
    let held = fixture.db.active_session(CHAT, HOLDOUT).await.unwrap().unwrap();
    assert!(held.prompt_message_id.is_some());
    assert!(fixture.verifier.finalize_pass(&held, None, None).await.unwrap());
    assert_eq!(join_rule_actions::state(&conn, rule), "shadow");
    let reviews: i64 = conn
        .query_row(
            "SELECT count(*) FROM join_rule_holdout_reviews WHERE rule_id=?1 AND session_id=?2",
            params![rule, held.sid],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(reviews, 1);
    join(&fixture, CHAT, ACCOUNT, NAME, NAME).await;
    assert_verification(&fixture, &conn).await;
}

async fn join(fixture: &Fixture, chat: i64, id: i64, name: &str, current: &str) {
    let mut account = user(id);
    account["first_name"] = json!(name);
    let mut live = account.clone();
    live["first_name"] = json!(current);
    fixture.api.member_overrides.lock().unwrap().insert(
        (chat, id),
        Ok(json!({"status":"restricted","user":live,"is_member":true,"until_date":0,"can_send_messages":false})),
    );
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(chat),"from":account,"date":NOW,
                "old_chat_member":{"status":"left","user":account},
                "new_chat_member":{"status":"member","user":account}
            }),
        )
        .await;
}

async fn assert_ban(fixture: &Fixture, conn: &Connection, rule: i64, before: usize) {
    let bans = fixture.calls("banChatMember");
    assert_eq!(bans.len(), 1);
    assert_eq!(bans[0]["chat_id"], CHAT);
    assert_eq!(bans[0]["user_id"], ACCOUNT);
    assert!(bans[0].get("until_date").is_none());
    assert!(fixture.db.last_session(CHAT, ACCOUNT).await.unwrap().is_none());
    let recorded: i64 = conn
        .query_row(
            "SELECT b.join_rule_id FROM bans b JOIN join_rule_hits h
             ON (h.rule_id,h.chat_id,h.user_id)=(b.join_rule_id,b.chat_id,b.user_id)
             WHERE b.chat_id=?1 AND b.user_id=?2 AND h.action='ban'",
            params![CHAT, ACCOUNT],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(recorded, rule);
    let messages = fixture.calls("sendMessage");
    let [notice] = &messages[before..] else {
        panic!("expected only the join-rule notice, without a gate prompt or a review card");
    };
    assert_eq!(notice["chat_id"], CARD_CHAT);
    assert!(
        notice["text"]
            .as_str()
            .unwrap()
            .contains(&format!("入群規則 #{rule} 已自動永久封鎖成員"))
    );
    assert!(!notice["text"].as_str().unwrap().contains(DIGEST));
    let buttons = &notice["reply_markup"]["inline_keyboard"][0];
    assert_eq!(
        buttons[0]["callback_data"],
        Fixture::stamped_button(notice, "ju", [rule, CHAT, ACCOUNT])
    );
    assert_eq!(buttons[1]["callback_data"], format!("jb:{rule}"));
}

#[tokio::test]
async fn exact_name_bans_without_a_link_until_one_human_removal_is_reversed() {
    let (_dir, fixture, conn, rule) = name_fixture().await;
    join(&fixture, CHAT, ACCOUNT, NAME, NAME).await;
    assert_ban(&fixture, &conn, rule, 0).await;

    native_change(&fixture, ADMIN, 200, "kicked", "left").await;
    let reversed: i64 = conn
        .query_row(
            "SELECT reversed_at FROM learner_member_features WHERE chat_id=?1 AND user_id=200",
            [CHAT],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(reversed, NOW);
    join(&fixture, CHAT, ACCOUNT + 1, NAME, NAME).await;
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    let session = fixture.db.active_session(CHAT, ACCOUNT + 1).await.unwrap().unwrap();
    assert!(session.prompt_message_id.is_some());
}

#[tokio::test]
async fn revoked_bot_rights_prevent_an_otherwise_eligible_name_ban() {
    let (_dir, fixture, _conn, _) = name_fixture().await;
    fixture.api.restrict_revoked.lock().unwrap().insert(BOT);
    join(&fixture, CHAT, ACCOUNT, NAME, NAME).await;
    assert!(
        fixture
            .calls("getChatMember")
            .iter()
            .any(|body| body["chat_id"] == CHAT && body["user_id"] == BOT)
    );
    assert!(fixture.calls("banChatMember").is_empty());
    let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
    assert!(session.prompt_message_id.is_some());
}

#[tokio::test]
async fn name_match_is_local_ordered_and_rechecked_against_the_muted_member() {
    let (_dir, fixture, conn, rule) = name_fixture().await;
    let reversed = "Example 🌙🧭";
    for (chat, id, name, live) in [
        (SECOND_SOURCE, ACCOUNT, NAME, NAME),
        (CHAT, ACCOUNT, reversed, reversed),
        (CHAT, ACCOUNT + 1, NAME, reversed),
        (CHAT, HOLDOUT, NAME, NAME),
    ] {
        join(&fixture, chat, id, name, live).await;
        let session = fixture.db.active_session(chat, id).await.unwrap().unwrap();
        assert!(session.prompt_message_id.is_some());
        if id == HOLDOUT {
            let sid: String = conn.query_row(
                "SELECT holdout_sid FROM join_rule_hits WHERE rule_id=?1 AND chat_id=?2 AND user_id=?3 AND action='holdout'",
                params![rule, CHAT, id], |row| row.get(0),
            ).unwrap();
            assert_eq!(sid, session.sid);
            assert!(fixture.verifier.finalize_pass(&session, None, None).await.unwrap());
        }
    }
    assert!(fixture.calls("banChatMember").is_empty());
    assert_eq!(join_rule_actions::state(&conn, rule), "shadow");
}

async fn status_fixture() -> (tempfile::TempDir, Fixture, Connection, i64) {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = dir.path().join("join-emoji.db");
    let fixture = Fixture::open_at(
        "confirmed",
        true,
        &[
            ("LEARNER_MODE", "on"),
            ("JOIN_RULES", "auto"),
            ("ALLOWED_CHAT_IDS", "-100123,-100456,-100999"),
            ("SHARED_CONFIRMATION_GROUPS", "-100123,-100456"),
        ],
        &path,
    )
    .await;
    fixture.enable_review_owner(CENTER_ADMIN);
    fixture
        .dispatch(
            "message",
            learner::admin_command(301, CENTER_ADMIN, "/teachstatus emoji 12345"),
        )
        .await;
    let conn = Connection::open(path).unwrap();
    let status: i64 = conn
        .query_row(
            "SELECT id FROM status_rules WHERE display_emoji_id='12345'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    (dir, fixture, conn, status)
}

fn start_status_worker(fixture: &mut Fixture) -> tokio::task::JoinHandle<()> {
    fixture.start_join_rule_learner();
    let (dispatcher, worker) = fixture.bot.clone().launch_profile_worker_for_lab();
    fixture.bot = dispatcher;
    worker.unwrap()
}

async fn learned_at_first_sample(departed_post_at: i64) -> String {
    let (_dir, mut fixture, conn, status) = status_fixture().await;
    seed_active_rule(&conn, None);
    // All five share the name sequence. Four share a status, and one has a
    // username, so these counts cannot be inferred from the active rule's hits.
    conn.execute(
        "UPDATE learner_member_features SET join_status_rule=?1,join_has_username=(user_id=200)
         WHERE chat_id=?2 AND user_id BETWEEN 200 AND 203",
        params![status, CHAT],
    )
    .unwrap();
    // The current 20 speakers have recent posts. Only a former member can
    // establish an older posting history, independently of the older passes.
    conn.execute(
        "INSERT INTO members(chat_id,user_id,joined_at,source,updated_at)
         SELECT chat_id,user_id,joined_at,'join',first_post_at FROM learner_member_features
         WHERE chat_id=?1 AND first_post_at IS NOT NULL",
        [CHAT],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,first_post_at,last_post_at,
             left_at,leave_kind,updated_at,expires_at)
         VALUES(?1,800,1,?2-60,?2,?2,?3,'left',?3,?4)",
        params![CHAT, departed_post_at, NOW - 60, NOW + DAY],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO members(chat_id,user_id,joined_at,source,updated_at) VALUES(?1,800,?2,'left',?3)",
        params![CHAT, departed_post_at - 60, NOW - 60],
    )
    .unwrap();
    fixture.api.chat_admins.lock().unwrap().insert((CARD_CHAT, ADMIN));
    fixture.start_join_rule_learner();
    let population = learner::wait_for(|| {
        conn.query_row(
            "SELECT speakers,passers FROM join_rule_activity WHERE chat_id=?1 AND sampled_at=?2",
            params![CHAT, NOW],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .unwrap()
    })
    .await;
    assert_eq!(population, (20, 30));
    let retained = conn
        .query_row(
            "SELECT speakers,passers FROM join_rule_activity_seed WHERE chat_id=?1 AND first_at=?2",
            params![CHAT, NOW],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .unwrap();
    assert_eq!(retained, (departed_post_at <= NOW - 3 * DAY).then_some((21, 30)));
    let mut authorized = None;
    for (command, actor) in [(302, ADMIN), (303, CENTER_ADMIN)] {
        fixture
            .dispatch("message", learner::admin_command(command, actor, "/learned"))
            .await;
        let reply = fixture
            .calls("sendMessage")
            .into_iter()
            .find(|body| body["chat_id"] == CARD_CHAT && body["reply_parameters"]["message_id"] == command)
            .expect("both review-group admins must receive their own list");
        let text = reply["text"].as_str().unwrap();
        assert!(text.contains("已學習的規則"), "{text}");
        assert!(!text.contains(DIGEST) && !text.contains("emoji_v1:") && !text.contains("12345"));
        if actor == ADMIN {
            assert!(text.contains("表情符號學習進度（組合前，達標不代表啟用）"), "{text}");
            assert!(text.contains(&format!("群組 {CHAT}")));
            assert!(
                text.contains("近 30 天發言 20 人、通過滿一天 30 人（篩除風險前）"),
                "{text}"
            );
            assert!(
                text.contains("姓名序列 移出 5/5 人、2/2 天，一般 20/10、可信任 5/5、通過 30/8"),
                "{text}"
            );
            assert!(
                text.contains("表情狀態 移出 4/5 人、2/2 天，一般 20/10、可信任 5/5、通過 30/8"),
                "{text}"
            );
            authorized = Some(text.to_owned());
        } else {
            for private in [
                "表情符號學習進度",
                "近 30 天發言",
                "連續觀測",
                "自動封鎖目前仍需",
                "歷史回算",
                "現行門檻為一般",
                "目標影子新命中",
                "影子觀察仍需",
                "姓名序列 移出",
                "表情狀態 移出",
                &format!("群組 {CHAT}"),
            ] {
                assert!(!text.contains(private), "{text}");
            }
        }
    }
    let samples: i64 = conn
        .query_row(
            "SELECT count(*) FROM join_rule_activity WHERE chat_id=?1",
            [CHAT],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(samples, 1, "history must not manufacture hourly observations");
    authorized.unwrap()
}

#[tokio::test]
async fn learned_shows_pre_combination_emoji_counts_only_to_source_admins_without_a_model() {
    let text = learned_at_first_sample(NOW - 2 * 3600).await;
    assert!(
        text.contains("連續觀測 0/72 小時，滿 72 小時才採用目標（一般 10、成熟通過 8）"),
        "{text}"
    );
    assert!(text.contains("目標影子新命中 3 個不同帳號。"), "{text}");
    assert!(text.contains("自動封鎖目前仍需一般 20、成熟通過 30 人。"), "{text}");
    assert!(text.contains("影子觀察仍需 72 小時，新命中 10 個不同帳號。"), "{text}");
    assert!(!text.contains("歷史回算"));
}

#[tokio::test]
async fn learned_applies_retained_history_on_the_first_sample_without_inventing_shadow_hours() {
    let text = learned_at_first_sample(NOW - 6 * DAY).await;
    assert!(
        text.contains("歷史回算（實測 0 小時），提案達標即可開始影子觀察。"),
        "{text}"
    );
    assert!(
        text.contains("目標一般 10、成熟通過 8 人，影子至少 72 小時，新命中 3 個不同帳號。"),
        "{text}"
    );
    assert!(text.contains("實測與影子同步計時，啟用前依實測複核。"), "{text}");
    assert!(text.contains("既有規則暫維持一般 20、成熟 30、影子 10。"), "{text}");
    assert!(!text.contains("滿 72 小時才採用目標") && !text.contains("自動封鎖目前仍需"));
}

fn status_profile(emoji: &str) -> Value {
    json!({"id":ACCOUNT,"type":"private","first_name":"Test","emoji_status_custom_emoji_id":emoji})
}

fn status_lookups(fixture: &Fixture) -> usize {
    fixture
        .calls("getChat")
        .iter()
        .filter(|body| body["chat_id"] == ACCOUNT)
        .count()
}

async fn assert_verification(fixture: &Fixture, conn: &Connection) {
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(fixture.db.ban_record(CHAT, ACCOUNT).await.unwrap().is_none());
    let pending: i64 = conn
        .query_row("SELECT count(*) FROM join_rule_pending_bans", [], |row| row.get(0))
        .unwrap();
    assert_eq!(pending, 0);
    let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
    assert_eq!(session.status, "pending");
    assert!(session.prompt_message_id.is_some());
}

#[tokio::test]
async fn exact_status_bans_after_a_second_lookup_without_a_bio_or_a_review_card() {
    for photo_error in [false, true] {
        let (_dir, mut fixture, conn, status) = status_fixture().await;
        let rule = seed_active_rule(&conn, Some(status));
        let worker = start_status_worker(&mut fixture);
        fixture
            .api
            .chat_overrides
            .lock()
            .unwrap()
            .insert(ACCOUNT, status_profile("12345"));
        if photo_error {
            fixture.api.wire.push_result(
                "getUserProfilePhotos",
                Err(TgError::new(403, "fixture photos unavailable")),
            );
        }
        let before = fixture.calls("sendMessage").len();
        join(&fixture, CHAT, ACCOUNT, "Test", "Test").await;
        worker.abort();
        assert_ban(&fixture, &conn, rule, before).await;
        assert!(status_lookups(&fixture) >= 2);
        if photo_error {
            assert_eq!(fixture.calls("getUserProfilePhotos").len(), 1);
            let partial: bool = conn
                .query_row(
                    "SELECT join_profile_fetched_at IS NULL AND join_status_rule=?3
                     FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
                    params![CHAT, ACCOUNT, status],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                partial,
                "the known status must not mark an incomplete profile as complete"
            );
        }
    }
}

#[tokio::test]
async fn status_expiring_while_member_check_is_pending_keeps_the_verification_gate() {
    let (_dir, mut fixture, conn, status) = status_fixture().await;
    seed_active_rule(&conn, Some(status));
    let worker = start_status_worker(&mut fixture);
    let mut profile = status_profile("12345");
    profile["emoji_status_expiration_date"] = json!(NOW + 1);
    fixture.api.chat_overrides.lock().unwrap().insert(ACCOUNT, profile);
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, paused) = tokio::sync::oneshot::channel();
    *fixture.api.pause_member_check.lock().unwrap() = Some((entered, paused));
    let expire = async {
        tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_lookups(&fixture), 2);
        // Poll the join first and queue a read behind each of the two SQLite
        // reads for the live status (teaching key, then exact rule).
        for _ in 0..2 {
            fixture.db.member_meta(CHAT, ACCOUNT).await.unwrap();
        }
        fixture.clock.advance(Duration::from_secs(1));
        release.send(()).unwrap();
    };
    tokio::join!(biased; join(&fixture, CHAT, ACCOUNT, "Test", "Test"), expire);
    worker.abort();
    assert_verification(&fixture, &conn).await;
}

#[tokio::test]
async fn a_different_live_status_cannot_enforce_the_join_snapshot() {
    let (_dir, mut fixture, conn, status) = status_fixture().await;
    seed_active_rule(&conn, Some(status));
    let worker = start_status_worker(&mut fixture);
    for emoji in ["12345", "67890", "67890"] {
        fixture.api.wire.push_result("getChat", Ok(status_profile(emoji)));
    }
    join(&fixture, CHAT, ACCOUNT, "Test", "Test").await;
    worker.abort();
    assert!(status_lookups(&fixture) >= 2);
    let observed: i64 = conn
        .query_row(
            "SELECT join_status_rule FROM learner_member_features WHERE chat_id=?1 AND user_id=?2",
            params![CHAT, ACCOUNT],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(observed, status);
    assert_verification(&fixture, &conn).await;
}

#[tokio::test]
async fn a_shadow_join_rule_leaves_the_single_status_review_in_place() {
    let (_dir, mut fixture, conn, status) = status_fixture().await;
    let rule = seed_active_rule(&conn, Some(status));
    conn.execute(
        "UPDATE join_rules SET state='shadow',shadow_since=?1,state_changed_at=?1 WHERE id=?2",
        params![NOW, rule],
    )
    .unwrap();
    let worker = start_status_worker(&mut fixture);
    fixture
        .api
        .chat_overrides
        .lock()
        .unwrap()
        .insert(ACCOUNT, status_profile("12345"));
    let before = fixture.calls("sendMessage").len();
    join(&fixture, CHAT, ACCOUNT, "Test", "Test").await;
    worker.abort();
    assert!(fixture.calls("banChatMember").is_empty());
    let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
    assert_eq!(session.status, "review");
    let messages = fixture.calls("sendMessage");
    let [card] = &messages[before..] else {
        panic!("expected one status review");
    };
    assert_eq!(card["chat_id"], CARD_CHAT);
    assert!(
        card["text"]
            .as_str()
            .unwrap()
            .contains(&format!("表情符號狀態符合共用規則 #{status}"))
    );
}
