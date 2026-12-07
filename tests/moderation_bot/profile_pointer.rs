use super::*;
use zeta_gate::db::moderation::Revision;

const INVITATION: &str = "⬅️⬅️看這";
const OBSERVED_HANDLE: &str = "profile_shop_bot";
const CHANGED_HANDLE: &str = "new_profile_shop_bot";
const PRIVATE_BIO_NOTE: &str = "private fixture text from the profile";
const MESSAGE_ID: i64 = 101;

fn queue_profile(fixture: &Fixture, handle: &str) {
    fixture.api.wire.push_result(
        "getChat",
        Ok(json!({
            "id": SENDER,
            "type": "private",
            "first_name": "Test",
            "username": "fixture_profile_owner",
            "bio": format!("{PRIVATE_BIO_NOTE} https://t.me/{handle}")
        })),
    );
}

fn queue_admin_chat(fixture: &Fixture, public: bool) {
    let mut chat = group(CARD_CHAT);
    if public {
        chat["username"] = json!("public_fixture_admins");
    }
    fixture.api.wire.push_result("getChat", Ok(chat));
}

fn assert_chat_lookups(fixture: &Fixture, chat_ids: &[i64]) {
    assert_eq!(
        fixture.calls("getChat"),
        chat_ids.iter().map(|id| json!({"chat_id": id})).collect::<Vec<_>>()
    );
}

async fn post_profile_pointer(fixture: &Fixture, public_admin_chat: bool) -> Value {
    queue_profile(fixture, OBSERVED_HANDLE);
    queue_admin_chat(fixture, public_admin_chat);
    let mut post = message(MESSAGE_ID, SENDER, INVITATION);
    post["from"]["is_premium"] = json!(true);
    fixture.dispatch("message", post).await;
    assert_chat_lookups(fixture, &[SENDER, CARD_CHAT]);
    fixture.card()
}

fn assert_private_evidence(revision: &Revision) {
    let snapshot: Value = serde_json::from_str(&revision.snapshot).unwrap();
    let profile = &snapshot["profile_pointer"];
    assert_eq!(profile["is_premium"], true);
    assert_eq!(profile["bio_has_destination"], true);
    assert!(
        profile["handle_digest"]
            .as_str()
            .is_some_and(|digest| !digest.is_empty())
    );
    for private in [PRIVATE_BIO_NOTE, OBSERVED_HANDLE] {
        assert!(!revision.snapshot.contains(private));
        assert!(!revision.excerpt.as_deref().unwrap_or_default().contains(private));
        assert!(!revision.reasons.iter().any(|reason| reason.evidence.contains(private)));
    }
    assert!(revision.destinations.is_empty());
}

#[tokio::test]
async fn profile_pointer_review_retains_only_minimal_profile_evidence() {
    let fixture = Fixture::open("enforce", true).await;
    let card = post_profile_pointer(&fixture, false).await;
    let confirm = Fixture::callback_data(&card, ":confirm");
    let case = fixture.case_for(&confirm).await;
    assert_eq!(card["chat_id"], CARD_CHAT);
    assert_eq!((case.action.as_str(), case.state.as_str()), ("review", "open"));
    assert!(case.score < 4.0);
    assert!(
        case.reasons
            .iter()
            .any(|reason| reason.code == "profile_pointer_review_only")
    );
    assert!(!card.to_string().contains(PRIVATE_BIO_NOTE));
    for method in ["banChatMember", "deleteMessage", "deleteMessages", "restrictChatMember"] {
        assert!(fixture.calls(method).is_empty(), "{method}");
    }
    assert_private_evidence(&fixture.db.latest_revision(CHAT, MESSAGE_ID).await.unwrap().unwrap());

    fixture.clock.advance(Duration::from_secs(49 * 3_600));
    fixture.db.prune(NOW + 49 * 3_600).await.unwrap();
    assert!(fixture.db.latest_revision(CHAT, MESSAGE_ID).await.unwrap().is_none());
    assert_private_evidence(&fixture.db.case_revision(&case).await.unwrap().unwrap());

    fixture
        .dispatch(
            "callback_query",
            callback(&confirm, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(fixture.case_for(&confirm).await.state, "confirmed");
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert!(!fixture.db.confirmed_destination(CHAT, OBSERVED_HANDLE).await);
}

#[tokio::test]
async fn profile_pointer_callback_learns_only_the_bound_message_time_handle() {
    let fixture = Fixture::open("enforce", true).await;
    let card = post_profile_pointer(&fixture, false).await;
    let data = Fixture::callback_data(&card, &format!(":profile:{OBSERVED_HANDLE}"));
    let case = fixture.case_for(&data).await;
    let card_id = case.card_message_id.unwrap();
    assert_eq!(data, format!("mc:{}:profile:{OBSERVED_HANDLE}", case.id));

    let forged = format!("mc:{}:profile:{CHANGED_HANDLE}", case.id);
    for (candidate, actor) in [(data.as_str(), CENTER_ADMIN), (forged.as_str(), ADMIN)] {
        fixture
            .dispatch("callback_query", callback(candidate, actor, CARD_CHAT, card_id))
            .await;
        assert_eq!(fixture.case_for(&data).await.state, "open");
        assert!(fixture.calls("banChatMember").is_empty());
        assert!(!fixture.db.confirmed_destination(CHAT, OBSERVED_HANDLE).await);
        assert!(!fixture.db.confirmed_destination(CHAT, CHANGED_HANDLE).await);
    }

    queue_admin_chat(&fixture, false);
    queue_profile(&fixture, CHANGED_HANDLE);
    let authorized = callback(&data, ADMIN, CARD_CHAT, card_id);
    fixture.dispatch("callback_query", authorized.clone()).await;
    fixture.dispatch("callback_query", authorized).await;
    assert_eq!(fixture.case_for(&data).await.state, "confirmed");
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert_chat_lookups(&fixture, &[SENDER, CARD_CHAT, CARD_CHAT]);
    assert!(fixture.db.confirmed_destination(CHAT, OBSERVED_HANDLE).await);
    assert!(!fixture.db.confirmed_destination(CHAT, CHANGED_HANDLE).await);
}

#[tokio::test]
async fn profile_pointer_callback_rejects_a_superseded_revision() {
    let fixture = Fixture::open("enforce", true).await;
    let card = post_profile_pointer(&fixture, false).await;
    let data = Fixture::callback_data(&card, &format!(":profile:{OBSERVED_HANDLE}"));
    let case = fixture.case_for(&data).await;
    let mut edit = message(MESSAGE_ID, SENDER, INVITATION);
    edit["edit_date"] = json!(NOW + 1);
    edit["entities"] = json!([{"type":"blockquote","offset":0,"length":INVITATION.encode_utf16().count()}]);
    fixture.dispatch("edited_message", edit).await;
    assert!(fixture.db.case_is_superseded(&case).await.unwrap());
    assert_chat_lookups(&fixture, &[SENDER, CARD_CHAT]);

    fixture
        .dispatch(
            "callback_query",
            callback(&data, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(fixture.case_for(&data).await.state, "open");
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(!fixture.db.confirmed_destination(CHAT, OBSERVED_HANDLE).await);
}

#[tokio::test]
async fn profile_pointer_hides_attribution_in_a_public_admin_chat() {
    let fixture = Fixture::open("enforce", true).await;
    let card = post_profile_pointer(&fixture, true).await;
    let confirm = Fixture::callback_data(&card, ":confirm");
    let case = fixture.case_for(&confirm).await;

    assert_eq!(card["chat_id"], CARD_CHAT);
    assert!(!card.to_string().contains(OBSERVED_HANDLE));
    assert!(!card["reply_markup"].to_string().contains(":profile:"));
    assert_eq!((case.action.as_str(), case.state.as_str()), ("review", "open"));
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn profile_pointer_attribution_requires_the_admin_chat_to_remain_private() {
    let fixture = Fixture::open("enforce", true).await;
    let card = post_profile_pointer(&fixture, false).await;
    let attribution = Fixture::callback_data(&card, &format!(":profile:{OBSERVED_HANDLE}"));
    let case = fixture.case_for(&attribution).await;
    let card_id = case.card_message_id.unwrap();
    queue_admin_chat(&fixture, true);
    fixture
        .dispatch("callback_query", callback(&attribution, ADMIN, CARD_CHAT, card_id))
        .await;

    assert_eq!(fixture.case_for(&attribution).await.state, "open");
    assert!(fixture.calls("banChatMember").is_empty());
    assert!(!fixture.db.confirmed_destination(CHAT, OBSERVED_HANDLE).await);

    let confirm = Fixture::callback_data(&card, ":confirm");
    fixture
        .dispatch("callback_query", callback(&confirm, ADMIN, CARD_CHAT, card_id))
        .await;
    assert_eq!(fixture.case_for(&confirm).await.state, "confirmed");
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert!(!fixture.db.confirmed_destination(CHAT, OBSERVED_HANDLE).await);
    assert_chat_lookups(&fixture, &[SENDER, CARD_CHAT, CARD_CHAT]);
}
