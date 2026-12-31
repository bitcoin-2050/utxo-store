// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a program does before each write of its store: it counts them, and stops itself at any of them to find out what a
//! crash there leaves.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::num::NonZeroU64;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bitcoin2050_utxo_store::{
    Coin, MaintenanceMode, OutPoint, PageStore, PageStoreOptions, YoungZonePolicy,
};
use support::killed_child::test_as_child;
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, load_engine, small_options, walk,
};

const INITIAL_COINS: usize = 800;
const BLOCKS_PER_FLUSH: usize = 3;
const BLOCKS: usize = 12;
const CHILD_DIRECTORY_VARIABLE: &str = "UTXO_STORE_STOPPED_TEST_DIRECTORY";
const CHILD_WRITE_VARIABLE: &str = "UTXO_STORE_STOPPED_TEST_WRITE";
/// What the child ends with when it stops itself, which nothing else gives.
const STOPPED_ITSELF: i32 = 75;

fn runs_options() -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        maintenance: MaintenanceMode::Lockstep,
        ..small_options()
    }
}

/// A store of [`INITIAL_COINS`] coins that writes its young coins in runs.
fn store_in(directory: &Path) -> PageStore {
    let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory, &generator, small_options()));
    PageStore::open(directory, runs_options()).unwrap().0
}

/// Applies `block_count` blocks from the start of the chain, a run written every [`BLOCKS_PER_FLUSH`].
fn apply_blocks(store: &mut PageStore, block_count: usize) {
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    for position in 1..=block_count {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        if position % BLOCKS_PER_FLUSH == 0 {
            store.flush_young_zone().unwrap();
        }
    }
}

/// The coins after each number of blocks, from none.
fn coins_after_each_block() -> Vec<Vec<(OutPoint, Coin)>> {
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut coins = vec![as_list(&generator.sorted_set)];
    for _ in 0..BLOCKS {
        generator.next_block();
        coins.push(as_list(&generator.sorted_set));
    }
    coins
}

/// How many writes `store` tells of from now on.
fn counted_writes(store: &PageStore) -> Arc<AtomicUsize> {
    let written = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&written);
    let is_taken = store.before_each_write(move || {
        counted.fetch_add(1, Ordering::Relaxed);
    });
    assert!(is_taken);
    written
}

#[test]
fn passing_a_block_is_one_write_and_a_run_is_several() {
    let directory = TestDirectory::new("observed-writes");
    let mut store = store_in(directory.path());
    let written = counted_writes(&store);

    apply_blocks(&mut store, BLOCKS_PER_FLUSH - 1);
    assert_eq!(written.load(Ordering::Relaxed), BLOCKS_PER_FLUSH - 1);

    store.flush_young_zone().unwrap();
    // The new journal, the run, its base, and the manifest that names them, written then renamed, at least.
    let of_the_run = written.load(Ordering::Relaxed) - (BLOCKS_PER_FLUSH - 1);
    assert!(of_the_run >= 5, "{of_the_run}");
}

#[test]
fn breaking_a_second_observer_is_refused_and_the_first_one_stays() {
    let directory = TestDirectory::new("second-observer");
    let mut store = store_in(directory.path());
    let written = counted_writes(&store);

    let is_taken = store.before_each_write(|| panic!("the second one is never called"));

    assert!(!is_taken);
    apply_blocks(&mut store, 1);
    assert_eq!(written.load(Ordering::Relaxed), 1);
}

#[test]
fn neutral_a_store_that_is_only_read_tells_of_no_write() {
    let directory = TestDirectory::new("observed-reads");
    let store = store_in(directory.path());
    let written = counted_writes(&store);

    let coins = walk(&store);
    for (outpoint, coin) in &coins {
        assert_eq!(store.coin(outpoint).unwrap().as_ref(), Some(coin));
    }

    assert_eq!(coins, coins_after_each_block()[0]);
    assert_eq!(written.load(Ordering::Relaxed), 0);
}

/// Smaller chunks are more writes, and the same coins once they are read back.
#[test]
fn inverse_runs_written_by_smaller_chunks_hold_the_same_coins() {
    let mut writes = Vec::new();
    for chunk_bytes in [None, NonZeroU64::new(256)] {
        let directory = TestDirectory::new("small-chunks");
        let mut store = store_in(directory.path());
        if let Some(chunk_bytes) = chunk_bytes {
            store.set_run_chunk_bytes(chunk_bytes);
        }
        let written = counted_writes(&store);
        apply_blocks(&mut store, BLOCKS);
        writes.push(written.load(Ordering::Relaxed));
        drop(store);

        let (reopened, _) = PageStore::open(directory.path(), runs_options()).unwrap();
        assert_eq!(walk(&reopened), coins_after_each_block()[BLOCKS]);
    }
    assert!(writes[1] > writes[0], "{writes:?}");
}

/// The child of the next test: it stops itself before the write whose number it is given, as a crash would. Alone, it does
/// nothing.
#[test]
fn neutral_the_child_that_stops_itself_does_nothing_unless_spawned() {
    let Some(directory) = std::env::var_os(CHILD_DIRECTORY_VARIABLE) else {
        return;
    };
    let last_write: usize = std::env::var(CHILD_WRITE_VARIABLE)
        .unwrap()
        .parse()
        .unwrap();
    let mut store = store_in(Path::new(&directory));
    let reached = AtomicUsize::new(0);
    store.before_each_write(move || {
        if reached.fetch_add(1, Ordering::Relaxed) == last_write {
            std::process::exit(STOPPED_ITSELF);
        }
    });
    apply_blocks(&mut store, BLOCKS);
}

/// Whichever write the program stops itself at, the store opens again on one of its blocks, whole.
#[test]
fn derived_a_program_that_stops_itself_before_any_write_finds_whole_blocks() {
    let coins = coins_after_each_block();
    let mut last_block_reached = 0;
    let mut write_count = 0;
    for write in 0.. {
        let directory = TestDirectory::new("stopped-itself");
        let mut child =
            test_as_child("neutral_the_child_that_stops_itself_does_nothing_unless_spawned");
        child.env(CHILD_DIRECTORY_VARIABLE, directory.path());
        child.env(CHILD_WRITE_VARIABLE, write.to_string());
        let ended = child.output().unwrap();
        let has_stopped_itself = ended.status.code() == Some(STOPPED_ITSELF);
        assert!(has_stopped_itself || ended.status.success(), "{ended:?}");

        let (store, _) = PageStore::open(directory.path(), runs_options()).unwrap();
        let block = usize::try_from(store.last_commit().sequence).unwrap();
        assert!(block >= last_block_reached, "write {write}: {block}");
        assert_eq!(walk(&store), coins[block], "write {write}");
        last_block_reached = block;
        if !has_stopped_itself {
            write_count = write;
            break;
        }
    }
    assert_eq!(last_block_reached, BLOCKS);
    assert!(write_count > BLOCKS, "{write_count}");
}
