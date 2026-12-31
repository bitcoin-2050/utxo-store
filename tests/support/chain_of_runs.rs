// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A store of many small segments whose blocks are each written as a run, its maintenance in the
//! background, and what its set was after each run.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use bitcoin2050_utxo_store::test_support::FaultPlan;
use bitcoin2050_utxo_store::{
    Coin, MaintenanceMode, OutPoint, PageStore, PageStoreOptions, YoungZonePolicy,
};

use super::{ChainGenerator, ENGINE_SEED, TestDirectory, as_list, load_engine, small_options};

const INITIAL_COINS: usize = 2_500;
/// What a held job is waited for, and then let go: a store that waits for it would wait for ever, and
/// the test sees that the job ended.
pub(crate) const LONGEST_WAIT: Duration = Duration::from_secs(20);
/// Runs enough for several rounds of these small stores.
pub(crate) const MOST_RUNS: usize = 150;
/// How the name of a segment's file ends; a run's coins are in such files too.
const SEGMENT_FILE_END: &str = ".segment";

/// The options of these stores.
pub(crate) fn options_of_runs(faults: FaultPlan) -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        maintenance: MaintenanceMode::Background,
        faults,
        ..small_options()
    }
}

/// The files of coins in `directory`.
pub(crate) fn segment_files_in(directory: &Path) -> BTreeSet<OsString> {
    let entries = fs::read_dir(directory).unwrap();
    let names = entries.map(|entry| entry.unwrap().file_name());
    let segments: BTreeSet<OsString> = names
        .filter(|name| name.to_string_lossy().ends_with(SEGMENT_FILE_END))
        .collect();
    assert!(!segments.is_empty());
    segments
}

/// Waits until `hold` holds a job, which it lets go after [`LONGEST_WAIT`].
pub(crate) fn wait_until_held(hold: &FaultPlan) {
    let start = Instant::now();
    let same_plan = hold.clone();
    thread::spawn(move || {
        thread::sleep(LONGEST_WAIT);
        same_plan.release();
    });
    while !hold.is_holding() {
        assert!(start.elapsed() < LONGEST_WAIT, "never held");
        thread::yield_now();
    }
}

pub(crate) struct ChainOfRuns {
    pub(crate) directory: TestDirectory,
    store: Option<PageStore>,
    generator: ChainGenerator,
    sets: BTreeMap<u32, Vec<(OutPoint, Coin)>>,
}

impl ChainOfRuns {
    pub(crate) fn opened_with(label: &str, options: PageStoreOptions) -> ChainOfRuns {
        let directory = TestDirectory::new(label);
        let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
        let every_coin_in_pages = PageStoreOptions {
            young_age_blocks: 0,
            segment_target_bytes: options.segment_target_bytes,
            ..small_options()
        };
        drop(load_engine(
            directory.path(),
            &generator,
            every_coin_in_pages,
        ));
        let (store, _) = PageStore::open(directory.path(), options).unwrap();
        let sets = BTreeMap::from([(generator.height, as_list(&generator.sorted_set))]);
        ChainOfRuns {
            directory,
            store: Some(store),
            generator,
            sets,
        }
    }

    pub(crate) fn store(&mut self) -> &mut PageStore {
        self.store.as_mut().unwrap()
    }

    pub(crate) fn close(&mut self) {
        drop(self.store.take());
    }

    /// Applies a block and has it written as a run; whether the store still goes.
    pub(crate) fn write_a_run(&mut self) -> bool {
        self.write_a_run_of(1)
    }

    /// Applies `block_count` blocks and has them written as one run; whether the store still goes.
    pub(crate) fn write_a_run_of(&mut self, block_count: usize) -> bool {
        for _ in 0..block_count {
            let (changes, tag, _) = self.generator.next_block();
            if self.store().apply_block_at(&changes, tag).is_err() {
                return false;
            }
        }
        let set = as_list(&self.generator.sorted_set);
        self.sets.insert(self.generator.height, set);
        self.store().flush_young_zone().is_ok() && self.store().wait_for_flush().is_ok()
    }

    /// Applies a block, then undoes it.
    pub(crate) fn apply_and_undo_a_block(&mut self) {
        let tag_before = self.store().last_commit().tag;
        let (changes, tag, spent_coins) = self.generator.next_block();
        self.store().apply_block_at(&changes, tag).unwrap();
        self.store()
            .undo_block_at(&changes, &spent_coins, tag, tag_before)
            .unwrap();
    }

    pub(crate) fn segment_files(&self) -> BTreeSet<OsString> {
        segment_files_in(self.directory.path())
    }

    /// Writes runs until none of the segments in `first_segments` is left; whether that came.
    pub(crate) fn write_runs_until_replaced(
        &mut self,
        first_segments: &BTreeSet<OsString>,
    ) -> bool {
        for _ in 0..MOST_RUNS {
            assert!(self.write_a_run());
            if self.segment_files().is_disjoint(first_segments) {
                return true;
            }
        }
        false
    }

    /// The set after the last block.
    pub(crate) fn expected_set(&self) -> Vec<(OutPoint, Coin)> {
        self.set_at(self.generator.height)
    }

    /// The set after the block at `height`.
    pub(crate) fn set_at(&self, height: u32) -> Vec<(OutPoint, Coin)> {
        self.sets[&height].clone()
    }
}
