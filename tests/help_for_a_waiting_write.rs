// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A write that waits for the runs to be taken in has more threads take them: the round goes on at more
//! places at once, and at one again after it.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{MaintenanceMode, PageStore, PageStoreOptions};
use support::chain_of_runs::{
    ChainOfRuns, LONGEST_WAIT, options_of_runs, segment_files_in, wait_until_held,
};
use support::walk;

/// Several segments for the set, and one for each run.
const SEGMENT_BYTES: u64 = 24 * 1024;
/// A run of these blocks holds more than a tenth of the set, which starts a round, and less than a fifth.
/// Two of them stop a write.
const BLOCKS_OF_A_RUN: usize = 18;
/// The first segment written after that of the first run: the first step of the round.
const FIRST_STEP_OF_THE_ROUND: u32 = 2;
/// The segments that others replace while the first step is held.
const SEGMENTS_OF_THE_HELP: usize = 3;
/// Long enough for every step of a round of these small stores.
const TIME_FOR_A_ROUND: Duration = Duration::from_millis(500);

/// One thread alone always compacts: a step held holds the round, unless others help.
fn one_compacting_thread(faults: FaultPlan) -> PageStoreOptions {
    PageStoreOptions {
        compacting_threads: NonZeroUsize::MIN,
        segment_target_bytes: SEGMENT_BYTES,
        ..options_of_runs(faults)
    }
}

/// A store whose only compacting thread is held in the first step of its first round, a second run
/// written beside it: the next write waits for the round.
struct HeldRound {
    chain: ChainOfRuns,
    hold: FaultPlan,
    /// The segments of the set before the round.
    segments_before: BTreeSet<OsString>,
}

impl HeldRound {
    fn started_in(label: &str) -> HeldRound {
        let hold = FaultPlan::hold_before(WriteStep::SegmentWrite, FIRST_STEP_OF_THE_ROUND);
        let mut chain = ChainOfRuns::opened_with(label, one_compacting_thread(hold.clone()));
        let segments_before = chain.segment_files();
        assert!(chain.write_a_run_of(BLOCKS_OF_A_RUN));
        wait_until_held(&hold);
        assert!(chain.write_a_run_of(BLOCKS_OF_A_RUN));
        HeldRound {
            chain,
            hold,
            segments_before,
        }
    }

    fn segments_replaced(&self) -> usize {
        let left = self.chain.segment_files();
        self.segments_before.difference(&left).count()
    }

    /// Lets the held step go once others replaced some segments, or after [`LONGEST_WAIT`]; whether they did
    /// before.
    fn release_once_helped(&self) -> JoinHandle<bool> {
        let directory: PathBuf = self.chain.directory.path().to_path_buf();
        let segments_before = self.segments_before.clone();
        let hold = self.hold.clone();
        thread::spawn(move || {
            let start = Instant::now();
            let mut is_helped = false;
            while !is_helped && start.elapsed() < LONGEST_WAIT / 2 {
                let left = segment_files_in(&directory);
                is_helped = segments_before.difference(&left).count() >= SEGMENTS_OF_THE_HELP;
                thread::sleep(Duration::from_millis(1));
            }
            hold.release();
            is_helped
        })
    }
}

/// The only compacting thread stands still, a write waits for the round: other threads take its other steps.
#[test]
fn passing_a_waiting_write_has_other_threads_take_the_steps_of_the_round() {
    let mut round = HeldRound::started_in("helped");
    let helped = round.release_once_helped();

    assert!(round.chain.write_a_run());

    assert!(helped.join().unwrap(), "no step beside the held one");
    round.chain.store().wait_for_maintenance().unwrap();
    let waits = round.chain.store().statistics().maintenance_waits;
    assert!(waits.too_large_runs > Duration::ZERO);
    let expected = round.chain.expected_set();
    assert_eq!(walk(round.chain.store()), expected);
}

/// While no write waits, the processors are left to the caller: nobody helps.
#[test]
fn neutral_without_a_waiting_write_nobody_helps() {
    let round = HeldRound::started_in("not-helped");

    thread::sleep(TIME_FOR_A_ROUND);

    assert_eq!(round.segments_replaced(), 0);
}

/// A step that fails in a helping thread stops the store, tells the write, and leaves a whole set.
#[test]
fn breaking_a_failure_of_the_help_reaches_the_waiting_write() {
    for step in [
        WriteStep::SegmentWrite,
        WriteStep::ManifestWrite,
        WriteStep::ManifestRename,
        WriteStep::ObsoleteFileDeletion,
    ] {
        let mut round = HeldRound::started_in("help-fails");
        round.hold.stop_at_the_next(step);

        assert!(!round.chain.write_a_run(), "{step:?}");

        let refused = round.chain.store().wait_for_maintenance().unwrap_err();
        assert!(
            refused.to_string().contains(&format!("{step:?}")),
            "{refused}"
        );
        round.chain.close();
        let options = one_compacting_thread(FaultPlan::none());
        let (reopened, _) = PageStore::open(round.chain.directory.path(), options).unwrap();
        let height = reopened.last_commit().tag.height;
        assert_eq!(walk(&reopened), round.chain.set_at(height), "{step:?}");
    }
}

/// With or without help, or in lockstep, the same blocks give the same set.
#[test]
fn derived_the_help_changes_no_coin() {
    let mut sets = Vec::new();
    for maintenance in [MaintenanceMode::Background, MaintenanceMode::Lockstep] {
        let options = PageStoreOptions {
            maintenance,
            ..one_compacting_thread(FaultPlan::none())
        };
        let mut chain = ChainOfRuns::opened_with("same-set", options);
        for _ in 0..12 {
            assert!(chain.write_a_run_of(BLOCKS_OF_A_RUN));
        }
        chain.store().wait_for_maintenance().unwrap();
        assert!(chain.store().statistics().segments_compacted > 0);
        assert_eq!(walk(chain.store()), chain.expected_set());
        sets.push(walk(chain.store()));
    }
    assert_eq!(sets[0], sets[1]);
}
