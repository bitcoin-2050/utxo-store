// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A backup copies the files of a store that a program opens, fills and closes. Windows keeps each
//! file from the others while it is copied.
#![cfg(windows)]
#![allow(
    clippy::unwrap_used,
    reason = "a failure is the test failure, with its location"
)]

mod support;

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bitcoin2050_utxo_store::PageStore;
use bitcoin2050_utxo_store::held_files::LONGEST_HOLD;
use bitcoin2050_utxo_store::test_support::FaultPlan;
use support::chain_of_runs::{ChainOfRuns, options_of_runs};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, files_with_extension, load_engine,
    small_options, walk,
};

const COINS: usize = 2_000;
const BLOCKS_OF_SEVERAL_ROUNDS: usize = 16;
const COPY_TIME: Duration = Duration::from_millis(300);
const SHARED_FOR_NOTHING: u32 = 0;
/// `FILE_SHARE_READ` alone: the others may read the file, and nothing else.
const SHARED_FOR_READING: u32 = 1;
/// `FILE_SHARE_WRITE`: nor rename it, nor remove it.
const SHARED_FOR_WRITING: u32 = 2;

/// Holds each file of `directory`, as a copy does, until [`COPY_TIME`] is over.
fn copy_for_a_while(directory: &Path) -> JoinHandle<()> {
    let mut copies = Vec::new();
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        copies.push(being_copied(&path, SHARED_FOR_READING).unwrap_or_else(|_| {
            // The store has it open for writing.
            being_copied(&path, SHARED_FOR_READING | SHARED_FOR_WRITING).unwrap()
        }));
    }
    assert!(copies.len() > 3);
    thread::spawn(move || {
        thread::sleep(COPY_TIME);
        drop(copies);
    })
}

fn being_copied(path: &Path, shared_for: u32) -> io::Result<File> {
    let mut reading = OpenOptions::new();
    reading.read(true).share_mode(shared_for).open(path)
}

#[test]
fn passing_a_store_opens_and_goes_on_once_its_files_are_copied() {
    let directory = TestDirectory::new("copied");
    let mut generator = ChainGenerator::new(ENGINE_SEED, COINS);
    drop(load_engine(directory.path(), &generator, small_options()));

    let start = Instant::now();
    let first_copy = copy_for_a_while(directory.path());
    let (mut store, _) = PageStore::open(directory.path(), small_options()).unwrap();
    first_copy.join().unwrap();
    let second_copy = copy_for_a_while(directory.path());
    for _ in 0..BLOCKS_OF_SEVERAL_ROUNDS {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }
    second_copy.join().unwrap();

    assert!(start.elapsed() >= 2 * COPY_TIME);
    assert!(store.statistics().checkpoints > 2);
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

/// Applies blocks until none of `obsolete` is on the disk.
fn follow_until_gone(store: &mut PageStore, generator: &mut ChainGenerator, obsolete: &[PathBuf]) {
    let start = Instant::now();
    while obsolete.iter().any(|path| path.exists()) {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        assert!(start.elapsed() < LONGEST_HOLD, "a file waited for the copy");
    }
}

/// The store waits for no copy to delete a file that nothing names any more: it goes at a later deletion.
#[test]
fn breaking_an_obsolete_file_being_copied_goes_after_the_copy() {
    let directory = TestDirectory::new("obsolete");
    let mut generator = ChainGenerator::new(ENGINE_SEED, COINS);
    let mut store = load_engine(directory.path(), &generator, small_options());
    let first_segments = files_with_extension(directory.path(), "segment");
    let copy = being_copied(&first_segments[0], SHARED_FOR_READING | SHARED_FOR_WRITING).unwrap();

    follow_until_gone(&mut store, &mut generator, &first_segments[1..]);
    assert!(first_segments[0].exists());
    drop(copy);
    follow_until_gone(&mut store, &mut generator, &first_segments[..1]);

    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

/// The store closes before the copy ends: the next opening deletes the file.
#[test]
fn inverse_an_obsolete_file_copied_until_the_store_closes_goes_at_the_next_opening() {
    let directory = TestDirectory::new("obsolete-closed");
    let mut generator = ChainGenerator::new(ENGINE_SEED, COINS);
    let mut store = load_engine(directory.path(), &generator, small_options());
    let first_segments = files_with_extension(directory.path(), "segment");
    let copy = being_copied(&first_segments[0], SHARED_FOR_READING | SHARED_FOR_WRITING).unwrap();
    follow_until_gone(&mut store, &mut generator, &first_segments[1..]);
    drop(store);
    drop(copy);

    let (reopened, report) = PageStore::open(directory.path(), small_options()).unwrap();

    assert!(!first_segments[0].exists());
    assert_eq!(report.deleted_files.len(), 1);
    assert_eq!(walk(&reopened), as_list(&generator.sorted_set));
}

/// Some files are opened again under the lock that every round needs, where nothing may wait. Nothing has to: the store
/// has them open, and Windows then lets nobody keep them from being read.
#[test]
fn neutral_nobody_can_keep_the_store_from_reading_its_own_files() {
    let mut chain = ChainOfRuns::opened_with("own-files", options_of_runs(FaultPlan::none()));
    for _ in 0..5 {
        assert!(chain.write_a_run());
    }
    chain.store().wait_for_maintenance().unwrap();

    for extension in ["segment", "deletions"] {
        let named = files_with_extension(chain.directory.path(), extension);
        assert!(!named.is_empty(), "{extension}");
        for path in named {
            let refused = being_copied(&path, SHARED_FOR_NOTHING).is_err();
            assert!(refused, "{}", path.display());
        }
    }
}
