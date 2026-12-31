// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The sorted walk that merges a segment's cold coins with young coins and drops the
//! tombstoned ones: what a compaction writes, and what a full walk of the set visits.
//!
//! The three inputs are sorted by key. A cold coin is dropped when a tombstone names it;
//! a young coin with the key of a cold coin is only allowed when that cold coin is
//! tombstoned (the young zone's invariant); a tombstone that names no cold coin means
//! the state is inconsistent. Each of these is checked, never assumed.

use std::cmp::Ordering;

use crate::coin_page::{RawCoin, StoredCoin};
use crate::contract::OutPoint;
use crate::engine::error::EngineError;

/// An item of a walk: a coin, decoded or as stored, known by its outpoint.
pub(crate) trait Keyed {
    /// The coin's outpoint.
    fn outpoint(&self) -> OutPoint;
}

impl Keyed for StoredCoin {
    fn outpoint(&self) -> OutPoint {
        self.outpoint
    }
}

impl Keyed for RawCoin<'_> {
    fn outpoint(&self) -> OutPoint {
        self.outpoint
    }
}

/// What a walk used up.
#[derive(Debug, Default)]
pub(crate) struct WalkOutcome {
    /// Tombstones matched with their cold coin.
    pub(crate) used_tombstones: Vec<OutPoint>,
}

/// What becomes of a cold coin in a walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColdFate {
    /// It stays: the caller emits it.
    Kept,
    /// A tombstone names it: it goes.
    Dropped,
}

/// A walk taken one cold coin at a time, so that the cold coins can come page by page
/// from a file read in spans, never whole: the young coins and the tombstones are
/// held, the cold coins are not.
pub(crate) struct MergeWalk<'tombstones, Young: Keyed> {
    young_coins: std::iter::Peekable<std::vec::IntoIter<Young>>,
    pending_tombstones: std::iter::Peekable<std::slice::Iter<'tombstones, OutPoint>>,
    outcome: WalkOutcome,
}

impl<'tombstones, Young: Keyed> MergeWalk<'tombstones, Young> {
    /// A walk of `young` and `tombstones`, both sorted, over cold coins to come.
    pub(crate) fn new(young: Vec<Young>, tombstones: &'tombstones [OutPoint]) -> Self {
        MergeWalk {
            young_coins: young.into_iter().peekable(),
            pending_tombstones: tombstones.iter().peekable(),
            outcome: WalkOutcome::default(),
        }
    }

    /// Gives `emit` the young coins before `cold_outpoint`, the next cold coin's.
    pub(crate) fn emit_young_before(
        &mut self,
        cold_outpoint: &OutPoint,
        mut emit: impl FnMut(Young) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        while let Some(young_coin) = self
            .young_coins
            .next_if(|waiting| waiting.outpoint() < *cold_outpoint)
        {
            emit(young_coin)?;
        }
        Ok(())
    }

    /// What becomes of the next cold coin, at `cold_outpoint`: dropped when a tombstone
    /// names it, else kept. A young coin of the same key is allowed only over a
    /// tombstoned cold coin.
    ///
    /// # Errors
    ///
    /// [`EngineError::InconsistentMerge`]: a tombstone names no cold coin, or a young
    /// coin shadows a live one.
    pub(crate) fn take_cold(&mut self, cold_outpoint: &OutPoint) -> Result<ColdFate, EngineError> {
        let is_tombstoned = take_tombstone(&mut self.pending_tombstones, cold_outpoint)?;
        let young_has_key = self
            .young_coins
            .peek()
            .is_some_and(|waiting| waiting.outpoint() == *cold_outpoint);
        if young_has_key && !is_tombstoned {
            return Err(EngineError::InconsistentMerge {
                outpoint: *cold_outpoint,
            });
        }
        if is_tombstoned {
            self.outcome.used_tombstones.push(*cold_outpoint);
            return Ok(ColdFate::Dropped);
        }
        Ok(ColdFate::Kept)
    }

    /// Gives `emit` the young coins after the last cold coin, and ends the walk.
    ///
    /// # Errors
    ///
    /// [`EngineError::InconsistentMerge`]: a tombstone was left that named no cold coin.
    pub(crate) fn finish(
        mut self,
        mut emit: impl FnMut(Young) -> Result<(), EngineError>,
    ) -> Result<WalkOutcome, EngineError> {
        for young_coin in self.young_coins {
            emit(young_coin)?;
        }
        if let Some(orphan) = self.pending_tombstones.next() {
            return Err(EngineError::InconsistentMerge { outpoint: *orphan });
        }
        Ok(self.outcome)
    }
}

/// Whether the next tombstone names `outpoint`; a tombstone before it names no coin.
fn take_tombstone(
    pending: &mut std::iter::Peekable<std::slice::Iter<'_, OutPoint>>,
    outpoint: &OutPoint,
) -> Result<bool, EngineError> {
    let Some(next_tombstone) = pending.peek() else {
        return Ok(false);
    };
    match (*next_tombstone).cmp(outpoint) {
        Ordering::Less => Err(EngineError::InconsistentMerge {
            outpoint: **next_tombstone,
        }),
        Ordering::Equal => {
            pending.next();
            Ok(true)
        }
        Ordering::Greater => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::Coin;

    /// Walks `cold`, `young` and `tombstones`, all sorted, and gives every live coin to
    /// `emit`, in key order.
    fn merge_walk<Item: Keyed>(
        cold: Vec<Item>,
        young: Vec<Item>,
        tombstones: &[OutPoint],
        mut emit: impl FnMut(Item) -> Result<(), EngineError>,
    ) -> Result<WalkOutcome, EngineError> {
        let mut walk = MergeWalk::new(young, tombstones);
        for cold_coin in cold {
            let cold_outpoint = cold_coin.outpoint();
            walk.emit_young_before(&cold_outpoint, &mut emit)?;
            match walk.take_cold(&cold_outpoint)? {
                ColdFate::Kept => emit(cold_coin)?,
                ColdFate::Dropped => {}
            }
        }
        walk.finish(emit)
    }

    fn stored(seed: u8) -> StoredCoin {
        StoredCoin {
            outpoint: OutPoint {
                txid: [seed; 32],
                output_index: 0,
            },
            coin: Coin {
                height: u32::from(seed),
                is_coinbase: false,
                amount_sats: u64::from(seed),
                script_pubkey: vec![0x51].into(),
            },
        }
    }

    fn walk(
        cold: &[u8],
        young: &[u8],
        tombstones: &[u8],
    ) -> Result<(Vec<u8>, WalkOutcome), EngineError> {
        let mut emitted = Vec::new();
        let tombstone_outpoints: Vec<OutPoint> = tombstones
            .iter()
            .map(|seed| stored(*seed).outpoint)
            .collect();
        let outcome = merge_walk(
            cold.iter().map(|seed| stored(*seed)).collect(),
            young.iter().map(|seed| stored(*seed)).collect(),
            &tombstone_outpoints,
            |coin| {
                emitted.push(coin.outpoint.txid[0]);
                Ok(())
            },
        )?;
        Ok((emitted, outcome))
    }

    #[test]
    fn passing_walk_merges_in_key_order_and_drops_tombstoned_coins() {
        let (emitted, outcome) = walk(&[1, 3, 5], &[2, 6], &[3]).unwrap();
        assert_eq!(emitted, vec![1, 2, 5, 6]);
        assert_eq!(outcome.used_tombstones, vec![stored(3).outpoint]);
    }

    #[test]
    fn breaking_orphan_tombstone_and_shadowed_live_coin_are_refused() {
        let orphan = walk(&[1, 5], &[], &[3]).err();
        assert_eq!(
            orphan,
            Some(EngineError::InconsistentMerge {
                outpoint: stored(3).outpoint
            })
        );
        let shadowed = walk(&[4], &[4], &[]).err();
        assert_eq!(
            shadowed,
            Some(EngineError::InconsistentMerge {
                outpoint: stored(4).outpoint
            })
        );
    }

    #[test]
    fn inverse_young_coin_replaces_its_tombstoned_cold_twin() {
        let (emitted, outcome) = walk(&[4], &[4], &[4]).unwrap();
        assert_eq!(emitted, vec![4]);
        assert_eq!(outcome.used_tombstones.len(), 1);
    }
}
