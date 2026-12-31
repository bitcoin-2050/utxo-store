// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A script table made while the rounds go on: they never wait for it, it reads what they leave, and
//! a stop at any step of either leaves a whole set.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::thread;
use std::time::Duration;

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{MaintenanceMode, PageStore, PageStoreOptions};
use support::chain_of_runs::{ChainOfRuns, MOST_RUNS, options_of_runs, wait_until_held};
use support::walk;

/// Long enough to make the table of one of these small stores.
const TIME_FOR_A_TABLE: Duration = Duration::from_millis(300);

/// Starts a table, and waits until its thread is held.
fn start_a_held_table(chain: &mut ChainOfRuns, hold: &FaultPlan) {
    chain.store().start_script_table_rebuild().unwrap();
    wait_until_held(hold);
}

/// While the walk of a table stands still, a whole round takes the place of every segment that the walk
/// started with. The blocks wait for none of it.
#[test]
fn passing_rounds_go_on_while_a_table_is_made() {
    let hold = FaultPlan::hold_before(WriteStep::TablePartRead, 3);
    let mut chain = ChainOfRuns::opened_with("round-beside", options_of_runs(hold.clone()));
    start_a_held_table(&mut chain, &hold);
    let first_segments = chain.segment_files();

    let is_replaced = chain.write_runs_until_replaced(&first_segments);

    assert!(is_replaced, "no round went to its end beside the table");
    assert!(chain.store().is_table_rebuild_in_progress());
    let expected = chain.expected_set();
    assert_eq!(walk(chain.store()), expected);
}

/// A table whose first parts were read before a round, and the others after it, holds what the pages
/// hold by then: it is made, used by the next round, and changes no coin.
#[test]
fn inverse_a_table_that_ends_after_the_rounds_is_used_by_the_next_one() {
    let hold = FaultPlan::hold_before(WriteStep::TablePartRead, 3);
    let mut chain = ChainOfRuns::opened_with("table-after", options_of_runs(hold.clone()));
    start_a_held_table(&mut chain, &hold);
    let first_segments = chain.segment_files();
    assert!(chain.write_runs_until_replaced(&first_segments));

    hold.release();
    chain.store().wait_for_maintenance().unwrap();

    let report = chain.store().take_table_report().unwrap();
    assert!(report.entries > 0 && report.coins_walked > 0);
    let segments_before = chain.segment_files();
    assert!(chain.write_runs_until_replaced(&segments_before));
    chain.store().wait_for_maintenance().unwrap();
    assert_eq!(chain.store().segments_on_older_tables(), 0);
    let expected = chain.expected_set();
    assert_eq!(walk(chain.store()), expected);
    chain.close();
    let (reopened, _) =
        PageStore::open(chain.directory.path(), options_of_runs(FaultPlan::none())).unwrap();
    assert_eq!(walk(&reopened), expected);
}

/// A store closed during the walk of a table ends it at the next part, instead of reading the whole set: the
/// next opening says that a table is still to be made.
#[test]
fn inverse_a_store_closed_during_the_walk_ends_it_there() {
    let hold = FaultPlan::hold_before(WriteStep::TablePartRead, 3);
    let mut chain = ChainOfRuns::opened_with("closed-during-table", options_of_runs(hold.clone()));
    start_a_held_table(&mut chain, &hold);

    // Closing lets the held thread go.
    chain.close();

    let opened = PageStore::open(chain.directory.path(), options_of_runs(FaultPlan::none()));
    let (reopened, report) = opened.unwrap();
    assert!(report.was_table_rebuild_cut_short);
    assert_eq!(walk(&reopened), chain.expected_set());
}

/// Asked for while another is being made, a table is not made beside it.
#[test]
fn neutral_two_tables_are_never_made_at_once() {
    let hold = FaultPlan::hold_before(WriteStep::TablePartRead, 3);
    let mut chain = ChainOfRuns::opened_with("two-tables", options_of_runs(hold.clone()));
    start_a_held_table(&mut chain, &hold);

    chain.store().start_script_table_rebuild().unwrap();
    thread::sleep(TIME_FOR_A_TABLE);

    assert_eq!(chain.store().take_table_report(), None);
    assert!(chain.store().is_table_rebuild_in_progress());
}

/// Cut at any of its durable steps while a table is being made, a round or a run leaves the set of one of
/// the runs, and the opening says that a table was cut short.
#[test]
fn breaking_a_round_cut_beside_a_table_leaves_a_whole_set() {
    let steps = [
        WriteStep::SegmentWrite,
        WriteStep::DeletionListWrite,
        WriteStep::ManifestWrite,
        WriteStep::ManifestRename,
        WriteStep::ObsoleteFileDeletion,
    ];
    for step in steps {
        for runs_before in [0, 7, 19] {
            let label = format!("{step:?} after {runs_before} runs");
            let hold = FaultPlan::hold_before(WriteStep::TablePartRead, 3);
            let mut chain =
                ChainOfRuns::opened_with("cut-beside-table", options_of_runs(hold.clone()));
            start_a_held_table(&mut chain, &hold);
            for _ in 0..runs_before {
                assert!(chain.write_a_run(), "{label}");
            }

            hold.stop_at_the_next(step);
            while chain.write_a_run() {}
            chain.close();

            let (reopened, report) =
                PageStore::open(chain.directory.path(), options_of_runs(FaultPlan::none()))
                    .unwrap();
            let height = reopened.last_commit().tag.height;
            assert_eq!(
                walk(&reopened),
                chain.set_at(height),
                "{label}: at {height}"
            );
            assert!(report.was_table_rebuild_cut_short, "{label}");
        }
    }
}

/// With nothing else going on, the table made beside the store is the one made while it waits.
#[test]
fn neutral_a_table_made_beside_a_still_store_is_the_same() {
    let mut reports = Vec::new();
    for is_made_beside in [true, false] {
        let mut chain = ChainOfRuns::opened_with("same-table", options_of_runs(FaultPlan::none()));
        for _ in 0..5 {
            assert!(chain.write_a_run());
        }
        chain.store().wait_for_maintenance().unwrap();
        let report = if is_made_beside {
            chain.store().start_script_table_rebuild().unwrap();
            chain.store().wait_for_maintenance().unwrap();
            chain.store().take_table_report().unwrap()
        } else {
            chain.store().rebuild_script_table().unwrap()
        };
        assert_eq!(report.entries, chain.store().script_table().len());
        reports.push(report);
    }
    assert_eq!(reports[0], reports[1]);
}

/// In lockstep the jobs follow one order: the table is made when the call returns, with no round beside it.
#[test]
fn derived_in_lockstep_the_table_is_made_when_the_call_returns() {
    let options = PageStoreOptions {
        maintenance: MaintenanceMode::Lockstep,
        ..options_of_runs(FaultPlan::none())
    };
    let mut chain = ChainOfRuns::opened_with("table-in-lockstep", options);
    assert!(chain.write_a_run());

    chain.store().start_script_table_rebuild().unwrap();

    assert!(chain.store().take_table_report().is_some());
    assert!(!chain.store().is_table_rebuild_in_progress());
}

/// Tables asked for one after the other while runs, merges and rounds never stop: no part of a walk finds a
/// file missing, and each table is made.
#[test]
fn derived_tables_made_one_after_the_other_beside_the_rounds_miss_no_file() {
    let mut chain = ChainOfRuns::opened_with("many-tables", options_of_runs(FaultPlan::none()));
    let mut tables_made = 0;
    for _ in 0..MOST_RUNS {
        assert!(chain.write_a_run());
        if chain.store().take_table_report().is_some() {
            tables_made += 1;
        }
        chain.store().start_script_table_rebuild().unwrap();
    }

    chain.store().wait_for_maintenance().unwrap();

    assert!(tables_made > 1, "{tables_made}");
    assert!(chain.store().statistics().segments_compacted > 0);
    let expected = chain.expected_set();
    assert_eq!(walk(chain.store()), expected);
}
