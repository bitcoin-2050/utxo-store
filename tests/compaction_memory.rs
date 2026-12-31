// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A compaction of large runs into a small segment: the heap it holds at once, measured by the
//! `dhat` allocator, and the set it leaves.
//!
//! When the chain is read from its first block, the store starts empty: large runs meet segments
//! of few pages, or the whole key space at once. A span is cut by the size of the runs' pages it
//! covers too, so that a merge never decodes every coin of the runs together.
//!
//! Every heap allocation of this test binary goes through the `dhat` allocator, which records the
//! live heap bytes while its profiler runs: what a measured step still holds at its end
//! (`curr_bytes`), and the most it held at once (`max_bytes`).

mod support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bitcoin2050_utxo_store::{
    BlockTag, Coin, MaintenanceMode, OutPoint, PageStore, PageStoreOptions, RunCounts, RunSource,
    YoungZonePolicy,
};
use support::{ChainGenerator, ENGINE_SEED, TestDirectory, load_engine, small_options, walk};

#[global_allocator]
static RECORDING_ALLOCATOR: dhat::Alloc = dhat::Alloc;

/// The profiler counts the allocations of every thread: each test holds this lock from
/// start to end, so that no other test allocates while one measures.
static EXCLUSIVE_HEAP: Mutex<()> = Mutex::new(());

/// Taken first by every test, and held until its end.
fn exclusive_heap() -> MutexGuard<'static, ()> {
    EXCLUSIVE_HEAP
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Coins of the engine before the run: one segment of a few pages.
const SMALL_SET_COINS: usize = 40;
/// Coins the run writes: thousands of times the segment it is merged into.
const RUN_COINS: u32 = 40_000;
/// The bytes of pages a merge decodes at once, of the segment and of the runs.
const SPAN_BYTES: u64 = 8 * 1024;
/// The span of a merge that never cuts: every page of a segment at once.
const UNCUT_SPAN_BYTES: u64 = u64::MAX;
/// The share of the run's coins, decoded, a compaction may hold beyond what it leaves: half. A
/// span that followed the segment's pages only would hold four and a half times these coins.
const COMPACTION_TRANSIENT_DIVISOR: usize = 2;
/// The heap a decoded coin of the run takes at least: its outpoint, its fields and its
/// script.
const DECODED_COIN_BYTES: usize = 64;

/// Coins of the set the newest runs are merged beside: ten times and more the runs'
/// bytes, so that no round is due and the runs merge among themselves.
const LARGE_SET_COINS: usize = 100_000;
/// Runs written before the merge of the newest runs: its trigger, `RUNS_MERGE_TRIGGER`
/// (`engine/run_merge.rs`).
const MERGED_RUNS: u32 = 4;
/// Coins of the newest merged run; each older one holds `MERGED_RUN_COINS_STEP` fewer, so
/// that every older run stays within the size ratio of the newer ones taken
/// (`MERGE_SIZE_RATIO_PERCENT`, 1 %, which one page more would pass between runs of equal
/// coins).
const MERGED_RUN_COINS: u32 = 2_000;
/// The coins an older merged run holds fewer than the run after it.
const MERGED_RUN_COINS_STEP: u32 = 200;
/// A segment target no load of these tests reaches: the set is one segment, whose range
/// is every key, as the state of the history validated from the genesis block.
const ONE_SEGMENT_TARGET_BYTES: u64 = 1 << 30;
/// The age below which a loaded coin stays young: none, so that the whole set is in the
/// segment and the first run written holds only the run's coins (young coins of the load
/// would be flushed into a larger run first, which calls for a round before the merge).
const NO_YOUNG_COIN_BLOCKS: u32 = 0;
/// The file buffers the merged run's writer holds while it writes, whatever the runs hold: its
/// coins' segment and its deletion list, 1 MiB each.
const RUN_WRITER_BUFFER_BYTES: usize = 2 * (1 << 20);
/// The extension of a segment file (`engine/segment_file.rs`, `SEGMENT_EXTENSION`).
const SEGMENT_FILE_EXTENSION: &str = "segment";
/// The height of the first merged run; each next run is one block higher.
const FIRST_RUN_HEIGHT: u32 = 10_002;

/// A cache's change: new coins only, in no order.
struct NewCoins {
    coins: Vec<(OutPoint, Coin)>,
}

impl RunSource for NewCoins {
    fn for_each_coin<'source>(
        &'source self,
        visit: &mut dyn FnMut(&'source OutPoint, &'source Coin),
    ) {
        for (outpoint, coin) in &self.coins {
            visit(outpoint, coin);
        }
    }

    fn for_each_deletion<'source>(&'source self, _visit: &mut dyn FnMut(&'source OutPoint)) {}

    fn counts(&self) -> RunCounts {
        RunCounts {
            coins: u64::try_from(self.coins.len()).unwrap(),
            deletions: 0,
        }
    }
}

/// `RUN_COINS` new coins, their txids spread over the keys as real txids are.
fn run_coins() -> Vec<(OutPoint, Coin)> {
    coins_from(0, RUN_COINS)
}

/// `count` new coins from `first_position` on, their txids spread over the keys as real
/// txids are: two calls on disjoint positions give disjoint coins.
fn coins_from(first_position: u32, count: u32) -> Vec<(OutPoint, Coin)> {
    let mut coins = Vec::new();
    for position in first_position..first_position + count {
        let mut txid = [0_u8; 32];
        let mut state = u64::from(position).wrapping_add(0x9e37_79b9_7f4a_7c15);
        for chunk in txid.chunks_mut(8) {
            // SplitMix64: a spread of the bits, not a secret.
            state = (state ^ (state >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            state = (state ^ (state >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            state ^= state >> 31;
            chunk.copy_from_slice(&state.to_le_bytes());
        }
        let outpoint = OutPoint {
            txid,
            output_index: 0,
        };
        let coin = Coin {
            height: 10_002,
            is_coinbase: false,
            amount_sats: 1_000 + u64::from(position),
            script_pubkey: vec![0x51].into(),
        };
        coins.push((outpoint, coin));
    }
    coins
}

fn options_with_span(span_bytes: u64) -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        maintenance: MaintenanceMode::Lockstep,
        merge_span_bytes: span_bytes,
        ..small_options()
    }
}

/// What a compaction left and held: the set after it, the heap it held at its peak and
/// at its end.
struct Compacted {
    set: Vec<(OutPoint, Coin)>,
    peak_bytes: usize,
    end_bytes: usize,
}

/// The small set loaded, then the run written and merged with spans of `span_bytes`: the
/// merge is measured, the run's source dropped before it.
fn compact_run_into_small_set(label: &str, span_bytes: u64) -> (TestDirectory, Compacted) {
    let directory = TestDirectory::new(label);
    let generator = ChainGenerator::new(ENGINE_SEED, SMALL_SET_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let (mut store, _report) =
        PageStore::open(directory.path(), options_with_span(span_bytes)).unwrap();
    let tag = BlockTag {
        height: 10_002,
        block_hash: [0x2b; 32],
    };
    store
        .write_run_at(Arc::new(NewCoins { coins: run_coins() }), tag)
        .unwrap();

    let profiler = dhat::Profiler::builder().testing().build();
    store.wait_for_maintenance().unwrap();
    let heap = dhat::HeapStats::get();
    drop(profiler);

    let set = walk(&store);
    drop(store);
    let compacted = Compacted {
        set,
        peak_bytes: heap.max_bytes,
        end_bytes: heap.curr_bytes,
    };
    (directory, compacted)
}

/// The set the small set and the run make together, in key order.
fn expected_set() -> Vec<(OutPoint, Coin)> {
    let generator = ChainGenerator::new(ENGINE_SEED, SMALL_SET_COINS);
    let mut expected: BTreeMap<OutPoint, Coin> = generator.sorted_set;
    for (outpoint, coin) in run_coins() {
        expected.insert(outpoint, coin);
    }
    expected.into_iter().collect()
}

/// A run thousands of times larger than the segment it is merged into is decoded a span
/// of its own pages at a time: the compaction never holds the run's coins at once.
#[test]
fn derived_a_large_run_merged_into_a_small_segment_is_decoded_a_span_at_a_time() {
    let _exclusive = exclusive_heap();
    let run_decoded_bytes = usize::try_from(RUN_COINS).unwrap() * DECODED_COIN_BYTES;

    let (_directory, compacted) = compact_run_into_small_set("compaction-memory", SPAN_BYTES);

    let transient_bytes = compacted.peak_bytes.saturating_sub(compacted.end_bytes);
    eprintln!(
        "compaction of {RUN_COINS} coins: {} bytes at its peak, {} at its end",
        compacted.peak_bytes, compacted.end_bytes
    );
    assert!(
        transient_bytes < run_decoded_bytes / COMPACTION_TRANSIENT_DIVISOR,
        "the compaction held {transient_bytes} bytes beyond its end, for {run_decoded_bytes} bytes of the run's coins decoded"
    );
}

/// Cutting the spans by the runs changes nothing of the set: a compaction cut at every
/// few pages of the run leaves the same coins as one that takes the segment whole.
#[test]
fn neutral_spans_cut_by_the_runs_leave_the_same_set_as_an_uncut_merge() {
    let _exclusive = exclusive_heap();

    let (_cut_directory, cut) = compact_run_into_small_set("compaction-cut", SPAN_BYTES);
    let (_whole_directory, whole) =
        compact_run_into_small_set("compaction-whole", UNCUT_SPAN_BYTES);

    assert_eq!(cut.set, expected_set());
    assert_eq!(whole.set, cut.set);
}

/// The segment files of `directory`.
fn segment_file_count(directory: &std::path::Path) -> usize {
    let mut count = 0;
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let extension = path.extension().and_then(std::ffi::OsStr::to_str);
        if extension == Some(SEGMENT_FILE_EXTENSION) {
            count += 1;
        }
    }
    count
}

/// The tag of merged run `run_position`.
fn run_tag(run_position: u32) -> BlockTag {
    BlockTag {
        height: FIRST_RUN_HEIGHT + run_position,
        block_hash: [0x3c; 32],
    }
}

/// The coins of merged run `run_position`, the oldest first: fewer for an older run, their
/// positions disjoint from every other run's.
fn merged_run_coins(run_position: u32) -> Vec<(OutPoint, Coin)> {
    let runs_after = MERGED_RUNS - 1 - run_position;
    let count = MERGED_RUN_COINS - runs_after * MERGED_RUN_COINS_STEP;
    coins_from(run_position * MERGED_RUN_COINS, count)
}

/// The coins of every merged run together.
fn merged_coin_count() -> usize {
    let mut count = 0;
    for run_position in 0..MERGED_RUNS {
        count += merged_run_coins(run_position).len();
    }
    count
}

/// What a merge of the newest runs left and held, and the engine's counts after it.
struct MergedNewest {
    compacted: Compacted,
    /// The runs merged into newer ones (`StoreStatistics::runs_merged`).
    runs_merged: u64,
    rounds_started: u64,
    segments_before_the_runs: usize,
}

/// An engine of the large set, in one segment, with runs written beside it, and the
/// segment files the load left.
struct EngineBesideRuns {
    store: PageStore,
    segments_before_the_runs: usize,
}

/// The large set loaded into one segment, the engine opened with spans of `span_bytes`,
/// then the first `run_count` merged runs written beside it.
fn engine_with_runs_beside_one_segment(
    directory: &TestDirectory,
    span_bytes: u64,
    run_count: u32,
) -> EngineBesideRuns {
    let generator = ChainGenerator::new(ENGINE_SEED, LARGE_SET_COINS);
    let load_options = PageStoreOptions {
        segment_target_bytes: ONE_SEGMENT_TARGET_BYTES,
        young_age_blocks: NO_YOUNG_COIN_BLOCKS,
        ..small_options()
    };
    drop(load_engine(directory.path(), &generator, load_options));
    let segments_before_the_runs = segment_file_count(directory.path());
    let store_options = PageStoreOptions {
        segment_target_bytes: ONE_SEGMENT_TARGET_BYTES,
        ..options_with_span(span_bytes)
    };
    let (mut store, _report) = PageStore::open(directory.path(), store_options).unwrap();
    for run_position in 0..run_count {
        let source = Arc::new(NewCoins {
            coins: merged_run_coins(run_position),
        });
        store.write_run_at(source, run_tag(run_position)).unwrap();
    }
    EngineBesideRuns {
        store,
        segments_before_the_runs,
    }
}

/// The large set loaded into one segment, then `MERGED_RUNS` runs written beside it, the
/// last one and the merge it triggers measured, its source built before.
fn merge_newest_runs_beside_one_segment(
    label: &str,
    span_bytes: u64,
) -> (TestDirectory, MergedNewest) {
    let directory = TestDirectory::new(label);
    let last_position = MERGED_RUNS - 1;
    let EngineBesideRuns {
        mut store,
        segments_before_the_runs,
    } = engine_with_runs_beside_one_segment(&directory, span_bytes, last_position);
    let last_source = Arc::new(NewCoins {
        coins: merged_run_coins(last_position),
    });

    let profiler = dhat::Profiler::builder().testing().build();
    store
        .write_run_at(last_source, run_tag(last_position))
        .unwrap();
    store.wait_for_maintenance().unwrap();
    let heap = dhat::HeapStats::get();
    drop(profiler);

    let statistics = store.statistics();
    let set = walk(&store);
    drop(store);
    let merged = MergedNewest {
        compacted: Compacted {
            set,
            peak_bytes: heap.max_bytes,
            end_bytes: heap.curr_bytes,
        },
        runs_merged: statistics.runs_merged,
        rounds_started: statistics.rounds_started,
        segments_before_the_runs,
    };
    (directory, merged)
}

/// The set the large set and the merged runs make together, in key order.
fn expected_set_with_merged_runs() -> Vec<(OutPoint, Coin)> {
    let generator = ChainGenerator::new(ENGINE_SEED, LARGE_SET_COINS);
    let mut expected: BTreeMap<OutPoint, Coin> = generator.sorted_set;
    for run_position in 0..MERGED_RUNS {
        for (outpoint, coin) in merged_run_coins(run_position) {
            expected.insert(outpoint, coin);
        }
    }
    expected.into_iter().collect()
}

/// The newest runs merged beside a state of one segment, whose range is every key, are
/// decoded a part of their pages at a time: the merge never holds the runs' coins at once.
#[test]
fn derived_the_newest_runs_merged_beside_one_segment_are_decoded_a_part_at_a_time() {
    let _exclusive = exclusive_heap();
    let merged_coins = merged_coin_count();
    let runs_decoded_bytes = merged_coins * DECODED_COIN_BYTES;

    let (_directory, merged) =
        merge_newest_runs_beside_one_segment("merge-newest-memory", SPAN_BYTES);

    assert_eq!(
        merged.segments_before_the_runs, 1,
        "the set is not one segment"
    );
    assert_eq!(
        merged.runs_merged,
        u64::from(MERGED_RUNS),
        "the newest runs were not merged together"
    );
    assert_eq!(merged.rounds_started, 0, "a round ran instead of the merge");
    let compacted = &merged.compacted;
    let transient_bytes = compacted.peak_bytes.saturating_sub(compacted.end_bytes);
    let decoding_bytes = transient_bytes.saturating_sub(RUN_WRITER_BUFFER_BYTES);
    eprintln!(
        "merge of {merged_coins} coins of the newest runs: {} bytes at its peak, {} at its end",
        compacted.peak_bytes, compacted.end_bytes
    );
    assert!(
        decoding_bytes < runs_decoded_bytes / COMPACTION_TRANSIENT_DIVISOR,
        "the merge held {decoding_bytes} bytes beyond its end and its writer's buffers, for {runs_decoded_bytes} bytes of the runs' coins decoded"
    );
}

/// Cutting the merge of the newest runs by their pages changes nothing of the set: cut at
/// every few pages, it leaves the same coins as a merge of the whole key space at once.
#[test]
fn neutral_newest_runs_merged_by_parts_leave_the_same_set_as_an_uncut_merge() {
    let _exclusive = exclusive_heap();

    let (_cut_directory, cut) =
        merge_newest_runs_beside_one_segment("merge-newest-cut", SPAN_BYTES);
    let (_whole_directory, whole) =
        merge_newest_runs_beside_one_segment("merge-newest-whole", UNCUT_SPAN_BYTES);

    assert_eq!(cut.runs_merged, u64::from(MERGED_RUNS));
    assert_eq!(whole.runs_merged, u64::from(MERGED_RUNS));
    assert_eq!(cut.compacted.set, expected_set_with_merged_runs());
    assert_eq!(whole.compacted.set, cut.compacted.set);
}

/// Runs written beside the segment before a walk: one fewer than the merge trigger, so
/// that none is merged and the walk reads them all above the segment.
const WALKED_RUNS: u32 = MERGED_RUNS - 1;

/// What a walk of the whole set visited and held.
struct WalkedSet {
    visited: u64,
    peak_bytes: usize,
    end_bytes: usize,
}

/// The coins of the walked runs together.
fn walked_run_coin_count() -> usize {
    let mut count = 0;
    for run_position in 0..WALKED_RUNS {
        count += merged_run_coins(run_position).len();
    }
    count
}

/// The large set in one segment and `WALKED_RUNS` runs beside it, walked whole with
/// spans of `span_bytes`: the walk measured, its coins counted and not kept.
fn walk_runs_beside_one_segment(label: &str, span_bytes: u64) -> (TestDirectory, WalkedSet) {
    let directory = TestDirectory::new(label);
    let engine = engine_with_runs_beside_one_segment(&directory, span_bytes, WALKED_RUNS);
    assert_eq!(engine.store.statistics().runs_merged, 0, "a run was merged");

    let profiler = dhat::Profiler::builder().testing().build();
    let visited = engine
        .store
        .for_each_coin_in_key_order(|_outpoint, _coin| Ok(()))
        .unwrap();
    let heap = dhat::HeapStats::get();
    drop(profiler);

    drop(engine);
    let walked = WalkedSet {
        visited,
        peak_bytes: heap.max_bytes,
        end_bytes: heap.curr_bytes,
    };
    (directory, walked)
}

/// A walk of a state of one segment under runs no segment absorbed, whose range is every
/// key, decodes a part of the runs' pages at a time: the fingerprint of the set never
/// holds the runs' coins at once.
#[test]
fn derived_a_walk_over_runs_beside_one_segment_decodes_a_part_of_them_at_a_time() {
    let _exclusive = exclusive_heap();
    let run_coins = walked_run_coin_count();
    let runs_decoded_bytes = run_coins * DECODED_COIN_BYTES;

    let (_directory, walked) = walk_runs_beside_one_segment("walk-runs-memory", SPAN_BYTES);

    let expected_visited = u64::try_from(LARGE_SET_COINS + run_coins).unwrap();
    assert_eq!(walked.visited, expected_visited);
    let transient_bytes = walked.peak_bytes.saturating_sub(walked.end_bytes);
    eprintln!(
        "walk beside {run_coins} coins of runs: {} bytes at its peak, {} at its end",
        walked.peak_bytes, walked.end_bytes
    );
    assert!(
        transient_bytes < runs_decoded_bytes / COMPACTION_TRANSIENT_DIVISOR,
        "the walk held {transient_bytes} bytes beyond its end, for {runs_decoded_bytes} bytes of the runs' coins decoded"
    );
}

/// The set a walk gives, the large set and the walked runs together, in key order.
fn expected_set_with_walked_runs() -> Vec<(OutPoint, Coin)> {
    let generator = ChainGenerator::new(ENGINE_SEED, LARGE_SET_COINS);
    let mut expected: BTreeMap<OutPoint, Coin> = generator.sorted_set;
    for run_position in 0..WALKED_RUNS {
        for (outpoint, coin) in merged_run_coins(run_position) {
            expected.insert(outpoint, coin);
        }
    }
    expected.into_iter().collect()
}

/// A walk cut into parts by the runs gives the same coins, in the same order, as a walk
/// of each segment's range at once.
#[test]
fn inverse_a_walk_cut_by_the_runs_gives_the_set_an_uncut_walk_gives() {
    let _exclusive = exclusive_heap();
    let cut_directory = TestDirectory::new("walk-runs-cut");
    let whole_directory = TestDirectory::new("walk-runs-whole");

    let cut = engine_with_runs_beside_one_segment(&cut_directory, SPAN_BYTES, WALKED_RUNS);
    let whole =
        engine_with_runs_beside_one_segment(&whole_directory, UNCUT_SPAN_BYTES, WALKED_RUNS);

    let cut_set = walk(&cut.store);
    assert_eq!(cut_set, expected_set_with_walked_runs());
    assert_eq!(walk(&whole.store), cut_set);
}
