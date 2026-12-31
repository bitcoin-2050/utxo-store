// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The records that let each merge commit on its own, and the header of a
//! journal that continues the chain.
//!
//! A **merge record** is a run of frames closed by a merge commit, written to the journal
//! when the block's thread installs a merge the maintenance thread finished:
//!
//! ```text
//! merge record  := young removals* | tombstone removals* | tombstones* | merge commit
//! merge commit  := follows sequence (u64 LE) | replaced segment (u64 LE)
//!                  | replacement count (LEB128) | per replacement: a segment entry,
//!                    as the manifest writes one (`manifest.rs`)
//! continuation  := first sequence (u64 LE)
//! ```
//!
//! The record carries the merge's whole effect: the segments it replaces, and what the young zone
//! gives up (the coins now in the new segment, the tombstones the merge used) or gains (a
//! tombstone for each migrated coin that a block spent or replaced while the merge was being
//! written). Replay applies it exactly as the install did, so the record is the commit point of
//! the merge: before it, the old segment holds; after it, the new ones. It is kept in the journal of
//! the units, so that the young zone's side of the merge commits in the same record.
//!
//! A merge commit names the unit it follows and does not advance the sequence: units
//! number blocks only.

use bitcoin2050_compact_encoding::{read_leb128, write_leb128};
use bitcoin2050_primitives::ByteReader;

use crate::contract::OutPoint;
use crate::engine::journal_format::{
    JournalFrameError, KIND_CONTINUATION, KIND_MERGE_COMMIT, KIND_TOMBSTONE_REMOVALS,
    KIND_TOMBSTONES, KIND_YOUNG_REMOVALS, outpoint_payloads, read_bounded_count, seal_frame_into,
};
use crate::engine::key::COIN_KEY_SIZE_BYTES;
use crate::engine::manifest::{MIN_SEGMENT_ENTRY_SIZE_BYTES, SegmentEntry, write_segment_entry};
use crate::engine::segment_format::SegmentNumber;
use crate::sizes::size_as_u64;

/// What a merge does to the young zone when it is installed. Replay applies the three
/// lists in this order: a coin may lose a tombstone its cold twin no longer needs and gain
/// one for its migrated copy in the same merge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeEffect {
    /// Young coins that now live in the new segment.
    pub young_removals: Vec<OutPoint>,
    /// Tombstones whose cold coin the merge dropped.
    pub tombstone_removals: Vec<OutPoint>,
    /// Tombstones of migrated coins that a block spent or replaced while the merge ran.
    pub tombstone_additions: Vec<OutPoint>,
}

/// The end of a merge record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeCommit {
    /// The sequence of the last unit before the record: the record is replayed only after
    /// that unit.
    pub follows_sequence: u64,
    /// The segment the merge replaces.
    pub replaced_segment: SegmentNumber,
    /// The segments that replace it, in key order: the first starts at its lower bound.
    pub replacements: Vec<SegmentEntry>,
}

/// The frames of a merge record.
#[must_use]
pub fn encode_merge_record(effect: &MergeEffect, commit: &MergeCommit) -> Vec<u8> {
    let mut record_bytes = Vec::new();
    let effect_lists = [
        (KIND_YOUNG_REMOVALS, &effect.young_removals),
        (KIND_TOMBSTONE_REMOVALS, &effect.tombstone_removals),
        (KIND_TOMBSTONES, &effect.tombstone_additions),
    ];
    for (kind, outpoints) in effect_lists {
        for payload in outpoint_payloads(kind, outpoints) {
            seal_frame_into(&mut record_bytes, &payload);
        }
    }
    seal_frame_into(&mut record_bytes, &merge_commit_payload(commit));
    record_bytes
}

fn merge_commit_payload(commit: &MergeCommit) -> Vec<u8> {
    let mut payload = vec![KIND_MERGE_COMMIT];
    payload.extend_from_slice(&commit.follows_sequence.to_le_bytes());
    payload.extend_from_slice(&commit.replaced_segment.0.to_le_bytes());
    write_leb128(&mut payload, size_as_u64(commit.replacements.len()));
    for replacement in &commit.replacements {
        write_segment_entry(&mut payload, replacement);
    }
    payload
}

/// The header frame of a journal whose first unit is `first_sequence`.
#[must_use]
pub fn encode_continuation_header(first_sequence: u64) -> Vec<u8> {
    let mut payload = vec![KIND_CONTINUATION];
    payload.extend_from_slice(&first_sequence.to_le_bytes());
    let mut frame = Vec::new();
    seal_frame_into(&mut frame, &payload);
    frame
}

/// Reads a merge commit's body, as hostile data.
pub(crate) fn read_merge_commit(
    reader: &mut ByteReader<'_>,
) -> Result<MergeCommit, JournalFrameError> {
    let truncated = |_| JournalFrameError::BodyTruncated;
    let follows_sequence = reader.read_u64_le().map_err(truncated)?;
    let replaced_segment = SegmentNumber(reader.read_u64_le().map_err(truncated)?);
    let count = read_bounded_count(reader, MIN_SEGMENT_ENTRY_SIZE_BYTES)?;
    if count == 0 {
        return Err(JournalFrameError::NoReplacement);
    }
    let mut replacements = Vec::with_capacity(count);
    for _ in 0..count {
        replacements.push(read_replacement(reader)?);
    }
    Ok(MergeCommit {
        follows_sequence,
        replaced_segment,
        replacements,
    })
}

/// One replacement segment; whether its bounds fit the segments around it is checked
/// when the record is replayed, against the list it edits.
fn read_replacement(reader: &mut ByteReader<'_>) -> Result<SegmentEntry, JournalFrameError> {
    let truncated = |_| JournalFrameError::BodyTruncated;
    let number = SegmentNumber(reader.read_u64_le().map_err(truncated)?);
    let length_bytes = read_leb128(reader).map_err(JournalFrameError::Leb128)?;
    if length_bytes > size_as_u64(COIN_KEY_SIZE_BYTES) {
        return Err(JournalFrameError::LowerBoundAboveKeySize { length_bytes });
    }
    let length = usize::try_from(length_bytes).unwrap_or(COIN_KEY_SIZE_BYTES);
    let lower_bound = reader.read_bytes(length).map_err(truncated)?.to_vec();
    let file_size_bytes = reader.read_u64_le().map_err(truncated)?;
    let table_file_number = reader.read_u64_le().map_err(truncated)?;
    Ok(SegmentEntry {
        number,
        lower_bound,
        file_size_bytes,
        table_file_number,
    })
}

/// Reads the body of a continuation header or of a synced frame: a sequence.
pub(crate) fn read_sequence(reader: &mut ByteReader<'_>) -> Result<u64, JournalFrameError> {
    reader
        .read_u64_le()
        .map_err(|_| JournalFrameError::BodyTruncated)
}
