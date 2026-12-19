use super::*;

const APPROVED_TARGET: i64 = 50;
const BANNED_TARGET: i64 = 51;
const UNCERTAIN_TARGET: i64 = 52;
const UNRECORDED_TARGET: i64 = 53;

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

async fn wait_for_call(fixture: &Fixture, method: &str, matches: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(call) = fixture.calls(method).into_iter().rev().find(&matches) {
                return call;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing {method} call with expected sweep state"))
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

async fn ready_sweep(fixture: &Fixture, database: &Path, targets: &[i64], live_source: Option<&Value>) -> (Value, i64) {
    fixture.seed_confirmed().await;
    let stored_title = if live_source.is_some() { "" } else { "Example Group" };
    fixture.db.note_chat(CHAT, stored_title, NOW).await.unwrap();
    fixture.api.admins.lock().unwrap().insert(BOT);
    queue_admin_chat(fixture, false);
    for &target in targets {
        fixture.db.record_seen(CHAT, target, None, "Test", NOW).await.unwrap();
        fixture.api.wire.push_result(
            "getChat",
            Ok(json!({"id": target, "type": "private", "bio": "https://t.me/fixture_deals_bot"})),
        );
    }
    queue_admin_chat(fixture, false);
    if let Some(source) = live_source {
        fixture.api.wire.push_result("getChat", Ok(source.clone()));
    }
    sweep_command(fixture, ADMIN).await;
    let card = wait_for_call(fixture, "sendMessage", |call| call["reply_markup"].is_object()).await;
    let all = Fixture::callback_data(&card, ":all");
    let batch_id: i64 = all.split(':').nth(1).unwrap().parse().unwrap();
    let db = rusqlite::Connection::open(database).unwrap();
    let card_id = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let card_id: Option<i64> = db
                .query_row(
                    "SELECT card_message_id FROM member_sweeps WHERE id=?",
                    [batch_id],
                    |row| row.get(0),
                )
                .unwrap();
            if let Some(id) = card_id {
                break id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sweep card was never bound");
    (card, card_id)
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
    assert_eq!(notices.len(), 2);
    assert_eq!(notices[1]["text"], card["text"]);
    assert_eq!(notices[1]["entities"], card["entities"]);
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
    assert_eq!(fixture.calls("sendMessage")[1]["entities"], card["entities"]);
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
    let notice = wait_for_call(&fixture, "sendMessage", |call| call["chat_id"] == CARD_CHAT).await;
    assert_eq!(
        notice["text"],
        "這一頁沒有已確認的巡查候選，有 1 位成員的即時資料未能查完。"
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
    let before_name = card["text"].as_str().unwrap().split_once("Example Group").unwrap().0;
    assert_eq!(
        card["entities"],
        json!([{
            "type":"text_link",
            "offset":before_name.encode_utf16().count(),
            "length":"Example Group".encode_utf16().count(),
            "url":format!("https://web.telegram.org/k/#{CHAT}")
        }])
    );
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
        assert_eq!(edit["entities"], card["entities"]);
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
async fn sweep_kick_needs_a_trusted_date_and_applies_only_a_sixty_second_ban() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("sweep.db");
    let fixture = Fixture::open_at("enforce", true, &[], &database).await;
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
    assert_eq!(finished["entities"][0]["url"], "https://t.me/example_group");
    assert_eq!(finished["entities"][0]["length"], 4);
    assert_eq!(
        fixture.calls("banChatMember"),
        vec![json!({"chat_id": CHAT, "user_id": dated_target, "until_date": NOW + 60})]
    );
    assert!(fixture.calls("unbanChatMember").is_empty());
    for target in [dated_target, undated_target] {
        assert!(fixture.db.ban_record(CHAT, target).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn nominated_sweep_rechecks_the_owner_and_each_selected_member() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("nominations.db");
    let f = Fixture::open_at("confirmed", true, &[], &database).await;
    f.db.note_chat(CHAT, "Example Group", NOW).await.unwrap();
    // Load an already-bound maintenance card, independently of the command-driven scanner.
    let db = rusqlite::Connection::open(&database).unwrap();
    db.execute(
        "INSERT INTO member_sweeps(source_chat_id,actor_id,card_chat_id,card_message_id,created_at,expires_at)
         VALUES(?,?,?,101,?,?)",
        [CHAT, ADMIN, CARD_CHAT, NOW, NOW + 900],
    )
    .unwrap();
    let id = db.last_insert_rowid();
    for (index, user) in [APPROVED_TARGET, BANNED_TARGET, UNCERTAIN_TARGET]
        .into_iter()
        .enumerate()
    {
        f.db.record_seen(CHAT, user, None, "Alice", NOW).await.unwrap();
        db.execute(
            "INSERT INTO member_sweep_entries(sweep_id,position,user_id,name,generation,score,reasons)
             VALUES(?,?,?,'Alice',0,0,0)",
            [id, index as i64, user],
        )
        .unwrap();
        db.execute(
            "INSERT INTO member_sweep_nominations(sweep_id,user_id,tier,ordinal) VALUES(?,?,'A',?)",
            [id, user, index as i64 + 1],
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
    f.dispatch("callback_query", callback(&all, ADMIN, CARD_CHAT, 101))
        .await;
    let edit = f.calls("editMessageText").pop().unwrap();
    assert!(edit["text"].as_str().unwrap().contains("A 優先 · 人工提名，未裁定"));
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
    f.dispatch("callback_query", callback(&ban, ADMIN, CARD_CHAT, 101))
        .await;
    let bans = f.calls("banChatMember");
    assert_eq!(bans.len(), 1);
    assert_eq!(bans[0]["user_id"], BANNED_TARGET);
}
