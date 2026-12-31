// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the store does, when it opens, with entries of its directory that are not its own.
//! It removes only the files whose names it knows.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use bitcoin2050_utxo_store::PageStore;
use support::{ChainGenerator, ENGINE_SEED, TestDirectory, load_engine, small_options};

const INITIAL_COINS: usize = 200;

/// An engine written then closed.
fn closed_engine(name: &str) -> TestDirectory {
    let directory = TestDirectory::new(name);
    let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    directory
}

/// The control: nothing foreign, the engine opens again.
#[test]
fn passing_an_engine_closed_opens_again() {
    let directory = closed_engine("control");

    assert!(PageStore::open(directory.path(), small_options()).is_ok());
}

#[test]
fn neutral_a_file_that_is_not_the_engines_is_left_alone_at_opening() {
    let directory = closed_engine("foreign-file");
    let foreign = directory.path().join("operator-notes.txt");
    std::fs::write(&foreign, b"kept here by the operator").unwrap();

    PageStore::open(directory.path(), small_options()).unwrap();

    assert!(
        foreign.exists(),
        "the opening deleted a file that is not its own"
    );
}

#[test]
fn breaking_a_directory_beside_the_engines_files_does_not_stop_its_opening() {
    let directory = closed_engine("foreign-directory");
    std::fs::create_dir(directory.path().join("lost+found")).unwrap();

    let reopened = PageStore::open(directory.path(), small_options()).map(|_opened| ());

    assert!(reopened.is_ok(), "{reopened:?}");
}

/// Names close to the engine's (`{number:016x}.<extension>`, in lower case), which it
/// never writes: another case, a sign, one more extension, one digit more or less.
#[test]
fn neutral_files_whose_names_are_close_to_the_engines_are_left_alone() {
    let directory = closed_engine("close-names");
    // No two of them may differ by their case alone: macOS would make one file of both.
    let close_names = [
        "00000000000000AB.table",
        "+0000000000000cd.table",
        "00000000000000ef.table.bak",
        "0000000000000ab.table",
        "000000000000000ab.table",
        "MANIFEST.old",
        "manifest.partial.txt",
    ];
    for name in close_names {
        std::fs::write(directory.path().join(name), b"the operator's").unwrap();
    }

    PageStore::open(directory.path(), small_options()).unwrap();

    let deleted: Vec<&str> = close_names
        .into_iter()
        .filter(|name| !directory.path().join(name).exists())
        .collect();
    assert_eq!(deleted, Vec::<&str>::new());
}

/// A file of the operator whose name starts with the highest number there is: the engine
/// numbers its files after its own, not after that one, and still writes.
#[test]
fn breaking_a_foreign_file_of_the_highest_number_does_not_stop_the_writes() {
    let directory = TestDirectory::new("highest-number");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    std::fs::write(directory.path().join("ffffffffffffffff.txt"), b"notes").unwrap();

    let (mut store, _) = PageStore::open(directory.path(), small_options()).unwrap();
    for block in 0..40 {
        let (changes, tag, _) = generator.next_block();
        let applied = store.apply_block_at(&changes, tag).map(drop);
        assert!(applied.is_ok(), "block {block}: {applied:?}");
    }
}
