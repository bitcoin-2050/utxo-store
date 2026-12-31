// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A store opened to be read, where nothing is written: the archive of a past year on a disk that takes
//! no writing, or a folder whose rights to write were taken away.
//!
//! It is opened as any store is, every page checked, but for what an opening repairs: a journal that ends in
//! the middle of a unit is read up to it and left as it is, and so are the files of an interrupted step.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use crate::contract::{ApplyError, Coin, OutPoint};
use crate::engine::coin_set::CoinSet;
use crate::engine::coins_together::{CoinsAsked, Readers};
use crate::engine::directory_lock::DirectoryLock;
use crate::engine::error::EngineError;
use crate::engine::hashed_key::KeyHasher;
use crate::engine::journal_format::UnitCommit;
use crate::engine::options::PageStoreOptions;
use crate::engine::page_cache::PageCache;
use crate::engine::recovery::{RecoveryInputs, recover_to_read};
use crate::engine::segment_file::SegmentFiles;
use crate::engine::store::{expect_a_store, read_key_and_manifest};
use crate::engine::txid_filter::TxidFilterBuilder;

/// The coins of a store in a directory where nothing is written ([`ReadOnlyStore::open`]). Several programs may
/// read one directory at the same time; none may while a [`PageStore`](crate::PageStore) has it.
pub struct ReadOnlyStore {
    pub(crate) coin_set: CoinSet,
    pub(crate) files: Arc<SegmentFiles>,
    /// The bytes of a segment that a walk reads at once.
    pub(crate) read_span_bytes: u64,
    /// `None` for a directory without its `LOCK` file, where one cannot be made.
    _directory_lock: Option<DirectoryLock>,
}

impl fmt::Debug for ReadOnlyStore {
    /// Where it stands: the rest is as large as the set.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReadOnlyStore")
            .field("last_commit", &self.coin_set.last_commit)
            .finish_non_exhaustive()
    }
}

impl ReadOnlyStore {
    /// Opens the store in `directory` and writes nothing there: at its last whole unit, as
    /// [`PageStore::open`](crate::PageStore::open) would. Of `options`, those of a reading serve:
    /// `damaged_journal`, `page_cache_bytes`, `txid_filter` and `merge_span_bytes`.
    ///
    /// # Errors
    ///
    /// Those of [`PageStore::open`](crate::PageStore::open): no store there, a store that a program is
    /// changing, or damaged files.
    pub fn open(
        directory: &Path,
        options: &PageStoreOptions,
    ) -> Result<ReadOnlyStore, EngineError> {
        expect_a_store(directory)?;
        let directory_lock = DirectoryLock::acquire_to_read(directory)?;
        let (obfuscation, manifest, _) = read_key_and_manifest(directory)?;
        let filter_builder = TxidFilterBuilder {
            key_hasher: KeyHasher::default(),
            layout: options.txid_filter,
        };
        let faults = options.fault_plan();
        let inputs = RecoveryInputs {
            directory,
            manifest: &manifest,
            filter_builder: &filter_builder,
            faults: &faults,
            obfuscation,
            damaged_journal: options.damaged_journal,
        };
        let (coin_set, mut files) = recover_to_read(inputs)?;
        files.page_cache = PageCache::with_bound(options.page_cache_bytes).map(Arc::new);
        Ok(ReadOnlyStore {
            coin_set,
            files: Arc::new(files),
            read_span_bytes: options.merge_span_bytes,
            _directory_lock: directory_lock,
        })
    }

    /// The last unit the store holds.
    #[must_use]
    pub fn last_commit(&self) -> UnitCommit {
        self.coin_set.last_commit
    }

    /// How many coins the store holds.
    #[must_use]
    pub fn coin_count(&self) -> usize {
        usize::try_from(self.coin_set.coin_count()).unwrap_or(usize::MAX)
    }

    /// The unspent coin at `outpoint`, as [`PageStore::coin`](crate::PageStore::coin) finds it.
    ///
    /// # Errors
    ///
    /// A page could not be read: never taken for an absent coin.
    pub fn coin(&self, outpoint: &OutPoint) -> Result<Option<Coin>, ApplyError> {
        self.coin_set.coin(outpoint, self.files.as_ref())
    }

    /// The coins at `outpoints`, in their order, as [`PageStore::coins`](crate::PageStore::coins) finds them.
    ///
    /// # Errors
    ///
    /// A page could not be read.
    pub fn coins(&self, outpoints: &[OutPoint]) -> Result<Vec<Option<Coin>>, ApplyError> {
        CoinsAsked::new(&self.coin_set, &self.files, outpoints, Readers::Alone).find()
    }
}
