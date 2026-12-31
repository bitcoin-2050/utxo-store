// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Where a merge with sorted runs cuts a key range, so that the runs' entries it
//! decodes at once stay bounded whatever the runs hold against the range.
//!
//! A merge reads the runs' pages that meet a range and decodes their entries together
//! (`run_layers.rs`). A range that follows the segments only is the whole key space when
//! the state holds one segment, as it does when the chain is read from its first block: a
//! merge would decode every entry of the runs at once. A round's step (`run_compaction.rs`)
//! and the merge of the newest runs (`run_merge.rs`) both cut their ranges here, at the runs'
//! page starts, which the page directories in memory give: nothing is read.

use std::ops::RangeInclusive;
use std::sync::Arc;

use crate::engine::key::separator_threshold;
use crate::engine::run_layers::{CoinKey, KeyRange, pages_meeting};
use crate::engine::segment_format::{PageDirectory, SegmentNumber};
use crate::engine::sorted_run::SortedRun;

/// `range` cut so that the pages of `runs` in each part hold at most `target_bytes`, a
/// page larger than that in a part of its own; the range whole when they hold no more.
pub(crate) fn ranges_bounded_by_runs(
    runs: &[Arc<SortedRun>],
    range: &KeyRange,
    target_bytes: u64,
) -> Vec<KeyRange> {
    let cut_keys = run_cut_keys(runs, range, target_bytes);
    range.cut_at(&cut_keys)
}

/// The keys where `range` is cut so that the runs' pages of each part hold at most
/// `target_bytes`, a page larger than that in a part of its own; none when the runs'
/// pages of the whole range hold no more. The runs' page directories, in memory, give
/// where each page starts and its size: nothing is read.
pub(crate) fn run_cut_keys(
    runs: &[Arc<SortedRun>],
    range: &KeyRange,
    target_bytes: u64,
) -> Vec<CoinKey> {
    let mut page_starts = run_page_starts(runs, range);
    let total_bytes = page_starts.iter().fold(0_u64, |sum, (_, page_bytes)| {
        sum.saturating_add(*page_bytes)
    });
    if total_bytes <= target_bytes {
        return Vec::new();
    }
    page_starts.sort_unstable_by_key(|(page_start, _)| *page_start);
    let mut cut_keys: Vec<CoinKey> = Vec::new();
    let mut part_bytes: u64 = 0;
    for (page_start, page_bytes) in page_starts {
        let is_new_cut = page_start > range.start() && cut_keys.last() != Some(&page_start);
        let would_pass = part_bytes.saturating_add(page_bytes) > target_bytes;
        if part_bytes > 0 && would_pass && is_new_cut {
            cut_keys.push(page_start);
            part_bytes = 0;
        }
        part_bytes = part_bytes.saturating_add(page_bytes);
    }
    cut_keys
}

/// Where each page of `runs` that meets `range` starts, within the range, and its bytes:
/// their coins' segments and their deletion lists.
fn run_page_starts(runs: &[Arc<SortedRun>], range: &KeyRange) -> Vec<(CoinKey, u64)> {
    let mut page_starts = Vec::new();
    for run in runs {
        for (position, segment) in run.coins.iter().enumerate() {
            let segment_range = KeyRange::of_segment(&run.coins, position);
            let file = PagedRange {
                directory: &segment.directory,
                number: segment.number,
                file_range: &segment_range,
            };
            file.push_page_starts(range, &mut page_starts);
        }
        let deletions = PagedRange {
            directory: &run.deletions.directory,
            number: run.deletions.number,
            file_range: &KeyRange::every_key(),
        };
        deletions.push_page_starts(range, &mut page_starts);
    }
    page_starts
}

/// A file of pages and the keys it holds.
struct PagedRange<'file> {
    directory: &'file PageDirectory,
    number: SegmentNumber,
    file_range: &'file KeyRange,
}

impl PagedRange<'_> {
    /// Adds where each page meeting `range` starts, within the range, and its bytes.
    fn push_page_starts(&self, range: &KeyRange, page_starts: &mut Vec<(CoinKey, u64)>) {
        let Some(pages) = pages_meeting(self.directory, self.file_range, range) else {
            return;
        };
        for page_position in pages {
            let page_start = if page_position == 0 {
                self.file_range.start()
            } else {
                separator_threshold(&self.directory.separator(page_position))
            };
            let page_bytes = self
                .directory
                .address(self.number, page_position)
                .map_or(0, |address| u64::from(address.size_bytes));
            page_starts.push((page_start.max(range.start()), page_bytes));
        }
    }
}

/// The pages both ranges hold; `None` when they hold none together.
pub(crate) fn pages_within(
    outer: &RangeInclusive<usize>,
    inner: &RangeInclusive<usize>,
) -> Option<RangeInclusive<usize>> {
    let first = (*outer.start()).max(*inner.start());
    let last = (*outer.end()).min(*inner.end());
    (first <= last).then_some(first..=last)
}
