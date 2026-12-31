// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The five stores do the same work: the same coins loaded, the same coins given back for each block,
//! the same answers at the end. They are compared with the set in memory, which has nothing to gain.

mod support;

use bitcoin2050_utxo_store::{Coin, OutPoint, ReferenceStore, SpentCoins, UtxoStore};
use bitcoin2050_utxo_store_comparison::cold_files::forget_cached_files;
use bitcoin2050_utxo_store_comparison::databases::{Fjall, Lmdb, Redb, RocksDb};
use bitcoin2050_utxo_store_comparison::key_value::{KeyValueCoins, KeyValueDatabase, OpenDatabase};
use bitcoin2050_utxo_store_comparison::page_store::{loaded_page_store, page_store_options};
use bitcoin2050_utxo_store_comparison::work::{Contender, WorkSize, measure, measure_in_memory};
use bitcoin2050_utxo_store_comparison::workload::{BlockMaker, loaded_coin};
use support::TestDirectory;

const LOADED_COINS: u64 = 40_000;
const BLOCKS: usize = 4;
const CACHE_BYTES: usize = 1 << 20;
const READING_THREADS: usize = 4;

fn loaded_coins() -> Vec<(OutPoint, Coin)> {
    (0..LOADED_COINS)
        .map(|position| loaded_coin(position, LOADED_COINS))
        .collect()
}

fn loaded_reference() -> ReferenceStore {
    let mut reference = ReferenceStore::new();
    for (outpoint, coin) in loaded_coins() {
        reference.insert_coin(outpoint, coin);
    }
    reference
}

/// In two batches: the second goes after the first.
fn loaded_database<Database: OpenDatabase>(directory: &TestDirectory) -> KeyValueCoins<Database> {
    let database = Database::open(directory.path(), CACHE_BYTES).unwrap();
    let mut store = KeyValueCoins::new(database, 0, READING_THREADS).unwrap();
    let coins = loaded_coins();
    let (first, second) = coins.split_at(coins.len() / 3);
    store.load_sorted(first).unwrap();
    store.load_sorted(second).unwrap();
    store.sync().unwrap();
    store
}

/// The five, loaded, and what holds their files.
fn every_loaded_store() -> Vec<(&'static str, Box<dyn UtxoStore>, TestDirectory)> {
    let mut stores = Vec::new();
    for contender in Contender::ALL {
        let directory = TestDirectory::new(contender.name());
        let store: Box<dyn UtxoStore> = match contender {
            Contender::UtxoStore => Box::new(
                loaded_page_store(
                    directory.path(),
                    LOADED_COINS,
                    page_store_options(READING_THREADS, 0),
                )
                .unwrap(),
            ),
            Contender::RocksDb => Box::new(loaded_database::<RocksDb>(&directory)),
            Contender::Lmdb => Box::new(loaded_database::<Lmdb>(&directory)),
            Contender::Redb => Box::new(loaded_database::<Redb>(&directory)),
            Contender::Fjall => Box::new(loaded_database::<Fjall>(&directory)),
        };
        stores.push((contender.name(), store, directory));
    }
    stores
}

fn assert_same_coins(name: &str, store: &dyn UtxoStore, reference: &ReferenceStore) {
    assert_eq!(store.coin_count(), reference.coin_count(), "{name}");
    for (outpoint, _) in loaded_coins() {
        assert_eq!(
            store.coin(&outpoint),
            reference.coin(&outpoint),
            "{name}: {outpoint}"
        );
    }
}

#[test]
fn passing_every_store_holds_the_loaded_coins() {
    let reference = loaded_reference();
    assert_eq!(u64::try_from(reference.coin_count()), Ok(LOADED_COINS));
    for (name, store, _directory) in every_loaded_store() {
        assert_same_coins(name, store.as_ref(), &reference);
    }
}

/// Coins the set holds and coins it does not, more than one thread takes.
#[test]
fn passing_several_threads_read_the_coins_that_one_reads() {
    fn assert_reads<Database: OpenDatabase>(name: &str) {
        let directory = TestDirectory::new(name);
        let store = loaded_database::<Database>(&directory);
        let reference = loaded_reference();
        let mut outpoints = Vec::new();
        for (outpoint, _) in loaded_coins().into_iter().step_by(37) {
            let absent = OutPoint {
                output_index: outpoint.output_index + 1_000,
                ..outpoint
            };
            outpoints.extend([outpoint, absent]);
        }
        let mut expected = Vec::new();
        for outpoint in &outpoints {
            expected.push(reference.coin(outpoint).unwrap());
        }
        assert_eq!(store.coins_alone(&outpoints).unwrap(), expected, "{name}");
        assert_eq!(
            store.coins_together(&outpoints).unwrap(),
            expected,
            "{name}"
        );
    }
    assert_reads::<RocksDb>("RocksDB");
    assert_reads::<Lmdb>("LMDB");
    assert_reads::<Redb>("redb");
    assert_reads::<Fjall>("fjall");
}

/// The coins a block spends come back in the same order from each, and those it creates are there.
#[test]
fn derived_every_store_gives_the_same_answers_to_the_same_blocks() {
    for (name, mut store, _directory) in every_loaded_store() {
        let mut reference = loaded_reference();
        let mut maker = BlockMaker::new(LOADED_COINS);
        for _ in 0..BLOCKS {
            let block = maker.next_block();
            let expected = reference.apply_block(&block).unwrap();
            assert_ne!(expected, SpentCoins::default());
            assert_eq!(store.apply_block(&block).unwrap(), expected, "{name}");
            for transaction in &block.transactions {
                for creation in &transaction.created {
                    let outpoint = creation.outpoint;
                    assert_eq!(store.coin(&outpoint), reference.coin(&outpoint), "{name}");
                }
            }
        }
        assert_same_coins(name, store.as_ref(), &reference);
    }
}

#[test]
fn inverse_every_store_goes_back_to_the_loaded_coins() {
    let loaded = loaded_reference();
    for (name, mut store, _directory) in every_loaded_store() {
        let mut maker = BlockMaker::new(LOADED_COINS);
        let mut applied = Vec::new();
        for _ in 0..BLOCKS {
            let block = maker.next_block();
            let spent_coins = store.apply_block(&block).unwrap();
            applied.push((block, spent_coins));
        }
        for (block, spent_coins) in applied.iter().rev() {
            store.undo_block(block, spent_coins).unwrap();
        }
        assert_same_coins(name, store.as_ref(), &loaded);
    }
}

/// The blocks are drawn from a seed: the five are given the same, whatever they answer.
#[test]
fn neutral_the_work_is_the_same_each_time() {
    let mut first = BlockMaker::new(LOADED_COINS);
    let mut second = BlockMaker::new(LOADED_COINS);
    for _ in 0..BLOCKS {
        let block = first.next_block();
        assert_eq!(block, second.next_block());
        let input_count: usize = block.transactions.iter().map(|one| one.spent.len()).sum();
        assert_eq!(input_count, 6_000);
    }
    assert!(loaded_coins().is_sorted_by(|one, next| one.0 < next.0));
}

/// What the program compares before it prints a time.
#[test]
fn derived_the_measured_answers_are_the_same_for_the_five() {
    let size = WorkSize {
        coin_count: LOADED_COINS,
        block_count: BLOCKS,
        cache_bytes: CACHE_BYTES,
        reading_threads: READING_THREADS,
    };
    let mut answers = Vec::new();
    for contender in Contender::ALL {
        let directory = TestDirectory::new(contender.name());
        let measured = measure(contender, directory.path(), size).unwrap();
        let mut in_memory = Vec::new();
        for cache_bytes in [CACHE_BYTES, 0] {
            let other_directory = TestDirectory::new(contender.name());
            let size_in_memory = WorkSize {
                cache_bytes,
                ..size
            };
            let looked_up = measure_in_memory(contender, other_directory.path(), size_in_memory);
            in_memory.push(looked_up.unwrap().answers);
        }
        answers.push((measured.answers, measured.coin_count, in_memory));
    }
    assert!(
        answers.windows(2).all(|pair| pair[0] == pair[1]),
        "{answers:?}"
    );
}

/// Whatever their size, and with a store that has them open.
#[test]
fn neutral_files_taken_out_of_memory_keep_their_bytes() {
    let files = TestDirectory::new("cold");
    let mut contents = Vec::new();
    std::fs::create_dir(files.path().join("folder")).unwrap();
    for (name, size_bytes) in [("empty", 0), ("small", 5), ("folder/large", (3 << 20) + 7)] {
        let bytes: Vec<u8> = (0..=u8::MAX).cycle().take(size_bytes).collect();
        std::fs::write(files.path().join(name), &bytes).unwrap();
        contents.push((name, bytes));
    }
    forget_cached_files(files.path()).unwrap();
    for (name, bytes) in contents {
        let read = std::fs::read(files.path().join(name)).unwrap();
        assert_eq!(read, bytes, "{name}");
    }
    let reference = loaded_reference();
    for (name, store, directory) in every_loaded_store() {
        forget_cached_files(directory.path()).unwrap();
        assert_same_coins(name, store.as_ref(), &reference);
    }
}

/// A database that fails is an error of the set, never an empty answer.
#[test]
fn breaking_a_database_that_fails_is_told() {
    struct FailingDatabase;
    impl KeyValueDatabase for FailingDatabase {
        fn load_sorted(
            &mut self,
            _coins: &[bitcoin2050_utxo_store_comparison::key_value::StoredCoin],
        ) -> Result<(), String> {
            Err("no space left".to_owned())
        }
        fn get_all(
            &self,
            _keys: &[bitcoin2050_utxo_store_comparison::key_value::Key],
        ) -> Result<Vec<Option<Vec<u8>>>, String> {
            Err("cannot read".to_owned())
        }
        fn for_each(
            &self,
            _visit: &mut bitcoin2050_utxo_store_comparison::key_value::EntryVisitor<'_>,
        ) -> Result<(), String> {
            Err("cannot read".to_owned())
        }
        fn write_all(
            &mut self,
            _changes: &[bitcoin2050_utxo_store_comparison::key_value::Change],
        ) -> Result<(), String> {
            Err("no space left".to_owned())
        }
        fn sync(&mut self) -> Result<(), String> {
            Err("no space left".to_owned())
        }
    }
    let mut store = KeyValueCoins::new(FailingDatabase, 0, READING_THREADS).unwrap();
    assert_eq!(
        store.load_sorted(&loaded_coins()),
        Err("no space left".to_owned())
    );
    let outpoints: Vec<OutPoint> = loaded_coins().into_iter().map(|coin| coin.0).collect();
    let refusals = [
        store.coin(&outpoints[0]).unwrap_err(),
        store.coins_together(&outpoints).unwrap_err(),
    ];
    for refusal in refusals {
        assert_eq!(refusal.to_string(), "storage: cannot read");
    }
    assert_eq!(store.coin_count(), 0);
}
