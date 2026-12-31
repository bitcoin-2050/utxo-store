// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The set over each database keeps the promises of the store it is compared with: the cases of the
//! crate, asked of the three.

#[path = "../../tests/contract_cases/mod.rs"]
mod contract_cases;
mod support;

use bitcoin2050_utxo_store::UtxoStore;
use bitcoin2050_utxo_store_comparison::databases::{Fjall, Lmdb, Redb, RocksDb};
use bitcoin2050_utxo_store_comparison::key_value::{KeyValueCoins, OpenDatabase};
use contract_cases::StoreUnderTest;
use support::TestDirectory;

const CACHE_BYTES: usize = 1 << 20;
const READING_THREADS: usize = 4;

fn under_test(
    name: &'static str,
    open: impl FnOnce(&TestDirectory) -> Box<dyn UtxoStore>,
) -> StoreUnderTest {
    let directory = TestDirectory::new(name);
    StoreUnderTest {
        name,
        store: open(&directory),
        _kept: Some(Box::new(directory)),
    }
}

fn empty_set<Database: OpenDatabase + 'static>(directory: &TestDirectory) -> Box<dyn UtxoStore> {
    let database = Database::open(directory.path(), CACHE_BYTES).unwrap();
    Box::new(KeyValueCoins::new(database, 0, READING_THREADS).unwrap())
}

/// One fresh, empty set over each database.
fn every_store() -> Vec<StoreUnderTest> {
    vec![
        under_test("RocksDB", empty_set::<RocksDb>),
        under_test("LMDB", empty_set::<Lmdb>),
        under_test("redb", empty_set::<Redb>),
        under_test("fjall", empty_set::<Fjall>),
    ]
}
