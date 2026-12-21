use super::*;

const TARGET: i64 = 1000001;
const BOT: i64 = 42;

fn private(id: i64) -> Value {
    json!({"id":id, "type":"private", "first_name":"Example"})
}

fn set_target(h: &Harness, username: &str, status: &str) {
    let mut target = member(TARGET, status);
    target["user"]["username"] = json!(username);
    h.api.members.lock().unwrap().insert((CHAT, TARGET), target);
}

async fn begin() -> (Harness, String) {
    let mut h = Harness::new().await;
    h.api.statuses.lock().unwrap().insert(BOT, "administrator");
    set_target(&h, "example_seller", "member");
    assert_eq!(h.db.resolve_username("example_seller").await.unwrap(), None);
    h.send(ADMIN, "/kick @example_seller").await;
    let sent = h.calls("sendMessage").pop().unwrap();
    assert_eq!(sent["chat_id"], CHAT);
    let url = &sent["reply_markup"]["inline_keyboard"][0][0]["url"];
    let payload = url
        .as_str()
        .unwrap()
        .strip_prefix("https://t.me/gate_bot?start=")
        .unwrap();
    assert!(payload.starts_with("pick_") && payload.len() > 5 && payload.len() <= 64);
    assert!(h.calls("banChatMember").is_empty());
    (h, payload.to_owned())
}

async fn start(h: &mut Harness, actor: i64, payload: &str) {
    let mut command = h.message(actor, &format!("/start {payload}"));
    command["chat"] = private(actor);
    h.update("message", command).await;
}

async fn open(h: &mut Harness, payload: &str) -> i32 {
    start(h, ADMIN, payload).await;
    let sent = h.calls("sendMessage").pop().unwrap();
    assert_eq!(sent["chat_id"], ADMIN);
    let request = &sent["reply_markup"]["keyboard"][0][0]["request_users"];
    assert_eq!(request["user_is_bot"], false);
    assert_eq!(request["max_quantity"], 1);
    assert!(h.calls("banChatMember").is_empty());
    i32::try_from(request["request_id"].as_i64().unwrap()).unwrap()
}

async fn share(h: &mut Harness, actor: i64, request: i32) {
    h.update(
        "message",
        json!({
            "message_id":h.id+1, "date":NOW, "from":user(actor), "chat":private(actor),
            "users_shared":{"request_id":request,"users":[{"user_id":TARGET}]}
        }),
    )
    .await;
}

fn confirmations(h: &Harness) -> Vec<Value> {
    h.calls("sendMessage")
        .into_iter()
        .filter(|sent| {
            sent["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                .as_str()
                .is_some_and(|data| data.starts_with("kp:"))
        })
        .collect()
}

async fn select() -> (Harness, Value, String, String) {
    let (mut h, payload) = begin().await;
    let request = open(&mut h, &payload).await;
    share(&mut h, ADMIN, request).await;
    assert!(h.calls("banChatMember").is_empty());
    let cards = confirmations(&h);
    assert_eq!(cards.len(), 1);
    let sent = &cards[0];
    assert_eq!(sent["chat_id"], ADMIN);
    let body = sent["text"].as_str().unwrap();
    for expected in [CHAT.to_string(), TARGET.to_string(), "@example_seller".to_owned()] {
        assert!(body.contains(&expected), "{body}");
    }
    let actions: Vec<_> = sent["reply_markup"]["inline_keyboard"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row.as_array().unwrap())
        .map(|button| button["callback_data"].as_str().unwrap())
        .collect();
    let yes = actions.iter().find(|data| data.starts_with("kp:yes:")).unwrap();
    let no = actions.iter().find(|data| data.starts_with("kp:no:")).unwrap();
    let mut card = h.message(BOT, body);
    card["chat"] = private(ADMIN);
    card["message_id"] = json!(1);
    card["reply_markup"] = sent["reply_markup"].clone();
    (h, card, yes.to_string(), no.to_string())
}

#[tokio::test]
async fn unseen_member_requires_original_moderator_and_card_then_bans_once_in_source_group() {
    let (mut h, card, yes, _) = select().await;
    h.api.statuses.lock().unwrap().insert(VETERAN, "administrator");
    h.callback(VETERAN, &yes, card.clone()).await;
    let mut other = card.clone();
    other["message_id"] = json!(2);
    h.callback(ADMIN, &yes, other).await;
    assert!(h.calls("banChatMember").is_empty());
    let click = |id: i64| {
        Update::from_raw(json!({
            "update_id":id, "callback_query":{
                "id":id.to_string(), "from":user(ADMIN), "chat_instance":"test", "data":yes, "message":card
            }
        }))
    };
    tokio::join!(
        h.dispatcher.dispatch(click(h.id + 1)),
        h.dispatcher.dispatch(click(h.id + 2))
    );
    h.dispatcher.dispatch(click(h.id + 3)).await;
    let bans = h.calls("banChatMember");
    assert_eq!(bans.len(), 1);
    assert_eq!(bans[0]["chat_id"], CHAT);
    assert_eq!(bans[0]["user_id"], TARGET);
    assert!(bans[0]["until_date"].is_null() || bans[0]["until_date"] == 0);
}

#[tokio::test]
async fn another_admin_and_wrong_request_cannot_select() {
    let (mut h, payload) = begin().await;
    h.api.statuses.lock().unwrap().insert(VETERAN, "administrator");
    start(&mut h, VETERAN, &payload).await;
    assert!(
        h.calls("sendMessage")
            .iter()
            .all(|m| m["reply_markup"]["keyboard"].is_null())
    );
    let request = open(&mut h, &payload).await;
    share(&mut h, VETERAN, request).await;
    share(&mut h, ADMIN, request.wrapping_add(1)).await;
    assert!(confirmations(&h).is_empty());
    assert!(h.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn moderator_losing_restriction_rights_before_start_gets_no_picker() {
    let (mut h, payload) = begin().await;
    h.api
        .members
        .lock()
        .unwrap()
        .insert((CHAT, ADMIN), admin(ADMIN, false, false));
    start(&mut h, ADMIN, &payload).await;
    assert!(
        h.calls("sendMessage")
            .iter()
            .all(|m| m["reply_markup"]["keyboard"].is_null())
    );
    assert!(h.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn shared_username_cannot_override_the_current_member_record() {
    let (mut h, payload) = begin().await;
    let request = open(&mut h, &payload).await;
    set_target(&h, "different_user", "member");
    h.update(
        "message",
        json!({
            "message_id":h.id+1, "date":NOW, "from":user(ADMIN), "chat":private(ADMIN),
            "users_shared":{"request_id":request,"users":[{"user_id":TARGET,"username":"example_seller"}]}
        }),
    )
    .await;
    assert!(confirmations(&h).is_empty());
    assert!(h.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn cancellation_consumes_confirmation() {
    let (mut h, card, yes, no) = select().await;
    h.callback(ADMIN, &no, card.clone()).await;
    h.callback(ADMIN, &yes, card).await;
    assert!(h.calls("banChatMember").is_empty());
}

#[tokio::test(start_paused = true)]
async fn confirmation_expires() {
    let (mut h, card, yes, _) = select().await;
    let elapsed = Duration::from_secs(3600);
    h.clock.advance(elapsed);
    tokio::time::advance(elapsed).await;
    h.callback(ADMIN, &yes, card).await;
    assert!(h.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn callback_rechecks_both_restriction_rights_and_target_membership_and_identity() {
    for change in ["admin", "bot", "promotion", "rename", "left", "robot"] {
        let (mut h, card, yes, _) = select().await;
        match change {
            "admin" | "bot" => {
                let id = if change == "bot" { BOT } else { ADMIN };
                h.api
                    .members
                    .lock()
                    .unwrap()
                    .insert((CHAT, id), admin(id, false, false));
            }
            "promotion" => set_target(&h, "example_seller", "administrator"),
            "rename" => set_target(&h, "renamed_seller", "member"),
            "left" => set_target(&h, "example_seller", "left"),
            "robot" => h.api.members.lock().unwrap().get_mut(&(CHAT, TARGET)).unwrap()["user"]["is_bot"] = json!(true),
            _ => unreachable!(),
        }
        h.callback(ADMIN, &yes, card).await;
        assert!(h.calls("banChatMember").is_empty(), "{change}");
        assert!(
            h.calls("sendMessage").iter().all(|m| {
                m["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
                    .as_str()
                    .is_none_or(|d| !d.starts_with("k:"))
            }),
            "{change}"
        );
    }
}

#[tokio::test]
async fn reply_to_an_unrecorded_old_post_can_still_kick_its_author() {
    let mut h = Harness::new().await;
    let mut post = h.message(TARGET, "old post");
    post["date"] = json!(NOW - 90 * DAY);
    h.reply(ADMIN, "/kick", post).await;
    assert_eq!(h.ids("banChatMember", "user_id"), [TARGET]);
    assert_eq!(h.ids("banChatMember", "chat_id"), [CHAT]);
}

#[tokio::test]
async fn text_mention_cannot_disguise_a_different_target_as_a_handle_url_or_id() {
    for label in ["@example_seller", "t.me/example_seller", "42"] {
        let mut h = Harness::new().await;
        let mut command = h.message(ADMIN, &format!("/kick {label}"));
        command["entities"] = json!([
            {"type":"bot_command","offset":0,"length":5},
            {"type":"text_mention","offset":6,"length":label.encode_utf16().count(),"user":user(NEWBIE)}
        ]);
        h.update("message", command).await;
        assert!(h.calls("banChatMember").is_empty(), "{label}");
    }
}

#[tokio::test]
async fn plain_handle_and_url_require_fresh_command_and_present_human_target() {
    for label in ["@adguy", "t.me/adguy"] {
        for scenario in ["valid", "stale", "left", "bot"] {
            let mut h = Harness::new().await;
            h.api.statuses.lock().unwrap().insert(BOT, "administrator");
            let mut command = h.message(ADMIN, &format!("/kick {label}"));
            command.as_object_mut().unwrap().remove("entities");
            let mut target = member(NEWBIE, "member");
            match scenario {
                "stale" => command["date"] = json!(NOW - 61),
                "left" => {
                    target["status"] = json!("left");
                    target["is_member"] = json!(false);
                }
                "bot" => target["user"]["is_bot"] = json!(true),
                "valid" => {}
                _ => unreachable!(),
            }
            h.api.members.lock().unwrap().insert((CHAT, NEWBIE), target);
            h.update("message", command).await;
            if scenario == "valid" {
                assert_eq!(h.ids("banChatMember", "user_id"), [NEWBIE], "{label}");
            } else {
                assert!(h.calls("banChatMember").is_empty(), "{label} {scenario}");
            }
        }
    }
}

#[tokio::test]
async fn member_or_forwarded_unknown_handle_cannot_offer_private_selection() {
    for actor in [VETERAN, ADMIN] {
        let mut h = Harness::new().await;
        h.api.statuses.lock().unwrap().insert(BOT, "administrator");
        let mut command = h.message(actor, "/kick @example_seller");
        if actor == ADMIN {
            command["forward_origin"] = json!({"type":"user","date":NOW-1,"sender_user":user(VETERAN)});
        }
        h.update("message", command).await;
        assert!(h.calls("banChatMember").is_empty());
        assert!(
            h.calls("sendMessage")
                .iter()
                .all(|m| !m.to_string().contains("?start=pick_"))
        );
    }
}
