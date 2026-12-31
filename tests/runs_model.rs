// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The runs policy against a model: random sequences of units (read, or written as a cache's run),
//! invalid units, undos, flushes, waits, reopenings and crashes at random durable steps, checked
//! after each step against a sorted map of the coins. Then a harness that parks the maintenance
//! thread before each of its durable steps while the block's thread keeps working, and a scan of
//! every file for the scripts the store holds.
//!
//! The invariants checked:
//! - the set the store answers (count, lookups, walk) is the model's after every unit that
//!   returned, and only those: a crash here is the process's (a fault injected before a durable
//!   step), so every unit appended stays readable, synced or not;
//! - a unit refused for consensus leaves the set as it was;
//! - every file the durable manifest names exists whenever the maintenance thread is idle or
//!   stopped, and a reopening finds them all;
//! - after a crash before any durable step, the reopened store stands on the last unit that
//!   returned, with the model's set.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bitcoin2050_utxo_store::test_support::{FaultPlan, Manifest, WriteStep, decode_manifest};
use bitcoin2050_utxo_store::{
    ApplyError, BlockChanges, BlockTag, BulkLoad, Coin, CoinCreation, CreationRule, Durability,
    FileObfuscation, MaintenanceMode, OutPoint, PageStore, PageStoreOptions, RunCounts, RunSource,
    SpentCoins, TransactionChanges, YoungZonePolicy,
};
use proptest::collection::vec;
use proptest::prelude::{Just, Strategy, prop_oneof, proptest};
use proptest::test_runner::{Config, FileFailurePersistence, RngSeed};
use support::{
    SeededRandom, TestDirectory, as_list, read_engine_file, size_of_file, small_options, table_for,
    walk,
};

/// Seed of every property of this file when `PROPTEST_RNG_SEED` is not set.
const MODEL_RNG_SEED: u64 = 20_261_219;
/// Sequences run per property: each loads an engine and runs a few dozen steps.
const CASES_PER_PROPERTY: u32 = 24;
/// The most steps of one sequence.
const MAX_STEPS: usize = 64;
/// The fewest steps of one sequence: enough flushes for runs to pile up.
const MIN_STEPS: usize = 8;
/// Coins of the bulk load each sequence starts from: about a hundred segments of 6 KiB,
/// so that several runs pile up before a round, and merge among themselves.
const INITIAL_COINS: usize = 4_000;
/// Height of the block the bulk load stands after.
const BASE_HEIGHT: u32 = 50_000;
/// Height of the bulk load's coins: far enough below the base that the load writes them
/// into segments, not into the young zone (`small_options` keeps 3 blocks young).
const INITIAL_COIN_HEIGHT: u32 = BASE_HEIGHT - 100;
/// The most coins one generated unit spends, and creates.
const MAX_SPENDS_PER_UNIT: usize = 24;
const MAX_CREATIONS_PER_UNIT: usize = 48;
/// Scripts paid by many coins, so that the script table holds some.
const REUSED_SCRIPT_COUNT: usize = 6;
/// A script of no template: a push of 32 random bytes and `OP_EQUAL`, stored whole.
const OPAQUE_SCRIPT_PUSH: u8 = 0x20;
const OP_EQUAL: u8 = 0x87;
/// A P2WPKH script: version 0 and a push of 20 bytes; the engine stores its hash.
const P2WPKH_PREFIX: [u8; 2] = [0x00, 0x14];
const P2WPKH_HASH_BYTES: usize = 20;
/// The bytes of a stored payload the scan looks for: a random window no file holds by
/// chance (2^-64 per position).
const SIGNATURE_BYTES: usize = 8;
/// The durable steps of the maintenance thread under the runs policy: a fault or a hold
/// before each of them is a crash or a pause of that thread alone.
const MAINTENANCE_STEPS: [WriteStep; 7] = [
    WriteStep::SegmentWrite,
    WriteStep::DeletionListWrite,
    WriteStep::RunChunkWrite,
    WriteStep::CheckpointJournalWrite,
    WriteStep::ManifestWrite,
    WriteStep::ManifestRename,
    WriteStep::ObsoleteFileDeletion,
];
/// The block thread's own durable steps, faulted too.
const BLOCK_THREAD_STEPS: [WriteStep; 3] = [
    WriteStep::JournalAppend,
    WriteStep::JournalSync,
    WriteStep::JournalRotation,
];
/// The occurrences of a step a fault or a hold is planned at, from the first.
const MAX_STEP_OCCURRENCE: u32 = 6;
/// How long the harness waits for the maintenance thread to reach a held step, or for room
/// to flush without waiting: a step syncs each file it writes (`F_FULLFSYNC` on macOS).
const HOLD_WAIT_LIMIT: Duration = Duration::from_secs(20);
const HOLD_POLL_INTERVAL: Duration = Duration::from_millis(2);
/// Units and flushes the harness applies, at most, to bring the maintenance thread to a
/// held step.
const MAX_UNITS_TO_REACH_A_HOLD: usize = 40;
/// Units the block's thread applies while the maintenance thread is held.
const UNITS_WHILE_HELD: usize = 3;
/// The manifest's file name and the extensions of the files it names.
const MANIFEST_FILE_NAME: &str = "MANIFEST";
/// The file of the directory's obfuscation key, and its size (`obfuscation.rs`).
const OBFUSCATION_KEY_FILE_NAME: &str = "OBFUSCATION";
const OBFUSCATION_KEY_SIZE_BYTES: usize = 8;

// ---------------------------------------------------------------------------------------
// The generated sequences
// ---------------------------------------------------------------------------------------

/// How a unit's spends are looked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitMode {
    /// `apply_block_at`: each spend read, the spent coins returned.
    Read,
    /// `write_run_at`: the unit written as a cache's run, its spends deleted without reading,
    /// after the young zone's own units.
    CacheWrite,
}

/// One step of a sequence.
#[derive(Debug, Clone)]
enum Operation {
    /// A unit spending `spend_count` coins of the set and creating `creation_count`.
    Unit {
        mode: UnitMode,
        spend_count: usize,
        creation_count: usize,
        seed: u64,
    },
    /// A unit spending a coin the set does not hold: refused, the set unchanged.
    SpendMissingCoin {
        seed: u64,
    },
    /// A unit creating a coin the set holds: refused, the set unchanged.
    CreateDuplicateCoin {
        seed: u64,
    },
    /// The last unit undone, when it was read and nothing came after it.
    UndoLastUnit,
    FlushYoungZone,
    /// The journal synced (`PageStore::flush`).
    SyncJournal,
    WaitForMaintenance,
    /// The engine closed and opened again.
    Reopen,
    /// The engine reopened with a fault before the `occurrence`-th `step` from now on: a
    /// crash there, whenever a later step reaches it.
    ArmFault {
        step: WriteStep,
        occurrence: u32,
    },
}

fn unit_strategy() -> impl Strategy<Value = Operation> {
    let mode = prop_oneof![Just(UnitMode::Read), Just(UnitMode::CacheWrite)];
    (
        mode,
        0..=MAX_SPENDS_PER_UNIT,
        1..=MAX_CREATIONS_PER_UNIT,
        proptest::num::u64::ANY,
    )
        .prop_map(
            |(mode, spend_count, creation_count, seed)| Operation::Unit {
                mode,
                spend_count,
                creation_count,
                seed,
            },
        )
}

fn fault_strategy() -> impl Strategy<Value = Operation> {
    let mut steps = MAINTENANCE_STEPS.to_vec();
    steps.extend(BLOCK_THREAD_STEPS);
    let step = proptest::sample::select(steps);
    (step, 1..=MAX_STEP_OCCURRENCE)
        .prop_map(|(step, occurrence)| Operation::ArmFault { step, occurrence })
}

/// Units most of the time, flushes often, the rest now and then.
fn operation_strategy(with_faults: bool) -> impl Strategy<Value = Operation> {
    let fault_weight = if with_faults { 2 } else { 0 };
    prop_oneof![
        12 => unit_strategy(),
        7 => Just(Operation::FlushYoungZone),
        2 => Just(Operation::SyncJournal),
        1 => proptest::num::u64::ANY.prop_map(|seed| Operation::SpendMissingCoin { seed }),
        1 => proptest::num::u64::ANY.prop_map(|seed| Operation::CreateDuplicateCoin { seed }),
        1 => Just(Operation::UndoLastUnit),
        2 => Just(Operation::WaitForMaintenance),
        1 => Just(Operation::Reopen),
        fault_weight => fault_strategy(),
    ]
}

fn sequence_strategy(with_faults: bool) -> impl Strategy<Value = Vec<Operation>> {
    vec(operation_strategy(with_faults), MIN_STEPS..=MAX_STEPS)
}

/// A fixed seed unless one is given in the environment, failing cases kept beside this
/// file.
fn model_config() -> Config {
    let environment_config = Config::default();
    let rng_seed = match environment_config.rng_seed {
        RngSeed::Random => RngSeed::Fixed(MODEL_RNG_SEED),
        RngSeed::Fixed(chosen_seed) => RngSeed::Fixed(chosen_seed),
    };
    Config {
        cases: CASES_PER_PROPERTY,
        rng_seed,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..environment_config
    }
}

// ---------------------------------------------------------------------------------------
// Coins and scripts
// ---------------------------------------------------------------------------------------

/// What the engine stores of the coins it was given, by a window of each: the payloads
/// of their scripts and their txids, which no file of an obfuscated engine may hold in
/// clear (its segments, runs, deletion lists, journals and table alike).
#[derive(Default)]
struct StoredContent {
    signatures: HashSet<[u8; SIGNATURE_BYTES]>,
}

impl StoredContent {
    /// Notes the payload of `script`: the 32 random bytes of an opaque script, the hash of
    /// a P2WPKH script.
    fn note_script(&mut self, script: &[u8]) {
        let payload_start = if script.first() == Some(&OPAQUE_SCRIPT_PUSH) {
            1
        } else {
            P2WPKH_PREFIX.len()
        };
        let window = script.get(payload_start..payload_start + SIGNATURE_BYTES);
        if let Some(window) = window {
            self.signatures.insert(window.try_into().unwrap());
        }
    }

    /// Notes the txid of `outpoint`, random in these tests.
    fn note_txid(&mut self, outpoint: &OutPoint) {
        let window = outpoint.txid[..SIGNATURE_BYTES].try_into().unwrap();
        self.signatures.insert(window);
    }
}

/// Makes the coins of the sequences, from a seed.
struct CoinMaker {
    random: SeededRandom,
    reused_scripts: Vec<Vec<u8>>,
}

impl CoinMaker {
    fn new(seed: u64) -> CoinMaker {
        let mut random = SeededRandom::new(seed);
        let mut reused_scripts = Vec::new();
        for _ in 0..REUSED_SCRIPT_COUNT {
            reused_scripts.push(p2wpkh_script(&mut random));
        }
        CoinMaker {
            random,
            reused_scripts,
        }
    }

    fn script(&mut self) -> Vec<u8> {
        match self.random.below(3) {
            0 => opaque_script(&mut self.random),
            1 => p2wpkh_script(&mut self.random),
            _ => self.reused_scripts[self.random.below(REUSED_SCRIPT_COUNT)].clone(),
        }
    }

    fn coin(&mut self, height: u32) -> Coin {
        Coin {
            height,
            is_coinbase: self.random.below(16) == 0,
            amount_sats: self.random.next_u64() % 2_100_000_000_000_000,
            script_pubkey: self.script().into(),
        }
    }

    fn outpoint(&mut self) -> OutPoint {
        OutPoint {
            txid: self.random.array32(),
            output_index: u32::try_from(self.random.below(4)).unwrap(),
        }
    }
}

fn opaque_script(random: &mut SeededRandom) -> Vec<u8> {
    let payload = random.array32();
    [&[OPAQUE_SCRIPT_PUSH][..], &payload, &[OP_EQUAL]].concat()
}

fn p2wpkh_script(random: &mut SeededRandom) -> Vec<u8> {
    let hash = random.array32();
    [&P2WPKH_PREFIX[..], &hash[..P2WPKH_HASH_BYTES]].concat()
}

// ---------------------------------------------------------------------------------------
// A cache's write
// ---------------------------------------------------------------------------------------

/// A unit as a cache in front of the engine writes it: the coins it creates, and the
/// coins it spends, deleted.
struct CacheChange {
    coins: Vec<(OutPoint, Coin)>,
    deletions: Vec<OutPoint>,
}

impl CacheChange {
    fn of_unit(changes: &BlockChanges) -> CacheChange {
        let mut coins = Vec::new();
        let mut deletions = Vec::new();
        for transaction in &changes.transactions {
            deletions.extend(transaction.spent.iter().copied());
            for creation in &transaction.created {
                coins.push((creation.outpoint, creation.coin.clone()));
            }
        }
        CacheChange { coins, deletions }
    }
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

// ---------------------------------------------------------------------------------------
// The engine under the model
// ---------------------------------------------------------------------------------------

/// The runs policy, the journal synced at the store's own steps and at `flush`, small pages and
/// segments.
fn model_options(maintenance: MaintenanceMode, faults: FaultPlan) -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        maintenance,
        durability: Durability::AtCheckpoints,
        faults,
        ..small_options()
    }
}

/// The last unit applied by reading, kept so that it can be undone.
struct UndoableUnit {
    changes: BlockChanges,
    spent: SpentCoins,
    tag: BlockTag,
    tag_before: BlockTag,
}

/// An engine and the model it must equal.
struct ModelRun {
    /// Declared before the directory: fields drop in order, so the engine and its
    /// maintenance thread are gone before the directory is removed.
    store: Option<PageStore>,
    directory: TestDirectory,
    maintenance: MaintenanceMode,
    model: BTreeMap<OutPoint, Coin>,
    tag: BlockTag,
    sequence: u64,
    maker: CoinMaker,
    content: StoredContent,
    last_unit: Option<UndoableUnit>,
    is_fault_armed: bool,
    /// The unit being applied when a storage failure stopped the store: its outcome is unknown
    /// until the reopening (appended, its sync failed).
    uncertain_unit: Option<(BlockChanges, BlockTag)>,
    /// What the maintenance did, every opening of the sequence added up.
    totals: MaintenanceTotals,
}

/// What the maintenance thread did over a whole sequence: how far a sequence reached into
/// the runs policy.
#[derive(Debug, Default, Clone, Copy)]
struct MaintenanceTotals {
    flushes_installed: u64,
    runs_merged: u64,
    segments_compacted: u64,
}

impl ModelRun {
    /// A store bulk-loaded with [`INITIAL_COINS`] coins of `seed`, its files masked by a random
    /// key, opened.
    fn start(label: &str, maintenance: MaintenanceMode, seed: u64) -> ModelRun {
        ModelRun::start_with(label, maintenance, seed, FileObfuscation::RandomKey)
    }

    /// An engine bulk-loaded with [`INITIAL_COINS`] coins of `seed`, its files as
    /// `obfuscation` says, opened.
    fn start_with(
        label: &str,
        maintenance: MaintenanceMode,
        seed: u64,
        obfuscation: FileObfuscation,
    ) -> ModelRun {
        let directory = TestDirectory::new(label);
        let mut maker = CoinMaker::new(seed);
        let mut content = StoredContent::default();
        let mut model = BTreeMap::new();
        for _ in 0..INITIAL_COINS {
            let coin = maker.coin(INITIAL_COIN_HEIGHT);
            let outpoint = maker.outpoint();
            content.note_script(&coin.script_pubkey);
            content.note_txid(&outpoint);
            model.insert(outpoint, coin);
        }
        let tag = BlockTag {
            height: BASE_HEIGHT,
            block_hash: [0xba; 32],
        };
        bulk_load(directory.path(), &model, tag, obfuscation);
        let mut run = ModelRun {
            directory,
            maintenance,
            store: None,
            model,
            tag,
            sequence: 0,
            maker,
            content,
            last_unit: None,
            is_fault_armed: false,
            uncertain_unit: None,
            totals: MaintenanceTotals::default(),
        };
        run.open(FaultPlan::none());
        run.sequence = run.store().last_commit().sequence;
        run
    }

    fn store(&mut self) -> &mut PageStore {
        self.store.as_mut().unwrap()
    }

    /// Closes the engine, if open, its counters added to the totals.
    fn close(&mut self) {
        let Some(store) = self.store.take() else {
            return;
        };
        let statistics = store.statistics();
        let totals = &mut self.totals;
        totals.flushes_installed += statistics.flushes_installed;
        totals.runs_merged += statistics.runs_merged;
        totals.segments_compacted += statistics.segments_compacted;
        drop(store);
    }

    /// Opens the engine with `faults`; a fault reached while opening is a crash.
    fn open(&mut self, faults: FaultPlan) {
        let options = model_options(self.maintenance, faults);
        match PageStore::open(self.directory.path(), options) {
            Ok((store, _)) => self.store = Some(store),
            Err(failure) => {
                assert!(self.is_fault_armed, "opening failed: {failure}");
                self.recover_from_crash();
            }
        }
    }

    /// Closes the engine, checks the files its durable manifest names, opens it again
    /// without fault, and checks it stands on the model's last unit with its set.
    fn recover_from_crash(&mut self) {
        self.close();
        assert_every_named_file_exists(self.directory.path());
        self.is_fault_armed = false;
        self.last_unit = None;
        let options = model_options(self.maintenance, FaultPlan::none());
        let (store, _) = PageStore::open(self.directory.path(), options).unwrap();
        self.store = Some(store);
        let reopened_sequence = self.store().last_commit().sequence;
        if let Some((changes, tag)) = self.uncertain_unit.take()
            && reopened_sequence == self.sequence + 1
        {
            self.apply_to_model(&changes, tag);
        }
        assert_eq!(
            reopened_sequence, self.sequence,
            "the last unit that returned, or the one whose outcome was unknown"
        );
        self.assert_walk_equals_model();
    }

    fn assert_walk_equals_model(&mut self) {
        let expected = as_list(&self.model);
        assert_eq!(walk(self.store()), expected);
    }

    fn assert_count_equals_model(&mut self) {
        let expected = self.model.len();
        assert_eq!(self.store().coin_count(), expected);
    }

    fn run(&mut self, operation: &Operation) {
        match operation {
            Operation::Unit {
                mode,
                spend_count,
                creation_count,
                seed,
            } => self.apply_unit(*mode, *spend_count, *creation_count, *seed),
            Operation::SpendMissingCoin { seed } => self.spend_missing_coin(*seed),
            Operation::CreateDuplicateCoin { seed } => self.create_duplicate_coin(*seed),
            Operation::UndoLastUnit => self.undo_last_unit(),
            Operation::FlushYoungZone => {
                let flushed = self.store().flush_young_zone();
                self.on_engine_result(flushed);
            }
            Operation::SyncJournal => {
                let synced = self.store().flush();
                self.on_engine_result(synced);
            }
            Operation::WaitForMaintenance => self.wait_and_check_files(),
            Operation::Reopen => self.reopen(),
            Operation::ArmFault { step, occurrence } => self.arm_fault(*step, *occurrence),
        }
        if self.store.is_some() {
            self.assert_count_equals_model();
        }
    }

    /// An engine error: a crash when a fault is armed, a failure of the test otherwise.
    fn on_engine_result<Value, Failure: std::fmt::Display>(
        &mut self,
        result: Result<Value, Failure>,
    ) -> Option<Value> {
        match result {
            Ok(value) => Some(value),
            Err(failure) => {
                assert!(self.is_fault_armed, "the engine failed: {failure}");
                self.recover_from_crash();
                None
            }
        }
    }

    fn next_tag(&mut self) -> BlockTag {
        BlockTag {
            height: self.tag.height + 1,
            block_hash: self.maker.random.array32(),
        }
    }

    /// The `spend_count` coins of the model a unit spends, distinct, from `seed`.
    fn coins_to_spend(&self, spend_count: usize, seed: u64) -> Vec<OutPoint> {
        let mut random = SeededRandom::new(seed);
        let keys: Vec<OutPoint> = self.model.keys().copied().collect();
        let mut chosen = Vec::new();
        for _ in 0..spend_count.min(keys.len()) {
            let candidate = keys[random.below(keys.len())];
            if !chosen.contains(&candidate) {
                chosen.push(candidate);
            }
        }
        chosen
    }

    /// One transaction spending `spent` and creating `creation_count` new coins.
    fn unit_changes(&mut self, spent: Vec<OutPoint>, creation_count: usize) -> BlockChanges {
        let height = self.tag.height + 1;
        let txid = self.maker.random.array32();
        let mut created = Vec::with_capacity(creation_count);
        for output_index in 0..creation_count {
            let coin = self.maker.coin(height);
            created.push(CoinCreation {
                outpoint: OutPoint {
                    txid,
                    output_index: u32::try_from(output_index).unwrap(),
                },
                coin,
                rule: CreationRule::MustBeNew,
            });
        }
        BlockChanges {
            transactions: vec![TransactionChanges { spent, created }],
        }
    }

    fn apply_unit(&mut self, mode: UnitMode, spend_count: usize, creation_count: usize, seed: u64) {
        let spent = self.coins_to_spend(spend_count, seed);
        let changes = self.unit_changes(spent, creation_count);
        let tag = self.next_tag();
        let tag_before = self.tag;
        let applied = match mode {
            UnitMode::Read => self.store().apply_block_at(&changes, tag).map(Some),
            UnitMode::CacheWrite => self
                .store()
                .write_run_at(Arc::new(CacheChange::of_unit(&changes)), tag)
                .map(|()| None)
                .map_err(|error| ApplyError::Storage {
                    description: error.to_string(),
                }),
        };
        self.uncertain_unit = Some((changes.clone(), tag));
        let returned = self.on_engine_result(applied);
        self.uncertain_unit = None;
        let Some(returned_spent) = returned else {
            return;
        };
        let expected_spent = self.apply_to_model(&changes, tag);
        self.last_unit = None;
        if let Some(spent_coins) = returned_spent {
            assert_eq!(
                spent_coins.spent, expected_spent,
                "the coins a read unit spent"
            );
            self.last_unit = Some(UndoableUnit {
                changes,
                spent: spent_coins,
                tag,
                tag_before,
            });
        }
    }

    /// Applies `changes` to the model; the coins it spent, in order.
    fn apply_to_model(&mut self, changes: &BlockChanges, tag: BlockTag) -> Vec<(OutPoint, Coin)> {
        let mut spent_coins = Vec::new();
        for transaction in &changes.transactions {
            for outpoint in &transaction.spent {
                let coin = self.model.remove(outpoint).unwrap();
                spent_coins.push((*outpoint, coin));
            }
            for creation in &transaction.created {
                self.content.note_script(&creation.coin.script_pubkey);
                self.content.note_txid(&creation.outpoint);
                self.model.insert(creation.outpoint, creation.coin.clone());
            }
        }
        self.tag = tag;
        self.sequence += 1;
        spent_coins
    }

    fn spend_missing_coin(&mut self, seed: u64) {
        let mut random = SeededRandom::new(seed);
        let missing = OutPoint {
            txid: random.array32(),
            output_index: 0,
        };
        let changes = self.unit_changes(vec![missing], 1);
        let tag = self.next_tag();
        let refused = self.store().apply_block_at(&changes, tag);
        let expected = ApplyError::MissingCoin {
            outpoint: missing,
            transaction_position: 0,
        };
        self.expect_refusal(refused.map(|_| ()), &expected);
    }

    fn create_duplicate_coin(&mut self, seed: u64) {
        let existing = self.coins_to_spend(1, seed);
        let Some(duplicate) = existing.first().copied() else {
            return;
        };
        let height = self.tag.height + 1;
        let coin = self.maker.coin(height);
        let changes = BlockChanges {
            transactions: vec![TransactionChanges {
                spent: Vec::new(),
                created: vec![CoinCreation {
                    outpoint: duplicate,
                    coin,
                    rule: CreationRule::MustBeNew,
                }],
            }],
        };
        let tag = self.next_tag();
        let refused = self.store().apply_block_at(&changes, tag);
        let expected = ApplyError::DuplicateCoin {
            outpoint: duplicate,
            transaction_position: 0,
        };
        self.expect_refusal(refused.map(|_| ()), &expected);
    }

    /// A unit refused for consensus, exactly as `expected`; a storage failure under an
    /// armed fault is a crash.
    fn expect_refusal(&mut self, result: Result<(), ApplyError>, expected: &ApplyError) {
        match result {
            Err(ApplyError::Storage { description }) => {
                assert!(self.is_fault_armed, "the engine failed: {description}");
                self.recover_from_crash();
            }
            other => assert_eq!(other, Err(expected.clone())),
        }
    }

    fn undo_last_unit(&mut self) {
        let Some(unit) = self.last_unit.take() else {
            return;
        };
        let undone =
            self.store()
                .undo_block_at(&unit.changes, &unit.spent, unit.tag, unit.tag_before);
        if self.on_engine_result(undone).is_none() {
            return;
        }
        for transaction in &unit.changes.transactions {
            for creation in &transaction.created {
                self.model.remove(&creation.outpoint);
            }
        }
        for (outpoint, coin) in &unit.spent.spent {
            self.model.insert(*outpoint, coin.clone());
        }
        self.tag = unit.tag_before;
        self.sequence += 1;
    }

    /// Waits until the maintenance thread is idle, then checks the named files and the
    /// walk.
    fn wait_and_check_files(&mut self) {
        let waited = self.store().wait_for_maintenance();
        if self.on_engine_result(waited).is_none() {
            return;
        }
        assert_every_named_file_exists(self.directory.path());
        self.assert_walk_equals_model();
    }

    fn reopen(&mut self) {
        self.close();
        assert_every_named_file_exists(self.directory.path());
        self.is_fault_armed = false;
        self.open(FaultPlan::none());
        let reopened_sequence = self.store().last_commit().sequence;
        assert_eq!(reopened_sequence, self.sequence);
        self.assert_walk_equals_model();
    }

    fn arm_fault(&mut self, step: WriteStep, occurrence: u32) {
        self.close();
        assert_every_named_file_exists(self.directory.path());
        self.is_fault_armed = true;
        self.open(FaultPlan::stop_before(step, occurrence));
    }

    /// The end of a sequence: the engine idle or stopped, then reopened without fault.
    fn finish(&mut self) {
        if self.store.is_some() {
            let waited = self.store().wait_for_maintenance();
            self.on_engine_result(waited);
        }
        self.close();
        assert_every_named_file_exists(self.directory.path());
        self.is_fault_armed = false;
        self.open(FaultPlan::none());
        let reopened_sequence = self.store().last_commit().sequence;
        assert_eq!(reopened_sequence, self.sequence);
        self.assert_walk_equals_model();
    }
}

fn bulk_load(
    directory: &Path,
    coins: &BTreeMap<OutPoint, Coin>,
    tag: BlockTag,
    obfuscation: FileObfuscation,
) {
    let listed = as_list(coins);
    let options = PageStoreOptions {
        file_obfuscation: obfuscation,
        ..model_options(MaintenanceMode::Lockstep, FaultPlan::none())
    };
    let mut load = BulkLoad::create(directory, table_for(&listed), tag, options).unwrap();
    for (outpoint, coin) in listed {
        load.push(outpoint, coin).unwrap();
    }
    drop(load.finish().unwrap());
}

/// The durable manifest of `directory`, read back through the directory's key when it has one: byte
/// `i` of a file is combined with byte `i mod 8` of the key. Read here without the store's code, as
/// an independent check of the format.
fn read_durable_manifest(directory: &Path) -> Manifest {
    let mut manifest_bytes = std::fs::read(directory.join(MANIFEST_FILE_NAME)).unwrap();
    let key_path = directory.join(OBFUSCATION_KEY_FILE_NAME);
    if key_path.exists() {
        let key = std::fs::read(key_path).unwrap();
        assert_eq!(key.len(), OBFUSCATION_KEY_SIZE_BYTES);
        for (offset, byte) in manifest_bytes.iter_mut().enumerate() {
            *byte ^= key[offset % OBFUSCATION_KEY_SIZE_BYTES];
        }
    }
    decode_manifest(&manifest_bytes).unwrap()
}

/// Every file the durable manifest of `directory` names exists: its segments, its runs'
/// coin segments and deletion lists, its base journal and its current table. To be
/// called only while no maintenance thread can replace the manifest (idle or closed).
fn assert_every_named_file_exists(directory: &Path) {
    let manifest = read_durable_manifest(directory);
    let mut named = vec![
        format!("{:016x}.journal", manifest.journal_file_number),
        format!("{:016x}.table", manifest.table_file_number),
    ];
    for segment in &manifest.segments {
        named.push(format!("{:016x}.segment", segment.number.0));
        named.push(format!("{:016x}.table", segment.table_file_number));
    }
    for run in &manifest.runs {
        for segment in &run.coins {
            named.push(format!("{:016x}.segment", segment.number.0));
        }
        named.push(format!("{:016x}.deletions", run.deletions_number.0));
    }
    for name in named {
        assert!(
            directory.join(&name).exists(),
            "the durable manifest names {name}, which is gone"
        );
    }
}

/// Runs `operations` on a fresh engine against the model; what its maintenance did.
fn run_sequence(
    label: &str,
    maintenance: MaintenanceMode,
    operations: &[Operation],
) -> MaintenanceTotals {
    let seed = u64::try_from(operations.len()).unwrap() ^ MODEL_RNG_SEED;
    let mut run = ModelRun::start(label, maintenance, seed);
    for operation in operations {
        run.run(operation);
    }
    run.finish();
    run.close();
    run.totals
}

// ---------------------------------------------------------------------------------------
// The properties
// ---------------------------------------------------------------------------------------

proptest! {
    #![proptest_config(model_config())]

    /// Random units, invalid units, undos, flushes, waits and reopenings in lockstep: the
    /// engine's set is the model's after every step.
    #[test]
    fn passing_random_sequences_in_lockstep_keep_the_model_set(
        operations in sequence_strategy(false)
    ) {
        run_sequence("model-lockstep", MaintenanceMode::Lockstep, &operations);
    }

    /// The same in the background: merges of runs and rounds run while units apply, and
    /// every named file exists each time the thread is idle.
    #[test]
    fn derived_random_sequences_in_the_background_keep_the_model_set_and_named_files(
        operations in sequence_strategy(false)
    ) {
        run_sequence("model-background", MaintenanceMode::Background, &operations);
    }

    /// Crashes at random durable steps of either thread: the engine reopens on the last
    /// unit that returned, with the model's set, and its manifest names no missing file.
    #[test]
    fn inverse_random_crashes_reopen_on_the_last_unit_that_returned(
        operations in sequence_strategy(true)
    ) {
        run_sequence("model-crashes", MaintenanceMode::Background, &operations);
    }
}

/// Units and flushes of the long sequence: enough runs for merges among them and rounds.
const LONG_SEQUENCE_UNITS: u64 = 60;
/// The long sequence reopens the engine every this many units.
const LONG_SEQUENCE_REOPEN_EVERY: u64 = 20;

/// A long fixed sequence reaches every job of the runs policy (merges of runs, round
/// steps) and keeps the model's set through them: the random sequences above reach them
/// in a share of their cases only.
#[test]
fn passing_a_long_sequence_merges_runs_and_compacts_segments_and_keeps_the_model() {
    let mut operations = Vec::new();
    for position in 0..LONG_SEQUENCE_UNITS {
        let mode = if position % 2 == 0 {
            UnitMode::CacheWrite
        } else {
            UnitMode::Read
        };
        operations.push(Operation::Unit {
            mode,
            spend_count: MAX_SPENDS_PER_UNIT,
            creation_count: MAX_CREATIONS_PER_UNIT,
            seed: position,
        });
        operations.push(Operation::FlushYoungZone);
        if (position + 1) % LONG_SEQUENCE_REOPEN_EVERY == 0 {
            operations.push(Operation::WaitForMaintenance);
            operations.push(Operation::Reopen);
        }
    }

    let totals = run_sequence("model-long", MaintenanceMode::Background, &operations);

    assert!(totals.runs_merged > 0, "{totals:?}");
    assert!(totals.segments_compacted > 0, "{totals:?}");
}

// ---------------------------------------------------------------------------------------
// The maintenance thread parked before each of its durable steps
// ---------------------------------------------------------------------------------------

/// Whether a flush returns at once in the background: no frozen zone still being written,
/// and the runs below the engine's stop trigger (`store_runs.rs`, `RUNS_STOP_TRIGGER`,
/// and `runs_maintenance.rs`, `RUN_BYTES_STOP_DIVISOR`). A flush that waits while the
/// maintenance thread is held would wait for ever: the harness never sends one.
fn can_flush_without_waiting(store: &PageStore) -> bool {
    const RUNS_STOP_TRIGGER: usize = 36;
    const RUN_BYTES_STOP_DIVISOR: u64 = 5;
    let run_count = store.layer_counts().runs;
    let disk = store.disk_usage();
    let is_share_reached = disk.run_bytes >= disk.segment_bytes / RUN_BYTES_STOP_DIVISOR;
    !store.is_flush_in_progress() && run_count < RUNS_STOP_TRIGGER && !is_share_reached
}

/// Waits until the maintenance thread is held, or a flush would not wait, installing
/// its reports meanwhile; whether it is held.
fn wait_for_hold_or_room(run: &mut ModelRun, hold: &FaultPlan) -> bool {
    let started = Instant::now();
    while started.elapsed() < HOLD_WAIT_LIMIT {
        if hold.is_holding() {
            return true;
        }
        run.store().maintain().unwrap();
        if can_flush_without_waiting(run.store()) {
            return false;
        }
        std::thread::sleep(HOLD_POLL_INTERVAL);
    }
    hold.is_holding()
}

/// Applies units and flushes until the maintenance thread is held, or the limit; whether
/// it is. A flush is sent only when it cannot wait: a flush that waits for a held thread
/// would wait for ever, and so would a cache's write, which waits for its run to be named.
fn drive_until_held(run: &mut ModelRun, hold: &FaultPlan) -> bool {
    for position in 0..MAX_UNITS_TO_REACH_A_HOLD {
        run.run(&Operation::Unit {
            mode: UnitMode::Read,
            spend_count: MAX_SPENDS_PER_UNIT,
            creation_count: MAX_CREATIONS_PER_UNIT,
            seed: u64::try_from(position).unwrap(),
        });
        if wait_for_hold_or_room(run, hold) {
            return true;
        }
        run.run(&Operation::FlushYoungZone);
    }
    wait_for_hold_or_room(run, hold) && hold.is_holding()
}

/// While the maintenance thread waits before `step`, the block's thread applies units
/// (read: a cache's write waits for its run to be named), looks every coin of the model
/// up and walks the set; then the thread goes on, and the set, the named files and a
/// reopening agree with the model.
fn check_work_while_held(step: WriteStep, occurrence: u32) -> bool {
    let label = format!("model-held-{step:?}-{occurrence}");
    let mut run = ModelRun::start(&label, MaintenanceMode::Background, MODEL_RNG_SEED);
    run.close();
    let hold = FaultPlan::hold_before(step, occurrence);
    run.open(hold.clone());
    let was_held = drive_until_held(&mut run, &hold);
    for position in 0..UNITS_WHILE_HELD {
        let seed = u64::try_from(position).unwrap() ^ MODEL_RNG_SEED;
        run.run(&Operation::Unit {
            mode: UnitMode::Read,
            spend_count: MAX_SPENDS_PER_UNIT,
            creation_count: MAX_CREATIONS_PER_UNIT,
            seed,
        });
    }
    let expected: Vec<(OutPoint, Coin)> = as_list(&run.model);
    for (outpoint, coin) in &expected {
        let found = run.store().coin(outpoint).unwrap();
        assert_eq!(found.as_ref(), Some(coin), "{step:?} #{occurrence}");
    }
    run.assert_walk_equals_model();
    hold.release();
    run.run(&Operation::WaitForMaintenance);
    run.run(&Operation::Reopen);
    was_held
}

/// The deterministic interleavings: the maintenance thread parked before each of its
/// durable steps, at its first occurrences, while the block's thread works.
#[test]
fn derived_block_thread_work_while_maintenance_is_parked_at_each_step_keeps_the_model() {
    let mut held_count = 0;
    for step in MAINTENANCE_STEPS {
        for occurrence in 1..=MAX_STEP_OCCURRENCE {
            if check_work_while_held(step, occurrence) {
                held_count += 1;
            }
        }
    }
    let planned = MAINTENANCE_STEPS.len() * usize::try_from(MAX_STEP_OCCURRENCE).unwrap();
    assert!(held_count * 2 >= planned, "held {held_count} of {planned}");
}

// ---------------------------------------------------------------------------------------
// Neutral and breaking steps
// ---------------------------------------------------------------------------------------

/// The names and sizes of every file of `directory`, sorted.
fn directory_listing(directory: &Path) -> Vec<(String, u64)> {
    let mut listing = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        listing.push((name, size_of_file(&entry.path())));
    }
    listing.sort();
    listing
}

/// Steps with nothing to do change no file and no coin: a flush of an empty young zone,
/// a wait on an idle thread, and a reopening of an idle engine.
#[test]
fn neutral_steps_with_nothing_to_do_change_no_file_and_no_coin() {
    let mut run = ModelRun::start("model-neutral", MaintenanceMode::Background, MODEL_RNG_SEED);
    run.run(&Operation::Unit {
        mode: UnitMode::Read,
        spend_count: MAX_SPENDS_PER_UNIT,
        creation_count: MAX_CREATIONS_PER_UNIT,
        seed: MODEL_RNG_SEED,
    });
    run.run(&Operation::FlushYoungZone);
    run.run(&Operation::WaitForMaintenance);
    let before = directory_listing(run.directory.path());

    run.run(&Operation::FlushYoungZone);
    run.run(&Operation::WaitForMaintenance);
    run.run(&Operation::Reopen);
    run.run(&Operation::WaitForMaintenance);

    assert_eq!(directory_listing(run.directory.path()), before);
    run.assert_walk_equals_model();
}

/// Refused units leave the set and every file as they were, flushed runs and all.
#[test]
fn breaking_refused_units_leave_the_set_and_the_files_as_they_were() {
    let mut run = ModelRun::start(
        "model-breaking",
        MaintenanceMode::Background,
        MODEL_RNG_SEED,
    );
    for position in 0..4_u64 {
        run.run(&Operation::Unit {
            mode: UnitMode::CacheWrite,
            spend_count: MAX_SPENDS_PER_UNIT,
            creation_count: MAX_CREATIONS_PER_UNIT,
            seed: position,
        });
        run.run(&Operation::FlushYoungZone);
    }
    run.run(&Operation::WaitForMaintenance);
    let before = directory_listing(run.directory.path());
    let sequence_before = run.sequence;

    run.run(&Operation::SpendMissingCoin { seed: 1 });
    run.run(&Operation::CreateDuplicateCoin { seed: 2 });
    run.run(&Operation::WaitForMaintenance);

    assert_eq!(directory_listing(run.directory.path()), before);
    assert_eq!(run.store().last_commit().sequence, sequence_before);
    run.assert_walk_equals_model();
}

// ---------------------------------------------------------------------------------------
// No script or txid in clear
// ---------------------------------------------------------------------------------------

/// The files of `directory` that hold stored content in clear, with how many windows each.
fn files_holding_content(directory: &Path, content: &StoredContent) -> Vec<(String, usize)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let bytes = read_engine_file(&entry.path()).unwrap();
        let mut held = HashSet::new();
        for window in bytes.windows(SIGNATURE_BYTES) {
            let window: [u8; SIGNATURE_BYTES] = window.try_into().unwrap();
            if content.signatures.contains(&window) {
                held.insert(window);
            }
        }
        if !held.is_empty() {
            let name = entry.file_name().to_string_lossy().into_owned();
            found.push((name, held.len()));
        }
    }
    found.sort();
    found
}

/// The maintenance steps the scan parks the thread before, with the files of a step in
/// progress on the disk: outputs written but not yet named, then old and new files side
/// by side.
const SCAN_HOLDS: [(WriteStep, u32); 2] = [
    (WriteStep::ManifestWrite, 3),
    (WriteStep::ObsoleteFileDeletion, 4),
];

/// The content found in clear in `run`'s directory: at its start, at each of
/// [`SCAN_HOLDS`] with the maintenance thread parked there, and once it is idle again;
/// the steps it was parked at.
fn scan_through_the_steps(run: &mut ModelRun) -> (Vec<(String, usize)>, Vec<WriteStep>) {
    let mut found = files_holding_content(run.directory.path(), &run.content);
    let mut steps_held = Vec::new();
    for (step, occurrence) in SCAN_HOLDS {
        run.close();
        let hold = FaultPlan::hold_before(step, occurrence);
        run.open(hold.clone());
        if drive_until_held(run, &hold) {
            steps_held.push(step);
        }
        found.extend(files_holding_content(run.directory.path(), &run.content));
        hold.release();
        run.run(&Operation::WaitForMaintenance);
    }
    found.extend(files_holding_content(run.directory.path(), &run.content));
    (found, steps_held)
}

/// No file of the store holds a script or a txid in clear, at any moment: after the bulk load, with
/// runs and a frozen zone, with the maintenance thread parked in the middle of its steps (files
/// written and not yet named, `MANIFEST.partial`, old files not yet deleted), and after merges and
/// rounds. An antivirus quarantines a live segment for the byte pattern of an old virus in a clear
/// script.
#[test]
fn derived_no_engine_file_holds_a_script_or_a_txid_in_clear() {
    let mut run = ModelRun::start("model-clear", MaintenanceMode::Background, MODEL_RNG_SEED);

    let (found, steps_held) = scan_through_the_steps(&mut run);

    assert_eq!(steps_held.len(), SCAN_HOLDS.len(), "held: {steps_held:?}");
    assert!(
        found.is_empty(),
        "files holding content in clear: {found:?}"
    );
}

/// The other side: the same scan finds the scripts and txids of a directory written in
/// clear in every kind of file that holds them, so that its silence above means something.
#[test]
fn inverse_the_scan_finds_the_content_of_a_directory_in_clear() {
    let mut run = ModelRun::start_with(
        "model-clear-directory",
        MaintenanceMode::Background,
        MODEL_RNG_SEED,
        FileObfuscation::Clear,
    );

    let (found, steps_held) = scan_through_the_steps(&mut run);

    let mut kinds: Vec<String> = Vec::new();
    for (name, _) in &found {
        let kind = name.rsplit('.').next().unwrap().to_owned();
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    kinds.sort();
    assert_eq!(steps_held.len(), SCAN_HOLDS.len(), "held: {steps_held:?}");
    assert_eq!(kinds, ["deletions", "journal", "segment", "table"]);
}
