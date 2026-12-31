// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The read path. The next block is planned and read on the persistent reading threads while the
//! current one applies; a coin read ahead is never trusted once a merge has moved its page; and
//! every read configuration (pipelined or not, one thread or many, standard or blocked filters)
//! gives the same set.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::sync::Arc;

use bitcoin2050_utxo_store::test_support::FaultPlan;
use bitcoin2050_utxo_store::{
    ApplyError, BlockChanges, BlockTag, Coin, CoinCreation, CreationRule, MaintenanceMode,
    OutPoint, PageStore, PageStoreOptions, TransactionChanges, TxidFilterLayout,
};
use support::chain_of_runs::options_of_runs;
use support::{
    BASE_HEIGHT, ChainGenerator, ENGINE_SEED, TestDirectory, as_list, load_engine, small_options,
    walk,
};

const INITIAL_COINS: usize = 900;
const CHAIN_BLOCKS: usize = 40;

fn engine_and_chain(
    label: &str,
    options: PageStoreOptions,
) -> (TestDirectory, PageStore, ChainGenerator) {
    let directory = TestDirectory::new(label);
    let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let (store, _) = PageStore::open(directory.path(), options).unwrap();
    (directory, store, generator)
}

/// A generated block with its changes shared, as a prefetch needs them.
type SharedBlock = (
    Arc<BlockChanges>,
    BlockTag,
    bitcoin2050_utxo_store::SpentCoins,
);

fn next_shared_block(generator: &mut ChainGenerator) -> SharedBlock {
    let (changes, tag, spent) = generator.next_block();
    (Arc::new(changes), tag, spent)
}

/// Applies `CHAIN_BLOCKS` generated blocks, prefetching each next one when `is_pipelined`,
/// and checks each block's spent coins against the reference.
fn apply_chain(store: &mut PageStore, generator: &mut ChainGenerator, is_pipelined: bool) {
    let mut next = Some(next_shared_block(generator));
    for position in 0..CHAIN_BLOCKS {
        let Some((current, tag, reference_spent)) = next.take() else {
            break;
        };
        if position + 1 < CHAIN_BLOCKS {
            let upcoming = next_shared_block(generator);
            if is_pipelined {
                store.prefetch_next_block(&upcoming.0);
            }
            next = Some(upcoming);
        }
        assert_eq!(
            store.apply_block_at(&current, tag).unwrap(),
            reference_spent
        );
    }
}

#[test]
fn passing_pipelined_application_matches_the_reference_block_by_block() {
    let options = PageStoreOptions {
        maintenance: MaintenanceMode::Background,
        ..small_options()
    };
    let (_directory, mut store, mut generator) = engine_and_chain("pipelined", options);
    apply_chain(&mut store, &mut generator, true);
    store.wait_for_maintenance().unwrap();
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

#[test]
fn derived_every_lookup_of_a_prefetched_block_is_answered_ahead() {
    let options = PageStoreOptions {
        checkpoint_interval_units: u64::MAX,
        ..small_options()
    };
    let (_directory, mut store, mut generator) = engine_and_chain("prefetch-coverage", options);
    apply_chain(&mut store, &mut generator, true);
    let statistics = store.statistics();
    let prefetched = u64::try_from(CHAIN_BLOCKS - 1).unwrap();
    assert_eq!(statistics.prefetched_blocks, prefetched, "{statistics:?}");
    assert!(statistics.cold_lookups_ahead > 0, "{statistics:?}");
    assert_eq!(statistics.reads_on_demand, 0, "{statistics:?}");
}

/// The coin spent and the coin created: each asks the filters once.
#[test]
fn derived_the_filters_asked_ahead_are_counted() {
    let (_directory, mut store, generator) = engine_and_chain("filters-asked", small_options());
    let block = Arc::new(block_spending(
        old_cold_coin_with_a_sibling(&generator),
        0xe3,
    ));

    store.prefetch_next_block(&block);
    let tag = BlockTag {
        height: BASE_HEIGHT + 1,
        block_hash: [0; 32],
    };
    store.apply_block_at(&block, tag).unwrap();

    let statistics = store.statistics();
    assert_eq!(statistics.filter_probes_planning, 2);
    assert!(statistics.reader_jobs > 0, "{statistics:?}");
}

#[test]
fn neutral_every_read_configuration_gives_the_same_set() {
    let configurations = [
        (true, 2, TxidFilterLayout::Blocked),
        (false, 2, TxidFilterLayout::Blocked),
        (true, 1, TxidFilterLayout::Standard),
        (false, 8, TxidFilterLayout::Standard),
    ];
    let mut walks = Vec::new();
    for (position, (is_pipelined, threads, layout)) in configurations.into_iter().enumerate() {
        let options = PageStoreOptions {
            read_ahead_threads: threads,
            txid_filter: layout,
            ..small_options()
        };
        let label = format!("read-configuration-{position}");
        let (_directory, mut store, mut generator) = engine_and_chain(&label, options);
        apply_chain(&mut store, &mut generator, is_pipelined);
        walks.push(walk(&store));
    }
    for (position, configuration_walk) in walks.iter().enumerate() {
        assert_eq!(configuration_walk, &walks[0], "configuration {position}");
    }
}

#[test]
fn inverse_a_prefetch_for_another_block_is_dropped_and_the_block_is_read_on_its_own() {
    let (_directory, mut store, mut generator) =
        engine_and_chain("prefetch-mismatch", small_options());
    let (first, first_tag, first_spent) = generator.next_block();
    let (second, second_tag, second_spent) = generator.next_block();
    let unrelated = Arc::new(second.clone());
    store.prefetch_next_block(&unrelated);
    assert_eq!(
        store.apply_block_at(&first, first_tag).unwrap(),
        first_spent
    );
    assert_eq!(store.statistics().prefetched_blocks, 0);
    assert_eq!(
        store.apply_block_at(&second, second_tag).unwrap(),
        second_spent
    );
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

/// A cold coin of the initial set, old enough never to have been in the young zone, whose
/// transaction has another output: once the coin is spent and merged away, its txid is
/// still in the segment's filter, so a lookup reads the page instead of stopping at the
/// filter.
fn old_cold_coin_with_a_sibling(generator: &ChainGenerator) -> OutPoint {
    let oldest_young_height = BASE_HEIGHT - small_options().young_age_blocks;
    let cold_coins: Vec<OutPoint> = generator
        .sorted_set
        .iter()
        .filter(|(_, coin)| coin.height < oldest_young_height)
        .map(|(outpoint, _)| *outpoint)
        .collect();
    let siblings = cold_coins
        .windows(2)
        .find(|pair| pair[0].txid == pair[1].txid)
        .unwrap();
    siblings[0]
}

/// A block of one transaction that spends `outpoint` and creates one coin.
fn block_spending(outpoint: OutPoint, seed: u8) -> BlockChanges {
    BlockChanges {
        transactions: vec![TransactionChanges {
            spent: vec![outpoint],
            created: vec![CoinCreation {
                outpoint: OutPoint {
                    txid: [seed; 32],
                    output_index: 0,
                },
                coin: Coin {
                    height: BASE_HEIGHT + 1,
                    is_coinbase: false,
                    amount_sats: 1_000,
                    script_pubkey: vec![0x51].into(),
                },
                rule: CreationRule::MustBeNew,
            }],
        }],
    }
}

#[test]
fn breaking_a_coin_read_ahead_before_a_merge_dropped_it_is_not_spent_again() {
    let options = PageStoreOptions {
        checkpoint_interval_units: u64::MAX,
        ..small_options()
    };
    let (_directory, mut store, generator) = engine_and_chain("stale-prefetch", options);
    let cold_outpoint = old_cold_coin_with_a_sibling(&generator);
    let spend = block_spending(cold_outpoint, 0xe1);
    let double_spend = Arc::new(block_spending(cold_outpoint, 0xe2));
    let first_tag = BlockTag {
        height: BASE_HEIGHT + 1,
        block_hash: [0xe1; 32],
    };
    store.prefetch_next_block(&double_spend);
    store.apply_block_at(&spend, first_tag).unwrap();
    for _ in 0..small_options().merge_cycle_checkpoints {
        store.checkpoint().unwrap();
    }
    let second_tag = BlockTag {
        height: BASE_HEIGHT + 2,
        block_hash: [0xe2; 32],
    };
    let reads_before = store.statistics().reads_on_demand;
    assert_eq!(
        store.apply_block_at(&double_spend, second_tag),
        Err(ApplyError::MissingCoin {
            outpoint: cold_outpoint,
            transaction_position: 0,
        })
    );
    assert!(
        store.statistics().reads_on_demand > reads_before,
        "the stale read was set aside and the coin read again"
    );
}

/// The same with runs. The page asked for ahead still holds the coin, and will until a round: that it is spent is said by
/// the run written since, and by nothing that was read ahead.
#[test]
fn breaking_a_coin_spent_in_a_run_written_after_the_prefetch_is_not_spent_again() {
    let (_directory, mut store, generator) =
        engine_and_chain("stale-prefetch-of-runs", options_of_runs(FaultPlan::none()));
    let cold_outpoint = old_cold_coin_with_a_sibling(&generator);
    let spend = block_spending(cold_outpoint, 0xe1);
    let double_spend = Arc::new(block_spending(cold_outpoint, 0xe2));
    let [first_tag, second_tag] = [1, 2].map(|blocks| BlockTag {
        height: BASE_HEIGHT + blocks,
        block_hash: [0; 32],
    });
    store.prefetch_next_block(&double_spend);
    store.apply_block_at(&spend, first_tag).unwrap();
    store.flush_young_zone().unwrap();
    store.wait_for_flush().unwrap();
    let reads_before = store.statistics().reads_on_demand;

    let refused = store.apply_block_at(&double_spend, second_tag);

    assert_eq!(
        refused,
        Err(ApplyError::MissingCoin {
            outpoint: cold_outpoint,
            transaction_position: 0,
        })
    );
    assert!(store.statistics().reads_on_demand > reads_before);
}

/// Outpoints of every kind a cache asks for: young and cold coins of the set, coins spent
/// by the applied blocks (young ones gone, cold ones tombstoned), and outpoints that never
/// existed.
fn outpoints_of_every_kind(generator: &ChainGenerator, spent: &[OutPoint]) -> Vec<OutPoint> {
    let mut outpoints: Vec<OutPoint> = generator.sorted_set.keys().copied().collect();
    outpoints.extend_from_slice(spent);
    for seed in 0..20_u8 {
        outpoints.push(OutPoint {
            txid: [seed.wrapping_add(0xa0); 32],
            output_index: u32::from(seed),
        });
    }
    outpoints
}

/// Applies `CHAIN_BLOCKS` generated blocks; the outpoints they spent.
fn apply_chain_keeping_spends(
    store: &mut PageStore,
    generator: &mut ChainGenerator,
) -> Vec<OutPoint> {
    let mut spent = Vec::new();
    for _ in 0..CHAIN_BLOCKS {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        for transaction in &changes.transactions {
            spent.extend_from_slice(&transaction.spent);
        }
    }
    spent
}

/// Coins read together on the reading threads are those `coin` finds one by one, in the same order,
/// for every kind of outpoint.
#[test]
fn passing_coins_read_together_are_those_read_one_by_one() {
    let (_directory, mut store, mut generator) = engine_and_chain("read-together", small_options());
    let spent = apply_chain_keeping_spends(&mut store, &mut generator);
    let outpoints = outpoints_of_every_kind(&generator, &spent);

    let together = store.coins_read_together(&outpoints).unwrap();

    let mut one_by_one = Vec::new();
    for outpoint in &outpoints {
        one_by_one.push(bitcoin2050_utxo_store::UtxoStore::coin(&store, outpoint).unwrap());
    }
    assert_eq!(together, one_by_one);
    let found_count = together.iter().filter(|coin| coin.is_some()).count();
    assert_eq!(found_count, generator.sorted_set.len());
}

/// Reading coins together changes nothing: the set walked after is the set before, and
/// an empty list reads nothing.
#[test]
fn neutral_reading_coins_together_changes_no_coin() {
    let (_directory, mut store, mut generator) =
        engine_and_chain("read-together-neutral", small_options());
    let spent = apply_chain_keeping_spends(&mut store, &mut generator);
    let before = walk(&store);

    store
        .coins_read_together(&outpoints_of_every_kind(&generator, &spent))
        .unwrap();

    assert_eq!(store.coins_read_together(&[]).unwrap(), Vec::new());
    assert_eq!(walk(&store), before);
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

/// A lookup of coins whose txids no filter admits reads no page: the filters that spare the plan a
/// read spare the search one too. BIP30 asks for one such lookup for each new coin of a block.
#[test]
fn derived_a_lookup_of_txids_no_filter_admits_reads_no_page() {
    let (_directory, store, _) = engine_and_chain("absent-txids", small_options());
    let mut absent = Vec::new();
    for seed in 0..200_u8 {
        absent.push(OutPoint {
            txid: [seed; 32],
            output_index: 7,
        });
    }
    let read_before = store.read_bytes().lookup_bytes;

    let found = store.coins_read_together(&absent).unwrap();

    assert!(found.iter().all(Option::is_none));
    let read_after = store.read_bytes().lookup_bytes;
    let pages_read = (read_after - read_before) / 512;
    assert!(
        pages_read <= 10,
        "{pages_read} pages read for 200 absent txids"
    );
}

/// Every coin a list of outpoints asks for, read one by one: the reference.
fn coins_one_by_one(store: &PageStore, outpoints: &[OutPoint]) -> Vec<Option<Coin>> {
    let mut coins = Vec::with_capacity(outpoints.len());
    for outpoint in outpoints {
        coins.push(bitcoin2050_utxo_store::UtxoStore::coin(store, outpoint).unwrap());
    }
    coins
}

/// Coins read ahead are those `coin` finds one by one, the young zone's included, which the
/// reading threads do not see.
#[test]
fn passing_coins_read_ahead_are_those_read_one_by_one() {
    let options = PageStoreOptions {
        checkpoint_interval_units: u64::MAX,
        ..small_options()
    };
    let (_directory, mut store, mut generator) = engine_and_chain("ahead", options);
    let spent = apply_chain_keeping_spends(&mut store, &mut generator);
    let outpoints = outpoints_of_every_kind(&generator, &spent);
    let one_by_one = coins_one_by_one(&store, &outpoints);

    let ahead = store.read_ahead(outpoints.clone());
    let found = store.coins_read_together_after(&outpoints, ahead).unwrap();

    assert_eq!(found, one_by_one);
}

/// A coin read ahead, then spent and merged away, is not given: its page is no longer the
/// one the engine names, and what was read of it is set aside.
#[test]
fn breaking_a_coin_read_ahead_then_spent_is_not_given() {
    let options = PageStoreOptions {
        checkpoint_interval_units: u64::MAX,
        ..small_options()
    };
    let (_directory, mut store, generator) = engine_and_chain("ahead-spent", options);
    let cold_outpoint = old_cold_coin_with_a_sibling(&generator);
    let ahead_of_the_spend = store.read_ahead(vec![cold_outpoint]);
    let ahead_of_the_merge = store.read_ahead(vec![cold_outpoint]);
    let tag = BlockTag {
        height: BASE_HEIGHT + 1,
        block_hash: [0xe1; 32],
    };

    store
        .apply_block_at(&block_spending(cold_outpoint, 0xe1), tag)
        .unwrap();
    let once_spent = store
        .coins_read_together_after(&[cold_outpoint], ahead_of_the_spend)
        .unwrap();
    for _ in 0..small_options().merge_cycle_checkpoints {
        store.checkpoint().unwrap();
    }
    let once_merged = store
        .coins_read_together_after(&[cold_outpoint], ahead_of_the_merge)
        .unwrap();

    assert_eq!((once_spent, once_merged), (vec![None], vec![None]));
}

/// Reading ahead changes no coin, and coins read ahead for another list answer nothing wrong:
/// those they do not hold are read then.
#[test]
fn neutral_coins_read_ahead_for_another_list_change_no_answer() {
    let (_directory, mut store, mut generator) = engine_and_chain("ahead-other", small_options());
    let spent = apply_chain_keeping_spends(&mut store, &mut generator);
    let outpoints = outpoints_of_every_kind(&generator, &spent);
    let one_by_one = coins_one_by_one(&store, &outpoints);
    let (first_half, second_half) = outpoints.split_at(outpoints.len() / 2);
    let before = walk(&store);

    let ahead_of_another = store.read_ahead(first_half.to_vec());
    drop(store.read_ahead(outpoints.clone()));
    let found = store
        .coins_read_together_after(second_half, ahead_of_another)
        .unwrap();
    let nothing_ahead = store.read_ahead(Vec::new());
    let found_after_nothing = store
        .coins_read_together_after(&outpoints, nothing_ahead)
        .unwrap();

    assert_eq!(found, one_by_one[first_half.len()..]);
    assert_eq!(found_after_nothing, one_by_one);
    assert_eq!(walk(&store), before);
}
