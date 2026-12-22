//! Unit tests extracted from `src/` module `sync_hash`.
//! Source module: `sync_hash`

use bicycle_worker_core::sync_hash::BLOCK;
use bicycle_worker_core::sync_hash::IV;
use bicycle_worker_core::sync_hash::*;
use sha2::Digest;
use sha2::Sha256;

fn sample(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    (0..len)
        .map(|_| {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            (state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) as u8
        })
        .collect()
}

fn digest(hasher: ResumableSha256) -> String {
    hex::encode(hasher.finalize())
}

#[test]
fn matches_sha2_across_block_boundaries() {
    for len in [0, 1, 55, 56, 57, 63, 64, 65, 127, 128, 129, 1000, 65_536] {
        let data = sample(len);
        let mut hasher = ResumableSha256::new();
        hasher.update(&data);
        assert_eq!(
            digest(hasher),
            hex::encode(&Sha256::digest(&data)),
            "len {len}"
        );
    }
}

#[test]
fn matches_sha2_when_fed_in_odd_chunks() {
    let data = sample(10_000);
    let mut hasher = ResumableSha256::new();
    for chunk in data.chunks(37) {
        hasher.update(chunk);
    }
    assert_eq!(digest(hasher), hex::encode(&Sha256::digest(&data)));
}

#[test]
fn resume_from_a_checkpoint_matches_one_shot() {
    let data = sample(5_000);
    for split in [0, 1, 63, 64, 65, 1000, 4096, 4999, 5000] {
        let mut first = ResumableSha256::new();
        first.update(&data[..split]);
        let checkpoint = first.checkpoint();
        assert_eq!(checkpoint.offset, split as u64);

        let mut resumed = ResumableSha256::restore(&checkpoint).unwrap();
        resumed.update(&data[split..]);
        assert_eq!(
            digest(resumed),
            hex::encode(&Sha256::digest(&data)),
            "split at {split}"
        );
    }
}

#[test]
fn checkpoint_survives_json() {
    let data = sample(300);
    let mut hasher = ResumableSha256::new();
    hasher.update(&data[..123]);
    let json = serde_json::to_string(&hasher.checkpoint()).unwrap();
    let restored: HashCheckpoint = serde_json::from_str(&json).unwrap();
    let mut resumed = ResumableSha256::restore(&restored).unwrap();
    resumed.update(&data[123..]);
    assert_eq!(digest(resumed), hex::encode(&Sha256::digest(&data)));
}

#[test]
fn rejects_a_malformed_checkpoint() {
    let checkpoint = HashCheckpoint {
        offset: 0,
        state: IV,
        tail: vec![0; BLOCK],
    };
    assert!(ResumableSha256::restore(&checkpoint).is_none());
}
