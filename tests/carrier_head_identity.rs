use serde::Deserialize;
use serde_json::{Value, json};
use zeta_gate::moderation::decide;
use zeta_gate::spam::{self, Context, Prepared, RegistrySnapshot, StoredFp, Tenure};
use zeta_gate::tg::extract::authored;

#[derive(Deserialize)]
struct Sample {
    id: String,
    text: String,
    previous_text: Option<String>,
    label: String,
}

fn prepare(raw: &Value) -> Prepared {
    let origin = raw["forward_origin"]["sender_user"]["username"].as_str();
    spam::prepare_with_origin(&authored(raw), origin)
}

fn with_carriers(mut raw: Value) -> Value {
    raw["contact"] = json!({"first_name":"@other7_bot","user_id":987,"phone_number":"+12025550100"});
    raw["poll"] = json!({"question":"出售 @other_bot","options":[{"text":"Yes"}]});
    raw["venue"] = json!({"title":"出售 @other_bot","address":"12 Station Road"});
    raw
}

#[test]
fn attaching_all_three_carriers_preserves_head_actions_scores_and_reasons_for_the_corpus() {
    let samples: Vec<Sample> = include_str!("fixtures/spam_corpus.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let empty = RegistrySnapshot {
        allowlist: ["botfather", "stickers", "gif", "vote"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        ..RegistrySnapshot::default()
    };
    let mut confirmed = empty.clone();
    for sample in samples.iter().filter(|sample| sample.label == "spam") {
        let prepared = prepare(&json!({"text":sample.text}));
        for destination in &prepared.destinations {
            confirmed.confirmed_destinations.insert(destination.value.clone());
            confirmed.confirmed_destinations.extend(spam::url_host_key(destination));
        }
        for grams in spam::fingerprint_variants(&prepared) {
            confirmed.fingerprints.push(StoredFp {
                id: confirmed.fingerprints.len() as i64,
                confirmed: true,
                grams,
                dense_len: prepared.dense_len,
            });
        }
    }
    for sample in &samples {
        let original = json!({"text":sample.text});
        let caption = json!({
            "caption":sample.text,
            "caption_entities":[{"type":"text_link","offset":0,"length":1,"url":"https://example.org/docs/123"}],
            "via_bot":{"username":"inline8_bot"},
            "reply_markup":{"inline_keyboard":[[{"text":"Link","url":"https://t.me/target7_bot"}]]},
            "quote":{"text":"Quote 123"},
            "external_reply":{"text":"Reply 456"},
            "forward_origin":{"type":"user","sender_user":{"username":"origin9_bot"}},
            "photo":[{"file_id":"fixture"}]
        });
        let rich = json!({"rich_message":{"blocks":[{"type":"paragraph","text":sample.text}]}});
        let previous = sample.previous_text.as_ref().map(|text| json!({"text":text}));
        let prepare_pair = |raw: &Value| {
            let attached = with_carriers(raw.clone());
            let mut expected = authored(raw);
            // HEAD counts a contact, poll or venue object as media; nothing scores on it.
            expected.has_media = true;
            assert_eq!(expected, authored(&attached), "{}", sample.id);
            (prepare(raw), prepare(&attached))
        };
        let previous = previous.as_ref().map(prepare_pair);
        let context = Context {
            tenure: Tenure::New,
            edit_age_secs: previous.as_ref().map(|_| 60),
            account_scan_hit: false,
        };
        for raw in [original, caption, rich] {
            let (plain, attached) = prepare_pair(&raw);
            for registry in [&empty, &confirmed] {
                let plain = spam::analyze(&plain, previous.as_ref().map(|pair| &pair.0), registry, &context);
                let attached = spam::analyze(&attached, previous.as_ref().map(|pair| &pair.1), registry, &context);
                assert_eq!(plain.score, attached.score, "{}", sample.id);
                assert_eq!(plain.reasons, attached.reasons, "{}", sample.id);
                assert_eq!(
                    decide(&plain, Tenure::New, false),
                    decide(&attached, Tenure::New, false),
                    "{}",
                    sample.id
                );
            }
        }
    }
}
