use super::*;

const REVIEW: i64 = -100999;

fn assert_rich_help(sent: &Value) -> &str {
    for key in ["text", "parse_mode", "entities", "reply_markup"] {
        assert!(sent.get(key).is_none(), "unexpected {key} in help");
    }
    assert_eq!(sent["rich_message"]["skip_entity_detection"], true);
    let markdown = sent["rich_message"]["markdown"].as_str().unwrap();
    assert!(markdown.contains("/help") && markdown.contains("<details><summary>"));
    markdown
}

async fn configured() -> Harness {
    Harness::with_config(
        Db::open(":memory:").await.unwrap(),
        &[
            ("ADMIN_CHAT_ID", "-100999"),
            ("ALLOWED_CHAT_IDS", "-100111,-100222"),
            ("SHARED_CONFIRMATION_GROUPS", "-100111,-100222"),
            ("LEARNER_MODE", "off"),
            ("LLM_MODE", "off"),
        ],
    )
    .await
}

fn review(h: &mut Harness, text: &str) -> Value {
    let mut message = h.message(ADMIN, text);
    message["chat"] = json!({"id":REVIEW,"type":"supergroup"});
    message
}

async fn teaching_command(h: &mut Harness, text: &str, owners: &[i64]) -> Value {
    h.api
        .chats
        .lock()
        .unwrap()
        .insert(REVIEW, json!({"id":REVIEW,"type":"supergroup"}));
    for &owner in owners {
        h.api
            .transport
            .push_result("getChatAdministrators", Ok(json!([member(owner, "creator")])));
    }
    let command = review(h, text);
    let index = h.calls("sendMessage").len();
    h.update("message", command).await;
    h.calls("sendMessage")[index].clone()
}

#[tokio::test]
async fn teaching_menu_aliases_keep_owner_checks_and_search_arguments() {
    let mut h = configured().await;
    for (kind, text) in [
        ("message", "/teachall_remove@another_bot 2"),
        ("edited_message", "/teachall_remove 2"),
        ("message", "/teachall_unknown 2"),
    ] {
        let command = review(&mut h, text);
        h.update(kind, command).await;
    }
    assert!(h.api.transport.calls().is_empty());
    let saved = teaching_command(&mut h, "/teachall sample phrase", &[ADMIN, ADMIN]).await;
    assert!(saved["text"].as_str().unwrap().contains("#2"));
    let denied = teaching_command(&mut h, "/teachall_list", &[VETERAN]).await;
    assert!(denied["text"].as_str().unwrap().contains("現任群主"));
    let listed = teaching_command(&mut h, "/teachall_list@GATE_BOT 1 sample phrase", &[ADMIN]).await;
    assert!(listed["text"].as_str().unwrap().contains("#2"));
    assert!(listed["reply_parameters"].is_null());
    let help = teaching_command(&mut h, "/teachall_help", &[ADMIN]).await;
    let missing = teaching_command(&mut h, "/teachall_remove", &[ADMIN]).await;
    assert_eq!(missing["text"], help["text"]);
    let removed = teaching_command(&mut h, "/teachall_remove 2", &[ADMIN, ADMIN]).await;
    assert!(removed["text"].as_str().unwrap().contains("已撤回"));
}

#[tokio::test]
async fn status_menu_aliases_keep_missing_ids_out_of_profile_lookup_and_changes() {
    let mut h = configured().await;
    for command in ["/teachstatus_emoji", "/teachstatus_remove"] {
        let help = teaching_command(&mut h, command, &[ADMIN]).await;
        assert!(help["text"].as_str().unwrap().contains("/teachstatus emoji"));
    }
    assert!(h.calls("getCustomEmojiStickers").is_empty());
    assert_eq!(h.ids("getChat", "chat_id"), [REVIEW, REVIEW]);
    let saved = teaching_command(&mut h, "/teachstatus_emoji 123456", &[ADMIN, ADMIN]).await;
    assert!(saved["text"].as_str().unwrap().contains("#1"));
    let listed = teaching_command(&mut h, "/teachstatus_list 1", &[ADMIN, ADMIN]).await;
    assert!(listed["text"].as_str().unwrap().contains("#1"));
    let removed = teaching_command(&mut h, "/teachstatus_remove 1", &[ADMIN, ADMIN]).await;
    assert!(removed["text"].as_str().unwrap().contains("已移除"));
    let empty = teaching_command(&mut h, "/teachstatus_list", &[ADMIN]).await;
    assert!(empty["text"].as_str().unwrap().contains("目前沒有"));
}

#[tokio::test(start_paused = true)]
async fn dedicated_review_group_gets_one_rich_reply_in_topic_and_deletes_it_after_a_minute() {
    let mut h = configured().await;
    let mut command = review(&mut h, "/help@GATE_BOT");
    command["is_topic_message"] = json!(true);
    command["message_thread_id"] = json!(90);
    h.update("message", command.clone()).await;
    assert_eq!(h.api.transport.calls().len(), 1);
    let sent = &h.calls("sendRichMessage")[0];
    assert_eq!(sent["chat_id"], REVIEW);
    let text = assert_rich_help(sent);
    assert_eq!(sent["message_thread_id"], 90);
    assert_eq!(sent["reply_parameters"]["message_id"], command["message_id"]);
    for expected in [
        "/teachall 素材",
        "/teachall list [頁碼] [關鍵字]",
        "私訊查看",
        "附件只存指紋",
        "/teachall remove 編號",
        "/teachstatus emoji",
        "/raid status",
        "/unban",
        "/sweepstatus",
        "Google",
    ] {
        assert!(text.contains(expected), "{expected}");
    }
    for legacy in ["/teach", "/blacklist", "/black"] {
        assert!(
            !text
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '/'))
                .any(|word| word == legacy),
            "{legacy}"
        );
    }
    for hidden in [
        "/teachall remove blacklist",
        "/teachall remove teach",
        "/digest",
        "/learned",
        "踢人後自動學習",
        "-100111",
        "-100222",
        "-100999",
    ] {
        assert!(!text.contains(hidden), "{hidden}");
    }
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(59)).await;
    tokio::task::yield_now().await;
    assert!(h.calls("deleteMessages").is_empty());
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        h.calls("deleteMessages"),
        [json!({"chat_id":REVIEW,"message_ids":[command["message_id"],1]})]
    );
}

#[tokio::test]
async fn only_fresh_addressed_review_commands_use_the_existing_throttle() {
    let mut h = configured().await;
    let other = review(&mut h, "/help@another_bot");
    h.update("message", other).await;
    let mut edit = review(&mut h, "/help");
    h.update("edited_message", edit.clone()).await;
    edit["edit_date"] = json!(NOW);
    h.update("message", edit).await;
    let mut public = review(&mut h, "/help");
    public["chat"]["username"] = json!("example_group");
    h.update("message", public).await;
    assert!(h.api.transport.calls().is_empty());
    for _ in 0..6 {
        let command = review(&mut h, "/help");
        h.update("message", command).await;
    }
    assert_eq!(h.ids("sendRichMessage", "chat_id"), [REVIEW; 5]);
    assert_eq!(h.api.transport.calls().len(), 5);
}

#[tokio::test]
async fn managed_review_group_without_a_pool_leaves_teaching_out() {
    let mut h = Harness::with_config(Db::open(":memory:").await.unwrap(), &[("ADMIN_CHAT_ID", "-100111")]).await;
    h.send(ADMIN, "/help").await;
    let sent = &h.calls("sendRichMessage")[0];
    let text = assert_rich_help(sent);
    assert!(text.contains("/raid status") && text.contains("/sweep "));
    assert!(!text.contains("/teach") && !text.contains("/blacklist") && !text.contains("/digest"));
}

#[tokio::test(start_paused = true)]
async fn ordinary_chats_do_not_receive_the_management_guide() {
    let mut h = configured().await;
    let mut foreign = review(&mut h, "/help");
    foreign["chat"]["id"] = json!(-100333);
    h.update("message", foreign).await;
    assert!(h.calls("sendRichMessage").is_empty());
    assert!(h.calls("sendMessage").is_empty());
    let command = h.message(ADMIN, "/help");
    h.update("message", command.clone()).await;
    let mut private = h.message(ADMIN, "/help");
    private["chat"] = json!({"id":ADMIN,"type":"private"});
    h.update("message", private).await;
    let replies = h.calls("sendRichMessage");
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["chat_id"], CHAT);
    assert_eq!(replies[1]["chat_id"], ADMIN);
    assert_eq!(replies[0]["reply_parameters"]["message_id"], command["message_id"]);
    assert!(replies[1].get("reply_parameters").is_none());
    assert_eq!(assert_rich_help(&replies[0]), texts::HELP_GROUP);
    assert_eq!(assert_rich_help(&replies[1]), texts::HELP_PRIVATE);
    assert!(h.calls("sendMessage").is_empty());
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        h.calls("deleteMessages"),
        [json!({"chat_id":CHAT,"message_ids":[command["message_id"],1]})]
    );
}

#[tokio::test]
async fn configured_management_dm_only_lists_commands_applicable_to_that_context() {
    let mut h = Harness::with_config(Db::open(":memory:").await.unwrap(), &[("ADMIN_CHAT_ID", "7")]).await;
    let mut private = h.message(ADMIN, "/help@gate_bot");
    private["chat"] = json!({"id":ADMIN,"type":"private"});
    h.update("message", private).await;
    assert_eq!(h.api.transport.calls().len(), 1);
    let sent = &h.calls("sendRichMessage")[0];
    assert_eq!(sent["chat_id"], ADMIN);
    assert!(sent["reply_parameters"].is_null());
    let text = assert_rich_help(sent);
    assert!(text.contains("/sweep ") && text.contains("/sweepstatus"));
    assert!(!text.contains("/teach") && !text.contains("/raid") && !text.contains("/unban 群組ID"));
    let mut other = h.message(VETERAN, "/help");
    other["chat"] = json!({"id":VETERAN,"type":"private"});
    h.update("message", other).await;
    assert_eq!(assert_rich_help(&h.calls("sendRichMessage")[1]), texts::HELP_PRIVATE);
}

#[tokio::test]
async fn private_start_fallback_uses_rich_help_but_verification_keeps_html() {
    let mut h = configured().await;
    for command in ["/start", "/start other", "/start v_invalid"] {
        let mut message = h.message(VETERAN, command);
        message["chat"] = json!({"id":VETERAN,"type":"private"});
        h.update("message", message).await;
    }
    let replies = h.calls("sendRichMessage");
    assert_eq!(replies.len(), 2);
    for sent in &replies {
        assert_eq!(assert_rich_help(sent), texts::HELP_PRIVATE);
        assert_eq!(sent["chat_id"], VETERAN);
        assert!(sent.get("reply_parameters").is_none());
    }
    let verification = h.calls("sendMessage");
    assert_eq!(verification.len(), 1);
    assert_eq!(verification[0]["parse_mode"], "HTML");
    assert_eq!(verification[0]["text"], texts::LINK_INVALID);
}

#[tokio::test(start_paused = true)]
async fn group_help_keeps_failed_sends_out_of_the_deletion_queue() {
    let mut h = configured().await;
    h.api
        .transport
        .push_result("sendRichMessage", Err(TgError::new(400, "fixture failure")));
    let command = review(&mut h, "/help");
    h.update("message", command).await;
    h.api
        .transport
        .push_result("sendRichMessage", Err(TgError::new(0, "request timed out")));
    let command = review(&mut h, "/help");
    h.update("message", command).await;
    assert_eq!(h.calls("sendRichMessage").len(), 2);
    assert!(h.calls("sendMessage").is_empty());
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::task::yield_now().await;
    assert!(h.calls("deleteMessages").is_empty());
}

#[tokio::test(start_paused = true)]
async fn explicit_rich_format_rejection_retries_once_as_plain_text_in_the_same_topic() {
    let mut h = configured().await;
    h.api.transport.push_result(
        "sendRichMessage",
        Err(TgError::new(400, "Bad Request: can't parse rich message")),
    );
    let mut command = review(&mut h, "/help");
    command["is_topic_message"] = json!(true);
    command["message_thread_id"] = json!(91);
    h.update("message", command.clone()).await;
    let calls = h.api.transport.calls();
    assert_eq!(calls.len(), 2);
    let (method, rich) = &calls[0];
    assert_eq!(method, "sendRichMessage");
    assert_rich_help(rich);
    let (method, plain) = &calls[1];
    assert_eq!(method, "sendMessage");
    for body in [rich, plain] {
        assert_eq!(body["chat_id"], REVIEW);
        assert_eq!(body["message_thread_id"], 91);
        assert_eq!(body["reply_parameters"]["message_id"], command["message_id"]);
        assert!(body.get("reply_markup").is_none());
    }
    for key in ["parse_mode", "entities", "rich_message"] {
        assert!(plain.get(key).is_none(), "unexpected {key} in plain help");
    }
    let text = plain["text"].as_str().unwrap();
    assert!(text.contains("/teachall") && text.contains("/raid"));
    assert!(!text.contains(['<', '>', '`', '|']) && !text.contains("**") && !text.contains("/digest"));
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        h.calls("deleteMessages"),
        [json!({"chat_id":REVIEW,"message_ids":[command["message_id"],1]})]
    );
}
