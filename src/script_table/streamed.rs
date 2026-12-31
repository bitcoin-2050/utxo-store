// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! An encoded table read from a source piece by piece.
//!
//! The table's file is about 200 MB on mainnet. Opening the store holds the table and a window
//! of the file, refilled before each entry, never the whole file beside the table.

use std::io::{self, Read};

use bitcoin2050_compact_encoding::{MAX_LEB128_SIZE_BYTES, read_leb128};
use bitcoin2050_primitives::ByteReader;
use bitcoin2050_primitives::constants::MAX_SCRIPT_SIZE_BYTES;

use super::{SCRIPT_TABLE_FORMAT_VERSION, ScriptId, ScriptTable, ScriptTableError, read_entry};
use crate::sizes::size_as_u64;

/// Bytes of the encoded table fetched from the source at a time, 1 MiB: the mainnet's
/// table is read in some two hundred reads.
const READ_WINDOW_BYTES: usize = 1 << 20;
/// The most bytes the table's head takes: its format byte and its LEB128 entry count.
const MAX_HEAD_BYTES: usize = 1 + MAX_LEB128_SIZE_BYTES;
/// The most bytes one encoded entry takes: its kind byte, a LEB128 length, and a script of
/// `MAX_SCRIPT_SIZE_BYTES`. A window that holds this many unread bytes, or all that are
/// left, decodes an entry exactly as the whole table would.
const MAX_ENCODED_ENTRY_BYTES: usize = 1 + MAX_LEB128_SIZE_BYTES + MAX_SCRIPT_SIZE_BYTES;
const _: () = assert!(
    MAX_ENCODED_ENTRY_BYTES <= READ_WINDOW_BYTES,
    "the window holds a whole entry"
);

/// Why a table could not be read from a source.
#[derive(Debug)]
pub(crate) enum TableReadError {
    /// The encoded table is refused.
    Table(ScriptTableError),
    /// The source failed, or ended before the size it announced.
    Source(io::Error),
}

impl From<ScriptTableError> for TableReadError {
    fn from(error: ScriptTableError) -> Self {
        TableReadError::Table(error)
    }
}

/// The unread bytes of an encoded table: a window of them in memory, the rest still in
/// the source.
struct WindowedSource<'source, Source> {
    source: &'source mut Source,
    window: Vec<u8>,
    /// The first unread byte of the window.
    read_position: usize,
    /// Bytes of the encoded table still in the source.
    unfetched_bytes: u64,
}

impl<'source, Source: Read> WindowedSource<'source, Source> {
    /// The encoded table of `encoded_size_bytes` bytes at the start of `source`.
    fn new(source: &'source mut Source, encoded_size_bytes: u64) -> Self {
        WindowedSource {
            source,
            window: Vec::new(),
            read_position: 0,
            unfetched_bytes: encoded_size_bytes,
        }
    }

    /// The unread bytes of the window.
    fn unread_window(&self) -> &[u8] {
        self.window.get(self.read_position..).unwrap_or_default()
    }

    /// The bytes not read yet, in the window and in the source.
    fn unread_byte_count(&self) -> u64 {
        let unread_in_window = size_as_u64(self.unread_window().len());
        unread_in_window.saturating_add(self.unfetched_bytes)
    }

    /// Marks `count` bytes of the window as read.
    fn consume(&mut self, count: usize) {
        let next_position = self.read_position.saturating_add(count);
        self.read_position = next_position.min(self.window.len());
    }

    /// Makes the window hold `wanted_bytes` unread bytes, or all that are left: the read
    /// bytes are dropped, the unread ones moved to the front, and the window filled from
    /// the source up to `READ_WINDOW_BYTES`.
    fn fill_to_hold(&mut self, wanted_bytes: usize) -> io::Result<()> {
        let holds_enough = self.unread_window().len() >= wanted_bytes;
        if holds_enough || self.unfetched_bytes == 0 {
            return Ok(());
        }
        self.window.drain(..self.read_position);
        self.read_position = 0;
        let room_bytes = READ_WINDOW_BYTES.saturating_sub(self.window.len());
        let unfetched = usize::try_from(self.unfetched_bytes).unwrap_or(usize::MAX);
        let fetched_bytes = unfetched.min(room_bytes);
        let filled_from = self.window.len();
        self.window
            .resize(filled_from.saturating_add(fetched_bytes), 0);
        let fetched_part = self.window.get_mut(filled_from..).unwrap_or_default();
        self.source.read_exact(fetched_part)?;
        let fetched_as_u64 = size_as_u64(fetched_bytes);
        self.unfetched_bytes = self.unfetched_bytes.saturating_sub(fetched_as_u64);
        Ok(())
    }
}

/// What the table's head announces, checked against the bytes after it.
struct TableHead {
    entry_count: usize,
    /// Each entry takes one byte of kind at least: the scripts' bytes are at most the
    /// rest.
    script_bytes_at_most: usize,
}

/// Reads the encoded table of `encoded_size_bytes` bytes at the start of `source`, as
/// hostile data, a window at a time: the same table, and the same refusals, as
/// [`ScriptTable::decode`] of the whole encoded table.
pub(crate) fn read_table<Source: Read>(
    source: &mut Source,
    encoded_size_bytes: u64,
) -> Result<ScriptTable, TableReadError> {
    let mut windowed = WindowedSource::new(source, encoded_size_bytes);
    let head = read_head(&mut windowed)?;
    let mut table = ScriptTable::with_capacity(head.entry_count, head.script_bytes_at_most);
    for _ in 0..head.entry_count {
        read_next_entry(&mut windowed, &mut table)?;
    }
    let unread_bytes = usize::try_from(windowed.unread_byte_count()).unwrap_or(usize::MAX);
    if unread_bytes != 0 {
        return Err(ScriptTableError::TrailingBytes { unread_bytes }.into());
    }
    Ok(table)
}

/// Reads the format byte and the entry count, refused when the count is larger than the
/// bytes that follow.
fn read_head<Source: Read>(
    windowed: &mut WindowedSource<'_, Source>,
) -> Result<TableHead, TableReadError> {
    windowed
        .fill_to_hold(MAX_HEAD_BYTES)
        .map_err(TableReadError::Source)?;
    let window = windowed.unread_window();
    let mut reader = ByteReader::new(window);
    let version = reader
        .read_u8()
        .map_err(|_| ScriptTableError::UnknownFormatVersion { found: None })?;
    if version != SCRIPT_TABLE_FORMAT_VERSION {
        let found = Some(version);
        return Err(ScriptTableError::UnknownFormatVersion { found }.into());
    }
    let count = read_leb128(&mut reader).map_err(ScriptTableError::Leb128)?;
    let head_bytes = window.len().saturating_sub(reader.unread_byte_count());
    windowed.consume(head_bytes);
    let available_bytes = usize::try_from(windowed.unread_byte_count()).unwrap_or(usize::MAX);
    if count > size_as_u64(available_bytes) {
        return Err(ScriptTableError::CountAboveTableBytes {
            count,
            available_bytes,
        }
        .into());
    }
    let entry_count = usize::try_from(count).unwrap_or(available_bytes);
    Ok(TableHead {
        entry_count,
        script_bytes_at_most: available_bytes.saturating_sub(entry_count),
    })
}

/// Reads the next entry into `table`; a script the table already holds is refused, as a
/// table this module writes never holds one twice.
fn read_next_entry<Source: Read>(
    windowed: &mut WindowedSource<'_, Source>,
    table: &mut ScriptTable,
) -> Result<(), TableReadError> {
    windowed
        .fill_to_hold(MAX_ENCODED_ENTRY_BYTES)
        .map_err(TableReadError::Source)?;
    let window = windowed.unread_window();
    let mut reader = ByteReader::new(window);
    let (kind, stored_bytes) = read_entry(&mut reader)?;
    let entry_bytes = window.len().saturating_sub(reader.unread_byte_count());
    let expected_id = ScriptId(u32::try_from(table.len()).map_err(|_| ScriptTableError::Full)?);
    let script_id = table.push(kind, stored_bytes)?;
    if script_id != expected_id {
        return Err(ScriptTableError::DuplicateEntry {
            script_id: expected_id,
        }
        .into());
    }
    windowed.consume(entry_bytes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use bitcoin2050_compact_encoding::OutputScriptKind;
    use bitcoin2050_compact_encoding::leb128_size_bytes;

    use super::*;

    /// Entries enough that the encoded table spans several windows.
    const SPANNING_ENTRY_COUNT: u32 = 100_000;
    /// One verbatim script of the largest size every so many entries, so that some
    /// straddle the end of a window.
    const LARGE_SCRIPT_PERIOD: u32 = 1_000;

    /// A source that gives at most one byte per read, as a slow file may.
    struct OneByteAtATime<'bytes>(&'bytes [u8]);

    impl Read for OneByteAtATime<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let (Some(first_byte), Some(slot)) = (self.0.first(), buffer.first_mut()) else {
                return Ok(0);
            };
            *slot = *first_byte;
            self.0 = self.0.get(1..).unwrap_or_default();
            Ok(1)
        }
    }

    /// A table larger than a window: P2WPKH entries numbered in their first bytes, and
    /// verbatim scripts of `MAX_SCRIPT_SIZE_BYTES` among them.
    fn spanning_table() -> ScriptTable {
        let mut table = ScriptTable::new();
        for number in 0..SPANNING_ENTRY_COUNT {
            let number_bytes = number.to_le_bytes();
            if number % LARGE_SCRIPT_PERIOD == 0 {
                let mut script = vec![0x6a; MAX_SCRIPT_SIZE_BYTES];
                script[..4].copy_from_slice(&number_bytes);
                table.push(OutputScriptKind::Verbatim, &script).unwrap();
                continue;
            }
            let mut program = [0_u8; 20];
            program[..4].copy_from_slice(&number_bytes);
            table
                .push(OutputScriptKind::PayToWitnessPublicKeyHash, &program)
                .unwrap();
        }
        table
    }

    fn assert_same_entries(read: &ScriptTable, expected: &ScriptTable) {
        assert_eq!(read.len(), expected.len());
        for position in 0..u32::try_from(expected.len()).unwrap() {
            let script_id = ScriptId(position);
            assert_eq!(
                read.entry(script_id),
                expected.entry(script_id),
                "{position}"
            );
        }
    }

    /// A table larger than a window, some of its entries across the end of one, is read
    /// whole from a source.
    #[test]
    fn passing_a_table_spanning_several_windows_is_read_whole() {
        let table = spanning_table();
        let encoded = table.encode();
        assert!(encoded.len() > 2 * READ_WINDOW_BYTES, "{}", encoded.len());

        let mut source = encoded.as_slice();
        let read = read_table(&mut source, size_as_u64(encoded.len())).unwrap();

        assert_same_entries(&read, &table);
    }

    /// A source that ends before the size it announced is the source's failure; a table
    /// that ends inside an entry, within the size announced, is the table's refusal.
    #[test]
    fn breaking_a_source_shorter_than_announced_differs_from_a_truncated_table() {
        let encoded = spanning_table().encode();
        let announced_bytes = size_as_u64(encoded.len()) + 1;
        let truncated = &encoded[..encoded.len() - 1];

        let mut short_source = encoded.as_slice();
        let short_read = read_table(&mut short_source, announced_bytes);
        let mut truncated_source = truncated;
        let truncated_read = read_table(&mut truncated_source, size_as_u64(truncated.len()));

        let Err(TableReadError::Source(source_error)) = short_read else {
            panic!("{short_read:?}");
        };
        assert_eq!(source_error.kind(), io::ErrorKind::UnexpectedEof);
        let Err(TableReadError::Table(table_error)) = truncated_read else {
            panic!("{truncated_read:?}");
        };
        assert_eq!(table_error, ScriptTableError::Truncated);
    }

    /// A source that gives one byte per read yields the same table, and the same refusal
    /// of trailing bytes, as one that gives all its bytes at once.
    #[test]
    fn neutral_a_source_giving_one_byte_per_read_yields_the_same_table() {
        let table = spanning_table();
        let mut encoded = table.encode();

        let mut slow_source = OneByteAtATime(&encoded);
        let read = read_table(&mut slow_source, size_as_u64(encoded.len())).unwrap();
        encoded.push(0);
        let mut trailing_source = OneByteAtATime(&encoded);
        let trailing = read_table(&mut trailing_source, size_as_u64(encoded.len()));

        assert_same_entries(&read, &table);
        let Err(TableReadError::Table(table_error)) = trailing else {
            panic!("{trailing:?}");
        };
        assert_eq!(
            table_error,
            ScriptTableError::TrailingBytes { unread_bytes: 1 }
        );
    }

    /// A table read from a source encodes back to the very bytes it was read from.
    #[test]
    fn inverse_a_table_read_from_a_source_encodes_to_its_bytes() {
        let encoded = spanning_table().encode();

        let mut source = encoded.as_slice();
        let read = read_table(&mut source, size_as_u64(encoded.len())).unwrap();

        assert_eq!(read.encode(), encoded);
    }

    /// The bounds of the window come from the formats: a head of a format byte and the
    /// longest LEB128, an entry of a kind byte, the longest LEB128 and the largest script
    /// (that the window holds one is checked when the crate compiles).
    #[test]
    fn derived_the_window_holds_the_longest_head_and_the_longest_entry() {
        let longest_leb128_bytes = leb128_size_bytes(u64::MAX);

        assert_eq!(MAX_LEB128_SIZE_BYTES, longest_leb128_bytes);
        assert_eq!(MAX_HEAD_BYTES, 1 + longest_leb128_bytes);
        assert_eq!(
            MAX_ENCODED_ENTRY_BYTES,
            1 + longest_leb128_bytes + MAX_SCRIPT_SIZE_BYTES
        );
    }
}
