// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Replacing one segment of the list by the segments a merge wrote: what a merge record
//! does to the list, at its install and when it is replayed.
//!
//! The record comes from the journal, which is hostile data: the edit is checked against
//! the list before it is applied. The replacements must start where the replaced segment
//! started, keep their bounds increasing, stop before the next segment's bound, and use
//! numbers no other segment uses: an edit that would make two segments share keys would make a coin
//! live twice.

use crate::engine::error::{EngineError, MergeRecordFault};
use crate::engine::key::separator_threshold;
use crate::engine::manifest::SegmentEntry;
use crate::engine::merge_record::MergeCommit;

/// Replaces the segment `commit` names by its replacements, after checking they fit.
///
/// # Errors
///
/// [`EngineError::InvalidMergeRecord`] with what does not fit; the list is unchanged.
pub(crate) fn apply_segment_edit(
    segments: &mut Vec<SegmentEntry>,
    commit: &MergeCommit,
) -> Result<(), EngineError> {
    let refuse = |fault| EngineError::InvalidMergeRecord {
        replaced_segment: commit.replaced_segment,
        fault,
    };
    let position = segments
        .iter()
        .position(|segment| segment.number == commit.replaced_segment)
        .ok_or_else(|| refuse(MergeRecordFault::UnknownSegment))?;
    check_replacement_bounds(segments, position, &commit.replacements).map_err(refuse)?;
    check_replacement_numbers(segments, position, &commit.replacements).map_err(refuse)?;
    segments.splice(position..=position, commit.replacements.iter().cloned());
    Ok(())
}

/// The first replacement starts at the replaced segment's bound; the bounds increase and
/// stay below the next segment's.
fn check_replacement_bounds(
    segments: &[SegmentEntry],
    position: usize,
    replacements: &[SegmentEntry],
) -> Result<(), MergeRecordFault> {
    let replaced_bound = segments
        .get(position)
        .map(|segment| segment.lower_bound.as_slice());
    let first_bound = replacements
        .first()
        .map(|replacement| replacement.lower_bound.as_slice());
    if first_bound != replaced_bound {
        return Err(MergeRecordFault::LowerBoundMismatch);
    }
    let next_bound = segments
        .get(position + 1)
        .map(|segment| separator_threshold(&segment.lower_bound));
    let mut previous_threshold = None;
    for replacement in replacements {
        let threshold = separator_threshold(&replacement.lower_bound);
        let is_after_previous = previous_threshold.is_none_or(|previous| previous < threshold);
        let is_before_next = next_bound.is_none_or(|next| threshold < next);
        if !is_after_previous || !is_before_next {
            return Err(MergeRecordFault::BoundsOutOfOrder);
        }
        previous_threshold = Some(threshold);
    }
    Ok(())
}

/// No replacement takes the number of another segment, or of another replacement.
fn check_replacement_numbers(
    segments: &[SegmentEntry],
    position: usize,
    replacements: &[SegmentEntry],
) -> Result<(), MergeRecordFault> {
    let mut seen = std::collections::HashSet::new();
    for (other_position, segment) in segments.iter().enumerate() {
        if other_position != position {
            seen.insert(segment.number);
        }
    }
    for replacement in replacements {
        if !seen.insert(replacement.number) {
            return Err(MergeRecordFault::NumberInUse);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::segment_format::SegmentNumber;

    fn entry(number: u64, lower_bound: &[u8]) -> SegmentEntry {
        SegmentEntry {
            number: SegmentNumber(number),
            lower_bound: lower_bound.to_vec(),
            file_size_bytes: 100,
            table_file_number: 1,
        }
    }

    fn edit(replaced: u64, replacements: Vec<SegmentEntry>) -> MergeCommit {
        MergeCommit {
            follows_sequence: 0,
            replaced_segment: SegmentNumber(replaced),
            replacements,
        }
    }

    fn three_segments() -> Vec<SegmentEntry> {
        vec![entry(2, b""), entry(3, b"\x40"), entry(4, b"\x80")]
    }

    #[test]
    fn passing_a_split_replaces_its_segment_in_place() {
        let mut segments = three_segments();
        let split = edit(3, vec![entry(9, b"\x40"), entry(10, b"\x60")]);
        apply_segment_edit(&mut segments, &split).unwrap();
        let numbers: Vec<u64> = segments.iter().map(|segment| segment.number.0).collect();
        assert_eq!(numbers, vec![2, 9, 10, 4]);
    }

    #[test]
    fn breaking_edits_that_do_not_fit_are_refused_with_their_fault() {
        let cases = [
            (
                edit(7, vec![entry(9, b"\x40")]),
                MergeRecordFault::UnknownSegment,
            ),
            (
                edit(3, vec![entry(9, b"\x41")]),
                MergeRecordFault::LowerBoundMismatch,
            ),
            (
                edit(3, vec![entry(9, b"\x40"), entry(10, b"\x90")]),
                MergeRecordFault::BoundsOutOfOrder,
            ),
            (
                edit(3, vec![entry(9, b"\x40"), entry(10, b"\x40")]),
                MergeRecordFault::BoundsOutOfOrder,
            ),
            (
                edit(3, vec![entry(4, b"\x40")]),
                MergeRecordFault::NumberInUse,
            ),
        ];
        for (commit, fault) in cases {
            let mut segments = three_segments();
            assert_eq!(
                apply_segment_edit(&mut segments, &commit),
                Err(EngineError::InvalidMergeRecord {
                    replaced_segment: commit.replaced_segment,
                    fault,
                })
            );
            assert_eq!(segments, three_segments(), "{fault:?}: list unchanged");
        }
    }

    /// A key would then be of two segments.
    #[test]
    fn breaking_a_segment_that_starts_where_the_next_one_does_is_refused() {
        let mut segments = three_segments();
        let split = edit(3, vec![entry(9, b"\x40"), entry(10, b"\x80")]);

        let refused = apply_segment_edit(&mut segments, &split);

        assert_eq!(
            refused,
            Err(EngineError::InvalidMergeRecord {
                replaced_segment: SegmentNumber(3),
                fault: MergeRecordFault::BoundsOutOfOrder,
            })
        );
    }

    #[test]
    fn neutral_a_merge_that_keeps_its_segment_whole_keeps_the_bounds() {
        let mut segments = three_segments();
        apply_segment_edit(&mut segments, &edit(4, vec![entry(9, b"\x80")])).unwrap();
        let bounds: Vec<&[u8]> = segments
            .iter()
            .map(|segment| segment.lower_bound.as_slice())
            .collect();
        assert_eq!(bounds, vec![&b""[..], b"\x40", b"\x80"]);
    }
}
