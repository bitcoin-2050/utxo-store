// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A Bloom filter of the txids a segment holds: a creation is checked against the cold
//! coins without reading a page, unless the filter says the txid may be there.
//!
//! It has 10 bits per txid, and `10 × ln 2` probes, derived from one hash by double hashing:
//! - the hash is the engine's keyed txid hash (`hashed_key.rs`: a secret per engine), so
//!   that nobody can grind txids that collide in our filters and force page reads;
//! - the filter lives in RAM only and is rebuilt from the pages when a segment is opened
//!   or rewritten: on disk it would cost about 139 MB for the mainnet set, 2 % of the state.
//!
//! A false positive costs one page read; it never changes a result.
//!
//! There is a second layout, chosen per store ([`TxidFilterLayout`]): the blocked filter of
//! `blocked_filter.rs`, whose probes all fall in one cache line. The standard layout stays, so
//! that the two can be measured against each other on the same work.

use crate::engine::blocked_filter::BlockedFilter;
use crate::engine::hashed_key::KeyHasher;

/// How a segment's txid filter lays out its bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxidFilterLayout {
    /// Every probe anywhere in the filter, one cache miss each.
    Standard,
    /// Every probe of a txid in one block of 512 bits, one cache miss per txid.
    Blocked,
}

/// Builds the filters of an engine: its secret hash and its layout.
#[derive(Debug, Clone)]
pub(crate) struct TxidFilterBuilder {
    pub(crate) key_hasher: KeyHasher,
    pub(crate) layout: TxidFilterLayout,
}

impl TxidFilterBuilder {
    /// The filter of a segment holding `txids`: the tests' builder of filters.
    #[cfg(test)]
    pub(crate) fn build(&self, txids: &[[u8; 32]]) -> TxidFilter {
        let hashes = txids.iter().map(|txid| self.key_hasher.txid_hash(txid));
        self.build_from_hashes(&hashes.collect::<Vec<u64>>())
    }

    /// The filter of a segment whose txids hash to `txid_hashes`, by this builder's hash:
    /// what the writer and the opening of a segment keep of its txids, 8 bytes each instead of 32.
    pub(crate) fn build_from_hashes(&self, txid_hashes: &[u64]) -> TxidFilter {
        let mut filter = match self.layout {
            TxidFilterLayout::Standard => TxidFilter::with_capacity(txid_hashes.len()),
            TxidFilterLayout::Blocked => {
                TxidFilter::Blocked(BlockedFilter::with_capacity(txid_hashes.len()))
            }
        };
        for txid_hash in txid_hashes {
            filter.insert(*txid_hash);
        }
        filter
    }
}

/// Bits per txid: about one false positive in a hundred.
pub(crate) const FILTER_BITS_PER_TXID: usize = 10;
/// Probes per txid: `bits per txid × ln 2`, rounded down.
const PROBES_PER_TXID: u32 = 6;
/// The smallest filter, so that an empty or tiny segment still has a usable one.
const MINIMUM_FILTER_BITS: usize = 64;
const BITS_PER_WORD: usize = 64;
/// How far the hash is rotated to give the step between probes.
const STEP_ROTATION_BITS: u32 = 32;

/// The filter of one segment, in one of the two layouts.
#[derive(Clone, Debug)]
pub(crate) enum TxidFilter {
    Standard(StandardFilter),
    Blocked(BlockedFilter),
}

impl TxidFilter {
    /// An empty filter of the standard layout sized for `txid_count` txids.
    pub(crate) fn with_capacity(txid_count: usize) -> TxidFilter {
        TxidFilter::Standard(StandardFilter::with_capacity(txid_count))
    }

    /// Records the txid of keyed hash `txid_hash` (`KeyHasher::txid_hash`).
    pub(crate) fn insert(&mut self, txid_hash: u64) {
        match self {
            TxidFilter::Standard(filter) => filter.insert(txid_hash),
            TxidFilter::Blocked(filter) => filter.insert(txid_hash),
        }
    }

    /// False when the txid of keyed hash `txid_hash` was never inserted; true when it may
    /// have been.
    pub(crate) fn may_contain(&self, txid_hash: u64) -> bool {
        match self {
            TxidFilter::Standard(filter) => filter.may_contain(txid_hash),
            TxidFilter::Blocked(filter) => filter.may_contain(txid_hash),
        }
    }

    /// Bytes of RAM the filter takes.
    pub(crate) fn memory_bytes(&self) -> usize {
        match self {
            TxidFilter::Standard(filter) => filter.memory_bytes(),
            TxidFilter::Blocked(filter) => filter.memory_bytes(),
        }
    }
}

/// One bit array, probes anywhere in it.
#[derive(Clone, Debug)]
pub(crate) struct StandardFilter {
    words: Vec<u64>,
    bit_count: usize,
}

impl StandardFilter {
    /// An empty filter sized for `txid_count` txids.
    pub(crate) fn with_capacity(txid_count: usize) -> StandardFilter {
        let bit_count = txid_count
            .saturating_mul(FILTER_BITS_PER_TXID)
            .max(MINIMUM_FILTER_BITS);
        let word_count = bit_count.div_ceil(BITS_PER_WORD);
        StandardFilter {
            words: vec![0; word_count],
            bit_count: word_count * BITS_PER_WORD,
        }
    }

    /// Records the txid of keyed hash `txid_hash` (`KeyHasher::txid_hash`).
    pub(crate) fn insert(&mut self, txid_hash: u64) {
        for bit_position in probe_positions(txid_hash, self.bit_count) {
            let (word_position, bit_mask) = word_and_mask(bit_position);
            if let Some(word) = self.words.get_mut(word_position) {
                *word |= bit_mask;
            }
        }
    }

    /// False when the txid of keyed hash `txid_hash` was never inserted; true when it may
    /// have been.
    pub(crate) fn may_contain(&self, txid_hash: u64) -> bool {
        probe_positions(txid_hash, self.bit_count).all(|bit_position| {
            let (word_position, bit_mask) = word_and_mask(bit_position);
            self.words
                .get(word_position)
                .is_some_and(|word| word & bit_mask != 0)
        })
    }

    /// Bytes of RAM the filter takes.
    pub(crate) fn memory_bytes(&self) -> usize {
        self.words.len() * size_of::<u64>()
    }
}

fn word_and_mask(bit_position: usize) -> (usize, u64) {
    let bit_in_word = u32::try_from(bit_position % BITS_PER_WORD).unwrap_or(0);
    (bit_position / BITS_PER_WORD, 1_u64 << bit_in_word)
}

/// The bits a txid sets: `hash + i × step` over 64 bits, `i` from 0 to the probe count,
/// each reduced to a bit position. The step is the hash rotated, made odd so that the probes differ.
fn probe_positions(hash: u64, bit_count: usize) -> impl Iterator<Item = usize> {
    let step = hash.rotate_left(STEP_ROTATION_BITS) | 1;
    let bit_count_wide = u128::from(u64::try_from(bit_count).unwrap_or(u64::MAX));
    (0..u64::from(PROBES_PER_TXID)).map(move |probe| {
        let probe_hash = hash.wrapping_add(probe.wrapping_mul(step));
        // The high half of hash × bit count is below the bit count: no division.
        let position = (u128::from(probe_hash) * bit_count_wide) >> u64::BITS;
        usize::try_from(position).unwrap_or(0)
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

    #[test]
    fn passing_every_inserted_txid_may_be_present() {
        let hasher = KeyHasher::default();
        let mut filter = TxidFilter::with_capacity(1_000);
        for seed in 0..1_000 {
            filter.insert(hasher.txid_hash(&txid(seed)));
        }
        assert!((0..1_000).all(|seed| filter.may_contain(hasher.txid_hash(&txid(seed)))));
    }

    #[test]
    fn neutral_an_empty_filter_contains_nothing() {
        let hasher = KeyHasher::default();
        let filter = TxidFilter::with_capacity(0);
        assert!(!filter.may_contain(hasher.txid_hash(&txid(1))));
    }

    #[test]
    fn derived_false_positive_rate_is_near_one_percent_at_ten_bits() {
        let hasher = KeyHasher::default();
        let mut filter = TxidFilter::with_capacity(10_000);
        for seed in 0..10_000 {
            filter.insert(hasher.txid_hash(&txid(seed)));
        }
        let false_positives = (10_000..110_000)
            .filter(|seed| filter.may_contain(hasher.txid_hash(&txid(*seed))))
            .count();
        // 10 bits and 6 probes give about 0.84 %; 2 % leaves room for the hash's luck.
        assert!(false_positives < 2_000, "{false_positives} false positives");
        let expected_words = (10_000 * FILTER_BITS_PER_TXID).div_ceil(BITS_PER_WORD);
        assert_eq!(filter.memory_bytes(), expected_words * 8);
    }
}
