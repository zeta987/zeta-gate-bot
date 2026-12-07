use serde_json::json;
use zeta_gate::spam::{
    Context, DestKind, Destination, RegistrySnapshot, StoredFp, Tenure, analyze, fingerprint_variants, prepare,
};
use zeta_gate::tg::extract::{authored, utf16_slice};

const CONTEXT: Context = Context {
    tenure: Tenure::Unknown,
    edit_age_secs: None,
    account_scan_hit: false,
};

#[test]
fn chooses_the_caption_and_keeps_context_separate() {
    let message = json!({
        "text": null,
        "caption": "😀 @example",
        "entities": [{"type":"url","offset":0,"length":2}],
        "caption_entities": [
            {"type":"mention","offset":3,"length":8},
            {"type":"bad","offset":-1,"length":1}
        ],
        "rich_message":{"blocks":[{"type":"paragraph","text":"unused rich text"}]},
        "quote":{"text":"quoted"},
        "external_reply":{"link_preview_options":{"url":"https://example.com/preview"}},
        "forward_origin":{"type":"channel"},
        "via_bot":{"username":"@InlineBot"},
        "reply_markup":{"inline_keyboard":[[
            {"text":"A","url":"https://example.com/a"},
            {"text":"B","web_app":{"url":"https://example.com/b"}},
            {"text":"C","callback_data":"https://example.com/not-a-url-button"}
        ]]},
        "photo":[{"file_id":"photo"}]
    });
    let view = authored(&message);
    assert_eq!(view.text, "😀 @example");
    assert_eq!(view.entities.len(), 1);
    let mention = &view.entities[0];
    assert_eq!(mention.kind, "mention");
    assert_eq!(
        utf16_slice(&view.text, mention.offset, mention.length),
        Some("@example")
    );
    assert_eq!(utf16_slice(&view.text, 1, 1), None);
    assert_eq!(view.quote_text.as_deref(), Some("quoted"));
    assert_eq!(view.external_reply_text.as_deref(), Some("https://example.com/preview"));
    assert_eq!(view.via_bot.as_deref(), Some("inlinebot"));
    assert_eq!(view.button_urls, ["https://example.com/a", "https://example.com/b"]);
    assert!(view.forwarded && view.has_media);
}

#[test]
fn walks_unknown_rich_blocks_without_losing_nested_links() {
    let message = json!({
        "rich_message":{"blocks":[
            {"type":"paragraph","text":["😀 ",{"type":"bold","text":"start"}]},
            {"type":"future_block","items":[
                {"unfamiliar":{"text":[{"type":"url","text":"鏈結","url":"https://example.com/rich"}]}},
                {"text":"tail"}
            ]},
            {"type":"photo","photo":[{"file_id":"metadata"}],"caption":{"text":"caption"}},
            {"type":"buttons","buttons":[{"text":"Button","url":"https://example.com/button"}]}
        ]},
        "quote":{"rich_texts":[["quoted ",{"type":"bold","text":"only"}]]}
    });
    let view = authored(&message);
    assert_eq!(view.text, "😀 start\n鏈結\ntail\ncaption\nButton");
    assert_eq!(view.entities.len(), 1);
    let link = &view.entities[0];
    assert_eq!((link.kind.as_str(), link.offset, link.length), ("text_link", 9, 2));
    assert_eq!(link.url.as_deref(), Some("https://example.com/rich"));
    assert_eq!(utf16_slice(&view.text, link.offset, link.length), Some("鏈結"));
    assert_eq!(view.button_urls, ["https://example.com/button"]);
    assert_eq!(view.quote_text.as_deref(), Some("quoted only"));
    assert!(view.has_media);
}

#[test]
fn preserves_future_text_fields_and_inline_spans_without_exposing_metadata() {
    let raw = json!({"update_id":85,"message":{
        "rich_message":{"blocks":[
            {"type":"paragraph","text":[
                {"type":"future_span","text":"join","children":[]},
                "ed"
            ]},
            {"type":"future_block","contents":{"future_copy":"new body","file_id":"internal"}},
            {"type":"anchor","name":"anchor"}
        ]}
    }});
    assert_eq!(authored(&raw).text, "joined\nnew body");
}

#[test]
fn rich_link_starts_after_a_separator_emitted_inside_its_child() {
    let raw = json!({"rich_message":{"blocks":[
        {"type":"paragraph","text":["😀 ",{
            "type":"future_link","url":"https://example.com/help",
            "items":[{"type":"anchor","name":"empty"},{"text":"鏈😀"}]
        }]}
    ]}});
    let view = authored(&raw);
    assert_eq!(view.text, "😀 \n鏈😀");
    let [link] = view.entities.as_slice() else {
        panic!("expected one entity");
    };
    assert_eq!((link.offset, link.length), (4, 3));
    assert_eq!(utf16_slice(&view.text, link.offset, link.length), Some("鏈😀"));
}

#[test]
fn rich_links_skip_layout_breaks_but_keep_newlines_authored_in_labels() {
    let raw = json!({"rich_message":{"blocks":[
        {"type":"paragraph","text":"Before"},
        {"type":"paragraph","text":[
            {"type":"anchor","text":""},
            {"type":"url","url":"https://example.com/guide","text":"\nLabel"},
            {"type":"url","url":"https://example.com/help","text":"Help"}
        ]}
    ]}});
    let view = authored(&raw);
    assert_eq!(view.text, "Before\n\nLabelHelp");
    let [guide, help] = view.entities.as_slice() else {
        panic!("expected two entities");
    };
    assert_eq!(utf16_slice(&view.text, guide.offset, guide.length), Some("\nLabel"));
    assert_eq!(utf16_slice(&view.text, help.offset, help.length), Some("Help"));
}

#[test]
fn contact_keeps_names_and_only_decoded_vcard_content_values() {
    let view = authored(&json!({"message": {"contact": {
        "first_name": "Ada",
        "last_name": "Lovelace",
        "phone_number": "+12025550100",
        "vcard": concat!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nPRODID:Client\r\nN:Private\r\nFN:Private\r\n",
            "X-ABLabel:Advertising\r\nUID:Unique\r\nREV:Timestamp\r\n",
            "NOTE:Available Tues\r\n\tday\\nAfter 5\\NOffice\\, desk\\; and backslash \\\\\r\n",
            "URL:https://example.org\r\nORG:Analytical Engines\r\nTITLE:Engineer\r\nEMAIL:ada@example.org\r\n",
            "IMPP:xmpp:ada@example.org\r\nX-SOCIALPROFILE;X-LABEL=\"https://hidden.example/;meta\":https://social.example/ada\r\n",
            "NICKNAME;encoding=quoted-printable:Ada=20=\r\nLovelace\r\n",
            "ADR:;;12 Main St\\; Unit B;London;;;UK\r\nEND:VCARD\r\n"
        )
    }, "poll": {"question": "Ignored"}}}));
    assert_eq!(
        view.text,
        concat!(
            "ada lovelace\navailable tuesday\nafter \noffice, desk; and backslash \\\n",
            "https://example.org\nanalytical engines\nengineer\nada@example.org\n",
            "https://social.example\nada lovelace\nmain st; unit b london uk"
        ),
    );
    assert_eq!(view.carrier.as_deref(), Some("contact"));
}

#[test]
fn contact_links_keep_only_literal_telegram_usernames_and_registrable_hosts() {
    let view = authored(&json!({"contact": {"vcard": concat!(
        "URL:https://t.me/News_Channel/?start=abc#private\n",
        "URL:https://t.me/Dropped_Channel/987?start=abc#private\n",
        "URL:https://t.me/%4Eews_Channel\n",
        "URL:https://t.me/+AbCdEf\n",
        "URL:https://foo.example.org/private?q=abc#secret\n",
        "URL:https://exa%6Dple.net/private\n",
        "URL:https://ex4mple.net/private\n",
        "NOTE:@fixture_bot @fixture7_bot @7fixture_bot @٢fixture_bot tg://resolve?domain=another_bot\n",
        "ORG:Research + Development"
    )}}));
    assert_eq!(
        view.text.lines().collect::<Vec<_>>(),
        [
            "@news_channel",
            "https://t.me",
            "https://example.org",
            "@fixture_bot",
            "research + development"
        ]
    );
    assert_eq!(
        prepare(&view)
            .destinations
            .iter()
            .map(|d| (d.kind, d.value.as_str()))
            .collect::<Vec<_>>(),
        [
            (DestKind::Handle, "news_channel"),
            (DestKind::Host, "host:t.me"),
            (DestKind::Host, "host:example.org"),
            (DestKind::Handle, "fixture_bot")
        ]
    );
}

#[test]
fn contact_user_id_becomes_a_dedicated_destination() {
    let view = authored(&json!({"contact": {
        "first_name": "Ada", "phone_number": "+12025550100", "user_id": 1234567890123_i64
    }}));
    assert_eq!(
        prepare(&view).destinations,
        [Destination {
            kind: DestKind::Contact,
            value: "contact:1234567890123".into(),
            is_bot: false,
            framed: false,
        }]
    );
    assert_eq!(view.text, "ada");
}

#[test]
fn contact_text_neither_matches_nor_produces_fingerprints() {
    let text = "A sufficiently long catalogue entry with several independent examples";
    let ordinary = prepare(&authored(&json!({"text": text})));
    let contact = prepare(&authored(&json!({"contact": {"first_name": text}})));
    assert!(!fingerprint_variants(&ordinary).is_empty());
    assert!(fingerprint_variants(&contact).is_empty());
    let registry = RegistrySnapshot {
        fingerprints: vec![StoredFp {
            id: 1,
            grams: ordinary.grams.clone(),
            dense_len: ordinary.dense_len,
            confirmed: true,
        }],
        ..RegistrySnapshot::default()
    };
    assert_eq!(analyze(&ordinary, None, &registry, &CONTEXT).fp_hits, [1]);
    assert!(analyze(&contact, None, &registry, &CONTEXT).fp_hits.is_empty());
}

#[test]
fn poll_joins_question_and_options_with_field_local_utf16_entities() {
    let view = authored(&json!({"poll": {
        "type": "quiz",
        "question": "😀 Vote",
        "question_entities": [
            {"type": "bold", "offset": 3, "length": 4},
            {"type": "text_link", "offset": 3, "length": 10, "url": "https://example.org/out-of-field"}
        ],
        "options": [
            {"text": "Yes 😀", "text_entities": [{"type": "bold", "offset": 5, "length": 1}]},
            {"text": "😀 No", "text_entities": [
                {"type": "text_link", "offset": 3, "length": 2, "url": "https://example.org/no"}
            ]}
        ],
        "description": "More details",
        "description_entities": [{"type": "italic", "offset": 5, "length": 7}],
        "explanation": "See answer",
        "explanation_entities": [
            {"type": "bold", "offset": 4, "length": 6},
            {"type": "bold", "offset": 4, "length": 7}
        ]
    }, "venue": {"title": "Ignored", "address": "Ignored"}}));
    assert_eq!(view.text, "😀 Vote\nYes 😀\n😀 No");
    assert_eq!(view.carrier.as_deref(), Some("poll"));
    let [question, option] = view.entities.as_slice() else {
        panic!("expected two valid entities");
    };
    assert_eq!(utf16_slice(&view.text, question.offset, question.length), Some("Vote"));
    assert_eq!(utf16_slice(&view.text, option.offset, option.length), Some("No"));
    assert_eq!(option.url.as_deref(), Some("https://example.org/no"));
}

#[test]
fn poll_ignores_an_ad_found_only_in_the_description_or_quiz_explanation() {
    for (field, kind) in [("description", "regular"), ("explanation", "quiz")] {
        let view = authored(&json!({"poll": {
            "type": kind, "question": "Choose one", "options": [{"text": "Yes"}, {"text": "No"}],
            (field): "出售 AI 大額官key，可跑付，有量來談，私聊我 @example_seller_bot",
        }}));
        let score = analyze(&prepare(&view), None, &RegistrySnapshot::default(), &CONTEXT);
        assert!(score.lexicon < 4.0, "{field}: {score:?}");
        assert!(score.reasons.is_empty(), "{field}: {score:?}");
    }
}

#[test]
fn venue_joins_title_and_address() {
    let view = authored(&json!({"venue": {
        "title": "Taipei Main Station", "address": "3 Beiping West Road"
    }}));
    assert_eq!(view.text, "Taipei Main Station\n3 Beiping West Road");
    assert_eq!(view.carrier.as_deref(), Some("venue"));
}

#[test]
fn caption_wins_over_contact_text() {
    let view = authored(&json!({
        "caption": "Original caption",
        "contact": {"first_name": "Ada", "phone_number": "+12025550100", "user_id": 123}
    }));
    assert_eq!(view.text, "Original caption");
    assert_eq!(view.carrier, None);
    assert_eq!(view.contact_user_id, None);
    assert!(prepare(&view).destinations.is_empty());
}

#[test]
fn literal_phone_parameter_is_still_an_ordinary_url_destination() {
    let view = authored(&json!({"text": "https://example.org/form?fields[phone]=1"}));
    assert_eq!(view.text, "https://example.org/form?fields[phone]=1");
    let prepared = prepare(&view);
    assert_eq!(prepared.destinations.len(), 1);
    assert_eq!(prepared.destinations[0].kind, DestKind::Url);
    assert_eq!(prepared.destinations[0].value, "example.org/form");
}
