// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A file held by another program, then released, or not.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use super::once_released_within;

/// A directory of the test's own, empty.
fn scratch_directory(name: &str) -> PathBuf {
    let directory = crate::test_folders::own_folder()
        .join(format!("utxo-store-held-{}-{name}", std::process::id()));
    fs::remove_dir_all(&directory).ok();
    fs::create_dir_all(&directory).unwrap();
    directory
}

fn is_busy(refusal: &io::Error) -> bool {
    refusal.kind() == io::ErrorKind::WouldBlock
}

#[test]
fn passing_an_operation_refused_while_the_file_is_held_is_made_again() {
    let mut tries = 0;

    let answer = once_released_within(Duration::from_mins(1), is_busy, || {
        tries += 1;
        if tries < 3 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok("opened")
    });

    assert_eq!(answer.unwrap(), "opened");
    assert_eq!(tries, 3);
}

#[test]
fn breaking_a_file_never_released_is_refused_and_the_message_says_why() {
    let refusal = once_released_within(Duration::ZERO, is_busy, || {
        Err::<(), _>(io::ErrorKind::WouldBlock.into())
    })
    .unwrap_err();

    assert_eq!(refusal.kind(), io::ErrorKind::ResourceBusy);
    assert_eq!(
        refusal.to_string(),
        "another program still holds it after 0 seconds"
    );
}

#[test]
fn neutral_another_refusal_comes_back_as_it_is_after_one_try() {
    let mut tries = 0;

    let refusal = once_released_within(Duration::from_mins(1), is_busy, || {
        tries += 1;
        Err::<(), _>(io::ErrorKind::PermissionDenied.into())
    })
    .unwrap_err();

    assert_eq!(refusal.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(tries, 1);
}

/// Nobody holds the file: each operation does what [`std::fs`] does.
#[test]
fn derived_a_file_nobody_holds_is_handled_as_by_the_standard_library() {
    let directory = scratch_directory("free");
    let (first, second) = (directory.join("first"), directory.join("second"));

    super::write(&first, b"one").unwrap();
    super::rename(&first, &second).unwrap();
    assert_eq!(super::read(&second).unwrap(), b"one");
    assert_eq!(super::read_to_string(&second).unwrap(), "one");
    super::create(&second).unwrap();
    assert_eq!(super::open(&second).unwrap().metadata().unwrap().len(), 0);
    super::remove_file(&second).unwrap();
    let missing = super::open_with(fs::OpenOptions::new().write(true), &second).unwrap_err();
    assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    super::remove_dir_all(&directory).unwrap();
    assert!(!directory.exists());
}

/// What a program that copies a file does to the others.
#[cfg(windows)]
mod on_windows {
    use std::fs::{self, OpenOptions};
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::super::{self as held_files, LONGEST_HOLD};
    use super::scratch_directory;

    /// `FILE_SHARE_READ`: the others may read it, and nothing else.
    const SHARED_FOR_READING: u32 = 1;
    const COPY_TIME: Duration = Duration::from_millis(200);

    /// `operation` on a file that another handle holds for [`COPY_TIME`], and on a free one beside it.
    fn during_a_copy(operation: impl Fn(&Path, &Path) -> io::Result<()>) {
        let directory = scratch_directory("copied");
        let (copied, free) = (directory.join("copied"), directory.join("free"));
        fs::write(&copied, b"copied").unwrap();
        fs::write(&free, b"free").unwrap();
        let copy = OpenOptions::new()
            .read(true)
            .share_mode(SHARED_FOR_READING)
            .open(&copied)
            .unwrap();
        let start = Instant::now();
        let ends = thread::spawn(move || {
            thread::sleep(COPY_TIME);
            drop(copy);
        });

        operation(&copied, &free).unwrap();

        assert!(start.elapsed() >= COPY_TIME);
        ends.join().unwrap();
        fs::remove_dir_all(&directory).unwrap();
    }

    fn renamed(path: &Path) -> PathBuf {
        path.with_extension("renamed")
    }

    #[test]
    fn passing_a_file_being_copied_is_opened_renamed_replaced_and_removed_after_the_copy() {
        during_a_copy(|copied, _| {
            held_files::open_with(OpenOptions::new().write(true), copied).map(drop)
        });
        during_a_copy(|copied, _| held_files::create(copied).map(drop));
        during_a_copy(|copied, _| held_files::write(copied, b"new"));
        during_a_copy(|copied, _| held_files::rename(copied, renamed(copied)));
        during_a_copy(|copied, free| held_files::rename(free, copied));
        during_a_copy(|copied, _| held_files::remove_file(copied));
    }

    #[test]
    fn inverse_a_file_that_may_be_removed_later_is_refused_without_waiting() {
        let directory = scratch_directory("later");
        let copied = directory.join("copied");
        fs::write(&copied, b"copied").unwrap();
        let copy = OpenOptions::new()
            .read(true)
            .share_mode(SHARED_FOR_READING)
            .open(&copied)
            .unwrap();

        let start = Instant::now();
        let refusal = held_files::remove_file_unless_held(&copied).unwrap_err();

        assert_eq!(refusal.kind(), io::ErrorKind::ResourceBusy);
        assert!(start.elapsed() < LONGEST_HOLD);
        drop(copy);
        held_files::remove_file_unless_held(&copied).unwrap();
        fs::remove_dir_all(&directory).unwrap();
    }

    /// Windows gives the same answer as for a file held.
    #[test]
    fn breaking_a_file_nobody_may_replace_is_refused_at_once() {
        let directory = scratch_directory("read-only");
        let (kept, new) = (directory.join("kept"), directory.join("new"));
        fs::write(&kept, b"kept").unwrap();
        fs::write(&new, b"new").unwrap();
        let mut permissions = fs::metadata(&kept).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&kept, permissions).unwrap();

        let start = Instant::now();
        let refusal = held_files::rename(&new, &kept).unwrap_err();

        assert_eq!(refusal.kind(), io::ErrorKind::PermissionDenied);
        assert!(start.elapsed() < LONGEST_HOLD);
        fs::remove_file(&kept).unwrap();
        fs::remove_dir_all(&directory).unwrap();
    }
}
