// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a power cut can take, and when. It keeps what was brought to the disk, and may lose any of the rest: a
//! file, its end, its name. A store waits for the disk as few times as it can: these tests say what each wait
//! is for, that nothing is counted on before it, and that whatever is lost before it is lost for nobody.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{
    BlockTag, EngineError, FileObfuscation, PageStore, PageStoreOptions, RecoveryReport,
    YoungZonePolicy,
};
use support::{
    ChainGenerator, ENGINE_SEED, SeededRandom, TestDirectory, as_list, files_with_extension,
    load_engine, overwrite_at, small_options, walk,
};

const BASE: BlockTag = BlockTag {
    height: 10_000,
    block_hash: [0xba; 32],
};
const INITIAL_COINS: usize = 200;

/// Files masked by a key, as those of a store that nobody asked anything special of.
fn options(faults: &FaultPlan) -> PageStoreOptions {
    PageStoreOptions {
        file_obfuscation: FileObfuscation::RandomKey,
        faults: faults.clone(),
        ..small_options()
    }
}

fn create(
    directory: &Path,
    faults: &FaultPlan,
) -> Result<(PageStore, RecoveryReport), EngineError> {
    PageStore::open_or_create(directory, BASE, options(faults))
}

fn files_in(directory: &Path) -> BTreeSet<PathBuf> {
    let entries = fs::read_dir(directory).unwrap();
    entries.map(|entry| entry.unwrap().path()).collect()
}

fn paths_in(directory: &Path, names: &[&str]) -> BTreeSet<PathBuf> {
    names.iter().map(|name| directory.join(name)).collect()
}

/// The first wait: the mark of the load, and the names of the folders it made. No other file is there yet.
#[test]
fn derived_the_mark_of_a_creation_is_on_the_disk_before_any_file_it_speaks_for() {
    let above = TestDirectory::new("cut-first-wait");
    let directory = above.path().join("shop").join("cards");
    let faults = FaultPlan::stop_before(WriteStep::LoadKeyWrite, 1);

    let step = WriteStep::LoadKeyWrite;
    assert_eq!(
        create(&directory, &faults).err(),
        Some(EngineError::InjectedFault { step })
    );

    let synced: BTreeSet<PathBuf> = faults.take_synced().into_iter().collect();
    // The names of `cards`, of `shop`, and of the folder of this test, each in the one above it.
    let folders = [
        directory.as_path(),
        directory.parent().unwrap(),
        above.path(),
        above.path().parent().unwrap(),
    ];
    assert_eq!(synced, folders.map(Path::to_path_buf).into());
    assert_eq!(
        files_in(&directory),
        paths_in(&directory, &["LOADING", "LOCK"])
    );
}

/// The second wait: every file there is, and their names. The manifest takes its name after it, and alone.
#[test]
fn derived_every_file_of_a_new_store_is_on_the_disk_before_the_manifest_has_its_name() {
    let directory = TestDirectory::new("cut-second-wait");
    let faults = FaultPlan::stop_before(WriteStep::ManifestRename, 1);

    assert!(create(directory.path(), &faults).is_err());

    let synced: BTreeSet<PathBuf> = faults.take_synced().into_iter().collect();
    let empty_files = paths_in(directory.path(), &["LOADING", "LOCK"]);
    let written = &files_in(directory.path()) - &empty_files;
    assert_eq!(written.len(), 6, "{written:?}");
    assert!(written.is_subset(&synced), "{written:?} and {synced:?}");
    assert!(synced.contains(directory.path()));
    assert!(!directory.path().join("MANIFEST").exists());

    // The third: the name of the manifest. Nothing is waited for after it.
    let whole = TestDirectory::new("cut-third-wait");
    let no_fault = FaultPlan::none();
    drop(create(whole.path(), &no_fault).unwrap());
    let every_sync = no_fault.take_synced();
    assert_eq!(every_sync.last().unwrap(), whole.path());
    let of_the_folder = every_sync.iter().filter(|path| *path == whole.path());
    assert_eq!(
        of_the_folder.count(),
        3,
        "its mark, its files, its manifest"
    );
    assert_eq!(every_sync.len(), 3 + 6 + 1, "{every_sync:?}");
}

/// What a power cut leaves of a file that was not brought to the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Left {
    Nothing,
    Empty,
    Half,
    Whole,
}

/// The files of a creation that a cut took before its manifest had its name, each one as `left` says.
fn directory_after_a_cut(
    label: &str,
    whole: &BTreeMap<String, Vec<u8>>,
    left: &[Left],
) -> TestDirectory {
    let directory = TestDirectory::new(label);
    fs::create_dir_all(directory.path()).unwrap();
    // The first wait brought the mark there.
    fs::write(directory.path().join("LOADING"), b"").unwrap();
    for ((name, bytes), of_this_file) in whole.iter().zip(left) {
        let kept = match of_this_file {
            Left::Nothing => continue,
            Left::Empty => &[][..],
            Left::Half => &bytes[..bytes.len() / 2],
            Left::Whole => bytes,
        };
        fs::write(directory.path().join(name), kept).unwrap();
    }
    directory
}

/// Whatever the cut took, the folder is no store, nobody calls it damaged, and the next start makes the store:
/// each file alone, all of them, and many at random.
#[test]
fn passing_a_creation_that_a_power_cut_stopped_starts_again_whatever_is_left() {
    const ANY: [Left; 4] = [Left::Nothing, Left::Empty, Left::Half, Left::Whole];
    let stopped = TestDirectory::new("cut-model");
    let before_the_name = FaultPlan::stop_before(WriteStep::ManifestRename, 1);
    assert!(create(stopped.path(), &before_the_name).is_err());
    let mut whole = BTreeMap::new();
    for path in files_in(stopped.path()) {
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if name != "LOADING" && name != "LOCK" {
            whole.insert(name, fs::read(path).unwrap());
        }
    }
    let mut cuts: Vec<Vec<Left>> = ANY.map(|left| vec![left; whole.len()]).into();
    for position in 0..whole.len() {
        for left in [Left::Nothing, Left::Empty, Left::Half] {
            let mut cut = vec![Left::Whole; whole.len()];
            cut[position] = left;
            cuts.push(cut);
        }
    }
    let mut random = SeededRandom::new(ENGINE_SEED);
    for _ in 0..20 {
        cuts.push(whole.keys().map(|_| ANY[random.below(4)]).collect());
    }

    for cut in cuts {
        let directory = directory_after_a_cut("cut-anything", &whole, &cut);
        let refusal = PageStore::open(directory.path(), options(&FaultPlan::none())).err();
        assert!(!refusal.unwrap().is_damage(), "{cut:?}");

        let (store, _) = create(directory.path(), &FaultPlan::none())
            .unwrap_or_else(|error| unreachable!("{cut:?}: {error}"));

        assert_eq!((store.coin_count(), store.last_commit().tag), (0, BASE));
        drop(store);
        assert!(PageStore::open(directory.path(), options(&FaultPlan::none())).is_ok());
    }
}

fn closed_after_a_flush(label: &str) -> (TestDirectory, ChainGenerator) {
    let directory = TestDirectory::new(label);
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut store = load_engine(directory.path(), &generator, small_options());
    for _ in 0..6 {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }
    store.flush().unwrap();
    (directory, generator)
}

fn open_noting(directory: &Path, faults: &FaultPlan) -> Result<PageStore, EngineError> {
    let options = PageStoreOptions {
        faults: faults.clone(),
        ..small_options()
    };
    PageStore::open(directory, options).map(|(store, _)| store)
}

/// All of it is on the disk, and nothing goes: there is nothing to wait for. The names of the files are brought
/// there with the first flush, which is the first to promise anything.
#[test]
fn neutral_opening_a_store_closed_after_a_flush_waits_for_nothing() {
    let (directory, mut generator) = closed_after_a_flush("cut-open-clean");
    let faults = FaultPlan::none();

    let mut store = open_noting(directory.path(), &faults).unwrap();

    assert_eq!(faults.take_synced(), Vec::<PathBuf>::new());
    let (changes, tag, _) = generator.next_block();
    store.apply_block_at(&changes, tag).unwrap();
    store.flush().unwrap();
    let synced = faults.take_synced();
    assert!(
        synced.contains(&directory.path().to_path_buf()),
        "{synced:?}"
    );
    let journals = files_with_extension(directory.path(), "journal");
    assert!(
        synced.iter().any(|path| journals.contains(path)),
        "{synced:?}"
    );
}

/// Blocks that nobody flushed are read back from the memory of the system: a power cut would still take them.
/// The store says that it is after them once they are on the disk.
#[test]
fn breaking_blocks_that_were_not_flushed_are_brought_to_the_disk_by_the_opening() {
    let (directory, mut generator) = closed_after_a_flush("cut-open-unflushed");
    let mut store = open_noting(directory.path(), &FaultPlan::none()).unwrap();
    let (changes, tag, _) = generator.next_block();
    store.apply_block_at(&changes, tag).unwrap();
    drop(store);
    let faults = FaultPlan::none();

    let opened = open_noting(directory.path(), &faults).unwrap();

    assert_eq!(opened.last_commit().tag, tag);
    let synced: BTreeSet<PathBuf> = faults.take_synced().into_iter().collect();
    let journals = files_with_extension(directory.path(), "journal").into_iter();
    let expected: BTreeSet<PathBuf> = journals.chain([directory.path().to_path_buf()]).collect();
    assert_eq!(synced, expected);
}

/// A program killed just after its manifest changed leaves the files of before, and the new manifest may be in the
/// memory of the system alone: the old ones go once it is on the disk, never before.
#[test]
fn breaking_no_file_is_deleted_before_the_state_that_does_without_it_is_on_the_disk() {
    let (directory, generator) = closed_after_a_flush("cut-open-leftover");
    let leftover = directory.path().join("00000000deadbeef.segment");
    fs::write(&leftover, b"replaced").unwrap();
    let faults = FaultPlan::stop_before(WriteStep::ObsoleteFileDeletion, 1);

    let step = WriteStep::ObsoleteFileDeletion;
    let stopped = open_noting(directory.path(), &faults).err();
    assert_eq!(stopped, Some(EngineError::InjectedFault { step }));

    assert!(leftover.exists());
    let synced = faults.take_synced();
    assert!(
        synced.contains(&directory.path().to_path_buf()),
        "{synced:?}"
    );
    let opened = open_noting(directory.path(), &FaultPlan::none()).unwrap();
    assert!(!leftover.exists());
    assert!(
        walk(&opened) == as_list(&generator.sorted_set),
        "another set"
    );
}

/// A store opened without waiting for the disk has its folder synced by its own work before the first file goes, in
/// each way of keeping the recent coins.
#[test]
fn inverse_the_first_deletion_after_such_an_opening_comes_after_a_sync_of_the_folder() {
    for policy in [YoungZonePolicy::AgeInMemory, YoungZonePolicy::SortedRuns] {
        let (directory, mut generator) = closed_after_a_flush("cut-first-deletion");
        let faults = FaultPlan::stop_before(WriteStep::ObsoleteFileDeletion, 1);
        let options = PageStoreOptions {
            faults: faults.clone(),
            young_zone_policy: policy,
            ..small_options()
        };
        let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
        assert_eq!(faults.take_synced(), Vec::<PathBuf>::new());

        let mut is_stopped = false;
        for _ in 0..200 {
            let (changes, tag, _) = generator.next_block();
            let applied = store.apply_block_at(&changes, tag).map(|_| ());
            let kept = match policy {
                YoungZonePolicy::AgeInMemory => Ok(()),
                YoungZonePolicy::SortedRuns => store.flush_young_zone(),
            };
            is_stopped = applied.is_err() || kept.is_err();
            if is_stopped {
                break;
            }
        }

        assert!(is_stopped, "{policy:?}: no file was ever deleted");
        let synced = faults.take_synced();
        assert!(
            synced.contains(&directory.path().to_path_buf()),
            "{policy:?}: {synced:?}"
        );
    }
}

/// The mark says what was synced. One that says more than the journals hold is no reason to skip the wait: the
/// store is refused, as before.
#[test]
fn breaking_a_journal_changed_behind_the_mark_is_refused_and_nothing_is_skipped() {
    let (directory, _) = closed_after_a_flush("cut-behind-the-mark");
    let last_journal = files_with_extension(directory.path(), "journal")
        .into_iter()
        .min()
        .unwrap();
    let end = fs::metadata(&last_journal).unwrap().len();
    overwrite_at(&last_journal, &[0x5a; 8], end / 2);

    let refusal = open_noting(directory.path(), &FaultPlan::none())
        .err()
        .unwrap();

    assert!(refusal.is_damage(), "{refusal:?}");
}
