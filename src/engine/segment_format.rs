// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A segment file: a sorted run of coin pages, then the directory that finds them.
//!
//! ```text
//! segment   := (padding | page record)* | directory | footer
//! directory := version (u8) | page count (LEB128) | per page: separator length (LEB128),
//!              separator, record length (LEB128)
//! footer    := directory length (u32 LE) | XXH64 of the directory (u64 LE) | magic (8)
//! ```
//!
//! Each page record is the envelope of `page_record.rs` around a coin page (kind, sizes, XXH64).
//! The first page has an empty separator: it starts at the segment's lower bound, which the
//! manifest holds.
//!
//! The version says how the pages follow each other ([`PageLayout`]): end to end in the first one,
//! and in the second with zeros before a page that would otherwise cross a block of 4,096 bytes. A
//! system reads its files by whole pages, of 4 or 16 KiB: a record that lies across two of them
//! takes two reads, one after the other.
//!
//! A directory read back from disk is hostile: its size is bounded by the file, its count
//! by its bytes, each separator by the key size and each record by the page bound, the
//! separators must increase, and the records must fill the file up to the directory.

use std::ops::{Deref, Range};

use bitcoin2050_compact_encoding::{Leb128Error, read_leb128, write_leb128};
use bitcoin2050_primitives::ByteReader;

use crate::coin_page::MAX_COIN_PAGE_SIZE_BYTES;
use crate::engine::key::{COIN_KEY_SIZE_BYTES, separator_admits, separator_threshold};
use crate::page_record::{MAX_PAGE_ENVELOPE_SIZE_BYTES, content_checksum};
use crate::sizes::size_as_u64;

/// Format byte of the directory of a segment whose pages lie within blocks.
pub const SEGMENT_FORMAT_VERSION: u8 = 2;
/// The first format, still written for pages smaller than a block.
pub const END_TO_END_FORMAT_VERSION: u8 = 1;
/// The bytes no page smaller than them lies across: what a system reads at least.
const BLOCK_SIZE_BYTES: u64 = 4_096;
/// The last eight bytes of every segment file.
pub const SEGMENT_MAGIC: [u8; 8] = *b"P10SEG01";
/// Bytes of the footer.
pub const SEGMENT_FOOTER_SIZE_BYTES: usize = 4 + 8 + SEGMENT_MAGIC.len();
/// The largest page record a directory may announce.
const MAX_PAGE_RECORD_SIZE_BYTES: usize = MAX_COIN_PAGE_SIZE_BYTES + MAX_PAGE_ENVELOPE_SIZE_BYTES;
/// The smallest directory entry: an empty separator length and a one-byte record length.
const MIN_DIRECTORY_ENTRY_SIZE_BYTES: usize = 2;

/// The bytes of a separator kept as a number.
const PREFIX_SIZE_BYTES: usize = size_of::<u64>();

/// The number of a segment file, never reused in one engine directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SegmentNumber(pub u64);

/// How the pages of a file follow each other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PageLayout {
    /// Each starts where the one before ends.
    #[default]
    EndToEnd,
    /// The same, but for a page that would cross the end of a block: it starts there.
    WithinBlocks,
}

impl PageLayout {
    /// The layout of pages of about `page_target_bytes`: far smaller than a block, few of them lie
    /// across two, and none is moved.
    pub(crate) fn for_pages_of(page_target_bytes: usize) -> PageLayout {
        if size_as_u64(page_target_bytes) < BLOCK_SIZE_BYTES {
            PageLayout::EndToEnd
        } else {
            PageLayout::WithinBlocks
        }
    }

    fn of_version(version: u8) -> Option<PageLayout> {
        match version {
            END_TO_END_FORMAT_VERSION => Some(PageLayout::EndToEnd),
            SEGMENT_FORMAT_VERSION => Some(PageLayout::WithinBlocks),
            _ => None,
        }
    }

    fn version(self) -> u8 {
        match self {
            PageLayout::EndToEnd => END_TO_END_FORMAT_VERSION,
            PageLayout::WithinBlocks => SEGMENT_FORMAT_VERSION,
        }
    }

    /// Where a page starts, the one before ending at `previous_end`, if `fits_before` says it ends
    /// at or before the end of the block.
    fn page_start(self, previous_end: u64, fits_before: impl FnOnce(u64) -> bool) -> u64 {
        let block_end = previous_end
            .checked_next_multiple_of(BLOCK_SIZE_BYTES)
            .unwrap_or(u64::MAX);
        match self {
            PageLayout::WithinBlocks if !fits_before(block_end) => block_end,
            PageLayout::EndToEnd | PageLayout::WithinBlocks => previous_end,
        }
    }
}

/// Where a page record sits: its segment, its offset and its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PageAddress {
    /// The segment file.
    pub segment: SegmentNumber,
    /// Offset of the record in the file.
    pub offset_bytes: u64,
    /// Size of the record.
    pub size_bytes: u32,
}

/// The pages of a segment: their separators and where their records end.
///
/// The separators are kept as the numbers of their first eight bytes, which nearly all of them stop
/// before: a key is compared with eight bytes that lie side by side, and not with bytes found
/// through where they end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageDirectory {
    layout: PageLayout,
    /// The first eight bytes of each separator, padded with zeros, as a big-endian number.
    separator_prefixes: Vec<u64>,
    /// The separators a prefix does not give back, by their page, in order.
    whole_separators: Vec<WholeSeparator>,
    record_ends: Vec<u64>,
}

/// A separator longer than a prefix, or that ends with a zero byte: two pages that share the first
/// bytes of a txid, those of a transaction of many outputs for one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WholeSeparator {
    page_position: usize,
    bytes: Box<[u8]>,
}

/// Where the keys of a page start: the first bytes of the first of them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Separator {
    bytes: [u8; COIN_KEY_SIZE_BYTES],
    length: usize,
}

impl Separator {
    fn of_bytes(separator: &[u8]) -> Separator {
        Separator {
            bytes: separator_threshold(separator),
            length: separator.len(),
        }
    }

    /// The separator a prefix gives back: without the zeros that pad it.
    fn of_prefix(prefix: u64) -> Separator {
        let padding_bits = prefix.trailing_zeros().min(u64::BITS);
        let padding_bytes = usize::try_from(padding_bits / u8::BITS).unwrap_or(0);
        Separator {
            bytes: separator_threshold(&prefix.to_be_bytes()),
            length: PREFIX_SIZE_BYTES - padding_bytes,
        }
    }
}

impl Deref for Separator {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.bytes.get(..self.length).unwrap_or(&self.bytes)
    }
}

/// Why a segment's tail was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentFormatError {
    /// The file is shorter than its footer and the directory the footer announces.
    Truncated {
        /// Bytes needed.
        needed_bytes: u64,
        /// Bytes of the file.
        file_bytes: u64,
    },
    /// The last bytes are not the segment magic.
    BadMagic,
    /// The directory's checksum does not match.
    ChecksumMismatch {
        /// The checksum stored.
        stored: u64,
        /// The checksum of the bytes read.
        computed: u64,
    },
    /// The directory starts with another format byte.
    UnknownVersion {
        /// The byte found, `None` for an empty directory.
        found: Option<u8>,
    },
    /// A count or a size is malformed.
    Leb128(Leb128Error),
    /// The page count is larger than the directory's bytes can describe.
    CountAboveDirectoryBytes {
        /// The count read.
        count: u64,
        /// Bytes after it.
        available_bytes: usize,
    },
    /// A separator longer than a key, or a first separator that is not empty, or a later
    /// one that is.
    SeparatorLengthOutOfBounds {
        /// The page.
        page_position: usize,
        /// Its separator's length.
        length_bytes: u64,
    },
    /// A separator does not come after the one before it.
    SeparatorsOutOfOrder {
        /// The page whose separator is not larger.
        page_position: usize,
    },
    /// A record size of zero, or larger than the largest page makes.
    RecordSizeOutOfBounds {
        /// The page.
        page_position: usize,
        /// The size announced.
        size_bytes: u64,
    },
    /// The records do not end where the directory starts.
    RecordsDoNotFillTheFile {
        /// Where the records end.
        records_end_bytes: u64,
        /// Where the directory starts.
        directory_offset_bytes: u64,
    },
    /// The bytes before a page, that only move it to the start of a block, are not zeros.
    PaddingNotEmpty {
        /// The page.
        page_position: usize,
    },
    /// The directory ends inside an entry.
    DirectoryTruncated,
    /// Bytes follow the last entry of the directory.
    TrailingDirectoryBytes {
        /// Bytes left.
        unread_bytes: usize,
    },
}

impl PageDirectory {
    /// The directory of a file whose pages will follow `layout`.
    #[must_use]
    pub fn with_layout(layout: PageLayout) -> PageDirectory {
        PageDirectory {
            layout,
            ..PageDirectory::default()
        }
    }

    pub(crate) fn layout(&self) -> PageLayout {
        self.layout
    }

    /// Number of pages.
    #[must_use]
    pub fn page_count(&self) -> usize {
        self.record_ends.len()
    }

    /// Bytes of the page records.
    #[must_use]
    pub fn records_end_bytes(&self) -> u64 {
        self.record_ends.last().copied().unwrap_or(0)
    }

    /// Adds the next page: its separator (empty for the first) and its record size.
    pub fn push_page(&mut self, separator: &[u8], record_size_bytes: u64) {
        let prefix = key_prefix(&separator_threshold(separator));
        if *Separator::of_prefix(prefix) != *separator {
            self.whole_separators.push(WholeSeparator {
                page_position: self.separator_prefixes.len(),
                bytes: separator.into(),
            });
        }
        self.separator_prefixes.push(prefix);
        let record_end = self
            .next_page_start(record_size_bytes)
            .saturating_add(record_size_bytes);
        self.record_ends.push(record_end);
    }

    /// Where the next page starts if its record takes `record_size_bytes`: zeros go before it.
    pub(crate) fn next_page_start(&self, record_size_bytes: u64) -> u64 {
        let previous_end = self.records_end_bytes();
        self.layout.page_start(previous_end, |block_end| {
            previous_end.saturating_add(record_size_bytes) <= block_end
        })
    }

    /// Where the record before the page at `page_position` ends, where its own starts, and where it
    /// ends.
    fn page_bounds(&self, page_position: usize) -> Option<(u64, u64, u64)> {
        let end = *self.record_ends.get(page_position)?;
        let previous_end = match page_position.checked_sub(1) {
            Some(previous) => *self.record_ends.get(previous)?,
            None => 0,
        };
        let start = self
            .layout
            .page_start(previous_end, |block_end| end <= block_end);
        Some((previous_end, start, end))
    }

    /// The bytes that `pages`, which follow each other, take in the file, with the zeros before each.
    pub(crate) fn bytes_of(&self, pages: Range<usize>) -> Range<u64> {
        let start = self
            .page_bounds(pages.start)
            .map_or(0, |(previous_end, _, _)| previous_end);
        let last = pages.end.checked_sub(1);
        let end = last
            .filter(|last| pages.contains(last))
            .and_then(|last| self.page_bounds(last))
            .map_or(start, |(_, _, end)| end);
        start..end
    }

    /// Checks that the bytes between the pages of the file `bytes` are zeros: nothing in a file
    /// goes unread.
    pub(crate) fn check_padding(&self, bytes: &[u8]) -> Result<(), SegmentFormatError> {
        self.check_padding_before(0..self.page_count(), bytes, 0)
    }

    /// The same for the bytes before each of `pages` alone; `bytes` are those of the file from
    /// `start_bytes`.
    pub(crate) fn check_padding_before(
        &self,
        pages: Range<usize>,
        bytes: &[u8],
        start_bytes: u64,
    ) -> Result<(), SegmentFormatError> {
        let position_of = |offset_bytes: u64| {
            let position = offset_bytes.checked_sub(start_bytes)?;
            usize::try_from(position).ok()
        };
        for page_position in pages {
            let Some((previous_end, start, _)) = self.page_bounds(page_position) else {
                continue;
            };
            let padding = position_of(previous_end)
                .zip(position_of(start))
                .and_then(|(from, until)| bytes.get(from..until));
            if !padding.is_some_and(|padding| padding.iter().all(|byte| *byte == 0)) {
                return Err(SegmentFormatError::PaddingNotEmpty { page_position });
            }
        }
        Ok(())
    }

    /// The separator of the page at `page_position`.
    pub(crate) fn separator(&self, page_position: usize) -> Separator {
        if let Some(whole) = self.whole_separator(page_position) {
            return Separator::of_bytes(whole);
        }
        let prefix = self.separator_prefixes.get(page_position).copied();
        Separator::of_prefix(prefix.unwrap_or(0))
    }

    fn whole_separator(&self, page_position: usize) -> Option<&[u8]> {
        let position = self
            .whole_separators
            .binary_search_by_key(&page_position, |whole| whole.page_position)
            .ok()?;
        self.whole_separators
            .get(position)
            .map(|whole| whole.bytes.as_ref())
    }

    /// The page whose range holds `key`, `None` without pages.
    #[must_use]
    pub fn page_for(&self, key: &[u8; COIN_KEY_SIZE_BYTES]) -> Option<usize> {
        // Separators increase, so the pages that admit the key form a prefix of the directory; the
        // key's page is the last of it.
        let prefix = key_prefix(key);
        let after_smaller_prefixes = self
            .separator_prefixes
            .partition_point(|separator_prefix| *separator_prefix <= prefix);
        if self.whole_separators.is_empty() {
            return after_smaller_prefixes.checked_sub(1);
        }
        self.page_among_whole_separators(key, after_smaller_prefixes)
    }

    /// The page of `key` when the separators of the same first eight bytes may be longer: those
    /// before `end` that start as the key does are compared whole.
    #[cold]
    fn page_among_whole_separators(
        &self,
        key: &[u8; COIN_KEY_SIZE_BYTES],
        end: usize,
    ) -> Option<usize> {
        let prefix = key_prefix(key);
        let mut first_refusing = end;
        let mut first_unknown = self
            .separator_prefixes
            .partition_point(|separator_prefix| *separator_prefix < prefix);
        while first_unknown < first_refusing {
            let middle = first_unknown + (first_refusing - first_unknown) / 2;
            if separator_admits(&self.separator(middle), key) {
                first_unknown = middle + 1;
            } else {
                first_refusing = middle;
            }
        }
        first_refusing.checked_sub(1)
    }

    /// Where page `page_position` sits in segment `segment`.
    #[must_use]
    pub fn address(&self, segment: SegmentNumber, page_position: usize) -> Option<PageAddress> {
        let (_, start, end) = self.page_bounds(page_position)?;
        let size_bytes = u32::try_from(end.checked_sub(start)?).ok()?;
        Some(PageAddress {
            segment,
            offset_bytes: start,
            size_bytes,
        })
    }

    /// Bytes of RAM the directory takes.
    #[must_use]
    pub fn memory_bytes(&self) -> usize {
        let whole_separators: usize = self
            .whole_separators
            .iter()
            .map(|whole| size_of::<WholeSeparator>() + whole.bytes.len())
            .sum();
        self.separator_prefixes.len() * size_of::<u64>()
            + whole_separators
            + self.record_ends.len() * size_of::<u64>()
    }
}

/// The first eight bytes of a key as a number: it is ordered as they are.
pub(crate) fn key_prefix(key: &[u8]) -> u64 {
    key.first_chunk()
        .map_or(0, |bytes| u64::from_be_bytes(*bytes))
}

/// The directory and footer that end a segment file whose records `directory` describes.
#[must_use]
pub fn encode_segment_tail(directory: &PageDirectory) -> Vec<u8> {
    let mut encoded = vec![directory.layout.version()];
    write_leb128(&mut encoded, size_as_u64(directory.page_count()));
    for page_position in 0..directory.page_count() {
        let separator = directory.separator(page_position);
        write_leb128(&mut encoded, size_as_u64(separator.len()));
        encoded.extend_from_slice(&separator);
        let bounds = directory.page_bounds(page_position);
        let record_size_bytes = bounds.map_or(0, |(_, start, end)| end.saturating_sub(start));
        write_leb128(&mut encoded, record_size_bytes);
    }
    let directory_length = u32::try_from(encoded.len()).unwrap_or(u32::MAX);
    let checksum = content_checksum(&encoded);
    encoded.extend_from_slice(&directory_length.to_le_bytes());
    encoded.extend_from_slice(&checksum.to_le_bytes());
    encoded.extend_from_slice(&SEGMENT_MAGIC);
    encoded
}

/// The size of the directory the footer announces, checked against the file: what a
/// reader must read before the footer.
///
/// # Errors
///
/// [`SegmentFormatError::BadMagic`] or [`SegmentFormatError::Truncated`].
pub fn directory_size_from_footer(
    footer: &[u8; SEGMENT_FOOTER_SIZE_BYTES],
    file_bytes: u64,
) -> Result<u64, SegmentFormatError> {
    let (length_part, after_length) = footer.split_at(4);
    let magic = after_length.get(8..).unwrap_or_default();
    if magic != SEGMENT_MAGIC {
        return Err(SegmentFormatError::BadMagic);
    }
    let length_bytes: [u8; 4] = length_part.try_into().unwrap_or_default();
    let directory_size = u64::from(u32::from_le_bytes(length_bytes));
    let needed_bytes = directory_size + size_as_u64(SEGMENT_FOOTER_SIZE_BYTES);
    if needed_bytes > file_bytes {
        return Err(SegmentFormatError::Truncated {
            needed_bytes,
            file_bytes,
        });
    }
    Ok(directory_size)
}

/// Reads the directory and footer at the end of a segment file of `file_bytes` bytes,
/// as hostile data.
///
/// # Errors
///
/// Any [`SegmentFormatError`].
pub fn decode_segment_tail(
    tail: &[u8],
    file_bytes: u64,
) -> Result<PageDirectory, SegmentFormatError> {
    let truncated = SegmentFormatError::Truncated {
        needed_bytes: size_as_u64(SEGMENT_FOOTER_SIZE_BYTES),
        file_bytes,
    };
    let footer_start = tail
        .len()
        .checked_sub(SEGMENT_FOOTER_SIZE_BYTES)
        .ok_or(truncated)?;
    let (before_footer, footer_bytes) = tail.split_at(footer_start);
    let footer: [u8; SEGMENT_FOOTER_SIZE_BYTES] = footer_bytes.try_into().unwrap_or_default();
    let directory_size = directory_size_from_footer(&footer, file_bytes)?;
    let directory_size_usize = usize::try_from(directory_size).unwrap_or(usize::MAX);
    let directory_start = before_footer
        .len()
        .checked_sub(directory_size_usize)
        .ok_or(SegmentFormatError::Truncated {
            needed_bytes: directory_size + size_as_u64(SEGMENT_FOOTER_SIZE_BYTES),
            file_bytes: size_as_u64(tail.len()),
        })?;
    let directory_bytes = before_footer.get(directory_start..).unwrap_or_default();
    check_directory_checksum(&footer, directory_bytes)?;
    let directory_offset = file_bytes - directory_size - size_as_u64(SEGMENT_FOOTER_SIZE_BYTES);
    decode_directory(directory_bytes, directory_offset)
}

fn check_directory_checksum(
    footer: &[u8; SEGMENT_FOOTER_SIZE_BYTES],
    directory_bytes: &[u8],
) -> Result<(), SegmentFormatError> {
    let checksum_part = footer.get(4..12).unwrap_or_default();
    let stored = u64::from_le_bytes(checksum_part.try_into().unwrap_or_default());
    let computed = content_checksum(directory_bytes);
    if stored != computed {
        return Err(SegmentFormatError::ChecksumMismatch { stored, computed });
    }
    Ok(())
}

fn decode_directory(
    directory_bytes: &[u8],
    directory_offset_bytes: u64,
) -> Result<PageDirectory, SegmentFormatError> {
    let Some((&version, entries)) = directory_bytes.split_first() else {
        return Err(SegmentFormatError::UnknownVersion { found: None });
    };
    let Some(layout) = PageLayout::of_version(version) else {
        return Err(SegmentFormatError::UnknownVersion {
            found: Some(version),
        });
    };
    let mut reader = ByteReader::new(entries);
    let page_count = read_page_count(&mut reader)?;
    let mut directory = PageDirectory::with_layout(layout);
    let mut previous_threshold: Option<[u8; COIN_KEY_SIZE_BYTES]> = None;
    for page_position in 0..page_count {
        let separator = read_separator(&mut reader, page_position)?;
        let threshold = separator_threshold(separator);
        if previous_threshold.is_some_and(|previous| threshold <= previous) {
            return Err(SegmentFormatError::SeparatorsOutOfOrder { page_position });
        }
        previous_threshold = Some(threshold);
        let record_size_bytes = read_record_size(&mut reader, page_position)?;
        directory.push_page(separator, record_size_bytes);
    }
    let unread_bytes = reader.unread_byte_count();
    if unread_bytes != 0 {
        return Err(SegmentFormatError::TrailingDirectoryBytes { unread_bytes });
    }
    let records_end_bytes = directory.records_end_bytes();
    if records_end_bytes != directory_offset_bytes {
        return Err(SegmentFormatError::RecordsDoNotFillTheFile {
            records_end_bytes,
            directory_offset_bytes,
        });
    }
    Ok(directory)
}

fn read_page_count(reader: &mut ByteReader<'_>) -> Result<usize, SegmentFormatError> {
    let count = read_leb128(reader).map_err(SegmentFormatError::Leb128)?;
    let available_bytes = reader.unread_byte_count();
    if count > size_as_u64(available_bytes / MIN_DIRECTORY_ENTRY_SIZE_BYTES) {
        return Err(SegmentFormatError::CountAboveDirectoryBytes {
            count,
            available_bytes,
        });
    }
    usize::try_from(count).map_err(|_| SegmentFormatError::CountAboveDirectoryBytes {
        count,
        available_bytes,
    })
}

fn read_separator<'directory>(
    reader: &mut ByteReader<'directory>,
    page_position: usize,
) -> Result<&'directory [u8], SegmentFormatError> {
    let length_bytes = read_leb128(reader).map_err(SegmentFormatError::Leb128)?;
    let is_first_page = page_position == 0;
    let is_length_allowed = if is_first_page {
        length_bytes == 0
    } else {
        length_bytes > 0 && length_bytes <= size_as_u64(COIN_KEY_SIZE_BYTES)
    };
    if !is_length_allowed {
        return Err(SegmentFormatError::SeparatorLengthOutOfBounds {
            page_position,
            length_bytes,
        });
    }
    let length = usize::try_from(length_bytes).unwrap_or(usize::MAX);
    reader
        .read_bytes(length)
        .map_err(|_| SegmentFormatError::DirectoryTruncated)
}

fn read_record_size(
    reader: &mut ByteReader<'_>,
    page_position: usize,
) -> Result<u64, SegmentFormatError> {
    let size_bytes = read_leb128(reader).map_err(SegmentFormatError::Leb128)?;
    if size_bytes == 0 || size_bytes > size_as_u64(MAX_PAGE_RECORD_SIZE_BYTES) {
        return Err(SegmentFormatError::RecordSizeOutOfBounds {
            page_position,
            size_bytes,
        });
    }
    Ok(size_bytes)
}

#[cfg(test)]
mod tests {
    use super::{
        BLOCK_SIZE_BYTES, PageDirectory, PageLayout, SegmentFormatError, SegmentNumber,
        decode_segment_tail, encode_segment_tail,
    };
    use crate::engine::key::{COIN_KEY_SIZE_BYTES, separator_admits};

    /// The sizes of records around that of a block, and where each starts when none lies across two
    /// blocks it could be out of.
    const RECORD_SIZES_AND_STARTS: [(u64, u64); 9] = [
        (4_000, 0),
        (96, 4_000),
        (4_096, 4_096),
        (50, 8_192),
        (4_050, 12_288),
        (5_000, 16_384),
        (100, 21_384),
        (3_990, 24_576),
        (1, 28_566),
    ];

    fn directory_within_blocks() -> PageDirectory {
        let mut directory = PageDirectory::with_layout(PageLayout::WithinBlocks);
        for (page, (size_bytes, _)) in (0..).zip(RECORD_SIZES_AND_STARTS) {
            let separator: &[u8] = if page == 0 { &[] } else { &[page] };
            directory.push_page(separator, size_bytes);
        }
        directory
    }

    /// The memory that the store says its directories take: a number of eight bytes for the separator of each
    /// page and one for its end, and the separators that do not fit, whole.
    #[test]
    fn derived_the_memory_said_counts_every_part_of_the_directory() {
        let directory = directory_within_blocks();
        assert_eq!(directory.layout(), PageLayout::WithinBlocks);
        let short_bytes = 9 * (8 + 8);
        assert_eq!(directory.memory_bytes(), short_bytes);
        let mut with_a_whole_key = directory;
        with_a_whole_key.push_page(&[0xff; COIN_KEY_SIZE_BYTES], 100);
        let whole_bytes = size_of::<super::WholeSeparator>() + COIN_KEY_SIZE_BYTES;
        assert_eq!(
            with_a_whole_key.memory_bytes(),
            short_bytes + 8 + 8 + whole_bytes
        );
    }

    #[test]
    fn passing_a_page_that_would_cross_a_block_starts_the_next_one() {
        let directory = directory_within_blocks();
        for (page_position, (size_bytes, start)) in RECORD_SIZES_AND_STARTS.iter().enumerate() {
            let address = directory.address(SegmentNumber(1), page_position).unwrap();
            assert_eq!(address.offset_bytes, *start, "page {page_position}");
            assert_eq!(u64::from(address.size_bytes), *size_bytes);
        }
    }

    #[test]
    fn inverse_a_directory_within_blocks_is_read_back() {
        let directory = directory_within_blocks();
        let tail = encode_segment_tail(&directory);
        let file_bytes = directory.records_end_bytes() + u64::try_from(tail.len()).unwrap();
        assert_eq!(decode_segment_tail(&tail, file_bytes), Ok(directory));
    }

    /// Every byte between two pages, one at a time, and a file that ends before one.
    #[test]
    fn breaking_bytes_between_the_pages_are_refused() {
        let directory = directory_within_blocks();
        let records_bytes = usize::try_from(directory.records_end_bytes()).unwrap();
        let mut bytes = vec![0; records_bytes];
        assert_eq!(directory.check_padding(&bytes), Ok(()));
        // Before the pages 4, 5 and 7: 8,242 to 12,287, 16,338 to 16,383, and 21,484 to 24,575.
        for (page_position, padding) in
            [(4, 8_242..12_288), (5, 16_338..16_384), (7, 21_484..24_576)]
        {
            for position in padding {
                bytes[position] = 1;
                let refused = SegmentFormatError::PaddingNotEmpty { page_position };
                assert_eq!(directory.check_padding(&bytes), Err(refused), "{position}");
                bytes[position] = 0;
            }
        }
        let refused = SegmentFormatError::PaddingNotEmpty { page_position: 7 };
        assert_eq!(directory.check_padding(&bytes[..24_000]), Err(refused));
    }

    /// Pages smaller than a block follow each other as in the first format, whatever they cross.
    #[test]
    fn neutral_small_pages_stay_end_to_end() {
        assert_eq!(PageLayout::for_pages_of(4_095), PageLayout::EndToEnd);
        assert_eq!(PageLayout::for_pages_of(4_096), PageLayout::WithinBlocks);
        let mut directory = PageDirectory::with_layout(PageLayout::for_pages_of(512));
        for page in 0..100 {
            directory.push_page(&[page][usize::from(page == 0)..], 500);
        }
        assert_eq!(directory, {
            let mut first_format = PageDirectory::default();
            for page in 0..100 {
                first_format.push_page(&[page][usize::from(page == 0)..], 500);
            }
            first_format
        });
        assert_eq!(directory.records_end_bytes(), 50_000);
        assert!(directory.records_end_bytes() > BLOCK_SIZE_BYTES);
    }

    /// Separators of every length: short ones, those of a transaction whose outputs fill many pages,
    /// longer than what is kept as a number, and one that ends with a zero byte.
    fn separators() -> Vec<Vec<u8>> {
        let mut separators = vec![Vec::new(), vec![0x10], vec![0x10, 0x20], vec![0x30, 0x00]];
        for output_index in 1..=60 {
            let mut key = vec![0x44; 32];
            key.extend([0, 0, 0, output_index]);
            separators.push(key);
        }
        separators.push([0x44; 32].iter().copied().chain([0, 0, 1]).collect());
        separators.push(vec![0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x45]);
        separators.push(vec![0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x45]);
        separators.push(vec![0x50; 9]);
        separators.push(vec![0xff; 8]);
        separators
    }

    fn directory() -> PageDirectory {
        let mut directory = PageDirectory::default();
        for (separator, size_bytes) in separators().iter().zip(1..) {
            directory.push_page(separator, size_bytes);
        }
        directory
    }

    #[test]
    fn inverse_each_separator_is_given_back() {
        let directory = directory();
        let tail = encode_segment_tail(&directory);
        let file_bytes = directory.records_end_bytes() + u64::try_from(tail.len()).unwrap();
        let decoded = decode_segment_tail(&tail, file_bytes).unwrap();
        for (page_position, separator) in separators().iter().enumerate() {
            assert_eq!(*directory.separator(page_position), **separator);
            assert_eq!(*decoded.separator(page_position), **separator);
        }
    }

    /// A key at each separator, one below and one above: the page is the last whose separator admits
    /// it, found by comparing them all.
    #[test]
    fn derived_each_key_goes_to_the_last_page_that_admits_it() {
        let directory = directory();
        for separator in separators() {
            let mut key = [0; COIN_KEY_SIZE_BYTES];
            key[..separator.len()].copy_from_slice(&separator);
            for last_byte in [separator.len().saturating_sub(1), COIN_KEY_SIZE_BYTES - 1] {
                for change in [0, 1, u8::MAX] {
                    let mut near = key;
                    near[last_byte] = near[last_byte].wrapping_add(change);
                    let admitting = separators()
                        .iter()
                        .rposition(|other| separator_admits(other, &near));
                    assert_eq!(directory.page_for(&near), admitting, "{near:?}");
                }
            }
        }
    }

    /// Short separators take eight bytes each, and the long ones their own beside.
    #[test]
    fn neutral_a_directory_of_short_separators_keeps_none_whole() {
        let mut directory = PageDirectory::default();
        for page in 0..=u8::MAX {
            directory.push_page(&[page][usize::from(page == 0)..], 1);
        }
        assert_eq!(directory.whole_separators, []);
        assert_eq!(directory.memory_bytes(), 256 * 16);
    }
}
