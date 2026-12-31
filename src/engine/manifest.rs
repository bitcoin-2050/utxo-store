// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The manifest: the one file that says which files make the durable state.
//!
//! ```text
//! manifest := magic (8) | body length (u32 LE) | body | XXH64 of the body (u64 LE)
//! body     := version (u8) | sequence (u64 LE) | height (u32 LE) | block hash (32)
//!             | next file number (u64 LE) | journal file (u64 LE) | table file (u64 LE)
//!             | merge cursor length (LEB128) | merge cursor
//!             | segment count (LEB128) | per segment: number (u64 LE),
//!               lower bound length (LEB128), lower bound, file size (u64 LE),
//!               table file (u64 LE)
//! ```
//!
//! It is replaced whole, never edited: written beside, synced, renamed over the old one, and the
//! directory synced. A crash leaves the old manifest or the new one. It is small (a hundred
//! segments), so a log of its edits would spare nothing.

use bitcoin2050_compact_encoding::{Leb128Error, read_leb128, write_leb128};
use bitcoin2050_primitives::ByteReader;

use crate::engine::journal_format::{BlockTag, UnitCommit};
use crate::engine::key::{COIN_KEY_SIZE_BYTES, separator_threshold};
use crate::engine::segment_format::SegmentNumber;
use crate::page_record::content_checksum;
use crate::sizes::size_as_u64;

/// The first eight bytes of a manifest.
pub const MANIFEST_MAGIC: [u8; 8] = *b"P10MANI1";
/// Format byte of the manifest body.
pub const MANIFEST_FORMAT_VERSION: u8 = 1;
/// Format byte of a manifest that lists sorted runs: the body of version 1, then
/// the newest run merged into each segment, then the runs. A manifest without runs is
/// still written in version 1, byte for byte as before. Version 2 stays unused: the format
/// tests take it as their example of an unknown version.
pub const MANIFEST_FORMAT_VERSION_WITH_RUNS: u8 = 3;
/// The smallest run entry: commit (8 + 4 + 32), a coin-segment count, a deletion list.
const MIN_RUN_ENTRY_SIZE_BYTES: usize = 8 + 4 + 32 + 1 + 8 + 8;
/// The largest manifest body: a storage choice, room for a hundred thousand segments.
pub const MAX_MANIFEST_BODY_BYTES: usize = 1 << 23;
const BODY_LENGTH_SIZE_BYTES: usize = 4;
const CHECKSUM_SIZE_BYTES: usize = 8;
/// The largest manifest file: its magic, length and checksum around the largest body.
pub const MAX_MANIFEST_FILE_BYTES: u64 =
    (MANIFEST_MAGIC.len() + BODY_LENGTH_SIZE_BYTES + MAX_MANIFEST_BODY_BYTES + CHECKSUM_SIZE_BYTES)
        as u64;
/// The smallest segment entry: number, an empty bound's length, file size, table.
pub(crate) const MIN_SEGMENT_ENTRY_SIZE_BYTES: usize = 8 + 1 + 8 + 8;

/// One segment as the manifest lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentEntry {
    /// The segment file.
    pub number: SegmentNumber,
    /// The smallest key of its range, as a separator (empty for the first segment).
    pub lower_bound: Vec<u8>,
    /// Bytes of the file, checked when it is opened.
    pub file_size_bytes: u64,
    /// The script table its pages refer to: the current one, or an older one until the
    /// segment is merged again (`table_rebuild.rs`).
    pub table_file_number: u64,
}

/// The durable state of an engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// The last unit the state holds.
    pub commit: UnitCommit,
    /// The number the next new file takes.
    pub next_file_number: u64,
    /// The journal of the young zone.
    pub journal_file_number: u64,
    /// The current script table: new pages refer to it.
    pub table_file_number: u64,
    /// The lower bound of the next segment to merge: the round-robin position, kept
    /// across reopenings.
    pub merge_cursor: Vec<u8>,
    /// The segments, in key order.
    pub segments: Vec<SegmentEntry>,
    /// For each segment, the number of the newest sorted run merged into it (0
    /// for none). Empty under the default policy.
    pub merged_through_runs: Vec<u64>,
    /// The sorted runs, newest first. Empty under the default policy.
    pub runs: Vec<RunEntry>,
    /// The coins the set holds at `commit`, counted when the runs are written
    /// (with runs, the segments' counts no longer add up to the set's). `None` in format 1.
    pub coin_count_at_commit: Option<u64>,
}

/// A sorted run as the manifest lists it (`sorted_run.rs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunEntry {
    /// The young zone's last unit the run holds.
    pub commit: UnitCommit,
    /// Its coin segments, in key order, the first from the smallest key.
    pub coins: Vec<SegmentEntry>,
    /// Its deletion list, whose number numbers the run.
    pub deletions_number: SegmentNumber,
    /// Bytes of the deletion list's file.
    pub deletions_file_size_bytes: u64,
}

/// Why a manifest was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    /// The bytes end before the field.
    Truncated,
    /// The file does not start with the manifest magic.
    BadMagic,
    /// The body is larger than 8 MiB, the largest one read.
    BodyAboveBound {
        /// The size announced.
        announced_bytes: u32,
    },
    /// The checksum does not match the body.
    ChecksumMismatch {
        /// The checksum stored.
        stored: u64,
        /// The checksum of the body read.
        computed: u64,
    },
    /// Bytes follow the checksum.
    TrailingBytes {
        /// Bytes left.
        unread_bytes: usize,
    },
    /// Another format byte.
    UnknownVersion {
        /// The byte found.
        found: u8,
    },
    /// A count or a size is malformed.
    Leb128(Leb128Error),
    /// The segment count is larger than the body's bytes can describe.
    CountAboveBodyBytes {
        /// The count read.
        count: u64,
        /// Bytes after it.
        available_bytes: usize,
    },
    /// A lower bound longer than a key, a first one that is not empty, or a later one
    /// that is.
    LowerBoundLengthOutOfBounds {
        /// The segment.
        segment_position: usize,
        /// The length read.
        length_bytes: u64,
    },
    /// A manifest without segment: the engine always keeps one, whose lower bound is
    /// empty, so that every key has a range.
    NoSegment,
    /// A merge cursor longer than a key.
    MergeCursorAboveKeySize {
        /// The length read.
        length_bytes: u64,
    },
    /// A lower bound that does not come after the one before.
    LowerBoundsOutOfOrder {
        /// The segment.
        segment_position: usize,
    },
    /// The newest runs merged are not one per segment.
    MergedThroughCountMismatch {
        /// Segments listed.
        segment_count: usize,
        /// Numbers listed.
        merged_through_count: u64,
    },
    /// Runs not listed newest first, by commit and by number.
    RunsOutOfOrder {
        /// The run.
        run_position: usize,
    },
    /// A file number at or above the next file number, or used twice.
    FileNumberOutOfRange {
        /// The number.
        file_number: u64,
    },
    /// Bytes follow the last segment of the body.
    TrailingBodyBytes {
        /// Bytes left.
        unread_bytes: usize,
    },
}

/// The manifest as stored.
#[must_use]
pub fn encode_manifest(manifest: &Manifest) -> Vec<u8> {
    let body = encode_body(manifest);
    let mut encoded = Vec::with_capacity(
        MANIFEST_MAGIC.len() + BODY_LENGTH_SIZE_BYTES + body.len() + CHECKSUM_SIZE_BYTES,
    );
    encoded.extend_from_slice(&MANIFEST_MAGIC);
    let body_length = u32::try_from(body.len()).unwrap_or(u32::MAX);
    encoded.extend_from_slice(&body_length.to_le_bytes());
    encoded.extend_from_slice(&body);
    encoded.extend_from_slice(&content_checksum(&body).to_le_bytes());
    encoded
}

fn encode_body(manifest: &Manifest) -> Vec<u8> {
    let has_runs = !manifest.runs.is_empty()
        || manifest.merged_through_runs.iter().any(|run| *run != 0)
        || manifest.coin_count_at_commit.is_some();
    let version = if has_runs {
        MANIFEST_FORMAT_VERSION_WITH_RUNS
    } else {
        MANIFEST_FORMAT_VERSION
    };
    let mut body = vec![version];
    body.extend_from_slice(&manifest.commit.sequence.to_le_bytes());
    body.extend_from_slice(&manifest.commit.tag.height.to_le_bytes());
    body.extend_from_slice(&manifest.commit.tag.block_hash);
    body.extend_from_slice(&manifest.next_file_number.to_le_bytes());
    body.extend_from_slice(&manifest.journal_file_number.to_le_bytes());
    body.extend_from_slice(&manifest.table_file_number.to_le_bytes());
    write_leb128(&mut body, size_as_u64(manifest.merge_cursor.len()));
    body.extend_from_slice(&manifest.merge_cursor);
    write_leb128(&mut body, size_as_u64(manifest.segments.len()));
    for segment in &manifest.segments {
        write_segment_entry(&mut body, segment);
    }
    if has_runs {
        write_runs_section(&mut body, manifest);
    }
    body
}

/// The newest run merged into each segment, then the runs, newest first.
fn write_runs_section(body: &mut Vec<u8>, manifest: &Manifest) {
    body.extend_from_slice(&manifest.coin_count_at_commit.unwrap_or(0).to_le_bytes());
    write_leb128(body, size_as_u64(manifest.merged_through_runs.len()));
    for merged_through in &manifest.merged_through_runs {
        body.extend_from_slice(&merged_through.to_le_bytes());
    }
    write_leb128(body, size_as_u64(manifest.runs.len()));
    for run in &manifest.runs {
        body.extend_from_slice(&run.commit.sequence.to_le_bytes());
        body.extend_from_slice(&run.commit.tag.height.to_le_bytes());
        body.extend_from_slice(&run.commit.tag.block_hash);
        write_leb128(body, size_as_u64(run.coins.len()));
        for segment in &run.coins {
            write_segment_entry(body, segment);
        }
        body.extend_from_slice(&run.deletions_number.0.to_le_bytes());
        body.extend_from_slice(&run.deletions_file_size_bytes.to_le_bytes());
    }
}

/// One segment entry, as the manifest and a merge record (`merge_record.rs`) write it.
pub(crate) fn write_segment_entry(output: &mut Vec<u8>, segment: &SegmentEntry) {
    output.extend_from_slice(&segment.number.0.to_le_bytes());
    write_leb128(output, size_as_u64(segment.lower_bound.len()));
    output.extend_from_slice(&segment.lower_bound);
    output.extend_from_slice(&segment.file_size_bytes.to_le_bytes());
    output.extend_from_slice(&segment.table_file_number.to_le_bytes());
}

/// Reads a manifest, as hostile data.
///
/// # Errors
///
/// Any [`ManifestError`].
pub fn decode_manifest(encoded: &[u8]) -> Result<Manifest, ManifestError> {
    let mut reader = ByteReader::new(encoded);
    let magic = reader
        .read_array::<8>()
        .map_err(|_| ManifestError::Truncated)?;
    if magic != MANIFEST_MAGIC {
        return Err(ManifestError::BadMagic);
    }
    let announced_bytes = reader.read_u32_le().map_err(|_| ManifestError::Truncated)?;
    let body_length = usize::try_from(announced_bytes).unwrap_or(usize::MAX);
    if body_length > MAX_MANIFEST_BODY_BYTES {
        return Err(ManifestError::BodyAboveBound { announced_bytes });
    }
    let body = reader
        .read_bytes(body_length)
        .map_err(|_| ManifestError::Truncated)?;
    let stored = reader.read_u64_le().map_err(|_| ManifestError::Truncated)?;
    let computed = content_checksum(body);
    if stored != computed {
        return Err(ManifestError::ChecksumMismatch { stored, computed });
    }
    let unread_bytes = reader.unread_byte_count();
    if unread_bytes != 0 {
        return Err(ManifestError::TrailingBytes { unread_bytes });
    }
    decode_body(body)
}

fn decode_body(body: &[u8]) -> Result<Manifest, ManifestError> {
    let mut reader = ByteReader::new(body);
    let truncated = |_| ManifestError::Truncated;
    let version = reader.read_u8().map_err(truncated)?;
    let has_runs = match version {
        MANIFEST_FORMAT_VERSION => false,
        MANIFEST_FORMAT_VERSION_WITH_RUNS => true,
        _ => return Err(ManifestError::UnknownVersion { found: version }),
    };
    let sequence = reader.read_u64_le().map_err(truncated)?;
    let height = reader.read_u32_le().map_err(truncated)?;
    let block_hash = reader.read_array::<32>().map_err(truncated)?;
    let next_file_number = reader.read_u64_le().map_err(truncated)?;
    let journal_file_number = reader.read_u64_le().map_err(truncated)?;
    let table_file_number = reader.read_u64_le().map_err(truncated)?;
    let merge_cursor = read_merge_cursor(&mut reader)?;
    let segments = read_segments(&mut reader)?;
    let (coin_count_at_commit, merged_through_runs, runs) = if has_runs {
        let coin_count = reader.read_u64_le().map_err(truncated)?;
        let (merged_through_runs, runs) = read_runs_section(&mut reader, segments.len())?;
        (Some(coin_count), merged_through_runs, runs)
    } else {
        (None, Vec::new(), Vec::new())
    };
    let unread_bytes = reader.unread_byte_count();
    if unread_bytes != 0 {
        return Err(ManifestError::TrailingBodyBytes { unread_bytes });
    }
    let manifest = Manifest {
        commit: UnitCommit {
            sequence,
            tag: BlockTag { height, block_hash },
        },
        next_file_number,
        journal_file_number,
        table_file_number,
        merge_cursor,
        segments,
        merged_through_runs,
        runs,
        coin_count_at_commit,
    };
    check_file_numbers(&manifest)?;
    Ok(manifest)
}

fn read_merge_cursor(reader: &mut ByteReader<'_>) -> Result<Vec<u8>, ManifestError> {
    let length_bytes = read_leb128(reader).map_err(ManifestError::Leb128)?;
    if length_bytes > size_as_u64(COIN_KEY_SIZE_BYTES) {
        return Err(ManifestError::MergeCursorAboveKeySize { length_bytes });
    }
    let length = usize::try_from(length_bytes).unwrap_or(0);
    let cursor = reader
        .read_bytes(length)
        .map_err(|_| ManifestError::Truncated)?;
    Ok(cursor.to_vec())
}

/// The newest run merged into each of `segment_count` segments, then the runs.
fn read_runs_section(
    reader: &mut ByteReader<'_>,
    segment_count: usize,
) -> Result<(Vec<u64>, Vec<RunEntry>), ManifestError> {
    let merged_through_count = read_leb128(reader).map_err(ManifestError::Leb128)?;
    if merged_through_count != size_as_u64(segment_count) {
        return Err(ManifestError::MergedThroughCountMismatch {
            segment_count,
            merged_through_count,
        });
    }
    let mut merged_through_runs = Vec::with_capacity(segment_count);
    for _ in 0..segment_count {
        let merged_through = reader.read_u64_le().map_err(|_| ManifestError::Truncated)?;
        merged_through_runs.push(merged_through);
    }
    let run_count = read_leb128(reader).map_err(ManifestError::Leb128)?;
    let available_bytes = reader.unread_byte_count();
    if run_count > size_as_u64(available_bytes / MIN_RUN_ENTRY_SIZE_BYTES) {
        return Err(ManifestError::CountAboveBodyBytes {
            count: run_count,
            available_bytes,
        });
    }
    let mut runs: Vec<RunEntry> = Vec::new();
    for run_position in 0..usize::try_from(run_count).unwrap_or(0) {
        let run = read_run(reader)?;
        let is_older = runs.last().is_none_or(|newer| {
            run.commit.sequence < newer.commit.sequence
                && run.deletions_number < newer.deletions_number
        });
        if !is_older {
            return Err(ManifestError::RunsOutOfOrder { run_position });
        }
        runs.push(run);
    }
    Ok((merged_through_runs, runs))
}

/// One run entry.
fn read_run(reader: &mut ByteReader<'_>) -> Result<RunEntry, ManifestError> {
    let truncated = |_| ManifestError::Truncated;
    let sequence = reader.read_u64_le().map_err(truncated)?;
    let height = reader.read_u32_le().map_err(truncated)?;
    let block_hash = reader.read_array::<32>().map_err(truncated)?;
    let coins = read_segments(reader)?;
    let deletions_number = reader.read_u64_le().map_err(truncated)?;
    let deletions_file_size_bytes = reader.read_u64_le().map_err(truncated)?;
    Ok(RunEntry {
        commit: UnitCommit {
            sequence,
            tag: BlockTag { height, block_hash },
        },
        coins,
        deletions_number: SegmentNumber(deletions_number),
        deletions_file_size_bytes,
    })
}

fn read_segments(reader: &mut ByteReader<'_>) -> Result<Vec<SegmentEntry>, ManifestError> {
    let count = read_leb128(reader).map_err(ManifestError::Leb128)?;
    let available_bytes = reader.unread_byte_count();
    if count > size_as_u64(available_bytes / MIN_SEGMENT_ENTRY_SIZE_BYTES) {
        return Err(ManifestError::CountAboveBodyBytes {
            count,
            available_bytes,
        });
    }
    if count == 0 {
        return Err(ManifestError::NoSegment);
    }
    let segment_count = usize::try_from(count).unwrap_or(0);
    let mut segments: Vec<SegmentEntry> = Vec::with_capacity(segment_count);
    for segment_position in 0..segment_count {
        let segment = read_segment(reader, segment_position)?;
        let is_in_order = segments.last().is_none_or(|previous| {
            separator_threshold(&previous.lower_bound) < separator_threshold(&segment.lower_bound)
        });
        if !is_in_order {
            return Err(ManifestError::LowerBoundsOutOfOrder { segment_position });
        }
        segments.push(segment);
    }
    Ok(segments)
}

fn read_segment(
    reader: &mut ByteReader<'_>,
    segment_position: usize,
) -> Result<SegmentEntry, ManifestError> {
    let number = reader.read_u64_le().map_err(|_| ManifestError::Truncated)?;
    let length_bytes = read_leb128(reader).map_err(ManifestError::Leb128)?;
    let is_first = segment_position == 0;
    let is_length_allowed = if is_first {
        length_bytes == 0
    } else {
        length_bytes > 0 && length_bytes <= size_as_u64(COIN_KEY_SIZE_BYTES)
    };
    if !is_length_allowed {
        return Err(ManifestError::LowerBoundLengthOutOfBounds {
            segment_position,
            length_bytes,
        });
    }
    let length = usize::try_from(length_bytes).unwrap_or(0);
    let lower_bound = reader
        .read_bytes(length)
        .map_err(|_| ManifestError::Truncated)?
        .to_vec();
    let file_size_bytes = reader.read_u64_le().map_err(|_| ManifestError::Truncated)?;
    let table_file_number = reader.read_u64_le().map_err(|_| ManifestError::Truncated)?;
    Ok(SegmentEntry {
        number: SegmentNumber(number),
        lower_bound,
        file_size_bytes,
        table_file_number,
    })
}

/// Every file number is below the next one; the journal, the tables and the segments
/// are different files (segments may share a table).
fn check_file_numbers(manifest: &Manifest) -> Result<(), ManifestError> {
    let mut tables: Vec<u64> = vec![manifest.table_file_number];
    for segment in &manifest.segments {
        if !tables.contains(&segment.table_file_number) {
            tables.push(segment.table_file_number);
        }
    }
    for run in &manifest.runs {
        for segment in &run.coins {
            if !tables.contains(&segment.table_file_number) {
                tables.push(segment.table_file_number);
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    let segment_numbers = manifest.segments.iter().map(|segment| segment.number.0);
    let run_numbers = manifest.runs.iter().flat_map(|run| {
        run.coins
            .iter()
            .map(|segment| segment.number.0)
            .chain(std::iter::once(run.deletions_number.0))
    });
    let named_files = std::iter::once(manifest.journal_file_number)
        .chain(tables)
        .chain(segment_numbers)
        .chain(run_numbers);
    for file_number in named_files {
        let is_fresh = seen.insert(file_number);
        if !is_fresh || file_number >= manifest.next_file_number {
            return Err(ManifestError::FileNumberOutOfRange { file_number });
        }
    }
    Ok(())
}
