//! Exact file identity and a byte-level resemblance signal for human review.
//! No decoding, filenames, raw windows or offsets leave this module.

use std::collections::BinaryHeap;

use hmac::{Hmac, Mac};
use sha2::Sha256;
use xxhash_rust::xxh3::xxh3_64_with_seed;

const WINDOW: usize = 64;
const LIMIT: usize = 256;
const MIN_DISTINCT: usize = 192;

pub(crate) fn contents(key: &[u8], bytes: &[u8]) -> (String, Vec<u64>) {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key size");
    let mut exact = mac.clone();
    exact.update(bytes);
    let digest = hex::encode(exact.finalize().into_bytes());
    if !(1024..=8 * 1024 * 1024).contains(&bytes.len()) {
        return (digest, Vec::new());
    }

    // Ignore container edges. A Gear hash shifted once per byte forgets all
    // prior bytes after 64 shifts. The same window ranks identically after a
    // prefix insertion, without hashing every overlapping window with HMAC.
    let edge = bytes.len() / 8;
    let body = &bytes[edge..bytes.len() - edge];
    let gear: [u64; 256] = std::array::from_fn(|i| xxh3_64_with_seed(&[i as u8], 0x5A47));
    let mut rank = 0_u64;
    let mut samples = BinaryHeap::<(u64, usize)>::with_capacity(LIMIT);
    for (index, &byte) in body.iter().enumerate() {
        rank = (rank << 1).wrapping_add(gear[byte as usize]);
        if index + 1 < WINDOW {
            continue;
        }
        if samples.len() == LIMIT {
            if rank >= samples.peek().expect("full heap").0 {
                continue;
            }
            samples.pop();
        }
        samples.push((rank, index + 1 - WINDOW));
    }

    // Reject repetitive data and samples concentrated in a shared header
    // or other small region. Only the keyed window digests are retained.
    let mut samples = samples.into_sorted_vec();
    samples.dedup_by_key(|(rank, _)| *rank);
    let mut coverage = [0_u16; 8];
    for &(_, start) in &samples {
        let region = start * coverage.len() / (body.len() - WINDOW + 1);
        coverage[region] += 1;
    }
    if samples.len() < MIN_DISTINCT || coverage.iter().any(|&count| count < 8) {
        return (digest, Vec::new());
    }
    mac.update(b"zeta-gate/teaching/media-window/v1\0");
    let mut features = Vec::with_capacity(samples.len());
    for (_, start) in samples {
        let mut window = mac.clone();
        window.update(&body[start..start + WINDOW]);
        let hash = window.finalize().into_bytes();
        features.push(u64::from_be_bytes(hash[..8].try_into().expect("SHA-256 digest")));
    }
    features.sort_unstable();
    features.dedup();
    (digest, features)
}

/// Require four fifths of both sketches. Never use this to authorize enforcement.
pub(super) fn similar(left: &[u64], right: &[u64]) -> bool {
    if [left, right].iter().any(|values| {
        !(MIN_DISTINCT..=LIMIT).contains(&values.len()) || values.windows(2).any(|pair| pair[0] >= pair[1])
    }) {
        return false;
    }
    let matches = left.iter().filter(|value| right.binary_search(value).is_ok()).count();
    matches * 5 >= left.len().max(right.len()) * 4
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(len: usize, seed: u64) -> Vec<u8> {
        (0_u64..)
            .flat_map(|i| xxh3_64_with_seed(&i.to_le_bytes(), seed).to_le_bytes())
            .take(len)
            .collect()
    }

    #[test]
    fn exact_is_full_hmac_sha256_even_for_short_inputs() {
        let (digest, features) = contents(&[0x0b; 20], b"Hi There");
        assert_eq!(
            digest,
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert!(features.is_empty());
    }

    #[test]
    fn small_edits_and_shifted_container_edges_only_match_for_review() {
        let bytes = sample(64 * 1024, 21);
        let original = contents(b"first", &bytes);
        assert_eq!(contents(b"first", &bytes), original);
        let mut changed = bytes.clone();
        for at in [0, 9000, 23001, 47004, 65535] {
            changed[at] ^= 1;
        }
        let mut shifted = bytes.clone();
        shifted.splice(23201..23201, [7, 9, 11]);
        let repacked = [&sample(913, 22)[..], &bytes[173..bytes.len() - 79], &sample(511, 23)].concat();
        for variant in [changed, shifted, repacked] {
            let (digest, features) = contents(b"first", &variant);
            assert_ne!(original.0, digest);
            assert!(similar(&original.1, &features));
            assert!(similar(&features, &original.1));
        }
        let separate = contents(b"other", &bytes);
        assert_ne!(separate.0, original.0);
        assert!(!similar(&original.1, &separate.1));
    }

    #[test]
    fn common_headers_and_repeated_data_are_not_evidence() {
        let a = sample(32768, 17);
        let mut b = sample(a.len(), 18);
        b[..8192].copy_from_slice(&a[..8192]);
        assert!(!similar(&contents(b"k", &a).1, &contents(b"k", &b).1));
        for data in [vec![], vec![0; 8192], vec![0xff; 8192], b"repeated".repeat(1024)] {
            let (_, sketch) = contents(b"k", &data);
            assert!(sketch.is_empty());
            assert!(!similar(&sketch, &sketch));
        }
        let mut padded = vec![0; a.len()];
        padded[..8192].copy_from_slice(&a[..8192]);
        assert!(contents(b"k", &padded).1.is_empty());
    }

    #[test]
    fn sketch_size_and_eligibility_are_bounded() {
        let data = sample(8 * 1024 * 1024 + 1, 30);
        for len in [1024, data.len() - 1] {
            let (_, sketch) = contents(b"k", &data[..len]);
            assert!((MIN_DISTINCT..=LIMIT).contains(&sketch.len()));
            assert!(sketch.windows(2).all(|pair| pair[0] < pair[1]));
            assert!(similar(&sketch, &sketch));
        }
        for len in [1023, data.len()] {
            assert!(contents(b"k", &data[..len]).1.is_empty());
        }
    }

    #[test]
    fn overlap_must_cover_both_sets_and_reject_duplicates() {
        let values: Vec<u64> = (0..256).collect();
        assert!(!similar(&values[..204], &values));
        assert!(!similar(&values, &values[..204]));
        assert!(similar(&values[..205], &values));
        assert!(!similar(&values[..191], &values[..191]));
        assert!(!similar(&[0; 256], &[0; 256]));
    }
}
