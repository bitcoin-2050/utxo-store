// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Keeps the unspent coins of Bitcoin on disk, and follows the chain: apply a block, undo it,
//! find a coin.
//!
//! - [`PageStore`] is the store on disk, [`ReferenceStore`] the same in memory, for a test; both
//!   are a [`UtxoStore`].
//! - A block is a [`BlockChanges`]: for each transaction, the outputs it spends and those it
//!   creates. It is applied whole or not at all. [`BlockChanges::of_block`] reads them from a block.
//! - [`BulkLoad`] makes a store from a whole set, in key order: a snapshot, for instance.
//! - [`PageStore::coin_walk_snapshot`] gives every coin, while blocks go on being applied.
//!
//! A process killed at any moment leaves a store that opens again, at one of its last blocks
//! ([`PageStore::last_commit`]), never between two. Every page carries a checksum: damage is an
//! error, never a coin that looks absent.
//!
//! Of the rules of Bitcoin, it checks two: a coin exists before it is spent, and is spent once; no
//! coin is worth more than 21 million. The others are yours.
//!
//! The words of the options and of the reports:
//!
//! - **unit**: one block applied or undone, or one write of a cache that stands in front of the
//!   store. A crash loses whole units, never a part of one;
//! - **journal**: the file where a block goes first;
//! - **young coin**: a coin created lately, in memory and in the journal, in no page yet;
//! - **tombstone**: a coin of the pages that a block spent, and whose bytes are still there;
//! - **segment**: a file of pages, which hold the coins in the order of their keys;
//! - **sorted run**: young coins and tombstones that left the memory together, in files of their
//!   own that no segment has taken in yet ([`YoungZonePolicy::SortedRuns`]);
//! - **round**, or **checkpoint**: the work of the thread behind the store. It starts a new journal,
//!   the **base**, with the coins still in memory, then rewrites segments, a few at a time, with
//!   what changed.
//!
//! ```
//! use bitcoin2050_utxo_store::{
//!     BlockChanges, Coin, CoinCreation, CreationRule, OutPoint, ReferenceStore,
//!     TransactionChanges, UtxoStore,
//! };
//!
//! let outpoint = OutPoint { txid: [7; 32], output_index: 0 };
//! let coin = Coin {
//!     height: 1,
//!     is_coinbase: false,
//!     amount_sats: 5_000,
//!     script_pubkey: vec![0x51].into(),
//! };
//! let created = CoinCreation { outpoint, coin, rule: CreationRule::MustBeNew };
//! let block = BlockChanges {
//!     transactions: vec![TransactionChanges { spent: vec![], created: vec![created] }],
//! };
//!
//! let mut store = ReferenceStore::new();
//! let spent = store.apply_block(&block)?;
//! assert_eq!(store.coin(&outpoint)?.unwrap().amount_sats, 5_000);
//!
//! store.undo_block(&block, &spent)?;
//! assert_eq!(store.coin_count(), 0);
//! # Ok::<(), bitcoin2050_utxo_store::ApplyError>(())
//! ```

// Whoever writes `PageStore::open(…).unwrap_err()` in a test needs it.
#![warn(missing_debug_implementations)]
#![cfg_attr(
    not(any(test, feature = "test-support")),
    allow(
        unreachable_pub,
        reason = "the formats of the files are public for the tests only"
    )
)]

mod block_changes;
mod coin_page;
mod contract;
mod engine;
pub mod held_files;
mod in_order;
mod page_record;
mod reference;
mod script_table;
mod sizes;
mod spent_coins_bytes;
pub mod system_folders;
#[cfg(test)]
mod test_folders;
mod undo_cursor;

pub use block_changes::NegativeAmount;
pub use contract::{
    ApplyError, BlockChanges, Coin, CoinCreation, CreationRule, OutPoint, SpentCoins,
    TransactionChanges, UndoOutOfTurn, UtxoStore, is_unspendable,
};
pub use engine::{
    BlockTag, BorrowedCensus, BulkLoad, CENSUS_SPILL_CHUNK_KEYS, CheckpointReport,
    CoinWalkSnapshot, CoinsAhead, DamagedJournal, DiskUsage, Durability, EngineError,
    FileObfuscation, LayerCounts, MaintenanceMode, MaintenanceWaits, PageStore, PageStoreOptions,
    ReadBytes, ReadOnlyStore, RecoveryReport, RoundStart, RunCounts, RunNamed, RunSource,
    ScriptCensus, ScriptRanking, SetInParts, SharedCensus, StoreStatistics, TableRebuildReport,
    TxidFilterLayout, UnitCommit, WalkedCoins, YoungZonePolicy,
};
pub use in_order::{make_in_order, start_up_to};
pub use reference::ReferenceStore;
pub use script_table::ScriptTable;
pub use undo_cursor::UndoCursor;

/// The parts of an [`EngineError`] and of a [`RecoveryReport`], and why kept coins are refused.
pub mod error {
    pub use bitcoin2050_compact_encoding::{
        AmountError, ContainerError, Leb128Error, OutputScriptKind, PayloadSizeMismatch,
        StreamReadError,
    };
    pub use bitcoin2050_obfuscation::KeyFileError;

    pub use crate::coin_page::{CoinPageDecodeError, CoinPageEncodeError, CoinPageStream};
    pub use crate::engine::{
        CensusSpillError, DeletionPageError, JournalEncodeError, JournalFault, JournalFrameError,
        JournalReplay, ManifestError, MergeRecordFault, MisplacedFrame, SegmentFormatError,
        SegmentNumber, TailReason,
    };
    pub use crate::page_record::{ContentKind, RecordError};
    pub use crate::script_table::{ScriptId, ScriptTableError};
    pub use crate::spent_coins_bytes::SpentCoinsError;
}

/// The faults the crash tests inject and the formats of the files, for the tests of this crate
/// and of the programs built on it. Nothing here is stable: do not use it for anything else.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    pub use crate::coin_page::{
        COIN_PAGE_FORMAT_VERSION, MAX_COIN_PAGE_SIZE_BYTES, SHARED_SCRIPT_CODE, StoredCoin,
        decode_coin_page, decode_coin_page_with_table, encode_coin_page,
        encode_coin_page_with_table, find_coin_by_groups, find_coin_in_page,
        find_coin_in_page_with_table,
    };
    pub use crate::engine::internals::*;
    pub use crate::page_record::{content_checksum, open_record, seal_record};
}

/// Compiles the examples of the README with the doctests, so that they never go stale.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExample;
