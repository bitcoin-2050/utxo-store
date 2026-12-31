// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The young zone: the coins created since they last went to the pages, in RAM, and the
//! tombstones of the cold coins spent since their page was last rewritten.
//!
//! Most spends hit a young coin: 85.3 % of the coins spent by 350 recent blocks of mainnet were
//! less than 1,000 blocks old, and 32.6 % were created in the same block. A young coin is created
//! and spent in RAM, and never written to a page. This is the memory of a log-structured merge tree,
//! with one difference: a young coin leaves the zone by age, not when the zone is full, so that the
//! coins most likely to be spent stay in it.
//!
//! The zone keeps one invariant: an outpoint it holds as a young coin is never also live
//! in the pages. When a young coin replaces a cold one (a BIP30 overwrite, or an undo
//! that puts back a spent cold coin), the cold one is tombstoned first.
//!
//! Every change is logged, so that a failed block is rolled back exactly and a successful
//! one is reduced to its net change, the unit written to the journal.

use std::collections::{HashMap, HashSet};

use crate::coin_page::StoredCoin;
use crate::contract::{Coin, OutPoint};
use crate::engine::error::EngineError;
use crate::engine::hashed_key::{HashedOutPoint, KeyHasher, PassThroughState};
use crate::engine::journal_format::{UnitChange, UnitDelta};
use crate::engine::key_order::in_key_order;
use crate::engine::merge_record::MergeEffect;
use crate::engine::run_source::{RunCounts, RunSource};
use crate::sizes::size_as_u64;

/// One change to the zone, with what it replaced.
#[derive(Debug)]
enum ZoneChange {
    /// The young coin at `key` changed; `previous` is what the zone held before.
    Coin {
        key: HashedOutPoint,
        previous: Option<Coin>,
    },
    /// A cold coin was tombstoned.
    Tombstone { key: HashedOutPoint },
}

/// The changes made to the zone since a block started.
#[derive(Debug, Default)]
pub(crate) struct ChangeLog {
    changes: Vec<ZoneChange>,
}

impl ChangeLog {
    /// Forgets the changes of a block that succeeded, keeping the memory.
    pub(crate) fn clear(&mut self) {
        self.changes.clear();
    }
}

/// The keys a block touched: scratch space of [`YoungZone::net_change`].
pub(crate) type TouchedKeys = HashSet<HashedOutPoint, PassThroughState>;

/// The young coins and the tombstones, keyed by outpoints hashed once
/// (`hashed_key.rs`).
#[derive(Debug, Default)]
pub(crate) struct YoungZone {
    hasher: KeyHasher,
    coins: HashMap<HashedOutPoint, Coin, PassThroughState>,
    tombstones: HashSet<HashedOutPoint, PassThroughState>,
}

impl YoungZone {
    /// An empty zone whose keys `hasher` hashes: the hasher of the cold index too, so
    /// that a key hashed once serves both.
    pub(crate) fn with_hasher(hasher: KeyHasher) -> YoungZone {
        YoungZone {
            hasher,
            coins: HashMap::default(),
            tombstones: HashSet::default(),
        }
    }

    /// Hands over the whole zone, without a copy, as the frozen zone a sorted run is written
    /// from, and starts again empty.
    pub(crate) fn freeze(&mut self) -> FrozenZone {
        let empty = YoungZone::with_hasher(self.hasher.clone());
        FrozenZone {
            zone: std::mem::replace(self, empty),
        }
    }

    /// The young coin at `key`.
    pub(crate) fn coin(&self, key: &HashedOutPoint) -> Option<&Coin> {
        self.coins.get(key)
    }

    /// Whether the cold coin at `key` is spent.
    pub(crate) fn is_tombstoned(&self, key: &HashedOutPoint) -> bool {
        self.tombstones.contains(key)
    }

    /// Number of young coins.
    pub(crate) fn coin_count(&self) -> usize {
        self.coins.len()
    }

    /// Number of tombstones.
    pub(crate) fn tombstone_count(&self) -> usize {
        self.tombstones.len()
    }

    /// Removes and returns the young coin at `key`.
    pub(crate) fn take_coin(&mut self, key: &HashedOutPoint, log: &mut ChangeLog) -> Option<Coin> {
        let coin = self.coins.remove(key)?;
        log.changes.push(ZoneChange::Coin {
            key: *key,
            previous: Some(coin.clone()),
        });
        Some(coin)
    }

    /// Puts `coin` at `key`, replacing any young coin there.
    pub(crate) fn put_coin(&mut self, key: HashedOutPoint, coin: Coin, log: &mut ChangeLog) {
        let previous = self.coins.insert(key, coin);
        log.changes.push(ZoneChange::Coin { key, previous });
    }

    /// Puts a coin of a bulk load: nothing to roll back.
    pub(crate) fn insert_loaded(&mut self, outpoint: OutPoint, coin: Coin) {
        self.coins.insert(self.hasher.key(&outpoint), coin);
    }

    /// Records that the cold coin at `key` is spent.
    pub(crate) fn add_tombstone(&mut self, key: HashedOutPoint, log: &mut ChangeLog) {
        if self.tombstones.insert(key) {
            log.changes.push(ZoneChange::Tombstone { key });
        }
    }

    /// Undoes every change of `log`, last first, and empties it: the zone is as before
    /// the block.
    pub(crate) fn roll_back(&mut self, log: &mut ChangeLog) {
        for change in log.changes.drain(..).rev() {
            match change {
                ZoneChange::Coin { key, previous } => self.restore(key, previous),
                ZoneChange::Tombstone { key } => {
                    self.tombstones.remove(&key);
                }
            }
        }
    }

    fn restore(&mut self, key: HashedOutPoint, previous: Option<Coin>) {
        match previous {
            Some(coin) => {
                self.coins.insert(key, coin);
            }
            None => {
                self.coins.remove(&key);
            }
        }
    }

    /// The net change of `log`, in the order the coins were first touched (so the
    /// outputs of a transaction stay together): for each young coin touched, its state
    /// after the block when it differs from its state before; and the tombstones added.
    /// A coin created and spent in the same block is not in it.
    ///
    /// `touched` is scratch space kept from block to block, so that its memory is not
    /// given back and asked again at each block.
    pub(crate) fn net_change(&self, log: &ChangeLog, touched: &mut TouchedKeys) -> UnitChange<'_> {
        touched.clear();
        let mut first_touches: Vec<(HashedOutPoint, Option<&Coin>)> =
            Vec::with_capacity(log.changes.len());
        let mut change = UnitChange::default();
        for zone_change in &log.changes {
            match zone_change {
                ZoneChange::Coin { key, previous } => {
                    if touched.insert(*key) {
                        first_touches.push((*key, previous.as_ref()));
                    }
                }
                ZoneChange::Tombstone { key } => change.tombstones.push(key.outpoint),
            }
        }
        for (key, before) in first_touches {
            let after = self.coins.get(&key);
            if after == before {
                continue;
            }
            match after {
                Some(coin) => change.young_coins.push((key.outpoint, coin)),
                None => change.young_removals.push(key.outpoint),
            }
        }
        change
    }

    /// Applies a net change read back from the journal.
    ///
    /// A tombstone of a young coin spends that coin: under the runs policy, a
    /// unit applied while a frozen zone was being written tombstones the frozen coins it
    /// spends, and when that zone's run never got named (a crash before its manifest), the
    /// replay brings those coins back as young ones, from the journals before the freeze.
    /// The young coin goes; a tombstone the zone already held for its key (a cold coin it
    /// replaced) stays, and none is added for a cold coin that never was. Under the default
    /// policy, a unit never tombstones a young coin: spending one removes it.
    pub(crate) fn apply_delta(&mut self, delta: UnitDelta) {
        for outpoint in delta.young_removals {
            self.coins.remove(&self.hasher.key(&outpoint));
        }
        for outpoint in delta.tombstones {
            let key = self.hasher.key(&outpoint);
            let was_young = self.coins.remove(&key).is_some();
            if !was_young {
                self.tombstones.insert(key);
            }
        }
        for stored in delta.young_coins {
            self.coins
                .insert(self.hasher.key(&stored.outpoint), stored.coin);
        }
    }

    /// The whole zone as a net change from an empty zone, its coins borrowed and sorted
    /// (so that the outputs of a transaction share their txid): the first unit of a new
    /// journal, written without copying the coins.
    pub(crate) fn as_change(&self) -> UnitChange<'_> {
        let young_coins = self.sorted_coins().into_iter();
        UnitChange {
            young_coins: young_coins
                .map(|(outpoint, coin)| (*outpoint, coin))
                .collect(),
            young_removals: Vec::new(),
            tombstones: self.sorted_tombstones(),
        }
    }

    /// The young coins created at or below `height`, sorted: those old enough to go to
    /// the pages.
    pub(crate) fn coins_created_at_or_below(&self, height: u32) -> Vec<StoredCoin> {
        let entries = self.coins.iter().map(|(key, coin)| (&key.outpoint, coin));
        let old_enough = entries.filter(|(_, coin)| coin.height <= height);
        in_key_order(old_enough, |(outpoint, _)| outpoint)
            .into_iter()
            .map(|(outpoint, coin)| StoredCoin {
                outpoint: *outpoint,
                coin: coin.clone(),
            })
            .collect()
    }

    /// Every tombstone, sorted.
    pub(crate) fn sorted_tombstones(&self) -> Vec<OutPoint> {
        self.sorted_tombstones_among(|_| true)
    }

    /// The tombstones that `is_wanted` admits, sorted.
    pub(crate) fn sorted_tombstones_among(
        &self,
        is_wanted: impl Fn(&OutPoint) -> bool,
    ) -> Vec<OutPoint> {
        let outpoints = self.tombstones.iter().map(|key| &key.outpoint);
        let wanted = outpoints.filter(|outpoint| is_wanted(outpoint));
        let sorted = in_key_order(wanted, |outpoint| *outpoint);
        sorted.into_iter().copied().collect()
    }

    /// Every young coin, sorted by outpoint.
    pub(crate) fn sorted_coins(&self) -> Vec<(&OutPoint, &Coin)> {
        self.sorted_coins_among(|_| true)
    }

    /// The young coins that `is_wanted` admits, sorted by outpoint.
    pub(crate) fn sorted_coins_among(
        &self,
        is_wanted: impl Fn(&OutPoint) -> bool,
    ) -> Vec<(&OutPoint, &Coin)> {
        let entries = self.coins.iter().map(|(key, coin)| (&key.outpoint, coin));
        let wanted = entries.filter(|(outpoint, _)| is_wanted(outpoint));
        in_key_order(wanted, |(outpoint, _)| outpoint)
    }

    /// What installing a merge does to the zone as it is now. The merge was written from
    /// the zone at the start of its round: a migrated coin still here, unchanged, leaves
    /// the zone; one that a block spent or replaced since keeps no live copy in the pages,
    /// so its copy in the new segment gets a tombstone. The tombstones the merge used go.
    ///
    /// # Errors
    ///
    /// [`EngineError::InconsistentMerge`] when a used tombstone is not here: the merge
    /// would drop a cold coin the set still holds.
    pub(crate) fn merge_effect_of(
        &self,
        migrants: &[StoredCoin],
        used_tombstones: &[OutPoint],
    ) -> Result<MergeEffect, EngineError> {
        let mut effect = MergeEffect::default();
        for migrant in migrants {
            let key = self.hasher.key(&migrant.outpoint);
            let is_unchanged = self.coins.get(&key) == Some(&migrant.coin);
            if is_unchanged {
                effect.young_removals.push(migrant.outpoint);
            } else {
                effect.tombstone_additions.push(migrant.outpoint);
            }
        }
        for outpoint in used_tombstones {
            if !self.tombstones.contains(&self.hasher.key(outpoint)) {
                return Err(EngineError::InconsistentMerge {
                    outpoint: *outpoint,
                });
            }
        }
        effect.tombstone_removals = used_tombstones.to_vec();
        Ok(effect)
    }

    /// Applies a merge's effect: at its install, and when its record is replayed.
    pub(crate) fn apply_merge_effect(&mut self, effect: &MergeEffect) {
        for outpoint in &effect.young_removals {
            self.coins.remove(&self.hasher.key(outpoint));
        }
        for outpoint in &effect.tombstone_removals {
            self.tombstones.remove(&self.hasher.key(outpoint));
        }
        for outpoint in &effect.tombstone_additions {
            self.tombstones.insert(self.hasher.key(outpoint));
        }
    }
}

/// A young zone frozen at a unit, read by the block's thread until the sorted run
/// written from it is installed, read by the maintenance thread to write that run.
#[derive(Debug)]
pub(crate) struct FrozenZone {
    zone: YoungZone,
}

impl FrozenZone {
    /// The coin the frozen zone holds at `key`.
    pub(crate) fn coin(&self, key: &HashedOutPoint) -> Option<&Coin> {
        self.zone.coin(key)
    }

    /// Whether the frozen zone holds a tombstone at `key`.
    pub(crate) fn is_tombstoned(&self, key: &HashedOutPoint) -> bool {
        self.zone.is_tombstoned(key)
    }

    /// The zone as it was.
    pub(crate) fn as_young(&self) -> &YoungZone {
        &self.zone
    }
}

/// A frozen zone is written as a run of its coins and its tombstones.
impl RunSource for FrozenZone {
    fn for_each_coin<'source>(
        &'source self,
        visit: &mut dyn FnMut(&'source OutPoint, &'source Coin),
    ) {
        for (key, coin) in &self.zone.coins {
            visit(&key.outpoint, coin);
        }
    }

    fn for_each_deletion<'source>(&'source self, visit: &mut dyn FnMut(&'source OutPoint)) {
        for key in &self.zone.tombstones {
            visit(&key.outpoint);
        }
    }

    fn counts(&self) -> RunCounts {
        RunCounts {
            coins: size_as_u64(self.zone.coin_count()),
            deletions: size_as_u64(self.zone.tombstone_count()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outpoint(seed: u8) -> OutPoint {
        OutPoint {
            txid: [seed; 32],
            output_index: 0,
        }
    }

    fn key(zone: &YoungZone, seed: u8) -> HashedOutPoint {
        zone.hasher.key(&outpoint(seed))
    }

    fn coin(amount_sats: u64) -> Coin {
        Coin {
            height: 7,
            is_coinbase: false,
            amount_sats,
            script_pubkey: vec![0x51].into(),
        }
    }

    #[test]
    fn passing_net_change_keeps_only_what_changed() {
        let mut zone = YoungZone::default();
        let mut setup = ChangeLog::default();
        zone.put_coin(key(&zone, 1), coin(1), &mut setup);
        let mut log = ChangeLog::default();
        zone.put_coin(key(&zone, 2), coin(2), &mut log);
        zone.put_coin(key(&zone, 3), coin(3), &mut log);
        assert_eq!(zone.take_coin(&key(&zone, 3), &mut log), Some(coin(3)));
        assert_eq!(zone.take_coin(&key(&zone, 1), &mut log), Some(coin(1)));
        zone.add_tombstone(key(&zone, 9), &mut log);
        let mut touched = TouchedKeys::default();
        let change = zone.net_change(&log, &mut touched);
        assert_eq!(change.young_coins, vec![(outpoint(2), &coin(2))]);
        assert_eq!(change.young_removals, vec![outpoint(1)]);
        assert_eq!(change.tombstones, vec![outpoint(9)]);
    }

    #[test]
    fn inverse_roll_back_restores_the_zone_exactly() {
        let mut zone = YoungZone::default();
        let mut setup = ChangeLog::default();
        zone.put_coin(key(&zone, 1), coin(1), &mut setup);
        let mut log = ChangeLog::default();
        zone.put_coin(key(&zone, 1), coin(10), &mut log);
        zone.put_coin(key(&zone, 2), coin(2), &mut log);
        zone.add_tombstone(key(&zone, 3), &mut log);
        zone.roll_back(&mut log);
        assert_eq!(zone.coin(&key(&zone, 1)), Some(&coin(1)));
        assert_eq!(zone.coin(&key(&zone, 2)), None);
        assert!(!zone.is_tombstoned(&key(&zone, 3)));
    }

    #[test]
    fn neutral_applying_a_delta_twice_changes_nothing_more() {
        let mut zone = YoungZone::default();
        let delta = UnitDelta {
            young_coins: vec![StoredCoin {
                outpoint: outpoint(4),
                coin: coin(4),
            }],
            young_removals: vec![outpoint(5)],
            tombstones: vec![outpoint(6)],
        };
        zone.apply_delta(delta.clone());
        zone.apply_delta(delta);
        assert_eq!(zone.coin_count(), 1);
        assert_eq!(zone.tombstone_count(), 1);
    }

    /// A delta that holds coins `created` and tombstones `spent`, by seed.
    fn delta_of(created: &[u8], spent: &[u8]) -> UnitDelta {
        UnitDelta {
            young_coins: created
                .iter()
                .map(|seed| StoredCoin {
                    outpoint: outpoint(*seed),
                    coin: coin(u64::from(*seed)),
                })
                .collect(),
            young_removals: Vec::new(),
            tombstones: spent.iter().map(|seed| outpoint(*seed)).collect(),
        }
    }

    /// A merge that used a tombstone the zone does not hold dropped a coin nobody spent.
    #[test]
    fn breaking_a_merge_that_used_an_unknown_tombstone_is_refused() {
        let mut zone = YoungZone::default();
        zone.apply_delta(delta_of(&[], &[1]));

        assert_eq!(
            zone.merge_effect_of(&[], &[outpoint(1)])
                .map(|effect| effect.tombstone_removals)
                .ok(),
            Some(vec![outpoint(1)])
        );
        assert!(matches!(
            zone.merge_effect_of(&[], &[outpoint(1), outpoint(2)]),
            Err(EngineError::InconsistentMerge { outpoint: unknown }) if unknown == outpoint(2)
        ));
    }

    /// A unit applied over a frozen zone tombstones the frozen coin it spends;
    /// replayed after the frozen zone's run was lost, that coin is young again, and the
    /// tombstone spends it without leaving a tombstone of a cold coin that never was.
    #[test]
    fn inverse_a_replayed_tombstone_spends_the_young_coin_of_its_key() {
        let mut zone = YoungZone::default();
        zone.apply_delta(delta_of(&[1], &[]));

        zone.apply_delta(delta_of(&[], &[1]));

        assert_eq!(zone.coin_count(), 0);
        assert_eq!(zone.tombstone_count(), 0);
    }

    /// A young coin that replaced a cold one keeps the cold one's tombstone when it is
    /// spent in turn: both stay spent.
    #[test]
    fn neutral_a_replayed_tombstone_keeps_the_tombstone_of_a_replaced_coin() {
        let mut zone = YoungZone::default();
        zone.apply_delta(delta_of(&[1], &[1]));

        zone.apply_delta(delta_of(&[], &[1]));

        assert_eq!(zone.coin_count(), 0);
        assert!(zone.is_tombstoned(&key(&zone, 1)));
    }

    #[test]
    fn derived_the_zone_as_a_change_rebuilds_the_same_zone() {
        let mut zone = YoungZone::default();
        let mut log = ChangeLog::default();
        zone.put_coin(key(&zone, 1), coin(1), &mut log);
        zone.add_tombstone(key(&zone, 2), &mut log);
        let change = zone.as_change();
        let delta = UnitDelta {
            young_coins: change
                .young_coins
                .iter()
                .map(|(outpoint, coin)| StoredCoin {
                    outpoint: *outpoint,
                    coin: (*coin).clone(),
                })
                .collect(),
            young_removals: change.young_removals.clone(),
            tombstones: change.tombstones.clone(),
        };
        let mut rebuilt = YoungZone::default();
        rebuilt.apply_delta(delta);
        assert_eq!(rebuilt.sorted_coins(), zone.sorted_coins());
        assert_eq!(rebuilt.sorted_tombstones(), zone.sorted_tombstones());
    }
}
