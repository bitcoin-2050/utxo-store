// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The coins of a range of outpoints: those a walk of the whole set shows there, whatever layer holds them, for
//! the reading of the pages of the range alone.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::ops::{Bound, RangeBounds};

use bitcoin2050_utxo_store::error::RecordError;
use bitcoin2050_utxo_store::{
    Coin, EngineError, OutPoint, PageStore, PageStoreOptions, YoungZonePolicy,
};
use support::{
    ChainGenerator, ENGINE_SEED, SeededRandom, TestDirectory, as_list, files_with_extension,
    load_engine, overwrite_at, small_options,
};

const INITIAL_COINS: usize = 6_000;
const BLOCKS_ABOVE_THE_SEGMENTS: usize = 25;

fn in_runs() -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        ..small_options()
    }
}

/// Coins in many segments, and in the layers that `options` keep above them.
fn store_with(
    label: &str,
    options: PageStoreOptions,
) -> (TestDirectory, PageStore, ChainGenerator) {
    let directory = TestDirectory::new(label);
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let is_kept_in_runs = options.young_zone_policy == YoungZonePolicy::SortedRuns;
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    for position in 0..BLOCKS_ABOVE_THE_SEGMENTS {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        if is_kept_in_runs && position % 6 == 0 {
            store.flush_young_zone().unwrap();
        }
    }
    (directory, store, generator)
}

fn coins_in(
    store: &PageStore,
    range: impl RangeBounds<OutPoint>,
) -> Result<Vec<(OutPoint, Coin)>, EngineError> {
    let mut coins = Vec::new();
    let visited = store.for_each_coin_in_range(range, |outpoint, coin| {
        coins.push((*outpoint, coin.clone()));
        Ok(())
    })?;
    assert_eq!(visited, u64::try_from(coins.len()).unwrap());
    Ok(coins)
}

/// Any two ends, on a coin or between two, included or not.
#[test]
fn passing_a_range_holds_the_coins_that_the_whole_set_has_there() {
    let mut random = SeededRandom::new(ENGINE_SEED);
    for (label, options) in [("range-zone", small_options()), ("range-runs", in_runs())] {
        let (_directory, store, generator) = store_with(label, options);
        let every_coin = as_list(&generator.sorted_set);
        for _ in 0..200 {
            let mut ends = [0, 1].map(|_| match random.below(2) {
                0 => every_coin[random.below(every_coin.len())].0,
                _ => OutPoint {
                    txid: random.array32(),
                    output_index: 1,
                },
            });
            ends.sort();
            let [first, last] = ends;
            let start = [Bound::Included(first), Bound::Excluded(first)][random.below(2)];
            let end = [Bound::Included(last), Bound::Excluded(last)][random.below(2)];
            if first == last {
                continue;
            }
            let expected: Vec<(OutPoint, Coin)> = generator
                .sorted_set
                .range((start, end))
                .map(|(outpoint, coin)| (*outpoint, coin.clone()))
                .collect();
            assert!(
                coins_in(&store, (start, end)).unwrap() == expected,
                "{label}: {start:?} to {end:?}"
            );
        }
    }
}

/// Every output of a transaction, and every txid that starts alike.
#[test]
fn derived_a_prefix_gives_the_coins_that_start_with_it() {
    let (_directory, store, generator) = store_with("range-prefix", small_options());
    let every_coin = as_list(&generator.sorted_set);
    let txid = every_coin[every_coin.len() / 3].0.txid;
    let too_long = [&txid[..], b"what is past the 32 bytes"].concat();
    for prefix in [
        &[][..],
        &txid[..1],
        &txid[..2],
        &txid,
        &too_long,
        &[0xff],
        &[0xff; 32],
    ] {
        let compared = &prefix[..prefix.len().min(32)];
        let mut expected = every_coin.clone();
        expected.retain(|(outpoint, _)| outpoint.txid.starts_with(compared));
        let found = coins_in(&store, OutPoint::starting_with(prefix)).unwrap();
        assert!(found == expected, "{prefix:02x?}");
    }
}

#[test]
fn neutral_a_range_that_holds_no_outpoint_gives_nothing() {
    let (_directory, store, generator) = store_with("range-empty", small_options());
    let (first, last) = (
        *generator.sorted_set.first_key_value().unwrap().0,
        *generator.sorted_set.last_key_value().unwrap().0,
    );
    let last_there_can_be = OutPoint {
        txid: [0xff; 32],
        output_index: u32::MAX,
    };
    let empty = [
        (Bound::Excluded(first), Bound::Excluded(first)),
        (Bound::Included(last), Bound::Included(first)),
        (Bound::Unbounded, Bound::Excluded(first)),
        (Bound::Excluded(last), Bound::Unbounded),
        (Bound::Excluded(last_there_can_be), Bound::Unbounded),
    ];
    for range in empty {
        assert_eq!(coins_in(&store, range), Ok(Vec::new()), "{range:?}");
    }
}

/// The ranges put one after the other are the whole set, each coin once.
#[test]
fn inverse_the_ranges_of_every_first_byte_make_the_whole_set() {
    let (_directory, store, generator) = store_with("range-all", in_runs());
    let mut coins = Vec::new();
    for first_byte in 0..=u8::MAX {
        coins.extend(coins_in(&store, OutPoint::starting_with(&[first_byte])).unwrap());
    }
    assert!(coins == as_list(&generator.sorted_set), "another set");
}

/// A range reads its own pages: one that is damaged elsewhere does not stop it, and few bytes are read.
#[test]
fn breaking_a_damaged_page_stops_the_ranges_that_need_it_alone() {
    let (directory, store, generator) = store_with("range-damaged", small_options());
    let every_coin = as_list(&generator.sorted_set);
    let mut segments = files_with_extension(directory.path(), "segment");
    segments.sort();
    for segment in &segments {
        overwrite_at(segment, &[0x5a; 16], 600);
    }

    let mut stopped = 0;
    let mut whole = 0;
    let read_before = store.read_bytes().walk_bytes;
    for (outpoint, _) in every_coin.iter().step_by(40) {
        match coins_in(&store, *outpoint..=*outpoint) {
            Ok(found) => {
                assert_eq!(found, [(*outpoint, generator.sorted_set[outpoint].clone())]);
                whole += 1;
            }
            Err(EngineError::PageRecord {
                error: RecordError::ChecksumMismatch { .. },
                ..
            }) => stopped += 1,
            Err(other) => unreachable!("{other}"),
        }
    }

    assert!(stopped > 0 && whole > stopped, "{stopped} and {whole}");
    let read_bytes = store.read_bytes().walk_bytes - read_before;
    let largest_page_bytes = 512;
    assert!(
        read_bytes <= (stopped + whole) * largest_page_bytes,
        "{read_bytes}"
    );
}
