// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Opening the segments that a state names: every page is read once and checked, and the txids of its
//! coins go in the filter of its segment.
//!
//! The pages are shared between threads, a part of a file at a time. What the parts say is put together
//! in key order, on the thread that opens: a damage is told as one thread that reads everything would
//! find it, whatever the number of threads.

use std::fs::File;
use std::ops::{ControlFlow, Range};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use crate::coin_page::summarize_coin_page;
use crate::contract::OutPoint;
use crate::engine::cold::ColdSegment;
use crate::engine::error::{EngineError, io_error};
use crate::engine::key::{coin_key, separator_admits, separator_threshold};
use crate::engine::manifest::SegmentEntry;
use crate::engine::obfuscation::ObfuscationKey;
use crate::engine::positioned_read::PositionedRead;
use crate::engine::recovery::{ReadTables, missing_table};
use crate::engine::segment_file::{open_segment_file_checked, segment_file_name};
use crate::engine::segment_format::{
    PageDirectory, SEGMENT_FOOTER_SIZE_BYTES, SegmentFormatError, decode_segment_tail,
    directory_size_from_footer,
};
use crate::engine::txid_filter::{TxidFilter, TxidFilterBuilder};
use crate::in_order::{make_on_threads, threads_worth};
use crate::page_record::{ContentKind, open_record};
use crate::script_table::ScriptTable;
use crate::sizes::size_as_u64;

/// What a thread reads and checks at once, about: it stays in the cache of its processor.
const PART_BYTES: u64 = 256 << 10;

/// What every segment of a store opens with.
#[derive(Clone, Copy)]
pub(crate) struct SegmentOpening<'store> {
    /// The store's directory.
    pub(crate) directory: &'store Path,
    /// The tables that the pages refer to.
    pub(crate) tables: &'store ReadTables,
    /// The builder of the segments' txid filters.
    pub(crate) filter_builder: &'store TxidFilterBuilder,
    /// The key masking the store's files.
    pub(crate) obfuscation: ObfuscationKey,
}

/// A segment opened: its file, and the segment as the engine holds it.
pub(crate) struct OpenedSegment {
    pub(crate) file: File,
    pub(crate) cold: ColdSegment,
}

/// A segment whose directory is read, and whose pages are not yet.
struct UncheckedSegment<'entry> {
    entry: &'entry SegmentEntry,
    file: File,
    pages: PageDirectory,
    table: Arc<ScriptTable>,
}

/// Pages of one segment that follow each other.
struct Part<'opening> {
    segment: &'opening UncheckedSegment<'opening>,
    pages: Range<usize>,
}

/// What the pages of a part hold, once checked.
struct CheckedPart {
    is_end_of_segment: bool,
    coin_count: u64,
    /// `None` for a segment without a page.
    first_and_last: Option<(OutPoint, OutPoint)>,
    /// The hash of each txid, once.
    txid_hashes: Vec<u64>,
}

impl SegmentOpening<'_> {
    /// Opens the segments of `entries`, which follow each other in key order, and checks each of their
    /// pages.
    ///
    /// # Errors
    ///
    /// The first damage met in key order: a file of another size, a directory or a page that does not read
    /// back, coins out of order or outside the range of their page or of their segment.
    pub(crate) fn open(self, entries: &[SegmentEntry]) -> Result<Vec<OpenedSegment>, EngineError> {
        let unchecked = self.read_directories(entries)?;
        let contents = self.check_every_page(&unchecked)?;
        let opened = unchecked.into_iter().zip(contents);
        Ok(opened
            .map(|(segment, content)| segment.opened_with(content))
            .collect())
    }

    fn read_directories(
        self,
        entries: &[SegmentEntry],
    ) -> Result<Vec<UncheckedSegment<'_>>, EngineError> {
        let mut unread = entries.iter();
        let mut unchecked = Vec::with_capacity(entries.len());
        // The caller never ends the work before the last segment.
        let _read = make_on_threads(
            threads_worth(entries.len()),
            &mut || unread.next(),
            &|entry| self.read_directory(entry),
            &mut |segment| {
                unchecked.push(segment);
                ControlFlow::Continue(())
            },
        )?;
        Ok(unchecked)
    }

    fn read_directory(self, entry: &SegmentEntry) -> Result<UncheckedSegment<'_>, EngineError> {
        let table = self
            .tables
            .get(&entry.table_file_number)
            .map(|(table, _)| Arc::clone(table))
            .ok_or_else(|| missing_table(entry.table_file_number))?;
        let file = open_segment_file_checked(self.directory, entry)?;
        let refused = |error| EngineError::Segment {
            number: entry.number,
            error,
        };
        let mut footer = [0; SEGMENT_FOOTER_SIZE_BYTES];
        let footer_start = entry.file_size_bytes - size_as_u64(SEGMENT_FOOTER_SIZE_BYTES);
        self.read_at(entry, &file, footer_start, &mut footer)?;
        let directory_size =
            directory_size_from_footer(&footer, entry.file_size_bytes).map_err(refused)?;
        let tail_start = footer_start.checked_sub(directory_size).ok_or(refused(
            SegmentFormatError::Truncated {
                needed_bytes: directory_size + size_as_u64(SEGMENT_FOOTER_SIZE_BYTES),
                file_bytes: entry.file_size_bytes,
            },
        ))?;
        let tail_size = usize::try_from(entry.file_size_bytes - tail_start).unwrap_or(usize::MAX);
        let mut tail = vec![0; tail_size];
        self.read_at(entry, &file, tail_start, &mut tail)?;
        let pages = decode_segment_tail(&tail, entry.file_size_bytes).map_err(refused)?;
        Ok(UncheckedSegment {
            entry,
            file,
            pages,
            table,
        })
    }

    /// Fills `buffer` with the bytes of the segment's file from `offset_bytes`, unmasked.
    fn read_at(
        self,
        entry: &SegmentEntry,
        file: &File,
        offset_bytes: u64,
        buffer: &mut [u8],
    ) -> Result<(), EngineError> {
        file.read_exact_at(buffer, offset_bytes).map_err(|error| {
            let path = self.directory.join(segment_file_name(entry.number));
            io_error("reading segment", &path)(error)
        })?;
        self.obfuscation.apply(buffer, offset_bytes);
        Ok(())
    }

    /// What each of `segments` holds, every page of it checked.
    fn check_every_page(
        self,
        segments: &[UncheckedSegment<'_>],
    ) -> Result<Vec<SegmentContent>, EngineError> {
        let mut parts = segments.iter().flat_map(UncheckedSegment::parts);
        let part_count = segments.iter().map(UncheckedSegment::part_count).sum();
        let buffers = SpanBuffers::default();
        let mut contents = ContentsInOrder::before_any_part(segments, self.filter_builder);
        let mut out_of_order = None;
        let _checked = make_on_threads(
            threads_worth(part_count),
            &mut || parts.next(),
            &|part| self.check_part(&part, &buffers),
            &mut |checked| match contents.add(&checked) {
                Ok(()) => ControlFlow::Continue(()),
                Err(error) => {
                    out_of_order = Some(error);
                    ControlFlow::Break(())
                }
            },
        )?;
        match out_of_order {
            Some(error) => Err(error),
            None => Ok(contents.ended),
        }
    }

    fn check_part(
        self,
        part: &Part<'_>,
        buffers: &SpanBuffers,
    ) -> Result<CheckedPart, EngineError> {
        let segment = part.segment;
        let span_range = segment.pages.bytes_of(part.pages.clone());
        let span_size = usize::try_from(span_range.end - span_range.start).unwrap_or(usize::MAX);
        let mut span = buffers.take();
        span.resize(span_size, 0);
        self.read_at(segment.entry, &segment.file, span_range.start, &mut span)?;
        let pages = PagesRead {
            entry: segment.entry,
            directory: &segment.pages,
            table: &segment.table,
            bytes: &span,
            start_bytes: span_range.start,
        };
        let checked = pages.check(part.pages.clone(), self.filter_builder);
        buffers.give_back(span);
        checked
    }
}

impl<'entry> UncheckedSegment<'entry> {
    fn pages_per_part(&self) -> usize {
        let page_count = size_as_u64(self.pages.page_count());
        let pages_per_part =
            PART_BYTES.saturating_mul(page_count) / self.pages.records_end_bytes().max(1);
        usize::try_from(pages_per_part).unwrap_or(usize::MAX).max(1)
    }

    /// A segment without a page still has one part, that says so.
    fn part_count(&self) -> usize {
        let page_count = self.pages.page_count();
        page_count.div_ceil(self.pages_per_part()).max(1)
    }

    fn parts(&'entry self) -> impl Iterator<Item = Part<'entry>> {
        let page_count = self.pages.page_count();
        let pages_per_part = self.pages_per_part();
        (0..self.part_count()).map(move |number| {
            let first = number.saturating_mul(pages_per_part);
            let end = first.saturating_add(pages_per_part).min(page_count);
            Part {
                segment: self,
                pages: first..end,
            }
        })
    }

    fn opened_with(self, content: SegmentContent) -> OpenedSegment {
        OpenedSegment {
            file: self.file,
            cold: ColdSegment {
                number: self.entry.number,
                lower_bound: self.entry.lower_bound.clone(),
                directory: self.pages,
                filter: content.filter,
                coin_count: content.coin_count,
                file_size_bytes: self.entry.file_size_bytes,
                table: self.table,
                table_file_number: self.entry.table_file_number,
                merged_through_run: 0,
            },
        }
    }
}

/// Pages of a segment that are in memory, from the end of the record before them.
struct PagesRead<'span> {
    entry: &'span SegmentEntry,
    directory: &'span PageDirectory,
    table: &'span ScriptTable,
    bytes: &'span [u8],
    /// Where `bytes` starts in the file.
    start_bytes: u64,
}

impl PagesRead<'_> {
    /// Checks `pages`, and says what they hold.
    fn check(
        &self,
        pages: Range<usize>,
        filter_builder: &TxidFilterBuilder,
    ) -> Result<CheckedPart, EngineError> {
        self.directory
            .check_padding_before(pages.clone(), self.bytes, self.start_bytes)
            .map_err(|error| EngineError::Segment {
                number: self.entry.number,
                error,
            })?;
        let mut checked = CheckedPart {
            is_end_of_segment: pages.end >= self.directory.page_count(),
            coin_count: 0,
            first_and_last: None,
            txid_hashes: Vec::new(),
        };
        let mut last_txid = None;
        for page_position in pages {
            let summary =
                summarize_coin_page(self.content(page_position)?, self.table).map_err(|error| {
                    EngineError::PageContent {
                        number: self.entry.number,
                        page_position,
                        error,
                    }
                })?;
            let Some((first, last)) = summary.first_and_last else {
                return Err(out_of_order(self.entry, page_position));
            };
            // Two pages in their ranges are in order: the separator between them comes after the last
            // coin of one, and not after the first coin of the other.
            if !summary.is_in_key_order || !self.is_in_range(page_position, &first, &last) {
                return Err(out_of_order(self.entry, page_position));
            }
            for txid in summary.txids {
                if last_txid != Some(txid) {
                    let txid_hash = filter_builder.key_hasher.txid_hash(&txid);
                    checked.txid_hashes.push(txid_hash);
                    last_txid = Some(txid);
                }
            }
            checked.coin_count += summary.coin_count;
            let start = checked.first_and_last.map_or(first, |(start, _)| start);
            checked.first_and_last = Some((start, last));
        }
        Ok(checked)
    }

    /// Whether a lookup of the coins from `first` to `last` leads to the page at `page_position`.
    fn is_in_range(&self, page_position: usize, first: &OutPoint, last: &OutPoint) -> bool {
        let separator = self.directory.separator(page_position);
        let bound = if page_position == 0 {
            self.entry.lower_bound.as_slice()
        } else {
            &separator
        };
        let next_page = page_position + 1;
        let is_before_next_page = next_page >= self.directory.page_count()
            || !separator_admits(&self.directory.separator(next_page), &coin_key(last));
        separator_admits(bound, &coin_key(first)) && is_before_next_page
    }

    fn content(&self, page_position: usize) -> Result<&[u8], EngineError> {
        let page = self
            .directory
            .address(self.entry.number, page_position)
            .and_then(|address| {
                let start = address.offset_bytes.checked_sub(self.start_bytes)?;
                let start = usize::try_from(start).ok()?;
                let size = usize::try_from(address.size_bytes).ok()?;
                self.bytes.get(start..start.checked_add(size)?)
            });
        let record = page.ok_or_else(|| out_of_order(self.entry, page_position))?;
        open_record(record, ContentKind::CoinPage).map_err(|error| EngineError::PageRecord {
            number: self.entry.number,
            page_position,
            error,
        })
    }
}

fn out_of_order(entry: &SegmentEntry, page_position: usize) -> EngineError {
    EngineError::PageOutOfOrder {
        number: entry.number,
        page_position,
    }
}

/// What a segment holds, known once its last page is checked.
struct SegmentContent {
    coin_count: u64,
    filter: TxidFilter,
}

/// What the segments hold, put together from their parts taken in key order.
struct ContentsInOrder<'opening> {
    segments: &'opening [UncheckedSegment<'opening>],
    filter_builder: &'opening TxidFilterBuilder,
    ended: Vec<SegmentContent>,
    /// Of the segment after the last one ended.
    coin_count: u64,
    last_key: Option<OutPoint>,
    /// Kept from one segment to the next: a filter is made when all of its txids are known.
    txid_hashes: Vec<u64>,
}

impl<'opening> ContentsInOrder<'opening> {
    fn before_any_part(
        segments: &'opening [UncheckedSegment<'opening>],
        filter_builder: &'opening TxidFilterBuilder,
    ) -> ContentsInOrder<'opening> {
        ContentsInOrder {
            segments,
            filter_builder,
            ended: Vec::with_capacity(segments.len()),
            coin_count: 0,
            last_key: None,
            txid_hashes: Vec::new(),
        }
    }

    fn add(&mut self, part: &CheckedPart) -> Result<(), EngineError> {
        let Some(segment) = self.segments.get(self.ended.len()) else {
            return Ok(());
        };
        if let Some((first, last)) = part.first_and_last {
            // A transaction may start in one part and end in the next: its txid counts once.
            let is_cut = self
                .last_key
                .is_some_and(|previous| previous.txid == first.txid);
            let new_hashes = part.txid_hashes.get(usize::from(is_cut)..);
            self.txid_hashes
                .extend_from_slice(new_hashes.unwrap_or_default());
            self.last_key = Some(last);
        }
        self.coin_count += part.coin_count;
        if part.is_end_of_segment {
            self.end_segment(segment)?;
        }
        Ok(())
    }

    fn end_segment(&mut self, segment: &UncheckedSegment<'_>) -> Result<(), EngineError> {
        let next = self.segments.get(self.ended.len() + 1);
        if let (Some(last), Some(next)) = (self.last_key.take(), next)
            && coin_key(&last) >= separator_threshold(&next.entry.lower_bound)
        {
            let last_page = segment.pages.page_count().saturating_sub(1);
            return Err(out_of_order(segment.entry, last_page));
        }
        self.ended.push(SegmentContent {
            coin_count: std::mem::take(&mut self.coin_count),
            filter: self.filter_builder.build_from_hashes(&self.txid_hashes),
        });
        self.txid_hashes.clear();
        Ok(())
    }
}

/// The buffers that the threads read into, used again: one for each thread, whatever the size of the
/// store.
#[derive(Default)]
struct SpanBuffers {
    unused: Mutex<Vec<Vec<u8>>>,
}

impl SpanBuffers {
    fn take(&self) -> Vec<u8> {
        let mut unused = self.unused.lock().unwrap_or_else(PoisonError::into_inner);
        unused.pop().unwrap_or_default()
    }

    fn give_back(&self, buffer: Vec<u8>) {
        let mut unused = self.unused.lock().unwrap_or_else(PoisonError::into_inner);
        unused.push(buffer);
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        reason = "helpers of the tests: a failure is the test failure, with its location"
    )]

    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use super::{OpenedSegment, PART_BYTES, PagesRead, SegmentOpening, SpanBuffers};
    use crate::coin_page::{PageBuilder, RawCoin, StoredCoin};
    use crate::contract::{Coin, OutPoint};
    use crate::engine::error::EngineError;
    use crate::engine::hashed_key::KeyHasher;
    use crate::engine::key::shortest_separator;
    use crate::engine::manifest::SegmentEntry;
    use crate::engine::obfuscation::ObfuscationKey;
    use crate::engine::recovery::ReadTables;
    use crate::engine::segment_file::{
        FileTarget, SegmentWriter, WrittenSegment, segment_file_name,
    };
    use crate::engine::segment_format::{PageDirectory, SegmentFormatError, SegmentNumber};
    use crate::engine::txid_filter::{TxidFilterBuilder, TxidFilterLayout};
    use crate::page_record::{ContentKind, RecordError, append_record};
    use crate::script_table::ScriptTable;
    use crate::sizes::size_as_u64;

    const NUMBER: SegmentNumber = SegmentNumber(1);
    const TABLE_NUMBER: u64 = 0;
    const PAGE_TARGET_BYTES: usize = 4_096;
    /// Outputs of each transaction: some are cut by the end of a page, and of a part.
    const OUTPUTS: u32 = 3;
    /// Enough for a segment of several parts. Their txids fill the last word of a filter, 320 bits for 32
    /// of them: one counted twice would take a word more.
    const COIN_COUNT: u32 = OUTPUTS * 32 * 313;

    fn coin(txid_start: u32, output_index: u32) -> StoredCoin {
        let mut txid = [0; 32];
        txid[..4].copy_from_slice(&txid_start.to_be_bytes());
        StoredCoin {
            outpoint: OutPoint { txid, output_index },
            coin: Coin {
                height: 900_000,
                is_coinbase: false,
                amount_sats: 12_345,
                script_pubkey: vec![0x51; 20].into(),
            },
        }
    }

    fn coins_from(first_txid: u32) -> Vec<StoredCoin> {
        let positions = 0..COIN_COUNT;
        positions
            .map(|position| coin(first_txid + position / OUTPUTS, position % OUTPUTS))
            .collect()
    }

    /// Segments written in a directory of their own, and what opens them.
    struct Written {
        directory: PathBuf,
        filter_builder: TxidFilterBuilder,
        tables: ReadTables,
        obfuscation: ObfuscationKey,
        entries: Vec<SegmentEntry>,
        segments: Vec<WrittenSegment>,
    }

    impl Written {
        fn nothing_yet(name: &str) -> Written {
            let name = format!("utxo-store-opening-{}-{name}", std::process::id());
            let directory = crate::test_folders::own_folder().join(name);
            fs::remove_dir_all(&directory).ok();
            fs::create_dir_all(&directory).unwrap();
            Written {
                directory,
                filter_builder: TxidFilterBuilder {
                    key_hasher: KeyHasher::default(),
                    layout: TxidFilterLayout::Standard,
                },
                tables: ReadTables::from([(TABLE_NUMBER, (Arc::new(ScriptTable::new()), 0))]),
                obfuscation: ObfuscationKey::from_bytes([1, 2, 3, 4, 5, 6, 7, 8]),
                entries: Vec::new(),
                segments: Vec::new(),
            }
        }

        fn add_segment(&mut self, lower_bound: Vec<u8>, coins: &[StoredCoin]) {
            let number = SegmentNumber(size_as_u64(self.segments.len()) + 1);
            let target = FileTarget {
                directory: &self.directory,
                page_target_bytes: PAGE_TARGET_BYTES,
                obfuscation: self.obfuscation,
                filter_builder: &self.filter_builder,
            };
            let table = (Arc::clone(&self.tables[&TABLE_NUMBER].0), TABLE_NUMBER);
            let mut writer =
                SegmentWriter::create(target, number, lower_bound.clone(), table).unwrap();
            for stored in coins {
                writer.push(stored).unwrap();
            }
            let written = writer.finish().unwrap();
            self.entries.push(SegmentEntry {
                number,
                lower_bound,
                file_size_bytes: written.cold.file_size_bytes,
                table_file_number: TABLE_NUMBER,
            });
            self.segments.push(written);
        }

        /// One segment of several parts.
        fn one_segment(name: &str) -> Written {
            let mut written = Written::nothing_yet(name);
            written.add_segment(Vec::new(), &coins_from(0));
            assert!(written.entries[0].file_size_bytes > 4 * PART_BYTES);
            written
        }

        fn open(&self) -> Result<Vec<OpenedSegment>, EngineError> {
            let opening = SegmentOpening {
                directory: &self.directory,
                tables: &self.tables,
                filter_builder: &self.filter_builder,
                obfuscation: self.obfuscation,
            };
            opening.open(&self.entries)
        }

        fn file(&self, position: usize) -> PathBuf {
            self.directory
                .join(segment_file_name(self.entries[position].number))
        }
    }

    impl Drop for Written {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.directory).ok();
        }
    }

    fn change_a_byte(path: &Path, offset_bytes: u64) {
        let mut bytes = fs::read(path).unwrap();
        bytes[usize::try_from(offset_bytes).unwrap()] ^= 1;
        fs::write(path, bytes).unwrap();
    }

    /// The writer of a segment sees every coin one after the other. The filters are the same, to the bit: a
    /// transaction cut between two parts would count twice in a filter made of them carelessly.
    #[test]
    fn inverse_a_segment_opens_as_it_was_written() {
        let mut written = Written::one_segment("as-written");
        let second = coins_from(COIN_COUNT);
        let last_of_first = coins_from(0).pop().unwrap().outpoint;
        let bound = shortest_separator(&last_of_first, &second[0].outpoint);
        written.add_segment(bound, &second);

        let opened = written.open().unwrap();

        assert_eq!(opened.len(), 2);
        for (read, made) in opened.iter().zip(&written.segments) {
            assert_eq!(read.cold.number, made.cold.number);
            assert_eq!(read.cold.coin_count, u64::from(COIN_COUNT));
            assert_eq!(read.cold.directory, made.cold.directory);
            let filters = [&read.cold.filter, &made.cold.filter];
            assert_eq!(format!("{:?}", filters[0]), format!("{:?}", filters[1]));
        }
    }

    /// A store that was just created has one segment, without a page.
    #[test]
    fn passing_a_segment_without_a_page_opens() {
        let mut written = Written::nothing_yet("no-page");
        written.add_segment(Vec::new(), &[]);

        let opened = written.open().unwrap();

        assert_eq!(opened[0].cold.coin_count, 0);
        assert_eq!(opened[0].cold.directory.page_count(), 0);
    }

    /// Several threads meet the damages in any order: the first of the file is the one told.
    #[test]
    fn breaking_of_two_damaged_pages_the_first_is_told() {
        let written = Written::one_segment("two-damages");
        let pages = &written.segments[0].cold.directory;
        for first in [0, 1, 90, 200] {
            let whole = fs::read(written.file(0)).unwrap();
            for page_position in [pages.page_count() - 1, first] {
                let address = pages.address(NUMBER, page_position).unwrap();
                change_a_byte(&written.file(0), address.offset_bytes + 100);
            }

            let refused = written.open().map(|_| ()).unwrap_err();

            assert!(
                matches!(
                    refused,
                    EngineError::PageRecord {
                        number: NUMBER,
                        page_position,
                        error: RecordError::ChecksumMismatch { .. },
                    } if page_position == first
                ),
                "page {first}: {refused:?}"
            );
            fs::write(written.file(0), whole).unwrap();
        }
        assert!(written.open().is_ok());
    }

    /// The zeros that keep a page within a block are read too.
    #[test]
    fn breaking_a_byte_between_two_pages_is_refused() {
        let written = Written::one_segment("padding");
        let pages = &written.segments[0].cold.directory;
        let page_position = 100;
        let before = pages.address(NUMBER, page_position - 1).unwrap();
        let padding_start = before.offset_bytes + u64::from(before.size_bytes);
        let start = pages.address(NUMBER, page_position).unwrap().offset_bytes;
        assert!(padding_start < start);
        change_a_byte(&written.file(0), start - 1);

        let expected = EngineError::Segment {
            number: NUMBER,
            error: SegmentFormatError::PaddingNotEmpty { page_position },
        };
        assert_eq!(written.open().map(|_| ()), Err(expected));
    }

    /// Each segment is sound: the second one starts before the end of the first.
    #[test]
    fn breaking_a_segment_that_goes_past_the_next_one_is_refused() {
        let mut written = Written::one_segment("past-the-next");
        let second = coins_from(COIN_COUNT);
        let too_low = coins_from(0).pop().unwrap().outpoint.txid;
        written.add_segment(too_low.to_vec(), &second);

        let last_page = written.segments[0].cold.directory.page_count() - 1;
        let expected = EngineError::PageOutOfOrder {
            number: NUMBER,
            page_position: last_page,
        };
        assert_eq!(written.open().map(|_| ()), Err(expected));
    }

    /// Opening a store of any size takes the memory of a few parts.
    #[test]
    fn derived_a_buffer_given_back_serves_the_next_part() {
        let buffers = SpanBuffers::default();
        let mut first = buffers.take();
        first.resize(4_096, 1);
        let allocation = first.as_ptr();
        buffers.give_back(first);

        let mut second = buffers.take();
        second.resize(1_024, 2);

        assert_eq!(second.as_ptr(), allocation);
        assert_eq!(second.len(), 1_024);
    }

    /// The first refusal of a segment that starts at `lower_bound`, whose pages have these separators and
    /// each one coin, of a txid that starts with the number beside it.
    fn refusal_of(lower_bound: &[u8], pages: &[(&[u8], u16)]) -> Option<EngineError> {
        let mut directory = PageDirectory::default();
        let mut bytes = Vec::new();
        for (separator, txid_start) in pages {
            let mut page = PageBuilder::default();
            let stored = coin(u32::from(*txid_start) << 16, 0);
            page.push(&RawCoin::of_stored(&stored, None).unwrap());
            let start = bytes.len();
            append_record(ContentKind::CoinPage, &page.end_page(), &mut bytes).unwrap();
            directory.push_page(separator, size_as_u64(bytes.len() - start));
        }
        let entry = SegmentEntry {
            number: NUMBER,
            lower_bound: lower_bound.to_vec(),
            file_size_bytes: size_as_u64(bytes.len()),
            table_file_number: TABLE_NUMBER,
        };
        let read = PagesRead {
            entry: &entry,
            directory: &directory,
            table: &ScriptTable::default(),
            bytes: &bytes,
            start_bytes: 0,
        };
        let filter_builder = TxidFilterBuilder {
            key_hasher: KeyHasher::default(),
            layout: TxidFilterLayout::Blocked,
        };
        read.check(0..pages.len(), &filter_builder).err()
    }

    /// A lookup goes to one page by the separators: a coin that is not where they lead would be lost, though
    /// every checksum is right.
    #[test]
    fn breaking_a_coin_outside_the_range_of_its_page_is_refused_at_its_page() {
        let out_of_order = |page_position| {
            Some(EngineError::PageOutOfOrder {
                number: NUMBER,
                page_position,
            })
        };
        let sound: [(&[u8], u16); 2] = [(&[], 0x2000), (&[0x40], 0x4000)];
        assert_eq!(refusal_of(&[0x20], &sound), None);
        assert_eq!(refusal_of(&[0x21], &sound), out_of_order(0));
        let before_its_separator: [(&[u8], u16); 2] = [(&[], 0x2000), (&[0x40], 0x3fff)];
        assert_eq!(refusal_of(&[0x20], &before_its_separator), out_of_order(1));
        let after_the_next_separator: [(&[u8], u16); 2] = [(&[], 0x4000), (&[0x40], 0x4001)];
        assert_eq!(
            refusal_of(&[0x20], &after_the_next_separator),
            out_of_order(0)
        );
    }
}
