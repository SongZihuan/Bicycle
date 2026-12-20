//! Resumable SHA-256 for model sync.
//!
//! A plain `Sha256` hasher cannot be resumed from its digest: the digest is
//! the final output, not the chaining state. This module keeps the raw
//! chaining value plus the unprocessed tail, so a sync can checkpoint every
//! few megabytes, truncate the `.part` file to the last checkpoint and keep
//! hashing from there instead of re-reading gigabytes after every reconnect.

use serde::{Deserialize, Serialize};
use sha2::{
    compress256,
    digest::{generic_array::GenericArray, typenum::U64},
};

/// SHA-256 block size in bytes.
const BLOCK: usize = 64;

/// SHA-256 initial chaining value (FIPS 180-4 §5.3.3).
const IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// Serialized hasher state, stored next to the `.part` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HashCheckpoint {
    /// Bytes hashed so far; also the `.part` length this state belongs to.
    pub offset: u64,
    /// Chaining value, eight 32-bit words.
    pub state: [u32; 8],
    /// Bytes not compressed yet (always fewer than [`BLOCK`]).
    pub tail: Vec<u8>,
}

/// SHA-256 hasher whose chaining state can be saved and restored.
#[derive(Debug)]
pub struct ResumableSha256 {
    state: [u32; 8],
    buffer: [u8; BLOCK],
    buffered: usize,
    length: u64,
    /// Reused scratch space so feeding a chunk does not allocate per block.
    blocks: Vec<GenericArray<u8, U64>>,
}

impl Default for ResumableSha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl ResumableSha256 {
    pub fn new() -> Self {
        Self {
            state: IV,
            buffer: [0; BLOCK],
            buffered: 0,
            length: 0,
            blocks: Vec::new(),
        }
    }

    /// Bytes fed so far.
    pub fn length(&self) -> u64 {
        self.length
    }

    /// Feed more bytes.
    pub fn update(&mut self, mut data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);

        if self.buffered > 0 {
            let take = (BLOCK - self.buffered).min(data.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&data[..take]);
            self.buffered += take;
            data = &data[take..];
            if self.buffered == BLOCK {
                let block = self.buffer;
                self.compress(&block);
                self.buffered = 0;
            }
        }

        let full = data.len() / BLOCK * BLOCK;
        if full > 0 {
            self.compress(&data[..full]);
            data = &data[full..];
        }

        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffered = data.len();
        }
    }

    /// Final digest, after SHA-256 padding.
    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.length.wrapping_mul(8);
        let rem = ((self.length + 1) % BLOCK as u64) as usize;
        let zeros = if rem <= 56 { 56 - rem } else { 120 - rem };
        let mut padding = Vec::with_capacity(zeros + 9);
        padding.push(0x80);
        padding.extend(std::iter::repeat_n(0u8, zeros));
        padding.extend_from_slice(&bit_len.to_be_bytes());

        // Padding is a whole number of blocks; restore the real length so the
        // hasher would still describe the data if reused (it is consumed).
        let length = self.length;
        self.update(&padding);
        self.length = length;

        let mut out = [0u8; 32];
        for (index, word) in self.state.iter().enumerate() {
            out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    /// State at the current offset, for persistence.
    pub fn checkpoint(&self) -> HashCheckpoint {
        HashCheckpoint {
            offset: self.length,
            state: self.state,
            tail: self.buffer[..self.buffered].to_vec(),
        }
    }

    /// Rebuild a hasher from a checkpoint; `None` when it is malformed.
    pub fn restore(checkpoint: &HashCheckpoint) -> Option<Self> {
        if checkpoint.tail.len() >= BLOCK {
            return None;
        }
        let mut buffer = [0u8; BLOCK];
        buffer[..checkpoint.tail.len()].copy_from_slice(&checkpoint.tail);
        Some(Self {
            state: checkpoint.state,
            buffer,
            buffered: checkpoint.tail.len(),
            length: checkpoint.offset,
            blocks: Vec::new(),
        })
    }

    fn compress(&mut self, blocks: &[u8]) {
        self.blocks.clear();
        self.blocks.extend(
            blocks
                .chunks_exact(BLOCK)
                .map(|chunk| *GenericArray::from_slice(chunk)),
        );
        compress256(&mut self.state, &self.blocks);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest as _, Sha256};

    /// Deterministic pseudo-random bytes (xorshift64*).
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
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn matches_sha2_across_block_boundaries() {
        for len in [0, 1, 55, 56, 57, 63, 64, 65, 127, 128, 129, 1000, 65_536] {
            let data = sample(len);
            let mut hasher = ResumableSha256::new();
            hasher.update(&data);
            assert_eq!(digest(hasher), hex(&Sha256::digest(&data)), "len {len}");
        }
    }

    #[test]
    fn matches_sha2_when_fed_in_odd_chunks() {
        let data = sample(10_000);
        let mut hasher = ResumableSha256::new();
        for chunk in data.chunks(37) {
            hasher.update(chunk);
        }
        assert_eq!(digest(hasher), hex(&Sha256::digest(&data)));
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
                hex(&Sha256::digest(&data)),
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
        assert_eq!(digest(resumed), hex(&Sha256::digest(&data)));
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

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}
