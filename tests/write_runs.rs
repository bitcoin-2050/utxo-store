// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A cache's writes as sorted runs (`PageStore::write_run_at`): the net change of a cache in
//! front of the store, written chunk by chunk and named with its tip by the manifest in one
//! atomic step.
//!
//! Crash safety comes first: a fault before each durable step of a write (the journal's rotation,
//! each chunk, each segment, the deletion list, the base, the manifest written and synced, its
//! rename and the directory's sync, the deletion of the covered files), and real `kill -9` of a
//! process that writes. Each time the store reopens on the old tip or the new one, coin for coin
//! equal to the reference at that tip, and the files of a run no manifest named are deleted at
//! the opening, never read.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep, decode_segment_tail};
use bitcoin2050_utxo_store::{
    ApplyError, BlockChanges, BlockTag, Coin, CoinCreation, CoinWalkSnapshot, CreationRule,
    EngineError, FileObfuscation, MaintenanceMode, OutPoint, PageStore, PageStoreOptions,
    RoundStart, RunCounts, RunSource, SpentCoins, TransactionChanges, YoungZonePolicy,
};
use support::killed_child::{KillPoint, last_report_before_kill, test_as_child};
use support::{
    ChainGenerator, ENGINE_SEED, SeededRandom, TestDirectory, as_list, files_with_extension,
    load_engine, small_options, walk,
};

const INITIAL_COINS: usize = 2_000;
/// Blocks between two writes of the cache.
const BLOCKS_PER_WRITE: usize = 3;
/// Writes a sequence makes at most before its planned fault.
const MAX_WRITES: usize = 24;
/// Occurrences of each step faulted, from the first.
const FAULT_OCCURRENCES: u32 = 3;
/// The durable steps of a write, in their order, and those of the merges it leads to.
const WRITE_STEPS: [WriteStep; 8] = [
    WriteStep::JournalRotation,
    WriteStep::DeletionListWrite,
    WriteStep::RunChunkWrite,
    WriteStep::SegmentWrite,
    WriteStep::CheckpointJournalWrite,
    WriteStep::ManifestWrite,
    WriteStep::ManifestRename,
    WriteStep::ObsoleteFileDeletion,
];
/// The steps a write reaches once its run's files exist: its deletion list is created
/// before its first chunk.
const RUN_BEGUN_STEPS: [WriteStep; 2] =
    [WriteStep::RunChunkWrite, WriteStep::CheckpointJournalWrite];
/// The file name ending of a run's deletion list.
const DELETION_LIST_SUFFIX: &str = ".deletions";
const CHILD_DIRECTORY_VARIABLE: &str = "UTXO_STORE_WRITE_RUNS_KILL_TEST_DIRECTORY";
const KILL_ROUNDS: usize = 8;
/// Writes the child of the kill test makes.
const CHILD_WRITES: usize = 60;

// ---------------------------------------------------------------------------------------
// The cache's change
// ---------------------------------------------------------------------------------------

/// What a cache in front of the engine writes: its coins and its deletions, kept in the
/// reverse of the key order, so that the engine's sorting is exercised.
struct CacheChange {
    coins: Vec<(OutPoint, Coin)>,
    deletions: Vec<OutPoint>,
}

impl RunSource for CacheChange {
    fn for_each_coin<'source>(
        &'source self,
        visit: &mut dyn FnMut(&'source OutPoint, &'source Coin),
    ) {
        for (outpoint, coin) in &self.coins {
            visit(outpoint, coin);
        }
    }

    fn for_each_deletion<'source>(&'source self, visit: &mut dyn FnMut(&'source OutPoint)) {
        for outpoint in &self.deletions {
            visit(outpoint);
        }
    }

    fn counts(&self) -> RunCounts {
        RunCounts {
            coins: u64::try_from(self.coins.len()).unwrap(),
            deletions: u64::try_from(self.deletions.len()).unwrap(),
        }
    }
}

/// The change from the set `before` to the set `after`: the coins new or replaced, and
/// the coins gone or replaced, as a cache's write holds them.
fn change_between(
    before: &BTreeMap<OutPoint, Coin>,
    after: &BTreeMap<OutPoint, Coin>,
) -> CacheChange {
    let mut coins = Vec::new();
    let mut deletions = Vec::new();
    for (outpoint, coin) in after {
        match before.get(outpoint) {
            Some(older) if older == coin => {}
            Some(_) => {
                deletions.push(*outpoint);
                coins.push((*outpoint, coin.clone()));
            }
            None => coins.push((*outpoint, coin.clone())),
        }
    }
    for outpoint in before.keys() {
        if !after.contains_key(outpoint) {
            deletions.push(*outpoint);
        }
    }
    coins.reverse();
    deletions.reverse();
    CacheChange { coins, deletions }
}

// ---------------------------------------------------------------------------------------
// The writer
// ---------------------------------------------------------------------------------------

fn write_options(maintenance: MaintenanceMode, faults: FaultPlan) -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        maintenance,
        faults,
        file_obfuscation: FileObfuscation::RandomKey,
        ..small_options()
    }
}

/// Loads the generator's initial set in `directory`.
fn load_reference(directory: &Path) {
    let options = PageStoreOptions {
        file_obfuscation: FileObfuscation::RandomKey,
        ..small_options()
    };
    drop(load_engine(
        directory,
        &ChainGenerator::new(ENGINE_SEED, INITIAL_COINS),
        options,
    ));
}

/// A cache in front of an engine: the chain it follows, the set at its last write, and
/// the reference set after each write, by the height of its tip.
struct CachedWriter {
    generator: ChainGenerator,
    written_set: BTreeMap<OutPoint, Coin>,
    sets_by_height: BTreeMap<u32, Vec<(OutPoint, Coin)>>,
}

impl CachedWriter {
    fn new() -> CachedWriter {
        let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
        let written_set = generator.sorted_set.clone();
        let mut sets_by_height = BTreeMap::new();
        sets_by_height.insert(generator.height, as_list(&written_set));
        CachedWriter {
            generator,
            written_set,
            sets_by_height,
        }
    }

    /// The next write: `BLOCKS_PER_WRITE` blocks, their net change and their tip.
    fn next_write(&mut self) -> (CacheChange, BlockTag) {
        let mut tag = None;
        for _ in 0..BLOCKS_PER_WRITE {
            let (_, block_tag, _) = self.generator.next_block();
            tag = Some(block_tag);
        }
        let after = self.generator.sorted_set.clone();
        let change = change_between(&self.written_set, &after);
        self.sets_by_height
            .insert(self.generator.height, as_list(&after));
        self.written_set = after;
        (change, tag.unwrap())
    }
}

/// Writes until the planned fault stops the engine, or `MAX_WRITES`; the height of the
/// last write that returned, and the height of the one that failed, if any.
fn writes_until_fault(
    directory: &Path,
    writer: &mut CachedWriter,
    faults: &FaultPlan,
) -> (u32, Option<u32>) {
    let options = write_options(MaintenanceMode::Background, faults.clone());
    let (mut store, _) = PageStore::open(directory, options).unwrap();
    let mut last_returned = store.last_commit().tag.height;
    for _ in 0..MAX_WRITES {
        let (change, tag) = writer.next_write();
        if store.write_run_at(Arc::new(change), tag).is_err() {
            return (last_returned, Some(tag.height));
        }
        last_returned = tag.height;
    }
    (last_returned, None)
}

// ---------------------------------------------------------------------------------------
// The five families
// ---------------------------------------------------------------------------------------

/// Writes of a cache's change, every three blocks, bring the engine to the reference set
/// at each tip, and a reopening finds the last.
#[test]
fn passing_writes_as_runs_reach_the_reference_set_at_each_tip() {
    let directory = TestDirectory::new("write-runs");
    load_reference(directory.path());
    let mut writer = CachedWriter::new();
    let options = write_options(MaintenanceMode::Background, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory.path(), options.clone()).unwrap();

    for _ in 0..MAX_WRITES {
        let (change, tag) = writer.next_write();
        store.write_run_at(Arc::new(change), tag).unwrap();
        assert_eq!(store.last_commit().tag, tag);
        assert_eq!(walk(&store), writer.sets_by_height[&tag.height]);
    }
    let last_tag = store.last_commit().tag;
    drop(store);
    let (reopened, _) = PageStore::open(directory.path(), options).unwrap();

    assert_eq!(reopened.last_commit().tag, last_tag);
    assert_eq!(walk(&reopened), writer.sets_by_height[&last_tag.height]);
}

/// Once a write returns, the store holds no reference to its source, whether the flush ran alone or
/// during a round of merges: a cache that keeps its coins after a write takes them back whole.
#[test]
fn derived_a_written_source_is_released_before_the_write_returns() {
    for maintenance in [MaintenanceMode::Lockstep, MaintenanceMode::Background] {
        let directory = TestDirectory::new("write-runs-released");
        load_reference(directory.path());
        let mut writer = CachedWriter::new();
        let options = write_options(maintenance, FaultPlan::none());
        let (mut store, _) = PageStore::open(directory.path(), options).unwrap();

        for _ in 0..MAX_WRITES {
            let (change, tag) = writer.next_write();
            let source = Arc::new(change);
            let shared: Arc<dyn RunSource> = Arc::clone(&source) as Arc<dyn RunSource>;
            store.write_run_at(shared, tag).unwrap();

            assert_eq!(Arc::strong_count(&source), 1, "{maintenance:?} at {tag:?}");
        }
    }
}

/// The answers the reference set `coins` gives for `outpoints`.
fn answers_of(coins: &BTreeMap<OutPoint, Coin>, outpoints: &[OutPoint]) -> Vec<Option<Coin>> {
    let mut answers = Vec::with_capacity(outpoints.len());
    for outpoint in outpoints {
        answers.push(coins.get(outpoint).cloned());
    }
    answers
}

/// A run written, and merges installed, between the reading ahead and its use: the coins
/// the run deletes are gone, those it replaces are the new ones, those it creates are
/// there, as if nothing had been read ahead.
#[test]
fn breaking_a_run_written_since_the_reading_ahead_decides_every_coin() {
    for maintenance in [MaintenanceMode::Lockstep, MaintenanceMode::Background] {
        let directory = TestDirectory::new("write-runs-ahead");
        load_reference(directory.path());
        let mut writer = CachedWriter::new();
        let options = write_options(maintenance, FaultPlan::none());
        let (mut store, _) = PageStore::open(directory.path(), options).unwrap();

        for _ in 0..MAX_WRITES {
            let before = writer.written_set.clone();
            let (change, tag) = writer.next_write();
            let mut outpoints: Vec<OutPoint> = before.keys().copied().collect();
            outpoints.extend(writer.written_set.keys().copied());

            let ahead = store.read_ahead(outpoints.clone());
            store.write_run_at(Arc::new(change), tag).unwrap();
            let found = store.coins_read_together_after(&outpoints, ahead).unwrap();

            assert_eq!(
                found,
                answers_of(&writer.written_set, &outpoints),
                "{tag:?}"
            );
        }
    }
}

/// Coins of the largest scripts, far past what is kept ahead for each, are given whole all
/// the same: those left out are read at their block's turn.
#[test]
fn neutral_coins_of_the_largest_scripts_are_given_whole() {
    let directory = TestDirectory::new("write-runs-ahead-large");
    load_reference(directory.path());
    let mut writer = CachedWriter::new();
    let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let (mut change, tag) = writer.next_write();
    let mut large = BTreeMap::new();
    for number in 0..200_u8 {
        let outpoint = OutPoint {
            txid: [number; 32],
            output_index: 9,
        };
        let coin = Coin {
            height: tag.height,
            is_coinbase: false,
            amount_sats: u64::from(number),
            script_pubkey: vec![number | 1; 10_000].into(),
        };
        large.insert(outpoint, coin.clone());
        change.coins.push((outpoint, coin));
    }
    store.write_run_at(Arc::new(change), tag).unwrap();
    let outpoints: Vec<OutPoint> = large.keys().copied().collect();

    let ahead = store.read_ahead(outpoints.clone());
    let found = store.coins_read_together_after(&outpoints, ahead).unwrap();

    assert_eq!(found, answers_of(&large, &outpoints));
}

/// The files of `directory`, by name.
fn files_of(directory: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        files.push(entry.unwrap().path());
    }
    files.sort();
    files
}

/// Writes a run of one coin for each of `txid_bytes`, and gives the files of its pages.
fn write_run_of(
    store: &mut PageStore,
    directory: &Path,
    height: u32,
    txid_bytes: Range<u8>,
) -> Vec<PathBuf> {
    let coins = txid_bytes.map(|txid_byte| {
        let coin = Coin {
            height,
            is_coinbase: false,
            amount_sats: u64::from(txid_byte),
            script_pubkey: vec![0x51; 30].into(),
        };
        (outpoint_of(txid_byte), coin)
    });
    let change = CacheChange {
        coins: coins.collect(),
        deletions: Vec::new(),
    };
    let before = files_of(directory);
    let tag = tag_at(1_000_000 + height, u8::try_from(height).unwrap());
    store.write_run_at(Arc::new(change), tag).unwrap();
    let mut written = files_of(directory);
    written.retain(|path| {
        let is_segment = path
            .extension()
            .is_some_and(|extension| extension == "segment");
        is_segment && !before.contains(path)
    });
    written
}

fn outpoint_of(txid_byte: u8) -> OutPoint {
    OutPoint {
        txid: [txid_byte; 32],
        output_index: 1,
    }
}

/// A page that cannot be read ahead stops the block that needs it, and no other: a block that
/// turns out not to need that coin gets what it would have got without reading ahead.
///
/// The filter of the damaged run may answer "maybe" for a coin it does not hold: that coin then
/// needs the damaged page too. The hash of the filters is random, so several coins are asked: at
/// least one needs no damaged page.
#[test]
fn breaking_a_damaged_page_read_ahead_stops_only_who_needs_it() {
    let directory = TestDirectory::new("write-runs-ahead-damaged");
    load_reference(directory.path());
    let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let damaged_files = write_run_of(&mut store, directory.path(), 1, 1..2);
    let damaged = outpoint_of(1);
    let whole_coins = 2..10;
    write_run_of(&mut store, directory.path(), 2, whole_coins.clone());
    assert_ne!(damaged_files, Vec::<PathBuf>::new());
    for path in &damaged_files {
        overwrite_whole(path);
    }

    let mut coins_found = 0;
    for txid_byte in whole_coins {
        let whole = outpoint_of(txid_byte);
        let read_alone = store.coins_read_together(&[whole]);
        let ahead_of_both = store.read_ahead(vec![damaged, whole]);
        let read_after = store.coins_read_together_after(&[whole], ahead_of_both);

        assert_eq!(read_after, read_alone);
        if let Ok(coins) = read_after {
            let coin = coins[0].as_ref().unwrap();
            assert_eq!(coin.amount_sats, u64::from(txid_byte));
            coins_found += 1;
        }

        let ahead_again = store.read_ahead(vec![damaged, whole]);
        let with_the_damaged = store.coins_read_together_after(&[damaged, whole], ahead_again);
        assert!(
            matches!(&with_the_damaged, Err(ApplyError::Storage { .. })),
            "{with_the_damaged:?}"
        );
    }
    assert_ne!(coins_found, 0, "no coin was read beside the damaged page");
}

/// A read that fails stops nothing; a block that cannot do without it stops the store.
#[test]
fn breaking_a_block_that_spends_an_unreadable_coin_stops_the_store() {
    let directory = TestDirectory::new("write-runs-unreadable");
    load_reference(directory.path());
    let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    for path in write_run_of(&mut store, directory.path(), 1, 1..2) {
        overwrite_whole(&path);
    }
    let spending = BlockChanges {
        transactions: vec![TransactionChanges {
            spent: vec![outpoint_of(1)],
            created: Vec::new(),
        }],
    };

    let refused = store.apply_block_at(&spending, tag_at(1_000_002, 2));
    let next = store.apply_block_at(&BlockChanges::default(), tag_at(1_000_002, 3));

    let Err(ApplyError::Storage {
        description: first_failure,
    }) = refused
    else {
        panic!("the damaged page was read: {refused:?}");
    };
    let description = EngineError::Stopped { first_failure }.to_string();
    assert_eq!(next, Err(ApplyError::Storage { description }));
}

/// Replaces every byte of the file at `path`.
fn overwrite_whole(path: &Path) {
    let size = std::fs::metadata(path).unwrap().len();
    let garbage = vec![0xff; usize::try_from(size).unwrap()];
    support::overwrite_at(path, &garbage, 0);
}

/// The files of coins and of deletions in `directory`, each with the bytes of its pages: what follows them, the directory of
/// the file, is not one.
fn bytes_of_pages_in(directory: &Path) -> BTreeMap<PathBuf, u64> {
    let mut bytes_of_pages = BTreeMap::new();
    for extension in ["segment", "deletions"] {
        for path in files_with_extension(directory, extension) {
            let file = std::fs::read(&path).unwrap();
            let file_bytes = u64::try_from(file.len()).unwrap();
            let pages = decode_segment_tail(&file, file_bytes).unwrap();
            bytes_of_pages.insert(path, pages.records_end_bytes());
        }
    }
    bytes_of_pages
}

/// However many coins are asked of a page, of coins or of deletions, it is read once. The deletions are too few to call for a
/// round, which would merge them into the segments; what the opening began is over.
#[test]
fn derived_a_page_is_read_once_for_all_its_coins() {
    const COINS_FOR_ONE_DELETED: usize = 20;
    let directory = TestDirectory::new("write-runs-ahead-pages");
    let mut writer = CachedWriter::new();
    let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let in_clear = small_options();
    drop(load_engine(directory.path(), &generator, in_clear));
    let options = PageStoreOptions {
        round_start: RoundStart::AtAQuarter,
        ..write_options(MaintenanceMode::Lockstep, FaultPlan::none())
    };
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let every_coin: Vec<OutPoint> = writer.written_set.keys().copied().collect();
    let deletions = every_coin.iter().copied().step_by(COINS_FOR_ONE_DELETED);
    let deletions: Vec<OutPoint> = deletions.collect();
    let deleted_count = deletions.len();
    let (_, tag) = writer.next_write();
    let change = CacheChange {
        coins: Vec::new(),
        deletions,
    };
    store.write_run_at(Arc::new(change), tag).unwrap();
    store.wait_for_maintenance().unwrap();
    let bytes_of_pages = bytes_of_pages_in(directory.path());
    let deletion_lists = files_with_extension(directory.path(), "deletions");
    assert!(!deletion_lists.is_empty(), "a round took the deletions");

    let read_bytes = lookup_bytes_of(&mut store, |store| {
        let ahead = store.read_ahead(every_coin.clone());
        let found = store.coins_read_together_after(&every_coin, ahead).unwrap();
        let found_count = found.iter().flatten().count();
        assert_eq!(found_count, every_coin.len() - deleted_count);
    });

    assert_eq!(read_bytes, bytes_of_pages.values().sum::<u64>());
    assert_eq!(bytes_of_pages_in(directory.path()), bytes_of_pages);
}

/// A coin a run holds is in no segment: nothing is read there for it, or a page of a segment would
/// be read for each coin the last blocks created.
#[test]
fn derived_a_coin_a_run_holds_reads_no_page_of_the_segments() {
    let directory = TestDirectory::new("write-runs-no-segment-page");
    load_reference(directory.path());
    let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let _run_files = write_run_of(&mut store, directory.path(), 1, 1..9);

    // The key of a segment's filter is drawn at random: now and then it lets one of them through.
    let mut read_in_the_run_alone = 0;
    for number in 1..9 {
        let its_coin = [outpoint_of(number)];
        let page_of_the_run = lookup_bytes_of(&mut store, |store| {
            assert!(store.coin(&its_coin[0]).unwrap().is_some());
        });
        let read_ahead = lookup_bytes_of(&mut store, |store| {
            let ahead = store.read_ahead(its_coin.to_vec());
            let found = store.coins_read_together_after(&its_coin, ahead).unwrap();
            assert!(found[0].is_some());
        });
        assert!(page_of_the_run > 0);
        if read_ahead == page_of_the_run {
            read_in_the_run_alone += 1;
        }
    }

    assert!(read_in_the_run_alone >= 6, "{read_in_the_run_alone} of 8");
}

/// The part of the options is the one the maintenance thread follows: a round that starts later
/// lets more writes go by before it rewrites a segment.
#[test]
fn derived_a_round_started_later_lets_more_writes_go_by() {
    let writes_before_a_round = |round_start| {
        let directory = TestDirectory::new("write-runs-round-start");
        load_reference(directory.path());
        let mut writer = CachedWriter::new();
        let options = PageStoreOptions {
            round_start,
            ..write_options(MaintenanceMode::Lockstep, FaultPlan::none())
        };
        let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
        let loaded_segments = segment_files_of(directory.path());
        for writes in 1..=MAX_WRITES {
            let (change, tag) = writer.next_write();
            store.write_run_at(Arc::new(change), tag).unwrap();
            let segments = segment_files_of(directory.path());
            if loaded_segments.iter().any(|file| !segments.contains(file)) {
                return writes;
            }
        }
        panic!("no round in {MAX_WRITES} writes")
    };

    let at_a_tenth = writes_before_a_round(RoundStart::AtATenth);
    let at_a_quarter = writes_before_a_round(RoundStart::AtAQuarter);

    assert!(at_a_quarter > at_a_tenth, "{at_a_quarter} and {at_a_tenth}");
}

/// A set opened for rounds at a quarter, and written until its runs are worth a round at a tenth:
/// the writes that took, the writer, the store, and the segments as they were loaded.
fn runs_worth_a_tenth(label: &str) -> (TestDirectory, CachedWriter, PageStore) {
    let directory = TestDirectory::new(label);
    load_reference(directory.path());
    let mut writer = CachedWriter::new();
    let options = PageStoreOptions {
        round_start: RoundStart::AtAQuarter,
        ..write_options(MaintenanceMode::Lockstep, FaultPlan::none())
    };
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    while !are_runs_worth(10, &store) {
        let (change, tag) = writer.next_write();
        store.write_run_at(Arc::new(change), tag).unwrap();
    }
    assert!(!are_runs_worth(4, &store));
    (directory, writer, store)
}

/// Whether the runs hold the `divisor`-th part of the segments' bytes.
fn are_runs_worth(divisor: u64, store: &PageStore) -> bool {
    let usage = store.disk_usage();
    usage.run_bytes >= usage.segment_bytes / divisor
}

/// A set that caught up asks for its rounds at a tenth: the runs that waited for a quarter go into
/// the segments at once, and the set is the same, then and once reopened.
#[test]
fn passing_rounds_asked_for_sooner_take_in_the_runs_that_wait() {
    let (directory, writer, mut store) = runs_worth_a_tenth("write-runs-sooner");
    let loaded_segments = segment_files_of(directory.path());

    store.start_rounds_at(RoundStart::AtATenth).unwrap();

    let segments = segment_files_of(directory.path());
    assert!(loaded_segments.iter().all(|file| !segments.contains(file)));
    assert_eq!(store.round_start(), RoundStart::AtATenth);
    assert_eq!(walk(&store), as_list(&writer.written_set));
    drop(store);
    let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
    let (reopened, _) = PageStore::open(directory.path(), options).unwrap();
    assert_eq!(walk(&reopened), as_list(&writer.written_set));
}

/// Asked for what it does already, the store rewrites nothing.
#[test]
fn neutral_the_same_start_asked_for_again_rewrites_nothing() {
    let (directory, _writer, mut store) = runs_worth_a_tenth("write-runs-same-start");
    let files = files_of(directory.path());

    store.start_rounds_at(RoundStart::AtAQuarter).unwrap();

    assert_eq!(files_of(directory.path()), files);
}

/// A store opened for rounds at a tenth, then asked for a quarter, lets as many writes go by as one
/// opened for a quarter.
#[test]
fn inverse_rounds_asked_for_later_let_more_writes_go_by() {
    let directory = TestDirectory::new("write-runs-later");
    load_reference(directory.path());
    let mut writer = CachedWriter::new();
    let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let loaded_segments = segment_files_of(directory.path());

    store.start_rounds_at(RoundStart::AtAQuarter).unwrap();
    while !are_runs_worth(10, &store) {
        let (change, tag) = writer.next_write();
        store.write_run_at(Arc::new(change), tag).unwrap();
    }

    let segments = segment_files_of(directory.path());
    assert!(loaded_segments.iter().all(|file| segments.contains(file)));
}

/// A store that stopped refuses the change with the failure that stopped it.
#[test]
fn breaking_a_stopped_store_refuses_a_new_start() {
    let directory = TestDirectory::new("write-runs-stopped-start");
    load_reference(directory.path());
    let mut writer = CachedWriter::new();
    let faults = FaultPlan::stop_before(WriteStep::ManifestWrite, 1);
    let options = write_options(MaintenanceMode::Lockstep, faults);
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let (change, tag) = writer.next_write();
    let first_failure = store
        .write_run_at(Arc::new(change), tag)
        .unwrap_err()
        .to_string();

    let refused = store.start_rounds_at(RoundStart::AtATenth);

    let stopped = EngineError::Stopped { first_failure }.to_string();
    assert_eq!(refused.unwrap_err().to_string(), stopped);
}

/// The segments' files in `directory`.
fn segment_files_of(directory: &Path) -> Vec<PathBuf> {
    let mut files = files_of(directory);
    files.retain(|file| file.extension().is_some_and(|name| name == "segment"));
    files
}

/// The bytes of pages `read` reads to look coins up.
fn lookup_bytes_of(store: &mut PageStore, read: impl FnOnce(&mut PageStore)) -> u64 {
    let before = store.read_bytes().lookup_bytes;
    read(store);
    store.read_bytes().lookup_bytes - before
}

/// Coins read ahead are read once: taking them reads no page again, those of the runs'
/// deletions included, and a list asked in another order finds them too.
#[test]
fn derived_coins_read_ahead_are_read_once() {
    let directory = TestDirectory::new("write-runs-ahead-once");
    load_reference(directory.path());
    let mut writer = CachedWriter::new();
    let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();

    for _ in 0..MAX_WRITES {
        let before = writer.written_set.clone();
        let (change, tag) = writer.next_write();
        store.write_run_at(Arc::new(change), tag).unwrap();
        let mut outpoints: Vec<OutPoint> = before.keys().copied().collect();
        let expected = answers_of(&writer.written_set, &outpoints);

        let bytes_read_now = lookup_bytes_of(&mut store, |store| {
            assert_eq!(store.coins_read_together(&outpoints).unwrap(), expected);
        });
        let bytes_read_ahead = lookup_bytes_of(&mut store, |store| {
            let ahead = store.read_ahead(outpoints.clone());
            let found = store.coins_read_together_after(&outpoints, ahead).unwrap();
            assert_eq!(found, expected);
        });
        outpoints.reverse();
        let ahead = store.read_ahead(outpoints.clone());
        let backwards = store.coins_read_together_after(&outpoints, ahead).unwrap();

        assert_eq!(bytes_read_ahead, bytes_read_now, "{tag:?}");
        assert!(backwards.iter().rev().eq(&expected), "{tag:?}");
    }
    assert!(store.statistics().cold_lookups_ahead > 0);
}

/// What was read ahead is counted once it is used, coin by coin; what is being read shows nothing of it.
#[test]
fn derived_the_coins_read_ahead_are_counted_when_they_are_used() {
    let directory = TestDirectory::new("write-runs-ahead-counted");
    load_reference(directory.path());
    let mut writer = CachedWriter::new();
    let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let (change, tag) = writer.next_write();
    store.write_run_at(Arc::new(change), tag).unwrap();
    let outpoints: Vec<OutPoint> = writer.written_set.keys().copied().take(3).collect();
    let mut expected_blocks = store.statistics().prefetched_blocks;
    let mut expected_lookups = store.statistics().cold_lookups_ahead;
    for _ in 0..2 {
        let ahead = store.read_ahead(outpoints.clone());
        assert_eq!(format!("{ahead:?}"), "CoinsAhead(..)");
        store.coins_read_together_after(&outpoints, ahead).unwrap();
        expected_blocks += 1;
        expected_lookups += 3;
        assert_eq!(store.statistics().prefetched_blocks, expected_blocks);
        assert_eq!(store.statistics().cold_lookups_ahead, expected_lookups);
    }
}

/// A fault before each occurrence of each durable step: the engine reopens on the last
/// write that returned or, past the manifest's rename, on the one that failed, coin for
/// coin the reference's set at that tip; the files of a run no manifest named are
/// deleted at the opening, never read.
#[test]
fn breaking_a_fault_before_each_step_reopens_on_the_old_tip_or_the_new_one() {
    for step in WRITE_STEPS {
        for occurrence in 1..=FAULT_OCCURRENCES {
            let case = format!("{step:?} #{occurrence}");
            let directory = TestDirectory::new("write-runs-fault");
            load_reference(directory.path());
            let mut writer = CachedWriter::new();
            let faults = FaultPlan::stop_before(step, occurrence);

            let (last_returned, failed) =
                writes_until_fault(directory.path(), &mut writer, &faults);
            let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
            let (store, report) = PageStore::open(directory.path(), options).unwrap();

            let failed = failed.unwrap_or_else(|| panic!("{case} never reached"));
            let recovered = store.last_commit().tag.height;
            assert!(
                recovered == last_returned || recovered == failed,
                "{case}: recovered {recovered}, last returned {last_returned}, failed {failed}"
            );
            assert_eq!(walk(&store), writer.sets_by_height[&recovered], "{case}");
            let is_run_begun = RUN_BEGUN_STEPS.contains(&step);
            if is_run_begun && recovered == last_returned {
                let removed_run_files = report
                    .deleted_files
                    .iter()
                    .filter(|name| name.ends_with(DELETION_LIST_SUFFIX))
                    .count();
                assert!(
                    removed_run_files >= 1,
                    "{case}: the unnamed run is left: {:?}",
                    report.deleted_files
                );
            }
        }
    }
}

/// No entry at all.
fn empty_change() -> CacheChange {
    CacheChange {
        coins: Vec::new(),
        deletions: Vec::new(),
    }
}

/// Far more than these small stores need.
const MOST_WRITES_TO_A_ROUND: usize = 500;

/// A tip at `height`, its hash made of `seed`.
fn tag_at(height: u32, seed: u8) -> BlockTag {
    BlockTag {
        height,
        block_hash: [seed; 32],
    }
}

/// What a log or a graph shows of the maintenance: every run, merge and round is counted, with its bytes.
#[test]
fn derived_the_statistics_count_all_that_is_written() {
    let directory = TestDirectory::new("write-runs-counted");
    load_reference(directory.path());
    let mut writer = CachedWriter::new();
    let options = PageStoreOptions {
        round_start: RoundStart::AtAQuarter,
        ..write_options(MaintenanceMode::Lockstep, FaultPlan::none())
    };
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    assert_eq!(store.round_start(), RoundStart::AtAQuarter);

    let (first_change, first_tag) = writer.next_write();
    store
        .write_run_at(Arc::new(first_change), first_tag)
        .unwrap();
    // The coins that the load left in memory, then the write.
    assert_eq!(store.statistics().flushes_started, 2);

    for _ in 0..MOST_WRITES_TO_A_ROUND {
        let (change, tag) = writer.next_write();
        store.write_run_at(Arc::new(change), tag).unwrap();
        if store.statistics().segments_compacted > 0 {
            break;
        }
    }
    let statistics = store.statistics();
    assert_eq!(statistics.flushes_started, statistics.flushes_installed);
    assert!(statistics.runs_merged > 0 && statistics.segments_compacted > 0);
    let written = [
        statistics.run_written_bytes,
        statistics.run_merge_written_bytes,
        statistics.compaction_written_bytes,
    ];
    assert!(written.iter().all(|bytes| *bytes > 0), "{statistics:?}");
}

/// A write of nothing moves the tip, and writes no run. The first write takes the load's
/// young coins to a run of their own: the engine's units go before the cache's change.
#[test]
fn neutral_an_empty_write_moves_the_tip_and_writes_no_run() {
    let directory = TestDirectory::new("write-runs-empty");
    load_reference(directory.path());
    let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    store
        .write_run_at(Arc::new(empty_change()), tag_at(10_001, 7))
        .unwrap();
    let before = walk(&store);
    let runs_before = store.layer_counts().runs;
    let run_bytes_before = store.statistics().run_written_bytes;

    store
        .write_run_at(Arc::new(empty_change()), tag_at(10_002, 8))
        .unwrap();

    assert_eq!(store.last_commit().tag, tag_at(10_002, 8));
    assert_eq!(walk(&store), before);
    assert_eq!(store.layer_counts().runs, runs_before);
    assert_eq!(store.statistics().run_written_bytes, run_bytes_before);
}

/// The other direction of a write: a coin a write deletes comes back when a later write
/// creates it again (a block undone), and a coin replaced at its outpoint reads as the
/// newest.
#[test]
fn inverse_a_coin_deleted_then_written_again_reads_as_the_newest() {
    let directory = TestDirectory::new("write-runs-inverse");
    load_reference(directory.path());
    let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let (outpoint, coin) = generator.sorted_set.iter().next().unwrap();
    let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let deletion = CacheChange {
        coins: Vec::new(),
        deletions: vec![*outpoint],
    };
    let replaced_coin = Coin {
        amount_sats: coin.amount_sats + 1,
        ..coin.clone()
    };
    let restoration = CacheChange {
        coins: vec![(*outpoint, replaced_coin.clone())],
        deletions: Vec::new(),
    };
    let first_tag = tag_at(10_001, 1);
    let second_tag = tag_at(10_002, 2);

    store.write_run_at(Arc::new(deletion), first_tag).unwrap();
    let after_deletion = store.coin(outpoint).unwrap();
    store
        .write_run_at(Arc::new(restoration), second_tag)
        .unwrap();
    let before_merges = store.coin(outpoint).unwrap();
    store.wait_for_maintenance().unwrap();

    assert_eq!(after_deletion, None);
    assert_eq!(before_merges, Some(replaced_coin.clone()));
    assert_eq!(store.coin(outpoint).unwrap(), Some(replaced_coin));
    assert_eq!(store.coin_count(), generator.sorted_set.len());
}

/// Under the runs policy alone: the default policy keeps no runs, and refuses a write.
#[test]
fn derived_a_write_under_the_default_policy_is_refused() {
    let directory = TestDirectory::new("write-runs-default-policy");
    load_reference(directory.path());
    let options = PageStoreOptions {
        file_obfuscation: FileObfuscation::RandomKey,
        ..small_options()
    };
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let refused = store.write_run_at(Arc::new(empty_change()), tag_at(10_001, 3));

    assert!(matches!(
        refused,
        Err(EngineError::RunWriteWithoutItsPolicy)
    ));
}

// ---------------------------------------------------------------------------------------
// The rule of the words on a key
// ---------------------------------------------------------------------------------------
//
// The store writes a cache's run as the cache vouches for it, unread. Until a merge absorbs the
// run, reads answer the run's word, the newest. The merge resolves every word on a key against
// the older layers (`run_layers.rs`, `resolve_layers`, and the walk over the segment): a deletion
// only of a coin, a coin only on a key no older layer holds live. A run that breaks it (a coin
// spent twice or never created, a coin created twice) stops the merge with `InconsistentMerge`
// and the key, before the merge names anything: the cache broke its word, and the store stops.

/// Coins of the small set the rule's tests load: a run of a few coins is a tenth of it,
/// so that a round follows each write.
const SMALL_SET_COINS: usize = 40;
/// New coins written beside a broken word, so that the round that meets it is due.
const FILLER_COINS: u32 = 30;

/// An engine over the small set in `directory`, its loaded young coins already written,
/// and that set.
fn small_set_engine(directory: &Path) -> (PageStore, BTreeMap<OutPoint, Coin>) {
    let generator = ChainGenerator::new(ENGINE_SEED, SMALL_SET_COINS);
    let options = PageStoreOptions {
        file_obfuscation: FileObfuscation::RandomKey,
        ..small_options()
    };
    drop(load_engine(directory, &generator, options));
    let (mut store, _) = PageStore::open(
        directory,
        write_options(MaintenanceMode::Lockstep, FaultPlan::none()),
    )
    .unwrap();
    store
        .write_run_at(Arc::new(empty_change()), tag_at(10_001, 1))
        .unwrap();
    store.wait_for_maintenance().unwrap();
    (store, generator.sorted_set)
}

/// New coins of a txid made from `seed`, none of which the set holds.
fn filler_coins(seed: u8) -> Vec<(OutPoint, Coin)> {
    let mut coins = Vec::new();
    for output_index in 0..FILLER_COINS {
        let outpoint = OutPoint {
            txid: [seed; 32],
            output_index,
        };
        let coin = Coin {
            height: 10_002,
            is_coinbase: false,
            amount_sats: 1_000,
            script_pubkey: vec![0x51].into(),
        };
        coins.push((outpoint, coin));
    }
    coins
}

/// Whether `failure` is the stop of a merge that met `outpoint`'s broken words: the
/// failure itself, or the engine already stopped by it.
fn names_inconsistent_merge_of(failure: &EngineError, outpoint: OutPoint) -> bool {
    let expected = EngineError::InconsistentMerge { outpoint };
    if let EngineError::Stopped { first_failure } = failure {
        return *first_failure == expected.to_string();
    }
    *failure == expected
}

/// Writes `change` at a tip of `height`, then waits for the merges it leads to.
fn write_then_merge(
    store: &mut PageStore,
    change: CacheChange,
    height: u32,
) -> Result<(), EngineError> {
    store.write_run_at(Arc::new(change), tag_at(height, 9))?;
    store.wait_for_maintenance()
}

/// A coin spent twice, by two writes: the merge that meets the second deletion stops,
/// naming the coin.
#[test]
fn breaking_a_coin_deleted_by_two_writes_stops_the_merge_with_its_outpoint() {
    let directory = TestDirectory::new("rule-deleted-twice");
    let (mut store, set) = small_set_engine(directory.path());
    let (spent, _) = set.iter().next().unwrap();
    let first = CacheChange {
        coins: filler_coins(0xa1),
        deletions: vec![*spent],
    };
    write_then_merge(&mut store, first, 10_002).unwrap();
    let second = CacheChange {
        coins: filler_coins(0xa2),
        deletions: vec![*spent],
    };

    let refused = write_then_merge(&mut store, second, 10_003);

    let failure = refused.unwrap_err();
    assert!(names_inconsistent_merge_of(&failure, *spent), "{failure:?}");
}

/// A deletion of a key no layer holds: the merge that meets it stops, naming the key.
#[test]
fn breaking_a_deletion_of_a_key_never_created_stops_the_merge_with_its_outpoint() {
    let directory = TestDirectory::new("rule-never-created");
    let (mut store, _) = small_set_engine(directory.path());
    let absent = OutPoint {
        txid: [0xee; 32],
        output_index: 3,
    };
    let change = CacheChange {
        coins: filler_coins(0xa3),
        deletions: vec![absent],
    };

    let refused = write_then_merge(&mut store, change, 10_002);

    let failure = refused.unwrap_err();
    assert!(names_inconsistent_merge_of(&failure, absent), "{failure:?}");
}

/// A coin written over a live coin with no deletion: a duplicate creation, and the merge
/// that meets it stops, naming the coin.
#[test]
fn breaking_a_coin_over_a_live_coin_stops_the_merge_with_its_outpoint() {
    let directory = TestDirectory::new("rule-created-twice");
    let (mut store, set) = small_set_engine(directory.path());
    let (live, coin) = set.iter().next().unwrap();
    let mut coins = filler_coins(0xa4);
    coins.push((*live, coin.clone()));
    let change = CacheChange {
        coins,
        deletions: Vec::new(),
    };

    let refused = write_then_merge(&mut store, change, 10_002);

    let failure = refused.unwrap_err();
    assert!(names_inconsistent_merge_of(&failure, *live), "{failure:?}");
}

/// Until a merge meets them, reads answer the run's word: a deletion of a key never
/// created answers nothing, as before it; a coin over a live one answers the newest.
#[test]
fn neutral_before_its_merge_a_runs_word_is_the_newest() {
    let directory = TestDirectory::new("rule-before-merge");
    let (mut store, set) = small_set_engine(directory.path());
    let (live, coin) = set.iter().next().unwrap();
    let newest = Coin {
        amount_sats: coin.amount_sats + 1,
        ..coin.clone()
    };
    let absent = OutPoint {
        txid: [0xef; 32],
        output_index: 0,
    };
    let change = CacheChange {
        coins: vec![(*live, newest.clone())],
        deletions: vec![absent],
    };

    store
        .write_run_at(Arc::new(change), tag_at(10_002, 9))
        .unwrap();

    assert_eq!(store.coin(&absent).unwrap(), None);
    assert_eq!(store.coin(live).unwrap(), Some(newest));
}

// ---------------------------------------------------------------------------------------
// kill -9
// ---------------------------------------------------------------------------------------

/// The child of the kill test: writes the cache's change every three blocks while the
/// maintenance thread merges in the background, and prints the height of each write
/// named. Outside the kill test, it does nothing.
#[test]
fn neutral_write_runs_kill_test_child_does_nothing_unless_spawned() {
    let Some(directory) = std::env::var_os(CHILD_DIRECTORY_VARIABLE) else {
        return;
    };
    let directory = Path::new(&directory);
    let options = write_options(MaintenanceMode::Background, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory, options).unwrap();
    let already = store.last_commit().tag.height;
    let mut writer = CachedWriter::new();
    while writer.generator.height < already {
        writer.next_write();
    }
    for _ in 0..CHILD_WRITES {
        let (change, tag) = writer.next_write();
        store.write_run_at(Arc::new(change), tag).unwrap();
        println!("named {}", tag.height);
    }
}

/// Runs the child until it is killed at `point`; the height of the last write it reported named.
fn run_child_and_kill(directory: &Path, point: KillPoint) -> u32 {
    let mut child = test_as_child("neutral_write_runs_kill_test_child_does_nothing_unless_spawned");
    child.env(CHILD_DIRECTORY_VARIABLE, directory);
    last_report_before_kill(child, "named ", point)
}

/// Kills the writing child at random moments: each reopening stands on a tip at least the
/// last one the child reported named, coin for coin the reference's set at that tip.
#[test]
fn derived_kill_minus_9_during_writes_reopens_on_a_named_tip_with_its_set() {
    let directory = TestDirectory::new("write-runs-kill");
    load_reference(directory.path());
    let mut reference = CachedWriter::new();
    for _ in 0..(CHILD_WRITES * KILL_ROUNDS) {
        reference.next_write();
    }
    let mut random = SeededRandom::new(ENGINE_SEED);
    let mut kills_mid_run = 0;
    for _ in 0..KILL_ROUNDS {
        let point = KillPoint::drawn(&mut random, CHILD_WRITES);
        let last_named = run_child_and_kill(directory.path(), point);
        let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
        let (store, _) = PageStore::open(directory.path(), options).unwrap();
        let recovered = store.last_commit().tag.height;

        assert!(
            recovered >= last_named,
            "lost the named write at {last_named}, recovered {recovered}"
        );
        assert_eq!(
            walk(&store),
            reference.sets_by_height[&recovered],
            "after a kill at {point:?}"
        );
        let is_last_write = reference.sets_by_height.keys().last() == Some(&recovered);
        if !is_last_write {
            kills_mid_run += 1;
        }
    }
    assert!(
        kills_mid_run > 0,
        "no kill landed before the end of the run"
    );
}

/// The run and segment files in `directory`, by name.
fn engine_files_in(directory: &Path) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        let is_coin_file = name.ends_with(".segment") || name.ends_with(".deletions");
        if is_coin_file {
            names.insert(name);
        }
    }
    names
}

/// A snapshot taken at a tip, walked after later writes and their merges deleted files it reads,
/// still reads them through its open handles and gives the set at its own tip.
#[test]
fn derived_a_snapshot_walked_after_merges_deleted_its_files_gives_its_own_set() {
    let directory = TestDirectory::new("write-runs-snapshot");
    load_reference(directory.path());
    let mut writer = CachedWriter::new();
    let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    for _ in 0..3 {
        let (change, tag) = writer.next_write();
        store.write_run_at(Arc::new(change), tag).unwrap();
    }
    let snapshot = store.coin_walk_snapshot().unwrap();
    let files_held = engine_files_in(directory.path());

    for _ in 0..MAX_WRITES {
        let (change, tag) = writer.next_write();
        store.write_run_at(Arc::new(change), tag).unwrap();
    }
    let files_left = engine_files_in(directory.path());
    let walked = snapshot_coins(&snapshot);

    assert!(
        files_held.difference(&files_left).count() > 0,
        "no file of the snapshot was deleted"
    );
    let tag = snapshot.commit().tag;
    assert_eq!(walked, writer.sets_by_height[&tag.height]);
}

/// The other thread: a snapshot walked on a thread of its own while the engine keeps
/// writing gives the set at its tip, and the engine's writes go on meanwhile.
#[test]
fn inverse_a_snapshot_walked_on_another_thread_while_the_engine_writes() {
    let directory = TestDirectory::new("write-runs-snapshot-thread");
    load_reference(directory.path());
    let mut writer = CachedWriter::new();
    let options = write_options(MaintenanceMode::Background, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let (first_change, first_tag) = writer.next_write();
    store
        .write_run_at(Arc::new(first_change), first_tag)
        .unwrap();
    let snapshot = store.coin_walk_snapshot().unwrap();

    let walker = std::thread::spawn(move || {
        let coins = snapshot_coins(&snapshot);
        (snapshot.commit().tag, coins)
    });
    for _ in 0..MAX_WRITES {
        let (change, tag) = writer.next_write();
        store.write_run_at(Arc::new(change), tag).unwrap();
    }
    let (snapshot_tag, snapshot_set) = walker.join().unwrap();

    assert_eq!(snapshot_set, writer.sets_by_height[&snapshot_tag.height]);
    assert_eq!(
        walk(&store),
        writer.sets_by_height[&writer.generator.height]
    );
}

/// Every coin of `snapshot`, in its walk's order.
fn snapshot_coins(snapshot: &CoinWalkSnapshot) -> Vec<(OutPoint, Coin)> {
    let mut coins = Vec::new();
    snapshot
        .for_each_coin_in_key_order(|outpoint, coin| {
            coins.push((*outpoint, coin.clone()));
            Ok(())
        })
        .unwrap();
    coins
}

/// A block that spends `spent` and makes `created`.
fn block_of(spent: Vec<OutPoint>, created: &(OutPoint, Coin)) -> BlockChanges {
    let (outpoint, coin) = created.clone();
    let creation = CoinCreation {
        outpoint,
        coin,
        rule: CreationRule::MustBeNew,
    };
    BlockChanges {
        transactions: vec![TransactionChanges {
            spent,
            created: vec![creation],
        }],
    }
}

/// The first block made a coin that the second one spent: no run ever held it, and the undo of the
/// second block still brings it back.
#[test]
fn inverse_the_blocks_of_one_write_are_undone_one_by_one() {
    let directory = TestDirectory::new("write-runs-undone");
    load_reference(directory.path());
    let options = write_options(MaintenanceMode::Lockstep, FaultPlan::none());
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    let before = walk(&store);
    let made_at = |height: u8| {
        let coin = Coin {
            height: u32::from(height),
            is_coinbase: false,
            amount_sats: u64::from(height),
            script_pubkey: vec![0x51; 30].into(),
        };
        (outpoint_of(height), coin)
    };
    let (first, second) = (made_at(1), made_at(2));
    write_run_of(&mut store, directory.path(), 2, 2..3);

    let spent = SpentCoins {
        spent: vec![first.clone()],
        replaced: Vec::new(),
    };
    let second_block = block_of(vec![first.0], &second);
    let (last_tag, first_tag) = (store.last_commit().tag, tag_at(1_000_001, 1));
    store
        .undo_block_at(&second_block, &spent, last_tag, first_tag)
        .unwrap();
    assert_eq!(store.coin(&second.0), Ok(None));
    assert_eq!(store.coin(&first.0), Ok(Some(first.1.clone())));

    let first_block = block_of(Vec::new(), &first);
    store
        .undo_block_at(
            &first_block,
            &SpentCoins::default(),
            first_tag,
            tag_at(1_000_000, 0),
        )
        .unwrap();
    assert_eq!(walk(&store), before);
}
