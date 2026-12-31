// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Every file of the store is masked by its directory's key: no stored script is ever written in
//! clear, at any step of a flush, a merge, a round or a recovery; the state reads back through
//! the key; a directory written in clear opens and stays in clear; a key file that is damaged or
//! gone is refused at the opening.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use bitcoin2050_utxo_store::error::{KeyFileError, ManifestError};
use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{
    EngineError, FileObfuscation, MaintenanceMode, PageStore, PageStoreOptions, YoungZonePolicy,
};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, directory_bytes, load_engine,
    read_engine_file, small_options, walk,
};

/// The key's file, beside the files it obfuscates (`src/engine/obfuscation.rs`).
const KEY_FILE_NAME: &str = "OBFUSCATION";
/// Bytes of the key.
const KEY_SIZE_BYTES: usize = 8;
/// Bytes of a piece of script looked for in the files: 16 bytes of a script's hash never
/// appear by chance in other bytes.
const SCRIPT_WINDOW_BYTES: usize = 16;
/// A set large enough that the newest runs are merged among themselves before a round.
const MERGING_INITIAL_COINS: usize = 20_000;
/// A small set: every flush leads to a round, and rounds write merge records under the
/// default policy.
const SMALL_INITIAL_COINS: usize = 800;
/// Blocks between two waits for the default policy's round in progress, so that rounds
/// keep coming (as `maintenance_crash.rs` does).
const BLOCKS_BETWEEN_WAITS: usize = 3;
/// Blocks applied before a state is reopened or damaged.
const CHAIN_BLOCKS: usize = 12;
/// After `CHAIN_BLOCKS` runs, enough others for them to be merged whatever their sizes: that comes at
/// twenty.
const BLOCKS_UNTIL_A_MERGE: usize = 8;
/// Blocks of the run scanned without a pause: enough for merges of runs and rounds.
const SCANNED_RUN_BLOCKS: usize = 40;
/// Scans of the run scanned without a pause, at the least: moments spread over its
/// merges and rounds.
const MINIMUM_SCANS: usize = 20;
/// How often the scanning thread looks at the engine's directory.
const SCAN_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Engines held before each of their durable steps in turn, one engine per occurrence.
struct HeldSweep {
    policy: YoungZonePolicy,
    initial_coins: usize,
    block_count: usize,
    /// The steps held, with how many occurrences of each, from the first.
    holds: &'static [(WriteStep, u32)],
}

/// The runs policy, on a set large enough that the newest runs are merged among themselves: the
/// later occurrences fall inside merges and rounds.
const RUNS_POLICY_SWEEP: HeldSweep = HeldSweep {
    policy: YoungZonePolicy::SortedRuns,
    initial_coins: MERGING_INITIAL_COINS,
    block_count: 16,
    holds: &[
        (WriteStep::JournalAppend, 2),
        (WriteStep::JournalRotation, 2),
        (WriteStep::SegmentWrite, 6),
        (WriteStep::DeletionListWrite, 6),
        (WriteStep::CheckpointJournalWrite, 2),
        (WriteStep::ManifestWrite, 4),
        (WriteStep::ManifestRename, 4),
        (WriteStep::ObsoleteFileDeletion, 3),
    ],
};

/// The default policy's rounds: the merge records of the journal, the segments they
/// name, and the new base.
const DEFAULT_POLICY_SWEEP: HeldSweep = HeldSweep {
    policy: YoungZonePolicy::AgeInMemory,
    initial_coins: SMALL_INITIAL_COINS,
    block_count: 40,
    holds: &[
        (WriteStep::JournalRotation, 2),
        (WriteStep::SegmentWrite, 4),
        (WriteStep::MergeRecordAppend, 2),
        (WriteStep::MergeRecordSync, 2),
        (WriteStep::CheckpointJournalWrite, 2),
        (WriteStep::ManifestRename, 2),
    ],
};

/// The pieces of every script the chain ever stores.
struct ScriptWindows(HashSet<[u8; SCRIPT_WINDOW_BYTES]>);

impl ScriptWindows {
    /// The windows of every script of the set before the chain and after each block.
    fn of_chain(initial_coins: usize, block_count: usize) -> ScriptWindows {
        let mut generator = ChainGenerator::new(ENGINE_SEED, initial_coins);
        let mut scripts: HashSet<Vec<u8>> = HashSet::new();
        for (_, coin) in generator.initial_coins() {
            scripts.insert(coin.script_pubkey.into());
        }
        for _ in 0..block_count {
            generator.next_block();
            for coin in generator.sorted_set.values() {
                scripts.insert(coin.script_pubkey.to_vec());
            }
        }
        let mut windows = HashSet::new();
        for script in &scripts {
            for window in script.windows(SCRIPT_WINDOW_BYTES) {
                windows.insert(<[u8; SCRIPT_WINDOW_BYTES]>::try_from(window).unwrap());
            }
        }
        ScriptWindows(windows)
    }

    fn appear_in(&self, bytes: &[u8]) -> bool {
        bytes.windows(SCRIPT_WINDOW_BYTES).any(|window| {
            let window = <[u8; SCRIPT_WINDOW_BYTES]>::try_from(window).unwrap();
            self.0.contains(&window)
        })
    }
}

/// What a look at every file of a directory found.
#[derive(Debug, Default)]
struct DirectoryScan {
    files_read: usize,
    files_with_a_script: Vec<PathBuf>,
}

/// Reads every file of `directory`, as `transform` turns its bytes, and lists those that
/// hold a piece of a script; a file deleted while the engine runs is passed over.
fn scan_directory(
    directory: &Path,
    windows: &ScriptWindows,
    transform: impl Fn(Vec<u8>) -> Vec<u8>,
) -> DirectoryScan {
    let mut scan = DirectoryScan::default();
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let read = read_engine_file(&path);
        if let Err(error) = &read
            && error.kind() == io::ErrorKind::NotFound
        {
            continue;
        }
        scan.files_read += 1;
        if windows.appear_in(&transform(read.unwrap())) {
            scan.files_with_a_script.push(path);
        }
    }
    scan
}

/// The bytes of a file as they are on disk.
fn as_written(bytes: Vec<u8>) -> Vec<u8> {
    bytes
}

/// The bytes of a file combined by exclusive or with `key` from its first byte, written without the
/// code of the store.
fn xored_with(key: &[u8], mut bytes: Vec<u8>) -> Vec<u8> {
    for (position, byte) in bytes.iter_mut().enumerate() {
        *byte ^= key[position % key.len()];
    }
    bytes
}

/// Lets the engine go on when dropped, a failed scan included: it would otherwise wait for ever.
struct LetGo(FaultPlan);

impl Drop for LetGo {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// Scans `directory` as soon as `hold` holds its step, then lets the step go; `None` when
/// the engine finished without reaching it.
fn scan_when_held(
    directory: PathBuf,
    hold: FaultPlan,
    windows: Arc<ScriptWindows>,
    is_finished: Arc<AtomicBool>,
) -> JoinHandle<Option<DirectoryScan>> {
    std::thread::spawn(move || {
        loop {
            if hold.is_holding() {
                let _let_go = LetGo(hold);
                return Some(scan_directory(&directory, &windows, as_written));
            }
            if is_finished.load(Ordering::Acquire) {
                return None;
            }
            std::thread::sleep(SCAN_POLL_INTERVAL);
        }
    })
}

/// Scans `directory` again and again until `is_finished`: how many scans were made, and
/// every file found holding a piece of a script. Each scan is counted in `scans_made` once over.
fn scan_until_finished(
    directory: PathBuf,
    windows: Arc<ScriptWindows>,
    is_finished: Arc<AtomicBool>,
    scans_made: Arc<AtomicUsize>,
) -> JoinHandle<(usize, Vec<PathBuf>)> {
    std::thread::spawn(move || {
        let mut scans = 0;
        let mut files_with_a_script = Vec::new();
        while !is_finished.load(Ordering::Acquire) {
            let scan = scan_directory(&directory, &windows, as_written);
            scans += 1;
            files_with_a_script.extend(scan.files_with_a_script);
            scans_made.store(scans, Ordering::Release);
            std::thread::sleep(SCAN_POLL_INTERVAL);
        }
        (scans, files_with_a_script)
    })
}

fn options_with(policy: YoungZonePolicy, maintenance: MaintenanceMode) -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: policy,
        maintenance,
        ..small_options()
    }
}

fn obfuscated_load_options() -> PageStoreOptions {
    PageStoreOptions {
        file_obfuscation: FileObfuscation::RandomKey,
        ..small_options()
    }
}

/// Applies `block_count` blocks: under the runs policy, a flush after each; under the
/// default policy, a wait for the round in progress every few blocks.
fn apply_blocks(
    store: &mut PageStore,
    generator: &mut ChainGenerator,
    block_count: usize,
    policy: YoungZonePolicy,
) {
    for position in 1..=block_count {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        match policy {
            YoungZonePolicy::SortedRuns => store.flush_young_zone().unwrap(),
            YoungZonePolicy::AgeInMemory => {
                if position % BLOCKS_BETWEEN_WAITS == 0 {
                    store.wait_for_maintenance().unwrap();
                }
            }
        }
    }
}

/// One held run of a sweep: the engine held before `step`'s `occurrence`-th time, every
/// file scanned there, then the run finished and scanned again.
struct HeldRun<'sweep> {
    sweep: &'sweep HeldSweep,
    step: WriteStep,
    occurrence: u32,
}

impl HeldRun<'_> {
    /// The scan at the held step and the scan once the maintenance is done.
    fn scans(&self, windows: &Arc<ScriptWindows>) -> (Option<DirectoryScan>, DirectoryScan) {
        let directory = TestDirectory::new("obfuscation-held");
        let mut generator = ChainGenerator::new(ENGINE_SEED, self.sweep.initial_coins);
        drop(load_engine(
            directory.path(),
            &generator,
            obfuscated_load_options(),
        ));
        let hold = FaultPlan::hold_before(self.step, self.occurrence);
        let is_finished = Arc::new(AtomicBool::new(false));
        let scanner = scan_when_held(
            directory.path().to_path_buf(),
            hold.clone(),
            Arc::clone(windows),
            Arc::clone(&is_finished),
        );
        let options = PageStoreOptions {
            faults: hold,
            ..options_with(self.sweep.policy, MaintenanceMode::Background)
        };
        let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
        apply_blocks(
            &mut store,
            &mut generator,
            self.sweep.block_count,
            self.sweep.policy,
        );
        store.wait_for_maintenance().unwrap();
        is_finished.store(true, Ordering::Release);
        let held_scan = scanner.join().unwrap();
        let final_scan = scan_directory(directory.path(), windows, as_written);
        (held_scan, final_scan)
    }
}

/// Holds each step of `sweep` in turn; every file, at the held step and at the end, holds
/// no piece of a script.
fn check_no_script_in_clear_at_each_held_step(sweep: &HeldSweep) {
    let windows = Arc::new(ScriptWindows::of_chain(
        sweep.initial_coins,
        sweep.block_count,
    ));
    for (step, occurrences) in sweep.holds {
        for occurrence in 1..=*occurrences {
            let case = format!("{:?} {step:?} #{occurrence}", sweep.policy);
            let held_run = HeldRun {
                sweep,
                step: *step,
                occurrence,
            };
            let (held_scan, final_scan) = held_run.scans(&windows);
            assert!(held_scan.is_some(), "{case}: never reached");
            let held_scan = held_scan.unwrap();
            assert!(held_scan.files_read > 0, "{case}");
            assert_eq!(
                held_scan.files_with_a_script,
                Vec::<PathBuf>::new(),
                "{case}"
            );
            assert_eq!(
                final_scan.files_with_a_script,
                Vec::<PathBuf>::new(),
                "{case}"
            );
        }
    }
}

/// The runs policy: flushes, merges of the newest runs and rounds in the background, each held
/// before each of its durable steps, temporary files included (the manifest written beside the old
/// one, an output half written, a run before its name).
#[test]
fn derived_no_engine_file_holds_a_script_in_clear_at_any_held_step_of_the_runs_policy() {
    check_no_script_in_clear_at_each_held_step(&RUNS_POLICY_SWEEP);
}

/// The default policy's rounds: the merge records of the journal, the segments they name
/// and the new base.
#[test]
fn derived_no_engine_file_holds_a_script_in_clear_at_any_held_step_of_a_round() {
    check_no_script_in_clear_at_each_held_step(&DEFAULT_POLICY_SWEEP);
}

/// Between the held steps: the directory read again and again while the runs policy
/// flushes, merges runs and compacts in the background, so that files are caught half
/// written in the middle of merges and rounds.
#[test]
fn derived_no_engine_file_holds_a_script_in_clear_while_merges_and_rounds_write() {
    let directory = TestDirectory::new("obfuscation-scanned");
    let windows = Arc::new(ScriptWindows::of_chain(
        MERGING_INITIAL_COINS,
        SCANNED_RUN_BLOCKS,
    ));
    let mut generator = ChainGenerator::new(ENGINE_SEED, MERGING_INITIAL_COINS);
    drop(load_engine(
        directory.path(),
        &generator,
        obfuscated_load_options(),
    ));
    let is_finished = Arc::new(AtomicBool::new(false));
    let scans_made = Arc::new(AtomicUsize::new(0));
    let scanner = scan_until_finished(
        directory.path().to_path_buf(),
        Arc::clone(&windows),
        Arc::clone(&is_finished),
        Arc::clone(&scans_made),
    );
    let options = options_with(YoungZonePolicy::SortedRuns, MaintenanceMode::Background);
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();

    for block_count in 1..=SCANNED_RUN_BLOCKS {
        apply_blocks(&mut store, &mut generator, 1, YoungZonePolicy::SortedRuns);
        // A fast disk writes the blocks before a slow processor has read the directory: the scans
        // keep up, while the background goes on writing.
        let scans_due = block_count * MINIMUM_SCANS / SCANNED_RUN_BLOCKS;
        while scans_made.load(Ordering::Acquire) < scans_due && !scanner.is_finished() {
            std::thread::sleep(SCAN_POLL_INTERVAL);
        }
    }
    store.wait_for_maintenance().unwrap();
    is_finished.store(true, Ordering::Release);
    let (scans, files_with_a_script) = scanner.join().unwrap();

    let statistics = store.statistics();
    assert!(statistics.runs_merged > 0, "no merge of runs");
    assert!(statistics.segments_compacted > 0, "no round");
    assert!(scans >= MINIMUM_SCANS, "{scans} scans");
    assert_eq!(files_with_a_script, Vec::<PathBuf>::new());
}

/// An engine of `initial_coins` loaded as `load_options` says, then `CHAIN_BLOCKS`
/// blocks applied under the runs policy; the generator stands after them.
fn engine_after_blocks(
    directory: &Path,
    initial_coins: usize,
    load_options: PageStoreOptions,
) -> (PageStore, ChainGenerator) {
    let mut generator = ChainGenerator::new(ENGINE_SEED, initial_coins);
    drop(load_engine(directory, &generator, load_options));
    let options = options_with(YoungZonePolicy::SortedRuns, MaintenanceMode::Background);
    let (mut store, _) = PageStore::open(directory, options).unwrap();
    apply_blocks(
        &mut store,
        &mut generator,
        CHAIN_BLOCKS,
        YoungZonePolicy::SortedRuns,
    );
    store.wait_for_maintenance().unwrap();
    (store, generator)
}

fn key_of(directory: &Path) -> Vec<u8> {
    fs::read(directory.join(KEY_FILE_NAME)).unwrap()
}

#[test]
fn passing_a_new_engine_obfuscates_with_a_key_of_its_own() {
    let first = TestDirectory::new("obfuscation-first-key");
    let second = TestDirectory::new("obfuscation-second-key");
    let generator = ChainGenerator::new(ENGINE_SEED, SMALL_INITIAL_COINS);

    drop(load_engine(
        first.path(),
        &generator,
        obfuscated_load_options(),
    ));
    drop(load_engine(
        second.path(),
        &generator,
        obfuscated_load_options(),
    ));

    let (reopened, _) = PageStore::open(first.path(), small_options()).unwrap();
    assert!(reopened.is_obfuscated());
    let first_key = key_of(first.path());
    assert_eq!(first_key.len(), KEY_SIZE_BYTES);
    assert_ne!(first_key, vec![0; KEY_SIZE_BYTES]);
    assert_ne!(first_key, key_of(second.path()));
}

/// The files that merges and rounds replaced so far.
fn files_rewritten(store: &PageStore) -> u64 {
    let statistics = store.statistics();
    statistics.runs_merged + statistics.segments_compacted
}

#[test]
fn inverse_an_obfuscated_state_reopens_equal_to_the_reference() {
    let directory = TestDirectory::new("obfuscation-reopen");
    let (mut store, mut generator) = engine_after_blocks(
        directory.path(),
        MERGING_INITIAL_COINS,
        obfuscated_load_options(),
    );
    // A merge is due or not by the runs that wait when the maintenance thread looks at them: blocks
    // written faster than it looks may leave none due. More blocks come until one was made.
    let mut blocks_left = BLOCKS_UNTIL_A_MERGE;
    while files_rewritten(&store) == 0 && blocks_left > 0 {
        apply_blocks(&mut store, &mut generator, 1, YoungZonePolicy::SortedRuns);
        store.wait_for_maintenance().unwrap();
        blocks_left -= 1;
    }
    let merges_and_compactions = files_rewritten(&store);
    drop(store);

    let options = options_with(YoungZonePolicy::SortedRuns, MaintenanceMode::Lockstep);
    let (reopened, _) = PageStore::open(directory.path(), options).unwrap();

    assert!(merges_and_compactions > 0, "no file was rewritten");
    assert_eq!(walk(&reopened), as_list(&generator.sorted_set));
}

/// Anyone with the key reads the files back: the scan that finds nothing on disk finds the scripts
/// once the files are combined with the key again.
#[test]
fn inverse_the_files_xored_with_their_key_hold_the_scripts() {
    let directory = TestDirectory::new("obfuscation-xored");
    let (store, _) = engine_after_blocks(
        directory.path(),
        SMALL_INITIAL_COINS,
        obfuscated_load_options(),
    );
    drop(store);
    let windows = ScriptWindows::of_chain(SMALL_INITIAL_COINS, CHAIN_BLOCKS);
    let key = key_of(directory.path());

    let on_disk = scan_directory(directory.path(), &windows, as_written);
    let read_back = scan_directory(directory.path(), &windows, |bytes| xored_with(&key, bytes));

    assert_eq!(on_disk.files_with_a_script, Vec::<PathBuf>::new());
    assert_ne!(read_back.files_with_a_script, Vec::<PathBuf>::new());
}

/// The names of the files of `directory`.
fn file_names(directory: &Path) -> HashSet<PathBuf> {
    let mut names = HashSet::new();
    for entry in fs::read_dir(directory).unwrap() {
        names.insert(entry.unwrap().path());
    }
    names
}

/// A directory written in clear opens under the default options and stays in clear, never half
/// masked: the files the reopened store writes hold their scripts in clear, which also shows that
/// the scan finds a script written in clear.
#[test]
fn neutral_a_directory_written_in_clear_opens_and_stays_in_clear() {
    let directory = TestDirectory::new("obfuscation-clear-upgrade");
    let total_blocks = 2 * CHAIN_BLOCKS;
    let windows = ScriptWindows::of_chain(SMALL_INITIAL_COINS, total_blocks);
    let (store, mut generator) =
        engine_after_blocks(directory.path(), SMALL_INITIAL_COINS, small_options());
    drop(store);
    let files_before = file_names(directory.path());
    let default_options = PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        ..PageStoreOptions::default()
    };

    let (mut reopened, _) = PageStore::open(directory.path(), default_options).unwrap();
    apply_blocks(
        &mut reopened,
        &mut generator,
        CHAIN_BLOCKS,
        YoungZonePolicy::SortedRuns,
    );
    reopened.wait_for_maintenance().unwrap();

    assert!(!directory.path().join(KEY_FILE_NAME).exists());
    assert!(!reopened.is_obfuscated());
    assert_eq!(walk(&reopened), as_list(&generator.sorted_set));
    let scan = scan_directory(directory.path(), &windows, as_written);
    let written_after: Vec<&PathBuf> = scan
        .files_with_a_script
        .iter()
        .filter(|path| !files_before.contains(*path))
        .collect();
    assert!(!written_after.is_empty(), "{:?}", scan.files_with_a_script);
}

#[test]
fn breaking_a_key_file_of_the_wrong_size_is_refused_at_the_opening() {
    let directory = TestDirectory::new("obfuscation-short-key");
    let (store, _) = engine_after_blocks(
        directory.path(),
        SMALL_INITIAL_COINS,
        obfuscated_load_options(),
    );
    drop(store);
    let key = key_of(directory.path());
    fs::write(
        directory.path().join(KEY_FILE_NAME),
        &key[..KEY_SIZE_BYTES - 1],
    )
    .unwrap();

    let reopened = PageStore::open(directory.path(), small_options());

    assert_eq!(
        reopened.err(),
        Some(EngineError::ObfuscationKey(KeyFileError::WrongLength {
            path: directory.path().join(KEY_FILE_NAME),
            found_bytes: KEY_SIZE_BYTES - 1,
        }))
    );
}

/// Without its key, a masked directory is refused as a lost key, not as a damaged manifest, and
/// never opened on garbage.
#[test]
fn breaking_an_obfuscated_state_without_its_key_is_refused_at_the_opening() {
    let directory = TestDirectory::new("obfuscation-lost-key");
    let (store, _) = engine_after_blocks(
        directory.path(),
        SMALL_INITIAL_COINS,
        obfuscated_load_options(),
    );
    drop(store);
    fs::remove_file(directory.path().join(KEY_FILE_NAME)).unwrap();

    let reopened = PageStore::open(directory.path(), small_options());

    assert_eq!(
        reopened.err(),
        Some(EngineError::ObfuscationKeyMissing {
            path: directory.path().join(KEY_FILE_NAME)
        })
    );
}

/// A manifest in clear whose magic is damaged is not taken for a lost key: no key read
/// from its first bytes makes its checksum match.
#[test]
fn neutral_a_damaged_manifest_in_clear_is_not_taken_for_a_lost_key() {
    let directory = TestDirectory::new("obfuscation-damaged-clear");
    let (store, _) = engine_after_blocks(directory.path(), SMALL_INITIAL_COINS, small_options());
    drop(store);
    let manifest_path = directory.path().join("MANIFEST");
    let mut manifest = fs::read(&manifest_path).unwrap();
    manifest[0] ^= 0xff;
    fs::write(&manifest_path, &manifest).unwrap();

    let reopened = PageStore::open(directory.path(), small_options());

    assert_eq!(
        reopened.err(),
        Some(EngineError::Manifest(ManifestError::BadMagic))
    );
}

/// A fault in the middle of a flush, then a recovery that deletes every file the durable
/// state does not name: the key is named, kept, and unchanged.
#[test]
fn neutral_a_recovery_after_a_fault_keeps_the_key() {
    let directory = TestDirectory::new("obfuscation-recovery-key");
    let mut generator = ChainGenerator::new(ENGINE_SEED, SMALL_INITIAL_COINS);
    drop(load_engine(
        directory.path(),
        &generator,
        obfuscated_load_options(),
    ));
    let key_before = key_of(directory.path());
    let faulty_options = PageStoreOptions {
        faults: FaultPlan::stop_before(WriteStep::ManifestWrite, 1),
        ..options_with(YoungZonePolicy::SortedRuns, MaintenanceMode::Lockstep)
    };
    let (mut store, _) = PageStore::open(directory.path(), faulty_options).unwrap();
    let (changes, tag, _) = generator.next_block();
    store.apply_block_at(&changes, tag).unwrap();
    assert_eq!(
        store.flush_young_zone(),
        Err(EngineError::InjectedFault {
            step: WriteStep::ManifestWrite
        })
    );
    drop(store);

    let options = options_with(YoungZonePolicy::SortedRuns, MaintenanceMode::Lockstep);
    let (reopened, report) = PageStore::open(directory.path(), options).unwrap();

    assert!(!report.deleted_files.is_empty(), "the flush left no file");
    assert_eq!(key_of(directory.path()), key_before);
    assert_eq!(walk(&reopened), as_list(&generator.sorted_set));
}

#[test]
fn derived_disk_usage_counts_the_key_file() {
    let directory = TestDirectory::new("obfuscation-usage");
    let (store, _) = engine_after_blocks(
        directory.path(),
        SMALL_INITIAL_COINS,
        obfuscated_load_options(),
    );

    let usage = store.disk_usage();

    assert_eq!(usage.key_bytes, KEY_SIZE_BYTES as u64);
    assert_eq!(usage.total_bytes(), directory_bytes(directory.path()));
}
