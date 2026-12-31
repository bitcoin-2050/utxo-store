// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The mark of the last block that is on the disk for good, in a file of its own.
//!
//! Each journal says so of its own units, in frames that only the units after them follow: a journal that is
//! missing, or cut, takes its word away with it. The opening compares what it read with this mark, and refuses a
//! store that lost blocks which no crash can lose.
//!
//! The mark is written after the sync that it tells of, and is not synced itself. A power cut may bring an older one
//! back, never a newer: the store is then opened as it would be without a mark.

use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::engine::error::{EngineError, io_error};
use crate::engine::fault::FaultPlan;
use crate::engine::journal_file::last_synced_after;
use crate::engine::journal_format::encode_synced;
use crate::engine::obfuscation::ObfuscationKey;
use crate::held_files;
use crate::sizes::size_as_u64;

/// The file of the mark: the frame that a journal writes after each sync, and nothing else.
pub(crate) const SYNCED_MARK_FILE_NAME: &str = "SYNCED";

/// The mark being written, over the one before.
#[derive(Debug)]
pub(crate) struct SyncedMark {
    path: PathBuf,
    file: File,
    sequence: Option<u64>,
    length_bytes: u64,
    obfuscation: ObfuscationKey,
}

/// The last unit that the mark of `directory` tells of; `None` without a mark that can be read, as in the stores
/// written before there was one.
pub(crate) fn read_synced_mark(
    directory: &Path,
    obfuscation: ObfuscationKey,
) -> Result<Option<u64>, EngineError> {
    let path = directory.join(SYNCED_MARK_FILE_NAME);
    let has_mark = path.try_exists().map_err(io_error("looking for", &path))?;
    if !has_mark {
        return Ok(None);
    }
    last_synced_after(&path, 0, obfuscation)
}

impl SyncedMark {
    /// The mark of `directory`, that from now on says `sequence`. Nothing is written when `read_there`, what
    /// [`read_synced_mark`] found, says so already: a store closed after a flush opens without a change to its
    /// files, and has nothing to sync.
    pub(crate) fn start(
        directory: &Path,
        sequence: u64,
        read_there: Option<u64>,
        obfuscation: ObfuscationKey,
    ) -> Result<SyncedMark, EngineError> {
        let path = directory.join(SYNCED_MARK_FILE_NAME);
        let file = held_files::open_with(
            OpenOptions::new().create(true).write(true).truncate(false),
            &path,
        )
        .map_err(io_error("opening the mark of what is synced", &path))?;
        let mut mark = SyncedMark {
            path,
            file,
            sequence: read_there,
            length_bytes: size_as_u64(encode_synced(sequence).len()),
            obfuscation,
        };
        mark.write(sequence)?;
        Ok(mark)
    }

    /// Says that every unit up to `sequence` is on the disk for good: the caller has just synced them.
    pub(crate) fn write(&mut self, sequence: u64) -> Result<(), EngineError> {
        if self.sequence == Some(sequence) {
            return Ok(());
        }
        let mut frame = encode_synced(sequence);
        self.obfuscation.apply(&mut frame, 0);
        // In one write, of a few bytes at the start of the file: a crash leaves the one before, or this one.
        self.file
            .seek(SeekFrom::Start(0))
            .and_then(|_| self.file.write_all(&frame))
            .map_err(io_error("writing the mark of what is synced", &self.path))?;
        self.sequence = Some(sequence);
        self.length_bytes = size_as_u64(frame.len());
        Ok(())
    }

    /// Brings the mark itself to the disk: a store that was just loaded has one, whatever comes next.
    pub(crate) fn sync(&self, faults: &FaultPlan) -> Result<(), EngineError> {
        self.file
            .sync_all()
            .map_err(io_error("syncing the mark of what is synced", &self.path))?;
        faults.note_synced(&self.path);
        Ok(())
    }

    /// Bytes of the file.
    pub(crate) fn length_bytes(&self) -> u64 {
        self.length_bytes
    }
}
