// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The newest runs merged into one, before any segment absorbs them.
//!
//! A round rewrites every segment, so it waits for runs worth a share of the state
//! (`runs_maintenance.rs`). Under a small memory bound, a write's run is small, and runs pile up
//! long before that share. They are merged among themselves meanwhile, newest first, the runs of
//! similar sizes together: an older one joins while it is no larger than those taken so far. A key's
//! history across the merged runs resolves as in a round: its deletion is kept when its oldest word
//! is one (a coin below the runs), its coin when its newest word is one.
//!
//! The merge goes through the key space one segment's range at a time, each cut again by
//! the size of the runs' pages it covers (`run_cuts.rs`), so that it holds in memory the
//! runs' entries of one part only, and writes the merged run's coins and deletions as it
//! goes. Only runs no segment has absorbed are merged: a segment names the
//! newest run it absorbed, and a run it absorbed in part could not be named.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::engine::cold::ColdSegment;
use crate::engine::deletion_list::deletion_list_file_name;
use crate::engine::error::EngineError;
use crate::engine::files::{replace_manifest, sync_directory};
use crate::engine::maintenance::WorkerSettings;
use crate::engine::manifest::Manifest;
use crate::engine::merge::MergeContext;
use crate::engine::run_compaction::{load_layers, resolve_loaded};
use crate::engine::run_cuts::ranges_bounded_by_runs;
use crate::engine::run_layers::KeyRange;
use crate::engine::runs_maintenance::{RunsState, context_of, run_entry_of};
use crate::engine::segment_file::segment_file_name;
use crate::engine::segment_format::SegmentNumber;
use crate::engine::sorted_run::{RunWriter, SortedRun, WrittenRun};

/// Runs not yet absorbed from which the newest are merged.
pub(crate) const RUNS_MERGE_TRIGGER: usize = 4;
/// An older run joins the merge while it is no larger than the runs taken so far, plus
/// this percentage.
const MERGE_SIZE_RATIO_PERCENT: u64 = 1;
/// The fewest runs a merge takes.
const MIN_MERGE_WIDTH: usize = 2;
const PERCENT: u64 = 100;
/// The step a deletion names when it is refused.
const MERGE_STEP: &str = "a merge of runs";

/// Runs merged into one: the new run, and the manifest that names it, durable.
pub(crate) struct MergedRuns {
    /// Time its thread spent on the merge.
    pub(crate) merge_time: Duration,
    pub(crate) written: WrittenRun,
    /// The runs replaced, newest first: the newest runs of the state.
    pub(crate) replaced: Vec<SegmentNumber>,
    pub(crate) manifest: Manifest,
    pub(crate) manifest_bytes: u64,
}

/// The newest runs no segment absorbed: those numbered after `absorbed_through`.
pub(crate) fn unabsorbed_run_count(runs: &[Arc<SortedRun>], absorbed_through: u64) -> usize {
    runs.iter()
        .take_while(|run| run.number().0 > absorbed_through)
        .count()
}

/// How many of the newest runs to merge, if a merge is due: enough runs no segment
/// absorbed, and among the newest of them, at least two of similar sizes.
pub(crate) fn newest_runs_to_merge(
    runs: &[Arc<SortedRun>],
    absorbed_through: u64,
) -> Option<usize> {
    let unabsorbed = unabsorbed_run_count(runs, absorbed_through);
    if unabsorbed < RUNS_MERGE_TRIGGER {
        return None;
    }
    let mut taken_bytes = runs.first()?.file_bytes();
    let mut taken = 1;
    for run in runs.iter().take(unabsorbed).skip(1) {
        let allowance = taken_bytes.saturating_mul(PERCENT + MERGE_SIZE_RATIO_PERCENT) / PERCENT;
        if run.file_bytes() > allowance {
            break;
        }
        taken_bytes = taken_bytes.saturating_add(run.file_bytes());
        taken += 1;
    }
    (taken >= MIN_MERGE_WIDTH).then_some(taken)
}

/// A merge of the newest runs, taken: the runs, and where it writes theirs.
pub(crate) struct RunsMerge {
    context: MergeContext,
    /// Newest first.
    members: Vec<Arc<SortedRun>>,
    /// The segments when it was taken: the merge goes through the key space one's range at a time.
    segments: Vec<Arc<ColdSegment>>,
    /// The number of the merged run, between those of its members and that of any newer run.
    pub(crate) number: SegmentNumber,
}

/// What a merge wrote, synced, named by no manifest yet.
pub(crate) struct MergedRunWritten {
    written: WrittenRun,
    /// The table its coins are written against.
    pub(crate) table_number: u64,
    members: Vec<Arc<SortedRun>>,
    time_writing: Duration,
}

impl RunsMerge {
    /// The merge of the `count` newest runs of `state` into the run numbered `number`.
    ///
    /// # Errors
    ///
    /// [`EngineError::MaintenanceVanished`]: the state has fewer runs (a defect of the engine).
    pub(crate) fn taken_from(
        settings: &WorkerSettings,
        state: &RunsState,
        count: usize,
        number: SegmentNumber,
    ) -> Result<RunsMerge, EngineError> {
        let members = state
            .runs
            .get(..count)
            .ok_or(EngineError::MaintenanceVanished)?;
        Ok(RunsMerge {
            context: context_of(settings, state),
            members: members.to_vec(),
            segments: state.segments.clone(),
            number,
        })
    }

    /// Writes the merged run, one segment's range at a time, and syncs it; it holds the units of
    /// the newest member.
    ///
    /// # Errors
    ///
    /// A storage failure, or a run that does not decode.
    pub(crate) fn write(self) -> Result<MergedRunWritten, EngineError> {
        let start = Instant::now();
        let RunsMerge {
            context,
            members,
            segments,
            number,
        } = self;
        let newest = members.first().ok_or(EngineError::MaintenanceVanished)?;
        let newest_commit = newest.commit;
        let mut writer = RunWriter::create(&context, number)?;
        for position in 0..segments.len() {
            let range = KeyRange::of_segment(&segments, position);
            write_merged_range(&context, &members, &range, &mut writer)?;
        }
        let written = writer.finish(newest_commit)?;
        sync_directory(&context.directory, &context.faults)?;
        Ok(MergedRunWritten {
            written,
            table_number: context.current_table_number,
            members,
            time_writing: start.elapsed(),
        })
    }
}

impl MergedRunWritten {
    /// Writes the manifest that names the merged run in the place of its members, then deletes
    /// theirs. The runs written meanwhile are before them, and keep their place.
    ///
    /// # Errors
    ///
    /// A storage failure, or a state that lost the members (a defect of the engine).
    pub(crate) fn name_in(
        self,
        settings: &WorkerSettings,
        state: &mut RunsState,
    ) -> Result<MergedRuns, EngineError> {
        let start = Instant::now();
        let MergedRunWritten {
            written,
            table_number: _,
            members,
            time_writing,
        } = self;
        let runs = runs_with_merged(&state.runs, &members, &written.run)?;
        let manifest = Manifest {
            next_file_number: settings.file_numbers.peek(),
            runs: runs.iter().map(|run| run_entry_of(run)).collect(),
            ..state.manifest.clone()
        };
        let manifest_bytes = replace_manifest(
            &settings.directory,
            &manifest,
            &settings.faults,
            settings.obfuscation,
        )?;
        // Before the deletions, which may fail: the state never names a file that its manifest dropped.
        state.runs = runs;
        state.manifest = manifest.clone();
        delete_merged_files(settings, &manifest, &members)?;
        Ok(MergedRuns {
            merge_time: time_writing.saturating_add(start.elapsed()),
            written,
            replaced: members.iter().map(|run| run.number()).collect(),
            manifest,
            manifest_bytes,
        })
    }
}

/// `runs` with the `members`, which follow each other, replaced by `merged`.
///
/// # Errors
///
/// [`EngineError::MaintenanceVanished`]: the members are not in `runs`, one after the
/// other (a defect of the engine).
pub(crate) fn runs_with_merged(
    runs: &[Arc<SortedRun>],
    members: &[Arc<SortedRun>],
    merged: &Arc<SortedRun>,
) -> Result<Vec<Arc<SortedRun>>, EngineError> {
    let first_number = members
        .first()
        .ok_or(EngineError::MaintenanceVanished)?
        .number();
    let start = runs
        .iter()
        .position(|run| run.number() == first_number)
        .ok_or(EngineError::MaintenanceVanished)?;
    let end = start.saturating_add(members.len());
    let held = runs
        .get(start..end)
        .ok_or(EngineError::MaintenanceVanished)?;
    let is_in_order = held
        .iter()
        .zip(members)
        .all(|(run, member)| run.number() == member.number());
    if !is_in_order {
        return Err(EngineError::MaintenanceVanished);
    }
    let mut with_merged = runs.to_vec();
    with_merged.splice(start..end, [Arc::clone(merged)]);
    Ok(with_merged)
}

/// Writes what `members` say in `range`, resolved, into `writer`, one part of the range
/// at a time: each part holds at most `merge_span_bytes` of the members' pages
/// (`run_cuts.rs`), so that the entries decoded at once stay bounded when the range is the
/// whole key space.
fn write_merged_range(
    context: &MergeContext,
    members: &[Arc<SortedRun>],
    range: &KeyRange,
    writer: &mut RunWriter<'_>,
) -> Result<(), EngineError> {
    for part in ranges_bounded_by_runs(members, range, context.merge_span_bytes) {
        write_merged_part(context, members, &part, writer)?;
    }
    Ok(())
}

/// Writes what `members`, newest first, say in `part`, resolved, into `writer`.
fn write_merged_part(
    context: &MergeContext,
    members: &[Arc<SortedRun>],
    part: &KeyRange,
    writer: &mut RunWriter<'_>,
) -> Result<(), EngineError> {
    let layers = load_layers(context, members.iter().rev(), part)?;
    let resolved = resolve_loaded(context, &layers, part)?;
    for raw in &resolved.migrants {
        writer.push_raw(raw)?;
    }
    for outpoint in &resolved.tombstones {
        writer.push_deletion(outpoint)?;
    }
    Ok(())
}

/// Deletes the merged runs' files, once the manifest that names their merge is durable.
fn delete_merged_files(
    settings: &WorkerSettings,
    manifest: &Manifest,
    members: &[Arc<SortedRun>],
) -> Result<(), EngineError> {
    let directory = &settings.directory;
    let mut paths = Vec::new();
    for run in members {
        for segment in &run.coins {
            paths.push(directory.join(segment_file_name(segment.number)));
        }
        paths.push(directory.join(deletion_list_file_name(run.number())));
    }
    settings.delete_unnamed_by(manifest, MERGE_STEP, &paths)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::deletion_list::DeletionList;
    use crate::engine::journal_format::{BlockTag, UnitCommit};

    /// Runs, newest first, of `sizes` bytes, numbered from the oldest, 1.
    fn runs_of_sizes(sizes: &[u64]) -> Vec<Arc<SortedRun>> {
        let count = u64::try_from(sizes.len()).unwrap();
        let mut runs = Vec::new();
        for (position, size_bytes) in sizes.iter().enumerate() {
            let number = count - u64::try_from(position).unwrap();
            runs.push(Arc::new(SortedRun {
                commit: UnitCommit {
                    sequence: number,
                    tag: BlockTag {
                        height: 0,
                        block_hash: [0; 32],
                    },
                },
                coins: Vec::new(),
                deletions: DeletionList::sized_for_tests(SegmentNumber(number), *size_bytes),
            }));
        }
        runs
    }

    #[test]
    fn passing_four_runs_of_the_same_size_merge_together() {
        let runs = runs_of_sizes(&[100, 100, 100, 100]);

        assert_eq!(newest_runs_to_merge(&runs, 0), Some(4));
    }

    #[test]
    fn breaking_fewer_runs_than_the_trigger_merge_nothing() {
        let runs = runs_of_sizes(&[100, 100, 100]);

        assert_eq!(newest_runs_to_merge(&runs, 0), None);
    }

    #[test]
    fn neutral_runs_a_segment_absorbed_are_never_merged() {
        let runs = runs_of_sizes(&[100, 100, 100, 100, 100]);

        assert_eq!(newest_runs_to_merge(&runs, 2), None);
    }

    #[test]
    fn inverse_an_older_run_larger_than_those_taken_stops_the_merge() {
        let runs = runs_of_sizes(&[100, 100, 500, 100]);

        assert_eq!(newest_runs_to_merge(&runs, 0), Some(2));
    }

    #[test]
    fn derived_an_older_run_within_the_size_ratio_joins_the_merge() {
        let runs = runs_of_sizes(&[100, 101, 203, 500]);

        assert_eq!(newest_runs_to_merge(&runs, 0), Some(3));
    }
}
