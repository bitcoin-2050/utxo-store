// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Why the engine's files could not be created, opened, written or trusted.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use bitcoin2050_obfuscation::KeyFileError;

use crate::coin_page::{CoinPageDecodeError, CoinPageEncodeError};
use crate::contract::{ApplyError, OutPoint};
use crate::engine::deletion_list::DeletionPageError;
#[cfg(any(test, feature = "test-support"))]
use crate::engine::fault::WriteStep;
use crate::engine::journal_format::{JournalEncodeError, UnitCommit};
use crate::engine::manifest::ManifestError;
use crate::engine::segment_format::{SegmentFormatError, SegmentNumber};
use crate::page_record::RecordError;
use crate::script_table::ScriptTableError;

/// Why the store could not be opened, or failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// The file system refused an operation.
    FileSystem {
        /// What the engine was doing.
        operation: &'static str,
        /// On which file.
        path: PathBuf,
        /// The kind of failure.
        kind: io::ErrorKind,
        /// The system's message.
        message: String,
    },
    /// A crash test stopped the engine before this step.
    #[cfg(any(test, feature = "test-support"))]
    InjectedFault {
        /// The step.
        step: WriteStep,
    },
    /// The directory of a new engine already holds files.
    DirectoryNotEmpty {
        /// The directory.
        path: PathBuf,
    },
    /// A file is larger than the engine ever writes it: it is not read.
    FileAboveBound {
        /// The file.
        path: PathBuf,
        /// Its size.
        size_bytes: u64,
        /// The bound.
        bound_bytes: u64,
    },
    /// Another process has the engine of this directory open.
    DirectoryLocked {
        /// The directory.
        path: PathBuf,
    },
    /// The directory holds no store: none was ever committed there.
    NoManifest {
        /// The directory.
        path: PathBuf,
    },
    /// The directory holds the files of a store, and not `MANIFEST`, which says what they are: a copy missed it, for
    /// instance. Nothing is changed there.
    ManifestMissing {
        /// The directory.
        path: PathBuf,
    },
    /// The manifest is refused.
    Manifest(ManifestError),
    /// A segment's directory or footer is refused.
    Segment {
        /// The segment.
        number: SegmentNumber,
        /// Why.
        error: SegmentFormatError,
    },
    /// The segments a bulk load handed over are not those the manifest names
    /// ([`BulkLoad::finish_adopting_written`](crate::BulkLoad::finish_adopting_written)).
    AdoptedSegmentsMismatch {
        /// The segments handed over.
        adopted_count: usize,
        /// The segments the manifest names.
        named_count: usize,
    },
    /// A segment a bulk load handed over is not the one the manifest names at its place.
    AdoptedSegmentNumber {
        /// The segment handed over.
        adopted: SegmentNumber,
        /// The segment the manifest names.
        named: SegmentNumber,
    },
    /// The state names another script table than the one a bulk load handed over.
    AdoptedTableMismatch {
        /// The table handed over, by file number.
        adopted: u64,
        /// The table the state names.
        named: u64,
    },
    /// The file of the table a bulk load handed over has another size than it wrote.
    AdoptedTableFileSize {
        /// The table file.
        number: u64,
        /// The size written.
        expected_bytes: u64,
        /// The size found.
        found_bytes: u64,
    },
    /// A segment file has another size than the manifest records.
    SegmentFileSize {
        /// The segment.
        number: SegmentNumber,
        /// The size the manifest records.
        expected_bytes: u64,
        /// The size found.
        found_bytes: u64,
    },
    /// A page record's envelope is refused.
    PageRecord {
        /// The segment.
        number: SegmentNumber,
        /// The page.
        page_position: usize,
        /// Why.
        error: RecordError,
    },
    /// A page does not decode.
    PageContent {
        /// The segment.
        number: SegmentNumber,
        /// The page.
        page_position: usize,
        /// Why.
        error: CoinPageDecodeError,
    },
    /// A page of a deletion list does not decode.
    DeletionPage {
        /// The deletion list.
        number: SegmentNumber,
        /// The page.
        page_position: usize,
        /// Why.
        error: DeletionPageError,
    },
    /// A page holds coins outside its range or out of order.
    PageOutOfOrder {
        /// The segment.
        number: SegmentNumber,
        /// The page.
        page_position: usize,
    },
    /// Coins could not be put in a page.
    PageEncode(CoinPageEncodeError),
    /// The script table file is refused.
    Table(ScriptTableError),
    /// The script table file is damaged or too large.
    TableFile {
        /// What is wrong.
        description: String,
    },
    /// Coins of a young unit could not be written to the journal.
    JournalEncode(JournalEncodeError),
    /// The journal does not start with the complete unit of its checkpoint: data the
    /// disk had confirmed is missing, and nothing older is left. Put a whole copy back, or load the set again.
    CheckpointUnitMissing {
        /// The sequence the manifest expects.
        expected_sequence: u64,
    },
    /// A journal is damaged before blocks that were on the disk for good, or is missing with them: no crash
    /// does that, but a failing disk, another program, or a copy that is not whole. Nothing was changed.
    ///
    /// Whoever has every block after `last_readable` may go back to it with
    /// [`DamagedJournal::GoBack`](crate::DamagedJournal::GoBack), and apply them again.
    JournalDamaged {
        /// The file, or the one before it when it is missing.
        path: PathBuf,
        /// What is wrong there.
        fault: JournalFault,
        /// The last unit that can be read.
        last_readable: UnitCommit,
        /// A later one that was on the disk for good, the last one known.
        synced_sequence: u64,
    },
    /// Asked to go back before the damage ([`DamagedJournal::GoBack`](crate::DamagedJournal::GoBack)), the store
    /// cannot: the journal that is lost had the word of a merge, and what it replaced is deleted. The set has to
    /// be loaded again.
    NoWayBack {
        /// A file of the state before the damage, deleted since.
        missing: PathBuf,
    },
    /// Coins given to a bulk load or a merge are not in strictly increasing key order.
    KeysOutOfOrder {
        /// The coin before.
        previous: OutPoint,
        /// The coin that does not come after it.
        next: OutPoint,
    },
    /// A coin given to a bulk load starts with `OP_RETURN`, the byte `0x6a`: nobody can spend it, and no block brings it
    /// to a set. Kept here, it could be spent, and never given back by an undo.
    CoinNeverSpendable {
        /// The coin.
        outpoint: OutPoint,
    },
    /// A layer deletes a coin that no older one holds, or holds a coin that an older one still
    /// has: the files are not those of a set.
    InconsistentMerge {
        /// The coin.
        outpoint: OutPoint,
    },
    /// The engine stopped after a storage failure; it must be reopened.
    Stopped {
        /// The first failure.
        first_failure: String,
    },
    /// A block could not be applied.
    Apply(ApplyError),
    /// Every file number is used: the manifest names the last one.
    FileNumbersExhausted,
    /// The visitor of a walk stopped it.
    WalkStopped {
        /// Why, in the visitor's words.
        reason: String,
    },
    /// A merge record of the journal does not fit the segments it edits: the files it
    /// names cannot be trusted.
    InvalidMergeRecord {
        /// The segment the record replaces.
        replaced_segment: SegmentNumber,
        /// What does not fit.
        fault: MergeRecordFault,
    },
    /// The maintenance thread ended without reporting why (it panicked): the engine stops.
    MaintenanceVanished,
    /// The maintenance thread's view of the segments differs from the block's thread's:
    /// a defect of the engine, caught before anything is written.
    MaintenanceOutOfStep {
        /// The segment that differs.
        segment: SegmentNumber,
    },
    /// The key that masks the files could not be read, drawn or written.
    ObfuscationKey(KeyFileError),
    /// The directory has no key file, but its manifest reads with the key its own first
    /// bytes give (the manifest's magic masked by a key): its files are masked and their
    /// key is lost. Never opened on unreadable bytes; the state is rebuilt.
    ObfuscationKeyMissing {
        /// Where the key's file should be.
        path: PathBuf,
    },
    /// A step of the maintenance thread was about to delete a file its own durable
    /// manifest still names: a defect of the engine, caught before the file is gone, so that
    /// the state on disk stays one that opens.
    DeletingNamedFile {
        /// The step: a flush, a merge of runs or a round step.
        step: &'static str,
        /// The file.
        path: PathBuf,
    },
    /// The manifest names sorted runs, and the engine is opened under the default
    /// policy, whose rounds would write a manifest without them and lose their entries.
    RunsWithoutTheirPolicy {
        /// The runs the manifest names.
        runs: usize,
    },
    /// A cache's write is asked of an engine under the default policy, which
    /// keeps no runs.
    RunWriteWithoutItsPolicy,
    /// The source of a run said that it must not be written.
    RunSourceNotReady {
        /// Why, in the source's words.
        reason: String,
    },
}

/// What is wrong with a journal ([`EngineError::JournalDamaged`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalFault {
    /// Its bytes do not read from there on.
    DamagedAfter {
        /// Where its last whole unit ends: 0 for a file that is empty, or whose first bytes are changed.
        offset_bytes: u64,
    },
    /// It is whole, and the journal of the units after it is not there.
    NextOneMissing,
}

/// What a merge record gets wrong about the segments it edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeRecordFault {
    /// The segment it replaces is not in the list.
    UnknownSegment,
    /// Its first replacement does not start where the replaced segment started.
    LowerBoundMismatch,
    /// Its replacements' bounds do not increase, or reach the next segment's.
    BoundsOutOfOrder,
    /// A replacement's number is already used by a segment.
    NumberInUse,
}

impl EngineError {
    /// Whether a file of the store is in a format that this crate does not read. Its checksum is right: a later version of
    /// this crate wrote it, and reads it.
    #[must_use]
    pub fn is_of_a_later_version(&self) -> bool {
        matches!(
            self,
            EngineError::Manifest(ManifestError::UnknownVersion { .. })
                | EngineError::Segment {
                    error: SegmentFormatError::UnknownVersion { found: Some(_) },
                    ..
                }
        )
    }

    /// Whether the files are no longer those of a whole store: only a copy, or a store made again,
    /// brings the coins back. Any other error leaves them as they were: a full disk, a file that may not
    /// be opened, another program that has the store, a call that does not fit it.
    #[must_use]
    pub fn is_damage(&self) -> bool {
        match self {
            // A file of the store that is missing, or that ends too soon.
            EngineError::FileSystem { kind, .. } => {
                matches!(kind, io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof)
            }
            EngineError::ObfuscationKey(error) => {
                matches!(error, KeyFileError::WrongLength { .. })
            }
            EngineError::Manifest(_) | EngineError::Segment { .. } => !self.is_of_a_later_version(),
            EngineError::FileAboveBound { .. }
            | EngineError::ManifestMissing { .. }
            | EngineError::AdoptedTableFileSize { .. }
            | EngineError::SegmentFileSize { .. }
            | EngineError::PageRecord { .. }
            | EngineError::PageContent { .. }
            | EngineError::DeletionPage { .. }
            | EngineError::PageOutOfOrder { .. }
            | EngineError::Table(_)
            | EngineError::TableFile { .. }
            | EngineError::CheckpointUnitMissing { .. }
            | EngineError::JournalDamaged { .. }
            | EngineError::NoWayBack { .. }
            | EngineError::InconsistentMerge { .. }
            | EngineError::InvalidMergeRecord { .. }
            | EngineError::ObfuscationKeyMissing { .. } => true,
            #[cfg(any(test, feature = "test-support"))]
            EngineError::InjectedFault { .. } => false,
            EngineError::DirectoryNotEmpty { .. }
            | EngineError::DirectoryLocked { .. }
            | EngineError::NoManifest { .. }
            | EngineError::AdoptedSegmentsMismatch { .. }
            | EngineError::AdoptedSegmentNumber { .. }
            | EngineError::AdoptedTableMismatch { .. }
            | EngineError::PageEncode(_)
            | EngineError::JournalEncode(_)
            | EngineError::KeysOutOfOrder { .. }
            | EngineError::CoinNeverSpendable { .. }
            | EngineError::Stopped { .. }
            | EngineError::Apply(_)
            | EngineError::FileNumbersExhausted
            | EngineError::WalkStopped { .. }
            | EngineError::MaintenanceVanished
            | EngineError::MaintenanceOutOfStep { .. }
            | EngineError::DeletingNamedFile { .. }
            | EngineError::RunsWithoutTheirPolicy { .. }
            | EngineError::RunWriteWithoutItsPolicy
            | EngineError::RunSourceNotReady { .. } => false,
        }
    }
}

impl fmt::Display for EngineError {
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per variant, each its message: splitting the match would scatter them"
    )]
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::FileSystem {
                operation,
                path,
                message,
                ..
            } => write!(formatter, "{operation} {}: {message}", path.display()),
            #[cfg(any(test, feature = "test-support"))]
            EngineError::InjectedFault { step } => {
                write!(formatter, "stopped by the test before {step:?}")
            }
            EngineError::DirectoryNotEmpty { path } => {
                write!(formatter, "{} already holds files", path.display())
            }
            EngineError::FileAboveBound {
                path,
                size_bytes,
                bound_bytes,
            } => write!(
                formatter,
                "{} is {size_bytes} bytes long, more than the {bound_bytes} ever written",
                path.display()
            ),
            EngineError::DirectoryLocked { path } => {
                write!(
                    formatter,
                    "{} is open already, in this program or in another",
                    path.display()
                )
            }
            EngineError::NoManifest { path } => {
                write!(formatter, "{} holds no store", path.display())
            }
            EngineError::ManifestMissing { path } => {
                write!(
                    formatter,
                    "{} holds the files of a store, without the one named MANIFEST: put a whole copy back",
                    path.display()
                )
            }
            EngineError::Manifest(error) => write!(formatter, "manifest: {error}"),
            EngineError::Segment { number, error } => {
                write!(formatter, "segment {}: {error}", number.0)
            }
            EngineError::AdoptedSegmentsMismatch {
                adopted_count,
                named_count,
            } => write!(
                formatter,
                "the load wrote {adopted_count} segments, the manifest names {named_count}"
            ),
            EngineError::AdoptedSegmentNumber { adopted, named } => write!(
                formatter,
                "the load wrote segment {} where the manifest names {}",
                adopted.0, named.0
            ),
            EngineError::AdoptedTableMismatch { adopted, named } => write!(
                formatter,
                "the load wrote script table {adopted}, the manifest names {named}"
            ),
            EngineError::AdoptedTableFileSize {
                number,
                expected_bytes,
                found_bytes,
            } => write!(
                formatter,
                "script table {number} is {found_bytes} bytes long, {expected_bytes} were written"
            ),
            EngineError::SegmentFileSize {
                number,
                expected_bytes,
                found_bytes,
            } => write!(
                formatter,
                "segment {} is {found_bytes} bytes long, {expected_bytes} were written",
                number.0
            ),
            EngineError::PageRecord {
                number,
                page_position,
                error,
            } => write!(
                formatter,
                "segment {}, page {page_position}: {error}",
                number.0
            ),
            EngineError::PageContent {
                number,
                page_position,
                error,
            } => write!(
                formatter,
                "segment {}, page {page_position}: {error}",
                number.0
            ),
            EngineError::DeletionPage {
                number,
                page_position,
                error,
            } => write!(
                formatter,
                "deletion list {}, page {page_position}: {error}",
                number.0
            ),
            EngineError::PageOutOfOrder {
                number,
                page_position,
            } => write!(
                formatter,
                "segment {}, page {page_position}: coins out of order or out of its range",
                number.0
            ),
            EngineError::PageEncode(error) => write!(formatter, "coins not written: {error}"),
            EngineError::Table(error) => write!(formatter, "script table: {error}"),
            EngineError::TableFile { description } => {
                write!(formatter, "script table file: {description}")
            }
            EngineError::JournalEncode(error) => write!(formatter, "journal: {error}"),
            EngineError::CheckpointUnitMissing { expected_sequence } => write!(
                formatter,
                "the journal does not hold unit {expected_sequence}, which the manifest names"
            ),
            EngineError::JournalDamaged {
                path,
                fault,
                last_readable,
                synced_sequence,
            } => {
                let path = path.display();
                match fault {
                    JournalFault::DamagedAfter { offset_bytes } => write!(
                        formatter,
                        "the journal {path} is damaged after byte {offset_bytes}"
                    ),
                    JournalFault::NextOneMissing => {
                        write!(formatter, "the journal that follows {path} is missing")
                    }
                }?;
                write!(
                    formatter,
                    ": {} units that were on the disk for good cannot be read, and the last one that can is at \
                     height {}. Nothing was changed",
                    synced_sequence.saturating_sub(last_readable.sequence),
                    last_readable.tag.height,
                )
            }
            EngineError::NoWayBack { missing } => write!(
                formatter,
                "the store cannot go back before the damage: {}, which it was made of then, was replaced since. \
                 Load the set again. Nothing was changed",
                missing.display(),
            ),
            EngineError::KeysOutOfOrder { previous, next } => {
                write!(formatter, "{next} given after {previous}: not in key order")
            }
            EngineError::CoinNeverSpendable { outpoint } => write!(
                formatter,
                "what {outpoint} holds begins with the byte 0x6a, the letter j: that marks a coin that nobody can spend, \
                 and no store keeps one. Put a byte of yours before it"
            ),
            EngineError::InconsistentMerge { outpoint } => write!(
                formatter,
                "the layers of the store do not agree on {outpoint}"
            ),
            EngineError::Stopped { first_failure } => {
                write!(
                    formatter,
                    "the store stopped, open it again: {first_failure}"
                )
            }
            EngineError::Apply(error) => write!(formatter, "{error}"),
            EngineError::FileNumbersExhausted => {
                write!(formatter, "no file number is left for a new file")
            }
            EngineError::WalkStopped { reason } => write!(formatter, "walk stopped: {reason}"),
            EngineError::InvalidMergeRecord {
                replaced_segment,
                fault,
            } => write!(
                formatter,
                "the journal replaces segment {} wrongly: {fault}",
                replaced_segment.0
            ),
            EngineError::MaintenanceVanished => {
                write!(formatter, "the maintenance thread ended without a reason")
            }
            EngineError::MaintenanceOutOfStep { segment } => write!(
                formatter,
                "the maintenance thread has another view of segment {}",
                segment.0
            ),
            EngineError::ObfuscationKey(error) => write!(formatter, "{error}"),
            EngineError::ObfuscationKeyMissing { path } => write!(
                formatter,
                "the files are masked and their key, {}, is gone",
                path.display()
            ),
            EngineError::DeletingNamedFile { step, path } => write!(
                formatter,
                "{step} was about to delete {}, which the manifest names",
                path.display()
            ),
            EngineError::RunsWithoutTheirPolicy { runs } => write!(
                formatter,
                "the store holds {runs} sorted runs: open it with YoungZonePolicy::SortedRuns"
            ),
            EngineError::RunSourceNotReady { reason } => {
                write!(formatter, "the run must not be written: {reason}")
            }
            EngineError::RunWriteWithoutItsPolicy => write!(
                formatter,
                "a run is written only with YoungZonePolicy::SortedRuns"
            ),
        }
    }
}

impl std::error::Error for EngineError {}

/// Wraps an input or output failure with what was done and where.
pub(crate) fn io_error(operation: &'static str, path: &Path) -> impl Fn(io::Error) -> EngineError {
    let path = path.to_path_buf();
    move |error: io::Error| EngineError::FileSystem {
        operation,
        path: path.clone(),
        kind: error.kind(),
        message: error.to_string(),
    }
}

impl From<EngineError> for ApplyError {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "whatever fails in the store, its message goes through"
    )]
    fn from(error: EngineError) -> ApplyError {
        match error {
            EngineError::Apply(apply_error) => apply_error,
            other => ApplyError::Storage {
                description: other.to_string(),
            },
        }
    }
}
