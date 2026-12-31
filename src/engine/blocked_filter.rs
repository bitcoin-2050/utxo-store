// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A blocked Bloom filter of txids: every probe of one txid falls in one block
//! of 512 bits, so a lookup costs one cache miss instead of one per probe.
//!
//! The hash first chooses a block, then the probes set bits inside it. A recent block of
//! mainnet asks 21,400 probes of filters of 139 MB: on a standard filter, each is a cache
//! miss. The price is a slightly higher false-positive rate at the same bits per txid,
//! which a test bounds.
//!
//! - The block is chosen by the high half of the product of the keyed txid hash and the
//!   number of blocks, so every block is reachable without a division.
//! - The bit positions inside the block come from the same hash with its bits mixed
//!   (`bit_mixer.rs`), nine bits per probe: the block choice uses the high bits of the
//!   product, the positions all the bits of the mix.
//! - Blocks are aligned to 64 bytes, so that a block never straddles two cache lines.

use crate::engine::bit_mixer::finalize;
use crate::engine::txid_filter::FILTER_BITS_PER_TXID;

/// Bits of a block: one 64-byte cache line.
const BLOCK_BITS: usize = 512;
const BITS_PER_WORD: usize = 64;
const WORDS_PER_BLOCK: usize = BLOCK_BITS / BITS_PER_WORD;
/// Bits that name a position inside a block: 2⁹ = 512.
const POSITION_BITS: u32 = 9;
const POSITION_MASK: u64 = (1 << POSITION_BITS) - 1;
/// Probes per txid: `bits per key × ln 2`, rounded down as for the standard layout.
const PROBES_PER_TXID: u32 = 6;

/// One block of bits, aligned to a cache line.
#[derive(Clone, Copy, Debug, Default)]
#[repr(C, align(64))]
struct FilterBlock {
    words: [u64; WORDS_PER_BLOCK],
}

/// The blocked filter of one segment.
#[derive(Clone, Debug)]
pub(crate) struct BlockedFilter {
    blocks: Vec<FilterBlock>,
}

impl BlockedFilter {
    /// An empty filter sized for `txid_count` txids, at least one block.
    pub(crate) fn with_capacity(txid_count: usize) -> BlockedFilter {
        let bit_count = txid_count.saturating_mul(FILTER_BITS_PER_TXID);
        let block_count = bit_count.div_ceil(BLOCK_BITS).max(1);
        BlockedFilter {
            blocks: vec![FilterBlock::default(); block_count],
        }
    }

    /// Records the txid of keyed hash `txid_hash`.
    pub(crate) fn insert(&mut self, txid_hash: u64) {
        let block_position = self.block_position(txid_hash);
        let Some(block) = self.blocks.get_mut(block_position) else {
            return;
        };
        for (word_position, bit_mask) in probe_bits(txid_hash) {
            if let Some(word) = block.words.get_mut(word_position) {
                *word |= bit_mask;
            }
        }
    }

    /// False when the txid of keyed hash `txid_hash` was never inserted; true when it may
    /// have been.
    pub(crate) fn may_contain(&self, txid_hash: u64) -> bool {
        let block_position = self.block_position(txid_hash);
        let Some(block) = self.blocks.get(block_position) else {
            return false;
        };
        probe_bits(txid_hash).all(|(word_position, bit_mask)| {
            block
                .words
                .get(word_position)
                .is_some_and(|word| word & bit_mask != 0)
        })
    }

    /// Bytes of RAM the filter takes.
    pub(crate) fn memory_bytes(&self) -> usize {
        self.blocks.len() * size_of::<FilterBlock>()
    }

    /// The block of a hash: the high half of `hash × block count`.
    fn block_position(&self, txid_hash: u64) -> usize {
        let block_count = u64::try_from(self.blocks.len()).unwrap_or(u64::MAX);
        let product = u128::from(txid_hash) * u128::from(block_count);
        usize::try_from(product >> u64::BITS).unwrap_or(0)
    }
}

/// The word and bit of each probe inside the block, from the mixed hash.
fn probe_bits(txid_hash: u64) -> impl Iterator<Item = (usize, u64)> {
    let mixed = finalize(txid_hash);
    (0..PROBES_PER_TXID).map(move |probe| {
        let position = (mixed >> (probe * POSITION_BITS)) & POSITION_MASK;
        let position = usize::try_from(position).unwrap_or(0);
        let bit_in_word = u32::try_from(position % BITS_PER_WORD).unwrap_or(0);
        (position / BITS_PER_WORD, 1_u64 << bit_in_word)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::hashed_key::KeyHasher;

    fn txid(seed: u32) -> [u8; 32] {
        let mut bytes = [0_u8; 32];
        bytes[..4].copy_from_slice(&seed.to_le_bytes());
        bytes
    }

    fn filled(hasher: &KeyHasher, txid_count: u32) -> BlockedFilter {
        let mut filter = BlockedFilter::with_capacity(usize::try_from(txid_count).unwrap());
        for seed in 0..txid_count {
            filter.insert(hasher.txid_hash(&txid(seed)));
        }
        filter
    }

    #[test]
    fn passing_every_inserted_txid_may_be_present() {
        let hasher = KeyHasher::default();
        let filter = filled(&hasher, 10_000);
        assert!((0..10_000).all(|seed| filter.may_contain(hasher.txid_hash(&txid(seed)))));
    }

    #[test]
    fn neutral_an_empty_filter_contains_nothing() {
        let hasher = KeyHasher::default();
        let filter = BlockedFilter::with_capacity(0);
        assert!(!filter.may_contain(hasher.txid_hash(&txid(1))));
        assert_eq!(filter.memory_bytes(), 64);
    }

    #[test]
    fn derived_false_positive_rate_stays_under_two_percent_at_ten_bits() {
        let hasher = KeyHasher::default();
        let filter = filled(&hasher, 10_000);
        let false_positives = (10_000..210_000)
            .filter(|seed| filter.may_contain(hasher.txid_hash(&txid(*seed))))
            .count();
        // About 1.1 % is expected of 512-bit blocks at 10 bits and 6 probes; 2 % is the most
        // this filter may cost.
        assert!(false_positives < 4_000, "{false_positives} false positives");
    }

    #[test]
    fn derived_every_probe_of_a_txid_falls_in_one_cache_line() {
        let hasher = KeyHasher::default();
        let mut filter = BlockedFilter::with_capacity(1_000);
        filter.insert(hasher.txid_hash(&txid(7)));
        let touched_blocks = filter
            .blocks
            .iter()
            .filter(|block| block.words.iter().any(|word| *word != 0))
            .count();
        assert_eq!(touched_blocks, 1);
        assert_eq!(align_of::<FilterBlock>(), 64);
        assert_eq!(size_of::<FilterBlock>(), 64);
    }
}
