// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The coins of the pages, read one range at a time while the runs are written, merged and taken into
//! the segments: what each range holds when it is read.
//!
//! A snapshot of the whole set ([`CoinWalkSnapshot`]) gives one commit, and keeps every file of it on
//! the disk until its end: rounds that went on meanwhile would leave the set there twice. A script
//! table needs no commit, since it is right whatever the set, only more or less useful. Read this way,
//! it keeps the files of one range, for the time that range takes, and the rounds go on.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use crate::engine::cold::ColdSegment;
use crate::engine::deletion_list::deletion_list_file_name;
use crate::engine::error::{EngineError, io_error};
use crate::engine::maintenance::WorkerSettings;
use crate::engine::open_files::OpenFiles;
use crate::engine::run_layers::{KeyRange, runs_to_absorb};
use crate::engine::runs_maintenance::RunsState;
use crate::engine::segment_file::{SegmentFiles, segment_file_name};
use crate::engine::sorted_run::SortedRun;
use crate::engine::walk::CoinWalkSnapshot;

/// What `state` holds in `range`, its files open: read whole, whatever is deleted afterwards. The
/// caller holds the lock of the state, so that no file it names is deleted before it is open.
///
/// # Errors
///
/// A file the state names cannot be opened.
pub(crate) fn pages_of_range(
    settings: &WorkerSettings,
    state: &RunsState,
    range: &KeyRange,
) -> Result<CoinWalkSnapshot, EngineError> {
    let mut opened = OpenedFiles {
        directory: &settings.directory,
        files: OpenFiles::default(),
    };
    for (position, segment) in state.segments.iter().enumerate() {
        let segment_range = KeyRange::of_segment(&state.segments, position);
        if segment_range.shared_with(range).is_none() {
            continue;
        }
        opened.open_segment(segment)?;
        for run in runs_to_absorb(&state.runs, segment.merged_through_run) {
            opened.open_run(&run, range)?;
        }
    }
    let files = SegmentFiles {
        open: opened.files,
        obfuscation: settings.obfuscation,
        read_counters: Arc::clone(&settings.read_counters),
        page_cache: None,
    };
    Ok(CoinWalkSnapshot::of_pages(
        (state.segments.clone(), state.runs.clone()),
        files,
        state.manifest.commit,
        settings.merge_span_bytes,
    ))
}

/// The files of a range, open, each once.
struct OpenedFiles<'store> {
    directory: &'store Path,
    files: OpenFiles,
}

impl OpenedFiles<'_> {
    /// Opens the deletions of `run`, and its coins that may be in `range`.
    fn open_run(&mut self, run: &SortedRun, range: &KeyRange) -> Result<(), EngineError> {
        for (position, segment) in run.coins.iter().enumerate() {
            let segment_range = KeyRange::of_segment(&run.coins, position);
            if segment_range.shared_with(range).is_some() {
                self.open_segment(segment)?;
            }
        }
        let number = run.number();
        if !self.files.has(number) {
            let file = self.open(&deletion_list_file_name(number))?;
            self.files.add_deletions(number, file);
        }
        Ok(())
    }

    fn open_segment(&mut self, segment: &ColdSegment) -> Result<(), EngineError> {
        if !self.files.has(segment.number) {
            let file = self.open(&segment_file_name(segment.number))?;
            self.files.add_segment(segment, file);
        }
        Ok(())
    }

    fn open(&self, file_name: &str) -> Result<File, EngineError> {
        let path = self.directory.join(file_name);
        // Not through `held_files`, that would wait with the lock of the state held. No need: the store has open
        // every file that its state names, and Windows then lets nobody keep them from being read.
        File::open(&path).map_err(io_error("opening a file to walk", &path))
    }
}
