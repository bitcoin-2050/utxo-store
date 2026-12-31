// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! One step of a round, the segments merged with the runs (the runs policy's
//! compaction into the bottom level).
//!
//! A step takes the first segment of the key order that has not absorbed the round's target run,
//! with the small segments right after it, and merges them with the entries of the runs up to the
//! target that they have not absorbed (the newest wins), reading only the runs' pages in their
//! range (`run_layers.rs`). The outputs come out of even sizes (`merge::balanced_target_bytes`):
//! a merge that split at the target size would leave a small segment behind, one more at each
//! round. Then the manifest names the outputs and drops the runs every segment absorbed, oldest
//! first; then the replaced files are deleted.

use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::coin_page::RawCoin;
use crate::engine::cold::ColdSegment;
use crate::engine::deletion_list::deletion_list_file_name;
use crate::engine::error::{EngineError, io_error};
use crate::engine::files::{replace_manifest, sync_directory};
use crate::engine::maintenance::{ReadySegment, WorkerSettings, entry_of};
use crate::engine::manifest::Manifest;
use crate::engine::merge::SegmentSpan;
use crate::engine::merge::{
    MergeContext, MergeOutput, SpanInputs, balanced_target_bytes, merge_span, spans_of,
};
use crate::engine::run_cuts::{pages_within, run_cut_keys};
use crate::engine::run_layers::{
    CoinKey, FileReader, KeyRange, LoadedLayer, ResolvedInputs, pages_meeting, resolve_layers,
    runs_to_absorb,
};
use crate::engine::runs_maintenance::{RunsState, context_of, merged_through_of, run_entry_of};
use crate::engine::segment_file::{WrittenSegment, segment_file_name};
use crate::engine::segment_format::SegmentNumber;
use crate::engine::sorted_run::SortedRun;
use crate::held_files;

/// The step a deletion names when it is refused.
const ROUND_STEP: &str = "a round step";
/// A segment smaller than this fraction of the target size joins the merge of the
/// segment before it: half.
const SMALL_SEGMENT_DIVISOR: u64 = 2;
/// A merge of grouped segments stays under this many targets of input: one and a half.
const GROUP_LIMIT_NUMERATOR: u64 = 3;
const GROUP_LIMIT_DENOMINATOR: u64 = 2;

/// Segments compacted: their replacements, and the manifest that names them, durable.
pub(crate) struct CompactedSegment {
    /// Time the maintenance thread spent on the compaction.
    pub(crate) compaction_time: Duration,
    /// The segments replaced, in key order.
    pub(crate) replaced: Vec<SegmentNumber>,
    pub(crate) outputs: Vec<ReadySegment>,
    /// The runs every segment has now absorbed, dropped from the manifest.
    pub(crate) dropped_runs: Vec<SegmentNumber>,
    pub(crate) manifest: Manifest,
    pub(crate) manifest_bytes: u64,
}

/// The segments a step merges, from `first`: it, and the small segments right after it
/// that have not absorbed `target` either, while the input stays under the group limit.
pub(crate) fn group_from(
    segments: &[Arc<ColdSegment>],
    first: usize,
    target: u64,
    target_bytes: u64,
) -> RangeInclusive<usize> {
    let small_bytes = target_bytes / SMALL_SEGMENT_DIVISOR;
    let limit_bytes = target_bytes.saturating_mul(GROUP_LIMIT_NUMERATOR) / GROUP_LIMIT_DENOMINATOR;
    let mut group_bytes = segments
        .get(first)
        .map_or(0, |segment| segment.file_size_bytes);
    let mut last = first;
    while let Some(next) = segments.get(last.saturating_add(1)) {
        let fits = group_bytes.saturating_add(next.file_size_bytes) <= limit_bytes;
        let is_small = next.file_size_bytes < small_bytes;
        if !fits || !is_small || next.merged_through_run >= target {
            break;
        }
        group_bytes = group_bytes.saturating_add(next.file_size_bytes);
        last += 1;
    }
    first..=last
}

/// A step of a round, taken: the segments it merges, the runs up to its target they have not
/// absorbed, and where it writes. Runs newer than the target, written during the round, wait for
/// the next one: every segment of a round absorbs the same runs.
pub(crate) struct CompactionStep {
    context: MergeContext,
    /// Every segment of the state when the step was taken: the range of the group ends where the
    /// segment after it starts, which no other step moves.
    all_segments: Vec<Arc<ColdSegment>>,
    group: RangeInclusive<usize>,
    runs: Vec<Arc<SortedRun>>,
    target: u64,
}

/// What a step wrote, synced, named by no manifest yet.
pub(crate) struct CompactionOutputs {
    replaced: Vec<SegmentNumber>,
    outputs: Vec<ReadySegment>,
    /// The table their coins are written against.
    pub(crate) table_number: u64,
    time_writing: Duration,
}

impl CompactionStep {
    /// The step that brings `group` of the segments of `state` past `target`.
    ///
    /// # Errors
    ///
    /// [`EngineError::MaintenanceVanished`]: the state has no such segments (a defect of the engine).
    pub(crate) fn taken_from(
        settings: &WorkerSettings,
        state: &RunsState,
        group: RangeInclusive<usize>,
        target: u64,
    ) -> Result<CompactionStep, EngineError> {
        let segments = state
            .segments
            .get(group.clone())
            .ok_or(EngineError::MaintenanceVanished)?;
        let input_bytes: u64 = segments.iter().map(|segment| segment.file_size_bytes).sum();
        let mut context = context_of(settings, state);
        context.segment_target_bytes =
            balanced_target_bytes(input_bytes, settings.segment_target_bytes);
        Ok(CompactionStep {
            context,
            runs: runs_up_to(state, segments, target),
            all_segments: state.segments.clone(),
            group,
            target,
        })
    }

    /// The numbers of the segments it replaces, in key order.
    pub(crate) fn replaced(&self) -> Vec<SegmentNumber> {
        let group = self.all_segments.get(self.group.clone());
        let segments = group.unwrap_or_default();
        segments.iter().map(|segment| segment.number).collect()
    }

    /// Writes what takes the place of its segments, and syncs it.
    ///
    /// # Errors
    ///
    /// A storage failure, or runs and segments that do not agree (`InconsistentMerge`).
    pub(crate) fn write(&self) -> Result<CompactionOutputs, EngineError> {
        let start = Instant::now();
        let written = merge_group_with_runs(
            &self.context,
            &self.all_segments,
            self.group.clone(),
            &self.runs,
        )?;
        let directory = &self.context.directory;
        sync_directory(directory, &self.context.faults)?;
        Ok(CompactionOutputs {
            replaced: self.replaced(),
            outputs: open_outputs(directory, written, self.target)?,
            table_number: self.context.current_table_number,
            time_writing: start.elapsed(),
        })
    }
}

/// The runs up to `target` that `segments` have not absorbed, oldest first: the order
/// their entries apply in. The segments of a group absorbed the same runs: a group never
/// crosses a segment that absorbed the target.
fn runs_up_to(
    state: &RunsState,
    segments: &[Arc<ColdSegment>],
    target: u64,
) -> Vec<Arc<SortedRun>> {
    let merged_through = segments
        .iter()
        .map(|segment| segment.merged_through_run)
        .min()
        .unwrap_or(0);
    let mut absorbed = runs_to_absorb(&state.runs, merged_through);
    absorbed.retain(|run| run.number().0 <= target);
    absorbed
}

/// Merges the segments of `group` of `all_segments` with what `runs`, oldest first, say
/// in their ranges, into one series of outputs: one span of a segment at a time, each
/// with the runs' entries of its own range only, read from the runs' pages that meet it
/// and resolved (`run_layers.rs`). Neither a whole segment nor the runs' entries of a
/// whole segment's range are held at once.
fn merge_group_with_runs(
    context: &MergeContext,
    all_segments: &[Arc<ColdSegment>],
    group: RangeInclusive<usize>,
    runs: &[Arc<SortedRun>],
) -> Result<Vec<WrittenSegment>, EngineError> {
    let lower_bound = all_segments
        .get(*group.start())
        .ok_or(EngineError::MaintenanceVanished)?
        .lower_bound
        .clone();
    let mut output = MergeOutput::starting_at(context, lower_bound);
    for position in group {
        let segment = all_segments
            .get(position)
            .ok_or(EngineError::MaintenanceVanished)?;
        let segment_range = KeyRange::of_segment(all_segments, position);
        let spans = spans_bounded_by_runs(segment, &segment_range, runs, context.merge_span_bytes);
        for span in spans {
            let layers = load_layers(context, runs, &span.range)?;
            let inputs = resolve_loaded(context, &layers, &span.range)?;
            let span_inputs = SpanInputs {
                migrants: inputs.migrants,
                tombstones: &inputs.tombstones,
            };
            merge_span(context, segment, &span, span_inputs, &mut output)?;
        }
    }
    output.finish()
}

/// The spans of `segment` a merge with `runs` goes through: the segment's own spans
/// ([`spans_of`]), each cut again where the runs' pages in its range pass
/// `span_target_bytes`, so that the entries of the runs one span decodes stay bounded
/// whatever the runs hold against the segment. A segment of few pages, or of none, in
/// front of large runs would otherwise be one span of all their coins: hundreds of megabytes
/// when the chain is read from its first block.
fn spans_bounded_by_runs(
    segment: &ColdSegment,
    segment_range: &KeyRange,
    runs: &[Arc<SortedRun>],
    span_target_bytes: u64,
) -> Vec<SegmentSpan> {
    let mut spans = Vec::new();
    for span in spans_of(segment, segment_range, span_target_bytes) {
        let cut_keys = run_cut_keys(runs, &span.range, span_target_bytes);
        if cut_keys.is_empty() {
            spans.push(span);
            continue;
        }
        spans.extend(spans_cut_at(segment, segment_range, &span, &cut_keys));
    }
    spans
}

/// `span` cut at `cut_keys`, in key order: each part keeps the segment's pages that may
/// hold its keys, which the merge filters by the part's range.
fn spans_cut_at(
    segment: &ColdSegment,
    segment_range: &KeyRange,
    span: &SegmentSpan,
    cut_keys: &[CoinKey],
) -> Vec<SegmentSpan> {
    let mut parts = Vec::with_capacity(cut_keys.len().saturating_add(1));
    for range in span.range.cut_at(cut_keys) {
        let pages = span.pages.as_ref().and_then(|span_pages| {
            let meeting = pages_meeting(&segment.directory, segment_range, &range)?;
            pages_within(span_pages, &meeting)
        });
        parts.push(SegmentSpan { pages, range });
    }
    parts
}

/// The pages of `runs`, oldest first, that meet `range`.
pub(crate) fn load_layers<'run>(
    context: &'run MergeContext,
    runs: impl IntoIterator<Item = &'run Arc<SortedRun>>,
    range: &KeyRange,
) -> Result<Vec<LoadedLayer<'run>>, EngineError> {
    let reader = FileReader::Directory(
        &context.directory,
        context.obfuscation,
        &context.read_counters,
    );
    runs.into_iter()
        .map(|run| LoadedLayer::read(reader, run, range))
        .collect()
}

/// What `layers`, oldest first, say in `range`, resolved: the newest word on each key.
pub(crate) fn resolve_loaded<'layers>(
    context: &MergeContext,
    layers: &'layers [LoadedLayer<'_>],
    range: &KeyRange,
) -> Result<ResolvedInputs<RawCoin<'layers>>, EngineError> {
    let (table, table_number) = (&context.current_table, context.current_table_number);
    let mut entries = Vec::with_capacity(layers.len());
    for layer in layers {
        entries.push(layer.raw_entries(range, table, table_number)?);
    }
    resolve_layers(entries)
}

impl CompactionOutputs {
    /// Writes the manifest that names the outputs in the place of the segments they come from and
    /// drops the runs every segment absorbed, then deletes the replaced files.
    ///
    /// # Errors
    ///
    /// A storage failure, or a state that lost the segments (a defect of the engine).
    pub(crate) fn name_in(
        self,
        settings: &WorkerSettings,
        state: &mut RunsState,
    ) -> Result<CompactedSegment, EngineError> {
        let start = Instant::now();
        let CompactionOutputs {
            replaced,
            outputs,
            table_number: _,
            time_writing,
        } = self;
        let mut segments = state.segments.clone();
        let place = consecutive_numbers(&segments, &replaced, |segment| segment.number)?;
        segments.splice(place, outputs.iter().map(|output| Arc::clone(&output.cold)));
        let (kept_runs, dropped_runs) = split_absorbed_runs(&state.runs, &segments);
        let manifest = Manifest {
            next_file_number: settings.file_numbers.peek(),
            segments: segments.iter().map(|kept| entry_of(kept)).collect(),
            merged_through_runs: merged_through_of(&segments),
            runs: kept_runs.iter().map(|run| run_entry_of(run)).collect(),
            ..state.manifest.clone()
        };
        let manifest_bytes = replace_manifest(
            &settings.directory,
            &manifest,
            &settings.faults,
            settings.obfuscation,
        )?;
        // Before the deletions, which may fail: the state never names a file that its manifest dropped.
        state.segments = segments;
        state.runs = kept_runs;
        state.manifest = manifest.clone();
        delete_compacted_files(settings, &manifest, &replaced, &dropped_runs)?;
        Ok(CompactedSegment {
            compaction_time: time_writing.saturating_add(start.elapsed()),
            replaced,
            outputs,
            dropped_runs: dropped_runs.iter().map(|run| run.number()).collect(),
            manifest,
            manifest_bytes,
        })
    }
}

/// Where `items` hold the files numbered `numbers`, one after the other: runs a merge replaces, or
/// segments a round step replaces.
///
/// # Errors
///
/// [`EngineError::MaintenanceOutOfStep`]: they do not hold them so.
pub(crate) fn consecutive_numbers<Item>(
    items: &[Item],
    numbers: &[SegmentNumber],
    number_of: impl Fn(&Item) -> SegmentNumber,
) -> Result<std::ops::Range<usize>, EngineError> {
    let first_number = numbers.first().ok_or(EngineError::MaintenanceVanished)?;
    let start = items
        .iter()
        .position(|item| number_of(item) == *first_number)
        .ok_or(EngineError::MaintenanceOutOfStep {
            segment: *first_number,
        })?;
    for (offset, number) in numbers.iter().enumerate() {
        let held = items.get(start + offset).map(&number_of);
        if held != Some(*number) {
            return Err(EngineError::MaintenanceOutOfStep { segment: *number });
        }
    }
    Ok(start..start + numbers.len())
}

/// The written segments of a compaction, marked as having absorbed every run up to
/// `target`, their files open for reading.
fn open_outputs(
    directory: &Path,
    written: Vec<WrittenSegment>,
    target: u64,
) -> Result<Vec<ReadySegment>, EngineError> {
    let mut outputs = Vec::with_capacity(written.len());
    for output in written {
        let mut cold = output.cold;
        cold.merged_through_run = target;
        let path = directory.join(segment_file_name(cold.number));
        let file = held_files::open(&path).map_err(io_error("opening segment", &path))?;
        outputs.push(ReadySegment {
            cold: Arc::new(cold),
            file,
        });
    }
    Ok(outputs)
}

/// The runs, newest first, that `segments` have not all absorbed, and those they have,
/// oldest first. A run is dropped only once every segment absorbed it, and only after every
/// older run: lookups read the runs newest first, and an older run still read must stay.
fn split_absorbed_runs(
    runs: &[Arc<SortedRun>],
    segments: &[Arc<ColdSegment>],
) -> (Vec<Arc<SortedRun>>, Vec<Arc<SortedRun>>) {
    let absorbed_by_all = segments
        .iter()
        .map(|segment| segment.merged_through_run)
        .min()
        .unwrap_or(0);
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for run in runs {
        if run.number().0 <= absorbed_by_all {
            dropped.push(Arc::clone(run));
        } else {
            kept.push(Arc::clone(run));
        }
    }
    dropped.reverse();
    (kept, dropped)
}

/// Deletes the compacted segments and the dropped runs' files, once the manifest that no
/// longer names them is durable.
fn delete_compacted_files(
    settings: &WorkerSettings,
    manifest: &Manifest,
    replaced: &[SegmentNumber],
    dropped_runs: &[Arc<SortedRun>],
) -> Result<(), EngineError> {
    let directory = &settings.directory;
    let mut paths: Vec<_> = replaced
        .iter()
        .map(|number| directory.join(segment_file_name(*number)))
        .collect();
    for run in dropped_runs {
        for segment in &run.coins {
            paths.push(directory.join(segment_file_name(segment.number)));
        }
        paths.push(directory.join(deletion_list_file_name(run.number())));
    }
    settings.delete_unnamed_by(manifest, ROUND_STEP, &paths)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::hashed_key::KeyHasher;
    use crate::engine::segment_format::PageDirectory;
    use crate::engine::txid_filter::{TxidFilterBuilder, TxidFilterLayout};
    use crate::script_table::ScriptTable;

    const TARGET_BYTES: u64 = 1_000;
    const ROUND_TARGET: u64 = 50;

    fn segment(file_size_bytes: u64, merged_through_run: u64) -> Arc<ColdSegment> {
        let builder = TxidFilterBuilder {
            key_hasher: KeyHasher::default(),
            layout: TxidFilterLayout::Blocked,
        };
        Arc::new(ColdSegment {
            number: SegmentNumber(1),
            lower_bound: Vec::new(),
            directory: PageDirectory::default(),
            filter: builder.build(&[]),
            coin_count: 0,
            file_size_bytes,
            table: Arc::new(ScriptTable::default()),
            table_file_number: 0,
            merged_through_run,
        })
    }

    #[test]
    fn passing_a_small_segment_joins_the_merge_of_the_one_before() {
        let segments = vec![segment(1_000, 0), segment(100, 0), segment(1_000, 0)];

        assert_eq!(group_from(&segments, 0, ROUND_TARGET, TARGET_BYTES), 0..=1);
    }

    #[test]
    fn breaking_a_segment_that_absorbed_the_target_never_joins() {
        let segments = vec![segment(1_000, 0), segment(100, ROUND_TARGET)];

        assert_eq!(group_from(&segments, 0, ROUND_TARGET, TARGET_BYTES), 0..=0);
    }

    #[test]
    fn neutral_a_segment_of_full_size_is_merged_alone() {
        let segments = vec![segment(1_000, 0), segment(900, 0)];

        assert_eq!(group_from(&segments, 0, ROUND_TARGET, TARGET_BYTES), 0..=0);
    }

    #[test]
    fn inverse_a_group_starts_where_the_round_stands() {
        let segments = vec![
            segment(1_000, ROUND_TARGET),
            segment(1_000, 0),
            segment(100, 0),
        ];

        assert_eq!(group_from(&segments, 1, ROUND_TARGET, TARGET_BYTES), 1..=2);
    }

    #[test]
    fn derived_a_group_stays_under_its_limit() {
        let segments = vec![
            segment(1_000, 0),
            segment(400, 0),
            segment(400, 0),
            segment(10, 0),
        ];

        assert_eq!(group_from(&segments, 0, ROUND_TARGET, TARGET_BYTES), 0..=1);
    }
}
