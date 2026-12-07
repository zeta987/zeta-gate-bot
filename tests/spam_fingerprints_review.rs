use std::time::{Duration, Instant};

use zeta_gate::model::Authored;
use zeta_gate::spam::{Prepared, fingerprint_variants, prepare};

fn sample(text: &str) -> Prepared {
    prepare(&Authored {
        text: text.into(),
        ..Authored::default()
    })
}

#[test]
fn fingerprint_storage_excludes_handle_only_lines_from_length() {
    let body = sample("abcdefghijklmnopqrs");
    let framed_handle = sample("abcdefghijklmnopqrs\n➡️ @review_sample_bot ⬅️\n?!");
    assert_eq!(body.dense_len, 19);
    assert!(framed_handle.dense_len >= 20);
    assert_eq!(framed_handle.grams, body.grams);
    assert_eq!(framed_handle.grams.len(), 17);
    assert!(fingerprint_variants(&framed_handle).is_empty());
}

#[test]
fn every_stored_fingerprint_needs_fifteen_distinct_grams() {
    let repetitive_line = "aaaaaaabcdefghijklmn";
    let repetitive = sample(repetitive_line);
    assert_eq!(repetitive.dense_len, 20);
    assert_eq!(repetitive.grams.len(), 14);
    assert!(fingerprint_variants(&repetitive).is_empty());

    let padded = sample(&format!("{repetitive_line}\nqrst"));
    assert_eq!(fingerprint_variants(&padded), vec![padded.grams]);

    let at_both_cutoffs = sample("aaaaaabcdefghijklmno");
    assert_eq!(at_both_cutoffs.dense_len, 20);
    assert_eq!(at_both_cutoffs.grams.len(), 15);
    assert_eq!(fingerprint_variants(&at_both_cutoffs), vec![at_both_cutoffs.grams]);
}

#[test]
fn fingerprint_storage_bounds_omissions_on_five_hundred_lines() {
    let lines: Vec<_> = (0..500).map(|index| format!("ab{index:03}cd")).collect();
    let prepared = sample(&lines.join("\n"));
    let start = Instant::now();
    let actual = fingerprint_variants(&prepared);
    let elapsed = start.elapsed();
    assert_eq!(actual.len(), 7, "variant construction took {elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(5),
        "variant construction took {elapsed:?}"
    );

    let mut expected = vec![prepared.grams];
    for index in [0, 1, 2, 497, 498, 499] {
        let mut remaining = lines.clone();
        remaining.remove(index);
        expected.push(sample(&remaining.join("\n")).grams);
    }
    assert_eq!(actual, expected);
}

#[test]
fn fingerprint_storage_counts_nonblank_lines_before_filtering_dense_content() {
    let body = "abcdefghijklmnopqrst";
    for leading_lines in ["🎈\n🧭\n🎨", "🎈\n➡️ @review_sample_bot ⬅️\n🎨"] {
        let prepared = sample(&format!("{leading_lines}\nfirst\n{body}\nx\ny\nz"));
        assert_eq!(fingerprint_variants(&prepared), vec![prepared.grams]);
    }

    let whitespace_only = sample(&format!(" \n\t\n\nfirst\n{body}\nx\ny\nz"));
    assert_eq!(
        fingerprint_variants(&whitespace_only),
        vec![whitespace_only.grams, sample(&format!("{body}\nx\ny\nz")).grams]
    );
}

#[test]
fn fingerprint_storage_keeps_short_lines_and_drops_duplicate_sets() {
    let body = "abcdefghijklmnopqrst";
    let prepared = sample(&format!("xyz\n{body}\n{body}\n{body}"));
    let fewer_repeats = sample(&format!("xyz\n{body}\n{body}"));
    assert_eq!(prepared.grams, fewer_repeats.grams);
    assert_eq!(fingerprint_variants(&prepared), vec![prepared.grams]);
}
