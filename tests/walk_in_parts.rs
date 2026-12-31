// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The set walked on several threads: its parts put one after the other are the set in key order,
//! whatever the number of threads, and the walk ends with its caller or on a page it cannot read.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::path::Path;

use bitcoin2050_utxo_store::error::RecordError;
use bitcoin2050_utxo_store::{
    Coin, EngineError, OutPoint, PageStore, PageStoreOptions, WalkedCoins, YoungZonePolicy,
};
use support::{ChainGenerator, ENGINE_SEED, TestDirectory, as_list, load_engine, small_options};

const INITIAL_COINS: usize = 2_000;
const BLOCKS_ABOVE_THE_SEGMENTS: usize = 12;
const BLOCKS_PER_FLUSH: usize = 5;
const SEVERAL_THREADS: NonZeroUsize = NonZeroUsize::new(4).unwrap();

#[derive(Debug, Default)]
struct ListedPart(Vec<(OutPoint, Coin)>);

impl WalkedCoins for ListedPart {
    fn add(&mut self, outpoint: &OutPoint, coin: &Coin) {
        self.0.push((*outpoint, coin.clone()));
    }
}

/// Coins in the segments, in runs above them, and in the young zone.
fn store_of_every_layer(label: &str) -> (TestDirectory, PageStore, ChainGenerator) {
    let directory = TestDirectory::new(label);
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let options = PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        ..small_options()
    };
    let (mut store, _report) = PageStore::open(directory.path(), options).unwrap();
    for position in 1..=BLOCKS_ABOVE_THE_SEGMENTS {
        let (changes, tag, _spent) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        if position % BLOCKS_PER_FLUSH == 0 {
            store.flush_young_zone().unwrap();
        }
    }
    (directory, store, generator)
}

fn parts_of(
    store: &PageStore,
    thread_count: NonZeroUsize,
) -> Result<Vec<Vec<(OutPoint, Coin)>>, EngineError> {
    let mut parts = Vec::new();
    let walk = store.coin_walk_snapshot()?;
    let _walked = walk.walk_in_parts(thread_count, &ListedPart::default, &mut |part| {
        parts.push(part.0);
        ControlFlow::Continue(())
    })?;
    Ok(parts)
}

/// Flips one bit in the middle of the middle segment of `directory`.
fn damage_a_segment(directory: &Path) {
    let mut segment_files = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path
            .extension()
            .is_some_and(|extension| extension == "segment")
        {
            segment_files.push(path);
        }
    }
    segment_files.sort();
    let damaged_file = &segment_files[segment_files.len() / 2];
    let mut bytes = std::fs::read(damaged_file).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x01;
    std::fs::write(damaged_file, bytes).unwrap();
}

#[test]
fn passing_the_parts_of_a_walk_make_the_set_in_key_order() {
    let (_directory, store, generator) = store_of_every_layer("parts-in-order");
    let parts = parts_of(&store, SEVERAL_THREADS).unwrap();
    assert!(parts.len() > SEVERAL_THREADS.get(), "{} parts", parts.len());
    assert_eq!(parts.concat(), as_list(&generator.sorted_set));
}

#[test]
fn neutral_the_number_of_threads_changes_no_part() {
    let (_directory, store, _generator) = store_of_every_layer("parts-of-one-thread");
    let of_one_thread = parts_of(&store, NonZeroUsize::MIN).unwrap();
    assert_eq!(parts_of(&store, SEVERAL_THREADS).unwrap(), of_one_thread);
}

#[test]
fn derived_no_part_cuts_a_transaction() {
    let (_directory, store, _generator) = store_of_every_layer("whole-transactions");
    let mut parts = parts_of(&store, SEVERAL_THREADS).unwrap();
    parts.retain(|part| !part.is_empty());
    for neighbours in parts.windows(2) {
        let (last, _) = neighbours[0].last().unwrap();
        let (first, _) = neighbours[1].first().unwrap();
        assert_ne!(last.txid, first.txid);
    }
}

#[test]
fn breaking_a_damaged_page_ends_a_walk_on_several_threads() {
    let (directory, store, _generator) = store_of_every_layer("parts-damaged");
    damage_a_segment(directory.path());
    let refusal = parts_of(&store, SEVERAL_THREADS).unwrap_err();
    assert!(
        matches!(
            refusal,
            EngineError::PageRecord {
                error: RecordError::ChecksumMismatch { .. },
                ..
            }
        ),
        "{refusal:?}"
    );
}

#[test]
fn inverse_a_caller_that_has_enough_ends_the_walk() {
    let (_directory, store, _generator) = store_of_every_layer("parts-ended");
    let mut taken = 0;
    let walk = store.coin_walk_snapshot().unwrap();
    let walked = walk
        .walk_in_parts(SEVERAL_THREADS, &ListedPart::default, &mut |_part| {
            taken += 1;
            ControlFlow::Break(())
        })
        .unwrap();
    assert!(walked.is_break());
    assert_eq!(taken, 1);
}
