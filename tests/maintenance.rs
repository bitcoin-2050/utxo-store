// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Rounds of maintenance on their own thread, each merge committed on its own. The store stays
//! equal to the reference block after block, one merge at a time has its files on the disk, and a
//! maintenance held indefinitely never stops a block from being applied.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use bitcoin2050_utxo_store::error::MergeRecordFault;
use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{
    ApplyError, EngineError, MaintenanceMode, PageStore, PageStoreOptions, UtxoStore,
};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, load_engine, small_options, walk,
};

const INITIAL_COINS: usize = 900;
/// Blocks between two points where a background test waits for the round in progress:
/// tiny blocks apply in microseconds and a round takes several syncs, so without these
/// points one round would span the whole test.
const BLOCKS_BETWEEN_WAITS: usize = 10;
/// How long a test polls `maintain` for a maintenance failure before declaring it lost.
const FAILURE_POLL_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);
/// Far more than a merge of these small stores takes.
const TIME_FOR_A_MERGE: std::time::Duration = std::time::Duration::from_millis(50);
/// A thread left behind may be quick: one store would not always show it.
const STORES_CLOSED_AT_WORK: usize = 10;

fn background_options() -> PageStoreOptions {
    PageStoreOptions {
        maintenance: MaintenanceMode::Background,
        ..small_options()
    }
}

/// An engine loaded with the generator's set, then reopened with `options`.
fn engine_and_chain(
    label: &str,
    options: PageStoreOptions,
) -> (TestDirectory, PageStore, ChainGenerator) {
    let directory = TestDirectory::new(label);
    let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let (store, _) = PageStore::open(directory.path(), options).unwrap();
    (directory, store, generator)
}

#[test]
fn passing_background_maintenance_matches_the_reference_block_by_block() {
    let (_directory, mut store, mut generator) =
        engine_and_chain("background", background_options());
    for block in 1..=80 {
        let (changes, tag, reference_spent) = generator.next_block();
        assert_eq!(
            store.apply_block_at(&changes, tag).unwrap(),
            reference_spent
        );
        assert_eq!(store.coin_count(), generator.reference.coin_count());
        if block % BLOCKS_BETWEEN_WAITS == 0 {
            store.wait_for_maintenance().unwrap();
        }
    }
    store.wait_for_maintenance().unwrap();
    let statistics = store.statistics();
    assert!(statistics.checkpoints >= 4, "{statistics:?}");
    assert!(statistics.merges_installed > 0, "{statistics:?}");
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

fn wait_until_the_fault_is_reported(store: &mut PageStore) {
    let poll_start = std::time::Instant::now();
    while store.maintain().is_ok() {
        assert!(
            poll_start.elapsed() < FAILURE_POLL_LIMIT,
            "fault never reported"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
fn breaking_a_maintenance_fault_stops_the_engine_at_the_next_call_with_its_cause() {
    let options = PageStoreOptions {
        faults: FaultPlan::stop_before(WriteStep::SegmentWrite, 1),
        ..background_options()
    };
    let (directory, mut store, mut generator) = engine_and_chain("background-fault", options);
    // Enough blocks for a checkpoint. The thread that makes it may meet the fault before they are all applied.
    let enough_blocks = 10;
    let mut applied_blocks = 0;
    let refusal = loop {
        if applied_blocks == enough_blocks {
            wait_until_the_fault_is_reported(&mut store);
        }
        let (changes, tag, _) = generator.next_block();
        match store.apply_block_at(&changes, tag) {
            Ok(_) => applied_blocks += 1,
            Err(refusal) => break refusal,
        }
        assert!(
            applied_blocks <= enough_blocks,
            "a call after the fault was taken"
        );
    };
    let cause = EngineError::InjectedFault {
        step: WriteStep::SegmentWrite,
    };
    let stopped = EngineError::Stopped {
        first_failure: cause.to_string(),
    };
    assert_eq!(
        refusal,
        ApplyError::Storage {
            description: stopped.to_string()
        }
    );
    drop(store);
    let (reopened, _) = PageStore::open(directory.path(), small_options()).unwrap();
    let recovered = usize::try_from(reopened.last_commit().sequence).unwrap();
    assert_eq!(
        recovered, applied_blocks,
        "every block that returned is kept"
    );
}

#[test]
fn neutral_background_lockstep_and_no_maintenance_give_the_same_set() {
    let no_maintenance = PageStoreOptions {
        checkpoint_interval_units: u64::MAX,
        ..small_options()
    };
    let modes = [background_options(), small_options(), no_maintenance];
    let mut walks = Vec::new();
    for (position, options) in modes.into_iter().enumerate() {
        let label = format!("same-set-{position}");
        let (_directory, mut store, mut generator) = engine_and_chain(&label, options);
        for _ in 0..40 {
            let (changes, tag, _) = generator.next_block();
            store.apply_block_at(&changes, tag).unwrap();
        }
        store.wait_for_maintenance().unwrap();
        walks.push(walk(&store));
    }
    assert_eq!(walks[0], walks[2], "background against no maintenance");
    assert_eq!(walks[1], walks[2], "lockstep against no maintenance");
}

#[test]
fn inverse_undo_across_installed_merges_restores_the_set_exactly() {
    let (_directory, mut store, mut generator) =
        engine_and_chain("undo-across-merges", background_options());
    let before = walk(&store);
    let mut applied = Vec::new();
    for _ in 0..30 {
        let (changes, tag, _) = generator.next_block();
        let tag_before = store.last_commit().tag;
        let spent = store.apply_block_at(&changes, tag).unwrap();
        applied.push((changes, spent, tag, tag_before));
    }
    store.wait_for_maintenance().unwrap();
    assert!(store.statistics().merges_installed > 0, "merges installed");
    for (changes, spent, tag, tag_before) in applied.iter().rev() {
        store
            .undo_block_at(changes, spent, *tag, *tag_before)
            .unwrap();
    }
    store.wait_for_maintenance().unwrap();
    assert_eq!(walk(&store), before);
}

#[test]
fn derived_one_merge_at_a_time_has_its_files_on_the_disk() {
    let (_directory, mut store, mut generator) =
        engine_and_chain("one-merge-at-a-time", background_options());
    for block in 1..=60 {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        if block % BLOCKS_BETWEEN_WAITS == 0 {
            store.wait_for_maintenance().unwrap();
        }
    }
    store.wait_for_maintenance().unwrap();
    let statistics = store.statistics();
    assert!(statistics.segments_merged >= 4, "{statistics:?}");
    let one_merge_bound = statistics.max_outputs_of_one_merge.max(1);
    assert!(
        statistics.max_segment_files_in_flight <= one_merge_bound,
        "{statistics:?}"
    );
}

#[test]
fn derived_a_held_maintenance_never_stops_a_block() {
    let hold = FaultPlan::hold_before(WriteStep::SegmentWrite, 1);
    let options = PageStoreOptions {
        faults: hold.clone(),
        ..background_options()
    };
    let (_directory, mut store, mut generator) = engine_and_chain("held", options);
    for _ in 0..60 {
        let (changes, tag, reference_spent) = generator.next_block();
        assert_eq!(
            store.apply_block_at(&changes, tag).unwrap(),
            reference_spent
        );
    }
    while !hold.is_holding() {
        std::thread::yield_now();
    }
    assert_eq!(
        store.statistics().merges_installed,
        0,
        "held before any merge"
    );
    for _ in 0..20 {
        let (changes, tag, reference_spent) = generator.next_block();
        assert_eq!(
            store.apply_block_at(&changes, tag).unwrap(),
            reference_spent
        );
    }
    hold.release();
    store.wait_for_maintenance().unwrap();
    assert!(store.statistics().merges_installed > 0);
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

/// What a log shows of the rounds: how many there were, and the segments that they merged.
#[test]
fn derived_the_segments_that_the_rounds_merge_are_counted() {
    let in_lockstep = PageStoreOptions {
        maintenance: MaintenanceMode::Lockstep,
        ..small_options()
    };
    let (_directory, mut store, mut generator) = engine_and_chain("rounds-counted", in_lockstep);
    for _ in 0..40 {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }

    let statistics = store.statistics();
    assert!(statistics.checkpoints > 0, "{statistics:?}");
    assert_eq!(
        statistics.segments_merged, statistics.merges_installed,
        "{statistics:?}"
    );
    assert!(statistics.segments_merged > 0, "{statistics:?}");
}

/// The names of the files of `directory` and their sizes: read at once, before a thread left behind has done its work.
fn sizes_in(directory: &Path) -> BTreeMap<OsString, u64> {
    let entries = std::fs::read_dir(directory).unwrap();
    entries
        .map(|entry| entry.unwrap())
        .map(|entry| (entry.file_name(), entry.metadata().unwrap().len()))
        .collect()
}

/// Closing waits for the step under way: another program may take the directory as soon as it is closed.
#[test]
fn neutral_a_closed_store_writes_nothing_more() {
    for attempt in 1..=STORES_CLOSED_AT_WORK {
        let hold = FaultPlan::hold_before(WriteStep::SegmentWrite, 1);
        let options = PageStoreOptions {
            faults: hold.clone(),
            ..background_options()
        };
        let (directory, mut store, mut generator) = engine_and_chain("closed-at-work", options);
        while !hold.is_holding() {
            let (changes, tag, _) = generator.next_block();
            store.apply_block_at(&changes, tag).unwrap();
        }

        drop(store);

        let left = sizes_in(directory.path());
        std::thread::sleep(TIME_FOR_A_MERGE);
        assert_eq!(sizes_in(directory.path()), left, "#{attempt}");
    }
}

#[test]
fn breaking_a_merge_record_naming_an_unknown_segment_is_refused_at_opening() {
    use bitcoin2050_utxo_store::error::SegmentNumber;
    use bitcoin2050_utxo_store::test_support::{
        MergeCommit, MergeEffect, SegmentEntry, encode_merge_record,
    };
    let (directory, mut store, mut generator) = engine_and_chain("forged-record", small_options());
    for _ in 0..2 {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }
    store.flush().unwrap();
    let last_sequence = store.last_commit().sequence;
    drop(store);
    let unknown = SegmentNumber(0x00ff_ffff);
    let forged = MergeCommit {
        follows_sequence: last_sequence,
        replaced_segment: unknown,
        replacements: vec![SegmentEntry {
            number: SegmentNumber(0x00ff_fffe),
            lower_bound: Vec::new(),
            file_size_bytes: 20,
            table_file_number: 1,
        }],
    };
    let record = encode_merge_record(&MergeEffect::default(), &forged);
    let journal = support::only_journal_path(directory.path());
    let mut bytes = std::fs::read(&journal).unwrap();
    bytes.extend_from_slice(&record);
    std::fs::write(&journal, bytes).unwrap();
    assert_eq!(
        PageStore::open(directory.path(), small_options()).err(),
        Some(EngineError::InvalidMergeRecord {
            replaced_segment: unknown,
            fault: MergeRecordFault::UnknownSegment,
        })
    );
}
