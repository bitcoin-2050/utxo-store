// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The script table's file: a magic, the encoded table, and the checksum of the encoded
//! table, all masked by the engine's key.
//!
//! The file is written and read a chunk at a time: whole, its 200 MB on mainnet would be held in
//! memory beside the table.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;

use crate::engine::error::{EngineError, io_error};
use crate::engine::fault::{FaultPlan, WriteStep};
use crate::engine::files::{UnsyncedFile, table_file_name};
use crate::engine::obfuscation::{ObfuscatedReader, ObfuscationKey};
use crate::held_files;
use crate::page_record::StreamedChecksum;
use crate::script_table::{ScriptTable, TableReadError, read_table};
use crate::sizes::size_as_u64;

/// The first eight bytes of a script table file.
const TABLE_MAGIC: [u8; 8] = *b"P10TABL1";
const TABLE_CHECKSUM_SIZE_BYTES: usize = 8;
/// The largest table file the engine reads: a storage choice, the 32-bit offsets of
/// the table's entries.
const MAX_TABLE_FILE_BYTES: u64 = 1 << 32;
/// What an unreadable table file is reported as.
const READING_TABLE: &str = "reading table";

/// Writes the script table as file `number`, synced. Returns its size.
pub(crate) fn write_table_file(
    directory: &Path,
    number: u64,
    table: &ScriptTable,
    faults: &FaultPlan,
    obfuscation: ObfuscationKey,
) -> Result<u64, EngineError> {
    let (written, size_bytes) =
        write_unsynced_table_file(directory, number, table, faults, obfuscation)?;
    written.sync()?;
    Ok(size_bytes)
}

/// The same, but for the sync, which is left to the caller. Returns the file and its size.
pub(crate) fn write_unsynced_table_file(
    directory: &Path,
    number: u64,
    table: &ScriptTable,
    faults: &FaultPlan,
    obfuscation: ObfuscationKey,
) -> Result<(UnsyncedFile, u64), EngineError> {
    faults.check(WriteStep::TableWrite)?;
    let path = directory.join(table_file_name(number));
    let file = File::create_new(&path).map_err(io_error("creating table", &path))?;
    let mut output = MaskedChunkWriter::new(file, obfuscation);
    let writing_failed = io_error("writing table", &path);
    output.append(&TABLE_MAGIC).map_err(&writing_failed)?;
    let mut checksum = StreamedChecksum::new();
    table
        .encode_pieces(|piece| {
            checksum.add(piece);
            output.append(piece)
        })
        .map_err(&writing_failed)?;
    output
        .append(&checksum.value().to_le_bytes())
        .map_err(&writing_failed)?;
    let (written_file, size_bytes) = output.finish().map_err(&writing_failed)?;
    let unsynced = UnsyncedFile::new(written_file, path.clone(), "syncing table");
    Ok((unsynced, size_bytes))
}

/// The bytes a table file is written by, at most, masked then handed to the file: the
/// window it is read by (`script_table/streamed.rs`, 1 MiB).
const WRITE_CHUNK_BYTES: usize = 1 << 20;

/// Writes a file a chunk at a time, each chunk masked by the key at its offset in the file.
struct MaskedChunkWriter {
    file: File,
    obfuscation: ObfuscationKey,
    chunk: Vec<u8>,
    written_bytes: u64,
}

impl MaskedChunkWriter {
    fn new(file: File, obfuscation: ObfuscationKey) -> MaskedChunkWriter {
        MaskedChunkWriter {
            file,
            obfuscation,
            chunk: Vec::with_capacity(WRITE_CHUNK_BYTES),
            written_bytes: 0,
        }
    }

    /// Adds `piece` to the file, writing every chunk it fills.
    fn append(&mut self, mut piece: &[u8]) -> io::Result<()> {
        while !piece.is_empty() {
            let room_bytes = WRITE_CHUNK_BYTES - self.chunk.len();
            let (taken, rest) = piece.split_at(room_bytes.min(piece.len()));
            self.chunk.extend_from_slice(taken);
            piece = rest;
            if self.chunk.len() == WRITE_CHUNK_BYTES {
                self.write_chunk()?;
            }
        }
        Ok(())
    }

    /// Masks the chunk at its offset in the file, writes it, and empties it.
    fn write_chunk(&mut self) -> io::Result<()> {
        self.obfuscation.apply(&mut self.chunk, self.written_bytes);
        self.file.write_all(&self.chunk)?;
        self.written_bytes += size_as_u64(self.chunk.len());
        self.chunk.clear();
        Ok(())
    }

    /// Writes the last chunk, and returns the file, not yet synced, and its size.
    fn finish(mut self) -> io::Result<(File, u64)> {
        self.write_chunk()?;
        Ok((self.file, self.written_bytes))
    }
}

/// Reads table file `number`, as hostile data, a window at a time; returns the table and
/// the file's size.
pub(crate) fn read_table_file(
    directory: &Path,
    number: u64,
    obfuscation: ObfuscationKey,
) -> Result<(ScriptTable, u64), EngineError> {
    let path = directory.join(table_file_name(number));
    let size_bytes = fs::metadata(&path)
        .map_err(io_error("reading table size", &path))?
        .len();
    if size_bytes > MAX_TABLE_FILE_BYTES {
        let description = format!("{size_bytes} bytes, above the bound of {MAX_TABLE_FILE_BYTES}");
        return Err(EngineError::TableFile { description });
    }
    let file = held_files::open(&path).map_err(io_error("opening table", &path))?;
    let mut unmasked = ObfuscatedReader::new(file, obfuscation);
    let encoded_size_bytes = read_magic(&mut unmasked, size_bytes, &path)?;
    let table = read_checksummed_table(&mut unmasked, encoded_size_bytes, &path)?;
    Ok((table, size_bytes))
}

/// The refusal of a damaged table file.
fn damaged(what: &str) -> EngineError {
    EngineError::TableFile {
        description: what.to_string(),
    }
}

/// Reads the magic of a file of `size_bytes`, and returns the size of the encoded table
/// that follows it, before the checksum.
fn read_magic(unmasked: &mut impl Read, size_bytes: u64, path: &Path) -> Result<u64, EngineError> {
    let magic_bytes = size_as_u64(TABLE_MAGIC.len());
    let Some(after_magic_bytes) = size_bytes.checked_sub(magic_bytes) else {
        return Err(damaged("no table magic"));
    };
    let mut magic = [0_u8; TABLE_MAGIC.len()];
    unmasked
        .read_exact(&mut magic)
        .map_err(io_error(READING_TABLE, path))?;
    if magic != TABLE_MAGIC {
        return Err(damaged("no table magic"));
    }
    let checksum_bytes = size_as_u64(TABLE_CHECKSUM_SIZE_BYTES);
    after_magic_bytes
        .checked_sub(checksum_bytes)
        .ok_or_else(|| damaged("no checksum"))
}

/// Reads the encoded table of `encoded_size_bytes` and the checksum after it. A checksum
/// that does not match is reported before any refusal of the table, as when the file was
/// checked whole before being decoded: the bytes a refused decoding left unread still go
/// through the checksum.
fn read_checksummed_table(
    unmasked: &mut impl Read,
    encoded_size_bytes: u64,
    path: &Path,
) -> Result<ScriptTable, EngineError> {
    let reading_failed = io_error(READING_TABLE, path);
    let mut checksummed = ChecksummedReader {
        inner: unmasked.by_ref().take(encoded_size_bytes),
        checksum: StreamedChecksum::new(),
    };
    let read = read_table(&mut checksummed, encoded_size_bytes);
    io::copy(&mut checksummed, &mut io::sink()).map_err(&reading_failed)?;
    let computed_checksum = checksummed.checksum.value();
    let mut stored_checksum = [0_u8; TABLE_CHECKSUM_SIZE_BYTES];
    unmasked
        .read_exact(&mut stored_checksum)
        .map_err(&reading_failed)?;
    if u64::from_le_bytes(stored_checksum) != computed_checksum {
        return Err(damaged("checksum mismatch"));
    }
    read.map_err(|error| match error {
        TableReadError::Table(refusal) => EngineError::Table(refusal),
        TableReadError::Source(source_error) => reading_failed(source_error),
    })
}

/// A reader that adds every byte it reads to a checksum.
struct ChecksummedReader<Inner> {
    inner: Inner,
    checksum: StreamedChecksum,
}

impl<Inner: Read> Read for ChecksummedReader<Inner> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read_bytes = self.inner.read(buffer)?;
        let read_part = buffer.get(..read_bytes).unwrap_or_default();
        self.checksum.add(read_part);
        Ok(read_bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use bitcoin2050_compact_encoding::OutputScriptKind;

    use super::*;
    use crate::page_record::content_checksum;
    use crate::script_table::{ScriptId, ScriptTableError};

    const TABLE_NUMBER: u64 = 1;
    const MASKING_KEY: ObfuscationKey =
        ObfuscationKey::from_bytes([0x5a, 0x13, 0xc7, 0x02, 0xee, 0x41, 0x99, 0x7b]);
    /// Entries of the written tables: enough to span several read windows.
    const WRITTEN_ENTRY_COUNT: u32 = 100_000;

    fn scratch_directory(name: &str) -> PathBuf {
        let directory = crate::test_folders::own_folder().join(format!(
            "utxo-store-table-file-{}-{name}",
            std::process::id()
        ));
        fs::remove_dir_all(&directory).ok();
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn table_of(count: u32) -> ScriptTable {
        let mut table = ScriptTable::new();
        for number in 0..count {
            let mut program = [0_u8; 20];
            program[..4].copy_from_slice(&number.to_le_bytes());
            table
                .push(OutputScriptKind::PayToWitnessPublicKeyHash, &program)
                .unwrap();
        }
        table
    }

    fn write(directory: &Path, table: &ScriptTable, key: ObfuscationKey) -> u64 {
        write_table_file(directory, TABLE_NUMBER, table, &FaultPlan::none(), key).unwrap()
    }

    fn table_path(directory: &Path) -> PathBuf {
        directory.join(table_file_name(TABLE_NUMBER))
    }

    /// Rewrites the file in clear with `encoded` between the magic and its own checksum.
    fn write_clear_file_around(directory: &Path, encoded: &[u8]) {
        let mut bytes = TABLE_MAGIC.to_vec();
        bytes.extend_from_slice(encoded);
        bytes.extend_from_slice(&content_checksum(encoded).to_le_bytes());
        fs::write(table_path(directory), bytes).unwrap();
    }

    fn assert_same_entries(read: &ScriptTable, expected: &ScriptTable) {
        assert_eq!(read.len(), expected.len());
        for position in 0..u32::try_from(expected.len()).unwrap() {
            let script_id = ScriptId(position);
            assert_eq!(read.entry(script_id), expected.entry(script_id));
        }
    }

    fn description_of(error: EngineError) -> String {
        let EngineError::TableFile { description } = error else {
            panic!("not a damaged table file: {error:?}");
        };
        description
    }

    #[test]
    fn passing_a_written_table_file_reads_back_with_its_size() {
        let directory = scratch_directory("passing");
        let table = table_of(WRITTEN_ENTRY_COUNT);
        let written_bytes = write(&directory, &table, MASKING_KEY);

        let (read, size_bytes) = read_table_file(&directory, TABLE_NUMBER, MASKING_KEY).unwrap();

        assert_same_entries(&read, &table);
        assert_eq!(size_bytes, written_bytes);
        fs::remove_dir_all(&directory).ok();
    }

    /// A damaged byte where the table itself would be refused (an unknown kind code) is
    /// reported as a checksum mismatch, the file's damage, not as the table's refusal.
    #[test]
    fn breaking_a_damaged_byte_is_a_checksum_mismatch_before_the_tables_refusal() {
        let directory = scratch_directory("damaged");
        let table = table_of(WRITTEN_ENTRY_COUNT);
        write(&directory, &table, ObfuscationKey::NONE);
        let mut bytes = fs::read(table_path(&directory)).unwrap();
        let first_kind_position = TABLE_MAGIC.len() + 1 + 3;
        bytes[first_kind_position] = 0xee;
        fs::write(table_path(&directory), &bytes).unwrap();

        let refused = read_table_file(&directory, TABLE_NUMBER, ObfuscationKey::NONE);

        assert_eq!(description_of(refused.unwrap_err()), "checksum mismatch");
        fs::remove_dir_all(&directory).ok();
    }

    /// A file too short for its magic, or for a checksum after its magic, is refused by
    /// what it lacks.
    #[test]
    fn breaking_a_file_without_its_magic_or_its_checksum_is_refused_by_what_it_lacks() {
        let directory = scratch_directory("short");
        fs::write(table_path(&directory), &TABLE_MAGIC[..4]).unwrap();
        let without_magic = read_table_file(&directory, TABLE_NUMBER, ObfuscationKey::NONE);
        let mut magic_and_four_bytes = TABLE_MAGIC.to_vec();
        magic_and_four_bytes.extend_from_slice(&[0; 4]);
        fs::write(table_path(&directory), &magic_and_four_bytes).unwrap();
        let without_checksum = read_table_file(&directory, TABLE_NUMBER, ObfuscationKey::NONE);

        assert_eq!(description_of(without_magic.unwrap_err()), "no table magic");
        assert_eq!(description_of(without_checksum.unwrap_err()), "no checksum");
        fs::remove_dir_all(&directory).ok();
    }

    /// Under a checksum that matches, a table the decoder refuses is the table's refusal,
    /// with its own variant: the checksum changes nothing to what the table is.
    #[test]
    fn neutral_a_refused_table_under_a_matching_checksum_is_the_tables_refusal() {
        let directory = scratch_directory("trailing");
        let mut encoded = table_of(10).encode();
        encoded.push(0);
        write_clear_file_around(&directory, &encoded);

        let refused = read_table_file(&directory, TABLE_NUMBER, ObfuscationKey::NONE);

        let Err(EngineError::Table(refusal)) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!(refusal, ScriptTableError::TrailingBytes { unread_bytes: 1 });
        fs::remove_dir_all(&directory).ok();
    }

    /// A file masked by a key and the same file in clear differ in their bytes and read
    /// back to the same table.
    #[test]
    fn inverse_a_masked_file_and_a_clear_file_read_to_the_same_table() {
        let masked_directory = scratch_directory("masked");
        let clear_directory = scratch_directory("clear");
        let table = table_of(WRITTEN_ENTRY_COUNT);
        write(&masked_directory, &table, MASKING_KEY);
        write(&clear_directory, &table, ObfuscationKey::NONE);

        let masked_bytes = fs::read(table_path(&masked_directory)).unwrap();
        let clear_bytes = fs::read(table_path(&clear_directory)).unwrap();
        let (from_masked, _) =
            read_table_file(&masked_directory, TABLE_NUMBER, MASKING_KEY).unwrap();
        let (from_clear, _) =
            read_table_file(&clear_directory, TABLE_NUMBER, ObfuscationKey::NONE).unwrap();

        assert_ne!(masked_bytes, clear_bytes);
        assert_same_entries(&from_masked, &from_clear);
        fs::remove_dir_all(&masked_directory).ok();
        fs::remove_dir_all(&clear_directory).ok();
    }

    /// A file written a chunk at a time is byte for byte the file the whole encoding gave,
    /// masked at once from its first byte: the chunks cross the key's eight-byte period at
    /// any offset, and the format does not change.
    #[test]
    fn neutral_a_file_written_by_chunks_is_the_file_the_whole_encoding_gave() {
        let directory = scratch_directory("chunked");
        let table = table_of(WRITTEN_ENTRY_COUNT);
        let encoded = table.encode();
        assert!(
            encoded.len() > 2 * WRITE_CHUNK_BYTES,
            "{} bytes",
            encoded.len()
        );
        let mut whole = TABLE_MAGIC.to_vec();
        whole.extend_from_slice(&encoded);
        whole.extend_from_slice(&content_checksum(&encoded).to_le_bytes());
        MASKING_KEY.apply(&mut whole, 0);

        let written_bytes = write(&directory, &table, MASKING_KEY);

        let chunked = fs::read(table_path(&directory)).unwrap();
        assert_eq!(written_bytes, size_as_u64(whole.len()));
        assert!(
            chunked == whole,
            "the chunked file differs from the whole one"
        );
        fs::remove_dir_all(&directory).ok();
    }

    /// The checksum given piece by piece, as the file is read, is the checksum of the
    /// whole encoded table, the one the writer stores.
    #[test]
    fn derived_a_checksum_given_piece_by_piece_is_the_checksum_of_the_whole() {
        let encoded = table_of(WRITTEN_ENTRY_COUNT).encode();
        let mut streamed = StreamedChecksum::new();
        for piece in encoded.chunks(4_093) {
            streamed.add(piece);
        }

        assert_eq!(streamed.value(), content_checksum(&encoded));
    }

    /// Nothing leaves the memory before a whole chunk, and never more than one is held.
    #[test]
    fn derived_a_table_is_written_a_whole_chunk_at_a_time() {
        const CHUNK_BYTES: u64 = 1 << 20;
        let directory = scratch_directory("whole-chunks");
        let file = File::create_new(directory.join("table")).unwrap();
        let mut writer = MaskedChunkWriter::new(file, ObfuscationKey::NONE);
        let piece = vec![7; 300_000];
        let mut given_bytes = 0;
        for _ in 0..10 {
            writer.append(&piece).unwrap();
            given_bytes += size_as_u64(piece.len());
            assert_eq!(
                writer.written_bytes,
                given_bytes / CHUNK_BYTES * CHUNK_BYTES
            );
        }
        assert_eq!(size_as_u64(writer.chunk.capacity()), CHUNK_BYTES);
        assert_eq!(writer.finish().unwrap().1, given_bytes);
        fs::remove_dir_all(&directory).unwrap();
    }

    /// Four gibibytes, which a file with a hole has without taking them, are read; a byte more is refused on
    /// the size.
    #[cfg(unix)]
    #[test]
    fn breaking_a_table_file_above_its_bound_is_refused_on_its_size() {
        const LARGEST_BYTES: u64 = 4 << 30;
        let directory = scratch_directory("above-its-bound");
        let refusal_of = |size_bytes| {
            let path = directory.join(table_file_name(TABLE_NUMBER));
            File::create(path).unwrap().set_len(size_bytes).unwrap();
            read_table_file(&directory, TABLE_NUMBER, ObfuscationKey::NONE).unwrap_err()
        };
        assert_eq!(refusal_of(LARGEST_BYTES), damaged("no table magic"));
        let above = damaged("4294967297 bytes, above the bound of 4294967296");
        assert_eq!(refusal_of(LARGEST_BYTES + 1), above);
        fs::remove_dir_all(&directory).unwrap();
    }
}
