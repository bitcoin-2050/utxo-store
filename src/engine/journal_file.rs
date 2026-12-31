// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The journal files: appended unit by unit, replayed at opening as one chain up to the
//! last complete unit, and cut there.
//!
//! The chain starts with the **base**, the file the manifest names: its first unit is the
//! whole young zone at the manifest's sequence. Units follow, in the base itself until the
//! first round of maintenance, then in **continuation** files: each starts with a header
//! frame naming the sequence of its first unit, and is opened when a round starts, so that
//! the units before it never change again. Merge records sit between units.
//!
//! Replay stops at the first frame that is cut, damaged, out of sequence or out of place: what
//! follows is the part of the journal a crash did not let the disk keep, and the caller applies those
//! blocks again. A continuation that does not start right after the unit replay reached is dropped
//! too. The state is always a prefix of the history, never a mix.
//!
//! A crash loses only what was not synced. Each sync is followed by a frame that says how far it
//! went: when one is found after the place where replay stopped, the units dropped were on the disk
//! for good, and the file is damaged ([`EngineError::JournalDamaged`]).

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use crate::contract::OutPoint;
use crate::engine::error::{EngineError, JournalFault, io_error};
use crate::engine::fault::{FaultPlan, WriteStep};
use crate::engine::files::{file_number_of, sync_directory};
use crate::engine::journal_format::{
    FRAME_CHECKSUM_SIZE_BYTES, FRAME_LENGTH_SIZE_BYTES, JournalFrame, JournalFrameError,
    UnitCommit, UnitDelta, announced_payload_size, decode_journal_frame, encode_synced,
    encode_unit_change, last_synced_in,
};
use crate::engine::manifest::{Manifest, SegmentEntry};
use crate::engine::merge_record::{MergeCommit, MergeEffect, encode_continuation_header};
use crate::engine::obfuscation::{ObfuscatedReader, ObfuscationKey};
use crate::engine::options::DamagedJournal;
use crate::engine::segment_edit::apply_segment_edit;
use crate::engine::young::YoungZone;
use crate::held_files;
use crate::sizes::size_as_u64;

const READ_BUFFER_BYTES: usize = 1 << 20;
/// The extension of every journal file, base or continuation.
pub(crate) const JOURNAL_EXTENSION: &str = "journal";
/// Bytes of a continuation header frame: length, kind, first sequence, checksum.
const CONTINUATION_HEADER_SIZE_BYTES: usize =
    FRAME_LENGTH_SIZE_BYTES + 1 + 8 + FRAME_CHECKSUM_SIZE_BYTES;
/// A synced frame, of the size of a header, may be cut between two pieces of a file: all but its
/// last byte.
const SEARCHED_AGAIN_BYTES: usize = CONTINUATION_HEADER_SIZE_BYTES - 1;

/// The file name of journal `number`.
pub(crate) fn journal_file_name(number: u64) -> String {
    format!("{number:016x}.{JOURNAL_EXTENSION}")
}

/// A frame that is well formed but cannot be where it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MisplacedFrame {
    /// Tombstone removals inside a block's unit: only a merge removes tombstones.
    TombstoneRemovalsInUnit,
    /// Young coins inside a merge record: a merge only removes them.
    YoungCoinsInMergeRecord,
    /// A merge record that does not follow the last unit replayed.
    MergeOutOfSequence {
        /// The unit replay stands after.
        last_sequence: u64,
        /// The unit the record says it follows.
        follows_sequence: u64,
    },
    /// A merge record before the checkpoint's unit.
    MergeBeforeCheckpoint,
    /// A continuation header anywhere but at the start of a continuation file.
    ContinuationInsideFile,
    /// A synced frame inside a unit or a merge record: a sync comes after a whole one.
    SyncedInsideUnit,
}

/// Why replay stopped before the end of the chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailReason {
    /// A frame is cut, damaged or malformed.
    Frame(JournalFrameError),
    /// A unit's sequence does not follow the one before, or a continuation file does not
    /// start right after the unit replay reached.
    SequenceGap {
        /// The sequence expected.
        expected: u64,
        /// The sequence read.
        found: u64,
    },
    /// The file ends inside a unit or a merge record, after some of its frames.
    UnitWithoutCommit,
    /// A frame that cannot be where it is.
    Misplaced(MisplacedFrame),
}

/// What replaying the journal found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalReplay {
    /// The last unit replayed.
    pub last_commit: UnitCommit,
    /// Units replayed after the checkpoint's own.
    pub units_after_checkpoint: u64,
    /// Bytes of the complete units of the last file kept: where appending resumes.
    pub valid_length_bytes: u64,
    /// Bytes dropped after them (later files of the chain included), and why; `None` when
    /// the chain ended cleanly.
    pub dropped_tail: Option<(u64, TailReason)>,
    /// Merge records replayed.
    pub merge_records: u64,
}

/// The journal being appended to.
#[derive(Debug)]
pub(crate) struct JournalWriter {
    file: Arc<JournalFile>,
    length_bytes: u64,
    /// Whether the directory entry of the file is known to be durable: false for a
    /// continuation until the directory is synced once after its creation, or after the
    /// opening of a store that needed no sync.
    is_directory_entry_durable: bool,
    /// The last unit that a synced frame of this file names.
    marked_sequence: Option<u64>,
    /// The key the file's bytes are obfuscated by.
    obfuscation: ObfuscationKey,
}

impl JournalWriter {
    /// A new base whose only unit is the whole young zone, synced.
    pub(crate) fn create_with_checkpoint(
        directory: &Path,
        number: u64,
        young: &YoungZone,
        commit: UnitCommit,
        obfuscation: ObfuscationKey,
    ) -> Result<JournalWriter, EngineError> {
        let base = JournalWriter::write_checkpoint(directory, number, young, commit, obfuscation)?;
        base.sync_new_file(&FaultPlan::none())?;
        Ok(base)
    }

    /// The same, but for the sync, which is left to the caller ([`JournalWriter::sync_new_file`]).
    pub(crate) fn write_checkpoint(
        directory: &Path,
        number: u64,
        young: &YoungZone,
        commit: UnitCommit,
        obfuscation: ObfuscationKey,
    ) -> Result<JournalWriter, EngineError> {
        let path = directory.join(journal_file_name(number));
        let mut unit =
            encode_unit_change(&young.as_change(), commit).map_err(EngineError::JournalEncode)?;
        obfuscation.apply(&mut unit, 0);
        let mut file = File::create_new(&path).map_err(io_error("creating journal", &path))?;
        file.write_all(&unit)
            .map_err(io_error("writing journal", &path))?;
        // The manifest that names a base is renamed and its directory synced after it.
        Ok(JournalWriter {
            file: JournalFile::shared(file, path),
            length_bytes: size_as_u64(unit.len()),
            is_directory_entry_durable: true,
            marked_sequence: None,
            obfuscation,
        })
    }

    /// Brings a journal just written to the disk, whatever the size of the file was.
    pub(crate) fn sync_new_file(&self, faults: &FaultPlan) -> Result<(), EngineError> {
        let JournalFile { path, file, .. } = self.file.as_ref();
        file.sync_all().map_err(io_error("syncing journal", path))?;
        faults.note_synced(path);
        Ok(())
    }

    /// A new continuation whose first unit will be `first_sequence`, its header written
    /// and not yet synced.
    pub(crate) fn create_continuation(
        directory: &Path,
        number: u64,
        first_sequence: u64,
        obfuscation: ObfuscationKey,
    ) -> Result<JournalWriter, EngineError> {
        let path = directory.join(journal_file_name(number));
        let mut header = encode_continuation_header(first_sequence);
        obfuscation.apply(&mut header, 0);
        let mut file = File::create_new(&path).map_err(io_error("creating journal", &path))?;
        file.write_all(&header)
            .map_err(io_error("writing journal", &path))?;
        Ok(JournalWriter {
            file: JournalFile::shared(file, path),
            length_bytes: size_as_u64(header.len()),
            is_directory_entry_durable: false,
            marked_sequence: None,
            obfuscation,
        })
    }

    /// Reopens the last journal of a replayed chain for appending, cut after its last
    /// complete unit. `is_directory_entry_durable`: whether the opening synced the directory.
    pub(crate) fn reopen(
        path: &Path,
        valid_length_bytes: u64,
        is_directory_entry_durable: bool,
        obfuscation: ObfuscationKey,
    ) -> Result<JournalWriter, EngineError> {
        let mut file = held_files::open_with(OpenOptions::new().write(true), path)
            .map_err(io_error("opening journal", path))?;
        let current_length = file
            .metadata()
            .map_err(io_error("reading journal size", path))?
            .len();
        if current_length != valid_length_bytes {
            file.set_len(valid_length_bytes)
                .map_err(io_error("cutting journal", path))?;
            file.sync_all().map_err(io_error("syncing journal", path))?;
        }
        let end = io::SeekFrom::Start(valid_length_bytes);
        io::Seek::seek(&mut file, end).map_err(io_error("seeking journal", path))?;
        Ok(JournalWriter {
            file: JournalFile::shared(file, path.to_path_buf()),
            length_bytes: valid_length_bytes,
            is_directory_entry_durable,
            marked_sequence: None,
            obfuscation,
        })
    }

    /// Appends one unit or one merge record, in one write.
    pub(crate) fn append(&mut self, unit: &[u8]) -> Result<(), EngineError> {
        let mut obfuscated = unit.to_vec();
        self.obfuscation.apply(&mut obfuscated, self.length_bytes);
        let mut writer: &File = &self.file.file;
        writer
            .write_all(&obfuscated)
            .map_err(io_error("appending to journal", self.path()))?;
        self.length_bytes += size_as_u64(unit.len());
        Ok(())
    }

    /// Makes every appended unit durable, and the file's directory entry the first time; then
    /// writes that they are, up to `last_sequence`. The journals before this one are synced already.
    pub(crate) fn sync(
        &mut self,
        last_sequence: u64,
        faults: &FaultPlan,
    ) -> Result<(), EngineError> {
        let JournalFile { path, file, .. } = self.file.as_ref();
        self.file.unless_one_failed(|| {
            faults.check(WriteStep::JournalSync)?;
            sync_journal_file(file, path, faults)
        })?;
        if !self.is_directory_entry_durable {
            let directory = path.parent().unwrap_or(Path::new("."));
            sync_directory(directory, faults)?;
            self.is_directory_entry_durable = true;
        }
        if self.marked_sequence != Some(last_sequence) {
            // Not synced itself: without it, damage is taken for a crash, as before it was written.
            self.append(&encode_synced(last_sequence))?;
            self.marked_sequence = Some(last_sequence);
        }
        Ok(())
    }

    /// Bytes of the journal.
    pub(crate) fn length_bytes(&self) -> u64 {
        self.length_bytes
    }

    /// Where the journal is.
    pub(crate) fn path(&self) -> &Path {
        &self.file.path
    }

    /// The open file, shared with the maintenance thread, which syncs it before deleting a
    /// segment a merge record replaced.
    pub(crate) fn shared_file(&self) -> Arc<JournalFile> {
        Arc::clone(&self.file)
    }
}

/// An open journal, that the block's thread and the maintenance thread both sync.
///
/// The system tells once of a write it lost: the sync after the one that failed finds nothing left to write, and
/// succeeds without the bytes ("Handling errors during writeback", in `vfs.rst` of the kernel of Linux). So the
/// first failure is kept, and answers every sync after it.
#[derive(Debug)]
pub(crate) struct JournalFile {
    path: PathBuf,
    file: File,
    /// Locked during a sync, for the other thread to wait for its answer.
    first_failure: Mutex<Option<EngineError>>,
}

impl JournalFile {
    fn shared(file: File, path: PathBuf) -> Arc<JournalFile> {
        Arc::new(JournalFile {
            path,
            file,
            first_failure: Mutex::new(None),
        })
    }

    /// Makes the data written so far durable.
    ///
    /// # Errors
    ///
    /// The system's failure, or that of an earlier sync.
    pub(crate) fn sync(&self, faults: &FaultPlan) -> Result<(), EngineError> {
        self.unless_one_failed(|| sync_journal_file(&self.file, &self.path, faults))
    }

    /// Does `sync`, unless one failed before.
    fn unless_one_failed(
        &self,
        sync: impl FnOnce() -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let mut first_failure = self
            .first_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(failure) = first_failure.as_ref() {
            return Err(failure.clone());
        }
        let synced = sync();
        *first_failure = synced.as_ref().err().cloned();
        synced
    }
}

/// Makes the data of an open journal durable.
pub(crate) fn sync_journal_file(
    file: &File,
    path: &Path,
    faults: &FaultPlan,
) -> Result<(), EngineError> {
    file.sync_data()
        .map_err(io_error("syncing journal", path))?;
    faults.note_synced(path);
    Ok(())
}

/// The journal files of a directory, sorted into the chain the manifest starts.
#[derive(Debug, Clone, Default)]
pub(crate) struct ChainFiles {
    /// The base, which the manifest names.
    pub(crate) base: PathBuf,
    /// Continuations that start after the base's checkpoint, by first sequence.
    pub(crate) continuations: Vec<(u64, PathBuf)>,
    /// Journal files of older bases, or that cannot be continuations: never replayed.
    pub(crate) obsolete: Vec<PathBuf>,
    /// The obsolete one whose first bytes do not read, the last made of them: units that are missing were
    /// there.
    pub(crate) unreadable: Option<PathBuf>,
}

/// Sorts the journal files of `directory` into the chain `manifest` starts.
///
/// Two rounds without a unit between them close their journals at the same unit, and both continuations start at the
/// next one. The first is of the round before: its merges are in the manifest already, and a killed engine may not
/// have deleted it. The files take their numbers in the order they are made, and a base takes its own after the
/// continuation of its round: of those that start right after the base with a lower number, the highest one is it.
pub(crate) fn discover_chain(
    directory: &Path,
    manifest: &Manifest,
    obfuscation: ObfuscationKey,
) -> Result<ChainFiles, EngineError> {
    let mut chain = ChainFiles {
        base: directory.join(journal_file_name(manifest.journal_file_number)),
        ..ChainFiles::default()
    };
    let mut right_after_base = Vec::new();
    let mut other_numbers = Vec::new();
    let mut last_unreadable = None;
    let first_after_base = manifest.commit.sequence.saturating_add(1);
    for (number, path) in journals_in(directory)? {
        if path == chain.base {
            continue;
        }
        let is_older_than_base = number < manifest.journal_file_number;
        let start = read_journal_start(&path, obfuscation)?;
        match start {
            JournalStart::Continuation { first_sequence }
                if first_sequence == first_after_base && is_older_than_base =>
            {
                right_after_base.push((number, path));
            }
            JournalStart::Continuation { first_sequence }
                if first_sequence > manifest.commit.sequence =>
            {
                chain.continuations.push((first_sequence, path));
            }
            JournalStart::Continuation { .. }
            | JournalStart::OtherFrame
            | JournalStart::Unreadable => {
                if start == JournalStart::Unreadable {
                    last_unreadable = last_unreadable.max(Some((number, path.clone())));
                }
                other_numbers.push(number);
                chain.obsolete.push(path);
            }
        }
    }
    chain.unreadable = last_unreadable.map(|(_, path)| path);
    right_after_base.sort();
    if let Some((number, path)) = right_after_base.pop() {
        // An older base, or a continuation whose header is damaged, came after it: it is of a round before.
        let is_of_a_round_before = other_numbers
            .iter()
            .any(|other| (number..manifest.journal_file_number).contains(other));
        if is_of_a_round_before {
            chain.obsolete.push(path);
        } else {
            chain.continuations.push((first_after_base, path));
        }
    }
    let of_rounds_before = right_after_base.into_iter().map(|(_, path)| path);
    chain.obsolete.extend(of_rounds_before);
    chain.continuations.sort();
    Ok(chain)
}

/// The journal files of `directory`, with the number of each.
fn journals_in(directory: &Path) -> Result<Vec<(u64, PathBuf)>, EngineError> {
    let mut journals = Vec::new();
    let entries =
        fs::read_dir(directory).map_err(io_error("listing engine directory", directory))?;
    for entry in entries {
        let path = entry
            .map_err(io_error("listing engine directory", directory))?
            .path();
        let is_journal = path
            .extension()
            .is_some_and(|extension| extension == JOURNAL_EXTENSION);
        if is_journal {
            let file_name = path.file_name().and_then(|name| name.to_str());
            let number = file_name.and_then(file_number_of).unwrap_or_default();
            journals.push((number, path));
        }
    }
    Ok(journals)
}

/// How a journal file starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JournalStart {
    /// With the header of a continuation, which names its first unit.
    Continuation { first_sequence: u64 },
    /// With another frame, or one longer than a header: an older base.
    OtherFrame,
    /// With no frame that reads: a crash cut its header, or its bytes were lost.
    Unreadable,
}

fn read_journal_start(
    path: &Path,
    obfuscation: ObfuscationKey,
) -> Result<JournalStart, EngineError> {
    let file = held_files::open(path).map_err(io_error("opening journal", path))?;
    let mut header = Vec::with_capacity(CONTINUATION_HEADER_SIZE_BYTES);
    let header_limit = size_as_u64(CONTINUATION_HEADER_SIZE_BYTES);
    ObfuscatedReader::new(file, obfuscation)
        .take(header_limit)
        .read_to_end(&mut header)
        .map_err(io_error("reading journal", path))?;
    let is_whole_header = header.len() == CONTINUATION_HEADER_SIZE_BYTES;
    Ok(match decode_journal_frame(&header) {
        Ok((JournalFrame::Continuation { first_sequence }, _)) => {
            JournalStart::Continuation { first_sequence }
        }
        Ok(_) => JournalStart::OtherFrame,
        Err(JournalFrameError::Truncated { .. }) if is_whole_header => JournalStart::OtherFrame,
        Err(_) => JournalStart::Unreadable,
    })
}

/// A journal of the chain that replay kept, and where its complete units end.
#[derive(Debug, Clone)]
pub(crate) struct KeptJournal {
    pub(crate) path: PathBuf,
    pub(crate) valid_length_bytes: u64,
    /// The sequence its header names; `None` for the base.
    pub(crate) first_sequence: Option<u64>,
}

/// What replaying a chain found: the report, the segments after the merge records, and
/// the journals kept (the last one is appended to next). The journals dropped after a gap
/// are named by nothing, and the recovery deletes them.
#[derive(Debug, Clone)]
pub(crate) struct ChainReplay {
    pub(crate) report: JournalReplay,
    pub(crate) segments: Vec<SegmentEntry>,
    pub(crate) kept: Vec<KeptJournal>,
}

/// How a file of the chain starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileRole {
    Base,
    Continuation,
}

/// Replays `chain` into `young`, which must be empty, from the state `manifest` names.
pub(crate) fn replay_chain(
    chain: &ChainFiles,
    manifest: &Manifest,
    young: &mut YoungZone,
    obfuscation: ObfuscationKey,
    damaged_journal: DamagedJournal,
) -> Result<ChainReplay, EngineError> {
    let mut state = ReplayState::new(manifest);
    let base = replay_file(&chain.base, FileRole::Base, &mut state, young, obfuscation)?;
    let mut kept = vec![KeptJournal {
        path: chain.base.clone(),
        valid_length_bytes: base.valid_length_bytes,
        first_sequence: None,
    }];
    let mut stop = base.stop;
    let mut is_next_missing = false;
    let mut dropped = Vec::new();
    for (first_sequence, path) in &chain.continuations {
        if stop.is_some() {
            dropped.push(path.clone());
            continue;
        }
        if *first_sequence != state.expected_sequence {
            is_next_missing = true;
            stop = Some(FileStop {
                dropped_bytes: 0,
                reason: TailReason::SequenceGap {
                    expected: state.expected_sequence,
                    found: *first_sequence,
                },
            });
            dropped.push(path.clone());
            continue;
        }
        let replayed = replay_file(path, FileRole::Continuation, &mut state, young, obfuscation)?;
        kept.push(KeptJournal {
            path: path.clone(),
            valid_length_bytes: replayed.valid_length_bytes,
            first_sequence: Some(*first_sequence),
        });
        stop = replayed.stop;
    }
    if let (DamagedJournal::Refuse, Some(last_readable)) = (damaged_journal, state.last_commit) {
        let unread = UnreadJournals {
            stopped: kept.last().filter(|_| stop.is_some()),
            is_next_missing,
            dropped: &dropped,
            obsolete: &chain.obsolete,
        };
        unread.refuse_units_synced_after(last_readable, obfuscation)?;
    }
    state.finish(kept, &dropped, stop)
}

/// The parts of the journals that replay did not take.
struct UnreadJournals<'chain> {
    /// The file where replay stopped, unread after its complete units.
    stopped: Option<&'chain KeptJournal>,
    /// Whether that file is whole, and the units after it were in a file that is not there.
    is_next_missing: bool,
    dropped: &'chain [PathBuf],
    /// Older bases, whose units the manifest covers, or continuations whose header is damaged.
    obsolete: &'chain [PathBuf],
}

impl UnreadJournals<'_> {
    /// Refuses the chain if a unit after `last_readable` was synced: a crash cannot lose it, and
    /// what holds it is damaged.
    fn refuse_units_synced_after(
        &self,
        last_readable: UnitCommit,
        obfuscation: ObfuscationKey,
    ) -> Result<(), EngineError> {
        let after_stop = self
            .stopped
            .map(|kept| (kept.path.as_path(), kept.valid_length_bytes));
        let whole_files = self.dropped.iter().chain(self.obsolete);
        let whole_files = whole_files.map(|path| (path.as_path(), 0));
        let mut first_unread = None;
        for (path, offset_bytes) in after_stop.into_iter().chain(whole_files) {
            let (first_path, first_offset_bytes) =
                *first_unread.get_or_insert((path, offset_bytes));
            let synced = last_synced_after(path, offset_bytes, obfuscation)?;
            let lost = synced.filter(|synced| *synced > last_readable.sequence);
            if let Some(synced_sequence) = lost {
                let fault = if self.is_next_missing {
                    JournalFault::NextOneMissing
                } else {
                    JournalFault::DamagedAfter {
                        offset_bytes: first_offset_bytes,
                    }
                };
                return Err(EngineError::JournalDamaged {
                    path: first_path.to_path_buf(),
                    fault,
                    last_readable,
                    synced_sequence,
                });
            }
        }
        Ok(())
    }
}

/// The last unit that a synced frame of the file at `path`, a journal or the synced mark, names from
/// `offset_bytes` on.
pub(crate) fn last_synced_after(
    path: &Path,
    offset_bytes: u64,
    obfuscation: ObfuscationKey,
) -> Result<Option<u64>, EngineError> {
    let file = held_files::open(path).map_err(io_error("opening", path))?;
    let mut reader =
        BufReader::with_capacity(READ_BUFFER_BYTES, ObfuscatedReader::new(file, obfuscation));
    let mut passed = (&mut reader).take(offset_bytes);
    io::copy(&mut passed, &mut io::sink()).map_err(io_error("reading", path))?;
    let mut last = None;
    let mut unread = Vec::new();
    loop {
        // The end of a piece may be the start of a frame: it is looked at again with the next.
        let kept_from = unread.len().saturating_sub(SEARCHED_AGAIN_BYTES);
        unread.drain(..kept_from);
        let piece_bytes = (&mut reader)
            .take(size_as_u64(READ_BUFFER_BYTES))
            .read_to_end(&mut unread)
            .map_err(io_error("reading", path))?;
        if piece_bytes == 0 {
            return Ok(last);
        }
        last = last.max(last_synced_in(&unread));
    }
}

/// Where a file's replay stopped before its end, and how many bytes it dropped.
#[derive(Debug, Clone)]
struct FileStop {
    dropped_bytes: u64,
    reason: TailReason,
}

/// What replaying one file found.
struct FileReplay {
    valid_length_bytes: u64,
    stop: Option<FileStop>,
}

/// Replays the frames of one file of the chain.
fn replay_file(
    path: &Path,
    role: FileRole,
    state: &mut ReplayState,
    young: &mut YoungZone,
    obfuscation: ObfuscationKey,
) -> Result<FileReplay, EngineError> {
    let file = held_files::open(path).map_err(io_error("opening journal", path))?;
    let file_length = file
        .metadata()
        .map_err(io_error("reading journal size", path))?
        .len();
    let mut reader =
        BufReader::with_capacity(READ_BUFFER_BYTES, ObfuscatedReader::new(file, obfuscation));
    state.start_file(role);
    let stop_reason = loop {
        match read_frame(&mut reader, path)? {
            FrameRead::Frame(frame, size) => {
                if let Some(reason) = state.take_frame(frame, size, young)? {
                    break Some(reason);
                }
            }
            FrameRead::CleanEnd => break state.pending_reason(),
            FrameRead::Stop(reason) => break Some(reason),
        }
    };
    let valid_length_bytes = state.file_valid_length_bytes;
    let stop = stop_reason.map(|reason| FileStop {
        dropped_bytes: file_length.saturating_sub(valid_length_bytes),
        reason,
    });
    Ok(FileReplay {
        valid_length_bytes,
        stop,
    })
}

/// One step of reading frames.
enum FrameRead {
    Frame(JournalFrame, u64),
    CleanEnd,
    Stop(TailReason),
}

/// Reads the next frame, bounded before any allocation.
fn read_frame(reader: &mut impl Read, path: &Path) -> Result<FrameRead, EngineError> {
    let mut length_bytes = [0_u8; FRAME_LENGTH_SIZE_BYTES];
    let length_read = read_up_to(reader, &mut length_bytes, path)?;
    if length_read == 0 {
        return Ok(FrameRead::CleanEnd);
    }
    let cut_frame = |needed_bytes, available_bytes| {
        FrameRead::Stop(TailReason::Frame(JournalFrameError::Truncated {
            needed_bytes,
            available_bytes,
        }))
    };
    if length_read < FRAME_LENGTH_SIZE_BYTES {
        return Ok(cut_frame(FRAME_LENGTH_SIZE_BYTES, length_read));
    }
    let payload_size = match announced_payload_size(length_bytes) {
        Ok(payload_size) => payload_size,
        Err(error) => return Ok(FrameRead::Stop(TailReason::Frame(error))),
    };
    let frame_size = FRAME_LENGTH_SIZE_BYTES + payload_size + FRAME_CHECKSUM_SIZE_BYTES;
    let mut payload_and_checksum = vec![0_u8; payload_size + FRAME_CHECKSUM_SIZE_BYTES];
    let rest_read = read_up_to(reader, &mut payload_and_checksum, path)?;
    if rest_read < payload_and_checksum.len() {
        return Ok(cut_frame(frame_size, FRAME_LENGTH_SIZE_BYTES + rest_read));
    }
    let mut frame = Vec::with_capacity(frame_size);
    frame.extend_from_slice(&length_bytes);
    frame.extend_from_slice(&payload_and_checksum);
    match decode_journal_frame(&frame) {
        Ok((decoded, size)) => Ok(FrameRead::Frame(decoded, size_as_u64(size))),
        Err(error) => Ok(FrameRead::Stop(TailReason::Frame(error))),
    }
}

/// Fills `buffer` as far as the file goes: the bytes read.
fn read_up_to(
    reader: &mut impl Read,
    buffer: &mut [u8],
    path: &Path,
) -> Result<usize, EngineError> {
    let mut filled = 0;
    while let Some(unfilled) = buffer.get_mut(filled..) {
        if unfilled.is_empty() {
            break;
        }
        let read = match reader.read(unfilled) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(io_error("reading journal", path)(error)),
        };
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

/// The frames of the unit or merge record being read, not yet committed.
#[derive(Default)]
struct PendingFrames {
    delta: UnitDelta,
    tombstone_removals: Vec<OutPoint>,
    length_bytes: u64,
    has_frames: bool,
}

/// What replay has done so far, across the files of the chain.
struct ReplayState {
    expected_sequence: u64,
    checkpoint_sequence: u64,
    last_commit: Option<UnitCommit>,
    units_after_checkpoint: u64,
    merge_records: u64,
    segments: Vec<SegmentEntry>,
    role: FileRole,
    file_valid_length_bytes: u64,
    is_first_frame_of_file: bool,
    pending: PendingFrames,
}

impl ReplayState {
    fn new(manifest: &Manifest) -> ReplayState {
        ReplayState {
            expected_sequence: manifest.commit.sequence,
            checkpoint_sequence: manifest.commit.sequence,
            last_commit: None,
            units_after_checkpoint: 0,
            merge_records: 0,
            segments: manifest.segments.clone(),
            role: FileRole::Base,
            file_valid_length_bytes: 0,
            is_first_frame_of_file: true,
            pending: PendingFrames::default(),
        }
    }

    fn start_file(&mut self, role: FileRole) {
        self.role = role;
        self.file_valid_length_bytes = 0;
        self.is_first_frame_of_file = true;
        self.pending = PendingFrames::default();
    }

    /// Takes one frame; a reason when replay must stop.
    fn take_frame(
        &mut self,
        frame: JournalFrame,
        size: u64,
        young: &mut YoungZone,
    ) -> Result<Option<TailReason>, EngineError> {
        let is_first_frame = std::mem::replace(&mut self.is_first_frame_of_file, false);
        if let JournalFrame::Continuation { .. } = frame {
            let is_header = is_first_frame && self.role == FileRole::Continuation;
            if !is_header {
                return Ok(Some(misplaced(MisplacedFrame::ContinuationInsideFile)));
            }
            self.file_valid_length_bytes += size;
            return Ok(None);
        }
        if let JournalFrame::Synced { sequence } = frame {
            return Ok(self.take_synced(sequence, size));
        }
        self.pending.length_bytes += size;
        self.pending.has_frames = true;
        match frame {
            JournalFrame::YoungCoins(coins) => self.pending.delta.young_coins.extend(coins),
            JournalFrame::YoungRemovals(outpoints) => {
                self.pending.delta.young_removals.extend(outpoints);
            }
            JournalFrame::Tombstones(outpoints) => self.pending.delta.tombstones.extend(outpoints),
            JournalFrame::TombstoneRemovals(outpoints) => {
                self.pending.tombstone_removals.extend(outpoints);
            }
            JournalFrame::Commit(commit) => return Ok(self.commit(commit, young)),
            JournalFrame::MergeCommit(commit) => return self.commit_merge(&commit, young),
            JournalFrame::Continuation { .. } | JournalFrame::Synced { .. } => {}
        }
        Ok(None)
    }

    /// Passes over what a sync left, between two units, if no unit it names is missing.
    fn take_synced(&mut self, sequence: u64, size: u64) -> Option<TailReason> {
        if self.pending.has_frames {
            return Some(misplaced(MisplacedFrame::SyncedInsideUnit));
        }
        if sequence >= self.expected_sequence {
            return Some(TailReason::SequenceGap {
                expected: self.expected_sequence,
                found: sequence,
            });
        }
        self.file_valid_length_bytes += size;
        None
    }

    fn commit(&mut self, commit: UnitCommit, young: &mut YoungZone) -> Option<TailReason> {
        if !self.pending.tombstone_removals.is_empty() {
            return Some(misplaced(MisplacedFrame::TombstoneRemovalsInUnit));
        }
        if commit.sequence != self.expected_sequence {
            return Some(TailReason::SequenceGap {
                expected: self.expected_sequence,
                found: commit.sequence,
            });
        }
        let pending = std::mem::take(&mut self.pending);
        young.apply_delta(pending.delta);
        if commit.sequence != self.checkpoint_sequence {
            self.units_after_checkpoint += 1;
        }
        self.expected_sequence = commit.sequence.saturating_add(1);
        self.last_commit = Some(commit);
        self.file_valid_length_bytes += pending.length_bytes;
        None
    }

    /// Applies a merge record: its segment edit, then its effect on the young zone.
    fn commit_merge(
        &mut self,
        commit: &MergeCommit,
        young: &mut YoungZone,
    ) -> Result<Option<TailReason>, EngineError> {
        let Some(last_commit) = self.last_commit else {
            return Ok(Some(misplaced(MisplacedFrame::MergeBeforeCheckpoint)));
        };
        if commit.follows_sequence != last_commit.sequence {
            return Ok(Some(misplaced(MisplacedFrame::MergeOutOfSequence {
                last_sequence: last_commit.sequence,
                follows_sequence: commit.follows_sequence,
            })));
        }
        if !self.pending.delta.young_coins.is_empty() {
            return Ok(Some(misplaced(MisplacedFrame::YoungCoinsInMergeRecord)));
        }
        apply_segment_edit(&mut self.segments, commit)?;
        let pending = std::mem::take(&mut self.pending);
        let effect = MergeEffect {
            young_removals: pending.delta.young_removals,
            tombstone_removals: pending.tombstone_removals,
            tombstone_additions: pending.delta.tombstones,
        };
        young.apply_merge_effect(&effect);
        self.merge_records += 1;
        self.file_valid_length_bytes += pending.length_bytes;
        Ok(None)
    }

    fn pending_reason(&self) -> Option<TailReason> {
        if self.pending.has_frames {
            return Some(TailReason::UnitWithoutCommit);
        }
        None
    }

    fn finish(
        self,
        kept: Vec<KeptJournal>,
        dropped: &[PathBuf],
        stop: Option<FileStop>,
    ) -> Result<ChainReplay, EngineError> {
        let Some(last_commit) = self.last_commit else {
            return Err(EngineError::CheckpointUnitMissing {
                expected_sequence: self.checkpoint_sequence,
            });
        };
        let mut dropped_file_bytes = 0;
        for path in dropped {
            let metadata = fs::metadata(path).map_err(io_error("reading journal size", path))?;
            dropped_file_bytes += metadata.len();
        }
        let dropped_tail = stop.map(|stop| (stop.dropped_bytes + dropped_file_bytes, stop.reason));
        let valid_length_bytes = kept.last().map_or(0, |last| last.valid_length_bytes);
        Ok(ChainReplay {
            report: JournalReplay {
                last_commit,
                units_after_checkpoint: self.units_after_checkpoint,
                valid_length_bytes,
                dropped_tail,
                merge_records: self.merge_records,
            },
            segments: self.segments,
            kept,
        })
    }
}

fn misplaced(frame: MisplacedFrame) -> TailReason {
    TailReason::Misplaced(frame)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::panic,
        reason = "helpers of the tests: a failure is the test failure, with its location"
    )]

    use std::collections::VecDeque;
    use std::fs::{self, File};
    use std::io::{self, Read};
    use std::path::Path;

    use super::{
        FrameRead, JournalFile, READ_BUFFER_BYTES, TailReason, last_synced_after, read_frame,
        read_up_to,
    };
    use crate::engine::error::EngineError;
    use crate::engine::fault::FaultPlan;
    use crate::engine::journal_format::{JournalFrameError, encode_synced};
    use crate::engine::merge_record::encode_continuation_header;
    use crate::engine::obfuscation::ObfuscationKey;
    use crate::sizes::size_as_u64;

    /// Wherever a crash cut it, a frame says what it needed and what was there.
    #[test]
    fn breaking_a_frame_cut_anywhere_says_what_it_needs() {
        const LENGTH_BYTES: usize = 4;
        let frame = encode_continuation_header(5);
        for cut in 1..frame.len() {
            let needed_bytes = if cut < LENGTH_BYTES {
                LENGTH_BYTES
            } else {
                frame.len()
            };
            let expected = TailReason::Frame(JournalFrameError::Truncated {
                needed_bytes,
                available_bytes: cut,
            });
            match read_frame(&mut &frame[..cut], Path::new("journal")).unwrap() {
                FrameRead::Stop(reason) => assert_eq!(reason, expected),
                FrameRead::Frame(..) | FrameRead::CleanEnd => panic!("not cut at {cut}"),
            }
        }
        let whole = read_frame(&mut frame.as_slice(), Path::new("journal")).unwrap();
        let frame_bytes = u64::try_from(frame.len()).unwrap();
        assert!(matches!(whole, FrameRead::Frame(_, size) if size == frame_bytes));
    }

    /// A mark is found wherever it stands: at the start, across two of the pieces that the file is read
    /// by, or after bytes that lead nowhere.
    #[test]
    fn passing_the_last_mark_of_a_large_file_is_found() {
        let path =
            crate::test_folders::own_folder().join(format!("journal-marks-{}", std::process::id()));
        let mark_bytes = encode_synced(1).len();
        for start in [
            0,
            5,
            READ_BUFFER_BYTES - 1,
            READ_BUFFER_BYTES + 1 - mark_bytes,
        ] {
            let mut file = vec![0xA5; start];
            file.extend(encode_synced(7));
            file.extend(vec![0xA5; 100]);
            fs::write(&path, &file).unwrap();
            let found = |from| last_synced_after(&path, from, ObfuscationKey::NONE).unwrap();
            assert_eq!(found(0), Some(7), "{start}");
            assert_eq!(found(size_as_u64(start) + 1), None, "{start}");
        }
        fs::remove_file(&path).unwrap();
    }

    /// Answers each read with the next of these.
    struct Answers(VecDeque<io::Result<&'static [u8]>>);

    impl Read for Answers {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let bytes = self.0.pop_front().unwrap_or(Ok(&[]))?;
            buffer[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        }
    }

    /// Whichever thread asks after the sync that failed, the answer is the first one: the file is not asked again.
    #[test]
    fn derived_a_sync_that_failed_answers_those_after_it() {
        let path = crate::test_folders::own_folder()
            .join(format!("one-sync-failed-{}", std::process::id()));
        let journal = JournalFile::shared(File::create(&path).unwrap(), path.clone());
        let faults = FaultPlan::none();
        let failure = EngineError::MaintenanceVanished;

        assert_eq!(journal.sync(&faults), Ok(()));
        let failed = journal.unless_one_failed(|| Err(failure.clone()));
        assert_eq!(failed, Err(failure.clone()));
        assert_eq!(journal.sync(&faults), Err(failure));

        fs::remove_file(&path).unwrap();
        assert_eq!(faults.take_synced(), [path]);
    }

    /// The system may end a read early, or when a signal comes: the next one goes on from there.
    #[test]
    fn neutral_a_read_ended_early_goes_on() {
        let interrupted = || Err(io::ErrorKind::Interrupted.into());
        let mut reader = Answers([interrupted(), Ok(&b"ab"[..]), interrupted(), Ok(b"c")].into());
        let mut buffer = [0; 5];
        let read_bytes = read_up_to(&mut reader, &mut buffer, Path::new("journal"));
        assert_eq!(read_bytes, Ok(3));
        assert_eq!(&buffer, b"abc\0\0");
    }

    /// A disk that fails is told: the units after it would be taken for a tail that a crash lost.
    #[test]
    fn breaking_a_read_that_fails_is_not_the_end_of_the_journal() {
        let failed = Err(io::ErrorKind::Other.into());
        let mut reader = Answers([Ok(&b"ab"[..]), failed].into());
        let refusal = read_up_to(&mut reader, &mut [0; 5], Path::new("journal")).unwrap_err();
        assert!(
            matches!(refusal, EngineError::FileSystem { .. }),
            "{refusal}"
        );
    }
}
