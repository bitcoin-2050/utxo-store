// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The store on disk.
//!
//! The set is the young zone, in memory and in a journal, over cold coins in sorted pages of
//! 4 KiB, which refer to a table of the scripts that many coins share:
//! - the set itself (`coin_set.rs`) applies a block without input or output, on the pages it is
//!   given, exactly as [`ReferenceStore`](crate::ReferenceStore) does;
//! - the file layer ([`PageStore`]) keeps segments of pages, a chain of journals of the young
//!   zone, and a manifest replaced atomically; it reads a block's pages ahead;
//! - the maintenance thread (`maintenance.rs`) writes what leaves the memory and merges the
//!   segments one at a time, away from the thread that applies the blocks.
//!
//! What each part borrows, and from where, is said in its module.

mod bit_mixer;
mod blocked_filter;
mod bulk_load;
mod bulk_load_parts;
mod census_runs;
mod coin_set;
mod coins_ahead;
mod coins_together;
mod cold;
mod deletion_list;
mod directory_lock;
mod error;
mod fault;
mod files;
mod format_messages;
mod hashed_key;
mod journal_file;
mod journal_format;
mod kept_lookups;
mod key;
mod key_order;
mod maintenance;
mod maintenance_report;
mod maintenance_waits;
mod manifest;
mod merge;
mod merge_record;
mod merge_walk;
mod obfuscation;
mod open_files;
mod options;
mod page_cache;
mod page_reading;
mod paged_file;
mod pages_while_open;
mod positioned_read;
mod read_ahead;
mod read_counts;
mod read_only_store;
mod recovery;
mod run_compaction;
mod run_cuts;
mod run_layers;
mod run_merge;
mod run_source;
mod run_strands;
mod runs_maintenance;
mod runs_threads;
mod script_census;
mod script_ranking;
mod segment_edit;
mod segment_file;
mod segment_format;
mod segment_opening;
mod set_in_parts;
mod shared_census;
mod sorted_run;
mod statistics;
mod store;
mod store_maintenance;
mod store_runs;
mod synced_mark;
mod table_file;
mod table_rebuild;
mod txid_filter;
mod unfinished_load;
mod walk;
mod walk_in_parts;
mod write_observer;
mod young;

pub use bulk_load::BulkLoad;
pub use census_runs::CensusSpillError;
pub use coins_ahead::CoinsAhead;
pub use deletion_list::DeletionPageError;
pub use error::{EngineError, JournalFault, MergeRecordFault};
pub use journal_file::{JournalReplay, MisplacedFrame, TailReason};
pub use journal_format::{BlockTag, JournalEncodeError, JournalFrameError, UnitCommit};
pub use maintenance::MaintenanceMode;
pub use maintenance_report::CheckpointReport;
pub use maintenance_waits::MaintenanceWaits;
pub use manifest::ManifestError;
pub use obfuscation::FileObfuscation;
pub use options::{DamagedJournal, Durability, PageStoreOptions, RoundStart, YoungZonePolicy};
pub use read_counts::ReadBytes;
pub use read_only_store::ReadOnlyStore;
pub use run_source::{RunCounts, RunSource};
pub use script_census::{CENSUS_SPILL_CHUNK_KEYS, ScriptCensus};
pub use script_ranking::ScriptRanking;
pub use segment_format::{SegmentFormatError, SegmentNumber};
pub use set_in_parts::SetInParts;
pub use shared_census::{BorrowedCensus, SharedCensus};
pub use statistics::{DiskUsage, LayerCounts, RecoveryReport, StoreStatistics};
pub use store::PageStore;
pub use store_runs::RunNamed;
pub use table_rebuild::TableRebuildReport;
pub use txid_filter::TxidFilterLayout;
pub use walk::CoinWalkSnapshot;
pub use walk_in_parts::WalkedCoins;

/// What the crash tests and the format tests need, and nobody else.
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod internals {
    pub use super::deletion_list::checked_deletion_keys;
    pub use super::fault::{FaultPlan, WriteStep};
    pub use super::journal_format::{
        JournalFrame, MAX_JOURNAL_PAYLOAD_BYTES, UnitDelta, decode_journal_frame, encode_synced,
        encode_unit,
    };
    pub use super::manifest::{
        MANIFEST_FORMAT_VERSION, MANIFEST_FORMAT_VERSION_WITH_RUNS, MANIFEST_MAGIC,
        MAX_MANIFEST_BODY_BYTES, MAX_MANIFEST_FILE_BYTES, Manifest, RunEntry, SegmentEntry,
        decode_manifest, encode_manifest,
    };
    pub use super::merge::MERGE_SPAN_BYTES;
    pub use super::merge_record::{
        MergeCommit, MergeEffect, encode_continuation_header, encode_merge_record,
    };
    pub use super::run_source::RUN_CHUNK_BYTES;
    pub use super::segment_format::{
        END_TO_END_FORMAT_VERSION, PageAddress, PageDirectory, PageLayout,
        SEGMENT_FOOTER_SIZE_BYTES, SEGMENT_FORMAT_VERSION, SEGMENT_MAGIC, decode_segment_tail,
        directory_size_from_footer, encode_segment_tail,
    };
    pub use super::unfinished_load::remove_store;
}
