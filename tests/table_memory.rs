// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The heap the shared-scripts table takes once read, measured by the `dhat` allocator, and what
//! opening, loading and counting hold beside it. On mainnet the table has 8.2 million entries and
//! its file is about 200 MB: a second copy, even for a moment, would be the peak of the process.
//!
//! Every heap allocation of this test binary goes through the `dhat` allocator, which records the
//! live heap bytes while its profiler runs: what a measured step still holds at its end
//! (`curr_bytes`), and the most it held at once (`max_bytes`).

mod support;

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use bitcoin2050_compact_encoding::OutputScriptKind;
use bitcoin2050_utxo_store::{
    BlockTag, BulkLoad, FileObfuscation, PageStore, PageStoreOptions, ScriptCensus, ScriptTable,
};
use support::{BASE_HEIGHT, ChainGenerator, ENGINE_SEED, TestDirectory, small_options};

#[global_allocator]
static RECORDING_ALLOCATOR: dhat::Alloc = dhat::Alloc;

/// The profiler counts the allocations of every thread: each test holds this lock from start to
/// end, so that no other test allocates while it measures.
static EXCLUSIVE_HEAP: Mutex<()> = Mutex::new(());

/// Taken first by every test, and held until its end.
fn exclusive_heap() -> MutexGuard<'static, ()> {
    EXCLUSIVE_HEAP
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Entries of the measured table: one past a power of two, so that its index has twice as
/// many slots as entries, as the mainnet's 8.2 million entries have 16.8 million slots.
const ENTRY_COUNT: u32 = (1 << 16) + 1;
/// A P2WPKH entry stores its 20-byte witness program.
const WITNESS_PROGRAM_BYTES: usize = 20;
/// An entry's start in the table's bytes.
const START_BYTES: usize = size_of::<u32>();
/// The index's share of a decoded table, per entry, at most: two slots of four bytes.
const INDEX_BYTES_PER_ENTRY: usize = 8;
/// The harness allocates on its own threads while a test holds the lock: it starts the other tests, and says what
/// became of those that ended. Each of these blocks adds to one measure at most. There are fewer of them than
/// measures (56 were counted, for seven tests), so that one measure at least is of the table alone.
const MOST_MEASURES: usize = 128;

/// A table of `count` P2WPKH entries, each witness program starting with its number.
fn table_of(count: u32) -> ScriptTable {
    let mut table = ScriptTable::new();
    for number in 0..count {
        let mut witness_program = [0_u8; WITNESS_PROGRAM_BYTES];
        let (number_part, _) = witness_program.split_at_mut(size_of::<u32>());
        number_part.copy_from_slice(&number.to_le_bytes());
        table
            .push(
                OutputScriptKind::PayToWitnessPublicKeyHash,
                &witness_program,
            )
            .unwrap();
    }
    table
}

/// The heap bytes that the table of `encoded` keeps once decoded, with what the harness allocated meanwhile.
fn decoded_table_heap_bytes(encoded: &[u8]) -> usize {
    let profiler = dhat::Profiler::builder().testing().build();
    let decoded = ScriptTable::decode(encoded).unwrap();
    let heap_bytes = dhat::HeapStats::get().curr_bytes;
    drop(profiler);
    assert_eq!(decoded.len(), usize::try_from(ENTRY_COUNT).unwrap());
    heap_bytes
}

/// A decoded table holds its entries (scripts, starts, kinds) and an index of at most
/// eight bytes per entry: slots of four bytes, at most two per entry. With slots of eight
/// bytes, the mainnet's index took 128 MiB; with four, 64 MiB.
#[test]
fn derived_a_decoded_table_indexes_each_entry_in_eight_bytes_at_most() {
    let _exclusive = exclusive_heap();
    let encoded = table_of(ENTRY_COUNT).encode();
    let entries = usize::try_from(ENTRY_COUNT).unwrap();
    let entry_bytes = WITNESS_PROGRAM_BYTES + START_BYTES + size_of::<OutputScriptKind>();
    let entries_bytes = entries * entry_bytes;
    let most_index_bytes = INDEX_BYTES_PER_ENTRY * entries;

    let mut index_bytes = usize::MAX;
    for _ in 0..MOST_MEASURES {
        let table_heap_bytes = decoded_table_heap_bytes(&encoded);
        index_bytes = index_bytes.min(table_heap_bytes - entries_bytes);
        if index_bytes <= most_index_bytes {
            break;
        }
    }

    eprintln!("table of {entries} entries: {entries_bytes} bytes, and {index_bytes} of index");
    assert!(
        index_bytes <= most_index_bytes,
        "{index_bytes} bytes of index for {entries} entries"
    );
}

/// Entries of the table of the measured engine: its file, about 5.5 MB, stands far above
/// the engine's other files and buffers.
const ENGINE_TABLE_ENTRY_COUNT: u32 = (1 << 18) + 1;
/// Coins of the measured engine: a few pages, so that its other files stay small.
const ENGINE_COIN_COUNT: usize = 200;
/// The share of its table file an opening may hold beyond what it keeps, at most: half.
/// A file read whole takes all of it.
const OPENING_TRANSIENT_DIVISOR: u64 = 2;
/// The extension of a table file (`engine/files.rs`, `table_file_name`).
const TABLE_FILE_EXTENSION: &str = "table";

/// The options of the measured store: small pages, files masked by a key.
fn masked_small_options() -> PageStoreOptions {
    PageStoreOptions {
        file_obfuscation: FileObfuscation::RandomKey,
        ..small_options()
    }
}

/// An engine in `directory` whose table holds `ENGINE_TABLE_ENTRY_COUNT` entries.
fn create_engine_with_a_large_table(directory: &Path) {
    let generator = ChainGenerator::new(ENGINE_SEED, ENGINE_COIN_COUNT);
    let base = BlockTag {
        height: BASE_HEIGHT,
        block_hash: [0xba; 32],
    };
    let table = table_of(ENGINE_TABLE_ENTRY_COUNT);
    let mut load = BulkLoad::create(directory, table, base, masked_small_options()).unwrap();
    for (outpoint, coin) in generator.initial_coins() {
        load.push(outpoint, coin).unwrap();
    }
    let (store, _report) = load.finish().unwrap();
    drop(store);
}

/// The bytes of the one table file in `directory`.
fn table_file_bytes(directory: &Path) -> u64 {
    let mut table_files = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let is_table_file = path
            .extension()
            .is_some_and(|extension| extension == TABLE_FILE_EXTENSION);
        if is_table_file {
            table_files.push(path);
        }
    }
    assert_eq!(table_files.len(), 1, "{table_files:?}");
    let table_file = table_files.first().unwrap();
    std::fs::metadata(table_file).unwrap().len()
}

/// A store opens without holding its table file whole beside the table it decodes: the file is read
/// and decoded piece by piece.
#[test]
fn derived_an_engine_opens_without_holding_its_table_file_whole() {
    let _exclusive = exclusive_heap();
    let directory = TestDirectory::new("table-memory-opening");
    create_engine_with_a_large_table(directory.path());
    let file_bytes = table_file_bytes(directory.path());

    let profiler = dhat::Profiler::builder().testing().build();
    let (store, _report) = PageStore::open(directory.path(), masked_small_options()).unwrap();
    let stats = dhat::HeapStats::get();
    drop(store);
    drop(profiler);

    let kept_bytes = u64::try_from(stats.curr_bytes).unwrap();
    let peak_bytes = u64::try_from(stats.max_bytes).unwrap();
    let transient_bytes = peak_bytes - kept_bytes;
    eprintln!(
        "table file {file_bytes} bytes; opening kept {kept_bytes} bytes, held {transient_bytes} more at its peak"
    );
    assert!(
        transient_bytes < file_bytes / OPENING_TRANSIENT_DIVISOR,
        "the opening held {transient_bytes} bytes beyond the {kept_bytes} it kept, for a table file of {file_bytes}"
    );
}

/// The share of what an opening keeps that the engine's resident bytes may leave out, at
/// most: a tenth (its manifest, its journal's state, its files' handles).
const UNREPORTED_SHARE_DIVISOR: u64 = 10;

/// What the store reports as resident (its tables, the directories and filters of its files) is
/// what its heap holds once opened, a tenth left out at most, and never more: who counts it in a
/// memory budget must not pass the budget.
#[test]
fn derived_an_engines_resident_bytes_are_the_heap_its_opening_keeps() {
    let _exclusive = exclusive_heap();
    let directory = TestDirectory::new("table-memory-resident");
    create_engine_with_a_large_table(directory.path());

    let profiler = dhat::Profiler::builder().testing().build();
    let (store, _report) = PageStore::open(directory.path(), masked_small_options()).unwrap();
    let kept_bytes = u64::try_from(dhat::HeapStats::get().curr_bytes).unwrap();
    let resident_bytes = u64::try_from(store.resident_bytes()).unwrap();
    drop(store);
    drop(profiler);

    eprintln!("opening kept {kept_bytes} bytes; the engine reports {resident_bytes} resident");
    assert!(
        resident_bytes <= kept_bytes,
        "{resident_bytes} > {kept_bytes}"
    );
    assert!(
        kept_bytes - resident_bytes < kept_bytes / UNREPORTED_SHARE_DIVISOR,
        "{resident_bytes} of {kept_bytes}"
    );
}

/// Scripts the census tests count, each unique: a set's census holds a key per coin.
const CENSUS_SCRIPT_COUNT: u32 = 1 << 20;
/// Keys a spilling census of these tests holds in memory: a sixteenth of the scripts.
const CENSUS_CHUNK_KEYS: usize = 1 << 16;
/// The share of the in-memory census's peak a spilling census may reach, at most: a
/// quarter. Its chunk is a sixteenth; its merge reads a buffer per run.
const SPILLING_PEAK_DIVISOR: usize = 4;

/// The peak heap of counting `CENSUS_SCRIPT_COUNT` unique scripts with `census`, then
/// ranking them.
fn census_peak_bytes(census: ScriptCensus, spills: bool) -> usize {
    let profiler = dhat::Profiler::builder().testing().build();
    let mut census = census;
    for number in 0..CENSUS_SCRIPT_COUNT {
        let mut script = vec![0x00, 0x14];
        script.extend_from_slice(&number.to_le_bytes());
        script.extend_from_slice(&[0xee; 16]);
        census.add(&script);
    }
    let ranking = if spills {
        census.into_ranking_from_runs().unwrap()
    } else {
        census.into_ranking()
    };
    drop(ranking);
    let peak_bytes = dhat::HeapStats::get().max_bytes;
    drop(profiler);
    peak_bytes
}

/// A census that spills holds a chunk of keys, not a key per coin.
#[test]
fn derived_a_spilling_census_holds_a_chunk_of_keys_not_one_per_coin() {
    let _exclusive = exclusive_heap();
    let directory = TestDirectory::new("table-memory-census");

    let in_memory_peak = census_peak_bytes(ScriptCensus::default(), false);
    let spilling_peak = census_peak_bytes(
        ScriptCensus::spilling_into(directory.path(), CENSUS_CHUNK_KEYS),
        true,
    );

    eprintln!(
        "census of {CENSUS_SCRIPT_COUNT} scripts: {in_memory_peak} bytes in memory, {spilling_peak} spilling"
    );
    assert!(
        spilling_peak < in_memory_peak / SPILLING_PEAK_DIVISOR,
        "{spilling_peak} spilling against {in_memory_peak} in memory"
    );
}

/// The share of its table file a load's start may hold while writing it, at most: half.
/// A writer that encoded the table whole, then copied it behind the magic, held the file
/// twice.
const TABLE_WRITE_TRANSIENT_DIVISOR: u64 = 2;

/// A load writes its table file a chunk at a time: the writer never holds the table's encoding
/// whole.
#[test]
fn derived_a_load_writes_its_table_file_without_encoding_it_whole() {
    let _exclusive = exclusive_heap();
    let directory = TestDirectory::new("table-memory-load-start");
    let base = BlockTag {
        height: BASE_HEIGHT,
        block_hash: [0xba; 32],
    };
    let built_table = table_of(ENGINE_TABLE_ENTRY_COUNT);

    let profiler = dhat::Profiler::builder().testing().build();
    let table = built_table.clone();
    let before_start_bytes = dhat::HeapStats::get().curr_bytes;
    let load = BulkLoad::create(directory.path(), table, base, masked_small_options()).unwrap();
    let peak_bytes = dhat::HeapStats::get().max_bytes;
    drop(load);
    drop(profiler);

    let file_bytes = table_file_bytes(directory.path());
    let start_transient_bytes = u64::try_from(peak_bytes - before_start_bytes).unwrap();
    eprintln!(
        "table file {file_bytes} bytes; the load's start held {start_transient_bytes} bytes beyond its table"
    );
    assert!(
        start_transient_bytes < file_bytes / TABLE_WRITE_TRANSIENT_DIVISOR,
        "the load's start held {start_transient_bytes} bytes beyond its table, for a table file of {file_bytes}"
    );
}

/// The share of its table a load's end may hold beyond the heap it had before, at most:
/// half. An end that opened the engine while the load still held its table took a second
/// one, all of it.
const LOAD_END_TRANSIENT_DIVISOR: usize = 2;

/// A load hands its store over without holding two tables: it lets its own go (with its segments'
/// directories and filters, and its young zone) before the opening reads the table back from its
/// file.
#[test]
fn derived_a_load_hands_its_engine_over_without_holding_two_tables() {
    let _exclusive = exclusive_heap();
    let directory = TestDirectory::new("table-memory-load-end");
    let generator = ChainGenerator::new(ENGINE_SEED, ENGINE_COIN_COUNT);
    let base = BlockTag {
        height: BASE_HEIGHT,
        block_hash: [0xba; 32],
    };
    let built_table = table_of(ENGINE_TABLE_ENTRY_COUNT);

    let profiler = dhat::Profiler::builder().testing().build();
    // A clone allocates each part at its length: the load starts at its table's heap.
    let table = built_table.clone();
    let table_heap_bytes = dhat::HeapStats::get().curr_bytes;
    let mut load = BulkLoad::create(directory.path(), table, base, masked_small_options()).unwrap();
    for (outpoint, coin) in generator.initial_coins() {
        load.push(outpoint, coin).unwrap();
    }
    let before_end_bytes = dhat::HeapStats::get().curr_bytes;
    let (store, _report) = load.finish().unwrap();
    let peak_bytes = dhat::HeapStats::get().max_bytes;
    drop(store);
    drop(profiler);

    let end_transient_bytes = peak_bytes - before_end_bytes;
    eprintln!(
        "table of {table_heap_bytes} bytes; the load held {before_end_bytes} before its end, \
         {end_transient_bytes} more at the end's peak"
    );
    assert!(
        end_transient_bytes < table_heap_bytes / LOAD_END_TRANSIENT_DIVISOR,
        "the load's end held {end_transient_bytes} bytes beyond its {before_end_bytes}, for a table of {table_heap_bytes}"
    );
}

/// Scripts the ranking test shares, each offered twice: every one is worth sharing.
const RANKED_SCRIPT_COUNT: u32 = 1 << 18;
/// Keys the ranking test's census holds in memory: an eighth of a pass's.
const RANKING_CENSUS_CHUNK_KEYS: usize = 1 << 15;
/// The peak of a ranking, in tables of what it builds, at most: three, the ranks, the
/// entries at their places and the census's sorted keys, nothing held twice. Scripts held
/// apart, then copied into a table grown beside the ranks, took more.
const RANKING_PEAK_TABLES: usize = 3;

/// The P2WPKH script of ranked script `number`.
fn ranked_script(number: u32) -> Vec<u8> {
    let mut script = vec![0x00, 0x14];
    script.extend_from_slice(&number.to_le_bytes());
    script.extend_from_slice(&[0x5c; 16]);
    script
}

/// A ranking writes each shared script at its place in the table: the key gives its size, so every
/// entry's place is known before the second pass, and no script is held twice.
#[test]
fn derived_a_ranking_writes_each_shared_script_at_its_place() {
    let _exclusive = exclusive_heap();
    let directory = TestDirectory::new("table-memory-ranking");

    let profiler = dhat::Profiler::builder().testing().build();
    let mut census = ScriptCensus::spilling_into(directory.path(), RANKING_CENSUS_CHUNK_KEYS);
    for _pass in 0..2 {
        for number in 0..RANKED_SCRIPT_COUNT {
            census.add(&ranked_script(number));
        }
    }
    let mut ranking = census.into_ranking_from_runs().unwrap();
    for _pass in 0..2 {
        for number in 0..RANKED_SCRIPT_COUNT {
            ranking.offer(&ranked_script(number));
        }
    }
    let table = ranking.into_table().unwrap();
    let peak_bytes = dhat::HeapStats::get().max_bytes;
    let table_heap_bytes = table.heap_bytes();
    let entry_count = table.len();
    drop(table);
    drop(profiler);

    eprintln!(
        "ranking of {entry_count} shared scripts: table of {table_heap_bytes} bytes, peak {peak_bytes}"
    );
    assert_eq!(entry_count, usize::try_from(RANKED_SCRIPT_COUNT).unwrap());
    assert!(
        peak_bytes < RANKING_PEAK_TABLES * table_heap_bytes,
        "the ranking peaked at {peak_bytes} bytes for a table of {table_heap_bytes}"
    );
}
