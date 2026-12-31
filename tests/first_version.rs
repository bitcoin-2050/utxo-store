// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The files never change: a store written by the first version, on somebody's disk, opens for
//! ever. `tests/data/first-version` holds small stores it wrote, and what was in them.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use bitcoin2050_primitives::Sha256;
use bitcoin2050_utxo_store::test_support::encode_synced;
use bitcoin2050_utxo_store::{FileObfuscation, PageStore, PageStoreOptions, YoungZonePolicy};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, load_engine, small_options, walk,
};

/// Enough that two runs of a few blocks are too small to be merged yet: they wait on the disk.
const INITIAL_COINS: usize = 3_000;
/// Blocks applied by the first version, then by this one on the same files.
const FIRST_VERSION_BLOCKS: usize = 14;
const FURTHER_BLOCKS: usize = 20;
/// Under the runs policy, the first version wrote its young coins as a run every five blocks: the
/// last blocks are in the journal only.
const BLOCKS_PER_RUN: usize = 5;

/// One store of the first version.
struct WrittenStore {
    name: &'static str,
    policy: YoungZonePolicy,
    files: FileObfuscation,
}

const STORES: [WrittenStore; 4] = [
    WrittenStore {
        name: "by-age",
        policy: YoungZonePolicy::AgeInMemory,
        files: FileObfuscation::Clear,
    },
    WrittenStore {
        name: "by-age-masked",
        policy: YoungZonePolicy::AgeInMemory,
        files: FileObfuscation::RandomKey,
    },
    WrittenStore {
        name: "runs",
        policy: YoungZonePolicy::SortedRuns,
        files: FileObfuscation::Clear,
    },
    WrittenStore {
        name: "runs-masked",
        policy: YoungZonePolicy::SortedRuns,
        files: FileObfuscation::RandomKey,
    },
];

impl WrittenStore {
    fn path(&self) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/first-version")
            .join(self.name)
    }

    fn options(&self) -> PageStoreOptions {
        PageStoreOptions {
            young_zone_policy: self.policy,
            file_obfuscation: self.files,
            ..small_options()
        }
    }

    /// Opens a copy: opening a store writes in its directory.
    fn open_copy(&self) -> (TestDirectory, PageStore) {
        let directory = TestDirectory::new(self.name);
        fs::create_dir_all(directory.path()).unwrap();
        for (name, bytes) in files_of(&self.path()) {
            fs::write(directory.path().join(name), bytes).unwrap();
        }
        let (store, _report) = PageStore::open(directory.path(), self.options()).unwrap();
        (directory, store)
    }
}

/// Every file of `directory` by name, its lock aside, and the mark of what is synced, which came later.
fn files_of(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if name != "LOCK" && name != "SYNCED" {
            files.insert(name, fs::read(entry.path()).unwrap());
        }
    }
    files
}

/// The SHA-256 of every coin in key order, each on a line of text.
fn fingerprint(store: &PageStore) -> String {
    let mut hasher = Sha256::new();
    for (outpoint, coin) in walk(store) {
        let line = format!(
            "{outpoint} {} {} {} {}\n",
            coin.height,
            coin.is_coinbase,
            coin.amount_sats,
            hex(&coin.script_pubkey)
        );
        hasher.update(line.as_bytes());
    }
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::new();
    for byte in bytes {
        write!(text, "{byte:02x}").unwrap();
    }
    text
}

/// What the first version said of its stores: name, height, coins, fingerprint.
fn expected_line(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/first-version/stores.txt");
    let text = fs::read_to_string(path).unwrap();
    let line = text
        .lines()
        .find(|line| line.split(' ').next() == Some(name));
    line.unwrap().to_owned()
}

/// The chain the first version followed, up to its last block.
fn generator_after_first_version() -> ChainGenerator {
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    for _ in 0..FIRST_VERSION_BLOCKS {
        generator.next_block();
    }
    generator
}

#[test]
fn passing_each_store_opens_with_every_coin_at_its_last_block() {
    for written in &STORES {
        let (_directory, store) = written.open_copy();
        let line = format!(
            "{} {} {} {}",
            written.name,
            store.last_commit().tag.height,
            store.coin_count(),
            fingerprint(&store)
        );
        assert_eq!(line, expected_line(written.name));
        let has_runs = store.layer_counts().runs > 0;
        let is_under_runs_policy = written.policy == YoungZonePolicy::SortedRuns;
        assert_eq!(has_runs, is_under_runs_policy, "{}", written.name);
        let generator = generator_after_first_version();
        assert_eq!(
            walk(&store),
            as_list(&generator.sorted_set),
            "{}",
            written.name
        );
    }
}

#[test]
fn derived_each_store_goes_on_from_there_through_merges_and_openings() {
    for written in &STORES {
        let (directory, mut store) = written.open_copy();
        let mut generator = generator_after_first_version();
        for block in 0..FURTHER_BLOCKS {
            let (changes, tag, reference_spent) = generator.next_block();
            let spent = store.apply_block_at(&changes, tag).unwrap();
            assert_eq!(spent, reference_spent, "{}", written.name);
            if written.policy == YoungZonePolicy::SortedRuns && block % BLOCKS_PER_RUN == 0 {
                store.flush_young_zone().unwrap();
            }
        }
        store.flush().unwrap();
        drop(store);
        let (reopened, _report) = PageStore::open(directory.path(), written.options()).unwrap();
        assert_eq!(
            walk(&reopened),
            as_list(&generator.sorted_set),
            "{}",
            written.name
        );
    }
}

/// The same blocks give the same files, byte for byte, but for the mark that a flush leaves in the
/// journal, which the first version did not write. Masked stores differ by their key.
#[test]
fn neutral_this_version_writes_the_files_of_the_first_one() {
    let stores_in_clear = STORES
        .iter()
        .filter(|written| written.files == FileObfuscation::Clear);
    for written in stores_in_clear {
        let directory = TestDirectory::new("same-files");
        write_as_the_first_version(written, directory.path());
        let ours = files_of(directory.path());
        let theirs = files_of(&written.path());
        assert!(
            ours.keys().eq(theirs.keys()),
            "{}: {:?} and {:?}",
            written.name,
            ours.keys(),
            theirs.keys()
        );
        let mark = encode_synced(u64::try_from(FIRST_VERSION_BLOCKS).unwrap());
        for (name, bytes) in &theirs {
            let without_mark = ours[name].strip_suffix(mark.as_slice());
            let ours = without_mark.unwrap_or(&ours[name]);
            assert!(ours == *bytes, "{}: {name} differs", written.name);
        }
    }
}

/// The steps that made the stores of `tests/data/first-version`.
fn write_as_the_first_version(written: &WrittenStore, directory: &Path) {
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut store = load_engine(directory, &generator, written.options());
    for block in 1..=FIRST_VERSION_BLOCKS {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
        if written.policy == YoungZonePolicy::SortedRuns && block % BLOCKS_PER_RUN == 0 {
            store.flush_young_zone().unwrap();
            store.wait_for_maintenance().unwrap();
        }
    }
    store.flush().unwrap();
}

#[test]
fn breaking_a_store_of_the_first_version_opened_under_the_wrong_policy_is_refused() {
    let runs = &STORES[2];
    let directory = TestDirectory::new("wrong-policy");
    fs::create_dir_all(directory.path()).unwrap();
    for (name, bytes) in files_of(&runs.path()) {
        fs::write(directory.path().join(name), bytes).unwrap();
    }
    let options = PageStoreOptions {
        young_zone_policy: YoungZonePolicy::AgeInMemory,
        ..runs.options()
    };
    let refusal = PageStore::open(directory.path(), options).err().unwrap();
    assert!(
        refusal.to_string().contains("YoungZonePolicy::SortedRuns"),
        "{refusal}"
    );
}
