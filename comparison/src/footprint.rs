// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a store takes: its files on the disk, and the most memory the process that has it open took.

use std::error::Error;
use std::path::Path;

use nix::sys::resource::{UsageWho, getrusage};

/// The unit of the `st_blocks` of a file.
const DISK_BLOCK_BYTES: u64 = 512;
/// The unit of the `ru_maxrss` of a process: bytes on Apple systems, KiB elsewhere.
const PEAK_MEMORY_UNIT_BYTES: u64 = if cfg!(target_vendor = "apple") {
    1
} else {
    1024
};

/// The bytes the files take on the disk, in every folder: a sparse file counts what it holds.
///
/// # Errors
///
/// A folder cannot be read.
pub fn disk_bytes(directory: &Path) -> Result<u64, Box<dyn Error>> {
    use std::os::unix::fs::MetadataExt;
    let mut total = 0;
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        total += if metadata.is_dir() {
            disk_bytes(&entry.path())?
        } else {
            metadata.blocks() * DISK_BLOCK_BYTES
        };
    }
    Ok(total)
}

/// The most memory this process has held since it started, as the system counts it. What it holds at one
/// instant says little: a store gives its working memory back at the end of a work, a moment sooner or later.
/// The pages of a mapped file (LMDB) count too, though the system may take them back.
///
/// # Errors
///
/// The system does not answer.
pub fn peak_memory_bytes_of_this_process() -> Result<u64, Box<dyn Error>> {
    let usage = getrusage(UsageWho::RUSAGE_SELF)?;
    Ok(u64::try_from(usage.max_rss())? * PEAK_MEMORY_UNIT_BYTES)
}
