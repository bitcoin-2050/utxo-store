// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Writing a file of pages, of coins or of deletions: the records, each where the layout of the file
//! puts it, then the directory that finds them.

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

use crate::engine::error::{EngineError, io_error};
use crate::engine::files::UnsyncedFile;
use crate::engine::obfuscation::ObfuscationKey;
use crate::engine::segment_format::{
    PageDirectory, PageLayout, SegmentNumber, encode_segment_tail,
};
use crate::page_record::{ContentKind, append_record, record_size_bytes};
use crate::sizes::size_as_u64;

/// Bytes gathered before each call to the system.
const WRITE_BUFFER_BYTES: usize = 1 << 20;
/// The largest record of a page of the usual size, and the zeros before it: past the buffer's size,
/// room for one more.
const USUAL_RECORD_BYTES: usize = 2 * 4_096;

/// What a file of pages holds, for the errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PagedFileKind {
    Segment,
    DeletionList,
}

impl PagedFileKind {
    fn creating(self) -> &'static str {
        match self {
            PagedFileKind::Segment => "creating segment",
            PagedFileKind::DeletionList => "creating deletion list",
        }
    }

    fn writing(self) -> &'static str {
        match self {
            PagedFileKind::Segment => "writing segment",
            PagedFileKind::DeletionList => "writing deletion list",
        }
    }

    fn syncing(self) -> &'static str {
        match self {
            PagedFileKind::Segment => "syncing segment",
            PagedFileKind::DeletionList => "syncing deletion list",
        }
    }
}

/// A file of pages being written.
pub(crate) struct PagedFile {
    kind: PagedFileKind,
    number: SegmentNumber,
    path: PathBuf,
    file: File,
    directory: PageDirectory,
    /// The bytes of the file not given to the system yet.
    unwritten: Vec<u8>,
    obfuscation: ObfuscationKey,
}

/// The directory of a file written whole, and what syncing it needs.
pub(crate) struct EndedFile {
    pub(crate) directory: PageDirectory,
    pub(crate) size_bytes: u64,
    pub(crate) unsynced: UnsyncedFile,
}

impl PagedFile {
    /// Starts the file `number` at `path`, where there must be none, for pages of about
    /// `page_target_bytes`.
    ///
    /// # Errors
    ///
    /// The file cannot be created.
    pub(crate) fn create(
        kind: PagedFileKind,
        number: SegmentNumber,
        path: PathBuf,
        page_target_bytes: usize,
        obfuscation: ObfuscationKey,
    ) -> Result<PagedFile, EngineError> {
        let file = File::create_new(&path).map_err(io_error(kind.creating(), &path))?;
        Ok(PagedFile {
            kind,
            number,
            path,
            file,
            directory: PageDirectory::with_layout(PageLayout::for_pages_of(page_target_bytes)),
            unwritten: Vec::with_capacity(WRITE_BUFFER_BYTES + USUAL_RECORD_BYTES),
            obfuscation,
        })
    }

    /// The pages written so far.
    pub(crate) fn directory(&self) -> &PageDirectory {
        &self.directory
    }

    /// Adds the page `content`, whose keys start at `separator`.
    ///
    /// # Errors
    ///
    /// A page larger than any is read, or the file's failure.
    pub(crate) fn push_page(
        &mut self,
        content_kind: ContentKind,
        separator: &[u8],
        content: &[u8],
    ) -> Result<(), EngineError> {
        let previous_end = self.directory.records_end_bytes();
        let record_bytes = record_size_bytes(content.len());
        let record_start = self.directory.next_page_start(size_as_u64(record_bytes));
        let padding_bytes = usize::try_from(record_start - previous_end).unwrap_or(0);
        let first_added = self.unwritten.len();
        self.unwritten.resize(first_added + padding_bytes, 0);
        append_record(content_kind, content, &mut self.unwritten).map_err(|error| {
            EngineError::PageRecord {
                number: self.number,
                page_position: self.directory.page_count(),
                error,
            }
        })?;
        if let Some(added) = self.unwritten.get_mut(first_added..) {
            self.obfuscation.apply(added, previous_end);
        }
        self.directory
            .push_page(separator, size_as_u64(record_bytes));
        if self.unwritten.len() >= WRITE_BUFFER_BYTES {
            self.write_out()?;
        }
        Ok(())
    }

    fn write_out(&mut self) -> Result<(), EngineError> {
        let written = self.file.write_all(&self.unwritten);
        self.unwritten.clear();
        written.map_err(io_error(self.kind.writing(), &self.path))
    }

    /// Writes the directory and the footer. The file is not synced.
    ///
    /// # Errors
    ///
    /// The file's failure.
    pub(crate) fn end(mut self) -> Result<EndedFile, EngineError> {
        let records_end_bytes = self.directory.records_end_bytes();
        let mut tail = encode_segment_tail(&self.directory);
        self.obfuscation.apply(&mut tail, records_end_bytes);
        self.unwritten.extend_from_slice(&tail);
        self.write_out()?;
        Ok(EndedFile {
            directory: self.directory,
            size_bytes: records_end_bytes + size_as_u64(tail.len()),
            unsynced: UnsyncedFile::new(self.file, self.path, self.kind.syncing()),
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        reason = "helpers of the tests: a failure is the test failure, with its location"
    )]

    use super::{PagedFile, PagedFileKind, WRITE_BUFFER_BYTES};
    use crate::engine::obfuscation::ObfuscationKey;
    use crate::engine::segment_format::{SegmentNumber, decode_segment_tail};
    use crate::page_record::{ContentKind, open_record};

    /// The content of the page `number`: of another size and other bytes than its neighbours.
    fn content(number: u32) -> Vec<u8> {
        let size_bytes = 3_000 + usize::try_from(number * 7_919 % 1_081).unwrap();
        number.to_le_bytes().repeat(size_bytes / 4)
    }

    /// A file several times larger than what is gathered before a call to the system: each page is
    /// where its directory says, masked or not, and nothing is written twice or left out.
    #[test]
    fn inverse_every_page_of_a_large_file_is_read_back() {
        const PAGE_COUNT: u32 = 1_200;
        for obfuscation in [ObfuscationKey::NONE, ObfuscationKey::random().unwrap()] {
            let name = format!("utxo-store-paged-file-{}", std::process::id());
            let path = crate::test_folders::own_folder().join(name);
            std::fs::remove_file(&path).ok();
            let number = SegmentNumber(1);
            let kind = PagedFileKind::Segment;
            let mut file =
                PagedFile::create(kind, number, path.clone(), 4_096, obfuscation).unwrap();
            for page in 0..PAGE_COUNT {
                let separator = page.to_be_bytes();
                let separator = if page == 0 { &[][..] } else { &separator };
                file.push_page(ContentKind::CoinPage, separator, &content(page))
                    .unwrap();
            }
            let ended = file.end().unwrap();
            ended.unsynced.sync().unwrap();

            let bytes = obfuscation.applied_to_file(std::fs::read(&path).unwrap());
            std::fs::remove_file(&path).unwrap();

            assert!(bytes.len() > 3 * WRITE_BUFFER_BYTES);
            assert_eq!(ended.size_bytes, u64::try_from(bytes.len()).unwrap());
            let directory = decode_segment_tail(&bytes, ended.size_bytes).unwrap();
            assert_eq!(directory, ended.directory);
            assert_eq!(directory.check_padding(&bytes), Ok(()));
            for page in 0..PAGE_COUNT {
                let position = usize::try_from(page).unwrap();
                let address = directory.address(number, position).unwrap();
                let start = usize::try_from(address.offset_bytes).unwrap();
                let end = start + usize::try_from(address.size_bytes).unwrap();
                let found = open_record(&bytes[start..end], ContentKind::CoinPage);
                assert_eq!(found, Ok(content(page).as_slice()), "page {page}");
            }
        }
    }

    /// What an error says was being done, to which file.
    #[test]
    fn derived_the_errors_name_the_step_and_the_file() {
        for (kind, file) in [
            (PagedFileKind::Segment, "segment"),
            (PagedFileKind::DeletionList, "deletion list"),
        ] {
            assert_eq!(kind.creating(), format!("creating {file}"));
            assert_eq!(kind.writing(), format!("writing {file}"));
            assert_eq!(kind.syncing(), format!("syncing {file}"));
        }
    }
}
