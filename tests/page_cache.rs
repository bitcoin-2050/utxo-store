// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The cache of checked pages. Whatever changes a page, a coin asked again is that of the set as it is
//! now: after blocks, after merges, after a reopening, after a crash. A damaged page is refused each
//! time, and never kept.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{
    Coin, MaintenanceMode, OutPoint, PageStore, PageStoreOptions, UtxoStore, YoungZonePolicy,
};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, files_with_extension, load_engine,
    small_options, walk,
};

const INITIAL_COINS: usize = 900;
const CHAIN_BLOCKS: usize = 40;
const FAULT_BLOCKS_LIMIT: usize = 120;
/// Room for every page of these sets.
const LARGE_CACHE_BYTES: usize = 4 << 20;
/// Room for a page or so in each part of the cache: pages leave it all the time.
const SMALL_CACHE_BYTES: usize = 64 << 10;
const POLICIES: [YoungZonePolicy; 2] = [YoungZonePolicy::AgeInMemory, YoungZonePolicy::SortedRuns];

fn cached(page_cache_bytes: usize, policy: YoungZonePolicy) -> PageStoreOptions {
    PageStoreOptions {
        page_cache_bytes,
        young_zone_policy: policy,
        ..small_options()
    }
}

/// A chain, a store of its first coins opened with `options`, and every outpoint met so far: spent
/// ones too, which must not come back.
struct CachedChain {
    generator: ChainGenerator,
    store: PageStore,
    outpoints: BTreeSet<OutPoint>,
}

impl CachedChain {
    fn load(directory: &Path, options: &PageStoreOptions) -> CachedChain {
        let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
        drop(load_engine(directory, &generator, small_options()));
        let (store, _) = PageStore::open(directory, options.clone()).unwrap();
        let outpoints = generator.sorted_set.keys().copied().collect();
        CachedChain {
            generator,
            store,
            outpoints,
        }
    }

    /// The same chain, its store closed then opened from its files.
    fn opened_again(self, directory: &Path, options: &PageStoreOptions) -> CachedChain {
        drop(self.store);
        CachedChain {
            store: PageStore::open(directory, options.clone()).unwrap().0,
            ..self
        }
    }

    fn apply_next_block(&mut self) {
        let (changes, tag, reference_spent) = self.generator.next_block();
        let spent = self.store.apply_block_at(&changes, tag).unwrap();
        assert_eq!(spent, reference_spent);
        self.outpoints.extend(self.generator.sorted_set.keys());
    }

    /// Every outpoint met, asked one by one then together, is what the set says.
    fn assert_every_coin(&self, moment: &str) {
        let outpoints: Vec<OutPoint> = self.outpoints.iter().copied().collect();
        let mut expected: Vec<Option<Coin>> = Vec::with_capacity(outpoints.len());
        for outpoint in &outpoints {
            expected.push(self.generator.sorted_set.get(outpoint).cloned());
        }
        for (outpoint, coin) in outpoints.iter().zip(&expected) {
            let found = self.store.coin(outpoint).unwrap();
            assert_eq!(found, *coin, "{moment}: {outpoint}");
        }
        let together = self.store.coins_read_together(&outpoints).unwrap();
        assert_eq!(together, expected, "{moment}");
    }

    fn lookup_bytes_read(&self) -> u64 {
        self.store.read_bytes().lookup_bytes
    }
}

/// Asked again, one by one or together, the coins of pages kept in memory cost no read.
#[test]
fn passing_a_page_read_once_is_not_read_again() {
    let directory = TestDirectory::new("cache-hit");
    let options = cached(LARGE_CACHE_BYTES, YoungZonePolicy::AgeInMemory);
    let chain = CachedChain::load(directory.path(), &options);
    let resident_bytes_before = chain.store.resident_bytes();
    chain.assert_every_coin("first");
    let read_once_bytes = chain.lookup_bytes_read();
    assert!(read_once_bytes > 0);
    chain.assert_every_coin("again");
    assert_eq!(chain.lookup_bytes_read(), read_once_bytes);
    let kept_bytes = chain.store.resident_bytes() - resident_bytes_before;
    assert!(kept_bytes > 0 && kept_bytes <= LARGE_CACHE_BYTES);
}

/// A cache of 64 MiB by default. Without one, the same coins cost the same reads each time, and no
/// memory.
#[test]
fn neutral_without_a_cache_every_lookup_reads() {
    assert_eq!(PageStoreOptions::default().page_cache_bytes, 64 << 20);
    let directory = TestDirectory::new("cache-off");
    let options = cached(0, YoungZonePolicy::AgeInMemory);
    let chain = CachedChain::load(directory.path(), &options);
    let resident_bytes = chain.store.resident_bytes();
    chain.assert_every_coin("first");
    let read_once_bytes = chain.lookup_bytes_read();
    chain.assert_every_coin("again");
    assert_eq!(chain.lookup_bytes_read(), 2 * read_once_bytes);
    assert_eq!(chain.store.resident_bytes(), resident_bytes);
}

/// Writes and merges: between two blocks, every coin is asked, so that its page is kept before the
/// next block or the next merge changes it. Segments are replaced meanwhile.
#[test]
fn derived_a_page_changed_by_blocks_and_merges_is_never_answered_from_the_cache() {
    for policy in POLICIES {
        for cache_bytes in [LARGE_CACHE_BYTES, SMALL_CACHE_BYTES] {
            let directory = TestDirectory::new("cache-merges");
            let mut chain = CachedChain::load(directory.path(), &cached(cache_bytes, policy));
            let first_segments = files_with_extension(directory.path(), "segment");
            for block in 0..CHAIN_BLOCKS {
                chain.apply_next_block();
                if policy == YoungZonePolicy::SortedRuns && block % 3 == 0 {
                    chain.store.flush_young_zone().unwrap();
                }
                chain.assert_every_coin(&format!("{policy:?}, {cache_bytes} bytes, block {block}"));
            }
            chain.store.wait_for_maintenance().unwrap();
            chain.assert_every_coin("after the last merge");
            let last_segments = files_with_extension(directory.path(), "segment");
            let is_gone = |segment: &&PathBuf| !last_segments.contains(*segment);
            assert_ne!(first_segments.iter().filter(is_gone).count(), 0);
        }
    }
}

/// A block undone gives back coins whose pages were kept without them.
#[test]
fn inverse_blocks_undone_give_back_the_coins_of_the_pages_kept() {
    let directory = TestDirectory::new("cache-undo");
    let options = cached(LARGE_CACHE_BYTES, YoungZonePolicy::AgeInMemory);
    let mut chain = CachedChain::load(directory.path(), &options);
    let loaded = as_list(&chain.generator.sorted_set);
    let mut applied = Vec::new();
    for _ in 0..CHAIN_BLOCKS {
        let (changes, tag, spent) = chain.generator.next_block();
        chain.store.apply_block_at(&changes, tag).unwrap();
        chain.outpoints.extend(chain.generator.sorted_set.keys());
        chain.assert_every_coin("on the way up");
        applied.push((changes, spent));
    }
    for (changes, spent) in applied.iter().rev() {
        chain.store.undo_block(changes, spent).unwrap();
    }
    for outpoint in &chain.outpoints {
        let position = loaded.binary_search_by_key(outpoint, |(loaded, _)| *loaded);
        let expected = position.ok().map(|position| loaded[position].1.clone());
        assert_eq!(chain.store.coin(outpoint).unwrap(), expected, "{outpoint}");
    }
}

/// Each opening starts with an empty cache, whatever the one before had kept.
#[test]
fn derived_a_store_opened_again_answers_from_its_files() {
    let directory = TestDirectory::new("cache-reopened");
    let options = cached(LARGE_CACHE_BYTES, YoungZonePolicy::SortedRuns);
    let mut chain = CachedChain::load(directory.path(), &options);
    for _ in 0..4 {
        for _ in 0..CHAIN_BLOCKS / 4 {
            chain.apply_next_block();
        }
        chain.store.flush().unwrap();
        chain.assert_every_coin("before");
        chain = chain.opened_again(directory.path(), &options);
        assert_eq!(chain.lookup_bytes_read(), 0);
        chain.assert_every_coin("after");
    }
}

/// The set after each number of blocks, from 0.
fn sets_up_to(block_count: usize) -> Vec<Vec<(OutPoint, Coin)>> {
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut sets = vec![as_list(&generator.sorted_set)];
    for _ in 0..block_count {
        generator.next_block();
        sets.push(as_list(&generator.sorted_set));
    }
    sets
}

/// A crash before each durable step of a merge, every page kept: up to it the answers are right, and
/// the store that opens again, with file numbers that may serve twice, holds the last block.
#[test]
fn derived_a_crash_during_a_merge_leaves_no_page_behind() {
    let sets = sets_up_to(FAULT_BLOCKS_LIMIT);
    for step in [
        WriteStep::SegmentWrite,
        WriteStep::MergeRecordAppend,
        WriteStep::MergeRecordSync,
        WriteStep::ObsoleteFileDeletion,
        WriteStep::ManifestRename,
    ] {
        let directory = TestDirectory::new("cache-crash");
        let options = PageStoreOptions {
            maintenance: MaintenanceMode::Lockstep,
            ..cached(LARGE_CACHE_BYTES, YoungZonePolicy::AgeInMemory)
        };
        let faulty = PageStoreOptions {
            faults: FaultPlan::stop_before(step, 2),
            ..options.clone()
        };
        let mut chain = CachedChain::load(directory.path(), &faulty);
        let mut applied = 0;
        loop {
            assert!(applied < FAULT_BLOCKS_LIMIT, "{step:?} never reached");
            let (changes, tag, _) = chain.generator.next_block();
            if chain.store.apply_block_at(&changes, tag).is_err() {
                break;
            }
            applied += 1;
            for (outpoint, coin) in &sets[applied] {
                // The fault may stop the store as soon as the block is applied.
                let Ok(found) = chain.store.coin(outpoint) else {
                    break;
                };
                assert_eq!(found.as_ref(), Some(coin), "{step:?}, block {applied}");
            }
        }
        drop(chain);
        let (store, _) = PageStore::open(directory.path(), options).unwrap();
        let recovered = usize::try_from(store.last_commit().sequence).unwrap();
        for _ in 0..2 {
            for (outpoint, coin) in &sets[recovered] {
                assert_eq!(
                    store.coin(outpoint).unwrap().as_ref(),
                    Some(coin),
                    "{step:?}"
                );
            }
        }
        assert_eq!(walk(&store), sets[recovered], "{step:?}");
    }
}

/// The bytes written over a page, and where: inside the first one of a segment.
const DAMAGE: [u8; 16] = [0xa5; 16];
const DAMAGE_OFFSET_BYTES: u64 = 100;

/// Damaged before it is read, a page is refused each time it is asked: it was not kept. Mended, it
/// answers. Damaged once kept, it still answers what was checked.
#[test]
fn breaking_a_damaged_page_is_refused_each_time_and_never_kept() {
    let directory = TestDirectory::new("cache-damage");
    let options = cached(LARGE_CACHE_BYTES, YoungZonePolicy::AgeInMemory);
    let chain = CachedChain::load(directory.path(), &options);
    let (first_outpoint, first_coin) = as_list(&chain.generator.sorted_set).remove(0);
    let segments = files_with_extension(directory.path(), "segment");
    let mut whole_starts = Vec::new();
    for path in &segments {
        whole_starts.push(support::bytes_at(path, DAMAGE_OFFSET_BYTES));
    }
    let write_starts = |starts: &[[u8; DAMAGE.len()]]| {
        for (path, start) in segments.iter().zip(starts) {
            support::overwrite_at(path, start, DAMAGE_OFFSET_BYTES);
        }
    };
    let damaged_starts = vec![DAMAGE; segments.len()];

    write_starts(&damaged_starts);
    for _ in 0..3 {
        let refusal = chain.store.coin(&first_outpoint).unwrap_err().to_string();
        assert!(refusal.contains("damaged page: checksum"), "{refusal}");
    }
    let expected = Ok(Some(first_coin));
    write_starts(&whole_starts);
    assert_eq!(chain.store.coin(&first_outpoint), expected);
    write_starts(&damaged_starts);
    assert_eq!(chain.store.coin(&first_outpoint), expected);
    write_starts(&whole_starts);
}
