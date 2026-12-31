// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A store that stays open for weeks replaces its files again and again. One that it no longer needs is let go of: held
//! open, it would count among those a program may have, and keep its place on the disk after its name is gone.
#![cfg(unix)]
#![allow(clippy::unwrap_used, reason = "a test stops at the first surprise")]

mod support;

use bitcoin2050_utxo_store::test_support::FaultPlan;
use support::chain_of_runs::{ChainOfRuns, options_of_runs};
use support::files_with_extension;

/// The journal, the lock, and what the system opens to list its own files.
const MOST_OTHER_FILES: usize = 10;

fn open_files() -> usize {
    std::fs::read_dir("/dev/fd").unwrap().count()
}

/// Alone in its program: the files of another test would be counted too.
#[test]
fn derived_the_files_that_were_replaced_are_let_go_of() {
    let before = open_files();
    let options = options_of_runs(FaultPlan::none());
    let mut chain = ChainOfRuns::opened_with("files-let-go", options);
    let first_segments = chain.segment_files();

    assert!(chain.write_runs_until_replaced(&first_segments));
    chain.store().wait_for_maintenance().unwrap();

    let statistics = chain.store().statistics();
    assert!(statistics.runs_merged > 0 && statistics.segments_compacted > 0);
    let directory = chain.directory.path();
    let on_the_disk: usize = ["segment", "deletions"]
        .map(|extension| files_with_extension(directory, extension).len())
        .iter()
        .sum();
    let held = open_files() - before;
    assert!(
        held <= on_the_disk + MOST_OTHER_FILES,
        "{held} files held, {on_the_disk} on the disk"
    );
}
