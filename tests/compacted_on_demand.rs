// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A set made as small as it can be when it is asked (`PageStore::compact`), and not only once its runs are large enough.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::num::NonZeroUsize;

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{PageStore, PageStoreOptions, RoundStart};
use support::chain_of_runs::{ChainOfRuns, options_of_runs};
use support::walk;

/// Few enough to wait on the disk: a round starts by itself at a quarter of the segments' bytes.
const FEW_RUNS: usize = 2;

fn options(faults: FaultPlan) -> PageStoreOptions {
    PageStoreOptions {
        round_start: RoundStart::AtAQuarter,
        ..options_of_runs(faults)
    }
}

/// A chain whose last blocks wait in runs, which no round takes in by itself.
fn chain_with_runs_that_wait(label: &str, faults: FaultPlan) -> ChainOfRuns {
    let mut chain = ChainOfRuns::opened_with(label, options(faults));
    for _ in 0..FEW_RUNS {
        assert!(chain.write_a_run());
    }
    chain.store().wait_for_maintenance().unwrap();
    assert_eq!(chain.store().layer_counts().runs, FEW_RUNS);
    chain
}

#[test]
fn passing_a_set_asked_to_be_compact_has_no_run_left() {
    let mut chain = chain_with_runs_that_wait("compact", FaultPlan::none());
    let bytes_before = chain.store().disk_usage().total_bytes();

    chain.store().compact().unwrap();

    assert_eq!(chain.store().layer_counts().runs, 0);
    assert!(chain.store().disk_usage().total_bytes() < bytes_before);
    let expected = chain.expected_set();
    assert_eq!(walk(chain.store()), expected);
}

/// The set is whole whatever stops the node in the middle: the next opening finds every coin.
#[test]
fn breaking_a_set_stopped_while_it_is_made_compact_opens_whole() {
    let faults = FaultPlan::none();
    let mut chain = chain_with_runs_that_wait("compact-stopped", faults.clone());
    faults.stop_at_the_next(WriteStep::ManifestRename);

    assert!(chain.store().compact().is_err());

    chain.close();
    let path = chain.directory.path();
    let (reopened, _) = PageStore::open(path, options(FaultPlan::none())).unwrap();
    assert_eq!(walk(&reopened), chain.expected_set());
}

#[test]
fn neutral_a_set_that_is_compact_keeps_its_files() {
    let mut chain = chain_with_runs_that_wait("compact-twice", FaultPlan::none());
    chain.store().compact().unwrap();
    let files = chain.segment_files();

    chain.store().compact().unwrap();

    assert_eq!(chain.segment_files(), files);
}

/// It was asked once: the runs written after wait again for a round of their own.
#[test]
fn inverse_the_runs_that_come_after_wait_as_before() {
    let mut chain = chain_with_runs_that_wait("compact-then-runs", FaultPlan::none());
    chain.store().compact().unwrap();

    assert!(chain.write_a_run());
    chain.store().wait_for_maintenance().unwrap();

    assert_eq!(chain.store().layer_counts().runs, 1);
}

/// The number of threads that read ahead is a matter of speed: the blocks give the same set.
#[test]
fn derived_the_threads_that_read_may_be_chosen_once_the_set_is_open() {
    let mut chain = chain_with_runs_that_wait("fewer-readers", FaultPlan::none());
    for threads in [1, 4] {
        let threads = NonZeroUsize::new(threads).unwrap();
        chain.store().set_read_ahead_threads(threads).unwrap();
        assert!(chain.write_a_run());
        let expected = chain.expected_set();
        assert_eq!(walk(chain.store()), expected);
    }
}
