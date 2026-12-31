// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The engine's files, masked by a random key of their directory. The masking is that of
//! `bitcoin2050-obfuscation`; this module says where the key is, and what a new store chooses.
//!
//! The set holds scripts that carry the byte signatures of old viruses. Written in clear, a file
//! is a "virus" to an antivirus scanner, which quarantines it, and the store then names a file
//! that is gone: it happened on mainnet.
//!
//! The key lives in its own file, in clear, beside the files it masks. A directory created
//! without one ([`FileObfuscation::Clear`]) keeps its files in clear.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

pub(crate) use bitcoin2050_obfuscation::ObfuscatedReader;
pub(crate) use bitcoin2050_obfuscation::ObfuscationKey;
use bitcoin2050_obfuscation::{KeyFileError, OBFUSCATION_KEY_SIZE_BYTES, read_key_file};

use crate::engine::error::EngineError;
use crate::engine::files::UnsyncedFile;

/// The name of the key's file.
pub(crate) const OBFUSCATION_KEY_FILE_NAME: &str = "OBFUSCATION";

/// Whether a new engine masks its files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileObfuscation {
    /// A random key, written when the store is created.
    RandomKey,
    /// No key: the files are in clear.
    Clear,
}

/// The key of a new engine, and its file when it has one.
pub(crate) struct NewKey {
    pub(crate) key: ObfuscationKey,
    pub(crate) unsynced: Option<UnsyncedFile>,
}

/// The key of a new engine in `directory`, as `choice` says: a random one is written to
/// its file, the eight bytes that [`read_key_in`] reads back. The caller syncs it before a
/// manifest makes the directory a store: until then, nothing there is to be read again.
///
/// # Errors
///
/// The key's file cannot be written, or the random source fails.
pub(crate) fn create_key_in(
    directory: &Path,
    choice: FileObfuscation,
) -> Result<NewKey, EngineError> {
    match choice {
        FileObfuscation::Clear => Ok(NewKey {
            key: ObfuscationKey::NONE,
            unsynced: None,
        }),
        FileObfuscation::RandomKey => write_random_key(directory.join(OBFUSCATION_KEY_FILE_NAME)),
    }
}

fn write_random_key(path: PathBuf) -> Result<NewKey, EngineError> {
    let key = ObfuscationKey::random()
        .map_err(|_| EngineError::ObfuscationKey(KeyFileError::RandomSourceFailed))?;
    let written = File::create_new(&path).and_then(|mut file| {
        file.write_all(key.as_bytes())?;
        Ok(file)
    });
    let file = written.map_err(|error| {
        EngineError::ObfuscationKey(KeyFileError::FileSystem {
            path: path.clone(),
            kind: error.kind(),
            system_code: error.raw_os_error(),
        })
    })?;
    Ok(NewKey {
        key,
        unsynced: Some(UnsyncedFile::new(file, path, "syncing obfuscation key")),
    })
}

/// The key of the engine in `directory`: its file's, or `None` for a directory written
/// in clear.
///
/// # Errors
///
/// The key's file cannot be read, or is not a key ([`EngineError::ObfuscationKey`]).
pub(crate) fn read_key_in(directory: &Path) -> Result<Option<ObfuscationKey>, EngineError> {
    let path = directory.join(OBFUSCATION_KEY_FILE_NAME);
    read_key_file(&path).map_err(EngineError::ObfuscationKey)
}

/// Bytes of the key's file: none for a directory in clear, which has no key file.
pub(crate) fn key_file_bytes(key: ObfuscationKey) -> u64 {
    if key.is_none() {
        return 0;
    }
    u64::try_from(OBFUSCATION_KEY_SIZE_BYTES).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use bitcoin2050_obfuscation::KeyFileError;

    use super::*;

    fn scratch_directory(name: &str) -> PathBuf {
        let directory = crate::test_folders::own_folder().join(format!(
            "utxo-store-obfuscation-{}-{name}",
            std::process::id()
        ));
        // A directory left by an earlier run of the same process number, if any.
        let _was_left = std::fs::remove_dir_all(&directory).is_ok();
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn passing_a_new_engines_key_is_read_back() {
        let directory = scratch_directory("read-back");

        let created = create_key_in(&directory, FileObfuscation::RandomKey)
            .unwrap()
            .key;
        let read = read_key_in(&directory);
        std::fs::remove_dir_all(&directory).unwrap();

        assert_eq!(read, Ok(Some(created)));
        assert!(!created.is_none());
    }

    #[test]
    fn breaking_a_key_file_of_the_wrong_size_is_refused() {
        let directory = scratch_directory("wrong-size");
        let path = directory.join(OBFUSCATION_KEY_FILE_NAME);
        std::fs::write(&path, [1, 2, 3]).unwrap();

        let read = read_key_in(&directory);
        std::fs::remove_dir_all(&directory).unwrap();

        let expected = KeyFileError::WrongLength {
            path,
            found_bytes: 3,
        };
        assert_eq!(read, Err(EngineError::ObfuscationKey(expected)));
    }

    #[test]
    fn neutral_an_engine_in_clear_writes_no_key_file() {
        let directory = scratch_directory("clear");

        let key = create_key_in(&directory, FileObfuscation::Clear)
            .unwrap()
            .key;
        let read = read_key_in(&directory);
        std::fs::remove_dir_all(&directory).unwrap();

        assert_eq!(key, ObfuscationKey::NONE);
        assert_eq!(read, Ok(None));
    }

    #[test]
    fn inverse_the_key_files_size_is_counted_only_when_there_is_a_key() {
        let key = ObfuscationKey::from_bytes([1, 2, 3, 4, 5, 6, 7, 8]);

        assert_eq!(key_file_bytes(key), 8);
        assert_eq!(key_file_bytes(ObfuscationKey::NONE), 0);
    }

    #[test]
    fn derived_an_error_of_the_key_file_keeps_its_cause() {
        let absent = scratch_directory("absent").join("not-created");

        let refused = create_key_in(&absent, FileObfuscation::RandomKey);

        let Err(EngineError::ObfuscationKey(KeyFileError::FileSystem { path, kind, .. })) = refused
        else {
            unreachable!("the directory is not there");
        };
        assert_eq!(path, absent.join(OBFUSCATION_KEY_FILE_NAME));
        assert_eq!(kind, std::io::ErrorKind::NotFound);
    }
}
