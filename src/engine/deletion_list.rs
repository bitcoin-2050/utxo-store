// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The deletion markers of a sorted run, on the disk.
//!
//! Under [`YoungZonePolicy::SortedRuns`](crate::YoungZonePolicy::SortedRuns), the young zone is
//! frozen and written as a sorted run: its coins go to segments, as the merges write them, and
//! its tombstones (the coins of older layers that blocks spent) go to a **deletion list**, used up
//! by the next merge.
//!
//! A deletion list is a segment-shaped file: records of [`ContentKind::DeletionPage`], each
//! the coin keys of one page in strictly increasing order, then the directory of the pages
//! and the footer of a segment (`segment_format.rs`). A page is found by its separator, as
//! a coin's page is; a key is found in its page by a binary search. A filter over the
//! keys' hashes, rebuilt when the list is opened, spares the page read of almost every key
//! the list does not hold.

use std::fs::File;
use std::path::Path;

use crate::contract::OutPoint;
use crate::engine::error::{EngineError, io_error};
use crate::engine::files::MAX_SEGMENT_FILE_BYTES;
use crate::engine::hashed_key::{HashedOutPoint, KeyHasher};
use crate::engine::key::{COIN_KEY_SIZE_BYTES, coin_key, separator_admits, shortest_separator};
use crate::engine::obfuscation::ObfuscationKey;
use crate::engine::paged_file::{PagedFile, PagedFileKind};
use crate::engine::segment_format::{
    PageAddress, PageDirectory, SEGMENT_FOOTER_SIZE_BYTES, SegmentNumber, decode_segment_tail,
};
use crate::engine::txid_filter::TxidFilter;
use crate::held_files;
use crate::page_record::{ContentKind, MAX_PAGE_ENVELOPE_SIZE_BYTES, open_record};
use crate::sizes::size_as_u64;

/// The extension of a deletion list's file.
pub(crate) const DELETION_LIST_EXTENSION: &str = "deletions";

/// The file name of deletion list `number`.
pub(crate) fn deletion_list_file_name(number: SegmentNumber) -> String {
    format!("{:016x}.{DELETION_LIST_EXTENSION}", number.0)
}

/// Why a deletion page does not decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeletionPageError {
    /// The page is not a whole number of coin keys.
    PartialKey {
        /// The page's size.
        size_bytes: usize,
    },
    /// A key is not after the one before it.
    KeysOutOfOrder {
        /// The position of the key in the page.
        key_position: usize,
    },
    /// The page holds no key.
    Empty,
}

/// The keys of a deletion page, checked: a whole number of coin keys, strictly increasing.
///
/// # Errors
///
/// [`DeletionPageError`] for a page that is not one.
pub fn checked_deletion_keys(
    content: &[u8],
) -> Result<Vec<[u8; COIN_KEY_SIZE_BYTES]>, DeletionPageError> {
    let (keys, rest) = content.as_chunks::<COIN_KEY_SIZE_BYTES>();
    if !rest.is_empty() {
        return Err(DeletionPageError::PartialKey {
            size_bytes: content.len(),
        });
    }
    if keys.is_empty() {
        return Err(DeletionPageError::Empty);
    }
    for (key_position, pair) in keys.windows(2).enumerate() {
        let [previous, next] = pair else {
            continue;
        };
        if previous >= next {
            return Err(DeletionPageError::KeysOutOfOrder {
                key_position: key_position.saturating_add(1),
            });
        }
    }
    Ok(keys.to_vec())
}

/// Whether the deletion page `content`, already checked when its list was opened, holds
/// `outpoint`.
pub(crate) fn page_holds(content: &[u8], outpoint: &OutPoint) -> bool {
    let (keys, _) = content.as_chunks::<COIN_KEY_SIZE_BYTES>();
    keys.binary_search(&coin_key(outpoint)).is_ok()
}

/// A deletion list, open: its pages' directory and the filter of its keys.
#[derive(Debug, Clone)]
pub(crate) struct DeletionList {
    pub(crate) number: SegmentNumber,
    pub(crate) directory: PageDirectory,
    filter: TxidFilter,
    pub(crate) file_size_bytes: u64,
}

impl DeletionList {
    /// An empty list numbered `number` whose file takes `file_size_bytes`: the unit tests'
    /// runs, whose sizes alone matter.
    #[cfg(test)]
    pub(crate) fn sized_for_tests(number: SegmentNumber, file_size_bytes: u64) -> DeletionList {
        DeletionList {
            number,
            directory: PageDirectory::default(),
            filter: filter_of(&[]),
            file_size_bytes,
        }
    }

    /// Whether the list may hold `key`: false is certain, true needs the page.
    pub(crate) fn may_hold(&self, key: &HashedOutPoint) -> bool {
        self.filter.may_contain(key.outpoint_hash())
    }

    /// The page that would hold `outpoint`.
    pub(crate) fn address_for(&self, outpoint: &OutPoint) -> Option<PageAddress> {
        let page_position = self.directory.page_for(&coin_key(outpoint))?;
        self.directory.address(self.number, page_position)
    }

    /// The bytes of memory its directory and filter take.
    pub(crate) fn memory_bytes(&self) -> usize {
        self.directory
            .memory_bytes()
            .saturating_add(self.filter.memory_bytes())
    }
}

/// Writes a deletion list from keys given in strictly increasing order.
pub(crate) struct DeletionWriter {
    number: SegmentNumber,
    file: PagedFile,
    page_target_bytes: usize,
    page: Vec<u8>,
    page_first: Option<OutPoint>,
    page_last: Option<OutPoint>,
    previous_page_last: Option<OutPoint>,
    hashes: Vec<u64>,
}

impl DeletionWriter {
    /// A new list `number` in `directory`, its pages near `page_target_bytes`.
    ///
    /// # Errors
    ///
    /// The file cannot be created (it must not exist).
    pub(crate) fn create(
        directory: &Path,
        number: SegmentNumber,
        page_target_bytes: usize,
        obfuscation: ObfuscationKey,
    ) -> Result<DeletionWriter, EngineError> {
        let path = directory.join(deletion_list_file_name(number));
        let kind = PagedFileKind::DeletionList;
        Ok(DeletionWriter {
            number,
            file: PagedFile::create(kind, number, path, page_target_bytes, obfuscation)?,
            page_target_bytes,
            page: Vec::new(),
            page_first: None,
            page_last: None,
            previous_page_last: None,
            hashes: Vec::new(),
        })
    }

    /// Adds `key`, after every key added before.
    ///
    /// # Errors
    ///
    /// [`EngineError::KeysOutOfOrder`], or the file's failure.
    pub(crate) fn push(&mut self, key: &HashedOutPoint) -> Result<(), EngineError> {
        let previous = self.page_last.or(self.previous_page_last);
        if let Some(previous) = previous
            && previous >= key.outpoint
        {
            return Err(EngineError::KeysOutOfOrder {
                previous,
                next: key.outpoint,
            });
        }
        let size_with_key = self.page.len() + COIN_KEY_SIZE_BYTES + MAX_PAGE_ENVELOPE_SIZE_BYTES;
        if size_with_key > self.page_target_bytes && !self.page.is_empty() {
            self.write_page()?;
        }
        self.page.extend_from_slice(&coin_key(&key.outpoint));
        self.page_first.get_or_insert(key.outpoint);
        self.page_last = Some(key.outpoint);
        self.hashes.push(key.outpoint_hash());
        Ok(())
    }

    fn write_page(&mut self) -> Result<(), EngineError> {
        let (Some(first), Some(last)) = (self.page_first.take(), self.page_last.take()) else {
            return Ok(());
        };
        let separator = match self.previous_page_last {
            Some(previous_last) => shortest_separator(&previous_last, &first),
            None => Vec::new(),
        };
        self.file
            .push_page(ContentKind::DeletionPage, &separator, &self.page)?;
        self.page.clear();
        self.previous_page_last = Some(last);
        Ok(())
    }

    /// Writes the last page, the directory and the footer, and syncs the file.
    ///
    /// # Errors
    ///
    /// The file's failure.
    pub(crate) fn finish(mut self) -> Result<DeletionList, EngineError> {
        self.write_page()?;
        let ended = self.file.end()?;
        ended.unsynced.sync()?;
        Ok(DeletionList {
            number: self.number,
            directory: ended.directory,
            filter: filter_of(&self.hashes),
            file_size_bytes: ended.size_bytes,
        })
    }
}

/// The filter of keys of `hashes`.
fn filter_of(hashes: &[u64]) -> TxidFilter {
    let mut filter = TxidFilter::with_capacity(hashes.len());
    for hash in hashes {
        filter.insert(*hash);
    }
    filter
}

/// Opens deletion list `number` of `expected_size_bytes` in `directory`: every page read
/// and checked, the filter rebuilt.
///
/// # Errors
///
/// A file of another size, a damaged page or directory, keys out of order.
pub(crate) fn open_deletion_list(
    directory: &Path,
    number: SegmentNumber,
    expected_size_bytes: u64,
    key_hasher: &KeyHasher,
    obfuscation: ObfuscationKey,
) -> Result<(File, DeletionList), EngineError> {
    let path = directory.join(deletion_list_file_name(number));
    let file = held_files::open(&path).map_err(io_error("opening deletion list", &path))?;
    let found_bytes = file
        .metadata()
        .map_err(io_error("reading deletion list size", &path))?
        .len();
    let is_too_small = found_bytes < size_as_u64(SEGMENT_FOOTER_SIZE_BYTES);
    if found_bytes != expected_size_bytes || is_too_small {
        return Err(EngineError::SegmentFileSize {
            number,
            expected_bytes: expected_size_bytes,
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
    let read = held_files::read(&path).map_err(io_error("reading deletion list", &path))?;
    let bytes = obfuscation.applied_to_file(read);
    let page_directory = decode_segment_tail(&bytes, found_bytes)
        .map_err(|error| EngineError::Segment { number, error })?;
    page_directory
        .check_padding(&bytes)
        .map_err(|error| EngineError::Segment { number, error })?;
    let hashes = checked_hashes(number, &page_directory, &bytes, key_hasher)?;
    Ok((
        file,
        DeletionList {
            number,
            directory: page_directory,
            filter: filter_of(&hashes),
            file_size_bytes: found_bytes,
        },
    ))
}

/// The hashes of every key of the list, its pages checked in order on the way.
fn checked_hashes(
    number: SegmentNumber,
    directory: &PageDirectory,
    bytes: &[u8],
    key_hasher: &KeyHasher,
) -> Result<Vec<u64>, EngineError> {
    let mut hashes = Vec::new();
    let mut last_key: Option<[u8; COIN_KEY_SIZE_BYTES]> = None;
    for page_position in 0..directory.page_count() {
        let out_of_order = EngineError::PageOutOfOrder {
            number,
            page_position,
        };
        let content = page_content_in(number, directory, bytes, page_position)?;
        let keys = checked_deletion_keys(content).map_err(|error| EngineError::DeletionPage {
            number,
            page_position,
            error,
        })?;
        let (Some(first), Some(last)) = (keys.first(), keys.last()) else {
            return Err(out_of_order);
        };
        let is_after_previous = last_key.is_none_or(|previous| previous < *first);
        let is_admitted = separator_admits(&directory.separator(page_position), first);
        let is_before_next = page_position + 1 >= directory.page_count()
            || !separator_admits(&directory.separator(page_position + 1), last);
        if !is_after_previous || !is_admitted || !is_before_next {
            return Err(out_of_order);
        }
        for key in &keys {
            hashes.push(key_hasher.key(&outpoint_of(key)).outpoint_hash());
        }
        last_key = Some(*last);
    }
    Ok(hashes)
}

/// The outpoint of a coin key.
pub(crate) fn outpoint_of(key: &[u8; COIN_KEY_SIZE_BYTES]) -> OutPoint {
    let (txid_part, index_part) = key.split_at(32);
    let mut txid = [0_u8; 32];
    txid.copy_from_slice(txid_part);
    let mut index_bytes = [0_u8; 4];
    index_bytes.copy_from_slice(index_part);
    OutPoint {
        txid,
        output_index: u32::from_be_bytes(index_bytes),
    }
}

/// The content of page `page_position` of the list's `bytes`, its envelope checked.
fn page_content_in<'list>(
    number: SegmentNumber,
    directory: &PageDirectory,
    bytes: &'list [u8],
    page_position: usize,
) -> Result<&'list [u8], EngineError> {
    let out_of_order = EngineError::PageOutOfOrder {
        number,
        page_position,
    };
    let address = directory
        .address(number, page_position)
        .ok_or(out_of_order.clone())?;
    let start = usize::try_from(address.offset_bytes).unwrap_or(usize::MAX);
    let end = start.saturating_add(usize::try_from(address.size_bytes).unwrap_or(usize::MAX));
    let record = bytes.get(start..end).ok_or(out_of_order)?;
    open_record(record, ContentKind::DeletionPage).map_err(|error| EngineError::PageRecord {
        number,
        page_position,
        error,
    })
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        reason = "helpers of the tests: a failure is the test failure, with its location"
    )]

    use std::fs;
    // `File` and `open_deletion_list` serve the test of the sizes alone, which is for Unix.
    #[cfg(unix)]
    use std::fs::File;
    use std::path::{Path, PathBuf};

    #[cfg(unix)]
    use super::open_deletion_list;
    use super::{DeletionList, DeletionWriter, deletion_list_file_name, page_holds};
    use crate::contract::OutPoint;
    use crate::engine::error::EngineError;
    use crate::engine::hashed_key::KeyHasher;
    use crate::engine::obfuscation::ObfuscationKey;
    use crate::engine::segment_format::SegmentNumber;

    const NUMBER: SegmentNumber = SegmentNumber(1);
    const KEY_BYTES: usize = 36;
    /// The codes, the two sizes and the checksum around a page.
    const AROUND_A_PAGE_BYTES: usize = 17;

    fn scratch_directory(name: &str) -> PathBuf {
        let name = format!("utxo-store-deletions-{}-{name}", std::process::id());
        let directory = crate::test_folders::own_folder().join(name);
        fs::remove_dir_all(&directory).ok();
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn outpoint(output_index: u32) -> OutPoint {
        OutPoint {
            txid: [7; 32],
            output_index,
        }
    }

    /// The list of the first `key_count` outputs, in pages of at most `page_target_bytes`.
    fn list_of(directory: &Path, key_count: u32, page_target_bytes: usize) -> DeletionList {
        let key_hasher = KeyHasher::default();
        let obfuscation = ObfuscationKey::NONE;
        let mut writer =
            DeletionWriter::create(directory, NUMBER, page_target_bytes, obfuscation).unwrap();
        for output_index in 0..key_count {
            writer
                .push(&key_hasher.key(&outpoint(output_index)))
                .unwrap();
        }
        writer.finish().unwrap()
    }

    /// A page takes keys as long as it stays within its size, up to its last byte, and one key at least.
    #[test]
    fn derived_a_page_holds_as_many_keys_as_its_size_allows() {
        const TEN_KEYS_BYTES: usize = 10 * KEY_BYTES + AROUND_A_PAGE_BYTES;
        for (page_target_bytes, page_count) in
            [(TEN_KEYS_BYTES, 10), (TEN_KEYS_BYTES - 1, 12), (1, 100)]
        {
            let directory = scratch_directory("page-size");
            let list = list_of(&directory, 100, page_target_bytes);
            assert_eq!(list.directory.page_count(), page_count);
            fs::remove_dir_all(&directory).unwrap();
        }
    }

    /// Each key is found in the page its directory gives, and the next one is not: a coin said deleted would
    /// be lost.
    #[test]
    fn passing_each_key_is_in_the_page_its_directory_gives() {
        let directory = scratch_directory("pages");
        let list = list_of(&directory, 100, 500);
        let bytes = fs::read(directory.join(deletion_list_file_name(NUMBER))).unwrap();
        for output_index in [0, 13, 50, 99, 100] {
            let address = list.address_for(&outpoint(output_index)).unwrap();
            let start = usize::try_from(address.offset_bytes).unwrap();
            let end = start + usize::try_from(address.size_bytes).unwrap();
            let record = bytes.get(start..end).unwrap();
            let page = super::open_record(record, super::ContentKind::DeletionPage).unwrap();
            assert_eq!(
                page_holds(page, &outpoint(output_index)),
                output_index < 100
            );
        }
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn breaking_a_key_that_does_not_follow_the_one_before_is_refused() {
        let directory = scratch_directory("order");
        let key_hasher = KeyHasher::default();
        let mut writer =
            DeletionWriter::create(&directory, NUMBER, 500, ObfuscationKey::NONE).unwrap();
        writer.push(&key_hasher.key(&outpoint(5))).unwrap();
        for next in [outpoint(5), outpoint(4)] {
            let expected = EngineError::KeysOutOfOrder {
                previous: outpoint(5),
                next,
            };
            assert_eq!(writer.push(&key_hasher.key(&next)), Err(expected));
        }
        fs::remove_dir_all(&directory).unwrap();
    }

    /// The memory counted for a list is that of its directory and of its filter.
    #[test]
    fn derived_the_memory_said_is_that_of_the_directory_and_the_filter() {
        let directory = scratch_directory("memory");
        let list = list_of(&directory, 100, 500);
        let filter_bytes = list.filter.memory_bytes();
        let directory_bytes = list.directory.memory_bytes();
        assert!(filter_bytes > 1 && directory_bytes > 1);
        assert_eq!(list.memory_bytes(), filter_bytes + directory_bytes);
        fs::remove_dir_all(&directory).unwrap();
    }

    /// A list has its footer at least, 20 bytes, and a gibibyte at most, which a file with a hole has
    /// without taking it. What is within these sizes is read, and refused here for what it holds.
    #[cfg(unix)]
    #[test]
    fn breaking_a_list_smaller_or_larger_than_any_is_refused_on_its_size() {
        const SMALLEST_BYTES: u64 = 20;
        const LARGEST_BYTES: u64 = 1 << 30;
        let directory = scratch_directory("sizes");
        let path = directory.join(deletion_list_file_name(NUMBER));
        let refusal_with = |size_bytes, expected_bytes| {
            File::create(&path).unwrap().set_len(size_bytes).unwrap();
            let hasher = KeyHasher::default();
            let key = ObfuscationKey::NONE;
            open_deletion_list(&directory, NUMBER, expected_bytes, &hasher, key).unwrap_err()
        };
        for (found_bytes, expected_bytes) in [(19, 19), (0, 0), (30, 31)] {
            let expected = EngineError::SegmentFileSize {
                number: NUMBER,
                expected_bytes,
                found_bytes,
            };
            assert_eq!(refusal_with(found_bytes, expected_bytes), expected);
        }
        let of_zeros = refusal_with(SMALLEST_BYTES, SMALLEST_BYTES);
        assert!(
            matches!(of_zeros, EngineError::Segment { .. }),
            "{of_zeros}"
        );
        let above = EngineError::FileAboveBound {
            path: path.clone(),
            size_bytes: LARGEST_BYTES + 1,
            bound_bytes: LARGEST_BYTES,
        };
        assert_eq!(refusal_with(LARGEST_BYTES + 1, LARGEST_BYTES + 1), above);
        fs::remove_dir_all(&directory).unwrap();
    }
}
