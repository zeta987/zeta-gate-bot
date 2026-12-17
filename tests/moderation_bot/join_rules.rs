use rusqlite::{Connection, params};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeta_gate::clock::Clock;

use super::learner::{admin_command, wait_for};
use super::*;

#[path = "join_rule_enforcement.rs"]
mod enforcement;

const LOCAL_LEARNER: [(&str, &str); 2] = [("LEARNER_MODE", "on"), ("ALLOWED_CHAT_IDS", "-100123,-100999")];
const ACCOUNT: i64 = 8_000_000_001;
const IDENTITY_RULE: &str = "latin_name+new_account+premium";
const PROFILE_RULE: &str = "bio_destination+premium";
const IDENTITY_LABEL: &str = "純拉丁字母姓名＋新帳號＋Premium";

async fn setup(mode: &str, extra: &[(&str, &str)]) -> (tempfile::TempDir, Fixture, Connection) {
    let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let database = temp.path().join("join-rules.db");
    let fixture = Fixture::open_at(mode, true, extra, &database).await;
    let conn = Connection::open(database).unwrap();
    (temp, fixture, conn)
}

fn seed_rule(conn: &Connection, traits: &str, cutoff: i64, state: &str) -> i64 {
    conn.execute(
        "INSERT INTO join_rules(traits,cutoff,evidence_group,state,created_at,shadow_since,state_changed_at,proposal)
         VALUES (?,?,'moderator_removal',?,?4,?4,?4,'{}')",
        params![traits, cutoff, state, NOW],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn hits(conn: &Connection) -> Vec<(i64, i64, String, i64, i64)> {
    conn.prepare("SELECT rule_id,user_id,action,first_at,last_at FROM join_rule_hits ORDER BY rule_id,user_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

async fn join(fixture: &Fixture, id: i64, actor: i64, status: &str) {
    let mut account = user(id);
    account["is_premium"] = json!(true);
    let actor = if actor == id { account.clone() } else { user(actor) };
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT),"from":actor,"date":fixture.clock.unix_seconds(),
                "old_chat_member":{"status":"left","user":account},
                "new_chat_member":{"status":status,"user":account}
            }),
        )
        .await;
}

#[tokio::test]
async fn direct_gate_records_one_shadow_hit_per_account_using_the_frozen_cutoff() {
    let (_temp, fixture, conn) = setup(
        "off",
        &[
            ("JOIN_RULES", "shadow"),
            ("LEARNER_NEW_ACCOUNT_ID_CUTOFF", "9000000000"),
        ],
    )
    .await;
    let rule = seed_rule(&conn, IDENTITY_RULE, ACCOUNT + 1, "shadow");
    let matching = ACCOUNT + 1;
    let admin = ACCOUNT + 2;
    let added = ACCOUNT + 3;
    let approved = ACCOUNT + 4;
    fixture.db.approve_member(CHAT, approved).await.unwrap();

    join(&fixture, ACCOUNT, ACCOUNT, "member").await;
    join(&fixture, matching, matching, "member").await;
    join(&fixture, admin, admin, "administrator").await;
    join(&fixture, added, ADMIN, "member").await;
    join(&fixture, approved, approved, "member").await;
    let rows = wait_for(|| {
        let rows = hits(&conn);
        (!rows.is_empty()).then_some(rows)
    })
    .await;
    assert_eq!(rows, [(rule, matching, "shadow".into(), NOW, NOW)]);
    assert!(fixture.db.active_session(CHAT, matching).await.unwrap().is_some());
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some());
    assert!(fixture.db.active_session(CHAT, admin).await.unwrap().is_none());
    assert!(fixture.db.active_session(CHAT, added).await.unwrap().is_none());
    assert!(fixture.calls("banChatMember").is_empty());

    fixture.clock.advance(Duration::from_secs(10));
    join(&fixture, matching, matching, "member").await;
    let rows = wait_for(|| {
        let rows = hits(&conn);
        rows.iter().any(|row| row.4 == NOW + 10).then_some(rows)
    })
    .await;
    assert_eq!(rows, [(rule, matching, "shadow".into(), NOW, NOW + 10)]);
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn matching_raid_join_records_shadow_without_changing_raid_removal() {
    let (_temp, fixture, conn) = setup("shadow", &LOCAL_LEARNER).await;
    let rule = seed_rule(&conn, IDENTITY_RULE, ACCOUNT + 1, "shadow");
    fixture.verifier.raid_on(CHAT).await.unwrap();
    join(&fixture, ACCOUNT, ACCOUNT, "member").await;
    join(&fixture, ACCOUNT + 1, ACCOUNT + 1, "member").await;

    let rows = wait_for(|| {
        let rows = hits(&conn);
        (!rows.is_empty()).then_some(rows)
    })
    .await;
    assert_eq!(rows, [(rule, ACCOUNT + 1, "shadow".into(), NOW, NOW)]);
    let removals = fixture.calls("banChatMember");
    assert_eq!(removals.len(), 2);
    for (removal, id) in removals.iter().zip([ACCOUNT, ACCOUNT + 1]) {
        assert_eq!(removal["user_id"], id);
        assert_eq!(removal["until_date"], NOW + 60);
    }
    assert!(fixture.calls("restrictChatMember").is_empty());
}

#[tokio::test]
async fn active_identity_rule_bans_before_prompt_and_notifies_admins() {
    for mode in ["enforce", "confirmed"] {
        let (_temp, mut fixture, conn) = setup(mode, &LOCAL_LEARNER).await;
        let rule = seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "active");
        fixture.start_join_rule_learner();
        join(&fixture, ACCOUNT, ACCOUNT, "member").await;

        let mut service = message(501, ACCOUNT, "");
        service.as_object_mut().unwrap().remove("text");
        service["new_chat_members"] = json!([user(ACCOUNT)]);
        fixture.dispatch("message", service).await;

        assert!(fixture.db.last_session(CHAT, ACCOUNT).await.unwrap().is_none());
        assert_eq!(hits(&conn), [(rule, ACCOUNT, "ban".into(), NOW, NOW)]);
        let actor: Option<i64> = conn
            .query_row(
                "SELECT by_id FROM bans WHERE chat_id=? AND user_id=?",
                params![CHAT, ACCOUNT],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(actor, None);
        let calls = fixture.api.wire.calls();
        let mute = calls
            .iter()
            .position(|(method, _)| method == "restrictChatMember")
            .unwrap();
        let ban = calls.iter().position(|(method, _)| method == "banChatMember").unwrap();
        let notice = calls.iter().position(|(method, _)| method == "sendMessage").unwrap();
        assert!(mute < ban && ban < notice);
        assert_eq!(calls[ban].1["user_id"], ACCOUNT);
        assert!(!calls[ban].1.as_object().unwrap().contains_key("until_date"));
        assert_eq!(fixture.calls("banChatMember").len(), 1);
        let sends = fixture.calls("sendMessage");
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0]["chat_id"], CARD_CHAT);
        assert_eq!(
            sends[0]["text"],
            format!(
                "🚫 入群規則 #{rule} 已封鎖成員\n群組 <a href=\"https://web.telegram.org/k/#{CHAT}\">Test</a> <code>{CHAT}</code>\n對象 {} <code>{ACCOUNT}</code>\n條件：{IDENTITY_LABEL}\n若為誤判，請按下方按鈕解除封鎖；解除後這條規則會立即暫停。",
                texts::mention(ACCOUNT, "Test")
            )
        );
        let button = &sends[0]["reply_markup"]["inline_keyboard"][0][0];
        assert_eq!(button["text"], "🔓 誤判解封");
        assert_eq!(
            button["callback_data"],
            Fixture::stamped_button(&sends[0], "ju", [rule, CHAT, ACCOUNT])
        );
        assert!(
            fixture
                .calls("deleteMessage")
                .iter()
                .any(|body| body["chat_id"] == CHAT && body["message_id"] == 501)
        );
    }
}

#[tokio::test]
async fn active_identity_rule_exempts_admin_admin_added_and_approved_members() {
    let (_temp, mut fixture, conn) = setup("enforce", &LOCAL_LEARNER).await;
    seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "active");
    fixture.start_join_rule_learner();
    let added = ACCOUNT + 1;
    let approved = ACCOUNT + 2;
    fixture.db.approve_member(CHAT, approved).await.unwrap();

    join(&fixture, ACCOUNT, ACCOUNT, "administrator").await;
    join(&fixture, added, ADMIN, "member").await;
    join(&fixture, approved, approved, "member").await;

    assert!(hits(&conn).is_empty());
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(
        fixture
            .calls("sendMessage")
            .iter()
            .all(|body| body["chat_id"] != CARD_CHAT)
    );
}

#[tokio::test]
async fn active_rule_records_a_shadow_hit_when_either_switch_prevents_enforcement() {
    for (mode, global) in [("shadow", "auto"), ("off", "auto"), ("enforce", "shadow")] {
        let (_temp, mut fixture, conn) = setup(mode, &[("LEARNER_MODE", "on"), ("JOIN_RULES", global)]).await;
        let rule = seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "active");
        fixture.start_join_rule_learner();
        join(&fixture, ACCOUNT, ACCOUNT, "member").await;

        assert_eq!(hits(&conn), [(rule, ACCOUNT, "shadow".into(), NOW, NOW)]);
        assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some());
        assert!(fixture.calls("banChatMember").is_empty());
        assert!(fixture.calls("sendMessage").iter().any(|body| body["chat_id"] == CHAT));
        assert!(
            fixture
                .calls("sendMessage")
                .iter()
                .all(|body| body["chat_id"] != CARD_CHAT)
        );
    }
}

#[tokio::test]
async fn active_identity_rule_stays_observational_without_learner_or_separate_admin_chat() {
    for (settings, start_worker) in [
        (vec![("LEARNER_MODE", "off")], false),
        (vec![("LEARNER_MODE", "on")], false),
        (vec![("LEARNER_MODE", "on"), ("ADMIN_CHAT_ID", "0")], true),
        (vec![("LEARNER_MODE", "on"), ("ADMIN_CHAT_ID", "-100123")], true),
    ] {
        let (_temp, mut fixture, conn) = setup("enforce", &settings).await;
        let rule = seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "active");
        if start_worker {
            fixture.start_join_rule_learner();
        }

        join(&fixture, ACCOUNT, ACCOUNT, "member").await;

        assert_eq!(hits(&conn), [(rule, ACCOUNT, "shadow".into(), NOW, NOW)]);
        assert!(fixture.calls("banChatMember").is_empty());
        let session = fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().unwrap();
        assert!(session.prompt_message_id.is_some());
    }
}

#[tokio::test]
async fn raid_start_and_end_cards_reach_admin_chat_when_it_is_the_source() {
    let (_temp, fixture, _conn) = setup("off", &[("ADMIN_CHAT_ID", "-100123")]).await;
    fixture.verifier.raid_on(CHAT).await.unwrap();
    assert!(fixture.verifier.raid_off(CHAT).await.unwrap());

    let sends = fixture.calls("sendMessage");
    assert_eq!(sends.len(), 3);
    assert!(sends.iter().all(|body| body["chat_id"] == CHAT));
    assert!(
        sends
            .iter()
            .any(|body| body["text"] == texts::raid_start_card(CHAT, "manual", None))
    );
    assert!(
        sends
            .iter()
            .any(|body| body["text"] == texts::raid_end_card(CHAT, 0, 0, 0, 0))
    );
}

#[tokio::test]
async fn active_rule_ban_counts_in_existing_and_new_raids_without_a_temporary_removal() {
    for (already_active, expected_admin_sends) in [(true, 0), (false, 1)] {
        let (_temp, mut fixture, conn) =
            setup("enforce", &[("LEARNER_MODE", "on"), ("RAID_JOINS_PER_MINUTE", "1")]).await;
        let rule = seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "active");
        fixture.start_join_rule_learner();
        if already_active {
            fixture.verifier.raid_on(CHAT).await.unwrap();
        }
        let calls_before_join = fixture.calls("sendMessage").len();
        join(&fixture, ACCOUNT, ACCOUNT, "member").await;

        let raids = fixture.verifier.active_raids().await.unwrap();
        assert_eq!(raids.len(), 1);
        let raid = &raids[0];
        assert_eq!((raid.joins, raid.rule_bans, raid.silent_removals), (1, 1, 0));
        assert_eq!(hits(&conn), [(rule, ACCOUNT, "ban".into(), NOW, NOW)]);
        assert!(fixture.db.last_session(CHAT, ACCOUNT).await.unwrap().is_none());
        let bans = fixture.calls("banChatMember");
        assert_eq!(bans.len(), 1);
        assert!(!bans[0].as_object().unwrap().contains_key("until_date"));
        let calls = fixture.api.wire.calls();
        let writes: Vec<_> = calls
            .iter()
            .filter(|(method, body)| {
                matches!(method.as_str(), "restrictChatMember" | "banChatMember") && body["user_id"] == ACCOUNT
            })
            .map(|(method, _)| method.as_str())
            .collect();
        assert_eq!(writes, ["restrictChatMember", "banChatMember"]);
        let sends = fixture.calls("sendMessage");
        assert_eq!(sends.len(), calls_before_join + expected_admin_sends);
        assert!(
            sends[calls_before_join..]
                .iter()
                .all(|message| message["chat_id"] == CARD_CHAT)
        );
    }
}

#[tokio::test]
async fn learner_disabled_at_process_or_group_level_keeps_only_identity_shadow_hits() {
    for (learner, group_mode) in [("off", "shadow"), ("on", "off")] {
        let overrides = format!("{CHAT}:{group_mode}");
        let (_temp, mut fixture, conn) = setup(
            "shadow",
            &[
                ("JOIN_RULES", "shadow"),
                ("LEARNER_MODE", learner),
                ("ALLOWED_CHAT_IDS", "-100123,-100999"),
                ("MODERATION_MODE_OVERRIDES", &overrides),
            ],
        )
        .await;
        let rule = seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "shadow");
        seed_rule(&conn, PROFILE_RULE, ACCOUNT, "shadow");
        let (dispatcher, worker) = fixture.bot.clone().launch_profile_worker_for_lab();
        fixture.bot = dispatcher;
        if learner == "on" {
            assert!(worker.is_some(), "the other group has the profile worker enabled");
        } else {
            assert!(worker.is_none(), "a disabled learner must not start its profile worker");
        }

        join(&fixture, ACCOUNT, ACCOUNT, "member").await;

        assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some());
        assert_eq!(hits(&conn), [(rule, ACCOUNT, "shadow".into(), NOW, NOW)]);
        let rows: i64 = conn
            .query_row(
                "SELECT count(*) FROM learner_member_features WHERE chat_id=? AND user_id=?",
                params![CHAT, ACCOUNT],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0, "LEARNER_MODE={learner}, moderation={group_mode}");
        assert!(fixture.calls("getChat").is_empty());
        assert!(fixture.calls("getUserProfilePhotos").is_empty());
        if let Some(worker) = worker {
            worker.abort();
            assert!(worker.await.unwrap_err().is_cancelled());
        }
    }
}

#[tokio::test]
async fn failed_direct_restriction_stops_gate_observation_and_lookup() {
    let (_temp, mut fixture, conn) = setup("shadow", &LOCAL_LEARNER).await;
    seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "shadow");
    seed_rule(&conn, PROFILE_RULE, ACCOUNT, "shadow");
    let (dispatcher, worker) = fixture.bot.clone().launch_profile_worker_for_lab();
    fixture.bot = dispatcher;
    let worker = worker.unwrap();
    fixture.api.wire.push_result(
        "restrictChatMember",
        Err(TgError::new(400, "fixture could not restrict the member")),
    );

    join(&fixture, ACCOUNT, ACCOUNT, "member").await;

    assert_eq!(fixture.calls("restrictChatMember").len(), 1);
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_none());
    let captured: (i64, bool, Option<i64>, Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT joined_at,join_is_premium,direct_gate_at,join_profile_claimed_at,join_profile_fetched_at
             FROM learner_member_features WHERE chat_id=? AND user_id=?",
            params![CHAT, ACCOUNT],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .unwrap();
    assert_eq!(captured, (NOW, true, None, None, None));
    assert!(hits(&conn).is_empty());
    assert!(fixture.calls("getChat").is_empty());
    assert!(fixture.calls("getUserProfilePhotos").is_empty());
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn a_profile_rule_waits_for_the_complete_join_time_lookup() {
    let (_temp, mut fixture, conn) = setup("shadow", &LOCAL_LEARNER).await;
    let rule = seed_rule(&conn, PROFILE_RULE, ACCOUNT + 100, "shadow");
    let (dispatcher, worker) = fixture.bot.clone().launch_profile_worker_for_lab();
    fixture.bot = dispatcher;
    let worker = worker.unwrap();
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *fixture.api.pause_profile_photos.lock().unwrap() = Some((entered, resume));
    fixture.api.wire.push_result(
        "getChat",
        Ok(json!({"id":ACCOUNT,"type":"private","first_name":"Example","bio":"t.me/example_seller"})),
    );
    join(&fixture, ACCOUNT, ACCOUNT, "member").await;
    tokio::time::timeout(Duration::from_secs(5), started)
        .await
        .expect("profile lookup did not reach photos")
        .unwrap();
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some());
    assert!(hits(&conn).is_empty());
    fixture.clock.advance(Duration::from_secs(180));
    release.send(()).unwrap();
    let rows = wait_for(|| {
        let rows = hits(&conn);
        (!rows.is_empty()).then_some(rows)
    })
    .await;
    assert_eq!(rows, [(rule, ACCOUNT, "shadow".into(), NOW, NOW)]);
    assert!(fixture.calls("banChatMember").is_empty());
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
}

async fn digest_reply(fixture: &Fixture, command_id: i64) -> Value {
    fixture
        .dispatch("message", admin_command(command_id, CENTER_ADMIN, "/digest"))
        .await;
    wait_for(|| {
        fixture
            .calls("sendMessage")
            .into_iter()
            .find_map(|body| (body["reply_parameters"]["message_id"] == command_id).then(|| body["text"].clone()))
    })
    .await
}

#[tokio::test]
async fn global_off_skips_hits_and_digest_diagnostics() {
    let (_temp, mut fixture, conn) = setup(
        "shadow",
        &[
            ("JOIN_RULES", "off"),
            ("LEARNER_MODE", "on"),
            ("ALLOWED_CHAT_IDS", "-100123,-100999"),
        ],
    )
    .await;
    seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "shadow");
    let (dispatcher, learner) = fixture.bot.clone().launch_learner_for_lab("http://127.0.0.1:1");
    fixture.bot = dispatcher;
    join(&fixture, ACCOUNT, ACCOUNT, "member").await;
    assert!(fixture.db.active_session(CHAT, ACCOUNT).await.unwrap().is_some());
    assert!(
        !digest_reply(&fixture, 301)
            .await
            .as_str()
            .unwrap()
            .contains("入群規則：")
    );
    fixture
        .dispatch("message", admin_command(302, CENTER_ADMIN, "/learned"))
        .await;
    assert!(fixture.card()["text"].as_str().unwrap().contains(&format!(
        "\n\n入群規則 #1 {IDENTITY_LABEL}（影子模式）\n影子命中 0 個帳號"
    )));
    assert!(hits(&conn).is_empty());
    assert!(fixture.calls("banChatMember").is_empty());
    let learner = learner.unwrap();
    learner.abort();
    assert!(learner.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn learned_lists_join_rules_after_features_and_digest_shows_join_diagnostics_without_an_api_key() {
    let (_temp, mut fixture, conn) = setup("shadow", &LOCAL_LEARNER).await;
    conn.execute("UPDATE learner_state SET paused=1 WHERE id=1", [])
        .unwrap();
    conn.execute(
        "INSERT INTO learner_feature_rules(predicates,state,created_at) VALUES ('premium+bio_destination','shadow',?)",
        [NOW],
    )
    .unwrap();
    seed_rule(&conn, "latin_name+no_username+premium", ACCOUNT, "disabled");
    for traits in [
        "bio_destination+premium",
        "bio_ad+premium",
        "bio_confirmed+premium",
        "channel_destination+premium",
        "premium+shared_avatar",
    ] {
        seed_rule(&conn, traits, ACCOUNT, "shadow");
    }
    let id = seed_rule(&conn, IDENTITY_RULE, ACCOUNT, "shadow");
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let (dispatcher, learner) = fixture.bot.clone().launch_learner_for_lab(&server.uri());
    fixture.bot = dispatcher;
    join(&fixture, ACCOUNT, ACCOUNT, "member").await;
    wait_for(|| (!hits(&conn).is_empty()).then_some(())).await;
    conn.execute(
        "INSERT INTO join_rule_hits(rule_id,chat_id,user_id,action,first_at,last_at) VALUES (?,-1001234567891,?,'shadow',?3,?3)",
        params![id, ACCOUNT, NOW],
    )
    .unwrap();

    let digest = digest_reply(&fixture, 301).await;
    let digest = digest.as_str().unwrap();
    let coverage = digest.find("入群時已查到個人檔案特徵：").unwrap();
    let join = digest.find("\n\n入群規則：影子 6 條｜候選 ").unwrap();
    assert!(coverage < join);
    assert!(digest[join..].contains("組，通過全部門檻 0 組\n未通過：對照命中 0、證據不足 "));
    assert!(digest[join..].contains("、提升倍數 "));
    assert!(digest[join..].contains("、一般組 "));
    assert!(digest[join..].contains("、可信任不足 "));

    fixture
        .dispatch("message", admin_command(302, CENTER_ADMIN, "/learned"))
        .await;
    let first = fixture.card();
    let text = first["text"].as_str().unwrap();
    assert!(text.contains("第 1／3 頁"));
    assert!(text.contains("特徵 #1"));
    assert!(!text.contains("入群規則 #"));
    let list = fixture.last_sent_id();
    let next = Fixture::callback_data(&first, "lw:p:1");
    fixture
        .dispatch("callback_query", callback(&next, CENTER_ADMIN, CARD_CHAT, list))
        .await;
    let second = fixture.calls("editMessageText").pop().unwrap();
    let text = second["text"].as_str().unwrap();
    assert!(text.contains("第 2／3 頁"));
    assert_eq!(text.matches("入群規則 #").count(), 5);
    assert!(text.contains(&format!(
        "\n\n入群規則 #{id} {IDENTITY_LABEL}（影子模式）\n影子命中 1 個帳號"
    )));
    assert!(text.encode_utf16().count() <= 4096);
    let next = Fixture::callback_data(&second, "lw:p:2");
    fixture
        .dispatch("callback_query", callback(&next, CENTER_ADMIN, CARD_CHAT, list))
        .await;
    let third = fixture.calls("editMessageText").pop().unwrap();
    let text = third["text"].as_str().unwrap();
    assert!(text.contains("第 3／3 頁"));
    assert!(text.contains("\n\n入群規則 #2 簡介含宣傳連結或帳號＋Premium（影子模式）\n影子命中 0 個帳號"));
    assert!(text.contains("\n\n入群規則 #1 純拉丁字母姓名＋沒有使用者名稱＋Premium（已停用）\n影子命中 0 個帳號"));
    assert_eq!(text.matches("入群規則 #").count(), 2);
    assert!(text.encode_utf16().count() <= 4096);
    let learner = learner.unwrap();
    learner.abort();
    assert!(learner.await.unwrap_err().is_cancelled());
}
