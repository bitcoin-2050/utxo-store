// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A walk whose pages are read and decoded ahead by other threads: the caller sees the coins that one
//! thread alone would show it, in the same order, and no more of them when the walk ends early.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::thread;

use bitcoin2050_utxo_store::error::RecordError;
use bitcoin2050_utxo_store::{
    Coin, EngineError, OutPoint, PageStore, PageStoreOptions, YoungZonePolicy,
};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, files_with_extension, load_engine,
    overwrite_at, small_options, walk,
};

/// A megabyte of pages: many parts of what a thread decodes at once.
const INITIAL_COINS: usize = 20_000;
const BLOCKS_ABOVE_THE_SEGMENTS: usize = 40;
/// Enough for several threads to keep their parts.
const WIDE_SPAN_BYTES: u64 = 4 << 20;
/// Too little for a thread of its own.
const NARROW_SPAN_BYTES: u64 = 8 << 10;

fn options(merge_span_bytes: u64) -> PageStoreOptions {
    PageStoreOptions {
        segment_target_bytes: 300 << 10,
        merge_span_bytes,
        ..small_options()
    }
}

/// Coins in several segments, then blocks that spend some of them and make others.
fn store_of(label: &str, options: PageStoreOptions) -> (TestDirectory, PageStore, ChainGenerator) {
    let directory = TestDirectory::new(label);
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, options.clone()));
    let is_kept_in_runs = options.young_zone_policy == YoungZonePolicy::SortedRuns;
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    for position in 0..BLOCKS_ABOVE_THE_SEGMENTS {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        if is_kept_in_runs && position % 7 == 0 {
            store.flush_young_zone().unwrap();
        }
    }
    (directory, store, generator)
}

#[test]
fn passing_the_coins_come_in_key_order_whatever_layer_holds_them() {
    let in_runs = PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        ..options(WIDE_SPAN_BYTES)
    };
    for (label, options) in [
        ("ahead-zone", options(WIDE_SPAN_BYTES)),
        ("ahead-runs", in_runs),
    ] {
        let (_directory, store, generator) = store_of(label, options);
        assert!(walk(&store) == as_list(&generator.sorted_set), "{label}");
    }
}

/// The memory allowed changes how many threads decode the pages, and nothing else. Each page is read once.
#[test]
fn neutral_the_memory_allowed_changes_nothing_of_a_walk() {
    let mut walks = Vec::new();
    for (label, span_bytes) in [
        ("ahead-wide", WIDE_SPAN_BYTES),
        ("ahead-narrow", NARROW_SPAN_BYTES),
    ] {
        let (directory, store, _) = store_of(label, options(span_bytes));
        let read_before = store.read_bytes().walk_bytes;
        let coins = walk(&store);
        let read_bytes = store.read_bytes().walk_bytes - read_before;
        let segments = files_with_extension(directory.path(), "segment");
        let file_bytes: u64 = segments
            .iter()
            .map(|path| path.metadata().unwrap().len())
            .sum();
        assert!(
            read_bytes <= file_bytes,
            "{label}: {read_bytes} read of {file_bytes}"
        );
        walks.push(coins);
    }
    assert!(walks[0] == walks[1], "another set");
}

/// The caller stops at a coin: it has seen those before it, in their order, and not one more.
#[test]
fn breaking_a_visitor_that_stops_sees_no_other_coin() {
    let (_directory, store, generator) = store_of("ahead-stopped", options(WIDE_SPAN_BYTES));
    let whole = as_list(&generator.sorted_set);
    let enough = || EngineError::WalkStopped {
        reason: "enough".to_owned(),
    };
    for last in [0, 1, 7_000, whole.len() - 1] {
        let mut seen: Vec<(OutPoint, Coin)> = Vec::new();
        let walked = store.for_each_coin_in_key_order(|outpoint, coin| {
            seen.push((*outpoint, coin.clone()));
            if seen.len() > last {
                Err(enough())
            } else {
                Ok(())
            }
        });
        assert_eq!(walked, Err(enough()));
        assert!(seen == whole[..=last], "stopped at {last}");
    }
}

/// A page changed on the disk since the opening: the walk shows the coins before it, then says which it is.
#[test]
fn breaking_a_page_damaged_since_the_opening_ends_the_walk_there() {
    let (directory, store, generator) = store_of("ahead-damaged", options(WIDE_SPAN_BYTES));
    let whole = as_list(&generator.sorted_set);
    let segments = files_with_extension(directory.path(), "segment");
    let damaged = &segments[segments.len() / 2];
    let middle = damaged.metadata().unwrap().len() / 2;
    overwrite_at(damaged, &[0x5a; 64], middle);

    let mut seen = 0;
    let walked = store.for_each_coin_in_key_order(|outpoint, coin| {
        assert_eq!((*outpoint, coin), (whole[seen].0, &whole[seen].1));
        seen += 1;
        Ok(())
    });

    assert!(
        matches!(
            walked,
            Err(EngineError::PageRecord {
                error: RecordError::ChecksumMismatch { .. },
                ..
            })
        ),
        "{walked:?}"
    );
    assert!(seen > 0 && seen < whole.len(), "{seen} of {}", whole.len());
}

/// The snapshot stays as it was while the store goes on, on another thread.
#[test]
fn inverse_a_snapshot_walked_beside_new_blocks_shows_the_coins_before_them() {
    let (_directory, mut store, mut generator) =
        store_of("ahead-snapshot", options(WIDE_SPAN_BYTES));
    let before = as_list(&generator.sorted_set);
    let snapshot = store.coin_walk_snapshot().unwrap();
    let walked = thread::spawn(move || {
        let mut coins = Vec::new();
        let count = snapshot.for_each_coin_in_key_order(|outpoint, coin| {
            coins.push((*outpoint, coin.clone()));
            Ok(())
        });
        (count.unwrap(), coins)
    });
    for _ in 0..BLOCKS_ABOVE_THE_SEGMENTS {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }

    let (count, coins) = walked.join().unwrap();

    assert_eq!(count, u64::try_from(before.len()).unwrap());
    assert!(coins == before, "another set");
    let after = as_list(&generator.sorted_set);
    assert!(walk(&store) == after, "another set");
}

/// Whatever decodes the pages, the caller is called on its own thread: it may use what no other thread may.
#[test]
fn derived_the_visitor_is_called_on_the_thread_that_walks() {
    let (_directory, store, _) = store_of("ahead-thread", options(WIDE_SPAN_BYTES));
    let here = thread::current().id();
    let seen_here = std::rc::Rc::new(std::cell::Cell::new(0_u64));
    let visited = store.for_each_coin_in_key_order(|_, _| {
        assert_eq!(thread::current().id(), here);
        seen_here.set(seen_here.get() + 1);
        Ok(())
    });
    assert_eq!(visited, Ok(seen_here.get()));
}
