// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The store of this repository, loaded as a program loads it: a first pass over the coins finds the
//! scripts worth sharing, a second one keeps them, a third one writes the coins. Each pass reads the
//! set in parts, on every thread.

use std::error::Error;
use std::num::NonZeroUsize;
use std::path::Path;

use bitcoin2050_utxo_store::{
    BlockTag, BulkLoad, CENSUS_SPILL_CHUNK_KEYS, Coin, EngineError, OutPoint, PageStore,
    PageStoreOptions, ScriptTable, SetInParts, SharedCensus,
};

use crate::workload::{BASE_HEIGHT, loaded_coin};

/// The coins of a part: they make about half a segment of the usual size, so that the last parts
/// leave few threads without work.
const COINS_PER_PART: u64 = 500_000;

/// The default options, but for the threads that read.
#[must_use]
pub fn default_page_store_options(reading_threads: usize) -> PageStoreOptions {
    PageStoreOptions {
        read_ahead_threads: reading_threads,
        ..PageStoreOptions::default()
    }
}

/// The default options, but for the threads that read and the cache of pages.
#[must_use]
pub fn page_store_options(reading_threads: usize, page_cache_bytes: usize) -> PageStoreOptions {
    PageStoreOptions {
        page_cache_bytes,
        ..default_page_store_options(reading_threads)
    }
}

/// The coins to load, in parts.
struct LoadedSet {
    coin_count: u64,
}

impl SetInParts for LoadedSet {
    type Failure = EngineError;

    fn part_count(&self) -> usize {
        usize::try_from(self.coin_count.div_ceil(COINS_PER_PART)).unwrap_or(usize::MAX)
    }

    fn read_part(
        &self,
        position: usize,
        visit: &mut dyn FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let start = u64::try_from(position)
            .unwrap_or(u64::MAX)
            .saturating_mul(COINS_PER_PART);
        let end = start.saturating_add(COINS_PER_PART).min(self.coin_count);
        for coin_number in start..end {
            let (outpoint, coin) = loaded_coin(coin_number, self.coin_count);
            visit(&outpoint, &coin)?;
        }
        Ok(())
    }
}

/// A store in `directory`, opened with `options`, that holds the `coin_count` coins. It is written
/// by as many threads as read.
///
/// # Errors
///
/// The store cannot be written.
pub fn loaded_page_store(
    directory: &Path,
    coin_count: u64,
    options: PageStoreOptions,
) -> Result<PageStore, Box<dyn Error>> {
    let thread_count = NonZeroUsize::new(options.read_ahead_threads).unwrap_or(NonZeroUsize::MIN);
    let set = LoadedSet { coin_count };
    let table = shared_scripts(&set, &directory.with_extension("census"), thread_count)?;
    let base = BlockTag {
        height: BASE_HEIGHT,
        block_hash: [0; 32],
    };
    let mut load = BulkLoad::create(directory, table, base, options)?;
    load.push_in_parts(&set, thread_count)?;
    let store = load.finish_adopting_written()?.0;
    Ok(store)
}

/// The table of the scripts worth sharing; the keys it counts are kept in `scratch_directory` in the
/// meantime.
fn shared_scripts(
    set: &LoadedSet,
    scratch_directory: &Path,
    thread_count: NonZeroUsize,
) -> Result<ScriptTable, Box<dyn Error>> {
    let census = SharedCensus::spilling_into(scratch_directory, CENSUS_SPILL_CHUNK_KEYS);
    let count_part = |position: usize| -> Result<(), EngineError> {
        let mut census = census.borrow();
        set.read_part(position, &mut |_outpoint, coin| {
            census.add(&coin.script_pubkey);
            Ok(())
        })
    };
    let mut positions = 0..set.part_count();
    let _all_counted = bitcoin2050_utxo_store::make_in_order(
        thread_count,
        &mut || positions.next(),
        &count_part,
        &mut |()| std::ops::ControlFlow::Continue(()),
    )?;
    let mut ranking = census.into_ranking(thread_count)?;
    ranking.offer_in_parts(set, thread_count)?;
    // There is none when every key stayed in memory.
    if scratch_directory.exists() {
        std::fs::remove_dir_all(scratch_directory)?;
    }
    let table = ranking.into_table()?;
    Ok(table)
}
