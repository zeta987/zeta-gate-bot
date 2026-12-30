use super::*;

const APPROVED_TARGET: i64 = 50;
const BANNED_TARGET: i64 = 51;
const UNCERTAIN_TARGET: i64 = 52;
const UNRECORDED_TARGET: i64 = 53;

fn assert_sweep_links(card: &Value, title: &str, source_url: &str, members: &[(i64, &str)]) {
    assert_eq!(card["chat_id"], CARD_CHAT);
    assert!(card.get("parse_mode").is_none());
    let text = card["text"].as_str().unwrap();
    // Include the ID when locating a label so repeated names cannot satisfy
    // the assertion by linking the first occurrence more than once.
    let entity = |name: &str, id: i64, url: &str| {
        let (before, _) = text
            .split_once(&format!("{name}（{id}）"))
            .unwrap_or_else(|| panic!("missing {name} ({id}) in {text}"));
        json!({
            "type":"text_link",
            "offset":before.encode_utf16().count(),
            "length":name.encode_utf16().count(),
            "url":url
        })
    };
    let mut expected = vec![entity(title, CHAT, source_url)];
    for &(id, name) in members {
        expected.push(entity(name, id, &format!("tg://user?id={id}")));
    }
    assert_eq!(card["entities"], Value::Array(expected), "{text}");
}

fn queue_admin_chat(fixture: &Fixture, public: bool) {
    let mut chat = group(CARD_CHAT);
    if public {
        chat["username"] = json!("public_fixture_admins");
    }
    fixture.api.wire.push_result("getChat", Ok(chat));
}

async fn sweep_command(fixture: &Fixture, actor: i64) {
    let mut update = message(201, actor, &format!("/sweep {CHAT}"));
    update["chat"] = group(CARD_CHAT);
    fixture.dispatch("message", update).await;
}

async fn matching_call(fixture: &Fixture, method: &str, matches: impl Fn(&Value) -> bool) -> Value {
    loop {
        if let Some(call) = fixture.calls(method).into_iter().rev().find(&matches) {
            return call;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_call(fixture: &Fixture, method: &str, matches: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(5), matching_call(fixture, method, matches))
        .await
        .unwrap_or_else(|_| panic!("missing {method} call with expected sweep state"))
}

pub(super) async fn wait_for_summary(fixture: &Fixture) -> Value {
    let summary = matching_call(fixture, "sendMessage", |call| {
        call["text"].as_str().is_some_and(|text| text.contains("巡查完成"))
    });
    // A multi-page sweep spaces out consecutive card sends.
    tokio::time::timeout(Duration::from_secs(15), summary)
        .await
        .expect("missing sweep summary")
}

#[tokio::test]
async fn sweep_requires_a_private_admin_chat_and_source_chat_moderation_rights() {
    let fixture = Fixture::open("enforce", true).await;
    queue_admin_chat(&fixture, true);
    sweep_command(&fixture, ADMIN).await;
    queue_admin_chat(&fixture, false);
    sweep_command(&fixture, CENTER_ADMIN).await;

    let notices = fixture.calls("sendMessage");
    assert_eq!(notices.len(), 2);
    assert_eq!(notices[0]["text"], "目前無法確認這是私密管理聊天室。");
    assert_eq!(notices[1]["text"], "巡查需要來源群組的群主，或有封鎖成員權限的管理員。");
    assert!(
        notices
            .iter()
            .all(|notice| { notice["chat_id"] == CARD_CHAT && notice["reply_markup"].is_null() })
    );
    assert!(fixture.calls("getUserProfilePhotos").is_empty());
    assert!(fixture.calls("sendDocument").is_empty());
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn sweep_reports_an_out_of_scope_source_before_checking_moderator_permissions() {
    let fixture = Fixture::open_with("enforce", true, &[("ALLOWED_CHAT_IDS", "-100124")]).await;
    queue_admin_chat(&fixture, false);
    sweep_command(&fixture, ADMIN).await;

    let notices = fixture.calls("sendMessage");
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["chat_id"], CARD_CHAT);
    assert_eq!(notices[0]["text"], "這個來源群組目前未開放巡查。");
    assert!(fixture.calls("getChatMember").is_empty());
    assert!(fixture.calls("getUserProfilePhotos").is_empty());
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn sweep_resolves_ids_and_post_links_without_treating_post_ids_as_cursors() {
    const SOURCE: i64 = -1001234567890;
    for (input, expected, by_name) in [
        ("-1001234567890 51", 1, false),
        ("1234567890", 2, false),
        ("t.me/c/1234567890/123", 2, false),
        ("@example_group", 2, true),
        ("https://t.me/example_group/123", 2, true),
    ] {
        let f = Fixture::open_with("enforce", true, &[("ALLOWED_CHAT_IDS", "-1001234567890")]).await;
        f.api.chat_admins.lock().unwrap().insert((SOURCE, ADMIN));
        queue_admin_chat(&f, false);
        if by_name {
            let mut source = group(SOURCE);
            source["username"] = json!("example_group");
            f.api.wire.push_result("getChat", Ok(source));
        }
        queue_admin_chat(&f, false);
        for id in [51, 52] {
            f.db.record_seen(SOURCE, id, None, "Test", NOW).await.unwrap();
            f.db.approve_member(SOURCE, id).await.unwrap();
        }
        let command = learner::admin_command(201, ADMIN, &format!("/sweep {input}"));
        f.dispatch("message", command).await;
        let summary = wait_for_summary(&f).await;
        assert_eq!(f.calls("sendMessage").len(), 1, "{input}");
        let text = summary["text"].as_str().unwrap();
        assert!(
            text.contains(&format!("來源群：<code>{SOURCE}</code>\n讀取名單：{expected} 人")),
            "{input}: {text}"
        );
        assert_eq!(
            f.calls("getChat")
                .iter()
                .any(|call| call["chat_id"] == "@example_group"),
            by_name,
            "{input}"
        );
        assert!(f.calls("getChatMember").iter().all(|call| call["chat_id"] == SOURCE));
    }
}

#[tokio::test]
async fn sweep_rejects_invites_wrong_public_targets_and_out_of_scope_resolutions() {
    const SOURCE: i64 = -1001234567890;
    for (input, resolved) in [
        ("https://t.me/+example_invite", None),
        ("@example_group", Some((SOURCE, "channel", "example_group"))),
        ("@example_group", Some((SOURCE, "supergroup", "another_group"))),
        ("@example_group", Some((-1001234567891, "supergroup", "example_group"))),
    ] {
        let f = Fixture::open_with("enforce", true, &[("ALLOWED_CHAT_IDS", "-1001234567890")]).await;
        f.api.chat_admins.lock().unwrap().insert((SOURCE, ADMIN));
        queue_admin_chat(&f, false);
        if let Some((id, kind, username)) = resolved {
            f.api
                .wire
                .push_result("getChat", Ok(json!({"id":id,"type":kind,"username":username})));
        }
        let command = learner::admin_command(201, ADMIN, &format!("/sweep {input}"));
        f.dispatch("message", command).await;
        let messages = f.calls("sendMessage");
        assert_eq!(messages.len(), 1, "{input}");
        assert!(messages[0]["reply_markup"].is_null());
        assert!(!messages[0]["text"].as_str().unwrap().contains("巡查完成"));
        assert_eq!(
            f.calls("getChat").iter().any(|call| call["chat_id"].is_string()),
            resolved.is_some()
        );
        assert!(f.calls("getChatMember").is_empty());
        assert!(f.calls("getUserProfilePhotos").is_empty());
    }
}

#[tokio::test]
async fn sweep_web_peer_offers_both_authorized_groups_and_stops_on_flood_control() {
    const BASIC: i64 = -1234567890;
    const SUPER: i64 = -1001234567890;
    let f = Fixture::open_with("enforce", true, &[("ALLOWED_CHAT_IDS", "-1234567890,-1001234567890")]).await;
    f.api
        .chat_admins
        .lock()
        .unwrap()
        .extend([(BASIC, ADMIN), (SUPER, ADMIN)]);
    for (id, kind) in [(CARD_CHAT, "supergroup"), (BASIC, "group"), (SUPER, "supergroup")] {
        let mut chat = group(id);
        chat["type"] = json!(kind);
        f.api.chat_overrides.lock().unwrap().insert(id, chat);
    }
    let link = "/sweep https://web.telegram.org/k/#-1234567890";
    f.dispatch("message", learner::admin_command(201, ADMIN, link)).await;
    let menus = f.calls("sendMessage");
    assert_eq!(menus.len(), 1);
    for source in [BASIC, SUPER] {
        assert_eq!(
            Fixture::callback_data(&menus[0], &format!(":{source}")),
            format!("sw:source:{source}")
        );
    }
    let checked = f.calls("getChatMember").len();
    f.api
        .member_overrides
        .lock()
        .unwrap()
        .insert((BASIC, ADMIN), Err(TgError::new(429, "slow down")));
    f.dispatch("message", learner::admin_command(202, ADMIN, link)).await;
    assert_eq!(f.calls("getChatMember").len(), checked + 1);
    assert!(f.calls("sendMessage")[1]["reply_markup"].is_null());
    assert!(f.calls("getUserProfilePhotos").is_empty());
}

#[tokio::test]
async fn sweep_source_picker_filters_groups_and_binds_the_choice_to_the_sender_and_message() {
    const OTHER: i64 = -100124;
    const HIDDEN: i64 = -100125;
    let f = Fixture::open_with("enforce", true, &[("ALLOWED_CHAT_IDS", "-100123,-100124,-100125")]).await;
    f.api
        .chat_admins
        .lock()
        .unwrap()
        .extend([(OTHER, ADMIN), (CHAT, CENTER_ADMIN)]);
    f.api.chat_overrides.lock().unwrap().insert(CARD_CHAT, group(CARD_CHAT));
    for (chat, title) in [(CHAT, "Example Group"), (OTHER, "Workshop"), (HIDDEN, "Example Hidden")] {
        f.db.note_chat(chat, "Old Title", NOW).await.unwrap();
        let mut source = group(chat);
        source["title"] = json!(title);
        f.api.chat_overrides.lock().unwrap().insert(chat, source);
    }
    f.dispatch("message", learner::admin_command(201, ADMIN, "/sweep"))
        .await;
    f.dispatch("message", learner::admin_command(202, ADMIN, "/sweep ample"))
        .await;
    let menus = f.calls("sendMessage");
    let [all, filtered] = menus.as_slice() else {
        panic!("expected only the two group pickers, got {menus:?}");
    };
    let data = Fixture::callback_data(filtered, &format!(":{CHAT}"));
    assert_eq!(data, format!("sw:source:{CHAT}"));
    let other = Fixture::callback_data(all, &format!(":{OTHER}"));
    assert_eq!(other, format!("sw:source:{OTHER}"));
    assert_eq!(all["reply_markup"]["inline_keyboard"].as_array().unwrap().len(), 2);
    assert_eq!(filtered["reply_markup"]["inline_keyboard"].as_array().unwrap().len(), 1);
    for menu in &menus {
        assert_eq!(menu["chat_id"], CARD_CHAT);
        assert!(menu.to_string().contains("Example Group"));
        assert!(!menu.to_string().contains("Example Hidden"));
        assert!(!menu.to_string().contains(&HIDDEN.to_string()));
    }
    assert!(!filtered.to_string().contains("Workshop"));
    assert!(f.calls("getUserProfilePhotos").is_empty());

    let id = FIXTURE_SENT_ID_BASE + 2;
    let stale = "這個巡查操作已失效。";
    for invalid in [
        callback(&data, CENTER_ADMIN, CARD_CHAT, id),
        callback(&data, ADMIN, CARD_CHAT, id - 1),
        callback(&other, ADMIN, CARD_CHAT, id),
    ] {
        f.dispatch("callback_query", invalid).await;
        assert_eq!(f.calls("answerCallbackQuery").last().unwrap()["text"], stale);
    }
    let before = f.calls("getChatMember").len();
    f.api.restrict_revoked.lock().unwrap().insert(ADMIN);
    f.dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id))
        .await;
    assert!(f.calls("getChatMember").len() > before);
    assert_eq!(f.calls("answerCallbackQuery").last().unwrap()["text"], stale);

    f.api.restrict_revoked.lock().unwrap().remove(&ADMIN);
    f.clock.advance(Duration::from_secs(300));
    f.dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id))
        .await;
    assert_eq!(f.calls("answerCallbackQuery").last().unwrap()["text"], stale);
    assert_eq!(f.calls("sendMessage"), menus);

    f.dispatch("message", learner::admin_command(203, ADMIN, "/sweep ample"))
        .await;
    f.dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id + 1))
        .await;
    assert_eq!(f.calls("answerCallbackQuery").last().unwrap()["text"], "已開始巡查。");
    let summary = wait_for_summary(&f).await;
    assert!(
        summary["text"]
            .as_str()
            .unwrap()
            .contains(&format!("<code>{CHAT}</code>"))
    );
    f.dispatch("callback_query", callback(&data, ADMIN, CARD_CHAT, id + 1))
        .await;
    assert_eq!(f.calls("answerCallbackQuery").last().unwrap()["text"], stale);
    assert_eq!(f.calls("sendMessage").len(), 4);
}

pub(super) async fn ready_sweep(
    fixture: &Fixture,
    database: &Path,
    targets: &[i64],
    live_source: Option<&Value>,
) -> (Value, i64) {
    fixture.seed_confirmed().await;
    let stored_title = if live_source.is_some() { "" } else { "Example Group" };
    fixture.db.note_chat(CHAT, stored_title, NOW).await.unwrap();
    fixture.api.admins.lock().unwrap().insert(BOT);
    queue_admin_chat(fixture, false);
    for &target in targets {
        fixture.db.record_seen(CHAT, target, None, "Test", NOW).await.unwrap();
        fixture.api.wire.push_result(
            "getChat",
            // A getChat profile cannot supply a handle missing from getChatMember.
            Ok(json!({"id": target, "type": "private", "username": "profile_only", "bio": "https://t.me/fixture_deals_bot"})),
        );
    }
    queue_admin_chat(fixture, false);
    if let Some(source) = live_source {
        fixture.api.wire.push_result("getChat", Ok(source.clone()));
    }
    queue_admin_chat(fixture, false);
    sweep_command(fixture, ADMIN).await;
    wait_for_summary(fixture).await;
    let messages = fixture.calls("sendMessage");
    let [card, summary] = messages.as_slice() else {
        panic!("expected one review card followed by one summary, got {messages:?}");
    };
    assert_eq!(summary["chat_id"], CARD_CHAT);
    assert!(summary["text"].as_str().unwrap().contains("巡查完成"));
    let source = live_source.map_or(stored_title, |chat| chat["title"].as_str().unwrap());
    let url = live_source.and_then(|chat| chat["username"].as_str()).map_or_else(
        || format!("https://web.telegram.org/k/#{CHAT}"),
        |username| format!("https://t.me/{username}"),
    );
    let members: Vec<_> = targets.iter().map(|&id| (id, "Test")).collect();
    assert_sweep_links(card, source, &url, &members);
    let all = Fixture::callback_data(card, ":all");
    let batch_id: i64 = all.split(':').nth(1).unwrap().parse().unwrap();
    assert_eq!(all, format!("sw:{batch_id}:0:all"));
    assert!(summary["reply_markup"].is_null());
    assert!(
        summary["text"]
            .as_str()
            .unwrap()
            .ends_with(&format!("巡查卡 #{batch_id}"))
    );
    let db = rusqlite::Connection::open(database).unwrap();
    let card_id = db
        .query_row(
            "SELECT card_message_id FROM member_sweeps WHERE id=?",
            [batch_id],
            |row| row.get(0),
        )
        .expect("sweep card must be bound before the summary");
    (card.clone(), card_id)
}

#[tokio::test]
async fn sweep_resumes_past_protected_pages_and_links_only_the_bound_review_cards() {
    const REVIEW: i64 = -1001234567890;
    let f = Fixture::open_with("enforce", false, &[("ADMIN_CHAT_ID", "-1001234567890")]).await;
    f.seed_confirmed().await;
    f.db.note_chat(CHAT, "Example Group", NOW).await.unwrap();
    f.api.chat_overrides.lock().unwrap().insert(REVIEW, group(REVIEW));
    let mut member = user(136);
    member["first_name"] = json!("<b>&Test");
    f.api
        .member_overrides
        .lock()
        .unwrap()
        .insert((CHAT, 136), Ok(json!({"status":"member","user":member})));
    // The cursor excludes 100. Two full pages are protected, then two pages have hits.
    for id in 100..=137 {
        f.db.record_seen(CHAT, id, None, "Test", NOW).await.unwrap();
        match id {
            100 | 125 | 136 | 137 => {
                f.api.chat_overrides.lock().unwrap().insert(
                    id,
                    json!({"id":id,"type":"private","bio":"https://t.me/fixture_deals_bot"}),
                );
            }
            127 => {} // Missing profile, counted as incomplete.
            _ => f.db.approve_member(CHAT, id).await.unwrap(),
        }
    }
    let mut command = message(201, ADMIN, &format!("/sweep {CHAT} 100"));
    command["chat"] = group(REVIEW);
    f.dispatch("message", command).await;
    wait_for_summary(&f).await;

    let messages = f.calls("sendMessage");
    let [start, first, second, summary] = messages.as_slice() else {
        panic!("expected a start notice, two cards and a summary, got {messages:?}");
    };
    for message in &messages {
        assert_eq!(message["chat_id"], REVIEW);
        assert!(!message["text"].as_str().unwrap().contains("/sweep "));
    }
    assert!(start["text"].as_str().unwrap().contains("開始巡查"));
    assert!(start["reply_markup"].is_null());
    assert_ne!(summary["disable_notification"], true);
    assert_eq!(summary["parse_mode"], "HTML");
    assert_eq!(
        summary["text"],
        format!(
            "<b>巡查完成</b>\n來源群：<code>{CHAT}</code>\n讀取名單：37 人\n候選人：3 人\n審核卡：2 張\n資料未查完：1 人"
        )
    );
    assert_eq!(f.calls("getUserProfilePhotos").len(), 4);
    let buttons: Vec<_> = summary["reply_markup"]["inline_keyboard"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row.as_array().unwrap())
        .collect();
    assert_eq!(buttons.len(), 2);
    let upload = wait_for_call(&f, "sendDocument", |_| true).await;
    assert_eq!(upload["chat_id"], REVIEW);
    assert_eq!(f.calls("sendDocument").len(), 1);
    let html = upload["html"].as_str().unwrap();
    assert!(html.contains(&format!("<title>成員巡查 · {CHAT}</title>")));
    assert!(html.trim_end().ends_with("</html>"));
    assert!(html.contains("<bdi>&lt;b&gt;&amp;Test</bdi><small>136</small>"));
    assert!(!html.contains("<b>&Test") && !html.contains("fixture_deals_bot"));
    let rows = html.split_once("<tbody>").unwrap().1.split_once("</tbody>").unwrap().0;
    assert_eq!(rows.matches("<tr>").count(), 3);
    for (card, button, expected, members) in [
        (first, buttons[0], FIXTURE_SENT_ID_BASE + 2, &[125, 136][..]),
        (second, buttons[1], FIXTURE_SENT_ID_BASE + 3, &[137][..]),
    ] {
        assert_eq!(card["disable_notification"], true);
        let text = card["text"].as_str().unwrap();
        assert_eq!(text.matches("Test（").count(), members.len());
        for id in members {
            assert!(text.contains(&format!("Test（{id}）")), "{text}");
        }
        assert_eq!(button["url"], format!("https://t.me/c/1234567890/{expected}"));
        assert!(button["callback_data"].is_null());
        // Exercise the original card at the message ID used by its jump button.
        let all = Fixture::callback_data(card, ":all");
        let batch = all.split(':').nth(1).unwrap();
        assert_eq!(button["text"], format!("巡查卡 #{batch}"));
        for (index, id) in members.iter().enumerate() {
            let row = rows
                .split("</tr>")
                .find(|row| row.contains(&format!("<small>{id}</small>")))
                .unwrap();
            assert!(row.contains(&format!("#{batch} · 第 {} 位", index + 1)), "{row}");
            assert!(
                row.contains(&format!("href=\"https://t.me/c/1234567890/{expected}\"")),
                "{row}"
            );
            assert!(row.contains("已確認的目的地"));
        }
        f.dispatch("callback_query", callback(&all, ADMIN, REVIEW, expected))
            .await;
        assert_eq!(f.calls("editMessageText").last().unwrap()["message_id"], expected);
    }
    for method in [
        "banChatMember",
        "unbanChatMember",
        "restrictChatMember",
        "deleteMessage",
        "deleteMessages",
    ] {
        assert!(f.calls(method).is_empty(), "{method}");
    }
}

async fn one_candidate() -> Fixture {
    let f = Fixture::open("enforce", true).await;
    f.seed_confirmed().await;
    f.db.note_chat(CHAT, "Example Group", NOW).await.unwrap();
    f.db.record_seen(CHAT, 101, None, "Test", NOW).await.unwrap();
    f.api.chat_overrides.lock().unwrap().insert(
        101,
        json!({"id":101,"type":"private","bio":"https://t.me/fixture_deals_bot"}),
    );
    f.api.chat_overrides.lock().unwrap().insert(CARD_CHAT, group(CARD_CHAT));
    f
}

#[tokio::test]
async fn sweep_proposes_only_a_current_promotional_name_without_profile_evidence() {
    let f = Fixture::open("enforce", true).await;
    f.api.chat_overrides.lock().unwrap().insert(CARD_CHAT, group(CARD_CHAT));
    for (id, name) in [
        (101, "黑充渠道"),
        (102, "Alice Smith"),
        (103, "EXAMPLE"),
        (104, "黑充一手"),
    ] {
        // The stored name must neither qualify an ordinary name nor hide a new hit.
        let stored = if id == 101 { "Test" } else { "黑充渠道" };
        f.db.record_seen(CHAT, id, None, stored, NOW).await.unwrap();
        let mut member = user(id);
        member["first_name"] = json!(name);
        f.api
            .member_overrides
            .lock()
            .unwrap()
            .insert((CHAT, id), Ok(json!({"status":"member","user":member})));
        f.api
            .chat_overrides
            .lock()
            .unwrap()
            .insert(id, json!({"id":id,"type":"private"}));
    }
    sweep_command(&f, ADMIN).await;
    let summary = wait_for_summary(&f).await;
    let body = summary["text"].as_str().unwrap();
    assert!(
        body.contains("候選人：1 人") && body.contains("資料未查完：0 人"),
        "{body}"
    );
    let messages = f.calls("sendMessage");
    let card = messages[0]["text"].as_str().unwrap();
    assert!(
        card.contains("黑充渠道（101） · 4 分 · 待審\n名稱含高風險宣傳詞組"),
        "{card}"
    );
    assert!(f.calls("banChatMember").is_empty());
    assert!(f.calls("restrictChatMember").is_empty());
}

#[tokio::test]
async fn sweep_feedback_only_orders_equal_eligible_scores_and_does_not_request_more_profiles() {
    for (trained, paused, profile_signals) in [
        (false, false, "on"),
        (true, false, "on"),
        (true, true, "on"),
        (true, false, "off"),
    ] {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = dir.path().join("sweep.db");
        let f = Fixture::open_at(
            "enforce",
            true,
            &[("LEARNER_MODE", "on"), ("LEARNER_PROFILE_SIGNALS", profile_signals)],
            &path,
        )
        .await;
        let conn = rusqlite::Connection::open(&path).unwrap();
        if trained {
            // Premium is overrepresented in the removals, a bio in the controls.
            // Neither signal by itself can qualify a sweep candidate.
            conn.execute(
                "WITH RECURSIVE users(id) AS (VALUES(61) UNION ALL SELECT id+1 FROM users WHERE id<70),
                 times AS (SELECT id,?2-5*86400 AS joined,?2-(2+id%2)*86400 AS at FROM users)
                 INSERT INTO learner_member_features(chat_id,user_id,episode,joined_at,direct_gate_at,is_admin,
                     join_profile_fetched_at,join_is_premium,join_bio_flags,verified,outcome,outcome_at,
                     frozen_at,actioned_at,expires_at,updated_at)
                 SELECT ?1,id,1,joined,joined,0,joined+1,id<=65,id>65,id>65,
                     CASE WHEN id<=65 THEN 'admin_kick' ELSE 'none' END,CASE WHEN id<=65 THEN at END,
                     CASE WHEN id<=65 THEN at END,CASE WHEN id<=65 THEN at END,?2+86400,at FROM times",
                [CHAT, NOW],
            )
            .unwrap();
            conn.execute_batch(
                "INSERT INTO members(chat_id,user_id,joined_at,source,updated_at)
                    SELECT chat_id,user_id,joined_at,'join',updated_at FROM learner_member_features;
                 INSERT INTO learner_feature_removals SELECT chat_id,user_id,episode,outcome_at
                    FROM learner_member_features WHERE user_id<=65;
                 INSERT INTO bans(chat_id,user_id,banned_at,by_id)
                    SELECT chat_id,user_id,outcome_at,7 FROM learner_member_features WHERE user_id<=65;
                 INSERT INTO sessions(sid,kind,chat_id,user_id,status,created_at,expires_at,decided_at,reason)
                    SELECT 'pass'||user_id,'direct',chat_id,user_id,'passed',joined_at,joined_at+60,joined_at+30,'cap_ok'
                    FROM learner_member_features WHERE user_id>65;"
            ).unwrap();
        }
        if paused {
            conn.execute("UPDATE learner_state SET paused=1 WHERE id=1", [])
                .unwrap();
        }
        f.db.note_chat(CHAT, "Example Group", NOW).await.unwrap();
        f.api.chat_overrides.lock().unwrap().insert(CARD_CHAT, group(CARD_CHAT));
        for id in 101..=104 {
            let name = if id == 104 { "Test" } else { "黑充渠道" };
            f.db.record_seen(CHAT, id, None, name, NOW).await.unwrap();
            let mut member = user(id);
            member["first_name"] = json!(name);
            member["is_premium"] = json!(id >= 103);
            f.api
                .member_overrides
                .lock()
                .unwrap()
                .insert((CHAT, id), Ok(json!({"user":member,"status":"member"})));
            let bio = if id == 101 { "A regular introduction" } else { "" };
            f.api
                .chat_overrides
                .lock()
                .unwrap()
                .insert(id, json!({"id":id,"type":"private","bio":bio}));
        }
        f.dispatch(
            "message",
            learner::admin_command(201, ADMIN, &format!("/sweep {CHAT} 100")),
        )
        .await;
        wait_for_summary(&f).await;
        let order = if trained && !paused && profile_signals == "on" {
            [103, 102, 101]
        } else {
            [101, 102, 103]
        };
        let stored = conn
            .prepare("SELECT user_id,score,selected FROM member_sweep_entries ORDER BY position")
            .unwrap()
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(stored, order.map(|id| (id, 4, false)));
        assert_sweep_links(
            &f.calls("sendMessage")[0],
            "Example Group",
            &format!("https://web.telegram.org/k/#{CHAT}"),
            &order.map(|id| (id, "黑充渠道")),
        );
        assert_eq!(f.calls("getUserProfilePhotos").len(), 4);
        assert_eq!(
            f.calls("getChat")
                .iter()
                .filter(|c| c["chat_id"].as_i64().is_some_and(|id| id > 0))
                .count(),
            4
        );
        for method in ["getFile", "banChatMember", "restrictChatMember", "deleteMessage"] {
            assert!(f.calls(method).is_empty(), "{method}");
        }
    }
}

#[tokio::test]
async fn sweep_overlaps_three_members_and_keeps_results_in_score_order_across_groups() {
    let f = one_candidate().await;
    for id in 102..=106 {
        f.db.record_seen(CHAT, id, None, "Test", NOW).await.unwrap();
        if id != 106 {
            f.api.chat_overrides.lock().unwrap().insert(
                id,
                json!({"id":id,"type":"private","bio":"https://t.me/fixture_deals_bot"}),
            );
        }
    }
    f.api
        .member_overrides
        .lock()
        .unwrap()
        .insert((CHAT, 104), Err(TgError::new(503, "fixture unavailable")));
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *f.api.pause_profile_photos.lock().unwrap() = Some((entered, resume));
    sweep_command(&f, ADMIN).await;
    tokio::time::timeout(Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();

    // While 101 is blocked, both peers can fetch photos, but 104 must wait.
    wait_for_call(&f, "getUserProfilePhotos", |call| call["user_id"] == 103).await;
    assert_eq!(
        f.calls("getUserProfilePhotos")
            .iter()
            .map(|call| call["user_id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [102, 103]
    );
    assert!(!f.calls("getChatMember").iter().any(|call| call["user_id"] == 104));
    release.send(()).unwrap();

    let summary = wait_for_summary(&f).await;
    let body = summary["text"].as_str().unwrap();
    assert!(
        body.contains("候選人：4 人") && body.contains("資料未查完：2 人"),
        "{body}"
    );
    assert_eq!(f.calls("getUserProfilePhotos").len(), 5);
    assert_sweep_links(
        &f.calls("sendMessage")[0],
        "Example Group",
        &format!("https://web.telegram.org/k/#{CHAT}"),
        &[(101, "Test"), (102, "Test"), (103, "Test"), (105, "Test")],
    );
}

#[tokio::test]
async fn sweep_profile_flood_limit_cancels_a_blocked_peer_and_preserves_the_page_cursor() {
    let f = one_candidate().await;
    for id in 102..=104 {
        f.db.record_seen(CHAT, id, None, "Test", NOW).await.unwrap();
    }
    let (entered, started) = tokio::sync::oneshot::channel();
    let (mut release, resume) = tokio::sync::oneshot::channel();
    *f.api.pause_profile_photos.lock().unwrap() = Some((entered, resume));
    // The first photo request is paused before it reaches the fake wire.
    f.api
        .wire
        .push_result("getUserProfilePhotos", Err(TgError::new(429, "fixture flood limit")));
    sweep_command(&f, ADMIN).await;
    tokio::time::timeout(Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), release.closed())
        .await
        .expect("the pending lookup should be dropped before its two-second deadline");
    let report = wait_for_call(&f, "sendMessage", |call| {
        call["text"].as_str().is_some_and(|text| text.contains("巡查中斷"))
    })
    .await;
    assert_eq!(f.calls("getUserProfilePhotos")[0]["user_id"], 102);
    assert!(
        !f.calls("getChatMember")
            .iter()
            .any(|call| matches!(call["user_id"].as_i64(), Some(103 | 104)))
    );
    assert_eq!(f.calls("sendMessage").len(), 1);
    assert!(report["text"].as_str().unwrap().ends_with(&format!("/sweep {CHAT} 0")));
    assert!(f.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn sweep_rejects_a_second_run_and_stops_when_the_actor_loses_rights() {
    let f = one_candidate().await;
    for id in 102..=113 {
        f.db.record_seen(CHAT, id, None, "Test", NOW).await.unwrap();
        if id != 113 {
            f.db.approve_member(CHAT, id).await.unwrap();
        }
    }
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *f.api.pause_profile_photos.lock().unwrap() = Some((entered, resume));
    sweep_command(&f, ADMIN).await;
    tokio::time::timeout(Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();
    f.dispatch("message", learner::admin_command(202, ADMIN, &format!("/sweep {CHAT}")))
        .await;
    let notices = f.calls("sendMessage");
    assert_eq!(notices.len(), 2);
    assert!(notices[0]["text"].as_str().unwrap().contains("開始巡查"));
    assert_eq!(notices[1]["text"], "已有巡查進行中。");

    let before = f.calls("getChatMember").len();
    f.api.restrict_revoked.lock().unwrap().insert(ADMIN);
    release.send(()).unwrap();
    wait_for_call(&f, "getChatMember", |call| {
        call["user_id"] == ADMIN && f.calls("getChatMember").len() > before
    })
    .await;
    assert_eq!(f.calls("sendMessage"), notices);
    assert!(!f.calls("getChatMember").iter().any(|call| call["user_id"] == 113));
    assert!(f.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn sweep_keeps_the_cursor_if_a_card_cannot_be_sent_or_bound() {
    for result in [
        Err(TgError::new(400, "fixture send failed")),
        Ok(json!({"message_id":0,"chat":group(CARD_CHAT)})),
    ] {
        let f = one_candidate().await;
        f.api.wire.push_result("sendMessage", result);
        f.dispatch(
            "message",
            learner::admin_command(201, ADMIN, &format!("/sweep {CHAT} 100")),
        )
        .await;
        let report = wait_for_call(&f, "sendMessage", |call| {
            call["text"].as_str().is_some_and(|text| text.contains("巡查中斷"))
        })
        .await;
        let messages = f.calls("sendMessage");
        assert_eq!(messages.len(), 2);
        assert!(Fixture::callback_data(&messages[0], ":all").starts_with("sw:"));
        assert!(report["reply_markup"].is_null());
        assert!(
            report["text"]
                .as_str()
                .unwrap()
                .ends_with(&format!("/sweep {CHAT} 100"))
        );
        assert!(f.calls("banChatMember").is_empty());
    }
}

#[tokio::test]
async fn sweep_skips_repeated_local_only_pages_but_rechecks_after_live_lookups() {
    let f = Fixture::open("enforce", true).await;
    f.api.chat_overrides.lock().unwrap().insert(CARD_CHAT, group(CARD_CHAT));
    // Three protected pages, then a live member on each of the two remaining pages.
    for id in 101..=149 {
        f.db.record_seen(CHAT, id, None, "Test", NOW).await.unwrap();
        if matches!(id, 137 | 149) {
            f.api
                .chat_overrides
                .lock()
                .unwrap()
                .insert(id, json!({"id":id,"type":"private"}));
        } else {
            f.db.approve_member(CHAT, id).await.unwrap();
        }
    }
    sweep_command(&f, ADMIN).await;
    let summary = wait_for_summary(&f).await;
    let body = summary["text"].as_str().unwrap();
    assert!(
        body.contains("讀取名單：49 人") && body.contains("資料未查完：0 人"),
        "{body}"
    );
    // Command, first page, resume after local-only pages, live page, and summary.
    assert_eq!(
        f.calls("getChatMember")
            .iter()
            .map(|call| call["user_id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [ADMIN, ADMIN, ADMIN, 137, ADMIN, 149, ADMIN]
    );
    assert_eq!(
        f.calls("getChat")
            .iter()
            .filter(|call| call["chat_id"] == CARD_CHAT)
            .count(),
        5
    );
    assert_eq!(f.calls("getUserProfilePhotos").len(), 2);
    assert!(f.calls("sendDocument").is_empty());
}

#[tokio::test]
async fn sweep_rechecks_revoked_access_before_the_first_lookup_after_skipped_pages() {
    let f = Fixture::open("enforce", true).await;
    f.api.chat_overrides.lock().unwrap().insert(CARD_CHAT, group(CARD_CHAT));
    for id in 101..=125 {
        f.db.record_seen(CHAT, id, None, "Test", NOW).await.unwrap();
        if id != 125 {
            f.db.approve_member(CHAT, id).await.unwrap();
        }
    }
    // The command and first protected page are authorized. Access is gone on resumption.
    for _ in 0..2 {
        f.api.wire.push_result(
            "getChatMember",
            Ok(json!({"status":"administrator","user":user(ADMIN)})),
        );
    }
    f.api
        .wire
        .push_result("getChatMember", Err(TgError::new(403, "access revoked")));
    sweep_command(&f, ADMIN).await;
    wait_for_call(&f, "getChatMember", |_| f.calls("getChatMember").len() >= 3).await;
    assert!(f.calls("getChatMember").iter().all(|call| call["user_id"] == ADMIN));
    assert!(f.calls("getUserProfilePhotos").is_empty());
    assert_eq!(f.calls("sendMessage").len(), 1);
    assert!(f.calls("sendDocument").is_empty());
}

#[tokio::test]
async fn sweep_rechecks_a_transient_access_error_and_finishes_an_all_protected_roster() {
    let f = Fixture::open("enforce", true).await;
    for id in 101..=113 {
        f.db.record_seen(CHAT, id, None, "Test", NOW).await.unwrap();
        f.db.approve_member(CHAT, id).await.unwrap();
    }
    queue_admin_chat(&f, false);
    // The first page's privacy check fails once. The retry and final check both succeed.
    f.api
        .wire
        .push_result("getChat", Err(TgError::new(503, "fixture unavailable")));
    queue_admin_chat(&f, false);
    queue_admin_chat(&f, false);
    sweep_command(&f, ADMIN).await;
    wait_for_summary(&f).await;

    let messages = f.calls("sendMessage");
    let [start, summary] = messages.as_slice() else {
        panic!("expected a start notice and one empty summary, got {messages:?}");
    };
    assert!(start["text"].as_str().unwrap().contains("開始巡查"));
    assert_eq!(summary["chat_id"], CARD_CHAT);
    assert_eq!(
        summary["text"],
        format!(
            "<b>巡查完成</b>\n來源群：<code>{CHAT}</code>\n讀取名單：13 人\n候選人：0 人\n審核卡：0 張\n\
             資料未查完：0 人\n沒有符合條件的巡查候選。"
        )
    );
    assert!(summary["reply_markup"].is_null());
    assert_eq!(f.calls("getChat").len(), 4);
    assert!(f.calls("getChatMember").iter().all(|call| call["user_id"] == ADMIN));
    assert!(f.calls("getUserProfilePhotos").is_empty());
    assert!(f.calls("sendDocument").is_empty());
}

#[tokio::test]
async fn sweep_stops_at_a_rate_limit_instead_of_skipping_the_member() {
    let f = one_candidate().await;
    f.db.record_seen(CHAT, 102, None, "Test", NOW).await.unwrap();
    let mut throttled = TgError::new(429, "fixture flood limit");
    throttled.retry_after = Some(1);
    f.api
        .member_overrides
        .lock()
        .unwrap()
        .insert((CHAT, 101), Err(throttled));
    let started = tokio::time::Instant::now();
    sweep_command(&f, ADMIN).await;
    let report = wait_for_call(&f, "sendMessage", |call| {
        call["text"].as_str().is_some_and(|text| text.contains("巡查中斷"))
    })
    .await;
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(f.calls("sendMessage").len(), 1);
    let lookups = f.calls("getChatMember");
    assert_eq!(lookups.iter().filter(|call| call["user_id"] == 101).count(), 1);
    assert!(!lookups.iter().any(|call| call["user_id"] == 102));
    assert!(report["text"].as_str().unwrap().ends_with(&format!("/sweep {CHAT} 0")));
    assert!(f.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn sweep_withholds_html_if_the_review_group_goes_public_after_the_summary() {
    let f = one_candidate().await;
    f.api.chat_overrides.lock().unwrap().remove(&CARD_CHAT);
    queue_admin_chat(&f, false); // Command
    f.api
        .wire
        .push_result("getChat", Ok(json!({"id":101,"type":"private"})));
    queue_admin_chat(&f, false); // Card
    queue_admin_chat(&f, false); // Summary
    queue_admin_chat(&f, true); // Attachment
    sweep_command(&f, ADMIN).await;
    wait_for_summary(&f).await;
    wait_for_call(&f, "getChat", |call| {
        call["chat_id"] == CARD_CHAT && f.calls("getChat").iter().filter(|c| c["chat_id"] == CARD_CHAT).count() >= 4
    })
    .await;
    assert!(f.calls("sendDocument").is_empty());
}

#[tokio::test]
async fn sweep_withholds_the_summary_if_the_review_group_goes_public_during_card_delivery() {
    let f = one_candidate().await;
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *f.api.pause_send.lock().unwrap() = Some((entered, resume));
    sweep_command(&f, ADMIN).await;
    tokio::time::timeout(Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();
    let mut public = group(CARD_CHAT);
    public["username"] = json!("public_fixture_admins");
    f.api.chat_overrides.lock().unwrap().insert(CARD_CHAT, public);
    let before = f.calls("getChat").len();
    release.send(()).unwrap();
    wait_for_call(&f, "getChat", |call| {
        call["chat_id"] == CARD_CHAT && f.calls("getChat").len() > before
    })
    .await;
    let messages = f.calls("sendMessage");
    assert_eq!(messages.len(), 1);
    assert!(Fixture::callback_data(&messages[0], ":all").starts_with("sw:"));
    assert!(f.calls("sendDocument").is_empty());
}

#[tokio::test]
async fn sweep_accepts_a_member_lookup_that_exceeds_the_old_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("sweep.db");
    let fixture = Fixture::open_at("enforce", true, &[], &database).await;
    fixture
        .api
        .member_lookup_delays
        .lock()
        .unwrap()
        .insert(BANNED_TARGET, Duration::from_millis(900));

    let (card, _) = ready_sweep(&fixture, &database, &[BANNED_TARGET], None).await;
    assert!(card["text"].as_str().unwrap().contains("已確認的目的地"));
    let batch = Fixture::callback_data(&card, ":all");
    let id = batch.split(':').nth(1).unwrap();
    queue_admin_chat(&fixture, false);
    let mut status = message(202, ADMIN, &format!("/sweepstatus {id}"));
    status["chat"] = group(CARD_CHAT);
    fixture.dispatch("message", status).await;
    let notices = fixture.calls("sendMessage");
    assert_eq!(notices.len(), 3);
    let original = card["text"].as_str().unwrap();
    let (body, hint) = original.rsplit_once("\n\n").unwrap();
    assert!(hint.contains("回覆此卡 /kick 1 "));
    assert_eq!(notices[2]["text"], body);
    assert!(!body.contains("/kick"));
    assert_eq!(notices[2]["entities"], card["entities"]);
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn sweep_uses_the_username_already_returned_with_the_source_title() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("sweep.db");
    let fixture = Fixture::open_at("enforce", true, &[], &database).await;
    let mut source = group(CHAT);
    source["username"] = json!("example_group");
    let (card, card_id) = ready_sweep(&fixture, &database, &[BANNED_TARGET], Some(&source)).await;
    let all = Fixture::callback_data(&card, ":all");
    assert_eq!(card["entities"][0]["url"], "https://t.me/example_group");
    queue_admin_chat(&fixture, false);
    fixture.api.wire.push_result("getChat", Ok(source.clone()));
    fixture
        .dispatch("callback_query", callback(&all, ADMIN, CARD_CHAT, card_id))
        .await;
    let edits = fixture.calls("editMessageText");
    assert_eq!(edits[0]["entities"], card["entities"]);
    let id = all.split(':').nth(1).unwrap();
    queue_admin_chat(&fixture, false);
    fixture.api.wire.push_result("getChat", Ok(source));
    let mut status = message(202, ADMIN, &format!("/sweepstatus {id}"));
    status["chat"] = group(CARD_CHAT);
    fixture.dispatch("message", status).await;
    assert_eq!(fixture.calls("sendMessage")[2]["entities"], card["entities"]);
    assert_eq!(
        fixture
            .calls("getChat")
            .iter()
            .filter(|body| body["chat_id"] == CHAT)
            .count(),
        3
    );
}

#[tokio::test]
async fn legacy_sweep_keeps_its_original_deadline_and_is_not_reactivated() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("sweep.db");
    let fixture = Fixture::open_at("enforce", true, &[], &database).await;
    let (card, card_id) = ready_sweep(&fixture, &database, &[BANNED_TARGET], None).await;
    let all = Fixture::callback_data(&card, ":all");
    let id: i64 = all.split(':').nth(1).unwrap().parse().unwrap();
    let db = rusqlite::Connection::open(&database).unwrap();
    // Previously bound cards retain a finite deadline, even after the upgrade.
    db.execute("UPDATE member_sweeps SET expires_at=created_at+900 WHERE id=?", [id])
        .unwrap();
    db.execute(
        "UPDATE member_sweep_entries SET username='example_member' WHERE sweep_id=?",
        [id],
    )
    .unwrap();
    let expiry: i64 = db
        .query_row("SELECT expires_at FROM member_sweeps WHERE id=?", [id], |row| {
            row.get(0)
        })
        .unwrap();
    for (mid, at) in [(202, expiry - 1), (203, expiry)] {
        fixture
            .clock
            .set(UNIX_EPOCH + Duration::from_secs(at.try_into().unwrap()));
        queue_admin_chat(&fixture, false);
        fixture
            .dispatch(
                "message",
                learner::admin_command(mid, ADMIN, &format!("/sweepstatus {id}")),
            )
            .await;
        let snapshot = fixture.calls("sendMessage").pop().unwrap();
        assert!(snapshot["reply_markup"].is_null());
        assert_sweep_links(
            &snapshot,
            "Example Group",
            &format!("https://web.telegram.org/k/#{CHAT}"),
            &[(BANNED_TARGET, "Test")],
        );
    }
    fixture
        .dispatch("callback_query", callback(&all, ADMIN, CARD_CHAT, card_id))
        .await;
    assert!(fixture.calls("editMessageText").is_empty());
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn an_open_bound_sweep_survives_the_old_deadline_and_a_month_of_retention() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("sweep.db");
    let f = Fixture::open_at("enforce", true, &[], &database).await;
    let (card, id) = ready_sweep(&f, &database, &[BANNED_TARGET], None).await;
    let all = Fixture::callback_data(&card, ":all");
    f.clock.advance(Duration::from_secs(901));
    queue_admin_chat(&f, false);
    f.dispatch("callback_query", callback(&all, ADMIN, CARD_CHAT, id)).await;
    let ban = Fixture::callback_data(&f.calls("editMessageText")[0], ":ban");
    let later = NOW + 31 * 86_400;
    f.clock.set(UNIX_EPOCH + Duration::from_secs(later as u64));
    f.db.prune(later).await.unwrap();
    queue_admin_chat(&f, false);
    queue_admin_chat(&f, false);
    f.dispatch("callback_query", callback(&ban, ADMIN, CARD_CHAT, id)).await;
    wait_for_call(&f, "editMessageText", |edit| {
        edit["message_id"] == id && edit["text"].as_str().is_some_and(|s| s.contains("已處置"))
    })
    .await;
    assert_eq!(
        f.calls("banChatMember"),
        [json!({"chat_id":CHAT,"user_id":BANNED_TARGET})]
    );
}

#[tokio::test]
async fn sweep_reports_incomplete_lookup_after_its_deadline() {
    let fixture = Fixture::open("enforce", true).await;
    fixture
        .db
        .record_seen(CHAT, BANNED_TARGET, None, "Test", NOW)
        .await
        .unwrap();
    fixture
        .api
        .member_lookup_delays
        .lock()
        .unwrap()
        .insert(BANNED_TARGET, Duration::from_secs(3));
    queue_admin_chat(&fixture, false);
    queue_admin_chat(&fixture, false);

    sweep_command(&fixture, ADMIN).await;
    let notice = wait_for_summary(&fixture).await;
    assert_eq!(fixture.calls("sendMessage").len(), 1);
    assert_eq!(notice["chat_id"], CARD_CHAT);
    assert_eq!(
        notice["text"],
        format!(
            "<b>巡查完成</b>\n來源群：<code>{CHAT}</code>\n讀取名單：1 人\n候選人：0 人\n審核卡：0 張\n\
             資料未查完：1 人"
        )
    );
    assert!(notice["reply_markup"].is_null());
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn sweep_binds_the_card_rechecks_trust_and_records_each_target_once() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("sweep.db");
    let fixture = Fixture::open_at("enforce", true, &[], &database).await;
    let (card, card_id) = ready_sweep(
        &fixture,
        &database,
        &[APPROVED_TARGET, BANNED_TARGET, UNCERTAIN_TARGET, UNRECORDED_TARGET],
        None,
    )
    .await;
    let all = Fixture::callback_data(&card, ":all");
    fixture.api.admins.lock().unwrap().insert(CENTER_ADMIN);

    assert_eq!(card["chat_id"], CARD_CHAT);
    let source = format!("來源群組 Example Group（{CHAT}）");
    let member = format!("Test（{BANNED_TARGET}）");
    assert!(card["text"].as_str().unwrap().contains(&source));
    assert!(card["text"].as_str().unwrap().contains(&member));
    assert!(card.get("parse_mode").is_none());
    assert!(!card["text"].as_str().unwrap().contains("fixture_deals_bot"));
    assert!(fixture.calls("banChatMember").is_empty());
    for (actor, chat, message_id) in [
        (CENTER_ADMIN, CARD_CHAT, card_id),
        (ADMIN, CARD_CHAT, card_id + 1),
        (ADMIN, CHAT, card_id),
    ] {
        fixture
            .dispatch("callback_query", callback(&all, actor, chat, message_id))
            .await;
    }
    assert!(fixture.calls("editMessageText").is_empty());

    queue_admin_chat(&fixture, false);
    fixture
        .dispatch("callback_query", callback(&all, ADMIN, CARD_CHAT, card_id))
        .await;
    let data = Fixture::callback_data(fixture.calls("editMessageText").last().unwrap(), ":ban");
    let batch = all.split(':').nth(1).unwrap();
    assert_eq!(data, format!("sw:{batch}:1:ban"));
    let apply = callback(&data, ADMIN, CARD_CHAT, card_id);
    fixture.api.restrict_revoked.lock().unwrap().insert(ADMIN);
    fixture.dispatch("callback_query", apply.clone()).await;
    assert!(fixture.calls("banChatMember").is_empty());
    fixture.api.restrict_revoked.lock().unwrap().remove(&ADMIN);

    fixture.db.approve_member(CHAT, APPROVED_TARGET).await.unwrap();
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER test_refuse_ban_record BEFORE INSERT ON bans WHEN NEW.user_id={UNRECORDED_TARGET}
         BEGIN SELECT RAISE(ABORT,'test write failure'); END;"
        ))
        .unwrap();
    queue_admin_chat(&fixture, false);
    queue_admin_chat(&fixture, false);
    fixture.api.wire.push_result("banChatMember", Ok(json!(true)));
    fixture
        .api
        .wire
        .push_result("banChatMember", Err(TgError::new(503, "unconfirmed result")));
    fixture.api.wire.push_result("banChatMember", Ok(json!(true)));
    fixture.dispatch("callback_query", apply.clone()).await;
    assert_eq!(
        fixture.calls("answerCallbackQuery").last().unwrap()["text"],
        "開始處理已勾選的對象。"
    );
    let finished = wait_for_call(&fixture, "editMessageText", |call| {
        call["text"].as_str().is_some_and(|text| {
            ["已略過", "已處置", "結果待人工確認", "封鎖紀錄未寫入"]
                .into_iter()
                .all(|label| text.contains(label))
        })
    })
    .await;
    assert_eq!(finished["message_id"], card_id);
    for edit in fixture.calls("editMessageText") {
        assert!(edit["text"].as_str().unwrap().contains(&source));
        assert!(edit["text"].as_str().unwrap().contains(&member));
        assert!(edit.get("parse_mode").is_none());
        assert_sweep_links(
            &edit,
            "Example Group",
            &format!("https://web.telegram.org/k/#{CHAT}"),
            &[
                (APPROVED_TARGET, "Test"),
                (BANNED_TARGET, "Test"),
                (UNCERTAIN_TARGET, "Test"),
                (UNRECORDED_TARGET, "Test"),
            ],
        );
    }

    queue_admin_chat(&fixture, false);
    fixture.dispatch("callback_query", apply).await;
    assert_eq!(
        fixture.calls("answerCallbackQuery").last().unwrap()["text"],
        "這個巡查操作已失效。"
    );
    let mut attempted = Vec::new();
    for ban in fixture.calls("banChatMember") {
        assert_eq!(ban["chat_id"], CHAT);
        assert!(ban["until_date"].is_null());
        attempted.push(ban["user_id"].as_i64().unwrap());
    }
    assert_eq!(attempted, vec![BANNED_TARGET, UNCERTAIN_TARGET, UNRECORDED_TARGET]);
    assert!(fixture.db.ban_record(CHAT, BANNED_TARGET).await.unwrap().is_some());
    assert!(fixture.db.ban_record(CHAT, UNCERTAIN_TARGET).await.unwrap().is_none());
    assert!(fixture.db.ban_record(CHAT, APPROVED_TARGET).await.unwrap().is_none());
    assert!(fixture.db.ban_record(CHAT, UNRECORDED_TARGET).await.unwrap().is_none());
}

#[tokio::test]
async fn partial_sweep_buttons_survive_restart_and_mix_with_replies_on_the_original_card() {
    for action in [":ban", ":kick"] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sweep.db");
        let f = Fixture::open_at("enforce", true, &[], &path).await;
        let (card, id) = ready_sweep(&f, &path, &[51, 52, 53], None).await;
        f.enable_review_owner(ADMIN);
        let select = Fixture::callback_data(&card, ":t1,1");
        f.dispatch("callback_query", callback(&select, ADMIN, CARD_CHAT, id))
            .await;
        let selected = f.calls("editMessageText").pop().unwrap();
        let apply = Fixture::callback_data(&selected, action);
        let old = callback(&apply, ADMIN, CARD_CHAT, id);
        if action == ":kick" {
            // Losing optional evidence must not reopen an accepted Telegram action on restart.
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER fail_kick_time BEFORE UPDATE OF kicked_at ON member_sweep_entries
                 BEGIN SELECT RAISE(ABORT,'fixture timestamp failure'); END;",
                )
                .unwrap();
            f.api
                .dated_member_lookups
                .lock()
                .unwrap()
                .insert(52, UNIX_EPOCH + Duration::from_secs(NOW as u64));
        }
        f.dispatch("callback_query", old.clone()).await;
        let partial = wait_for_call(&f, "editMessageText", |edit| {
            edit["message_id"] == id
                && edit["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("已處置") && text.contains("回覆此卡 /kick 1 3 "))
        })
        .await;
        let body = partial["text"].as_str().unwrap();
        assert!(
            body.lines()
                .any(|line| line.starts_with("2. Test（52）") && line.contains("已處置")),
            "{body}"
        );
        assert!(body.contains("已選 0 位"), "{body}");
        let markup = partial["reply_markup"].to_string();
        assert!(
            markup.contains(":t0,1") && markup.contains(":t2,1") && !markup.contains(":t1,"),
            "{markup}"
        );
        let mut ban = json!({"chat_id":CHAT,"user_id":52});
        if action == ":kick" {
            ban["until_date"] = json!(NOW + 60);
        }
        assert_eq!(f.calls("banChatMember"), [ban]);
        let recorded: (String, Option<i64>) = rusqlite::Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT result,kicked_at FROM member_sweep_entries WHERE user_id=52",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(recorded, ("succeeded".into(), None));
        f.db.close().await.unwrap();

        // The fresh fake considers all three accounts present. A stale button
        // must still fail even though Telegram would accept another ban.
        let f = Fixture::open_at("enforce", true, &[], &path).await;
        f.enable_review_owner(ADMIN);
        f.api
            .dated_member_lookups
            .lock()
            .unwrap()
            .insert(52, UNIX_EPOCH + Duration::from_secs(NOW as u64));
        f.dispatch("callback_query", old).await;
        assert_eq!(
            f.calls("answerCallbackQuery").last().unwrap()["text"],
            "這個巡查操作已失效。"
        );
        assert!(f.calls("banChatMember").is_empty());

        let reply = |mid, text: &str, card: &Value| {
            let target = json!({
                "message_id":id, "date":NOW, "chat":group(CARD_CHAT), "from":user(BOT),
                "text":card["text"], "reply_markup":card["reply_markup"]
            });
            let mut command = learner::admin_command(mid, ADMIN, text);
            command["entities"] = json!([{"type":"bot_command","offset":0,"length":5}]);
            reply_to(command, target)
        };
        f.dispatch("message", reply(101_001, "/kick 3", &partial)).await;
        assert_eq!(f.calls("banChatMember"), [json!({"chat_id":CHAT,"user_id":53})]);
        let remaining = f.calls("editMessageText").pop().unwrap();
        assert_eq!(remaining["message_id"], id);
        assert!(remaining["text"].as_str().unwrap().contains("回覆此卡 /kick 1 "));
        let markup = remaining["reply_markup"].to_string();
        assert!(
            markup.contains(":t0,1") && !markup.contains(":t1,") && !markup.contains(":t2,"),
            "{markup}"
        );

        if action == ":kick" {
            f.dispatch("message", reply(101_002, "/kick 1", &remaining)).await;
        } else {
            let all = Fixture::callback_data(&remaining, ":all");
            f.dispatch("callback_query", callback(&all, ADMIN, CARD_CHAT, id)).await;
            let selected = f.calls("editMessageText").pop().unwrap();
            assert!(selected["text"].as_str().unwrap().contains("已選 1 位"));
            let final_ban = Fixture::callback_data(&selected, ":ban");
            f.dispatch("callback_query", callback(&final_ban, ADMIN, CARD_CHAT, id))
                .await;
        }
        let finished = wait_for_call(&f, "editMessageText", |edit| {
            edit["message_id"] == id
                && edit["text"]
                    .as_str()
                    .is_some_and(|text| text.matches("已處置").count() == 3)
        })
        .await;
        assert_eq!(finished["reply_markup"]["inline_keyboard"], json!([]));
        assert!(!finished["text"].as_str().unwrap().contains("/kick"));
        assert_eq!(
            f.calls("banChatMember"),
            [
                json!({"chat_id":CHAT,"user_id":53}),
                json!({"chat_id":CHAT,"user_id":51}),
            ]
        );
    }
}

#[tokio::test]
async fn partial_sweep_keeps_uncertain_rows_inert_and_skip_closes_the_remainder() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("sweep.db");
    let f = Fixture::open_at("enforce", true, &[], &path).await;
    let (card, id) = ready_sweep(&f, &path, &[51, 52], None).await;
    f.enable_review_owner(ADMIN);
    let first = Fixture::callback_data(&card, ":t0,1");
    f.dispatch("callback_query", callback(&first, ADMIN, CARD_CHAT, id))
        .await;
    let apply = Fixture::callback_data(&f.calls("editMessageText").pop().unwrap(), ":ban");
    f.api
        .wire
        .push_result("banChatMember", Err(TgError::new(503, "fixture delivery unknown")));
    // The in-flight render can already show an uncertain result. Wait for the
    // worker's final card before using its versioned skip button.
    let before = f.calls("editMessageText").len();
    f.dispatch("callback_query", callback(&apply, ADMIN, CARD_CHAT, id))
        .await;
    let partial = wait_for_call(&f, "editMessageText", |edit| {
        f.calls("editMessageText").len() >= before + 2
            && edit["message_id"] == id
            && edit["text"]
                .as_str()
                .is_some_and(|text| text.contains("結果待人工確認") && text.contains("回覆此卡 /kick 2 "))
    })
    .await;
    assert!(!partial["reply_markup"].to_string().contains(":t0,"));
    let remaining = Fixture::callback_data(&partial, ":t1,1");
    let skip = Fixture::callback_data(&partial, ":skip");
    f.dispatch("callback_query", callback(&skip, ADMIN, CARD_CHAT, id))
        .await;
    let closed = f.calls("editMessageText").pop().unwrap();
    assert_eq!(closed["reply_markup"]["inline_keyboard"], json!([]));
    let body = closed["text"].as_str().unwrap();
    assert!(
        !body.contains("/kick") && body.contains("結果待人工確認") && body.contains("已略過"),
        "{body}"
    );
    for stale in [first, apply, remaining] {
        f.dispatch("callback_query", callback(&stale, ADMIN, CARD_CHAT, id))
            .await;
        assert_eq!(
            f.calls("answerCallbackQuery").last().unwrap()["text"],
            "這個巡查操作已失效。"
        );
    }
    assert_eq!(f.calls("banChatMember"), [json!({"chat_id":CHAT,"user_id":51})]);
}

#[tokio::test]
async fn sweep_and_command_bans_share_their_confirmation_time_with_the_learner() {
    struct TickingClock(AtomicI64);
    impl zeta_gate::clock::Clock for TickingClock {
        fn now(&self) -> SystemTime {
            UNIX_EPOCH + Duration::from_secs(self.0.fetch_add(1, Ordering::Relaxed) as u64)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sweep.db");
    let mut f = Fixture::open_at("enforce", true, &[], &path).await;
    let (card, id) = ready_sweep(&f, &path, &[51], None).await;
    // Each wall-clock read advances one second, including reads across DB awaits.
    let settings = Settings::from_pairs([
        ("BOT_TOKEN", "42:TEST"),
        ("CAP_ADMIN_KEY", "test-admin-key"),
        ("PUBLIC_BASE_URL", "https://gate.example.test"),
        ("ALLOWED_CHAT_IDS", "-100123"),
        ("ADMIN_CHAT_ID", "-100999"),
        ("MODERATION_MODE", "enforce"),
        ("LEARNER_MODE", "on"),
    ])
    .unwrap();
    f.bot = Dispatcher::new(
        f.verifier.clone(),
        Bot::new(f.api.clone(), BOT, "fixture_gate_bot"),
        f.db.clone(),
        Arc::new(settings),
        Arc::new(TickingClock(AtomicI64::new(NOW))),
    );
    let all = Fixture::callback_data(&card, ":all");
    queue_admin_chat(&f, false);
    f.dispatch("callback_query", callback(&all, ADMIN, CARD_CHAT, id)).await;
    let ban = Fixture::callback_data(&f.calls("editMessageText")[0], ":ban");
    queue_admin_chat(&f, false);
    queue_admin_chat(&f, false);
    f.dispatch("callback_query", callback(&ban, ADMIN, CARD_CHAT, id)).await;
    wait_for_call(&f, "editMessageText", |edit| {
        edit["message_id"] == id && edit["text"].as_str().is_some_and(|s| s.contains("已處置"))
    })
    .await;
    f.dispatch("message", message(203, ADMIN, "/kick 52")).await;
    let conn = rusqlite::Connection::open(&path).unwrap();
    for user in [51, 52] {
        let ban = f.db.ban_record(CHAT, user).await.unwrap().unwrap();
        let at: i64 = conn
            .query_row(
                "SELECT outcome_at FROM learner_member_features WHERE chat_id=? AND user_id=? AND outcome='admin_kick'",
                [CHAT, user],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(at, ban.banned_at);
    }
}

#[tokio::test]
async fn sweep_kick_needs_a_trusted_date_and_applies_only_a_sixty_second_ban() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("sweep.db");
    let fixture = Fixture::open_at("enforce", true, &[("LEARNER_MODE", "on")], &database).await;
    let dated_target = 51;
    let undated_target = 52;
    let (card, card_id) = ready_sweep(&fixture, &database, &[dated_target, undated_target], None).await;
    let all = Fixture::callback_data(&card, ":all");
    queue_admin_chat(&fixture, false);
    fixture
        .dispatch("callback_query", callback(&all, ADMIN, CARD_CHAT, card_id))
        .await;

    let kick = Fixture::callback_data(fixture.calls("editMessageText").last().unwrap(), ":kick");
    queue_admin_chat(&fixture, false);
    let mut basic_group = group(CHAT);
    basic_group["type"] = json!("group");
    fixture.api.wire.push_result("getChat", Ok(basic_group));
    fixture
        .dispatch("callback_query", callback(&kick, ADMIN, CARD_CHAT, card_id))
        .await;
    assert!(fixture.calls("banChatMember").is_empty());
    assert_eq!(
        fixture.calls("answerCallbackQuery").last().unwrap()["text"],
        "只有已確認的超級群組支援限時移出。"
    );

    fixture
        .api
        .dated_member_lookups
        .lock()
        .unwrap()
        .insert(dated_target, UNIX_EPOCH + Duration::from_secs(NOW as u64));
    queue_admin_chat(&fixture, false);
    let mut source = group(CHAT);
    source["username"] = json!("example_group");
    fixture.api.wire.push_result("getChat", Ok(source));
    queue_admin_chat(&fixture, false);
    fixture
        .dispatch("callback_query", callback(&kick, ADMIN, CARD_CHAT, card_id))
        .await;
    let finished = wait_for_call(&fixture, "editMessageText", |call| {
        call["text"]
            .as_str()
            .is_some_and(|text| text.contains("已處置") && text.contains("已略過"))
    })
    .await;
    assert_eq!(finished["message_id"], card_id);
    assert!(
        finished["text"]
            .as_str()
            .unwrap()
            .contains(&format!("來源群組 Test（{CHAT}）"))
    );
    assert_sweep_links(
        &finished,
        "Test",
        "https://t.me/example_group",
        &[(dated_target, "Test"), (undated_target, "Test")],
    );
    assert_eq!(
        fixture.calls("banChatMember"),
        vec![json!({"chat_id": CHAT, "user_id": dated_target, "until_date": NOW + 60})]
    );
    assert!(fixture.calls("unbanChatMember").is_empty());
    for target in [dated_target, undated_target] {
        assert!(fixture.db.ban_record(CHAT, target).await.unwrap().is_none());
    }
    let conn = rusqlite::Connection::open(&database).unwrap();
    let times: (i64, i64) = conn
        .query_row(
            "SELECT e.kicked_at,f.outcome_at FROM member_sweep_entries e
         JOIN learner_member_features f ON f.user_id=e.user_id AND f.chat_id=?
         WHERE e.user_id=? AND e.action='kick' AND e.result='succeeded' AND f.outcome='admin_kick'",
            [CHAT, dated_target],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(times, (NOW, NOW));
    let skipped: Option<i64> = conn
        .query_row(
            "SELECT kicked_at FROM member_sweep_entries WHERE user_id=? AND result='skipped'",
            [undated_target],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(skipped, None);
}

#[tokio::test]
async fn nominated_sweep_rechecks_the_owner_and_each_selected_member() {
    for (tier, priority) in [("A", "A 優先"), ("B", "B 待核實")] {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("nominations.db");
        let f = Fixture::open_at("confirmed", true, &[], &database).await;
        let title = "Example Group 🧭";
        let source_url = format!("https://web.telegram.org/k/#{CHAT}");
        f.db.note_chat(CHAT, title, NOW).await.unwrap();
        // Load an already-bound maintenance card, independently of the command-driven scanner.
        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute(
            "INSERT INTO member_sweeps(source_chat_id,actor_id,card_chat_id,card_message_id,created_at,expires_at)
         VALUES(?,?,?,101,?,?)",
            [CHAT, ADMIN, CARD_CHAT, NOW, i64::MAX],
        )
        .unwrap();
        let id = db.last_insert_rowid();
        let members = [
            (APPROVED_TARGET, "Alice 🌸"),
            (BANNED_TARGET, "Alice 🌸"),
            (UNCERTAIN_TARGET, "未知成員"),
        ];
        for (index, (user, label)) in members.into_iter().enumerate() {
            f.db.record_seen(CHAT, user, None, "Alice", NOW).await.unwrap();
            // Even a stored handle must not replace an immutable ID on a long-lived card.
            let username = (user == BANNED_TARGET).then_some("example_member");
            let name = if user == UNCERTAIN_TARGET { "" } else { label };
            db.execute(
                "INSERT INTO member_sweep_entries(sweep_id,position,user_id,name,username,generation,score,reasons)
             VALUES(?,?,?,?,?,0,0,0)",
                rusqlite::params![id, index as i64, user, name, username],
            )
            .unwrap();
            db.execute(
                "INSERT INTO member_sweep_nominations(sweep_id,user_id,tier,ordinal) VALUES(?,?,?,?)",
                rusqlite::params![id, user, tier, index as i64 + 1],
            )
            .unwrap();
        }
        let all = format!("sw:{id}:0:n:all");
        f.enable_review_owner(CENTER_ADMIN);
        f.dispatch("callback_query", callback(&all, ADMIN, CARD_CHAT, 101))
            .await;
        f.enable_review_owner(ADMIN);
        for (data, actor, card) in [
            (format!("sw:{id}:0:all"), ADMIN, 101),
            (all.clone(), CENTER_ADMIN, 101),
            (all.clone(), ADMIN, 102),
        ] {
            f.dispatch("callback_query", callback(&data, actor, CARD_CHAT, card))
                .await;
        }
        assert!(f.calls("editMessageText").is_empty());
        let status = |mid| learner::admin_command(mid, ADMIN, &format!("/sweepstatus {id}"));
        f.dispatch("message", status(202)).await;
        let initial = f.calls("sendMessage").pop().unwrap();
        assert!(!initial["text"].as_str().unwrap().contains("/kick"));
        assert_sweep_links(&initial, title, &source_url, &members);
        assert!(initial["reply_markup"].is_null());
        f.dispatch("callback_query", callback(&all, ADMIN, CARD_CHAT, 101))
            .await;
        let edit = f.calls("editMessageText").pop().unwrap();
        assert!(
            edit["text"]
                .as_str()
                .unwrap()
                .contains(&format!("/kick {tier}1 {tier}2 "))
        );
        assert!(
            edit["text"]
                .as_str()
                .unwrap()
                .contains(&format!("{priority} · 人工提名，未裁定"))
        );
        assert_sweep_links(&edit, title, &source_url, &members);
        assert_eq!(Fixture::callback_data(&edit, ":t1,0"), format!("sw:{id}:1:n:t1,0"));
        let ban = Fixture::callback_data(&edit, ":ban");
        assert_eq!(ban, format!("sw:{id}:1:n:ban"));
        f.dispatch(
            "callback_query",
            callback(&format!("sw:{id}:0:n:ban"), ADMIN, CARD_CHAT, 101),
        )
        .await;
        f.enable_review_owner(CENTER_ADMIN);
        f.dispatch("callback_query", callback(&ban, ADMIN, CARD_CHAT, 101))
            .await;
        assert!(f.calls("banChatMember").is_empty());

        f.enable_review_owner(ADMIN);
        let before_claim = f.calls("editMessageText");
        for edit in &before_claim {
            assert_sweep_links(edit, title, &source_url, &members);
        }
        let later = NOW + 31 * 86_400;
        f.clock.set(UNIX_EPOCH + Duration::from_secs(later as u64));
        f.db.prune(later).await.unwrap();
        f.db.approve_member(CHAT, APPROVED_TARGET).await.unwrap();
        f.api.admins.lock().unwrap().insert(UNCERTAIN_TARGET);
        f.dispatch("callback_query", callback(&ban, ADMIN, CARD_CHAT, 101))
            .await;
        wait_for_call(&f, "editMessageText", |edit| {
            edit["text"]
                .as_str()
                .is_some_and(|body| body.matches("已略過").count() == 2 && body.contains("已處置"))
        })
        .await;
        let edits = f.calls("editMessageText");
        assert!(edits.len() >= before_claim.len() + 2);
        for edit in &edits[before_claim.len()..] {
            assert_eq!(edit["message_id"], 101);
            assert_sweep_links(edit, title, &source_url, &members);
            assert_eq!(edit["reply_markup"]["inline_keyboard"], json!([]));
        }
        f.dispatch("message", status(203)).await;
        let finished = f.calls("sendMessage").pop().unwrap();
        assert_sweep_links(&finished, title, &source_url, &members);
        assert!(finished["reply_markup"].is_null());
        f.dispatch("callback_query", callback(&ban, ADMIN, CARD_CHAT, 101))
            .await;
        let bans = f.calls("banChatMember");
        assert_eq!(bans.len(), 1);
        assert_eq!(bans[0]["user_id"], BANNED_TARGET);
    }
}
