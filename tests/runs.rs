// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The runs policy: the young zone frozen and written as sorted runs, merged into the segments in
//! the background. The set is the reference's after every block, through flushes, compactions,
//! undos and reopenings; the default policy is unchanged.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{
    ApplyError, BlockChanges, BlockTag, Coin, CoinCreation, CreationRule, MaintenanceMode,
    OutPoint, PageStore, PageStoreOptions, TransactionChanges, YoungZonePolicy,
};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, load_engine, small_options, walk,
};

const INITIAL_COINS: usize = 900;
const CHAIN_BLOCKS: usize = 60;
/// A flush every this many blocks: many runs, several compactions between them.
const BLOCKS_PER_FLUSH: usize = 3;

fn runs_options(maintenance: MaintenanceMode) -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        maintenance,
        ..small_options()
    }
}

fn engine_with_runs(
    label: &str,
    maintenance: MaintenanceMode,
) -> (TestDirectory, PageStore, ChainGenerator) {
    let directory = TestDirectory::new(label);
    let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let (store, _) = PageStore::open(directory.path(), runs_options(maintenance)).unwrap();
    (directory, store, generator)
}

/// Applies `CHAIN_BLOCKS` generated blocks, flushing every `BLOCKS_PER_FLUSH`, and checks
/// each block's spent coins and the count against the reference.
fn apply_with_flushes(store: &mut PageStore, generator: &mut ChainGenerator) {
    for position in 0..CHAIN_BLOCKS {
        let (changes, tag, reference_spent) = generator.next_block();
        assert_eq!(
            store.apply_block_at(&changes, tag).unwrap(),
            reference_spent
        );
        if (position + 1) % BLOCKS_PER_FLUSH == 0 {
            store.flush_young_zone().unwrap();
        }
        assert_eq!(
            store.coin_count(),
            generator.sorted_set.len(),
            "block {position}"
        );
    }
}

/// Under the runs policy, blocks applied across flushes and background compactions give
/// the reference's spent coins, count and set; every coin reads as the reference's.
#[test]
fn passing_blocks_across_flushes_and_compactions_give_the_reference_set() {
    let (_directory, mut store, mut generator) =
        engine_with_runs("runs-reference", MaintenanceMode::Background);

    apply_with_flushes(&mut store, &mut generator);
    store.wait_for_maintenance().unwrap();

    assert!(store.statistics().flushes_installed > 0);
    assert!(store.statistics().segments_compacted > 0);
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
    for (outpoint, coin) in &generator.sorted_set {
        assert_eq!(store.coin(outpoint).unwrap().as_ref(), Some(coin));
    }
}

/// A reopening reads the runs the manifest names and replays the journals after the last
/// flush: the set is the reference's, in lockstep and in the background.
#[test]
fn derived_a_reopened_engine_with_runs_holds_the_reference_set() {
    for maintenance in [MaintenanceMode::Lockstep, MaintenanceMode::Background] {
        let (directory, mut store, mut generator) = engine_with_runs("runs-reopen", maintenance);
        apply_with_flushes(&mut store, &mut generator);
        store.flush().unwrap();
        drop(store);

        let (reopened, _) = PageStore::open(directory.path(), runs_options(maintenance)).unwrap();

        assert_eq!(
            walk(&reopened),
            as_list(&generator.sorted_set),
            "{maintenance:?}"
        );
        assert_eq!(reopened.coin_count(), generator.sorted_set.len());
    }
}

/// Undoing the last block after a flush brings back the set before it: the undo
/// tombstones the coins the block created, now in a run, and recreates what it spent.
#[test]
fn inverse_a_block_undone_after_a_flush_restores_the_set() {
    let (_directory, mut store, mut generator) =
        engine_with_runs("runs-undo", MaintenanceMode::Lockstep);
    apply_with_flushes(&mut store, &mut generator);
    let before = walk(&store);
    let (changes, tag, _) = generator.next_block();
    let spent = store.apply_block_at(&changes, tag).unwrap();
    store.flush_young_zone().unwrap();
    store.wait_for_maintenance().unwrap();

    let parent_tag = BlockTag {
        height: tag.height - 1,
        block_hash: [0x77; 32],
    };
    store
        .undo_block_at(&changes, &spent, tag, parent_tag)
        .unwrap();

    assert_eq!(walk(&store), before);
}

/// While a flush is written, the coins of the frozen zone are spent, given back, and never given back twice.
#[test]
fn inverse_a_block_undone_during_a_flush_gives_back_a_coin_being_written() {
    let directory = TestDirectory::new("runs-undo-in-flush");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let hold = FaultPlan::hold_before(WriteStep::DeletionListWrite, 1);
    let options = PageStoreOptions {
        faults: hold.clone(),
        ..runs_options(MaintenanceMode::Background)
    };
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let (changes, tag, _) = generator.next_block();
    store.apply_block_at(&changes, tag).unwrap();
    store.flush_young_zone().unwrap();
    while !hold.is_holding() {
        std::thread::yield_now();
    }

    let created = changes.transactions.iter().flat_map(|made| &made.created);
    let mut kept = created.filter(|made| generator.sorted_set.contains_key(&made.outpoint));
    let outpoint = kept.next().unwrap().outpoint;
    let spending = BlockChanges {
        transactions: vec![TransactionChanges {
            spent: vec![outpoint],
            created: Vec::new(),
        }],
    };
    let next_tag = BlockTag {
        height: tag.height + 1,
        ..tag
    };
    let spent = store.apply_block_at(&spending, next_tag).unwrap();
    assert_eq!(store.coin(&outpoint).unwrap(), None);
    store
        .undo_block_at(&spending, &spent, next_tag, tag)
        .unwrap();
    assert_eq!(
        store.coin(&outpoint).unwrap().as_ref(),
        generator.sorted_set.get(&outpoint)
    );
    assert_eq!(
        store.undo_block_at(&spending, &spent, tag, tag),
        Err(ApplyError::UndoMismatch { outpoint })
    );

    hold.release();
    store.wait_for_maintenance().unwrap();
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

/// Under the default policy, a flush does nothing: no run, the same files.
#[test]
fn neutral_a_flush_under_the_default_policy_changes_nothing() {
    let directory = TestDirectory::new("runs-default-policy");
    let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let (mut store, _) = PageStore::open(directory.path(), small_options()).unwrap();
    let files_before = file_names(directory.path());

    store.flush_young_zone().unwrap();

    assert_eq!(store.statistics().flushes_started, 0);
    assert_eq!(file_names(directory.path()), files_before);
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

fn file_names(directory: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A set large enough that one block's run is a small share of it: runs pile up below
/// the round's share and the newest are merged among themselves.
const LARGE_INITIAL_COINS: usize = 20_000;
const MERGE_CHAIN_BLOCKS: usize = 40;

/// Small runs, one per block, are merged among themselves before any round, the newest
/// first; every block's spent coins, the count and the set stay the reference's.
#[test]
fn passing_small_runs_are_merged_before_a_round_and_keep_the_reference_set() {
    for maintenance in [MaintenanceMode::Lockstep, MaintenanceMode::Background] {
        let directory = TestDirectory::new("runs-merged");
        let mut generator = ChainGenerator::new(ENGINE_SEED, LARGE_INITIAL_COINS);
        drop(load_engine(directory.path(), &generator, small_options()));
        let (mut store, _) = PageStore::open(directory.path(), runs_options(maintenance)).unwrap();
        for position in 0..MERGE_CHAIN_BLOCKS {
            let (changes, tag, reference_spent) = generator.next_block();
            let spent = store.apply_block_at(&changes, tag).unwrap();
            assert_eq!(spent, reference_spent, "{maintenance:?} block {position}");
            store.flush_young_zone().unwrap();
        }
        store.wait_for_maintenance().unwrap();

        let statistics = store.statistics();
        assert!(
            statistics.runs_merged > 0,
            "{maintenance:?}: {statistics:?}"
        );
        let runs = store.layer_counts().runs;
        assert!(
            runs < MERGE_CHAIN_BLOCKS / 4,
            "{maintenance:?}: {runs} runs left"
        );
        assert_eq!(
            walk(&store),
            as_list(&generator.sorted_set),
            "{maintenance:?}"
        );
        for (outpoint, coin) in &generator.sorted_set {
            assert_eq!(store.coin(outpoint).unwrap().as_ref(), Some(coin));
        }
    }
}

/// Runs flushed before the merge of the newest runs starts: the merge trigger.
const RUNS_BEFORE_THE_MERGE: u32 = 4;
/// How long the test waits for the maintenance thread to reach a held step.
const HOLD_WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// A flush sent while the newest runs are being merged is written in the middle of the
/// merge, not after it: the block's thread has its frozen zone written before the merge ends.
#[test]
fn derived_a_flush_sent_during_a_merge_of_runs_is_written_before_the_merge_ends() {
    let directory = TestDirectory::new("runs-flush-in-merge");
    let mut generator = ChainGenerator::new(ENGINE_SEED, LARGE_INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    // The merge's run is the fifth run writer: held before its deletion list.
    let hold = FaultPlan::hold_before(WriteStep::DeletionListWrite, RUNS_BEFORE_THE_MERGE + 1);
    let options = PageStoreOptions {
        faults: hold.clone(),
        ..runs_options(MaintenanceMode::Background)
    };
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    for _ in 0..RUNS_BEFORE_THE_MERGE {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        store.flush_young_zone().unwrap();
    }
    let started = std::time::Instant::now();
    while !hold.is_holding() && started.elapsed() < HOLD_WAIT_LIMIT {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let was_merge_held = hold.is_holding();
    let (changes, tag, _) = generator.next_block();
    store.apply_block_at(&changes, tag).unwrap();
    store.flush_young_zone().unwrap();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        hold.release();
    });

    store.wait_for_flush().unwrap();
    let merged_when_flushed = store.statistics().runs_merged;
    releaser.join().unwrap();
    store.wait_for_maintenance().unwrap();

    assert!(was_merge_held, "the merge never started");
    assert_eq!(merged_when_flushed, 0, "the flush waited for the merge");
    assert!(store.statistics().runs_merged > 0);
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

/// A small set that changes all the time never has enough young coins for its caller to flush them. Its journal
/// is the history of what it no longer holds: it is written again from the coins alone.
#[test]
fn derived_the_journal_of_a_small_set_that_changes_all_the_time_stays_small() {
    const THINGS: u32 = 1_000;
    /// Three times the size from which a journal is looked at.
    const ROUNDS_OF_CHANGES: u32 = 100;
    const MOST_JOURNAL_BYTES: u64 = 20 << 20;

    let directory = TestDirectory::new("small-and-busy");
    let options = runs_options(MaintenanceMode::Lockstep);
    let base = BlockTag {
        height: 0,
        block_hash: [0; 32],
    };
    let (mut store, _) = PageStore::open_or_create(directory.path(), base, options).unwrap();
    let mut largest_bytes = 0;
    for height in 1..=ROUNDS_OF_CHANGES {
        store
            .apply_block_at(
                &every_thing_changed(THINGS, height),
                BlockTag { height, ..base },
            )
            .unwrap();
        largest_bytes = largest_bytes.max(store.disk_usage().journal_bytes);
    }
    // Written again by the block that brings it past 16 MiB, it is seen a little below.
    assert!(
        largest_bytes > 15 << 20,
        "{largest_bytes}: too little to tell"
    );
    assert!(largest_bytes < MOST_JOURNAL_BYTES, "{largest_bytes}");
    assert_eq!(store.coin_count(), THINGS as usize);
    for (outpoint, coin) in walk(&store) {
        assert_eq!(coin.height, ROUNDS_OF_CHANGES, "{outpoint:?}");
    }
}

fn thing(number: u32) -> OutPoint {
    OutPoint {
        txid: [7; 32],
        output_index: number,
    }
}

/// A block that spends each thing, but in the first, and makes it again.
fn every_thing_changed(count: u32, height: u32) -> BlockChanges {
    let mut transactions = Vec::new();
    for number in 0..count {
        let coin = Coin {
            height,
            is_coinbase: false,
            amount_sats: u64::from(height),
            script_pubkey: vec![0; 500].into(),
        };
        transactions.push(TransactionChanges {
            spent: if height > 1 {
                vec![thing(number)]
            } else {
                Vec::new()
            },
            created: vec![CoinCreation {
                outpoint: thing(number),
                coin,
                rule: CreationRule::MustBeNew,
            }],
        });
    }
    BlockChanges { transactions }
}
