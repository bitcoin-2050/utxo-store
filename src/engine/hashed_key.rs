// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Outpoints hashed once per use: the young zone's maps, its tombstones and the txid
//! filters all read the same hash, instead of each hashing the 36 bytes again.
//!
//! Hashing every outpoint again in each map would be a large share of the time a block takes. The
//! txid is hashed with the standard library's keyed hash (`RandomState`, a secret per engine):
//! nobody can grind txids into one bucket or one set of filter bits. The output index is then mixed
//! in (`bit_mixer.rs`), so that the outputs of one transaction spread too.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, BuildHasherDefault, Hash, Hasher};

use crate::contract::OutPoint;
use crate::engine::bit_mixer::finalize;

/// An odd constant that spreads the output index before the finalizer (the 64-bit golden
/// ratio).
const INDEX_SPREAD: u64 = 0x9e37_79b9_7f4a_7c15;

/// The secret hash of one engine.
#[derive(Debug, Clone, Default)]
pub(crate) struct KeyHasher {
    random_state: RandomState,
}

/// An outpoint and its hashes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HashedOutPoint {
    pub(crate) outpoint: OutPoint,
    /// The keyed hash of the txid alone: what the txid filters read.
    pub(crate) txid_hash: u64,
    /// The hash of the whole outpoint: what the maps read.
    hash: u64,
}

impl PartialEq for HashedOutPoint {
    fn eq(&self, other: &HashedOutPoint) -> bool {
        self.outpoint == other.outpoint
    }
}

impl Eq for HashedOutPoint {}

impl Hash for HashedOutPoint {
    fn hash<State: Hasher>(&self, state: &mut State) {
        state.write_u64(self.hash);
    }
}

impl HashedOutPoint {
    /// The hash of the whole outpoint: what the deletion lists' filters read.
    pub(crate) fn outpoint_hash(&self) -> u64 {
        self.hash
    }

    /// `outpoint` with its hashes, its txid's keyed hash already known (outputs of one
    /// transaction share it).
    pub(crate) fn with_txid_hash(outpoint: &OutPoint, txid_hash: u64) -> HashedOutPoint {
        let index_spread = u64::from(outpoint.output_index).wrapping_mul(INDEX_SPREAD);
        HashedOutPoint {
            outpoint: *outpoint,
            txid_hash,
            hash: finalize(txid_hash ^ index_spread),
        }
    }
}

impl KeyHasher {
    /// The keyed hash of a txid.
    pub(crate) fn txid_hash(&self, txid: &[u8; 32]) -> u64 {
        self.random_state.hash_one(txid)
    }

    /// `outpoint` with its hashes.
    pub(crate) fn key(&self, outpoint: &OutPoint) -> HashedOutPoint {
        let txid_hash = self.txid_hash(&outpoint.txid);
        HashedOutPoint::with_txid_hash(outpoint, txid_hash)
    }
}

/// The txid hash of the last transaction whose outputs were keyed: its outputs share it.
#[derive(Default)]
pub(crate) struct TxidHashes {
    last: Option<([u8; 32], u64)>,
}

impl TxidHashes {
    pub(crate) fn key(&mut self, hasher: &KeyHasher, outpoint: &OutPoint) -> HashedOutPoint {
        let txid_hash = match self.last {
            Some((txid, txid_hash)) if txid == outpoint.txid => txid_hash,
            _ => {
                let txid_hash = hasher.txid_hash(&outpoint.txid);
                self.last = Some((outpoint.txid, txid_hash));
                txid_hash
            }
        };
        HashedOutPoint::with_txid_hash(outpoint, txid_hash)
    }
}

/// A hasher that passes on the hash a `HashedOutPoint` carries.
#[derive(Debug, Default)]
pub(crate) struct PassThroughHasher {
    hash: u64,
}

impl Hasher for PassThroughHasher {
    fn finish(&self) -> u64 {
        self.hash
    }

    fn write_u64(&mut self, value: u64) {
        self.hash = value;
    }

    /// Only `write_u64` is ever called (by `HashedOutPoint`); any other key is folded
    /// in, byte by byte, so that the map stays correct, only slower.
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.hash = finalize(self.hash ^ u64::from(*byte));
        }
    }
}

/// Builds the pass-through hasher of the young zone's maps.
pub(crate) type PassThroughState = BuildHasherDefault<PassThroughHasher>;

#[cfg(test)]
mod tests {
    use super::*;

    fn outpoint(output_index: u32) -> OutPoint {
        OutPoint {
            txid: [7; 32],
            output_index,
        }
    }

    #[test]
    fn neutral_the_same_outpoint_always_has_the_same_key() {
        let key_hasher = KeyHasher::default();
        assert_eq!(
            key_hasher.key(&outpoint(1)).hash,
            key_hasher.key(&outpoint(1)).hash
        );
        let txid_hash = key_hasher.txid_hash(&[7; 32]);
        assert_eq!(
            HashedOutPoint::with_txid_hash(&outpoint(1), txid_hash).hash,
            key_hasher.key(&outpoint(1)).hash
        );
    }

    #[test]
    fn derived_outputs_of_one_transaction_get_different_hashes() {
        let key_hasher = KeyHasher::default();
        let distinct_hashes: std::collections::HashSet<u64> = (0..1_000)
            .map(|index| key_hasher.key(&outpoint(index)).hash)
            .collect();
        assert_eq!(distinct_hashes.len(), 1_000);
    }

    #[test]
    fn derived_two_engines_hash_the_same_txid_differently() {
        let first = KeyHasher::default().txid_hash(&[7; 32]);
        let second = KeyHasher::default().txid_hash(&[7; 32]);
        assert_ne!(first, second);
    }

    /// Two outpoints of one hash are still two: the maps would take the coin of one for the other's.
    #[test]
    fn breaking_two_outpoints_of_the_same_hash_are_not_one() {
        let first = KeyHasher::default().key(&outpoint(1));
        let second = HashedOutPoint {
            outpoint: outpoint(2),
            ..first
        };
        assert_eq!(first.outpoint_hash(), second.outpoint_hash());
        assert_ne!(first, second);
        assert_eq!(first, first);
    }

    /// The maps read the hash that the key carries, and make none of their own.
    #[test]
    fn neutral_the_maps_read_the_hash_of_the_key_as_it_is() {
        let key = KeyHasher::default().key(&outpoint(1));
        assert_eq!(PassThroughState::default().hash_one(key), key.hash);
        assert_eq!(key.outpoint_hash(), key.hash);
    }

    /// The first outputs of a thousand transactions: their index is zero, the txid alone tells them
    /// apart.
    #[test]
    fn derived_first_outputs_of_different_transactions_get_different_hashes() {
        let key_hasher = KeyHasher::default();
        let distinct_hashes: std::collections::HashSet<u64> = (0..1_000_u16)
            .map(|number| {
                let mut first_output = outpoint(0);
                first_output.txid[..2].copy_from_slice(&number.to_le_bytes());
                key_hasher.key(&first_output).hash
            })
            .collect();
        assert_eq!(distinct_hashes.len(), 1_000);
    }

    /// The hash kept from the last output is that of its transaction only.
    #[test]
    fn inverse_keys_made_one_after_the_other_are_those_made_apart() {
        let key_hasher = KeyHasher::default();
        let mut txid_hashes = TxidHashes::default();
        let of_another = OutPoint {
            txid: [8; 32],
            output_index: 1,
        };
        for asked in [outpoint(0), outpoint(1), of_another, outpoint(0)] {
            let key = txid_hashes.key(&key_hasher, &asked);
            assert_eq!(key.hash, key_hasher.key(&asked).hash, "{asked}");
        }
    }

    /// No map of the engine asks for it: one that would still tells its keys apart.
    #[test]
    fn neutral_a_key_of_bytes_is_hashed_whole() {
        let hash_of = |bytes: &[u8]| {
            let mut hasher = PassThroughHasher::default();
            hasher.write(bytes);
            hasher.finish()
        };
        assert_ne!(hash_of(&[1, 2]), hash_of(&[2, 1]));
        assert_ne!(hash_of(&[1, 2]), hash_of(&[1, 3]));
    }
}
