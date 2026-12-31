// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The files open for reading, each with the table of shared scripts its pages were written against.
//!
//! A page stores the number of a script, which means another script in another table. A table is made beside
//! the blocks: the one in use when a file is opened may be newer than its pages. So a table comes in here with
//! the segment whose pages refer to it, and in no other way.

use std::collections::HashMap;
use std::fs::File;
use std::sync::Arc;

use crate::engine::cold::ColdSegment;
use crate::engine::segment_format::SegmentNumber;
use crate::script_table::ScriptTable;

/// Files open for reading, by number.
#[derive(Debug, Default, Clone)]
pub(crate) struct OpenFiles {
    by_number: HashMap<SegmentNumber, OpenFile>,
}

#[derive(Debug, Clone)]
struct OpenFile {
    file: Arc<File>,
    /// `None` for a deletion list: its pages hold no script.
    table: Option<Arc<ScriptTable>>,
}

impl OpenFiles {
    /// Adds the `file` of `segment`, whose table its pages are read with.
    pub(crate) fn add_segment(&mut self, segment: &ColdSegment, file: File) {
        let open_file = OpenFile {
            file: Arc::new(file),
            table: Some(Arc::clone(&segment.table)),
        };
        self.by_number.insert(segment.number, open_file);
    }

    /// Adds the `file` of the deletion list numbered `number`.
    pub(crate) fn add_deletions(&mut self, number: SegmentNumber, file: File) {
        let open_file = OpenFile {
            file: Arc::new(file),
            table: None,
        };
        self.by_number.insert(number, open_file);
    }

    /// Adds the files of `others`.
    pub(crate) fn add_all_of(&mut self, others: OpenFiles) {
        self.by_number.extend(others.by_number);
    }

    /// Lets go of the file numbered `number`; the reads under way keep it open until they end.
    pub(crate) fn close(&mut self, number: SegmentNumber) {
        self.by_number.remove(&number);
    }

    /// Whether the file numbered `number` is open.
    pub(crate) fn has(&self, number: SegmentNumber) -> bool {
        self.by_number.contains_key(&number)
    }

    /// The file numbered `number`, if it is open.
    pub(crate) fn file(&self, number: SegmentNumber) -> Option<&File> {
        let open_file = self.by_number.get(&number)?;
        Some(&open_file.file)
    }

    /// The table that the pages of segment `number` refer to, if its file is open. A deletion list has
    /// none.
    pub(crate) fn table_of(&self, number: SegmentNumber) -> Option<&ScriptTable> {
        self.by_number.get(&number)?.table.as_deref()
    }
}
