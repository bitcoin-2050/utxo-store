// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The store on disk: opening and recovery, applying blocks, flushing, and the
//! [`UtxoStore`] contract. Rounds of maintenance and the install of merges are in
//! `store_maintenance.rs`.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use crate::contract::{
    ApplyError, BlockChanges, Coin, OutPoint, SpentCoins, UndoOutOfTurn, UtxoStore,
};
use crate::engine::bulk_load::BulkLoad;
use crate::engine::coin_set::{AppliedUnit, CoinSet};
use crate::engine::coins_ahead::{CoinsAhead, ReadCoin};
use crate::engine::coins_together::{CoinsAsked, Readers};
use crate::engine::directory_lock::DirectoryLock;
use crate::engine::error::{EngineError, io_error};
use crate::engine::fault::{FaultPlan, WriteStep};
use crate::engine::files::{FileNumbers, manifest_reads_with_a_lost_key, read_manifest};
use crate::engine::hashed_key::KeyHasher;
use crate::engine::journal_file::{ChainReplay, JournalFile, JournalWriter};
use crate::engine::journal_format::{BlockTag, UnitCommit};
use crate::engine::maintenance::{Maintenance, WorkerSettings};
use crate::engine::manifest::{Manifest, ManifestError};
use crate::engine::obfuscation::{
    OBFUSCATION_KEY_FILE_NAME, ObfuscationKey, key_file_bytes, read_key_in,
};
use crate::engine::options::{Durability, PageStoreOptions, YoungZonePolicy};
use crate::engine::page_cache::PageCache;
use crate::engine::read_ahead::{
    FoundAhead, LookedUpAhead, ReadAheadTimes, ReadTicket, ReaderPool,
};
use crate::engine::read_counts::ReadBytes;
use crate::engine::recovery::{AdoptedSegments, Recovered, RecoveryInputs, recover};
use crate::engine::segment_file::SegmentFiles;
use crate::engine::statistics::{DiskUsage, LayerCounts, RecoveryReport, StoreStatistics};
use crate::engine::store_runs::RunsProgress;
use crate::engine::synced_mark::SyncedMark;
use crate::engine::table_rebuild::{CENSUS_DIRECTORY_NAME, TableRebuilds, remove_census};
use crate::engine::txid_filter::TxidFilterBuilder;
use crate::engine::unfinished_load::{
    has_been_locked, has_lost_its_manifest, holds_a_store, remove_store,
};

use crate::script_table::ScriptTable;

/// Read-aheads kept waiting for their block: the current one and the next, with room for
/// a caller that announces two blocks ahead.
const MAX_PENDING_PREFETCHES: usize = 4;
/// A journal of the chain before the current one: the base, or a continuation closed when
/// a round started. Kept until a newer base makes it obsolete.
#[derive(Debug)]
pub(crate) struct ClosedJournal {
    pub(crate) path: PathBuf,
    /// Its handle while it may hold units not yet synced; `None` once durable.
    pub(crate) file: Option<Arc<JournalFile>>,
    pub(crate) length_bytes: u64,
    /// The sequence its header names; `None` for the base.
    pub(crate) first_sequence: Option<u64>,
}

/// The store on disk. Opened by [`PageStore::open`], or made by [`BulkLoad`](crate::BulkLoad).
pub struct PageStore {
    pub(crate) directory: PathBuf,
    /// The key every file of the directory is obfuscated by, read at the opening.
    pub(crate) obfuscation: ObfuscationKey,
    pub(crate) options: PageStoreOptions,
    /// The faults the crash tests inject; none otherwise.
    pub(crate) faults: FaultPlan,
    pub(crate) coin_set: CoinSet,
    /// The durable manifest: the base and the segments as of it.
    pub(crate) manifest: Manifest,
    pub(crate) manifest_bytes: u64,
    /// Bytes of each table file read or written, by file number.
    pub(crate) table_file_bytes: HashMap<u64, u64>,
    pub(crate) table_rebuilds: TableRebuilds,
    /// The segment files, shared with the reading threads.
    pub(crate) files: Arc<SegmentFiles>,
    /// The read-aheads the caller started, oldest first: the current block's and the
    /// next one's while both are in flight.
    pub(crate) prefetched: VecDeque<PendingPrefetch>,
    /// The journal being appended to.
    pub(crate) journal: JournalWriter,
    /// The sequence the current journal's header names; `None` when it is the base.
    pub(crate) journal_first_sequence: Option<u64>,
    /// The journals of the chain before the current one.
    pub(crate) closed_journals: Vec<ClosedJournal>,
    /// The last unit that is on the disk for good, said beside the journals.
    pub(crate) synced_mark: SyncedMark,
    pub(crate) file_numbers: FileNumbers,
    pub(crate) round_in_flight: bool,
    /// What the block's thread knows of the maintenance thread's progress.
    pub(crate) runs_progress: RunsProgress,
    /// The unit at which the last round started (or the base's, after opening).
    pub(crate) round_start_sequence: u64,
    pub(crate) stopped_by: Option<String>,
    pub(crate) statistics: StoreStatistics,
    /// The bytes of entries a run is written by, one chunk at a time: the maintenance thread reads it.
    pub(crate) run_chunk_bytes: Arc<AtomicU64>,
    /// Declared before the lock: stopped and joined before the lock is released.
    pub(crate) maintenance: Maintenance,
    /// Declared before the lock: joined before the lock is released.
    pub(crate) readers: ReaderPool,
    /// Held while the engine is open, released when it is dropped: see
    /// `directory_lock.rs`.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "held for its lock only; read by the unit tests, which duplicate it"
        )
    )]
    pub(crate) directory_lock: DirectoryLock,
}

/// A store that holds sorted runs opens only under the policy that reads them.
fn check_policy_reads_runs(policy: YoungZonePolicy, run_count: usize) -> Result<(), EngineError> {
    if policy == YoungZonePolicy::AgeInMemory && run_count > 0 {
        return Err(EngineError::RunsWithoutTheirPolicy { runs: run_count });
    }
    Ok(())
}

impl fmt::Debug for PageStore {
    /// Where it is, where it stands, and why it stopped: the rest is as large as the set.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PageStore")
            .field("directory", &self.directory)
            .field("last_commit", &self.coin_set.last_commit)
            .field("stopped_by", &self.stopped_by)
            .finish_non_exhaustive()
    }
}

impl PageStore {
    /// Opens the engine in `directory`: replays the journal chain up to its last complete
    /// unit, deletes the files of interrupted steps, and checks every page.
    ///
    /// # Errors
    ///
    /// Any [`EngineError`]: no manifest, damaged files, a journal without its checkpoint. A directory
    /// that holds no store is left as it was.
    pub fn open(
        directory: &Path,
        options: PageStoreOptions,
    ) -> Result<(PageStore, RecoveryReport), EngineError> {
        expect_a_store(directory)?;
        let directory_lock = DirectoryLock::acquire(directory)?;
        let was_table_rebuild_cut_short = remove_census(&directory.join(CENSUS_DIRECTORY_NAME))?;
        let (store, report) = PageStore::open_locked(directory, options, directory_lock, None)?;
        let report = RecoveryReport {
            was_table_rebuild_cut_short,
            ..report
        };
        Ok((store, report))
    }

    /// Opens the store in `directory`, or creates it there, empty, after block `base`, when there is none:
    /// what a program that follows a chain does each time it starts. `base` serves the creation alone;
    /// [`PageStore::last_commit`] says where the store stands. A creation cut before its end, by a crash
    /// or by the user, starts again.
    ///
    /// To start from a whole set, a snapshot for instance, use [`BulkLoad`].
    ///
    /// # Errors
    ///
    /// Those of [`PageStore::open`] and of [`BulkLoad::create`].
    pub fn open_or_create(
        directory: &Path,
        base: BlockTag,
        options: PageStoreOptions,
    ) -> Result<(PageStore, RecoveryReport), EngineError> {
        if directory.is_dir() && holds_a_store(directory)? {
            return PageStore::open(directory, options);
        }
        BulkLoad::create(directory, ScriptTable::new(), base, options)?.finish()
    }

    /// Takes away the store in `directory`, to start again from nothing; what else is there stays, and so does the directory. Removing the
    /// directory instead, file by file, can be cut in the middle: what is left then opens no more. This can be cut at any moment, by a crash or
    /// by the user: the store is still whole, or [`PageStore::open_or_create`] makes a new one there.
    ///
    /// Without a store there, it does nothing.
    ///
    /// # Errors
    ///
    /// [`EngineError::DirectoryLocked`]: a program has the store open, and nothing changed. Or a storage error.
    pub fn remove(directory: &Path) -> Result<(), EngineError> {
        remove_store(directory, &FaultPlan::none())
    }

    /// Opens the engine in `directory`, which `directory_lock` already holds: a bulk load
    /// hands its own lock over, so that the directory is never free between the load and
    /// the opening; and, when it hands them over too, its table and segments, `adopted`
    /// rather than read back.
    pub(crate) fn open_locked(
        directory: &Path,
        options: PageStoreOptions,
        directory_lock: DirectoryLock,
        adopted: Option<AdoptedSegments>,
    ) -> Result<(PageStore, RecoveryReport), EngineError> {
        let (obfuscation, manifest, manifest_bytes) = read_key_and_manifest(directory)?;
        // Adopted filters answer only to the secret hash they were built with.
        let key_hasher = adopted
            .as_ref()
            .map_or_else(KeyHasher::default, |written| written.key_hasher.clone());
        let filter_builder = TxidFilterBuilder {
            key_hasher,
            layout: options.txid_filter,
        };
        let faults = options.fault_plan();
        let run_chunk_bytes = Arc::new(AtomicU64::new(options.run_chunk_bytes));
        let inputs = RecoveryInputs {
            directory,
            manifest: &manifest,
            filter_builder: &filter_builder,
            faults: &faults,
            obfuscation,
            damaged_journal: options.damaged_journal,
        };
        let mut recovered = recover(inputs, adopted)?;
        recovered.files.page_cache = PageCache::with_bound(options.page_cache_bytes).map(Arc::new);
        let run_count = recovered.coin_set.cold.runs.len();
        check_policy_reads_runs(options.young_zone_policy, run_count)?;
        let file_numbers = FileNumbers::starting_at(recovered.next_file_number);
        let settings = WorkerSettings {
            directory: directory.to_path_buf(),
            page_target_bytes: options.page_target_bytes,
            segment_target_bytes: options.segment_target_bytes,
            faults: faults.clone(),
            filter_builder: filter_builder.clone(),
            file_numbers: file_numbers.clone(),
            obfuscation,
            read_counters: Arc::clone(&recovered.files.read_counters),
            run_chunk_bytes: Arc::clone(&run_chunk_bytes),
            merge_span_bytes: options.merge_span_bytes,
            maintenance: options.maintenance,
            compacting_threads: options.compacting_threads_now(),
            held_obsolete_files: Arc::default(),
        };
        let maintenance = Maintenance::start(settings, options.young_zone_policy)?;
        let readers = ReaderPool::start(options.read_ahead_threads)
            .map_err(io_error("starting the reading threads", directory))?;
        let report = report_of(&manifest, &recovered);
        let parts = OpenedParts {
            directory,
            obfuscation,
            options,
            faults,
            manifest,
            manifest_bytes,
            file_numbers,
            run_chunk_bytes,
            maintenance,
            readers,
            directory_lock,
        };
        let mut store = PageStore::assemble(parts, recovered)?;
        if store.has_sorted_runs_policy() {
            store.hand_runs_state_over()?;
        }
        Ok((store, report))
    }

    /// Builds the engine from what opening read.
    fn assemble(parts: OpenedParts<'_>, recovered: Recovered) -> Result<PageStore, EngineError> {
        let Recovered {
            replay,
            coin_set,
            files,
            table_file_bytes,
            is_directory_synced,
            synced_sequence,
            ..
        } = recovered;
        let (journal, journal_first_sequence, closed_journals) =
            reopen_chain(&replay, is_directory_synced, parts.obfuscation)?;
        // The journals kept were synced when they were read back.
        let last_sequence = replay.report.last_commit.sequence;
        let synced_mark = SyncedMark::start(
            parts.directory,
            last_sequence,
            synced_sequence,
            parts.obfuscation,
        )?;
        Ok(PageStore {
            directory: parts.directory.to_path_buf(),
            obfuscation: parts.obfuscation,
            round_start_sequence: parts.manifest.commit.sequence,
            runs_progress: RunsProgress::at_the_opening(parts.options.round_start),
            options: parts.options,
            faults: parts.faults,
            coin_set,
            manifest: parts.manifest,
            manifest_bytes: parts.manifest_bytes,
            table_file_bytes,
            table_rebuilds: TableRebuilds::default(),
            files: Arc::new(files),
            prefetched: VecDeque::new(),
            journal,
            journal_first_sequence,
            closed_journals,
            synced_mark,
            file_numbers: parts.file_numbers,
            round_in_flight: false,
            stopped_by: None,
            statistics: StoreStatistics::default(),
            run_chunk_bytes: parts.run_chunk_bytes,
            maintenance: parts.maintenance,
            readers: parts.readers,
            directory_lock: parts.directory_lock,
        })
    }

    /// The last unit the state holds.
    #[must_use]
    pub fn last_commit(&self) -> UnitCommit {
        self.coin_set.last_commit
    }

    /// Whether the engine's files are masked by a key of their directory; `false` for a
    /// directory written in clear, which stays so, exposed to antivirus scanners.
    #[must_use]
    pub fn is_obfuscated(&self) -> bool {
        !self.obfuscation.is_none()
    }

    /// From now on, a young coin goes to the pages once it is `young_age_blocks` blocks
    /// old, at the rounds of maintenance that follow: the age the engine would have taken
    /// from the options it was opened with. For a store that a [`BulkLoad`](crate::BulkLoad)
    /// opened with other options, and that you keep rather than open again.
    pub fn set_young_age_blocks(&mut self, young_age_blocks: u32) {
        self.options.young_age_blocks = young_age_blocks;
    }

    /// Calls `observer` before each write towards the disk from now on, on the thread that makes it. A program that
    /// stops itself there, now and then, finds out what a crash at that moment leaves. The first one given stays: whether
    /// this one was taken.
    pub fn before_each_write(&self, observer: impl Fn() + Send + Sync + 'static) -> bool {
        self.faults.observer().take(observer)
    }

    /// The age at which a young coin goes to the pages, in blocks.
    #[must_use]
    pub fn young_age_blocks(&self) -> u32 {
        self.options.young_age_blocks
    }

    /// Bytes of the journals of the chain.
    pub(crate) fn journal_bytes(&self) -> u64 {
        let closed = self.closed_journals.iter();
        let closed_bytes: u64 = closed.map(|closed| closed.length_bytes).sum();
        closed_bytes + self.journal.length_bytes()
    }

    /// Bytes of the files the durable state names.
    #[must_use]
    pub fn disk_usage(&self) -> DiskUsage {
        let mut directory_bytes = 0;
        for segment in &self.coin_set.cold.segments {
            let records_bytes = segment.directory.records_end_bytes();
            directory_bytes += segment.file_size_bytes.saturating_sub(records_bytes);
        }
        DiskUsage {
            segment_bytes: self.coin_set.cold.file_bytes(),
            directory_bytes,
            journal_bytes: self.journal_bytes(),
            table_bytes: self.named_table_bytes(),
            manifest_bytes: self.manifest_bytes,
            run_bytes: self
                .coin_set
                .cold
                .runs
                .iter()
                .map(|run| run.file_bytes())
                .sum(),
            key_bytes: key_file_bytes(self.obfuscation),
            mark_bytes: self.synced_mark.length_bytes(),
        }
    }

    /// Time spent so far.
    #[must_use]
    pub fn statistics(&self) -> StoreStatistics {
        self.statistics
    }

    /// The bytes read from the engine's files so far, by purpose.
    #[must_use]
    pub fn read_bytes(&self) -> ReadBytes {
        self.files.read_counters.read_bytes()
    }

    /// The bytes of memory the engine keeps resident for its files: its script tables,
    /// each counted once however many segments name it, and the directories and filters
    /// of its segments and runs. The young coins are not counted.
    #[must_use]
    pub fn resident_bytes(&self) -> usize {
        let tables_bytes = self.coin_set.cold.tables_heap_bytes();
        let segments_bytes = self.coin_set.cold.memory_bytes();
        let runs_bytes = self.coin_set.cold.runs_memory_bytes();
        let page_cache = self.files.page_cache.as_ref();
        let cache_bytes = page_cache.map_or(0, |page_cache| page_cache.held_bytes());
        tables_bytes
            .saturating_add(segments_bytes)
            .saturating_add(runs_bytes)
            .saturating_add(cache_bytes)
    }

    /// What the store holds now, layer by layer.
    #[must_use]
    pub fn layer_counts(&self) -> LayerCounts {
        LayerCounts {
            young_coins: self.coin_set.young.coin_count(),
            tombstones: self.coin_set.young.tombstone_count(),
            runs: self.coin_set.cold.runs.len(),
            segments: self.coin_set.cold.segments.len(),
            runs_memory_bytes: self.coin_set.cold.runs_memory_bytes(),
            segments_memory_bytes: self.coin_set.cold.memory_bytes(),
        }
    }

    pub(crate) fn ensure_running(&self) -> Result<(), EngineError> {
        match &self.stopped_by {
            Some(first_failure) => Err(EngineError::Stopped {
                first_failure: first_failure.clone(),
            }),
            None => Ok(()),
        }
    }

    /// Stops the engine after a storage failure: its RAM may no longer match its files.
    pub(crate) fn stop(&mut self, failure: &EngineError) {
        if self.stopped_by.is_none() {
            self.stopped_by = Some(failure.to_string());
        }
    }

    /// Starts planning and reading, on the reading threads, the cold coins `next` will
    /// look up, while the caller applies the current block: the
    /// [`PageStore::apply_block_at`] given these same changes (the same allocation, `&*next`)
    /// finds them read. For a synchronisation, where the next block is known.
    pub fn prefetch_next_block(&mut self, next: &Arc<BlockChanges>) {
        let submit_start = Instant::now();
        let ticket = self.readers.prefetch(
            Arc::clone(next),
            self.coin_set.cold.clone(),
            Arc::clone(&self.files),
        );
        if self.prefetched.len() >= MAX_PENDING_PREFETCHES {
            // A prefetch no block claimed: the caller applied other blocks.
            self.prefetched.pop_front();
        }
        self.prefetched.push_back(PendingPrefetch {
            changes: Arc::clone(next),
            ticket,
        });
        self.statistics.prefetch_submit_time += submit_start.elapsed();
    }

    /// The unspent coin at `outpoint`, `None` when it was spent or never created. A `txid` is in the
    /// order that the blocks write it, the reverse of what the explorers show.
    ///
    /// # Errors
    ///
    /// The engine stopped, or a page could not be read: never taken for an absent coin.
    pub fn coin(&self, outpoint: &OutPoint) -> Result<Option<Coin>, ApplyError> {
        self.ensure_running()?;
        self.coin_set.coin(outpoint, self.files.as_ref())
    }

    /// How many coins the store holds.
    #[must_use]
    pub fn coin_count(&self) -> usize {
        usize::try_from(self.coin_set.coin_count()).unwrap_or(usize::MAX)
    }

    /// The coins at `outpoints`, in their order, as [`PageStore::coin`] finds them one by one, by
    /// the thread that asks: faster than one by one when their pages are kept in memory. The state
    /// does not change.
    ///
    /// # Errors
    ///
    /// The engine stopped, or a page could not be read.
    pub fn coins(&self, outpoints: &[OutPoint]) -> Result<Vec<Option<Coin>>, ApplyError> {
        self.ensure_running()?;
        CoinsAsked::new(&self.coin_set, &self.files, outpoints, Readers::Alone).find()
    }

    /// The coins at `outpoints`, in their order, as [`PageStore::coin`] finds them one by
    /// one, their cold pages read together on the reading threads: what a cache in front
    /// of the store brings for a block's spends. The state does not change.
    ///
    /// # Errors
    ///
    /// The engine stopped, or a page could not be read.
    pub fn coins_read_together(
        &self,
        outpoints: &[OutPoint],
    ) -> Result<Vec<Option<Coin>>, ApplyError> {
        self.ensure_running()?;
        let readers = Readers::With(&self.readers);
        CoinsAsked::new(&self.coin_set, &self.files, outpoints, readers).find()
    }

    /// Starts finding, on the reading threads, the coins at `outpoints`, which a block to
    /// come will ask for, while the caller works on the blocks before it. The coins of the
    /// largest scripts are left out past a bound, for their block's turn. Give what this returns
    /// to [`PageStore::coins_read_together_after`].
    #[must_use]
    pub fn read_ahead(&self, outpoints: Vec<OutPoint>) -> CoinsAhead {
        self.readers
            .read_ahead(outpoints, &self.coin_set.cold, &self.files)
    }

    /// [`PageStore::coins_read_together`], the coins `ahead` found taken from it, and only the
    /// others read now. The answer is the same whatever `ahead` holds: it serves only while the
    /// store answers from the very segments and runs it was found in, and a coin that was not
    /// read is looked up now, never said to be absent.
    ///
    /// # Errors
    ///
    /// The engine stopped, or a page could not be read.
    pub fn coins_read_together_after(
        &mut self,
        outpoints: &[OutPoint],
        ahead: CoinsAhead,
    ) -> Result<Vec<Option<Coin>>, ApplyError> {
        self.ensure_running()?;
        if !self.coin_set.answers_from_pages_alone() || !ahead.is_of(&self.coin_set.cold) {
            return self.coins_read_together(outpoints);
        }
        // A page that could not be read ahead may hold nothing the block needs at its turn:
        // read now, what it does need tells its own failure.
        let Ok(mut read) = self.readers.collect(ahead) else {
            return self.coins_read_together(outpoints);
        };
        self.statistics.prefetched_blocks += 1;
        self.statistics.cold_lookups_ahead += crate::sizes::size_as_u64(read.len());
        let mut coins = Vec::with_capacity(outpoints.len());
        let mut unread = Vec::new();
        for (position, outpoint) in outpoints.iter().enumerate() {
            let coin = match read.take(outpoint) {
                ReadCoin::Answered(coin) => coin,
                ReadCoin::Unread => {
                    unread.push((position, *outpoint));
                    None
                }
            };
            coins.push(coin);
        }
        self.read_the_rest(&unread, &mut coins)?;
        Ok(coins)
    }

    /// Reads now the coins that were not read ahead, each into its place of `coins`.
    fn read_the_rest(
        &self,
        unread: &[(usize, OutPoint)],
        coins: &mut [Option<Coin>],
    ) -> Result<(), ApplyError> {
        if unread.is_empty() {
            return Ok(());
        }
        let outpoints: Vec<OutPoint> = unread.iter().map(|(_, outpoint)| *outpoint).collect();
        let read_now = self.coins_read_together(&outpoints)?;
        for ((position, _), coin) in unread.iter().zip(read_now) {
            if let Some(place) = coins.get_mut(*position) {
                *place = coin;
            }
        }
        Ok(())
    }

    /// Applies a block that brings the state to `tag`, and returns what it spent. A merge
    /// the maintenance thread finished is installed first.
    ///
    /// # Errors
    ///
    /// A consensus error ([`ApplyError::MissingCoin`], [`ApplyError::DuplicateCoin`]):
    /// the state is unchanged. A storage error: the engine stops.
    pub fn apply_block_at(
        &mut self,
        changes: &BlockChanges,
        tag: BlockTag,
    ) -> Result<SpentCoins, ApplyError> {
        self.finish_run_write()?;
        let read_ahead = self.read_ahead_for(changes);
        let found = self.stop_on_storage_error(read_ahead)?;
        let files = Arc::clone(&self.files);
        let source = LookedUpAhead {
            found: &found,
            fallback: &files,
            read_on_demand: Cell::new(0),
        };
        let commit = self.next_commit(tag);
        let apply_start = Instant::now();
        let applied = self.coin_set.apply_block(changes, &source, commit);
        self.statistics.apply_time += apply_start.elapsed();
        self.statistics.reads_on_demand += source.read_on_demand.get();
        let applied = self.stop_on_storage_error(applied)?;
        self.statistics.encode_time += applied.encode_time;
        self.commit_unit(applied, commit)
    }

    /// The cold coins of `changes`, read ahead: from the prefetch the caller started for
    /// these changes, or planned and read now.
    fn read_ahead_for(&mut self, changes: &BlockChanges) -> Result<FoundAhead, ApplyError> {
        let read_start = Instant::now();
        let claimed = self
            .prefetched
            .iter()
            .position(|pending| std::ptr::eq(Arc::as_ptr(&pending.changes), changes));
        let prefetched = claimed.and_then(|position| self.prefetched.remove(position));
        let (ticket, plan_time) = if let Some(pending) = prefetched {
            self.statistics.prefetched_blocks += 1;
            (pending.ticket, Duration::ZERO)
        } else {
            let planned = self.coin_set.cold_lookups_ahead(changes);
            let plan_time = read_start.elapsed();
            (self.readers.read(&planned, &self.files), plan_time)
        };
        let (found, times) = ticket.collect()?;
        self.record_read_ahead(read_start.elapsed(), plan_time, &times);
        Ok(found)
    }

    fn record_read_ahead(
        &mut self,
        read_ahead_time: Duration,
        plan_time: Duration,
        times: &ReadAheadTimes,
    ) {
        let statistics = &mut self.statistics;
        statistics.read_ahead_time += read_ahead_time;
        statistics.plan_time += plan_time;
        statistics.read_wall_time += read_ahead_time.saturating_sub(plan_time);
        statistics.reader_plan_time += times.plan_time;
        statistics.cold_lookups_ahead += crate::sizes::size_as_u64(times.lookups);
        statistics.filter_probes_planning += times.filter_probes;
        statistics.reader_jobs += crate::sizes::size_as_u64(times.jobs);
        statistics.reader_read_time += times.total.read_time;
        statistics.reader_search_time += times.total.search_time;
        statistics.reader_longest_job_time += times.longest_job;
    }

    /// The commit of the next unit, which brings the state to `tag`.
    pub(crate) fn next_commit(&self, tag: BlockTag) -> UnitCommit {
        UnitCommit {
            sequence: self.coin_set.last_commit.sequence.saturating_add(1),
            tag,
        }
    }

    /// Undoes the block `tag`, the last one applied, and brings the state back to `tag_before`.
    ///
    /// # Errors
    ///
    /// [`ApplyError::NotTheLastBlock`] or [`ApplyError::UndoMismatch`]: the state is unchanged. A
    /// storage error: the engine stops.
    pub fn undo_block_at(
        &mut self,
        changes: &BlockChanges,
        spent_coins: &SpentCoins,
        tag: BlockTag,
        tag_before: BlockTag,
    ) -> Result<(), ApplyError> {
        self.finish_run_write()?;
        let last = self.coin_set.last_commit.tag;
        if tag != last {
            let blocks = UndoOutOfTurn { asked: tag, last };
            return Err(ApplyError::NotTheLastBlock(Box::new(blocks)));
        }
        let commit = self.next_commit(tag_before);
        let undone = self
            .coin_set
            .undo_block(changes, spent_coins, self.files.as_ref(), commit);
        let applied = self.stop_on_storage_error(undone)?;
        self.commit_unit(applied, commit)?;
        Ok(())
    }

    /// Keeps a consensus error as it is, and stops the engine on any other.
    fn stop_on_storage_error<T>(&mut self, result: Result<T, ApplyError>) -> Result<T, ApplyError> {
        if let Err(ApplyError::Storage { description }) = &result {
            self.stopped_by.get_or_insert_with(|| description.clone());
        }
        result
    }

    /// Writes the unit to the journal, and starts a round of maintenance when it is time.
    fn commit_unit(
        &mut self,
        applied: AppliedUnit,
        commit: UnitCommit,
    ) -> Result<SpentCoins, ApplyError> {
        let journal_start = Instant::now();
        let written = self.write_unit(&applied.unit_bytes, commit);
        self.statistics.journal_time += journal_start.elapsed();
        if let Err(failure) = written {
            self.stop(&failure);
            return Err(failure.into());
        }
        self.coin_set.last_commit = commit;
        self.statistics.units_applied += 1;
        // The unit is in the journal: the block is applied, and the caller must get what
        // it spent (its undo data). A failed round stops the engine, and the next call
        // reports it.
        self.start_round_when_due();
        Ok(applied.spent_coins)
    }

    fn write_unit(&mut self, unit_bytes: &[u8], commit: UnitCommit) -> Result<(), EngineError> {
        self.faults.check(WriteStep::JournalAppend)?;
        self.journal.append(unit_bytes)?;
        if self.options.durability == Durability::EveryUnit {
            self.journal.sync(commit.sequence, &self.faults)?;
            self.synced_mark.write(commit.sequence)?;
        }
        Ok(())
    }

    /// Reads the pages of the blocks to come on `threads` threads from now on, in place of what the options said at the opening. To be
    /// called before any block is read ahead: what the threads of before still had to read is lost with them.
    ///
    /// # Errors
    ///
    /// The system's refusal of a thread; those of before then go on.
    pub fn set_read_ahead_threads(&mut self, threads: NonZeroUsize) -> Result<(), EngineError> {
        self.readers = ReaderPool::start(threads.get())
            .map_err(io_error("starting the reading threads", &self.directory))?;
        self.options.read_ahead_threads = threads.get();
        Ok(())
    }

    /// Makes every block applied so far durable.
    ///
    /// # Errors
    ///
    /// A storage error; the engine then stops.
    pub fn flush(&mut self) -> Result<(), EngineError> {
        self.finish_run_write()?;
        let synced = self.sync_chain();
        if let Err(failure) = &synced {
            self.stop(failure);
        }
        synced
    }

    /// Syncs the closed journals not yet covered by a durable base, then the current one.
    fn sync_chain(&mut self) -> Result<(), EngineError> {
        for closed in &mut self.closed_journals {
            if let Some(file) = closed.file.take() {
                file.sync(&self.faults)?;
            }
        }
        let last_sequence = self.coin_set.last_commit.sequence;
        self.journal.sync(last_sequence, &self.faults)?;
        self.synced_mark.write(last_sequence)
    }
}

/// A read-ahead the caller started for the next block, and the changes it is for.
pub(crate) struct PendingPrefetch {
    pub(crate) changes: Arc<BlockChanges>,
    pub(crate) ticket: ReadTicket,
}

/// What opening read besides the recovered state.
struct OpenedParts<'directory> {
    directory: &'directory Path,
    obfuscation: ObfuscationKey,
    options: PageStoreOptions,
    faults: FaultPlan,
    manifest: Manifest,
    manifest_bytes: u64,
    file_numbers: FileNumbers,
    run_chunk_bytes: Arc<AtomicU64>,
    maintenance: Maintenance,
    readers: ReaderPool,
    directory_lock: DirectoryLock,
}

fn report_of(manifest: &Manifest, recovered: &Recovered) -> RecoveryReport {
    RecoveryReport {
        checkpoint_commit: manifest.commit,
        journal: recovered.replay.report.clone(),
        deleted_files: recovered.deleted_files.clone(),
        is_synced_mark_lost: recovered.synced_sequence.is_none(),
        was_table_rebuild_cut_short: false,
    }
}

/// Refuses a directory that holds no store, before anything is locked or read there.
pub(crate) fn expect_a_store(directory: &Path) -> Result<(), EngineError> {
    if holds_a_store(directory)? {
        return Ok(());
    }
    if has_lost_its_manifest(directory)? {
        return Err(EngineError::ManifestMissing {
            path: directory.to_path_buf(),
        });
    }
    if !has_been_locked(directory)? {
        return Err(EngineError::NoManifest {
            path: directory.to_path_buf(),
        });
    }
    // Another program may be creating one there: its lock says so.
    Ok(())
}

/// The key of `directory` (none for a directory in clear) and its manifest, with the
/// manifest's size. A manifest that reads only with a key its directory no longer holds
/// is reported as a lost key ([`EngineError::ObfuscationKeyMissing`]).
pub(crate) fn read_key_and_manifest(
    directory: &Path,
) -> Result<(ObfuscationKey, Manifest, u64), EngineError> {
    let stored_key = read_key_in(directory)?;
    let obfuscation = stored_key.unwrap_or(ObfuscationKey::NONE);
    let read = read_manifest(directory, obfuscation);
    let is_keyless_bad_magic =
        stored_key.is_none() && read == Err(EngineError::Manifest(ManifestError::BadMagic));
    if is_keyless_bad_magic && manifest_reads_with_a_lost_key(directory)? {
        return Err(EngineError::ObfuscationKeyMissing {
            path: directory.join(OBFUSCATION_KEY_FILE_NAME),
        });
    }
    let (manifest, manifest_bytes) = read?.ok_or_else(|| EngineError::NoManifest {
        path: directory.to_path_buf(),
    })?;
    Ok((obfuscation, manifest, manifest_bytes))
}

/// The journals replay kept: the last one reopened for appending, the others closed (and
/// synced by the recovery).
type ReopenedChain = (JournalWriter, Option<u64>, Vec<ClosedJournal>);

fn reopen_chain(
    replay: &ChainReplay,
    is_directory_synced: bool,
    obfuscation: ObfuscationKey,
) -> Result<ReopenedChain, EngineError> {
    let Some((last, earlier)) = replay.kept.split_last() else {
        return Err(EngineError::CheckpointUnitMissing {
            expected_sequence: replay.report.last_commit.sequence,
        });
    };
    let mut closed_journals = Vec::with_capacity(earlier.len());
    for kept in earlier {
        closed_journals.push(ClosedJournal {
            path: kept.path.clone(),
            file: None,
            length_bytes: kept.valid_length_bytes,
            first_sequence: kept.first_sequence,
        });
    }
    let journal = JournalWriter::reopen(
        &last.path,
        last.valid_length_bytes,
        is_directory_synced,
        obfuscation,
    )?;
    Ok((journal, last.first_sequence, closed_journals))
}

impl Drop for PageStore {
    /// Lets a held maintenance step go, so that the maintenance thread can stop; the
    /// thread is then joined when its field is dropped, before the directory lock.
    fn drop(&mut self) {
        self.faults.release();
    }
}

impl UtxoStore for PageStore {
    fn apply_block(&mut self, changes: &BlockChanges) -> Result<SpentCoins, ApplyError> {
        let tag = BlockTag {
            height: self.coin_set.last_commit.tag.height.saturating_add(1),
            block_hash: [0; 32],
        };
        self.apply_block_at(changes, tag)
    }

    fn undo_block(
        &mut self,
        changes: &BlockChanges,
        spent_coins: &SpentCoins,
    ) -> Result<(), ApplyError> {
        let tag = self.coin_set.last_commit.tag;
        let tag_before = BlockTag {
            height: tag.height.saturating_sub(1),
            block_hash: [0; 32],
        };
        self.undo_block_at(changes, spent_coins, tag, tag_before)
    }

    fn apply_tagged_block(
        &mut self,
        changes: &BlockChanges,
        tag: BlockTag,
    ) -> Result<SpentCoins, ApplyError> {
        self.apply_block_at(changes, tag)
    }

    fn undo_tagged_block(
        &mut self,
        changes: &BlockChanges,
        spent_coins: &SpentCoins,
        tag: BlockTag,
        tag_before: BlockTag,
    ) -> Result<(), ApplyError> {
        self.undo_block_at(changes, spent_coins, tag, tag_before)
    }

    fn coin(&self, outpoint: &OutPoint) -> Result<Option<Coin>, ApplyError> {
        PageStore::coin(self, outpoint)
    }

    fn coin_count(&self) -> usize {
        PageStore::coin_count(self)
    }
}
