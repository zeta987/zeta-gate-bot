use serde::Deserialize;
use zeta_gate::model::Authored;
use zeta_gate::spam::{self, Analysis, CampaignEvidence, Context, Prepared, RegistrySnapshot, StoredFp, Tenure};

const ENFORCEMENT_SCORE: f32 = 7.0;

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

fn analyze(sample: &Sample, registry: &RegistrySnapshot) -> Analysis {
    let previous = sample.previous_text.as_deref().map(prepare);
    let current = prepare(&sample.text);
    let context = Context {
        tenure: Tenure::New,
        // Corpus edits have no timestamp, so model them as recent edits.
        edit_age_secs: previous.as_ref().map(|_| 60),
        account_scan_hit: false,
    };
    spam::analyze(&current, previous.as_ref(), registry, &context)
}

fn diagnostic(sample: &Sample, analysis: &Analysis) -> String {
    let codes: Vec<_> = analysis.reasons.iter().map(|reason| reason.code.as_str()).collect();
    format!(
        "{} score={:.1} campaign={:?} codes={codes:?} fingerprint_hits={}",
        sample.id,
        analysis.score,
        analysis.campaign,
        analysis.fp_hits.len()
    )
}

fn confirmed_at_threshold(analysis: &Analysis) -> bool {
    analysis.score >= ENFORCEMENT_SCORE && analysis.campaign == CampaignEvidence::Confirmed
}

#[test]
fn enforcement_gate_keeps_hard_negatives_below_threshold() {
    let corpus = include_str!("fixtures/spam_corpus.jsonl");
    assert!(!corpus.to_ascii_lowercase().contains(concat!("aiexample1", "_bot")));
    let samples: Vec<Sample> = corpus
        .lines()
        .enumerate()
        .map(|(index, line)| {
            serde_json::from_str(line).unwrap_or_else(|err| panic!("spam corpus line {}: {err}", index + 1))
        })
        .collect();
    let spam_samples = || samples.iter().filter(|sample| sample.label == "spam");
    let mut confirmed = RegistrySnapshot {
        allowlist: ["botfather", "stickers", "gif", "vote"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        ..RegistrySnapshot::default()
    };
    for sample in spam_samples() {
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

    let spam_total = spam_samples().count();
    let spam_misses: Vec<_> = spam_samples()
        .filter_map(|sample| {
            let analysis = analyze(sample, &confirmed);
            (!confirmed_at_threshold(&analysis)).then(|| diagnostic(sample, &analysis))
        })
        .collect();
    let spam_hits = spam_total - spam_misses.len();
    eprintln!("spam with confirmed evidence at score >= {ENFORCEMENT_SCORE}: {spam_hits}/{spam_total}");

    let hard_negatives = || samples.iter().filter(|sample| sample.kind == "hard_negative");
    let hard_negative_violations: Vec<_> = hard_negatives()
        .filter_map(|sample| {
            let analysis = analyze(sample, &confirmed);
            confirmed_at_threshold(&analysis).then(|| diagnostic(sample, &analysis))
        })
        .collect();
    eprintln!(
        "hard negatives with confirmed evidence at score >= {ENFORCEMENT_SCORE}: {}/{}",
        hard_negative_violations.len(),
        hard_negatives().count()
    );

    assert_eq!(spam_total, 113, "unexpected spam corpus size");
    assert_eq!(hard_negatives().count(), 148, "unexpected hard-negative corpus size");
    assert!(
        hard_negative_violations.is_empty(),
        "hard negatives at risk of enforcement:\n{}",
        hard_negative_violations.join("\n")
    );
    assert!(
        spam_hits >= 105,
        "only {spam_hits}/{spam_total} spam messages met the threshold:\n{}",
        spam_misses.join("\n")
    );
}
