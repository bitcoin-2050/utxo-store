// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A set of coins over a general database, in its best use for a block: every key of the block read
//! together, then every change written in one atomic batch. The changes of the block itself are
//! kept beside, so that an output created in it can be spent in it.

use std::collections::HashMap;
use std::path::Path;

use bitcoin2050_utxo_store::{
    ApplyError, BlockChanges, Coin, CoinCreation, CreationRule, OutPoint, SpentCoins,
    TransactionChanges, UndoCursor, UtxoStore, is_unspendable,
};
use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use rayon::slice::ParallelSlice;
use rayon::{ThreadPool, ThreadPoolBuilder};

const TXID_SIZE_BYTES: usize = 32;
/// A txid and an output index, big-endian: the order of the keys is that of the outpoints.
pub type Key = [u8; TXID_SIZE_BYTES + 4];
/// A key and its value.
pub type StoredCoin = (Key, Vec<u8>);
/// A key and what becomes of it: a value, or nothing.
pub type Change = (Key, Option<Vec<u8>>);
/// Receives each key with its value, and may stop the visit with an error.
pub type EntryVisitor<'visit> = dyn FnMut(&[u8], &[u8]) -> Result<(), String> + 'visit;
/// The height and the coinbase bit, then the amount.
const HEADER_SIZE_BYTES: usize = 4 + 8;
/// Below this many keys for each thread, handing them over costs more than it saves: as many as the
/// store it is compared with.
const MIN_KEYS_PER_THREAD: usize = 16;

/// What a general database does for the set. Several threads read it at once.
pub trait KeyValueDatabase: Send + Sync {
    /// Adds coins whose keys come in increasing order, after all those of the database.
    ///
    /// # Errors
    ///
    /// The database fails.
    fn load_sorted(&mut self, coins: &[StoredCoin]) -> Result<(), String>;

    /// The values at `keys`, in their order.
    ///
    /// # Errors
    ///
    /// The database fails.
    fn get_all(&self, keys: &[Key]) -> Result<Vec<Option<Vec<u8>>>, String>;

    /// Gives every key and its value to `visit`, in the order of the keys.
    ///
    /// # Errors
    ///
    /// The database fails, or `visit`.
    fn for_each(&self, visit: &mut EntryVisitor<'_>) -> Result<(), String>;

    /// Puts and deletes, all or none of them. Not synced.
    ///
    /// # Errors
    ///
    /// The database fails: nothing is written.
    fn write_all(&mut self, changes: &[Change]) -> Result<(), String>;

    /// Reads every page and checks it, if the database has a call for it; whether it has one.
    ///
    /// # Errors
    ///
    /// A page is damaged, or the database fails.
    fn check_every_page(&mut self) -> Result<bool, String> {
        Ok(false)
    }

    /// Waits for what the database does on its own threads.
    ///
    /// # Errors
    ///
    /// The database fails.
    fn finish_background_work(&mut self) -> Result<(), String> {
        Ok(())
    }

    /// Makes everything written so far durable.
    ///
    /// # Errors
    ///
    /// The database fails.
    fn sync(&mut self) -> Result<(), String>;
}

/// A database that keeps its files in a directory.
pub trait OpenDatabase: KeyValueDatabase + Sized {
    /// The database of `directory`, made if there is none, with a cache of `cache_bytes` if it has
    /// one of its own.
    ///
    /// # Errors
    ///
    /// The database cannot be opened.
    fn open(directory: &Path, cache_bytes: usize) -> Result<Self, String>;

    /// The same, with the cache the database takes when it is not told.
    ///
    /// # Errors
    ///
    /// The database cannot be opened.
    fn open_as_it_comes(directory: &Path) -> Result<Self, String>;
}

/// The coins kept in `Database`.
pub struct KeyValueCoins<Database> {
    database: Database,
    coin_count: usize,
    readers: ThreadPool,
}

/// What a block sees: its own changes, over what the database held.
#[derive(Default)]
struct BlockView {
    values: HashMap<Key, Option<Vec<u8>>>,
    changed: Vec<Key>,
    count_change: isize,
}

impl BlockView {
    fn take(&mut self, outpoint: &OutPoint) -> Result<Option<Coin>, ApplyError> {
        let key = key_of(outpoint);
        let value = self.values.insert(key, None).flatten();
        self.changed.push(key);
        self.count_change -= isize::from(value.is_some());
        value.as_deref().map(coin_of).transpose()
    }

    fn put(&mut self, outpoint: &OutPoint, coin: &Coin) -> Result<Option<Coin>, ApplyError> {
        let key = key_of(outpoint);
        let previous = self.values.insert(key, Some(value_of(coin))).flatten();
        self.changed.push(key);
        self.count_change += isize::from(previous.is_none());
        previous.as_deref().map(coin_of).transpose()
    }

    fn apply(
        &mut self,
        transaction_position: usize,
        transaction: &TransactionChanges,
        spent_coins: &mut SpentCoins,
    ) -> Result<(), ApplyError> {
        for outpoint in &transaction.spent {
            let coin = self.take(outpoint)?.ok_or(ApplyError::MissingCoin {
                outpoint: *outpoint,
                transaction_position,
            })?;
            spent_coins.spent.push((*outpoint, coin));
        }
        for creation in &transaction.created {
            if !is_unspendable(&creation.coin.script_pubkey) {
                self.create(creation, transaction_position, spent_coins)?;
            }
        }
        Ok(())
    }

    fn create(
        &mut self,
        creation: &CoinCreation,
        transaction_position: usize,
        spent_coins: &mut SpentCoins,
    ) -> Result<(), ApplyError> {
        creation.check_amount()?;
        let outpoint = creation.outpoint;
        let Some(replaced) = self.put(&outpoint, &creation.coin)? else {
            return Ok(());
        };
        if creation.rule == CreationRule::MustBeNew {
            return Err(ApplyError::DuplicateCoin {
                outpoint,
                transaction_position,
            });
        }
        spent_coins.replaced.push((outpoint, replaced));
        Ok(())
    }

    fn undo(
        &mut self,
        transaction: &TransactionChanges,
        undo: &mut UndoCursor<'_>,
    ) -> Result<(), ApplyError> {
        for creation in transaction.created.iter().rev() {
            if is_unspendable(&creation.coin.script_pubkey) {
                continue;
            }
            let outpoint = creation.outpoint;
            if self.take(&outpoint)?.as_ref() != Some(&creation.coin) {
                return Err(ApplyError::UndoMismatch { outpoint });
            }
            if let Some(coin) = undo.take_replaced(&outpoint)? {
                self.put(&outpoint, &coin)?;
            }
        }
        for outpoint in transaction.spent.iter().rev() {
            let coin = undo.take_spent(outpoint)?;
            if self.put(outpoint, &coin)?.is_some() {
                return Err(ApplyError::UndoMismatch {
                    outpoint: *outpoint,
                });
            }
        }
        Ok(())
    }
}

impl<Database: KeyValueDatabase> KeyValueCoins<Database> {
    /// The `coin_count` coins that `database` holds, read by `reading_threads` threads.
    ///
    /// # Errors
    ///
    /// The threads cannot be started.
    pub fn new(
        database: Database,
        coin_count: usize,
        reading_threads: usize,
    ) -> Result<KeyValueCoins<Database>, String> {
        let readers = ThreadPoolBuilder::new()
            .num_threads(reading_threads)
            .build()
            .map_err(|error| error.to_string())?;
        Ok(KeyValueCoins {
            database,
            coin_count,
            readers,
        })
    }

    /// Loads coins known to be new, in the order of their outpoints, after those already loaded:
    /// their keys and values are made by every thread, and the database takes as many as it can use.
    ///
    /// # Errors
    ///
    /// The database fails.
    pub fn load_sorted(&mut self, coins: &[(OutPoint, Coin)]) -> Result<(), String> {
        let database = &mut self.database;
        self.readers.install(|| {
            let stored_coins: Vec<StoredCoin> = coins
                .par_iter()
                .map(|(outpoint, coin)| (key_of(outpoint), value_of(coin)))
                .collect();
            database.load_sorted(&stored_coins)
        })?;
        self.coin_count += coins.len();
        Ok(())
    }

    /// Gives every coin to `visit`, in the order of the outpoints.
    ///
    /// # Errors
    ///
    /// The database fails, or a key or a value is not one of a coin.
    pub fn for_each_coin(&self, visit: &mut dyn FnMut(&OutPoint, &Coin)) -> Result<(), String> {
        self.database.for_each(&mut |key, value| {
            let coin = coin_of(value).map_err(|error| error.to_string())?;
            visit(&outpoint_of(key)?, &coin);
            Ok(())
        })
    }

    /// Reads every page and checks it, if the database has a call for it; whether it has one.
    ///
    /// # Errors
    ///
    /// A page is damaged, or the database fails.
    pub fn check_every_page(&mut self) -> Result<bool, String> {
        self.database.check_every_page()
    }

    /// Waits for what the database does on its own threads.
    ///
    /// # Errors
    ///
    /// The database fails.
    pub fn finish_background_work(&mut self) -> Result<(), String> {
        self.database.finish_background_work()
    }

    /// Makes everything durable.
    ///
    /// # Errors
    ///
    /// The database fails.
    pub fn sync(&mut self) -> Result<(), String> {
        self.database.sync()
    }

    /// The coins at `outpoints`, in their order, read by the thread that asks.
    ///
    /// # Errors
    ///
    /// The database fails.
    pub fn coins_alone(&self, outpoints: &[OutPoint]) -> Result<Vec<Option<Coin>>, ApplyError> {
        let keys: Vec<Key> = outpoints.iter().map(key_of).collect();
        let values = self.database.get_all(&keys).map_err(storage)?;
        values
            .iter()
            .map(|value| value.as_deref().map(coin_of).transpose())
            .collect()
    }

    /// The coins at `outpoints`, in their order, read by every reading thread.
    ///
    /// # Errors
    ///
    /// The database fails.
    pub fn coins_together(&self, outpoints: &[OutPoint]) -> Result<Vec<Option<Coin>>, ApplyError> {
        self.read_together(outpoints, |part| self.coins_alone(part))
    }

    /// What `read` gives for each of `items`, in their order, each thread reading a part of them.
    fn read_together<Item: Sync, Answer: Send>(
        &self,
        items: &[Item],
        read: impl Fn(&[Item]) -> Result<Vec<Answer>, ApplyError> + Send + Sync,
    ) -> Result<Vec<Answer>, ApplyError> {
        let thread_count = self.readers.current_num_threads();
        let part_size = items.len().div_ceil(thread_count).max(MIN_KEYS_PER_THREAD);
        if items.len() <= part_size {
            return read(items);
        }
        let parts: Vec<Vec<Answer>> = self.readers.install(|| {
            items
                .par_chunks(part_size)
                .map(read)
                .collect::<Result<_, _>>()
        })?;
        Ok(parts.into_iter().flatten().collect())
    }

    /// Everything the database holds at the outpoints of `changes`.
    fn view_of(&self, changes: &BlockChanges) -> Result<BlockView, ApplyError> {
        let mut keys = Vec::new();
        for transaction in &changes.transactions {
            keys.extend(transaction.spent.iter().map(key_of));
            let created = transaction.created.iter();
            keys.extend(created.map(|creation| key_of(&creation.outpoint)));
        }
        let values =
            self.read_together(&keys, |part| self.database.get_all(part).map_err(storage))?;
        Ok(BlockView {
            values: keys.into_iter().zip(values).collect(),
            ..BlockView::default()
        })
    }

    /// Writes the last word of the block on each key it changed.
    fn commit(&mut self, mut view: BlockView) -> Result<(), ApplyError> {
        view.changed.sort_unstable();
        view.changed.dedup();
        let mut changes = Vec::with_capacity(view.changed.len());
        for key in view.changed {
            changes.push((key, view.values.remove(&key).flatten()));
        }
        self.database.write_all(&changes).map_err(storage)?;
        self.coin_count = self.coin_count.saturating_add_signed(view.count_change);
        Ok(())
    }
}

impl<Database: KeyValueDatabase> UtxoStore for KeyValueCoins<Database> {
    fn apply_block(&mut self, changes: &BlockChanges) -> Result<SpentCoins, ApplyError> {
        let mut view = self.view_of(changes)?;
        let mut spent_coins = SpentCoins::default();
        for (transaction_position, transaction) in changes.transactions.iter().enumerate() {
            view.apply(transaction_position, transaction, &mut spent_coins)?;
        }
        self.commit(view)?;
        Ok(spent_coins)
    }

    fn undo_block(
        &mut self,
        changes: &BlockChanges,
        spent_coins: &SpentCoins,
    ) -> Result<(), ApplyError> {
        let mut view = self.view_of(changes)?;
        let mut undo = UndoCursor::of_block(changes, spent_coins);
        for transaction in changes.transactions.iter().rev() {
            view.undo(transaction, &mut undo)?;
        }
        undo.expect_end()?;
        self.commit(view)
    }

    fn coin(&self, outpoint: &OutPoint) -> Result<Option<Coin>, ApplyError> {
        let found = self.coins_alone(std::slice::from_ref(outpoint))?;
        Ok(found.into_iter().next().flatten())
    }

    fn coin_count(&self) -> usize {
        self.coin_count
    }
}

fn storage(description: String) -> ApplyError {
    ApplyError::Storage { description }
}

fn key_of(outpoint: &OutPoint) -> Key {
    let mut key = [0; TXID_SIZE_BYTES + 4];
    let (txid, output_index) = key.split_at_mut(TXID_SIZE_BYTES);
    txid.copy_from_slice(&outpoint.txid);
    output_index.copy_from_slice(&outpoint.output_index.to_be_bytes());
    key
}

fn outpoint_of(key: &[u8]) -> Result<OutPoint, String> {
    let no_outpoint = || format!("a key of {} bytes is no outpoint", key.len());
    let (txid, output_index) = key.split_first_chunk().ok_or_else(no_outpoint)?;
    Ok(OutPoint {
        txid: *txid,
        output_index: u32::from_be_bytes(output_index.try_into().map_err(|_| no_outpoint())?),
    })
}

fn value_of(coin: &Coin) -> Vec<u8> {
    let mut value = Vec::with_capacity(HEADER_SIZE_BYTES + coin.script_pubkey.len());
    let height_code = (coin.height << 1) | u32::from(coin.is_coinbase);
    value.extend_from_slice(&height_code.to_le_bytes());
    value.extend_from_slice(&coin.amount_sats.to_le_bytes());
    value.extend_from_slice(&coin.script_pubkey);
    value
}

fn coin_of(value: &[u8]) -> Result<Coin, ApplyError> {
    let too_short = || storage(format!("a value of {} bytes is no coin", value.len()));
    let (height_code, rest) = value.split_first_chunk::<4>().ok_or_else(too_short)?;
    let (amount, script_pubkey) = rest.split_first_chunk::<8>().ok_or_else(too_short)?;
    let height_code = u32::from_le_bytes(*height_code);
    Ok(Coin {
        height: height_code >> 1,
        is_coinbase: height_code & 1 == 1,
        amount_sats: u64::from_le_bytes(*amount),
        script_pubkey: script_pubkey.into(),
    })
}
