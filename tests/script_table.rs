// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The shared-scripts table kept up to date: a rebuild finds the scripts reused after the
//! load, the segments move to it at their next merge, the old table file goes when no
//! segment names it, and the set never changes on the way, through reopenings and
//! crashes.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::thread;
use std::time::{Duration, Instant};

use bitcoin2050_compact_encoding::OutputScriptKind;
use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{
    BlockChanges, BlockTag, Coin, CoinCreation, CreationRule, EngineError, MaintenanceMode,
    OutPoint, PageStore, PageStoreOptions, TransactionChanges, YoungZonePolicy,
};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, load_engine, small_options, table_for,
    walk,
};

const INITIAL_COINS: usize = 1_000;
/// A script no coin of the initial set pays: a P2WPKH of a fixed new key hash.
const NEW_KEY_HASH: [u8; 20] = [0x5a; 20];
const NEW_SCRIPT_COINS: u32 = 6;
/// Where a rebuild writes the keys it counts.
const CENSUS_DIRECTORY: &str = "table-census";

fn new_script() -> Vec<u8> {
    [&[0x00, 0x14][..], &NEW_KEY_HASH].concat()
}

/// A block whose one transaction creates coins that all pay the new script.
fn block_reusing_the_new_script(height: u32) -> (BlockChanges, BlockTag) {
    let created = (0..NEW_SCRIPT_COINS)
        .map(|output_index| CoinCreation {
            outpoint: OutPoint {
                txid: [0x77; 32],
                output_index,
            },
            coin: Coin {
                height,
                is_coinbase: false,
                amount_sats: 1_000,
                script_pubkey: new_script().into(),
            },
            rule: CreationRule::MustBeNew,
        })
        .collect();
    let changes = BlockChanges {
        transactions: vec![TransactionChanges {
            spent: Vec::new(),
            created,
        }],
    };
    let tag = BlockTag {
        height,
        block_hash: [0; 32],
    };
    (changes, tag)
}

/// An engine, its new coins applied and old enough to be in the pages.
fn engine_with_reused_new_script(label: &str) -> (TestDirectory, PageStore, Vec<(OutPoint, Coin)>) {
    let directory = TestDirectory::new(label);
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut store = load_engine(directory.path(), &generator, small_options());
    let height = generator.height + 1;
    let (changes, tag) = block_reusing_the_new_script(height);
    store.apply_block_at(&changes, tag).unwrap();
    let mut expected = generator.initial_coins();
    for transaction in &changes.transactions {
        for creation in &transaction.created {
            expected.push((creation.outpoint, creation.coin.clone()));
        }
    }
    expected.sort_by_key(|(outpoint, _)| *outpoint);
    generator.height = height;
    for _ in 0..10 {
        let empty = BlockChanges::default();
        let next = store.last_commit().tag.height + 1;
        store
            .apply_block_at(
                &empty,
                BlockTag {
                    height: next,
                    block_hash: [0; 32],
                },
            )
            .unwrap();
    }
    (directory, store, expected)
}

fn table_files(directory: &TestDirectory) -> usize {
    std::fs::read_dir(directory.path())
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|extension| extension == "table")
        })
        .count()
}

#[test]
fn passing_table_rebuild_shares_a_script_reused_after_the_load() {
    let (directory, mut store, _) = engine_with_reused_new_script("rebuild");
    let kind = OutputScriptKind::PayToWitnessPublicKeyHash;
    assert_eq!(store.script_table().id_of(kind, &NEW_KEY_HASH), None);
    let report = store.rebuild_script_table().unwrap();
    assert!(store.script_table().id_of(kind, &NEW_KEY_HASH).is_some());
    assert!(report.entries > 0 && report.coins_walked > 0, "{report:?}");
    assert_eq!(
        table_files(&directory),
        2,
        "old and new tables during the round"
    );
    for _ in 0..12 {
        let next = store.last_commit().tag.height + 1;
        store
            .apply_block_at(
                &BlockChanges::default(),
                BlockTag {
                    height: next,
                    block_hash: [0; 32],
                },
            )
            .unwrap();
    }
    assert_eq!(store.segments_on_older_tables(), 0);
    assert_eq!(
        table_files(&directory),
        1,
        "the old table goes once no segment names it"
    );
}

/// Several threads walk the set: their table is the one a load of the same coins makes.
#[test]
fn derived_a_rebuilt_table_is_the_one_a_load_makes() {
    let (directory, mut store, expected) = engine_with_reused_new_script("rebuild-as-loaded");

    let report = store.rebuild_script_table().unwrap();

    let of_a_load = table_for(&expected);
    assert_eq!(store.script_table().encode(), of_a_load.encode());
    assert_eq!(report.coins_walked, u64::try_from(expected.len()).unwrap());
    assert!(!directory.path().join(CENSUS_DIRECTORY).exists());
}

/// Killed in the middle of a rebuild, the store leaves the keys it was counting: up to a gigabyte.
#[test]
fn breaking_the_keys_of_a_rebuild_cut_short_go_at_the_opening() {
    let (directory, store, expected) = engine_with_reused_new_script("rebuild-cut-short");
    drop(store);
    let census = directory.path().join(CENSUS_DIRECTORY).join("1");
    std::fs::create_dir_all(&census).unwrap();
    std::fs::write(census.join("census-run-0"), [0; 64]).unwrap();

    let (reopened, _) = PageStore::open(directory.path(), small_options()).unwrap();

    assert!(!directory.path().join(CENSUS_DIRECTORY).exists());
    assert_eq!(walk(&reopened), expected);
}

#[test]
fn neutral_table_rebuild_does_not_change_the_set() {
    let (directory, mut store, expected) = engine_with_reused_new_script("rebuild-neutral");
    assert_eq!(walk(&store), expected);
    store.rebuild_script_table().unwrap();
    assert_eq!(walk(&store), expected);
    for _ in 0..5 {
        let next = store.last_commit().tag.height + 1;
        store
            .apply_block_at(
                &BlockChanges::default(),
                BlockTag {
                    height: next,
                    block_hash: [0; 32],
                },
            )
            .unwrap();
    }
    assert_eq!(walk(&store), expected);
    drop(store);
    let (reopened, _) = PageStore::open(directory.path(), small_options()).unwrap();
    assert_eq!(
        walk(&reopened),
        expected,
        "reopened in the middle of the round"
    );
    assert_eq!(reopened.coin_count(), expected.len());
}

#[test]
fn inverse_a_chain_applied_across_a_rebuild_matches_the_reference() {
    let directory = TestDirectory::new("rebuild-chain");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut store = load_engine(directory.path(), &generator, small_options());
    for round in 0..30 {
        if round == 10 {
            store.rebuild_script_table().unwrap();
        }
        let (changes, tag, reference_spent) = generator.next_block();
        assert_eq!(
            store.apply_block_at(&changes, tag).unwrap(),
            reference_spent
        );
    }
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

#[test]
fn derived_a_crash_during_a_rebuild_reopens_on_one_table_or_the_other() {
    for step in [
        WriteStep::TableWrite,
        WriteStep::ManifestWrite,
        WriteStep::ManifestRename,
    ] {
        let (directory, store, expected) = engine_with_reused_new_script("rebuild-crash");
        drop(store);
        let options = PageStoreOptions {
            faults: FaultPlan::stop_before(step, 1),
            ..small_options()
        };
        let (mut faulty, _) = PageStore::open(directory.path(), options).unwrap();
        assert_eq!(
            faulty.rebuild_script_table(),
            Err(EngineError::InjectedFault { step })
        );
        drop(faulty);
        let (reopened, report) = PageStore::open(directory.path(), small_options()).unwrap();
        assert_eq!(walk(&reopened), expected, "{step:?}");
        assert_eq!(
            table_files(&directory),
            1,
            "{step:?}: {:?}",
            report.deleted_files
        );
    }
}

/// Large enough for one segment: a round has one step, and the set moves to a new table at once.
const ONE_SEGMENT_BYTES: u64 = 1 << 20;

fn runs_options(faults: FaultPlan) -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        maintenance: MaintenanceMode::Background,
        segment_target_bytes: ONE_SEGMENT_BYTES,
        faults,
        ..small_options()
    }
}

/// A chain on the runs policy, whose reused script the first table lacks, its first runs written.
fn chain_with_runs(label: &str, faults: FaultPlan) -> (TestDirectory, PageStore, ChainGenerator) {
    let directory = TestDirectory::new(label);
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let (mut store, _) = PageStore::open(directory.path(), runs_options(faults)).unwrap();
    write_runs(&mut store, &mut generator, 1);
    (directory, store, generator)
}

/// Applies `run_count` blocks, each written as a run.
fn write_runs(store: &mut PageStore, generator: &mut ChainGenerator, run_count: usize) {
    for _ in 0..run_count {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        store.flush_young_zone().unwrap();
        store.wait_for_flush().unwrap();
    }
}

fn wait_until(is_reached: impl Fn() -> bool) {
    let start = Instant::now();
    while !is_reached() {
        assert!(start.elapsed() < Duration::from_secs(30), "never reached");
        thread::yield_now();
    }
}

/// Runs are written and named while a table is being made; once made, it is the current one.
#[test]
fn passing_runs_are_written_while_a_table_is_made() {
    let hold = FaultPlan::hold_before(WriteStep::TableWrite, 1);
    let (directory, mut store, mut generator) = chain_with_runs("beside-table", hold.clone());
    store.wait_for_maintenance().unwrap();

    store.start_script_table_rebuild().unwrap();
    wait_until(|| hold.is_holding());
    write_runs(&mut store, &mut generator, 3);

    assert!(store.is_table_rebuild_in_progress());
    assert_eq!(store.take_table_report(), None);
    hold.release();
    store.wait_for_maintenance().unwrap();
    let report = store.take_table_report().unwrap();
    assert!(report.coins_walked > 0);
    assert_eq!(store.take_table_report(), None);
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
    drop(store);
    let (reopened, _) = PageStore::open(directory.path(), runs_options(FaultPlan::none())).unwrap();
    assert_eq!(walk(&reopened), as_list(&generator.sorted_set));
}

/// Cut at any of its steps, after runs were written beside it, a table leaves every one of them, and one
/// table in use.
#[test]
fn breaking_a_table_cut_beside_runs_leaves_the_runs() {
    for step in [WriteStep::ManifestWrite, WriteStep::ManifestRename] {
        let hold = FaultPlan::hold_before(WriteStep::TableWrite, 1);
        let (directory, mut store, mut generator) = chain_with_runs("table-cut", hold.clone());
        store.wait_for_maintenance().unwrap();
        store.start_script_table_rebuild().unwrap();
        wait_until(|| hold.is_holding());
        write_runs(&mut store, &mut generator, 2);
        // The merges of those runs are over: the next manifest is the table's.
        thread::sleep(Duration::from_millis(100));
        hold.stop_at_the_next(step);

        hold.release();

        assert_eq!(
            store.wait_for_maintenance(),
            Err(EngineError::InjectedFault { step })
        );
        drop(store);
        let (mut reopened, _) =
            PageStore::open(directory.path(), runs_options(FaultPlan::none())).unwrap();
        assert_eq!(walk(&reopened), as_list(&generator.sorted_set), "{step:?}");
        assert_eq!(table_files(&directory), 1, "{step:?}");
        reopened.rebuild_script_table().unwrap();
        assert_eq!(walk(&reopened), as_list(&generator.sorted_set), "{step:?}");
    }
}

/// A table whose file cannot be written stops the store, which reopens on the runs named so far and the table
/// it had.
#[test]
fn breaking_a_table_that_cannot_be_written_leaves_the_one_before() {
    let faults = FaultPlan::stop_before(WriteStep::TableWrite, 1);
    let (directory, mut store, generator) = chain_with_runs("table-not-written", faults);
    let entries_before = store.script_table().len();

    store.start_script_table_rebuild().unwrap();

    let refused = store.wait_for_maintenance().unwrap_err().to_string();
    assert!(refused.contains("TableWrite"), "{refused}");
    drop(store);
    let (reopened, _) = PageStore::open(directory.path(), runs_options(FaultPlan::none())).unwrap();
    assert_eq!(walk(&reopened), as_list(&generator.sorted_set));
    assert_eq!(reopened.script_table().len(), entries_before);
    assert_eq!(table_files(&directory), 1);
}

/// A store dropped while a table is being made does not wait for it, and leaves nothing of it.
#[test]
fn inverse_a_store_dropped_during_a_table_reopens_without_it() {
    let (directory, mut store, mut generator) = chain_with_runs("table-dropped", FaultPlan::none());
    store.start_script_table_rebuild().unwrap();
    write_runs(&mut store, &mut generator, 1);

    drop(store);

    let (reopened, _) = PageStore::open(directory.path(), runs_options(FaultPlan::none())).unwrap();
    assert_eq!(walk(&reopened), as_list(&generator.sorted_set));
    assert!(!directory.path().join(CENSUS_DIRECTORY).exists());
}

/// A store killed while it counts the scripts leaves the census: the next opening says that a table is still to
/// be made, once, and one opened after a table was made does not.
#[test]
fn derived_an_opening_says_that_a_table_was_cut_short() {
    let (directory, mut store, _) = chain_with_runs("table-cut-short", FaultPlan::none());
    let was_cut_short = |closed: &TestDirectory| {
        let opened = PageStore::open(closed.path(), runs_options(FaultPlan::none()));
        opened.unwrap().1.was_table_rebuild_cut_short
    };
    store.rebuild_script_table().unwrap();
    drop(store);
    assert!(!was_cut_short(&directory));

    std::fs::create_dir(directory.path().join(CENSUS_DIRECTORY)).unwrap();

    assert!(was_cut_short(&directory));
    assert!(!was_cut_short(&directory));
}

/// Asked for twice, a table is made once.
#[test]
fn neutral_a_rebuild_asked_for_during_another_does_nothing() {
    let hold = FaultPlan::hold_before(WriteStep::TableWrite, 1);
    let (_directory, mut store, _) = chain_with_runs("table-twice", hold.clone());
    store.wait_for_maintenance().unwrap();
    store.start_script_table_rebuild().unwrap();
    wait_until(|| hold.is_holding());

    store.start_script_table_rebuild().unwrap();
    hold.release();
    store.wait_for_maintenance().unwrap();

    assert!(store.take_table_report().is_some());
    assert!(!store.is_table_rebuild_in_progress());
}

/// Once a round has brought every segment to the new table, the file of the old one goes: a store that stays
/// open for weeks keeps one.
#[test]
fn derived_the_older_tables_leave_the_disk_while_the_store_is_open() {
    let (directory, mut store, mut generator) = chain_with_runs("older-tables", FaultPlan::none());
    for _ in 0..3 {
        store.rebuild_script_table().unwrap();
        let rounds_before = store.statistics().segments_compacted;
        while store.statistics().segments_compacted == rounds_before {
            write_runs(&mut store, &mut generator, 1);
            store.wait_for_maintenance().unwrap();
        }

        assert_eq!(store.segments_on_older_tables(), 0);
        assert_eq!(table_files(&directory), 1);
    }
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

/// The same without runs: the manifest that names the new table is written on the thread of the blocks.
#[test]
fn neutral_the_table_of_a_store_without_runs_is_the_current_one_after() {
    let (directory, mut store, expected) = engine_with_reused_new_script("last-table-no-runs");
    store.rebuild_script_table().unwrap();
    let left_behind = store.segments_on_older_tables();
    assert!(left_behind > 0);
    drop(store);

    let (reopened, _) = PageStore::open(directory.path(), small_options()).unwrap();

    assert_eq!(reopened.segments_on_older_tables(), left_behind);
    assert_eq!(walk(&reopened), expected);
}

/// Nothing is written between the end of a table and that of the store. Opened again, the store has the new table, and not
/// the one that its segments still refer to.
#[test]
fn neutral_a_table_made_just_before_the_store_closes_is_the_current_one_after() {
    for is_made_beside in [false, true] {
        let (directory, mut store, generator) = chain_with_runs("last-table", FaultPlan::none());
        store.wait_for_maintenance().unwrap();
        if is_made_beside {
            store.start_script_table_rebuild().unwrap();
            store.wait_for_maintenance().unwrap();
        } else {
            store.rebuild_script_table().unwrap();
        }
        let left_behind = store.segments_on_older_tables();
        assert!(left_behind > 0);
        drop(store);

        let options = runs_options(FaultPlan::none());
        let (reopened, _) = PageStore::open(directory.path(), options).unwrap();

        assert_eq!(reopened.segments_on_older_tables(), left_behind);
        assert_eq!(walk(&reopened), as_list(&generator.sorted_set));
    }
}
