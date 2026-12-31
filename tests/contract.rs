// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The two stores of this crate keep the promises of [`UtxoStore`]: the one in memory, and the one
//! on disk, empty at first, its young coins in memory or written as runs.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod contract_cases;
mod support;

use bitcoin2050_utxo_store::{
    BlockTag, BulkLoad, PageStoreOptions, ReferenceStore, ScriptTable, YoungZonePolicy,
};
use contract_cases::StoreUnderTest;
use support::{TestDirectory, small_options};

fn empty_page_store(name: &'static str, policy: YoungZonePolicy) -> StoreUnderTest {
    let directory = TestDirectory::new("contract");
    let options = PageStoreOptions {
        young_zone_policy: policy,
        ..small_options()
    };
    let before_the_first_block = BlockTag {
        height: 0,
        block_hash: [0; 32],
    };
    let load = BulkLoad::create(
        directory.path(),
        ScriptTable::new(),
        before_the_first_block,
        options,
    );
    let (store, _report) = load.unwrap().finish().unwrap();
    StoreUnderTest {
        name,
        store: Box::new(store),
        _kept: Some(Box::new(directory)),
    }
}

/// One fresh, empty instance of every store.
fn every_store() -> Vec<StoreUnderTest> {
    vec![
        StoreUnderTest {
            name: "in memory",
            store: Box::new(ReferenceStore::new()),
            _kept: None,
        },
        empty_page_store("on disk, by age", YoungZonePolicy::AgeInMemory),
        empty_page_store("on disk, as runs", YoungZonePolicy::SortedRuns),
    ]
}
