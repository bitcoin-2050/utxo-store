// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The second format of the files of pages: no page of the usual size lies across two blocks of 4,096
//! bytes, so that reading one takes the system a single read. The files of the first format are read
//! as before, and a merge mixes both. `tests/data/second-format` holds small stores in the second one,
//! which open for ever.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use bitcoin2050_utxo_store::error::{SegmentFormatError, SegmentNumber};
use bitcoin2050_utxo_store::test_support::{
    PageDirectory, SEGMENT_FOOTER_SIZE_BYTES, SEGMENT_FORMAT_VERSION, SEGMENT_MAGIC,
    content_checksum, decode_segment_tail, encode_segment_tail, encode_synced,
};
use bitcoin2050_utxo_store::{
    BlockChanges, BlockTag, Coin, EngineError, FileObfuscation, MaintenanceMode, OutPoint,
    PageStore, PageStoreOptions, RoundStart, TransactionChanges, YoungZonePolicy,
};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, files_with_extension, load_engine,
    small_options, walk,
};

const BLOCK_SIZE_BYTES: u64 = 4_096;
/// The coins of the stores kept in `tests/data/second-format`, and the blocks applied to them.
const KEPT_COINS: usize = 1_000;
const KEPT_BLOCKS: usize = 14;
const BLOCKS_PER_RUN: usize = 5;
/// The first version's stores, whose coins and blocks `first_version.rs` says.
const FIRST_FORMAT_COINS: usize = 3_000;
const FIRST_FORMAT_BLOCKS: usize = 14;
const POLICIES: [(&str, YoungZonePolicy); 2] = [
    ("by-age", YoungZonePolicy::AgeInMemory),
    ("runs", YoungZonePolicy::SortedRuns),
];

/// The default pages and segments; the ages and the rounds of a short chain, its files in clear.
fn whole_pages(policy: YoungZonePolicy) -> PageStoreOptions {
    PageStoreOptions {
        young_age_blocks: 3,
        checkpoint_interval_units: 4,
        merge_cycle_checkpoints: 2,
        maintenance: MaintenanceMode::Lockstep,
        young_zone_policy: policy,
        file_obfuscation: FileObfuscation::Clear,
        ..PageStoreOptions::default()
    }
}

fn data_directory(format: &str, name: &str) -> PathBuf {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    data.join(format).join(name)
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

/// A copy of the store in `kept`: opening a store writes in its directory.
fn copy_of(kept: &Path) -> TestDirectory {
    let directory = TestDirectory::new("kept-store");
    fs::create_dir_all(directory.path()).unwrap();
    for (name, bytes) in files_of(kept) {
        fs::write(directory.path().join(name), bytes).unwrap();
    }
    directory
}

/// Applies the next `block_count` blocks, the young coins written every few blocks under the runs
/// policy.
fn follow(store: &mut PageStore, generator: &mut ChainGenerator, block_count: usize) {
    for block in 1..=block_count {
        let (changes, tag, reference_spent) = generator.next_block();
        assert_eq!(
            store.apply_block_at(&changes, tag).unwrap(),
            reference_spent
        );
        if block % BLOCKS_PER_RUN == 0 {
            store.flush_young_zone().unwrap();
            store.wait_for_maintenance().unwrap();
        }
    }
    store.flush().unwrap();
}

/// The directory of each file of pages, coins and deletions alike.
fn page_directories(directory: &Path) -> Vec<PageDirectory> {
    let mut paths = files_with_extension(directory, "segment");
    paths.extend(files_with_extension(directory, "deletions"));
    let mut directories = Vec::new();
    for path in paths {
        let bytes = fs::read(path).unwrap();
        let file_bytes = u64::try_from(bytes.len()).unwrap();
        directories.push(decode_segment_tail(&bytes, file_bytes).unwrap());
    }
    directories
}

/// The format each file of pages says it has.
fn formats(directory: &Path) -> Vec<u8> {
    let tails = page_directories(directory);
    tails
        .iter()
        .map(|pages| encode_segment_tail(pages)[0])
        .collect()
}

fn pages_across_two_blocks(pages: &PageDirectory) -> usize {
    let lies_across = |page_position: &usize| {
        let address = pages.address(SegmentNumber(1), *page_position).unwrap();
        let last_byte = address.offset_bytes + u64::from(address.size_bytes) - 1;
        last_byte / BLOCK_SIZE_BYTES != address.offset_bytes / BLOCK_SIZE_BYTES
    };
    (0..pages.page_count()).filter(lies_across).count()
}

/// The stores kept open on the coins of their chain, and go on from there.
#[test]
fn passing_the_stores_kept_open_and_go_on() {
    for (name, policy) in POLICIES {
        let directory = copy_of(&data_directory("second-format", name));
        let (mut store, _) = PageStore::open(directory.path(), whole_pages(policy)).unwrap();
        let mut generator = ChainGenerator::new(ENGINE_SEED, KEPT_COINS);
        for _ in 0..KEPT_BLOCKS {
            generator.next_block();
        }
        assert_eq!(walk(&store), as_list(&generator.sorted_set), "{name}");
        follow(&mut store, &mut generator, 20);
        drop(store);
        let (reopened, _) = PageStore::open(directory.path(), whole_pages(policy)).unwrap();
        assert_eq!(walk(&reopened), as_list(&generator.sorted_set), "{name}");
    }
}

/// The same blocks give the same files, byte for byte, but for the mark that a flush leaves in the
/// journal, which came later.
#[test]
fn neutral_this_version_writes_the_files_kept() {
    for (name, policy) in POLICIES {
        let directory = TestDirectory::new("same-files");
        let mut generator = ChainGenerator::new(ENGINE_SEED, KEPT_COINS);
        let mut store = load_engine(directory.path(), &generator, whole_pages(policy));
        follow(&mut store, &mut generator, KEPT_BLOCKS);
        drop(store);
        let ours = files_of(directory.path());
        let kept = files_of(&data_directory("second-format", name));
        assert!(ours.keys().eq(kept.keys()), "{name}: {:?}", ours.keys());
        let mark = encode_synced(u64::try_from(KEPT_BLOCKS).unwrap());
        for (file_name, bytes) in &kept {
            let without_mark = ours[file_name].strip_suffix(mark.as_slice());
            let ours = without_mark.unwrap_or(&ours[file_name]);
            assert!(ours == *bytes, "{name}: {file_name} differs");
        }
    }
}

/// No page lies across two blocks, in the files of a load, of runs and of merges.
#[test]
fn derived_no_page_of_the_usual_size_lies_across_two_blocks() {
    for (name, policy) in POLICIES {
        let directory = TestDirectory::new("within-blocks");
        let mut generator = ChainGenerator::new(ENGINE_SEED, FIRST_FORMAT_COINS);
        let mut store = load_engine(directory.path(), &generator, whole_pages(policy));
        follow(&mut store, &mut generator, 40);
        let mut page_count = 0;
        for pages in page_directories(directory.path()) {
            assert_eq!(pages_across_two_blocks(&pages), 0, "{name}");
            page_count += pages.page_count();
        }
        assert!(page_count > 20, "{name}: {page_count} pages");
    }
}

/// Masked files, as by default: the zeros before a page are masked too, and the pages after them
/// are read back, one by one and when the store opens.
#[test]
fn derived_a_masked_store_of_whole_pages_holds_its_coins() {
    for (name, policy) in POLICIES {
        let directory = TestDirectory::new("masked-whole-pages");
        let options = PageStoreOptions {
            file_obfuscation: FileObfuscation::RandomKey,
            ..whole_pages(policy)
        };
        let mut generator = ChainGenerator::new(ENGINE_SEED, FIRST_FORMAT_COINS);
        let mut store = load_engine(directory.path(), &generator, options.clone());
        follow(&mut store, &mut generator, 20);
        drop(store);
        let (reopened, _) = PageStore::open(directory.path(), options).unwrap();
        assert_eq!(walk(&reopened), as_list(&generator.sorted_set), "{name}");
        let (outpoints, coins): (Vec<OutPoint>, Vec<Option<Coin>>) = generator
            .sorted_set
            .iter()
            .map(|(outpoint, coin)| (*outpoint, Some(coin.clone())))
            .unzip();
        assert_eq!(reopened.coins_read_together(&outpoints).unwrap(), coins);
        let zeros = [0; 8];
        for path in files_with_extension(directory.path(), "segment") {
            let bytes = fs::read(&path).unwrap();
            let is_in_clear = bytes.windows(zeros.len()).any(|window| window == zeros);
            assert!(!is_in_clear, "{name}: {}", path.display());
        }
    }
}

/// A store of the first version goes on with pages of the usual size: its files stay as they are,
/// read beside the new ones, until merges have replaced them all.
#[test]
fn inverse_files_of_both_formats_are_merged_together() {
    for (name, policy) in POLICIES {
        let directory = copy_of(&data_directory("first-version", name));
        let options = PageStoreOptions {
            page_target_bytes: 4_096,
            ..PageStoreOptions {
                young_zone_policy: policy,
                ..small_options()
            }
        };
        let (mut store, _) = PageStore::open(directory.path(), options.clone()).unwrap();
        let mut generator = ChainGenerator::new(ENGINE_SEED, FIRST_FORMAT_COINS);
        for _ in 0..FIRST_FORMAT_BLOCKS {
            generator.next_block();
        }
        let mut was_mixed = false;
        for _ in 0..40 {
            follow(&mut store, &mut generator, BLOCKS_PER_RUN);
            let formats = formats(directory.path());
            let has = |version: u8| formats.contains(&version);
            was_mixed |= has(1) && has(SEGMENT_FORMAT_VERSION);
            if !has(1) {
                break;
            }
            assert_eq!(walk(&store), as_list(&generator.sorted_set), "{name}");
        }
        assert!(was_mixed, "{name}");
        assert!(!formats(directory.path()).contains(&1), "{name}");
        drop(store);
        let (reopened, _) = PageStore::open(directory.path(), options).unwrap();
        assert_eq!(walk(&reopened), as_list(&generator.sorted_set), "{name}");
    }
}

/// A store loaded in whole pages, and the path of its first segment.
fn loaded_store() -> (TestDirectory, PathBuf) {
    let directory = TestDirectory::new("one-segment");
    let generator = ChainGenerator::new(ENGINE_SEED, KEPT_COINS);
    let options = whole_pages(YoungZonePolicy::AgeInMemory);
    drop(load_engine(directory.path(), &generator, options));
    let path = files_with_extension(directory.path(), "segment").remove(0);
    (directory, path)
}

fn refusal_to_open(directory: &TestDirectory, policy: YoungZonePolicy) -> EngineError {
    PageStore::open(directory.path(), whole_pages(policy))
        .err()
        .unwrap()
}

/// Changes the last byte before the second page of the file at `path`, a zero that only moves it to
/// the start of a block.
fn change_the_byte_before_the_second_page(path: &Path) {
    let mut bytes = fs::read(path).unwrap();
    let pages = decode_segment_tail(&bytes, u64::try_from(bytes.len()).unwrap()).unwrap();
    let second_page = pages.address(SegmentNumber(1), 1).unwrap();
    assert_eq!(second_page.offset_bytes, BLOCK_SIZE_BYTES);
    let last_of_padding = usize::try_from(second_page.offset_bytes).unwrap() - 1;
    assert_eq!(bytes[last_of_padding], 0);
    bytes[last_of_padding] = 1;
    fs::write(path, bytes).unwrap();
}

fn is_refused_for_the_byte_before_the_second_page(refusal: &EngineError) -> bool {
    matches!(
        refusal,
        EngineError::Segment {
            error: SegmentFormatError::PaddingNotEmpty { page_position: 1 },
            ..
        }
    )
}

/// A byte changed between two pages is refused when the store opens, as any other byte of its files.
#[test]
fn breaking_a_byte_changed_between_two_pages_of_coins_is_refused() {
    let (directory, path) = loaded_store();
    change_the_byte_before_the_second_page(&path);
    let refusal = refusal_to_open(&directory, YoungZonePolicy::AgeInMemory);
    assert!(
        is_refused_for_the_byte_before_the_second_page(&refusal),
        "{refusal}"
    );
}

/// The same in the coins that a run deletes, enough for several pages, and few enough beside the
/// segments for the run to wait on the disk.
#[test]
fn breaking_a_byte_changed_between_two_pages_of_deletions_is_refused() {
    let directory = TestDirectory::new("two-pages-of-deletions");
    let generator = ChainGenerator::new(ENGINE_SEED, 10 * KEPT_COINS);
    let options = PageStoreOptions {
        round_start: RoundStart::AtAQuarter,
        ..whole_pages(YoungZonePolicy::SortedRuns)
    };
    let mut store = load_engine(directory.path(), &generator, options);
    let outpoints = generator.sorted_set.keys().copied();
    let spending = TransactionChanges {
        spent: outpoints.take(300).collect(),
        created: Vec::new(),
    };
    let block = BlockChanges {
        transactions: vec![spending],
    };
    let tag = BlockTag {
        height: store.last_commit().tag.height + 1,
        block_hash: [1; 32],
    };
    store.apply_block_at(&block, tag).unwrap();
    store.flush_young_zone().unwrap();
    store.wait_for_maintenance().unwrap();
    assert_eq!(store.layer_counts().runs, 1);
    drop(store);
    let path = files_with_extension(directory.path(), "deletions").remove(0);
    change_the_byte_before_the_second_page(&path);

    let refusal = refusal_to_open(&directory, YoungZonePolicy::SortedRuns);

    assert!(
        is_refused_for_the_byte_before_the_second_page(&refusal),
        "{refusal}"
    );
}

/// A segment of a format to come is refused by its number, its checksum being right.
#[test]
fn breaking_a_segment_of_an_unknown_format_is_refused_with_its_version() {
    let (directory, path) = loaded_store();
    let bytes = fs::read(&path).unwrap();
    let pages = decode_segment_tail(&bytes, u64::try_from(bytes.len()).unwrap()).unwrap();
    let records_size = usize::try_from(pages.records_end_bytes()).unwrap();
    let (records, tail) = bytes.split_at(records_size);
    let mut page_list = tail[..tail.len() - SEGMENT_FOOTER_SIZE_BYTES].to_vec();
    let to_come = SEGMENT_FORMAT_VERSION + 1;
    page_list[0] = to_come;
    let list_size = u32::try_from(page_list.len()).unwrap();
    let checksum = content_checksum(&page_list);
    let changed = [
        records,
        &page_list,
        &list_size.to_le_bytes(),
        &checksum.to_le_bytes(),
        &SEGMENT_MAGIC,
    ];
    fs::write(&path, changed.concat()).unwrap();

    let refusal = refusal_to_open(&directory, YoungZonePolicy::AgeInMemory);

    let is_expected = matches!(
        refusal,
        EngineError::Segment {
            error: SegmentFormatError::UnknownVersion { found: Some(found) },
            ..
        } if found == to_come
    );
    assert!(is_expected, "{refusal}");
}
