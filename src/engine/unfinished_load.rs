// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a load cut before its end leaves in its directory, and how the next one takes the directory.
//!
//! A load writes its mark first, and removes it once its manifest is there. A directory with the mark and
//! no manifest holds files that are no store: the next load deletes them. Without the mark, files
//! are somebody's, a store that lost its manifest perhaps, and nothing is deleted.
//!
//! A store that is taken away goes through the same state: its mark is back before its manifest goes.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use bitcoin2050_obfuscation::remove_unfinished_key_files;

use crate::engine::directory_lock::{DirectoryLock, LOCK_FILE_NAME};
use crate::engine::error::{EngineError, io_error};
use crate::engine::fault::FaultPlan;
use crate::engine::files::{
    MANIFEST_FILE_NAME, delete_unnamed_files, highest_file_number, sync_directory,
};
use crate::engine::obfuscation::OBFUSCATION_KEY_FILE_NAME;
use crate::held_files;
use crate::system_folders::is_made_by_the_system;

/// The mark of a load under way.
pub(crate) const LOAD_MARK_FILE_NAME: &str = "LOADING";

/// Whether `directory` has a file called `name`.
fn has_file(directory: &Path, name: &str) -> Result<bool, EngineError> {
    let path = directory.join(name);
    path.try_exists().map_err(io_error("looking for", &path))
}

/// Whether `directory` holds a store.
pub(crate) fn holds_a_store(directory: &Path) -> Result<bool, EngineError> {
    has_file(directory, MANIFEST_FILE_NAME)
}

/// Whether an engine has already taken `directory`, or tried to: opening it again writes nothing new.
pub(crate) fn has_been_locked(directory: &Path) -> Result<bool, EngineError> {
    has_file(directory, LOCK_FILE_NAME)
}

/// Whether `directory` holds the numbered files of a store and nothing that explains why its manifest is not there: a
/// load that was cut leaves its mark.
pub(crate) fn has_lost_its_manifest(directory: &Path) -> Result<bool, EngineError> {
    if !directory.is_dir() || has_file(directory, LOAD_MARK_FILE_NAME)? {
        return Ok(false);
    }
    let has_numbered_files = highest_file_number(directory)?.is_some();
    Ok(has_numbered_files)
}

/// Whether `directory` has an entry that is neither in `expected` nor made by the system at the root of a disk.
fn has_other_files(directory: &Path, expected: &[&str]) -> Result<bool, EngineError> {
    let listing = "listing engine directory";
    for entry in fs::read_dir(directory).map_err(io_error(listing, directory))? {
        let name = entry.map_err(io_error(listing, directory))?.file_name();
        let is_expected = expected.iter().any(|expected_name| name == *expected_name);
        if !is_expected && !is_made_by_the_system(&name) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Takes `directory` for a load, and marks it: empty, or holding nothing but what a load cut before its
/// end left, which is deleted.
///
/// # Errors
///
/// [`EngineError::DirectoryNotEmpty`]: it holds a store, or files of somebody else. Then nothing is written there.
/// [`EngineError::DirectoryLocked`]: another load, or a store, has it. Or a storage error.
pub(crate) fn take_for_a_load(directory: &Path) -> Result<DirectoryLock, EngineError> {
    let not_empty = || EngineError::DirectoryNotEmpty {
        path: directory.to_path_buf(),
    };
    let was_marked = has_file(directory, LOAD_MARK_FILE_NAME)?;
    if !was_marked && has_other_files(directory, &[LOCK_FILE_NAME])? {
        return Err(not_empty());
    }
    let lock = DirectoryLock::acquire(directory)?;
    // Asked again under the lock: another load may have ended in between.
    if holds_a_store(directory)? {
        return Err(not_empty());
    }
    if was_marked {
        delete_unfinished_files(directory, &FaultPlan::none())?;
    }
    if has_other_files(directory, &[LOCK_FILE_NAME, LOAD_MARK_FILE_NAME])? {
        return Err(not_empty());
    }
    let mark = directory.join(LOAD_MARK_FILE_NAME);
    held_files::create(&mark).map_err(io_error("marking the load", &mark))?;
    Ok(lock)
}

/// Takes away the store of `directory`, or what is left of one, and leaves the files of somebody else. Cut at any moment, it leaves the store
/// whole, or files that the next load deletes.
///
/// # Errors
///
/// [`EngineError::DirectoryLocked`]: a program has it open, and nothing changed. Or a storage error.
pub fn remove_store(directory: &Path, faults: &FaultPlan) -> Result<(), EngineError> {
    let mark = directory.join(LOAD_MARK_FILE_NAME);
    let has_no_file_of_ours = !directory.is_dir()
        || !(holds_a_store(directory)?
            || has_lost_its_manifest(directory)?
            || has_file(directory, LOAD_MARK_FILE_NAME)?);
    if has_no_file_of_ours {
        return Ok(());
    }
    let _lock = DirectoryLock::acquire(directory)?;
    held_files::create(&mark).map_err(io_error("marking the removal", &mark))?;
    sync_directory(directory, faults)?;
    remove_if_there(&directory.join(MANIFEST_FILE_NAME))?;
    sync_directory(directory, faults)?;
    delete_unfinished_files(directory, faults)?;
    sync_directory(directory, faults)?;
    unmark(directory)
}

fn delete_unfinished_files(directory: &Path, faults: &FaultPlan) -> Result<(), EngineError> {
    let kept = HashSet::from([LOCK_FILE_NAME, LOAD_MARK_FILE_NAME].map(str::to_string));
    delete_unnamed_files(directory, &kept, faults)?;
    let key_path = directory.join(OBFUSCATION_KEY_FILE_NAME);
    // The load may have been cut while it wrote the key, before the key had its name.
    remove_unfinished_key_files(&key_path).map_err(EngineError::ObfuscationKey)?;
    remove_if_there(&key_path)
}

/// Removes the mark, once the manifest of the load is durable. A power cut may bring the mark back: beside
/// a manifest it means nothing.
pub(crate) fn unmark(directory: &Path) -> Result<(), EngineError> {
    remove_if_there(&directory.join(LOAD_MARK_FILE_NAME))
}

fn remove_if_there(path: &Path) -> Result<(), EngineError> {
    match held_files::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(io_error("deleting obsolete file", path)(error))
        }
        Ok(()) | Err(_) => Ok(()),
    }
}
