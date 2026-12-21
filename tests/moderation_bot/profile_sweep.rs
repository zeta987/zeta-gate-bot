use super::*;

const PROFILE_INVITE_ID: i64 = 711;
const SWEEP_TARGET: i64 = 313;
const LINKED_CHANNEL: &str = "linked_fixture_catalog";

fn queue_linked_profile(fixture: &Fixture, user_id: i64) {
    queue_profile_channel(fixture, user_id, -100_173);
}

fn queue_profile_channel(fixture: &Fixture, user_id: i64, channel_id: i64) {
    fixture.api.wire.push_result(
        "getChat",
        Ok(json!({
            "id": user_id,
            "type": "private",
            "first_name": "Fixture",
            "personal_chat": {"id": channel_id, "type": "channel", "username": LINKED_CHANNEL}
        })),
    );
}

fn queue_private_center(fixture: &Fixture) {
    fixture.api.wire.push_result("getChat", Ok(group(CARD_CHAT)));
}

fn queue_test_source(fixture: &Fixture) {
    fixture.api.wire.push_result("getChat", Ok(group(CHAT)));
}

async fn sweep_test_result(fixture: &Fixture, message_id: i64, source: i64) -> Value {
    let existing = fixture.calls("sendMessage").len();
    let mut command = message(message_id, ADMIN, &format!("/sweep {source}"));
    command["chat"] = group(CARD_CHAT);
    fixture.dispatch("message", command).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(reply) = fixture.calls("sendMessage").into_iter().nth(existing) {
                break reply;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sweep should return a result")
}

#[tokio::test]
async fn test_profile_confirmation_previews_linked_channel_without_enforcement() {
    const OTHER: i64 = -100124;
    let fixture = Fixture::open_with(
        "confirmed",
        true,
        &[
            ("ALLOWED_CHAT_IDS", "-100123,-100124"),
            ("PROFILE_ATTRIBUTION_TEST_CHAT_ID", "-100123"),
            ("MODERATION_MODE_OVERRIDES", "-100123:shadow"),
        ],
    )
    .await;
    queue_linked_profile(&fixture, SENDER);
    queue_test_source(&fixture);
    queue_private_center(&fixture);
    fixture
        .dispatch("message", message(PROFILE_INVITE_ID, SENDER, "⬅️⬅️看這"))
        .await;
    let card = fixture.card();
    let button = Fixture::callback_data(&card, &format!(":{LINKED_CHANNEL}"));
    assert!(button.starts_with("pt:"));
    assert_eq!(card["parse_mode"], "HTML");
    assert!(fixture.calls("sendRichMessage").is_empty());
    assert_eq!(card["reply_markup"]["inline_keyboard"].as_array().unwrap().len(), 1);
    let case = fixture.case_for(&button).await;
    let card_id = case.card_message_id.unwrap();

    fixture
        .dispatch(
            "callback_query",
            callback(&format!("mc:{}:confirm", case.id), ADMIN, CARD_CHAT, card_id),
        )
        .await;
    fixture
        .dispatch("callback_query", callback(&button, SENDER, CARD_CHAT, card_id))
        .await;
    queue_private_center(&fixture);
    queue_test_source(&fixture);
    let baseline = sweep_test_result(&fixture, 715, CHAT).await;
    assert!(baseline["text"].as_str().unwrap().contains("沒有有效的頻道歸因"));

    let mut public_source = group(CHAT);
    public_source["username"] = json!("public_test");
    fixture.api.wire.push_result("getChat", Ok(public_source));
    queue_private_center(&fixture);
    queue_linked_profile(&fixture, SENDER);
    fixture
        .dispatch("callback_query", callback(&button, ADMIN, CARD_CHAT, card_id))
        .await;
    assert!(
        fixture.calls("answerCallbackQuery").last().unwrap()["show_alert"]
            .as_bool()
            .unwrap()
    );

    queue_test_source(&fixture);
    queue_private_center(&fixture);
    queue_profile_channel(&fixture, SENDER, -100_174);
    fixture
        .dispatch("callback_query", callback(&button, ADMIN, CARD_CHAT, card_id))
        .await;
    assert_eq!(fixture.calls("answerCallbackQuery").last().unwrap()["show_alert"], true);

    queue_test_source(&fixture);
    queue_private_center(&fixture);
    queue_linked_profile(&fixture, SENDER);
    fixture
        .dispatch("callback_query", callback(&button, ADMIN, CARD_CHAT, card_id))
        .await;
    assert!(
        fixture.calls("editMessageText").last().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("已記錄測試頻道歸因")
    );
    assert_eq!(fixture.case_for(&button).await.state, "open");
    assert!(!fixture.db.confirmed_destination(CHAT, LINKED_CHANNEL).await);

    queue_private_center(&fixture);
    queue_test_source(&fixture);
    queue_linked_profile(&fixture, SENDER);
    queue_test_source(&fixture);
    queue_private_center(&fixture);
    let found = sweep_test_result(&fixture, 716, CHAT).await;
    let text = found["text"].as_str().unwrap();
    assert!(text.contains("巡查測試命中"));
    assert!(text.contains(&SENDER.to_string()));
    assert!(!text.contains(LINKED_CHANNEL));
    assert!(found["reply_markup"].is_null());

    fixture.api.chat_admins.lock().unwrap().insert((OTHER, ADMIN));
    fixture
        .db
        .record_seen(OTHER, SENDER, None, "Fixture", NOW)
        .await
        .unwrap();
    queue_private_center(&fixture);
    queue_linked_profile(&fixture, SENDER);
    queue_private_center(&fixture);
    let unrelated = sweep_test_result(&fixture, 717, OTHER).await;
    assert_eq!(
        unrelated["text"],
        format!(
            "<b>巡查完成</b>\n來源群：<code>{OTHER}</code>\n讀取名單：1 人\n候選人：0 人\n審核卡：0 張\n\
             資料未查完：0 人\n沒有符合條件的巡查候選。"
        )
    );
    assert!(unrelated["reply_markup"].is_null());
    for method in [
        "banChatMember",
        "unbanChatMember",
        "restrictChatMember",
        "deleteMessage",
        "deleteMessages",
    ] {
        assert!(fixture.calls(method).is_empty(), "{method}");
    }
}

#[tokio::test]
async fn explicitly_attributed_profile_channel_is_detected_by_later_sweep() {
    let fixture = Fixture::open("enforce", true).await;
    queue_linked_profile(&fixture, SENDER);
    queue_private_center(&fixture);
    fixture
        .dispatch("message", message(PROFILE_INVITE_ID, SENDER, "⬅️⬅️看這"))
        .await;

    let card = fixture.card();
    let button = Fixture::callback_data(&card, &format!(":profile:{LINKED_CHANNEL}"));
    assert!(rich_markdown(&card).contains(&format!(
        "<p>發文時觀察到的個人頻道目的地：<code>@{LINKED_CHANNEL}</code></p>"
    )));
    let case = fixture.case_for(&button).await;
    assert!(!fixture.db.confirmed_destination(CHAT, LINKED_CHANNEL).await);
    queue_private_center(&fixture);
    fixture
        .dispatch(
            "callback_query",
            callback(&button, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert!(fixture.db.confirmed_destination(CHAT, LINKED_CHANNEL).await);

    fixture.db.note_chat(CHAT, "Example Group", NOW).await.unwrap();
    fixture
        .db
        .record_seen(CHAT, SWEEP_TARGET, None, "Fixture", NOW)
        .await
        .unwrap();
    queue_private_center(&fixture);
    queue_linked_profile(&fixture, SWEEP_TARGET);
    queue_private_center(&fixture);
    queue_private_center(&fixture);
    let before = fixture.calls("sendMessage").len();
    let mut command = message(712, ADMIN, &format!("/sweep {CHAT}"));
    command["chat"] = group(CARD_CHAT);
    fixture.dispatch("message", command).await;

    sweep::wait_for_summary(&fixture).await;
    let messages = fixture.calls("sendMessage");
    let [sweep_card, summary] = &messages[before..] else {
        panic!("a matching profile should produce a sweep card and a summary");
    };
    assert!(Fixture::callback_data(sweep_card, ":all").starts_with("sw:"));
    assert_eq!(summary["chat_id"], CARD_CHAT);

    let text = sweep_card["text"].as_str().unwrap();
    assert_eq!(sweep_card["chat_id"], CARD_CHAT);
    assert!(text.contains(&SWEEP_TARGET.to_string()));
    assert!(text.contains("已確認的目的地"));
    assert!(!text.contains(LINKED_CHANNEL));
    assert_eq!(fixture.calls("banChatMember").len(), 1);
}
