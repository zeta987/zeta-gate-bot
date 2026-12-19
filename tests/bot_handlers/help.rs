use super::*;

const REVIEW: i64 = -100999;

fn assert_markdown_help(sent: &Value) {
    assert_eq!(sent["parse_mode"], "MarkdownV2");
    assert_eq!(sent["link_preview_options"]["is_disabled"], true);
    assert!(sent.get("entities").is_none());
    let text = sent["text"].as_str().unwrap();
    assert!(text.contains('*') && text.contains("`/"));
    assert!(!text.contains("<b>") && !text.contains("<code>"));
    assert!(text.encode_utf16().count() <= 4096);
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

#[tokio::test(start_paused = true)]
async fn dedicated_review_group_gets_one_markdown_reply_in_topic_and_deletes_it_after_a_minute() {
    let mut h = configured().await;
    let mut command = review(&mut h, "/help@GATE_BOT");
    command["is_topic_message"] = json!(true);
    command["message_thread_id"] = json!(90);
    h.update("message", command.clone()).await;
    assert_eq!(h.api.transport.calls().len(), 1);
    let sent = &h.calls("sendMessage")[0];
    assert_eq!(sent["chat_id"], REVIEW);
    assert_markdown_help(sent);
    assert_eq!(sent["message_thread_id"], 90);
    assert_eq!(sent["reply_parameters"]["message_id"], command["message_id"]);
    let text = sent["text"].as_str().unwrap();
    for expected in [
        "/teachall list",
        "/teachall remove",
        "/teachstatus emoji",
        "/blacklist list",
        "/teach remove",
        "/raid status",
        "/unban ",
        "/sweepstatus",
        "Google",
        "黑名單",
    ] {
        assert!(text.contains(expected), "{expected}");
    }
    for hidden in ["/digest", "/learned", "48 小時", "-100111", "-100222", "-100999"] {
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
    assert_eq!(h.ids("sendMessage", "chat_id"), [REVIEW; 5]);
    assert_eq!(h.api.transport.calls().len(), 5);
}

#[tokio::test]
async fn managed_review_group_without_a_pool_leaves_teaching_out() {
    let mut h = Harness::with_config(Db::open(":memory:").await.unwrap(), &[("ADMIN_CHAT_ID", "-100111")]).await;
    h.send(ADMIN, "/help").await;
    assert_markdown_help(&h.calls("sendMessage")[0]);
    let text = h.texts();
    assert!(text.contains("/raid status") && text.contains("/sweep "));
    assert!(!text.contains("/teach") && !text.contains("/blacklist") && !text.contains("/digest"));
}

#[tokio::test]
async fn ordinary_chats_do_not_receive_the_management_guide() {
    let mut h = configured().await;
    let mut foreign = review(&mut h, "/help");
    foreign["chat"]["id"] = json!(-100333);
    h.update("message", foreign).await;
    assert!(h.calls("sendMessage").is_empty());
    h.send(ADMIN, "/help").await;
    let mut private = h.message(ADMIN, "/help");
    private["chat"] = json!({"id":ADMIN,"type":"private"});
    h.update("message", private).await;
    let replies = h.calls("sendMessage");
    assert_eq!(replies.len(), 2);
    assert_markdown_help(&replies[0]);
    assert_markdown_help(&replies[1]);
    assert!(replies[0]["reply_parameters"]["message_id"].is_number());
    assert!(replies[1].get("reply_parameters").is_none());
    assert_eq!(replies[0]["text"], texts::HELP_GROUP);
    assert_eq!(replies[1]["text"], texts::HELP_PRIVATE);
}

#[tokio::test]
async fn configured_management_dm_only_lists_commands_applicable_to_that_context() {
    let mut h = Harness::with_config(Db::open(":memory:").await.unwrap(), &[("ADMIN_CHAT_ID", "7")]).await;
    let mut private = h.message(ADMIN, "/help@gate_bot");
    private["chat"] = json!({"id":ADMIN,"type":"private"});
    h.update("message", private).await;
    assert_eq!(h.api.transport.calls().len(), 1);
    let sent = &h.calls("sendMessage")[0];
    assert_eq!(sent["chat_id"], ADMIN);
    assert_markdown_help(sent);
    assert!(sent["reply_parameters"].is_null());
    let text = sent["text"].as_str().unwrap();
    assert!(text.contains("/sweep ") && text.contains("/sweepstatus"));
    assert!(!text.contains("/teach") && !text.contains("/raid") && !text.contains("/unban 群組ID"));
    let mut other = h.message(VETERAN, "/help");
    other["chat"] = json!({"id":VETERAN,"type":"private"});
    h.update("message", other).await;
    assert_eq!(h.calls("sendMessage")[1]["text"], texts::HELP_PRIVATE);
}

#[tokio::test]
async fn private_start_fallback_uses_markdown_but_verification_keeps_html() {
    let mut h = configured().await;
    for command in ["/start", "/start other", "/start v_invalid"] {
        let mut message = h.message(VETERAN, command);
        message["chat"] = json!({"id":VETERAN,"type":"private"});
        h.update("message", message).await;
    }
    let replies = h.calls("sendMessage");
    assert_eq!(replies.len(), 3);
    for sent in &replies[..2] {
        assert_markdown_help(sent);
        assert_eq!(sent["text"], texts::HELP_PRIVATE);
        assert!(sent.get("reply_parameters").is_none());
    }
    assert_eq!(replies[2]["parse_mode"], "HTML");
    assert_ne!(replies[2]["text"], texts::HELP_PRIVATE);
}

#[tokio::test(start_paused = true)]
async fn group_help_keeps_failed_sends_out_of_the_deletion_queue() {
    let mut h = configured().await;
    h.api
        .transport
        .push_result("sendMessage", Err(TgError::new(400, "fixture failure")));
    let command = review(&mut h, "/help");
    h.update("message", command).await;
    assert_eq!(h.calls("sendMessage").len(), 1);
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::task::yield_now().await;
    assert!(h.calls("deleteMessages").is_empty());
}
