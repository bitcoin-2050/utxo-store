// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Chains generated from a seed: an initial set, then blocks that spend and create coins, applied
//! in step to the reference store, with a sorted copy of the set after each block.

#![allow(
    dead_code,
    reason = "each test file uses its own part of the shared support"
)]
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::missing_panics_doc,
    reason = "test helpers on generated data: a failure is the test failure, with its location"
)]

pub(crate) mod chain_of_runs;
pub(crate) mod killed_child;
#[path = "../../src/test_folders.rs"]
mod test_folders;

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use bitcoin2050_utxo_store::test_support::FaultPlan;
use bitcoin2050_utxo_store::{
    BlockChanges, BlockTag, BulkLoad, Coin, CoinCreation, CreationRule, DamagedJournal, Durability,
    FileObfuscation, MaintenanceMode, OutPoint, PageStore, PageStoreOptions, ReferenceStore,
    RoundStart, ScriptCensus, ScriptTable, SpentCoins, TransactionChanges, TxidFilterLayout,
    UtxoStore, YoungZonePolicy, is_unspendable,
};

/// Writes `bytes` over those of the file at `path`, from `offset_bytes`.
pub(crate) fn overwrite_at(path: &Path, bytes: &[u8], offset_bytes: u64) {
    let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(offset_bytes)).unwrap();
    file.write_all(bytes).unwrap();
}

/// The `COUNT` bytes of the file at `path` from `offset_bytes`.
pub(crate) fn bytes_at<const COUNT: usize>(path: &Path, offset_bytes: u64) -> [u8; COUNT] {
    let mut file = std::fs::File::open(path).unwrap();
    file.seek(SeekFrom::Start(offset_bytes)).unwrap();
    let mut bytes = [0; COUNT];
    file.read_exact(&mut bytes).unwrap();
    bytes
}

/// The seed of the engine's generated chains.
pub(crate) const ENGINE_SEED: u64 = 0x5eed_0010_e2e1_2026;
/// Height of the block the initial set stands after.
pub(crate) const BASE_HEIGHT: u32 = 10_000;
/// Chunks of 2 KiB: a run of a few dozen coins is written in several, as those of mainnet are in
/// chunks of 32 MiB.
pub(crate) const SMALL_RUN_CHUNK_BYTES: u64 = 2 * 1024;
/// Spans of 1 KiB: a merge reads a segment of 6 KiB in several, as the mainnet's 64 MiB
/// segments are read 4 MiB at a time.
pub(crate) const SMALL_MERGE_SPAN_BYTES: u64 = 1024;
/// Two steps of a round at once, in the stores whose maintenance goes on in the background.
const SMALL_COMPACTING_THREADS: NonZeroUsize = NonZeroUsize::new(2).unwrap();

/// A xorshift64* generator: deterministic, no dependency.
pub(crate) struct SeededRandom {
    state: u64,
}

impl SeededRandom {
    pub(crate) fn new(seed: u64) -> SeededRandom {
        SeededRandom { state: seed | 1 }
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.state ^= self.state >> 12;
        self.state ^= self.state << 25;
        self.state ^= self.state >> 27;
        self.state.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub(crate) fn below(&mut self, bound: usize) -> usize {
        let bound_u64 = u64::try_from(bound.max(1)).unwrap();
        usize::try_from(self.next_u64() % bound_u64).unwrap()
    }

    pub(crate) fn array32(&mut self) -> [u8; 32] {
        let mut array = [0_u8; 32];
        for chunk in array.chunks_mut(8) {
            chunk.copy_from_slice(&self.next_u64().to_le_bytes());
        }
        array
    }
}

/// Each segment of a store is an open file, and these tests keep many small ones, in many stores at
/// once. A terminal of macOS allows a program 256 of them unless it asks for more.
#[cfg(unix)]
fn ask_for_open_files() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    const WANTED: u64 = 4_096;
    static ASKED: std::sync::Once = std::sync::Once::new();
    ASKED.call_once(|| {
        let Rlimit { current, maximum } = getrlimit(Resource::Nofile);
        let allowed = maximum.map_or(WANTED, |maximum| maximum.min(WANTED));
        if current.is_some_and(|current| current < allowed) {
            let more = Rlimit {
                current: Some(allowed),
                maximum,
            };
            setrlimit(Resource::Nofile, more).unwrap();
        }
    });
}

/// A fresh directory, removed when dropped.
pub(crate) struct TestDirectory(PathBuf);

impl TestDirectory {
    pub(crate) fn new(label: &str) -> TestDirectory {
        static NEXT_NUMBER: AtomicUsize = AtomicUsize::new(0);
        #[cfg(unix)]
        ask_for_open_files();
        let number = NEXT_NUMBER.fetch_add(1, Ordering::Relaxed);
        let name = format!("utxo-store-engine-{label}-{}-{number}", std::process::id());
        let path = test_folders::own_folder().join(name);
        let _was_there = std::fs::remove_dir_all(&path).is_ok();
        TestDirectory(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0).is_ok();
    }
}

/// Small pages and segments, frequent checkpoints, quick migration: every mechanism of the store
/// runs on a few thousand coins. Rounds of maintenance run in lockstep: the tests that count
/// rounds, or reopen right after a block, need the same order at every run; the background mode
/// has its own tests.
pub(crate) fn small_options() -> PageStoreOptions {
    PageStoreOptions {
        page_target_bytes: 512,
        segment_target_bytes: 6 * 1024,
        young_age_blocks: 3,
        checkpoint_interval_units: 4,
        merge_cycle_checkpoints: 2,
        durability: Durability::AtCheckpoints,
        damaged_journal: DamagedJournal::Refuse,
        read_ahead_threads: 2,
        page_cache_bytes: 0,
        faults: FaultPlan::none(),
        maintenance: MaintenanceMode::Lockstep,
        txid_filter: TxidFilterLayout::Blocked,
        young_zone_policy: YoungZonePolicy::AgeInMemory,
        round_start: RoundStart::AtATenth,
        compacting_threads: SMALL_COMPACTING_THREADS,
        // The format tests read and write the files byte by byte; `obfuscation.rs`
        // and the crash tests run the same steps through a key.
        file_obfuscation: FileObfuscation::Clear,
        run_chunk_bytes: SMALL_RUN_CHUNK_BYTES,
        merge_span_bytes: SMALL_MERGE_SPAN_BYTES,
    }
}

/// A pool of scripts, some paid by many coins (address reuse), some once.
fn output_script(random: &mut SeededRandom, reused: &[Vec<u8>]) -> Vec<u8> {
    let choice = random.below(10);
    if choice < 4 {
        return reused[random.below(reused.len())].clone();
    }
    let hash = random.array32();
    match choice {
        4 => [&[0x00, 0x14][..], &hash[..20]].concat(),
        5 => [&[0x51, 0x20][..], &hash].concat(),
        6 => [&[0x76, 0xa9, 0x14][..], &hash[..20], &[0x88, 0xac]].concat(),
        7 => vec![0x6a, 0x01, hash[0]],
        8 => [&[0x52, 0x21][..], &hash, &[0x51, 0xae]].concat(),
        _ => [&[0xa9, 0x14][..], &hash[..20], &[0x87]].concat(),
    }
}

fn reused_scripts(random: &mut SeededRandom) -> Vec<Vec<u8>> {
    (0..12)
        .map(|_| {
            let hash = random.array32();
            [&[0x00, 0x14][..], &hash[..20]].concat()
        })
        .collect()
}

/// A chain: its random source, the reference engine and a sorted copy of its set.
pub(crate) struct ChainGenerator {
    random: SeededRandom,
    reused: Vec<Vec<u8>>,
    pub(crate) reference: ReferenceStore,
    pub(crate) sorted_set: BTreeMap<OutPoint, Coin>,
    live: Vec<OutPoint>,
    pub(crate) height: u32,
}

impl ChainGenerator {
    /// A generator and its initial set of `coin_count` coins or so, sorted.
    pub(crate) fn new(seed: u64, coin_count: usize) -> ChainGenerator {
        let mut random = SeededRandom::new(seed);
        let reused = reused_scripts(&mut random);
        let mut generator = ChainGenerator {
            random,
            reused,
            reference: ReferenceStore::new(),
            sorted_set: BTreeMap::new(),
            live: Vec::new(),
            height: BASE_HEIGHT,
        };
        let initial = generator.initial_block(coin_count);
        generator.apply_to_reference(&initial);
        generator
    }

    /// The initial set as one block of creations, heights spread below the base.
    fn initial_block(&mut self, coin_count: usize) -> BlockChanges {
        let mut transactions = Vec::new();
        let mut created = 0;
        while created < coin_count {
            let txid = self.random.array32();
            let height = BASE_HEIGHT - u32::try_from(self.random.below(40)).unwrap();
            let output_count = 1 + self.random.below(4);
            let mut transaction = TransactionChanges::default();
            for output_index in 0..output_count {
                let mut coin = self.new_coin(height);
                if is_unspendable(&coin.script_pubkey) {
                    coin.script_pubkey = self.reused[0].clone().into();
                }
                transaction.created.push(CoinCreation {
                    outpoint: OutPoint {
                        txid,
                        output_index: u32::try_from(output_index).unwrap(),
                    },
                    coin,
                    rule: CreationRule::MustBeNew,
                });
            }
            created += output_count;
            transactions.push(transaction);
        }
        BlockChanges { transactions }
    }

    fn new_coin(&mut self, height: u32) -> Coin {
        Coin {
            height,
            is_coinbase: self.random.below(8) == 0,
            amount_sats: self.random.next_u64() % 5_000_000_000,
            script_pubkey: output_script(&mut self.random, &self.reused).into(),
        }
    }

    /// The initial set, sorted.
    pub(crate) fn initial_coins(&self) -> Vec<(OutPoint, Coin)> {
        self.sorted_set
            .iter()
            .map(|(outpoint, coin)| (*outpoint, coin.clone()))
            .collect()
    }

    fn apply_to_reference(&mut self, changes: &BlockChanges) -> SpentCoins {
        let spent_coins = self.reference.apply_block(changes).unwrap();
        for transaction in &changes.transactions {
            for outpoint in &transaction.spent {
                self.sorted_set.remove(outpoint);
            }
            for creation in &transaction.created {
                if !is_unspendable(&creation.coin.script_pubkey) {
                    self.sorted_set
                        .insert(creation.outpoint, creation.coin.clone());
                    self.live.push(creation.outpoint);
                }
            }
        }
        assert_eq!(self.sorted_set.len(), self.reference.coin_count());
        spent_coins
    }

    fn take_live_coin(&mut self) -> Option<OutPoint> {
        while !self.live.is_empty() {
            let position = self.random.below(self.live.len());
            let outpoint = self.live.swap_remove(position);
            if self.sorted_set.contains_key(&outpoint) {
                return Some(outpoint);
            }
        }
        None
    }

    /// The next block, applied to the reference; its changes, tag, and what it spent.
    pub(crate) fn next_block(&mut self) -> (BlockChanges, BlockTag, SpentCoins) {
        self.height += 1;
        let height = self.height;
        let mut transactions = vec![self.coinbase(height)];
        let transaction_count = 2 + self.random.below(8);
        for _ in 0..transaction_count {
            transactions.push(self.spending_transaction(height, &transactions));
        }
        let changes = BlockChanges { transactions };
        let spent_coins = self.apply_to_reference(&changes);
        let tag = BlockTag {
            height,
            block_hash: self.random.array32(),
        };
        (changes, tag, spent_coins)
    }

    fn coinbase(&mut self, height: u32) -> TransactionChanges {
        let txid = self.random.array32();
        let mut coin = self.new_coin(height);
        coin.is_coinbase = true;
        TransactionChanges {
            spent: Vec::new(),
            created: vec![CoinCreation {
                outpoint: OutPoint {
                    txid,
                    output_index: 0,
                },
                coin,
                rule: CreationRule::MustBeNew,
            }],
        }
    }

    fn spending_transaction(
        &mut self,
        height: u32,
        earlier: &[TransactionChanges],
    ) -> TransactionChanges {
        let mut transaction = TransactionChanges::default();
        let input_count = 1 + self.random.below(3);
        for _ in 0..input_count {
            let same_block = self.random.below(3) == 0;
            let spent = if same_block {
                self.unspent_of_this_block(earlier, &transaction)
            } else {
                None
            };
            if let Some(outpoint) = spent.or_else(|| self.take_live_coin()) {
                transaction.spent.push(outpoint);
            }
        }
        let txid = self.random.array32();
        let output_count = 1 + self.random.below(4);
        for output_index in 0..output_count {
            transaction.created.push(CoinCreation {
                outpoint: OutPoint {
                    txid,
                    output_index: u32::try_from(output_index).unwrap(),
                },
                coin: self.new_coin(height),
                rule: CreationRule::MustBeNew,
            });
        }
        transaction
    }

    /// A spendable output created earlier in this block and not spent yet.
    fn unspent_of_this_block(
        &mut self,
        earlier: &[TransactionChanges],
        current: &TransactionChanges,
    ) -> Option<OutPoint> {
        let mut candidates = Vec::new();
        for transaction in earlier {
            for creation in &transaction.created {
                let is_spent = earlier
                    .iter()
                    .chain(std::iter::once(current))
                    .any(|other| other.spent.contains(&creation.outpoint));
                if !is_spent && !is_unspendable(&creation.coin.script_pubkey) {
                    candidates.push(creation.outpoint);
                }
            }
        }
        if candidates.is_empty() {
            return None;
        }
        Some(candidates[self.random.below(candidates.len())])
    }
}

/// The table a census of `coins` gives.
pub(crate) fn table_for(coins: &[(OutPoint, Coin)]) -> ScriptTable {
    let mut census = ScriptCensus::default();
    for (_, coin) in coins {
        census.add(&coin.script_pubkey);
    }
    let mut ranking = census.into_ranking();
    for (_, coin) in coins {
        ranking.offer(&coin.script_pubkey);
    }
    ranking.into_table().unwrap()
}

/// An engine loaded with the generator's initial set.
pub(crate) fn load_engine(
    directory: &Path,
    generator: &ChainGenerator,
    options: PageStoreOptions,
) -> PageStore {
    let coins = generator.initial_coins();
    let base = BlockTag {
        height: BASE_HEIGHT,
        block_hash: [0xba; 32],
    };
    let mut load = BulkLoad::create(directory, table_for(&coins), base, options).unwrap();
    for (outpoint, coin) in coins {
        load.push(outpoint, coin).unwrap();
    }
    let (store, _report) = load.finish().unwrap();
    store
}

/// Every coin of the engine, in key order.
pub(crate) fn walk(store: &PageStore) -> Vec<(OutPoint, Coin)> {
    let mut coins = Vec::new();
    store
        .for_each_coin_in_key_order(|outpoint, coin| {
            coins.push((*outpoint, coin.clone()));
            Ok(())
        })
        .unwrap();
    coins
}

/// The sorted set as a list.
pub(crate) fn as_list(set: &BTreeMap<OutPoint, Coin>) -> Vec<(OutPoint, Coin)> {
    set.iter()
        .map(|(outpoint, coin)| (*outpoint, coin.clone()))
        .collect()
}

/// Bytes of every file of `directory`.
pub(crate) fn directory_bytes(directory: &Path) -> u64 {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| size_of_file(&entry.unwrap().path()))
        .sum()
}

/// The size of the file at `path`, asked of the file itself: the list of a directory gives an old one on
/// Windows as long as the file is open.
pub(crate) fn size_of_file(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

/// The file that an engine locks for as long as it lives.
const LOCK_FILE_NAME: &str = "LOCK";

/// The bytes of one of the engine's files. Its lock holds nothing, and Windows lets nobody read it while it is
/// taken: its size is looked at instead.
///
/// # Errors
///
/// The file system's: a file may be deleted while the engine runs.
pub(crate) fn read_engine_file(path: &Path) -> std::io::Result<Vec<u8>> {
    if path.ends_with(LOCK_FILE_NAME) {
        assert_eq!(size_of_file(path), 0);
        return Ok(Vec::new());
    }
    std::fs::read(path)
}

/// The journal of an engine that has had no round yet: its only `.journal` file.
pub(crate) fn only_journal_path(directory: &Path) -> PathBuf {
    let journals = files_with_extension(directory, "journal");
    assert_eq!(journals.len(), 1, "{journals:?}");
    journals[0].clone()
}

/// The files of `directory` with `extension`, sorted by name.
pub(crate) fn files_with_extension(directory: &Path, extension: &str) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|found| found == extension))
        .collect();
    paths.sort();
    paths
}

/// Leaves the store of `directory` as a crash does before any sync: nothing says that its last blocks were on the
/// disk for good.
pub(crate) fn forget_what_was_synced(directory: &Path) {
    std::fs::remove_file(directory.join("SYNCED")).unwrap();
}
