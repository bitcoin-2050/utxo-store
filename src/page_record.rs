// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The envelope of every page: what it holds, its size, and a checksum.
//!
//! ```text
//! version (1) | content kind (1) | compression (1), always 0
//! content size (LEB128) | content size again (LEB128) | content | XXH64 of the content (8, LE)
//! ```
//!
//! A page is stored as it is: compressing it would make a coin slower to read, and gain little on
//! hashes and keys. The compression byte and the second size stay, so that the stores already
//! written still open.
//!
//! A page read back from the disk is hostile: its size is compared with the largest page before
//! anything else, and the checksum must match.

use std::fmt;
use std::hash::Hasher;

use bitcoin2050_compact_encoding::{Leb128Error, leb128_size_bytes, read_leb128, write_leb128};
use bitcoin2050_primitives::ByteReader;
use twox_hash::XxHash64;

use crate::coin_page::MAX_COIN_PAGE_SIZE_BYTES;
use crate::sizes::size_as_u64;

/// First byte of a page record.
pub(crate) const RECORD_FORMAT_VERSION: u8 = 1;
/// The compression byte of a page stored as it is: the only one.
const NOT_COMPRESSED: u8 = 0;
/// Seed of the XXH64 checksum.
const CHECKSUM_SEED: u64 = 0;
/// Bytes of the checksum.
const CHECKSUM_SIZE_BYTES: usize = 8;
/// Bytes of the version, of the content kind and of the compression.
const CODES_SIZE_BYTES: usize = 3;
/// Bytes of the size of the largest page: three groups of seven bits hold it.
const MAX_CONTENT_SIZE_FIELD_BYTES: usize = 3;
const _: () = assert!(
    MAX_COIN_PAGE_SIZE_BYTES < 1 << (7 * MAX_CONTENT_SIZE_FIELD_BYTES),
    "the size of a page fits its field"
);
/// The most the codes, the two sizes and the checksum add around a page.
pub(crate) const MAX_PAGE_ENVELOPE_SIZE_BYTES: usize =
    CODES_SIZE_BYTES + 2 * MAX_CONTENT_SIZE_FIELD_BYTES + CHECKSUM_SIZE_BYTES;

/// The size of the record of a page of `content_size_bytes`.
pub(crate) fn record_size_bytes(content_size_bytes: usize) -> usize {
    let size_field_bytes = leb128_size_bytes(size_as_u64(content_size_bytes));
    CODES_SIZE_BYTES + 2 * size_field_bytes + content_size_bytes + CHECKSUM_SIZE_BYTES
}

/// What a page holds. The discriminant is the stored code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ContentKind {
    /// Coins.
    CoinPage = 2,
    /// The deletion markers of a sorted run: coin keys in increasing order.
    DeletionPage = 4,
}

impl ContentKind {
    fn from_code(code: u8) -> Option<ContentKind> {
        match code {
            2 => Some(ContentKind::CoinPage),
            4 => Some(ContentKind::DeletionPage),
            _ => None,
        }
    }
}

/// Why the envelope of a page was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordError {
    /// The record ends before a field.
    Truncated {
        /// Bytes the field needs.
        needed_bytes: usize,
        /// Bytes left.
        available_bytes: usize,
    },
    /// The first byte is not that of a page record.
    UnknownRecordVersion {
        /// The byte found.
        found: u8,
    },
    /// The content kind code is unknown.
    UnknownContentKind {
        /// The code found.
        code: u8,
    },
    /// The page says it is compressed: this store writes none.
    UnknownCompression {
        /// The code found.
        code: u8,
    },
    /// A size field is malformed.
    SizeField(Leb128Error),
    /// The announced content is larger than any page.
    ContentSizeAboveBound {
        /// The size announced.
        announced_bytes: u64,
        /// The largest page.
        bound_bytes: usize,
    },
    /// The two sizes of the content differ.
    SizeMismatch {
        /// The first.
        content_bytes: usize,
        /// The second.
        payload_bytes: usize,
    },
    /// Bytes follow the checksum.
    TrailingBytes {
        /// Bytes after the checksum.
        unread_bytes: usize,
    },
    /// The checksum of the content does not match: the page is damaged.
    ChecksumMismatch {
        /// The checksum stored.
        stored: u64,
        /// The checksum of the content read.
        computed: u64,
    },
    /// The page holds another kind of content than the one looked for.
    UnexpectedContent {
        /// What it holds.
        kind: ContentKind,
    },
}

impl fmt::Display for RecordError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecordError::Truncated {
                needed_bytes,
                available_bytes,
            } => write!(
                formatter,
                "the page record ends early: {needed_bytes} bytes needed, {available_bytes} left"
            ),
            RecordError::UnknownRecordVersion { found } => {
                write!(formatter, "not a page record: its first byte is {found}")
            }
            RecordError::UnknownContentKind { code } => {
                write!(formatter, "unknown page content {code}")
            }
            RecordError::UnknownCompression { code } => {
                write!(formatter, "unknown page compression {code}")
            }
            RecordError::SizeField(error) => write!(formatter, "size of the page: {error}"),
            RecordError::ContentSizeAboveBound {
                announced_bytes,
                bound_bytes,
            } => write!(
                formatter,
                "a page of {announced_bytes} bytes, larger than the largest ({bound_bytes})"
            ),
            RecordError::SizeMismatch {
                content_bytes,
                payload_bytes,
            } => write!(
                formatter,
                "a page of {content_bytes} bytes and of {payload_bytes} bytes at once"
            ),
            RecordError::TrailingBytes { unread_bytes } => {
                write!(
                    formatter,
                    "{unread_bytes} bytes after the checksum of the page"
                )
            }
            RecordError::ChecksumMismatch { stored, computed } => write!(
                formatter,
                "damaged page: checksum {computed:#018x} where {stored:#018x} is written"
            ),
            RecordError::UnexpectedContent { kind } => {
                let found = match kind {
                    ContentKind::CoinPage => "coins",
                    ContentKind::DeletionPage => "deletions",
                };
                write!(
                    formatter,
                    "the page holds {found}, which is not what is read here"
                )
            }
        }
    }
}

impl std::error::Error for RecordError {}

/// The XXH64 checksum of `content`.
#[must_use]
pub fn content_checksum(content: &[u8]) -> u64 {
    XxHash64::oneshot(CHECKSUM_SEED, content)
}

/// The XXH64 checksum of content given piece by piece: equal to [`content_checksum`] of the
/// whole content, without holding it whole.
#[derive(Clone)]
pub(crate) struct StreamedChecksum(XxHash64);

impl StreamedChecksum {
    /// The checksum of no content yet.
    pub(crate) fn new() -> StreamedChecksum {
        StreamedChecksum(XxHash64::with_seed(CHECKSUM_SEED))
    }

    /// Adds the next piece of the content.
    pub(crate) fn add(&mut self, piece: &[u8]) {
        self.0.write(piece);
    }

    /// The checksum of the pieces added so far.
    pub(crate) fn value(&self) -> u64 {
        self.0.finish()
    }
}

/// The record of a page.
///
/// # Errors
///
/// [`RecordError::ContentSizeAboveBound`] when the content is larger than any page: the reader
/// would refuse the record, so it is never written.
#[cfg(any(test, feature = "test-support"))]
pub fn seal_record(kind: ContentKind, content: &[u8]) -> Result<Vec<u8>, RecordError> {
    let mut record = Vec::with_capacity(content.len() + MAX_PAGE_ENVELOPE_SIZE_BYTES);
    append_record(kind, content, &mut record)?;
    Ok(record)
}

/// Adds the record of a page of `kind` that holds `content` to `output`, left as it was if the page is
/// refused.
///
/// # Errors
///
/// [`RecordError::ContentSizeAboveBound`] when the content is larger than any page: the reader
/// would refuse the record, so it is never written.
pub(crate) fn append_record(
    kind: ContentKind,
    content: &[u8],
    output: &mut Vec<u8>,
) -> Result<(), RecordError> {
    let content_size = size_as_u64(content.len());
    check_content_size(content_size)?;
    output.extend_from_slice(&[RECORD_FORMAT_VERSION, kind as u8, NOT_COMPRESSED]);
    write_leb128(output, content_size);
    write_leb128(output, content_size);
    output.extend_from_slice(content);
    output.extend_from_slice(&content_checksum(content).to_le_bytes());
    Ok(())
}

/// The content of a page of `expected_kind`, borrowed from its record, its checksum checked.
///
/// # Errors
///
/// Any [`RecordError`].
pub fn open_record(record: &[u8], expected_kind: ContentKind) -> Result<&[u8], RecordError> {
    let mut reader = ByteReader::new(record);
    let kind = read_kind(&mut reader)?;
    let content = read_content(&mut reader)?;
    let checksum_bytes = reader
        .read_array::<CHECKSUM_SIZE_BYTES>()
        .map_err(|_| truncated(CHECKSUM_SIZE_BYTES, &reader))?;
    let unread_bytes = reader.unread_byte_count();
    if unread_bytes != 0 {
        return Err(RecordError::TrailingBytes { unread_bytes });
    }
    if kind != expected_kind {
        return Err(RecordError::UnexpectedContent { kind });
    }
    let stored = u64::from_le_bytes(checksum_bytes);
    let computed = content_checksum(content);
    if computed != stored {
        return Err(RecordError::ChecksumMismatch { stored, computed });
    }
    Ok(content)
}

fn truncated(needed_bytes: usize, reader: &ByteReader<'_>) -> RecordError {
    RecordError::Truncated {
        needed_bytes,
        available_bytes: reader.unread_byte_count(),
    }
}

fn read_code(reader: &mut ByteReader<'_>) -> Result<u8, RecordError> {
    reader.read_u8().map_err(|_| truncated(1, reader))
}

/// The three codes that start a record.
fn read_kind(reader: &mut ByteReader<'_>) -> Result<ContentKind, RecordError> {
    let version = read_code(reader)?;
    if version != RECORD_FORMAT_VERSION {
        return Err(RecordError::UnknownRecordVersion { found: version });
    }
    let kind_code = read_code(reader)?;
    let kind = ContentKind::from_code(kind_code)
        .ok_or(RecordError::UnknownContentKind { code: kind_code })?;
    let compression_code = read_code(reader)?;
    if compression_code != NOT_COMPRESSED {
        return Err(RecordError::UnknownCompression {
            code: compression_code,
        });
    }
    Ok(kind)
}

/// The two sizes and the content, when the record is long enough for it and the checksum.
fn read_content<'record>(reader: &mut ByteReader<'record>) -> Result<&'record [u8], RecordError> {
    let announced_bytes = read_leb128(reader).map_err(RecordError::SizeField)?;
    let content_bytes = check_content_size(announced_bytes)?;
    let announced_payload_bytes = read_leb128(reader).map_err(RecordError::SizeField)?;
    let payload_bytes = usize::try_from(announced_payload_bytes).unwrap_or(usize::MAX);
    let needed_bytes = payload_bytes.saturating_add(CHECKSUM_SIZE_BYTES);
    if needed_bytes > reader.unread_byte_count() {
        return Err(truncated(needed_bytes, reader));
    }
    if payload_bytes != content_bytes {
        return Err(RecordError::SizeMismatch {
            content_bytes,
            payload_bytes,
        });
    }
    reader
        .read_bytes(payload_bytes)
        .map_err(|_| truncated(payload_bytes, reader))
}

/// The size announced, when a page can have it.
fn check_content_size(announced_bytes: u64) -> Result<usize, RecordError> {
    let above_bound = RecordError::ContentSizeAboveBound {
        announced_bytes,
        bound_bytes: MAX_COIN_PAGE_SIZE_BYTES,
    };
    let content_size_bytes = usize::try_from(announced_bytes).map_err(|_| above_bound)?;
    if content_size_bytes > MAX_COIN_PAGE_SIZE_BYTES {
        return Err(above_bound);
    }
    Ok(content_size_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTENT: &[u8] = b"some content";

    fn record() -> Vec<u8> {
        seal_record(ContentKind::CoinPage, CONTENT).unwrap()
    }

    fn open(record: &[u8]) -> Result<&[u8], RecordError> {
        open_record(record, ContentKind::CoinPage)
    }

    #[test]
    fn passing_a_page_reads_back_from_its_record() {
        assert_eq!(open(&record()), Ok(CONTENT));
    }

    #[test]
    fn inverse_each_kind_opens_as_itself_only() {
        for (kind, other_kind) in [
            (ContentKind::CoinPage, ContentKind::DeletionPage),
            (ContentKind::DeletionPage, ContentKind::CoinPage),
        ] {
            let sealed = seal_record(kind, CONTENT).unwrap();
            assert_eq!(open_record(&sealed, kind), Ok(CONTENT));
            assert_eq!(
                open_record(&sealed, other_kind),
                Err(RecordError::UnexpectedContent { kind })
            );
        }
    }

    #[test]
    fn breaking_a_flipped_checksum_is_refused_with_both_values() {
        let mut damaged = record();
        *damaged.last_mut().unwrap() ^= 0x01;
        assert_eq!(
            open(&damaged),
            Err(RecordError::ChecksumMismatch {
                stored: content_checksum(CONTENT) ^ (1 << 56),
                computed: content_checksum(CONTENT),
            })
        );
    }

    #[test]
    fn breaking_a_flipped_content_byte_is_refused_by_the_checksum() {
        let mut damaged = record();
        // After three codes and two sizes of one byte.
        damaged[5] ^= 0x20;
        let mut damaged_content = CONTENT.to_vec();
        damaged_content[0] ^= 0x20;
        assert_eq!(
            open(&damaged),
            Err(RecordError::ChecksumMismatch {
                stored: content_checksum(CONTENT),
                computed: content_checksum(&damaged_content),
            })
        );
    }

    #[test]
    fn breaking_a_record_one_byte_short_or_long_is_refused() {
        let sealed = record();
        assert_eq!(
            open(&sealed[..sealed.len() - 1]),
            Err(RecordError::Truncated {
                needed_bytes: CONTENT.len() + CHECKSUM_SIZE_BYTES,
                available_bytes: CONTENT.len() + CHECKSUM_SIZE_BYTES - 1,
            })
        );
        let mut padded = sealed;
        padded.push(0);
        assert_eq!(
            open(&padded),
            Err(RecordError::TrailingBytes { unread_bytes: 1 })
        );
    }

    #[test]
    fn breaking_two_sizes_that_differ_are_refused() {
        let mut changed = record();
        // The first size: the content's, one byte less than what follows.
        changed[3] -= 1;
        assert_eq!(
            open(&changed),
            Err(RecordError::SizeMismatch {
                content_bytes: CONTENT.len() - 1,
                payload_bytes: CONTENT.len(),
            })
        );
    }

    #[test]
    fn breaking_a_page_above_the_bound_is_neither_written_nor_read() {
        let oversized = vec![0; MAX_COIN_PAGE_SIZE_BYTES + 1];
        let refusal = RecordError::ContentSizeAboveBound {
            announced_bytes: size_as_u64(oversized.len()),
            bound_bytes: MAX_COIN_PAGE_SIZE_BYTES,
        };
        assert_eq!(seal_record(ContentKind::CoinPage, &oversized), Err(refusal));

        let mut forged = vec![RECORD_FORMAT_VERSION, ContentKind::CoinPage as u8, 0];
        write_leb128(&mut forged, size_as_u64(oversized.len()));
        write_leb128(&mut forged, 0);
        forged.extend([0; CHECKSUM_SIZE_BYTES]);
        assert_eq!(open(&forged), Err(refusal));
    }

    #[test]
    fn breaking_unknown_codes_are_refused_with_the_code() {
        let with_byte = |position: usize, value: u8| {
            let mut changed = record();
            changed[position] = value;
            open(&changed).map(<[u8]>::to_vec)
        };
        assert_eq!(
            with_byte(0, 9),
            Err(RecordError::UnknownRecordVersion { found: 9 })
        );
        assert_eq!(
            with_byte(1, 3),
            Err(RecordError::UnknownContentKind { code: 3 })
        );
        assert_eq!(
            with_byte(2, 1),
            Err(RecordError::UnknownCompression { code: 1 })
        );
    }

    #[test]
    fn neutral_an_empty_page_is_a_page() {
        let sealed = seal_record(ContentKind::DeletionPage, b"").unwrap();
        assert_eq!(
            open_record(&sealed, ContentKind::DeletionPage),
            Ok(&b""[..])
        );
    }

    #[test]
    fn derived_a_record_costs_its_envelope_only() {
        // Three codes, two sizes of one byte, the checksum.
        assert_eq!(record().len(), CONTENT.len() + 3 + 2 + 8);
        let largest = vec![0; MAX_COIN_PAGE_SIZE_BYTES];
        let sealed = seal_record(ContentKind::CoinPage, &largest).unwrap();
        assert_eq!(sealed.len(), largest.len() + MAX_PAGE_ENVELOPE_SIZE_BYTES);
    }

    /// XXH64 of no byte with seed 0, a known value of its specification.
    #[test]
    fn derived_the_checksum_is_xxh64_whole_or_piece_by_piece() {
        assert_eq!(content_checksum(b""), 0xef46_db37_51d8_e999);
        let mut streamed = StreamedChecksum::new();
        for piece in CONTENT.chunks(5) {
            streamed.add(piece);
        }
        assert_eq!(streamed.value(), content_checksum(CONTENT));
    }
}
