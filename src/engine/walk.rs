// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The whole set in key order: every segment merged, on the fly, with the runs and the zones
//! above it in its range, the deleted coins left out. A segment's range is gone through in parts
//! that bound the runs' entries decoded at once (`run_cuts.rs`): the fingerprint of a state of
//! one segment under large runs decoded them all at once. What the fingerprint of the set and the
//! census of a table rebuild are computed on, through a snapshot of the engine that another
//! thread may walk while the engine goes on ([`CoinWalkSnapshot`]).

use std::ops::{ControlFlow, RangeBounds};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::coin_page::{StoredCoin, decode_coin_page_into};
use crate::contract::{Coin, OutPoint};
use crate::engine::coin_set::CoinSet;
use crate::engine::cold::ColdSegment;
use crate::engine::error::EngineError;
use crate::engine::journal_format::UnitCommit;
use crate::engine::key::coin_key;
use crate::engine::merge::{page_groups_of, spans_of};
use crate::engine::merge_walk::{ColdFate, Keyed, MergeWalk};
use crate::engine::read_only_store::ReadOnlyStore;
use crate::engine::run_cuts::ranges_bounded_by_runs;
use crate::engine::run_layers::{
    FileReader, KeyRange, LayerEntries, PagedFile, ResolvedInputs, pages_meeting, resolve_layers,
    run_layer, runs_to_absorb,
};
use crate::engine::segment_file::{SegmentFiles, segment_file_name};
use crate::engine::sorted_run::SortedRun;
use crate::engine::store::PageStore;
use crate::engine::young::{FrozenZone, YoungZone};
use crate::in_order::{at_the_same_time, make_on_threads, threads_worth};
use crate::page_record::ContentKind;
use crate::script_table::ScriptTable;

/// The bytes of pages that a thread decodes at once, about: some two thousand coins.
const WALKED_PART_BYTES: u64 = 128 << 10;
/// The part a thread decodes, and the two it may have ready before the walk takes them.
const PARTS_KEPT_BY_A_THREAD: u64 = 3;
/// The layers above the runs in a walk: the frozen zone and the young zone.
const ZONE_LAYER_COUNT: usize = 2;

/// A coin where it is held, and its outpoint.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CoinAt<'set> {
    outpoint: &'set OutPoint,
    coin: &'set Coin,
}

/// An entry of a zone, from which a walk borrows a coin.
trait HeldCoin: Sync {
    fn borrowed(&self) -> CoinAt<'_>;
}

impl HeldCoin for CoinAt<'_> {
    fn borrowed(&self) -> CoinAt<'_> {
        *self
    }
}

impl HeldCoin for StoredCoin {
    fn borrowed(&self) -> CoinAt<'_> {
        CoinAt {
            outpoint: &self.outpoint,
            coin: &self.coin,
        }
    }
}

impl Keyed for CoinAt<'_> {
    fn outpoint(&self) -> OutPoint {
        *self.outpoint
    }
}

/// A set to go through: its pages, and what its zones hold above them, in key order.
struct WalkedSet<'set, Held> {
    segments: &'set [Arc<ColdSegment>],
    runs: &'set [Arc<SortedRun>],
    files: &'set SegmentFiles,
    /// The frozen zone, then the young one.
    zones: [&'set LayerEntries<Held>; ZONE_LAYER_COUNT],
    /// The bytes of a segment read at once (the engine's `merge_span_bytes`).
    read_span_bytes: u64,
}

impl<Held: HeldCoin> WalkedSet<'_, Held> {
    /// Gives every coin in `range` to `visit`, in key order, on the calling thread: the pages of a range of
    /// many are read and decoded ahead by other threads. Returns the number of coins visited.
    fn for_each_coin(
        &self,
        range: &KeyRange,
        mut visit: impl FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<u64, EngineError> {
        let mut visited = 0_u64;
        let mut count_and_visit = |outpoint: &OutPoint, coin: &Coin| {
            visited += 1;
            visit(outpoint, coin)
        };
        let thread_count = self.decoding_threads(range);
        if thread_count == 0 {
            self.for_each_coin_in(range, &mut count_and_visit)?;
            return Ok(visited);
        }
        let ranges = self.ranges_of_pages(range);
        let mut next_range = ranges.iter();
        let emptied = Mutex::new(Vec::new());
        let decode_part = |part: &KeyRange| {
            let mut coins: Vec<StoredCoin> = lock(&emptied).pop().unwrap_or_default();
            self.for_each_coin_in(part, &mut |outpoint, coin| {
                coins.push(StoredCoin {
                    outpoint: *outpoint,
                    coin: coin.clone(),
                });
                Ok(())
            })?;
            Ok(coins)
        };
        let mut stopped = None;
        let _walked = make_on_threads(
            thread_count,
            &mut || next_range.next(),
            &decode_part,
            &mut |mut coins| {
                for stored in coins.drain(..) {
                    if let Err(error) = count_and_visit(&stored.outpoint, &stored.coin) {
                        stopped = Some(error);
                        return ControlFlow::Break(());
                    }
                }
                lock(&emptied).push(coins);
                ControlFlow::Continue(())
            },
        )?;
        stopped.map_or(Ok(visited), Err)
    }

    /// The segments that may hold keys of `range`, each with its own keys.
    fn segments_meeting(
        &self,
        range: &KeyRange,
    ) -> impl Iterator<Item = (&Arc<ColdSegment>, KeyRange)> {
        let segments = self.segments.iter().enumerate();
        let with_ranges = segments
            .map(|(position, segment)| (segment, KeyRange::of_segment(self.segments, position)));
        with_ranges.filter(|(_, segment_range)| segment_range.shared_with(range).is_some())
    }

    /// The threads that decode the pages of `range` ahead: as many as may hold their parts in the memory of
    /// one read. None for a range of one part.
    fn decoding_threads(&self, range: &KeyRange) -> usize {
        let mut page_bytes = 0_u64;
        for (segment, segment_range) in self.segments_meeting(range) {
            let pages = pages_meeting(&segment.directory, &segment_range, range);
            let bytes = pages.map(|pages| {
                let bytes = segment.directory.bytes_of(*pages.start()..pages.end() + 1);
                bytes.end - bytes.start
            });
            page_bytes = page_bytes.saturating_add(bytes.unwrap_or(0));
        }
        let part_count = usize::try_from(page_bytes.div_ceil(WALKED_PART_BYTES));
        let allowed = self.read_span_bytes / (WALKED_PART_BYTES * PARTS_KEPT_BY_A_THREAD);
        threads_worth(part_count.unwrap_or(usize::MAX))
            .min(usize::try_from(allowed).unwrap_or(usize::MAX))
    }

    /// `range` cut where a page starts, a part's worth of pages in each piece.
    fn ranges_of_pages(&self, range: &KeyRange) -> Vec<KeyRange> {
        let mut ranges = Vec::new();
        for (segment, segment_range) in self.segments_meeting(range) {
            let spans = spans_of(segment, &segment_range, WALKED_PART_BYTES).into_iter();
            ranges.extend(spans.filter_map(|span| span.range.shared_with(range)));
        }
        ranges
    }

    /// Gives `emit` every coin in `range`, in key order: in each segment's range, the runs it has not
    /// absorbed, then the frozen zone, then the young zone, resolved newest first, merged with its coins,
    /// read a span at a time and decoded a page at a time.
    fn for_each_coin_in(
        &self,
        range: &KeyRange,
        emit: &mut impl FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        for (segment, segment_range) in self.segments_meeting(range) {
            let Some(shared_range) = segment_range.shared_with(range) else {
                continue;
            };
            let runs = runs_to_absorb(self.runs, segment.merged_through_run);
            let parts = ranges_bounded_by_runs(&runs, &shared_range, self.read_span_bytes);
            for part in parts {
                // The runs' entries of one part only, which `run_cuts.rs` bounds, are decoded at once.
                let run_layers = self.decoded_runs(&runs, &part)?;
                let inputs = self.layers_resolved_in(&run_layers, &part)?;
                let walked = WalkedPart {
                    segment,
                    segment_range: &segment_range,
                    part: &part,
                };
                self.walk_segment_part(&walked, inputs, emit)?;
            }
        }
        Ok(())
    }

    fn decoded_runs(
        &self,
        runs: &[Arc<SortedRun>],
        part: &KeyRange,
    ) -> Result<Vec<LayerEntries>, EngineError> {
        let layers = runs
            .iter()
            .map(|run| run_layer(FileReader::Open(self.files), run, part));
        layers.collect()
    }

    /// What `run_layers`, then the frozen zone, then the young zone say in `part`, resolved.
    fn layers_resolved_in<'part>(
        &'part self,
        run_layers: &'part [LayerEntries],
        part: &KeyRange,
    ) -> Result<ResolvedInputs<CoinAt<'part>>, EngineError> {
        let mut layers = Vec::with_capacity(run_layers.len().saturating_add(ZONE_LAYER_COUNT));
        layers.extend(run_layers.iter().map(|layer| layer_in_range(layer, part)));
        layers.extend(self.zones.map(|zone| layer_in_range(zone, part)));
        resolve_layers(layers)
    }

    /// Gives `emit` the live coins of a part of a segment's range: the segment's pages
    /// that meet the part read a span at a time and decoded a page at a time, its coins
    /// outside the part left to the part they belong to, merged with `inputs`, the
    /// layers' coins and tombstones above them in the part. The segment's file is never
    /// held whole, nor its coins.
    fn walk_segment_part(
        &self,
        walked: &WalkedPart<'_>,
        inputs: ResolvedInputs<CoinAt<'_>>,
        emit: &mut impl FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let WalkedPart {
            segment,
            segment_range,
            part,
        } = *walked;
        let is_untouched = inputs.migrants.is_empty() && inputs.tombstones.is_empty();
        let mut walk = MergeWalk::new(inputs.migrants, &inputs.tombstones);
        let mut emit_above = |above: CoinAt<'_>| emit(above.outpoint, above.coin);
        let Some(part_pages) = pages_meeting(&segment.directory, segment_range, part) else {
            walk.finish(emit_above)?;
            return Ok(());
        };
        let file = PagedFile {
            reader: FileReader::Open(self.files),
            file_name: segment_file_name(segment.number),
            number: segment.number,
            directory: &segment.directory,
            kind: ContentKind::CoinPage,
        };
        let mut page_coins = Vec::new();
        let part_pages = *part_pages.start()..part_pages.end() + 1;
        for pages in page_groups_of(segment, part_pages, self.read_span_bytes) {
            file.for_each_page(pages, |page_position, content| {
                decode_coin_page_into(content, &segment.table, &mut page_coins).map_err(
                    |error| EngineError::PageContent {
                        number: segment.number,
                        page_position,
                        error,
                    },
                )?;
                for cold in entries_in_range(&page_coins, part, |cold| cold.outpoint) {
                    if is_untouched {
                        emit_above(cold.borrowed())?;
                        continue;
                    }
                    walk.emit_young_before(&cold.outpoint, &mut emit_above)?;
                    if walk.take_cold(&cold.outpoint)? == ColdFate::Kept {
                        emit_above(cold.borrowed())?;
                    }
                }
                Ok(())
            })?;
        }
        walk.finish(emit_above)?;
        Ok(())
    }
}

/// A part of a segment's range a walk goes through.
#[derive(Clone, Copy)]
struct WalkedPart<'walk> {
    segment: &'walk ColdSegment,
    segment_range: &'walk KeyRange,
    part: &'walk KeyRange,
}

fn lock<Guarded>(mutex: &Mutex<Guarded>) -> MutexGuard<'_, Guarded> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What `layer` says in `range`: its two lists are in key order.
fn layer_in_range<'layer, Held: HeldCoin>(
    layer: &'layer LayerEntries<Held>,
    range: &KeyRange,
) -> LayerEntries<CoinAt<'layer>> {
    let deleted = entries_in_range(&layer.deleted, range, |outpoint| *outpoint);
    let coins = entries_in_range(&layer.coins, range, |held| *held.borrowed().outpoint);
    LayerEntries {
        deleted: deleted.to_vec(),
        coins: coins.iter().map(HeldCoin::borrowed).collect(),
    }
}

/// The entries of `sorted` whose key is in `range`, found without looking at the others.
fn entries_in_range<'layer, Entry>(
    sorted: &'layer [Entry],
    range: &KeyRange,
    outpoint_of: impl Fn(&Entry) -> OutPoint,
) -> &'layer [Entry] {
    let key_of = |entry: &Entry| coin_key(&outpoint_of(entry));
    let start = sorted.partition_point(|entry| key_of(entry) < range.start());
    let from_start = sorted.get(start..).unwrap_or_default();
    let count = match range.end() {
        Some(end) => from_start.partition_point(|entry| key_of(entry) < end),
        None => from_start.len(),
    };
    from_start.get(..count).unwrap_or_default()
}

/// The coins of the engine as they stood at a commit, readable on any thread while the
/// engine goes on writing and merging: its segments and sorted runs (shared, never
/// changed once written), the files they read held open (a file the maintenance deletes
/// meanwhile is still read whole through its open handle), and the coins its zones held
/// then.
#[derive(Debug)]
pub struct CoinWalkSnapshot {
    segments: Vec<Arc<ColdSegment>>,
    runs: Vec<Arc<SortedRun>>,
    files: Arc<SegmentFiles>,
    frozen_layer: LayerEntries,
    young_layer: LayerEntries,
    commit: UnitCommit,
    /// The bytes of a segment read at once (the engine's `merge_span_bytes`).
    read_span_bytes: u64,
}

impl CoinWalkSnapshot {
    /// What `segments` and `runs` hold at `commit`, read through `files`: no coin of the memory is
    /// counted.
    pub(crate) fn of_pages(
        (segments, runs): (Vec<Arc<ColdSegment>>, Vec<Arc<SortedRun>>),
        files: SegmentFiles,
        commit: UnitCommit,
        read_span_bytes: u64,
    ) -> CoinWalkSnapshot {
        CoinWalkSnapshot {
            segments,
            runs,
            files: Arc::new(files),
            frozen_layer: LayerEntries::default(),
            young_layer: LayerEntries::default(),
            commit,
            read_span_bytes,
        }
    }

    /// The commit the snapshot stands at.
    #[must_use]
    pub fn commit(&self) -> UnitCommit {
        self.commit
    }

    /// Gives every coin of the snapshot to `visit`, in key order, on the calling thread. Other threads read
    /// and decode the pages ahead, as many as fit in
    /// [`merge_span_bytes`](crate::PageStoreOptions::merge_span_bytes). Returns the number of coins visited.
    ///
    /// # Errors
    ///
    /// A page that cannot be read or decoded, or an inconsistent state, once the coins before it were
    /// visited; or the error of `visit`, which ends the walk.
    pub fn for_each_coin_in_key_order(
        &self,
        visit: impl FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<u64, EngineError> {
        self.walked().for_each_coin(&KeyRange::every_key(), visit)
    }

    /// Gives `emit` every coin of the snapshot in `range`, in key order.
    pub(crate) fn for_each_coin_in(
        &self,
        range: &KeyRange,
        emit: &mut impl FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        self.walked().for_each_coin_in(range, emit)
    }

    fn walked(&self) -> WalkedSet<'_, StoredCoin> {
        WalkedSet {
            segments: &self.segments,
            runs: &self.runs,
            files: &self.files,
            zones: [&self.frozen_layer, &self.young_layer],
            read_span_bytes: self.read_span_bytes,
        }
    }

    pub(crate) fn segments(&self) -> &[Arc<ColdSegment>] {
        &self.segments
    }

    pub(crate) fn read_span_bytes(&self) -> u64 {
        self.read_span_bytes
    }
}

impl CoinSet {
    /// The set, to walk on any thread while it goes on: `files` hold its pages, `read_span_bytes` of which are
    /// read at once.
    fn walk_snapshot(&self, files: &Arc<SegmentFiles>, read_span_bytes: u64) -> CoinWalkSnapshot {
        let [frozen_layer, young_layer] = self.zones_in(&KeyRange::every_key());
        CoinWalkSnapshot {
            segments: self.cold.segments.clone(),
            runs: self.cold.runs.clone(),
            files: Arc::clone(files),
            frozen_layer: copied_layer(frozen_layer),
            young_layer: copied_layer(young_layer),
            commit: self.last_commit,
            read_span_bytes,
        }
    }

    /// Gives every coin in `range` to `visit`, in key order, and copies none of those in memory.
    fn for_each_coin_in(
        &self,
        range: &KeyRange,
        (files, read_span_bytes): (&SegmentFiles, u64),
        visit: impl FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<u64, EngineError> {
        let [frozen_layer, young_layer] = self.zones_in(range);
        let walked = WalkedSet {
            segments: &self.cold.segments,
            runs: &self.cold.runs,
            files,
            zones: [&frozen_layer, &young_layer],
            read_span_bytes,
        };
        walked.for_each_coin(range, visit)
    }

    /// What the frozen zone, then the young zone, say in `range`. Their coins are in no order: each is
    /// looked at.
    fn zones_in(&self, range: &KeyRange) -> [LayerEntries<CoinAt<'_>>; ZONE_LAYER_COUNT] {
        let frozen = self.frozen.as_deref().map(FrozenZone::as_young);
        [
            frozen.map_or_else(LayerEntries::default, |zone| sorted_layer(zone, range)),
            sorted_layer(&self.young, range),
        ]
    }
}

impl PageStore {
    /// The engine's coins at its last commit, to walk on any thread while the engine goes
    /// on ([`CoinWalkSnapshot`]).
    ///
    /// # Errors
    ///
    /// The engine stopped after a failure.
    pub fn coin_walk_snapshot(&self) -> Result<CoinWalkSnapshot, EngineError> {
        self.ensure_running()?;
        Ok(self
            .coin_set
            .walk_snapshot(&self.files, self.options.merge_span_bytes))
    }

    /// Gives every coin of the set to `visit`, in key order, on the calling thread, as
    /// [`CoinWalkSnapshot::for_each_coin_in_key_order`] does, and copies none of those in memory. Returns the
    /// number of coins visited.
    ///
    /// # Errors
    ///
    /// Those of [`CoinWalkSnapshot::for_each_coin_in_key_order`], or the engine stopped after a failure.
    pub fn for_each_coin_in_key_order(
        &self,
        visit: impl FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<u64, EngineError> {
        self.for_each_coin_in_range(.., visit)
    }

    /// Gives the coins whose outpoints are in `range` to `visit`, in key order: by the bytes of the txid, then by
    /// the index. [`OutPoint::starting_with`] is the range of a prefix. Returns the number of coins visited.
    ///
    /// Only the pages that may hold them are read. The recent coins, which are in memory in no order, are all
    /// looked at: [`LayerCounts::young_coins`](crate::LayerCounts::young_coins) says how many they are.
    ///
    /// # Errors
    ///
    /// Those of [`PageStore::for_each_coin_in_key_order`].
    pub fn for_each_coin_in_range(
        &self,
        range: impl RangeBounds<OutPoint>,
        visit: impl FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<u64, EngineError> {
        self.ensure_running()?;
        let Some(range) = KeyRange::of_outpoints(&range) else {
            return Ok(0);
        };
        let pages = (self.files.as_ref(), self.options.merge_span_bytes);
        self.coin_set.for_each_coin_in(&range, pages, visit)
    }

    /// The script table new pages refer to.
    #[must_use]
    pub fn script_table(&self) -> &ScriptTable {
        &self.coin_set.cold.current_table
    }
}

impl ReadOnlyStore {
    /// The coins, to walk on any thread, as [`PageStore::coin_walk_snapshot`] gives them.
    #[must_use]
    pub fn coin_walk_snapshot(&self) -> CoinWalkSnapshot {
        self.coin_set
            .walk_snapshot(&self.files, self.read_span_bytes)
    }

    /// Gives every coin to `visit`, as [`PageStore::for_each_coin_in_key_order`] does.
    ///
    /// # Errors
    ///
    /// Those of [`CoinWalkSnapshot::for_each_coin_in_key_order`].
    pub fn for_each_coin_in_key_order(
        &self,
        visit: impl FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<u64, EngineError> {
        self.for_each_coin_in_range(.., visit)
    }

    /// Gives the coins in `range` to `visit`, as [`PageStore::for_each_coin_in_range`] does.
    ///
    /// # Errors
    ///
    /// Those of [`CoinWalkSnapshot::for_each_coin_in_key_order`].
    pub fn for_each_coin_in_range(
        &self,
        range: impl RangeBounds<OutPoint>,
        visit: impl FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<u64, EngineError> {
        let Some(range) = KeyRange::of_outpoints(&range) else {
            return Ok(0);
        };
        let pages = (self.files.as_ref(), self.read_span_bytes);
        self.coin_set.for_each_coin_in(&range, pages, visit)
    }
}

/// Below this many entries, a thread takes longer to start than a list to sort.
const ENTRIES_WORTH_A_THREAD: usize = 4_096;

/// What `zone` says in `range`: its two lists, sorted at the same time when both are long.
fn sorted_layer<'zone>(zone: &'zone YoungZone, range: &KeyRange) -> LayerEntries<CoinAt<'zone>> {
    let is_whole = *range == KeyRange::every_key();
    let is_wanted = |outpoint: &OutPoint| is_whole || range.holds(outpoint);
    let sort_deleted = || zone.sorted_tombstones_among(is_wanted);
    let sort_coins = || zone.sorted_coins_among(is_wanted);
    let shortest = zone.tombstone_count().min(zone.coin_count());
    let (deleted, coins) = if shortest < ENTRIES_WORTH_A_THREAD {
        (sort_deleted(), sort_coins())
    } else {
        at_the_same_time(&sort_deleted, sort_coins)
    };
    let coins = coins.into_iter();
    LayerEntries {
        deleted,
        coins: coins
            .map(|(outpoint, coin)| CoinAt { outpoint, coin })
            .collect(),
    }
}

/// `layer` with coins of its own, for a walk that goes on while the store changes.
fn copied_layer(layer: LayerEntries<CoinAt<'_>>) -> LayerEntries {
    let coins = layer.coins.iter();
    LayerEntries {
        deleted: layer.deleted,
        coins: coins
            .map(|held| StoredCoin {
                outpoint: *held.outpoint,
                coin: held.coin.clone(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::{entries_in_range, sorted_layer};
    use crate::contract::{Coin, OutPoint};
    use crate::engine::hashed_key::KeyHasher;
    use crate::engine::key::coin_key;
    use crate::engine::run_layers::KeyRange;
    use crate::engine::young::{ChangeLog, YoungZone};

    fn outpoint(output_index: u32) -> OutPoint {
        OutPoint {
            txid: [7; 32],
            output_index,
        }
    }

    /// A range is often cut at the first output of a transaction: that coin is in the part it starts, and in
    /// no other.
    #[test]
    fn neutral_a_coin_at_the_cut_is_in_one_part_only() {
        let coins = [0, 1, 2, 3].map(outpoint);
        let cut = coin_key(&outpoint(2));
        let start = coin_key(&outpoint(0));
        let before = KeyRange::between(start, Some(cut));
        let after = KeyRange::between(cut, None);
        let held_by = |range| entries_in_range(&coins, range, |outpoint| *outpoint);
        assert_eq!(held_by(&before), [outpoint(0), outpoint(1)]);
        assert_eq!(held_by(&after), [outpoint(2), outpoint(3)]);
    }

    /// The parts of a walk take what is theirs from the layer of the zone: what lies outside the range of the
    /// walk would be sorted for nothing.
    #[test]
    fn derived_the_layer_of_a_zone_holds_the_range_and_nothing_else() {
        let hasher = KeyHasher::default();
        let mut zone = YoungZone::with_hasher(hasher.clone());
        for output_index in 0..6 {
            let coin = Coin {
                height: 7,
                is_coinbase: false,
                amount_sats: 1,
                script_pubkey: vec![0x51].into(),
            };
            zone.put_coin(
                hasher.key(&outpoint(output_index)),
                coin,
                &mut ChangeLog::default(),
            );
            let deleted = hasher.key(&outpoint(output_index + 10));
            zone.add_tombstone(deleted, &mut ChangeLog::default());
        }
        let held_between = |first, end| {
            let range =
                KeyRange::between(coin_key(&outpoint(first)), Some(coin_key(&outpoint(end))));
            let layer = sorted_layer(&zone, &range);
            let coins = layer.coins.iter().map(|held| held.outpoint.output_index);
            let deleted = layer.deleted.iter().map(|deleted| deleted.output_index);
            (coins.collect::<Vec<_>>(), deleted.collect::<Vec<_>>())
        };

        assert_eq!(held_between(2, 4), (vec![2, 3], vec![]));
        assert_eq!(held_between(5, 12), (vec![5], vec![10, 11]));
    }
}
