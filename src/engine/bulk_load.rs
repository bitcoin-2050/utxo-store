// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Creating a store from a whole set, given in key order: a snapshot or a rebuild. The coins
//! younger than the young age go to the young zone, the others to segments written in one pass;
//! then the journal, the manifest, and an ordinary opening that reads every page back, or one
//! that adopts what the load wrote ([`BulkLoad::finish_adopting_written`]).

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::coin_page::StoredCoin;
use crate::contract::{Coin, OutPoint, starts_with_op_return};
use crate::engine::directory_lock::DirectoryLock;
use crate::engine::error::EngineError;
use crate::engine::fault::{FaultPlan, WriteStep};
use crate::engine::files::{
    DiskSync, FileNumbers, UnsyncedFile, create_directory, put_manifest_in_place, sync_directory,
    sync_new_name, sync_together, write_manifest_beside,
};
use crate::engine::hashed_key::KeyHasher;
use crate::engine::journal_file::JournalWriter;
use crate::engine::journal_format::{BlockTag, UnitCommit};
use crate::engine::key::shortest_separator;
use crate::engine::manifest::{Manifest, SegmentEntry};
use crate::engine::obfuscation::{ObfuscationKey, create_key_in};
use crate::engine::options::PageStoreOptions;
use crate::engine::recovery::AdoptedSegments;
use crate::engine::segment_file::{FileTarget, SegmentWriter, WrittenSegment};
use crate::engine::segment_format::SegmentNumber;
use crate::engine::statistics::RecoveryReport;
use crate::engine::store::PageStore;
use crate::engine::synced_mark::SyncedMark;
use crate::engine::table_file::write_unsynced_table_file;
use crate::engine::txid_filter::TxidFilterBuilder;
use crate::engine::unfinished_load::{take_for_a_load, unmark};
use crate::engine::young::YoungZone;
use crate::script_table::ScriptTable;

/// The file number of the table of a new engine; segments and journals follow.
pub(super) const FIRST_TABLE_FILE_NUMBER: u64 = 1;

/// An engine being filled from a whole set.
pub struct BulkLoad {
    directory: PathBuf,
    pub(super) options: PageStoreOptions,
    pub(super) table: Arc<ScriptTable>,
    base: BlockTag,
    filter_builder: TxidFilterBuilder,
    pub(super) file_numbers: FileNumbers,
    pub(super) writer: Option<SegmentWriter>,
    pub(super) written: Vec<WrittenSegment>,
    /// The files of `written`, until the end of the load.
    unsynced_segments: Vec<UnsyncedFile>,
    /// The other files written so far: the key and the table.
    unsynced_files: Vec<UnsyncedFile>,
    pub(super) faults: FaultPlan,
    pub(super) young: YoungZone,
    pub(super) young_from_height: u32,
    pub(super) last_pushed: Option<OutPoint>,
    /// The last coin that went to a segment.
    pub(super) last_cold: Option<OutPoint>,
    /// The key every file of the load is obfuscated by.
    obfuscation: ObfuscationKey,
    /// The bytes of the table's file, for an opening that adopts the table.
    table_size_bytes: u64,
    /// Held for the whole load, then handed to the engine opened at its end.
    pub(crate) directory_lock: DirectoryLock,
}

/// Refuses a coin that no block brings to a set. A script too long is refused where it is written.
pub(super) fn check_is_spendable(outpoint: &OutPoint, coin: &Coin) -> Result<(), EngineError> {
    if starts_with_op_return(&coin.script_pubkey) {
        return Err(EngineError::CoinNeverSpendable {
            outpoint: *outpoint,
        });
    }
    Ok(())
}

impl fmt::Debug for BulkLoad {
    /// Where it writes, the block of the set and its last coin: the rest is as large as the set.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BulkLoad")
            .field("directory", &self.directory)
            .field("base", &self.base)
            .field("last_pushed", &self.last_pushed)
            .finish_non_exhaustive()
    }
}

impl BulkLoad {
    /// Starts an engine in `directory`, for the set after block `base`, whose pages will refer to
    /// `table`. The directory must be empty or absent, or hold what an earlier load left when it was cut
    /// before its end: that is deleted, and the load starts again.
    ///
    /// # Errors
    ///
    /// [`EngineError::DirectoryNotEmpty`]: it holds a store, or files of yours.
    /// [`EngineError::DirectoryLocked`], or a storage error.
    pub fn create(
        directory: &Path,
        table: ScriptTable,
        base: BlockTag,
        options: PageStoreOptions,
    ) -> Result<BulkLoad, EngineError> {
        let given_new_names = create_directory(directory)?;
        let directory_lock = take_for_a_load(directory)?;
        // The mark is on the disk before any file that it speaks for.
        let faults = options.fault_plan();
        let mut names: Vec<DiskSync<'_>> = vec![Box::new(|| sync_directory(directory, &faults))];
        for above in &given_new_names {
            names.push(Box::new(|| sync_new_name(above, &faults)));
        }
        sync_together(names)?;
        faults.check(WriteStep::LoadKeyWrite)?;
        let new_key = create_key_in(directory, options.file_obfuscation)?;
        let obfuscation = new_key.key;
        let (table_file, table_size_bytes) = write_unsynced_table_file(
            directory,
            FIRST_TABLE_FILE_NUMBER,
            &table,
            &faults,
            obfuscation,
        )?;
        let unsynced_files = new_key.unsynced.into_iter().chain([table_file]).collect();
        let young_from_height = base
            .height
            .saturating_sub(options.young_age_blocks)
            .saturating_add(1);
        let filter_builder = TxidFilterBuilder {
            key_hasher: KeyHasher::default(),
            layout: options.txid_filter,
        };
        Ok(BulkLoad {
            directory: directory.to_path_buf(),
            options,
            table: Arc::new(table),
            base,
            filter_builder,
            file_numbers: FileNumbers::starting_at(FIRST_TABLE_FILE_NUMBER + 1),
            writer: None,
            written: Vec::new(),
            unsynced_segments: Vec::new(),
            unsynced_files,
            faults,
            young: YoungZone::default(),
            young_from_height,
            last_pushed: None,
            last_cold: None,
            obfuscation,
            table_size_bytes,
            directory_lock,
        })
    }

    /// Adds the next coin; coins come in strictly increasing key order.
    ///
    /// # Errors
    ///
    /// [`EngineError::KeysOutOfOrder`], [`EngineError::CoinNeverSpendable`], or a storage error.
    pub fn push(&mut self, outpoint: OutPoint, coin: Coin) -> Result<(), EngineError> {
        check_is_spendable(&outpoint, &coin)?;
        if let Some(previous) = self.last_pushed
            && previous >= outpoint
        {
            return Err(EngineError::KeysOutOfOrder {
                previous,
                next: outpoint,
            });
        }
        self.last_pushed = Some(outpoint);
        if coin.height >= self.young_from_height {
            self.young.insert_loaded(outpoint, coin);
            return Ok(());
        }
        self.push_cold(&StoredCoin { outpoint, coin })
    }

    /// Where the load's segments go, and the key they are obfuscated by.
    pub(super) fn file_target(&self) -> FileTarget<'_> {
        FileTarget {
            directory: &self.directory,
            page_target_bytes: self.options.page_target_bytes,
            obfuscation: self.obfuscation,
            filter_builder: &self.filter_builder,
        }
    }

    fn push_cold(&mut self, stored: &StoredCoin) -> Result<(), EngineError> {
        let lower_bound = self.next_lower_bound(&stored.outpoint)?;
        if let Some(lower_bound) = lower_bound {
            self.start_segment(lower_bound)?;
        }
        self.last_cold = Some(stored.outpoint);
        let Some(writer) = self.writer.as_mut() else {
            return Ok(());
        };
        writer.push(stored)
    }

    /// The lower bound of a new segment when `next` must start one, after finishing the
    /// current one; `None` when `next` goes to the current segment.
    fn next_lower_bound(&mut self, next: &OutPoint) -> Result<Option<Vec<u8>>, EngineError> {
        let Some(writer) = self.writer.take() else {
            return Ok(Some(self.lower_bound_from(next)));
        };
        let is_full = writer.size_estimate_bytes() >= self.options.segment_target_bytes;
        let last_key = writer.last_key();
        let is_new_txid = last_key.is_none_or(|last| last.txid != next.txid);
        let Some(last) = last_key.filter(|_| is_full && is_new_txid) else {
            self.writer = Some(writer);
            return Ok(None);
        };
        self.end_segment(writer)?;
        Ok(Some(shortest_separator(&last, next)))
    }

    fn start_segment(&mut self, lower_bound: Vec<u8>) -> Result<(), EngineError> {
        self.faults.check(WriteStep::LoadSegmentWrite)?;
        let number = SegmentNumber(self.file_numbers.take()?);
        let table = (Arc::clone(&self.table), FIRST_TABLE_FILE_NUMBER);
        let target = self.file_target();
        self.writer = Some(SegmentWriter::create(target, number, lower_bound, table)?);
        Ok(())
    }

    /// Ends the segment `writer` writes; its file is synced with the others.
    pub(super) fn end_segment(&mut self, writer: SegmentWriter) -> Result<(), EngineError> {
        let (written, unsynced) = writer.finish_unsynced()?;
        self.add_segment(written, unsynced);
        Ok(())
    }

    pub(super) fn add_segment(&mut self, written: WrittenSegment, unsynced: UnsyncedFile) {
        self.written.push(written);
        self.unsynced_segments.push(unsynced);
    }

    /// Brings every file of the load, and their names, to the disk for good. All together: a sync makes
    /// every thread that writes wait, and the segments synced as they came took longer.
    fn sync_files(&mut self, ending: LoadEnding) -> Result<(), EngineError> {
        let LoadEnding {
            journal,
            synced_mark,
            manifest_beside,
        } = ending;
        let faults = &self.faults;
        let mut syncs: Vec<DiskSync<'_>> = Vec::new();
        for segment in std::mem::take(&mut self.unsynced_segments) {
            syncs.push(Box::new(|| {
                faults.check(WriteStep::LoadSegmentSync)?;
                segment.sync_and_note(faults)
            }));
        }
        for file in std::mem::take(&mut self.unsynced_files) {
            syncs.push(Box::new(|| file.sync_and_note(faults)));
        }
        syncs.push(Box::new(|| journal.sync_new_file(faults)));
        syncs.push(Box::new(|| synced_mark.sync(faults)));
        syncs.push(Box::new(|| manifest_beside.sync_and_note(faults)));
        syncs.push(Box::new(|| {
            faults.check(WriteStep::LoadDirectorySync)?;
            sync_directory(&self.directory, faults)
        }));
        sync_together(syncs)
    }

    /// The lower bound of a segment that starts with `first`, after those already written.
    pub(super) fn lower_bound_from(&self, first: &OutPoint) -> Vec<u8> {
        self.last_cold
            .map_or_else(Vec::new, |last| shortest_separator(&last, first))
    }

    /// Writes the last segment, the journal with the young zone, and the manifest, then
    /// opens the engine, which reads every page back. The opening takes over the load's
    /// lock: the directory is never free between the two. The load lets its table, its
    /// segments' directories and filters, and its young zone go first: the opening reads
    /// them back from the files, and the two never stand in memory at once.
    ///
    /// # Errors
    ///
    /// A storage error, or any error the opening finds.
    pub fn finish(mut self) -> Result<(PageStore, RecoveryReport), EngineError> {
        self.write_ending()?;
        let (directory, options, directory_lock) = self.into_opening();
        PageStore::open_locked(&directory, options, directory_lock, None)
    }

    /// [`BulkLoad::finish`], the opening adopting the table and the segments the load
    /// wrote and still holds, their directories of pages and their filters, rather than
    /// reading every page back, which takes seconds on a set of mainnet's size: the load
    /// encoded and checked each page as it wrote it. The caller vouches for the files written:
    /// a walk of the whole set right after ([`PageStore::coin_walk_snapshot`]), to compare its
    /// hash with the one expected, reads every page. The journal is replayed as an opening
    /// replays it.
    ///
    /// # Errors
    ///
    /// A storage error, or any error the opening finds.
    pub fn finish_adopting_written(self) -> Result<(PageStore, RecoveryReport), EngineError> {
        let (adopted, opening) = self.write_and_hand_over()?;
        let (directory, options, directory_lock) = opening;
        PageStore::open_locked(&directory, options, directory_lock, Some(adopted))
    }

    /// Writes the ending, then hands over what the load wrote and still holds, and what
    /// the opening needs ([`BulkLoad::into_opening`]).
    fn write_and_hand_over(mut self) -> Result<(AdoptedSegments, Opening), EngineError> {
        self.write_ending()?;
        let adopted = AdoptedSegments {
            key_hasher: self.filter_builder.key_hasher.clone(),
            table_file_number: FIRST_TABLE_FILE_NUMBER,
            table: Arc::clone(&self.table),
            table_size_bytes: self.table_size_bytes,
            segments: std::mem::take(&mut self.written)
                .into_iter()
                .map(|written| written.cold)
                .collect(),
        };
        Ok((adopted, self.into_opening()))
    }

    /// Writes the last segment, the journal with the young zone and the manifest, beside its place, which it
    /// takes once every file is synced.
    fn write_ending(&mut self) -> Result<(), EngineError> {
        if self.writer.is_none() && self.written.is_empty() {
            self.start_segment(Vec::new())?;
        }
        if let Some(writer) = self.writer.take() {
            self.end_segment(writer)?;
        }
        let journal_number = self.file_numbers.take()?;
        let commit = UnitCommit {
            sequence: 0,
            tag: self.base,
        };
        self.faults.check(WriteStep::LoadJournalWrite)?;
        let (directory, obfuscation) = (&self.directory, self.obfuscation);
        let journal = JournalWriter::write_checkpoint(
            directory,
            journal_number,
            &self.young,
            commit,
            obfuscation,
        )?;
        let synced_mark = SyncedMark::start(directory, commit.sequence, None, obfuscation)?;
        let manifest = Manifest {
            commit,
            next_file_number: self.file_numbers.peek(),
            journal_file_number: journal_number,
            table_file_number: FIRST_TABLE_FILE_NUMBER,
            merge_cursor: Vec::new(),
            segments: self.written.iter().map(segment_entry).collect(),
            merged_through_runs: Vec::new(),
            runs: Vec::new(),
            coin_count_at_commit: None,
        };
        // Its size is the opening's to read again.
        let (manifest_beside, _) =
            write_manifest_beside(directory, &manifest, &self.faults, obfuscation)?;
        self.sync_files(LoadEnding {
            journal,
            synced_mark,
            manifest_beside,
        })?;
        put_manifest_in_place(&self.directory, &self.faults)?;
        unmark(&self.directory)
    }

    /// What the opening needs of the load: its directory, its options and its lock;
    /// everything else the load held is dropped on return.
    fn into_opening(self) -> Opening {
        (self.directory, self.options, self.directory_lock)
    }
}

/// The last files a load writes, to sync with the others.
struct LoadEnding {
    journal: JournalWriter,
    synced_mark: SyncedMark,
    manifest_beside: UnsyncedFile,
}

/// What an opening needs of a bulk load: its directory, its options and its lock.
type Opening = (PathBuf, PageStoreOptions, DirectoryLock);

fn segment_entry(written: &WrittenSegment) -> SegmentEntry {
    SegmentEntry {
        number: written.cold.number,
        lower_bound: written.cold.lower_bound.clone(),
        file_size_bytes: written.cold.file_size_bytes,
        table_file_number: written.cold.table_file_number,
    }
}

/// The guards of an opening that adopts what a bulk load wrote: what the load hands over
/// must be what the manifest and the files say.
#[cfg(test)]
mod adoption_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        reason = "test helpers: a failure is the test failure, with its location"
    )]

    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{BulkLoad, FIRST_TABLE_FILE_NUMBER, Opening};
    use crate::contract::{Coin, OutPoint};
    use crate::engine::error::EngineError;
    use crate::engine::journal_format::BlockTag;
    use crate::engine::key::coin_key;
    use crate::engine::obfuscation::FileObfuscation;
    use crate::engine::options::PageStoreOptions;
    use crate::engine::recovery::AdoptedSegments;
    use crate::engine::script_census::ScriptCensus;
    use crate::engine::segment_file::segment_file_name;
    use crate::engine::store::PageStore;

    /// Coins enough for several segments of [`small_options`].
    const COIN_COUNT: u32 = 600;

    fn scratch_directory(name: &str) -> PathBuf {
        let directory = crate::test_folders::own_folder()
            .join(format!("utxo-store-adoption-{}-{name}", std::process::id()));
        fs::remove_dir_all(&directory).ok();
        directory
    }

    /// Pages and segments small enough for a few hundred coins to fill several segments.
    fn small_options() -> PageStoreOptions {
        PageStoreOptions {
            page_target_bytes: 512,
            segment_target_bytes: 6 * 1024,
            young_age_blocks: 3,
            file_obfuscation: FileObfuscation::Clear,
            ..PageStoreOptions::default()
        }
    }

    /// The height of the coins: far below the base, so that none stays young.
    const COIN_HEIGHT: u32 = 1;
    /// The base the load stands at.
    const BASE_HEIGHT: u32 = 1_000;

    /// `COIN_COUNT` coins, in key order, each paying a script of its own (a pay-to-key-
    /// hash script of 25 bytes), so that the pages fill several segments.
    fn coins() -> Vec<(OutPoint, Coin)> {
        let mut coins = Vec::new();
        for number in 0..COIN_COUNT {
            let mut txid = [0_u8; 32];
            txid[..4].copy_from_slice(&number.to_le_bytes());
            let mut script_pubkey = vec![0x76, 0xa9, 0x14];
            script_pubkey.extend(txid[..20].iter().map(|byte| byte ^ 0x5a));
            script_pubkey.extend([0x88, 0xac]);
            let outpoint = OutPoint {
                txid,
                output_index: 0,
            };
            let coin = Coin {
                height: COIN_HEIGHT,
                is_coinbase: false,
                amount_sats: u64::from(number) + 1,
                script_pubkey: script_pubkey.into(),
            };
            coins.push((outpoint, coin));
        }
        coins.sort_by_key(|(outpoint, _coin)| coin_key(outpoint));
        coins
    }

    /// A bulk load of [`coins`] in `directory`, written, its hand-over taken.
    fn handed_over(directory: &Path) -> (AdoptedSegments, Opening) {
        let coins = coins();
        let mut census = ScriptCensus::default();
        for (_outpoint, coin) in &coins {
            census.add(&coin.script_pubkey);
        }
        let mut ranking = census.into_ranking();
        for (_outpoint, coin) in &coins {
            ranking.offer(&coin.script_pubkey);
        }
        let table = ranking.into_table().unwrap();
        let base = BlockTag {
            height: BASE_HEIGHT,
            block_hash: [0xba; 32],
        };
        let mut load = BulkLoad::create(directory, table, base, small_options()).unwrap();
        for (outpoint, coin) in coins {
            load.push(outpoint, coin).unwrap();
        }
        let handed = load.write_and_hand_over().unwrap();
        assert!(handed.0.segments.len() >= 2, "several segments to adopt");
        handed
    }

    fn open_with(adopted: AdoptedSegments, opening: Opening) -> Result<(), EngineError> {
        let (directory, options, directory_lock) = opening;
        PageStore::open_locked(&directory, options, directory_lock, Some(adopted)).map(|_opened| ())
    }

    #[test]
    fn breaking_adopted_segments_fewer_than_named_are_refused() {
        let directory = scratch_directory("fewer");
        let (mut adopted, opening) = handed_over(&directory);
        let named_count = adopted.segments.len();
        adopted.segments.pop();

        let opened = open_with(adopted, opening);

        assert!(
            matches!(
                opened,
                Err(EngineError::AdoptedSegmentsMismatch { adopted_count, named_count: named })
                    if adopted_count == named_count - 1 && named == named_count
            ),
            "{opened:?}"
        );
        fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn breaking_an_adopted_segment_of_another_number_is_refused_by_its_number() {
        let directory = scratch_directory("number");
        let (mut adopted, opening) = handed_over(&directory);
        let first_number = adopted.segments[0].number;
        let second_number = adopted.segments[1].number;
        adopted.segments.swap(0, 1);

        let opened = open_with(adopted, opening);

        assert!(
            matches!(
                opened,
                Err(EngineError::AdoptedSegmentNumber { adopted: refused, named })
                    if refused == second_number && named == first_number
            ),
            "{opened:?}"
        );
        fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn breaking_an_adopted_segment_file_cut_short_is_refused_with_its_size() {
        let directory = scratch_directory("cut");
        let (adopted, opening) = handed_over(&directory);
        let number = adopted.segments[0].number;
        let expected_bytes = adopted.segments[0].file_size_bytes;
        let path = directory.join(segment_file_name(number));
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(expected_bytes - 1).unwrap();

        let opened = open_with(adopted, opening);

        assert!(
            matches!(
                opened,
                Err(EngineError::SegmentFileSize { number: refused, expected_bytes: expected, found_bytes })
                    if refused == number && expected == expected_bytes && found_bytes == expected_bytes - 1
            ),
            "{opened:?}"
        );
        fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn breaking_a_state_naming_another_table_than_the_adopted_one_is_refused() {
        let directory = scratch_directory("table");
        let (mut adopted, opening) = handed_over(&directory);
        adopted.table_file_number = 99;

        let opened = open_with(adopted, opening);

        assert!(
            matches!(
                opened,
                Err(EngineError::AdoptedTableMismatch { adopted: 99, named })
                    if named == FIRST_TABLE_FILE_NUMBER
            ),
            "{opened:?}"
        );
        fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn breaking_an_adopted_table_file_of_another_size_is_refused() {
        let directory = scratch_directory("table-size");
        let (mut adopted, opening) = handed_over(&directory);
        let written_bytes = adopted.table_size_bytes;
        adopted.table_size_bytes = written_bytes + 1;

        let opened = open_with(adopted, opening);

        assert!(
            matches!(
                opened,
                Err(EngineError::AdoptedTableFileSize { number, expected_bytes, found_bytes })
                    if number == FIRST_TABLE_FILE_NUMBER
                        && expected_bytes == written_bytes + 1
                        && found_bytes == written_bytes
            ),
            "{opened:?}"
        );
        fs::remove_dir_all(&directory).ok();
    }
}
