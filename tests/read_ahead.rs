// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Coins read ahead: a page read ahead that nothing needs must not stop a block, a page is read
//! once whatever it holds, and the block whose turn has come goes before those that wait.

mod support;

use std::path::PathBuf;
use std::sync::Arc;

use bitcoin2050_utxo_store::{
    ApplyError, BlockTag, BulkLoad, Coin, FileObfuscation, MaintenanceMode, OutPoint, PageStore,
    PageStoreOptions, RunCounts, RunSource, ScriptCensus, YoungZonePolicy,
};
use support::{BASE_HEIGHT, TestDirectory};

const COINS: u32 = 6_000;
/// Old enough for its coins to be loaded into the pages, not into memory.
const OLD_HEIGHT: u32 = 1;
const DELETED_COINS: usize = 100;
/// Blocks announced before the one whose turn comes first, and the coins of each.
const WAITING_BLOCKS: usize = 60;
const COINS_PER_WAITING_BLOCK: usize = 100;
/// Turns tried until one counts and is served first.
const MOST_TURNS: usize = 50;
/// The bytes written over the start of a segment: inside its first page.
const DAMAGE: [u8; 64] = [0xa5; 64];
const DAMAGE_OFFSET_BYTES: u64 = 200;
/// How the engine refuses that page; the two sums follow.
const DAMAGED_PAGE_REFUSAL: &str =
    "page at byte 0 of segment 2 cannot be read: damaged page: checksum";

fn outpoint(number: u32) -> OutPoint {
    let mut txid = [0x3c; 32];
    txid[..4].copy_from_slice(&number.to_be_bytes());
    OutPoint {
        txid,
        output_index: 0,
    }
}

fn coin(number: u32) -> Coin {
    Coin {
        height: OLD_HEIGHT,
        is_coinbase: false,
        amount_sats: u64::from(number),
        script_pubkey: vec![0x51].into(),
    }
}

/// A write of the cache in front of the engine: coins it creates, coins it deletes.
#[derive(Default)]
struct Change {
    created: Vec<(OutPoint, Coin)>,
    deleted: Vec<OutPoint>,
}

impl RunSource for Change {
    fn for_each_coin<'source>(
        &'source self,
        visit: &mut dyn FnMut(&'source OutPoint, &'source Coin),
    ) {
        for (created_outpoint, created_coin) in &self.created {
            visit(created_outpoint, created_coin);
        }
    }

    fn for_each_deletion<'source>(&'source self, visit: &mut dyn FnMut(&'source OutPoint)) {
        for deleted_outpoint in &self.deleted {
            visit(deleted_outpoint);
        }
    }

    fn counts(&self) -> RunCounts {
        RunCounts {
            coins: u64::try_from(self.created.len()).unwrap(),
            deletions: u64::try_from(self.deleted.len()).unwrap(),
        }
    }
}

fn options(read_ahead_threads: usize) -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        maintenance: MaintenanceMode::Lockstep,
        file_obfuscation: FileObfuscation::Clear,
        read_ahead_threads,
        ..PageStoreOptions::default()
    }
}

fn tag(height: u32) -> BlockTag {
    BlockTag {
        height,
        block_hash: [7; 32],
    }
}

/// An engine whose segments hold `COINS` coins, in the order of their numbers.
fn loaded_engine(directory: &TestDirectory, read_ahead_threads: usize) -> PageStore {
    let options = options(read_ahead_threads);
    let table = ScriptCensus::default().into_ranking().into_table().unwrap();
    let path = directory.path();
    let mut load = BulkLoad::create(path, table, tag(BASE_HEIGHT), options.clone()).unwrap();
    for number in 0..COINS {
        load.push(outpoint(number), coin(number)).unwrap();
    }
    drop(load.finish().unwrap());
    PageStore::open(path, options).unwrap().0
}

/// The one segment of `directory`.
fn segment_path(directory: &TestDirectory) -> PathBuf {
    let mut largest: Option<(u64, PathBuf)> = None;
    for entry in std::fs::read_dir(directory.path()).unwrap() {
        let entry = entry.unwrap();
        let size_bytes = entry.metadata().unwrap().len();
        if largest.as_ref().is_none_or(|(most, _)| size_bytes > *most) {
            largest = Some((size_bytes, entry.path()));
        }
    }
    largest.unwrap().1
}

fn damage_the_first_page(directory: &TestDirectory) {
    support::overwrite_at(&segment_path(directory), &DAMAGE, DAMAGE_OFFSET_BYTES);
}

/// The bytes of pages `read` reads to look coins up.
fn lookup_bytes_of(store: &mut PageStore, read: impl FnOnce(&mut PageStore)) -> u64 {
    let before = store.read_bytes().lookup_bytes;
    read(store);
    store.read_bytes().lookup_bytes - before
}

/// A coin asked ahead and no longer wanted, on a page that cannot be read: the coins wanted,
/// on other pages, are given, as they are when nothing was read ahead.
#[test]
fn breaking_a_damaged_page_read_ahead_for_nothing_stops_no_block() {
    let directory = TestDirectory::new("ahead-damaged");
    let mut store = loaded_engine(&directory, 2);
    let on_the_first_page = outpoint(0);
    let on_the_last_page = outpoint(COINS - 1);
    damage_the_first_page(&directory);
    let wanted = [on_the_last_page];
    let alone = store.coins_read_together(&wanted);

    let ahead = store.read_ahead(vec![on_the_first_page, on_the_last_page]);
    let after = store.coins_read_together_after(&wanted, ahead);

    let refused = store.coins_read_together(&[on_the_first_page]);
    let Err(ApplyError::Storage { description }) = refused else {
        panic!("the damaged page was read: {refused:?}");
    };
    assert!(
        description.starts_with(DAMAGED_PAGE_REFUSAL),
        "{description}"
    );
    assert_eq!(alone, Ok(vec![Some(coin(COINS - 1))]));
    assert_eq!(after, alone);
}

/// The coins one run deletes, all on one page of its deletions: looking them all up reads
/// that page once, as it reads each page of coins once.
#[test]
fn derived_a_page_of_deletions_is_read_once_for_all_its_coins() {
    let directory = TestDirectory::new("ahead-deletions");
    let mut store = loaded_engine(&directory, 1);
    let deleted: Vec<OutPoint> = (0..COINS).map(outpoint).take(DELETED_COINS).collect();
    let bytes_before_the_run = lookup_bytes_of(&mut store, |store| {
        store.coins_read_together(&deleted).unwrap();
    });
    let change = Change {
        created: Vec::new(),
        deleted: deleted.clone(),
    };
    store
        .write_run_at(Arc::new(change), tag(BASE_HEIGHT + 1))
        .unwrap();
    let run_bytes = store.disk_usage().run_bytes;

    let mut found = Vec::new();
    let bytes_after_the_run = lookup_bytes_of(&mut store, |store| {
        found = store.coins_read_together(&deleted).unwrap();
    });

    assert_eq!(found, vec![None; DELETED_COINS]);
    let deletion_bytes = bytes_after_the_run.saturating_sub(bytes_before_the_run);
    assert!(
        deletion_bytes <= run_bytes,
        "{deletion_bytes} bytes read of a run of {run_bytes}"
    );
}

/// What the reading thread did around the turn of a block announced after all the others.
struct TurnAmongOthers {
    /// Bytes read for the others while they were still being announced.
    before_its_turn: u64,
    /// Bytes read from its turn to its answer.
    until_its_answer: u64,
}

/// Announces every block of `others`, then one coin whose turn comes at once.
fn turn_among(others: &[Vec<OutPoint>], store: &mut PageStore) -> TurnAmongOthers {
    let its_coin = [outpoint(COINS / 2)];
    let mut waiting = Vec::with_capacity(others.len());
    let before_its_turn = lookup_bytes_of(store, |store| {
        for block in others {
            waiting.push(store.read_ahead(block.clone()));
        }
    });
    let until_its_answer = lookup_bytes_of(store, |store| {
        let its_reading = store.read_ahead(its_coin.to_vec());
        let found = store.coins_read_together_after(&its_coin, its_reading);
        assert_eq!(found, Ok(vec![Some(coin(COINS / 2))]));
    });
    // The others are read to their end: nothing of them is left for the next turn.
    for (block, reading) in others.iter().zip(waiting) {
        store.coins_read_together_after(block, reading).unwrap();
    }
    TurnAmongOthers {
        before_its_turn,
        until_its_answer,
    }
}

/// The block whose turn has come, announced after many others, is served before those whose
/// reads have not started: its thread waits, theirs do not.
///
/// The reading thread may be faster than the announcements, or this one be stopped for a while: a
/// turn counts when three quarters of the others were still to read. Served in the order of the
/// announcements, the block would then wait for all of them, every time.
#[test]
fn inverse_the_block_whose_turn_has_come_goes_before_those_announced_earlier() {
    let directory = TestDirectory::new("ahead-turn");
    let mut store = loaded_engine(&directory, 1);
    let every_outpoint: Vec<OutPoint> = (0..COINS).map(outpoint).collect();
    let mut others = Vec::with_capacity(WAITING_BLOCKS);
    for block in every_outpoint.chunks(COINS_PER_WAITING_BLOCK) {
        others.push(block.to_vec());
    }
    let bytes_of_the_others = lookup_bytes_of(&mut store, |store| {
        for block in &others {
            store.coins_read_together(block).unwrap();
        }
    });

    let mut waits_in_bytes = Vec::new();
    for _ in 0..MOST_TURNS {
        let turn = turn_among(&others, &mut store);
        if turn.before_its_turn >= bytes_of_the_others / 4 {
            continue;
        }
        waits_in_bytes.push(turn.until_its_answer);
        if turn.until_its_answer < bytes_of_the_others / 2 {
            break;
        }
    }

    let shortest_wait = waits_in_bytes.iter().min();
    assert_eq!(others.len(), WAITING_BLOCKS);
    assert!(
        shortest_wait.is_some_and(|wait| *wait < bytes_of_the_others / 2),
        "{waits_in_bytes:?} bytes read before its answers, {bytes_of_the_others} for all the others"
    );
}
