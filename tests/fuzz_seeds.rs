// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Writes a starting corpus for the fuzz targets, from small stores built on a generated chain:
//! the formats have checksums that a fuzzer does not find alone.
//!
//! `cargo test --test fuzz_seeds -- --ignored` fills `fuzz/corpus/`, which Git ignores.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

#[path = "support/coins.rs"]
#[allow(dead_code, reason = "the pages of coins need the generator only")]
mod coins;
mod support;

use std::fs;
use std::path::{Path, PathBuf};

use bitcoin2050_utxo_store::error::{ContentKind, SegmentNumber};
use bitcoin2050_utxo_store::test_support::{
    PageDirectory, PageLayout, decode_journal_frame, decode_segment_tail, encode_coin_page,
    encode_segment_tail, open_record,
};
use bitcoin2050_utxo_store::{MaintenanceMode, PageStore, PageStoreOptions, YoungZonePolicy};
use coins::{GATE_SEED, SeededRandom, generated_coins};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, files_with_extension, load_engine, small_options,
};

const INITIAL_COINS: usize = 300;
const BLOCKS: usize = 6;
/// The magic that starts a script table's file, and the checksum that ends it.
const TABLE_ENVELOPE_PART_BYTES: usize = 8;

fn corpus_directory(target: &str) -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fuzz/corpus")
        .join(target);
    fs::create_dir_all(&directory).unwrap();
    directory
}

fn apply_blocks(store: &mut PageStore, generator: &mut ChainGenerator, block_count: usize) {
    for _ in 0..block_count {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }
}

fn copy_manifest(directory: &Path, name: &str) {
    let target = corpus_directory("manifest").join(name);
    fs::copy(directory.join("MANIFEST"), target).unwrap();
}

/// The frames of every journal of `directory`, one per corpus file.
fn write_frames(directory: &Path, prefix: &str) {
    let target = corpus_directory("journal_frame");
    for (journal_position, path) in files_with_extension(directory, "journal")
        .iter()
        .enumerate()
    {
        let journal = fs::read(path).unwrap();
        let mut rest = journal.as_slice();
        let mut position = 0;
        while let Ok((_, size)) = decode_journal_frame(rest) {
            let (frame, after) = rest.split_at(size);
            let name = format!("{prefix}-{journal_position}-{position}");
            fs::write(target.join(name), frame).unwrap();
            rest = after;
            position += 1;
        }
    }
}

/// The content of each page of a deletion list, one per corpus file.
fn write_deletion_pages(file_bytes: &[u8]) {
    let target = corpus_directory("deletion_page");
    let file_size_bytes = u64::try_from(file_bytes.len()).unwrap();
    let directory = decode_segment_tail(file_bytes, file_size_bytes).unwrap();
    for page_position in 0..directory.page_count() {
        let address = directory.address(SegmentNumber(0), page_position).unwrap();
        let start = usize::try_from(address.offset_bytes).unwrap();
        let end = start + usize::try_from(address.size_bytes).unwrap();
        let page = open_record(&file_bytes[start..end], ContentKind::DeletionPage).unwrap();
        fs::write(target.join(format!("page-{page_position}")), page).unwrap();
    }
}

#[test]
#[ignore = "writes into the repository; run on purpose"]
fn derived_seeds_of_a_store_without_maintenance() {
    let directory = TestDirectory::new("fuzz-seeds");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let options = PageStoreOptions {
        checkpoint_interval_units: 1_000,
        ..small_options()
    };
    let mut store = load_engine(directory.path(), &generator, options);
    apply_blocks(&mut store, &mut generator, BLOCKS);
    store.flush().unwrap();
    drop(store);
    write_frames(directory.path(), "unit");
    copy_manifest(directory.path(), "without-runs");
    for (position, segment) in files_with_extension(directory.path(), "segment")
        .iter()
        .enumerate()
        .take(3)
    {
        let target = corpus_directory("segment_tail").join(format!("segment-{position}"));
        fs::copy(segment, target).unwrap();
    }
    for table in files_with_extension(directory.path(), "table") {
        let bytes = fs::read(table).unwrap();
        let encoded = &bytes[TABLE_ENVELOPE_PART_BYTES..bytes.len() - TABLE_ENVELOPE_PART_BYTES];
        fs::write(corpus_directory("script_table").join("table"), encoded).unwrap();
    }
}

#[test]
#[ignore = "writes into the repository; run on purpose"]
fn derived_seeds_of_merge_records_and_continued_journals() {
    let directory = TestDirectory::new("fuzz-seeds-merges");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut store = load_engine(directory.path(), &generator, small_options());
    apply_blocks(&mut store, &mut generator, BLOCKS * 2);
    assert!(
        store.statistics().merges_installed > 0,
        "merge records exist"
    );
    store.flush().unwrap();
    drop(store);
    write_frames(directory.path(), "merge");
}

#[test]
#[ignore = "writes into the repository; run on purpose"]
fn derived_seeds_of_a_store_with_sorted_runs() {
    let directory = TestDirectory::new("fuzz-seeds-runs");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let options = PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        maintenance: MaintenanceMode::Lockstep,
        ..small_options()
    };
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    apply_blocks(&mut store, &mut generator, BLOCKS);
    store.flush_young_zone().unwrap();
    drop(store);
    copy_manifest(directory.path(), "with-runs");
    for list in files_with_extension(directory.path(), "deletions") {
        write_deletion_pages(&fs::read(list).unwrap());
    }
}

#[test]
#[ignore = "writes into the repository; run on purpose"]
fn derived_seeds_of_pages_of_coins() {
    let directory = corpus_directory("coin_page");
    let mut random = SeededRandom::new(GATE_SEED ^ 7);
    for case in 0..8 {
        let page = encode_coin_page(&generated_coins(&mut random, 1 + case * 3)).unwrap();
        fs::write(directory.join(format!("page-{case}")), page).unwrap();
    }
}

/// Files of a few small pages, where whole pages would be more than the fuzzer takes at once.
#[test]
#[ignore = "writes into the repository; run on purpose"]
fn derived_seeds_of_pages_within_blocks() {
    for (name, sizes_bytes) in [
        ("moved", &[100, 4_000, 90, 7][..]),
        ("larger-than-a-block", &[1, 5_000, 4_096]),
    ] {
        let mut directory = PageDirectory::with_layout(PageLayout::WithinBlocks);
        for (page, size_bytes) in (0..).zip(sizes_bytes) {
            let separator: &[u8] = if page == 0 { &[] } else { &[page] };
            directory.push_page(separator, *size_bytes);
        }
        let mut file = vec![0; usize::try_from(directory.records_end_bytes()).unwrap()];
        file.extend(encode_segment_tail(&directory));
        let target = corpus_directory("segment_tail").join(format!("within-blocks-{name}"));
        fs::write(target, file).unwrap();
    }
}
