// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Every option of the store is public: a value of zero works, whatever the caller meant by it. It
//! neither panics nor hangs.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use bitcoin2050_utxo_store::{MaintenanceMode, PageStore, PageStoreOptions, YoungZonePolicy};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, load_engine, small_options, walk,
};

const INITIAL_COINS: usize = 300;
const BLOCKS: usize = 30;
/// Far more than thirty small blocks take, on the slowest machine.
const PATIENCE: Duration = Duration::from_secs(120);

/// Sets one option to zero.
type Change = fn(&mut PageStoreOptions);

const CHANGES: [(&str, Change); 8] = [
    ("page_target_bytes", |options| options.page_target_bytes = 0),
    ("segment_target_bytes", |options| {
        options.segment_target_bytes = 0;
    }),
    ("young_age_blocks", |options| options.young_age_blocks = 0),
    ("checkpoint_interval_units", |options| {
        options.checkpoint_interval_units = 0;
    }),
    ("merge_cycle_checkpoints", |options| {
        options.merge_cycle_checkpoints = 0;
    }),
    ("read_ahead_threads", |options| {
        options.read_ahead_threads = 0;
    }),
    ("run_chunk_bytes", |options| options.run_chunk_bytes = 0),
    ("merge_span_bytes", |options| options.merge_span_bytes = 0),
];

/// Applies the blocks, closes the store and opens it again: the set must be that of the reference.
fn follow_the_chain(label: &str, options: &PageStoreOptions) {
    let directory = TestDirectory::new(label);
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut store = load_engine(directory.path(), &generator, options.clone());
    for _ in 0..BLOCKS {
        let (changes, block_tag, _) = generator.next_block();
        store.apply_block_at(&changes, block_tag).unwrap();
    }
    if options.young_zone_policy == YoungZonePolicy::SortedRuns {
        store.flush_young_zone().unwrap();
    }
    store.flush().unwrap();
    drop(store);
    let (reopened, _) = PageStore::open(directory.path(), options.clone()).unwrap();
    assert_eq!(walk(&reopened), as_list(&generator.sorted_set), "{label}");
    assert_eq!(reopened.coin_count(), generator.sorted_set.len(), "{label}");
}

#[test]
fn breaking_an_option_of_zero_neither_panics_nor_hangs() {
    let mut failures = Vec::new();
    for policy in [YoungZonePolicy::AgeInMemory, YoungZonePolicy::SortedRuns] {
        for (option, change) in CHANGES {
            let mut options = PageStoreOptions {
                maintenance: MaintenanceMode::Background,
                young_zone_policy: policy,
                ..small_options()
            };
            change(&mut options);
            let label = format!("zero-{option}-{policy:?}");
            let (sender, receiver) = mpsc::channel();
            let moved_label = label.clone();
            thread::spawn(move || {
                follow_the_chain(&moved_label, &options);
                sender.send(())
            });
            // A panic drops the sender: the wait ends at once, and tells it from a hang.
            if let Err(failure) = receiver.recv_timeout(PATIENCE) {
                failures.push(format!("{label}: {failure}"));
            }
        }
    }
    assert_eq!(failures, Vec::<String>::new());
}
