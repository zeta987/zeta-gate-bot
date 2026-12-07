use serde_json::{Value, json};
use zeta_gate::tg::types::Chat;
use zeta_gate::tg::update::{Update, UpdateKind};

#[test]
fn retains_a_message_when_known_fields_have_unexpected_types() {
    let raw = json!({
        "update_id": 501,
        "edited_message": {
            "message_id":77, "date":"unexpected", "edit_date":42,
            "from":{"id":123,"first_name":[],"username":"author"},
            "chat":{"id":-1001234567890_i64,"type":"supergroup","title":13},
            "sender_chat":{"id":-1001234567891_i64,"type":"channel"},
            "text":"😀@valid",
            "entities":[{},{"type":"mention","offset":2,"length":6},{"type":"invalid","offset":[],"length":1}],
            "reply_to_message":{"message_id":66,"from":{"id":124}}
        }
    });
    let update = Update::from_raw(raw.clone());
    assert_eq!(update.update_id, Some(501));
    assert_eq!(update.raw, raw);
    let UpdateKind::EditedMessage(message) = update.kind else {
        panic!("expected an edited message");
    };
    assert_eq!(message.message_id, 77);
    assert_eq!(message.edit_date, Some(42));
    assert_eq!(message.chat.id, -1001234567890);
    let from = message.from.unwrap();
    assert_eq!(from.id, 123);
    assert_eq!(from.raw["first_name"], json!([]));
    assert_eq!(message.sender_chat.unwrap().id, -1001234567891);
    assert_eq!(message.text.as_deref(), Some("😀@valid"));
    assert_eq!(message.entities.len(), 1);
    assert_eq!(message.entities[0].kind, "mention");
    assert_eq!(message.reply_to_message.unwrap().message_id, 66);
    assert_eq!(message.raw, raw["edited_message"]);
}

#[test]
fn retains_unknown_update_and_dispatches_a_valid_neighbor() {
    let future = json!({"update_id":601,"future_update":{"value":true}});
    let update = Update::from_raw(future.clone());
    assert_eq!(update.update_id, Some(601));
    assert!(matches!(update.kind, UpdateKind::Other));
    assert_eq!(update.raw, future);

    let update = Update::from_raw(json!({"update_id":602,"callback_query":{
        "id":"q","from":{"id":123},"data":"g:p:sid",
        "message":{"message_id":31,"date":0,"chat":{"id":-11}}
    }}));
    let UpdateKind::CallbackQuery(query) = update.kind else {
        panic!("expected callback");
    };
    assert_eq!(query.from.id, 123);
    assert_eq!(query.data.as_deref(), Some("g:p:sid"));
    assert_eq!(query.message.unwrap().date, 0);
}

#[test]
fn nested_message_decoding_stops_at_32_nodes_and_keeps_the_wire_payload() {
    let replies = (1..=34).rev().fold(
        Value::Null,
        |reply, message_id| json!({"message_id":message_id,"text":"Reply","reply_to_message":reply}),
    );
    let raw = json!({"update_id":603,"message":replies});
    let update = Update::from_raw(raw.clone());
    assert_eq!(update.raw, raw);
    let UpdateKind::Message(message) = update.kind else {
        panic!("expected message");
    };
    let mut node = message.as_ref();
    let mut wire = &raw["message"];
    for id in 1..=32 {
        assert_eq!(node.message_id, id);
        assert_eq!(node.text.as_deref(), Some("Reply"));
        assert_eq!(&node.raw, wire);
        if id < 32 {
            node = node.reply_to_message.as_deref().unwrap();
            wire = &wire["reply_to_message"];
        }
    }
    assert!(node.reply_to_message.is_none());
    assert_eq!(node.raw["reply_to_message"]["message_id"], 33);
}

#[test]
fn nested_chat_decoding_retains_a_readable_neighbor_when_one_field_is_unexpected() {
    let mut raw = (1..=34).rev().fold(
        Value::Null,
        |personal_chat, id| json!({"id":id,"type":"private","title":"Profile","personal_chat":personal_chat}),
    );
    raw["personal_chat"]["title"] = json!(["unexpected field type"]);
    let chat: Chat = serde_json::from_value(raw.clone()).unwrap();
    let mut node = &chat;
    let mut wire = &raw;
    for id in 1..=32 {
        assert_eq!(node.id, id);
        assert_eq!(node.kind, "private");
        assert_eq!(node.title.as_deref(), if id == 2 { None } else { Some("Profile") });
        assert_eq!(&node.raw, wire);
        if id < 32 {
            node = node.personal_chat.as_deref().unwrap();
            wire = &wire["personal_chat"];
        }
    }
    assert!(node.personal_chat.is_none());
    assert_eq!(node.raw["personal_chat"]["id"], 33);
}
