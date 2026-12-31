// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The store against the reference, on chains generated from a seed: same spent coins, same errors,
//! same set, through checkpoints, merges and reopenings.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use bitcoin2050_utxo_store::error::{ContentKind, RecordError};
use bitcoin2050_utxo_store::test_support::{
    FaultPlan, MAX_MANIFEST_FILE_BYTES, PageDirectory, StoredCoin, WriteStep, decode_manifest,
    decode_segment_tail, encode_coin_page, encode_manifest, encode_segment_tail, seal_record,
};
use bitcoin2050_utxo_store::{
    ApplyError, BlockChanges, BlockTag, Coin, CoinCreation, CreationRule, Durability, EngineError,
    OutPoint, PageStore, PageStoreOptions, SpentCoins, TransactionChanges, UndoOutOfTurn,
    UtxoStore,
};
use support::{
    BASE_HEIGHT, ChainGenerator, ENGINE_SEED, TestDirectory, as_list, directory_bytes, load_engine,
    small_options, walk,
};

const INITIAL_COINS: usize = 1_500;
/// The extension of a segment's file.
const SEGMENT_FILE_EXTENSION: &str = "segment";
/// A byte inside the first page of a segment's file, past its record's header.
const FIRST_PAGE_BYTE_OFFSET: usize = 40;
/// The bit flipped there.
const DAMAGED_BIT: u8 = 0x01;
const BLOCKS: usize = 40;

fn engine_and_chain(
    label: &str,
    options: PageStoreOptions,
) -> (TestDirectory, PageStore, ChainGenerator) {
    let directory = TestDirectory::new(label);
    let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let store = load_engine(directory.path(), &generator, options);
    (directory, store, generator)
}

/// Flips one bit of the first page of one segment of the engine in `directory`.
fn damage_first_page_of_a_segment(directory: &std::path::Path) {
    let segment_path = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == SEGMENT_FILE_EXTENSION)
        })
        .unwrap();
    let mut bytes = std::fs::read(&segment_path).unwrap();
    bytes[FIRST_PAGE_BYTE_OFFSET] ^= DAMAGED_BIT;
    std::fs::write(&segment_path, bytes).unwrap();
}

fn tag(height: u32) -> BlockTag {
    BlockTag {
        height,
        block_hash: [0; 32],
    }
}

#[test]
fn passing_bulk_load_then_walk_gives_back_every_coin_in_key_order() {
    let (_directory, store, generator) = engine_and_chain("load", small_options());
    assert_eq!(walk(&store), generator.initial_coins());
    assert_eq!(store.coin_count(), generator.reference.coin_count());
    for (outpoint, coin) in generator.initial_coins() {
        assert_eq!(store.coin(&outpoint).unwrap(), Some(coin));
    }
    let counts = store.layer_counts();
    assert!(
        counts.young_coins > 0,
        "the youngest coins load into the young zone"
    );
    assert!(
        counts.segments > 1,
        "the set is split into several segments"
    );
}

#[test]
fn passing_generated_chain_matches_the_reference_engine_block_by_block() {
    let (_directory, mut store, mut generator) = engine_and_chain("chain", small_options());
    for _ in 0..BLOCKS {
        let (changes, block_tag, reference_spent) = generator.next_block();
        let spent = store.apply_block_at(&changes, block_tag).unwrap();
        assert_eq!(spent, reference_spent);
        assert_eq!(store.coin_count(), generator.reference.coin_count());
    }
    assert!(store.statistics().checkpoints >= 5, "checkpoints ran");
    assert!(store.statistics().segments_merged > 0, "merges ran");
    assert_eq!(walk(&store), as_list(&generator.sorted_set));
}

#[test]
fn breaking_missing_coin_is_refused_and_the_state_is_unchanged() {
    let (_directory, mut store, _generator) = engine_and_chain("missing", small_options());
    let before = walk(&store);
    let commit_before = store.last_commit();
    let absent = OutPoint {
        txid: [0xee; 32],
        output_index: 3,
    };
    let changes = BlockChanges {
        transactions: vec![
            TransactionChanges::default(),
            TransactionChanges {
                spent: vec![absent],
                created: Vec::new(),
            },
        ],
    };
    assert_eq!(
        store.apply_block_at(&changes, tag(BASE_HEIGHT + 1)),
        Err(ApplyError::MissingCoin {
            outpoint: absent,
            transaction_position: 1
        })
    );
    assert_eq!(walk(&store), before);
    assert_eq!(store.last_commit(), commit_before);
}

#[test]
fn breaking_duplicate_of_a_cold_coin_is_refused() {
    let (_directory, mut store, generator) = engine_and_chain("duplicate", small_options());
    let young_coins = store.layer_counts().young_coins;
    let cold_coin = generator
        .initial_coins()
        .into_iter()
        .find(|(_, coin)| coin.height + small_options().young_age_blocks <= BASE_HEIGHT)
        .unwrap();
    let changes = BlockChanges {
        transactions: vec![TransactionChanges {
            spent: Vec::new(),
            created: vec![CoinCreation {
                outpoint: cold_coin.0,
                coin: cold_coin.1,
                rule: CreationRule::MustBeNew,
            }],
        }],
    };
    assert_eq!(
        store.apply_block_at(&changes, tag(BASE_HEIGHT + 1)),
        Err(ApplyError::DuplicateCoin {
            outpoint: cold_coin.0,
            transaction_position: 0
        })
    );
    assert_eq!(store.layer_counts().young_coins, young_coins);
}

/// A coin of the first set that the segments hold.
fn coin_of_the_segments(generator: &ChainGenerator) -> (OutPoint, Coin) {
    generator
        .initial_coins()
        .into_iter()
        .find(|(_, coin)| coin.height + small_options().young_age_blocks <= BASE_HEIGHT)
        .unwrap()
}

fn block_spending(outpoint: OutPoint) -> BlockChanges {
    BlockChanges {
        transactions: vec![TransactionChanges {
            spent: vec![outpoint],
            created: Vec::new(),
        }],
    }
}

/// The segments keep a spent coin until they are merged: only its tombstone says that it is gone, to the
/// next transaction as to the next block.
#[test]
fn breaking_a_coin_of_the_segments_spent_twice_is_missing() {
    let (_directory, mut store, generator) = engine_and_chain("spent-twice", small_options());
    let (outpoint, _) = coin_of_the_segments(&generator);
    let once = block_spending(outpoint);
    let twice = BlockChanges {
        transactions: [&once.transactions[..], &once.transactions].concat(),
    };
    let missing_at = |transaction_position| {
        Err(ApplyError::MissingCoin {
            outpoint,
            transaction_position,
        })
    };
    let next = tag(BASE_HEIGHT + 1);
    assert_eq!(store.apply_block_at(&twice, next), missing_at(1));
    store.apply_block_at(&once, next).unwrap();
    assert_eq!(
        store.apply_block_at(&once, tag(BASE_HEIGHT + 2)),
        missing_at(0)
    );
    assert_eq!(store.coin(&outpoint).unwrap(), None);
}

/// Nobody spent this coin: given back all the same, it would be there twice.
#[test]
fn breaking_an_undo_that_gives_back_a_coin_the_segments_still_hold_is_refused() {
    let (_directory, mut store, generator) = engine_and_chain("given-back", small_options());
    let before = walk(&store);
    let last = store.last_commit().tag;
    let (outpoint, coin) = coin_of_the_segments(&generator);
    let spent = SpentCoins {
        spent: vec![(outpoint, coin)],
        ..SpentCoins::default()
    };
    assert_eq!(
        store.undo_block_at(
            &block_spending(outpoint),
            &spent,
            last,
            tag(BASE_HEIGHT - 1)
        ),
        Err(ApplyError::UndoMismatch { outpoint })
    );
    assert_eq!(walk(&store), before);
}

#[test]
fn breaking_undo_that_does_not_match_is_refused() {
    let (_directory, mut store, mut generator) = engine_and_chain("undo-mismatch", small_options());
    let (changes, block_tag, mut spent) = generator.next_block();
    store.apply_block_at(&changes, block_tag).unwrap();
    let before = walk(&store);
    let (outpoint, coin) = spent.spent.last_mut().unwrap();
    let mismatched = *outpoint;
    *outpoint = OutPoint {
        txid: [0x77; 32],
        output_index: 0,
    };
    coin.amount_sats += 1;
    assert_eq!(
        store.undo_block_at(&changes, &spent, block_tag, tag(BASE_HEIGHT)),
        Err(ApplyError::UndoMismatch {
            outpoint: mismatched
        })
    );
    assert_eq!(walk(&store), before);
}

/// Three blocks that share no coin. Undone before the last one, the second would leave a set that never was, and no coin would tell.
#[test]
fn breaking_only_the_last_block_is_undone() {
    let (_directory, mut store, _) = engine_and_chain("undo-order", small_options());
    let mut applied = Vec::new();
    for height in BASE_HEIGHT + 1..=BASE_HEIGHT + 3 {
        let outpoint = OutPoint {
            txid: [0x66; 32],
            output_index: height,
        };
        let coin = Coin {
            height,
            is_coinbase: false,
            amount_sats: 1,
            script_pubkey: vec![0x51].into(),
        };
        let creation = CoinCreation {
            outpoint,
            coin,
            rule: CreationRule::MustBeNew,
        };
        let changes = BlockChanges {
            transactions: vec![TransactionChanges {
                spent: Vec::new(),
                created: vec![creation],
            }],
        };
        let spent = store.apply_block_at(&changes, tag(height)).unwrap();
        applied.push((changes, spent));
    }
    let before = walk(&store);
    let last = tag(BASE_HEIGHT + 3);

    let (second, spent_by_the_second) = &applied[1];
    let asked = tag(BASE_HEIGHT + 2);
    let refused = store.undo_block_at(second, spent_by_the_second, asked, tag(BASE_HEIGHT + 1));
    let blocks = UndoOutOfTurn { asked, last };
    assert_eq!(refused, Err(ApplyError::NotTheLastBlock(Box::new(blocks))));
    assert_eq!((walk(&store), store.last_commit().tag), (before, last));

    for (height, (changes, spent)) in (BASE_HEIGHT + 1..=BASE_HEIGHT + 3)
        .rev()
        .zip(applied.iter().rev())
    {
        store
            .undo_block_at(changes, spent, tag(height), tag(height - 1))
            .unwrap();
    }
    assert_eq!(store.last_commit().tag, tag(BASE_HEIGHT));
}

#[test]
fn breaking_opening_a_directory_without_manifest_is_refused() {
    let directory = TestDirectory::new("no-manifest");
    std::fs::create_dir_all(directory.path()).unwrap();
    let opened = PageStore::open(directory.path(), small_options());
    assert_eq!(
        opened.err(),
        Some(EngineError::NoManifest {
            path: directory.path().to_path_buf()
        })
    );
}

#[test]
fn breaking_a_manifest_file_above_its_bound_is_not_read() {
    let (directory, store, _generator) = engine_and_chain("huge-manifest", small_options());
    drop(store);
    let manifest_path = directory.path().join("MANIFEST");
    let oversized_bytes = MAX_MANIFEST_FILE_BYTES + 1;
    // A sparse file: the bound is checked on the size, before anything is read.
    std::fs::File::options()
        .write(true)
        .open(&manifest_path)
        .unwrap()
        .set_len(oversized_bytes)
        .unwrap();
    assert_eq!(
        PageStore::open(directory.path(), small_options()).err(),
        Some(EngineError::FileAboveBound {
            path: manifest_path,
            size_bytes: oversized_bytes,
            bound_bytes: MAX_MANIFEST_FILE_BYTES
        })
    );
}

/// A segment file whose page holds its coins out of order, checksums right: refused at opening, not
/// trusted until a merge stumbles on it.
#[test]
fn breaking_a_page_whose_coins_are_out_of_order_is_refused_at_opening() {
    let (directory, store, _generator) = engine_and_chain("unordered-page", small_options());
    drop(store);
    let manifest_path = directory.path().join("MANIFEST");
    let mut manifest = decode_manifest(&std::fs::read(&manifest_path).unwrap()).unwrap();
    let first = &mut manifest.segments[0];
    let coins: Vec<StoredCoin> = [2_u8, 1]
        .iter()
        .map(|seed| {
            let mut txid = [0_u8; 32];
            txid[31] = *seed;
            StoredCoin {
                outpoint: OutPoint {
                    txid,
                    output_index: 0,
                },
                coin: Coin {
                    height: 1,
                    is_coinbase: false,
                    amount_sats: 1,
                    script_pubkey: vec![0x51].into(),
                },
            }
        })
        .collect();
    let page = encode_coin_page(&coins).unwrap();
    let record = seal_record(ContentKind::CoinPage, &page).unwrap();
    let mut page_directory = PageDirectory::default();
    page_directory.push_page(&[], u64::try_from(record.len()).unwrap());
    let mut segment_file = record;
    segment_file.extend_from_slice(&encode_segment_tail(&page_directory));
    first.file_size_bytes = u64::try_from(segment_file.len()).unwrap();
    let number = first.number;
    std::fs::write(
        directory.path().join(format!("{:016x}.segment", number.0)),
        &segment_file,
    )
    .unwrap();
    std::fs::write(&manifest_path, encode_manifest(&manifest)).unwrap();
    assert_eq!(
        PageStore::open(directory.path(), small_options()).err(),
        Some(EngineError::PageOutOfOrder {
            number,
            page_position: 0
        })
    );
}

/// A manifest that names the last file number: the next checkpoint stops the engine
/// instead of wrapping the numbers around.
#[test]
fn breaking_the_last_file_number_stops_the_engine_instead_of_wrapping() {
    let (directory, store, mut generator) = engine_and_chain("last-number", small_options());
    drop(store);
    let manifest_path = directory.path().join("MANIFEST");
    let mut manifest = decode_manifest(&std::fs::read(&manifest_path).unwrap()).unwrap();
    manifest.next_file_number = u64::MAX;
    std::fs::write(&manifest_path, encode_manifest(&manifest)).unwrap();
    let (mut reopened, _) = PageStore::open(directory.path(), small_options()).unwrap();
    for _ in 0..small_options().checkpoint_interval_units {
        let (changes, block_tag, _) = generator.next_block();
        reopened.apply_block_at(&changes, block_tag).unwrap();
    }
    let (changes, block_tag, _) = generator.next_block();
    assert_eq!(
        reopened.apply_block_at(&changes, block_tag),
        Err(ApplyError::Storage {
            description: EngineError::Stopped {
                first_failure: EngineError::FileNumbersExhausted.to_string()
            }
            .to_string()
        })
    );
}

#[test]
fn breaking_a_second_opening_of_the_same_engine_is_refused() {
    let (directory, store, _generator) = engine_and_chain("locked", small_options());
    let second = PageStore::open(directory.path(), small_options());
    assert_eq!(
        second.err(),
        Some(EngineError::DirectoryLocked {
            path: directory.path().to_path_buf()
        })
    );
    drop(store);
    assert!(PageStore::open(directory.path(), small_options()).is_ok());
}

#[test]
fn breaking_a_damaged_page_is_refused_at_opening_with_its_checksum() {
    let (directory, store, _generator) = engine_and_chain("damaged", small_options());
    drop(store);
    damage_first_page_of_a_segment(directory.path());
    let opened = PageStore::open(directory.path(), small_options());
    assert!(
        matches!(
            opened,
            Err(EngineError::PageRecord {
                page_position: 0,
                error: RecordError::ChecksumMismatch { .. },
                ..
            })
        ),
        "{opened:?}",
        opened = opened.err()
    );
}

#[test]
fn breaking_after_a_storage_failure_the_engine_refuses_every_call() {
    let mut options = small_options();
    options.faults = FaultPlan::stop_before(WriteStep::JournalAppend, 2);
    let (_directory, mut store, mut generator) = engine_and_chain("stopped", options);
    let (first, first_tag, _) = generator.next_block();
    store.apply_block_at(&first, first_tag).unwrap();
    let (second, second_tag, _) = generator.next_block();
    let failed = store.apply_block_at(&second, second_tag);
    let expected_description = EngineError::InjectedFault {
        step: WriteStep::JournalAppend,
    }
    .to_string();
    assert_eq!(
        failed,
        Err(ApplyError::Storage {
            description: expected_description.clone()
        })
    );
    let (third, third_tag, _) = generator.next_block();
    assert_eq!(
        store.apply_block_at(&third, third_tag),
        Err(ApplyError::Storage {
            description: EngineError::Stopped {
                first_failure: expected_description
            }
            .to_string()
        })
    );
}

#[test]
fn neutral_checkpoint_and_merge_do_not_change_the_set() {
    let mut options = small_options();
    options.checkpoint_interval_units = 1_000;
    let (_directory, mut store, mut generator) = engine_and_chain("checkpoint", options);
    for _ in 0..12 {
        let (changes, block_tag, _) = generator.next_block();
        store.apply_block_at(&changes, block_tag).unwrap();
    }
    let before = walk(&store);
    let report = store.checkpoint().unwrap();
    assert!(
        report.coins_migrated > 0 && report.tombstones_used > 0,
        "{report:?}"
    );
    assert_eq!(walk(&store), before);
    assert_eq!(store.coin_count(), before.len());
}

#[test]
fn neutral_reopening_changes_nothing() {
    let (directory, mut store, mut generator) = engine_and_chain("reopen", small_options());
    for _ in 0..10 {
        let (changes, block_tag, _) = generator.next_block();
        store.apply_block_at(&changes, block_tag).unwrap();
    }
    store.flush().unwrap();
    let before = walk(&store);
    let commit = store.last_commit();
    drop(store);
    let (reopened, report) = PageStore::open(directory.path(), small_options()).unwrap();
    assert_eq!(report.journal.dropped_tail, None);
    assert_eq!(reopened.last_commit(), commit);
    assert_eq!(walk(&reopened), before);
}

#[test]
fn neutral_durability_mode_does_not_change_the_set() {
    let mut every_unit = small_options();
    every_unit.durability = Durability::EveryUnit;
    let (_first_directory, mut synced, mut first_chain) =
        engine_and_chain("every-unit", every_unit);
    let (_second_directory, mut lazy, mut second_chain) = engine_and_chain("lazy", small_options());
    for _ in 0..15 {
        let (changes, block_tag, _) = first_chain.next_block();
        synced.apply_block_at(&changes, block_tag).unwrap();
        let (same_changes, same_tag, _) = second_chain.next_block();
        lazy.apply_block_at(&same_changes, same_tag).unwrap();
    }
    assert_eq!(walk(&synced), walk(&lazy));
}

#[test]
fn inverse_apply_then_undo_restores_the_set_exactly() {
    let (_directory, mut store, mut generator) = engine_and_chain("undo", small_options());
    let before = walk(&store);
    let mut applied = Vec::new();
    for _ in 0..9 {
        let (changes, block_tag, _) = generator.next_block();
        let tag_before = store.last_commit().tag;
        let spent = store.apply_block_at(&changes, block_tag).unwrap();
        applied.push((changes, spent, block_tag, tag_before));
    }
    for (changes, spent, block_tag, tag_before) in applied.iter().rev() {
        store
            .undo_block_at(changes, spent, *block_tag, *tag_before)
            .unwrap();
    }
    assert_eq!(walk(&store), before);
}

#[test]
fn inverse_walk_reloaded_into_a_new_engine_gives_the_same_set() {
    let (_directory, mut store, mut generator) = engine_and_chain("reload", small_options());
    for _ in 0..10 {
        let (changes, block_tag, _) = generator.next_block();
        store.apply_block_at(&changes, block_tag).unwrap();
    }
    let coins = walk(&store);
    let second_directory = TestDirectory::new("reloaded");
    let table = support::table_for(&coins);
    let mut load = bitcoin2050_utxo_store::BulkLoad::create(
        second_directory.path(),
        table,
        store.last_commit().tag,
        small_options(),
    )
    .unwrap();
    for (outpoint, coin) in coins.clone() {
        load.push(outpoint, coin).unwrap();
    }
    let (reloaded, _) = load.finish().unwrap();
    assert_eq!(walk(&reloaded), coins);
}

#[test]
fn derived_disk_usage_counts_every_file_of_the_directory() {
    let (directory, mut store, mut generator) = engine_and_chain("usage", small_options());
    for _ in 0..11 {
        let (changes, block_tag, _) = generator.next_block();
        store.apply_block_at(&changes, block_tag).unwrap();
    }
    assert_eq!(
        store.disk_usage().total_bytes(),
        directory_bytes(directory.path())
    );
}

/// What a segment holds besides its coins: the directory of its pages and its footer.
#[test]
fn derived_the_directories_take_what_follows_the_pages_of_each_segment() {
    let (directory, store, _generator) = engine_and_chain("directories", small_options());
    let mut directory_bytes = 0;
    let segments = support::files_with_extension(directory.path(), SEGMENT_FILE_EXTENSION);
    assert!(segments.len() > 1);
    for path in segments {
        let bytes = std::fs::read(&path).unwrap();
        let file_bytes = u64::try_from(bytes.len()).unwrap();
        let pages = decode_segment_tail(&bytes, file_bytes).unwrap();
        directory_bytes += file_bytes - pages.records_end_bytes();
    }
    assert_eq!(store.disk_usage().directory_bytes, directory_bytes);
}

/// The name and the size of each file of `directory`.
fn files_in(directory: &std::path::Path) -> std::collections::BTreeMap<String, u64> {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            (name, entry.metadata().unwrap().len())
        })
        .collect()
}

/// What a round says it wrote and deleted is what the directory shows: new segments, and the base that the
/// manifest names.
#[test]
fn derived_the_report_of_a_round_is_what_its_directory_shows() {
    let options = PageStoreOptions {
        checkpoint_interval_units: u64::MAX,
        ..small_options()
    };
    let (directory, mut store, mut generator) = engine_and_chain("round-report", options);
    for _ in 0..4 {
        let (changes, block_tag, _) = generator.next_block();
        store.apply_block_at(&changes, block_tag).unwrap();
    }
    let before = files_in(directory.path());
    let report = store.checkpoint().unwrap();
    let after = files_in(directory.path());

    let is_segment = |name: &String| name.ends_with(SEGMENT_FILE_EXTENSION);
    let deleted: Vec<String> = before
        .keys()
        .filter(|name| !after.contains_key(*name))
        .cloned()
        .collect();
    let mut said_deleted = report.deleted_files.clone();
    said_deleted.sort();
    assert_eq!(said_deleted, deleted);
    assert_eq!(
        report.segments_merged,
        deleted.iter().filter(|name| is_segment(name)).count()
    );

    let new_segments = after
        .iter()
        .filter(|(name, _)| is_segment(name) && !before.contains_key(*name));
    assert_eq!(report.segments_written, new_segments.clone().count());
    let segment_bytes: u64 = new_segments.map(|(_, size_bytes)| size_bytes).sum();
    let manifest = std::fs::read(directory.path().join("MANIFEST")).unwrap();
    let base_number = decode_manifest(&manifest).unwrap().journal_file_number;
    let base_bytes = after[&format!("{base_number:016x}.journal")];
    assert_eq!(report.written_bytes, segment_bytes + base_bytes);

    assert!(report.segments_merged > 0);
    assert!(report.peak_directory_bytes > after.values().sum());
    let most_outputs = report.max_outputs_of_one_merge;
    assert_eq!(report.max_segment_files_in_flight, most_outputs.max(1));
    assert_eq!(store.statistics().rounds_started, 1);
}

#[test]
fn derived_a_walk_says_how_many_coins_it_gave() {
    let (_directory, store, generator) = engine_and_chain("walk-count", small_options());
    let mut given = 0;
    let said = store.for_each_coin_in_key_order(|_outpoint, _coin| {
        given += 1;
        Ok(())
    });
    assert_eq!(said, Ok(given));
    assert_eq!(given, generator.initial_coins().len() as u64);
}

/// The only wait for the disk between two rounds is the one asked for: after every unit, or at a flush.
#[test]
fn derived_the_journal_is_synced_when_it_is_asked_for() {
    let sync_refused = Err(EngineError::InjectedFault {
        step: WriteStep::JournalSync,
    });
    for (durability, is_synced_by_a_block) in [
        (Durability::AtCheckpoints, false),
        (Durability::EveryUnit, true),
    ] {
        let directory = TestDirectory::new("journal-sync");
        let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
        drop(load_engine(directory.path(), &generator, small_options()));
        let options = PageStoreOptions {
            durability,
            faults: FaultPlan::stop_before(WriteStep::JournalSync, 1),
            ..small_options()
        };
        let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
        let (changes, block_tag, _) = generator.next_block();
        let applied = store.apply_block_at(&changes, block_tag);
        assert_eq!(applied.is_err(), is_synced_by_a_block, "{durability:?}");
        if !is_synced_by_a_block {
            assert_eq!(store.flush(), sync_refused);
        }
    }
}

#[test]
fn derived_coin_lookup_agrees_with_the_walk_for_young_cold_and_spent_coins() {
    let (_directory, mut store, mut generator) = engine_and_chain("lookup", small_options());
    let mut spent_outpoints = Vec::new();
    for _ in 0..14 {
        let (changes, block_tag, spent) = generator.next_block();
        store.apply_block_at(&changes, block_tag).unwrap();
        spent_outpoints.extend(spent.spent.into_iter().map(|(outpoint, _)| outpoint));
    }
    for (outpoint, coin) in walk(&store) {
        assert_eq!(store.coin(&outpoint).unwrap(), Some(coin));
    }
    for outpoint in spent_outpoints {
        let expected: Option<Coin> = generator.reference.coin(&outpoint).unwrap();
        assert_eq!(store.coin(&outpoint).unwrap(), expected);
    }
}

/// The store a load opened, kept open with the age it would have been opened with, acts as the same
/// store closed and opened again with that age: the same zones and the same set, block after block.
#[test]
fn derived_an_engine_kept_open_with_its_age_set_acts_as_one_opened_again() {
    let reopened_age = PageStoreOptions {
        young_age_blocks: 8,
        ..small_options()
    };
    let (reopened_directory, loaded, mut reopened_chain) =
        engine_and_chain("age-reopened", small_options());
    drop(loaded);
    let (mut reopened, _) = PageStore::open(reopened_directory.path(), reopened_age).unwrap();
    let (_kept_directory, mut kept_open, mut kept_chain) =
        engine_and_chain("age-kept-open", small_options());

    kept_open.set_young_age_blocks(8);
    for _ in 0..BLOCKS {
        let (reopened_changes, reopened_tag, _) = reopened_chain.next_block();
        reopened
            .apply_block_at(&reopened_changes, reopened_tag)
            .unwrap();
        let (kept_changes, kept_tag, _) = kept_chain.next_block();
        kept_open.apply_block_at(&kept_changes, kept_tag).unwrap();
    }

    assert_eq!(kept_open.young_age_blocks(), 8);
    assert_eq!(kept_open.layer_counts(), reopened.layer_counts());
    assert_eq!(walk(&kept_open), walk(&reopened));
}

/// The engine of `generator`'s initial set, its bulk load ending on an opening that adopts
/// what the load wrote ([`BulkLoad::finish_adopting_written`]).
fn adopted_engine_and_chain(
    label: &str,
    options: PageStoreOptions,
) -> (TestDirectory, PageStore, ChainGenerator) {
    let directory = TestDirectory::new(label);
    let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let coins = generator.initial_coins();
    let mut load = bitcoin2050_utxo_store::BulkLoad::create(
        directory.path(),
        support::table_for(&coins),
        BlockTag {
            height: BASE_HEIGHT,
            block_hash: [0xba; 32],
        },
        options,
    )
    .unwrap();
    for (outpoint, coin) in coins {
        load.push(outpoint, coin).unwrap();
    }
    let (store, _report) = load.finish_adopting_written().unwrap();
    (directory, store, generator)
}

/// A bulk load whose opening adopts what it wrote gives back every coin, as one whose opening reads
/// every page back.
#[test]
fn passing_an_adopting_load_gives_back_the_set_of_a_reading_load() {
    let (_read_directory, read_back, _) = engine_and_chain("load-read-back", small_options());
    let (_adopted_directory, adopted, generator) =
        adopted_engine_and_chain("load-adopted", small_options());

    assert_eq!(walk(&adopted), walk(&read_back));
    assert_eq!(walk(&adopted), generator.initial_coins());
    assert_eq!(adopted.layer_counts(), read_back.layer_counts());
}

/// The opening skips reading the pages back, not checking them: a page damaged after the
/// load is refused with its checksum when the walk reads it, never taken for a coin.
#[test]
fn breaking_a_page_damaged_after_an_adopting_load_is_refused_when_read() {
    let (directory, adopted, _) = adopted_engine_and_chain("load-adopted-damaged", small_options());
    damage_first_page_of_a_segment(directory.path());

    let walked = adopted.for_each_coin_in_key_order(|_outpoint, _coin| Ok(()));

    assert!(
        matches!(
            walked,
            Err(EngineError::PageRecord {
                page_position: 0,
                error: RecordError::ChecksumMismatch { .. },
                ..
            })
        ),
        "{walked:?}"
    );
}

/// A coin that cannot be read is an error, and stops nothing: the other coins are there, and a
/// block that spends none of its page is applied. A block that does spend it stops the store.
#[test]
fn neutral_a_coin_that_cannot_be_read_does_not_stop_the_store() {
    let (directory, mut store, generator) =
        adopted_engine_and_chain("unreadable-coin", small_options());
    damage_first_page_of_a_segment(directory.path());
    let coins = generator.initial_coins();
    let is_unreadable = |outpoint: &OutPoint| store.coin(outpoint).is_err();
    let unreadable = coins.iter().find(|(outpoint, _)| is_unreadable(outpoint));
    let (unreadable, _) = *unreadable.unwrap();
    let readable = coins.iter().find(|(outpoint, _)| !is_unreadable(outpoint));
    let (readable, readable_coin) = readable.unwrap();
    let refusal = store.coin(&unreadable).unwrap_err();
    assert!(refusal.to_string().contains("damaged page"), "{refusal}");

    let spending = |outpoint| BlockChanges {
        transactions: vec![TransactionChanges {
            spent: vec![outpoint],
            created: Vec::new(),
        }],
    };
    let spent_coins = store
        .apply_block_at(&spending(*readable), tag(BASE_HEIGHT + 1))
        .unwrap();
    assert_eq!(spent_coins.spent, [(*readable, readable_coin.clone())]);

    let stopping = store.apply_block_at(&spending(unreadable), tag(BASE_HEIGHT + 2));
    assert_eq!(stopping, Err(refusal));
    let after = store.apply_block_at(&BlockChanges::default(), tag(BASE_HEIGHT + 2));
    let Err(ApplyError::Storage { description }) = after else {
        panic!("a stopped store applied a block: {after:?}");
    };
    assert!(
        description.starts_with("the store stopped, open it again: "),
        "{description}"
    );
}

/// An adopting load writes the same files: closed, the engine opens again the ordinary
/// way, every page read back, to the same set.
#[test]
fn neutral_an_adopting_load_opens_again_the_ordinary_way() {
    let (directory, adopted, generator) =
        adopted_engine_and_chain("load-adopted-reopened", small_options());
    let commit = adopted.last_commit();
    drop(adopted);

    let (reopened, _) = PageStore::open(directory.path(), small_options()).unwrap();

    assert_eq!(reopened.last_commit(), commit);
    assert_eq!(walk(&reopened), generator.initial_coins());
}

/// Blocks applied then undone on an engine that adopted its load give the loaded set
/// back.
#[test]
fn inverse_apply_then_undo_on_an_adopting_load_restores_the_set() {
    let (_directory, mut adopted, mut generator) =
        adopted_engine_and_chain("load-adopted-undo", small_options());
    let before = walk(&adopted);
    let mut applied = Vec::new();
    for _ in 0..9 {
        let (changes, block_tag, _) = generator.next_block();
        let tag_before = adopted.last_commit().tag;
        let spent = adopted.apply_block_at(&changes, block_tag).unwrap();
        applied.push((changes, spent, block_tag, tag_before));
    }

    for (changes, spent, block_tag, tag_before) in applied.iter().rev() {
        adopted
            .undo_block_at(changes, spent, *block_tag, *tag_before)
            .unwrap();
    }

    assert_eq!(walk(&adopted), before);
}

/// An engine that adopted its load acts as one that read its pages back, block after
/// block, through rounds of maintenance and merges.
#[test]
fn derived_an_adopting_load_acts_as_a_reading_load_block_after_block() {
    let (_read_directory, mut read_back, mut read_chain) =
        engine_and_chain("load-read-blocks", small_options());
    let (_adopted_directory, mut adopted, mut adopted_chain) =
        adopted_engine_and_chain("load-adopted-blocks", small_options());

    for _ in 0..BLOCKS {
        let (read_changes, read_tag, _) = read_chain.next_block();
        read_back.apply_block_at(&read_changes, read_tag).unwrap();
        let (adopted_changes, adopted_tag, _) = adopted_chain.next_block();
        adopted
            .apply_block_at(&adopted_changes, adopted_tag)
            .unwrap();
    }

    assert_eq!(adopted.layer_counts(), read_back.layer_counts());
    assert_eq!(walk(&adopted), walk(&read_back));
}
