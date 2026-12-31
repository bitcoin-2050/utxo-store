// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Coins looked up many at a time, by the thread that asks or by all of them: whatever the length of
//! the list, the cache and the layers of the store, each coin is that of the set, in the order asked.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::BTreeMap;
use std::path::Path;

use bitcoin2050_utxo_store::{
    BlockChanges, BlockTag, Coin, CoinCreation, CreationRule, MaintenanceMode, OutPoint, PageStore,
    PageStoreOptions, TransactionChanges, YoungZonePolicy,
};
use support::{
    ChainGenerator, ENGINE_SEED, SeededRandom, TestDirectory, files_with_extension, load_engine,
    small_options, walk,
};

const INITIAL_COINS: usize = 3_000;
const CHAIN_BLOCKS: usize = 30;
const LIST_SEED: u64 = 0x2050;
/// Around each length where the store shares the work otherwise: 64 coins are looked up side by
/// side, and four times as many are shared between threads.
const LIST_LENGTHS: [usize; 13] = [0, 1, 2, 63, 64, 65, 128, 255, 256, 257, 512, 1_000, 5_000];
/// No cache, one whose pages leave all the time, and one that keeps them all.
const CACHES_BYTES: [usize; 3] = [0, 64 << 10, 8 << 20];
const POLICIES: [YoungZonePolicy; 2] = [YoungZonePolicy::AgeInMemory, YoungZonePolicy::SortedRuns];

fn options(page_cache_bytes: usize, policy: YoungZonePolicy, threads: usize) -> PageStoreOptions {
    PageStoreOptions {
        page_cache_bytes,
        young_zone_policy: policy,
        read_ahead_threads: threads,
        ..small_options()
    }
}

/// A store that went through a chain, and every outpoint the chain ever held, spent ones included.
struct FollowedChain {
    generator: ChainGenerator,
    store: PageStore,
    outpoints: Vec<OutPoint>,
}

impl FollowedChain {
    fn new(directory: &Path, options: PageStoreOptions) -> FollowedChain {
        let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
        let mut store = load_engine(directory, &generator, options);
        let mut outpoints: Vec<OutPoint> = generator.sorted_set.keys().copied().collect();
        for _ in 0..CHAIN_BLOCKS {
            let (changes, tag, _) = generator.next_block();
            store.apply_block_at(&changes, tag).unwrap();
            for transaction in &changes.transactions {
                outpoints.extend(transaction.created.iter().map(|creation| creation.outpoint));
            }
        }
        FollowedChain {
            generator,
            store,
            outpoints,
        }
    }

    /// `length` outpoints drawn from all those met, some twice, and one in eight that never existed:
    /// another index of a transaction that did, or another txid.
    fn list(&self, random: &mut SeededRandom, length: usize) -> Vec<OutPoint> {
        let mut list = Vec::with_capacity(length);
        for _ in 0..length {
            let mut outpoint = self.outpoints[random.below(self.outpoints.len())];
            match random.below(16) {
                0 => outpoint.output_index += 100,
                1 => outpoint.txid = random.array32(),
                _ => {}
            }
            list.push(outpoint);
        }
        list
    }

    fn expected(&self, outpoints: &[OutPoint]) -> Vec<Option<Coin>> {
        let mut coins = Vec::with_capacity(outpoints.len());
        for outpoint in outpoints {
            coins.push(self.generator.sorted_set.get(outpoint).cloned());
        }
        coins
    }
}

/// Every length, every cache, every policy: the first time from the files, then from the memory.
#[test]
fn passing_coins_of_lists_of_every_length_are_those_of_the_set() {
    for policy in POLICIES {
        for page_cache_bytes in CACHES_BYTES {
            let directory = TestDirectory::new("together-lengths");
            let chain = FollowedChain::new(directory.path(), options(page_cache_bytes, policy, 3));
            let mut random = SeededRandom::new(LIST_SEED);
            for length in LIST_LENGTHS {
                let list = chain.list(&mut random, length);
                let expected = chain.expected(&list);
                let case = format!("{length} coins, {page_cache_bytes} bytes, {policy:?}");
                assert_eq!(chain.store.coins(&list).unwrap(), expected, "{case}");
                for _ in 0..2 {
                    let together = chain.store.coins_read_together(&list).unwrap();
                    assert_eq!(together, expected, "{case}, together");
                }
            }
        }
    }
}

/// A page cut short makes the whole list fail, by one thread or by several, and nothing is said of
/// the coins it held.
#[test]
fn breaking_a_list_that_meets_a_damaged_page_fails_and_names_it() {
    for page_cache_bytes in CACHES_BYTES {
        let directory = TestDirectory::new("together-damage");
        let options = options(page_cache_bytes, YoungZonePolicy::AgeInMemory, 3);
        let chain = FollowedChain::new(directory.path(), options);
        for segment in files_with_extension(directory.path(), "segment") {
            let size_bytes = std::fs::metadata(&segment).unwrap().len();
            std::fs::write(&segment, vec![0; usize::try_from(size_bytes).unwrap()]).unwrap();
        }
        let outpoints: Vec<OutPoint> = chain.generator.sorted_set.keys().copied().collect();
        for refused in [
            chain.store.coins(&outpoints),
            chain.store.coins_read_together(&outpoints),
        ] {
            let refusal = refused.unwrap_err().to_string();
            assert!(refusal.contains("cannot be read"), "{refusal}");
        }
    }
}

/// How many threads read changes no answer, nor what the store holds.
#[test]
fn neutral_the_number_of_threads_changes_no_answer() {
    let mut answers = Vec::new();
    for threads in [0, 1, 2, 16] {
        let directory = TestDirectory::new("together-threads");
        let options = options(1 << 20, YoungZonePolicy::AgeInMemory, threads);
        let chain = FollowedChain::new(directory.path(), options);
        let list = chain.list(&mut SeededRandom::new(LIST_SEED), 2_000);
        let set_before = walk(&chain.store);
        answers.push(chain.store.coins_read_together(&list).unwrap());
        assert_eq!(walk(&chain.store), set_before);
    }
    for other in &answers[1..] {
        assert_eq!(*other, answers[0]);
    }
}

/// The list asked backwards gives the same coins backwards: each answer goes with its outpoint, and
/// not with the order the pages are read in.
#[test]
fn inverse_a_list_asked_backwards_is_answered_backwards() {
    for page_cache_bytes in CACHES_BYTES {
        let directory = TestDirectory::new("together-backwards");
        let options = options(page_cache_bytes, YoungZonePolicy::SortedRuns, 3);
        let chain = FollowedChain::new(directory.path(), options);
        let mut list = chain.list(&mut SeededRandom::new(LIST_SEED), 1_500);
        let mut forwards = chain.store.coins_read_together(&list).unwrap();
        list.reverse();
        forwards.reverse();
        assert_eq!(chain.store.coins_read_together(&list).unwrap(), forwards);
        assert_eq!(chain.store.coins(&list).unwrap(), forwards);
    }
}

/// Lists asked between blocks and merges, from pages kept before them: a coin spent since is not
/// given back, and a page replaced since is not asked.
#[test]
fn derived_lists_asked_between_blocks_follow_the_set() {
    for policy in POLICIES {
        let directory = TestDirectory::new("together-blocks");
        let options = PageStoreOptions {
            maintenance: MaintenanceMode::Background,
            ..options(8 << 20, policy, 3)
        };
        let mut chain = FollowedChain::new(directory.path(), options);
        for _ in 0..CHAIN_BLOCKS {
            let (changes, tag, _) = chain.generator.next_block();
            chain.store.apply_block_at(&changes, tag).unwrap();
            let expected = chain.expected(&chain.outpoints);
            let together = chain.store.coins_read_together(&chain.outpoints).unwrap();
            assert_eq!(together, expected, "{policy:?}");
            assert_eq!(chain.store.coins(&chain.outpoints).unwrap(), expected);
            for (outpoint, coin) in chain.outpoints.iter().zip(&expected).take(50) {
                assert_eq!(chain.store.coin(outpoint).unwrap(), *coin);
            }
        }
    }
}

/// The block after `store`'s last that replaces the coin of each of `replaced` by one of
/// `amount_sats`, then spends `spent`.
fn apply_replacements(
    store: &mut PageStore,
    set: &mut BTreeMap<OutPoint, Coin>,
    (replaced, amount_sats): (&[OutPoint], u64),
    spent: &[OutPoint],
) {
    let height = store.last_commit().tag.height + 1;
    let mut changes = BlockChanges::default();
    for outpoint in replaced {
        let coin = Coin {
            height,
            is_coinbase: true,
            amount_sats,
            script_pubkey: vec![0x51].into(),
        };
        set.insert(*outpoint, coin.clone());
        changes.transactions.push(TransactionChanges {
            spent: Vec::new(),
            created: vec![CoinCreation {
                outpoint: *outpoint,
                coin,
                rule: CreationRule::MayReplaceExisting,
            }],
        });
    }
    for outpoint in spent {
        set.remove(outpoint);
        changes.transactions.push(TransactionChanges {
            spent: vec![*outpoint],
            created: Vec::new(),
        });
    }
    let tag = BlockTag {
        height,
        block_hash: [1; 32],
    };
    store.apply_block_at(&changes, tag).unwrap();
    store.flush_young_zone().unwrap();
}

/// A coin replaced, then written, has its deletion beside it in the same run, and older ones under
/// it: the newest layer has the last word, and in one run the coin has it.
#[test]
fn derived_a_coin_replaced_and_written_is_the_last_one() {
    for page_cache_bytes in CACHES_BYTES {
        let directory = TestDirectory::new("together-replaced");
        let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
        let options = options(page_cache_bytes, YoungZonePolicy::SortedRuns, 3);
        let mut store = load_engine(directory.path(), &generator, options);
        let mut set = generator.sorted_set.clone();
        let outpoints: Vec<OutPoint> = set.keys().copied().collect();
        let changed = &outpoints[100..400];
        for (round, amount_sats) in [(0, 1_000), (1, 2_000), (2, 3_000)] {
            let (spent_in_round, _) = changed.split_at(100 * round);
            apply_replacements(&mut store, &mut set, (changed, amount_sats), spent_in_round);
            let expected: Vec<Option<Coin>> = outpoints
                .iter()
                .map(|outpoint| set.get(outpoint).cloned())
                .collect();
            assert_eq!(store.coins_read_together(&outpoints).unwrap(), expected);
            assert_eq!(store.coins(&outpoints).unwrap(), expected);
        }
    }
}

/// A page is read once for all the coins of a list it holds, whoever reads it.
#[test]
fn derived_each_page_of_a_list_is_read_once() {
    let directory = TestDirectory::new("together-reads");
    let options = options(0, YoungZonePolicy::AgeInMemory, 4);
    let chain = FollowedChain::new(directory.path(), options);
    let outpoints: Vec<OutPoint> = chain.generator.sorted_set.keys().copied().collect();
    let bytes_read = |list: &[OutPoint]| {
        let before = chain.store.read_bytes().lookup_bytes;
        chain.store.coins_read_together(list).unwrap();
        chain.store.read_bytes().lookup_bytes - before
    };
    let whole_set_bytes = bytes_read(&outpoints);
    let segment_bytes: u64 = files_with_extension(directory.path(), "segment")
        .iter()
        .map(|path| std::fs::metadata(path).unwrap().len())
        .sum();
    assert!(whole_set_bytes > 0 && whole_set_bytes <= segment_bytes);
    assert_eq!(
        bytes_read(&[outpoints.clone(), outpoints].concat()),
        whole_set_bytes
    );
}
