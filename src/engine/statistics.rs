// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a store tells of itself: its opening, its files, its layers and its work.

use std::time::Duration;

use crate::engine::journal_file::JournalReplay;
use crate::engine::journal_format::UnitCommit;
use crate::engine::maintenance_waits::MaintenanceWaits;

/// What opening found and did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    /// The unit of the base the manifest names.
    pub checkpoint_commit: UnitCommit,
    /// What the journal chain held after it.
    pub journal: JournalReplay,
    /// Files neither the manifest, nor a merge record, nor the chain named, deleted.
    pub deleted_files: Vec<String>,
    /// The file `SYNCED` is missing, or cannot be read: it says up to which block the store is on the disk for good, and
    /// without it, a journal that was cut goes unseen. Compare [`PageStore::last_commit`](crate::PageStore::last_commit)
    /// with what you know. The file is written again: this is said once.
    pub is_synced_mark_lost: bool,
    /// The store was closed, or killed, while a script table was being made
    /// ([`PageStore::start_script_table_rebuild`](crate::PageStore::start_script_table_rebuild)): it goes on
    /// with the one before. Ask for another.
    pub was_table_rebuild_cut_short: bool,
}

/// Bytes of the engine's files, by kind: the files the durable state names, not those of
/// a step in progress (the high points of a round are in [`StoreStatistics`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiskUsage {
    /// Segment files: pages, directories, footers.
    pub segment_bytes: u64,
    /// Of which, the directories and footers.
    pub directory_bytes: u64,
    /// The journals of the chain: base and continuations.
    pub journal_bytes: u64,
    /// The script table files.
    pub table_bytes: u64,
    /// The manifest.
    pub manifest_bytes: u64,
    /// The sorted runs' files, coins and deletions.
    pub run_bytes: u64,
    /// The obfuscation key's file; none for a directory in clear.
    pub key_bytes: u64,
    /// The file that says which block is on the disk for good.
    pub mark_bytes: u64,
}

impl DiskUsage {
    /// Every byte.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.segment_bytes
            + self.journal_bytes
            + self.table_bytes
            + self.manifest_bytes
            + self.run_bytes
            + self.key_bytes
            + self.mark_bytes
    }
}

/// What the store did since it was opened, and how long it took.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StoreStatistics {
    /// Units applied.
    pub units_applied: u64,
    /// Cold coins looked up ahead.
    pub cold_lookups_ahead: u64,
    /// Time the block's thread spent on reading ahead: planning (when it plans) and
    /// waiting for the reading threads.
    pub read_ahead_time: Duration,
    /// Of it, planning the lookups on the block's thread: hashing, young zone, txid
    /// filters, routing to the pages (blocks not prefetched).
    pub plan_time: Duration,
    /// Of it, waiting for the reading threads.
    pub read_wall_time: Duration,
    /// Planning done on the reading threads, for prefetched blocks (off the block's
    /// thread).
    pub reader_plan_time: Duration,
    /// Blocks whose lookups were planned and read ahead while the block before applied.
    pub prefetched_blocks: u64,
    /// Time the block's thread spent handing a prefetch to the reading threads.
    pub prefetch_submit_time: Duration,
    /// Lookups not answered ahead, read on demand by the block's thread.
    pub reads_on_demand: u64,
    /// Reading jobs run.
    pub reader_jobs: u64,
    /// Reading page records (`pread` and envelope check), summed over the jobs.
    pub reader_read_time: Duration,
    /// Searching the pages read, summed over the jobs.
    pub reader_search_time: Duration,
    /// The longest job's reading and searching, summed over the blocks.
    pub reader_longest_job_time: Duration,
    /// Txid filters probed while planning.
    pub filter_probes_planning: u64,
    /// Time applying units on read pages.
    pub apply_time: Duration,
    /// Of the apply time, reducing units to their net change and encoding them.
    pub encode_time: Duration,
    /// Time writing (and syncing) the journal.
    pub journal_time: Duration,
    /// Rounds of maintenance started.
    pub rounds_started: u64,
    /// Rounds of maintenance finished.
    pub checkpoints: u64,
    /// Segments merged.
    pub segments_merged: u64,
    /// Time the maintenance thread spent in rounds.
    pub checkpoint_time: Duration,
    /// Of which, time writing bases.
    pub checkpoint_journal_time: Duration,
    /// Of which, time rebuilding the young zone of a round's start from the journals.
    pub rebuild_time: Duration,
    /// Bytes written by rounds: segments and bases.
    pub checkpoint_written_bytes: u64,
    /// The most the directory held at a round's high points, every file counted.
    pub peak_directory_bytes: u64,
    /// The most segment files a round had on the disk beyond those the state named.
    pub max_segment_files_in_flight: u64,
    /// The most segment files one merge wrote.
    pub max_outputs_of_one_merge: u64,
    /// Merges installed by the block's thread.
    pub merges_installed: u64,
    /// Time the block's thread spent installing merges.
    pub install_time: Duration,
    /// The longest install.
    pub max_install_time: Duration,
    /// Time the block's thread spent opening continuation journals and ordering rounds.
    pub round_start_time: Duration,
    /// Flushes of the young zone ordered.
    pub flushes_started: u64,
    /// Flushes of the young zone written and installed.
    pub flushes_installed: u64,
    /// Segments compacted with the runs.
    pub segments_compacted: u64,
    /// Time the block's thread waited before a flush, for the frozen zone still
    /// being written or for compactions at the stop trigger.
    pub flush_wait_time: Duration,
    /// Every wait of the block's thread for the maintenance thread, by what it waited for.
    pub maintenance_waits: MaintenanceWaits,
    /// Time the maintenance thread waited until the source of a run was ready to be written.
    pub source_wait_time: Duration,
    /// Time the maintenance thread spent writing runs.
    pub flush_time: Duration,
    /// Bytes of the runs written.
    pub run_written_bytes: u64,
    /// Of the flush time, the passes over the written entries and the sorts of
    /// their chunks (`run_source.rs`).
    pub run_scan_time: Duration,
    /// Time the maintenance thread spent compacting segments with the runs.
    pub compaction_time: Duration,
    /// Bytes of the segments compactions wrote.
    pub compaction_written_bytes: u64,
    /// The most runs named at once.
    pub max_runs: u64,
    /// Runs merged into newer, larger ones.
    pub runs_merged: u64,
    /// Time the maintenance thread spent merging runs, without the runs it wrote meanwhile.
    pub run_merge_time: Duration,
    /// Bytes of the runs those merges wrote.
    pub run_merge_written_bytes: u64,
}

/// What the store holds, layer by layer: young coins in memory, then sorted runs, then segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LayerCounts {
    /// Coins in memory, in no page yet.
    pub young_coins: usize,
    /// Coins of the pages that blocks spent, still on the disk.
    pub tombstones: usize,
    /// Sorted runs.
    pub runs: usize,
    /// Segments.
    pub segments: usize,
    /// Memory of the runs' directories and filters.
    pub runs_memory_bytes: usize,
    /// Memory of the segments' directories and filters.
    pub segments_memory_bytes: usize,
}

#[cfg(test)]
mod tests {
    use super::DiskUsage;

    /// The directories are in the segments already.
    #[test]
    fn derived_the_total_counts_each_file_once() {
        let usage = DiskUsage {
            segment_bytes: 1,
            directory_bytes: 1_000,
            journal_bytes: 2,
            table_bytes: 4,
            manifest_bytes: 8,
            run_bytes: 16,
            key_bytes: 32,
            mark_bytes: 64,
        };
        assert_eq!(usage.total_bytes(), 127);
    }
}
