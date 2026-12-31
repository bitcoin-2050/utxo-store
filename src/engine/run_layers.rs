// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the sorted runs say in one key range, read from their files, and how
//! their layers resolve into a segment's merge.
//!
//! A compaction merges one segment with the runs it has not absorbed. It reads, of each run, only
//! the pages whose range meets the segment's: the run's page directories, in RAM, give them. The
//! pages of one file that meet the range follow each other, so they come in one read.

use std::iter::Peekable;
use std::ops::{Bound, RangeBounds, RangeInclusive};
use std::path::Path;
use std::sync::Arc;
use std::vec;

use crate::coin_page::{
    CoinPageDecodeError, RawCoin, StoredCoin, decode_coin_page_with_table, raw_coins_of_page,
};
use crate::contract::OutPoint;
use crate::engine::cold::ColdSegment;
use crate::engine::deletion_list::{checked_deletion_keys, deletion_list_file_name, outpoint_of};
use crate::engine::error::{EngineError, io_error};
use crate::engine::key::{COIN_KEY_SIZE_BYTES, coin_key, key_after, separator_threshold};
use crate::engine::merge_walk::Keyed;
use crate::engine::obfuscation::ObfuscationKey;
use crate::engine::positioned_read::PositionedRead;
use crate::engine::read_counts::{ReadCounters, ReadPurpose};
use crate::engine::segment_file::{SegmentFiles, segment_file_name};
use crate::engine::segment_format::{PageAddress, PageDirectory, SegmentNumber};
use crate::engine::sorted_run::SortedRun;
use crate::held_files;
use crate::page_record::{ContentKind, open_record};
use crate::script_table::ScriptTable;

/// A coin key, as the pages order them.
pub(crate) type CoinKey = [u8; COIN_KEY_SIZE_BYTES];

/// Where a reader of segment and run files finds them.
#[derive(Clone, Copy)]
pub(crate) enum FileReader<'files> {
    /// By their paths in the engine's directory, obfuscated by the key given, each read
    /// counted for the maintenance: the maintenance thread's jobs. That thread alone
    /// deletes files, and never one its own state still names.
    Directory(&'files Path, ObfuscationKey, &'files ReadCounters),
    /// Through the files the block's thread holds open: its walks. The maintenance thread
    /// deletes a file once its own manifest no longer names it, which may come before the
    /// block's thread takes the report; an open file is still read whole after that.
    Open(&'files SegmentFiles),
}

impl FileReader<'_> {
    /// Reads `buffer.len()` bytes at `offset_bytes` of file `number`, which is named
    /// `file_name` in the directory, and reads them back from their obfuscation.
    ///
    /// # Errors
    ///
    /// The file is not there (or not open), or shorter than asked.
    pub(crate) fn read_exact_at(
        self,
        number: SegmentNumber,
        file_name: &str,
        offset_bytes: u64,
        buffer: &mut [u8],
    ) -> Result<(), EngineError> {
        let obfuscation = match self {
            FileReader::Directory(directory, obfuscation, counters) => {
                let path = directory.join(file_name);
                let file = held_files::open(&path).map_err(io_error("opening run file", &path))?;
                file.read_exact_at(buffer, offset_bytes)
                    .map_err(io_error("reading run pages", &path))?;
                counters.count(ReadPurpose::Maintenance, buffer.len());
                obfuscation
            }
            FileReader::Open(files) => {
                let path = Path::new(file_name);
                let file = files
                    .open
                    .file(number)
                    .ok_or(EngineError::MaintenanceOutOfStep { segment: number })?;
                file.read_exact_at(buffer, offset_bytes)
                    .map_err(io_error("reading open file", path))?;
                files.read_counters.count(ReadPurpose::Walk, buffer.len());
                files.obfuscation
            }
        };
        obfuscation.apply(buffer, offset_bytes);
        Ok(())
    }
}

/// A range of keys: from `start`, included, to `end`, excluded (no end for the last).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyRange {
    start: CoinKey,
    end: Option<CoinKey>,
}

impl KeyRange {
    /// From `start`, included, to `end`, excluded (no end: every key after `start`).
    pub(crate) fn between(start: CoinKey, end: Option<CoinKey>) -> KeyRange {
        KeyRange { start, end }
    }

    /// The keys of the outpoints of `outpoints`; `None` when it holds none.
    pub(crate) fn of_outpoints(outpoints: &impl RangeBounds<OutPoint>) -> Option<KeyRange> {
        let start = match outpoints.start_bound() {
            Bound::Included(first) => coin_key(first),
            Bound::Excluded(before) => key_after(&coin_key(before))?,
            Bound::Unbounded => KeyRange::every_key().start,
        };
        let end = match outpoints.end_bound() {
            Bound::Included(last) => key_after(&coin_key(last)),
            Bound::Excluded(end) => Some(coin_key(end)),
            Bound::Unbounded => None,
        };
        let is_empty = end.is_some_and(|end| end <= start);
        (!is_empty).then(|| KeyRange::between(start, end))
    }

    /// The first key of the range.
    pub(crate) fn start(&self) -> CoinKey {
        self.start
    }

    /// The key the range ends before, if any.
    pub(crate) fn end(&self) -> Option<CoinKey> {
        self.end
    }

    /// Every key.
    pub(crate) fn every_key() -> KeyRange {
        KeyRange {
            start: [0; COIN_KEY_SIZE_BYTES],
            end: None,
        }
    }

    /// The range of segment `position` of `segments`: from its lower bound to the next
    /// one's, if any.
    pub(crate) fn of_segment(segments: &[Arc<ColdSegment>], position: usize) -> KeyRange {
        let lower_bound = segments
            .get(position)
            .map_or(&[][..], |segment| segment.lower_bound.as_slice());
        let next_lower_bound = segments
            .get(position.saturating_add(1))
            .map(|segment| segment.lower_bound.as_slice());
        KeyRange {
            start: separator_threshold(lower_bound),
            end: next_lower_bound.map(separator_threshold),
        }
    }

    /// Whether `outpoint` is in the range.
    pub(crate) fn holds(&self, outpoint: &OutPoint) -> bool {
        self.holds_key(&coin_key(outpoint))
    }

    fn holds_key(&self, key: &CoinKey) -> bool {
        let is_before_end = self.end.is_none_or(|end| *key < end);
        *key >= self.start && is_before_end
    }

    /// Whether the two ranges share a key.
    fn meets(&self, other: &KeyRange) -> bool {
        let starts_before_other_ends = other.end.is_none_or(|end| self.start < end);
        let other_starts_before_end = self.end.is_none_or(|end| other.start < end);
        starts_before_other_ends && other_starts_before_end
    }

    /// The keys both ranges hold; `None` when they share none.
    pub(crate) fn shared_with(&self, other: &KeyRange) -> Option<KeyRange> {
        if !self.meets(other) {
            return None;
        }
        let end = if self.ends_within(other) {
            self.end
        } else {
            other.end
        };
        Some(KeyRange::between(self.start.max(other.start), end))
    }

    /// The range cut at `cut_keys`, in increasing order: the parts, in key order, cover the
    /// range exactly. A key outside the range, or not after the previous cut, is skipped,
    /// so that no part is empty; no key gives the range itself.
    pub(crate) fn cut_at(&self, cut_keys: &[CoinKey]) -> Vec<KeyRange> {
        let mut parts = Vec::with_capacity(cut_keys.len().saturating_add(1));
        let mut part_start = self.start;
        for cut_key in cut_keys {
            let is_before_end = self.end.is_none_or(|end| *cut_key < end);
            if *cut_key <= part_start || !is_before_end {
                continue;
            }
            parts.push(KeyRange::between(part_start, Some(*cut_key)));
            part_start = *cut_key;
        }
        parts.push(KeyRange::between(part_start, self.end));
        parts
    }

    /// Whether the range ends at or before `other` does.
    fn ends_within(&self, other: &KeyRange) -> bool {
        match (self.end, other.end) {
            (_, None) => true,
            (None, Some(_)) => false,
            (Some(end), Some(other_end)) => end <= other_end,
        }
    }
}

/// What one layer above the segments says in a key range: the keys it deletes from older
/// layers and the coins it holds, both in key order. In a layer, deletions come first: a
/// replaced coin is deleted, then written again.
#[derive(Debug)]
pub(crate) struct LayerEntries<Entry = StoredCoin> {
    pub(crate) deleted: Vec<OutPoint>,
    pub(crate) coins: Vec<Entry>,
}

impl<Entry> Default for LayerEntries<Entry> {
    fn default() -> Self {
        LayerEntries {
            deleted: Vec::new(),
            coins: Vec::new(),
        }
    }
}

/// What a segment's merge takes from the layers above it: the coins to add, sorted, and
/// the tombstones of the coins it holds that the layers delete or replace, sorted.
#[derive(Debug)]
pub(crate) struct ResolvedInputs<Entry = StoredCoin> {
    pub(crate) migrants: Vec<Entry>,
    pub(crate) tombstones: Vec<OutPoint>,
}

/// The history of a key across the layers above a segment, told from the oldest layer on.
struct KeyHistory<Entry> {
    /// Whether the oldest layer's first word on the key is a deletion: the segment holds it. `None`
    /// before any word.
    is_in_segment: Option<bool>,
    /// The coin after the newest layer told so far, if any.
    last: Option<Entry>,
}

impl<Entry> KeyHistory<Entry> {
    const UNTOLD: Self = KeyHistory {
        is_in_segment: None,
        last: None,
    };

    /// A layer's deletion: of the segment's coin when no older layer spoke of the key, else of the
    /// coin an older layer left live. Whether there was one to delete.
    fn takes_deletion(&mut self) -> bool {
        if self.is_in_segment.is_none() {
            self.is_in_segment = Some(true);
            return true;
        }
        self.last.take().is_some()
    }

    /// A layer's coin: on a key no older layer spoke of, or one an older layer deleted. Whether the
    /// key was free.
    fn takes_coin(&mut self, coin: Entry) -> bool {
        self.is_in_segment.get_or_insert(false);
        self.last.replace(coin).is_none()
    }
}

/// An outpoint with its first bytes as a number, which tells nearly all of them apart: the layers are
/// merged by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct MergeKey {
    first_bytes: u64,
    outpoint: OutPoint,
}

impl MergeKey {
    fn from_outpoint(outpoint: OutPoint) -> MergeKey {
        let first_bytes = outpoint.txid.first_chunk().copied().unwrap_or_default();
        MergeKey {
            first_bytes: u64::from_be_bytes(first_bytes),
            outpoint,
        }
    }
}

/// A layer being merged, its entries taken key by key.
struct LayerCursor<Entry> {
    deleted: Peekable<vec::IntoIter<OutPoint>>,
    coins: Peekable<vec::IntoIter<Entry>>,
    /// The next key the layer speaks of; `None` past its last.
    next_key: Option<MergeKey>,
}

impl<Entry: Keyed> LayerCursor<Entry> {
    fn at_the_start_of(layer: LayerEntries<Entry>) -> LayerCursor<Entry> {
        let mut cursor = LayerCursor {
            deleted: layer.deleted.into_iter().peekable(),
            coins: layer.coins.into_iter().peekable(),
            next_key: None,
        };
        cursor.next_key = cursor.first_key_left();
        cursor
    }

    fn first_key_left(&mut self) -> Option<MergeKey> {
        let deleted = self.deleted.peek().copied();
        let coin = self.coins.peek().map(Keyed::outpoint);
        let first = match (deleted, coin) {
            (Some(deleted), Some(coin)) => deleted.min(coin),
            (Some(only), None) | (None, Some(only)) => only,
            (None, None) => return None,
        };
        Some(MergeKey::from_outpoint(first))
    }

    /// Tells `history` what the layer says of `key`, its next one, and goes to the one after.
    ///
    /// # Errors
    ///
    /// [`EngineError::InconsistentMerge`]: the words break the rule of [`resolve_layers`], or the
    /// layer is not in key order.
    fn tell(&mut self, key: MergeKey, history: &mut KeyHistory<Entry>) -> Result<(), EngineError> {
        let outpoint = key.outpoint;
        let is_deleted = self.deleted.next_if_eq(&outpoint).is_some();
        let coin = self.coins.next_if(|coin| coin.outpoint() == outpoint);
        let is_deletion_right = !is_deleted || history.takes_deletion();
        let is_coin_right = coin.is_none_or(|coin| history.takes_coin(coin));
        self.next_key = self.first_key_left();
        let is_in_order = self.next_key.is_none_or(|next| next > key);
        if is_deletion_right && is_coin_right && is_in_order {
            Ok(())
        } else {
            Err(EngineError::InconsistentMerge { outpoint })
        }
    }
}

/// Resolves `layers`, oldest first, the newest word on each key winning, under the rule of the
/// words on a key: in each layer its deletion first, then its coin; a deletion only of a coin,
/// held by an older layer or by the segment; a coin only on a key no older layer holds live. A
/// key deleted twice with no coin between (a coin spent twice), or a coin over a live coin with
/// no deletion between (a duplicate creation), breaks it: the layers are not those of a set. The
/// segment's side of the rule, a tombstone with no coin under it or a coin over a live one, is
/// checked by the walk that merges them (`merge_walk.rs`).
///
/// The layers are sorted, and few: the smallest of their next keys is the next one of the merge.
///
/// # Errors
///
/// [`EngineError::InconsistentMerge`] with the key whose words break the rule.
pub(crate) fn resolve_layers<Entry: Keyed>(
    layers: Vec<LayerEntries<Entry>>,
) -> Result<ResolvedInputs<Entry>, EngineError> {
    let coin_count = layers.iter().map(|layer| layer.coins.len()).sum();
    let deletion_count = layers.iter().map(|layer| layer.deleted.len()).sum();
    let mut inputs = ResolvedInputs {
        migrants: Vec::with_capacity(coin_count),
        tombstones: Vec::with_capacity(deletion_count),
    };
    let mut cursors: Vec<LayerCursor<Entry>> = layers
        .into_iter()
        .map(LayerCursor::at_the_start_of)
        .collect();
    while let Some(key) = cursors.iter().filter_map(|cursor| cursor.next_key).min() {
        let mut history = KeyHistory::UNTOLD;
        for cursor in &mut cursors {
            if cursor.next_key == Some(key) {
                cursor.tell(key, &mut history)?;
            }
        }
        if history.is_in_segment == Some(true) {
            inputs.tombstones.push(key.outpoint);
        }
        inputs.migrants.extend(history.last);
    }
    Ok(inputs)
}

/// The runs newer than `merged_through`, oldest first: the order their entries apply in.
pub(crate) fn runs_to_absorb(runs: &[Arc<SortedRun>], merged_through: u64) -> Vec<Arc<SortedRun>> {
    let mut newer: Vec<Arc<SortedRun>> = runs
        .iter()
        .filter(|run| run.number().0 > merged_through)
        .cloned()
        .collect();
    newer.reverse();
    newer
}

/// What `run` says in `range`, read from the pages that meet it, its coins rebuilt.
///
/// # Errors
///
/// A run file that cannot be read, or a page that does not decode.
pub(crate) fn run_layer(
    reader: FileReader<'_>,
    run: &SortedRun,
    range: &KeyRange,
) -> Result<LayerEntries, EngineError> {
    let loaded = LoadedLayer::read(reader, run, range)?;
    let mut coins = Vec::new();
    for (segment, pages) in &loaded.coins {
        pages.for_each_content(|page_position, content| {
            let page_coins = decode_coin_page_with_table(content, &segment.table)
                .map_err(|error| page_fault(segment.number, page_position, error))?;
            let in_range = page_coins
                .into_iter()
                .filter(|stored| range.holds(&stored.outpoint));
            coins.extend(in_range);
            Ok(())
        })?;
    }
    Ok(LayerEntries {
        deleted: loaded.deleted_in(range)?,
        coins,
    })
}

fn page_fault(
    number: SegmentNumber,
    page_position: usize,
    error: CoinPageDecodeError,
) -> EngineError {
    EngineError::PageContent {
        number,
        page_position,
        error,
    }
}

/// The pages of a run that meet a key range, in memory: a merge copies its coins from there without
/// rebuilding them.
pub(crate) struct LoadedLayer<'run> {
    /// In key order.
    coins: Vec<(&'run ColdSegment, LoadedPages<'run>)>,
    deletions: Option<LoadedPages<'run>>,
}

impl<'run> LoadedLayer<'run> {
    /// Reads the pages of `run` that meet `range`.
    ///
    /// # Errors
    ///
    /// A run file that cannot be read.
    pub(crate) fn read(
        reader: FileReader<'run>,
        run: &'run SortedRun,
        range: &KeyRange,
    ) -> Result<LoadedLayer<'run>, EngineError> {
        let mut coins = Vec::new();
        for (position, segment) in run.coins.iter().enumerate() {
            let segment_range = KeyRange::of_segment(&run.coins, position);
            let Some(pages) = pages_meeting(&segment.directory, &segment_range, range) else {
                continue;
            };
            let file = PagedFile {
                reader,
                file_name: segment_file_name(segment.number),
                number: segment.number,
                directory: &segment.directory,
                kind: ContentKind::CoinPage,
            };
            coins.push((segment.as_ref(), file.load(pages)?));
        }
        let list = &run.deletions;
        let deletions = pages_meeting(&list.directory, &KeyRange::every_key(), range)
            .map(|pages| {
                let file = PagedFile {
                    reader,
                    file_name: deletion_list_file_name(list.number),
                    number: list.number,
                    directory: &list.directory,
                    kind: ContentKind::DeletionPage,
                };
                file.load(pages)
            })
            .transpose()?;
        Ok(LoadedLayer { coins, deletions })
    }

    /// What the run says in `range`, its coins as the pages on the table `current`, numbered
    /// `current_number`, store them.
    ///
    /// # Errors
    ///
    /// A page that does not decode.
    pub(crate) fn raw_entries(
        &self,
        range: &KeyRange,
        current: &ScriptTable,
        current_number: u64,
    ) -> Result<LayerEntries<RawCoin<'_>>, EngineError> {
        let mut coins = Vec::new();
        for (segment, pages) in &self.coins {
            let is_on_current_table = segment.table_file_number == current_number;
            pages.for_each_content(|page_position, content| {
                let fault = |error| page_fault(segment.number, page_position, error);
                for raw in raw_coins_of_page(content, &segment.table).map_err(fault)? {
                    if !range.holds(&raw.outpoint) {
                        continue;
                    }
                    coins.push(if is_on_current_table {
                        raw
                    } else {
                        raw.moved_between(&segment.table, current).map_err(fault)?
                    });
                }
                Ok(())
            })?;
        }
        Ok(LayerEntries {
            deleted: self.deleted_in(range)?,
            coins,
        })
    }

    /// The keys the run deletes in `range`, in key order.
    fn deleted_in(&self, range: &KeyRange) -> Result<Vec<OutPoint>, EngineError> {
        let mut deleted = Vec::new();
        let Some(pages) = &self.deletions else {
            return Ok(deleted);
        };
        pages.for_each_content(|page_position, content| {
            let keys =
                checked_deletion_keys(content).map_err(|error| EngineError::DeletionPage {
                    number: pages.file.number,
                    page_position,
                    error,
                })?;
            let in_range = keys.iter().filter(|key| range.holds_key(key));
            deleted.extend(in_range.map(outpoint_of));
            Ok(())
        })?;
        Ok(deleted)
    }
}

/// The pages of a file whose keys lie in `file_range` that may hold keys of `range`;
/// `None` when the two ranges do not meet or the file has no page.
pub(crate) fn pages_meeting(
    directory: &PageDirectory,
    file_range: &KeyRange,
    range: &KeyRange,
) -> Option<RangeInclusive<usize>> {
    if !file_range.meets(range) {
        return None;
    }
    let first_key = file_range.start.max(range.start);
    let first_page = directory.page_for(&first_key)?;
    let last_page = match range.end {
        Some(end) if !file_range.ends_within(range) => {
            let page_of_end = directory.page_for(&end)?;
            let starts_at_the_end = separator_threshold(&directory.separator(page_of_end)) >= end;
            // Ranges are often cut where a page starts: it has nothing for the one that ends there.
            page_of_end.saturating_sub(usize::from(starts_at_the_end))
        }
        _ => directory.page_count().checked_sub(1)?,
    };
    (first_page <= last_page).then_some(first_page..=last_page)
}

/// A file of pages, with the directory that places them.
pub(crate) struct PagedFile<'file> {
    pub(crate) reader: FileReader<'file>,
    pub(crate) file_name: String,
    pub(crate) number: SegmentNumber,
    pub(crate) directory: &'file PageDirectory,
    pub(crate) kind: ContentKind,
}

/// Consecutive pages of a file, read at once.
pub(crate) struct LoadedPages<'file> {
    file: PagedFile<'file>,
    pages: RangeInclusive<usize>,
    /// The file offset the bytes start at.
    span_start_bytes: u64,
    span: Vec<u8>,
}

impl LoadedPages<'_> {
    /// Gives each page's content, its envelope checked, to `visit`.
    pub(crate) fn for_each_content<'span>(
        &'span self,
        visit: impl FnMut(usize, &'span [u8]) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let span = (self.span_start_bytes, self.span.as_slice());
        self.file.for_each_page_of(self.pages.clone(), span, visit)
    }
}

impl<'file> PagedFile<'file> {
    /// Reads `pages` in one read.
    ///
    /// # Errors
    ///
    /// The file cannot be read there.
    pub(crate) fn load(
        self,
        pages: RangeInclusive<usize>,
    ) -> Result<LoadedPages<'file>, EngineError> {
        let (span_start_bytes, span) = self.read_span(&pages)?;
        Ok(LoadedPages {
            file: self,
            pages,
            span_start_bytes,
            span,
        })
    }

    /// Reads `pages` in one read and gives each page's content, its envelope checked, to
    /// `visit`.
    pub(crate) fn for_each_page(
        &self,
        pages: RangeInclusive<usize>,
        visit: impl FnMut(usize, &[u8]) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let (span_start_bytes, span) = self.read_span(&pages)?;
        self.for_each_page_of(pages, (span_start_bytes, &span), visit)
    }

    /// Gives the content of each of `pages` to `visit`, from the bytes read at once and the file
    /// offset they start at.
    fn for_each_page_of<'span>(
        &self,
        pages: RangeInclusive<usize>,
        (span_start_bytes, span): (u64, &'span [u8]),
        mut visit: impl FnMut(usize, &'span [u8]) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        for page_position in pages {
            let content = self.page_in_span(span_start_bytes, span, page_position)?;
            visit(page_position, content)?;
        }
        Ok(())
    }

    /// The bytes of `pages`, read at once, and the file offset they start at.
    fn read_span(&self, pages: &RangeInclusive<usize>) -> Result<(u64, Vec<u8>), EngineError> {
        let first = self.address_of(*pages.start())?;
        let last = self.address_of(*pages.end())?;
        let span_end_bytes = last.offset_bytes.saturating_add(u64::from(last.size_bytes));
        let span_size_bytes = span_end_bytes.saturating_sub(first.offset_bytes);
        let span_size = usize::try_from(span_size_bytes).unwrap_or(usize::MAX);
        let mut span = vec![0_u8; span_size];
        self.reader
            .read_exact_at(self.number, &self.file_name, first.offset_bytes, &mut span)?;
        Ok((first.offset_bytes, span))
    }

    /// The content of page `page_position`, inside `span`, which starts at file offset
    /// `span_start_bytes`.
    fn page_in_span<'span>(
        &self,
        span_start_bytes: u64,
        span: &'span [u8],
        page_position: usize,
    ) -> Result<&'span [u8], EngineError> {
        let out_of_order = EngineError::PageOutOfOrder {
            number: self.number,
            page_position,
        };
        let address = self.address_of(page_position)?;
        let offset_in_span = address.offset_bytes.saturating_sub(span_start_bytes);
        let start = usize::try_from(offset_in_span).unwrap_or(usize::MAX);
        let size = usize::try_from(address.size_bytes).unwrap_or(usize::MAX);
        let record = span
            .get(start..start.saturating_add(size))
            .ok_or(out_of_order)?;
        open_record(record, self.kind).map_err(|error| EngineError::PageRecord {
            number: self.number,
            page_position,
            error,
        })
    }

    fn address_of(&self, page_position: usize) -> Result<PageAddress, EngineError> {
        self.directory
            .address(self.number, page_position)
            .ok_or(EngineError::PageOutOfOrder {
                number: self.number,
                page_position,
            })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::contract::Coin;

    fn key_starting_with(first_byte: u8) -> CoinKey {
        let mut key = [0_u8; COIN_KEY_SIZE_BYTES];
        key[0] = first_byte;
        key
    }

    fn range_between(start_byte: u8, end_byte: Option<u8>) -> KeyRange {
        KeyRange {
            start: key_starting_with(start_byte),
            end: end_byte.map(key_starting_with),
        }
    }

    #[test]
    fn passing_ranges_that_share_a_key_meet() {
        let lower = range_between(0x10, Some(0x40));
        let upper = range_between(0x30, None);

        assert!(lower.meets(&upper));
        assert!(upper.meets(&lower));
    }

    #[test]
    fn passing_a_range_cut_at_two_keys_gives_three_parts_in_key_order() {
        let range = range_between(0x10, Some(0x90));

        let parts = range.cut_at(&[key_starting_with(0x30), key_starting_with(0x60)]);

        assert_eq!(
            parts,
            vec![
                range_between(0x10, Some(0x30)),
                range_between(0x30, Some(0x60)),
                range_between(0x60, Some(0x90)),
            ]
        );
    }

    #[test]
    fn breaking_cut_keys_outside_the_range_or_out_of_order_make_no_empty_part() {
        let range = range_between(0x10, Some(0x90));
        let cut_keys = [
            key_starting_with(0x10),
            key_starting_with(0x50),
            key_starting_with(0x40),
            key_starting_with(0x50),
            key_starting_with(0x90),
            key_starting_with(0xa0),
        ];

        let parts = range.cut_at(&cut_keys);

        assert_eq!(
            parts,
            vec![
                range_between(0x10, Some(0x50)),
                range_between(0x50, Some(0x90))
            ]
        );
    }

    #[test]
    fn neutral_a_range_cut_at_no_key_stays_whole() {
        let open_range = range_between(0x10, None);

        assert_eq!(open_range.cut_at(&[]), vec![open_range.clone()]);
    }

    #[test]
    fn inverse_the_parts_of_a_cut_join_back_into_the_range() {
        let range = range_between(0x10, None);

        let parts = range.cut_at(&[key_starting_with(0x20), key_starting_with(0xf0)]);

        assert_eq!(parts.first().map(KeyRange::start), Some(range.start()));
        assert_eq!(parts.last().and_then(KeyRange::end), range.end());
        for (lower_part, upper_part) in parts.iter().zip(parts.iter().skip(1)) {
            assert_eq!(lower_part.end(), Some(upper_part.start()));
        }
    }

    #[test]
    fn derived_every_key_of_a_cut_range_is_in_exactly_one_part() {
        let range = range_between(0x10, Some(0xf0));
        let parts = range.cut_at(&[key_starting_with(0x40), key_starting_with(0x41)]);

        for first_byte in 0x10..0xf0_u8 {
            let key = key_starting_with(first_byte);
            let holders = parts.iter().filter(|part| part.holds_key(&key)).count();
            assert_eq!(holders, 1, "key starting with {first_byte:#04x}");
        }
    }

    #[test]
    fn breaking_a_range_ending_where_the_next_starts_does_not_meet_it() {
        let lower = range_between(0x10, Some(0x40));
        let upper = range_between(0x40, Some(0x50));

        assert!(!lower.meets(&upper));
        assert!(!upper.meets(&lower));
    }

    #[test]
    fn inverse_a_range_holds_its_start_and_not_its_end() {
        let range = range_between(0x10, Some(0x40));

        assert!(range.holds_key(&key_starting_with(0x10)));
        assert!(!range.holds_key(&key_starting_with(0x40)));
    }

    #[test]
    fn neutral_every_key_holds_the_smallest_and_largest_keys() {
        let every_key = KeyRange::every_key();

        assert!(every_key.holds_key(&[0; COIN_KEY_SIZE_BYTES]));
        assert!(every_key.holds_key(&[0xff; COIN_KEY_SIZE_BYTES]));
    }

    #[test]
    fn derived_the_pages_meeting_a_range_are_those_its_keys_fall_in() {
        let mut directory = PageDirectory::default();
        for first_byte in [0_u8, 0x20, 0x40, 0x60] {
            let separator = if first_byte == 0 {
                Vec::new()
            } else {
                vec![first_byte]
            };
            directory.push_page(&separator, 100);
        }
        let file_range = KeyRange::every_key();

        let middle = pages_meeting(&directory, &file_range, &range_between(0x25, Some(0x45)));
        let up_to_a_page = pages_meeting(&directory, &file_range, &range_between(0x25, Some(0x40)));
        let tail = pages_meeting(&directory, &file_range, &range_between(0x41, None));

        assert_eq!(middle, Some(1..=2));
        assert_eq!(up_to_a_page, Some(1..=1));
        assert_eq!(tail, Some(2..=3));
    }

    fn outpoint_of(seed: u8) -> OutPoint {
        OutPoint {
            txid: [seed; 32],
            output_index: 0,
        }
    }

    fn coin_of(seed: u8) -> StoredCoin {
        StoredCoin {
            outpoint: outpoint_of(seed),
            coin: Coin {
                height: u32::from(seed),
                is_coinbase: false,
                amount_sats: u64::from(seed),
                script_pubkey: vec![0x51].into(),
            },
        }
    }

    fn layer(deleted: &[u8], coins: &[u8]) -> LayerEntries {
        LayerEntries {
            deleted: deleted.iter().map(|seed| outpoint_of(*seed)).collect(),
            coins: coins.iter().map(|seed| coin_of(*seed)).collect(),
        }
    }

    /// A layer's deletion and coin on one key replace the segment's coin: the tombstone,
    /// then the new coin.
    #[test]
    fn passing_a_deletion_then_a_coin_replace_the_segments_coin() {
        let resolved = resolve_layers(vec![layer(&[5], &[5])]).unwrap();

        assert_eq!(resolved.tombstones, vec![outpoint_of(5)]);
        assert_eq!(resolved.migrants, vec![coin_of(5)]);
    }

    /// A key deleted twice with no coin between is a coin spent twice; a coin over a live
    /// coin with no deletion between is a duplicate creation: both break the rule.
    #[test]
    fn breaking_a_double_deletion_and_a_duplicate_coin_are_refused_with_their_key() {
        let spent_twice = resolve_layers(vec![layer(&[7], &[]), layer(&[7], &[])]);
        let created_twice = resolve_layers(vec![layer(&[], &[9]), layer(&[], &[9])]);

        assert_eq!(
            spent_twice.err(),
            Some(EngineError::InconsistentMerge {
                outpoint: outpoint_of(7)
            })
        );
        assert_eq!(
            created_twice.err(),
            Some(EngineError::InconsistentMerge {
                outpoint: outpoint_of(9)
            })
        );
    }

    /// Words on different keys do not meet: a deletion of one key and a coin of another
    /// resolve as they stand.
    #[test]
    fn neutral_words_on_different_keys_resolve_apart() {
        let resolved = resolve_layers(vec![layer(&[1], &[]), layer(&[], &[2])]).unwrap();

        assert_eq!(resolved.tombstones, vec![outpoint_of(1)]);
        assert_eq!(resolved.migrants, vec![coin_of(2)]);
    }

    /// A coin a run created, deleted by a newer run, leaves nothing: no tombstone for the
    /// segment, which never held it, and no coin.
    #[test]
    fn inverse_a_coin_created_then_deleted_by_a_newer_layer_leaves_nothing() {
        let resolved = resolve_layers(vec![layer(&[], &[3]), layer(&[3], &[])]).unwrap();

        assert!(resolved.tombstones.is_empty(), "{:?}", resolved.tombstones);
        assert!(resolved.migrants.is_empty(), "{:?}", resolved.migrants);
    }

    /// A tombstone goes to the segment only for a key whose oldest word is a deletion; a
    /// coin deleted and created again across layers stays one live coin.
    #[test]
    fn derived_only_a_key_first_deleted_tombstones_the_segment() {
        let resolved =
            resolve_layers(vec![layer(&[4], &[6]), layer(&[6], &[]), layer(&[], &[6])]).unwrap();

        assert_eq!(resolved.tombstones, vec![outpoint_of(4)]);
        assert_eq!(resolved.migrants, vec![coin_of(6)]);
    }

    /// A page whose coins are not in key order comes from no writer of ours: it is refused, never merged as
    /// it stands.
    #[test]
    fn breaking_a_layer_out_of_key_order_is_refused() {
        let coins_out_of_order = resolve_layers(vec![layer(&[], &[4, 3])]);
        let coin_given_twice = resolve_layers(vec![layer(&[], &[4, 4])]);
        let deletions_out_of_order = resolve_layers(vec![layer(&[6, 2], &[])]);

        let refused_at = |seed| {
            Some(EngineError::InconsistentMerge {
                outpoint: outpoint_of(seed),
            })
        };
        assert_eq!(coins_out_of_order.err(), refused_at(4));
        assert_eq!(coin_given_twice.err(), refused_at(4));
        assert_eq!(deletions_out_of_order.err(), refused_at(6));
    }

    /// Eight layers of changes to a small set, resolved, leave the set that the changes made one by one.
    #[test]
    fn derived_the_layers_resolved_are_their_changes_made_one_by_one() {
        const LAYERS: u8 = 8;
        const KEYS: u8 = 97;
        let in_segment: BTreeSet<u8> = (0..KEYS).filter(|key| key % 3 == 0).collect();
        let mut live = in_segment.clone();
        let mut layers = Vec::new();
        for number in 1..=LAYERS {
            let touched: Vec<u8> = (0..KEYS)
                .filter(|key| (key * 2) % (number + 4) == 1)
                .collect();
            let deleted: Vec<u8> = touched
                .iter()
                .copied()
                .filter(|key| live.contains(key))
                .collect();
            let replaced = deleted.iter().filter(|key| *key % 2 == 0);
            let created = touched.iter().filter(|key| !live.contains(key));
            let coins: BTreeSet<u8> = replaced.chain(created).copied().collect();
            live.retain(|key| !deleted.contains(key));
            live.extend(&coins);
            layers.push(layer(&deleted, &coins.into_iter().collect::<Vec<u8>>()));
        }

        let resolved = resolve_layers(layers).unwrap();

        let tombstones: BTreeSet<u8> = resolved.tombstones.iter().map(|key| key.txid[0]).collect();
        let migrants = resolved.migrants.iter().map(|coin| coin.outpoint.txid[0]);
        let mut merged: BTreeSet<u8> = in_segment.difference(&tombstones).copied().collect();
        merged.extend(migrants);
        assert_eq!(merged, live);
        assert!(resolved.tombstones.is_sorted());
        assert!(resolved.migrants.is_sorted_by_key(|coin| coin.outpoint));
    }
}
