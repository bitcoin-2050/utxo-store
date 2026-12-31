// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A store that is only read: the coins of an archive, where nothing may be written, and nothing is.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use bitcoin2050_utxo_store::test_support::{UnitDelta, encode_unit};
use bitcoin2050_utxo_store::{BlockTag, PageStoreOptions};
use bitcoin2050_utxo_store::{
    Coin, EngineError, OutPoint, PageStore, ReadOnlyStore, UnitCommit, YoungZonePolicy,
};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, files_with_extension, load_engine,
    overwrite_at, small_options,
};

const INITIAL_COINS: usize = 300;
const BLOCKS: usize = 9;

/// A closed store with coins in each of its layers, and what it holds.
fn archive(label: &str, options: PageStoreOptions) -> (TestDirectory, ChainGenerator) {
    let directory = TestDirectory::new(label);
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let is_kept_in_runs = options.young_zone_policy == YoungZonePolicy::SortedRuns;
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    for position in 0..BLOCKS {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        if is_kept_in_runs && position % 4 == 0 {
            store.flush_young_zone().unwrap();
        }
    }
    store.flush().unwrap();
    (directory, generator)
}

fn walk(store: &ReadOnlyStore) -> Vec<(OutPoint, Coin)> {
    let mut coins = Vec::new();
    let visited = store.for_each_coin_in_key_order(|outpoint, coin| {
        coins.push((*outpoint, coin.clone()));
        Ok(())
    });
    assert_eq!(visited, Ok(u64::try_from(coins.len()).unwrap()));
    coins
}

fn every_file(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    let entries = fs::read_dir(directory).unwrap().map(Result::unwrap);
    entries
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            (name, fs::read(entry.path()).unwrap())
        })
        .collect()
}

/// The rights to write are taken away, from the folder and from each file, as on a disk that takes no writing.
#[cfg(unix)]
#[test]
fn passing_an_archive_that_may_not_be_written_is_read() {
    use std::os::unix::fs::PermissionsExt;

    let in_runs = PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        ..small_options()
    };
    for (label, options) in [("read-zone", small_options()), ("read-runs", in_runs)] {
        let (directory, generator) = archive(label, options.clone());
        let set_rights = |of_files, of_folder| {
            for entry in fs::read_dir(directory.path()).unwrap() {
                let rights = fs::Permissions::from_mode(of_files);
                fs::set_permissions(entry.unwrap().path(), rights).unwrap();
            }
            let rights = fs::Permissions::from_mode(of_folder);
            fs::set_permissions(directory.path(), rights).unwrap();
        };
        set_rights(0o400, 0o500);

        let store = ReadOnlyStore::open(directory.path(), &options).unwrap();

        let coins = as_list(&generator.sorted_set);
        assert!(walk(&store) == coins, "{label}");
        assert_eq!(store.coin_count(), coins.len());
        assert_eq!(store.last_commit().tag.height, generator.height);
        let outpoints: Vec<OutPoint> = coins.iter().map(|(outpoint, _)| *outpoint).collect();
        let together = store.coins(&outpoints).unwrap();
        for ((outpoint, coin), found) in coins.iter().zip(together) {
            assert_eq!(found.as_ref(), Some(coin));
            assert_eq!(store.coin(outpoint).unwrap().as_ref(), Some(coin));
        }
        drop(store);
        set_rights(0o600, 0o700);
    }
}

/// What an opening would repair is read as far as it goes, and left as it is: the end of a unit that a crash cut,
/// a file of an interrupted step, a mark that is lost.
#[test]
fn neutral_nothing_changes_in_a_directory_that_is_read() {
    let (directory, generator) = archive("read-unchanged", small_options());
    let path = directory.path();
    let next_unit = UnitCommit {
        sequence: u64::MAX,
        tag: BlockTag {
            height: 0,
            block_hash: [0; 32],
        },
    };
    let cut_unit = &encode_unit(&UnitDelta::default(), next_unit).unwrap()[..20];
    // The last round opened the journal of the units after it, then wrote the one it starts from.
    let last_journal = files_with_extension(path, "journal").into_iter().min();
    let mut journal = fs::OpenOptions::new()
        .append(true)
        .open(last_journal.unwrap())
        .unwrap();
    journal.write_all(cut_unit).unwrap();
    fs::write(path.join("00000000deadbeef.segment"), b"half a segment").unwrap();
    fs::remove_file(path.join("SYNCED")).unwrap();
    let before = every_file(path);

    let store = ReadOnlyStore::open(path, &small_options()).unwrap();

    let expected = as_list(&generator.sorted_set);
    assert!(walk(&store) == expected, "another set");
    drop(store);
    assert!(every_file(path) == before, "a file changed");
}

/// Readers share a directory. A program that changes it has it alone.
#[test]
fn inverse_readers_and_a_writer_exclude_each_other() {
    let (directory, _) = archive("read-locked", small_options());
    let locked = || EngineError::DirectoryLocked {
        path: directory.path().to_path_buf(),
    };
    let open_to_read = || ReadOnlyStore::open(directory.path(), &small_options());
    let open_to_write = || PageStore::open(directory.path(), small_options());

    let readers = [open_to_read().unwrap(), open_to_read().unwrap()];
    assert_eq!(open_to_write().err(), Some(locked()));
    drop(readers);
    let writer = open_to_write().unwrap();
    assert_eq!(open_to_read().err(), Some(locked()));
    drop(writer);
    assert!(open_to_read().is_ok());
}

/// Damage, or no store at all: what the usual opening says.
#[test]
fn breaking_what_no_opening_reads_is_refused_the_same_way() {
    let (directory, _) = archive("read-damaged", small_options());
    let refusals_of = |path: &Path| {
        let reading = ReadOnlyStore::open(path, &small_options()).err();
        let opening = PageStore::open(path, small_options()).err();
        (reading.unwrap(), opening.unwrap())
    };
    let nowhere = directory.path().join("no-such-folder");
    let (no_reading, no_opening) = refusals_of(&nowhere);
    assert_eq!(no_reading, no_opening);
    assert!(
        matches!(no_reading, EngineError::NoManifest { .. }),
        "{no_reading:?}"
    );

    let segment = files_with_extension(directory.path(), "segment").remove(0);
    overwrite_at(&segment, &[0x5a; 16], 100);
    let (reading, opening) = refusals_of(directory.path());
    assert_eq!(reading, opening);
    assert!(reading.is_damage(), "{reading:?}");
}

/// A copy may lack the file of the lock. It cannot be made where nothing is written, and nobody writes there.
#[test]
fn derived_an_archive_without_its_lock_file_is_read_and_gets_none() {
    let (directory, generator) = archive("read-no-lock", small_options());
    fs::remove_file(directory.path().join("LOCK")).unwrap();

    let store = ReadOnlyStore::open(directory.path(), &small_options()).unwrap();

    assert_eq!(store.coin_count(), generator.sorted_set.len());
    assert!(!directory.path().join("LOCK").exists());
}
