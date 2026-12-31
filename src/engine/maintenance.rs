// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The maintenance thread: rounds of checkpoint and merges, off the block's path.
//!
//! A round starts when the block's thread closes its journal at a unit boundary (`S`) and
//! opens a continuation (`fault.rs`, step 2). The maintenance thread then, on its own:
//!
//! 1. rebuilds the young zone as of `S` by replaying the closed journals, as an opening
//!    would, and writes it as a new base;
//! 2. writes the manifest that names that base and the segments as of `S`, then deletes
//!    the old base and the closed journals;
//! 3. merges the segments whose turn it is, one at a time. Each finished merge goes to the
//!    block's thread, which installs it between two blocks (`store.rs`); once its record
//!    is in the journal, this thread syncs the journal and deletes the segment it
//!    replaced. Only then does the next merge start: one merge has its files on the disk
//!    at a time.
//!
//! The block's thread only switches its journal and installs finished work; reading, merging, writing
//! and syncing happen here. The record that installs a merge goes to the journal of the units, with
//! the young zone's side of the merge (`merge_record.rs`).

use std::fs::File;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::coin_page::StoredCoin;
use crate::contract::OutPoint;
use crate::engine::cold::ColdSegment;
use crate::engine::error::{EngineError, io_error};
use crate::engine::fault::{FaultPlan, WriteStep};
use crate::engine::files::{
    DeletionDurability, FileNumbers, HeldObsoleteFiles, delete_files, delete_files_unnamed_by,
    replace_manifest, sync_directory, table_file_name,
};
use crate::engine::journal_file::{ChainFiles, JournalFile, JournalWriter, replay_chain};
use crate::engine::journal_format::UnitCommit;
use crate::engine::maintenance_report::{CheckpointReport, sample_directory};
use crate::engine::manifest::{Manifest, SegmentEntry};
use crate::engine::merge::{MergeContext, in_segment_range, merge_segment, merge_turn};
use crate::engine::obfuscation::ObfuscationKey;
use crate::engine::options::{DamagedJournal, RoundStart, YoungZonePolicy};
use crate::engine::read_counts::ReadCounters;
use crate::engine::run_compaction::CompactedSegment;
use crate::engine::run_merge::MergedRuns;
use crate::engine::runs_maintenance::{FlushOrder, FlushedRun, RunsState};
use crate::engine::runs_threads::{RunsThreads, TableSource};
use crate::engine::segment_file::segment_file_name;
use crate::engine::segment_format::SegmentNumber;
use crate::engine::table_rebuild::MadeTable;
use crate::engine::txid_filter::TxidFilterBuilder;
use crate::engine::young::YoungZone;
use crate::held_files;
use crate::script_table::ScriptTable;

/// Whether the block's thread waits for the rounds it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceMode {
    /// Rounds run on the maintenance thread while blocks are applied: the default.
    Background,
    /// The block's thread waits for each round it starts, installing its merges as they
    /// come: the same thread and code, in an order tests can rely on.
    Lockstep,
}

/// What the maintenance thread is given once, for its whole life.
#[derive(Clone)]
pub(crate) struct WorkerSettings {
    pub(crate) directory: PathBuf,
    pub(crate) page_target_bytes: usize,
    pub(crate) segment_target_bytes: u64,
    pub(crate) faults: FaultPlan,
    /// The engine's secret hash, and the layout of the filters of the segments it writes.
    pub(crate) filter_builder: TxidFilterBuilder,
    pub(crate) file_numbers: FileNumbers,
    /// The key the engine's files are obfuscated by.
    pub(crate) obfuscation: ObfuscationKey,
    /// The engine's read counters, shared with the block's thread.
    pub(crate) read_counters: Arc<ReadCounters>,
    /// The bytes of entries a run is written by, one chunk at a time, shared with the block's thread, which may change it.
    pub(crate) run_chunk_bytes: Arc<AtomicU64>,
    /// The bytes of a segment a merge reads at once.
    pub(crate) merge_span_bytes: u64,
    pub(crate) maintenance: MaintenanceMode,
    /// The threads that merge and compact under the runs policy.
    pub(crate) compacting_threads: NonZeroUsize,
    pub(crate) held_obsolete_files: Arc<HeldObsoleteFiles>,
}

impl WorkerSettings {
    /// [`delete_files`] in the directory of the store, not synced. What another program holds goes at a
    /// later deletion.
    ///
    /// # Errors
    ///
    /// Those of [`delete_files`].
    pub(crate) fn delete(&self, paths: &[PathBuf]) -> Result<Vec<String>, EngineError> {
        self.held_obsolete_files.after_deleting(paths, || {
            let durability = DeletionDurability::Lazy;
            delete_files(&self.directory, paths, &self.faults, durability)
        })
    }

    /// The same by [`delete_files_unnamed_by`].
    ///
    /// # Errors
    ///
    /// Those of [`delete_files_unnamed_by`].
    pub(crate) fn delete_unnamed_by(
        &self,
        manifest: &Manifest,
        step: &'static str,
        paths: &[PathBuf],
    ) -> Result<Vec<String>, EngineError> {
        self.held_obsolete_files.after_deleting(paths, || {
            delete_files_unnamed_by(manifest, step, &self.directory, paths, &self.faults)
        })
    }
}

/// What the block's thread gives to start a round, as of the unit `round_commit`.
pub(crate) struct RoundOrder {
    /// The manifest the closed journals start from.
    pub(crate) manifest: Manifest,
    /// The closed journals, up to and including `round_commit`.
    pub(crate) chain: ChainFiles,
    pub(crate) round_commit: UnitCommit,
    /// The segments as of `round_commit`.
    pub(crate) segments: Vec<Arc<ColdSegment>>,
    pub(crate) current_table: Arc<ScriptTable>,
    pub(crate) current_table_number: u64,
    /// Young coins created at or below this height go to the pages.
    pub(crate) migration_height: u32,
    pub(crate) merge_cycle_rounds: u32,
}

/// A segment a merge wrote, synced, with a handle open for reading it.
pub(crate) struct ReadySegment {
    pub(crate) cold: Arc<ColdSegment>,
    pub(crate) file: File,
}

/// A merge written and synced, for the block's thread to install.
pub(crate) struct ReadyMerge {
    pub(crate) replaced: SegmentNumber,
    pub(crate) outputs: Vec<ReadySegment>,
    /// The young coins the merge took, as they were at the start of the round.
    pub(crate) migrants: Vec<StoredCoin>,
    pub(crate) used_tombstones: Vec<OutPoint>,
}

/// The new base and manifest of a round, durable.
pub(crate) struct BaseWritten {
    pub(crate) manifest: Manifest,
    pub(crate) manifest_bytes: u64,
    pub(crate) base_path: PathBuf,
    pub(crate) base_bytes: u64,
}

/// That a merge record is in the journal: the file to sync before deleting the segment
/// it replaced.
pub(crate) struct InstallNotice {
    pub(crate) journal: Arc<JournalFile>,
}

/// What the maintenance thread tells the block's thread.
pub(crate) enum WorkerReport {
    BaseWritten(BaseWritten),
    MergeReady(Box<ReadyMerge>),
    RoundDone(CheckpointReport),
    /// A sorted run written, a frozen young zone's or a cache's, and named.
    RunFlushed(Box<FlushedRun>),
    /// Segments compacted with the runs, and named.
    SegmentCompacted(Box<CompactedSegment>),
    /// The newest runs merged into one, and named.
    RunsMerged(Box<MergedRuns>),
    /// A new script table made, and named.
    TableMade(Box<MadeTable>),
    /// The thread has nothing left to do, having handled `requests_handled`
    /// requests of the runs policy (the state handed over, and each flush).
    RunsIdle {
        requests_handled: u64,
    },
    Failed(EngineError),
}

enum WorkerRequest {
    Round(Box<RoundOrder>),
    Installed(InstallNotice),
}

/// The block's thread's end of the maintenance: the threads of its policy, and their reports.
pub(crate) struct Maintenance {
    threads: PolicyThreads,
    reports: Receiver<WorkerReport>,
}

enum PolicyThreads {
    Rounds(RoundsThread),
    Runs(RunsThreads),
}

impl Maintenance {
    /// Starts the threads of `policy`; they wait for their first request.
    pub(crate) fn start(
        settings: WorkerSettings,
        policy: YoungZonePolicy,
    ) -> Result<Maintenance, EngineError> {
        let (report_sender, reports) = mpsc::channel();
        let threads = match policy {
            YoungZonePolicy::AgeInMemory => {
                PolicyThreads::Rounds(RoundsThread::start(settings, report_sender)?)
            }
            YoungZonePolicy::SortedRuns => {
                PolicyThreads::Runs(RunsThreads::start(settings, report_sender)?)
            }
        };
        Ok(Maintenance { threads, reports })
    }

    /// The thread of the rounds; a request of the other policy finds none.
    fn rounds(&self) -> Result<&RoundsThread, EngineError> {
        match &self.threads {
            PolicyThreads::Rounds(rounds) => Ok(rounds),
            PolicyThreads::Runs(_) => Err(EngineError::MaintenanceVanished),
        }
    }

    /// The threads of the runs; a request of the other policy finds none.
    fn runs(&self) -> Result<&RunsThreads, EngineError> {
        match &self.threads {
            PolicyThreads::Runs(runs) => Ok(runs),
            PolicyThreads::Rounds(_) => Err(EngineError::MaintenanceVanished),
        }
    }

    /// Hands a round to its thread.
    pub(crate) fn order_round(&self, order: RoundOrder) -> Result<(), EngineError> {
        self.rounds()?.send(WorkerRequest::Round(Box::new(order)))
    }

    /// Tells the thread a merge record is in the journal.
    pub(crate) fn notify_installed(&self, notice: InstallNotice) -> Result<(), EngineError> {
        self.rounds()?.send(WorkerRequest::Installed(notice))
    }

    /// Has a sorted run written and named: a frozen young zone's, or a cache's.
    pub(crate) fn order_flush(&self, order: FlushOrder) -> Result<(), EngineError> {
        self.runs()?.order_flush(order)
    }

    /// Hands the threads the state they work on from now on; they compact on their own whenever
    /// compactions are due.
    pub(crate) fn adopt_runs(
        &self,
        state: RunsState,
        round_start: RoundStart,
    ) -> Result<(), EngineError> {
        self.runs()?.adopt(state, round_start);
        Ok(())
    }

    /// Has the rounds start as `round_start` says from now on; the round under way goes on.
    pub(crate) fn start_rounds_at(&self, round_start: RoundStart) -> Result<(), EngineError> {
        self.runs()?.start_rounds_at(round_start);
        Ok(())
    }

    /// Has the runs of now taken in, however few.
    pub(crate) fn ask_for_a_round(&self) -> Result<(), EngineError> {
        self.runs()?.ask_for_a_round();
        Ok(())
    }

    /// Has more threads take the runs in, until [`Maintenance::stop_helping`].
    pub(crate) fn start_helping(&self) -> Result<(), EngineError> {
        self.runs()?.start_helping();
        Ok(())
    }

    /// Leaves the runs to the threads that always take them in.
    pub(crate) fn stop_helping(&self) -> Result<(), EngineError> {
        self.runs()?.stop_helping();
        Ok(())
    }

    /// Has a new script table made from `source` by `threads`, on a thread of its own, and named.
    pub(crate) fn make_table(
        &mut self,
        source: TableSource,
        threads: NonZeroUsize,
    ) -> Result<(), EngineError> {
        match &mut self.threads {
            PolicyThreads::Runs(runs) => runs.make_table(source, threads),
            PolicyThreads::Rounds(_) => Err(EngineError::MaintenanceVanished),
        }
    }

    /// The next report if one is waiting.
    pub(crate) fn try_report(&self) -> Result<Option<WorkerReport>, EngineError> {
        match self.reports.try_recv() {
            Ok(report) => Ok(Some(report)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(EngineError::MaintenanceVanished),
        }
    }

    /// The next report, waiting for it.
    pub(crate) fn wait_report(&self) -> Result<WorkerReport, EngineError> {
        self.reports
            .recv()
            .map_err(|_| EngineError::MaintenanceVanished)
    }
}

/// The block's thread's end of the thread of the default policy's rounds.
struct RoundsThread {
    requests: Option<Sender<WorkerRequest>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl RoundsThread {
    /// Starts the thread; it waits for rounds.
    fn start(
        settings: WorkerSettings,
        report_sender: Sender<WorkerReport>,
    ) -> Result<RoundsThread, EngineError> {
        let (request_sender, request_receiver) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let directory = settings.directory.clone();
        let thread = std::thread::Builder::new()
            .name("utxo-maintain".to_string())
            .spawn(move || run_worker(&settings, &request_receiver, &report_sender, &worker_stop))
            .map_err(io_error("starting the maintenance thread", &directory))?;
        Ok(RoundsThread {
            requests: Some(request_sender),
            stop,
            thread: Some(thread),
        })
    }

    fn send(&self, request: WorkerRequest) -> Result<(), EngineError> {
        let Some(requests) = &self.requests else {
            return Err(EngineError::MaintenanceVanished);
        };
        requests
            .send(request)
            .map_err(|_| EngineError::MaintenanceVanished)
    }
}

impl Drop for RoundsThread {
    /// Stops the thread between two steps and waits for it, so that no file of this engine
    /// is written after the directory lock is released.
    ///
    /// The wait is bounded by one step. The thread looks at its stop flag after rebuilding
    /// a round's young zone, before each merge, and before each request; a merge waiting for its
    /// install, and an idle thread, see the request channel closed. So it lasts at most one rebuild
    /// from the closed journals, one base with its manifest, or the merge of one segment
    /// (`segment_target_bytes`, 64 MiB by default). A step held by a test's `FaultPlan`
    /// has been let go by `PageStore::drop` before this runs.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        drop(self.requests.take());
        if let Some(thread) = self.thread.take() {
            // A panicked thread has nothing left to write; its files are cleaned at the
            // next opening.
            let _panicked = thread.join().is_err();
        }
    }
}

/// How a round ended without failing.
enum RoundEnd {
    Finished,
    /// The engine is being dropped: the round stops between two steps.
    Abandoned,
}

fn run_worker(
    settings: &WorkerSettings,
    requests: &Receiver<WorkerRequest>,
    reports: &Sender<WorkerReport>,
    stop: &AtomicBool,
) {
    for request in requests {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let message = match request {
            WorkerRequest::Round(order) => {
                let Some(message) = run_round(settings, requests, reports, stop, *order) else {
                    return;
                };
                message
            }
            // An install notice outside a round's merge: the block's thread is out of step.
            WorkerRequest::Installed(_) => WorkerReport::Failed(EngineError::MaintenanceVanished),
        };
        if reports.send(message).is_err() {
            return;
        }
    }
}

/// Runs one round of the default policy; its report, or `None` when the engine is being
/// dropped.
fn run_round(
    settings: &WorkerSettings,
    requests: &Receiver<WorkerRequest>,
    reports: &Sender<WorkerReport>,
    stop: &AtomicBool,
    order: RoundOrder,
) -> Option<WorkerReport> {
    let mut round = Round {
        settings,
        requests,
        reports,
        stop,
        report: CheckpointReport::default(),
    };
    match round.run(order) {
        Ok(RoundEnd::Finished) => Some(WorkerReport::RoundDone(round.report)),
        Ok(RoundEnd::Abandoned) => None,
        Err(failure) => Some(WorkerReport::Failed(failure)),
    }
}

struct Round<'worker> {
    settings: &'worker WorkerSettings,
    requests: &'worker Receiver<WorkerRequest>,
    reports: &'worker Sender<WorkerReport>,
    stop: &'worker AtomicBool,
    report: CheckpointReport,
}

/// The sorted young coins old enough to migrate, and the sorted tombstones, as of the
/// round's start.
struct RoundInputs {
    migrants: Vec<StoredCoin>,
    tombstones: Vec<OutPoint>,
}

impl Round<'_> {
    fn run(&mut self, order: RoundOrder) -> Result<RoundEnd, EngineError> {
        let round_start = Instant::now();
        let young = self.rebuild_young_zone(&order)?;
        if self.is_stopping() {
            return Ok(RoundEnd::Abandoned);
        }
        let (turn, next_cursor) = merge_turn(
            &order.segments,
            &order.manifest.merge_cursor,
            order.merge_cycle_rounds,
        );
        self.write_base_and_manifest(&order, &young, next_cursor)?;
        let inputs = RoundInputs {
            migrants: young.coins_created_at_or_below(order.migration_height),
            tombstones: young.sorted_tombstones(),
        };
        drop(young);
        let context = MergeContext {
            directory: self.settings.directory.clone(),
            page_target_bytes: self.settings.page_target_bytes,
            segment_target_bytes: self.settings.segment_target_bytes,
            faults: self.settings.faults.clone(),
            filter_builder: self.settings.filter_builder.clone(),
            file_numbers: self.settings.file_numbers.clone(),
            current_table: Arc::clone(&order.current_table),
            current_table_number: order.current_table_number,
            obfuscation: self.settings.obfuscation,
            read_counters: Arc::clone(&self.settings.read_counters),
            merge_span_bytes: self.settings.merge_span_bytes,
        };
        let mut segments = order.segments;
        for number in turn {
            if self.is_stopping() {
                return Ok(RoundEnd::Abandoned);
            }
            if let RoundEnd::Abandoned = self.merge_one(&context, &mut segments, number, &inputs)? {
                return Ok(RoundEnd::Abandoned);
            }
        }
        self.report.round_time = round_start.elapsed();
        Ok(RoundEnd::Finished)
    }

    fn is_stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// The young zone as of the round's start, replayed from the closed journals; the
    /// segments their merge records leave must be the block's thread's.
    fn rebuild_young_zone(&mut self, order: &RoundOrder) -> Result<YoungZone, EngineError> {
        let rebuild_start = Instant::now();
        let key_hasher = self.settings.filter_builder.key_hasher.clone();
        let mut young = YoungZone::with_hasher(key_hasher);
        let replay = replay_chain(
            &order.chain,
            &order.manifest,
            &mut young,
            self.settings.obfuscation,
            DamagedJournal::Refuse,
        )?;
        let is_complete =
            replay.report.dropped_tail.is_none() && replay.report.last_commit == order.round_commit;
        let segment_numbers = order.segments.iter().map(|segment| segment.number);
        let replayed_numbers = replay.segments.iter().map(|segment| segment.number);
        if let Some(differing) = first_difference(segment_numbers, replayed_numbers) {
            return Err(EngineError::MaintenanceOutOfStep { segment: differing });
        }
        if !is_complete {
            return Err(EngineError::CheckpointUnitMissing {
                expected_sequence: order.round_commit.sequence,
            });
        }
        self.report.rebuild_time = rebuild_start.elapsed();
        Ok(young)
    }

    /// Writes the base and the manifest that names it, deletes what they make obsolete,
    /// and tells the block's thread.
    fn write_base_and_manifest(
        &mut self,
        order: &RoundOrder,
        young: &YoungZone,
        next_cursor: Vec<u8>,
    ) -> Result<(), EngineError> {
        let faults = &self.settings.faults;
        faults.check(WriteStep::CheckpointJournalWrite)?;
        let base_number = self.settings.file_numbers.take()?;
        let base_start = Instant::now();
        let base = JournalWriter::create_with_checkpoint(
            &self.settings.directory,
            base_number,
            young,
            order.round_commit,
            self.settings.obfuscation,
        )?;
        self.report.journal_time = base_start.elapsed();
        self.report.written_bytes += base.length_bytes();
        let manifest = Manifest {
            commit: order.round_commit,
            next_file_number: self.settings.file_numbers.peek(),
            journal_file_number: base_number,
            table_file_number: order.current_table_number,
            merge_cursor: next_cursor,
            segments: order
                .segments
                .iter()
                .map(|segment| entry_of(segment))
                .collect(),
            merged_through_runs: Vec::new(),
            runs: Vec::new(),
            coin_count_at_commit: None,
        };
        let manifest_bytes = replace_manifest(
            &self.settings.directory,
            &manifest,
            faults,
            self.settings.obfuscation,
        )?;
        self.sample_high_point(order.segments.len())?;
        let mut obsolete = vec![order.chain.base.clone()];
        obsolete.extend(
            order
                .chain
                .continuations
                .iter()
                .map(|(_, path)| path.clone()),
        );
        let deleted = self.settings.delete(&obsolete)?;
        self.report.deleted_files.extend(deleted);
        let written = BaseWritten {
            manifest,
            manifest_bytes,
            base_path: base.path().to_path_buf(),
            base_bytes: base.length_bytes(),
        };
        self.send(WorkerReport::BaseWritten(written))
    }

    /// Merges segment `number`, has it installed, then deletes the segment it replaced.
    fn merge_one(
        &mut self,
        context: &MergeContext,
        segments: &mut Vec<Arc<ColdSegment>>,
        number: SegmentNumber,
        inputs: &RoundInputs,
    ) -> Result<RoundEnd, EngineError> {
        let position = segments
            .iter()
            .position(|segment| segment.number == number)
            .ok_or(EngineError::MaintenanceOutOfStep { segment: number })?;
        let migrants = in_segment_range(&inputs.migrants, segments, position, |stored| {
            stored.outpoint
        });
        let tombstones =
            in_segment_range(&inputs.tombstones, segments, position, |outpoint| *outpoint);
        let Some(segment) = segments.get(position).cloned() else {
            return Err(EngineError::MaintenanceOutOfStep { segment: number });
        };
        let is_on_current_table = segment.table_file_number == context.current_table_number;
        if migrants.is_empty() && tombstones.is_empty() && is_on_current_table {
            return Ok(RoundEnd::Finished);
        }
        let ready = self.write_merge(context, &segment, migrants, tombstones)?;
        self.sample_high_point(segments.len())?;
        let replacements: Vec<Arc<ColdSegment>> = ready
            .outputs
            .iter()
            .map(|output| Arc::clone(&output.cold))
            .collect();
        self.send(WorkerReport::MergeReady(Box::new(ready)))?;
        let Some(notice) = self.wait_for_install()? else {
            return Ok(RoundEnd::Abandoned);
        };
        segments.splice(position..=position, replacements);
        self.delete_replaced_segment(&notice, number, segments.len())?;
        self.delete_table_if_unnamed(segment.table_file_number, segments, context)?;
        Ok(RoundEnd::Finished)
    }

    /// Deletes the table file of an older generation once no segment names it: its last
    /// segment was just merged onto the current table, and that merge's record is
    /// durable (`table_rebuild.rs`).
    fn delete_table_if_unnamed(
        &mut self,
        table_file_number: u64,
        segments: &[Arc<ColdSegment>],
        context: &MergeContext,
    ) -> Result<(), EngineError> {
        let is_current = table_file_number == context.current_table_number;
        let is_named = segments
            .iter()
            .any(|segment| segment.table_file_number == table_file_number);
        if is_current || is_named {
            return Ok(());
        }
        let table_path = self
            .settings
            .directory
            .join(table_file_name(table_file_number));
        let deleted = self.settings.delete(&[table_path])?;
        self.report.deleted_files.extend(deleted);
        Ok(())
    }

    /// Writes the merge of `segment` and syncs the directory, so that the new files are
    /// durable before any record names them.
    fn write_merge(
        &mut self,
        context: &MergeContext,
        segment: &ColdSegment,
        migrants: &[StoredCoin],
        tombstones: &[OutPoint],
    ) -> Result<ReadyMerge, EngineError> {
        let merged = merge_segment(context, segment, migrants, tombstones)?;
        sync_directory(&self.settings.directory, &self.settings.faults)?;
        let mut outputs = Vec::with_capacity(merged.outputs.len());
        for written in merged.outputs {
            self.report.written_bytes += written.cold.file_size_bytes;
            let path = self
                .settings
                .directory
                .join(segment_file_name(written.cold.number));
            let file = held_files::open(&path).map_err(io_error("opening segment", &path))?;
            outputs.push(ReadySegment {
                cold: Arc::new(written.cold),
                file,
            });
        }
        self.report.segments_merged += 1;
        self.report.segments_written += outputs.len();
        self.report.max_outputs_of_one_merge =
            self.report.max_outputs_of_one_merge.max(outputs.len());
        self.report.coins_migrated += migrants.len();
        self.report.tombstones_used += merged.used_tombstones.len();
        Ok(ReadyMerge {
            replaced: segment.number,
            outputs,
            migrants: migrants.to_vec(),
            used_tombstones: merged.used_tombstones,
        })
    }

    /// Waits until the block's thread has the merge record in the journal; `None` when
    /// the engine is being dropped.
    fn wait_for_install(&self) -> Result<Option<InstallNotice>, EngineError> {
        match self.requests.recv() {
            Ok(WorkerRequest::Installed(notice)) => Ok(Some(notice)),
            Ok(WorkerRequest::Round(_)) => Err(EngineError::MaintenanceVanished),
            Err(_) => Ok(None),
        }
    }

    /// Makes the merge record durable (journal, then its directory entry), then deletes
    /// the segment it replaced.
    fn delete_replaced_segment(
        &mut self,
        notice: &InstallNotice,
        replaced: SegmentNumber,
        named_segments: usize,
    ) -> Result<(), EngineError> {
        let faults = &self.settings.faults;
        faults.check(WriteStep::MergeRecordSync)?;
        // The journal's own directory entry is already durable: the block's thread
        // created it when the round started, before this merge's segments were written and
        // the directory synced (`write_merge`).
        notice.journal.sync(faults)?;
        self.sample_high_point(named_segments)?;
        let replaced_path = self.settings.directory.join(segment_file_name(replaced));
        let deleted = self.settings.delete(&[replaced_path])?;
        self.report.deleted_files.extend(deleted);
        Ok(())
    }

    /// Notes the directory at one of its high points, old and new files side by side,
    /// while the durable state names `named_segments` segments.
    fn sample_high_point(&mut self, named_segments: usize) -> Result<(), EngineError> {
        let sample = sample_directory(&self.settings.directory)?;
        self.report.observe(&sample, named_segments);
        Ok(())
    }

    fn send(&self, report: WorkerReport) -> Result<(), EngineError> {
        self.reports
            .send(report)
            .map_err(|_| EngineError::MaintenanceVanished)
    }
}

/// The first number where two lists of segment numbers differ.
fn first_difference(
    mut expected: impl Iterator<Item = SegmentNumber>,
    mut found: impl Iterator<Item = SegmentNumber>,
) -> Option<SegmentNumber> {
    loop {
        match (expected.next(), found.next()) {
            (None, None) => return None,
            (Some(left), Some(right)) if left == right => {}
            (Some(differing), _) | (None, Some(differing)) => return Some(differing),
        }
    }
}

/// A segment as the manifest lists it.
pub(crate) fn entry_of(segment: &ColdSegment) -> SegmentEntry {
    SegmentEntry {
        number: segment.number,
        lower_bound: segment.lower_bound.clone(),
        file_size_bytes: segment.file_size_bytes,
        table_file_number: segment.table_file_number,
    }
}

#[cfg(test)]
mod tests {
    use super::first_difference;
    use crate::engine::segment_format::SegmentNumber;

    /// The segments a round finds in the journals are those of the store, one for one: one more, one less or
    /// another one stops it, and is named.
    #[test]
    fn breaking_a_segment_that_differs_is_named_wherever_it_is() {
        let difference = |expected: &[u64], found: &[u64]| {
            let numbers =
                |list: &[u64]| list.iter().copied().map(SegmentNumber).collect::<Vec<_>>();
            first_difference(numbers(expected).into_iter(), numbers(found).into_iter())
        };
        assert_eq!(difference(&[1, 2, 3], &[1, 2, 3]), None);
        assert_eq!(difference(&[1, 2, 3], &[1, 7, 3]), Some(SegmentNumber(2)));
        assert_eq!(difference(&[1, 2, 3], &[1, 2]), Some(SegmentNumber(3)));
        assert_eq!(difference(&[1, 2], &[1, 2, 9]), Some(SegmentNumber(9)));
    }
}
