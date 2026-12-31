// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A program that follows a chain opens its store each time it starts, and creates it the first time. It
//! may be cut at any moment, the first time included.

#![allow(
    clippy::unwrap_used,
    reason = "a failure is the test failure, with its location"
)]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep, remove_store};
use bitcoin2050_utxo_store::{
    BlockChanges, BlockTag, Coin, CoinCreation, CreationRule, EngineError, OutPoint, PageStore,
    PageStoreOptions, TransactionChanges,
};
use support::{TestDirectory, small_options};

const GENESIS: BlockTag = BlockTag {
    height: 0,
    block_hash: [0xaa; 32],
};
const FIRST_BLOCK: BlockTag = BlockTag {
    height: 1,
    block_hash: [0xbb; 32],
};
const OUTPOINT: OutPoint = OutPoint {
    txid: [7; 32],
    output_index: 0,
};

fn first_block() -> BlockChanges {
    let coin = Coin {
        height: 1,
        is_coinbase: true,
        amount_sats: 5_000_000_000,
        script_pubkey: vec![0x51].into(),
    };
    let created = CoinCreation {
        outpoint: OUTPOINT,
        coin,
        rule: CreationRule::MustBeNew,
    };
    BlockChanges {
        transactions: vec![TransactionChanges {
            spent: vec![],
            created: vec![created],
        }],
    }
}

fn names_in(directory: &Path) -> BTreeSet<String> {
    let entries = fs::read_dir(directory).unwrap();
    entries
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

fn start(directory: &Path, options: PageStoreOptions) -> Result<PageStore, EngineError> {
    PageStore::open_or_create(directory, GENESIS, options).map(|(store, _report)| store)
}

#[test]
fn passing_a_program_that_starts_again_finds_where_it_was() {
    let directory = TestDirectory::new("starts-again");
    let created = PageStore::open_or_create(directory.path(), GENESIS, small_options());
    let (mut store, report) = created.unwrap();
    assert_eq!(
        report.deleted_files,
        Vec::<String>::new(),
        "nothing was cut"
    );
    assert_eq!(store.last_commit().tag, GENESIS);
    assert_eq!(store.coin_count(), 0);
    store.apply_block_at(&first_block(), FIRST_BLOCK).unwrap();
    store.flush().unwrap();
    drop(store);

    let opened = start(directory.path(), small_options()).unwrap();
    assert_eq!(opened.last_commit().tag, FIRST_BLOCK);
    let coin = opened.coin(&OUTPOINT).unwrap().unwrap();
    assert_eq!((coin.amount_sats, opened.coin_count()), (5_000_000_000, 1));
}

/// Asking whether a store is there is no reason to leave a file: the creation that follows would find the
/// directory taken.
#[test]
fn breaking_opening_where_there_is_no_store_says_so_and_writes_nothing() {
    let directory = TestDirectory::new("nothing-there");
    let refusal = || PageStore::open(directory.path(), small_options()).err();
    let path = directory.path().to_path_buf();
    assert_eq!(
        refusal(),
        Some(EngineError::NoManifest { path: path.clone() })
    );
    assert!(!directory.path().exists());

    fs::create_dir_all(directory.path()).unwrap();
    assert_eq!(refusal(), Some(EngineError::NoManifest { path }));
    assert_eq!(names_in(directory.path()), BTreeSet::new());
    start(directory.path(), small_options()).unwrap();
}

/// A store that lost its manifest looks like files of somebody else, and is one's only copy.
#[test]
fn breaking_files_that_no_load_left_are_never_deleted() {
    let foreign = TestDirectory::new("foreign");
    fs::create_dir_all(foreign.path()).unwrap();
    fs::write(foreign.path().join("notes.txt"), "mine").unwrap();
    let damaged = TestDirectory::new("lost-manifest");
    drop(start(damaged.path(), small_options()).unwrap());
    fs::remove_file(damaged.path().join("MANIFEST")).unwrap();

    for directory in [foreign.path(), damaged.path()] {
        let before = names_in(directory);
        let path = directory.to_path_buf();
        assert_eq!(
            start(directory, small_options()).err(),
            Some(EngineError::DirectoryNotEmpty { path })
        );
        assert_eq!(names_in(directory), before);
    }
}

/// A new disk mounted on the directory: its system put this folder there, and it stays.
#[test]
fn passing_a_store_is_made_at_the_root_of_a_new_disk() {
    let directory = TestDirectory::new("new-disk");
    let made_by_the_system = directory.path().join("lost+found");
    fs::create_dir_all(&made_by_the_system).unwrap();

    drop(start(directory.path(), small_options()).unwrap());

    let opened = start(directory.path(), small_options()).unwrap();
    assert_eq!(opened.last_commit().tag, GENESIS);
    assert!(made_by_the_system.exists());
}

#[test]
fn breaking_a_store_in_use_is_not_created_again() {
    let directory = TestDirectory::new("in-use");
    let store = start(directory.path(), small_options()).unwrap();
    let path = directory.path().to_path_buf();
    assert_eq!(
        start(directory.path(), small_options()).err(),
        Some(EngineError::DirectoryLocked { path })
    );
    assert_eq!(store.coin_count(), 0);
}

/// Cut before each of its steps, then started again as a user would: the same command.
#[test]
fn inverse_a_creation_cut_before_any_step_is_made_again() {
    let whole = TestDirectory::new("whole-creation");
    drop(start(whole.path(), small_options()).unwrap());
    let extensions = |directory: &Path| -> BTreeSet<String> {
        let names = names_in(directory).into_iter();
        names
            .map(|name| {
                name.split_once('.')
                    .map_or(name.clone(), |cut| cut.1.to_string())
            })
            .collect()
    };
    for step in [
        WriteStep::TableWrite,
        WriteStep::LoadSegmentWrite,
        WriteStep::LoadJournalWrite,
        WriteStep::LoadSegmentSync,
        WriteStep::LoadDirectorySync,
        WriteStep::ManifestWrite,
        WriteStep::ManifestRename,
    ] {
        let directory = TestDirectory::new("cut-creation");
        let cut = PageStoreOptions {
            faults: FaultPlan::stop_before(step, 1),
            ..small_options()
        };
        assert_eq!(
            start(directory.path(), cut).err(),
            Some(EngineError::InjectedFault { step })
        );
        let mut store = start(directory.path(), small_options()).unwrap();
        store.apply_block_at(&first_block(), FIRST_BLOCK).unwrap();
        drop(store);
        assert_eq!(
            extensions(directory.path()),
            extensions(whole.path()),
            "{step:?}"
        );
    }
}

/// A power cut can bring back the mark that the load had removed: the manifest beside it has the last word.
#[test]
fn neutral_the_mark_of_a_load_beside_a_manifest_means_nothing() {
    let directory = TestDirectory::new("mark-back");
    let mut store = start(directory.path(), small_options()).unwrap();
    store.apply_block_at(&first_block(), FIRST_BLOCK).unwrap();
    store.flush().unwrap();
    drop(store);
    fs::write(directory.path().join("LOADING"), "").unwrap();

    let opened = start(directory.path(), small_options()).unwrap();
    assert_eq!(opened.coin_count(), 1);
    assert!(!names_in(directory.path()).contains("LOADING"));
}

/// The methods of the store and those of the contract every set follows are the same.
#[test]
fn derived_the_store_and_the_contract_give_the_same_coins() {
    use bitcoin2050_utxo_store::UtxoStore;

    let directory = TestDirectory::new("two-ways");
    let mut store = start(directory.path(), small_options()).unwrap();
    store.apply_block_at(&first_block(), FIRST_BLOCK).unwrap();
    let absent = OutPoint {
        output_index: 1,
        ..OUTPOINT
    };
    for outpoint in [OUTPOINT, absent] {
        let by_contract = UtxoStore::coin(&store, &outpoint).unwrap();
        assert_eq!(store.coin(&outpoint).unwrap(), by_contract);
    }
    assert_eq!(UtxoStore::coin_count(&store), store.coin_count());
}

/// The program was killed while the key of a new folder was written, before the key had its name: nothing else was
/// there yet. The next start took what was left for a file of somebody else, for ever.
#[test]
fn inverse_a_creation_cut_while_the_key_was_written_starts_again() {
    let directory = TestDirectory::new("cut-in-the-key");
    fs::create_dir_all(directory.path()).unwrap();
    for (name, content) in [
        ("LOADING", &[][..]),
        ("LOCK", &[]),
        ("OBFUSCATION.new-5b09647ae7306159", &[7; 8]),
        ("OBFUSCATION.new-0123456789abcdef", &[7; 3]),
    ] {
        fs::write(directory.path().join(name), content).unwrap();
    }

    drop(start(directory.path(), PageStoreOptions::default()).unwrap());

    let left: Vec<String> = names_in(directory.path())
        .into_iter()
        .filter(|name| name.contains(".new") || name == "LOADING")
        .collect();
    assert_eq!(left, Vec::<String>::new());
}

/// A store of one block in `directory`, closed.
fn closed_store_of_one_block(directory: &Path) {
    let mut store = start(directory, small_options()).unwrap();
    store.apply_block_at(&first_block(), FIRST_BLOCK).unwrap();
    store.flush().unwrap();
}

#[test]
fn passing_a_store_taken_away_leaves_its_place_to_a_new_one() {
    let directory = TestDirectory::new("taken-away");
    closed_store_of_one_block(directory.path());

    PageStore::remove(directory.path()).unwrap();

    assert_eq!(
        names_in(directory.path()),
        BTreeSet::from(["LOCK".to_string()])
    );
    let new_store = start(directory.path(), small_options()).unwrap();
    assert_eq!(new_store.last_commit().tag, GENESIS);
    assert_eq!(new_store.coin_count(), 0);
}

#[test]
fn breaking_a_store_that_is_open_is_not_taken_away() {
    let directory = TestDirectory::new("open-meanwhile");
    closed_store_of_one_block(directory.path());
    let store = start(directory.path(), small_options()).unwrap();
    let before = names_in(directory.path());

    let refused = PageStore::remove(directory.path());

    assert!(
        matches!(refused, Err(EngineError::DirectoryLocked { .. })),
        "{refused:?}"
    );
    assert_eq!(names_in(directory.path()), before);
    drop(store);
    let again = start(directory.path(), small_options()).unwrap();
    assert_eq!(again.coin_count(), 1);
}

/// What is not of the store stays, and where there is no store nothing is written.
#[test]
fn neutral_the_files_of_somebody_else_stay_where_a_store_is_taken_away() {
    let directory = TestDirectory::new("not-ours");
    PageStore::remove(directory.path()).unwrap();
    assert!(!directory.path().exists());
    fs::create_dir_all(directory.path()).unwrap();
    let notes = directory.path().join("notes.txt");
    fs::write(&notes, "to buy").unwrap();
    PageStore::remove(directory.path()).unwrap();
    assert_eq!(
        names_in(directory.path()),
        BTreeSet::from(["notes.txt".to_string()])
    );
    fs::remove_file(&notes).unwrap();

    closed_store_of_one_block(directory.path());
    fs::write(&notes, "to buy").unwrap();
    PageStore::remove(directory.path()).unwrap();
    assert_eq!(fs::read_to_string(&notes).unwrap(), "to buy");
}

/// The program is killed before each of the files that it takes away, in turn: it finds its store whole, or none, and never one that does not open.
#[test]
fn inverse_a_removal_cut_before_any_file_starts_again() {
    let mut cut_count = 0;
    loop {
        let directory = TestDirectory::new("cut-while-it-goes");
        closed_store_of_one_block(directory.path());
        let step = WriteStep::ObsoleteFileDeletion;
        let faults = FaultPlan::stop_before(step, cut_count + 1);
        if remove_store(directory.path(), &faults).is_ok() {
            break;
        }
        cut_count += 1;

        let store = start(directory.path(), small_options());
        assert_eq!(store.map(|store| store.coin_count()), Ok(0), "{cut_count}");
    }
    assert!(cut_count >= 3, "{cut_count} files alone");
}

/// Its manifest is lost: a store that opens no more goes like the others.
#[test]
fn derived_a_store_without_its_manifest_is_taken_away_too() {
    let directory = TestDirectory::new("no-manifest");
    closed_store_of_one_block(directory.path());
    fs::remove_file(directory.path().join("MANIFEST")).unwrap();
    let refused = start(directory.path(), small_options()).err();
    assert!(refused.is_some());

    PageStore::remove(directory.path()).unwrap();

    let new_store = start(directory.path(), small_options()).unwrap();
    assert_eq!(new_store.coin_count(), 0);
}

/// When each file of `directory` was last written.
fn last_writes(directory: &Path) -> BTreeMap<String, SystemTime> {
    let entries = fs::read_dir(directory).unwrap().map(Result::unwrap);
    entries
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            (name, entry.metadata().unwrap().modified().unwrap())
        })
        .collect()
}

/// A store closed after a flush has nothing to repair: opening it writes nothing, so that the drive is not
/// waited for.
#[test]
fn neutral_opening_a_store_closed_after_a_flush_writes_to_no_file() {
    let directory = TestDirectory::new("nothing-written");
    let mut store = start(directory.path(), small_options()).unwrap();
    store.apply_block_at(&first_block(), FIRST_BLOCK).unwrap();
    store.flush().unwrap();
    drop(store);
    let before = last_writes(directory.path());

    let (opened, _) = PageStore::open(directory.path(), small_options()).unwrap();

    assert_eq!(opened.coin_count(), 1);
    assert_eq!(last_writes(directory.path()), before);
}
