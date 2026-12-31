// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a round of maintenance did, and the directory samples that measure its high
//! points: the moments the old and the new files of a step sit side by side.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::engine::error::{EngineError, io_error};
use crate::engine::segment_file::SEGMENT_EXTENSION;

/// What a round did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CheckpointReport {
    /// Segments merged.
    pub segments_merged: usize,
    /// Segments written (a merge may split one).
    pub segments_written: usize,
    /// Young coins that went to the pages.
    pub coins_migrated: usize,
    /// Tombstoned cold coins dropped.
    pub tombstones_used: usize,
    /// Bytes of new segments and of the new base.
    pub written_bytes: u64,
    /// Files deleted: the old base, the closed journals, each replaced segment.
    pub deleted_files: Vec<String>,
    /// The most the directory held at the round's high points, every file counted.
    pub peak_directory_bytes: u64,
    /// The most segment files on the disk at once that the durable state did not name:
    /// at most the outputs of one merge, or the segment one merge replaced.
    pub max_segment_files_in_flight: usize,
    /// The most segment files one merge wrote: the bound of the files in flight when one
    /// merge at a time has its files on the disk.
    pub max_outputs_of_one_merge: usize,
    /// Time writing the base.
    pub journal_time: Duration,
    /// Time rebuilding the young zone of the round's start from the journals.
    pub rebuild_time: Duration,
    /// Time from the round's order to its last merge's deletion.
    pub round_time: Duration,
}

/// The directory at one moment: every file's bytes, and the segment files on the disk.
#[derive(Debug, Clone, Default)]
pub(crate) struct DirectorySample {
    pub(crate) total_bytes: u64,
    pub(crate) segment_files: HashSet<String>,
}

impl CheckpointReport {
    /// Takes a sample into the round's high points.
    pub(crate) fn observe(&mut self, sample: &DirectorySample, named_segments: usize) {
        self.peak_directory_bytes = self.peak_directory_bytes.max(sample.total_bytes);
        let in_flight = sample.segment_files.len().saturating_sub(named_segments);
        self.max_segment_files_in_flight = self.max_segment_files_in_flight.max(in_flight);
    }
}

/// Lists `directory` once: its bytes and its segment files.
pub(crate) fn sample_directory(directory: &Path) -> Result<DirectorySample, EngineError> {
    let mut sample = DirectorySample::default();
    let entries =
        fs::read_dir(directory).map_err(io_error("listing engine directory", directory))?;
    for entry in entries {
        let entry = entry.map_err(io_error("listing engine directory", directory))?;
        let metadata = entry
            .metadata()
            .map_err(io_error("reading file size", &entry.path()))?;
        sample.total_bytes += metadata.len();
        let path = entry.path();
        let is_segment = path
            .extension()
            .is_some_and(|extension| extension == SEGMENT_EXTENSION);
        if is_segment {
            sample
                .segment_files
                .insert(entry.file_name().to_string_lossy().into_owned());
        }
    }
    Ok(sample)
}
