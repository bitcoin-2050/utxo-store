// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! How many files a store holds open, which a system counts: 256 for a program started in a terminal of macOS,
//! 1,024 on most Linux.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at the first surprise"
)]

mod support;

use std::path::Path;
use std::process::Command;

use bitcoin2050_utxo_store::{PageStore, PageStoreOptions};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, files_with_extension, load_engine, small_options,
    walk,
};

const COINS: usize = 20_000;
/// The journal, the lock, the mark, and what the system opens to list its own files.
const MOST_OTHER_FILES: usize = 10;
/// The folder of the store, for the test that starts itself again with few files.
const STORE_FOLDER: &str = "UTXO_STORE_FEW_FILES";
const MOST_BLOCKS: usize = 2_000;

fn options() -> PageStoreOptions {
    PageStoreOptions {
        segment_target_bytes: 24 * 1024,
        ..small_options()
    }
}

fn open_files() -> usize {
    std::fs::read_dir(Path::new("/dev/fd")).unwrap().count()
}

/// Both in one test: the files of another one would be counted too.
#[test]
fn derived_a_store_holds_one_file_open_for_each_segment_and_says_when_there_is_none_left() {
    if let Some(folder) = std::env::var_os(STORE_FOLDER) {
        return apply_blocks_until_no_file_is_left(Path::new(&folder));
    }
    let directory = TestDirectory::new("open-files");
    let generator = ChainGenerator::new(ENGINE_SEED, COINS);
    drop(load_engine(directory.path(), &generator, options()));
    let segments = files_with_extension(directory.path(), "segment").len();
    let before = open_files();

    let (store, _) = PageStore::open(directory.path(), options()).unwrap();
    let held = open_files() - before;

    assert!(segments > 20, "{segments} segments");
    let expected = segments..=segments + MOST_OTHER_FILES;
    assert!(
        expected.contains(&held),
        "{held} files, {segments} segments"
    );
    drop(store);
    assert_eq!(open_files(), before);

    let limit = segments + 2 * MOST_OTHER_FILES;
    let again = format!(r#"ulimit -n {limit}; exec "$0" --nocapture"#);
    let mut program = Command::new("sh");
    program
        .args(["-c", &again])
        .arg(std::env::current_exe().unwrap())
        .env(STORE_FOLDER, directory.path());
    let said = String::from_utf8(program.output().unwrap().stdout).unwrap();
    let kept = said.lines().find_map(|line| line.strip_prefix("kept: "));
    let (height, coins) = kept.expect(&said).split_once(' ').unwrap();
    let (reopened, _) = PageStore::open(directory.path(), options()).unwrap();
    assert_eq!(reopened.last_commit().tag.height.to_string(), height);
    assert_eq!(walk(&reopened).len().to_string(), coins);
}

fn apply_blocks_until_no_file_is_left(folder: &Path) {
    let mut generator = ChainGenerator::new(ENGINE_SEED, COINS);
    let (mut store, _report) = PageStore::open(folder, options()).unwrap();
    let mut kept = (store.last_commit().tag.height, generator.sorted_set.len());
    for _ in 0..MOST_BLOCKS {
        let (changes, tag, _) = generator.next_block();
        if let Err(error) = store.apply_block_at(&changes, tag) {
            assert!(error.to_string().contains("Too many open files"), "{error}");
            println!("\nkept: {} {}", kept.0, kept.1);
            return;
        }
        kept = (tag.height, generator.sorted_set.len());
    }
    panic!("{MOST_BLOCKS} blocks, and a file is still left");
}
