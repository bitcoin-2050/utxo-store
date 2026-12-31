// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A page gives back the scripts that were written in it, whatever table of shared scripts was made while
//! it was being written: the number of a script means nothing in another table than its own.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{
    BlockChanges, BlockTag, Coin, CoinCreation, CreationRule, EngineError, OutPoint, PageStore,
    PageStoreOptions, SpentCoins, TransactionChanges, UtxoStore,
};
use support::chain_of_runs::{options_of_runs, wait_until_held};
use support::{
    ChainGenerator, ENGINE_SEED, SeededRandom, TestDirectory, as_list, load_engine, small_options,
    walk,
};

/// Enough coins for a few runs to stay far under the share of the set that starts a round: the run stays the
/// one that was held.
const INITIAL_COINS: usize = 6_000;
/// A script paid this often in the first set is in the first table.
const PAYMENTS_OF_A_SHARED_SCRIPT: usize = 50;
/// How often each run pays the script that the first table has last of these: the second table, most paid
/// first, starts with it, and numbers all the others anew.
const PAYMENTS_OF_THE_LAST_SCRIPT: usize = 120;
/// The runs from which the newest are merged.
const RUNS_OF_A_MERGE: u32 = 4;
const LONGEST_TABLE: Duration = Duration::from_secs(30);

/// What is being written while the new table is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WrittenAcross {
    Run,
    MergeOfRuns,
}

impl WrittenAcross {
    /// How many runs are ordered.
    fn run_count(self) -> u32 {
        match self {
            WrittenAcross::Run => 2,
            WrittenAcross::MergeOfRuns => RUNS_OF_A_MERGE,
        }
    }

    /// Which list of deletions its write starts: each run has one, then the merge.
    fn deletion_list(self) -> u32 {
        match self {
            WrittenAcross::Run => self.run_count(),
            WrittenAcross::MergeOfRuns => self.run_count() + 1,
        }
    }
}

/// A store whose last run, or merge of runs, was started against one table and named after another.
struct StoreAcrossTables {
    directory: TestDirectory,
    store: PageStore,
    hold: FaultPlan,
    /// Every coin of the runs.
    paid: Vec<(OutPoint, Coin)>,
    generator: ChainGenerator,
}

/// The scripts that many coins of `generator`'s first set pay, the most paid first.
fn shared_scripts(generator: &ChainGenerator) -> Vec<Vec<u8>> {
    let mut payments: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
    for coin in generator.sorted_set.values() {
        *payments.entry(coin.script_pubkey.to_vec()).or_default() += 1;
    }
    let mut shared: Vec<(usize, Vec<u8>)> = Vec::new();
    for (script, count) in payments {
        if count >= PAYMENTS_OF_A_SHARED_SCRIPT {
            shared.push((count, script));
        }
    }
    shared.sort_unstable_by(|first, second| second.cmp(first));
    shared.into_iter().map(|(_, script)| script).collect()
}

/// A block at `height` whose one transaction pays each of `scripts` once.
fn block_paying(scripts: &[Vec<u8>], height: u32) -> (BlockChanges, BlockTag) {
    let mut transaction = TransactionChanges::default();
    for (output_index, script) in (0..).zip(scripts) {
        let mut txid = [0xb1; 32];
        txid[..4].copy_from_slice(&height.to_le_bytes());
        transaction.created.push(CoinCreation {
            outpoint: OutPoint { txid, output_index },
            coin: Coin {
                height,
                is_coinbase: false,
                amount_sats: 1_000 + u64::from(output_index),
                script_pubkey: script.clone().into(),
            },
            rule: CreationRule::MustBeNew,
        });
    }
    let changes = BlockChanges {
        transactions: vec![transaction],
    };
    (changes, tag_at(height))
}

fn tag_at(height: u32) -> BlockTag {
    BlockTag {
        height,
        block_hash: [0; 32],
    }
}

impl StoreAcrossTables {
    /// The runs written, and the last, or their merge, held once its table is taken.
    fn held(label: &str, written_across: WrittenAcross) -> StoreAcrossTables {
        let directory = TestDirectory::new(label);
        let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
        let in_pages = PageStoreOptions {
            young_age_blocks: 0,
            ..small_options()
        };
        drop(load_engine(directory.path(), &generator, in_pages));
        let hold =
            FaultPlan::hold_before(WriteStep::DeletionListWrite, written_across.deletion_list());
        let options = options_of_runs(hold.clone());
        let (store, _) = PageStore::open(directory.path(), options).unwrap();
        let mut across = StoreAcrossTables {
            directory,
            store,
            hold,
            paid: Vec::new(),
            generator,
        };
        across.order_runs(written_across.run_count());
        wait_until_held(&across.hold);
        across
    }

    /// Orders `run_count` runs of the same size, each once the one before is named.
    fn order_runs(&mut self, run_count: u32) {
        let mut scripts = shared_scripts(&self.generator);
        let last_script = scripts.last().unwrap().clone();
        scripts.extend(vec![last_script; PAYMENTS_OF_THE_LAST_SCRIPT]);
        for _ in 0..run_count {
            self.store.wait_for_flush().unwrap();
            let height = self.store.last_commit().tag.height + 1;
            let (changes, tag) = block_paying(&scripts, height);
            self.store.apply_block_at(&changes, tag).unwrap();
            self.generator.reference.apply_block(&changes).unwrap();
            for creation in &changes.transactions[0].created {
                self.generator
                    .sorted_set
                    .insert(creation.outpoint, creation.coin.clone());
                self.paid.push((creation.outpoint, creation.coin.clone()));
            }
            self.store.flush_young_zone().unwrap();
        }
    }

    /// Makes a table to its end while the write is held: it numbers the scripts otherwise.
    fn make_a_table(&mut self) {
        let numbered_before = self.store.script_table().encode();
        let start = Instant::now();
        self.store.start_script_table_rebuild().unwrap();
        while self.store.is_table_rebuild_in_progress() {
            assert!(
                start.elapsed() < LONGEST_TABLE,
                "the table waits for the write"
            );
            thread::yield_now();
        }
        assert_ne!(self.store.script_table().encode(), numbered_before);
    }

    /// The write ends, and is named.
    fn end_the_write(&mut self) {
        self.hold.release();
        self.store.wait_for_flush().unwrap();
        self.store.wait_for_maintenance().unwrap();
    }

    fn written(label: &str, written_across: WrittenAcross) -> StoreAcrossTables {
        let mut across = StoreAcrossTables::held(label, written_across);
        across.make_a_table();
        across.end_the_write();
        let statistics = across.store.statistics();
        let merged = match written_across {
            WrittenAcross::Run => 0,
            WrittenAcross::MergeOfRuns => u64::from(RUNS_OF_A_MERGE),
        };
        assert_eq!(statistics.runs_merged, merged);
        assert_eq!(statistics.segments_compacted, 0);
        across
    }

    /// A block that spends every coin of the runs.
    fn block_spending_the_runs(&self) -> (BlockChanges, BlockTag) {
        let spent = self.paid.iter().map(|(outpoint, _)| *outpoint).collect();
        let changes = BlockChanges {
            transactions: vec![TransactionChanges {
                spent,
                created: Vec::new(),
            }],
        };
        (changes, tag_at(self.store.last_commit().tag.height + 1))
    }
}

/// How many of `read` are not the coins of `expected`; the first of them.
fn differences(expected: &[(OutPoint, Coin)], read: &[Option<Coin>]) -> (usize, Option<Coin>) {
    assert_eq!(read.len(), expected.len());
    let mut wrong = Vec::new();
    for ((_, coin), found) in expected.iter().zip(read) {
        if found.as_ref() != Some(coin) {
            wrong.push(found.clone());
        }
    }
    (wrong.len(), wrong.into_iter().next().flatten())
}

/// Reads `coins` in each of the ways a block, a pool or a caller does, and compares.
fn assert_read_in_every_way(store: &mut PageStore, coins: &[(OutPoint, Coin)], label: &str) {
    let outpoints: Vec<OutPoint> = coins.iter().map(|(outpoint, _)| *outpoint).collect();
    let mut one_by_one = Vec::with_capacity(outpoints.len());
    for outpoint in &outpoints {
        one_by_one.push(store.coin(outpoint).unwrap());
    }
    let ahead = store.read_ahead(outpoints.clone());
    let ways = [
        ("one by one", one_by_one),
        ("by one thread", store.coins(&outpoints).unwrap()),
        ("together", store.coins_read_together(&outpoints).unwrap()),
        (
            "ahead",
            store.coins_read_together_after(&outpoints, ahead).unwrap(),
        ),
    ];
    for (way, read) in ways {
        assert_eq!(differences(coins, &read), (0, None), "{label}, {way}");
    }
}

/// A run started before a table and named after it: its scripts are numbered by the table it was started with.
#[test]
fn passing_a_run_written_across_a_new_table_gives_back_its_scripts() {
    let mut across = StoreAcrossTables::written("run-across", WrittenAcross::Run);

    assert_read_in_every_way(&mut across.store, &across.paid, "a run");
}

/// The same of runs merged.
#[test]
fn passing_a_merge_of_runs_across_a_new_table_gives_back_its_scripts() {
    let mut across = StoreAcrossTables::written("merge-across", WrittenAcross::MergeOfRuns);

    assert_read_in_every_way(&mut across.store, &across.paid, "a merge");
}

/// What a block spends is what its scripts are checked against, and what undoes it: right, and enough to
/// bring the set back as it was, on the disk too.
#[test]
fn inverse_a_block_that_spends_them_is_undone_with_the_same_scripts() {
    for written_across in [WrittenAcross::Run, WrittenAcross::MergeOfRuns] {
        let mut across = StoreAcrossTables::written("undone-across", written_across);
        let before = walk(&across.store);
        let tag_before = across.store.last_commit().tag;
        let (changes, tag) = across.block_spending_the_runs();
        let expected = across.generator.reference.apply_block(&changes).unwrap();

        let spent_coins = across.store.apply_block_at(&changes, tag).unwrap();

        assert!(spent_coins == expected, "{written_across:?}");
        across
            .store
            .undo_block_at(&changes, &spent_coins, tag, tag_before)
            .unwrap();
        assert!(walk(&across.store) == before, "{written_across:?}");
        across.store.flush_young_zone().unwrap();
        across.store.wait_for_maintenance().unwrap();
        assert_read_in_every_way(&mut across.store, &across.paid, "undone");
    }
}

/// A block whose pages were asked for ahead of its turn, as a synchronisation does.
#[test]
fn derived_a_block_prefetched_across_a_new_table_spends_the_same_scripts() {
    for written_across in [WrittenAcross::Run, WrittenAcross::MergeOfRuns] {
        let mut across = StoreAcrossTables::written("prefetched-across", written_across);
        let (changes, tag) = across.block_spending_the_runs();
        let expected = across.generator.reference.apply_block(&changes).unwrap();
        let next = Arc::new(changes);

        across.store.prefetch_next_block(&next);
        let spent_coins = across.store.apply_block_at(&next, tag).unwrap();

        assert!(spent_coins == expected, "{written_across:?}");
    }
}

/// Cut before it is named, the run leaves its coins in the journal, and the store the new table.
#[test]
fn breaking_a_run_cut_after_a_new_table_loses_no_script() {
    for step in [WriteStep::ManifestWrite, WriteStep::ManifestRename] {
        let mut across = StoreAcrossTables::held("cut-across", WrittenAcross::Run);
        across.make_a_table();
        across.hold.stop_at_the_next(step);

        across.hold.release();

        let refusal = across.store.wait_for_flush().unwrap_err();
        // The write may fail before anybody waits for it: the store says then that it has stopped, and why.
        let injected = EngineError::InjectedFault { step };
        let first_failure = injected.to_string();
        assert!(
            refusal == injected || refusal == EngineError::Stopped { first_failure },
            "{refusal:?}"
        );
        let StoreAcrossTables {
            directory,
            store,
            paid,
            generator,
            ..
        } = across;
        drop(store);
        let options = options_of_runs(FaultPlan::none());
        let (mut reopened, _) = PageStore::open(directory.path(), options).unwrap();
        assert!(
            walk(&reopened) == as_list(&generator.sorted_set),
            "{step:?}"
        );
        assert_read_in_every_way(&mut reopened, &paid, "cut");
    }
}

/// Opened again, each file has the table that its manifest names: the same scripts as before it was closed.
#[test]
fn neutral_a_reopening_changes_none_of_these_scripts() {
    for written_across in [WrittenAcross::Run, WrittenAcross::MergeOfRuns] {
        let across = StoreAcrossTables::written("reopened-across", written_across);
        let StoreAcrossTables {
            directory,
            store,
            paid,
            ..
        } = across;
        drop(store);

        let options = options_of_runs(FaultPlan::none());
        let (mut reopened, _) = PageStore::open(directory.path(), options).unwrap();

        assert_read_in_every_way(&mut reopened, &paid, "reopened");
    }
}

/// How many chains the model draws: as many as it takes for enough tables to be made beside them.
const LEAST_CHAINS: u64 = 12;
const MOST_CHAINS: u64 = 48;
const ENOUGH_TABLES: usize = 100;
/// How long a chain of the model is, and how often each thing happens to it, one time in so many blocks.
const BLOCKS_OF_A_CHAIN: usize = 220;
const BLOCKS_BETWEEN_RUNS: usize = 2;
const BLOCKS_BETWEEN_REORGANISATIONS: usize = 12;
const DEEPEST_REORGANISATION: usize = 6;
const BLOCKS_BETWEEN_LOOKUPS: usize = 6;
const COINS_LOOKED_UP: usize = 60;
const FIRST_COINS_OF_THE_MODEL: usize = 1_500;
const PAGE_CACHE_BYTES: usize = 1 << 20;

/// A block of the model, applied, with what the store said it spent.
struct AppliedBlock {
    changes: BlockChanges,
    tag: BlockTag,
    tag_before: BlockTag,
    spent_coins: SpentCoins,
    set_before: Vec<(OutPoint, Coin)>,
}

/// A chain applied while tables are made one after the other, without a stop.
struct ChainUnderTables {
    store: PageStore,
    generator: ChainGenerator,
    random: SeededRandom,
    applied: Vec<AppliedBlock>,
    table_count: usize,
    label: String,
}

impl ChainUnderTables {
    /// The table that ended is counted, and another is started.
    fn keep_a_table_under_way(&mut self) {
        if self.store.take_table_report().is_some() {
            self.table_count += 1;
        }
        self.store.start_script_table_rebuild().unwrap();
    }

    fn apply_next_block(&mut self) {
        let set_before = as_list(&self.generator.sorted_set);
        let tag_before = self.store.last_commit().tag;
        let (changes, tag, expected) = self.generator.next_block();
        let spent_coins = self.store.apply_block_at(&changes, tag).unwrap();
        assert!(
            spent_coins == expected,
            "{}: the block at {} spent other scripts, after {} tables",
            self.label,
            tag.height,
            self.table_count
        );
        self.applied.push(AppliedBlock {
            changes,
            tag,
            tag_before,
            spent_coins,
            set_before,
        });
    }

    /// Undoes the last blocks with what the store gave, then applies them again.
    fn reorganise(&mut self) {
        let depth = (1 + self.random.below(DEEPEST_REORGANISATION)).min(self.applied.len());
        let undone = self.applied.split_off(self.applied.len() - depth);
        for block in undone.iter().rev() {
            self.store
                .undo_block_at(
                    &block.changes,
                    &block.spent_coins,
                    block.tag,
                    block.tag_before,
                )
                .unwrap();
        }
        let label = &self.label;
        assert!(walk(&self.store) == undone[0].set_before, "{label}: undone");
        for block in undone {
            let spent_again = self.store.apply_block_at(&block.changes, block.tag);
            assert!(spent_again.unwrap() == block.spent_coins, "{label}: again");
            self.applied.push(block);
        }
    }

    fn look_coins_up(&mut self) {
        let live = as_list(&self.generator.sorted_set);
        let mut coins = Vec::with_capacity(COINS_LOOKED_UP);
        for _ in 0..COINS_LOOKED_UP {
            coins.push(live[self.random.below(live.len())].clone());
        }
        assert_read_in_every_way(&mut self.store, &coins, &self.label);
    }

    fn step(&mut self) {
        self.keep_a_table_under_way();
        self.apply_next_block();
        if self.random.below(BLOCKS_BETWEEN_RUNS) == 0 {
            self.store.flush_young_zone().unwrap();
        }
        if self.random.below(BLOCKS_BETWEEN_REORGANISATIONS) == 0 {
            self.reorganise();
        }
        if self.random.below(BLOCKS_BETWEEN_LOOKUPS) == 0 {
            self.look_coins_up();
        }
    }
}

/// Chains drawn at random, their runs, merges and rounds going on beside tables made without a stop: every
/// script that a block spends, that undoes it, or that is looked up, is the one that was paid.
#[test]
fn derived_no_chain_gets_a_wrong_script_under_tables_made_without_a_stop() {
    let mut table_count = 0;
    // The tables are made beside the blocks: a busy machine makes fewer of them for a chain, and draws more chains.
    for seed in 1..=MOST_CHAINS {
        if seed > LEAST_CHAINS && table_count > ENOUGH_TABLES {
            break;
        }
        let directory = TestDirectory::new("model-of-tables");
        let generator = ChainGenerator::new(ENGINE_SEED ^ seed, FIRST_COINS_OF_THE_MODEL);
        drop(load_engine(directory.path(), &generator, small_options()));
        let page_cache_bytes = if seed % 2 == 0 { PAGE_CACHE_BYTES } else { 0 };
        let options = PageStoreOptions {
            page_cache_bytes,
            ..options_of_runs(FaultPlan::none())
        };
        let (store, _) = PageStore::open(directory.path(), options.clone()).unwrap();
        let mut chain = ChainUnderTables {
            store,
            generator,
            random: SeededRandom::new(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15)),
            applied: Vec::new(),
            table_count: 0,
            label: format!("chain {seed}"),
        };

        for _ in 0..BLOCKS_OF_A_CHAIN {
            chain.step();
        }

        chain.store.wait_for_maintenance().unwrap();
        let expected = as_list(&chain.generator.sorted_set);
        assert!(walk(&chain.store) == expected, "{}", chain.label);
        table_count += chain.table_count;
        drop(chain.store);
        let (reopened, _) = PageStore::open(directory.path(), options).unwrap();
        assert!(walk(&reopened) == expected, "{}, reopened", chain.label);
    }
    assert!(table_count > ENOUGH_TABLES, "{table_count} tables only");
}
