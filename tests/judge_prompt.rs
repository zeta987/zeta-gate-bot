//! Prompt v2 fidelity and evidence minimisation.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use zeta_gate::judge::JudgeInput;
use zeta_gate::judge::prompt::{
    CONTEXT, Evidence, INTENT_CHOICES, MAX_TEXT_CHARS, PROMPT_SHA, PROMPT_VERSION, Q_COMMERCIAL_OFFER,
    Q_CONTACT_REDIRECT, Q_INTENT, Q_SPAM_LEVEL, SPAM_LEVELS, python_json, spam_probability,
};

/// Recompute `prompts_v2.prompt_sha()`: `json.dumps({"v", "ctx", "q", "intent", "levels"},
/// ensure_ascii=False, sort_keys=True)`, SHA-256, first 16 hex digits.
#[test]
fn shipped_texts_reproduce_the_evaluated_prompt_sha() {
    let mut intent: Vec<_> = INTENT_CHOICES.to_vec();
    intent.sort_by_key(|(value, _)| *value);
    let intent: Map<String, Value> = intent
        .into_iter()
        .map(|(value, description)| (value.to_owned(), Value::from(description)))
        .collect();
    let levels: Vec<Value> = SPAM_LEVELS
        .iter()
        .map(|(label, description)| json!([label, description]))
        .collect();
    // Keys inserted in sorted order, so the result is sorted with or without `preserve_order`.
    let mut questions = Map::new();
    questions.insert("commercial_offer".into(), Q_COMMERCIAL_OFFER.into());
    questions.insert("contact_redirect".into(), Q_CONTACT_REDIRECT.into());
    questions.insert("intent".into(), Q_INTENT.into());
    questions.insert("spam_level".into(), Q_SPAM_LEVEL.into());
    let mut blob = Map::new();
    blob.insert("ctx".into(), CONTEXT.into());
    blob.insert("intent".into(), Value::Object(intent));
    blob.insert("levels".into(), Value::Array(levels));
    blob.insert("q".into(), Value::Object(questions));
    blob.insert("v".into(), PROMPT_VERSION.into());
    let digest = hex::encode(Sha256::digest(python_json(&Value::Object(blob)).as_bytes()));
    assert_eq!(&digest[..16], "53edc1557209836e");
    assert_eq!(PROMPT_SHA, "53edc1557209836e");
    assert_eq!(PROMPT_VERSION, "v2-2026-12-04");
}

#[test]
fn evidence_keeps_only_minimised_message_data() {
    let input = JudgeInput {
        text: "字".repeat(1_500),
        previous_text: Some("a".repeat(1_200)),
        destinations: vec![
            "example_seller_bot".into(),
            "t.me/+AbCdEf".into(),
            "example.org/path".into(),
            "@Example_Handle".into(),
            " ".into(),
            "example_seller_bot".into(),
            "tg://resolve?domain=x".into(),
        ],
        hours_since_join: Some(2.9),
        group_messages: 1,
    };
    let evidence = Evidence::from_input(&input);
    assert_eq!(evidence.message.chars().count(), MAX_TEXT_CHARS);
    assert_eq!(evidence.previous_text.as_ref().unwrap().chars().count(), MAX_TEXT_CHARS);
    assert_eq!(evidence.mentions, ["@example_seller_bot", "@Example_Handle"]);
    assert_eq!(
        evidence.links,
        ["t.me/+AbCdEf", "example.org/path", "tg://resolve?domain=x"]
    );
    let value = serde_json::to_value(&evidence).unwrap();
    let keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
    let mut expected = vec!["links", "mentions", "message", "previous_text", "sender"];
    let mut sorted = keys.clone();
    sorted.sort();
    expected.sort();
    assert_eq!(sorted, expected);
    assert_eq!(value["sender"], json!({"hours_since_join": 2, "group_messages": 1}));

    let unknown = Evidence::from_input(&JudgeInput {
        hours_since_join: Some(f32::NAN),
        ..JudgeInput::default()
    });
    assert_eq!(unknown.sender.hours_since_join, None);
    let negative = Evidence::from_input(&JudgeInput {
        hours_since_join: Some(-3.0),
        ..JudgeInput::default()
    });
    assert_eq!(negative.sender.hours_since_join, Some(0));
}

#[test]
fn gemini_preserves_both_revisions_and_all_literal_targets() {
    let links: Vec<_> = (0..23)
        .map(|i| format!("https://Example.org/{i}/{}?q=Case#Anchor", "字".repeat(210)))
        .collect();
    let mut input = JudgeInput {
        text: format!("  ＡＰＩ\u{200b}\n{}\tend  ", "字".repeat(1200)),
        previous_text: Some(format!("{}\r\nBefore", "舊".repeat(1300))),
        destinations: links.clone(),
        ..Default::default()
    };
    input
        .destinations
        .extend(["@Example_Shop".into(), "@Example_Shop".into()]);
    let evidence = Evidence::from_gemini_input(&input);
    assert_eq!(evidence.message, input.text);
    assert_eq!(evidence.previous_text, input.previous_text);
    assert_eq!(evidence.mentions, ["@Example_Shop", "@Example_Shop"]);
    assert_eq!(evidence.links, links);
    let limited = Evidence::from_input(&input);
    assert_eq!(limited.links.len(), 20);
    assert!(limited.links.iter().all(|link| link.chars().count() == 200));
    assert!(limited.mentions.is_empty());
}

#[test]
fn evidence_text_matches_python_json_dumps() {
    let evidence = Evidence::from_input(&JudgeInput {
        text: "出售官key \"便宜\"\n私聊 @example_seller\t👉".into(),
        previous_text: None,
        destinations: vec!["example_seller".into(), "t.me/example_shop".into()],
        hours_since_join: Some(2.0),
        group_messages: 1,
    });
    // json.dumps(evidence, ensure_ascii=False) in the eval harness.
    assert_eq!(
        evidence.to_text(),
        "{\"message\": \"出售官key \\\"便宜\\\"\\n私聊 @example_seller\\t👉\", \"previous_text\": null, \
         \"mentions\": [\"@example_seller\"], \"links\": [\"t.me/example_shop\"], \
         \"sender\": {\"hours_since_join\": 2, \"group_messages\": 1}}"
    );
    assert_eq!(python_json(&json!([])), "[]");
    assert_eq!(
        python_json(&json!({"a": [1, {"b": null}]})),
        "{\"a\": [1, {\"b\": null}]}"
    );
}

#[test]
fn spam_probability_is_the_v2_min_rule_clamped_to_unit_range() {
    let close = |a: Option<f32>, b: f32| (a.unwrap() - b).abs() < 1e-6;
    assert!(close(spam_probability(0.99, 0.80, 0.70), 0.70));
    assert!(close(spam_probability(0.99, 0.01, 0.98), 0.01));
    // OpenAI rounds each intent probability to 2 decimals, so the sum can exceed 1.
    assert!(close(spam_probability(1.0, 1.0, 1.01), 1.0));
    assert_eq!(spam_probability(0.5, f64::NAN, 0.5), None);
    assert_eq!(spam_probability(1.5, 0.5, 0.5), None);
    assert_eq!(spam_probability(0.5, 0.5, -0.5), None);
}
