// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! One segment merged: its cold coins, minus the tombstoned ones, plus the young coins of
//! its range old enough to leave the zone, written again into new segment files (split
//! when they grow past their target size). The maintenance thread runs it, one segment at
//! a time (`maintenance.rs`).
//!
//! The rounds take the segments in turn, over the whole key space: with random keys, every range
//! receives the same work, so a fixed round spreads it evenly and bounds how long a tombstoned coin
//! keeps its bytes.

use std::ops::{Range, RangeInclusive};
use std::path::PathBuf;
use std::sync::Arc;

use crate::coin_page::{RawCoin, StoredCoin, raw_coins_of_page};
use crate::contract::{Coin, OutPoint};
use crate::engine::cold::ColdSegment;
use crate::engine::error::EngineError;
use crate::engine::fault::{FaultPlan, WriteStep};
use crate::engine::files::FileNumbers;
use crate::engine::key::{coin_key, separator_admits, separator_threshold, shortest_separator};
use crate::engine::merge_walk::{ColdFate, MergeWalk, WalkOutcome};
use crate::engine::obfuscation::ObfuscationKey;
use crate::engine::read_counts::ReadCounters;
use crate::engine::run_layers::{FileReader, KeyRange, PagedFile};
use crate::engine::segment_file::{FileTarget, SegmentWriter, WrittenSegment, segment_file_name};
use crate::engine::segment_format::SegmentNumber;
use crate::engine::txid_filter::TxidFilterBuilder;
use crate::page_record::ContentKind;
use crate::script_table::ScriptTable;

/// The margin a balanced output target keeps for the coins a merge adds: a tenth.
const BALANCED_TARGET_SLACK_DIVISOR: u64 = 10;
/// The bytes of a segment a merge reads at once, by default: 4 MiB, a sequential read
/// large enough for a disk's throughput, where a whole segment is 64 MiB and its coins
/// decoded several times that.
pub const MERGE_SPAN_BYTES: u64 = 4 << 20;

/// What a merge needs besides its inputs: where to write, how, and the table new pages
/// refer to.
#[derive(Clone)]
pub(crate) struct MergeContext {
    pub(crate) directory: PathBuf,
    pub(crate) page_target_bytes: usize,
    pub(crate) segment_target_bytes: u64,
    pub(crate) faults: FaultPlan,
    pub(crate) filter_builder: TxidFilterBuilder,
    pub(crate) file_numbers: FileNumbers,
    pub(crate) current_table: Arc<ScriptTable>,
    pub(crate) current_table_number: u64,
    /// The key the files a merge writes and reads are obfuscated by.
    pub(crate) obfuscation: ObfuscationKey,
    /// The engine's read counters: a merge's reads count for the maintenance.
    pub(crate) read_counters: Arc<ReadCounters>,
    /// The bytes of a segment a merge reads at once.
    pub(crate) merge_span_bytes: u64,
}

/// One segment merged: the segments that replace it, written and synced, and the
/// tombstones it used up.
pub(crate) struct MergedSegment {
    pub(crate) outputs: Vec<WrittenSegment>,
    pub(crate) used_tombstones: Vec<OutPoint>,
}

/// The items of a sorted list that fall in the range of `segments[position]`.
pub(crate) fn in_segment_range<'items, Item, Segment: AsRef<ColdSegment>>(
    items: &'items [Item],
    segments: &[Segment],
    position: usize,
    outpoint_of: impl Fn(&Item) -> OutPoint,
) -> &'items [Item] {
    let lower_bound = segments
        .get(position)
        .map_or(&[][..], |segment| segment.as_ref().lower_bound.as_slice());
    let start =
        items.partition_point(|item| !separator_admits(lower_bound, &coin_key(&outpoint_of(item))));
    let end = match segments.get(position + 1) {
        Some(next) => items.partition_point(|item| {
            !separator_admits(&next.as_ref().lower_bound, &coin_key(&outpoint_of(item)))
        }),
        None => items.len(),
    };
    items.get(start..end.max(start)).unwrap_or_default()
}

/// The segments whose turn it is, by number, and the lower bound of the one after them:
/// a share of `cycle_rounds`-th of the segments, from the cursor on.
pub(crate) fn merge_turn<Segment: AsRef<ColdSegment>>(
    segments: &[Segment],
    cursor: &[u8],
    cycle_rounds: u32,
) -> (Vec<SegmentNumber>, Vec<u8>) {
    let segment_count = segments.len();
    if segment_count == 0 {
        return (Vec::new(), Vec::new());
    }
    let cycle = usize::try_from(cycle_rounds.max(1)).unwrap_or(1);
    let per_round = segment_count.div_ceil(cycle).min(segment_count);
    let cursor_threshold = separator_threshold(cursor);
    let first = segments
        .iter()
        .position(|segment| separator_threshold(&segment.as_ref().lower_bound) >= cursor_threshold)
        .unwrap_or(0);
    let mut turn = Vec::with_capacity(per_round);
    for offset in 0..per_round {
        let position = (first + offset) % segment_count;
        if let Some(segment) = segments.get(position) {
            turn.push(segment.as_ref().number);
        }
    }
    let after_last = (first + per_round) % segment_count;
    let next_cursor = segments
        .get(after_last)
        .map_or_else(Vec::new, |segment| segment.as_ref().lower_bound.clone());
    (turn, next_cursor)
}

/// Merges `segment` with the young coins `migrants` and drops the coins `tombstones` name;
/// all three are sorted and in the segment's range. The segment is read one span at a
/// time ([`spans_of`]).
pub(crate) fn merge_segment(
    context: &MergeContext,
    segment: &ColdSegment,
    migrants: &[StoredCoin],
    tombstones: &[OutPoint],
) -> Result<MergedSegment, EngineError> {
    let mut output = MergeOutput::starting_at(context, segment.lower_bound.clone());
    let segment_range = KeyRange::between(separator_threshold(&segment.lower_bound), None);
    let mut used_tombstones = Vec::new();
    for span in spans_of(segment, &segment_range, context.merge_span_bytes) {
        let mut span_migrants = Vec::new();
        for stored in in_key_range(migrants, &span.range, |stored| stored.outpoint) {
            let raw = RawCoin::of_stored(stored, Some(&context.current_table));
            span_migrants.push(raw.map_err(EngineError::PageEncode)?);
        }
        let inputs = SpanInputs {
            migrants: span_migrants,
            tombstones: in_key_range(tombstones, &span.range, |outpoint| *outpoint),
        };
        let outcome = merge_span(context, segment, &span, inputs, &mut output)?;
        used_tombstones.extend(outcome.used_tombstones);
    }
    Ok(MergedSegment {
        outputs: output.finish()?,
        used_tombstones,
    })
}

/// The size each output segment of a merge of about `input_bytes` aims at, so that the
/// outputs come out of even sizes near `target_bytes`, none of them small: as many as the
/// nearest whole number of targets, each a share of the input, with a tenth more for the
/// coins the merge adds.
pub(crate) fn balanced_target_bytes(input_bytes: u64, target_bytes: u64) -> u64 {
    let target = target_bytes.max(1);
    let output_count = input_bytes.saturating_add(target / 2) / target;
    let share = input_bytes.div_ceil(output_count.max(1));
    share
        .saturating_add(share / BALANCED_TARGET_SLACK_DIVISOR)
        .max(target / 2)
}

/// The items of a sorted list whose keys fall in `range`.
pub(crate) fn in_key_range<'items, Item>(
    items: &'items [Item],
    range: &KeyRange,
    outpoint_of: impl Fn(&Item) -> OutPoint,
) -> &'items [Item] {
    let start = items.partition_point(|item| coin_key(&outpoint_of(item)) < range.start());
    let end = match range.end() {
        Some(end_key) => items.partition_point(|item| coin_key(&outpoint_of(item)) < end_key),
        None => items.len(),
    };
    items.get(start..end.max(start)).unwrap_or_default()
}

/// Pages of a segment a merge reads at once, and the keys they answer for: from the first
/// page's separator (or the segment's start) to the next span's (or the segment's end).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SegmentSpan {
    /// The pages; `None` for a segment that has none.
    pub(crate) pages: Option<RangeInclusive<usize>>,
    pub(crate) range: KeyRange,
}

/// The spans of `segment`, whose keys are `segment_range`: consecutive pages of at most
/// `span_target_bytes` together (a larger page makes a span of its own), covering the
/// range without a gap. A segment of no page is one span of no page.
pub(crate) fn spans_of(
    segment: &ColdSegment,
    segment_range: &KeyRange,
    span_target_bytes: u64,
) -> Vec<SegmentSpan> {
    let every_page = 0..segment.directory.page_count();
    let page_groups = page_groups_of(segment, every_page, span_target_bytes);
    if page_groups.is_empty() {
        return vec![SegmentSpan {
            pages: None,
            range: segment_range.clone(),
        }];
    }
    let directory = &segment.directory;
    let mut spans = Vec::with_capacity(page_groups.len());
    for (index, pages) in page_groups.iter().enumerate() {
        let start = if index == 0 {
            segment_range.start()
        } else {
            separator_threshold(&directory.separator(*pages.start()))
        };
        let end = match page_groups.get(index.saturating_add(1)) {
            Some(next) => Some(separator_threshold(&directory.separator(*next.start()))),
            None => segment_range.end(),
        };
        spans.push(SegmentSpan {
            pages: Some(pages.clone()),
            range: KeyRange::between(start, end),
        });
    }
    spans
}

/// `pages` of `segment`, which follow each other, by groups of at most `span_target_bytes` of records
/// together.
pub(crate) fn page_groups_of(
    segment: &ColdSegment,
    pages: Range<usize>,
    span_target_bytes: u64,
) -> Vec<RangeInclusive<usize>> {
    let mut groups = Vec::new();
    let mut group_first = pages.start;
    let mut group_bytes: u64 = 0;
    for page_position in pages.clone() {
        let page_bytes = segment
            .directory
            .address(segment.number, page_position)
            .map_or(0, |address| u64::from(address.size_bytes));
        let would_pass = group_bytes.saturating_add(page_bytes) > span_target_bytes;
        if page_position > group_first && would_pass {
            groups.push(group_first..=page_position.saturating_sub(1));
            group_first = page_position;
            group_bytes = 0;
        }
        group_bytes = group_bytes.saturating_add(page_bytes);
    }
    if !pages.is_empty() {
        groups.push(group_first..=pages.end.saturating_sub(1));
    }
    groups
}

/// What a span of a segment merges with: the young coins of its range, as the current table
/// stores them, and the tombstones of the coins it holds, both sorted.
#[derive(Debug)]
pub(crate) struct SpanInputs<'inputs> {
    pub(crate) migrants: Vec<RawCoin<'inputs>>,
    pub(crate) tombstones: &'inputs [OutPoint],
}

/// Merges one span of `segment` with `inputs`, those of its range, into `output`: its
/// pages read at once, their coins taken one page at a time and copied as stored. Those of a
/// segment on an older table move to the current one, which may share scripts the old one did not.
pub(crate) fn merge_span(
    context: &MergeContext,
    segment: &ColdSegment,
    span: &SegmentSpan,
    inputs: SpanInputs<'_>,
    output: &mut MergeOutput<'_>,
) -> Result<WalkOutcome, EngineError> {
    let is_on_current_table = segment.table_file_number == context.current_table_number;
    let mut walk = MergeWalk::new(inputs.migrants, inputs.tombstones);
    if let Some(pages) = span.pages.clone() {
        span_file(context, segment).for_each_page(pages, |page_position, content| {
            let fault = |error| EngineError::PageContent {
                number: segment.number,
                page_position,
                error,
            };
            for cold_coin in raw_coins_of_page(content, &segment.table).map_err(fault)? {
                // A span cut inside a page reads the page in each part (compaction's
                // spans bounded by the runs): each part takes its own keys only.
                if !span.range.holds(&cold_coin.outpoint) {
                    continue;
                }
                walk.emit_young_before(&cold_coin.outpoint, |young| output.emit(&young))?;
                if walk.take_cold(&cold_coin.outpoint)? == ColdFate::Dropped {
                    continue;
                }
                if is_on_current_table {
                    output.emit(&cold_coin)?;
                    continue;
                }
                let moved = cold_coin.moved_between(&segment.table, &context.current_table);
                output.emit(&moved.map_err(fault)?)?;
            }
            Ok(())
        })?;
    }
    walk.finish(|young| output.emit(&young))
}

/// The span's pages as a file to read.
fn span_file<'context>(
    context: &'context MergeContext,
    segment: &'context ColdSegment,
) -> PagedFile<'context> {
    PagedFile {
        reader: FileReader::Directory(
            &context.directory,
            context.obfuscation,
            &context.read_counters,
        ),
        file_name: segment_file_name(segment.number),
        number: segment.number,
        directory: &segment.directory,
        kind: ContentKind::CoinPage,
    }
}

/// The segments a merge writes: a new one starts when the current one reaches its target
/// size, at a txid boundary, so that a txid's coins stay in one segment (the txid filter
/// of a segment then answers for every output of a txid).
pub(crate) struct MergeOutput<'context> {
    context: &'context MergeContext,
    outputs: Vec<WrittenSegment>,
    writer: Option<SegmentWriter>,
    lower_bound: Vec<u8>,
}

impl<'context> MergeOutput<'context> {
    /// The segments written from `lower_bound` on: a merge's, or a sorted run's coins, which
    /// start at the smallest key.
    pub(crate) fn starting_at(
        context: &'context MergeContext,
        lower_bound: Vec<u8>,
    ) -> MergeOutput<'context> {
        MergeOutput {
            context,
            outputs: Vec::new(),
            writer: None,
            lower_bound,
        }
    }

    fn new_writer(&self, lower_bound: Vec<u8>) -> Result<SegmentWriter, EngineError> {
        self.context.faults.check(WriteStep::SegmentWrite)?;
        let number = SegmentNumber(self.context.file_numbers.take()?);
        let target = FileTarget {
            directory: &self.context.directory,
            page_target_bytes: self.context.page_target_bytes,
            obfuscation: self.context.obfuscation,
            filter_builder: &self.context.filter_builder,
        };
        SegmentWriter::create(
            target,
            number,
            lower_bound,
            (
                Arc::clone(&self.context.current_table),
                self.context.current_table_number,
            ),
        )
    }

    /// Writes `coin` at `outpoint`, the next coin of the merge, classified against the
    /// current table.
    pub(crate) fn emit_coin(
        &mut self,
        outpoint: &OutPoint,
        coin: &Coin,
    ) -> Result<(), EngineError> {
        let table = Arc::clone(&self.context.current_table);
        let raw =
            RawCoin::of_coin(*outpoint, coin, Some(&table)).map_err(EngineError::PageEncode)?;
        self.emit(&raw)
    }

    /// Writes the next coin of the merge, as the current table stores it.
    pub(crate) fn emit(&mut self, raw: &RawCoin<'_>) -> Result<(), EngineError> {
        let target_bytes = self.context.segment_target_bytes;
        if let Some(writer) = self.writer.take() {
            let is_full = writer.size_estimate_bytes() >= target_bytes;
            let last_key = writer.last_key();
            let is_new_txid = last_key.is_none_or(|last| last.txid != raw.outpoint.txid);
            match (is_full && is_new_txid, last_key) {
                (true, Some(last)) => {
                    self.outputs.push(writer.finish()?);
                    let separator = shortest_separator(&last, &raw.outpoint);
                    self.writer = Some(self.new_writer(separator)?);
                }
                _ => self.writer = Some(writer),
            }
        }
        if self.writer.is_none() {
            let lower_bound = std::mem::take(&mut self.lower_bound);
            self.writer = Some(self.new_writer(lower_bound)?);
        }
        let Some(writer) = self.writer.as_mut() else {
            return Ok(());
        };
        writer.push_raw(raw)
    }

    /// Finishes the last segment; a merge whose coins were all spent still writes one,
    /// empty, so that its range keeps a segment.
    pub(crate) fn finish(mut self) -> Result<Vec<WrittenSegment>, EngineError> {
        if self.writer.is_none() {
            let lower_bound = std::mem::take(&mut self.lower_bound);
            self.writer = Some(self.new_writer(lower_bound)?);
        }
        if let Some(writer) = self.writer.take() {
            self.outputs.push(writer.finish()?);
        }
        Ok(self.outputs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::hashed_key::KeyHasher;
    use crate::engine::key::COIN_KEY_SIZE_BYTES;
    use crate::engine::segment_format::PageDirectory;
    use crate::engine::txid_filter::TxidFilterLayout;

    /// A segment of pages of `page_sizes` bytes, the page `i` starting at key byte `10 * i`.
    fn segment_of_pages(page_sizes: &[u64]) -> ColdSegment {
        let mut directory = PageDirectory::default();
        for (position, size_bytes) in page_sizes.iter().enumerate() {
            let separator = if position == 0 {
                Vec::new()
            } else {
                vec![u8::try_from(position * 10).unwrap()]
            };
            directory.push_page(&separator, *size_bytes);
        }
        let builder = TxidFilterBuilder {
            key_hasher: KeyHasher::default(),
            layout: TxidFilterLayout::Blocked,
        };
        ColdSegment {
            number: SegmentNumber(1),
            lower_bound: Vec::new(),
            directory,
            filter: builder.build(&[]),
            coin_count: 0,
            file_size_bytes: page_sizes.iter().sum(),
            table: Arc::new(ScriptTable::default()),
            table_file_number: 0,
            merged_through_run: 0,
        }
    }

    fn key_starting_with(first_byte: u8) -> [u8; COIN_KEY_SIZE_BYTES] {
        let mut key = [0_u8; COIN_KEY_SIZE_BYTES];
        key[0] = first_byte;
        key
    }

    fn whole_range() -> KeyRange {
        KeyRange::between([0; COIN_KEY_SIZE_BYTES], None)
    }

    fn outpoint_starting_with(first_byte: u8) -> OutPoint {
        let mut txid = [0_u8; 32];
        txid[0] = first_byte;
        OutPoint {
            txid,
            output_index: 0,
        }
    }

    #[test]
    fn passing_pages_are_grouped_into_spans_up_to_the_target() {
        let segment = segment_of_pages(&[400, 400, 400, 400, 400]);

        let spans = spans_of(&segment, &whole_range(), 1_000);

        let pages: Vec<_> = spans.iter().map(|span| span.pages.clone()).collect();
        assert_eq!(pages, vec![Some(0..=1), Some(2..=3), Some(4..=4)]);
    }

    #[test]
    fn breaking_a_page_larger_than_the_target_makes_a_span_of_its_own() {
        let segment = segment_of_pages(&[100, 5_000, 100]);

        let spans = spans_of(&segment, &whole_range(), 1_000);

        let pages: Vec<_> = spans.iter().map(|span| span.pages.clone()).collect();
        assert_eq!(pages, vec![Some(0..=0), Some(1..=1), Some(2..=2)]);
    }

    #[test]
    fn neutral_a_segment_without_pages_is_one_span_of_its_whole_range() {
        let segment = segment_of_pages(&[]);
        let range = KeyRange::between(key_starting_with(5), Some(key_starting_with(9)));

        let spans = spans_of(&segment, &range, 1_000);

        assert_eq!(spans, vec![SegmentSpan { pages: None, range }]);
    }

    #[test]
    fn inverse_the_spans_cover_the_segments_range_without_a_gap() {
        let segment = segment_of_pages(&[400, 400, 400, 400, 400]);
        let range = KeyRange::between(key_starting_with(0), Some(key_starting_with(200)));

        let spans = spans_of(&segment, &range, 1_000);

        assert_eq!(spans.first().unwrap().range.start(), range.start());
        assert_eq!(spans.last().unwrap().range.end(), range.end());
        for pair in spans.windows(2) {
            assert_eq!(pair[0].range.end(), Some(pair[1].range.start()));
        }
        assert_eq!(spans[1].range.start(), key_starting_with(20));
    }

    #[test]
    fn derived_the_items_of_a_span_are_those_its_range_holds() {
        let items: Vec<OutPoint> = [1, 19, 20, 39, 40, 99]
            .into_iter()
            .map(outpoint_starting_with)
            .collect();
        let range = KeyRange::between(key_starting_with(20), Some(key_starting_with(40)));

        let held = in_key_range(&items, &range, |outpoint| *outpoint);

        assert_eq!(
            held,
            &[outpoint_starting_with(20), outpoint_starting_with(39)]
        );
    }

    /// Two pages that take the target exactly are read together.
    #[test]
    fn neutral_pages_that_take_the_target_exactly_make_one_span() {
        let segment = segment_of_pages(&[500, 500, 1]);
        let spans = spans_of(&segment, &whole_range(), 1_000);
        let pages: Vec<_> = spans.iter().map(|span| span.pages.clone()).collect();
        assert_eq!(pages, vec![Some(0..=1), Some(2..=2)]);
    }

    /// Five segments, numbered from 1, whose ranges start at 0, 40, 80, 120 and 160.
    fn five_segments() -> Vec<ColdSegment> {
        let segment_at = |position: u8| {
            let start = position * 40;
            ColdSegment {
                number: SegmentNumber(u64::from(position) + 1),
                lower_bound: if start == 0 { Vec::new() } else { vec![start] },
                ..segment_of_pages(&[])
            }
        };
        (0..5).map(segment_at).collect()
    }

    /// Each round takes the segments that follow those of the round before, the first after the last.
    #[test]
    fn passing_the_rounds_take_every_segment_in_turn() {
        let segments = five_segments();
        let mut cursor = Vec::new();
        for (expected_numbers, expected_cursor) in [
            ([1, 2, 3], vec![120]),
            ([4, 5, 1], vec![40]),
            ([2, 3, 4], vec![160]),
            ([5, 1, 2], vec![80]),
        ] {
            let (turn, next_cursor) = merge_turn(&segments, &cursor, 2);
            assert_eq!(turn, expected_numbers.map(SegmentNumber));
            assert_eq!(next_cursor, expected_cursor);
            cursor = next_cursor;
        }
    }

    /// The segment the cursor named may have been cut since: the turn goes on with the next one there is.
    #[test]
    fn neutral_a_cursor_between_two_segments_leads_to_the_next_one() {
        let segments = five_segments();
        assert_eq!(merge_turn(&segments, &[41], 5).0, [SegmentNumber(3)]);
        assert_eq!(merge_turn(&segments, &[161], 5).0, [SegmentNumber(1)]);
    }

    /// As many outputs as the nearest whole number of targets, a tenth of room in each, and never a target
    /// under half of the one asked.
    #[test]
    fn derived_the_outputs_of_a_merge_share_its_input_evenly() {
        let shares = [0, 90, 1_000, 1_400, 1_600, 2_500, 9_990];
        let targets = shares.map(|input_bytes| balanced_target_bytes(input_bytes, 1_000));
        assert_eq!(targets, [500, 500, 1_100, 1_540, 880, 917, 1_098]);
    }
}
