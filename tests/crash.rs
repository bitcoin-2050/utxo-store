// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Crashes at every point: a fault before each durable step, a journal cut at every
//! byte, a damaged frame, and a real `kill -9` of a child process. Each time the engine
//! reopens on a state equal, coin for coin, to the reference after the same blocks.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::path::Path;

use bitcoin2050_utxo_store::error::{JournalFrameError, TailReason};
use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{Coin, Durability, EngineError, OutPoint, PageStore};
use support::killed_child::{KillPoint, last_report_before_kill, test_as_child};
use support::{
    ChainGenerator, ENGINE_SEED, SeededRandom, TestDirectory, as_list, forget_what_was_synced,
    load_engine, small_options, walk,
};

const INITIAL_COINS: usize = 800;
const CHILD_DIRECTORY_VARIABLE: &str = "UTXO_STORE_KILL_TEST_DIRECTORY";
const CHILD_BLOCKS: usize = 400;
const KILL_ROUNDS: usize = 6;

/// The set after each number of blocks, from 0.
fn snapshots_up_to(seed: u64, block_count: usize) -> Vec<Vec<(OutPoint, Coin)>> {
    let mut generator = ChainGenerator::new(seed, INITIAL_COINS);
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

/// Applies blocks until the planned fault stops the engine; returns how many blocks the
/// generator produced, `None` when the fault was never reached.
fn run_until_fault(directory: &Path, fault: FaultPlan, durability: Durability) -> Option<usize> {
    let generator_template = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory, &generator_template, small_options()));
    let mut options = small_options();
    options.faults = fault;
    options.durability = durability;
    let (mut store, _) = PageStore::open(directory, options).unwrap();
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    for produced in 1..=30 {
        let (changes, tag, _) = generator.next_block();
        if store.apply_block_at(&changes, tag).is_err() {
            return Some(produced);
        }
    }
    None
}

#[test]
fn derived_fault_before_each_write_step_reopens_on_a_committed_state() {
    let snapshots = snapshots_up_to(ENGINE_SEED, 30);
    let steps = [
        (WriteStep::JournalAppend, Durability::AtCheckpoints),
        (WriteStep::JournalSync, Durability::EveryUnit),
        (WriteStep::SegmentWrite, Durability::AtCheckpoints),
        (WriteStep::CheckpointJournalWrite, Durability::AtCheckpoints),
        (WriteStep::ManifestWrite, Durability::AtCheckpoints),
        (WriteStep::ManifestRename, Durability::AtCheckpoints),
        (WriteStep::ObsoleteFileDeletion, Durability::AtCheckpoints),
    ];
    for (step, durability) in steps {
        for occurrence in 1..=3 {
            let directory = TestDirectory::new("fault");
            let fault = FaultPlan::stop_before(step, occurrence);
            let produced = run_until_fault(directory.path(), fault, durability)
                .unwrap_or_else(|| panic!("{step:?} #{occurrence} was never reached"));
            let (store, _) = PageStore::open(directory.path(), small_options()).unwrap();
            let recovered = recovered_sequence(&store);
            assert!(recovered <= produced, "{step:?} #{occurrence}");
            assert!(
                recovered + 1 >= produced,
                "{step:?} #{occurrence}: lost committed blocks"
            );
            assert_eq!(walk(&store), snapshots[recovered], "{step:?} #{occurrence}");
        }
    }
}

#[test]
fn derived_journal_cut_at_every_byte_reopens_on_a_unit_boundary() {
    let directory = TestDirectory::new("cut");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut options = small_options();
    options.checkpoint_interval_units = 1_000;
    let mut writing_store = load_engine(directory.path(), &generator, options.clone());
    let mut unit_ends = vec![writing_store.disk_usage().journal_bytes];
    let mut snapshots = vec![as_list(&generator.sorted_set)];
    for _ in 0..3 {
        let (changes, tag, _) = generator.next_block();
        writing_store.apply_block_at(&changes, tag).unwrap();
        unit_ends.push(writing_store.disk_usage().journal_bytes);
        snapshots.push(as_list(&generator.sorted_set));
    }
    writing_store.flush().unwrap();
    drop(writing_store);
    let journal_path = journal_path_of(directory.path());
    let full_journal = std::fs::read(&journal_path).unwrap();
    let checkpoint_end = usize::try_from(unit_ends[0]).unwrap();
    for cut in (checkpoint_end..=full_journal.len()).rev() {
        std::fs::write(&journal_path, &full_journal[..cut]).unwrap();
        forget_what_was_synced(directory.path());
        let (store, report) = PageStore::open(directory.path(), options.clone()).unwrap();
        let complete_units = unit_ends
            .iter()
            .filter(|end| usize::try_from(**end).unwrap() <= cut)
            .count()
            - 1;
        assert_eq!(recovered_sequence(&store), complete_units, "cut at {cut}");
        assert_eq!(walk(&store), snapshots[complete_units], "cut at {cut}");
        // After the last unit, the mark that the flush left: whole, or a tail to cut.
        let is_on_boundary = cut == full_journal.len()
            || unit_ends
                .iter()
                .any(|end| usize::try_from(*end).unwrap() == cut);
        assert_eq!(
            report.journal.dropped_tail.is_none(),
            is_on_boundary,
            "cut at {cut}"
        );
    }
    std::fs::write(&journal_path, &full_journal[..checkpoint_end - 1]).unwrap();
    forget_what_was_synced(directory.path());
    let opened = PageStore::open(directory.path(), options);
    assert_eq!(
        opened.err(),
        Some(EngineError::CheckpointUnitMissing {
            expected_sequence: 0
        })
    );
}

fn journal_path_of(directory: &Path) -> std::path::PathBuf {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "journal")
        })
        .unwrap()
}

#[test]
fn breaking_damaged_journal_frame_drops_the_tail_with_its_reason() {
    let directory = TestDirectory::new("damaged-frame");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut options = small_options();
    options.checkpoint_interval_units = 1_000;
    let mut writing_store = load_engine(directory.path(), &generator, options.clone());
    let mut unit_ends = vec![writing_store.disk_usage().journal_bytes];
    let mut snapshots = vec![as_list(&generator.sorted_set)];
    for _ in 0..3 {
        let (changes, tag, _) = generator.next_block();
        writing_store.apply_block_at(&changes, tag).unwrap();
        unit_ends.push(writing_store.disk_usage().journal_bytes);
        snapshots.push(as_list(&generator.sorted_set));
    }
    drop(writing_store);
    let journal_path = journal_path_of(directory.path());
    let mut journal = std::fs::read(&journal_path).unwrap();
    let inside_second_block = usize::try_from(unit_ends[1]).unwrap() + 6;
    journal[inside_second_block] ^= 0x40;
    std::fs::write(&journal_path, &journal).unwrap();
    let (store, report) = PageStore::open(directory.path(), options).unwrap();
    assert_eq!(recovered_sequence(&store), 1);
    assert_eq!(walk(&store), snapshots[1]);
    let dropped_bytes = u64::try_from(journal.len()).unwrap() - unit_ends[1];
    assert!(
        matches!(
            report.journal.dropped_tail,
            Some((bytes, TailReason::Frame(JournalFrameError::ChecksumMismatch { .. }))) if bytes == dropped_bytes
        ),
        "{:?}",
        report.journal.dropped_tail
    );
}

/// The child of the kill test: applies blocks with a sync after each, and prints the
/// sequence of each durable unit. Outside the kill test, it does nothing.
#[test]
fn neutral_kill_test_child_does_nothing_unless_spawned() {
    let Some(directory) = std::env::var_os(CHILD_DIRECTORY_VARIABLE) else {
        return;
    };
    let directory = Path::new(&directory);
    let mut options = small_options();
    options.durability = Durability::EveryUnit;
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
    let mut child = test_as_child("neutral_kill_test_child_does_nothing_unless_spawned");
    child.env(CHILD_DIRECTORY_VARIABLE, directory);
    last_report_before_kill(child, "durable ", point)
}

#[test]
fn derived_kill_minus_9_at_random_moments_recovers_a_durable_state() {
    let snapshots = snapshots_up_to(ENGINE_SEED, CHILD_BLOCKS);
    let directory = TestDirectory::new("kill");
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

/// A block whose unit is in the journal is applied; when the checkpoint after it fails, the caller
/// still gets what it spent, and the next call reports the failure.
#[test]
fn breaking_a_failed_checkpoint_still_returns_the_spent_coins_of_its_committed_block() {
    let snapshots = snapshots_up_to(ENGINE_SEED, 4);
    let directory = TestDirectory::new("checkpoint-after-commit");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let mut options = small_options();
    options.faults = FaultPlan::stop_before(WriteStep::CheckpointJournalWrite, 1);
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let mut last = None;
    for _ in 0..small_options().checkpoint_interval_units {
        let (changes, tag, reference_spent) = generator.next_block();
        let spent = store.apply_block_at(&changes, tag).unwrap();
        assert_eq!(spent, reference_spent);
        last = Some((changes, spent));
    }
    let (next_changes, next_tag, _) = generator.next_block();
    assert_eq!(
        store.apply_block_at(&next_changes, next_tag),
        Err(bitcoin2050_utxo_store::ApplyError::Storage {
            description: EngineError::Stopped {
                first_failure: EngineError::InjectedFault {
                    step: WriteStep::CheckpointJournalWrite
                }
                .to_string()
            }
            .to_string()
        })
    );
    drop(store);
    let (mut reopened, _) = PageStore::open(directory.path(), small_options()).unwrap();
    assert_eq!(recovered_sequence(&reopened), 4);
    assert_eq!(walk(&reopened), snapshots[4]);
    let (changes, spent) = last.unwrap();
    let last_tag = reopened.last_commit().tag;
    let previous_tag = bitcoin2050_utxo_store::BlockTag::default();
    reopened
        .undo_block_at(&changes, &spent, last_tag, previous_tag)
        .unwrap();
    assert_eq!(
        walk(&reopened),
        snapshots[3],
        "the returned spent coins undo the block"
    );
}
