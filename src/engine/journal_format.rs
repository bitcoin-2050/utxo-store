// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The frames of the journal of the young zone, and how they are read back as hostile data.
//!
//! The journal holds, since the last checkpoint, what each block did to the young zone:
//! the coins it now holds, the coins it no longer holds, and the cold coins it spent
//! (tombstones). A **unit** is a run of frames closed by a commit frame; a unit counts
//! only once its commit is read, so a write cut by a crash is never half applied.
//!
//! ```text
//! frame   := payload length (u32 LE) | payload | XXH64 of the payload (u64 LE)
//! payload := kind (u8) | body
//! ```
//!
//! The length is checked against [`MAX_JOURNAL_PAYLOAD_BYTES`] before anything is allocated. A
//! unit larger than one frame (a block's undo can re-add coins with long scripts) is split over
//! several frames.

use bitcoin2050_compact_encoding::{
    AmountError, Leb128Error, MAX_LEB128_SIZE_BYTES, OutputScriptKind, PayloadSizeMismatch,
    classify_output_script, compress_amount, decompress_amount, read_leb128, write_leb128,
};
use bitcoin2050_primitives::constants::MAX_SCRIPT_SIZE_BYTES;
use bitcoin2050_primitives::{ByteReader, ScriptBytes};

use crate::coin_page::{StoredCoin, script_of};
use crate::contract::TXID_SIZE_BYTES;
use crate::contract::{Coin, OutPoint};
use crate::engine::merge_record::{MergeCommit, read_merge_commit, read_sequence};
use crate::page_record::content_checksum;
use crate::sizes::size_as_u64;

/// The largest payload of one frame: a storage choice that keeps every read small.
/// A single coin takes at most about 10 KB (a script of 10,000 bytes and its fields), so a
/// frame always holds at least one.
pub const MAX_JOURNAL_PAYLOAD_BYTES: usize = 1 << 20;
/// Bytes of the length that starts a frame.
pub(crate) const FRAME_LENGTH_SIZE_BYTES: usize = 4;
/// Bytes of the checksum that ends a frame.
pub(crate) const FRAME_CHECKSUM_SIZE_BYTES: usize = 8;
/// Bytes of a commit body: sequence, height, block hash.
const COMMIT_BODY_SIZE_BYTES: usize = 8 + 4 + 32;
/// The smallest encoded outpoint: a txid and a one-byte index.
const MIN_OUTPOINT_SIZE_BYTES: usize = TXID_SIZE_BYTES + 1;
/// The largest encoded outpoint: a txid and the five LEB128 bytes of a 32-bit index.
const MAX_OUTPOINT_SIZE_BYTES: usize = TXID_SIZE_BYTES + 5;
/// The smallest encoded coin of a group: index, height code, amount, script code.
const MIN_GROUPED_COIN_SIZE_BYTES: usize = 4;
/// The smallest group: a txid and its coin count.
const MIN_GROUP_SIZE_BYTES: usize = TXID_SIZE_BYTES + 1;
/// Room kept in a frame for the counts written before the entries.
const FRAME_HEADER_RESERVE_BYTES: usize = 16;
/// The most a payload's kind and a LEB128 count of entries take.
const PAYLOAD_HEADER_MAX_BYTES: usize = 1 + MAX_LEB128_SIZE_BYTES;
/// The most a group header takes: its txid and the LEB128 count of its coins.
const GROUP_HEADER_MAX_BYTES: usize = TXID_SIZE_BYTES + MAX_LEB128_SIZE_BYTES;

const KIND_YOUNG_COINS: u8 = 1;
pub(crate) const KIND_YOUNG_REMOVALS: u8 = 2;
pub(crate) const KIND_TOMBSTONES: u8 = 3;
const KIND_COMMIT: u8 = 4;
/// The tombstones a merge used up (`merge_record.rs`).
pub(crate) const KIND_TOMBSTONE_REMOVALS: u8 = 5;
/// The end of a merge record, with the segments it replaces.
pub(crate) const KIND_MERGE_COMMIT: u8 = 6;
/// The first frame of a journal that continues the chain.
pub(crate) const KIND_CONTINUATION: u8 = 7;
/// What says that every unit before it is on the disk for good.
const KIND_SYNCED: u8 = 8;
/// Bytes of a synced frame: length, kind, sequence, checksum.
const SYNCED_FRAME_SIZE_BYTES: usize = FRAME_LENGTH_SIZE_BYTES + 1 + 8 + FRAME_CHECKSUM_SIZE_BYTES;

/// The block a unit brings the state to: its height and its hash, as the caller names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BlockTag {
    /// Height of the block.
    pub height: u32,
    /// Hash of the block, in internal byte order; zero when the caller has none.
    pub block_hash: [u8; 32],
}

/// The end of a unit: the state it leaves is the one after `tag`, number `sequence`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitCommit {
    /// Units committed since the engine was created, this one included.
    pub sequence: u64,
    /// The block the state stands after.
    pub tag: BlockTag,
}

/// What one unit does to the young zone, as net changes: applying it twice changes
/// nothing more, and its parts may be applied in any order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitDelta {
    /// Coins the young zone holds after the unit (new or replaced).
    pub young_coins: Vec<StoredCoin>,
    /// Coins the young zone held before the unit and no longer holds.
    pub young_removals: Vec<OutPoint>,
    /// Cold coins spent by the unit.
    pub tombstones: Vec<OutPoint>,
}

/// One frame of the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalFrame {
    /// Coins the young zone holds.
    YoungCoins(Vec<StoredCoin>),
    /// Coins the young zone no longer holds.
    YoungRemovals(Vec<OutPoint>),
    /// Cold coins spent.
    Tombstones(Vec<OutPoint>),
    /// The end of a unit.
    Commit(UnitCommit),
    /// Cold coins whose tombstones a merge used up.
    TombstoneRemovals(Vec<OutPoint>),
    /// The end of a merge record: the segment it replaces and its replacements.
    MergeCommit(MergeCommit),
    /// The first frame of a journal that continues the chain: the sequence of its first
    /// unit.
    Continuation {
        /// The sequence of the file's first unit.
        first_sequence: u64,
    },
    /// Written once a sync has ended: every unit up to this one is on the disk for good. Where
    /// one follows damage, no crash did it.
    Synced {
        /// The last unit synced.
        sequence: u64,
    },
}

/// Why a frame was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalFrameError {
    /// The bytes end inside the frame: a write cut by a crash, or a damaged tail.
    Truncated {
        /// Bytes the frame needs.
        needed_bytes: usize,
        /// Bytes available.
        available_bytes: usize,
    },
    /// The announced payload is empty, or above 1 MiB, the largest one written.
    PayloadSizeOutOfBounds {
        /// The size announced.
        announced_bytes: u32,
    },
    /// The checksum does not match the payload.
    ChecksumMismatch {
        /// The checksum stored.
        stored: u64,
        /// The checksum of the payload read.
        computed: u64,
    },
    /// A frame kind no writer uses.
    UnknownFrameKind {
        /// The code read.
        code: u8,
    },
    /// A count or a size is malformed.
    Leb128(Leb128Error),
    /// A count announces more entries than the bytes that follow can hold.
    CountAboveBodyBytes {
        /// The count read.
        count: u64,
        /// Bytes after it.
        available_bytes: usize,
    },
    /// A group of coins announces none.
    EmptyGroup,
    /// The body ends inside an entry.
    BodyTruncated,
    /// Bytes follow the last entry of the body.
    TrailingBodyBytes {
        /// Bytes left.
        unread_bytes: usize,
    },
    /// An output index or a height that does not fit 32 bits.
    ValueAboveU32 {
        /// The value read.
        value: u64,
    },
    /// An amount that does not decompress to at most 21 million coins.
    Amount(AmountError),
    /// A script kind code that no kind uses.
    UnknownScriptKind {
        /// The code read.
        code: u8,
    },
    /// The payload of a script has not the size of its kind.
    Script(PayloadSizeMismatch),
    /// A verbatim script longer than 10,000 bytes.
    ScriptAboveMaxSize {
        /// The size announced.
        size_bytes: u64,
    },
    /// A merge commit that replaces its segment by none: every range keeps a segment.
    NoReplacement,
    /// A segment bound longer than a key.
    LowerBoundAboveKeySize {
        /// The length read.
        length_bytes: u64,
    },
}

/// Why frames could not be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalEncodeError {
    /// An amount above 21 million coins: no such coin exists.
    Amount {
        /// The coin.
        outpoint: OutPoint,
        /// Why.
        error: AmountError,
    },
    /// A script longer than 10,000 bytes: such an output never enters the set.
    ScriptAboveMaxSize {
        /// The coin.
        outpoint: OutPoint,
        /// Bytes of its script.
        size_bytes: usize,
    },
}

/// The frame that says that every unit up to `sequence` is on the disk for good.
#[must_use]
#[allow(
    unreachable_pub,
    reason = "exported to the tests alone, with the feature `test-support`"
)]
pub fn encode_synced(sequence: u64) -> Vec<u8> {
    let mut payload = vec![KIND_SYNCED];
    payload.extend_from_slice(&sequence.to_le_bytes());
    let mut frame = Vec::with_capacity(SYNCED_FRAME_SIZE_BYTES);
    seal_frame_into(&mut frame, &payload);
    frame
}

/// The last unit that a whole synced frame anywhere in `bytes` names. Damage may have changed the
/// lengths that lead from a frame to the next: each byte is tried.
pub(crate) fn last_synced_in(bytes: &[u8]) -> Option<u64> {
    let mut last = None;
    for candidate in bytes.windows(SYNCED_FRAME_SIZE_BYTES) {
        if candidate.get(FRAME_LENGTH_SIZE_BYTES) != Some(&KIND_SYNCED) {
            continue;
        }
        if let Ok((JournalFrame::Synced { sequence }, SYNCED_FRAME_SIZE_BYTES)) =
            decode_journal_frame(candidate)
        {
            last = last.max(Some(sequence));
        }
    }
    last
}

/// Seals `payload` into a frame at the end of `output`.
pub(crate) fn seal_frame_into(output: &mut Vec<u8>, payload: &[u8]) {
    let length = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    output.extend_from_slice(&length.to_le_bytes());
    output.extend_from_slice(payload);
    output.extend_from_slice(&content_checksum(payload).to_le_bytes());
}

/// A unit's net change that borrows its coins: what a block writes without copying them.
/// Coins of one transaction that come one after the other share their txid in the frame.
#[derive(Debug, Default)]
pub(crate) struct UnitChange<'coins> {
    pub(crate) young_coins: Vec<(OutPoint, &'coins Coin)>,
    pub(crate) young_removals: Vec<OutPoint>,
    pub(crate) tombstones: Vec<OutPoint>,
}

/// The frames of one unit: its delta split under the payload bound, then its commit. The
/// coins are sorted first, so that the outputs of each transaction share their txid.
///
/// # Errors
///
/// A coin no set can hold: [`JournalEncodeError`].
#[cfg(any(test, feature = "test-support"))]
pub fn encode_unit(delta: &UnitDelta, commit: UnitCommit) -> Result<Vec<u8>, JournalEncodeError> {
    let mut young_coins: Vec<(OutPoint, &Coin)> = delta
        .young_coins
        .iter()
        .map(|stored| (stored.outpoint, &stored.coin))
        .collect();
    young_coins.sort_unstable_by_key(|(outpoint, _)| *outpoint);
    let change = UnitChange {
        young_coins,
        young_removals: delta.young_removals.clone(),
        tombstones: delta.tombstones.clone(),
    };
    encode_unit_change(&change, commit)
}

/// The frames of one unit, its coins in the order given.
///
/// # Errors
///
/// A coin no set can hold: [`JournalEncodeError`].
pub(crate) fn encode_unit_change(
    change: &UnitChange<'_>,
    commit: UnitCommit,
) -> Result<Vec<u8>, JournalEncodeError> {
    let mut unit_bytes = Vec::new();
    for payload in coin_payloads(&change.young_coins)? {
        seal_frame_into(&mut unit_bytes, &payload);
    }
    for payload in outpoint_payloads(KIND_YOUNG_REMOVALS, &change.young_removals) {
        seal_frame_into(&mut unit_bytes, &payload);
    }
    for payload in outpoint_payloads(KIND_TOMBSTONES, &change.tombstones) {
        seal_frame_into(&mut unit_bytes, &payload);
    }
    seal_frame_into(&mut unit_bytes, &commit_payload(commit));
    Ok(unit_bytes)
}

fn commit_payload(commit: UnitCommit) -> Vec<u8> {
    let mut payload = Vec::with_capacity(1 + COMMIT_BODY_SIZE_BYTES);
    payload.push(KIND_COMMIT);
    payload.extend_from_slice(&commit.sequence.to_le_bytes());
    payload.extend_from_slice(&commit.tag.height.to_le_bytes());
    payload.extend_from_slice(&commit.tag.block_hash);
    payload
}

/// Outpoint lists, as many payloads as the bound needs; none for an empty list.
pub(crate) fn outpoint_payloads(kind: u8, outpoints: &[OutPoint]) -> Vec<Vec<u8>> {
    let mut payloads = Vec::new();
    let mut entries = Vec::new();
    let mut entry_count = 0_usize;
    for outpoint in outpoints {
        if entries.len() + MAX_OUTPOINT_SIZE_BYTES + FRAME_HEADER_RESERVE_BYTES
            > MAX_JOURNAL_PAYLOAD_BYTES
        {
            payloads.push(counted_payload(kind, entry_count, &entries));
            entries.clear();
            entry_count = 0;
        }
        write_outpoint(&mut entries, outpoint);
        entry_count += 1;
    }
    if entry_count > 0 {
        payloads.push(counted_payload(kind, entry_count, &entries));
    }
    payloads
}

fn counted_payload(kind: u8, count: usize, entries: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(entries.len() + FRAME_HEADER_RESERVE_BYTES);
    payload.push(kind);
    write_leb128(&mut payload, size_as_u64(count));
    payload.extend_from_slice(entries);
    payload
}

fn write_outpoint(output: &mut Vec<u8>, outpoint: &OutPoint) {
    output.extend_from_slice(&outpoint.txid);
    write_leb128(output, u64::from(outpoint.output_index));
}

/// The coins, consecutive ones of one txid grouped, as many payloads as the bound needs.
fn coin_payloads(coins: &[(OutPoint, &Coin)]) -> Result<Vec<Vec<u8>>, JournalEncodeError> {
    let mut writer = GroupedCoinWriter::default();
    for (outpoint, coin) in coins {
        writer.push(outpoint, coin)?;
    }
    Ok(writer.finish())
}

/// Builds payloads of coins grouped by txid.
#[derive(Default)]
struct GroupedCoinWriter {
    payloads: Vec<Vec<u8>>,
    /// Groups closed in the current payload, and their bytes.
    closed_group_count: usize,
    closed_groups: Vec<u8>,
    /// The group being filled: its txid, coin count and coin bytes.
    open_txid: Option<[u8; 32]>,
    open_coin_count: usize,
    open_coins: Vec<u8>,
}

impl GroupedCoinWriter {
    fn push(&mut self, outpoint: &OutPoint, coin: &Coin) -> Result<(), JournalEncodeError> {
        let mut coin_bytes = Vec::new();
        encode_grouped_coin(&mut coin_bytes, outpoint, coin)?;
        if self.payload_bytes_with(outpoint, coin_bytes.len()) > MAX_JOURNAL_PAYLOAD_BYTES {
            self.close_group();
            self.close_payload();
        }
        if self.open_txid != Some(outpoint.txid) {
            self.close_group();
            self.open_txid = Some(outpoint.txid);
        }
        self.open_coins.extend_from_slice(&coin_bytes);
        self.open_coin_count += 1;
        Ok(())
    }

    /// The payload's size, at most, once the coin of `outpoint` (of `coin_size_bytes`) is
    /// added: the kind and the group count, the closed groups, then the open group and,
    /// when the coin starts a new one, the new group, each with its txid and the largest
    /// count.
    fn payload_bytes_with(&self, outpoint: &OutPoint, coin_size_bytes: usize) -> usize {
        let open_group_bytes = match self.open_txid {
            Some(_) => GROUP_HEADER_MAX_BYTES + self.open_coins.len(),
            None => 0,
        };
        let starts_a_group = self.open_txid != Some(outpoint.txid);
        let new_group_bytes = if starts_a_group {
            GROUP_HEADER_MAX_BYTES
        } else {
            0
        };
        PAYLOAD_HEADER_MAX_BYTES
            + self.closed_groups.len()
            + open_group_bytes
            + new_group_bytes
            + coin_size_bytes
    }

    fn close_group(&mut self) {
        let Some(txid) = self.open_txid.take() else {
            return;
        };
        self.closed_groups.extend_from_slice(&txid);
        write_leb128(&mut self.closed_groups, size_as_u64(self.open_coin_count));
        self.closed_groups.append(&mut self.open_coins);
        self.open_coin_count = 0;
        self.closed_group_count += 1;
    }

    fn close_payload(&mut self) {
        if self.closed_group_count == 0 {
            return;
        }
        let payload = counted_payload(
            KIND_YOUNG_COINS,
            self.closed_group_count,
            &self.closed_groups,
        );
        self.payloads.push(payload);
        self.closed_groups.clear();
        self.closed_group_count = 0;
    }

    fn finish(mut self) -> Vec<Vec<u8>> {
        self.close_group();
        self.close_payload();
        self.payloads
    }
}

fn encode_grouped_coin(
    output: &mut Vec<u8>,
    outpoint: &OutPoint,
    coin: &Coin,
) -> Result<(), JournalEncodeError> {
    let script = &coin.script_pubkey;
    if script.len() > MAX_SCRIPT_SIZE_BYTES {
        return Err(JournalEncodeError::ScriptAboveMaxSize {
            outpoint: *outpoint,
            size_bytes: script.len(),
        });
    }
    let compressed_amount =
        compress_amount(coin.amount_sats).map_err(|error| JournalEncodeError::Amount {
            outpoint: *outpoint,
            error,
        })?;
    let height_code = (u64::from(coin.height) << 1) | u64::from(coin.is_coinbase);
    write_leb128(output, u64::from(outpoint.output_index));
    write_leb128(output, height_code);
    write_leb128(output, compressed_amount);
    let classified = classify_output_script(script);
    output.push(classified.kind.code());
    if classified.kind == OutputScriptKind::Verbatim {
        write_leb128(output, size_as_u64(classified.stored_bytes.len()));
    }
    output.extend_from_slice(classified.stored_bytes);
    Ok(())
}

/// Reads the frame at the start of `bytes`: the frame and the bytes it took.
///
/// # Errors
///
/// Any [`JournalFrameError`].
pub fn decode_journal_frame(bytes: &[u8]) -> Result<(JournalFrame, usize), JournalFrameError> {
    let payload = frame_payload(bytes)?;
    let frame_size_bytes = FRAME_LENGTH_SIZE_BYTES + payload.len() + FRAME_CHECKSUM_SIZE_BYTES;
    Ok((decode_payload(payload)?, frame_size_bytes))
}

/// The payload size a frame announces, checked against its bounds: what a reader must
/// read after the length.
///
/// # Errors
///
/// [`JournalFrameError::PayloadSizeOutOfBounds`].
pub(crate) fn announced_payload_size(length_bytes: [u8; 4]) -> Result<usize, JournalFrameError> {
    let announced_bytes = u32::from_le_bytes(length_bytes);
    let payload_size = usize::try_from(announced_bytes).unwrap_or(usize::MAX);
    if payload_size == 0 || payload_size > MAX_JOURNAL_PAYLOAD_BYTES {
        return Err(JournalFrameError::PayloadSizeOutOfBounds { announced_bytes });
    }
    Ok(payload_size)
}

fn frame_payload(bytes: &[u8]) -> Result<&[u8], JournalFrameError> {
    let truncated = |needed_bytes| JournalFrameError::Truncated {
        needed_bytes,
        available_bytes: bytes.len(),
    };
    let (length_part, after_length) = bytes
        .split_first_chunk::<FRAME_LENGTH_SIZE_BYTES>()
        .ok_or(truncated(FRAME_LENGTH_SIZE_BYTES))?;
    let payload_size = announced_payload_size(*length_part)?;
    let frame_size = FRAME_LENGTH_SIZE_BYTES + payload_size + FRAME_CHECKSUM_SIZE_BYTES;
    let (payload, after_payload) = after_length
        .split_at_checked(payload_size)
        .ok_or(truncated(frame_size))?;
    let (checksum_part, _) = after_payload
        .split_first_chunk::<FRAME_CHECKSUM_SIZE_BYTES>()
        .ok_or(truncated(frame_size))?;
    let stored = u64::from_le_bytes(*checksum_part);
    let computed = content_checksum(payload);
    if stored != computed {
        return Err(JournalFrameError::ChecksumMismatch { stored, computed });
    }
    Ok(payload)
}

/// Decodes a checked payload.
///
/// # Errors
///
/// Any body error of [`JournalFrameError`].
pub(crate) fn decode_payload(payload: &[u8]) -> Result<JournalFrame, JournalFrameError> {
    let Some((&kind, body)) = payload.split_first() else {
        return Err(JournalFrameError::BodyTruncated);
    };
    let mut reader = ByteReader::new(body);
    let frame = match kind {
        KIND_YOUNG_COINS => JournalFrame::YoungCoins(read_grouped_coins(&mut reader)?),
        KIND_YOUNG_REMOVALS => JournalFrame::YoungRemovals(read_outpoints(&mut reader)?),
        KIND_TOMBSTONES => JournalFrame::Tombstones(read_outpoints(&mut reader)?),
        KIND_COMMIT => JournalFrame::Commit(read_commit(&mut reader)?),
        KIND_TOMBSTONE_REMOVALS => JournalFrame::TombstoneRemovals(read_outpoints(&mut reader)?),
        KIND_MERGE_COMMIT => JournalFrame::MergeCommit(read_merge_commit(&mut reader)?),
        KIND_CONTINUATION => JournalFrame::Continuation {
            first_sequence: read_sequence(&mut reader)?,
        },
        KIND_SYNCED => JournalFrame::Synced {
            sequence: read_sequence(&mut reader)?,
        },
        code => return Err(JournalFrameError::UnknownFrameKind { code }),
    };
    let unread_bytes = reader.unread_byte_count();
    if unread_bytes != 0 {
        return Err(JournalFrameError::TrailingBodyBytes { unread_bytes });
    }
    Ok(frame)
}

fn read_commit(reader: &mut ByteReader<'_>) -> Result<UnitCommit, JournalFrameError> {
    let sequence = reader
        .read_u64_le()
        .map_err(|_| JournalFrameError::BodyTruncated)?;
    let height = reader
        .read_u32_le()
        .map_err(|_| JournalFrameError::BodyTruncated)?;
    let block_hash = reader
        .read_array::<32>()
        .map_err(|_| JournalFrameError::BodyTruncated)?;
    Ok(UnitCommit {
        sequence,
        tag: BlockTag { height, block_hash },
    })
}

/// A count, refused before any allocation when the bytes after it cannot hold that many
/// entries of at least `min_entry_size_bytes`.
pub(crate) fn read_bounded_count(
    reader: &mut ByteReader<'_>,
    min_entry_size_bytes: usize,
) -> Result<usize, JournalFrameError> {
    let count = read_leb128(reader).map_err(JournalFrameError::Leb128)?;
    let available_bytes = reader.unread_byte_count();
    let max_count = size_as_u64(available_bytes / min_entry_size_bytes);
    if count > max_count {
        return Err(JournalFrameError::CountAboveBodyBytes {
            count,
            available_bytes,
        });
    }
    usize::try_from(count).map_err(|_| JournalFrameError::CountAboveBodyBytes {
        count,
        available_bytes,
    })
}

fn read_u32_value(reader: &mut ByteReader<'_>) -> Result<u32, JournalFrameError> {
    let value = read_leb128(reader).map_err(JournalFrameError::Leb128)?;
    u32::try_from(value).map_err(|_| JournalFrameError::ValueAboveU32 { value })
}

fn read_txid(reader: &mut ByteReader<'_>) -> Result<[u8; 32], JournalFrameError> {
    reader
        .read_array::<TXID_SIZE_BYTES>()
        .map_err(|_| JournalFrameError::BodyTruncated)
}

pub(crate) fn read_outpoints(
    reader: &mut ByteReader<'_>,
) -> Result<Vec<OutPoint>, JournalFrameError> {
    let count = read_bounded_count(reader, MIN_OUTPOINT_SIZE_BYTES)?;
    let mut outpoints = Vec::with_capacity(count);
    for _ in 0..count {
        let txid = read_txid(reader)?;
        let output_index = read_u32_value(reader)?;
        outpoints.push(OutPoint { txid, output_index });
    }
    Ok(outpoints)
}

fn read_grouped_coins(reader: &mut ByteReader<'_>) -> Result<Vec<StoredCoin>, JournalFrameError> {
    let group_count = read_bounded_count(reader, MIN_GROUP_SIZE_BYTES)?;
    let mut coins = Vec::new();
    for _ in 0..group_count {
        let txid = read_txid(reader)?;
        let coin_count = read_bounded_count(reader, MIN_GROUPED_COIN_SIZE_BYTES)?;
        if coin_count == 0 {
            return Err(JournalFrameError::EmptyGroup);
        }
        coins.reserve(coin_count);
        for _ in 0..coin_count {
            coins.push(read_grouped_coin(reader, txid)?);
        }
    }
    Ok(coins)
}

fn read_grouped_coin(
    reader: &mut ByteReader<'_>,
    txid: [u8; 32],
) -> Result<StoredCoin, JournalFrameError> {
    let output_index = read_u32_value(reader)?;
    let height_code = read_leb128(reader).map_err(JournalFrameError::Leb128)?;
    let height = u32::try_from(height_code >> 1)
        .map_err(|_| JournalFrameError::ValueAboveU32 { value: height_code })?;
    let compressed_amount = read_leb128(reader).map_err(JournalFrameError::Leb128)?;
    let amount_sats = decompress_amount(compressed_amount).map_err(JournalFrameError::Amount)?;
    let script_pubkey = read_script(reader)?;
    Ok(StoredCoin {
        outpoint: OutPoint { txid, output_index },
        coin: Coin {
            height,
            is_coinbase: height_code & 1 == 1,
            amount_sats,
            script_pubkey,
        },
    })
}

fn read_script(reader: &mut ByteReader<'_>) -> Result<ScriptBytes, JournalFrameError> {
    let code = reader
        .read_u8()
        .map_err(|_| JournalFrameError::BodyTruncated)?;
    let kind =
        OutputScriptKind::from_code(code).ok_or(JournalFrameError::UnknownScriptKind { code })?;
    let stored_size_bytes = if let Some(payload_size_bytes) = kind.payload_size_bytes() {
        payload_size_bytes
    } else {
        let size_bytes = read_leb128(reader).map_err(JournalFrameError::Leb128)?;
        if size_bytes > size_as_u64(MAX_SCRIPT_SIZE_BYTES) {
            return Err(JournalFrameError::ScriptAboveMaxSize { size_bytes });
        }
        usize::try_from(size_bytes).unwrap_or(usize::MAX)
    };
    let stored_bytes = reader
        .read_bytes(stored_size_bytes)
        .map_err(|_| JournalFrameError::BodyTruncated)?;
    script_of(kind, stored_bytes).map_err(JournalFrameError::Script)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        reason = "helpers of the tests: a failure is the test failure, with its location"
    )]

    use super::{
        GroupedCoinWriter, KIND_TOMBSTONES, MAX_JOURNAL_PAYLOAD_BYTES, announced_payload_size,
        outpoint_payloads,
    };
    use crate::contract::{Coin, OutPoint};

    fn outpoint(txid_byte: u8, output_index: u32) -> OutPoint {
        OutPoint {
            txid: [txid_byte; 32],
            output_index,
        }
    }

    fn coin_of(script_size_bytes: usize) -> Coin {
        Coin {
            height: 900_000,
            is_coinbase: false,
            amount_sats: 12_345,
            script_pubkey: vec![0x51; script_size_bytes].into(),
        }
    }

    /// Outpoints of 33 and 37 bytes: a payload takes one more as long as the largest fits with the 16
    /// bytes kept for the counts, up to the last byte, and none passes what a reader accepts.
    #[test]
    fn derived_a_payload_of_outpoints_is_filled_up_to_its_bound() {
        const LARGE_COUNT: usize = 20_000;
        const MOST_BEFORE_ONE_MORE: usize = MAX_JOURNAL_PAYLOAD_BYTES - 16 - 37;
        // The kind and a count of three bytes come before the entries.
        const BEFORE_THE_ENTRIES: usize = 1 + 3;
        for (small_count, large_count, entries_bytes, takes_one_more) in [
            (31_751, 20, MOST_BEFORE_ONE_MORE, true),
            (31_760, 12, MOST_BEFORE_ONE_MORE + 1, false),
        ] {
            assert_eq!(small_count * 33 + large_count * 37, entries_bytes);
            let mut outpoints = vec![outpoint(1, 0); small_count];
            outpoints.extend(vec![outpoint(1, u32::MAX); LARGE_COUNT]);
            let payloads = outpoint_payloads(KIND_TOMBSTONES, &outpoints);
            let in_the_first = large_count + usize::from(takes_one_more);
            let first_bytes = BEFORE_THE_ENTRIES + small_count * 33 + in_the_first * 37;
            let second_bytes = BEFORE_THE_ENTRIES + (LARGE_COUNT - in_the_first) * 37;
            let sizes: Vec<usize> = payloads.iter().map(Vec::len).collect();
            assert_eq!(sizes, [first_bytes, second_bytes]);
        }
    }

    /// What a payload would take with one more coin counts every part once, the counts at their widest: ten
    /// bytes, and a kind or a txid before each.
    #[test]
    fn derived_the_size_of_a_payload_of_coins_counts_every_part_once() {
        const PAYLOAD_HEADER_BYTES: usize = 1 + 10;
        const GROUP_HEADER_BYTES: usize = 32 + 10;
        let mut writer = GroupedCoinWriter::default();
        let first_size = writer.payload_bytes_with(&outpoint(1, 0), 100);
        assert_eq!(first_size, PAYLOAD_HEADER_BYTES + GROUP_HEADER_BYTES + 100);
        for (txid_byte, output_index) in [(1, 0), (1, 1), (2, 0)] {
            let coin = coin_of(50);
            writer
                .push(&outpoint(txid_byte, output_index), &coin)
                .unwrap();
        }
        let (closed_bytes, open_bytes) = (writer.closed_groups.len(), writer.open_coins.len());
        assert!(closed_bytes > 0 && open_bytes > 0);
        let in_the_open_group =
            PAYLOAD_HEADER_BYTES + closed_bytes + GROUP_HEADER_BYTES + open_bytes + 100;
        assert_eq!(
            writer.payload_bytes_with(&outpoint(2, 1), 100),
            in_the_open_group
        );
        assert_eq!(
            writer.payload_bytes_with(&outpoint(3, 0), 100),
            in_the_open_group + GROUP_HEADER_BYTES
        );
    }

    /// The coin that brings a payload to its bound is still in it; the next one opens another.
    #[test]
    fn neutral_a_payload_of_coins_is_filled_to_its_last_byte() {
        const LARGEST_SCRIPT_BYTES: usize = 10_000;
        // The index, the height, the amount, the kind and the size of the script, before the script.
        const BEFORE_A_SCRIPT_BYTES: usize = 1 + 3 + 3 + 1 + 2;
        let mut writer = GroupedCoinWriter::default();
        for output_index in 0..104 {
            let coin = coin_of(LARGEST_SCRIPT_BYTES);
            writer.push(&outpoint(1, output_index), &coin).unwrap();
        }
        let next = outpoint(1, 104);
        let room_bytes = MAX_JOURNAL_PAYLOAD_BYTES - writer.payload_bytes_with(&next, 0);
        let filling = coin_of(room_bytes - BEFORE_A_SCRIPT_BYTES);
        writer.push(&next, &filling).unwrap();
        assert_eq!(
            writer.payload_bytes_with(&next, 0),
            MAX_JOURNAL_PAYLOAD_BYTES
        );
        assert_eq!(writer.payloads.len(), 0);
        writer.push(&outpoint(1, 105), &coin_of(1)).unwrap();
        assert_eq!(writer.payloads.len(), 1);
    }

    #[test]
    fn neutral_the_largest_payload_is_announced() {
        let announced = |size_bytes: usize| {
            let size_bytes = u32::try_from(size_bytes).unwrap();
            announced_payload_size(size_bytes.to_le_bytes())
        };
        assert_eq!(
            announced(MAX_JOURNAL_PAYLOAD_BYTES),
            Ok(MAX_JOURNAL_PAYLOAD_BYTES)
        );
        assert!(announced(MAX_JOURNAL_PAYLOAD_BYTES + 1).is_err());
    }
}
