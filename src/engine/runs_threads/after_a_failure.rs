// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A job that fails once its manifest is in place, some of the files before it deleted, while another job waits
//! for the lock to name what it wrote: the store must open again, with every coin.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of the tests: a failure is the test failure, with its location"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::panic::resume_unwind;
use std::path::PathBuf;
use std::time::Instant;

use super::*;
use crate::engine::bulk_load::BulkLoad;
use crate::engine::deletion_list::deletion_list_file_name;
use crate::engine::fault::FaultPlan;
use crate::engine::files::{read_manifest, table_file_name};
use crate::engine::journal_file::{ChainFiles, journal_file_name};
use crate::engine::journal_format::{BlockTag, UnitCommit};
use crate::engine::options::{PageStoreOptions, YoungZonePolicy};
use crate::engine::run_source::{RunCounts, RunSource};
use crate::engine::runs_maintenance::tests::settings;
use crate::engine::segment_file::segment_file_name;
use crate::engine::store::PageStore;
use crate::engine::txid_filter::TxidFilterBuilder;
use crate::script_table::ScriptTable;

const LOADED_COINS: u32 = 4_000;
const BASE_HEIGHT: u32 = 1_000_000;
/// Far above every file of these stores: the set has one segment, which one step of a round replaces.
const ONE_SEGMENT_BYTES: u64 = 1 << 20;
/// Worth more than a tenth of the segment: a round takes them in.
const COINS_OF_A_LARGE_RUN: u32 = LOADED_COINS / 4;
/// Four such runs are merged among themselves.
const COINS_OF_A_SMALL_RUN: u32 = 10;
const SMALL_RUNS: u32 = 4;
const LONGEST_WAIT: Duration = Duration::from_secs(30);

/// The job that fails, or the one beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Job {
    RoundStep,
    MergeOfRuns,
    Run,
}

/// Each job that deletes files, and one that may be waiting to name its own meanwhile.
const FAILING_AND_BESIDE: [(Job, Job); 4] = [
    (Job::RoundStep, Job::Run),
    (Job::MergeOfRuns, Job::Run),
    (Job::Run, Job::RoundStep),
    (Job::Run, Job::MergeOfRuns),
];

/// New coins, and no deletion.
struct CoinsOfARun(Vec<(OutPoint, Coin)>);

impl RunSource for CoinsOfARun {
    fn for_each_coin<'source>(
        &'source self,
        visit: &mut dyn FnMut(&'source OutPoint, &'source Coin),
    ) {
        for (outpoint, coin) in &self.0 {
            visit(outpoint, coin);
        }
    }

    fn for_each_deletion<'source>(&'source self, _visit: &mut dyn FnMut(&'source OutPoint)) {}

    fn counts(&self) -> RunCounts {
        RunCounts {
            coins: u64::try_from(self.0.len()).unwrap(),
            deletions: 0,
        }
    }
}

/// Files written, that no manifest names yet.
enum Written {
    ByAThreadThatCompacts(WrittenJob),
    ByTheThreadThatWrites(Box<FilesOfARun>, FlushOrder),
}

fn coin_numbered(number: u32) -> (OutPoint, Coin) {
    let outpoint = OutPoint {
        // Spread over the keys, and never twice the same.
        txid: std::array::from_fn(|position| {
            number.wrapping_mul(0x9e37_79b1).to_be_bytes()[position % 4]
        }),
        output_index: 0,
    };
    let coin = Coin {
        height: 1,
        is_coinbase: false,
        amount_sats: u64::from(number),
        script_pubkey: vec![0x52; 25].into(),
    };
    (outpoint, coin)
}

/// The threads' board over a store on the disk, without the threads: the test does their jobs, in its order.
struct StoreAtWork {
    directory: PathBuf,
    board: RunsBoard,
    reports: Receiver<WorkerReport>,
    /// What the store holds at each unit.
    coins_at: BTreeMap<u64, u32>,
}

impl Drop for StoreAtWork {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.directory).ok();
    }
}

fn options() -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        segment_target_bytes: ONE_SEGMENT_BYTES,
        read_ahead_threads: 1,
        ..PageStoreOptions::default()
    }
}

fn loaded_store(directory: &Path) -> PageStore {
    let base = BlockTag {
        height: BASE_HEIGHT,
        block_hash: [0; 32],
    };
    let mut load = BulkLoad::create(directory, ScriptTable::new(), base, options()).unwrap();
    let coins: BTreeMap<[u8; 32], (OutPoint, Coin)> = (0..LOADED_COINS)
        .map(coin_numbered)
        .map(|(outpoint, coin)| (outpoint.txid, (outpoint, coin)))
        .collect();
    for (outpoint, coin) in coins.into_values() {
        load.push(outpoint, coin).unwrap();
    }
    load.finish().unwrap().0
}

impl StoreAtWork {
    fn new(name: &str, faults: FaultPlan) -> StoreAtWork {
        let directory = format!("utxo-store-failed-job-{}-{name}", std::process::id());
        let directory = crate::test_folders::own_folder().join(directory);
        fs::remove_dir_all(&directory).ok();
        let store = loaded_store(&directory);
        let cold = &store.coin_set.cold;
        let state = RunsState {
            manifest: store.manifest.clone(),
            segments: cold.segments.clone(),
            runs: cold.runs.clone(),
            current_table: Arc::clone(&cold.current_table),
            current_table_number: cold.current_table_number,
        };
        assert_eq!(state.segments.len(), 1);
        let idle = settings(MaintenanceMode::Background);
        let settings = WorkerSettings {
            directory: directory.clone(),
            segment_target_bytes: ONE_SEGMENT_BYTES,
            faults,
            filter_builder: TxidFilterBuilder {
                key_hasher: cold.key_hasher.clone(),
                ..idle.filter_builder.clone()
            },
            file_numbers: store.file_numbers.clone(),
            obfuscation: store.obfuscation,
            ..idle
        };
        let (report_sender, reports) = mpsc::channel();
        let coins_at = BTreeMap::from([(state.manifest.commit.sequence, LOADED_COINS)]);
        let board = RunsBoard {
            settings,
            reports: report_sender,
            shared: Mutex::new(SharedWork {
                work: Some(RunsWork::adopting(state, RoundStart::default())),
                requests_handled: 0,
                is_a_write_waiting: false,
                owes_idle_report: false,
                is_stopping: false,
            }),
            changed: Condvar::new(),
        };
        StoreAtWork {
            directory,
            board,
            reports,
            coins_at,
        }
    }

    /// Writes what `job` needs before it, then its own files.
    fn write_job(&mut self, job: Job) -> Written {
        match job {
            Job::Run => self.write_run_of(COINS_OF_A_SMALL_RUN),
            Job::RoundStep => {
                let run = self.write_run_of(COINS_OF_A_LARGE_RUN);
                self.name(run);
                self.write_the_job_due()
            }
            Job::MergeOfRuns => {
                for _ in 0..SMALL_RUNS {
                    let run = self.write_run_of(COINS_OF_A_SMALL_RUN);
                    self.name(run);
                }
                self.write_the_job_due()
            }
        }
    }

    fn write_the_job_due(&self) -> Written {
        let job = self.board.take_job(&mut self.board.lock()).unwrap();
        Written::ByAThreadThatCompacts(job.unwrap().write().unwrap())
    }

    /// The files of a run of `coin_count` new coins, at the unit after the last one.
    fn write_run_of(&mut self, coin_count: u32) -> Written {
        let settings = &self.board.settings;
        let (last_sequence, coins_before) = self.coins_at.last_key_value().unwrap();
        let (sequence, coins_after) = (last_sequence + 1, coins_before + coin_count);
        let base = self
            .board
            .lock()
            .work
            .as_ref()
            .unwrap()
            .state()
            .manifest
            .journal_file_number;
        let order = FlushOrder {
            source: Arc::new(CoinsOfARun(
                (*coins_before..coins_after).map(coin_numbered).collect(),
            )),
            commit: UnitCommit {
                sequence,
                tag: BlockTag {
                    height: BASE_HEIGHT + 1,
                    block_hash: [1; 32],
                },
            },
            chain: ChainFiles {
                base: self.directory.join(journal_file_name(base)),
                ..ChainFiles::default()
            },
            coin_count_at_commit: u64::from(coins_after),
            named: None,
        };
        let place = self
            .board
            .lock()
            .work
            .as_mut()
            .unwrap()
            .start_a_run(settings);
        let files = write_ordered_run(settings, &place.unwrap(), &order).unwrap();
        self.coins_at.insert(sequence, coins_after);
        Written::ByTheThreadThatWrites(Box::new(files), order)
    }

    fn name(&self, written: Written) {
        name_on(&self.board, written);
    }

    /// Has a deletion of the job that wrote `written` fail, after others: a directory took the place of the file.
    fn spoil_a_later_deletion(&self, written: &mut Written) -> PathBuf {
        let spoiled = match written {
            Written::ByTheThreadThatWrites(_, order) => {
                let number = self.board.settings.file_numbers.take().unwrap();
                let continuation = self.directory.join(journal_file_name(number));
                let first_sequence = order.commit.sequence;
                order
                    .chain
                    .continuations
                    .push((first_sequence, continuation.clone()));
                continuation
            }
            // The last of its deletions.
            Written::ByAThreadThatCompacts(_) => {
                let shared = self.board.lock();
                let oldest = shared
                    .work
                    .as_ref()
                    .unwrap()
                    .state()
                    .runs
                    .last()
                    .unwrap()
                    .number();
                self.directory.join(deletion_list_file_name(oldest))
            }
        };
        fs::remove_file(&spoiled).ok();
        fs::create_dir(&spoiled).unwrap();
        spoiled
    }

    fn file_names(&self) -> BTreeSet<OsString> {
        let entries = fs::read_dir(&self.directory).unwrap();
        entries.map(|entry| entry.unwrap().file_name()).collect()
    }

    /// Opens the store again: it stands at the unit `sequence`, with every coin of then, and goes on.
    fn check_reopened_at(&self, sequence: u64, label: &str) {
        let opened = PageStore::open(&self.directory, options());
        let (mut store, _) = opened.unwrap_or_else(|refusal| panic_with(label, &refusal));
        assert_eq!(store.last_commit().sequence, sequence, "{label}");
        self.check_coins(&store, label);
        store.wait_for_maintenance().unwrap();
        self.check_coins(&store, label);
    }

    fn check_coins(&self, store: &PageStore, label: &str) {
        let coin_count = self.coins_at[&store.last_commit().sequence];
        assert_eq!(
            store.coin_count(),
            usize::try_from(coin_count).unwrap(),
            "{label}"
        );
        for number in 0..coin_count {
            let (outpoint, coin) = coin_numbered(number);
            assert_eq!(store.coin(&outpoint), Ok(Some(coin)), "{label}: {number}");
        }
    }
}

/// The third part of the job that wrote `written`.
fn name_on(board: &RunsBoard, written: Written) {
    match written {
        Written::ByAThreadThatCompacts(job) => board.name_job(job),
        Written::ByTheThreadThatWrites(files, order) => {
            board.name_run(*files, order, Duration::ZERO);
        }
    }
}

/// Whether `work` failed to name `written`.
fn has_failed_to_name(work: &mut RunsWork, settings: &WorkerSettings, written: Written) -> bool {
    match written {
        Written::ByAThreadThatCompacts(job) => work.name_job(settings, job).is_err(),
        Written::ByTheThreadThatWrites(files, order) => {
            work.name_run(settings, *files, &order).is_err()
        }
    }
}

/// Whether another job found the lock of `board` free while `failing` was about to be told as failed: it named
/// `beside` then, as its thread would have. Otherwise it does so once the lock is let go.
fn name_beside_a_failure(board: &RunsBoard, failing: Written, beside: Written) -> bool {
    let hold = &board.settings.faults;
    let (was_held, is_lock_free) = thread::scope(|scope| {
        let failing_thread = scope.spawn(|| name_on(board, failing));
        let was_held = is_held_in_time(hold);
        let is_lock_free = board.shared.try_lock().is_ok();
        if is_lock_free {
            name_on(board, beside);
            hold.release();
            failing_thread.join().unwrap();
        } else {
            hold.release();
            failing_thread.join().unwrap();
            name_on(board, beside);
        }
        (was_held, is_lock_free)
    });
    assert!(was_held, "the job did not fail");
    is_lock_free
}

#[allow(clippy::panic, reason = "the failure of the test, with what it was at")]
fn panic_with(label: &str, refusal: &EngineError) -> ! {
    panic!("{label}: the store does not open again: {refusal:?}")
}

fn is_held_in_time(hold: &FaultPlan) -> bool {
    let start = Instant::now();
    while !hold.is_holding() {
        if start.elapsed() >= LONGEST_WAIT {
            return false;
        }
        thread::yield_now();
    }
    true
}

fn failures_in(reports: &Receiver<WorkerReport>) -> Vec<EngineError> {
    let mut failures = Vec::new();
    while let Ok(report) = reports.try_recv() {
        if let WorkerReport::Failed(failure) = report {
            failures.push(failure);
        }
    }
    failures
}

/// A store with the files of `failing` and of `beside` written, those of the run last.
fn both_written(
    label: &str,
    faults: FaultPlan,
    failing: Job,
    beside: Job,
) -> (StoreAtWork, Written, Written) {
    let mut store = StoreAtWork::new(label, faults);
    if failing == Job::Run {
        let written_beside = store.write_job(beside);
        let written = store.write_job(failing);
        return (store, written, written_beside);
    }
    let written = store.write_job(failing);
    let written_beside = store.write_job(beside);
    (store, written, written_beside)
}

/// The unit the manifest of `failing` leaves the store at, once both jobs were written: a run brings its own.
fn unit_after(store: &StoreAtWork, failing: Job) -> u64 {
    let last_unit = *store.coins_at.last_key_value().unwrap().0;
    match failing {
        Job::Run => last_unit,
        Job::RoundStep | Job::MergeOfRuns => last_unit - 1,
    }
}

/// Both named, one after the other, nothing fails.
#[test]
fn passing_two_jobs_written_at_once_are_named_one_after_the_other() {
    for (first, second) in FAILING_AND_BESIDE {
        let label = format!("both-{first:?}-{second:?}");
        let (store, written, beside) = both_written(&label, FaultPlan::none(), first, second);
        store.name(written);
        store.name(beside);

        assert_eq!(failures_in(&store.reports), [], "{label}");
        let last_unit = *store.coins_at.last_key_value().unwrap().0;
        store.check_reopened_at(last_unit, &label);
    }
}

/// The lock is not let go between a failure and the end of the work: the job that waits for it names nothing.
/// It would name a manifest made from the state before, whose files are deleted.
#[test]
fn breaking_nothing_is_named_after_a_job_that_failed_in_its_deletions() {
    for (failing, beside) in FAILING_AND_BESIDE {
        let label = format!("failed-{failing:?}-{beside:?}");
        let hold = FaultPlan::hold_before(WriteStep::FailureReport, 1);
        let (store, mut written, written_beside) = both_written(&label, hold, failing, beside);
        let spoiled = store.spoil_a_later_deletion(&mut written);

        let was_lock_free = name_beside_a_failure(&store.board, written, written_beside);

        fs::remove_dir(&spoiled).unwrap();
        let failures = failures_in(&store.reports);
        assert!(
            matches!(failures.as_slice(), [EngineError::FileSystem { path, .. }] if *path == spoiled),
            "{label}: {failures:?}"
        );
        store.check_reopened_at(unit_after(&store, failing), &label);
        assert!(!was_lock_free, "{label}");
    }
}

/// A panic in the middle of the deletions leaves the lock as a failure does: with the work ended, and the
/// block's thread told.
#[test]
fn breaking_nothing_is_named_after_a_job_that_panicked_in_its_deletions() {
    for (failing, beside) in FAILING_AND_BESIDE {
        let label = format!("panicked-{failing:?}-{beside:?}");
        let (store, mut written, written_beside) =
            both_written(&label, FaultPlan::none(), failing, beside);
        let spoiled = store.spoil_a_later_deletion(&mut written);

        let named = store.board.change_state(|work| {
            assert!(has_failed_to_name(work, &store.board.settings, written));
            resume_unwind(Box::new("a defect of the engine"))
        });
        assert!(named.is_none(), "{label}");
        store.name(written_beside);

        fs::remove_dir(&spoiled).unwrap();
        store.check_reopened_at(unit_after(&store, failing), &label);
        let failures = failures_in(&store.reports);
        assert_eq!(failures, [EngineError::MaintenanceVanished], "{label}");
    }
}

/// The manifest is on the disk: the state says what it says, though the deletions after it failed.
#[test]
fn derived_the_state_is_that_of_its_manifest_when_the_deletions_fail() {
    for failing in [Job::RoundStep, Job::MergeOfRuns, Job::Run] {
        let label = format!("state-{failing:?}");
        let mut store = StoreAtWork::new(&label, FaultPlan::none());
        let mut written = store.write_job(failing);
        store.spoil_a_later_deletion(&mut written);

        let settings = &store.board.settings;
        let mut shared = store.board.lock();
        let work = shared.work.as_mut().unwrap();
        assert!(has_failed_to_name(work, settings, written), "{label}");

        let state = work.state();
        let (manifest, _) = read_manifest(&store.directory, settings.obfuscation)
            .unwrap()
            .unwrap();
        assert_eq!(state.manifest, manifest, "{label}");
        let segments: Vec<_> = state
            .segments
            .iter()
            .map(|segment| segment.number)
            .collect();
        let named_segments: Vec<_> = manifest.segments.iter().map(|entry| entry.number).collect();
        assert_eq!(segments, named_segments, "{label}");
        let runs: Vec<_> = state.runs.iter().map(|run| run.number()).collect();
        let named_runs: Vec<_> = manifest
            .runs
            .iter()
            .map(|entry| entry.deletions_number)
            .collect();
        assert_eq!(runs, named_runs, "{label}");
    }
}

/// A job that fails before its manifest leaves the one in place, and every file it names.
#[test]
fn neutral_a_job_that_fails_before_its_manifest_changes_nothing() {
    for (failing, beside) in FAILING_AND_BESIDE {
        let label = format!("before-{failing:?}-{beside:?}");
        let faults = FaultPlan::none();
        let (store, written, written_beside) =
            both_written(&label, faults.clone(), failing, beside);
        let files_before = store.file_names();
        faults.stop_at_the_next(WriteStep::ManifestRename);

        store.name(written);
        store.name(written_beside);

        let mut files_after = store.file_names();
        assert!(files_after.remove(&OsString::from("MANIFEST.partial")));
        assert_eq!(files_after, files_before, "{label}");
        let step = WriteStep::ManifestRename;
        let failures = failures_in(&store.reports);
        assert_eq!(failures, [EngineError::InjectedFault { step }], "{label}");
        let units_before = match (failing, beside) {
            // The run was to bring the last unit.
            (Job::Run, _) | (_, Job::Run) => 1,
            _ => 0,
        };
        let last_unit = *store.coins_at.last_key_value().unwrap().0;
        store.check_reopened_at(last_unit - units_before, &label);
    }
}

/// A manifest that names a file which is gone opens nothing, and nothing is deleted: what replaced the file may
/// be there, named by nothing.
#[test]
fn inverse_a_named_file_that_is_gone_leaves_what_replaced_it() {
    let mut store = StoreAtWork::new("gone", FaultPlan::none());
    let merged = store.write_job(Job::MergeOfRuns);
    let (run_coins, run_deletions, table, segment) = {
        let shared = store.board.lock();
        let state = shared.work.as_ref().unwrap().state();
        let oldest = state.runs.last().unwrap();
        (
            segment_file_name(oldest.coins[0].number),
            deletion_list_file_name(oldest.number()),
            table_file_name(state.current_table_number),
            segment_file_name(state.segments[0].number),
        )
    };
    drop(merged);

    for name in [run_coins, run_deletions, table, segment] {
        let (path, aside) = (store.directory.join(&name), store.directory.join("aside"));
        fs::rename(&path, &aside).unwrap();
        let files_before = store.file_names();

        let refusal = PageStore::open(&store.directory, options()).unwrap_err();

        let is_named =
            matches!(&refusal, EngineError::FileSystem { path: refused, .. } if *refused == path);
        assert!(is_named, "{name}: {refusal:?}");
        assert_eq!(store.file_names(), files_before, "{name}");
        fs::rename(&aside, &path).unwrap();
    }
    let last_unit = *store.coins_at.last_key_value().unwrap().0;
    store.check_reopened_at(last_unit, "every file is back");
}
