// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The file operations of [`std::fs`], patient with a file that another program holds.
//!
//! On Windows, a backup that copies a file, or an antivirus that reads it, may keep it from all the
//! others meanwhile: opening it, renaming it or removing it is refused. [`PageStore`] then tries
//! again, for [`LONGEST_HOLD`] at most, and so may a program that keeps files of its own beside the
//! store. Any other refusal comes back at once; so does every answer of the systems that hold no
//! file so.
//!
//! A file held for longer is refused with [`io::ErrorKind::ResourceBusy`], and a message that says
//! why.
//!
//! [`PageStore`]: crate::PageStore

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

/// How long a file may be held before it is refused: a file of a hundred megabytes is copied in less.
pub const LONGEST_HOLD: Duration = Duration::from_secs(10);
/// Between two tries: about one step of the clock of Windows.
const NEXT_TRY: Duration = Duration::from_millis(20);

/// [`File::open`].
///
/// # Errors
///
/// The file system's, and those of the [module](self).
pub fn open(path: impl AsRef<Path>) -> io::Result<File> {
    once_released(|| File::open(path.as_ref()))
}

/// [`OpenOptions::open`].
///
/// # Errors
///
/// The file system's, and those of the [module](self).
pub fn open_with(options: &OpenOptions, path: impl AsRef<Path>) -> io::Result<File> {
    once_released(|| options.open(path.as_ref()))
}

/// [`File::create`].
///
/// # Errors
///
/// The file system's, and those of the [module](self).
pub fn create(path: impl AsRef<Path>) -> io::Result<File> {
    once_released(|| File::create(path.as_ref()))
}

/// [`fs::read`].
///
/// # Errors
///
/// The file system's, and those of the [module](self).
pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    once_released(|| fs::read(path.as_ref()))
}

/// [`fs::read_to_string`].
///
/// # Errors
///
/// The file system's, and those of the [module](self).
pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    once_released(|| fs::read_to_string(path.as_ref()))
}

/// [`fs::write`].
///
/// # Errors
///
/// The file system's, and those of the [module](self).
pub fn write(path: impl AsRef<Path>, content: impl AsRef<[u8]>) -> io::Result<()> {
    once_released(|| fs::write(path.as_ref(), content.as_ref()))
}

/// [`fs::rename`], whether the file held is the one renamed or the one it replaces.
///
/// # Errors
///
/// The file system's, and those of the [module](self).
pub fn rename(from: impl AsRef<Path>, destination: impl AsRef<Path>) -> io::Result<()> {
    let (from, destination) = (from.as_ref(), destination.as_ref());
    once_released(|| {
        fs::rename(from, destination).map_err(|refusal| reason_not_to_replace(destination, refusal))
    })
}

/// [`fs::remove_file`].
///
/// # Errors
///
/// The file system's, and those of the [module](self).
pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    once_released(|| fs::remove_file(path.as_ref()))
}

/// [`fs::remove_file`], tried once: a file that another program holds is refused without waiting, for
/// whoever may as well remove it later.
///
/// # Errors
///
/// The file system's, and [`io::ErrorKind::ResourceBusy`] for a file held.
pub fn remove_file_unless_held(path: impl AsRef<Path>) -> io::Result<()> {
    fs::remove_file(path.as_ref()).map_err(|refusal| {
        if is_held_by_another(&refusal) {
            return io::Error::new(io::ErrorKind::ResourceBusy, "another program holds it");
        }
        refusal
    })
}

/// [`fs::remove_dir_all`], whichever of its files is held.
///
/// # Errors
///
/// The file system's, and those of the [module](self).
pub fn remove_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    once_released(|| fs::remove_dir_all(path.as_ref()))
}

/// The answer of `attempt`, made again as long as the system says that another program holds the file.
fn once_released<T>(attempt: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    once_released_within(LONGEST_HOLD, is_held_by_another, attempt)
}

fn once_released_within<T>(
    longest_hold: Duration,
    is_held: impl Fn(&io::Error) -> bool,
    mut attempt: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let start = Instant::now();
    loop {
        match attempt() {
            Err(refusal) if is_held(&refusal) => {}
            answer => return answer,
        }
        if start.elapsed() >= longest_hold {
            let seconds = longest_hold.as_secs();
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                format!("another program still holds it after {seconds} seconds"),
            ));
        }
        thread::sleep(NEXT_TRY);
    }
}

#[cfg(windows)]
fn is_held_by_another(refusal: &io::Error) -> bool {
    /// `ERROR_SHARING_VIOLATION`: open elsewhere, in a way that excludes what is asked.
    const HELD_WHOLE: i32 = 32;
    /// `ERROR_LOCK_VIOLATION`: some of its bytes are locked elsewhere.
    const HELD_IN_PART: i32 = 33;
    matches!(refusal.raw_os_error(), Some(HELD_WHOLE | HELD_IN_PART))
}

#[cfg(not(windows))]
fn is_held_by_another(_refusal: &io::Error) -> bool {
    false
}

/// Why `replaced` cannot be replaced. Windows says "access denied" for a file held as for a right
/// that is missing: opening it for its removal tells which.
#[cfg(windows)]
fn reason_not_to_replace(replaced: &Path, refusal: io::Error) -> io::Error {
    use std::os::windows::fs::OpenOptionsExt;

    /// The access right of a removal.
    const DELETE: u32 = 0x0001_0000;
    if refusal.kind() != io::ErrorKind::PermissionDenied {
        return refusal;
    }
    match OpenOptions::new().access_mode(DELETE).open(replaced) {
        Err(reason) if is_held_by_another(&reason) => reason,
        Ok(_) | Err(_) => refusal,
    }
}

#[cfg(not(windows))]
fn reason_not_to_replace(_replaced: &Path, refusal: io::Error) -> io::Error {
    refusal
}

#[cfg(test)]
mod tests;
