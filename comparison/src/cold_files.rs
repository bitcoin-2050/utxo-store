// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Takes files out of the memory of the system, so that the next read of each goes to the disk. A
//! store that checks its files when it opens would otherwise find them all in memory afterwards, and
//! one that does not would wait for the disk: they would not be compared.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Takes every file under `directory` out of the memory of the system. A store may have them open,
/// as long as it writes nothing meanwhile: they keep the same bytes.
///
/// # Errors
///
/// A file cannot be read or written.
pub fn forget_cached_files(directory: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        if path.is_dir() {
            forget_cached_files(&path)?;
        } else {
            let file = OpenOptions::new().read(true).write(true).open(&path)?;
            forget_cached_file(&file)?;
        }
    }
    Ok(())
}

/// macOS has no call for it, but a write that goes past its cache drops what the cache held: each
/// file is written again with its own bytes.
#[cfg(target_vendor = "apple")]
fn forget_cached_file(file: &File) -> io::Result<()> {
    use std::os::unix::fs::FileExt;

    const CHUNK_BYTES: usize = 1 << 20;

    rustix::fs::fcntl_nocache(file, true)?;
    let mut chunk = vec![0; CHUNK_BYTES];
    let mut position = 0;
    loop {
        let read_bytes = file.read_at(&mut chunk, position)?;
        let Some(read) = chunk.get(..read_bytes).filter(|read| !read.is_empty()) else {
            return file.sync_all();
        };
        file.write_all_at(read, position)?;
        position += u64::try_from(read_bytes).map_err(io::Error::other)?;
    }
}

/// The system only forgets what is already on the disk.
#[cfg(not(target_vendor = "apple"))]
fn forget_cached_file(file: &File) -> io::Result<()> {
    file.sync_all()?;
    rustix::fs::fadvise(file, 0, None, rustix::fs::Advice::DontNeed)?;
    Ok(())
}
