// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The block's thread's side of flushes and compactions.
//!
//! The block's thread freezes its young zone and starts a fresh one; a maintenance thread
//! writes the frozen zone as a sorted run, and others compact the segments with the runs on their
//! own meanwhile (`runs_threads.rs`). The block's thread keeps a mirror of their
//! state, brought up to date by each report, in order. It waits only when it asks for a flush
//! while a frozen zone is still being written, or when the runs reach [`RUNS_STOP_TRIGGER`] or a
//! fifth of the segments' bytes.

use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, channel};
use std::time::Instant;

use crate::engine::error::EngineError;
use crate::engine::journal_format::{BlockTag, UnitCommit};
use crate::engine::maintenance::{BaseWritten, MaintenanceMode};
use crate::engine::maintenance_waits::MaintenanceWait;
use crate::engine::options::{RoundStart, YoungZonePolicy};
use crate::engine::run_compaction::{CompactedSegment, consecutive_numbers};
use crate::engine::run_merge::MergedRuns;
use crate::engine::run_source::RunSource;
use crate::engine::runs_maintenance::{FlushOrder, FlushedRun, RunsState, runs_hold_share};
use crate::engine::segment_format::SegmentNumber;
use crate::engine::sorted_run::{SortedRun, WrittenRun};
use crate::engine::store::PageStore;
use crate::sizes::size_as_u64;

/// Runs past which a flush waits for compactions: many, since a round rewrites every segment. The
/// merges of the newest runs keep their number far below it.
pub(crate) const RUNS_STOP_TRIGGER: usize = 36;

/// Told once a run started by [`PageStore::start_run_write`] is durable, for another thread than the
/// store's.
#[derive(Debug)]
pub struct RunNamed {
    named: Receiver<()>,
}

impl RunNamed {
    /// Waits until a manifest names the run; `false` when its write failed, which
    /// [`PageStore::finish_run_write`] tells of.
    #[must_use]
    pub fn wait(self) -> bool {
        self.named.recv().is_ok()
    }
}

/// What the block's thread knows of the maintenance thread's progress on the runs policy.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RunsProgress {
    /// The requests sent: the state handed over, each flush, and each change of the rounds' start.
    pub(crate) requests_sent: u64,
    /// The requests the thread had handled when it last went idle.
    pub(crate) idle_after_requests: u64,
    /// The commit of the cache's run being written, if any.
    started_commit: Option<UnitCommit>,
    /// The part of the segments' bytes past which the runs stop a flush, as a divisor.
    stop_divisor: u64,
}

impl RunsProgress {
    /// Nothing asked yet of a store whose rounds start as `round_start` says.
    pub(crate) fn at_the_opening(round_start: RoundStart) -> RunsProgress {
        RunsProgress {
            requests_sent: 0,
            idle_after_requests: 0,
            started_commit: None,
            stop_divisor: round_start.stop_divisor(),
        }
    }
}

impl PageStore {
    /// Whether the engine runs the runs policy.
    pub(crate) fn has_sorted_runs_policy(&self) -> bool {
        self.options.young_zone_policy == YoungZonePolicy::SortedRuns
    }

    /// Hands the maintenance thread the state it works on: at the opening, and after the
    /// block's thread changed it itself (a table rebuild, done while the thread is idle).
    pub(crate) fn hand_runs_state_over(&mut self) -> Result<(), EngineError> {
        let state = RunsState {
            manifest: self.manifest.clone(),
            segments: self.coin_set.cold.segments.clone(),
            runs: self.coin_set.cold.runs.clone(),
            current_table: Arc::clone(&self.coin_set.cold.current_table),
            current_table_number: self.coin_set.cold.current_table_number,
        };
        self.maintenance
            .adopt_runs(state, self.options.round_start)?;
        self.count_runs_request();
        Ok(())
    }

    /// Freezes the young zone and has it written as a sorted run, then returns: the
    /// run is written in the background. Waits first for the frozen zone still being
    /// written, if any, and for compactions while the runs reach their stop trigger (36
    /// runs, or a fifth of the segments' bytes). Nothing to do for an empty young zone, or
    /// under the default policy.
    ///
    /// # Errors
    ///
    /// The engine's failure; it then stops, and reopening it finds the last durable state.
    pub fn flush_young_zone(&mut self) -> Result<(), EngineError> {
        if !self.has_sorted_runs_policy() {
            return Ok(());
        }
        self.finish_run_write()?;
        let result = self.flush_after_waiting();
        if let Err(failure) = &result {
            self.stop(failure);
        }
        result
    }

    /// Writes `source`, the change a cache in front of the engine made since its last write, as a
    /// sorted run that brings the state to `tag`, and returns once a manifest names the run with
    /// `tag`, in one atomic step. Until then a crash leaves the
    /// state as it was, and the opening deletes the run's files unread. The run
    /// is written chunk by chunk from the source, never copied whole.
    ///
    /// The caller vouches for the outpoints its source deletes: each is a coin of this
    /// store it read since its last write. None is read again: the run deletes it. A coin the
    /// cache created and spent between two writes is in neither list, and costs nothing on the
    /// disk.
    ///
    /// Units the engine holds of its own, older than the cache's change (the young coins
    /// of a load), are written first, as their own run.
    ///
    /// Once this returns, the store holds no reference to `source`: a cache that keeps its
    /// coins after a write takes them back whole.
    ///
    /// # Errors
    ///
    /// [`EngineError::RunWriteWithoutItsPolicy`] under the default policy: nothing is
    /// written. A storage failure: the engine then stops, and reopening it finds the last
    /// durable state.
    pub fn write_run_at(
        &mut self,
        source: Arc<dyn RunSource>,
        tag: BlockTag,
    ) -> Result<(), EngineError> {
        self.start_run_write(source, tag)?;
        self.finish_run_write()
    }

    /// Starts what [`PageStore::write_run_at`] does, and returns while the maintenance thread writes
    /// the run. [`PageStore::finish_run_write`] ends it: until then the store answers as it stood
    /// before the write, or as after it, and the caller looks its change up in `source` first.
    ///
    /// A write started before is finished first; so is this one by any call that changes the set.
    ///
    /// # Errors
    ///
    /// Those of [`PageStore::write_run_at`].
    pub fn start_run_write(
        &mut self,
        source: Arc<dyn RunSource>,
        tag: BlockTag,
    ) -> Result<RunNamed, EngineError> {
        if !self.has_sorted_runs_policy() {
            return Err(EngineError::RunWriteWithoutItsPolicy);
        }
        self.finish_run_write()?;
        let ordered = self.order_run_after_units(source, tag);
        if let Err(failure) = &ordered {
            self.stop(failure);
        }
        ordered
    }

    /// Whether the run of [`PageStore::start_run_write`] is still being written: `false` once
    /// [`PageStore::finish_run_write`] would not wait.
    pub fn is_run_write_in_progress(&mut self) -> bool {
        self.service_maintenance();
        self.stopped_by.is_none() && self.runs_progress.started_commit.is_some()
    }

    /// Waits until the run of [`PageStore::start_run_write`] is named by a manifest: the state is
    /// then the one after its block, and the store holds no reference to its source. Nothing to do
    /// when none was started.
    ///
    /// # Errors
    ///
    /// A storage failure, or a source not ready: the store then stops, and reopening it finds the
    /// last durable state.
    pub fn finish_run_write(&mut self) -> Result<(), EngineError> {
        self.service_maintenance();
        self.ensure_running()?;
        let installed = self.wait_for_the_started_run();
        if let Err(failure) = &installed {
            self.stop(failure);
        }
        installed
    }

    fn wait_for_the_started_run(&mut self) -> Result<(), EngineError> {
        self.wait_timed_until(MaintenanceWait::RunUnderWay, |store| {
            store.runs_progress.started_commit.is_none()
        })
    }

    /// Writes the engine's own units first, if any, then orders the run of `source`.
    fn order_run_after_units(
        &mut self,
        source: Arc<dyn RunSource>,
        tag: BlockTag,
    ) -> Result<RunNamed, EngineError> {
        self.flush_after_waiting()?;
        self.wait_for_the_frozen_zone()?;
        self.make_room_for_flush()?;
        self.order_run(source, tag)
    }

    /// Orders the run's write at the next commit.
    fn order_run(
        &mut self,
        source: Arc<dyn RunSource>,
        tag: BlockTag,
    ) -> Result<RunNamed, EngineError> {
        let commit = self.next_commit(tag);
        self.rotate_journal_after(commit)?;
        let counts = source.counts();
        let coin_count_at_commit = self
            .coin_set
            .coin_count_below_young()
            .saturating_sub(counts.deletions)
            .saturating_add(counts.coins);
        let (name_sender, named) = channel();
        let order = FlushOrder {
            source,
            commit,
            chain: self.chain_files(),
            coin_count_at_commit,
            named: Some(name_sender),
        };
        self.maintenance.order_flush(order)?;
        self.count_runs_request();
        self.statistics.flushes_started += 1;
        self.runs_progress.started_commit = Some(commit);
        Ok(RunNamed { named })
    }

    /// Waits until the frozen young zone, if any, is written and named; the
    /// compactions go on in the background.
    ///
    /// # Errors
    ///
    /// The engine's failure; it then stops, and reopening it finds the last durable state.
    pub fn wait_for_flush(&mut self) -> Result<(), EngineError> {
        self.service_maintenance();
        self.ensure_running()?;
        let waited = self.wait_for_the_frozen_zone();
        if let Err(failure) = &waited {
            self.stop(failure);
        }
        waited
    }

    /// Makes room, then orders the flush; in lockstep, waits until the maintenance thread
    /// has nothing left to do.
    pub(crate) fn flush_after_waiting(&mut self) -> Result<(), EngineError> {
        self.make_room_for_flush()?;
        let is_young_zone_empty =
            self.coin_set.young.coin_count() == 0 && self.coin_set.young.tombstone_count() == 0;
        if is_young_zone_empty {
            return Ok(());
        }
        self.order_flush()?;
        if self.options.maintenance == MaintenanceMode::Lockstep {
            self.wait_for_every_job()?;
        }
        Ok(())
    }

    /// Waits for the frozen zone still being written, then while the runs are at the stop
    /// trigger; the time waited goes to the statistics.
    fn make_room_for_flush(&mut self) -> Result<(), EngineError> {
        let wait_start = Instant::now();
        self.wait_for_the_frozen_zone()?;
        if self.runs_to_wait_for().is_some() {
            self.maintenance.start_helping()?;
            self.wait_for_the_runs_taken_in()?;
            self.maintenance.stop_helping()?;
        }
        self.statistics.flush_wait_time += wait_start.elapsed();
        Ok(())
    }

    /// Waits while the runs are at the stop trigger.
    fn wait_for_the_runs_taken_in(&mut self) -> Result<(), EngineError> {
        while let Some(waited_for) = self.runs_to_wait_for() {
            self.take_one_report_for(waited_for)?;
        }
        Ok(())
    }

    /// Waits until the frozen young zone, if any, is written and named.
    pub(crate) fn wait_for_the_frozen_zone(&mut self) -> Result<(), EngineError> {
        self.wait_timed_until(MaintenanceWait::RunUnderWay, |store| {
            store.coin_set.frozen.is_none()
        })
    }

    /// Makes the set as small on the disk as it can be, and waits for it: the segments take in every run, however few bytes the runs
    /// hold. A set without runs, or under [`YoungZonePolicy::AgeInMemory`], is so already.
    ///
    /// # Errors
    ///
    /// The engine's failure; it then stops, and reopening it finds the last durable state.
    pub fn compact(&mut self) -> Result<(), EngineError> {
        self.wait_for_flush()?;
        if !self.has_sorted_runs_policy() {
            return Ok(());
        }
        let compacted = self.take_every_run_in();
        if let Err(failure) = &compacted {
            self.stop(failure);
        }
        compacted
    }

    fn take_every_run_in(&mut self) -> Result<(), EngineError> {
        self.maintenance.ask_for_a_round()?;
        self.count_runs_request();
        self.maintenance.start_helping()?;
        self.wait_for_every_job()?;
        self.maintenance.stop_helping()
    }

    /// How large the runs grow before a round now: what the options said at the opening, or what
    /// [`PageStore::start_rounds_at`] asked for since.
    #[must_use]
    pub fn round_start(&self) -> RoundStart {
        self.options.round_start
    }

    /// Starts the rounds as `round_start` says from now on, in place of what the options said at
    /// the opening. A set that many blocks change at once, then few, asks for a quarter while it
    /// catches up, and for a tenth once it did: it rewrites its segments less often meanwhile, and
    /// takes less room on the disk after.
    ///
    /// The runs that already wait never stop a write for the change: the bound past which one waits
    /// stays the wider of those asked for since the opening. Under
    /// [`YoungZonePolicy::AgeInMemory`], which has no runs, nothing changes.
    ///
    /// # Errors
    ///
    /// [`EngineError::Stopped`] after a failure; [`EngineError::MaintenanceVanished`] when the
    /// maintenance thread is gone.
    pub fn start_rounds_at(&mut self, round_start: RoundStart) -> Result<(), EngineError> {
        self.ensure_running()?;
        if !self.has_sorted_runs_policy() {
            return Ok(());
        }
        self.runs_progress.stop_divisor = self
            .runs_progress
            .stop_divisor
            .min(round_start.stop_divisor());
        self.maintenance.start_rounds_at(round_start)?;
        self.count_runs_request();
        self.options.round_start = round_start;
        if self.options.maintenance == MaintenanceMode::Lockstep {
            self.wait_for_every_job()?;
        }
        Ok(())
    }

    /// Writes the next runs by chunks of about `run_chunk_bytes` of entries, in place of what the options said at the
    /// opening. Each chunk reads the whole of what is written once more: a small one takes less memory, and longer. Under
    /// [`YoungZonePolicy::AgeInMemory`], which has no runs, nothing changes.
    pub fn set_run_chunk_bytes(&mut self, run_chunk_bytes: NonZeroU64) {
        self.options.run_chunk_bytes = run_chunk_bytes.get();
        self.run_chunk_bytes
            .store(run_chunk_bytes.get(), Ordering::Relaxed);
    }

    /// Closes the journal at the last unit, freezes the young zone, and sends the flush.
    fn order_flush(&mut self) -> Result<(), EngineError> {
        let commit = self.rotate_journal()?;
        let frozen = Arc::new(self.coin_set.young.freeze());
        self.coin_set.frozen = Some(Arc::clone(&frozen));
        let order = FlushOrder {
            source: frozen,
            commit,
            chain: self.chain_files(),
            coin_count_at_commit: self.coin_set.coin_count_below_young(),
            named: None,
        };
        self.maintenance.order_flush(order)?;
        self.count_runs_request();
        self.statistics.flushes_started += 1;
        Ok(())
    }

    /// The stop trigger the runs reach, while the maintenance thread has work left to bring them
    /// under it: [`RUNS_STOP_TRIGGER`] runs, or a share of the segments' bytes
    /// ([`RoundStart::stop_divisor`](crate::RoundStart)).
    fn runs_to_wait_for(&self) -> Option<MaintenanceWait> {
        if self.is_runs_worker_idle() {
            return None;
        }
        let cold = &self.coin_set.cold;
        if cold.runs.len() >= RUNS_STOP_TRIGGER {
            return Some(MaintenanceWait::TooManyRuns);
        }
        let is_share_reached =
            runs_hold_share(&cold.runs, &cold.segments, self.runs_progress.stop_divisor);
        is_share_reached.then_some(MaintenanceWait::TooLargeRuns)
    }

    pub(crate) fn count_runs_request(&mut self) {
        let progress = &mut self.runs_progress;
        progress.requests_sent = progress.requests_sent.saturating_add(1);
    }

    /// Whether the maintenance thread went idle after every request sent: no flush and no
    /// compaction left, and the mirror as its state.
    pub(crate) fn is_runs_worker_idle(&self) -> bool {
        self.runs_progress.idle_after_requests == self.runs_progress.requests_sent
    }

    /// Waits until the maintenance thread has nothing left to do.
    pub(crate) fn wait_for_every_job(&mut self) -> Result<(), EngineError> {
        self.wait_timed_until(MaintenanceWait::EveryJob, PageStore::is_runs_worker_idle)
    }

    /// Takes the maintenance thread's reports, waiting for each, until `is_done`; the time goes to
    /// the statistics, as waited for `waited_for`.
    fn wait_timed_until(
        &mut self,
        waited_for: MaintenanceWait,
        is_done: impl Fn(&PageStore) -> bool,
    ) -> Result<(), EngineError> {
        while !is_done(self) {
            self.take_one_report_for(waited_for)?;
        }
        Ok(())
    }

    /// Takes the maintenance thread's next report, waiting for it.
    fn take_one_report_for(&mut self, waited_for: MaintenanceWait) -> Result<(), EngineError> {
        let wait_start = Instant::now();
        let report = self.maintenance.wait_report()?;
        let waited = wait_start.elapsed();
        self.statistics.maintenance_waits.add(waited_for, waited);
        self.take_report(report)?;
        Ok(())
    }

    /// Whether young coins are being written as a run in the background.
    #[must_use]
    pub fn is_flush_in_progress(&self) -> bool {
        self.coin_set.frozen.is_some()
    }

    /// A run written and named: it joins the runs, newest first, the frozen zone it came
    /// from goes, and the journal chain now starts at the run's base.
    pub(crate) fn install_flushed_run(&mut self, flushed: FlushedRun) {
        let FlushedRun {
            written,
            flush_time,
            scan_time,
            source_wait_time,
            manifest,
            manifest_bytes,
            base_path,
            base_bytes,
        } = flushed;
        let run_bytes = written
            .as_ref()
            .map_or(0, |new_written| new_written.run.file_bytes());
        if let Some(new_written) = written {
            let run = self.take_run_files(new_written);
            self.coin_set.cold.runs.insert(0, run);
        }
        self.coin_set.frozen = None;
        if let Some(commit) = self.runs_progress.started_commit.take() {
            // The one flush under way: nothing else is ordered before it ends.
            self.coin_set.last_commit = commit;
        }
        self.coin_set.cold_coin_count_at_flush = manifest.coin_count_at_commit;
        self.take_new_base(BaseWritten {
            manifest,
            manifest_bytes,
            base_path,
            base_bytes,
        });
        let statistics = &mut self.statistics;
        statistics.flushes_installed += 1;
        statistics.flush_time += flush_time;
        statistics.run_scan_time += scan_time;
        statistics.source_wait_time += source_wait_time;
        statistics.run_written_bytes += run_bytes;
        statistics.max_runs = statistics
            .max_runs
            .max(size_as_u64(self.coin_set.cold.runs.len()));
    }

    /// The files of `written` join those the lookups read; its run.
    fn take_run_files(&mut self, written: WrittenRun) -> Arc<SortedRun> {
        let files = Arc::make_mut(&mut self.files);
        files.open.add_all_of(written.files);
        written.run
    }

    /// Runs merged into one and named: the merged run takes their place.
    ///
    /// # Errors
    ///
    /// [`EngineError::MaintenanceOutOfStep`]: the mirror does not hold the runs the thread
    /// merged, one after the other.
    pub(crate) fn install_merged_runs(&mut self, merged: MergedRuns) -> Result<(), EngineError> {
        let MergedRuns {
            merge_time,
            written,
            replaced,
            manifest,
            manifest_bytes,
        } = merged;
        let held = consecutive_numbers(&self.coin_set.cold.runs, &replaced, |run| run.number())?;
        let merged_bytes = written.run.file_bytes();
        let run = self.take_run_files(written);
        let members: Vec<Arc<SortedRun>> = self.coin_set.cold.runs.splice(held, [run]).collect();
        self.close_run_files(&members);
        self.manifest = manifest;
        self.manifest_bytes = manifest_bytes;
        let statistics = &mut self.statistics;
        statistics.runs_merged += size_as_u64(replaced.len());
        statistics.run_merge_time += merge_time;
        statistics.run_merge_written_bytes += merged_bytes;
        Ok(())
    }

    /// Segments compacted and named: their replacements take their place, and the runs
    /// every segment absorbed are dropped.
    ///
    /// # Errors
    ///
    /// [`EngineError::MaintenanceOutOfStep`]: the mirror does not hold the segments the
    /// thread replaced, in that order.
    pub(crate) fn install_compacted_segment(
        &mut self,
        compacted: CompactedSegment,
    ) -> Result<(), EngineError> {
        let CompactedSegment {
            compaction_time,
            replaced,
            outputs,
            dropped_runs,
            manifest,
            manifest_bytes,
        } = compacted;
        let group = consecutive_numbers(&self.coin_set.cold.segments, &replaced, |segment| {
            segment.number
        })?;
        let files = Arc::make_mut(&mut self.files);
        for number in &replaced {
            files.open.close(*number);
        }
        let mut replacements = Vec::with_capacity(outputs.len());
        let mut written_bytes = 0_u64;
        for output in outputs {
            files.open.add_segment(&output.cold, output.file);
            written_bytes = written_bytes.saturating_add(output.cold.file_size_bytes);
            replacements.push(output.cold);
        }
        self.coin_set.cold.segments.splice(group, replacements);
        self.drop_absorbed_runs(&dropped_runs)?;
        self.manifest = manifest;
        self.manifest_bytes = manifest_bytes;
        let statistics = &mut self.statistics;
        statistics.segments_compacted += size_as_u64(replaced.len());
        statistics.compaction_time += compaction_time;
        statistics.compaction_written_bytes += written_bytes;
        Ok(())
    }

    /// Takes the runs every segment absorbed out of the mirror, and their files out of the
    /// open ones.
    ///
    /// # Errors
    ///
    /// [`EngineError::MaintenanceOutOfStep`]: the mirror does not hold a dropped run.
    fn drop_absorbed_runs(&mut self, dropped_runs: &[SegmentNumber]) -> Result<(), EngineError> {
        let mut removed = Vec::with_capacity(dropped_runs.len());
        for dropped in dropped_runs {
            let runs = &mut self.coin_set.cold.runs;
            let position = runs
                .iter()
                .position(|run| run.number() == *dropped)
                .ok_or(EngineError::MaintenanceOutOfStep { segment: *dropped })?;
            removed.push(runs.remove(position));
        }
        self.close_run_files(&removed);
        Ok(())
    }

    /// Takes the files of `runs` out of the open ones.
    fn close_run_files(&mut self, runs: &[Arc<SortedRun>]) {
        let files = Arc::make_mut(&mut self.files);
        for run in runs {
            for segment in &run.coins {
                files.open.close(segment.number);
            }
            files.open.close(run.number());
        }
    }
}
