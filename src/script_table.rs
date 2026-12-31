// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A table of the output scripts that many coins share, each stored once.
//!
//! At height 980,120 of mainnet, 109.8 million of the 161.2 million coins pay a script that other
//! coins pay too, because addresses are reused: 2.6 GB of the 4.1 GB of stored scripts are
//! repetitions. A page then stores a short reference instead of the payload. References are
//! numbered by how many coins use the script, most used first, so that the commonest ones take one
//! or two LEB128 bytes.
//!
//! The table is exact: an entry is found by its bytes (a hash narrows the search, the
//! bytes decide), so a hash collision can never change a script.

use std::convert::Infallible;
use std::hash::{BuildHasher, Hasher, RandomState};

use bitcoin2050_compact_encoding::OutputScriptKind;
use bitcoin2050_compact_encoding::{Leb128Error, MAX_LEB128_SIZE_BYTES, read_leb128, write_leb128};
use bitcoin2050_primitives::ByteReader;
use bitcoin2050_primitives::constants::MAX_SCRIPT_SIZE_BYTES;

use crate::sizes::size_as_u64;

mod placed;
mod streamed;

pub(crate) use placed::PlacedTable;
pub(crate) use streamed::{TableReadError, read_table};

/// Format byte of an encoded table.
pub(crate) const SCRIPT_TABLE_FORMAT_VERSION: u8 = 1;

/// The number of an entry, as pages store it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScriptId(pub u32);

/// Why a table could not grow or be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptTableError {
    /// The table already has `u32::MAX` entries.
    Full,
    /// A verbatim script is longer than 10,000 bytes: no stored coin has one.
    ScriptAboveMaxSize {
        /// Its size.
        size_bytes: usize,
    },
    /// A templated payload does not have its template's size.
    PayloadSizeMismatch {
        /// The kind.
        kind: OutputScriptKind,
        /// The size given.
        size_bytes: usize,
    },
    /// The encoded table is empty or starts with another format byte.
    UnknownFormatVersion {
        /// The byte found, `None` for an empty input.
        found: Option<u8>,
    },
    /// A count or a size of the encoded table is malformed.
    Leb128(Leb128Error),
    /// The entry count is larger than the bytes that follow (each entry takes one at least).
    CountAboveTableBytes {
        /// The count read.
        count: u64,
        /// Bytes after it.
        available_bytes: usize,
    },
    /// A kind code that no kind uses.
    UnknownKind {
        /// The code read.
        code: u8,
    },
    /// The encoded table ends inside an entry.
    Truncated,
    /// Bytes follow the last entry.
    TrailingBytes {
        /// Bytes left.
        unread_bytes: usize,
    },
    /// The same script appears twice: the encoded table is not one this module writes.
    DuplicateEntry {
        /// The second occurrence.
        script_id: ScriptId,
    },
    /// The table's bytes would pass `u32::MAX`, the width of an entry's start.
    BytesAboveStartWidth {
        /// The bytes the table would hold.
        size_bytes: usize,
    },
}

/// The shared scripts, each with its kind and stored bytes (payload or verbatim script).
/// An entry's start in the bytes takes four bytes: the mainnet's table holds a few
/// hundred MB of scripts, far from `u32::MAX`.
#[derive(Debug, Clone, Default)]
pub struct ScriptTable {
    kinds: Vec<OutputScriptKind>,
    starts: Vec<u32>,
    bytes: Vec<u8>,
    index: ScriptIndex,
    /// The secret of the index, drawn for each table and never stored: with a known hash, anyone
    /// could pay scripts that all fall on one slot, and each search would walk them all.
    hash_secret: RandomState,
}

/// An empty slot of the index.
const EMPTY_SLOT: u32 = 0;
/// The slots of an index are filled to seven eighths at most, as the standard library's
/// tables are.
const INDEX_LOAD_NUMERATOR: usize = 7;
const INDEX_LOAD_DENOMINATOR: usize = 8;
/// The fewest slots of an index.
const MINIMUM_INDEX_SLOTS: usize = 8;

/// How a slot of four bytes shares its bits. The low bits hold the entry's number plus one
/// (zero for an empty slot), as many bits as count the index's slots; the bits left hold a
/// tag, the high bits of the entry's hash.
///
/// The index is filled to seven eighths at most, so its entries are fewer than its slots:
/// an entry's number plus one always fits in the bits that count the slots. The mainnet's
/// 16.8 million slots take 24 bits, which leaves 8 bits of tag: a lookup reads the bytes of
/// another entry one time in 256 of the slots it passes. Without a tag, it would read the
/// bytes of every entry it passes.
#[derive(Debug, Clone, Copy, Default)]
struct SlotLayout {
    number_bits: u32,
}

impl SlotLayout {
    /// The layout of an index of `slot_count` slots, a power of two.
    fn for_slot_count(slot_count: usize) -> SlotLayout {
        SlotLayout {
            number_bits: slot_count.trailing_zeros().min(u32::BITS),
        }
    }

    /// The bits of the tag: those the number leaves.
    fn tag_bits(self) -> u32 {
        u32::BITS.saturating_sub(self.number_bits)
    }

    /// The tag of `hash`: its high bits, which the first slot of its probe sequence (its
    /// low bits) does not read.
    fn tag_of_hash(self, hash: u64) -> u32 {
        let shift = u64::BITS.saturating_sub(self.tag_bits());
        let high_bits = hash.checked_shr(shift).unwrap_or(0);
        u32::try_from(high_bits).unwrap_or(0)
    }

    /// The slot holding entry `script_id`, of `hash`. The table numbers its entries below
    /// `u32::MAX` ([`next_script_id`]), and fewer than the index's slots.
    fn slot_of(self, hash: u64, script_id: ScriptId) -> u32 {
        let number_plus_one = script_id.0.saturating_add(1);
        let tag = self.tag_of_hash(hash);
        let shifted_tag = tag.checked_shl(self.number_bits).unwrap_or(0);
        shifted_tag | number_plus_one
    }

    /// The number a slot holds, `None` for an empty slot.
    fn number_in(self, slot: u32) -> Option<ScriptId> {
        let number_plus_one = slot & low_bits_mask(self.number_bits);
        number_plus_one.checked_sub(1).map(ScriptId)
    }

    /// The tag a slot holds.
    fn tag_in(self, slot: u32) -> u32 {
        slot.checked_shr(self.number_bits).unwrap_or(0)
    }
}

/// The mask of the `bit_count` low bits of a slot, `bit_count` at most 32.
fn low_bits_mask(bit_count: u32) -> u32 {
    let unused_bits = u32::BITS.saturating_sub(bit_count);
    u32::MAX.checked_shr(unused_bits).unwrap_or(0)
}

/// The numbers of the entries by the hash of their script: an open-addressing table of
/// four bytes a slot, each holding the number plus one and a tag of the hash
/// ([`SlotLayout`]). A match on the tag is checked against the entry's own bytes, so the
/// index is exact. For the 8.2 million entries of mainnet, slots of four bytes take
/// 64 MiB, where a `HashMap<u64, ScriptId>` takes 272 MiB.
#[derive(Debug, Clone, Default)]
struct ScriptIndex {
    slots: Vec<u32>,
    layout: SlotLayout,
    entry_count: usize,
}

impl ScriptIndex {
    /// An index with room for `entry_count` entries.
    fn with_capacity(entry_count: usize) -> ScriptIndex {
        let slot_count = slots_for(entry_count);
        ScriptIndex {
            slots: vec![EMPTY_SLOT; slot_count],
            layout: SlotLayout::for_slot_count(slot_count),
            entry_count: 0,
        }
    }

    /// Whether one more entry needs more slots.
    fn is_full_for_one_more(&self) -> bool {
        let filled_after = self.entry_count.saturating_add(1);
        filled_after.saturating_mul(INDEX_LOAD_DENOMINATOR)
            > self.slots.len().saturating_mul(INDEX_LOAD_NUMERATOR)
    }

    /// Places `script_id`, of `hash`, in the first empty slot of its probe sequence; the
    /// caller made room.
    fn place(&mut self, hash: u64, script_id: ScriptId) {
        let slot = self.layout.slot_of(hash, script_id);
        let mask = self.slots.len().saturating_sub(1);
        let mut position = home_of(hash, mask);
        while let Some(current) = self.slots.get_mut(position) {
            if *current == EMPTY_SLOT {
                *current = slot;
                self.entry_count = self.entry_count.saturating_add(1);
                return;
            }
            position = (position + 1) & mask;
        }
    }

    /// The number of the first entry of `hash` that `is_entry` accepts.
    fn find(&self, hash: u64, is_entry: impl Fn(ScriptId) -> bool) -> Option<ScriptId> {
        let mask = self.slots.len().checked_sub(1)?;
        let wanted_tag = self.layout.tag_of_hash(hash);
        let mut position = home_of(hash, mask);
        for _ in 0..self.slots.len() {
            let slot = *self.slots.get(position)?;
            let Some(script_id) = self.layout.number_in(slot) else {
                // An empty slot ends the probe sequence: no entry of this hash lies beyond.
                return None;
            };
            if self.layout.tag_in(slot) == wanted_tag && is_entry(script_id) {
                return Some(script_id);
            }
            position = (position + 1) & mask;
        }
        None
    }

    /// The heap bytes of the slots.
    fn heap_bytes(&self) -> usize {
        self.slots.capacity().saturating_mul(size_of::<u32>())
    }
}

/// The slots for `entry_count` entries: a power of two, filled to seven eighths at most.
fn slots_for(entry_count: usize) -> usize {
    let needed = entry_count
        .saturating_mul(INDEX_LOAD_DENOMINATOR)
        .div_ceil(INDEX_LOAD_NUMERATOR)
        .saturating_add(1);
    needed.next_power_of_two().max(MINIMUM_INDEX_SLOTS)
}

/// The number of the entry that follows `entry_count` entries: a slot of the index holds
/// the number plus one in its four bytes, zero being the empty slot, so the number
/// `u32::MAX` is never given.
fn next_script_id(entry_count: usize) -> Result<ScriptId, ScriptTableError> {
    let number = u32::try_from(entry_count).map_err(|_| ScriptTableError::Full)?;
    let fits_in_a_slot = number.checked_add(1).is_some();
    if !fits_in_a_slot {
        return Err(ScriptTableError::Full);
    }
    Ok(ScriptId(number))
}

/// The first slot of `hash`'s probe sequence: its low bits.
fn home_of(hash: u64, mask: usize) -> usize {
    let low = usize::try_from(hash & u64::from(u32::MAX)).unwrap_or(usize::MAX);
    low & mask
}

/// The hash that narrows the search of an entry.
fn entry_hash(secret: &RandomState, kind: OutputScriptKind, stored_bytes: &[u8]) -> u64 {
    let mut hasher = secret.build_hasher();
    hasher.write_u8(kind.code());
    hasher.write(stored_bytes);
    hasher.finish()
}

impl ScriptTable {
    /// An empty table.
    #[must_use]
    pub fn new() -> ScriptTable {
        ScriptTable::default()
    }

    /// An empty table with room for `entry_count` entries of `byte_count` bytes in all:
    /// a decoded table knows both, and holds no slack of vectors grown by doubling.
    fn with_capacity(entry_count: usize, byte_count: usize) -> ScriptTable {
        ScriptTable {
            kinds: Vec::with_capacity(entry_count),
            starts: Vec::with_capacity(entry_count),
            bytes: Vec::with_capacity(byte_count),
            index: ScriptIndex::with_capacity(entry_count),
            hash_secret: RandomState::new(),
        }
    }

    /// Number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.kinds.len()
    }

    /// The heap bytes of the index of the entries by hash.
    #[must_use]
    pub fn index_bytes(&self) -> usize {
        self.index.heap_bytes()
    }

    /// The heap bytes the table holds: its kinds, starts, scripts and index.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        let kinds_bytes = self
            .kinds
            .capacity()
            .saturating_mul(size_of::<OutputScriptKind>());
        let starts_bytes = self.starts.capacity().saturating_mul(size_of::<u32>());
        let entries_bytes = kinds_bytes
            .saturating_add(starts_bytes)
            .saturating_add(self.bytes.capacity());
        entries_bytes.saturating_add(self.index.heap_bytes())
    }

    /// True without entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.kinds.is_empty()
    }

    /// Adds a script at the end and returns its number; a script already present keeps
    /// its number.
    ///
    /// # Errors
    ///
    /// [`ScriptTableError::Full`], [`ScriptTableError::ScriptAboveMaxSize`] or
    /// [`ScriptTableError::PayloadSizeMismatch`].
    pub fn push(
        &mut self,
        kind: OutputScriptKind,
        stored_bytes: &[u8],
    ) -> Result<ScriptId, ScriptTableError> {
        check_entry(kind, stored_bytes)?;
        if let Some(existing) = self.id_of(kind, stored_bytes) {
            return Ok(existing);
        }
        let script_id = next_script_id(self.kinds.len())?;
        let start = start_of_next_entry(self.bytes.len(), stored_bytes.len())?;
        self.kinds.push(kind);
        self.starts.push(start);
        self.bytes.extend_from_slice(stored_bytes);
        if self.index.is_full_for_one_more() {
            self.rebuild_index(self.len());
        }
        let hash = entry_hash(&self.hash_secret, kind, stored_bytes);
        self.index.place(hash, script_id);
        Ok(script_id)
    }

    /// A new index with room for twice `entry_count` entries, every entry before the last
    /// one placed again.
    fn rebuild_index(&mut self, entry_count: usize) {
        let mut index = ScriptIndex::with_capacity(entry_count.saturating_mul(2));
        let indexed_count = entry_count.saturating_sub(1);
        for position in 0..indexed_count {
            let script_id = ScriptId(u32::try_from(position).unwrap_or(u32::MAX));
            if let Some((kind, stored_bytes)) = self.entry(script_id) {
                let hash = entry_hash(&self.hash_secret, kind, stored_bytes);
                index.place(hash, script_id);
            }
        }
        self.index = index;
    }

    /// The number of this script, when the table has it.
    #[must_use]
    pub fn id_of(&self, kind: OutputScriptKind, stored_bytes: &[u8]) -> Option<ScriptId> {
        let is_this_script = |script_id: ScriptId| {
            self.entry(script_id)
                .is_some_and(|(entry_kind, entry_bytes)| {
                    entry_kind == kind && entry_bytes == stored_bytes
                })
        };
        self.index.find(
            entry_hash(&self.hash_secret, kind, stored_bytes),
            is_this_script,
        )
    }

    /// The kind and stored bytes of entry `script_id`.
    #[must_use]
    pub fn entry(&self, script_id: ScriptId) -> Option<(OutputScriptKind, &[u8])> {
        let position = usize::try_from(script_id.0).ok()?;
        let kind = *self.kinds.get(position)?;
        let start = usize::try_from(*self.starts.get(position)?).ok()?;
        let end = match self.starts.get(position + 1) {
            Some(next_start) => usize::try_from(*next_start).ok()?,
            None => self.bytes.len(),
        };
        let stored_bytes = self.bytes.get(start..end)?;
        Some((kind, stored_bytes))
    }

    /// The table as stored: format byte, entry count, then each entry's kind code, its
    /// length when verbatim, and its bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut encoded = Vec::with_capacity(self.bytes.len() + 2 * self.kinds.len() + 8);
        let appended: Result<(), Infallible> = self.encode_pieces(|piece| {
            encoded.extend_from_slice(piece);
            Ok(())
        });
        match appended {
            Ok(()) => encoded,
            Err(never) => match never {},
        }
    }

    /// The table as [`ScriptTable::encode`] stores it, handed to `emit` a piece at a time
    /// (a header of a few bytes, then an entry's bytes), so that a writer never holds the
    /// whole encoding: the mainnet's took 196 MB.
    ///
    /// # Errors
    ///
    /// The first failure `emit` returns; nothing is emitted after it.
    pub fn encode_pieces<Failure>(
        &self,
        mut emit: impl FnMut(&[u8]) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let mut header = Vec::with_capacity(1 + MAX_LEB128_SIZE_BYTES);
        header.push(SCRIPT_TABLE_FORMAT_VERSION);
        write_leb128(&mut header, size_as_u64(self.kinds.len()));
        emit(&header)?;
        for position in 0..self.kinds.len() {
            let script_id = ScriptId(u32::try_from(position).unwrap_or(u32::MAX));
            let Some((kind, stored_bytes)) = self.entry(script_id) else {
                continue;
            };
            header.clear();
            header.push(kind.code());
            if kind == OutputScriptKind::Verbatim {
                write_leb128(&mut header, size_as_u64(stored_bytes.len()));
            }
            emit(&header)?;
            emit(stored_bytes)?;
        }
        Ok(())
    }

    /// Reads an encoded table, as hostile data.
    ///
    /// # Errors
    ///
    /// Any [`ScriptTableError`].
    pub fn decode(encoded: &[u8]) -> Result<ScriptTable, ScriptTableError> {
        let mut source = encoded;
        let read = read_table(&mut source, size_as_u64(encoded.len()));
        read.map_err(|error| match error {
            TableReadError::Table(refusal) => refusal,
            // A slice holds the bytes it announces: the window never asks it for more, so
            // reading it never fails.
            TableReadError::Source(_) => ScriptTableError::Truncated,
        })
    }
}

/// The start of an entry of `entry_bytes` after `table_bytes`: four bytes, the whole
/// entry within them.
fn start_of_next_entry(table_bytes: usize, entry_bytes: usize) -> Result<u32, ScriptTableError> {
    let size_after = table_bytes.saturating_add(entry_bytes);
    let width_passed = ScriptTableError::BytesAboveStartWidth {
        size_bytes: size_after,
    };
    if u32::try_from(size_after).is_err() {
        return Err(width_passed);
    }
    u32::try_from(table_bytes).map_err(|_| width_passed)
}

fn check_entry(kind: OutputScriptKind, stored_bytes: &[u8]) -> Result<(), ScriptTableError> {
    match kind.payload_size_bytes() {
        Some(payload_size_bytes) if payload_size_bytes != stored_bytes.len() => {
            Err(ScriptTableError::PayloadSizeMismatch {
                kind,
                size_bytes: stored_bytes.len(),
            })
        }
        None if stored_bytes.len() > MAX_SCRIPT_SIZE_BYTES => {
            Err(ScriptTableError::ScriptAboveMaxSize {
                size_bytes: stored_bytes.len(),
            })
        }
        Some(_) | None => Ok(()),
    }
}

fn read_entry<'table>(
    reader: &mut ByteReader<'table>,
) -> Result<(OutputScriptKind, &'table [u8]), ScriptTableError> {
    let code = reader.read_u8().map_err(|_| ScriptTableError::Truncated)?;
    let kind = OutputScriptKind::from_code(code).ok_or(ScriptTableError::UnknownKind { code })?;
    let size_bytes = if let Some(payload_size_bytes) = kind.payload_size_bytes() {
        payload_size_bytes
    } else {
        let announced = read_leb128(reader).map_err(ScriptTableError::Leb128)?;
        let size_bytes = usize::try_from(announced).unwrap_or(usize::MAX);
        if size_bytes > MAX_SCRIPT_SIZE_BYTES {
            return Err(ScriptTableError::ScriptAboveMaxSize { size_bytes });
        }
        size_bytes
    };
    let stored_bytes = reader
        .read_bytes(size_bytes)
        .map_err(|_| ScriptTableError::Truncated)?;
    Ok((kind, stored_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p2wpkh_payload(byte: u8) -> [u8; 20] {
        [byte; 20]
    }

    /// A table with a verbatim entry of the largest script a set holds, and payload entries.
    fn table_with_a_largest_verbatim_entry() -> ScriptTable {
        let mut table = ScriptTable::new();
        table
            .push(
                OutputScriptKind::PayToWitnessPublicKeyHash,
                &p2wpkh_payload(1),
            )
            .unwrap();
        table
            .push(
                OutputScriptKind::Verbatim,
                &vec![0x6a; MAX_SCRIPT_SIZE_BYTES],
            )
            .unwrap();
        table
            .push(
                OutputScriptKind::PayToWitnessPublicKeyHash,
                &p2wpkh_payload(2),
            )
            .unwrap();
        table
    }

    /// The sink's failure is returned as it came, and nothing is handed to the sink after
    /// it: a writer whose file failed stops encoding at once.
    #[test]
    fn breaking_a_failing_sink_stops_the_encoding_with_its_failure() {
        let table = table_with_a_largest_verbatim_entry();
        let mut pieces_given = 0_usize;
        let failure_after_pieces = 2_usize;

        let encoded = table.encode_pieces(|_piece| {
            pieces_given += 1;
            if pieces_given == failure_after_pieces {
                return Err("sink full");
            }
            Ok(())
        });

        assert_eq!(encoded, Err("sink full"));
        assert_eq!(pieces_given, failure_after_pieces);
    }

    /// No piece is longer than an entry's encoding: a writer holds a chunk and one entry
    /// at most, never the table.
    #[test]
    fn derived_no_piece_of_the_encoding_is_longer_than_an_entry() {
        let table = table_with_a_largest_verbatim_entry();
        let mut longest_piece_bytes = 0_usize;
        let mut joined = Vec::new();

        let encoded: Result<(), Infallible> = table.encode_pieces(|piece| {
            longest_piece_bytes = longest_piece_bytes.max(piece.len());
            joined.extend_from_slice(piece);
            Ok(())
        });

        assert_eq!(encoded, Ok(()));
        assert_eq!(longest_piece_bytes, MAX_SCRIPT_SIZE_BYTES);
        assert_eq!(ScriptTable::decode(&joined).unwrap().len(), table.len());
    }

    #[test]
    fn passing_a_pushed_script_is_found_by_its_bytes() {
        let mut table = ScriptTable::new();
        let script_id = table
            .push(
                OutputScriptKind::PayToWitnessPublicKeyHash,
                &p2wpkh_payload(1),
            )
            .unwrap();
        assert_eq!(
            table.id_of(
                OutputScriptKind::PayToWitnessPublicKeyHash,
                &p2wpkh_payload(1)
            ),
            Some(script_id)
        );
        assert_eq!(
            table.id_of(
                OutputScriptKind::PayToWitnessPublicKeyHash,
                &p2wpkh_payload(2)
            ),
            None
        );
        assert_eq!(
            table.id_of(OutputScriptKind::PayToScriptHash, &p2wpkh_payload(1)),
            None
        );
    }

    /// An entry's start takes four bytes: a table that would pass them is refused with
    /// its size, the last entry that fits is kept.
    #[test]
    fn breaking_a_table_past_four_gibibytes_is_refused_with_its_size() {
        let width = usize::try_from(u32::MAX).unwrap();

        let fits = start_of_next_entry(width - 10, 10);
        let passes = start_of_next_entry(width - 10, 11);

        assert_eq!(fits, Ok(u32::MAX - 10));
        assert_eq!(
            passes,
            Err(ScriptTableError::BytesAboveStartWidth {
                size_bytes: width + 1
            })
        );
    }

    /// Eight slots of four bytes hold seven entries: the eighth asks for more, and not before.
    #[test]
    fn derived_the_index_grows_once_seven_eighths_are_filled() {
        let mut table = ScriptTable::new();
        assert!(table.is_empty());
        for (byte, expected_bytes) in (1..=8).zip([32, 32, 32, 32, 32, 32, 32, 128]) {
            let kind = OutputScriptKind::PayToWitnessPublicKeyHash;
            table.push(kind, &p2wpkh_payload(byte)).unwrap();
            assert_eq!(table.index_bytes(), expected_bytes, "{byte} entries");
        }
        assert!(!table.is_empty());
    }

    /// What the node counts as the memory of the table: kinds, starts, scripts and index.
    #[test]
    fn derived_the_memory_said_counts_every_part_of_the_table() {
        let table = ScriptTable::with_capacity(10, 200);
        let entries_bytes = 10 + 10 * 4 + 200;
        assert_eq!(table.heap_bytes(), entries_bytes + table.index_bytes());
    }

    /// A table of `count` verbatim scripts of `script_bytes` bytes each, encoded.
    fn encoded_table_of(count: u32, script_bytes: usize) -> Vec<u8> {
        let mut table = ScriptTable::new();
        for position in 0..count {
            let mut script = vec![0x6a; script_bytes];
            let (number_part, _) = script.split_at_mut(4);
            number_part.copy_from_slice(&position.to_le_bytes());
            table.push(OutputScriptKind::Verbatim, &script).unwrap();
        }
        table.encode()
    }

    /// A decoded table holds what its entries need, not the slack of vectors grown by
    /// doubling: the count and the bytes are in the encoded table, so its vectors are
    /// sized before they are filled, and an entry's start takes four bytes.
    #[test]
    fn derived_a_decoded_table_holds_no_slack_beyond_its_entries() {
        let count = (1_u32 << 12) + 1;
        let encoded = encoded_table_of(count, 30);

        let decoded = ScriptTable::decode(&encoded).unwrap();

        let entries = usize::try_from(count).unwrap();
        assert_eq!(decoded.kinds.capacity(), entries);
        assert_eq!(decoded.starts.capacity(), entries);
        assert!(
            decoded.bytes.capacity() <= encoded.len(),
            "{}",
            decoded.bytes.capacity()
        );
        assert_eq!(size_of_val(&decoded.starts[0]), 4);
    }

    /// The index of a decoded table takes at most 16 bytes per entry: slots of eight
    /// bytes, at most two per entry. A `HashMap<u64, ScriptId>` takes 17 bytes a bucket.
    #[test]
    fn derived_a_decoded_table_indexes_its_entries_in_16_bytes_each_at_most() {
        let count = (1_u32 << 12) + 1;
        let decoded = ScriptTable::decode(&encoded_table_of(count, 30)).unwrap();

        let entries = usize::try_from(count).unwrap();
        assert!(
            decoded.index_bytes() <= 16 * entries,
            "{} bytes for {entries} entries",
            decoded.index_bytes()
        );
    }

    /// A table grown script by script, far past its first slots, still finds every one of
    /// its scripts, and no script it lacks.
    #[test]
    fn neutral_a_table_grown_past_its_slots_finds_every_script() {
        let mut table = ScriptTable::new();
        let mut ids = Vec::new();
        for position in 0..10_000_u32 {
            let mut payload = [0_u8; 20];
            payload[..4].copy_from_slice(&position.to_le_bytes());
            ids.push(
                table
                    .push(OutputScriptKind::PayToWitnessPublicKeyHash, &payload)
                    .unwrap(),
            );
        }

        for (position, script_id) in (0..10_000_u32).zip(ids) {
            let mut payload = [0_u8; 20];
            payload[..4].copy_from_slice(&position.to_le_bytes());
            assert_eq!(
                table.id_of(OutputScriptKind::PayToWitnessPublicKeyHash, &payload),
                Some(script_id)
            );
        }
        assert_eq!(
            table.id_of(OutputScriptKind::PayToWitnessPublicKeyHash, &[0xff; 20]),
            None
        );
    }

    /// The slots walked to find each entry of `table`.
    fn steps_to_find_every_entry(table: &ScriptTable) -> usize {
        let mask = table.index.slots.len() - 1;
        let mut steps = 0;
        for (position, slot) in table.index.slots.iter().enumerate() {
            let Some(script_id) = table.index.layout.number_in(*slot) else {
                continue;
            };
            let (kind, stored_bytes) = table.entry(script_id).unwrap();
            let home = home_of(entry_hash(&table.hash_secret, kind, stored_bytes), mask);
            steps += (position.wrapping_sub(home) & mask) + 1;
        }
        steps
    }

    /// Anyone can pay scripts chosen so that a hash everyone knows puts them all on one slot: the
    /// search of each would walk all the others.
    #[test]
    fn breaking_scripts_chosen_for_one_slot_are_found_in_a_few_steps() {
        const CHOSEN_COUNT: usize = 500;
        const LOW_BITS: u64 = (1 << 10) - 1;
        let kind = OutputScriptKind::PayToWitnessPublicKeyHash;
        let mut table = ScriptTable::new();
        for number in 0_u32.. {
            let mut payload = [0; 20];
            payload[..4].copy_from_slice(&number.to_le_bytes());
            let mut known_hash = twox_hash::XxHash64::with_seed(0);
            known_hash.write_u8(kind.code());
            known_hash.write(&payload);
            if known_hash.finish() & LOW_BITS == 0 {
                table.push(kind, &payload).unwrap();
            }
            if table.len() == CHOSEN_COUNT {
                break;
            }
        }

        let steps = steps_to_find_every_entry(&table);

        assert!(steps < CHOSEN_COUNT * 16, "{steps}");
    }

    #[test]
    fn inverse_encoded_table_decodes_to_the_same_entries() {
        let mut table = ScriptTable::new();
        table
            .push(OutputScriptKind::PayToTaproot, &[7; 32])
            .unwrap();
        table
            .push(OutputScriptKind::Verbatim, &[0x6a, 0x01, 0x02])
            .unwrap();
        table.push(OutputScriptKind::PayToAnchor, &[]).unwrap();
        table.push(OutputScriptKind::Verbatim, &[]).unwrap();
        let decoded = ScriptTable::decode(&table.encode()).unwrap();
        assert_eq!(decoded.len(), table.len());
        for position in 0..4 {
            let script_id = ScriptId(position);
            assert_eq!(decoded.entry(script_id), table.entry(script_id));
        }
    }

    #[test]
    fn neutral_pushing_a_script_twice_keeps_its_number() {
        let mut table = ScriptTable::new();
        let first = table
            .push(OutputScriptKind::PayToTaproot, &[7; 32])
            .unwrap();
        let second = table
            .push(OutputScriptKind::PayToTaproot, &[7; 32])
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn breaking_wrong_payload_size_and_oversized_script_are_refused() {
        let mut table = ScriptTable::new();
        assert_eq!(
            table.push(OutputScriptKind::PayToTaproot, &[7; 31]),
            Err(ScriptTableError::PayloadSizeMismatch {
                kind: OutputScriptKind::PayToTaproot,
                size_bytes: 31
            })
        );
        assert_eq!(
            table.push(
                OutputScriptKind::Verbatim,
                &vec![0; MAX_SCRIPT_SIZE_BYTES + 1]
            ),
            Err(ScriptTableError::ScriptAboveMaxSize {
                size_bytes: MAX_SCRIPT_SIZE_BYTES + 1
            })
        );
    }

    /// A script announced one byte too long is refused on its size, before anybody looks for its bytes:
    /// they are not even there.
    #[test]
    fn breaking_a_script_announced_too_long_is_refused_before_it_is_read() {
        let mut encoded = encoded_table_of(1, MAX_SCRIPT_SIZE_BYTES);
        let size_position = 3;
        encoded[size_position] += 1;
        encoded.truncate(size_position + 2);
        let size_bytes = MAX_SCRIPT_SIZE_BYTES + 1;
        assert_eq!(
            ScriptTable::decode(&encoded).err(),
            Some(ScriptTableError::ScriptAboveMaxSize { size_bytes })
        );
    }

    #[test]
    fn breaking_hostile_encoded_tables_are_refused_exactly() {
        assert_eq!(
            ScriptTable::decode(&[]).err(),
            Some(ScriptTableError::UnknownFormatVersion { found: None })
        );
        assert_eq!(
            ScriptTable::decode(&[SCRIPT_TABLE_FORMAT_VERSION, 0xff, 0xff, 0x03]).err(),
            Some(ScriptTableError::CountAboveTableBytes {
                count: 0xffff,
                available_bytes: 0
            })
        );
        let duplicated = [SCRIPT_TABLE_FORMAT_VERSION, 2, 9, 9];
        assert_eq!(
            ScriptTable::decode(&duplicated).err(),
            Some(ScriptTableError::DuplicateEntry {
                script_id: ScriptId(1)
            })
        );
        let unknown_kind = [SCRIPT_TABLE_FORMAT_VERSION, 1, 10];
        assert_eq!(
            ScriptTable::decode(&unknown_kind).err(),
            Some(ScriptTableError::UnknownKind { code: 10 })
        );
        let truncated = [SCRIPT_TABLE_FORMAT_VERSION, 1, 5, 0x00];
        assert_eq!(
            ScriptTable::decode(&truncated).err(),
            Some(ScriptTableError::Truncated)
        );
    }

    #[test]
    fn derived_encoding_costs_one_kind_byte_per_templated_entry() {
        let mut table = ScriptTable::new();
        table
            .push(OutputScriptKind::PayToTaproot, &[7; 32])
            .unwrap();
        table
            .push(OutputScriptKind::PayToWitnessPublicKeyHash, &[8; 20])
            .unwrap();
        assert_eq!(table.encode().len(), 1 + 1 + (1 + 32) + (1 + 20));
    }

    /// Two hashes of the same first slot that differ in their high bits.
    const SHARED_LOW_BITS: u64 = 0x0000_0000_0000_0005;
    const FIRST_HIGH_BITS: u64 = 0x1100_0000_0000_0000;
    const SECOND_HIGH_BITS: u64 = 0x2200_0000_0000_0000;
    /// The slot counts of the layouts the slot tests go through: the fewest, a small
    /// table, the mainnet's 16.8 million, and the most four-byte numbers can count.
    const SLOT_COUNTS: [u64; 4] = [8, 1 << 10, 1 << 24, 1 << 32];

    /// The tag decides between entries that start their probe at the same slot: an index
    /// whose check of the bytes accepts any entry still gives each hash its own entry.
    #[test]
    fn passing_entries_of_the_same_first_slot_are_told_apart_by_their_tag() {
        let mut index = ScriptIndex::with_capacity(4);
        let first_hash = FIRST_HIGH_BITS | SHARED_LOW_BITS;
        let second_hash = SECOND_HIGH_BITS | SHARED_LOW_BITS;
        index.place(first_hash, ScriptId(0));
        index.place(second_hash, ScriptId(1));

        let accepts_any_entry = |_: ScriptId| true;

        assert_eq!(index.find(first_hash, accepts_any_entry), Some(ScriptId(0)));
        assert_eq!(
            index.find(second_hash, accepts_any_entry),
            Some(ScriptId(1))
        );
    }

    /// A slot holds an entry's number plus one in four bytes: the number `u32::MAX` would
    /// wrap to the empty slot, so the entry before it is the last one a table takes.
    #[test]
    fn breaking_the_entry_numbered_u32_max_is_refused_as_full() {
        let last_count = usize::try_from(u32::MAX - 1).unwrap();
        let full_count = usize::try_from(u32::MAX).unwrap();

        assert_eq!(next_script_id(last_count), Ok(ScriptId(u32::MAX - 1)));
        assert_eq!(next_script_id(full_count), Err(ScriptTableError::Full));
        assert_eq!(next_script_id(full_count + 1), Err(ScriptTableError::Full));
    }

    /// Two entries of the same hash, hence of the same tag, are decided by their bytes:
    /// the index gives the one the check accepts, and none when it accepts neither.
    #[test]
    fn neutral_entries_of_the_same_hash_are_decided_by_their_bytes() {
        let mut index = ScriptIndex::with_capacity(4);
        let shared_hash = FIRST_HIGH_BITS | SHARED_LOW_BITS;
        index.place(shared_hash, ScriptId(0));
        index.place(shared_hash, ScriptId(1));

        let accepts_the_second = |script_id: ScriptId| script_id == ScriptId(1);
        let accepts_neither = |_: ScriptId| false;

        assert_eq!(
            index.find(shared_hash, accepts_the_second),
            Some(ScriptId(1))
        );
        assert_eq!(index.find(shared_hash, accepts_neither), None);
    }

    /// A slot gives back the number and the tag it was made from, at every width of the
    /// number, for the largest number an index of that width holds.
    #[test]
    fn inverse_a_slot_gives_back_its_number_and_its_tag() {
        let hash = 0xfedc_ba98_7654_3210;
        for slot_count in SLOT_COUNTS {
            let layout = SlotLayout::for_slot_count(usize::try_from(slot_count).unwrap());
            let largest_entry_count = slot_count * 7 / 8;
            let largest_number = u32::try_from(largest_entry_count - 1).unwrap();

            let slot = layout.slot_of(hash, ScriptId(largest_number));

            assert_eq!(layout.number_in(slot), Some(ScriptId(largest_number)));
            assert_eq!(layout.tag_in(slot), layout.tag_of_hash(hash));
            assert_eq!(layout.number_in(EMPTY_SLOT), None);
        }
    }

    /// The number takes the bits that count the slots, the tag the rest: 8 bits of tag
    /// for the mainnet's 16.8 million slots, none past four thousand million slots, and
    /// never a bit shared, so that a full index keeps every tag whole.
    #[test]
    fn derived_the_number_and_the_tag_share_the_four_bytes_of_a_slot() {
        let tag_bits: Vec<u32> = SLOT_COUNTS
            .iter()
            .map(|slot_count| usize::try_from(*slot_count).unwrap())
            .map(|slot_count| SlotLayout::for_slot_count(slot_count).tag_bits())
            .collect();

        assert_eq!(tag_bits, [29, 22, 8, 0]);
        assert_eq!(size_of::<u32>(), 4);
    }
}
