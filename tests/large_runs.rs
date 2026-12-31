// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A run large enough for several threads: whatever wrote it, one thread or several, it holds the same
//! coins and the same deletions, and a stop at any of its steps leaves the set as it was.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep, decode_manifest};
use bitcoin2050_utxo_store::{MaintenanceMode, PageStore, PageStoreOptions};
use support::chain_of_runs::{
    ChainOfRuns, LONGEST_WAIT, options_of_runs, segment_files_in, wait_until_held,
};
use support::{files_with_extension, walk};

/// Blocks whose coins fill several of the small segments of these stores.
const BLOCKS_OF_A_LARGE_RUN: usize = 40;
/// The steps of a run's write that several threads reach, and how many times such a run reaches each at
/// least.
const STEPS_OF_THE_THREADS: [(WriteStep, u32); 3] = [
    (WriteStep::DeletionListWrite, 1),
    (WriteStep::RunChunkWrite, 12),
    (WriteStep::SegmentWrite, 3),
];
/// The first step of the thread that writes the deletions, which waits for no other.
const STOP_BEFORE_ANY_FILE: (WriteStep, u32) = (WriteStep::DeletionListWrite, 1);
/// The segments of the run written while its list of deletions is held.
const SEGMENTS_BESIDE_THE_LIST: usize = 2;

/// In lockstep one thread writes a run, whatever its size.
fn written_by_one_thread() -> PageStoreOptions {
    PageStoreOptions {
        maintenance: MaintenanceMode::Lockstep,
        ..options_of_runs(FaultPlan::none())
    }
}

/// The files of coins and of deletions that are in `directory`.
fn page_files_in(directory: &Path) -> BTreeSet<PathBuf> {
    ["segment", "deletions"]
        .iter()
        .flat_map(|extension| files_with_extension(directory, extension))
        .collect()
}

/// Those that its manifest names.
fn page_files_named_in(directory: &Path) -> BTreeSet<PathBuf> {
    let bytes = std::fs::read(directory.join("MANIFEST")).unwrap();
    let manifest = decode_manifest(&bytes).unwrap();
    let of_the_runs = manifest.runs.iter().flat_map(|run| &run.coins);
    let segments = manifest.segments.iter().chain(of_the_runs);
    let segments = segments.map(|segment| format!("{:016x}.segment", segment.number.0));
    let deletions = manifest.runs.iter();
    let deletions = deletions.map(|run| format!("{:016x}.deletions", run.deletions_number.0));
    segments
        .chain(deletions)
        .map(|name| directory.join(name))
        .collect()
}

/// The set after large runs is that of the blocks, before the rounds as after them and once reopened.
#[test]
fn passing_large_runs_hold_what_the_blocks_changed() {
    let options = options_of_runs(FaultPlan::none());
    let mut chain = ChainOfRuns::opened_with("large-runs", options.clone());
    for _ in 0..4 {
        assert!(chain.write_a_run_of(BLOCKS_OF_A_LARGE_RUN));
        let expected = chain.expected_set();
        assert_eq!(walk(chain.store()), expected);
    }
    chain.store().wait_for_maintenance().unwrap();
    let expected = chain.expected_set();
    assert_eq!(walk(chain.store()), expected);
    chain.close();

    let (reopened, _) = PageStore::open(chain.directory.path(), options).unwrap();
    assert_eq!(walk(&reopened), expected);
}

/// Stopped at any step of any of its threads, the write fails, names the step, and leaves the set before it.
#[test]
fn breaking_a_large_run_cut_at_any_step_leaves_the_set_before_it() {
    for (step, occurrences) in STEPS_OF_THE_THREADS {
        for occurrence in 1..=occurrences {
            let label = format!("{step:?}, {occurrence}");
            let faults = FaultPlan::stop_before(step, occurrence);
            let mut chain = ChainOfRuns::opened_with("large-run-cut", options_of_runs(faults));
            let set_before = chain.expected_set();

            assert!(!chain.write_a_run_of(BLOCKS_OF_A_LARGE_RUN), "{label}");

            let refused = chain.store().flush_young_zone().unwrap_err().to_string();
            assert!(refused.contains(&format!("{step:?}")), "{label}: {refused}");
            chain.close();
            let options = options_of_runs(FaultPlan::none());
            let (mut reopened, report) = PageStore::open(chain.directory.path(), options).unwrap();
            // The blocks are in the journals: they are applied again, whatever the run came to.
            assert_eq!(walk(&reopened), chain.expected_set(), "{label}");
            assert_ne!(set_before, chain.expected_set());
            // The threads start together: at the first of these stops, the others may not have made a file yet.
            let may_have_no_file = (step, occurrence) == STOP_BEFORE_ANY_FILE;
            assert!(
                may_have_no_file || !report.deleted_files.is_empty(),
                "{label}"
            );
            reopened.wait_for_maintenance().unwrap();
            drop(reopened);
            let directory = chain.directory.path();
            assert_eq!(
                page_files_in(directory),
                page_files_named_in(directory),
                "{label}"
            );
        }
    }
}

/// One thread or several write the same coins and the same deletions.
#[test]
fn neutral_the_number_of_threads_changes_no_coin() {
    let mut sets = Vec::new();
    for options in [options_of_runs(FaultPlan::none()), written_by_one_thread()] {
        let mut chain = ChainOfRuns::opened_with("threads-of-a-run", options);
        for _ in 0..3 {
            assert!(chain.write_a_run_of(BLOCKS_OF_A_LARGE_RUN));
        }
        chain.store().wait_for_maintenance().unwrap();
        sets.push(walk(chain.store()));
    }
    assert_eq!(sets[0], sets[1]);
}

/// Blocks undone right after a large run take their coins back out of it.
#[test]
fn inverse_blocks_undone_after_a_large_run_give_the_set_before_them() {
    let options = options_of_runs(FaultPlan::none());
    let mut chain = ChainOfRuns::opened_with("large-run-undone", options);
    assert!(chain.write_a_run_of(BLOCKS_OF_A_LARGE_RUN));
    let set_before = chain.expected_set();

    chain.apply_and_undo_a_block();

    assert_eq!(walk(chain.store()), set_before);
}

/// While the thread of the deletions stands still, others write the coins: they are several.
#[test]
fn derived_the_coins_are_written_beside_the_deletions() {
    let hold = FaultPlan::hold_before(WriteStep::DeletionListWrite, 1);
    let mut chain = ChainOfRuns::opened_with("coins-beside", options_of_runs(hold.clone()));
    let directory = chain.directory.path().to_path_buf();
    let segments_before = chain.segment_files();
    let coins_written = thread::spawn(move || {
        wait_until_held(&hold);
        let is_written = wait_until(|| {
            let segments = segment_files_in(&directory);
            segments.difference(&segments_before).count() >= SEGMENTS_BESIDE_THE_LIST
        });
        hold.release();
        is_written
    });

    assert!(chain.write_a_run_of(BLOCKS_OF_A_LARGE_RUN));

    assert!(coins_written.join().unwrap(), "one thread wrote the run");
    let expected = chain.expected_set();
    assert_eq!(walk(chain.store()), expected);
}

/// Whether `is_reached` came true soon enough.
fn wait_until(is_reached: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < LONGEST_WAIT / 2 {
        if is_reached() {
            return true;
        }
        thread::sleep(Duration::from_millis(1));
    }
    false
}
