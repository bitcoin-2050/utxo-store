// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Crashes at every point of a round of maintenance. A fault before each durable step, in the
//! background and in lockstep; a continuation journal and an unsynced merge record cut at every
//! byte; and real `kill -9` of a process whose maintenance runs in the background. Each time the
//! store reopens on a state equal, coin for coin, to the reference after the same blocks.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bitcoin2050_utxo_store::test_support::{
    FaultPlan, JournalFrame, WriteStep, decode_journal_frame, decode_manifest,
};
use bitcoin2050_utxo_store::{
    Coin, Durability, EngineError, MaintenanceMode, OutPoint, PageStore, PageStoreOptions,
};
use support::killed_child::{KillPoint, last_report_before_kill, test_as_child};
use support::{
    ChainGenerator, ENGINE_SEED, SeededRandom, TestDirectory, as_list, files_with_extension,
    forget_what_was_synced, load_engine, small_options, walk,
};

const INITIAL_COINS: usize = 800;
const FAULT_BLOCKS_LIMIT: usize = 120;
/// Blocks between two waits for the round in progress: between them, merges are installed
/// at the start of a block's application, and a failure surfaces there.
const BLOCKS_BETWEEN_WAITS: usize = 3;
const CHILD_DIRECTORY_VARIABLE: &str = "UTXO_STORE_BACKGROUND_KILL_TEST_DIRECTORY";
const CHILD_BLOCKS: usize = 400;
const BLOCKS_WRITTEN_TWICE: usize = 20;
const KILL_ROUNDS: usize = 8;
/// Among them, that of a journal which continued another.
const DELETIONS_OF_THE_FIRST_ROUNDS: u32 = 6;
/// Those that come once the round waits.
const BLOCKS_AFTER_THE_ROUND: usize = 3;
const TIME_FOR_A_ROUND: Duration = Duration::from_millis(20);
/// Those after which the first round starts, in the small options.
const UNITS_OF_THE_ROUND: usize = 4;
const LONGEST_WAIT: Duration = Duration::from_secs(30);
/// The steps of the maintenance thread, and those that install its work.
const MAINTENANCE_STEPS: [WriteStep; 8] = [
    WriteStep::JournalRotation,
    WriteStep::CheckpointJournalWrite,
    WriteStep::ManifestWrite,
    WriteStep::ManifestRename,
    WriteStep::ObsoleteFileDeletion,
    WriteStep::SegmentWrite,
    WriteStep::MergeRecordAppend,
    WriteStep::MergeRecordSync,
];

/// The set after each number of blocks, from 0.
fn snapshots_up_to(block_count: usize) -> Vec<Vec<(OutPoint, Coin)>> {
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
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

fn options_in(mode: MaintenanceMode) -> PageStoreOptions {
    PageStoreOptions {
        maintenance: mode,
        ..small_options()
    }
}

/// Applies blocks until the planned fault stops the engine, then returns how many blocks
/// returned `Ok`; `None` when the fault was never reached. The test waits for the round in
/// progress every few blocks, so that rounds keep coming.
fn blocks_applied_until_fault(
    directory: &Path,
    fault: &FaultPlan,
    mode: MaintenanceMode,
) -> Option<usize> {
    drop(load_engine(
        directory,
        &ChainGenerator::new(ENGINE_SEED, INITIAL_COINS),
        small_options(),
    ));
    let options = PageStoreOptions {
        faults: fault.clone(),
        ..options_in(mode)
    };
    let (mut store, _) = PageStore::open(directory, options).unwrap();
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    for applied in 0..FAULT_BLOCKS_LIMIT {
        let (changes, tag, _) = generator.next_block();
        if store.apply_block_at(&changes, tag).is_err() {
            return Some(applied);
        }
        let is_waiting_point = (applied + 1) % BLOCKS_BETWEEN_WAITS == 0;
        if is_waiting_point && store.wait_for_maintenance().is_err() {
            return Some(applied + 1);
        }
    }
    None
}

#[test]
fn derived_fault_before_each_maintenance_step_reopens_on_every_block_that_returned() {
    let snapshots = snapshots_up_to(FAULT_BLOCKS_LIMIT);
    for mode in [MaintenanceMode::Background, MaintenanceMode::Lockstep] {
        for step in MAINTENANCE_STEPS {
            for occurrence in 1..=3 {
                let directory = TestDirectory::new("maintenance-fault");
                let fault = FaultPlan::stop_before(step, occurrence);
                let applied = blocks_applied_until_fault(directory.path(), &fault, mode)
                    .unwrap_or_else(|| panic!("{mode:?} {step:?} #{occurrence} never reached"));
                let (store, _) = PageStore::open(directory.path(), small_options()).unwrap();
                let recovered = recovered_sequence(&store);
                let case = format!("{mode:?} {step:?} #{occurrence}");
                assert_eq!(
                    recovered, applied,
                    "{case}: every block that returned is kept"
                );
                assert_eq!(walk(&store), snapshots[recovered], "{case}");
            }
        }
    }
}

/// Writes everything twice after each block, with nothing between the two: both rounds close their journal at the same unit. Gives how many
/// blocks were applied when the planned fault stopped the engine; `None` when it was never reached.
fn blocks_written_twice_until_fault(
    directory: &Path,
    fault: &FaultPlan,
    mode: MaintenanceMode,
) -> Option<usize> {
    drop(load_engine(
        directory,
        &ChainGenerator::new(ENGINE_SEED, INITIAL_COINS),
        small_options(),
    ));
    let options = PageStoreOptions {
        faults: fault.clone(),
        ..options_in(mode)
    };
    let (mut store, _) = PageStore::open(directory, options).unwrap();
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    for applied in 1..=BLOCKS_WRITTEN_TWICE {
        let (changes, tag, _) = generator.next_block();
        if store.apply_block_at(&changes, tag).is_err() {
            return Some(applied - 1);
        }
        for _ in 0..2 {
            if store.checkpoint().is_err() {
                return Some(applied);
            }
        }
    }
    None
}

/// Two journals then start at the same unit, and the first one holds the merges of its round, that the new manifest has too. Killed before
/// the first one is deleted, the store must not take them again.
#[test]
fn derived_a_stop_between_two_rounds_without_a_block_reopens_on_every_block() {
    let snapshots = snapshots_up_to(BLOCKS_WRITTEN_TWICE);
    for mode in [MaintenanceMode::Background, MaintenanceMode::Lockstep] {
        for step in MAINTENANCE_STEPS {
            // A round deletes several files: the first journal is one of them, and not always the same.
            let occurrences = if step == WriteStep::ObsoleteFileDeletion {
                12
            } else {
                3
            };
            for occurrence in 1..=occurrences {
                let directory = TestDirectory::new("two-rounds");
                let fault = FaultPlan::stop_before(step, occurrence);
                let stopped = blocks_written_twice_until_fault(directory.path(), &fault, mode);
                let case = format!("{mode:?} {step:?} #{occurrence}");
                let Some(applied) = stopped else {
                    panic!("{case}: never reached");
                };
                let opened = PageStore::open(directory.path(), small_options());
                let (store, _) = opened.unwrap_or_else(|error| panic!("{case}: {error}"));
                assert_eq!(recovered_sequence(&store), applied, "{case}");
                assert_eq!(walk(&store), snapshots[applied], "{case}");
            }
        }
    }
}

/// Blocks come while a round waits before one of its deletions, and the store is killed there. Gives what the kill left, the set after the
/// last block, and how many blocks there were.
fn killed_before_deletion(occurrence: u32) -> (TestDirectory, Vec<(OutPoint, Coin)>, usize) {
    let directory = TestDirectory::new("old-journals");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let hold = FaultPlan::hold_before(WriteStep::ObsoleteFileDeletion, occurrence);
    let options = PageStoreOptions {
        faults: hold.clone(),
        ..options_in(MaintenanceMode::Background)
    };
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let mut applied = 0;
    let mut blocks_left = BLOCKS_AFTER_THE_ROUND;
    while blocks_left > 0 {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        applied += 1;
        assert!(applied < FAULT_BLOCKS_LIMIT, "#{occurrence} never came");
        if hold.is_holding() {
            blocks_left -= 1;
        } else {
            std::thread::sleep(TIME_FOR_A_ROUND);
        }
    }
    let killed = TestDirectory::new("old-journals-killed");
    copy_files(directory.path(), killed.path());
    hold.release();
    (killed, as_list(&generator.sorted_set), applied)
}

/// The first unit of each journal in `directory` that continues another, up to the block of its manifest; and that block.
fn first_units_and_written_block(directory: &Path) -> (Vec<u64>, u64) {
    let manifest = std::fs::read(directory.join("MANIFEST")).unwrap();
    let written = decode_manifest(&manifest).unwrap().commit.sequence;
    let is_a_first_unit = |unit: &u64| continuation_starting_at(directory, *unit).is_some();
    ((1..=written).filter(is_a_first_unit).collect(), written)
}

/// A journal of before may still be there, that starts before the block of the manifest: it is the first of all, and holds back none of
/// the blocks after it.
#[test]
fn inverse_blocks_applied_before_the_old_journals_are_deleted_are_kept() {
    let mut old_journals = 0;
    for occurrence in 1..=DELETIONS_OF_THE_FIRST_ROUNDS {
        let (killed, expected, applied) = killed_before_deletion(occurrence);
        old_journals += first_units_and_written_block(killed.path()).0.len();

        let (reopened, _) = PageStore::open(killed.path(), small_options()).unwrap();

        assert_eq!(recovered_sequence(&reopened), applied, "#{occurrence}");
        assert_eq!(walk(&reopened), expected, "#{occurrence}");
    }
    assert!(old_journals > 0, "no journal of before was met");
}

/// Everything is written after each block. The journal of one block, that the manifest has too, is not a part of the chain that was lost.
#[test]
fn neutral_a_journal_that_the_manifest_covers_is_not_said_to_be_lost() {
    let mut journals_of_one_block = 0;
    for occurrence in 1..=DELETIONS_OF_THE_FIRST_ROUNDS {
        let directory = TestDirectory::new("covered-journal");
        let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
        drop(load_engine(directory.path(), &generator, small_options()));
        let options = PageStoreOptions {
            faults: FaultPlan::stop_before(WriteStep::ObsoleteFileDeletion, occurrence),
            checkpoint_interval_units: 1,
            ..options_in(MaintenanceMode::Lockstep)
        };
        let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
        loop {
            let (changes, tag, _) = generator.next_block();
            if store.apply_block_at(&changes, tag).is_err() {
                break;
            }
        }
        drop(store);
        let (first_units, written) = first_units_and_written_block(directory.path());
        journals_of_one_block += usize::from(first_units.contains(&written));

        let (_, report) = PageStore::open(directory.path(), small_options()).unwrap();

        assert_eq!(report.journal.dropped_tail, None, "#{occurrence}");
    }
    assert!(journals_of_one_block > 0, "no journal of one block was met");
}

/// The journal of the last round has a damaged header, and says nothing any more. That of the round before starts at the same unit: it is
/// not taken in its place.
#[test]
fn breaking_a_damaged_header_does_not_bring_back_the_round_before() {
    let directory = TestDirectory::new("damaged-header");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let in_lockstep = options_in(MaintenanceMode::Lockstep);
    let (mut store, _) = PageStore::open(directory.path(), in_lockstep.clone()).unwrap();
    let (changes, tag, _) = generator.next_block();
    store.apply_block_at(&changes, tag).unwrap();
    store.checkpoint().unwrap();
    drop(store);
    let of_the_round_before = continuation_starting_at(directory.path(), 2).unwrap();

    // Killed once the second manifest is there, and before the journals that it covers are gone.
    let stopped = PageStoreOptions {
        faults: FaultPlan::stop_before(WriteStep::ObsoleteFileDeletion, 1),
        ..in_lockstep
    };
    let (mut killed, _) = PageStore::open(directory.path(), stopped).unwrap();
    let step = WriteStep::ObsoleteFileDeletion;
    assert_eq!(
        killed.checkpoint(),
        Err(EngineError::InjectedFault { step })
    );
    drop(killed);
    let mut damaged = files_with_extension(directory.path(), "journal");
    damaged.retain(|path| *path > of_the_round_before);
    damaged.retain(|path| starts_with_a_continuation(path));
    let [of_the_last_round] = &damaged[..] else {
        panic!("{damaged:?}");
    };
    let mut bytes = std::fs::read(of_the_last_round).unwrap();
    bytes[0] ^= 1;
    std::fs::write(of_the_last_round, bytes).unwrap();

    let (reopened, _) = PageStore::open(directory.path(), small_options()).unwrap();
    assert_eq!(recovered_sequence(&reopened), 1);
    assert_eq!(walk(&reopened), snapshots_up_to(1)[1]);
}

fn starts_with_a_continuation(path: &Path) -> bool {
    let bytes = std::fs::read(path).unwrap();
    matches!(
        decode_journal_frame(&bytes),
        Ok((JournalFrame::Continuation { .. }, _))
    )
}

/// The journal of `directory` whose header names `first_sequence`.
fn continuation_starting_at(directory: &Path, first_sequence: u64) -> Option<PathBuf> {
    for path in files_with_extension(directory, "journal") {
        let bytes = std::fs::read(&path).unwrap();
        if let Ok((
            JournalFrame::Continuation {
                first_sequence: found,
            },
            _,
        )) = decode_journal_frame(&bytes)
            && found == first_sequence
        {
            return Some(path);
        }
    }
    None
}

/// Makes `target` hold exactly the files of `source`.
fn copy_files(source: &Path, target: &Path) {
    let _was_there = std::fs::remove_dir_all(target).is_ok();
    std::fs::create_dir_all(target).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let path = entry.unwrap().path();
        std::fs::copy(&path, target.join(path.file_name().unwrap())).unwrap();
    }
}

fn file_length(path: &Path) -> usize {
    usize::try_from(std::fs::metadata(path).unwrap().len()).unwrap()
}

#[test]
fn derived_a_continuation_cut_at_every_byte_reopens_on_a_unit_boundary() {
    let snapshots = snapshots_up_to(6);
    let directory = TestDirectory::new("continuation-cut");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let options = PageStoreOptions {
        checkpoint_interval_units: 1_000,
        ..small_options()
    };
    let mut store = load_engine(directory.path(), &generator, options.clone());
    for _ in 0..3 {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }
    let round = store.checkpoint().unwrap();
    assert!(round.segments_merged > 0, "{round:?}");
    let continuation = continuation_starting_at(directory.path(), 4).unwrap();
    let mut unit_ends = vec![file_length(&continuation)];
    for _ in 0..3 {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        unit_ends.push(file_length(&continuation));
    }
    store.flush().unwrap();
    drop(store);
    let full_continuation = std::fs::read(&continuation).unwrap();
    for cut in (unit_ends[0]..=full_continuation.len()).rev() {
        std::fs::write(&continuation, &full_continuation[..cut]).unwrap();
        forget_what_was_synced(directory.path());
        let (reopened, report) = PageStore::open(directory.path(), options.clone()).unwrap();
        let complete_units = unit_ends.iter().filter(|end| **end <= cut).count() - 1;
        let expected = 3 + complete_units;
        assert_eq!(recovered_sequence(&reopened), expected, "cut at {cut}");
        assert_eq!(walk(&reopened), snapshots[expected], "cut at {cut}");
        // After the last unit, the mark that the flush left: whole, or a tail to cut.
        let is_on_boundary = unit_ends.contains(&cut) || cut == full_continuation.len();
        assert_eq!(
            report.journal.dropped_tail.is_none(),
            is_on_boundary,
            "cut at {cut}"
        );
    }
}

#[test]
fn derived_an_unsynced_merge_record_cut_at_every_byte_reopens_with_or_without_its_merge() {
    let snapshots = snapshots_up_to(6);
    let directory = TestDirectory::new("merge-record-cut");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let options = PageStoreOptions {
        checkpoint_interval_units: 1_000,
        ..small_options()
    };
    let mut store = load_engine(directory.path(), &generator, options.clone());
    for _ in 0..6 {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }
    store.flush().unwrap();
    drop(store);
    let faulty = PageStoreOptions {
        faults: FaultPlan::stop_before(WriteStep::MergeRecordSync, 1),
        ..options.clone()
    };
    let (mut faulty_store, _) = PageStore::open(directory.path(), faulty).unwrap();
    assert_eq!(
        faulty_store.checkpoint().err(),
        Some(EngineError::InjectedFault {
            step: WriteStep::MergeRecordSync
        })
    );
    drop(faulty_store);
    let continuation = continuation_starting_at(directory.path(), 7).unwrap();
    let full_continuation = std::fs::read(&continuation).unwrap();
    let header_end = decode_journal_frame(&full_continuation).unwrap().1;
    assert!(
        full_continuation.len() > header_end,
        "the record is written"
    );
    // Reopening with the whole record deletes the segment it replaced: every cut starts
    // from the directory as the crash left it.
    let crashed = TestDirectory::new("merge-record-cut-saved");
    copy_files(directory.path(), crashed.path());
    for cut in (header_end..=full_continuation.len()).rev() {
        copy_files(crashed.path(), directory.path());
        std::fs::write(&continuation, &full_continuation[..cut]).unwrap();
        let (reopened, report) = PageStore::open(directory.path(), options.clone()).unwrap();
        let is_whole = cut == full_continuation.len();
        assert_eq!(
            report.journal.merge_records,
            u64::from(is_whole),
            "cut at {cut}"
        );
        assert_eq!(recovered_sequence(&reopened), 6, "cut at {cut}");
        assert_eq!(walk(&reopened), snapshots[6], "cut at {cut}");
        let segment_files = files_with_extension(directory.path(), "segment").len();
        assert_eq!(
            segment_files,
            reopened.layer_counts().segments,
            "cut at {cut}: no leftover"
        );
    }
}

/// The child of the kill test: applies blocks with a sync after each, maintenance in the
/// background, and prints the sequence of each durable unit. Outside the kill test, it
/// does nothing.
#[test]
fn neutral_background_kill_test_child_does_nothing_unless_spawned() {
    let Some(directory) = std::env::var_os(CHILD_DIRECTORY_VARIABLE) else {
        return;
    };
    let directory = Path::new(&directory);
    let options = PageStoreOptions {
        durability: Durability::EveryUnit,
        ..options_in(MaintenanceMode::Background)
    };
    let (mut store, _) = PageStore::open(directory, options).unwrap();
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let already = recovered_sequence(&store);
    for _ in 0..already {
        generator.next_block();
    }
    for _ in already..CHILD_BLOCKS {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        println!("durable {}", store.last_commit().sequence);
    }
}

/// Runs the child until it is killed at `point`; returns the last sequence it reported durable.
fn run_child_and_kill(directory: &Path, point: KillPoint) -> usize {
    let mut child = test_as_child("neutral_background_kill_test_child_does_nothing_unless_spawned");
    child.env(CHILD_DIRECTORY_VARIABLE, directory);
    last_report_before_kill(child, "durable ", point)
}

#[test]
fn derived_kill_minus_9_with_background_maintenance_recovers_a_durable_state() {
    let snapshots = snapshots_up_to(CHILD_BLOCKS);
    let directory = TestDirectory::new("background-kill");
    drop(load_engine(
        directory.path(),
        &ChainGenerator::new(ENGINE_SEED, INITIAL_COINS),
        small_options(),
    ));
    let mut random = SeededRandom::new(ENGINE_SEED);
    let mut kills_mid_run = 0;
    for _ in 0..KILL_ROUNDS {
        let point = KillPoint::drawn(&mut random, CHILD_BLOCKS / KILL_ROUNDS);
        let last_durable = run_child_and_kill(directory.path(), point);
        let (store, _) = PageStore::open(directory.path(), small_options()).unwrap();
        let recovered = recovered_sequence(&store);
        assert!(
            recovered >= last_durable,
            "lost durable unit {last_durable}, recovered {recovered}"
        );
        assert_eq!(
            walk(&store),
            snapshots[recovered],
            "after a kill at {point:?}"
        );
        if recovered < CHILD_BLOCKS {
            kills_mid_run += 1;
        }
    }
    assert!(
        kills_mid_run > 0,
        "no kill landed before the end of the run"
    );
}

/// A store whose maintenance thread waits before it syncs the record of its first merge.
fn store_held_at_a_merge_record(label: &str) -> (TestDirectory, PageStore, FaultPlan) {
    let directory = TestDirectory::new(label);
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let hold = FaultPlan::hold_before(WriteStep::MergeRecordSync, 1);
    let options = PageStoreOptions {
        faults: hold.clone(),
        ..options_in(MaintenanceMode::Background)
    };
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    for _ in 0..UNITS_OF_THE_ROUND {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }
    let start = Instant::now();
    while !hold.is_holding() {
        store.maintain().unwrap();
        assert!(start.elapsed() < LONGEST_WAIT, "no merge was installed");
        std::thread::yield_now();
    }
    (directory, store, hold)
}

/// The system tells once of a write it lost: the next sync of the same file succeeds without the bytes. The one
/// that failed was the block's thread's; the maintenance thread's, right after, says nothing of the record of
/// the merge, and the segment it replaced stays. A power cut then takes the end of the journal.
#[test]
fn breaking_a_replaced_segment_stays_when_a_sync_of_the_journal_failed() {
    let (directory, mut store, hold) = store_held_at_a_merge_record("journal-not-synced");
    let step = WriteStep::JournalSync;
    hold.stop_at_the_next(step);
    assert_eq!(store.flush(), Err(EngineError::InjectedFault { step }));
    let segments = files_with_extension(directory.path(), "segment");

    hold.release();
    drop(store);

    assert_eq!(files_with_extension(directory.path(), "segment"), segments);
    let first_unit_lost = u64::try_from(UNITS_OF_THE_ROUND + 1).unwrap();
    let continuation = continuation_starting_at(directory.path(), first_unit_lost).unwrap();
    let written = std::fs::read(&continuation).unwrap();
    let header_end = decode_journal_frame(&written).unwrap().1;
    assert!(written.len() > header_end, "the record is written");
    std::fs::write(&continuation, &written[..header_end]).unwrap();
    let (reopened, _) = PageStore::open(directory.path(), small_options()).unwrap();
    assert_eq!(recovered_sequence(&reopened), UNITS_OF_THE_ROUND);
    let snapshots = snapshots_up_to(UNITS_OF_THE_ROUND);
    assert_eq!(walk(&reopened), snapshots[UNITS_OF_THE_ROUND]);
}

/// The same with a sync that succeeds: the segment goes, once the record is on the disk.
#[test]
fn neutral_a_replaced_segment_goes_when_the_journal_is_synced() {
    let (directory, mut store, hold) = store_held_at_a_merge_record("journal-synced");
    store.flush().unwrap();
    let segments = files_with_extension(directory.path(), "segment");

    hold.release();
    store.wait_for_maintenance().unwrap();
    drop(store);

    let left = files_with_extension(directory.path(), "segment");
    assert!(segments.iter().any(|segment| !left.contains(segment)));
    let (reopened, _) = PageStore::open(directory.path(), small_options()).unwrap();
    let snapshots = snapshots_up_to(UNITS_OF_THE_ROUND);
    assert_eq!(walk(&reopened), snapshots[UNITS_OF_THE_ROUND]);
}
