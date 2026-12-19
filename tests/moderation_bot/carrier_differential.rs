use std::time::{Duration, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use zeta_gate::db::ConfirmedDestinations;
use zeta_gate::db::moderation::{Case, Revision};
use zeta_gate::db::registry::RegistrySignal;
use zeta_gate::gate::verifier::digest;
use zeta_gate::moderation::Action;
use zeta_gate::spam;
use zeta_gate::tg::{extract::authored, types::Message};

use super::{
    ADMIN, CARD_CHAT, CHAT, FIXTURE_SENT_ID_BASE, Fixture, NOW, SENDER, callback, contact_message, group, message,
    reply_to, user,
};

const DAY: i64 = 86_400;
const CARRIER: i64 = 101;
const OTHER: i64 = 61;
const VOTER: i64 = 62;
const SHOP_PITCH: &str = "出售官key @shophandle";
const CONFIRMED_PITCH: &str = "出售官key @fixture_deals_bot";
const CARRIERS: [&str; 3] = ["contact", "poll", "venue"];

fn carrier_message(kind: &str, text: &str, date: i64) -> Value {
    let mut raw = message(CARRIER, SENDER, " ");
    raw["date"] = json!(date);
    raw[kind] = match kind {
        "contact" => json!({"first_name":text,"user_id":OTHER,"phone_number":"+12025550100"}),
        "poll" => json!({"question":text,"options":[{"text":"Yes"},{"text":"No"}]}),
        "venue" => json!({"title":text,"address":"Central station","location":{"latitude":25,"longitude":121}}),
        _ => unreachable!(),
    };
    raw
}

fn without_carrier(mut raw: Value, kind: &str) -> Value {
    raw.as_object_mut().unwrap().remove(kind);
    raw
}

fn set_time(fixture: &Fixture, timestamp: i64) {
    fixture
        .clock
        .set(UNIX_EPOCH + Duration::from_secs(u64::try_from(timestamp).unwrap()));
}

fn dated_message(mid: i64, sender: i64, text: &str, date: i64) -> Value {
    let mut raw = message(mid, sender, text);
    raw["date"] = json!(date);
    raw
}

async fn carrier_revision(fixture: &Fixture) -> Revision {
    fixture.db.latest_revision(CHAT, CARRIER).await.unwrap().unwrap()
}

async fn current_card(fixture: &Fixture, action: &str) -> Case {
    fixture.case_for(&Fixture::callback_data(&fixture.card(), action)).await
}

async fn member_kick(fixture: &Fixture, target: Value) {
    fixture
        .db
        .record_join(CHAT, VOTER, NOW - 100 * DAY, "join", None, "Voter")
        .await
        .unwrap();
    fixture
        .db
        .record_join(CHAT, SENDER, NOW - 3_600, "join", None, "Sender")
        .await
        .unwrap();
    fixture
        .dispatch("message", reply_to(message(102, VOTER, "/kick"), target))
        .await;
    let prompt = fixture.card();
    let data = prompt["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap();
    assert!(data.starts_with("k:c:"));
    fixture
        .dispatch("callback_query", callback(data, VOTER, CHAT, fixture.last_sent_id()))
        .await;
    assert_eq!(fixture.calls("banChatMember")[0]["user_id"], SENDER);
}

async fn native_ban(fixture: &Fixture) {
    fixture
        .dispatch(
            "chat_member",
            json!({
                "chat":group(CHAT),"from":user(ADMIN),"date":NOW,
                "old_chat_member":{"status":"member","user":user(SENDER)},
                "new_chat_member":{"status":"kicked","user":user(SENDER)}
            }),
        )
        .await;
}

#[derive(Debug, PartialEq)]
struct HeadRevision {
    destinations: Vec<spam::Destination>,
    lexicon: f32,
    campaign_eligible: bool,
    digest: String,
    dense_len: usize,
}

fn head_revision(revision: Revision, with_carrier: bool) -> HeadRevision {
    // HEAD marks young authors non-tenured even when their empty message cannot count as a campaign.
    assert_eq!(revision.non_tenured, !with_carrier);
    HeadRevision {
        destinations: revision.destinations,
        lexicon: revision.lexicon,
        campaign_eligible: revision.non_tenured && revision.lexicon >= 4.0,
        digest: revision.digest,
        dense_len: revision.dense_len,
    }
}

#[derive(Debug, Clone, Copy)]
enum Sequence {
    Reply,
    MemberKick,
    UnanchoredBan,
    Expiry,
    Edit,
    OutOfOrderInlineButton,
    OutOfOrderOwnText,
    EditWithoutDate,
    Repeat,
}

#[derive(Debug, PartialEq)]
struct Outcome {
    calls: Vec<(String, Value)>,
    destinations: Vec<Value>,
    fingerprints: Vec<Value>,
    labels: Vec<Value>,
    members: Vec<Value>,
    cases: Vec<Value>,
    revisions: Vec<HeadRevision>,
    revision_count: i64,
}

fn rows(db: &Connection, sql: &str) -> Vec<Value> {
    let mut statement = db.prepare(sql).unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
        .collect()
}

fn canonical_call(db: &Connection, (method, mut body): (String, Value)) -> (String, Value) {
    if body["message_id"].as_i64().is_some_and(|id| id > FIXTURE_SENT_ID_BASE) {
        body["message_id"] = json!("<bot message>");
    }
    let mut moderation_card = None;
    let destination = body["chat_id"].as_i64();
    if let Some(keyboard) = body
        .get_mut("reply_markup")
        .and_then(|markup| markup.get_mut("inline_keyboard"))
        .and_then(Value::as_array_mut)
    {
        for button in keyboard.iter_mut().flat_map(|row| row.as_array_mut().unwrap()) {
            let Some(data) = button["callback_data"].as_str() else {
                continue;
            };
            if let Some((id, action)) = data.strip_prefix("mc:").and_then(|rest| rest.split_once(':')) {
                let case = id.parse::<i64>().unwrap();
                assert_eq!(*moderation_card.get_or_insert(case), case);
                button["callback_data"] = if action == "undo" || action.ends_with(":undo") {
                    // These sequences undo only automatic member bans. Verify the exact
                    // case, destination and current ban before replacing the random stamp.
                    let (chat, user, stamp): (i64, i64, i64) = db
                        .query_row(
                            "SELECT c.chat_id,c.user_id,b.unban_stamp FROM cases c JOIN bans b USING(chat_id,user_id)
                             WHERE c.id=? AND c.state='banned' AND c.card_chat_id=? AND b.by_id=? AND b.join_rule_id IS NULL",
                            rusqlite::params![case, destination, super::BOT],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        )
                        .unwrap();
                    assert_eq!(data, format!("mc:{case}:v2:{stamp}:undo"));
                    let symbol = super::learner::ban_stamp_symbol(chat, user);
                    json!(format!("mc:<case>:v2:{symbol}:undo"))
                } else {
                    json!(format!("mc:<case>:{action}"))
                };
            } else if let Some((action, _)) = data.strip_prefix("k:").and_then(|rest| rest.split_once(':')) {
                button["callback_data"] = json!(format!("k:{action}:<prompt>"));
            }
        }
    }
    if let Some(case) = moderation_card {
        assert_eq!(method, "sendRichMessage");
        let (heading, contents) = super::rich_markdown(&body).split_once("</p>").unwrap();
        let (heading, id) = heading.rsplit_once(" #").unwrap();
        assert_eq!(id.parse::<i64>().unwrap(), case);
        body["rich_message"]["markdown"] = json!(format!("{heading} #<case></p>{contents}"));
    }
    (method, body)
}

async fn run_sequence(kind: &str, mode: &str, sequence: Sequence, with_carrier: bool) -> Outcome {
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let path = directory.path().join("moderation.sqlite");
    let fixture = Fixture::open_at(mode, true, &[], &path).await;
    let reference = message(
        99,
        80,
        "出售官key @fixture_deals_bot\nDistinct sample fingerprint for the remote catalogue",
    );
    fixture
        .moderation
        .observe(&Message::from_raw(reference), "fixture_gate_bot", NOW)
        .await
        .unwrap();
    fixture
        .moderation
        .learn_kick(CHAT, 80, Some(99), ADMIN, RegistrySignal::AdminConfirmation, NOW)
        .await
        .unwrap();
    assert!(fixture.db.confirmed_destination(CHAT, "fixture_deals_bot").await);
    if matches!(
        sequence,
        Sequence::Reply | Sequence::OutOfOrderInlineButton | Sequence::OutOfOrderOwnText
    ) {
        let first_seen = NOW - 7200;
        fixture.db.observe_member(CHAT, OTHER, first_seen).await.unwrap();
        assert!(fixture.db.credit_clean_message(CHAT, OTHER, first_seen).await.unwrap());
    }
    let date = if matches!(sequence, Sequence::Expiry) {
        NOW + 29 * DAY
    } else {
        NOW
    };
    set_time(&fixture, date);
    let initial = carrier_message(kind, "私聊 @shophandle @fixture_deals_bot", date);
    let raw = |post: Value| {
        if with_carrier {
            post
        } else {
            let mut head = without_carrier(post, kind);
            // HEAD sees the original attachment as media, without extracting its fields.
            head["dice"] = json!({"emoji":"🎲","value":1});
            head
        }
    };
    let initial = raw(initial);
    let mut cursor = fixture.api.wire.calls().len();
    fixture.dispatch("message", initial.clone()).await;
    let own_calls = &fixture.api.wire.calls()[cursor..];
    assert!(
        own_calls
            .iter()
            .all(|(method, _)| matches!(method.as_str(), "getChatMember" | "sendRichMessage"))
    );
    if with_carrier {
        let case = current_card(&fixture, ":confirm").await;
        assert_eq!(case.action, "review");
        assert!(case.reasons.iter().any(|reason| reason.code == "carrier_only"));
    }
    cursor += own_calls.len();
    let initial_revision = carrier_revision(&fixture).await;
    assert_eq!(initial_revision.revision, 1);
    let mut latest = initial_revision.clone();
    let mut revisions = vec![head_revision(initial_revision, with_carrier)];

    match sequence {
        Sequence::Reply => {
            fixture
                .dispatch("message", reply_to(message(102, OTHER, CONFIRMED_PITCH), initial))
                .await;
            assert_eq!(current_card(&fixture, ":undo").await.state, "banned");
        }
        Sequence::MemberKick | Sequence::UnanchoredBan => {
            if matches!(sequence, Sequence::MemberKick) {
                member_kick(&fixture, initial).await;
            } else {
                native_ban(&fixture).await;
            }
            fixture.dispatch("message", message(103, OTHER, SHOP_PITCH)).await;
            let later = current_card(&fixture, ":confirm").await;
            assert_eq!((later.message_id, later.action.as_str()), (103, "review"));
        }
        Sequence::Expiry => {
            fixture
                .dispatch("message", dated_message(102, OTHER, SHOP_PITCH, date))
                .await;
            let cutoff = NOW + 31 * DAY;
            set_time(&fixture, cutoff);
            fixture.db.prune(cutoff).await.unwrap();
            assert!(!fixture.db.confirmed_destination(CHAT, "fixture_deals_bot").await);
            fixture
                .dispatch("message", dated_message(103, OTHER + 1, CONFIRMED_PITCH, cutoff))
                .await;
            let later = current_card(&fixture, ":confirm").await;
            assert_eq!((later.message_id, later.action.as_str()), (103, "review"));
        }
        Sequence::Edit => {
            let mut edit = raw(carrier_message(kind, "請私聊 @shophandle @fixture_deals_bot", date));
            edit["edit_date"] = json!(date + 1);
            set_time(&fixture, date + 1);
            fixture.dispatch("edited_message", edit.clone()).await;
            assert_eq!(carrier_revision(&fixture).await, latest);
            fixture.dispatch("edited_message", edit.clone()).await;
            assert_eq!(fixture.api.wire.calls().len(), cursor);
            edit["text"] = json!("\t");
            edit["edit_date"] = json!(date + 2);
            set_time(&fixture, date + 2);
            fixture.dispatch("edited_message", edit.clone()).await;
            let changed = carrier_revision(&fixture).await;
            assert_eq!(changed.revision, 2);
            assert_ne!(changed.digest, latest.digest);
            latest = changed;
            revisions.push(head_revision(latest.clone(), with_carrier));
            fixture.dispatch("edited_message", edit).await;
            assert_eq!(carrier_revision(&fixture).await, latest);
            cursor = fixture.api.wire.calls().len();
        }
        Sequence::OutOfOrderInlineButton | Sequence::OutOfOrderOwnText => {
            let mut carrier_edit = raw(carrier_message(kind, "New carrier text @updated_handle", date));
            carrier_edit["edit_date"] = json!(date + 20);
            set_time(&fixture, date + 20);
            fixture.dispatch("edited_message", carrier_edit).await;
            assert_eq!(
                carrier_revision(&fixture).await,
                latest,
                "{kind} in {mode}, {sequence:?}"
            );
            assert_eq!(fixture.api.wire.calls().len(), cursor);

            let mut delayed = initial;
            delayed["edit_date"] = json!(date + 10);
            let inline = matches!(sequence, Sequence::OutOfOrderInlineButton);
            if inline {
                delayed["via_bot"] = json!({"username":"inline_bot"});
                delayed["reply_markup"] =
                    json!({"inline_keyboard":[[{"text":"Open","url":"https://t.me/unlisted_deals_bot"}]]});
            } else {
                delayed["text"] = json!("@unlisted_deals_bot");
            }
            set_time(&fixture, date + 21);
            fixture.dispatch("edited_message", delayed.clone()).await;
            latest = carrier_revision(&fixture).await;
            assert_eq!((latest.revision, latest.edit_date), (2, Some(date + 10)));
            assert_ne!(latest.digest, revisions[0].digest);
            revisions.push(head_revision(latest.clone(), with_carrier && inline));
            let case = current_card(&fixture, ":confirm").await;
            assert_eq!(
                (case.message_id, case.revision, case.action.as_str()),
                (CARRIER, 2, "review")
            );
            assert!(!case.reasons.iter().any(|reason| reason.code == "carrier_only"));
            assert_eq!(fixture.api.wire.calls().len(), cursor + 1);
            // The inline edit's card can display the carrier text and score. Compare its HEAD
            // score and reasons in the case rows, and compare the later calls in full.
            if inline {
                cursor += 1;
            }

            set_time(&fixture, date + 22);
            let reply = dated_message(102, OTHER, CONFIRMED_PITCH, date + 22);
            fixture.dispatch("message", reply_to(reply, delayed)).await;
            let case = current_card(&fixture, ":confirm").await;
            assert_eq!(
                (case.message_id, case.action.as_str(), case.state.as_str()),
                (102, "review", "open")
            );
            assert!(case.reasons.iter().any(|reason| reason.code == "reply_discussion"));
        }
        Sequence::EditWithoutDate => {
            let edit = raw(carrier_message(kind, "New carrier text @updated_handle", date));
            set_time(&fixture, date + 20);
            fixture.dispatch("edited_message", edit).await;
            assert_eq!(
                carrier_revision(&fixture).await,
                latest,
                "{kind} in {mode}, {sequence:?}"
            );
            assert_eq!(fixture.api.wire.calls().len(), cursor);
        }
        Sequence::Repeat => {
            set_time(&fixture, NOW + 60);
            fixture
                .dispatch("message", dated_message(102, SENDER, SHOP_PITCH, NOW + 60))
                .await;
            let later = current_card(&fixture, ":confirm").await;
            assert_eq!((later.message_id, later.action.as_str()), (102, "review"));
            assert!((4.0..=6.9).contains(&later.score));
        }
    }

    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let outcome = Outcome {
        calls: fixture
            .api
            .wire
            .calls()
            .into_iter()
            .skip(cursor)
            .map(|call| canonical_call(&db, call))
            .collect(),
        destinations: rows(
            &db,
            "SELECT json_array(chat_id,kind,value,state,source,hits,created_at,last_hit_at,retained_confirmation)
            FROM destinations ORDER BY chat_id,kind,value",
        ),
        fingerprints: rows(
            &db,
            "SELECT json_array(chat_id,hex(grams),dense_len,state,source,created_at,last_hit_at,retained_confirmation)
            FROM fingerprints ORDER BY chat_id,grams",
        ),
        labels: rows(
            &db,
            "SELECT json_array(l.chat_id,c.user_id,c.message_id,c.revision,l.kind,d.kind,d.value,
              hex(f.grams),l.state,l.created_at,l.retracted_at,l.actor_id,l.admin_actor)
            FROM labels l JOIN cases c ON c.id=l.case_id
            LEFT JOIN destinations d ON l.kind='destination' AND d.id=l.ref_id
            LEFT JOIN fingerprints f ON l.kind='fingerprint' AND f.id=l.ref_id ORDER BY 1",
        ),
        members: rows(
            &db,
            "SELECT json_array(chat_id,user_id,clean_msgs,last_clean_at,approved,first_seen)
            FROM member_meta ORDER BY chat_id,user_id",
        ),
        cases: rows(
            &db,
            "SELECT json_array(c.chat_id,c.user_id,c.message_id,c.revision,
              COALESCE(json_extract(r.snapshot,'$.carrier_context.score'),c.score),
              json(COALESCE(json_extract(r.snapshot,'$.carrier_context.reasons'),c.reasons)),
              c.action,c.state,c.card_chat_id,c.card_message_id IS NOT NULL,c.created_at,c.decided_by,c.decided_at)
            FROM cases c LEFT JOIN revisions r USING(chat_id,message_id,revision)
            WHERE NOT EXISTS(SELECT 1 FROM json_each(c.reasons) reason WHERE reason.value->>'code'='carrier_only')
            ORDER BY c.id",
        ),
        revisions,
        revision_count: db
            .query_row(
                "SELECT COUNT(*) FROM revisions WHERE chat_id=? AND message_id=?",
                [CHAT, CARRIER],
                |row| row.get(0),
            )
            .unwrap(),
    };
    drop(db);
    fixture.db.close().await.unwrap();
    outcome
}

#[tokio::test]
async fn carrier_sequences_match_the_head_shape() {
    for kind in CARRIERS {
        for mode in ["enforce", "confirmed"] {
            for sequence in [
                Sequence::Reply,
                Sequence::MemberKick,
                Sequence::UnanchoredBan,
                Sequence::Expiry,
                Sequence::Edit,
                Sequence::OutOfOrderInlineButton,
                Sequence::OutOfOrderOwnText,
                Sequence::EditWithoutDate,
                Sequence::Repeat,
            ] {
                let actual = run_sequence(kind, mode, sequence, true).await;
                let head = run_sequence(kind, mode, sequence, false).await;
                assert_eq!(actual, head, "{kind} in {mode}, {sequence:?}");
            }
        }
    }
}

#[tokio::test]
async fn member_kick_on_a_poll_does_not_teach_its_handle() {
    let fixture = Fixture::open("enforce", true).await;
    let poll = carrier_message("poll", "私聊 @shophandle", NOW);
    fixture.dispatch("message", poll.clone()).await;
    member_kick(&fixture, poll).await;
    fixture.dispatch("message", message(103, OTHER, SHOP_PITCH)).await;
    let later = current_card(&fixture, ":confirm").await;
    assert_eq!((later.message_id, later.action.as_str()), (103, "review"));
    assert_eq!(fixture.calls("banChatMember").len(), 1);
    assert!(fixture.calls("restrictChatMember").is_empty());
}

#[tokio::test]
async fn replying_to_a_contact_only_review_does_not_cap_a_ban() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.seed_confirmed().await;
    fixture.seed_clean_credits(OTHER, 90, 2, 1).await;
    let contact = contact_message(CARRIER, SENDER, 71, "Ada");
    fixture.dispatch("message", contact.clone()).await;
    assert_eq!(current_card(&fixture, ":confirm").await.score, 4.0);
    fixture
        .dispatch("message", reply_to(message(102, OTHER, CONFIRMED_PITCH), contact))
        .await;
    let reply = current_card(&fixture, ":undo").await;
    assert_eq!((reply.message_id, reply.state.as_str()), (102, "banned"));
    assert!(!reply.reasons.iter().any(|reason| reason.code == "reply_discussion"));
}

#[tokio::test]
async fn poll_does_not_refresh_a_confirmed_handle_near_expiry() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.seed_confirmed().await;
    let date = NOW + 29 * DAY;
    set_time(&fixture, date);
    fixture
        .dispatch("message", carrier_message("poll", CONFIRMED_PITCH, date))
        .await;
    assert_eq!(current_card(&fixture, ":confirm").await.action, "review");
    let cutoff = NOW + 31 * DAY;
    set_time(&fixture, cutoff);
    fixture.db.prune(cutoff).await.unwrap();
    assert!(!fixture.db.confirmed_destination(CHAT, "fixture_deals_bot").await);
    fixture
        .dispatch("message", dated_message(103, OTHER, CONFIRMED_PITCH, cutoff))
        .await;
    assert_eq!(current_card(&fixture, ":confirm").await.message_id, 103);
    assert!(fixture.calls("banChatMember").is_empty());
}

#[tokio::test]
async fn an_edit_to_blank_top_level_text_changes_a_poll_digest() {
    let fixture = Fixture::open("enforce", true).await;
    let mut poll = carrier_message("poll", "私聊 @shophandle", NOW);
    fixture.dispatch("message", poll.clone()).await;
    let before = carrier_revision(&fixture).await;
    poll["text"] = json!("\t");
    poll["edit_date"] = json!(NOW + 1);
    fixture.dispatch("edited_message", poll).await;
    let after = carrier_revision(&fixture).await;
    assert_eq!(after.revision, before.revision + 1);
    assert_ne!(after.digest, before.digest);
}

#[tokio::test]
async fn numeric_contact_tokens_are_dropped_before_idna_in_names_notes_and_urls() {
    let fixture = Fixture::open("enforce", true).await;
    for (id, field) in ["first_name", "NOTE", "URL"].into_iter().enumerate() {
        let mut contact = contact_message(CARRIER + i64::try_from(id).unwrap(), SENDER, 71, "Ada");
        const PERSIAN: &str = "۰۹۱۲۳۴۵۶۷۸۹.com";
        match field {
            "first_name" => contact["contact"][field] = json!(format!("Ada {PERSIAN}")),
            "NOTE" => contact["contact"]["vcard"] = json!(format!("NOTE:Safe {PERSIAN} Ⅳ.com @Ⅳfixture")),
            "URL" => contact["contact"]["vcard"] = json!(format!("URL:https://{PERSIAN}\nURL:https://Ⅳ.com")),
            _ => unreachable!(),
        }
        let view = authored(&contact);
        assert!(view.text.starts_with("ada"));
        assert!(
            spam::prepare(&view)
                .destinations
                .iter()
                .all(|dest| dest.kind == spam::DestKind::Contact)
        );
        fixture.dispatch("message", contact).await;
        let case = current_card(&fixture, ":confirm").await;
        let revision = fixture.db.case_revision(&case).await.unwrap().unwrap();
        let snapshot: Value = serde_json::from_str(&revision.snapshot).unwrap();
        assert!(snapshot["carrier_context"]["carrier_destinations"].is_null());
        assert!(!revision.snapshot.contains("xn--"));
        assert!(!super::rich_markdown(&fixture.card()).contains("xn--"));
    }
}

#[tokio::test]
async fn a_carrier_edit_cannot_reapply_an_unchanged_head_action() {
    let fixture = Fixture::open("enforce", true).await;
    fixture.seed_confirmed().await;
    let mut raw = without_carrier(carrier_message("poll", "", NOW), "poll");
    fixture.dispatch("message", raw.clone()).await;
    raw["edit_date"] = json!(NOW + 1);
    raw["via_bot"] = json!({"username":"inline_bot"});
    raw["reply_markup"] = json!({"inline_keyboard":[[{"text":"Open","url":"https://t.me/fixture_deals_bot"}]]});
    let prior = fixture
        .moderation
        .observe(&Message::from_raw(raw.clone()), "fixture_gate_bot", NOW + 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prior.action, Action::Ban);
    let before = carrier_revision(&fixture).await;
    let calls = fixture.api.wire.calls();
    for kind in ["poll", "contact"] {
        let mut edit = raw.clone();
        edit["edit_date"] = json!(NOW + 2);
        edit[kind] = carrier_message(kind, SHOP_PITCH, NOW)[kind].clone();
        set_time(&fixture, NOW + 2);
        fixture.dispatch("edited_message", edit).await;
        assert_eq!(carrier_revision(&fixture).await, before);
        assert!(fixture.db.get_case(prior.case.id + 1).await.unwrap().is_none());
        assert_eq!(fixture.api.wire.calls(), calls);
        assert!(!fixture.db.case_is_superseded(&prior.case).await.unwrap());
    }
}

#[tokio::test]
async fn carrier_bookkeeping_stores_head_values_and_an_admin_can_learn_the_handle() {
    for kind in CARRIERS {
        let fixture = Fixture::open("enforce", true).await;
        let raw = carrier_message(kind, SHOP_PITCH, NOW);
        let head = spam::prepare(&authored(&without_carrier(raw.clone(), kind)));
        fixture.dispatch("message", raw).await;
        let revision = carrier_revision(&fixture).await;
        assert_eq!(revision.destinations, head.destinations);
        assert_eq!(revision.lexicon, 0.0);
        assert!(!revision.non_tenured);
        assert_eq!(
            revision.digest,
            digest(&serde_json::to_string(&(&head.original, &head.destinations)).unwrap())
        );
        let snapshot: Value = serde_json::from_str(&revision.snapshot).unwrap();
        assert_eq!(snapshot["carrier_context"]["score"], json!(1.0));
        assert!(
            snapshot["carrier_context"]["carrier_destinations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|dest| dest["value"] == "shophandle")
        );
        assert!(!fixture.db.confirmed_destination(CHAT, "shophandle").await);
        let data = Fixture::callback_data(&fixture.card(), ":confirm");
        let case = fixture.case_for(&data).await;
        fixture
            .dispatch(
                "callback_query",
                callback(&data, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
            )
            .await;
        assert!(fixture.db.confirmed_destination(CHAT, "shophandle").await);
    }
}

#[tokio::test]
async fn marking_a_carrier_only_card_legit_does_not_approve_the_sender() {
    let fixture = Fixture::open("enforce", true).await;
    fixture
        .dispatch("message", contact_message(CARRIER, SENDER, OTHER, "Ada"))
        .await;
    let data = Fixture::callback_data(&fixture.card(), ":legit");
    let case = fixture.case_for(&data).await;
    fixture
        .dispatch(
            "callback_query",
            callback(&data, ADMIN, CARD_CHAT, case.card_message_id.unwrap()),
        )
        .await;
    assert_eq!(fixture.case_for(&data).await.state, "legit");
    assert!(!fixture.db.member_meta(CHAT, SENDER).await.unwrap().approved);
}
