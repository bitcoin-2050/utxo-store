// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A store loaded by several threads, each writing the segments of its parts, holds what a load on
//! one thread makes; so does the census several threads take.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::num::NonZeroUsize;
use std::path::Path;

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep, decode_manifest};
use bitcoin2050_utxo_store::{
    BlockTag, BulkLoad, Coin, EngineError, OutPoint, PageStore, PageStoreOptions, ScriptTable,
    SetInParts, SharedCensus,
};
use support::{
    BASE_HEIGHT, ChainGenerator, ENGINE_SEED, TestDirectory, small_options, table_for, walk,
};

const COIN_COUNT: usize = 3_000;
const TRANSACTIONS_PER_PART: usize = 90;
const CENSUS_CHUNK_KEYS: usize = 200;
const SEVERAL_THREADS: NonZeroUsize = NonZeroUsize::new(4).unwrap();
const BASE: BlockTag = BlockTag {
    height: BASE_HEIGHT,
    block_hash: [0xba; 32],
};

/// The coins of each part.
struct Parts(Vec<Vec<(OutPoint, Coin)>>);

impl SetInParts for Parts {
    type Failure = EngineError;

    fn part_count(&self) -> usize {
        self.0.len()
    }

    fn read_part(
        &self,
        position: usize,
        visit: &mut dyn FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        for (outpoint, coin) in &self.0[position] {
            visit(outpoint, coin)?;
        }
        Ok(())
    }
}

fn coins() -> Vec<(OutPoint, Coin)> {
    ChainGenerator::new(ENGINE_SEED, COIN_COUNT).initial_coins()
}

/// `coins` cut every `transaction_count` transactions.
fn parts_of(coins: &[(OutPoint, Coin)], transaction_count: usize) -> Parts {
    let transactions: Vec<&[(OutPoint, Coin)]> = coins
        .chunk_by(|(first, _), (second, _)| first.txid == second.txid)
        .collect();
    let parts = transactions.chunks(transaction_count);
    Parts(parts.map(<[_]>::concat).collect())
}

fn load_in(directory: &Path, table: ScriptTable) -> BulkLoad {
    BulkLoad::create(directory, table, BASE, small_options()).unwrap()
}

fn store_loaded_in_parts(directory: &Path, parts: &Parts, threads: NonZeroUsize) -> PageStore {
    let mut load = load_in(directory, table_for(&parts.0.concat()));
    load.push_in_parts(parts, threads).unwrap();
    load.finish().unwrap().0
}

fn segment_count(directory: &Path) -> usize {
    let entries = std::fs::read_dir(directory).unwrap();
    let paths = entries.map(|entry| entry.unwrap().path());
    paths
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "segment")
        })
        .count()
}

/// The set of the generator has coins of the last blocks, which stay in memory.
#[test]
fn passing_a_store_loaded_in_parts_holds_every_coin() {
    let directory = TestDirectory::new("load-in-parts");
    let coins = coins();
    let parts = parts_of(&coins, TRANSACTIONS_PER_PART);
    let store = store_loaded_in_parts(directory.path(), &parts, SEVERAL_THREADS);
    assert!(store.layer_counts().young_coins > 0);
    assert_eq!(segment_count(directory.path()), parts.part_count());
    assert_eq!(walk(&store), coins);
}

/// A load over a store would lose the coins it holds.
#[test]
fn breaking_a_load_where_a_store_is_already_is_refused_and_leaves_it() {
    let directory = TestDirectory::new("load-over-a-store");
    let coins = coins();
    let parts = parts_of(&coins, TRANSACTIONS_PER_PART);
    drop(store_loaded_in_parts(
        directory.path(),
        &parts,
        SEVERAL_THREADS,
    ));

    let refusal = BulkLoad::create(directory.path(), table_for(&coins), BASE, small_options());

    let Err(EngineError::DirectoryNotEmpty { path }) = refusal else {
        panic!("the load began over a store");
    };
    assert_eq!(path, directory.path());
    let (store, _report) = PageStore::open(directory.path(), small_options()).unwrap();
    assert_eq!(walk(&store), coins);
}

/// There is no store yet, and somebody makes one: that is what is said, and not that the directory is empty.
#[test]
fn breaking_a_store_that_is_being_loaded_does_not_open() {
    let directory = TestDirectory::new("being-loaded");
    let _load = load_in(directory.path(), ScriptTable::new());

    let refusal = PageStore::open(directory.path(), small_options()).err();

    let path = directory.path().to_path_buf();
    assert_eq!(refusal, Some(EngineError::DirectoryLocked { path }));
}

#[test]
fn neutral_a_load_in_parts_goes_on_from_the_coins_pushed_before_and_after() {
    let directory = TestDirectory::new("load-in-parts-mixed");
    let coins = coins();
    let mut parts = parts_of(&coins, TRANSACTIONS_PER_PART);
    let first = parts.0.remove(0);
    let last = parts.0.pop().unwrap();
    let mut load = load_in(directory.path(), table_for(&coins));
    for (outpoint, coin) in first {
        load.push(outpoint, coin).unwrap();
    }
    load.push_in_parts(&parts, SEVERAL_THREADS).unwrap();
    for (outpoint, coin) in last {
        load.push(outpoint, coin).unwrap();
    }
    let (store, _report) = load.finish().unwrap();
    assert_eq!(walk(&store), coins);
}

#[test]
fn neutral_empty_parts_make_no_segment() {
    let directory = TestDirectory::new("load-in-empty-parts");
    let coins = coins();
    let mut parts = parts_of(&coins, TRANSACTIONS_PER_PART);
    let parts_with_coins = parts.part_count();
    parts.0.insert(1, Vec::new());
    parts.0.push(Vec::new());
    let store = store_loaded_in_parts(directory.path(), &parts, SEVERAL_THREADS);
    assert_eq!(segment_count(directory.path()), parts_with_coins);
    assert_eq!(walk(&store), coins);
}

#[test]
fn breaking_parts_out_of_order_or_that_share_a_transaction_are_refused() {
    let coins = coins();
    let mut swapped = parts_of(&coins, TRANSACTIONS_PER_PART);
    swapped.0.swap(0, 1);
    let cut_at = coins
        .windows(2)
        .position(|pair| pair[0].0.txid == pair[1].0.txid)
        .unwrap()
        + 1;
    let cut_transaction = Parts(vec![coins[..cut_at].to_vec(), coins[cut_at..].to_vec()]);
    for (label, parts) in [("swapped", swapped), ("cut", cut_transaction)] {
        let directory = TestDirectory::new(label);
        let mut load = load_in(directory.path(), table_for(&coins));
        let refusal = load.push_in_parts(&parts, SEVERAL_THREADS).unwrap_err();
        assert!(
            matches!(refusal, EngineError::KeysOutOfOrder { .. }),
            "{label}: {refusal:?}"
        );
    }
}

/// Two coins of one part the wrong way round, or one coin twice: refused with both keys.
#[test]
fn breaking_a_part_out_of_key_order_is_refused_with_both_keys() {
    let coins = coins();
    for (first, second) in [(1, 0), (1, 1)] {
        let directory = TestDirectory::new("part-out-of-order");
        let mut load = load_in(directory.path(), table_for(&coins));
        let part = vec![coins[first].clone(), coins[second].clone()];
        let refusal = load.push_in_parts(&Parts(vec![part]), SEVERAL_THREADS);
        let expected = EngineError::KeysOutOfOrder {
            previous: coins[first].0,
            next: coins[second].0,
        };
        assert_eq!(refusal, Err(expected));
    }
}

/// The coins of the last blocks go to no segment, whose writer would see that they come the wrong way round.
#[test]
fn breaking_young_coins_of_a_part_out_of_key_order_are_refused_with_both_keys() {
    let oldest_young_height = BASE_HEIGHT - small_options().young_age_blocks;
    let mut young = coins();
    young.retain(|(_, coin)| coin.height > oldest_young_height);
    for (first, second) in [(1, 0), (1, 1)] {
        let directory = TestDirectory::new("young-out-of-order");
        let mut load = load_in(directory.path(), table_for(&young));
        let part = vec![young[first].clone(), young[second].clone()];
        let refusal = load.push_in_parts(&Parts(vec![part]), SEVERAL_THREADS);
        let expected = EngineError::KeysOutOfOrder {
            previous: young[first].0,
            next: young[second].0,
        };
        assert_eq!(refusal, Err(expected));
    }
}

/// The key a segment starts from is cut where it differs from the one before: with a whole txid and more, the segment
/// would begin inside a transaction.
#[test]
fn derived_no_transaction_is_cut_between_two_segments() {
    let directory = TestDirectory::new("load-whole-transactions");
    let parts = parts_of(&coins(), usize::MAX);
    drop(store_loaded_in_parts(
        directory.path(),
        &parts,
        SEVERAL_THREADS,
    ));

    let manifest = std::fs::read(directory.path().join("MANIFEST")).unwrap();
    let segments = decode_manifest(&manifest).unwrap().segments;
    assert!(segments.len() > 5);
    for segment in segments {
        assert!(segment.lower_bound.len() <= 32, "{segment:?}");
    }
}

/// One part of the whole set: its segments stay near the size of the others.
#[test]
fn derived_a_part_too_large_for_a_segment_makes_several() {
    let directory = TestDirectory::new("load-in-one-part");
    let coins = coins();
    let parts = parts_of(&coins, usize::MAX);
    let store = store_loaded_in_parts(directory.path(), &parts, SEVERAL_THREADS);
    assert!(segment_count(directory.path()) > 5);
    let largest_segment_bytes = 2 * small_options().segment_target_bytes;
    for entry in std::fs::read_dir(directory.path()).unwrap() {
        let entry = entry.unwrap();
        let is_segment = entry
            .path()
            .extension()
            .is_some_and(|name| name == "segment");
        let slack_bytes = small_options().segment_target_bytes;
        assert!(
            !is_segment || entry.metadata().unwrap().len() < largest_segment_bytes + slack_bytes
        );
    }
    assert_eq!(walk(&store), coins);
}

/// Opened again from its files, checked page by page: what the load wrote is what it adopted.
#[test]
fn inverse_a_store_loaded_in_parts_opens_again_from_its_files() {
    let directory = TestDirectory::new("load-in-parts-reopened");
    let coins = coins();
    let parts = parts_of(&coins, TRANSACTIONS_PER_PART);
    let mut load = load_in(directory.path(), table_for(&coins));
    load.push_in_parts(&parts, SEVERAL_THREADS).unwrap();
    let (adopted, _report) = load.finish_adopting_written().unwrap();
    let adopted_coins = walk(&adopted);
    drop(adopted);
    let options: PageStoreOptions = small_options();
    let (reopened, _opening) = PageStore::open(directory.path(), options).unwrap();
    assert_eq!(walk(&reopened), adopted_coins);
    assert_eq!(adopted_coins, coins);
}

/// Counted by several threads, whichever takes a script, the scripts make the same store.
#[test]
fn derived_a_census_taken_by_several_threads_ranks_as_one() {
    let coins = coins();
    let parts = parts_of(&coins, TRANSACTIONS_PER_PART);
    let census_directory = TestDirectory::new("shared-census");
    let census = SharedCensus::spilling_into(census_directory.path(), CENSUS_CHUNK_KEYS);
    std::thread::scope(|scope| {
        for part in &parts.0 {
            let census = &census;
            scope.spawn(move || {
                let mut borrowed = census.borrow();
                for (_outpoint, coin) in part {
                    borrowed.add(&coin.script_pubkey);
                }
            });
        }
    });
    let mut ranking = census.into_ranking(SEVERAL_THREADS).unwrap();
    ranking.offer_in_parts(&parts, SEVERAL_THREADS).unwrap();
    let table = ranking.into_table().unwrap();
    assert_eq!(table.encode(), table_for(&coins).encode());

    let directory = TestDirectory::new("shared-census-store");
    let mut load = load_in(directory.path(), table);
    load.push_in_parts(&parts, SEVERAL_THREADS).unwrap();
    assert_eq!(walk(&load.finish().unwrap().0), coins);
}

/// Few enough to stay in memory, the scripts counted make the same table, and nothing is written.
#[test]
fn neutral_a_census_kept_in_memory_writes_no_file() {
    let coins = coins();
    let parts = parts_of(&coins, TRANSACTIONS_PER_PART);
    let census_directory = TestDirectory::new("census-in-memory");
    let census = SharedCensus::spilling_into(census_directory.path(), COIN_COUNT);
    let mut borrowed = [census.borrow(), census.borrow()];
    for (position, (_outpoint, coin)) in coins.iter().enumerate() {
        borrowed[position % 2].add(&coin.script_pubkey);
    }
    drop(borrowed);

    let mut ranking = census.into_ranking(SEVERAL_THREADS).unwrap();

    ranking.offer_in_parts(&parts, SEVERAL_THREADS).unwrap();
    let table = ranking.into_table().unwrap();
    assert_eq!(table.encode(), table_for(&coins).encode());
    assert!(!census_directory.path().exists());
}

/// The durable steps of a load, in their order.
const LOAD_STEPS: [WriteStep; 7] = [
    WriteStep::TableWrite,
    WriteStep::LoadSegmentWrite,
    WriteStep::LoadJournalWrite,
    WriteStep::LoadSegmentSync,
    WriteStep::LoadDirectorySync,
    WriteStep::ManifestWrite,
    WriteStep::ManifestRename,
];

/// What a load is given: every coin in parts, or one after the other.
#[derive(Debug, Clone, Copy)]
enum LoadedBy {
    Parts,
    Pushes,
}

/// Loads `parts` in `directory`, stopped where `faults` says.
fn load_until(
    directory: &Path,
    parts: &Parts,
    way: LoadedBy,
    faults: FaultPlan,
) -> Result<(), EngineError> {
    let options = PageStoreOptions {
        faults,
        ..small_options()
    };
    let coins = parts.0.concat();
    let mut load = BulkLoad::create(directory, table_for(&coins), BASE, options)?;
    match way {
        LoadedBy::Parts => load.push_in_parts(parts, SEVERAL_THREADS)?,
        LoadedBy::Pushes => {
            for (outpoint, coin) in coins {
                load.push(outpoint, coin)?;
            }
        }
    }
    load.finish().map(|_opened| ())
}

/// A load stopped before each of its steps, each time it comes: the directory holds no store, and
/// says so. The manifest comes last: once it is there, the store is whole. So a manifest is never
/// beside a segment still to be synced, which a power cut would take away.
#[test]
fn derived_a_load_stopped_before_any_step_leaves_no_store() {
    let coins = coins();
    let parts = parts_of(&coins, TRANSACTIONS_PER_PART);
    for way in [LoadedBy::Parts, LoadedBy::Pushes] {
        let mut stops_at_each_step = Vec::new();
        for step in LOAD_STEPS {
            let mut stops = 0;
            loop {
                let directory = TestDirectory::new("load-stopped");
                let faults = FaultPlan::stop_before(step, stops + 1);
                let loaded = load_until(directory.path(), &parts, way, faults);
                let opened = PageStore::open(directory.path(), small_options());
                if loaded.is_ok() {
                    assert_eq!(walk(&opened.unwrap().0), coins, "{way:?}, {step:?}");
                    break;
                }
                stops += 1;
                assert_eq!(loaded, Err(EngineError::InjectedFault { step }));
                let path = directory.path().to_path_buf();
                assert_eq!(
                    opened.err(),
                    Some(EngineError::NoManifest { path }),
                    "{way:?}, {step:?} number {stops}"
                );
            }
            stops_at_each_step.push(stops);
        }
        // Each segment is synced once.
        let segment_count = stops_at_each_step[1];
        assert!(segment_count > 5, "{way:?}: {segment_count} segments");
        let expected = [1, segment_count, 1, segment_count, 1, 1, 1];
        assert_eq!(stops_at_each_step, expected, "{way:?}");
    }
}

/// A content that begins with the letter `j` marks a coin that nobody can spend. A block leaves it out; a load that took it
/// would give a store that cannot undo the step that spends it. Both ways to load refuse it, among the old coins and among
/// those of the last blocks, and say which it is.
#[test]
fn breaking_a_coin_that_nobody_can_spend_is_refused_by_both_ways_to_load() {
    const NAME_STARTING_WITH_J: &[u8] = b"jean";
    for height in [1, BASE_HEIGHT] {
        let mut coins = coins();
        let (refused, never_spendable) = &mut coins[7];
        never_spendable.script_pubkey = NAME_STARTING_WITH_J.into();
        never_spendable.height = height;
        let refusal = EngineError::CoinNeverSpendable { outpoint: *refused };

        let one_by_one = TestDirectory::new("load-never-spendable");
        let mut load = load_in(one_by_one.path(), ScriptTable::new());
        let mut pushed = coins
            .iter()
            .map(|(outpoint, coin)| load.push(*outpoint, coin.clone()));
        assert_eq!(pushed.find_map(Result::err), Some(refusal.clone()));

        let in_parts = TestDirectory::new("load-never-spendable-in-parts");
        let mut load_in_parts = load_in(in_parts.path(), ScriptTable::new());
        let parts = parts_of(&coins, TRANSACTIONS_PER_PART);
        assert_eq!(
            load_in_parts.push_in_parts(&parts, SEVERAL_THREADS),
            Err(refusal)
        );
    }
}
