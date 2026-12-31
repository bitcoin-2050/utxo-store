// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the errors of the formats say: the pages, the segments, the journal, the manifest and the
//! table of scripts.

use std::fmt::{Display, Formatter, Result};

use crate::coin_page::{CoinPageDecodeError, CoinPageEncodeError};
use crate::engine::deletion_list::DeletionPageError;
use crate::engine::error::MergeRecordFault;
use crate::engine::journal_format::{JournalEncodeError, JournalFrameError};
use crate::engine::manifest::ManifestError;
use crate::engine::segment_format::SegmentFormatError;
use crate::script_table::ScriptTableError;

impl std::error::Error for CoinPageDecodeError {}
impl std::error::Error for CoinPageEncodeError {}
impl std::error::Error for DeletionPageError {}
impl std::error::Error for JournalEncodeError {}
impl std::error::Error for JournalFrameError {}
impl std::error::Error for ManifestError {}
impl std::error::Error for MergeRecordFault {}
impl std::error::Error for ScriptTableError {}
impl std::error::Error for SegmentFormatError {}

/// A checksum that is not the one written.
fn write_checksum_mismatch(formatter: &mut Formatter<'_>, stored: u64, computed: u64) -> Result {
    write!(
        formatter,
        "damaged: checksum {computed:#018x} where {stored:#018x} is written"
    )
}

/// The first byte of a file or of a table is not the one of its format.
fn write_unknown_version(formatter: &mut Formatter<'_>, found: Option<u8>) -> Result {
    match found {
        Some(version) => write!(formatter, "unknown format {version}"),
        None => formatter.write_str("empty, without its format"),
    }
}

impl Display for CoinPageEncodeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> Result {
        match self {
            CoinPageEncodeError::Amount { outpoint, error } => {
                write!(formatter, "coin {outpoint}: {error}")
            }
            CoinPageEncodeError::ScriptAboveMaxSize {
                outpoint,
                size_bytes,
            } => write!(
                formatter,
                "coin {outpoint}: a script of {size_bytes} bytes, which nobody can spend"
            ),
            CoinPageEncodeError::PageAboveMaxSize { size_bytes } => {
                write!(formatter, "a page of {size_bytes} bytes, too large")
            }
        }
    }
}

impl Display for CoinPageDecodeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> Result {
        match self {
            CoinPageDecodeError::Container(error) => write!(formatter, "{error}"),
            CoinPageDecodeError::Stream(error) => write!(formatter, "{error}"),
            CoinPageDecodeError::EmptyGroup => formatter.write_str("a transaction without a coin"),
            CoinPageDecodeError::UnknownOutputScriptKind { code } => {
                write!(formatter, "unknown script kind {code}")
            }
            CoinPageDecodeError::HeightAboveU32 { height_code } => {
                write!(formatter, "height code {height_code} is above any height")
            }
            CoinPageDecodeError::Script(error) => write!(formatter, "{error}"),
            CoinPageDecodeError::Amount(error) => write!(formatter, "{error}"),
            CoinPageDecodeError::ScriptAboveMaxSize { size_bytes } => {
                write!(formatter, "a script of {size_bytes} bytes, too large")
            }
            CoinPageDecodeError::SharedScriptWithoutTable { entry_number } => write!(
                formatter,
                "script {entry_number} of the table, and no table is given"
            ),
            CoinPageDecodeError::UnknownSharedScript { entry_number } => {
                write!(formatter, "the table has no script {entry_number}")
            }
        }
    }
}

impl Display for DeletionPageError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> Result {
        match self {
            DeletionPageError::PartialKey { size_bytes } => {
                write!(formatter, "{size_bytes} bytes are not whole coin keys")
            }
            DeletionPageError::KeysOutOfOrder { key_position } => {
                write!(formatter, "key {key_position} is not after the one before")
            }
            DeletionPageError::Empty => formatter.write_str("no key"),
        }
    }
}

impl Display for JournalEncodeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> Result {
        match self {
            JournalEncodeError::Amount { outpoint, error } => {
                write!(formatter, "coin {outpoint}: {error}")
            }
            JournalEncodeError::ScriptAboveMaxSize {
                outpoint,
                size_bytes,
            } => write!(
                formatter,
                "coin {outpoint}: a script of {size_bytes} bytes, which nobody can spend"
            ),
        }
    }
}

impl Display for JournalFrameError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> Result {
        match self {
            JournalFrameError::Truncated {
                needed_bytes,
                available_bytes,
            } => write!(
                formatter,
                "a frame ends early: {needed_bytes} bytes needed, {available_bytes} left"
            ),
            JournalFrameError::PayloadSizeOutOfBounds { announced_bytes } => {
                write!(
                    formatter,
                    "a frame of {announced_bytes} bytes is never written"
                )
            }
            JournalFrameError::ChecksumMismatch { stored, computed } => {
                write_checksum_mismatch(formatter, *stored, *computed)
            }
            JournalFrameError::UnknownFrameKind { code } => {
                write!(formatter, "unknown frame kind {code}")
            }
            JournalFrameError::Leb128(error) => write!(formatter, "{error}"),
            JournalFrameError::CountAboveBodyBytes {
                count,
                available_bytes,
            } => write!(
                formatter,
                "a list of {count} entries in {available_bytes} bytes"
            ),
            JournalFrameError::EmptyGroup => formatter.write_str("a transaction without a coin"),
            JournalFrameError::BodyTruncated => formatter.write_str("an entry ends early"),
            JournalFrameError::TrailingBodyBytes { unread_bytes } => {
                write!(formatter, "{unread_bytes} bytes after the last entry")
            }
            JournalFrameError::ValueAboveU32 { value } => {
                write!(
                    formatter,
                    "{value} is above any height and any output index"
                )
            }
            JournalFrameError::Script(error) => write!(formatter, "{error}"),
            JournalFrameError::Amount(error) => write!(formatter, "{error}"),
            JournalFrameError::UnknownScriptKind { code } => {
                write!(formatter, "unknown script kind {code}")
            }
            JournalFrameError::ScriptAboveMaxSize { size_bytes } => {
                write!(formatter, "a script of {size_bytes} bytes, too large")
            }
            JournalFrameError::NoReplacement => {
                formatter.write_str("a merge replaces a segment by none")
            }
            JournalFrameError::LowerBoundAboveKeySize { length_bytes } => write!(
                formatter,
                "a segment starts at a key of {length_bytes} bytes, too long"
            ),
        }
    }
}

impl Display for ManifestError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> Result {
        match self {
            ManifestError::Truncated => formatter.write_str("it ends early"),
            ManifestError::BadMagic => formatter.write_str("not a manifest"),
            ManifestError::BodyAboveBound { announced_bytes } => {
                write!(formatter, "{announced_bytes} bytes, too large")
            }
            ManifestError::ChecksumMismatch { stored, computed } => {
                write_checksum_mismatch(formatter, *stored, *computed)
            }
            ManifestError::TrailingBytes { unread_bytes } => {
                write!(formatter, "{unread_bytes} bytes after its checksum")
            }
            ManifestError::UnknownVersion { found } => {
                write_unknown_version(formatter, Some(*found))
            }
            ManifestError::Leb128(error) => write!(formatter, "{error}"),
            ManifestError::CountAboveBodyBytes {
                count,
                available_bytes,
            } => write!(
                formatter,
                "a list of {count} entries in {available_bytes} bytes"
            ),
            ManifestError::LowerBoundLengthOutOfBounds {
                segment_position,
                length_bytes,
            } => write!(
                formatter,
                "segment {segment_position} starts at a key of {length_bytes} bytes"
            ),
            ManifestError::NoSegment => formatter.write_str("it names no segment"),
            ManifestError::MergeCursorAboveKeySize { length_bytes } => write!(
                formatter,
                "the merges stand at a key of {length_bytes} bytes, too long"
            ),
            ManifestError::LowerBoundsOutOfOrder { segment_position } => write!(
                formatter,
                "segment {segment_position} does not start after the one before"
            ),
            ManifestError::MergedThroughCountMismatch {
                segment_count,
                merged_through_count,
            } => write!(
                formatter,
                "the merges of {merged_through_count} segments, and {segment_count} segments"
            ),
            ManifestError::RunsOutOfOrder { run_position } => {
                write!(
                    formatter,
                    "run {run_position} is not older than the one before"
                )
            }
            ManifestError::FileNumberOutOfRange { file_number } => write!(
                formatter,
                "file number {file_number} is used twice, or was never given"
            ),
            ManifestError::TrailingBodyBytes { unread_bytes } => {
                write!(formatter, "{unread_bytes} bytes after its last entry")
            }
        }
    }
}

impl Display for MergeRecordFault {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> Result {
        formatter.write_str(match self {
            MergeRecordFault::UnknownSegment => "the store has no such segment",
            MergeRecordFault::LowerBoundMismatch => {
                "the first new segment does not start where it started"
            }
            MergeRecordFault::BoundsOutOfOrder => "the new segments are out of order",
            MergeRecordFault::NumberInUse => "a new segment has the number of another",
        })
    }
}

impl Display for SegmentFormatError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> Result {
        match self {
            SegmentFormatError::Truncated {
                needed_bytes,
                file_bytes,
            } => write!(
                formatter,
                "a file of {file_bytes} bytes, {needed_bytes} needed"
            ),
            SegmentFormatError::BadMagic => formatter.write_str("not a file of the store"),
            SegmentFormatError::ChecksumMismatch { stored, computed } => {
                write_checksum_mismatch(formatter, *stored, *computed)
            }
            SegmentFormatError::UnknownVersion { found } => {
                write_unknown_version(formatter, *found)
            }
            SegmentFormatError::Leb128(error) => write!(formatter, "{error}"),
            SegmentFormatError::CountAboveDirectoryBytes {
                count,
                available_bytes,
            } => write!(
                formatter,
                "a list of {count} pages in {available_bytes} bytes"
            ),
            SegmentFormatError::SeparatorLengthOutOfBounds {
                page_position,
                length_bytes,
            } => write!(
                formatter,
                "page {page_position} starts at a key of {length_bytes} bytes"
            ),
            SegmentFormatError::SeparatorsOutOfOrder { page_position } => write!(
                formatter,
                "page {page_position} does not start after the one before"
            ),
            SegmentFormatError::RecordSizeOutOfBounds {
                page_position,
                size_bytes,
            } => write!(
                formatter,
                "page {page_position} of {size_bytes} bytes is never written"
            ),
            SegmentFormatError::RecordsDoNotFillTheFile {
                records_end_bytes,
                directory_offset_bytes,
            } => write!(
                formatter,
                "the pages end at byte {records_end_bytes}, their list starts at byte \
                 {directory_offset_bytes}"
            ),
            SegmentFormatError::PaddingNotEmpty { page_position } => {
                write!(formatter, "bytes before page {page_position} are not zeros")
            }
            SegmentFormatError::DirectoryTruncated => {
                formatter.write_str("the list of the pages ends early")
            }
            SegmentFormatError::TrailingDirectoryBytes { unread_bytes } => write!(
                formatter,
                "{unread_bytes} bytes after the list of the pages"
            ),
        }
    }
}

impl Display for ScriptTableError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> Result {
        match self {
            ScriptTableError::Full => write!(formatter, "no more than {} scripts", u32::MAX),
            ScriptTableError::ScriptAboveMaxSize { size_bytes } => {
                write!(formatter, "a script of {size_bytes} bytes, too large")
            }
            ScriptTableError::PayloadSizeMismatch { kind, size_bytes } => {
                write!(
                    formatter,
                    "a script of kind {kind:?} kept in {size_bytes} bytes"
                )
            }
            ScriptTableError::UnknownFormatVersion { found } => {
                write_unknown_version(formatter, *found)
            }
            ScriptTableError::Leb128(error) => write!(formatter, "{error}"),
            ScriptTableError::CountAboveTableBytes {
                count,
                available_bytes,
            } => write!(
                formatter,
                "a list of {count} scripts in {available_bytes} bytes"
            ),
            ScriptTableError::UnknownKind { code } => {
                write!(formatter, "unknown script kind {code}")
            }
            ScriptTableError::Truncated => formatter.write_str("a script ends early"),
            ScriptTableError::TrailingBytes { unread_bytes } => {
                write!(formatter, "{unread_bytes} bytes after the last script")
            }
            ScriptTableError::DuplicateEntry { script_id } => {
                write!(formatter, "script {} is there twice", script_id.0)
            }
            ScriptTableError::BytesAboveStartWidth { size_bytes } => {
                write!(formatter, "{size_bytes} bytes of scripts, above 4 GiB")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use bitcoin2050_compact_encoding::compress_amount;

    use super::*;
    use crate::contract::OutPoint;
    use crate::engine::error::EngineError;
    use crate::engine::segment_format::SegmentNumber;

    /// Whoever reads the message knows the file, the page, and what is wrong with it.
    #[test]
    fn derived_a_damaged_page_is_told_with_its_segment_and_its_sums() {
        let damaged_segment = EngineError::Segment {
            number: SegmentNumber(7),
            error: SegmentFormatError::ChecksumMismatch {
                stored: 1,
                computed: 0xab,
            },
        };
        assert_eq!(
            damaged_segment.to_string(),
            "segment 7: damaged: checksum 0x00000000000000ab where 0x0000000000000001 is written"
        );
        let damaged_page = EngineError::PageContent {
            number: SegmentNumber(7),
            page_position: 3,
            error: CoinPageDecodeError::UnknownSharedScript { entry_number: 12 },
        };
        assert_eq!(
            damaged_page.to_string(),
            "segment 7, page 3: the table has no script 12"
        );
    }

    #[test]
    fn derived_a_coin_not_written_is_told_with_its_outpoint() {
        let outpoint = OutPoint {
            txid: [0; 32],
            output_index: 5,
        };
        let error = compress_amount(u64::MAX).unwrap_err();
        let told = CoinPageEncodeError::Amount { outpoint, error }.to_string();
        assert!(told.starts_with(&format!("coin {outpoint}: ")), "{told}");
        assert!(told.contains(&u64::MAX.to_string()), "{told}");
    }

    /// A file of another program, or cut to nothing, is not told as damage.
    #[test]
    fn neutral_a_file_that_is_not_ours_is_told_as_such() {
        assert_eq!(
            EngineError::Manifest(ManifestError::BadMagic).to_string(),
            "manifest: not a manifest"
        );
        let empty = ScriptTableError::UnknownFormatVersion { found: None };
        assert_eq!(empty.to_string(), "empty, without its format");
        let newer = ScriptTableError::UnknownFormatVersion { found: Some(9) };
        assert_eq!(newer.to_string(), "unknown format 9");
    }
}
