// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The set without input or output: the young zone over the cold pages, where a block is applied
//! or undone exactly as [`ReferenceStore`](crate::ReferenceStore) does it, on pages a
//! [`PageSource`] gives.
//!
//! The set holds a coin when the young zone holds it, or when a page holds it and no
//! tombstone hides it. A spend takes a young coin out of the zone, or tombstones a cold
//! one; a creation puts a young coin in the zone. Applying is atomic: every change to the
//! zone is logged, a failure rolls them all back, and a success is reduced to its net
//! change, which the file layer writes to the journal.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::contract::{
    ApplyError, BlockChanges, Coin, CoinCreation, CreationRule, OutPoint, SpentCoins,
    TransactionChanges, is_unspendable,
};
use crate::engine::cold::{ColdIndex, PageSource, PlannedLookups};
use crate::engine::hashed_key::{HashedOutPoint, TxidHashes};
use crate::engine::journal_format::{UnitCommit, encode_unit_change};
use crate::engine::run_source::RunSource;
use crate::engine::young::{ChangeLog, FrozenZone, TouchedKeys, YoungZone};
use crate::undo_cursor::UndoCursor;

/// A block or an undo applied: what it spent, its unit for the journal, and how long
/// reducing it to its net change and encoding that took (for the measurements).
#[derive(Debug)]
pub(crate) struct AppliedUnit {
    pub(crate) spent_coins: SpentCoins,
    pub(crate) unit_bytes: Vec<u8>,
    pub(crate) encode_time: Duration,
}

/// What the frozen zone says of a key.
enum FrozenAnswer {
    Coin(Coin),
    Deleted,
    Silent,
}

/// What the layers above the segments say of a coin, without reading a page.
pub(crate) enum AboveSegments {
    /// The coin, or `None` when a layer deletes it.
    Coin(Option<Coin>),
    /// A run may hold the coin, or its deletion: its pages say it.
    RunsToRead,
    /// Nothing: the segments have the answer.
    Silent,
}

/// The engine's state in RAM.
#[derive(Debug)]
pub(crate) struct CoinSet {
    pub(crate) cold: ColdIndex,
    pub(crate) young: YoungZone,
    /// The young zone frozen at the start of a flush, read until its sorted run is installed.
    pub(crate) frozen: Option<Arc<FrozenZone>>,
    /// The coins of the layers under the young zone at the last flush (the
    /// manifest's count); `None` while no run was ever written.
    pub(crate) cold_coin_count_at_flush: Option<u64>,
    pub(crate) last_commit: UnitCommit,
    /// Scratch space kept from block to block: its memory is reused, not given back and
    /// asked again at each block (macOS's allocator pays for large frees).
    pub(crate) scratch_log: ChangeLog,
    pub(crate) scratch_touched: TouchedKeys,
}

impl CoinSet {
    /// The coin at `outpoint`, if the set holds it.
    pub(crate) fn coin(
        &self,
        outpoint: &OutPoint,
        source: &dyn PageSource,
    ) -> Result<Option<Coin>, ApplyError> {
        let key = self.cold.key_hasher.key(outpoint);
        match self.answer_in_memory(&key) {
            Some(answer) => Ok(answer),
            None => self.cold.coin(&key, source),
        }
    }

    /// What the young zone, then the frozen one, say of `key`: the coin, `None` for one they
    /// delete, or nothing.
    #[expect(
        clippy::option_option,
        reason = "a zone's silence is not a coin that is not there"
    )]
    pub(crate) fn answer_in_memory(&self, key: &HashedOutPoint) -> Option<Option<Coin>> {
        if let Some(coin) = self.young.coin(key) {
            return Some(Some(coin.clone()));
        }
        if self.young.is_tombstoned(key) {
            return Some(None);
        }
        match self.frozen_answer(key) {
            FrozenAnswer::Coin(coin) => Some(Some(coin)),
            FrozenAnswer::Deleted => Some(None),
            FrozenAnswer::Silent => None,
        }
    }

    /// What the layers above the segments say of the coin at `outpoint`, without reading a page.
    pub(crate) fn answer_above_segments(&self, outpoint: &OutPoint) -> AboveSegments {
        if self.answers_from_pages_alone() && self.cold.runs.is_empty() {
            return AboveSegments::Silent;
        }
        let key = self.cold.key_hasher.key(outpoint);
        if let Some(coin) = self.answer_in_memory(&key) {
            return AboveSegments::Coin(coin);
        }
        if self
            .cold
            .runs
            .iter()
            .any(|run| run.may_say_something_of(&key))
        {
            return AboveSegments::RunsToRead;
        }
        AboveSegments::Silent
    }

    /// Whether the set holds a coin at `key`: the filter spares the page read of most
    /// new txids.
    fn is_taken(&self, key: &HashedOutPoint, source: &dyn PageSource) -> Result<bool, ApplyError> {
        if self.young.coin(key).is_some() {
            return Ok(true);
        }
        if !self.young.is_tombstoned(key) {
            match self.frozen_answer(key) {
                FrozenAnswer::Coin(_) => return Ok(true),
                FrozenAnswer::Deleted => return Ok(false),
                FrozenAnswer::Silent => {}
            }
        }
        if !self.cold.may_hold_txid_of(key) || self.young.is_tombstoned(key) {
            return Ok(false);
        }
        Ok(self.cold.coin(key, source)?.is_some())
    }

    /// Takes the coin at `key` out of the set.
    fn remove_coin(
        &mut self,
        key: &HashedOutPoint,
        source: &dyn PageSource,
        log: &mut ChangeLog,
    ) -> Result<Option<Coin>, ApplyError> {
        if let Some(coin) = self.young.take_coin(key, log) {
            return Ok(Some(coin));
        }
        if !self.young.is_tombstoned(key) {
            match self.frozen_answer(key) {
                FrozenAnswer::Coin(coin) => {
                    self.young.add_tombstone(*key, log);
                    return Ok(Some(coin));
                }
                FrozenAnswer::Deleted => return Ok(None),
                FrozenAnswer::Silent => {}
            }
        }
        // The filter has no false negative: a txid it has never seen is not in the
        // pages, and a creation (which removes whatever it replaces) reads no page.
        if !self.cold.may_hold_txid_of(key) || self.young.is_tombstoned(key) {
            return Ok(None);
        }
        let cold_coin = self.cold.coin(key, source)?;
        if cold_coin.is_some() {
            self.young.add_tombstone(*key, log);
        }
        Ok(cold_coin)
    }

    /// Puts `coin` at `key` and returns the coin it replaced. A replaced cold coin is
    /// tombstoned first, so that the young zone never shadows a live cold coin.
    fn insert_coin(
        &mut self,
        key: HashedOutPoint,
        coin: Coin,
        source: &dyn PageSource,
        log: &mut ChangeLog,
    ) -> Result<Option<Coin>, ApplyError> {
        let replaced = self.remove_coin(&key, source, log)?;
        self.young.put_coin(key, coin, log);
        Ok(replaced)
    }

    /// Applies a block, as `UtxoStore::apply_block`: atomic, spends before creations in
    /// each transaction.
    pub(crate) fn apply_block(
        &mut self,
        changes: &BlockChanges,
        source: &dyn PageSource,
        commit: UnitCommit,
    ) -> Result<AppliedUnit, ApplyError> {
        let mut progress = BlockProgress {
            log: std::mem::take(&mut self.scratch_log),
            spent_coins: SpentCoins::default(),
        };
        let spend_count: usize = changes
            .transactions
            .iter()
            .map(|transaction| transaction.spent.len())
            .sum();
        progress.spent_coins.spent.reserve(spend_count);
        for (transaction_position, transaction) in changes.transactions.iter().enumerate() {
            let applied =
                self.apply_transaction(transaction_position, transaction, source, &mut progress);
            if let Err(apply_error) = applied {
                self.young.roll_back(&mut progress.log);
                self.scratch_log = progress.log;
                return Err(apply_error);
            }
        }
        let encode_start = Instant::now();
        let unit_bytes = self.encode_or_roll_back(&mut progress.log, commit);
        let encode_time = encode_start.elapsed();
        progress.log.clear();
        self.scratch_log = progress.log;
        Ok(AppliedUnit {
            spent_coins: progress.spent_coins,
            unit_bytes: unit_bytes?,
            encode_time,
        })
    }

    /// Applies one transaction, adding what it spent and replaced to `progress`.
    fn apply_transaction(
        &mut self,
        transaction_position: usize,
        transaction: &TransactionChanges,
        source: &dyn PageSource,
        progress: &mut BlockProgress,
    ) -> Result<(), ApplyError> {
        for outpoint in &transaction.spent {
            self.spend(outpoint, transaction_position, source, progress)?;
        }
        let mut txid_hashes = TxidHashes::default();
        for creation in &transaction.created {
            let keyed = KeyedCreation {
                transaction_position,
                creation,
                key: txid_hashes.key(&self.cold.key_hasher, &creation.outpoint),
            };
            if let Some(replaced) = self.create(&keyed, source, &mut progress.log)? {
                progress
                    .spent_coins
                    .replaced
                    .push((creation.outpoint, replaced));
            }
        }
        Ok(())
    }

    /// Spends the coin at `outpoint`, looked up in the young zone, the frozen zone, then
    /// the pages: a coin none holds is a missing coin. It joins the spent coins.
    fn spend(
        &mut self,
        outpoint: &OutPoint,
        transaction_position: usize,
        source: &dyn PageSource,
        progress: &mut BlockProgress,
    ) -> Result<(), ApplyError> {
        let key = self.cold.key_hasher.key(outpoint);
        let missing = ApplyError::MissingCoin {
            outpoint: *outpoint,
            transaction_position,
        };
        let coin = self
            .remove_coin(&key, source, &mut progress.log)?
            .ok_or(missing)?;
        progress.spent_coins.spent.push((*outpoint, coin));
        Ok(())
    }

    fn create(
        &mut self,
        keyed: &KeyedCreation<'_>,
        source: &dyn PageSource,
        log: &mut ChangeLog,
    ) -> Result<Option<Coin>, ApplyError> {
        let KeyedCreation {
            transaction_position,
            creation,
            key,
        } = *keyed;
        if is_unspendable(&creation.coin.script_pubkey) {
            return Ok(None);
        }
        creation.check_amount()?;
        // One lookup serves both the duplicate check and the replacement: on a duplicate,
        // the whole block is rolled back, this insertion with it.
        let replaced = self.insert_coin(key, creation.coin.clone(), source, log)?;
        let must_be_new = creation.rule == CreationRule::MustBeNew;
        if must_be_new && replaced.is_some() {
            return Err(ApplyError::DuplicateCoin {
                outpoint: creation.outpoint,
                transaction_position,
            });
        }
        Ok(replaced)
    }

    /// Undoes the last block applied, as `UtxoStore::undo_block`: atomic, transactions
    /// and their outputs in reverse.
    pub(crate) fn undo_block(
        &mut self,
        changes: &BlockChanges,
        spent_coins: &SpentCoins,
        source: &dyn PageSource,
        commit: UnitCommit,
    ) -> Result<AppliedUnit, ApplyError> {
        let mut log = std::mem::take(&mut self.scratch_log);
        let undone = self.undo_transactions(changes, spent_coins, source, &mut log);
        if let Err(undo_error) = undone {
            self.young.roll_back(&mut log);
            self.scratch_log = log;
            return Err(undo_error);
        }
        let encode_start = Instant::now();
        let unit_bytes = self.encode_or_roll_back(&mut log, commit);
        let encode_time = encode_start.elapsed();
        log.clear();
        self.scratch_log = log;
        Ok(AppliedUnit {
            spent_coins: SpentCoins::default(),
            unit_bytes: unit_bytes?,
            encode_time,
        })
    }

    /// The unit of the changes in `log`, ready for the journal. A coin the journal cannot hold is
    /// refused before ([`CoinCreation::check_amount`], [`UndoCursor`]): were one to come here, the
    /// changes are rolled back, and the store stops rather than go on with a defect.
    fn encode_or_roll_back(
        &mut self,
        log: &mut ChangeLog,
        commit: UnitCommit,
    ) -> Result<Vec<u8>, ApplyError> {
        let change = self.young.net_change(log, &mut self.scratch_touched);
        let encoded = encode_unit_change(&change, commit);
        match encoded {
            Ok(unit_bytes) => Ok(unit_bytes),
            Err(encode_error) => {
                self.young.roll_back(log);
                Err(ApplyError::Storage {
                    description: format!("the journal cannot hold the block: {encode_error}"),
                })
            }
        }
    }

    /// Undoes the transactions of a block, the last one first.
    fn undo_transactions(
        &mut self,
        changes: &BlockChanges,
        spent_coins: &SpentCoins,
        source: &dyn PageSource,
        log: &mut ChangeLog,
    ) -> Result<(), ApplyError> {
        let mut undo = UndoCursor::of_block(changes, spent_coins);
        for transaction in changes.transactions.iter().rev() {
            self.undo_transaction(transaction, &mut undo, source, log)?;
        }
        undo.expect_end()
    }

    fn undo_transaction(
        &mut self,
        transaction: &TransactionChanges,
        undo: &mut UndoCursor<'_>,
        source: &dyn PageSource,
        log: &mut ChangeLog,
    ) -> Result<(), ApplyError> {
        for creation in transaction.created.iter().rev() {
            if is_unspendable(&creation.coin.script_pubkey) {
                continue;
            }
            let outpoint = creation.outpoint;
            let key = self.cold.key_hasher.key(&outpoint);
            if self.remove_coin(&key, source, log)?.as_ref() != Some(&creation.coin) {
                return Err(ApplyError::UndoMismatch { outpoint });
            }
            if let Some(replaced_coin) = undo.take_replaced(&outpoint)? {
                self.insert_coin(key, replaced_coin, source, log)?;
            }
        }
        for outpoint in transaction.spent.iter().rev() {
            let coin = undo.take_spent(outpoint)?;
            let key = self.cold.key_hasher.key(outpoint);
            if self.is_taken(&key, source)? {
                return Err(ApplyError::UndoMismatch {
                    outpoint: *outpoint,
                });
            }
            self.insert_coin(key, coin, source, log)?;
        }
        Ok(())
    }

    /// The cold coins applying `changes` will look up, with the page of each, so that the
    /// file layer can read and search them ahead, in parallel. Only an optimisation: a
    /// lookup missed here is done on demand.
    pub(crate) fn cold_lookups_ahead(&self, changes: &BlockChanges) -> PlannedLookups {
        let mut planned = PlannedLookups::default();
        for transaction in &changes.transactions {
            for outpoint in &transaction.spent {
                self.push_cold_lookup(outpoint, &mut planned);
            }
            // A creation's txid is new: the filter answers for nearly all of them. A
            // spend of a coin created earlier in the block is answered the same way.
            let mut txid_hashes = TxidHashes::default();
            for creation in &transaction.created {
                let key = txid_hashes.key(&self.cold.key_hasher, &creation.outpoint);
                self.cold.push_lookup_when_maybe(&key, &mut planned);
            }
        }
        planned.sort_by_page();
        planned
    }

    /// Whether every coin is in the pages: neither coin nor tombstone in memory, as between
    /// the writes of a cache that writes its changes as runs.
    pub(crate) fn answers_from_pages_alone(&self) -> bool {
        self.frozen.is_none() && self.young.coin_count() == 0 && self.young.tombstone_count() == 0
    }

    /// Plans the page read of `outpoint` when only a page can answer: neither young nor
    /// tombstoned, and its txid maybe in the pages.
    fn push_cold_lookup(&self, outpoint: &OutPoint, planned: &mut PlannedLookups) {
        let key = self.cold.key_hasher.key(outpoint);
        let is_young = self.young.coin(&key).is_some();
        let is_answered_in_memory = is_young
            || self.young.is_tombstoned(&key)
            || !matches!(self.frozen_answer(&key), FrozenAnswer::Silent);
        if !is_answered_in_memory {
            self.cold.push_lookup_when_maybe(&key, planned);
        }
    }

    /// What the frozen zone, if any, says of `key`: its coin (written again after a
    /// tombstone when a block replaced an older coin), the deletion of an older layer's
    /// coin, or nothing.
    fn frozen_answer(&self, key: &HashedOutPoint) -> FrozenAnswer {
        let Some(frozen) = self.frozen.as_deref() else {
            return FrozenAnswer::Silent;
        };
        if let Some(coin) = frozen.coin(key) {
            return FrozenAnswer::Coin(coin.clone());
        }
        if frozen.is_tombstoned(key) {
            return FrozenAnswer::Deleted;
        }
        FrozenAnswer::Silent
    }

    /// Coins the set holds.
    pub(crate) fn coin_count(&self) -> u64 {
        let below_young = self.coin_count_below_young();
        let cold_live = below_young
            .saturating_sub(u64::try_from(self.young.tombstone_count()).unwrap_or(u64::MAX));
        cold_live.saturating_add(u64::try_from(self.young.coin_count()).unwrap_or(u64::MAX))
    }

    /// The coins of the layers under the young zone: the frozen zone's net change on the
    /// count written at the last flush, or the segments' coins.
    pub(crate) fn coin_count_below_young(&self) -> u64 {
        let below_frozen = self
            .cold_coin_count_at_flush
            .unwrap_or_else(|| self.cold.coin_count());
        let Some(frozen) = self.frozen.as_deref() else {
            return below_frozen;
        };
        let frozen_counts = frozen.counts();
        below_frozen
            .saturating_sub(frozen_counts.deletions)
            .saturating_add(frozen_counts.coins)
    }
}

/// A creation, where it is in the block, and its key.
#[derive(Clone, Copy)]
struct KeyedCreation<'changes> {
    transaction_position: usize,
    creation: &'changes CoinCreation,
    key: HashedOutPoint,
}

/// What a block has done so far: its changes to the zone, and what it spent.
struct BlockProgress {
    log: ChangeLog,
    spent_coins: SpentCoins,
}
