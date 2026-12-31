// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Writing a segment file, opening one, and reading its pages.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use crate::coin_page::{
    CoinPageEncodeError, MAX_COIN_PAGE_SIZE_BYTES, PageBuilder, RawCoin, StoredCoin,
    find_coin_in_page_with_table,
};
use crate::contract::TXID_SIZE_BYTES;
use crate::contract::{ApplyError, Coin, OutPoint};
use crate::engine::cold::{ColdSegment, PageSource, damaged_page};
use crate::engine::deletion_list::page_holds;
use crate::engine::error::{EngineError, io_error};
use crate::engine::files::{MAX_SEGMENT_FILE_BYTES, UnsyncedFile};
use crate::engine::key::shortest_separator;
use crate::engine::manifest::SegmentEntry;
use crate::engine::obfuscation::ObfuscationKey;
use crate::engine::open_files::OpenFiles;
use crate::engine::page_cache::PageCache;
use crate::engine::paged_file::{PagedFile, PagedFileKind};
use crate::engine::positioned_read::PositionedRead;
use crate::engine::read_counts::{ReadCounters, ReadPurpose};
use crate::engine::segment_format::{
    PageAddress, PageLayout, SEGMENT_FOOTER_SIZE_BYTES, SegmentNumber,
};
use crate::engine::txid_filter::TxidFilterBuilder;
use crate::held_files;
use crate::page_record::{
    ContentKind, MAX_PAGE_ENVELOPE_SIZE_BYTES, open_record, record_size_bytes,
};
use crate::script_table::ScriptTable;
use crate::sizes::size_as_u64;

/// The extension of every segment file.
pub(crate) const SEGMENT_EXTENSION: &str = "segment";

/// The file name of segment `number`.
pub(crate) fn segment_file_name(number: SegmentNumber) -> String {
    format!("{:016x}.{SEGMENT_EXTENSION}", number.0)
}

/// A segment written and synced, as the engine will hold it.
#[derive(Debug)]
pub(crate) struct WrittenSegment {
    pub(crate) cold: ColdSegment,
}

/// Writes coins, in strictly increasing key order, into the pages of a new segment.
pub(crate) struct SegmentWriter {
    number: SegmentNumber,
    lower_bound: Vec<u8>,
    file: PagedFile,
    table: Arc<ScriptTable>,
    table_file_number: u64,
    page_target_bytes: usize,
    page: PageBuilder,
    page_first: Option<OutPoint>,
    page_last: Option<OutPoint>,
    previous_page_last: Option<OutPoint>,
    /// The txid of the last coin pushed, so that each txid is hashed once.
    last_txid: Option<[u8; TXID_SIZE_BYTES]>,
    /// The hash of each txid pushed, for the segment's filter: 8 bytes a txid, where the
    /// txids themselves took 32 (a 64 MiB segment holds about 1.5 million).
    txid_hashes: Vec<u64>,
    filter_builder: TxidFilterBuilder,
    coin_count: u64,
}

/// Where a new file goes and how its bytes are laid down: its directory, the size its
/// pages aim for, the key its bytes are obfuscated by, and the builder of its filter.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FileTarget<'directory> {
    pub(crate) directory: &'directory Path,
    pub(crate) page_target_bytes: usize,
    pub(crate) obfuscation: ObfuscationKey,
    pub(crate) filter_builder: &'directory TxidFilterBuilder,
}

impl SegmentWriter {
    /// A new, empty segment file, as `target` says.
    pub(crate) fn create(
        target: FileTarget<'_>,
        number: SegmentNumber,
        lower_bound: Vec<u8>,
        table: (Arc<ScriptTable>, u64),
    ) -> Result<SegmentWriter, EngineError> {
        let FileTarget {
            directory,
            page_target_bytes,
            obfuscation,
            filter_builder,
        } = target;
        let (table, table_file_number) = table;
        let path = directory.join(segment_file_name(number));
        let kind = PagedFileKind::Segment;
        Ok(SegmentWriter {
            number,
            lower_bound,
            file: PagedFile::create(kind, number, path, page_target_bytes, obfuscation)?,
            table,
            table_file_number,
            page_target_bytes,
            page: PageBuilder::default(),
            page_first: None,
            page_last: None,
            previous_page_last: None,
            last_txid: None,
            txid_hashes: Vec::new(),
            filter_builder: filter_builder.clone(),
            coin_count: 0,
        })
    }

    /// Bytes of the records written so far and of the page being filled.
    pub(crate) fn size_estimate_bytes(&self) -> u64 {
        let pending = size_as_u64(self.page.size_bytes() + MAX_PAGE_ENVELOPE_SIZE_BYTES);
        let written = self.file.directory().records_end_bytes();
        written.saturating_add(pending)
    }

    /// The last coin pushed.
    pub(crate) fn last_key(&self) -> Option<OutPoint> {
        self.page_last.or(self.previous_page_last)
    }

    /// Adds the next coin, its script a reference when the table holds it.
    pub(crate) fn push(&mut self, stored: &StoredCoin) -> Result<(), EngineError> {
        let table = Arc::clone(&self.table);
        let raw = RawCoin::of_stored(stored, Some(&table)).map_err(EngineError::PageEncode)?;
        self.push_raw(&raw)
    }

    /// Adds the next coin as stored: a merge copies coins this way, without rebuilding
    /// them.
    pub(crate) fn push_raw(&mut self, raw: &RawCoin<'_>) -> Result<(), EngineError> {
        if let Some(previous) = self.last_key()
            && previous >= raw.outpoint
        {
            return Err(EngineError::KeysOutOfOrder {
                previous,
                next: raw.outpoint,
            });
        }
        if self.page.coin_count() > 0 && !self.has_room_for(raw) {
            self.write_page()?;
        }
        self.page.push(raw);
        self.page_first.get_or_insert(raw.outpoint);
        self.page_last = Some(raw.outpoint);
        if self.last_txid != Some(raw.outpoint.txid) {
            self.last_txid = Some(raw.outpoint.txid);
            let txid_hash = self.filter_builder.key_hasher.txid_hash(&raw.outpoint.txid);
            self.txid_hashes.push(txid_hash);
        }
        self.coin_count += 1;
        Ok(())
    }

    /// Whether the page being filled stays within its size with `raw`. A page that will have a block
    /// for itself is filled to its last byte: what it leaves is lost. The others stop as the first
    /// format does, at the most they could be.
    fn has_room_for(&self, raw: &RawCoin<'_>) -> bool {
        let most_bytes =
            self.page.size_bytes() + self.page.added_bytes(raw) + MAX_PAGE_ENVELOPE_SIZE_BYTES;
        if most_bytes <= self.page_target_bytes {
            return true;
        }
        match self.file.directory().layout() {
            PageLayout::EndToEnd => false,
            PageLayout::WithinBlocks => {
                record_size_bytes(self.page.exact_size_bytes_with(raw)) <= self.page_target_bytes
            }
        }
    }

    fn write_page(&mut self) -> Result<(), EngineError> {
        let (Some(first), Some(last)) = (self.page_first.take(), self.page_last.take()) else {
            return Ok(());
        };
        let separator = match self.previous_page_last {
            Some(previous_last) => shortest_separator(&previous_last, &first),
            None => Vec::new(),
        };
        let page = self.page.end_page();
        if page.len() > MAX_COIN_PAGE_SIZE_BYTES {
            return Err(EngineError::PageEncode(
                CoinPageEncodeError::PageAboveMaxSize {
                    size_bytes: page.len(),
                },
            ));
        }
        self.file
            .push_page(ContentKind::CoinPage, &separator, &page)?;
        self.previous_page_last = Some(last);
        Ok(())
    }

    /// Writes the last page and the directory, syncs the file, and returns the segment.
    pub(crate) fn finish(self) -> Result<WrittenSegment, EngineError> {
        let (written, unsynced) = self.finish_unsynced()?;
        unsynced.sync()?;
        Ok(written)
    }

    /// The same, but for the sync, which is left to the caller: no manifest may name the segment
    /// before it.
    pub(crate) fn finish_unsynced(mut self) -> Result<(WrittenSegment, UnsyncedFile), EngineError> {
        self.write_page()?;
        let ended = self.file.end()?;
        let filter = self.filter_builder.build_from_hashes(&self.txid_hashes);
        let written = WrittenSegment {
            cold: ColdSegment {
                number: self.number,
                lower_bound: self.lower_bound,
                directory: ended.directory,
                filter,
                coin_count: self.coin_count,
                file_size_bytes: ended.size_bytes,
                table: self.table,
                table_file_number: self.table_file_number,
                merged_through_run: 0,
            },
        };
        Ok((written, ended.unsynced))
    }
}

/// The file of the segment `entry` names, opened: of the size the manifest records, at
/// least a footer, at most [`MAX_SEGMENT_FILE_BYTES`]. What every opening checks, a read
/// segment's or an adopted one's.
pub(crate) fn open_segment_file_checked(
    directory: &Path,
    entry: &SegmentEntry,
) -> Result<File, EngineError> {
    let path = directory.join(segment_file_name(entry.number));
    let file = held_files::open(&path).map_err(io_error("opening segment", &path))?;
    let found_bytes = file
        .metadata()
        .map_err(io_error("reading segment size", &path))?
        .len();
    if found_bytes != entry.file_size_bytes || found_bytes < size_as_u64(SEGMENT_FOOTER_SIZE_BYTES)
    {
        return Err(EngineError::SegmentFileSize {
            number: entry.number,
            expected_bytes: entry.file_size_bytes,
            found_bytes,
        });
    }
    if found_bytes > MAX_SEGMENT_FILE_BYTES {
        return Err(EngineError::FileAboveBound {
            path,
            size_bytes: found_bytes,
            bound_bytes: MAX_SEGMENT_FILE_BYTES,
        });
    }
    Ok(file)
}

/// The segment files of an engine, read at random for lookups. Shared with the reading
/// threads: a merge's install makes a new version, and reads in flight keep the old one.
#[derive(Debug, Default, Clone)]
pub(crate) struct SegmentFiles {
    pub(crate) open: OpenFiles,
    /// The key the files' bytes are obfuscated by.
    pub(crate) obfuscation: ObfuscationKey,
    /// The engine's read counters, shared with its maintenance thread.
    pub(crate) read_counters: Arc<ReadCounters>,
    /// The pages kept in memory; none unless the options ask for it.
    pub(crate) page_cache: Option<Arc<PageCache>>,
}

impl SegmentFiles {
    /// What `search` finds in the page at `address`: from the memory if the page is kept there, or
    /// read into `record` and checked.
    pub(crate) fn search_page<Answer>(
        &self,
        address: PageAddress,
        kind: ContentKind,
        record: &mut Vec<u8>,
        search: impl FnOnce(&[u8]) -> Answer,
    ) -> Result<Answer, ApplyError> {
        let Some(page_cache) = &self.page_cache else {
            return self.read_page(address, kind, record).map(search);
        };
        if let Some(content) = page_cache.page(address, kind) {
            return Ok(search(&content));
        }
        let content = self.read_page(address, kind, record)?;
        page_cache.keep(address, kind, content);
        Ok(search(content))
    }

    /// The table that the pages of segment `number` refer to: the one it was written against, whatever
    /// table is in use now.
    ///
    /// # Errors
    ///
    /// The segment is not open.
    pub(crate) fn table_of(&self, number: SegmentNumber) -> Result<&ScriptTable, ApplyError> {
        self.open.table_of(number).ok_or_else(|| not_open(number))
    }

    /// Reads the page record at `address`, of coins or of deletions as `kind` says, into
    /// `record` (its memory reused from one read to the next) and returns the page inside it,
    /// envelope checked.
    pub(crate) fn read_page<'record>(
        &self,
        address: PageAddress,
        kind: ContentKind,
        record: &'record mut Vec<u8>,
    ) -> Result<&'record [u8], ApplyError> {
        let file = self
            .open
            .file(address.segment)
            .ok_or_else(|| not_open(address.segment))?;
        let size = usize::try_from(address.size_bytes).unwrap_or(usize::MAX);
        record.resize(size, 0);
        file.read_exact_at(record, address.offset_bytes)
            .map_err(|error| damaged_page(address, error))?;
        self.read_counters.count(ReadPurpose::Lookup, record.len());
        self.obfuscation.apply(record, address.offset_bytes);
        open_record(record, kind).map_err(|error| damaged_page(address, error))
    }
}

fn not_open(number: SegmentNumber) -> ApplyError {
    ApplyError::Storage {
        description: format!("segment {} is not open", number.0),
    }
}

impl PageSource for SegmentFiles {
    /// Searched where it was read, without a copy.
    fn cold_coin(
        &self,
        address: PageAddress,
        outpoint: &OutPoint,
        table: &ScriptTable,
    ) -> Result<Option<Coin>, ApplyError> {
        if let Some(page_cache) = &self.page_cache
            && let Some(page) = page_cache.coin_page(address)
            && let Some(groups) = page.groups()
        {
            return groups
                .find_coin(page.content(), table, outpoint)
                .map_err(|error| damaged_page(address, error));
        }
        let search = |content: &[u8]| find_coin_in_page_with_table(content, table, outpoint);
        self.search_page(address, ContentKind::CoinPage, &mut Vec::new(), search)?
            .map_err(|error| damaged_page(address, error))
    }

    fn deletion_holds(
        &self,
        address: PageAddress,
        outpoint: &OutPoint,
    ) -> Result<bool, ApplyError> {
        let search = |page: &[u8]| page_holds(page, outpoint);
        self.search_page(address, ContentKind::DeletionPage, &mut Vec::new(), search)
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::panic,
        reason = "helpers of the tests: a failure is the test failure, with its location"
    )]

    use std::fs;
    // `File`, `open_segment_file_checked` and `SegmentEntry` serve the test of the sizes alone,
    // which is for Unix.
    #[cfg(unix)]
    use std::fs::File;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    #[cfg(unix)]
    use super::open_segment_file_checked;
    use super::{FileTarget, SegmentWriter, segment_file_name};
    use crate::coin_page::{CoinPageEncodeError, PageBuilder, RawCoin, StoredCoin};
    use crate::contract::{Coin, OutPoint};
    use crate::engine::error::EngineError;
    use crate::engine::hashed_key::KeyHasher;
    #[cfg(unix)]
    use crate::engine::manifest::SegmentEntry;
    use crate::engine::obfuscation::ObfuscationKey;
    use crate::engine::segment_format::SegmentNumber;
    use crate::engine::txid_filter::{TxidFilterBuilder, TxidFilterLayout};
    use crate::script_table::ScriptTable;
    use crate::sizes::size_as_u64;

    const NUMBER: SegmentNumber = SegmentNumber(1);

    fn scratch_directory(name: &str) -> PathBuf {
        let name = format!("utxo-store-segment-{}-{name}", std::process::id());
        let directory = crate::test_folders::own_folder().join(name);
        fs::remove_dir_all(&directory).ok();
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    /// The coin of the transaction whose txid starts with `txid_start`, of a script kept whole.
    fn coin(txid_start: u16, script_size_bytes: usize) -> StoredCoin {
        let mut txid = [0; 32];
        txid[..2].copy_from_slice(&txid_start.to_be_bytes());
        StoredCoin {
            outpoint: OutPoint {
                txid,
                output_index: 0,
            },
            coin: Coin {
                height: 900_000,
                is_coinbase: false,
                amount_sats: 12_345,
                script_pubkey: vec![0x6a; script_size_bytes].into(),
            },
        }
    }

    fn writer_in(directory: &Path, page_target_bytes: usize) -> SegmentWriter {
        let filter_builder = TxidFilterBuilder {
            key_hasher: KeyHasher::default(),
            layout: TxidFilterLayout::Blocked,
        };
        let target = FileTarget {
            directory,
            page_target_bytes,
            obfuscation: ObfuscationKey::NONE,
            filter_builder: &filter_builder,
        };
        let table = (Arc::new(ScriptTable::default()), 0);
        SegmentWriter::create(target, NUMBER, Vec::new(), table).unwrap()
    }

    /// A page smaller than a block ends where the most it could be would pass its size: the 17 bytes around
    /// it count.
    #[test]
    fn derived_a_small_page_ends_before_the_most_it_could_be() {
        const PAGE_TARGET_BYTES: usize = 1_000;
        const AROUND_A_PAGE_BYTES: usize = 17;
        let directory = scratch_directory("small-pages");
        let mut writer = writer_in(&directory, PAGE_TARGET_BYTES);
        let mut page = PageBuilder::default();
        let empty_bytes = page.size_bytes() + AROUND_A_PAGE_BYTES;
        assert_eq!(writer.size_estimate_bytes(), size_as_u64(empty_bytes));
        let mut expected_page_count = 1;
        // Of every size that leaves a page a few bytes short of full.
        for (txid_start, script_bytes) in (0..600).zip((3..80).cycle()) {
            let stored = coin(txid_start, script_bytes);
            let raw = RawCoin::of_stored(&stored, None).unwrap();
            let most_bytes = page.size_bytes() + page.added_bytes(&raw) + AROUND_A_PAGE_BYTES;
            if most_bytes > PAGE_TARGET_BYTES {
                expected_page_count += 1;
                page.end_page();
            }
            page.push(&raw);
            writer.push(&stored).unwrap();
        }
        let written = writer.finish().unwrap();
        assert_eq!(written.cold.directory.page_count(), expected_page_count);
        fs::remove_dir_all(&directory).unwrap();
    }

    /// A page is at most 65,536 bytes, whatever the size asked for: one of them exactly is written.
    #[test]
    fn breaking_a_page_above_the_largest_is_refused_with_its_size() {
        const LARGEST_PAGE_BYTES: usize = 65_536;
        let directory = scratch_directory("largest-page");
        let coins_with = |last_script_bytes| {
            let mut coins: Vec<StoredCoin> = (0..6).map(|start| coin(start, 10_000)).collect();
            coins.push(coin(6, last_script_bytes));
            coins
        };
        let mut page = PageBuilder::default();
        for stored in &coins_with(1_000) {
            page.push(&RawCoin::of_stored(stored, None).unwrap());
        }
        let largest_script_bytes = 1_000 + LARGEST_PAGE_BYTES - page.end_page().len();
        let written_with = |last_script_bytes| {
            fs::remove_file(directory.join(segment_file_name(NUMBER))).ok();
            let mut writer = writer_in(&directory, 200_000);
            for stored in &coins_with(last_script_bytes) {
                writer.push(stored).unwrap();
            }
            writer.finish().map(|written| written.cold.coin_count)
        };
        assert_eq!(written_with(largest_script_bytes), Ok(7));
        let too_large = CoinPageEncodeError::PageAboveMaxSize {
            size_bytes: LARGEST_PAGE_BYTES + 1,
        };
        assert_eq!(
            written_with(largest_script_bytes + 1),
            Err(EngineError::PageEncode(too_large))
        );
        fs::remove_dir_all(&directory).unwrap();
    }

    #[cfg(unix)]
    fn entry_of(lower_bound: Vec<u8>, file_size_bytes: u64) -> SegmentEntry {
        SegmentEntry {
            number: NUMBER,
            lower_bound,
            file_size_bytes,
            table_file_number: 0,
        }
    }

    /// A segment has its footer at least, 20 bytes, and a gibibyte at most: a file with a hole has one
    /// without taking it.
    #[cfg(unix)]
    #[test]
    fn breaking_a_segment_smaller_or_larger_than_any_is_refused_on_its_size() {
        const SMALLEST_BYTES: u64 = 20;
        const LARGEST_BYTES: u64 = 1 << 30;
        let directory = scratch_directory("sizes");
        let path = directory.join(segment_file_name(NUMBER));
        let opened_with = |size_bytes| {
            File::create(&path).unwrap().set_len(size_bytes).unwrap();
            open_segment_file_checked(&directory, &entry_of(Vec::new(), size_bytes)).map(|_| ())
        };
        assert_eq!(opened_with(SMALLEST_BYTES), Ok(()));
        assert_eq!(opened_with(LARGEST_BYTES), Ok(()));
        for found_bytes in [0, SMALLEST_BYTES - 1] {
            let expected = EngineError::SegmentFileSize {
                number: NUMBER,
                expected_bytes: found_bytes,
                found_bytes,
            };
            assert_eq!(opened_with(found_bytes), Err(expected));
        }
        let above = EngineError::FileAboveBound {
            path: path.clone(),
            size_bytes: LARGEST_BYTES + 1,
            bound_bytes: LARGEST_BYTES,
        };
        assert_eq!(opened_with(LARGEST_BYTES + 1), Err(above));
        fs::remove_dir_all(&directory).unwrap();
    }
}
