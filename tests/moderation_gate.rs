use serde::Deserialize;
use zeta_gate::model::Authored;
use zeta_gate::moderation::{Action, decide};
use zeta_gate::spam::{self, Analysis, Context, Prepared, RegistrySnapshot, StoredFp, Tenure};

#[derive(Deserialize)]
struct Sample {
    id: String,
    text: String,
    previous_text: Option<String>,
    label: String,
    kind: String,
}

fn prepare(text: &str) -> Prepared {
    spam::prepare(&Authored {
        text: text.to_owned(),
        ..Authored::default()
    })
}

fn tier(sample: &Sample, registry: &RegistrySnapshot) -> Action {
    decide(&score(sample, registry), Tenure::New, false)
}

fn score(sample: &Sample, registry: &RegistrySnapshot) -> Analysis {
    let previous = sample.previous_text.as_deref().map(prepare);
    let current = prepare(&sample.text);
    // Corpus edits lack a timestamp. Treat supplied previous text as a recent edit.
    let ctx = Context {
        tenure: Tenure::New,
        edit_age_secs: previous.as_ref().map(|_| 60),
        account_scan_hit: false,
    };
    spam::analyze(&current, previous.as_ref(), registry, &ctx)
}

fn counts<'a>(samples: impl Iterator<Item = &'a Sample>, registry: &RegistrySnapshot) -> [usize; 4] {
    let mut counts = [0; 4];
    for sample in samples {
        counts[match tier(sample, registry) {
            Action::None => 0,
            Action::Review => 1,
            Action::DeleteMute(_) => 2,
            Action::Ban => 3,
        }] += 1;
    }
    counts
}

#[test]
fn enforcement_gate_keeps_hard_negatives_below_delete_and_ban() {
    let corpus = include_str!("fixtures/spam_corpus.jsonl");
    assert!(!corpus.to_ascii_lowercase().contains(concat!("aiexample1", "_bot")));
    let samples: Vec<Sample> = corpus.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let empty = RegistrySnapshot {
        allowlist: ["botfather", "stickers", "gif", "vote"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        ..RegistrySnapshot::default()
    };
    let mut confirmed = empty.clone();
    for sample in samples.iter().filter(|sample| sample.label == "spam") {
        let prepared = prepare(&sample.text);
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
    let spam = || samples.iter().filter(|sample| sample.label == "spam");
    eprintln!("spam [none, review, delete, ban], empty: {:?}", counts(spam(), &empty));
    eprintln!(
        "spam [none, review, delete, ban], confirmed: {:?}",
        counts(spam(), &confirmed)
    );
    let hard_negatives = || samples.iter().filter(|sample| sample.kind == "hard_negative");
    eprintln!(
        "hard negatives [none, review, delete, ban], confirmed: {:?}",
        counts(hard_negatives(), &confirmed)
    );
    let violations: Vec<_> = hard_negatives()
        .filter_map(|sample| {
            let analysis = score(sample, &confirmed);
            let action = decide(&analysis, Tenure::New, false);
            matches!(action, Action::Ban | Action::DeleteMute(_)).then(|| {
                (
                    &sample.id,
                    action,
                    analysis.score,
                    analysis
                        .reasons
                        .into_iter()
                        .map(|reason| reason.code)
                        .collect::<Vec<_>>(),
                )
            })
        })
        .collect();
    assert!(violations.is_empty(), "hard-negative auto actions: {violations:?}");
}
