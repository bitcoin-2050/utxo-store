// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Sorted runs, the level 0 of the store under
//! [`YoungZonePolicy::SortedRuns`](crate::YoungZonePolicy::SortedRuns).
//!
//! A sorted run is a young zone frozen at a unit, or the write of a cache in front of the engine,
//! written whole by the maintenance thread, chunk by chunk (`run_source.rs`): its coins as
//! segments (the format and writer of the merges, from the smallest key), its tombstones as a
//! deletion list (`deletion_list.rs`).
//!
//! A run answers for a key with what its frozen zone held: the coin, written again after a
//! tombstone when a block replaced an older coin (the young zone's invariant, `young.rs`);
//! else the deletion of an older layer's coin; else nothing, and the next older layer
//! answers. Runs are read newest first, before the segments.

use std::sync::Arc;

use crate::coin_page::RawCoin;
use crate::contract::{ApplyError, Coin, OutPoint};
use crate::engine::cold::{ColdSegment, PageSource, segment_admitting};
use crate::engine::deletion_list::{DeletionList, DeletionWriter, deletion_list_file_name};
use crate::engine::error::{EngineError, io_error};
use crate::engine::fault::WriteStep;
use crate::engine::hashed_key::HashedOutPoint;
use crate::engine::journal_format::UnitCommit;
use crate::engine::key::coin_key;
use crate::engine::merge::{MergeContext, MergeOutput};
use crate::engine::open_files::OpenFiles;
use crate::engine::segment_file::{WrittenSegment, segment_file_name};
use crate::engine::segment_format::{PageAddress, SegmentNumber};
use crate::held_files;

/// What a run says of a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RunAnswer {
    /// The run holds the coin.
    Live(Coin),
    /// The run deletes the coin an older layer holds.
    Deleted,
    /// The run says nothing of the key.
    Absent,
}

/// A sorted run, written and synced.
#[derive(Debug, Clone)]
pub(crate) struct SortedRun {
    /// The young zone's last unit it holds.
    pub(crate) commit: UnitCommit,
    /// Its coins, in non-overlapping segments covering every key.
    pub(crate) coins: Vec<Arc<ColdSegment>>,
    /// Its deletions; its number numbers the run, in the order runs are written.
    pub(crate) deletions: DeletionList,
}

impl SortedRun {
    /// The run's number: newer runs have larger numbers.
    pub(crate) fn number(&self) -> SegmentNumber {
        self.deletions.number
    }

    /// Whether the run may hold a coin of `key`'s txid: false is certain.
    pub(crate) fn may_hold_txid_of(&self, key: &HashedOutPoint) -> bool {
        let coin_key_bytes = coin_key(&key.outpoint);
        segment_admitting(&self.coins, &coin_key_bytes)
            .is_some_and(|segment| segment.filter.may_contain(key.txid_hash))
    }

    /// Whether the run may hold the coin of `key` or its deletion: false is certain.
    pub(crate) fn may_say_something_of(&self, key: &HashedOutPoint) -> bool {
        self.may_hold_txid_of(key) || self.deletions.may_hold(key)
    }

    /// The page of the run's coins that would hold `outpoint`.
    pub(crate) fn coin_address_for(&self, outpoint: &OutPoint) -> Option<PageAddress> {
        let key = coin_key(outpoint);
        let segment = segment_admitting(&self.coins, &key)?;
        let page_position = segment.directory.page_for(&key)?;
        segment.directory.address(segment.number, page_position)
    }

    /// What the run says of `key`, its pages read through `source`.
    ///
    /// # Errors
    ///
    /// A page that cannot be read or decoded.
    pub(crate) fn answer(
        &self,
        key: &HashedOutPoint,
        source: &dyn PageSource,
    ) -> Result<RunAnswer, ApplyError> {
        if let Some(coin) = self.live_coin(key, source)? {
            return Ok(RunAnswer::Live(coin));
        }
        let Some(address) = self.deletion_address_for(key) else {
            return Ok(RunAnswer::Absent);
        };
        if source.deletion_holds(address, &key.outpoint)? {
            return Ok(RunAnswer::Deleted);
        }
        Ok(RunAnswer::Absent)
    }

    /// The page of the run's coins that may hold the coin at `key`; `None` when none does.
    pub(crate) fn coin_page_that_may_hold(&self, key: &HashedOutPoint) -> Option<PageAddress> {
        if !self.may_hold_txid_of(key) {
            return None;
        }
        self.coin_address_for(&key.outpoint)
    }

    /// The page of the run's deletions that would hold `key`; `None` when none can.
    pub(crate) fn deletion_address_for(&self, key: &HashedOutPoint) -> Option<PageAddress> {
        if !self.deletions.may_hold(key) {
            return None;
        }
        self.deletions.address_for(&key.outpoint)
    }

    fn live_coin(
        &self,
        key: &HashedOutPoint,
        source: &dyn PageSource,
    ) -> Result<Option<Coin>, ApplyError> {
        if !self.may_hold_txid_of(key) {
            return Ok(None);
        }
        let coin_key_bytes = coin_key(&key.outpoint);
        let Some(segment) = segment_admitting(&self.coins, &coin_key_bytes) else {
            return Ok(None);
        };
        let Some(address) = self.coin_address_for(&key.outpoint) else {
            return Ok(None);
        };
        source.cold_coin(address, &key.outpoint, &segment.table)
    }

    /// The bytes of memory the run's directories and filters take.
    pub(crate) fn memory_bytes(&self) -> usize {
        let mut bytes = self.deletions.memory_bytes();
        for segment in &self.coins {
            bytes = bytes
                .saturating_add(segment.directory.memory_bytes())
                .saturating_add(segment.filter.memory_bytes());
        }
        bytes
    }

    /// The bytes of the run's files.
    pub(crate) fn file_bytes(&self) -> u64 {
        let mut bytes = self.deletions.file_size_bytes;
        for segment in &self.coins {
            bytes = bytes.saturating_add(segment.file_size_bytes);
        }
        bytes
    }
}

/// A run written by the maintenance thread, with its files open for reading.
pub(crate) struct WrittenRun {
    pub(crate) run: Arc<SortedRun>,
    /// The files of its coin segments and of its deletion list.
    pub(crate) files: OpenFiles,
}

/// Writes the deletion list of a run.
pub(crate) struct RunDeletionsWriter<'context> {
    context: &'context MergeContext,
    list: DeletionWriter,
}

impl<'context> RunDeletionsWriter<'context> {
    /// The list numbered `number`, started in `context`'s directory.
    ///
    /// # Errors
    ///
    /// The file cannot be created.
    pub(crate) fn create(
        context: &'context MergeContext,
        number: SegmentNumber,
    ) -> Result<RunDeletionsWriter<'context>, EngineError> {
        context.faults.check(WriteStep::DeletionListWrite)?;
        let list = DeletionWriter::create(
            &context.directory,
            number,
            context.page_target_bytes,
            context.obfuscation,
        )?;
        Ok(RunDeletionsWriter { context, list })
    }

    /// Adds the deletion of `outpoint`, after every deletion added before.
    ///
    /// # Errors
    ///
    /// The list cannot be written, or the key does not follow the last one.
    pub(crate) fn push(&mut self, outpoint: &OutPoint) -> Result<(), EngineError> {
        let key = self.context.filter_builder.key_hasher.key(outpoint);
        self.list.push(&key)
    }

    /// Finishes the list, its file synced.
    ///
    /// # Errors
    ///
    /// A file that cannot be finished or synced.
    pub(crate) fn finish(self) -> Result<DeletionList, EngineError> {
        self.list.finish()
    }
}

/// Writes a sorted run: its coins and its deletions, each in key order, into their own
/// files, written side by side.
pub(crate) struct RunWriter<'context> {
    context: &'context MergeContext,
    coins: MergeOutput<'context>,
    deletions: RunDeletionsWriter<'context>,
}

impl<'context> RunWriter<'context> {
    /// A run started in `context`'s directory; `deletions_number`, its deletion list's, is the run's:
    /// the runs are read in the order of their numbers.
    ///
    /// # Errors
    ///
    /// The deletion list cannot be created.
    pub(crate) fn create(
        context: &'context MergeContext,
        deletions_number: SegmentNumber,
    ) -> Result<RunWriter<'context>, EngineError> {
        Ok(RunWriter {
            context,
            coins: MergeOutput::starting_at(context, Vec::new()),
            deletions: RunDeletionsWriter::create(context, deletions_number)?,
        })
    }

    /// Adds `coin` at `outpoint`, the next coin, after every coin added before.
    ///
    /// # Errors
    ///
    /// A segment that cannot be written, or a coin the current table cannot encode.
    pub(crate) fn push_coin(
        &mut self,
        outpoint: &OutPoint,
        coin: &Coin,
    ) -> Result<(), EngineError> {
        self.coins.emit_coin(outpoint, coin)
    }

    /// Adds the next coin as the current table stores it, after every coin added before.
    ///
    /// # Errors
    ///
    /// A segment that cannot be written.
    pub(crate) fn push_raw(&mut self, raw: &RawCoin<'_>) -> Result<(), EngineError> {
        self.coins.emit(raw)
    }

    /// Adds the deletion of `outpoint`, after every deletion added before.
    ///
    /// # Errors
    ///
    /// The list cannot be written, or the key does not follow the last one.
    pub(crate) fn push_deletion(&mut self, outpoint: &OutPoint) -> Result<(), EngineError> {
        self.deletions.push(outpoint)
    }

    /// Finishes the run, as holding the units up to `commit`, its files synced and open for
    /// reading.
    ///
    /// # Errors
    ///
    /// A file that cannot be finished, synced or opened.
    pub(crate) fn finish(self, commit: UnitCommit) -> Result<WrittenRun, EngineError> {
        let written_coins = self.coins.finish()?;
        let deletion_list = self.deletions.finish()?;
        WrittenRun::of_files(self.context, written_coins, deletion_list, commit)
    }
}

impl WrittenRun {
    /// The run of `written_coins`, in key order, and of `deletion_list`, both synced, as holding the
    /// units up to `commit`: its files are open for reading.
    ///
    /// # Errors
    ///
    /// A file that cannot be opened.
    pub(crate) fn of_files(
        context: &MergeContext,
        written_coins: Vec<WrittenSegment>,
        deletion_list: DeletionList,
        commit: UnitCommit,
    ) -> Result<WrittenRun, EngineError> {
        let directory = &context.directory;
        let mut files = OpenFiles::default();
        let mut coins = Vec::with_capacity(written_coins.len());
        for written in written_coins {
            let path = directory.join(segment_file_name(written.cold.number));
            let file = held_files::open(&path).map_err(io_error("opening run segment", &path))?;
            files.add_segment(&written.cold, file);
            coins.push(Arc::new(written.cold));
        }
        let deletions_number = deletion_list.number;
        let deletions_path = directory.join(deletion_list_file_name(deletions_number));
        let deletions_file = held_files::open(&deletions_path)
            .map_err(io_error("opening deletion list", &deletions_path))?;
        files.add_deletions(deletions_number, deletions_file);
        Ok(WrittenRun {
            run: Arc::new(SortedRun {
                commit,
                coins,
                deletions: deletion_list,
            }),
            files,
        })
    }
}
