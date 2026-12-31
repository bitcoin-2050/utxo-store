// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Every coin in a hash map in memory: plainly correct, as large as the set. The tests compare
//! the store on disk with it.

use std::collections::HashMap;

use crate::contract::{
    ApplyError, BlockChanges, Coin, CoinCreation, CreationRule, OutPoint, SpentCoins,
    TransactionChanges, UtxoStore, is_unspendable,
};
use crate::undo_cursor::UndoCursor;

/// One change made to the map, kept so that a failed block can be rolled back.
enum JournalEntry {
    Removed(OutPoint, Coin),
    Inserted {
        outpoint: OutPoint,
        replaced: Option<Coin>,
    },
}

/// Every unspent output in a hash map, in memory: for a test, or a set that fits. Nothing is
/// written to the disk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReferenceStore {
    coins: HashMap<OutPoint, Coin>,
}

impl ReferenceStore {
    /// An empty set.
    #[must_use]
    pub fn new() -> ReferenceStore {
        ReferenceStore::default()
    }

    /// Puts `coin` in the set at `outpoint`, in place of the one there, if any: how a set
    /// starts from coins read elsewhere.
    pub fn insert_coin(&mut self, outpoint: OutPoint, coin: Coin) {
        self.coins.insert(outpoint, coin);
    }

    /// Reverts the journal, newest change first.
    fn roll_back(&mut self, journal: Vec<JournalEntry>) {
        for entry in journal.into_iter().rev() {
            match entry {
                JournalEntry::Removed(outpoint, coin) => {
                    self.coins.insert(outpoint, coin);
                }
                JournalEntry::Inserted { outpoint, replaced } => {
                    self.restore(outpoint, replaced);
                }
            }
        }
    }

    fn restore(&mut self, outpoint: OutPoint, previous: Option<Coin>) {
        match previous {
            Some(coin) => {
                self.coins.insert(outpoint, coin);
            }
            None => {
                self.coins.remove(&outpoint);
            }
        }
    }

    fn apply_transaction(
        &mut self,
        transaction_position: usize,
        transaction: &TransactionChanges,
        journal: &mut Vec<JournalEntry>,
    ) -> Result<(), ApplyError> {
        for outpoint in &transaction.spent {
            let Some(coin) = self.coins.remove(outpoint) else {
                return Err(ApplyError::MissingCoin {
                    outpoint: *outpoint,
                    transaction_position,
                });
            };
            journal.push(JournalEntry::Removed(*outpoint, coin));
        }
        for creation in &transaction.created {
            self.create(transaction_position, creation, journal)?;
        }
        Ok(())
    }

    fn create(
        &mut self,
        transaction_position: usize,
        creation: &CoinCreation,
        journal: &mut Vec<JournalEntry>,
    ) -> Result<(), ApplyError> {
        if is_unspendable(&creation.coin.script_pubkey) {
            return Ok(());
        }
        creation.check_amount()?;
        let is_taken = self.coins.contains_key(&creation.outpoint);
        if is_taken && creation.rule == CreationRule::MustBeNew {
            return Err(ApplyError::DuplicateCoin {
                outpoint: creation.outpoint,
                transaction_position,
            });
        }
        let replaced = self.coins.insert(creation.outpoint, creation.coin.clone());
        journal.push(JournalEntry::Inserted {
            outpoint: creation.outpoint,
            replaced,
        });
        Ok(())
    }

    /// Undoes the transactions of a block, the last one first.
    fn undo_transactions(
        &mut self,
        changes: &BlockChanges,
        spent_coins: &SpentCoins,
        journal: &mut Vec<JournalEntry>,
    ) -> Result<(), ApplyError> {
        let mut undo = UndoCursor::of_block(changes, spent_coins);
        for transaction in changes.transactions.iter().rev() {
            self.undo_transaction(transaction, &mut undo, journal)?;
        }
        undo.expect_end()
    }

    /// Undoes one transaction, creations first (newest first), then its spends.
    fn undo_transaction(
        &mut self,
        transaction: &TransactionChanges,
        undo: &mut UndoCursor<'_>,
        journal: &mut Vec<JournalEntry>,
    ) -> Result<(), ApplyError> {
        for creation in transaction.created.iter().rev() {
            self.undo_creation(creation, undo, journal)?;
        }
        for outpoint in transaction.spent.iter().rev() {
            self.undo_spend(outpoint, undo, journal)?;
        }
        Ok(())
    }

    /// Takes a created coin out of the set, and puts back the one it replaced.
    fn undo_creation(
        &mut self,
        creation: &CoinCreation,
        undo: &mut UndoCursor<'_>,
        journal: &mut Vec<JournalEntry>,
    ) -> Result<(), ApplyError> {
        if is_unspendable(&creation.coin.script_pubkey) {
            return Ok(());
        }
        let outpoint = creation.outpoint;
        if self.coins.get(&outpoint) != Some(&creation.coin) {
            return Err(ApplyError::UndoMismatch { outpoint });
        }
        self.coins.remove(&outpoint);
        journal.push(JournalEntry::Removed(outpoint, creation.coin.clone()));
        if let Some(replaced_coin) = undo.take_replaced(&outpoint)? {
            self.coins.insert(outpoint, replaced_coin);
            journal.push(JournalEntry::Inserted {
                outpoint,
                replaced: None,
            });
        }
        Ok(())
    }

    /// Puts a spent coin back in the set, where nothing may have taken its place.
    fn undo_spend(
        &mut self,
        outpoint: &OutPoint,
        undo: &mut UndoCursor<'_>,
        journal: &mut Vec<JournalEntry>,
    ) -> Result<(), ApplyError> {
        let coin = undo.take_spent(outpoint)?;
        if self.coins.contains_key(outpoint) {
            return Err(ApplyError::UndoMismatch {
                outpoint: *outpoint,
            });
        }
        self.coins.insert(*outpoint, coin);
        journal.push(JournalEntry::Inserted {
            outpoint: *outpoint,
            replaced: None,
        });
        Ok(())
    }
}

fn spent_coins_from(journal: &[JournalEntry]) -> SpentCoins {
    let mut spent_coins = SpentCoins::default();
    for entry in journal {
        match entry {
            JournalEntry::Removed(outpoint, coin) => {
                spent_coins.spent.push((*outpoint, coin.clone()));
            }
            JournalEntry::Inserted {
                outpoint,
                replaced: Some(coin),
            } => spent_coins.replaced.push((*outpoint, coin.clone())),
            JournalEntry::Inserted { replaced: None, .. } => {}
        }
    }
    spent_coins
}

impl UtxoStore for ReferenceStore {
    fn apply_block(&mut self, changes: &BlockChanges) -> Result<SpentCoins, ApplyError> {
        let mut journal = Vec::new();
        for (transaction_position, transaction) in changes.transactions.iter().enumerate() {
            let applied = self.apply_transaction(transaction_position, transaction, &mut journal);
            if let Err(apply_error) = applied {
                self.roll_back(journal);
                return Err(apply_error);
            }
        }
        Ok(spent_coins_from(&journal))
    }

    fn undo_block(
        &mut self,
        changes: &BlockChanges,
        spent_coins: &SpentCoins,
    ) -> Result<(), ApplyError> {
        let mut journal = Vec::new();
        let undone = self.undo_transactions(changes, spent_coins, &mut journal);
        if undone.is_err() {
            self.roll_back(journal);
        }
        undone
    }

    fn coin(&self, outpoint: &OutPoint) -> Result<Option<Coin>, ApplyError> {
        Ok(self.coins.get(outpoint).cloned())
    }

    fn coin_count(&self) -> usize {
        self.coins.len()
    }
}
