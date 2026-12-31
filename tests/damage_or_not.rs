// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Whether an error means that the files are lost, or that something else is wrong: a program says
//! "bring your copy back" for the first alone.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::fs;
use std::path::{Path, PathBuf};

use bitcoin2050_utxo_store::error::{
    KeyFileError, ManifestError, SegmentFormatError, SegmentNumber,
};
use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{
    BlockTag, BulkLoad, EngineError, PageStore, PageStoreOptions, ScriptTable, YoungZonePolicy,
};
use support::{ChainGenerator, ENGINE_SEED, TestDirectory, load_engine, small_options};

const INITIAL_COINS: usize = 200;
/// The files a store does without: the lock is taken again, and stores had no mark at first.
const FILES_IT_DOES_WITHOUT: [&str; 2] = ["LOCK", "SYNCED"];

fn closed_store(name: &str) -> TestDirectory {
    let directory = TestDirectory::new(name);
    let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    directory
}

/// Opens the store and reads every coin.
fn read_whole(directory: &Path) -> Result<u64, EngineError> {
    let (store, _report) = PageStore::open(directory, small_options())?;
    store.for_each_coin_in_key_order(|_outpoint, _coin| Ok(()))
}

fn files_that_count(directory: &Path) -> Vec<PathBuf> {
    let files = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path());
    let is_needed = |path: &PathBuf| {
        let name = path.file_name().unwrap().to_str().unwrap();
        !FILES_IT_DOES_WITHOUT.contains(&name)
    };
    let mut files: Vec<PathBuf> = files.filter(is_needed).collect();
    files.sort();
    files
}

/// Each file in turn: gone, cut in its middle, one bit of its first byte changed.
#[test]
fn breaking_a_file_lost_cut_or_changed_is_a_damage() {
    let directory = closed_store("damage-each-file");
    let files = files_that_count(directory.path());
    assert!(files.len() >= 5, "{files:?}");
    for file in files {
        let whole = fs::read(&file).unwrap();
        let cut = whole[..whole.len() / 2].to_vec();
        let mut changed = whole.clone();
        changed[0] ^= 1;
        for left in [None, Some(cut), Some(changed)] {
            match &left {
                Some(bytes) => fs::write(&file, bytes).unwrap(),
                None => fs::remove_file(&file).unwrap(),
            }

            let error = read_whole(directory.path()).unwrap_err();

            assert!(error.is_damage(), "{}: {error:?}", file.display());
            fs::write(&file, &whole).unwrap();
        }
    }
    read_whole(directory.path()).unwrap();
}

#[test]
fn neutral_a_folder_that_holds_no_store_is_no_damage() {
    let empty = TestDirectory::new("damage-empty");
    for directory in [
        empty.path().to_path_buf(),
        empty.path().join("a typing error"),
    ] {
        let error = PageStore::open(&directory, small_options()).unwrap_err();
        assert!(!error.is_damage(), "{error:?}");
    }
}

#[test]
fn neutral_a_store_that_another_program_has_is_no_damage() {
    let directory = closed_store("damage-locked");
    let _first = PageStore::open(directory.path(), small_options()).unwrap();

    let error = PageStore::open(directory.path(), small_options()).unwrap_err();

    assert!(!error.is_damage(), "{error:?}");
}

/// Somebody took the right to read away: the coins are all there.
#[cfg(unix)]
#[test]
fn neutral_a_file_that_may_not_be_read_is_no_damage() {
    use std::os::unix::fs::PermissionsExt;

    let directory = closed_store("damage-rights");
    for file in files_that_count(directory.path()) {
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        let refused = read_whole(directory.path());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        // Root reads everything.
        if let Err(error) = refused {
            assert!(!error.is_damage(), "{}: {error:?}", file.display());
        }
    }
    read_whole(directory.path()).unwrap();
}

/// The error of the mark names the mark.
#[cfg(unix)]
#[test]
fn derived_a_mark_that_may_not_be_read_is_not_called_a_journal() {
    use std::os::unix::fs::PermissionsExt;

    let directory = closed_store("damage-mark");
    let mark = directory.path().join("SYNCED");
    fs::set_permissions(&mark, fs::Permissions::from_mode(0o000)).unwrap();
    let Err(error) = read_whole(directory.path()) else {
        return; // root reads everything
    };

    assert!(
        error
            .to_string()
            .starts_with(&format!("opening {}: ", mark.display())),
        "{error}"
    );
    assert!(!error.is_damage());
}

/// The other way round: right files, and a call that does not fit them.
#[test]
fn inverse_options_that_do_not_fit_the_store_are_no_damage() {
    let directory = TestDirectory::new("damage-policy");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let sorted_runs = PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        // The merge that would take the run in is stopped, as by a power cut.
        faults: FaultPlan::stop_before(WriteStep::ManifestWrite, 2),
        ..small_options()
    };
    let (mut store, _report) = PageStore::open(directory.path(), sorted_runs).unwrap();
    let (changes, tag, _) = generator.next_block();
    store.apply_block_at(&changes, tag).unwrap();
    store.flush_young_zone().ok();
    drop(store);

    let error = PageStore::open(directory.path(), small_options()).unwrap_err();

    assert!(
        matches!(error, EngineError::RunsWithoutTheirPolicy { .. }),
        "{error:?}"
    );
    assert!(!error.is_damage());
}

/// What the files alone cannot show here.
#[test]
fn derived_a_later_version_and_a_random_source_are_no_damage() {
    let later_version = EngineError::Manifest(ManifestError::UnknownVersion { found: 9 });
    let no_randomness = EngineError::ObfuscationKey(KeyFileError::RandomSourceFailed);

    assert!(!later_version.is_damage());
    assert!(!no_randomness.is_damage());
    assert!(EngineError::Manifest(ManifestError::BadMagic).is_damage());
}

/// A segment, the same: its checksum was right, and its format is not known. One without a format is damaged.
#[test]
fn inverse_a_segment_of_a_later_version_is_told_from_a_damaged_one() {
    let segment = |found| EngineError::Segment {
        number: SegmentNumber(7),
        error: SegmentFormatError::UnknownVersion { found },
    };
    let later_list = EngineError::Manifest(ManifestError::UnknownVersion { found: 9 });

    assert!(later_list.is_of_a_later_version());
    assert!(segment(Some(9)).is_of_a_later_version() && !segment(Some(9)).is_damage());
    assert!(!segment(None).is_of_a_later_version() && segment(None).is_damage());
}

/// Something else has the name of a file that the store removes: it says that it cannot, and does not go on as if the file were gone.
#[test]
fn breaking_what_cannot_be_removed_is_told() {
    let with_a_file = closed_store("census-is-a-file");
    fs::write(with_a_file.path().join("table-census"), b"not ours").unwrap();
    let opened = PageStore::open(with_a_file.path(), small_options());

    let being_loaded = TestDirectory::new("mark-is-a-directory");
    let base = BlockTag {
        height: 0,
        block_hash: [0; 32],
    };
    let load = BulkLoad::create(
        being_loaded.path(),
        ScriptTable::new(),
        base,
        small_options(),
    )
    .unwrap();
    let mark = being_loaded.path().join("LOADING");
    fs::remove_file(&mark).unwrap();
    fs::create_dir(&mark).unwrap();
    let finished = load.finish();

    for refused in [opened.err().unwrap(), finished.err().unwrap()] {
        assert!(
            matches!(refused, EngineError::FileSystem { .. }),
            "{refused:?}"
        );
        assert!(!refused.is_damage(), "{refused:?}");
    }
}
