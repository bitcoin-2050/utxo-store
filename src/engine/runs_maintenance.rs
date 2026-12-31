// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The jobs of the runs policy, on the state its threads share.
//!
//! The threads (`runs_threads.rs`) hold the runs policy's state (`RunsState`): the durable
//! manifest, the segments and the runs it names. They alone write that manifest, one at a time. The
//! block's thread hands the state over once, at the opening, then only sends flushes; it
//! keeps a mirror that each report brings up to date, in the order of the manifests.
//! So two jobs never work from two views of the state.
//!
//! - **Flush**: the young zone frozen at unit `S` is written as a sorted run
//!   (`sorted_run.rs`); then an empty base at `S`; then the manifest that names the run, the
//!   base and the segments; then the closed journals, now covered, are deleted. Before the
//!   manifest, a cut leaves the old manifest, whose journals still hold every unit; after
//!   it, the run holds the units up to `S` and the journals after `S` replay the rest. A
//!   cache's write (`PageStore::write_run_at`) takes the same steps, its run written chunk by
//!   chunk from the cache at a commit `S` no journal holds (`run_source.rs`).
//! - **Merge of the newest runs** (`run_merge.rs`), while no segment has absorbed them:
//!   small runs merged among themselves, so that few runs wait however small the writes.
//! - **Round** (`run_compaction.rs`): once the runs hold a tenth of the segments' bytes, or the
//!   part the options say ([`RoundStart`]), a round brings every segment past the newest of them,
//!   one group of segments at a time. The merge policy's target of write amplification
//!   ([`ROUND_WRITE_AMPLIFICATION_TARGET`]): a round rewrites every segment, so it never
//!   runs for fewer run bytes than the segments' over the target. Runs that pile up below
//!   that share, [`RUNS_MERGE_ALL_TRIGGER`] of them, are merged among themselves instead,
//!   at the cost of their own bytes: a round would rewrite the whole state for a few small
//!   runs.
//!
//! What may go on at once, since no two of them read what another deletes:
//!
//! - one flush, beside anything: its run goes before all the others;
//! - one merge of runs, beside the steps of a round: it takes the runs newer than the round's target
//!   only. It is numbered below the run being written, which is read before it;
//! - steps of one round, each on segments of its own. No round starts during a merge: its target
//!   would be among the runs being merged, taken in once by the round and once more merged.
//!
//! A merge of the newest runs, which is small, goes before the next step of a round.

use std::collections::BTreeSet;
use std::ops::{Range, RangeInclusive};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crate::engine::cold::ColdSegment;
use crate::engine::error::EngineError;
use crate::engine::fault::WriteStep;
use crate::engine::files::{replace_manifest, sync_directory, table_file_name};
use crate::engine::journal_file::{ChainFiles, JournalWriter};
use crate::engine::journal_format::UnitCommit;
use crate::engine::maintenance::{MaintenanceMode, WorkerReport, WorkerSettings, entry_of};
use crate::engine::manifest::{Manifest, RunEntry};
use crate::engine::merge::MergeContext;
use crate::engine::options::RoundStart;
use crate::engine::run_compaction::{CompactionOutputs, CompactionStep, group_from};
use crate::engine::run_merge::{
    MergedRunWritten, RunsMerge, newest_runs_to_merge, unabsorbed_run_count,
};
use crate::engine::run_source::{RunSource, write_run_from};
use crate::engine::run_strands::{StrandLimits, most_coin_strands};
use crate::engine::segment_format::SegmentNumber;
use crate::engine::sorted_run::{SortedRun, WrittenRun};
use crate::engine::table_rebuild::{MadeTable, WrittenTable};
use crate::engine::young::YoungZone;
use crate::script_table::ScriptTable;

/// Runs no segment absorbed from which they are all merged into one, whatever their sizes. The
/// merges of runs of similar sizes keep their number far below it; it bounds what lookups go
/// through when they cannot.
pub(crate) const RUNS_MERGE_ALL_TRIGGER: usize = 20;
/// The merge policy's target of write amplification for the rounds: the bytes a round writes for
/// each byte of run it absorbs, at most. A round rewrites every segment, so it starts only once
/// the runs hold the segments' bytes over this target. The runs waiting on the disk stay a tenth of
/// the state.
pub(crate) const ROUND_WRITE_AMPLIFICATION_TARGET: u64 = 10;
/// A flush waits for compactions while the runs hold a fifth of the segments' bytes: a bound on
/// the runs waiting, in bytes, beside the count of `store_runs.rs`.
pub(crate) const RUN_BYTES_STOP_DIVISOR: u64 = 5;

/// The step a deletion names when it is refused.
const FLUSH_STEP: &str = "a flush";
/// That of the tables no segment refers to any more.
const TABLE_STEP: &str = "the end of an older script table";

/// Whether `runs` hold at least the `divisor`-th part of the bytes of `segments`.
pub(crate) fn runs_hold_share(
    runs: &[Arc<SortedRun>],
    segments: &[Arc<ColdSegment>],
    divisor: u64,
) -> bool {
    let run_bytes: u64 = runs.iter().map(|run| run.file_bytes()).sum();
    let segment_bytes: u64 = segments.iter().map(|segment| segment.file_size_bytes).sum();
    run_bytes >= segment_bytes / divisor.max(1)
}

/// What the block's thread sends to have a run written and named: a frozen young zone, or
/// a cache's write.
pub(crate) struct FlushOrder {
    pub(crate) source: Arc<dyn RunSource>,
    /// The unit the run brings the state to: the zone's last, or the write's own.
    pub(crate) commit: UnitCommit,
    /// The journals of the chain, up to and including `commit`: covered once the run is
    /// named.
    pub(crate) chain: ChainFiles,
    /// The coins the set holds at `commit`.
    pub(crate) coin_count_at_commit: u64,
    /// Told once a manifest names the run; hung up without a word when the write failed.
    pub(crate) named: Option<Sender<()>>,
}

impl FlushOrder {
    /// Waits until the source may be written; how long that took.
    ///
    /// # Errors
    ///
    /// [`EngineError::RunSourceNotReady`]: it never will.
    pub(crate) fn wait_for_the_source(&self) -> Result<Duration, EngineError> {
        let start = Instant::now();
        self.source
            .wait_until_ready()
            .map_err(|reason| EngineError::RunSourceNotReady { reason })?;
        Ok(start.elapsed())
    }

    /// Tells who waits for it, if anybody, that a manifest names the run.
    pub(crate) fn tell_it_is_named(&self) {
        if let Some(named) = &self.named {
            // Nobody waits for it any more: the block's thread learns it by the report.
            named.send(()).ok();
        }
    }
}

/// A flush done: the run, the base and the manifest that names them, durable. A source
/// with no entry writes no run: the manifest alone moves the state to its commit.
pub(crate) struct FlushedRun {
    pub(crate) written: Option<WrittenRun>,
    /// Time the maintenance thread spent on the flush.
    pub(crate) flush_time: Duration,
    /// Of it, the passes over the source's entries and the sorts of its chunks.
    pub(crate) scan_time: Duration,
    /// Time it waited before, until the source was ready.
    pub(crate) source_wait_time: Duration,
    pub(crate) manifest: Manifest,
    pub(crate) manifest_bytes: u64,
    pub(crate) base_path: PathBuf,
    pub(crate) base_bytes: u64,
}

/// The runs policy's state: the durable manifest, and the segments and runs it names.
pub(crate) struct RunsState {
    pub(crate) manifest: Manifest,
    pub(crate) segments: Vec<Arc<ColdSegment>>,
    /// Newest first.
    pub(crate) runs: Vec<Arc<SortedRun>>,
    pub(crate) current_table: Arc<ScriptTable>,
    pub(crate) current_table_number: u64,
}

/// A job of the maintenance threads besides the runs the block's thread orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunsJob {
    /// Merge this many of the newest runs.
    MergeNewestRuns(usize),
    /// Bring the next group of segments past this run.
    RoundStep(u64),
}

/// A job taken, with all it reads.
pub(crate) enum TakenJob {
    Merge(RunsMerge),
    Step(CompactionStep),
}

/// What a job wrote, for a manifest to name.
pub(crate) enum WrittenJob {
    Merge(MergedRunWritten),
    Step(CompactionOutputs),
}

impl TakenJob {
    /// Writes the files of the job, and syncs them.
    ///
    /// # Errors
    ///
    /// A storage failure, or runs and segments that do not agree (`InconsistentMerge`).
    pub(crate) fn write(self) -> Result<WrittenJob, EngineError> {
        match self {
            TakenJob::Merge(merge) => merge.write().map(WrittenJob::Merge),
            TakenJob::Step(step) => step.write().map(WrittenJob::Step),
        }
    }
}

/// The numbers set aside, below a run's own, for the merges that start while it is written: such a
/// merge ends as a run older than it. More merges than these wait for its end.
const NUMBERS_FOR_MERGES_DURING_A_RUN: u64 = 8;

/// The numbers to set aside before a run's: none in lockstep, where nothing starts during a run.
const fn numbers_set_aside(maintenance: MaintenanceMode) -> u64 {
    match maintenance {
        MaintenanceMode::Background => NUMBERS_FOR_MERGES_DURING_A_RUN,
        MaintenanceMode::Lockstep => 0,
    }
}

/// Where a run is written: the merge context, its number, and those set aside before it.
pub(crate) struct PlaceOfARun {
    context: MergeContext,
    number: SegmentNumber,
}

/// The script table being made, if any, by what its coins are read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TableUnderWay {
    #[default]
    None,
    /// A snapshot, which keeps every file of the set on the disk: no step of a round starts, which would
    /// write the set there a second time.
    OfASnapshot,
    /// The pages as they are when each is read: the rounds go on.
    OfThePages,
}

/// The jobs under way: two of them never touch the same files.
#[derive(Default)]
struct JobsUnderWay {
    /// The numbers left for the merges that start now, while a run is being written; `None` while none
    /// is.
    numbers_during_a_run: Option<Range<u64>>,
    /// One merge at a time, and no round starts during one: it would take in the runs being merged.
    is_merging: bool,
    /// The segments the round steps under way replace.
    segments_in_steps: Vec<SegmentNumber>,
    table: TableUnderWay,
    /// The table each run, merge or step under way writes its coins against: its file stays.
    tables_in_use: Vec<u64>,
}

/// The state, the round under way, and the jobs under way.
pub(crate) struct RunsWork {
    state: RunsState,
    /// The table files on the disk: the current one, and those a segment, a run or a job may name.
    tables_on_disk: BTreeSet<u64>,
    /// The run the round under way brings every segment past; `None` between rounds.
    round_target: Option<u64>,
    /// Whether a round starts as soon as one may, however few bytes the runs hold.
    is_round_asked: bool,
    round_start: RoundStart,
    under_way: JobsUnderWay,
}

impl RunsWork {
    /// The work on `state`, its rounds started as `round_start` says. A round left half done before a
    /// reopening goes on, to the newest run a segment absorbed.
    pub(crate) fn adopting(state: RunsState, round_start: RoundStart) -> RunsWork {
        let newest_absorbed = state
            .segments
            .iter()
            .map(|segment| segment.merged_through_run)
            .max();
        let mut work = RunsWork {
            tables_on_disk: tables_named_by(&state),
            state,
            round_target: None,
            is_round_asked: false,
            round_start,
            under_way: JobsUnderWay::default(),
        };
        let is_round_half_done = newest_absorbed
            .and_then(|target| work.first_segment_behind(target))
            .is_some();
        if is_round_half_done {
            work.round_target = newest_absorbed;
        }
        work
    }

    /// Starts the rounds as `round_start` says from now on; the round under way goes on.
    pub(crate) fn start_rounds_at(&mut self, round_start: RoundStart) {
        self.round_start = round_start;
    }

    /// Has the runs of now taken in, however few: by a round of their own, after the one under way.
    pub(crate) fn ask_for_a_round(&mut self) {
        self.is_round_asked = !self.state.runs.is_empty();
    }

    /// Whether a run is being written, runs merged, or segments compacted.
    pub(crate) fn has_a_job_under_way(&self) -> bool {
        let under_way = &self.under_way;
        under_way.numbers_during_a_run.is_some()
            || under_way.is_merging
            || under_way.table != TableUnderWay::None
            || !under_way.segments_in_steps.is_empty()
    }

    /// The first segment, in key order, that has not absorbed run `target`.
    fn first_segment_behind(&self, target: u64) -> Option<usize> {
        self.state
            .segments
            .iter()
            .position(|segment| segment.merged_through_run < target)
    }

    /// The next segments to bring past run `target`, that no step under way has taken.
    fn next_group_behind(&self, target: u64, target_bytes: u64) -> Option<RangeInclusive<usize>> {
        let segments = &self.state.segments;
        let taken = &self.under_way.segments_in_steps;
        let is_free = |segment: &Arc<ColdSegment>| {
            segment.merged_through_run < target && !taken.contains(&segment.number)
        };
        let first = segments.iter().position(is_free)?;
        let group = group_from(segments, first, target, target_bytes);
        let free_after = segments.iter().skip(first).take_while(|next| is_free(next));
        let last_free = first.saturating_add(free_after.count()).saturating_sub(1);
        Some(first..=(*group.end()).min(last_free))
    }

    /// The newest run a segment absorbed or the round under way brings them to: runs
    /// newer than it are absorbed by no segment.
    fn absorbed_through(&self) -> u64 {
        let newest_absorbed = self
            .state
            .segments
            .iter()
            .map(|segment| segment.merged_through_run)
            .max()
            .unwrap_or(0);
        newest_absorbed.max(self.round_target.unwrap_or(0))
    }

    /// The next job: a merge of the newest runs, small, first; then a step of the round
    /// under way, or of a new round once the runs call for one; else, when too many runs
    /// wait below a round's share, a merge of them all.
    fn next_job(&self) -> Option<RunsJob> {
        let absorbed_through = self.absorbed_through();
        let similar_runs = newest_runs_to_merge(&self.state.runs, absorbed_through);
        if let Some(count) = similar_runs.filter(|_| self.may_merge_now()) {
            return Some(RunsJob::MergeNewestRuns(count));
        }
        if let Some(target) = self.due_target() {
            return Some(RunsJob::RoundStep(target));
        }
        let unabsorbed = unabsorbed_run_count(&self.state.runs, absorbed_through);
        if unabsorbed >= RUNS_MERGE_ALL_TRIGGER && self.may_merge_now() {
            return Some(RunsJob::MergeNewestRuns(unabsorbed));
        }
        None
    }

    /// Whether a merge may start: none is under way, and a number is left for it.
    fn may_merge_now(&self) -> bool {
        let numbers = &self.under_way.numbers_during_a_run;
        let has_a_number = numbers.as_ref().is_none_or(|left| !left.is_empty());
        !self.under_way.is_merging && has_a_number
    }

    /// The run the next step of a round works toward: the round's under way, or a new
    /// round's once enough runs wait; `None` when no step is due.
    fn due_target(&self) -> Option<u64> {
        if self.under_way.table == TableUnderWay::OfASnapshot {
            return None;
        }
        if let Some(target) = self.round_target
            && self.first_segment_behind(target).is_some()
        {
            return Some(target);
        }
        let is_share_reached = runs_hold_share(
            &self.state.runs,
            &self.state.segments,
            self.round_start.write_amplification_target(),
        );
        let is_round_due = is_share_reached || self.is_round_asked;
        if !is_round_due || self.under_way.is_merging {
            return None;
        }
        let newest = self.state.runs.first()?.number().0;
        self.first_segment_behind(newest).map(|_| newest)
    }

    /// Takes the next job, if one is due that no job under way holds back.
    ///
    /// # Errors
    ///
    /// The file numbers are used up, or a state that is not one (a defect of the engine).
    pub(crate) fn take_next_job(
        &mut self,
        settings: &WorkerSettings,
    ) -> Result<Option<TakenJob>, EngineError> {
        match self.next_job() {
            None => Ok(None),
            Some(RunsJob::MergeNewestRuns(count)) => {
                let number = self.number_for_a_merge(settings)?;
                let merge = RunsMerge::taken_from(settings, &self.state, count, number)?;
                self.under_way.is_merging = true;
                self.use_the_current_table();
                Ok(Some(TakenJob::Merge(merge)))
            }
            Some(RunsJob::RoundStep(target)) => {
                if self.round_target != Some(target) {
                    // A new round, which takes in every run there is.
                    self.is_round_asked = false;
                }
                self.round_target = Some(target);
                let Some(group) = self.next_group_behind(target, settings.segment_target_bytes)
                else {
                    return Ok(None);
                };
                let step = CompactionStep::taken_from(settings, &self.state, group, target)?;
                self.under_way.segments_in_steps.extend(step.replaced());
                self.use_the_current_table();
                Ok(Some(TakenJob::Step(step)))
            }
        }
    }

    /// The number of a merged run that starts now: below that of the run being written, if any.
    fn number_for_a_merge(
        &mut self,
        settings: &WorkerSettings,
    ) -> Result<SegmentNumber, EngineError> {
        let number = match &mut self.under_way.numbers_during_a_run {
            Some(left) => left.next().ok_or(EngineError::MaintenanceVanished)?,
            None => settings.file_numbers.take()?,
        };
        Ok(SegmentNumber(number))
    }

    /// Names what a job wrote; its report.
    ///
    /// # Errors
    ///
    /// A storage failure.
    pub(crate) fn name_job(
        &mut self,
        settings: &WorkerSettings,
        written: WrittenJob,
    ) -> Result<WorkerReport, EngineError> {
        match written {
            WrittenJob::Merge(merged) => {
                let table_number = merged.table_number;
                let named = merged.name_in(settings, &mut self.state)?;
                self.under_way.is_merging = false;
                self.leave_table(settings, table_number)?;
                Ok(WorkerReport::RunsMerged(Box::new(named)))
            }
            WrittenJob::Step(outputs) => {
                let table_number = outputs.table_number;
                let named = outputs.name_in(settings, &mut self.state)?;
                let taken = &mut self.under_way.segments_in_steps;
                taken.retain(|number| !named.replaced.contains(number));
                let target = self.round_target.unwrap_or(0);
                if self.first_segment_behind(target).is_none() {
                    self.round_target = None;
                }
                self.leave_table(settings, table_number)?;
                Ok(WorkerReport::SegmentCompacted(Box::new(named)))
            }
        }
    }

    /// The place of a run that starts to be written now: its number is above those of every run and of
    /// every merge under way, and above some set aside for the merges that start before its end.
    ///
    /// # Errors
    ///
    /// [`EngineError::FileNumbersExhausted`].
    pub(crate) fn start_a_run(
        &mut self,
        settings: &WorkerSettings,
    ) -> Result<PlaceOfARun, EngineError> {
        let first_aside = settings.file_numbers.take()?;
        let mut number = first_aside;
        for _ in 0..numbers_set_aside(settings.maintenance) {
            number = settings.file_numbers.take()?;
        }
        self.under_way.numbers_during_a_run = Some(first_aside..number);
        self.use_the_current_table();
        Ok(PlaceOfARun {
            context: context_of(settings, &self.state),
            number: SegmentNumber(number),
        })
    }

    /// Writes the manifest that names the run written for `order` before the others, and its base;
    /// then deletes the journals it covers.
    ///
    /// # Errors
    ///
    /// A storage failure: the engine then stops, and reopening finds the last durable state.
    pub(crate) fn name_run(
        &mut self,
        settings: &WorkerSettings,
        files: FilesOfARun,
        order: &FlushOrder,
    ) -> Result<FlushedRun, EngineError> {
        let start = Instant::now();
        let FilesOfARun {
            written,
            table_number,
            base,
            time_writing,
            scan_time,
        } = files;
        let state = &mut self.state;
        let new_run = written.as_ref().map(|written| written.run.as_ref());
        let manifest = manifest_after_flush(settings, state, new_run, base.number, order);
        let manifest_bytes = replace_manifest(
            &settings.directory,
            &manifest,
            &settings.faults,
            settings.obfuscation,
        )?;
        // Before the deletions, which may fail: the state never names a file that its manifest dropped.
        if let Some(new_written) = &written {
            state.runs.insert(0, Arc::clone(&new_written.run));
        }
        state.manifest = manifest.clone();
        delete_covered_journals(settings, &manifest, &order.chain)?;
        self.under_way.numbers_during_a_run = None;
        self.leave_table(settings, table_number)?;
        Ok(FlushedRun {
            written,
            flush_time: time_writing.saturating_add(start.elapsed()),
            scan_time,
            source_wait_time: Duration::ZERO,
            manifest,
            manifest_bytes,
            base_path: base.path,
            base_bytes: base.size_bytes,
        })
    }
}

impl RunsWork {
    /// A script table starts to be made from a snapshot: no step of a round starts until it is named.
    pub(crate) fn start_a_table(&mut self) {
        self.under_way.table = TableUnderWay::OfASnapshot;
    }

    /// A script table starts to be made from the pages as they are: the rounds go on.
    pub(crate) fn start_a_table_beside_the_rounds(&mut self) {
        self.under_way.table = TableUnderWay::OfThePages;
    }

    /// The state as the last manifest left it.
    pub(crate) fn state(&self) -> &RunsState {
        &self.state
    }

    /// Writes the manifest that makes `written` the current table: the jobs that start from now on write
    /// against it.
    ///
    /// # Errors
    ///
    /// A storage failure.
    pub(crate) fn name_table(
        &mut self,
        settings: &WorkerSettings,
        written: WrittenTable,
    ) -> Result<MadeTable, EngineError> {
        let WrittenTable {
            table,
            number,
            file_bytes,
            coins_walked,
        } = written;
        let manifest = Manifest {
            table_file_number: number,
            next_file_number: settings.file_numbers.peek(),
            ..self.state.manifest.clone()
        };
        let manifest_bytes = replace_manifest(
            &settings.directory,
            &manifest,
            &settings.faults,
            settings.obfuscation,
        )?;
        let table = Arc::new(table);
        self.state.current_table = Arc::clone(&table);
        self.state.current_table_number = number;
        self.state.manifest = manifest.clone();
        self.under_way.table = TableUnderWay::None;
        self.tables_on_disk.insert(number);
        self.delete_tables_left(settings)?;
        Ok(MadeTable {
            table,
            number,
            file_bytes,
            coins_walked,
            manifest,
            manifest_bytes,
        })
    }

    /// A job starts to write against the current table.
    fn use_the_current_table(&mut self) {
        let current = self.state.current_table_number;
        self.under_way.tables_in_use.push(current);
    }

    /// A job that wrote against the table numbered `table_number` is named: that table may have been the
    /// last use of an older one.
    fn leave_table(
        &mut self,
        settings: &WorkerSettings,
        table_number: u64,
    ) -> Result<(), EngineError> {
        let in_use = &mut self.under_way.tables_in_use;
        if let Some(position) = in_use.iter().position(|number| *number == table_number) {
            in_use.swap_remove(position);
        }
        self.delete_tables_left(settings)
    }

    /// Deletes the table files that no segment, no run and no job under way needs any more.
    fn delete_tables_left(&mut self, settings: &WorkerSettings) -> Result<(), EngineError> {
        let mut needed = tables_named_by(&self.state);
        needed.extend(&self.under_way.tables_in_use);
        let left: Vec<u64> = self.tables_on_disk.difference(&needed).copied().collect();
        if left.is_empty() {
            return Ok(());
        }
        let directory = &settings.directory;
        let paths: Vec<PathBuf> = left
            .iter()
            .map(|number| directory.join(table_file_name(*number)))
            .collect();
        settings.delete_unnamed_by(&self.state.manifest, TABLE_STEP, &paths)?;
        self.tables_on_disk.retain(|number| needed.contains(number));
        Ok(())
    }
}

/// The tables the manifest of `state` names: the current one, and those of its segments and runs.
fn tables_named_by(state: &RunsState) -> BTreeSet<u64> {
    let of_runs = state.runs.iter().flat_map(|run| &run.coins);
    let segments = state.segments.iter().chain(of_runs);
    let mut named: BTreeSet<u64> = segments.map(|segment| segment.table_file_number).collect();
    named.insert(state.current_table_number);
    named
}

/// The files of a run the block's thread ordered, synced, named by no manifest yet.
pub(crate) struct FilesOfARun {
    /// `None` for a source with no entry.
    written: Option<WrittenRun>,
    /// The table its coins are written against.
    table_number: u64,
    base: EmptyBase,
    time_writing: Duration,
    scan_time: Duration,
}

/// Writes the run of `order`, a frozen zone's or a cache's, at `place`, and the empty base after it.
///
/// # Errors
///
/// A storage failure.
pub(crate) fn write_ordered_run(
    settings: &WorkerSettings,
    place: &PlaceOfARun,
    order: &FlushOrder,
) -> Result<FilesOfARun, EngineError> {
    let start = Instant::now();
    let counts = order.source.counts();
    let has_entries = counts.coins > 0 || counts.deletions > 0;
    let mut scan_time = Duration::ZERO;
    let written = if has_entries {
        let from_source = write_run_from(
            &place.context,
            order.source.as_ref(),
            (place.number, order.commit),
            StrandLimits {
                chunk_bytes: settings.run_chunk_bytes.load(Ordering::Relaxed),
                most_coin_strands: most_coin_strands(settings),
            },
        )?;
        scan_time = from_source.scan_time;
        Some(from_source.written)
    } else {
        None
    };
    let base = write_empty_base(settings, order.commit)?;
    sync_directory(&settings.directory, &settings.faults)?;
    Ok(FilesOfARun {
        written,
        table_number: place.context.current_table_number,
        base,
        time_writing: start.elapsed(),
        scan_time,
    })
}

/// The manifest that names `new_run`, if any, newest, and the base after it.
fn manifest_after_flush(
    settings: &WorkerSettings,
    state: &RunsState,
    new_run: Option<&SortedRun>,
    base_number: u64,
    order: &FlushOrder,
) -> Manifest {
    let mut runs: Vec<RunEntry> = new_run.map(run_entry_of).into_iter().collect();
    runs.extend(state.runs.iter().map(|older| run_entry_of(older)));
    Manifest {
        commit: order.commit,
        next_file_number: settings.file_numbers.peek(),
        journal_file_number: base_number,
        table_file_number: state.current_table_number,
        merge_cursor: state.manifest.merge_cursor.clone(),
        segments: state
            .segments
            .iter()
            .map(|segment| entry_of(segment))
            .collect(),
        merged_through_runs: merged_through_of(&state.segments),
        runs,
        coin_count_at_commit: Some(order.coin_count_at_commit),
    }
}

/// The merge context of the maintenance thread, on the state's current table.
pub(crate) fn context_of(settings: &WorkerSettings, state: &RunsState) -> MergeContext {
    MergeContext {
        directory: settings.directory.clone(),
        page_target_bytes: settings.page_target_bytes,
        segment_target_bytes: settings.segment_target_bytes,
        faults: settings.faults.clone(),
        filter_builder: settings.filter_builder.clone(),
        file_numbers: settings.file_numbers.clone(),
        current_table: Arc::clone(&state.current_table),
        current_table_number: state.current_table_number,
        obfuscation: settings.obfuscation,
        read_counters: Arc::clone(&settings.read_counters),
        merge_span_bytes: settings.merge_span_bytes,
    }
}

/// The empty base journal a flush writes at the unit it froze its zone at.
struct EmptyBase {
    number: u64,
    path: PathBuf,
    size_bytes: u64,
}

fn write_empty_base(
    settings: &WorkerSettings,
    commit: UnitCommit,
) -> Result<EmptyBase, EngineError> {
    settings.faults.check(WriteStep::CheckpointJournalWrite)?;
    let number = settings.file_numbers.take()?;
    let empty_zone = YoungZone::with_hasher(settings.filter_builder.key_hasher.clone());
    let base = JournalWriter::create_with_checkpoint(
        &settings.directory,
        number,
        &empty_zone,
        commit,
        settings.obfuscation,
    )?;
    Ok(EmptyBase {
        number,
        path: base.path().to_path_buf(),
        size_bytes: base.length_bytes(),
    })
}

/// Deletes the journals a flushed run covers, once the manifest that names it is durable.
fn delete_covered_journals(
    settings: &WorkerSettings,
    manifest: &Manifest,
    chain: &ChainFiles,
) -> Result<(), EngineError> {
    let mut covered = vec![chain.base.clone()];
    covered.extend(chain.continuations.iter().map(|(_, path)| path.clone()));
    settings.delete_unnamed_by(manifest, FLUSH_STEP, &covered)?;
    Ok(())
}

/// The manifest's entry of `run`.
pub(crate) fn run_entry_of(run: &SortedRun) -> RunEntry {
    RunEntry {
        commit: run.commit,
        coins: run.coins.iter().map(|segment| entry_of(segment)).collect(),
        deletions_number: run.deletions.number,
        deletions_file_size_bytes: run.deletions.file_size_bytes,
    }
}

/// The newest run merged into each of `segments`.
pub(crate) fn merged_through_of(segments: &[Arc<ColdSegment>]) -> Vec<u64> {
    segments
        .iter()
        .map(|segment| segment.merged_through_run)
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::num::NonZeroUsize;
    use std::sync::atomic::AtomicU64;

    use super::*;
    use crate::engine::deletion_list::DeletionList;
    use crate::engine::fault::FaultPlan;
    use crate::engine::files::FileNumbers;
    use crate::engine::hashed_key::KeyHasher;
    use crate::engine::journal_format::BlockTag;
    use crate::engine::obfuscation::ObfuscationKey;
    use crate::engine::segment_format::{PageDirectory, SegmentNumber};
    use crate::engine::txid_filter::{TxidFilterBuilder, TxidFilterLayout};

    const SEGMENT_BYTES: u64 = 1_000;
    const SEGMENT_COUNT: u64 = 10;

    fn commit_at(sequence: u64) -> UnitCommit {
        UnitCommit {
            sequence,
            tag: BlockTag {
                height: 0,
                block_hash: [0; 32],
            },
        }
    }

    /// Ten segments of a thousand bytes, none of which absorbed a run.
    fn segments() -> Vec<Arc<ColdSegment>> {
        let builder = TxidFilterBuilder {
            key_hasher: KeyHasher::default(),
            layout: TxidFilterLayout::Blocked,
        };
        let mut segments = Vec::new();
        for number in 1..=SEGMENT_COUNT {
            segments.push(Arc::new(ColdSegment {
                number: SegmentNumber(number),
                lower_bound: vec![u8::try_from(number).unwrap()],
                directory: PageDirectory::default(),
                filter: builder.build(&[]),
                coin_count: 0,
                file_size_bytes: SEGMENT_BYTES,
                table: Arc::new(ScriptTable::default()),
                table_file_number: 0,
                merged_through_run: 0,
            }));
        }
        segments
    }

    /// Runs of `sizes` bytes, newest first, numbered after the segments.
    fn runs_of_sizes(sizes: &[u64]) -> Vec<Arc<SortedRun>> {
        let count = u64::try_from(sizes.len()).unwrap();
        let mut runs = Vec::new();
        for (position, size_bytes) in sizes.iter().enumerate() {
            let number = 100 + count - u64::try_from(position).unwrap();
            runs.push(Arc::new(SortedRun {
                commit: commit_at(number),
                coins: Vec::new(),
                deletions: DeletionList::sized_for_tests(SegmentNumber(number), *size_bytes),
            }));
        }
        runs
    }

    pub(crate) fn work_with_runs(sizes: &[u64]) -> RunsWork {
        let manifest = Manifest {
            commit: commit_at(0),
            next_file_number: 1_000,
            journal_file_number: 0,
            table_file_number: 0,
            merge_cursor: Vec::new(),
            segments: Vec::new(),
            merged_through_runs: Vec::new(),
            runs: Vec::new(),
            coin_count_at_commit: None,
        };
        let state = RunsState {
            manifest,
            segments: segments(),
            runs: runs_of_sizes(sizes),
            current_table: Arc::new(ScriptTable::default()),
            current_table_number: 0,
        };
        RunsWork::adopting(state, RoundStart::default())
    }

    /// Runs worth a tenth of the segments start a round: the round writes ten times the
    /// bytes it absorbs, the target.
    #[test]
    fn passing_runs_worth_the_target_share_start_a_round() {
        let work = work_with_runs(&[1_000]);

        assert_eq!(work.next_job(), Some(RunsJob::RoundStep(101)));
    }

    /// Twenty small runs of different sizes, far below a tenth of the segments, merge among
    /// themselves: a round would write the whole state for them, more than the target per
    /// byte absorbed.
    #[test]
    fn breaking_many_small_runs_merge_among_themselves_and_start_no_round() {
        let mut sizes = Vec::new();
        for position in 0..RUNS_MERGE_ALL_TRIGGER {
            sizes.push(u64::try_from(position).unwrap() * 2 + 1);
        }
        let work = work_with_runs(&sizes);

        assert_eq!(
            work.next_job(),
            Some(RunsJob::MergeNewestRuns(RUNS_MERGE_ALL_TRIGGER))
        );
    }

    /// A few small runs of different sizes, below both triggers, leave the thread idle.
    #[test]
    fn neutral_a_few_small_runs_wait() {
        let work = work_with_runs(&[1, 50, 400]);

        assert_eq!(work.next_job(), None);
    }

    /// The share the round waits for is the inverse of the target: one byte less than a
    /// tenth of the segments starts nothing.
    #[test]
    fn inverse_one_byte_under_the_share_starts_no_round() {
        let share_bytes = SEGMENT_BYTES * SEGMENT_COUNT / ROUND_WRITE_AMPLIFICATION_TARGET;
        let work = work_with_runs(&[share_bytes - 1]);

        assert_eq!(work.next_job(), None);
    }

    /// Started at a quarter, a round takes in more runs at once: those worth a tenth wait.
    #[test]
    fn derived_a_later_start_takes_in_more_runs_at_once() {
        let round_start = RoundStart::AtAQuarter;
        let share_bytes = SEGMENT_BYTES * SEGMENT_COUNT / round_start.write_amplification_target();
        for (run_bytes, next_job) in [
            (SEGMENT_BYTES * SEGMENT_COUNT / 10, None),
            (share_bytes - 1, None),
            (share_bytes, Some(RunsJob::RoundStep(101))),
        ] {
            let work = RunsWork {
                round_start,
                ..work_with_runs(&[run_bytes])
            };
            let (runs, segments) = (&work.state.runs, &work.state.segments);

            assert_eq!(work.next_job(), next_job, "{run_bytes}");
            assert!(!runs_hold_share(runs, segments, round_start.stop_divisor()));
        }
    }

    /// The runs that start a round do not stop the flushes: the round has the time to absorb them
    /// before a block must wait.
    #[test]
    fn derived_a_round_starts_long_before_the_flushes_stop() {
        let share_bytes = SEGMENT_BYTES * SEGMENT_COUNT / ROUND_WRITE_AMPLIFICATION_TARGET;
        for (run_bytes, stops_the_flushes) in [(share_bytes, false), (share_bytes * 2, true)] {
            let work = work_with_runs(&[run_bytes]);
            let (runs, segments) = (&work.state.runs, &work.state.segments);

            assert_eq!(work.next_job(), Some(RunsJob::RoundStep(101)));
            assert_eq!(
                runs_hold_share(runs, segments, RUN_BYTES_STOP_DIVISOR),
                stops_the_flushes,
                "{run_bytes}"
            );
        }
    }

    /// The first file number the jobs of these tests take.
    const NEXT_NUMBER: u64 = 1_000;

    /// The settings of threads that write nothing.
    pub(crate) fn settings(maintenance: MaintenanceMode) -> WorkerSettings {
        WorkerSettings {
            directory: PathBuf::new(),
            page_target_bytes: 512,
            segment_target_bytes: SEGMENT_BYTES,
            faults: FaultPlan::none(),
            filter_builder: TxidFilterBuilder {
                key_hasher: KeyHasher::default(),
                layout: TxidFilterLayout::Blocked,
            },
            file_numbers: FileNumbers::starting_at(NEXT_NUMBER),
            obfuscation: ObfuscationKey::NONE,
            read_counters: Arc::default(),
            run_chunk_bytes: Arc::new(AtomicU64::new(SEGMENT_BYTES)),
            merge_span_bytes: SEGMENT_BYTES,
            maintenance,
            compacting_threads: NonZeroUsize::MIN,
            held_obsolete_files: Arc::default(),
        }
    }

    /// The segments a job taken replaces; none for a merge of runs.
    fn segments_of(job: Option<&TakenJob>) -> Vec<SegmentNumber> {
        match job {
            Some(TakenJob::Step(step)) => step.replaced(),
            Some(TakenJob::Merge(_)) | None => Vec::new(),
        }
    }

    fn number_of_the_merge(job: Option<&TakenJob>) -> Option<u64> {
        match job {
            Some(TakenJob::Merge(merge)) => Some(merge.number.0),
            Some(TakenJob::Step(_)) | None => None,
        }
    }

    /// Two threads that take the next step of a round get segments of their own, one after the other.
    #[test]
    fn passing_the_steps_of_a_round_under_way_share_no_segment() {
        let settings = settings(MaintenanceMode::Background);
        let mut work = work_with_runs(&[1_000]);

        let first = work.take_next_job(&settings).unwrap();
        let second = work.take_next_job(&settings).unwrap();

        assert_eq!(segments_of(first.as_ref()), [SegmentNumber(1)]);
        assert_eq!(segments_of(second.as_ref()), [SegmentNumber(2)]);
    }

    /// A round takes in every run named when it starts: one that started during a merge would take in the
    /// merged runs, and the next round their merge again.
    #[test]
    fn breaking_no_round_starts_while_runs_are_merged() {
        let settings = settings(MaintenanceMode::Background);
        let mut work = work_with_runs(&[250; 4]);

        let merge = work.take_next_job(&settings).unwrap();
        let beside_it = work.take_next_job(&settings).unwrap();

        assert!(number_of_the_merge(merge.as_ref()).is_some());
        assert!(beside_it.is_none());
        work.under_way.is_merging = false;
        work.state.runs = runs_of_sizes(&[1_000]);
        let after_it = work.take_next_job(&settings).unwrap();
        assert_eq!(segments_of(after_it.as_ref()), [SegmentNumber(1)]);
    }

    /// The runs are read in the order of their numbers: a merge that starts while a newer run is being written
    /// is numbered between its members and that run, as is one that started before it.
    #[test]
    fn derived_a_merge_is_numbered_below_a_run_written_meanwhile() {
        let settings = settings(MaintenanceMode::Background);
        let mut work = work_with_runs(&[10; 4]);
        let newest_member = work.state.runs[0].number().0;

        let run = work.start_a_run(&settings).unwrap();
        let merge = work.take_next_job(&settings).unwrap();
        work.under_way.numbers_during_a_run = None;
        let next_run = work.start_a_run(&settings).unwrap();

        let merged = number_of_the_merge(merge.as_ref()).unwrap();
        assert!(newest_member < merged && merged < run.number.0);
        assert!(run.number < next_run.number);
    }

    /// Once the numbers set aside are used, a merge waits for the end of the run.
    #[test]
    fn inverse_a_merge_with_no_number_left_waits_for_the_run() {
        let settings = settings(MaintenanceMode::Background);
        let mut work = work_with_runs(&[10; 4]);
        work.start_a_run(&settings).unwrap();
        work.under_way.numbers_during_a_run = Some(NEXT_NUMBER..NEXT_NUMBER);

        assert_eq!(work.next_job(), None);
        work.under_way.numbers_during_a_run = None;
        assert_eq!(work.next_job(), Some(RunsJob::MergeNewestRuns(4)));
    }

    /// In lockstep nothing starts during a run: no number is set aside, and the files keep the names they
    /// always had.
    #[test]
    fn neutral_in_lockstep_a_run_takes_the_next_number() {
        let settings = settings(MaintenanceMode::Lockstep);
        let mut work = work_with_runs(&[10; 2]);

        let run = work.start_a_run(&settings).unwrap();

        assert_eq!(run.number, SegmentNumber(NEXT_NUMBER));
        assert_eq!(settings.file_numbers.peek(), NEXT_NUMBER + 1);
    }

    /// While a table is made, a snapshot keeps the files of the set: a round would write a second copy of
    /// them. Merges of runs, which are small, go on.
    #[test]
    fn neutral_no_round_step_starts_while_a_table_is_made_but_merges_do() {
        let settings = settings(MaintenanceMode::Background);
        let mut in_a_round = work_with_runs(&[1_000]);
        let first = in_a_round.take_next_job(&settings).unwrap();
        let mut with_small_runs = work_with_runs(&[10; 4]);

        in_a_round.start_a_table();
        with_small_runs.start_a_table();

        assert_eq!(segments_of(first.as_ref()), [SegmentNumber(1)]);
        assert!(in_a_round.take_next_job(&settings).unwrap().is_none());
        let merge = with_small_runs.take_next_job(&settings).unwrap();
        assert!(number_of_the_merge(merge.as_ref()).is_some());
    }

    /// A job that started before a new table was named still writes against the old one: its file stays until
    /// the job is named, and until no segment refers to it.
    #[test]
    fn derived_an_older_table_stays_while_a_job_writes_against_it() {
        let mut work = work_with_runs(&[1_000]);
        work.use_the_current_table();
        work.state.current_table_number = 7;
        let needed_by_the_state = tables_named_by(&work.state);
        for segment in &mut work.state.segments {
            Arc::make_mut(segment).table_file_number = 7;
        }

        let needed_by_a_job: BTreeSet<u64> = work.under_way.tables_in_use.iter().copied().collect();

        assert_eq!(needed_by_the_state, BTreeSet::from([0, 7]));
        assert_eq!(tables_named_by(&work.state), BTreeSet::from([7]));
        assert_eq!(needed_by_a_job, BTreeSet::from([0]));
    }
}
