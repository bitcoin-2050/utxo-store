// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Pages of coins, as they are on the disk.
//!
//! A page holds coins in the order given; consecutive coins of the same transaction form
//! a group that stores the txid once and, when they agree (always, outside the two BIP30
//! duplicate coinbases), the height and coinbase flag once. Output indices and kinds go to
//! the structure stream, compressed amounts to their own, script payloads to theirs.
//!
//! With a [`ScriptTable`], a script the table holds is stored as a reference to it (code
//! [`SHARED_SCRIPT_CODE`] and the LEB128 number of the entry) instead of its payload.

use bitcoin2050_compact_encoding::{
    AmountError, ContainerError, MAX_LEB128_SIZE_BYTES, OutputScriptKind, PayloadSizeMismatch,
    StreamCursor, StreamReadError, classify_output_script, compress_amount, decompress_amount,
    leb128_size_bytes, open_container, write_container, write_leb128,
};
use bitcoin2050_primitives::ScriptBytes;
use bitcoin2050_primitives::constants::MAX_SCRIPT_SIZE_BYTES;

use crate::contract::{Coin, OutPoint, TXID_SIZE_BYTES};
use crate::script_table::{ScriptId, ScriptTable};
use crate::sizes::size_as_u64;

mod groups;

pub(crate) use groups::PageGroups;
#[cfg(any(test, feature = "test-support"))]
pub use groups::find_coin_by_groups;

/// Format byte of a coin page.
pub const COIN_PAGE_FORMAT_VERSION: u8 = 1;

/// The streams of a coin page, in container order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CoinPageStream {
    /// Group headers, heights, output indices, script kinds, verbatim lengths.
    Structure,
    /// One txid per group.
    Txids,
    /// Compressed amounts, LEB128.
    Amounts,
    /// Payloads of templated scripts.
    ScriptPayloads,
    /// Scripts that match no template.
    Verbatim,
}

const COIN_PAGE_STREAM_COUNT: usize = 5;

/// Largest coin page: a storage choice, not a consensus value. It holds any one storable
/// coin, whose script is at most `MAX_SCRIPT_SIZE_BYTES` (10,000 bytes), with room to spare;
/// `derived_largest_storable_coin_fits_a_page` checks it. Pages are built far smaller
/// (a few kilobytes) so that reading one coin decodes little.
pub const MAX_COIN_PAGE_SIZE_BYTES: usize = 1 << 16;

/// The script code of a page that refers to an entry of the script table; the codes of
/// [`OutputScriptKind`] stop at 9.
pub const SHARED_SCRIPT_CODE: u8 = 10;

/// The low bit of a group header: the coins of the group do not share one height code.
const MIXED_HEIGHTS_FLAG: u64 = 1;

/// One coin and where it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCoin {
    /// The output.
    pub outpoint: OutPoint,
    /// What it holds.
    pub coin: Coin,
}

/// Why coins could not be put in a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoinPageEncodeError {
    /// The amount is above 21 million coins: no such coin exists.
    Amount {
        /// The coin.
        outpoint: OutPoint,
        /// Why.
        error: AmountError,
    },
    /// The script is longer than `MAX_SCRIPT_SIZE_BYTES`: such an output is unspendable and
    /// never enters the set ([`is_unspendable`](crate::is_unspendable)).
    ScriptAboveMaxSize {
        /// The coin.
        outpoint: OutPoint,
        /// Bytes of its script.
        size_bytes: usize,
    },
    /// The page would be larger than a page may be, 65,536 bytes: the caller splits it.
    PageAboveMaxSize {
        /// Bytes of the encoded page.
        size_bytes: usize,
    },
}

/// Why a page could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoinPageDecodeError {
    /// The container is malformed.
    Container(ContainerError),
    /// A stream is truncated, holds a malformed value, or is not used up.
    Stream(StreamReadError<CoinPageStream>),
    /// A group announces no coin.
    EmptyGroup,
    /// A script kind code that no kind uses.
    UnknownOutputScriptKind {
        /// The code read.
        code: u8,
    },
    /// A height code whose height does not fit 32 bits.
    HeightAboveU32 {
        /// The height code read.
        height_code: u64,
    },
    /// The payload of a script has not the size of its kind.
    Script(PayloadSizeMismatch),
    /// An amount that does not decompress to at most 21 million coins.
    Amount(AmountError),
    /// A verbatim script longer than 10,000 bytes.
    ScriptAboveMaxSize {
        /// The announced size.
        size_bytes: usize,
    },
    /// The page refers to the script table, but no table was given.
    SharedScriptWithoutTable {
        /// The number of the entry referred to.
        entry_number: u64,
    },
    /// The page refers to an entry the table does not have.
    UnknownSharedScript {
        /// The number of the entry referred to.
        entry_number: u64,
    },
}

impl From<StreamReadError<CoinPageStream>> for CoinPageDecodeError {
    fn from(error: StreamReadError<CoinPageStream>) -> Self {
        CoinPageDecodeError::Stream(error)
    }
}

/// The height shifted left, the coinbase flag in the low bit.
fn height_code_of(coin: &Coin) -> u64 {
    (u64::from(coin.height) << 1) | u64::from(coin.is_coinbase)
}

/// A coin's script as a page stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RawScript<'bytes> {
    /// A reference to an entry of the script table.
    Shared(ScriptId),
    /// The script's kind and its stored bytes (payload of a template, or the script).
    Inline {
        kind: OutputScriptKind,
        stored_bytes: &'bytes [u8],
    },
}

/// A coin as a page stores it: what a merge copies from page to page without rebuilding
/// the coin, its script or its amount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawCoin<'bytes> {
    pub(crate) outpoint: OutPoint,
    pub(crate) height_code: u64,
    pub(crate) compressed_amount: u64,
    pub(crate) script: RawScript<'bytes>,
}

impl<'bytes> RawCoin<'bytes> {
    /// The stored form of `stored`, its script a reference when `table` holds it.
    pub(crate) fn of_stored(
        stored: &'bytes StoredCoin,
        table: Option<&ScriptTable>,
    ) -> Result<RawCoin<'bytes>, CoinPageEncodeError> {
        RawCoin::of_coin(stored.outpoint, &stored.coin, table)
    }

    /// The stored form of `coin` at `outpoint`, its script a reference when `table` holds
    /// it: what a run written from a cache encodes, its coins borrowed, not copied.
    pub(crate) fn of_coin(
        outpoint: OutPoint,
        coin: &'bytes Coin,
        table: Option<&ScriptTable>,
    ) -> Result<RawCoin<'bytes>, CoinPageEncodeError> {
        let script = &coin.script_pubkey;
        if script.len() > MAX_SCRIPT_SIZE_BYTES {
            return Err(CoinPageEncodeError::ScriptAboveMaxSize {
                outpoint,
                size_bytes: script.len(),
            });
        }
        let compressed_amount = compress_amount(coin.amount_sats)
            .map_err(|error| CoinPageEncodeError::Amount { outpoint, error })?;
        let classified = classify_output_script(script);
        let shared_id =
            table.and_then(|table| table.id_of(classified.kind, classified.stored_bytes));
        let raw_script = match shared_id {
            Some(script_id) => RawScript::Shared(script_id),
            None => RawScript::Inline {
                kind: classified.kind,
                stored_bytes: classified.stored_bytes,
            },
        };
        Ok(RawCoin {
            outpoint,
            height_code: height_code_of(coin),
            compressed_amount,
            script: raw_script,
        })
    }

    /// The coin, its script rebuilt (through `table` for a reference).
    pub(crate) fn to_coin(self, table: Option<&ScriptTable>) -> Result<Coin, CoinPageDecodeError> {
        let height_code = self.height_code;
        let height = u32::try_from(height_code >> 1)
            .map_err(|_| CoinPageDecodeError::HeightAboveU32 { height_code })?;
        let amount_sats =
            decompress_amount(self.compressed_amount).map_err(CoinPageDecodeError::Amount)?;
        let (kind, stored_bytes) = resolve_script(self.script, table)?;
        let script_pubkey = script_of(kind, stored_bytes).map_err(CoinPageDecodeError::Script)?;
        Ok(Coin {
            height,
            is_coinbase: height_code & 1 == 1,
            amount_sats,
            script_pubkey,
        })
    }

    /// The same coin as a page on the table `new_table` stores it, when its own page is on the table `old_table`:
    /// its script a reference when `new_table` holds it.
    pub(crate) fn moved_between(
        self,
        old_table: &'bytes ScriptTable,
        new_table: &ScriptTable,
    ) -> Result<RawCoin<'bytes>, CoinPageDecodeError> {
        let (kind, stored_bytes) = resolve_script(self.script, Some(old_table))?;
        let script = match new_table.id_of(kind, stored_bytes) {
            Some(script_id) => RawScript::Shared(script_id),
            None => RawScript::Inline { kind, stored_bytes },
        };
        Ok(RawCoin { script, ..self })
    }

    /// Checks what `to_coin` checks, without building the coin: what a merge needs before
    /// it copies a coin read back from disk.
    fn check(self) -> Result<(), CoinPageDecodeError> {
        let height_code = self.height_code;
        if u32::try_from(height_code >> 1).is_err() {
            return Err(CoinPageDecodeError::HeightAboveU32 { height_code });
        }
        decompress_amount(self.compressed_amount).map_err(CoinPageDecodeError::Amount)?;
        Ok(())
    }

    /// Bytes of the coin's script fields in the structure stream: its code, then the
    /// reference or the verbatim length.
    fn script_structure_bytes(self) -> usize {
        match self.script {
            RawScript::Shared(script_id) => 1 + leb128_size_bytes(u64::from(script_id.0)),
            RawScript::Inline {
                kind: OutputScriptKind::Verbatim,
                stored_bytes,
            } => 1 + leb128_size_bytes(size_as_u64(stored_bytes.len())),
            RawScript::Inline { .. } => 1,
        }
    }
}

fn resolve_script<'bytes>(
    script: RawScript<'bytes>,
    table: Option<&'bytes ScriptTable>,
) -> Result<(OutputScriptKind, &'bytes [u8]), CoinPageDecodeError> {
    match script {
        RawScript::Inline { kind, stored_bytes } => Ok((kind, stored_bytes)),
        RawScript::Shared(script_id) => {
            let entry_number = u64::from(script_id.0);
            let Some(table) = table else {
                return Err(CoinPageDecodeError::SharedScriptWithoutTable { entry_number });
            };
            table
                .entry(script_id)
                .ok_or(CoinPageDecodeError::UnknownSharedScript { entry_number })
        }
    }
}

/// The structure fields of a coin of the open group of a page being built, kept until the group ends,
/// because the group header (coin count, shared height or not) comes first in the structure stream.
#[derive(Clone, Copy)]
struct OpenGroupCoin {
    output_index: u32,
    height_code: u64,
    script_code: u8,
    script_number: Option<u64>,
}

impl OpenGroupCoin {
    fn of_raw(raw: &RawCoin<'_>) -> OpenGroupCoin {
        let (script_code, script_number) = match raw.script {
            RawScript::Shared(script_id) => (SHARED_SCRIPT_CODE, Some(u64::from(script_id.0))),
            RawScript::Inline {
                kind: OutputScriptKind::Verbatim,
                stored_bytes,
            } => {
                let size_bytes = size_as_u64(stored_bytes.len());
                (OutputScriptKind::Verbatim.code(), Some(size_bytes))
            }
            RawScript::Inline { kind, .. } => (kind.code(), None),
        };
        OpenGroupCoin {
            output_index: raw.outpoint.output_index,
            height_code: raw.height_code,
            script_code,
            script_number,
        }
    }
}

fn has_mixed_heights<'coins>(mut coins: impl Iterator<Item = &'coins OpenGroupCoin>) -> bool {
    let Some(first) = coins.next() else {
        return false;
    };
    coins.any(|coin| coin.height_code != first.height_code)
}

/// What the group of `coins` takes in the structure stream.
fn group_size_bytes<'coins>(coins: impl Iterator<Item = &'coins OpenGroupCoin> + Clone) -> usize {
    let has_mixed_heights = has_mixed_heights(coins.clone());
    let mut coin_count = 0;
    let mut heights_bytes = 0;
    let mut coins_bytes = 0;
    for coin in coins {
        coin_count += 1;
        if has_mixed_heights || coin_count == 1 {
            heights_bytes += leb128_size_bytes(coin.height_code);
        }
        coins_bytes += leb128_size_bytes(u64::from(coin.output_index))
            + size_of_val(&coin.script_code)
            + coin.script_number.map_or(0, leb128_size_bytes);
    }
    leb128_size_bytes(coin_count << 1) + heights_bytes + coins_bytes
}

/// Builds a page coin by coin, its streams written as the coins come, so that its size
/// is known at every step.
#[derive(Default)]
pub(crate) struct PageBuilder {
    group_count: u64,
    structure: Vec<u8>,
    txids: Vec<u8>,
    amounts: Vec<u8>,
    script_payloads: Vec<u8>,
    verbatim: Vec<u8>,
    /// The txid of the open group, once it has a coin.
    open_txid: Option<[u8; TXID_SIZE_BYTES]>,
    /// The coins of the open group. The memory of each part serves group after group, page after page.
    open_coins: Vec<OpenGroupCoin>,
    open_group_bytes: usize,
    coin_count: usize,
}

/// Bytes of the container's version and of the five stream lengths, at most.
const CONTAINER_OVERHEAD_BYTES: usize = 1 + COIN_PAGE_STREAM_COUNT * 3;
/// Bytes a group header and its shared height take, at most, in the structure stream.
const GROUP_HEADER_MAX_BYTES: usize = 10 + 5;

impl PageBuilder {
    /// Coins in the page.
    pub(crate) fn coin_count(&self) -> usize {
        self.coin_count
    }

    /// The page's size if it ended now, at most: what decides where pages end.
    pub(crate) fn size_bytes(&self) -> usize {
        let streams = self.structure.len()
            + self.txids.len()
            + self.amounts.len()
            + self.script_payloads.len()
            + self.verbatim.len();
        CONTAINER_OVERHEAD_BYTES
            + leb128_size_bytes(self.group_count + 1)
            + streams
            + self.open_group_bytes
    }

    /// What adding `raw` would add to the page, at most.
    pub(crate) fn added_bytes(&self, raw: &RawCoin<'_>) -> usize {
        let group_bytes = if self.is_of_open_group(raw) {
            0
        } else {
            TXID_SIZE_BYTES + GROUP_HEADER_MAX_BYTES
        };
        let stored_bytes = match raw.script {
            RawScript::Shared(_) => 0,
            RawScript::Inline { stored_bytes, .. } => stored_bytes.len(),
        };
        group_bytes
            + leb128_size_bytes(u64::from(raw.outpoint.output_index))
            + leb128_size_bytes(raw.height_code)
            + leb128_size_bytes(raw.compressed_amount)
            + raw.script_structure_bytes()
            + stored_bytes
    }

    /// Whether `raw` is of the transaction whose group is open.
    fn is_of_open_group(&self, raw: &RawCoin<'_>) -> bool {
        self.open_txid == Some(raw.outpoint.txid)
    }

    /// The size of the page if it ended after `raw`: exact, where [`PageBuilder::size_bytes`] and
    /// [`PageBuilder::added_bytes`] say the most it can be.
    pub(crate) fn exact_size_bytes_with(&self, raw: &RawCoin<'_>) -> usize {
        let added = OpenGroupCoin::of_raw(raw);
        let open_coins = &self.open_coins;
        let (groups_ending_bytes, open_group_count) = if self.is_of_open_group(raw) {
            let with_added = open_coins.iter().chain([&added]);
            (group_size_bytes(with_added), 1)
        } else if open_coins.is_empty() {
            (group_size_bytes([&added].into_iter()), 1)
        } else {
            let groups_bytes = group_size_bytes(open_coins.iter());
            (groups_bytes + group_size_bytes([&added].into_iter()), 2)
        };
        let group_count = self.group_count + open_group_count;
        let structure_bytes =
            leb128_size_bytes(group_count) + self.structure.len() + groups_ending_bytes;
        let txids_bytes = usize::try_from(group_count).unwrap_or(usize::MAX) * TXID_SIZE_BYTES;
        let amounts_bytes = self.amounts.len() + leb128_size_bytes(raw.compressed_amount);
        let (payload_bytes, verbatim_bytes) = match raw.script {
            RawScript::Shared(_) => (0, 0),
            RawScript::Inline {
                kind: OutputScriptKind::Verbatim,
                stored_bytes,
            } => (0, stored_bytes.len()),
            RawScript::Inline { stored_bytes, .. } => (stored_bytes.len(), 0),
        };
        let stream_sizes: [usize; COIN_PAGE_STREAM_COUNT] = [
            structure_bytes,
            txids_bytes,
            amounts_bytes,
            self.script_payloads.len() + payload_bytes,
            self.verbatim.len() + verbatim_bytes,
        ];
        let streams_bytes = stream_sizes
            .iter()
            .map(|size_bytes| leb128_size_bytes(size_as_u64(*size_bytes)) + size_bytes);
        size_of_val(&COIN_PAGE_FORMAT_VERSION) + streams_bytes.sum::<usize>()
    }

    /// Adds the next coin; coins of one txid must come one after the other to share it.
    pub(crate) fn push(&mut self, raw: &RawCoin<'_>) {
        if !self.is_of_open_group(raw) {
            self.close_group();
            self.open_txid = Some(raw.outpoint.txid);
            self.open_group_bytes = TXID_SIZE_BYTES + GROUP_HEADER_MAX_BYTES;
        }
        write_leb128(&mut self.amounts, raw.compressed_amount);
        match raw.script {
            RawScript::Shared(_) => {}
            RawScript::Inline {
                kind: OutputScriptKind::Verbatim,
                stored_bytes,
            } => self.verbatim.extend_from_slice(stored_bytes),
            RawScript::Inline { stored_bytes, .. } => {
                self.script_payloads.extend_from_slice(stored_bytes);
            }
        }
        self.open_group_bytes += leb128_size_bytes(u64::from(raw.outpoint.output_index))
            + leb128_size_bytes(raw.height_code)
            + raw.script_structure_bytes();
        self.open_coins.push(OpenGroupCoin::of_raw(raw));
        self.coin_count += 1;
    }

    fn close_group(&mut self) {
        let (Some(txid), Some(first)) = (self.open_txid.take(), self.open_coins.first()) else {
            return;
        };
        self.open_group_bytes = 0;
        let shared_height_code = first.height_code;
        let has_mixed_heights = has_mixed_heights(self.open_coins.iter());
        let group_header = (size_as_u64(self.open_coins.len()) << 1) | u64::from(has_mixed_heights);
        write_leb128(&mut self.structure, group_header);
        self.txids.extend_from_slice(&txid);
        if !has_mixed_heights {
            write_leb128(&mut self.structure, shared_height_code);
        }
        for coin in self.open_coins.drain(..) {
            write_leb128(&mut self.structure, u64::from(coin.output_index));
            if has_mixed_heights {
                write_leb128(&mut self.structure, coin.height_code);
            }
            self.structure.push(coin.script_code);
            if let Some(number) = coin.script_number {
                write_leb128(&mut self.structure, number);
            }
        }
        self.group_count += 1;
    }

    /// The page of the coins added since the last one: the next page starts empty.
    pub(crate) fn end_page(&mut self) -> Vec<u8> {
        self.close_group();
        let mut structure = Vec::with_capacity(self.structure.len() + MAX_LEB128_SIZE_BYTES);
        write_leb128(&mut structure, self.group_count);
        structure.extend_from_slice(&self.structure);
        let page = write_container(
            COIN_PAGE_FORMAT_VERSION,
            &[
                &structure,
                &self.txids,
                &self.amounts,
                &self.script_payloads,
                &self.verbatim,
            ],
        );
        self.group_count = 0;
        self.coin_count = 0;
        self.structure.clear();
        self.txids.clear();
        self.amounts.clear();
        self.script_payloads.clear();
        self.verbatim.clear();
        page
    }
}

/// Encodes `coins`, in their order, into one page, every script inline.
///
/// # Errors
///
/// Any [`CoinPageEncodeError`].
#[cfg(any(test, feature = "test-support"))]
pub fn encode_coin_page(coins: &[StoredCoin]) -> Result<Vec<u8>, CoinPageEncodeError> {
    encode_page(coins, None)
}

/// Encodes `coins` into one page, each script the table holds as a reference to it.
///
/// # Errors
///
/// Any [`CoinPageEncodeError`].
#[cfg(any(test, feature = "test-support"))]
pub fn encode_coin_page_with_table(
    coins: &[StoredCoin],
    table: &ScriptTable,
) -> Result<Vec<u8>, CoinPageEncodeError> {
    encode_page(coins, Some(table))
}

#[cfg(any(test, feature = "test-support"))]
fn encode_page(
    coins: &[StoredCoin],
    table: Option<&ScriptTable>,
) -> Result<Vec<u8>, CoinPageEncodeError> {
    let mut builder = PageBuilder::default();
    for stored in coins {
        builder.push(&RawCoin::of_stored(stored, table)?);
    }
    let page = builder.end_page();
    if page.len() > MAX_COIN_PAGE_SIZE_BYTES {
        return Err(CoinPageEncodeError::PageAboveMaxSize {
            size_bytes: page.len(),
        });
    }
    Ok(page)
}

struct CoinPageCursors<'container> {
    structure: StreamCursor<'container, CoinPageStream>,
    txids: StreamCursor<'container, CoinPageStream>,
    amounts: StreamCursor<'container, CoinPageStream>,
    script_payloads: StreamCursor<'container, CoinPageStream>,
    verbatim: StreamCursor<'container, CoinPageStream>,
}

/// The group being read: its txid, its shared height code, the coins left.
struct GroupState<'container> {
    txid: &'container [u8; TXID_SIZE_BYTES],
    shared_height_code: Option<u64>,
    coins_left: u64,
}

/// Reads the coins of a page one by one, as stored, without allocating.
struct PageEntries<'container> {
    cursors: CoinPageCursors<'container>,
    table: Option<&'container ScriptTable>,
    groups_left: usize,
    group: Option<GroupState<'container>>,
}

impl<'container> PageEntries<'container> {
    fn open(
        container: &'container [u8],
        table: Option<&'container ScriptTable>,
    ) -> Result<PageEntries<'container>, CoinPageDecodeError> {
        let [structure, txids, amounts, script_payloads, verbatim] =
            open_container::<COIN_PAGE_STREAM_COUNT>(container, COIN_PAGE_FORMAT_VERSION)
                .map_err(CoinPageDecodeError::Container)?;
        let mut cursors = CoinPageCursors {
            structure: StreamCursor::new(CoinPageStream::Structure, structure),
            txids: StreamCursor::new(CoinPageStream::Txids, txids),
            amounts: StreamCursor::new(CoinPageStream::Amounts, amounts),
            script_payloads: StreamCursor::new(CoinPageStream::ScriptPayloads, script_payloads),
            verbatim: StreamCursor::new(CoinPageStream::Verbatim, verbatim),
        };
        let groups_left = cursors.structure.read_count()?;
        Ok(PageEntries {
            cursors,
            table,
            groups_left,
            group: None,
        })
    }

    /// The next coin as stored, `None` once every group is read. A reference to the
    /// table is checked to name an entry.
    fn next_entry(&mut self) -> Result<Option<RawCoin<'container>>, CoinPageDecodeError> {
        let group_is_done = self
            .group
            .as_ref()
            .is_none_or(|group| group.coins_left == 0);
        if group_is_done {
            if self.groups_left == 0 {
                return Ok(None);
            }
            self.groups_left -= 1;
            self.group = Some(self.read_group_header()?);
        }
        let Some(group) = self.group.as_mut() else {
            return Ok(None);
        };
        group.coins_left -= 1;
        let txid = *group.txid;
        let shared_height_code = group.shared_height_code;
        let output_index = self.cursors.structure.read_leb128_u32()?;
        self.rest_of_entry(OutPoint { txid, output_index }, shared_height_code)
            .map(Some)
    }

    /// The coin at `outpoint`, whose output index was just read.
    fn rest_of_entry(
        &mut self,
        outpoint: OutPoint,
        shared_height_code: Option<u64>,
    ) -> Result<RawCoin<'container>, CoinPageDecodeError> {
        let height_code = match shared_height_code {
            Some(shared) => shared,
            None => self.cursors.structure.read_leb128()?,
        };
        let compressed_amount = self.cursors.amounts.read_leb128()?;
        let script = read_script(&mut self.cursors, self.table)?;
        Ok(RawCoin {
            outpoint,
            height_code,
            compressed_amount,
            script,
        })
    }

    /// The next group, whose coins the caller reads.
    fn next_group(&mut self) -> Result<Option<GroupState<'container>>, CoinPageDecodeError> {
        if self.groups_left == 0 {
            return Ok(None);
        }
        self.groups_left -= 1;
        self.read_group_header().map(Some)
    }

    /// Goes past the rest of a coin in the structure, and counts what it takes in the other streams.
    fn pass_one_coin(
        &mut self,
        shared_height_code: Option<u64>,
        passed: &mut PassedCoins,
    ) -> Result<(), CoinPageDecodeError> {
        if shared_height_code.is_none() {
            self.cursors.structure.read_leb128()?;
        }
        passed.coin_count += 1;
        let code = self.cursors.structure.read_byte()?;
        if code == SHARED_SCRIPT_CODE {
            self.cursors.structure.read_leb128()?;
            return Ok(());
        }
        let kind = OutputScriptKind::from_code(code)
            .ok_or(CoinPageDecodeError::UnknownOutputScriptKind { code })?;
        if let Some(payload_size_bytes) = kind.payload_size_bytes() {
            passed.script_payload_bytes += payload_size_bytes;
        } else {
            let size_bytes = read_verbatim_size(&mut self.cursors)?;
            passed.verbatim_bytes += size_bytes;
        }
        Ok(())
    }

    /// Goes past what `passed` coins take in the streams beside the structure.
    fn pass_over(&mut self, passed: &PassedCoins) -> Result<(), CoinPageDecodeError> {
        self.cursors.amounts.skip_leb128(passed.coin_count)?;
        self.cursors
            .script_payloads
            .read_bytes(passed.script_payload_bytes)?;
        self.cursors.verbatim.read_bytes(passed.verbatim_bytes)?;
        Ok(())
    }

    fn read_group_header(&mut self) -> Result<GroupState<'container>, CoinPageDecodeError> {
        let group_header = self.cursors.structure.read_leb128()?;
        let coin_count = group_header >> 1;
        let has_mixed_heights = group_header & MIXED_HEIGHTS_FLAG != 0;
        if coin_count == 0 {
            return Err(CoinPageDecodeError::EmptyGroup);
        }
        // Each coin takes at least two structure bytes: no loop runs on a forged count.
        let available_bytes = self.cursors.structure.unread_byte_count();
        if coin_count > size_as_u64(available_bytes) {
            return Err(CoinPageDecodeError::Stream(
                StreamReadError::CountAboveStreamBytes {
                    stream: CoinPageStream::Structure,
                    count: coin_count,
                    available_bytes,
                },
            ));
        }
        let txid = read_txid(&mut self.cursors.txids)?;
        let shared_height_code = if has_mixed_heights {
            None
        } else {
            Some(self.cursors.structure.read_leb128()?)
        };
        Ok(GroupState {
            txid,
            shared_height_code,
            coins_left: coin_count,
        })
    }

    /// Checks that the page holds nothing after its last coin.
    fn finish(&self) -> Result<(), CoinPageDecodeError> {
        for cursor in [
            &self.cursors.structure,
            &self.cursors.txids,
            &self.cursors.amounts,
            &self.cursors.script_payloads,
            &self.cursors.verbatim,
        ] {
            cursor.expect_end()?;
        }
        Ok(())
    }
}

/// The next txid, left where it is.
fn read_txid<'container>(
    txids: &mut StreamCursor<'container, CoinPageStream>,
) -> Result<&'container [u8; TXID_SIZE_BYTES], CoinPageDecodeError> {
    let available_bytes = txids.unread_byte_count();
    let bytes = txids.read_bytes(TXID_SIZE_BYTES)?;
    // Read with that very size: never refused.
    bytes
        .first_chunk()
        .ok_or(CoinPageDecodeError::Stream(StreamReadError::Truncated {
            stream: CoinPageStream::Txids,
            needed_bytes: TXID_SIZE_BYTES,
            available_bytes,
        }))
}

/// Whether two txids are the same. Their first bytes tell nearly all of them apart.
fn is_same_txid(first: &[u8; TXID_SIZE_BYTES], second: &[u8; TXID_SIZE_BYTES]) -> bool {
    first.first_chunk::<8>() == second.first_chunk::<8>() && first == second
}

fn read_script<'container>(
    cursors: &mut CoinPageCursors<'container>,
    table: Option<&'container ScriptTable>,
) -> Result<RawScript<'container>, CoinPageDecodeError> {
    let code = cursors.structure.read_byte()?;
    if code == SHARED_SCRIPT_CODE {
        return read_shared_script(cursors, table);
    }
    let kind = OutputScriptKind::from_code(code)
        .ok_or(CoinPageDecodeError::UnknownOutputScriptKind { code })?;
    let stored_bytes = if let Some(payload_size_bytes) = kind.payload_size_bytes() {
        cursors.script_payloads.read_bytes(payload_size_bytes)?
    } else {
        let size_bytes = read_verbatim_size(cursors)?;
        cursors.verbatim.read_bytes(size_bytes)?
    };
    Ok(RawScript::Inline { kind, stored_bytes })
}

/// The size of a script kept whole.
fn read_verbatim_size(cursors: &mut CoinPageCursors<'_>) -> Result<usize, CoinPageDecodeError> {
    let size_bytes = cursors.structure.read_leb128_usize()?;
    if size_bytes > MAX_SCRIPT_SIZE_BYTES {
        return Err(CoinPageDecodeError::ScriptAboveMaxSize { size_bytes });
    }
    Ok(size_bytes)
}

fn read_shared_script<'container>(
    cursors: &mut CoinPageCursors<'container>,
    table: Option<&'container ScriptTable>,
) -> Result<RawScript<'container>, CoinPageDecodeError> {
    let entry_number = cursors.structure.read_leb128()?;
    let Some(table) = table else {
        return Err(CoinPageDecodeError::SharedScriptWithoutTable { entry_number });
    };
    let script_id = u32::try_from(entry_number)
        .ok()
        .map(ScriptId)
        .filter(|script_id| table.entry(*script_id).is_some());
    script_id
        .map(RawScript::Shared)
        .ok_or(CoinPageDecodeError::UnknownSharedScript { entry_number })
}

/// Decodes a page whose scripts are all inline into its coins, in the order they were
/// encoded.
///
/// # Errors
///
/// Any [`CoinPageDecodeError`].
#[cfg(any(test, feature = "test-support"))]
pub fn decode_coin_page(container: &[u8]) -> Result<Vec<StoredCoin>, CoinPageDecodeError> {
    decode_page(container, None)
}

/// Decodes a page whose scripts may refer to `table`.
///
/// # Errors
///
/// Any [`CoinPageDecodeError`].
pub fn decode_coin_page_with_table(
    container: &[u8],
    table: &ScriptTable,
) -> Result<Vec<StoredCoin>, CoinPageDecodeError> {
    decode_page(container, Some(table))
}

fn decode_page(
    container: &[u8],
    table: Option<&ScriptTable>,
) -> Result<Vec<StoredCoin>, CoinPageDecodeError> {
    let mut coins = Vec::new();
    decode_page_into(container, table, &mut coins)?;
    Ok(coins)
}

/// [`decode_coin_page_with_table`], the coins put in `coins`, what it held gone: one page after the other
/// is decoded in the same memory.
///
/// # Errors
///
/// Any [`CoinPageDecodeError`]; `coins` then holds those before the damage.
pub(crate) fn decode_coin_page_into(
    container: &[u8],
    table: &ScriptTable,
    coins: &mut Vec<StoredCoin>,
) -> Result<(), CoinPageDecodeError> {
    decode_page_into(container, Some(table), coins)
}

fn decode_page_into(
    container: &[u8],
    table: Option<&ScriptTable>,
    coins: &mut Vec<StoredCoin>,
) -> Result<(), CoinPageDecodeError> {
    coins.clear();
    let mut entries = PageEntries::open(container, table)?;
    while let Some(group) = entries.next_group()? {
        for _ in 0..group.coins_left {
            let outpoint = OutPoint {
                txid: *group.txid,
                output_index: entries.cursors.structure.read_leb128_u32()?,
            };
            let raw = entries.rest_of_entry(outpoint, group.shared_height_code)?;
            coins.push(StoredCoin {
                outpoint,
                coin: raw.to_coin(table)?,
            });
        }
    }
    entries.finish()
}

/// The coins of a page as stored, each checked as a full decoding checks it, without
/// rebuilding them: what a merge copies.
///
/// # Errors
///
/// Any [`CoinPageDecodeError`].
pub(crate) fn raw_coins_of_page<'container>(
    container: &'container [u8],
    table: &'container ScriptTable,
) -> Result<Vec<RawCoin<'container>>, CoinPageDecodeError> {
    let mut entries = PageEntries::open(container, Some(table))?;
    let mut coins = Vec::new();
    while let Some(entry) = entries.next_entry()? {
        entry.check()?;
        coins.push(entry);
    }
    entries.finish()?;
    Ok(coins)
}

/// The coin of `outpoint` in a page, read without rebuilding the others: what a lookup
/// of the UTXO state costs once the page is in memory.
///
/// # Errors
///
/// Any [`CoinPageDecodeError`] met before the coin.
#[cfg(any(test, feature = "test-support"))]
pub fn find_coin_in_page(
    container: &[u8],
    outpoint: &OutPoint,
) -> Result<Option<Coin>, CoinPageDecodeError> {
    find_in_page(container, None, outpoint)
}

/// [`find_coin_in_page`] for a page whose scripts may refer to `table`.
///
/// # Errors
///
/// Any [`CoinPageDecodeError`] met before the coin.
pub fn find_coin_in_page_with_table(
    container: &[u8],
    table: &ScriptTable,
    outpoint: &OutPoint,
) -> Result<Option<Coin>, CoinPageDecodeError> {
    find_in_page(container, Some(table), outpoint)
}

/// The coins before the one looked for are passed over. What says where it is gets checked; their
/// amounts do not. The engine checks every coin of a page when it opens or writes it, and the
/// checksum of the page says at each reading that it has not changed.
fn find_in_page(
    container: &[u8],
    table: Option<&ScriptTable>,
    outpoint: &OutPoint,
) -> Result<Option<Coin>, CoinPageDecodeError> {
    find_in_entries(PageEntries::open(container, table)?, table, outpoint)
}

fn find_in_entries(
    mut entries: PageEntries<'_>,
    table: Option<&ScriptTable>,
    outpoint: &OutPoint,
) -> Result<Option<Coin>, CoinPageDecodeError> {
    let mut passed = PassedCoins::default();
    while let Some(group) = entries.next_group()? {
        let is_wanted_txid = is_same_txid(group.txid, &outpoint.txid);
        for _ in 0..group.coins_left {
            let output_index = entries.cursors.structure.read_leb128_u32()?;
            if is_wanted_txid && output_index == outpoint.output_index {
                entries.pass_over(&passed)?;
                let entry = entries.rest_of_entry(*outpoint, group.shared_height_code)?;
                return entry.to_coin(table).map(Some);
            }
            entries.pass_one_coin(group.shared_height_code, &mut passed)?;
        }
    }
    entries.pass_over(&passed)?;
    Ok(None)
}

/// What the coins before the one looked for take in the streams beside the structure.
#[derive(Default)]
struct PassedCoins {
    coin_count: usize,
    script_payload_bytes: usize,
    verbatim_bytes: usize,
}

/// What a page holds, read without rebuilding a coin: what the engine needs when it opens
/// a segment (its txid filter and its coin count).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PageSummary {
    /// Coins of the page.
    pub coin_count: u64,
    /// The txid of each group, in page order (a txid whose outputs span two pages is in
    /// both).
    pub txids: Vec<[u8; TXID_SIZE_BYTES]>,
    /// The first and last outpoints of the page, `None` for an empty page.
    pub first_and_last: Option<(OutPoint, OutPoint)>,
    /// Whether every coin comes strictly after the one before: what the engine's pages
    /// must be, and an encoder of single pages does not require.
    pub is_in_key_order: bool,
}

/// Reads every coin of a page, checking it as [`decode_coin_page_with_table`] does, and
/// sums it up.
///
/// # Errors
///
/// Any [`CoinPageDecodeError`].
pub(crate) fn summarize_coin_page(
    container: &[u8],
    table: &ScriptTable,
) -> Result<PageSummary, CoinPageDecodeError> {
    let mut entries = PageEntries::open(container, Some(table))?;
    let mut summary = PageSummary {
        is_in_key_order: true,
        txids: Vec::with_capacity(entries.groups_left),
        ..PageSummary::default()
    };
    let mut previous: Option<OutPoint> = None;
    while let Some(group) = entries.next_group()? {
        let txid = *group.txid;
        // The outputs of a transaction follow each other: its txid is compared once.
        let mut previous_index = previous
            .filter(|previous| previous.txid == txid)
            .map(|previous| previous.output_index);
        if previous_index.is_none() {
            summary.is_in_key_order &= previous.is_none_or(|previous| previous.txid < txid);
            summary.txids.push(txid);
        }
        for _ in 0..group.coins_left {
            let output_index = entries.cursors.structure.read_leb128_u32()?;
            let outpoint = OutPoint { txid, output_index };
            entries
                .rest_of_entry(outpoint, group.shared_height_code)?
                .check()?;
            summary.is_in_key_order &= previous_index.is_none_or(|index| index < output_index);
            previous_index = Some(output_index);
            summary.first_and_last.get_or_insert((outpoint, outpoint));
        }
        summary.coin_count += group.coins_left;
        previous = previous_index.map(|output_index| OutPoint { txid, output_index });
    }
    entries.finish()?;
    if let (Some((_, last)), Some(previous)) = (summary.first_and_last.as_mut(), previous) {
        *last = previous;
    }
    Ok(summary)
}

/// The script of `kind` whose stored bytes are `stored_bytes`.
pub(crate) fn script_of(
    kind: OutputScriptKind,
    stored_bytes: &[u8],
) -> Result<ScriptBytes, PayloadSizeMismatch> {
    let Some(fixed) = kind.fixed_bytes() else {
        return Ok(ScriptBytes::from(stored_bytes));
    };
    let size_bytes = stored_bytes.len();
    if size_bytes != fixed.payload_size_bytes {
        return Err(PayloadSizeMismatch { kind, size_bytes });
    }
    Ok(ScriptBytes::from_parts(&[
        fixed.prefix,
        stored_bytes,
        fixed.suffix,
    ]))
}

#[cfg(test)]
mod tests {
    use bitcoin2050_compact_encoding::{OutputScriptKind, write_container, write_leb128};

    use super::groups::tests::{coins, spread_txids, table};
    use super::{
        COIN_PAGE_FORMAT_VERSION, CoinPageDecodeError, PageBuilder, RawCoin, RawScript,
        decode_coin_page, raw_coins_of_page, summarize_coin_page,
    };
    use crate::contract::OutPoint;
    use crate::script_table::{ScriptId, ScriptTable};

    /// Coin after coin, of many transactions then of one with hundreds of outputs: the size said is
    /// that of the page ended there, and never above the most it was said to be.
    #[test]
    fn derived_the_exact_size_is_that_of_the_page_ended_there() {
        let mut stored_coins = coins(&spread_txids(140));
        let mut many_outputs = stored_coins[0].clone();
        many_outputs.outpoint.txid = [0xff; 32];
        for output_index in 0..300 {
            many_outputs.outpoint.output_index = output_index;
            many_outputs.coin.height += u32::from(output_index == 250);
            stored_coins.push(many_outputs.clone());
        }
        for coin_count in 1..=stored_coins.len() {
            let mut builder = PageBuilder::default();
            let mut said_bytes = (0, 0);
            for stored in &stored_coins[..coin_count] {
                let raw = RawCoin::of_stored(stored, Some(&table())).unwrap();
                let most_bytes = builder.size_bytes() + builder.added_bytes(&raw);
                said_bytes = (builder.exact_size_bytes_with(&raw), most_bytes);
                builder.push(&raw);
            }
            let (exact_bytes, most_bytes) = said_bytes;
            assert_eq!(builder.end_page().len(), exact_bytes, "{coin_count} coins");
            assert!(exact_bytes <= most_bytes, "{coin_count} coins");
        }
    }

    /// The code of a script that pays a key hash, 20 bytes kept.
    const KEY_HASH_CODE: u8 = 1;

    /// A coin of `txid` whose index, height and amount take 2, 3 and 2 bytes.
    fn raw_coin(txid: [u8; 32], script: RawScript<'_>) -> RawCoin<'_> {
        RawCoin {
            outpoint: OutPoint {
                txid,
                output_index: 200,
            },
            height_code: 1_600_000,
            compressed_amount: 300,
            script,
        }
    }

    /// Where pages end follows from these sizes: every part once, and what is around them at its widest,
    /// 16 bytes for the version and the five sizes, 15 for the header of a group and its height.
    #[test]
    fn derived_the_most_a_page_can_take_is_the_sum_of_its_parts() {
        const AROUND_THE_STREAMS_BYTES: usize = 16;
        const GROUP_BYTES: usize = 32 + 15;
        const INDEX_HEIGHT_AND_AMOUNT_BYTES: usize = 2 + 3 + 2;
        let key_hash = RawScript::Inline {
            kind: OutputScriptKind::from_code(KEY_HASH_CODE).unwrap(),
            stored_bytes: &[9; 20],
        };
        let whole = RawScript::Inline {
            kind: OutputScriptKind::Verbatim,
            stored_bytes: &[0x6a; 300],
        };
        let shared = RawScript::Shared(ScriptId(200));

        let mut builder = PageBuilder::default();
        let mut most_bytes = AROUND_THE_STREAMS_BYTES + 1;
        assert_eq!(builder.size_bytes(), most_bytes);
        for (script, group_bytes, script_bytes) in [
            (key_hash, GROUP_BYTES, 1 + 20),
            (whole, 0, 1 + 2 + 300),
            (shared, 0, 1 + 2),
        ] {
            let raw = raw_coin([7; 32], script);
            let added_bytes = group_bytes + INDEX_HEIGHT_AND_AMOUNT_BYTES + script_bytes;
            assert_eq!(builder.added_bytes(&raw), added_bytes, "{script:?}");
            builder.push(&raw);
            most_bytes += added_bytes;
            assert_eq!(builder.size_bytes(), most_bytes, "{script:?}");
        }
        // The group is closed: its header takes one byte and its height three, not fifteen.
        let next = raw_coin([8; 32], key_hash);
        most_bytes += builder.added_bytes(&next) - 15 + 1 + 3 - 3 * 3;
        builder.push(&next);
        assert_eq!(builder.size_bytes(), most_bytes);
    }

    #[test]
    fn passing_a_page_counts_its_coins_and_the_next_one_starts_from_none() {
        let mut builder = PageBuilder::default();
        assert_eq!(builder.coin_count(), 0);
        for coin_count in 1..=3 {
            builder.push(&raw_coin([7; 32], RawScript::Shared(ScriptId(0))));
            assert_eq!(builder.coin_count(), coin_count);
        }
        builder.end_page();
        assert_eq!(builder.coin_count(), 0);
    }

    fn page_of_one_coin(height_code: u64, compressed_amount: u64) -> Vec<u8> {
        let mut structure = vec![1, 2];
        write_leb128(&mut structure, height_code);
        structure.extend([0, KEY_HASH_CODE]);
        let mut amounts = Vec::new();
        write_leb128(&mut amounts, compressed_amount);
        let streams = [&structure[..], &[7; 32], &amounts, &[9; 20], &[]];
        write_container(COIN_PAGE_FORMAT_VERSION, &streams)
    }

    /// A merge copies coins without building them: what it lets through is written again, for good.
    #[test]
    fn inverse_a_merge_refuses_the_coins_that_a_reading_refuses() {
        let table = ScriptTable::new();
        let sound = page_of_one_coin(20, 1);
        assert!(raw_coins_of_page(&sound, &table).is_ok());

        for (height_code, compressed_amount) in [(1 << 33, 1), (20, u64::MAX)] {
            let page = page_of_one_coin(height_code, compressed_amount);
            let copied: Option<CoinPageDecodeError> = raw_coins_of_page(&page, &table).err();
            assert!(copied.is_some(), "height code {height_code}");
            assert_eq!(copied, decode_coin_page(&page).err());
        }
    }

    /// Every height there can be is copied, and none above.
    #[test]
    fn neutral_a_merge_copies_a_coin_of_the_largest_height() {
        let table = ScriptTable::new();
        let largest_code = u64::from(u32::MAX) << 1 | 1;
        let page = page_of_one_coin(largest_code, 1);
        assert_eq!(raw_coins_of_page(&page, &table).unwrap().len(), 1);
        let height_code = largest_code + 1;
        let above = page_of_one_coin(height_code, 1);
        let expected = CoinPageDecodeError::HeightAboveU32 { height_code };
        assert_eq!(raw_coins_of_page(&above, &table), Err(expected));
    }

    /// What a store checks of each page when it opens: a coin that comes twice, or before the one it
    /// follows, says that the page is not one of its own.
    #[test]
    fn breaking_a_page_whose_coins_do_not_follow_each_other_is_told_apart() {
        let key_order_of = |outpoints: [(u8, u32); 3]| {
            let mut builder = PageBuilder::default();
            for (txid_byte, output_index) in outpoints {
                let mut raw = raw_coin([txid_byte; 32], RawScript::Shared(ScriptId(0)));
                raw.outpoint.output_index = output_index;
                builder.push(&raw);
            }
            summarize_coin_page(&builder.end_page(), &table())
                .unwrap()
                .is_in_key_order
        };
        assert!(key_order_of([(7, 0), (7, 1), (7, 2)]));
        assert!(key_order_of([(7, 5), (8, 0), (9, 0)]));
        assert!(!key_order_of([(7, 0), (7, 1), (7, 1)]));
        assert!(!key_order_of([(7, 1), (7, 0), (7, 2)]));
        assert!(!key_order_of([(7, 0), (9, 0), (8, 0)]));
        assert!(!key_order_of([(7, 0), (8, 0), (7, 1)]));
    }

    /// A table of the same scripts as [`table`], in another order, with one more before them.
    fn same_scripts_in_another_order() -> ScriptTable {
        let old_table = table();
        let mut new_table = ScriptTable::new();
        new_table
            .push(OutputScriptKind::Verbatim, &[0x51, 0x52, 0x53])
            .unwrap();
        for number in (0..old_table.len()).rev() {
            let script_id = ScriptId(u32::try_from(number).unwrap());
            let (kind, stored_bytes) = old_table.entry(script_id).unwrap();
            new_table.push(kind, stored_bytes).unwrap();
        }
        new_table
    }

    /// A merge that takes a coin from a page on an older table writes what the coin itself, rebuilt, would
    /// be on the new one: a reference to the entry of the new table, or its script when it has none.
    #[test]
    fn passing_a_coin_moved_to_another_table_is_the_coin_rebuilt_on_it() {
        let (old_table, new_table) = (table(), same_scripts_in_another_order());
        let without_entries = ScriptTable::new();
        let mut changed_references = 0;
        for stored in &coins(&spread_txids(140)) {
            let raw = RawCoin::of_stored(stored, Some(&old_table)).unwrap();
            for target in [&new_table, &without_entries] {
                let moved = raw.moved_between(&old_table, target).unwrap();

                assert_eq!(moved, RawCoin::of_stored(stored, Some(target)).unwrap());
                assert_eq!(moved.to_coin(Some(target)).unwrap(), stored.coin);
                changed_references += usize::from(moved.script != raw.script);
            }
        }
        assert!(changed_references > 0, "no coin has a shared script");
    }

    /// A page that names an entry its table lacks is refused when its coin moves, as when it is read.
    #[test]
    fn breaking_a_coin_whose_entry_its_table_lacks_does_not_move() {
        let raw = raw_coin([1; 32], RawScript::Shared(ScriptId(7)));

        assert_eq!(
            raw.moved_between(&ScriptTable::new(), &table()),
            Err(CoinPageDecodeError::UnknownSharedScript { entry_number: 7 })
        );
    }

    /// There and back, a coin is as it was.
    #[test]
    fn inverse_a_coin_moved_to_another_table_and_back_is_itself() {
        let (old_table, new_table) = (table(), same_scripts_in_another_order());
        for stored in &coins(&spread_txids(140)) {
            let raw = RawCoin::of_stored(stored, Some(&old_table)).unwrap();

            let there = raw.moved_between(&old_table, &new_table).unwrap();

            assert_eq!(there.moved_between(&new_table, &old_table), Ok(raw));
        }
    }
}
