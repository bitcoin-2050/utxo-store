// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The block's thread's side of maintenance: starting a round, installing the
//! merges the maintenance thread finishes, and taking its reports.
//!
//! Nothing here reads or writes a segment, writes a base, or syncs anything for the
//! maintenance: starting a round opens one small file, and installing a merge updates the
//! young zone and the index in RAM and appends one record to the journal. The block's
//! thread never waits for the maintenance thread, except in [`MaintenanceMode::Lockstep`]
//! and in the calls that ask for it ([`PageStore::checkpoint`],
//! [`PageStore::wait_for_maintenance`]).

use std::sync::Arc;
use std::time::Instant;

use crate::engine::error::EngineError;
use crate::engine::fault::WriteStep;
use crate::engine::journal_file::{ChainFiles, JournalWriter, journal_file_name};
use crate::engine::journal_format::UnitCommit;
use crate::engine::maintenance::{
    BaseWritten, InstallNotice, MaintenanceMode, ReadyMerge, RoundOrder, WorkerReport, entry_of,
};
use crate::engine::maintenance_report::CheckpointReport;
use crate::engine::manifest::SegmentEntry;
use crate::engine::merge_record::{MergeCommit, encode_merge_record};
use crate::engine::segment_edit::apply_segment_edit;
use crate::engine::store::{ClosedJournal, PageStore};
use crate::sizes::size_as_u64;

/// Where a round stands after a report.
pub(crate) enum RoundProgress {
    InFlight,
    Done(CheckpointReport),
}

impl PageStore {
    /// Runs a round now and waits for it: the base is rewritten, the segments whose turn
    /// it is are merged and installed.
    ///
    /// # Errors
    ///
    /// A storage error; the engine then stops, and reopening it finds the last durable
    /// state.
    pub fn checkpoint(&mut self) -> Result<CheckpointReport, EngineError> {
        self.finish_run_write()?;
        let result = self.run_round_now();
        if let Err(failure) = &result {
            self.stop(failure);
        }
        result
    }

    fn run_round_now(&mut self) -> Result<CheckpointReport, EngineError> {
        if self.round_in_flight {
            self.wait_for_round()?;
        }
        if self.has_sorted_runs_policy() {
            self.flush_after_waiting()?;
            self.wait_for_the_frozen_zone()?;
            return Ok(CheckpointReport::default());
        }
        self.start_round()?;
        self.wait_for_round()
    }

    /// Waits for the round in progress, installing its merges as they come. Under the runs
    /// policy, waits until the maintenance thread has nothing left to do: the frozen zone
    /// written, and no compaction due.
    ///
    /// # Errors
    ///
    /// A storage error of the round; the engine then stops.
    pub fn wait_for_maintenance(&mut self) -> Result<(), EngineError> {
        self.service_maintenance();
        self.ensure_running()?;
        if self.has_sorted_runs_policy() {
            let waited = self.wait_for_every_job();
            if let Err(failure) = &waited {
                self.stop(failure);
            }
            return waited;
        }
        if !self.round_in_flight {
            return Ok(());
        }
        let waited = self.wait_for_round();
        if let Err(failure) = &waited {
            self.stop(failure);
        }
        waited.map(|_| ())
    }

    /// Installs the merges the maintenance thread finished, without waiting: what a node
    /// calls while it waits for a block.
    ///
    /// # Errors
    ///
    /// The failure that stopped the engine, if any.
    pub fn maintain(&mut self) -> Result<(), EngineError> {
        self.service_maintenance();
        self.ensure_running()
    }

    /// Takes every report waiting, without waiting; a failure stops the engine.
    pub(crate) fn service_maintenance(&mut self) {
        while self.stopped_by.is_none() {
            let report = match self.maintenance.try_report() {
                Ok(Some(report)) => report,
                Ok(None) => return,
                Err(failure) => {
                    self.stop(&failure);
                    return;
                }
            };
            if let Err(failure) = self.take_report(report) {
                self.stop(&failure);
            }
        }
    }

    /// Waits for reports until the round in progress is done.
    pub(crate) fn wait_for_round(&mut self) -> Result<CheckpointReport, EngineError> {
        loop {
            let report = self.maintenance.wait_report()?;
            if let RoundProgress::Done(round) = self.take_report(report)? {
                return Ok(round);
            }
        }
    }

    pub(crate) fn take_report(
        &mut self,
        report: WorkerReport,
    ) -> Result<RoundProgress, EngineError> {
        match report {
            WorkerReport::BaseWritten(base) => {
                self.take_new_base(base);
                Ok(RoundProgress::InFlight)
            }
            WorkerReport::MergeReady(ready) => {
                self.install_merge(*ready)?;
                Ok(RoundProgress::InFlight)
            }
            WorkerReport::RoundDone(round) => {
                self.finish_round(&round);
                Ok(RoundProgress::Done(round))
            }
            // The runs policy's reports: none ends a round of the default policy.
            WorkerReport::RunFlushed(flushed) => {
                self.install_flushed_run(*flushed);
                Ok(RoundProgress::InFlight)
            }
            WorkerReport::SegmentCompacted(compacted) => {
                self.install_compacted_segment(*compacted)?;
                Ok(RoundProgress::InFlight)
            }
            WorkerReport::RunsMerged(merged) => {
                self.install_merged_runs(*merged)?;
                Ok(RoundProgress::InFlight)
            }
            WorkerReport::TableMade(made) => {
                self.install_table(*made);
                Ok(RoundProgress::InFlight)
            }
            WorkerReport::RunsIdle { requests_handled } => {
                self.runs_progress.idle_after_requests = requests_handled;
                Ok(RoundProgress::InFlight)
            }
            WorkerReport::Failed(failure) => {
                self.round_in_flight = false;
                Err(failure)
            }
        }
    }

    /// Starts a round once enough units followed the last one, if none is in progress.
    /// In lockstep, waits for it. A failure stops the engine; the unit just committed
    /// stays applied. Under the runs policy, the maintenance thread compacts on its own, and
    /// the caller decides when to flush, but for a journal that outgrew the coins it is of.
    pub(crate) fn start_round_when_due(&mut self) {
        if self.has_sorted_runs_policy() {
            if self.has_journal_of_spent_coins()
                && let Err(failure) = self.flush_after_waiting()
            {
                self.stop(&failure);
            }
            return;
        }
        let units_since_round = self
            .coin_set
            .last_commit
            .sequence
            .saturating_sub(self.round_start_sequence);
        if self.round_in_flight || units_since_round < self.options.checkpoint_interval_units {
            return;
        }
        if let Err(failure) = self.start_round() {
            self.stop(&failure);
            return;
        }
        if self.options.maintenance == MaintenanceMode::Lockstep
            && let Err(failure) = self.wait_for_round()
        {
            self.stop(&failure);
        }
    }

    /// Whether the journals are mostly of coins that were spent or changed since: a small set that changes
    /// all the time never has enough young coins for its caller to flush them, and its journal would grow
    /// for ever.
    fn has_journal_of_spent_coins(&self) -> bool {
        /// Below this, a journal is read back in a moment, and its room is nothing.
        const SMALLEST_JOURNAL_BYTES: u64 = 16 << 20;
        /// A journal has about 130 bytes for each coin that is made and stays young, and fewer for each coin of
        /// the pages that is spent. This is eight times as many.
        const MOST_BYTES_PER_YOUNG_CHANGE: u64 = 1_024;

        let journal_bytes = self.journal_bytes();
        let young = &self.coin_set.young;
        let young_changes = size_as_u64(young.coin_count() + young.tombstone_count());
        journal_bytes >= SMALLEST_JOURNAL_BYTES
            && journal_bytes >= young_changes.saturating_mul(MOST_BYTES_PER_YOUNG_CHANGE)
    }

    /// Closes the current journal at the last unit, opens a continuation, and hands the
    /// round to the maintenance thread.
    fn start_round(&mut self) -> Result<(), EngineError> {
        let start = Instant::now();
        let round_commit = self.rotate_journal()?;
        let order = self.round_order(round_commit);
        self.maintenance.order_round(order)?;
        self.round_in_flight = true;
        self.round_start_sequence = round_commit.sequence;
        self.statistics.rounds_started += 1;
        self.statistics.round_start_time += start.elapsed();
        Ok(())
    }

    /// Closes the current journal at the last unit and opens a continuation after it; the
    /// unit closed at.
    pub(crate) fn rotate_journal(&mut self) -> Result<UnitCommit, EngineError> {
        self.rotate_journal_after(self.coin_set.last_commit)
    }

    /// Closes the current journal as the chain's up to `closed_at`, and opens the next one
    /// to continue the chain after it: `closed_at` is the last unit, or the commit of a
    /// cache's write, which no journal holds.
    pub(crate) fn rotate_journal_after(
        &mut self,
        closed_at: UnitCommit,
    ) -> Result<UnitCommit, EngineError> {
        self.faults.check(WriteStep::JournalRotation)?;
        let first_sequence = closed_at.sequence.saturating_add(1);
        let number = self.file_numbers.take()?;
        let continuation = JournalWriter::create_continuation(
            &self.directory,
            number,
            first_sequence,
            self.obfuscation,
        )?;
        let closed = std::mem::replace(&mut self.journal, continuation);
        let closed_first_sequence = self.journal_first_sequence.replace(first_sequence);
        self.closed_journals.push(ClosedJournal {
            path: closed.path().to_path_buf(),
            file: Some(closed.shared_file()),
            length_bytes: closed.length_bytes(),
            first_sequence: closed_first_sequence,
        });
        Ok(closed_at)
    }

    /// The journals the manifest names, the closed continuations included.
    pub(crate) fn chain_files(&self) -> ChainFiles {
        let base_name = journal_file_name(self.manifest.journal_file_number);
        let mut chain = ChainFiles {
            base: self.directory.join(base_name),
            ..ChainFiles::default()
        };
        for closed in &self.closed_journals {
            if let Some(first_sequence) = closed.first_sequence {
                chain
                    .continuations
                    .push((first_sequence, closed.path.clone()));
            }
        }
        chain
    }

    fn round_order(&self, round_commit: UnitCommit) -> RoundOrder {
        RoundOrder {
            manifest: self.manifest.clone(),
            chain: self.chain_files(),
            round_commit,
            segments: self.coin_set.cold.segments.clone(),
            current_table: Arc::clone(&self.coin_set.cold.current_table),
            current_table_number: self.coin_set.cold.current_table_number,
            migration_height: round_commit
                .tag
                .height
                .saturating_sub(self.options.young_age_blocks),
            merge_cycle_rounds: self.options.merge_cycle_checkpoints,
        }
    }

    /// The round's base and manifest are durable: the closed journals are gone, and the
    /// chain now starts at the new base.
    pub(crate) fn take_new_base(&mut self, base: BaseWritten) {
        self.closed_journals.clear();
        self.closed_journals.push(ClosedJournal {
            path: base.base_path,
            file: None,
            length_bytes: base.base_bytes,
            first_sequence: None,
        });
        self.manifest = base.manifest;
        self.manifest_bytes = base.manifest_bytes;
    }

    /// Installs a finished merge: its record goes to the journal, then the young zone and
    /// the index take its effect, then the maintenance thread may delete the old segment.
    fn install_merge(&mut self, ready: ReadyMerge) -> Result<(), EngineError> {
        let start = Instant::now();
        let segments = &self.coin_set.cold.segments;
        let position = segments
            .iter()
            .position(|segment| segment.number == ready.replaced)
            .ok_or(EngineError::MaintenanceOutOfStep {
                segment: ready.replaced,
            })?;
        let effect = self
            .coin_set
            .young
            .merge_effect_of(&ready.migrants, &ready.used_tombstones)?;
        let commit = MergeCommit {
            follows_sequence: self.coin_set.last_commit.sequence,
            replaced_segment: ready.replaced,
            replacements: ready
                .outputs
                .iter()
                .map(|output| entry_of(&output.cold))
                .collect(),
        };
        let mut entries: Vec<SegmentEntry> =
            segments.iter().map(|segment| entry_of(segment)).collect();
        apply_segment_edit(&mut entries, &commit)?;
        let record = encode_merge_record(&effect, &commit);
        self.faults.check(WriteStep::MergeRecordAppend)?;
        self.journal.append(&record)?;
        self.coin_set.young.apply_merge_effect(&effect);
        let files = Arc::make_mut(&mut self.files);
        files.open.close(ready.replaced);
        let mut replacements = Vec::with_capacity(ready.outputs.len());
        for output in ready.outputs {
            files.open.add_segment(&output.cold, output.file);
            replacements.push(output.cold);
        }
        self.coin_set
            .cold
            .segments
            .splice(position..=position, replacements);
        self.maintenance.notify_installed(InstallNotice {
            journal: self.journal.shared_file(),
        })?;
        let install_time = start.elapsed();
        self.statistics.merges_installed += 1;
        self.statistics.install_time += install_time;
        self.statistics.max_install_time = self.statistics.max_install_time.max(install_time);
        Ok(())
    }

    fn finish_round(&mut self, round: &CheckpointReport) {
        self.round_in_flight = false;
        let statistics = &mut self.statistics;
        statistics.checkpoints += 1;
        statistics.segments_merged += size_as_u64(round.segments_merged);
        statistics.checkpoint_time += round.round_time;
        statistics.checkpoint_journal_time += round.journal_time;
        statistics.rebuild_time += round.rebuild_time;
        statistics.checkpoint_written_bytes += round.written_bytes;
        statistics.peak_directory_bytes = statistics
            .peak_directory_bytes
            .max(round.peak_directory_bytes);
        statistics.max_outputs_of_one_merge = statistics
            .max_outputs_of_one_merge
            .max(size_as_u64(round.max_outputs_of_one_merge));
        statistics.max_segment_files_in_flight = statistics
            .max_segment_files_in_flight
            .max(size_as_u64(round.max_segment_files_in_flight));
    }
}
