// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A walk of the whole set: the heap it takes, measured by the `dhat` allocator, and how it stops
//! on a page damaged after the opening. A walk reads a span of a segment at a time and decodes a
//! page at a time, never a whole segment of 64 MiB with all its coins.
//!
//! Every heap allocation of this test binary goes through the `dhat` allocator, which records the
//! live heap bytes while its profiler runs: what a measured step still holds at its end
//! (`curr_bytes`), and the most it held at once (`max_bytes`).

mod support;

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use bitcoin2050_utxo_store::error::RecordError;
use bitcoin2050_utxo_store::{BlockTag, BulkLoad, EngineError, PageStore, PageStoreOptions};
use support::{BASE_HEIGHT, ChainGenerator, ENGINE_SEED, TestDirectory, small_options, table_for};

#[global_allocator]
static RECORDING_ALLOCATOR: dhat::Alloc = dhat::Alloc;

/// The profiler counts the allocations of every thread: each test holds this lock from
/// start to end, so that no other test allocates while one measures.
static EXCLUSIVE_HEAP: Mutex<()> = Mutex::new(());

/// Taken first by every test, and held until its end.
fn exclusive_heap() -> MutexGuard<'static, ()> {
    EXCLUSIVE_HEAP
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Coins of the walked engine: one segment of some hundreds of kilobytes.
const WALKED_COIN_COUNT: usize = 20_000;
/// A segment large enough to hold every coin of the test.
const LARGE_SEGMENT_BYTES: u64 = 4 << 20;
/// The bytes of a segment a walk reads at once: sixteen small pages.
const WALK_SPAN_BYTES: u64 = 8 * 1024;
/// The share of its segment file a walk may hold at once, at most: a quarter. A walk that
/// read the segment whole held all of it, and its coins decoded besides.
const WALK_TRANSIENT_DIVISOR: u64 = 4;
/// The extension of a segment file (`engine/segment_file.rs`, `SEGMENT_EXTENSION`).
const SEGMENT_FILE_EXTENSION: &str = "segment";

/// Small pages in one large segment, read in spans of `WALK_SPAN_BYTES`, every coin of a
/// load in the pages.
fn one_segment_options() -> PageStoreOptions {
    PageStoreOptions {
        segment_target_bytes: LARGE_SEGMENT_BYTES,
        merge_span_bytes: WALK_SPAN_BYTES,
        young_age_blocks: 0,
        ..small_options()
    }
}

/// The one segment file of `directory`.
fn the_segment_file(directory: &Path) -> PathBuf {
    let mut segment_files = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let is_segment = path
            .extension()
            .is_some_and(|extension| extension == SEGMENT_FILE_EXTENSION);
        if is_segment {
            segment_files.push(path);
        }
    }
    assert_eq!(segment_files.len(), 1, "{segment_files:?}");
    segment_files.remove(0)
}

/// An engine of `WALKED_COIN_COUNT` coins in one segment, opened, and its coin count.
fn walked_engine(label: &str) -> (TestDirectory, PageStore, u64) {
    let directory = TestDirectory::new(label);
    let generator = ChainGenerator::new(ENGINE_SEED, WALKED_COIN_COUNT);
    let base = BlockTag {
        height: BASE_HEIGHT,
        block_hash: [0xba; 32],
    };
    let coins = generator.initial_coins();
    let coin_count = u64::try_from(coins.len()).unwrap();
    let table = table_for(&coins);
    let mut load = BulkLoad::create(directory.path(), table, base, one_segment_options()).unwrap();
    for (outpoint, coin) in coins {
        load.push(outpoint, coin).unwrap();
    }
    drop(load.finish().unwrap());
    let (store, _report) = PageStore::open(directory.path(), one_segment_options()).unwrap();
    (directory, store, coin_count)
}

/// A walk of the set reads its segments a span at a time and decodes one page at a time:
/// it never holds a segment file whole, nor its coins decoded.
#[test]
fn derived_a_walk_reads_a_span_of_a_segment_at_a_time() {
    let _exclusive = exclusive_heap();
    let (directory, store, coin_count) = walked_engine("walk-memory");
    let segment_bytes = std::fs::metadata(the_segment_file(directory.path()))
        .unwrap()
        .len();

    let profiler = dhat::Profiler::builder().testing().build();
    let visited = store
        .for_each_coin_in_key_order(|_outpoint, _coin| Ok(()))
        .unwrap();
    let walk_peak_bytes = u64::try_from(dhat::HeapStats::get().max_bytes).unwrap();
    drop(profiler);
    drop(store);

    eprintln!(
        "walk of {visited} coins over {segment_bytes} bytes of segment: {walk_peak_bytes} bytes at its peak"
    );
    assert_eq!(visited, coin_count);
    assert!(
        walk_peak_bytes < segment_bytes / WALK_TRANSIENT_DIVISOR,
        "the walk held {walk_peak_bytes} bytes for {segment_bytes} bytes of segment"
    );
}

/// A page damaged after the opening stops the walk at that page, with its checksum; the
/// coins of the pages before it were visited first: the walk decodes a page at a time,
/// never a whole segment ahead.
#[test]
fn breaking_a_page_damaged_after_the_opening_stops_the_walk_at_that_page() {
    let _exclusive = exclusive_heap();
    let (directory, store, coin_count) = walked_engine("walk-damaged");
    let segment_path = the_segment_file(directory.path());
    let middle_offset = std::fs::metadata(&segment_path).unwrap().len() / 2;
    let mut segment_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&segment_path)
        .unwrap();
    let mut byte = [0_u8; 1];
    segment_file.seek(SeekFrom::Start(middle_offset)).unwrap();
    segment_file.read_exact(&mut byte).unwrap();
    byte[0] ^= 0x01;
    segment_file.seek(SeekFrom::Start(middle_offset)).unwrap();
    segment_file.write_all(&byte).unwrap();
    segment_file.sync_all().unwrap();

    let mut visited = 0_u64;
    let walked = store.for_each_coin_in_key_order(|_outpoint, _coin| {
        visited += 1;
        Ok(())
    });

    assert!(
        matches!(
            walked,
            Err(EngineError::PageRecord {
                page_position,
                error: RecordError::ChecksumMismatch { .. },
                ..
            }) if page_position > 0
        ),
        "{walked:?}"
    );
    assert!(
        visited > 0 && visited < coin_count,
        "{visited} of {coin_count} coins visited"
    );
}
