// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The small calls of the crate, each asked for what it says: a load that refuses coins out of order, the
//! age of the young coins, the commit of a snapshot, the blocks counted, and the store in memory.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use bitcoin2050_utxo_store::{
    BlockTag, BulkLoad, EngineError, ReferenceStore, ScriptTable, UtxoStore,
};
use support::{
    BASE_HEIGHT, ChainGenerator, ENGINE_SEED, TestDirectory, as_list, load_engine, small_options,
    table_for, walk,
};

const INITIAL_COINS: usize = 300;

#[test]
fn breaking_a_coin_pushed_out_of_key_order_is_refused_with_both_keys() {
    let coins = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS).initial_coins();
    let base = BlockTag {
        height: BASE_HEIGHT,
        block_hash: [0xba; 32],
    };
    // The same coin twice, then the one before.
    for (first, second) in [(1, 1), (1, 0)] {
        let directory = TestDirectory::new("push-out-of-order");
        let table = table_for(&coins);
        let mut load = BulkLoad::create(directory.path(), table, base, small_options()).unwrap();
        let (previous, coin) = coins[first].clone();
        load.push(previous, coin).unwrap();
        let (next, next_coin) = coins[second].clone();
        let expected = EngineError::KeysOutOfOrder { previous, next };
        assert_eq!(load.push(next, next_coin), Err(expected));
    }
}

/// What a log shows of a load and of a store: where, and which block. The rest is as large as the set.
#[test]
fn derived_a_load_and_a_store_are_shown_in_a_few_lines() {
    let directory = TestDirectory::new("shown");
    let coins = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS).initial_coins();
    let base = BlockTag {
        height: BASE_HEIGHT,
        block_hash: [0xba; 32],
    };
    let table = table_for(&coins);
    let mut load = BulkLoad::create(directory.path(), table, base, small_options()).unwrap();
    for (outpoint, coin) in coins {
        load.push(outpoint, coin).unwrap();
    }
    let shown_load = format!("{load:?}");
    let (store, _report) = load.finish().unwrap();
    let shown_store = format!("{store:?}");

    let place = format!("{:?}", directory.path());
    let height = format!("height: {BASE_HEIGHT}");
    for shown in [shown_load, shown_store] {
        assert!(shown.contains(&place) && shown.contains(&height), "{shown}");
        assert!(shown.len() < 1_000, "{} characters", shown.len());
    }
}

/// The age changes when the coins go to the pages, never which coins there are.
#[test]
fn neutral_another_age_for_the_young_coins_changes_no_coin() {
    let directory = TestDirectory::new("young-age");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut store = load_engine(directory.path(), &generator, small_options());
    assert_eq!(store.young_age_blocks(), small_options().young_age_blocks);
    store.set_young_age_blocks(1);
    assert_eq!(store.young_age_blocks(), 1);
    for _ in 0..12 {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

/// A snapshot stays at its commit while the store goes on.
#[test]
fn inverse_a_snapshot_names_the_commit_it_was_taken_at() {
    let directory = TestDirectory::new("snapshot-commit");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut store = load_engine(directory.path(), &generator, small_options());
    let (changes, tag, _) = generator.next_block();
    store.apply_block_at(&changes, tag).unwrap();
    let commit = store.last_commit();
    let snapshot = store.coin_walk_snapshot().unwrap();
    let (next_changes, next_tag, _) = generator.next_block();
    store.apply_block_at(&next_changes, next_tag).unwrap();
    assert_eq!(snapshot.commit(), commit);
    assert_eq!(snapshot.commit().tag, tag);
    assert_eq!(store.last_commit().tag, next_tag);
}

#[test]
fn passing_a_store_in_memory_starts_from_coins_read_elsewhere() {
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut store = ReferenceStore::new();
    for (outpoint, coin) in generator.initial_coins() {
        store.insert_coin(outpoint, coin);
    }
    assert_eq!(store.coin_count(), generator.sorted_set.len());
    let (changes, _, _) = generator.next_block();
    store.apply_block(&changes).unwrap();
    for (outpoint, coin) in &generator.sorted_set {
        assert_eq!(store.coin(outpoint).unwrap().as_ref(), Some(coin));
    }
    assert_eq!(store.coin_count(), generator.sorted_set.len());
}

#[test]
fn derived_only_a_table_without_a_script_is_empty() {
    let coins = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS).initial_coins();
    assert!(ScriptTable::new().is_empty());
    let table = table_for(&coins);
    assert!(!table.is_empty());
}

#[test]
fn derived_the_statistics_count_every_block_applied() {
    let directory = TestDirectory::new("statistics");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut store = load_engine(directory.path(), &generator, small_options());
    for block_count in 0..4 {
        assert_eq!(store.statistics().units_applied, block_count);
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }
}
