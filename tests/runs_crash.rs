// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The runs policy under crashes: a fault before each durable step of flushes and compactions, in
//! the background and in lockstep; real `kill -9` of a process that flushes while the maintenance
//! thread compacts in the background; damaged run files; and a state with runs opened under the
//! wrong policy. Each time the store reopens on a state equal, coin for coin, to the reference
//! after the same blocks, or refuses to open with the exact error.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::path::Path;

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{
    Coin, Durability, EngineError, FileObfuscation, MaintenanceMode, OutPoint, PageStore,
    PageStoreOptions, YoungZonePolicy,
};
use support::killed_child::{KillPoint, last_report_before_kill, test_as_child};
use support::{
    ChainGenerator, ENGINE_SEED, SeededRandom, TestDirectory, as_list, files_with_extension,
    load_engine, small_options, walk,
};

const INITIAL_COINS: usize = 800;
/// A flush every this many blocks: runs pile up, and compactions run between flushes.
const BLOCKS_PER_FLUSH: usize = 3;
const CHILD_DIRECTORY_VARIABLE: &str = "UTXO_STORE_RUNS_KILL_TEST_DIRECTORY";
const CHILD_SHAPE_VARIABLE: &str = "UTXO_STORE_RUNS_KILL_TEST_SHAPE";
const KILL_ROUNDS: usize = 8;
const DELETION_LIST_EXTENSION: &str = "deletions";
const SEGMENT_EXTENSION: &str = "segment";
/// The steps of a flush, of a merge of runs and of a round.
const RUNS_STEPS: [WriteStep; 7] = [
    WriteStep::JournalRotation,
    WriteStep::SegmentWrite,
    WriteStep::DeletionListWrite,
    WriteStep::CheckpointJournalWrite,
    WriteStep::ManifestWrite,
    WriteStep::ManifestRename,
    WriteStep::ObsoleteFileDeletion,
];

/// The chain a crash test runs: its set, and how often it flushes.
#[derive(Debug, Clone, Copy)]
struct ChainShape {
    name: &'static str,
    initial_coins: usize,
    blocks_per_flush: usize,
    /// Blocks applied at most before a planned fault.
    fault_blocks_limit: usize,
    /// Occurrences of each step faulted, from the first.
    fault_occurrences: u32,
    /// Blocks the child of the kill test applies.
    child_blocks: usize,
}

/// A small set: one run is a large share of it, and every flush leads to a round.
const SMALL_SET: ChainShape = ChainShape {
    name: "small",
    initial_coins: INITIAL_COINS,
    blocks_per_flush: BLOCKS_PER_FLUSH,
    fault_blocks_limit: 120,
    fault_occurrences: 3,
    child_blocks: 400,
};

/// A larger set, a flush after each block: runs stay a small share of it, and the newest
/// are merged among themselves before a round.
const MERGING_SET: ChainShape = ChainShape {
    name: "merging",
    initial_coins: 20_000,
    blocks_per_flush: 1,
    fault_blocks_limit: 30,
    fault_occurrences: 10,
    child_blocks: 120,
};

fn runs_options(maintenance: MaintenanceMode) -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        maintenance,
        ..small_options()
    }
}

/// The set after each number of blocks, from 0.
fn snapshots_up_to(shape: ChainShape, block_count: usize) -> Vec<Vec<(OutPoint, Coin)>> {
    let mut generator = ChainGenerator::new(ENGINE_SEED, shape.initial_coins);
    let mut snapshots = vec![as_list(&generator.sorted_set)];
    for _ in 0..block_count {
        generator.next_block();
        snapshots.push(as_list(&generator.sorted_set));
    }
    snapshots
}

fn recovered_sequence(store: &PageStore) -> usize {
    usize::try_from(store.last_commit().sequence).unwrap()
}

/// Loads the set of `shape`, its files obfuscated or not as `files` says: every later
/// opening reads the directory's own key.
fn load_reference_engine(directory: &Path, shape: ChainShape, files: FileObfuscation) {
    let options = PageStoreOptions {
        file_obfuscation: files,
        ..small_options()
    };
    drop(load_engine(
        directory,
        &ChainGenerator::new(ENGINE_SEED, shape.initial_coins),
        options,
    ));
}

/// Applies blocks, flushing as `shape` says, until the planned fault stops the engine;
/// returns how many blocks returned `Ok`, or `None` when the fault was never reached.
fn blocks_applied_until_fault(
    directory: &Path,
    shape: ChainShape,
    fault: &FaultPlan,
    mode: MaintenanceMode,
    files: FileObfuscation,
) -> Option<usize> {
    load_reference_engine(directory, shape, files);
    let options = PageStoreOptions {
        faults: fault.clone(),
        ..runs_options(mode)
    };
    let (mut store, _) = PageStore::open(directory, options).unwrap();
    let mut generator = ChainGenerator::new(ENGINE_SEED, shape.initial_coins);
    for applied in 0..shape.fault_blocks_limit {
        let (changes, tag, _) = generator.next_block();
        if store.apply_block_at(&changes, tag).is_err() {
            return Some(applied);
        }
        let is_flush_point = (applied + 1) % shape.blocks_per_flush == 0;
        if is_flush_point && store.flush_young_zone().is_err() {
            return Some(applied + 1);
        }
    }
    None
}

/// A fault before each occurrence of each step `shape` asks for, in `modes`: the engine
/// reopens on every block that returned, coin for coin.
fn check_faults_before_each_step(
    shape: ChainShape,
    modes: &[MaintenanceMode],
    files: FileObfuscation,
) {
    let snapshots = snapshots_up_to(shape, shape.fault_blocks_limit);
    for mode in modes {
        for step in RUNS_STEPS {
            for occurrence in 1..=shape.fault_occurrences {
                let case = format!("{} {mode:?} {step:?} #{occurrence}", shape.name);
                let directory = TestDirectory::new("runs-fault");
                let fault = FaultPlan::stop_before(step, occurrence);
                let applied =
                    blocks_applied_until_fault(directory.path(), shape, &fault, *mode, files);
                assert!(applied.is_some(), "{case} never reached");
                let applied = applied.unwrap();
                let reopened = PageStore::open(directory.path(), runs_options(*mode));
                let (store, _) = reopened.unwrap();
                let recovered = recovered_sequence(&store);
                assert_eq!(
                    recovered, applied,
                    "{case}: every block that returned is kept"
                );
                assert_eq!(walk(&store), snapshots[recovered], "{case}");
            }
        }
    }
}

#[test]
fn derived_fault_before_each_runs_step_reopens_on_every_block_that_returned() {
    check_faults_before_each_step(
        SMALL_SET,
        &[MaintenanceMode::Background, MaintenanceMode::Lockstep],
        FileObfuscation::Clear,
    );
}

/// The same through the obfuscation: every file the steps leave, finished or not, is read
/// back through the directory's key.
#[test]
fn derived_fault_before_each_runs_step_reopens_through_the_obfuscation() {
    check_faults_before_each_step(
        SMALL_SET,
        &[MaintenanceMode::Background, MaintenanceMode::Lockstep],
        FileObfuscation::RandomKey,
    );
}

/// The same with merges of the newest runs: the first faults fall in flushes, the later
/// ones in merges (lockstep: every step comes in the same order at each run). The
/// reopened engine merges in the background while the walk reads (it found the walk
/// reading files by their paths, which the maintenance thread deletes).
#[test]
fn derived_fault_before_each_step_with_merged_runs_reopens_on_every_block_that_returned() {
    check_faults_before_each_step(
        MERGING_SET,
        &[MaintenanceMode::Lockstep],
        FileObfuscation::Clear,
    );
}

/// The shape the child of the kill test runs, by its name.
fn shape_named(name: &str) -> ChainShape {
    if name == MERGING_SET.name {
        return MERGING_SET;
    }
    SMALL_SET
}

/// The child of the kill test: applies blocks with a sync after each, flushing as its
/// shape says while merges and rounds run in the background, and prints the sequence of
/// each durable unit. Outside the kill test, it does nothing.
#[test]
fn neutral_runs_kill_test_child_does_nothing_unless_spawned() {
    let Some(directory) = std::env::var_os(CHILD_DIRECTORY_VARIABLE) else {
        return;
    };
    let shape_name = std::env::var(CHILD_SHAPE_VARIABLE).unwrap();
    let shape = shape_named(&shape_name);
    let directory = Path::new(&directory);
    let options = PageStoreOptions {
        durability: Durability::EveryUnit,
        ..runs_options(MaintenanceMode::Background)
    };
    let (mut store, _) = PageStore::open(directory, options).unwrap();
    let mut generator = ChainGenerator::new(ENGINE_SEED, shape.initial_coins);
    let already = recovered_sequence(&store);
    for _ in 0..already {
        generator.next_block();
    }
    for position in already..shape.child_blocks {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        println!("durable {}", store.last_commit().sequence);
        if (position + 1) % shape.blocks_per_flush == 0 {
            store.flush_young_zone().unwrap();
        }
    }
}

/// Runs the child of `shape` until it is killed at `point`; returns the last sequence it reported durable.
fn run_child_and_kill(directory: &Path, shape: ChainShape, point: KillPoint) -> usize {
    let mut child = test_as_child("neutral_runs_kill_test_child_does_nothing_unless_spawned");
    child.env(CHILD_DIRECTORY_VARIABLE, directory);
    child.env(CHILD_SHAPE_VARIABLE, shape.name);
    last_report_before_kill(child, "durable ", point)
}

/// Kills the child of `shape` at random moments; each reopening holds every unit the
/// child reported durable, and the set of its last unit.
fn check_kills(shape: ChainShape, files: FileObfuscation) {
    let snapshots = snapshots_up_to(shape, shape.child_blocks);
    let directory = TestDirectory::new("runs-kill");
    load_reference_engine(directory.path(), shape, files);
    let mut random = SeededRandom::new(ENGINE_SEED);
    let mut kills_mid_run = 0;
    for _ in 0..KILL_ROUNDS {
        let point = KillPoint::drawn(&mut random, shape.child_blocks / KILL_ROUNDS);
        let last_durable = run_child_and_kill(directory.path(), shape, point);
        let reopened = PageStore::open(directory.path(), runs_options(MaintenanceMode::Lockstep));
        let (store, _) = reopened.unwrap();
        let recovered = recovered_sequence(&store);
        assert!(
            recovered >= last_durable,
            "{}: lost durable unit {last_durable}, recovered {recovered}",
            shape.name
        );
        assert_eq!(
            walk(&store),
            snapshots[recovered],
            "{}: after a kill at {point:?}",
            shape.name
        );
        if recovered < shape.child_blocks {
            kills_mid_run += 1;
        }
    }
    assert!(
        kills_mid_run > 0,
        "{}: no kill landed before the end of the run",
        shape.name
    );
}

#[test]
fn derived_kill_minus_9_during_background_flushes_and_compactions_recovers_a_durable_state() {
    check_kills(SMALL_SET, FileObfuscation::Clear);
}

/// The same through the obfuscation: a file cut by the kill is read back through the key
/// up to its last whole record.
#[test]
fn derived_kill_minus_9_with_obfuscated_files_recovers_a_durable_state() {
    check_kills(SMALL_SET, FileObfuscation::RandomKey);
}

#[test]
fn derived_kill_minus_9_during_background_merges_of_runs_recovers_a_durable_state() {
    check_kills(MERGING_SET, FileObfuscation::Clear);
}

/// Applies `block_count` blocks under the runs policy in lockstep, flushing every
/// `BLOCKS_PER_FLUSH`; the engine stays open.
fn engine_with_runs_after(directory: &Path, block_count: usize) -> PageStore {
    load_reference_engine(directory, SMALL_SET, FileObfuscation::Clear);
    let (mut store, _) =
        PageStore::open(directory, runs_options(MaintenanceMode::Lockstep)).unwrap();
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    for position in 0..block_count {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        if (position + 1) % BLOCKS_PER_FLUSH == 0 {
            store.flush_young_zone().unwrap();
        }
    }
    store
}

/// One run named, and the compaction its flush started stopped before its manifest: on
/// these small engines, one run already holds a tenth of the segments' bytes, and a
/// compaction left to finish would absorb it.
fn engine_left_with_one_run(directory: &Path) {
    load_reference_engine(directory, SMALL_SET, FileObfuscation::Clear);
    let options = PageStoreOptions {
        faults: FaultPlan::stop_before(WriteStep::ManifestWrite, 2),
        ..runs_options(MaintenanceMode::Lockstep)
    };
    let (mut store, _) = PageStore::open(directory, options).unwrap();
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    for _ in 0..BLOCKS_PER_FLUSH {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }
    assert_eq!(
        store.flush_young_zone(),
        Err(EngineError::InjectedFault {
            step: WriteStep::ManifestWrite
        })
    );
}

#[test]
fn breaking_a_state_with_runs_opened_under_the_default_policy_is_refused() {
    let directory = TestDirectory::new("runs-default-policy");
    engine_left_with_one_run(directory.path());

    let reopened = PageStore::open(directory.path(), small_options());

    assert_eq!(
        reopened.err(),
        Some(EngineError::RunsWithoutTheirPolicy { runs: 1 })
    );
}

#[test]
fn breaking_a_damaged_deletion_page_is_refused_at_the_opening() {
    let directory = TestDirectory::new("runs-damaged-deletions");
    engine_left_with_one_run(directory.path());
    let lists = files_with_extension(directory.path(), DELETION_LIST_EXTENSION);
    assert_eq!(lists.len(), 1);
    let mut bytes = std::fs::read(&lists[0]).unwrap();
    // Inside the first page record, past its envelope's header: its checksum no longer
    // matches.
    let damaged_position = 12;
    bytes[damaged_position] ^= 0xff;
    std::fs::write(&lists[0], &bytes).unwrap();

    let reopened = PageStore::open(directory.path(), runs_options(MaintenanceMode::Lockstep));

    let error = reopened.err().unwrap();
    assert!(
        matches!(
            error,
            EngineError::PageRecord {
                page_position: 0,
                ..
            }
        ),
        "{error:?}"
    );
}

/// The manifest says how long each file is: a disk that lost the end of one is caught at once.
#[test]
fn breaking_a_file_shorter_than_the_manifest_says_is_refused_with_both_sizes() {
    for extension in [DELETION_LIST_EXTENSION, SEGMENT_EXTENSION] {
        let directory = TestDirectory::new(&format!("runs-short-{extension}"));
        engine_left_with_one_run(directory.path());
        let files = files_with_extension(directory.path(), extension);
        let whole_bytes = std::fs::metadata(&files[0]).unwrap().len();
        let file = std::fs::File::options()
            .write(true)
            .open(&files[0])
            .unwrap();
        file.set_len(whole_bytes - 1).unwrap();

        let reopened = PageStore::open(directory.path(), runs_options(MaintenanceMode::Lockstep));

        let Some(EngineError::SegmentFileSize {
            expected_bytes,
            found_bytes,
            ..
        }) = reopened.err()
        else {
            panic!("a {extension} cut short was opened");
        };
        assert_eq!(
            (expected_bytes, found_bytes),
            (whole_bytes, whole_bytes - 1)
        );
    }
}

#[test]
fn derived_runs_absorbed_by_every_segment_are_dropped_with_their_files() {
    let directory = TestDirectory::new("runs-dropped");
    let block_count = 20 * BLOCKS_PER_FLUSH;

    let mut store = engine_with_runs_after(directory.path(), block_count);
    store.wait_for_maintenance().unwrap();

    let runs = store.layer_counts().runs;
    let lists = files_with_extension(directory.path(), DELETION_LIST_EXTENSION);
    assert!(store.statistics().segments_compacted > 0);
    assert!(runs < 4, "{runs} runs left after the compactions");
    assert_eq!(lists.len(), runs, "one deletion list per run named");
    assert_eq!(store.disk_usage().run_bytes > 0, runs > 0);
}

#[test]
fn neutral_a_default_policy_state_opened_under_the_runs_policy_keeps_its_set() {
    let directory = TestDirectory::new("runs-from-default");
    let block_count = 30;
    load_reference_engine(directory.path(), SMALL_SET, FileObfuscation::Clear);
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    {
        let (mut store, _) = PageStore::open(directory.path(), small_options()).unwrap();
        for _ in 0..block_count {
            let (changes, tag, _) = generator.next_block();
            store.apply_block_at(&changes, tag).unwrap();
        }
        store.wait_for_maintenance().unwrap();
    }

    let reopened = PageStore::open(directory.path(), runs_options(MaintenanceMode::Lockstep));
    let (mut store, _) = reopened.unwrap();
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
    for position in 0..block_count {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        if (position + 1) % BLOCKS_PER_FLUSH == 0 {
            store.flush_young_zone().unwrap();
        }
    }

    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

/// A state whose manifest names a segment that is gone does not open: the exact error
/// names the file, and nothing is read from a state that lost coins.
#[test]
fn breaking_a_state_naming_a_missing_segment_is_refused_at_the_opening() {
    let directory = TestDirectory::new("runs-missing-segment");
    drop(engine_with_runs_after(directory.path(), BLOCKS_PER_FLUSH));
    let segments = files_with_extension(directory.path(), "segment");
    let missing = segments[0].clone();
    std::fs::remove_file(&missing).unwrap();

    let reopened = PageStore::open(directory.path(), runs_options(MaintenanceMode::Lockstep));

    let error = reopened.err().unwrap();
    assert!(
        matches!(
            &error,
            EngineError::FileSystem { operation: "opening segment", path, kind: std::io::ErrorKind::NotFound, .. }
                if *path == missing
        ),
        "{error:?}"
    );
}
