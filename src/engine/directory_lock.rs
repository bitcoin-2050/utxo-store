// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The engine's hold on its directory: an exclusive lock on its `LOCK` file, taken by a
//! load or an opening, and released when the engine is dropped, whatever state it is in.
//!
//! The lock is a `flock`. It belongs to the open file description, not to the descriptor:
//! every duplicate of the descriptor shares it, and closing one handle releases it only
//! once no duplicate is left (`flock(2)`). A process that spawns a child copies its open
//! descriptors into the child, which keeps them until its `exec` closes the close-on-exec
//! ones. A child spawned by another thread at that moment therefore keeps the engine's
//! lock alive after the engine has closed its handle, and an opening right after the drop
//! finds the directory locked: it happens under load, when one thread spawns processes while
//! another drops a store and opens it again.
//!
//! So the lock is released explicitly, `flock(LOCK_UN)`, before its handle is closed: an unlock
//! through any duplicate releases it for all of them. A lock of `fcntl` belongs to the process, so a
//! child never holds it, but it does not exclude a second opening by the same process, which this
//! engine must refuse.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

use crate::engine::error::{EngineError, io_error};
use crate::held_files;

/// The file one engine holds a lock on while it has its directory.
pub(crate) const LOCK_FILE_NAME: &str = "LOCK";

/// A lock on an engine's directory, held until it is dropped: exclusive, or shared by those that read.
#[derive(Debug)]
pub(crate) struct DirectoryLock {
    file: File,
}

impl DirectoryLock {
    /// Takes `directory` for one engine: an exclusive lock on its `LOCK` file, which the
    /// system also releases when the process ends, even by `kill -9`. Two engines on one
    /// directory would each believe its memory matches the files.
    ///
    /// # Errors
    ///
    /// [`EngineError::DirectoryLocked`] when another engine holds the directory, or a
    /// storage error.
    pub(crate) fn acquire(directory: &Path) -> Result<DirectoryLock, EngineError> {
        let path = directory.join(LOCK_FILE_NAME);
        let file = held_files::open_with(
            OpenOptions::new().create(true).truncate(false).write(true),
            &path,
        )
        .map_err(io_error("opening the lock file", &path))?;
        DirectoryLock::holding(file.try_lock(), file, directory)
    }

    /// Holds `directory` for one reader among others, and against any engine that would change it, without
    /// writing there. `None` when it has no `LOCK` file: a copy may lack it, and it cannot be made where
    /// nothing is written.
    ///
    /// # Errors
    ///
    /// [`EngineError::DirectoryLocked`] when an engine that may change the directory holds it, or a storage
    /// error.
    pub(crate) fn acquire_to_read(directory: &Path) -> Result<Option<DirectoryLock>, EngineError> {
        let path = directory.join(LOCK_FILE_NAME);
        let file = match held_files::open(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            opened => opened.map_err(io_error("opening the lock file", &path))?,
        };
        DirectoryLock::holding(file.try_lock_shared(), file, directory).map(Some)
    }

    /// The lock of `directory` on `file`, that the system gave or not.
    fn holding(
        locked: Result<(), fs::TryLockError>,
        file: File,
        directory: &Path,
    ) -> Result<DirectoryLock, EngineError> {
        match locked {
            Ok(()) => Ok(DirectoryLock { file }),
            Err(fs::TryLockError::WouldBlock) => Err(EngineError::DirectoryLocked {
                path: directory.to_path_buf(),
            }),
            Err(fs::TryLockError::Error(error)) => {
                let path = directory.join(LOCK_FILE_NAME);
                Err(io_error("locking the directory", &path)(error))
            }
        }
    }

    /// A second handle on the lock's open file description: what a child process spawned
    /// by another thread holds from its creation to its `exec`.
    #[cfg(test)]
    fn duplicate(&self) -> File {
        self.file.try_clone().unwrap()
    }
}

impl Drop for DirectoryLock {
    /// Unlocks, then closes: the directory is free when `drop` returns, even while a
    /// spawned child still holds a duplicate of the handle (module documentation).
    fn drop(&mut self) {
        // An unlock of a handle this lock opened and locked has no failure to expect. If
        // one came anyway, the close that follows still releases the lock once no
        // duplicate is left: the behaviour before this explicit unlock, never worse.
        let _unlocked = self.file.unlock().is_ok();
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::num::NonZeroUsize;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::DirectoryLock;
    use crate::contract::{
        ApplyError, BlockChanges, Coin, CoinCreation, CreationRule, OutPoint, TransactionChanges,
    };
    use crate::engine::internals::{FaultPlan, MERGE_SPAN_BYTES, RUN_CHUNK_BYTES, WriteStep};
    use crate::engine::{
        BlockTag, BulkLoad, DamagedJournal, Durability, EngineError, FileObfuscation,
        MaintenanceMode, PageStore, PageStoreOptions, RoundStart, ScriptCensus, TxidFilterLayout,
        YoungZonePolicy,
    };

    /// Height of the block the loaded set stands after.
    const BASE_HEIGHT: u32 = 1_000;
    /// Coins of the loaded set: a few pages, in more than one segment.
    const LOADED_COIN_COUNT: u8 = 64;
    /// The hash of the block the loaded set stands after.
    const BASE_BLOCK_HASH: [u8; 32] = [0xba; 32];
    /// How old the loaded coins are at the base: older than the young age, so they go to
    /// the pages.
    const LOADED_COIN_AGE_BLOCKS: u32 = 10;
    /// A P2WPKH script starts with `OP_0` and a push of its 20-byte program (BIP141).
    const P2WPKH_PREFIX: [u8; 2] = [0x00, 0x14];
    const WITNESS_PROGRAM_SIZE_BYTES: usize = 20;
    /// What each test coin pays.
    const COIN_AMOUNT_SATS: u64 = 50_000;
    /// The bytes of the txids the test blocks create: above every loaded txid's.
    const CREATED_TXID_BYTE: u8 = 0xc0;

    /// A fresh, empty directory in the system's temporary directory, removed when dropped.
    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new(label: &str) -> TemporaryDirectory {
            static NEXT_NUMBER: AtomicUsize = AtomicUsize::new(0);
            let number = NEXT_NUMBER.fetch_add(1, Ordering::Relaxed);
            let name = format!("utxo-store-lock-{label}-{}-{number}", std::process::id());
            let path = crate::test_folders::own_folder().join(name);
            let _was_there = std::fs::remove_dir_all(&path).is_ok();
            std::fs::create_dir_all(&path).unwrap();
            TemporaryDirectory(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            let _removed = std::fs::remove_dir_all(&self.0).is_ok();
        }
    }

    /// Small pages and segments, and a round of maintenance after every block.
    fn options(maintenance: MaintenanceMode, faults: FaultPlan) -> PageStoreOptions {
        PageStoreOptions {
            page_target_bytes: 512,
            segment_target_bytes: 2 * 1024,
            young_age_blocks: 2,
            checkpoint_interval_units: 1,
            merge_cycle_checkpoints: 1,
            durability: Durability::AtCheckpoints,
            damaged_journal: DamagedJournal::Refuse,
            page_cache_bytes: 0,
            read_ahead_threads: 2,
            faults,
            maintenance,
            txid_filter: TxidFilterLayout::Blocked,
            young_zone_policy: YoungZonePolicy::AgeInMemory,
            round_start: RoundStart::AtATenth,
            compacting_threads: NonZeroUsize::MIN,
            file_obfuscation: FileObfuscation::RandomKey,
            run_chunk_bytes: RUN_CHUNK_BYTES,
            merge_span_bytes: MERGE_SPAN_BYTES,
        }
    }

    fn p2wpkh_coin(height: u32, program_byte: u8) -> Coin {
        let mut script_pubkey = P2WPKH_PREFIX.to_vec();
        script_pubkey.extend_from_slice(&[program_byte; WITNESS_PROGRAM_SIZE_BYTES]);
        Coin {
            height,
            is_coinbase: false,
            amount_sats: COIN_AMOUNT_SATS,
            script_pubkey: script_pubkey.into(),
        }
    }

    /// The loaded set, in key order: one output per transaction, old enough for the pages.
    fn loaded_set() -> Vec<(OutPoint, Coin)> {
        let mut coins = Vec::new();
        for coin_number in 0..LOADED_COIN_COUNT {
            let outpoint = OutPoint {
                txid: [coin_number; 32],
                output_index: 0,
            };
            let height = BASE_HEIGHT - LOADED_COIN_AGE_BLOCKS;
            coins.push((outpoint, p2wpkh_coin(height, coin_number)));
        }
        coins
    }

    /// A bulk load of the loaded set, every coin pushed, not finished.
    fn filled_load(directory: &Path, options: PageStoreOptions) -> BulkLoad {
        let coins = loaded_set();
        let mut census = ScriptCensus::default();
        for (_, coin) in &coins {
            census.add(&coin.script_pubkey);
        }
        let mut ranking = census.into_ranking();
        for (_, coin) in &coins {
            ranking.offer(&coin.script_pubkey);
        }
        let table = ranking.into_table().unwrap();
        let base = BlockTag {
            height: BASE_HEIGHT,
            block_hash: BASE_BLOCK_HASH,
        };
        let mut load = BulkLoad::create(directory, table, base, options).unwrap();
        for (outpoint, coin) in coins {
            load.push(outpoint, coin).unwrap();
        }
        load
    }

    fn loaded_store(directory: &Path, options: PageStoreOptions) -> PageStore {
        let (store, _report) = filled_load(directory, options).finish().unwrap();
        store
    }

    /// Block `number` after the base: it spends loaded coin `number` and creates one coin.
    fn block(number: u8) -> (BlockChanges, BlockTag) {
        let height = BASE_HEIGHT + u32::from(number);
        let created = CoinCreation {
            outpoint: OutPoint {
                txid: [CREATED_TXID_BYTE ^ number; 32],
                output_index: 0,
            },
            coin: p2wpkh_coin(height, number),
            rule: CreationRule::MustBeNew,
        };
        let transaction = TransactionChanges {
            spent: vec![OutPoint {
                txid: [number; 32],
                output_index: 0,
            }],
            created: vec![created],
        };
        let changes = BlockChanges {
            transactions: vec![transaction],
        };
        let tag = BlockTag {
            height,
            block_hash: [number; 32],
        };
        (changes, tag)
    }

    fn apply(store: &mut PageStore, number: u8) -> Result<(), ApplyError> {
        let (changes, tag) = block(number);
        store.apply_block_at(&changes, tag).map(|_spent| ())
    }

    fn reopen(directory: &Path) -> Result<PageStore, EngineError> {
        let reopening_options = options(MaintenanceMode::Lockstep, FaultPlan::none());
        PageStore::open(directory, reopening_options).map(|(store, _report)| store)
    }

    fn duplicate_of_store_lock(store: &PageStore) -> File {
        store.directory_lock.duplicate()
    }

    #[test]
    fn passing_a_dropped_lock_frees_its_directory_while_a_duplicate_is_still_open() {
        let directory = TemporaryDirectory::new("dropped");
        let lock = DirectoryLock::acquire(directory.path()).unwrap();
        let held_by_a_spawned_child = lock.duplicate();
        drop(lock);
        let reacquired = DirectoryLock::acquire(directory.path());
        assert!(reacquired.is_ok(), "{:?}", reacquired.err());
        drop(held_by_a_spawned_child);
    }

    #[test]
    fn breaking_a_held_directory_refuses_a_second_lock_with_directory_locked() {
        let directory = TemporaryDirectory::new("held");
        let _lock = DirectoryLock::acquire(directory.path()).unwrap();
        assert_eq!(
            DirectoryLock::acquire(directory.path()).err(),
            Some(EngineError::DirectoryLocked {
                path: directory.path().to_path_buf()
            })
        );
    }

    #[test]
    fn neutral_closing_a_duplicate_of_the_lock_leaves_the_directory_locked() {
        let directory = TemporaryDirectory::new("duplicate-closed");
        let lock = DirectoryLock::acquire(directory.path()).unwrap();
        let held_by_a_spawned_child = lock.duplicate();
        drop(held_by_a_spawned_child);
        assert_eq!(
            DirectoryLock::acquire(directory.path()).err(),
            Some(EngineError::DirectoryLocked {
                path: directory.path().to_path_buf()
            })
        );
        drop(lock);
    }

    #[test]
    fn neutral_the_store_a_bulk_load_opens_keeps_its_directory_locked() {
        let directory = TemporaryDirectory::new("load-keeps");
        let store = loaded_store(
            directory.path(),
            options(MaintenanceMode::Lockstep, FaultPlan::none()),
        );
        assert_eq!(
            reopen(directory.path()).err(),
            Some(EngineError::DirectoryLocked {
                path: directory.path().to_path_buf()
            })
        );
        drop(store);
    }

    #[test]
    fn inverse_a_bulk_load_finishes_into_a_store_while_a_duplicate_of_its_lock_is_open() {
        let directory = TemporaryDirectory::new("load-finish");
        let load = filled_load(
            directory.path(),
            options(MaintenanceMode::Lockstep, FaultPlan::none()),
        );
        let held_by_a_spawned_child = load.directory_lock.duplicate();
        let finished = load.finish();
        assert!(finished.is_ok(), "{:?}", finished.err());
        drop(held_by_a_spawned_child);
    }

    #[test]
    fn derived_a_store_stopped_by_a_maintenance_fault_frees_its_directory_while_a_duplicate_is_open()
     {
        let directory = TemporaryDirectory::new("fault");
        let fault = FaultPlan::stop_before(WriteStep::CheckpointJournalWrite, 1);
        let mut store = loaded_store(directory.path(), options(MaintenanceMode::Lockstep, fault));
        apply(&mut store, 1).unwrap();
        let first_failure = EngineError::InjectedFault {
            step: WriteStep::CheckpointJournalWrite,
        };
        let stopped = EngineError::Stopped {
            first_failure: first_failure.to_string(),
        };
        assert_eq!(
            apply(&mut store, 2),
            Err(ApplyError::Storage {
                description: stopped.to_string()
            })
        );
        let held_by_a_spawned_child = duplicate_of_store_lock(&store);
        drop(store);
        let reopened = reopen(directory.path()).unwrap();
        assert_eq!(reopened.last_commit().sequence, 1);
        drop(held_by_a_spawned_child);
    }

    #[test]
    fn derived_a_store_dropped_with_its_maintenance_held_frees_its_directory_while_a_duplicate_is_open()
     {
        let directory = TemporaryDirectory::new("held-maintenance");
        let hold = FaultPlan::hold_before(WriteStep::CheckpointJournalWrite, 1);
        let mut store = loaded_store(
            directory.path(),
            options(MaintenanceMode::Background, hold.clone()),
        );
        apply(&mut store, 1).unwrap();
        while !hold.is_holding() {
            std::thread::yield_now();
        }
        let held_by_a_spawned_child = duplicate_of_store_lock(&store);
        drop(store);
        let reopened = reopen(directory.path()).unwrap();
        assert_eq!(reopened.last_commit().sequence, 1);
        drop(held_by_a_spawned_child);
    }
}
