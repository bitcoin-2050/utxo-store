// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What every set of coins does: apply a block, undo it, find a coin.

use std::fmt;
use std::ops::RangeInclusive;

use bitcoin2050_primitives::constants::{self, MAX_SCRIPT_SIZE_BYTES};
use bitcoin2050_primitives::{Hash256, ScriptBytes, Txid};

use crate::engine::BlockTag;

/// `OP_RETURN`: a script starting with it can never be spent.
const OP_RETURN: u8 = 0x6a;
/// 21 million coins, in satoshis.
const MAX_MONEY_SATS: u64 = constants::MAX_MONEY_SATS.cast_unsigned();
/// Bytes of a txid.
pub(crate) const TXID_SIZE_BYTES: usize = 32;

/// Whether an output can never be spent: its script starts with `OP_RETURN`, or is longer than
/// the longest script the interpreter runs, 10,000 bytes. No node keeps such an
/// output in its set.
#[must_use]
pub fn is_unspendable(script_pubkey: &[u8]) -> bool {
    starts_with_op_return(script_pubkey) || script_pubkey.len() > MAX_SCRIPT_SIZE_BYTES
}

/// Whether a script says, by its first byte, that nobody can spend its output.
pub(crate) fn starts_with_op_return(script_pubkey: &[u8]) -> bool {
    script_pubkey.first() == Some(&OP_RETURN)
}

/// Identifies an output: the transaction that created it and its position.
///
/// The same as [`bitcoin2050_primitives::OutPoint`], with the txid as plain bytes: it is the key
/// of the tables. Each converts into the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OutPoint {
    /// Identifier of the creating transaction, in its internal byte order.
    pub txid: [u8; 32],
    /// Position of the output in that transaction.
    pub output_index: u32,
}

impl From<bitcoin2050_primitives::OutPoint> for OutPoint {
    fn from(outpoint: bitcoin2050_primitives::OutPoint) -> OutPoint {
        OutPoint {
            txid: *outpoint.txid.as_hash().as_bytes(),
            output_index: outpoint.output_index,
        }
    }
}

impl From<OutPoint> for bitcoin2050_primitives::OutPoint {
    fn from(outpoint: OutPoint) -> bitcoin2050_primitives::OutPoint {
        bitcoin2050_primitives::OutPoint {
            txid: Txid::from_hash(Hash256::from_bytes(outpoint.txid)),
            output_index: outpoint.output_index,
        }
    }
}

impl OutPoint {
    /// The outpoints whose txid starts with `prefix`, for a walk of these alone: every output of a transaction
    /// for its whole txid, every row of a customer when you name your rows by the customer first. Of a prefix
    /// longer than a txid, its first 32 bytes serve.
    #[must_use]
    pub fn starting_with(prefix: &[u8]) -> RangeInclusive<OutPoint> {
        let filled_with = |filler: u8, output_index: u32| {
            let mut txid = [filler; TXID_SIZE_BYTES];
            for (byte, given) in txid.iter_mut().zip(prefix) {
                *byte = *given;
            }
            OutPoint { txid, output_index }
        };
        filled_with(0, 0)..=filled_with(u8::MAX, u32::MAX)
    }
}

/// `txid:index`, the txid as explorers show it.
impl fmt::Display for OutPoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let txid = Hash256::from_bytes(self.txid).to_display_hex();
        write!(formatter, "{txid}:{}", self.output_index)
    }
}

/// An unspent output, and what consensus needs to know about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coin {
    /// Height of the block that created it.
    pub height: u32,
    /// Whether a coinbase created it: it can then be spent only 100 blocks later.
    pub is_coinbase: bool,
    /// Value, in satoshis.
    pub amount_sats: u64,
    /// The locking script, as in the transaction.
    pub script_pubkey: ScriptBytes,
}

/// Whether a creation may replace an unspent output with the same outpoint.
///
/// Only two blocks of mainnet ever did, 91,842 and 91,880: their coinbases have the txids of
/// earlier ones, and replaced their outputs. BIP30 forbids it since, and names these two. The
/// caller says so explicitly; every other creation must be new.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreationRule {
    /// Every creation but the two historical duplicates.
    MustBeNew,
    /// Only for the coinbases of the two exceptions to BIP30.
    MayReplaceExisting,
}

/// One output created by a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoinCreation {
    /// The output created.
    pub outpoint: OutPoint,
    /// What it holds.
    pub coin: Coin,
    /// Whether it may replace an unspent output.
    pub rule: CreationRule,
}

impl CoinCreation {
    /// Refuses an amount that no block can create. Every store checks it before it takes the coin.
    ///
    /// # Errors
    ///
    /// [`ApplyError::AmountAboveMaxMoney`].
    pub fn check_amount(&self) -> Result<(), ApplyError> {
        let amount_sats = self.coin.amount_sats;
        if amount_sats > MAX_MONEY_SATS {
            return Err(ApplyError::AmountAboveMaxMoney {
                outpoint: self.outpoint,
                amount_sats,
            });
        }
        Ok(())
    }
}

/// Whether a set can hold `coin`.
pub(crate) fn is_storable(coin: &Coin) -> bool {
    coin.amount_sats <= MAX_MONEY_SATS && !is_unspendable(&coin.script_pubkey)
}

/// What one transaction does to the set: the outputs it spends, then those it creates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransactionChanges {
    /// The outputs spent, in input order.
    pub spent: Vec<OutPoint>,
    /// The outputs created, in output order.
    pub created: Vec<CoinCreation>,
}

/// What a block does to the set, transaction by transaction, in block order: an output created
/// earlier in the block can be spent later in the same block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockChanges {
    /// The transactions of the block, in block order.
    pub transactions: Vec<TransactionChanges>,
}

impl BlockChanges {
    /// Whether the block spends `outpoint` twice, without creating it again in between.
    ///
    /// The second time, the output is no longer in the set: the answer is [`ApplyError::MissingCoin`], as for
    /// one that never was. This tells the two apart, for a program that has to say which it is.
    #[must_use]
    pub fn spends_twice(&self, outpoint: &OutPoint) -> bool {
        let mut is_spent = false;
        for transaction in &self.transactions {
            for spent in &transaction.spent {
                if spent == outpoint && std::mem::replace(&mut is_spent, true) {
                    return true;
                }
            }
            let mut created = transaction.created.iter();
            is_spent &= !created.any(|creation| creation.outpoint == *outpoint);
        }
        false
    }
}

/// What undoing a block needs: the coins it spent, and the coins its creations replaced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpentCoins {
    /// The coins spent, in the order the block spent them.
    pub spent: Vec<(OutPoint, Coin)>,
    /// The unspent coins that creations replaced, in block order: the two exceptions to BIP30
    /// only. Undo such a block without them, and the coins replaced do not come back.
    pub replaced: Vec<(OutPoint, Coin)>,
}

/// Why a block was not applied or undone.
///
/// A store on disk that answers [`ApplyError::Storage`] to a block, or to an undo, has stopped: it
/// refuses every call after it. Open it again, it goes back to its last durable state. A coin that
/// could not be read, on the other hand, stops nothing: only the answer is missing.
///
/// After any other error the set is exactly as it was, and goes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    /// A transaction spends an output that is not in the set, or no longer: the block has spent it already
    /// when [`BlockChanges::spends_twice`] says so.
    MissingCoin {
        /// The output spent.
        outpoint: OutPoint,
        /// Position of the spending transaction in the block.
        transaction_position: usize,
    },
    /// A creation that must be new finds an unspent output with the same outpoint.
    DuplicateCoin {
        /// The output created.
        outpoint: OutPoint,
        /// Position of the creating transaction in the block.
        transaction_position: usize,
    },
    /// A transaction creates an output of more than 21 million coins: nobody validated the block.
    AmountAboveMaxMoney {
        /// The output created.
        outpoint: OutPoint,
        /// Its amount.
        amount_sats: u64,
    },
    /// Undoing a block finds a created output gone, or another coin in its place; a coin it would
    /// put back already there; or coins to put back that are not one for each output the block
    /// spent and replaced.
    ///
    /// The amount, the height and the script of a coin to put back are taken as given: the set no
    /// longer holds it, and has nothing to compare them with. [`SpentCoins::to_bytes`] keeps them
    /// with a checksum.
    UndoMismatch {
        /// The first output where the set and the undo data disagree.
        outpoint: OutPoint,
    },
    /// The block to undo is not the last one applied. Undone all the same, the blocks after it would stay without it.
    NotTheLastBlock(Box<UndoOutOfTurn>),
    /// The storage failed: the disk, or a damaged record.
    Storage {
        /// What failed, where and why.
        description: String,
    },
}

/// The two blocks of [`ApplyError::NotTheLastBlock`]: apart, so that every result with an [`ApplyError`] stays small.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UndoOutOfTurn {
    /// The block to undo.
    pub asked: BlockTag,
    /// The block that the set stands after.
    pub last: BlockTag,
}

impl fmt::Display for ApplyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApplyError::MissingCoin {
                outpoint,
                transaction_position,
            } => write!(
                formatter,
                "transaction {transaction_position} spends {outpoint}, which is not in the set"
            ),
            ApplyError::DuplicateCoin {
                outpoint,
                transaction_position,
            } => write!(
                formatter,
                "transaction {transaction_position} creates {outpoint}, which is already unspent"
            ),
            ApplyError::AmountAboveMaxMoney {
                outpoint,
                amount_sats,
            } => write!(
                formatter,
                "output {outpoint} of {amount_sats} satoshis, above 21 million coins"
            ),
            ApplyError::UndoMismatch { outpoint } => {
                write!(
                    formatter,
                    "the undo data does not match the set at {outpoint}"
                )
            }
            ApplyError::NotTheLastBlock(blocks) => write!(
                formatter,
                "{} cannot be undone: the last one applied is {}",
                blocks.asked, blocks.last
            ),
            ApplyError::Storage { description } => write!(formatter, "storage: {description}"),
        }
    }
}

impl std::error::Error for ApplyError {}

/// A set of unspent coins that follows the chain, block by block.
///
/// A block is applied whole or not at all, transaction by transaction, spends before creations.
/// Outputs that can never be spent ([`is_unspendable`]) never enter the set.
///
/// A store of your own refuses the same blocks, and the same undos, with
/// [`CoinCreation::check_amount`] and [`UndoCursor`](crate::UndoCursor).
pub trait UtxoStore {
    /// Applies a block, and returns what undoing it needs.
    ///
    /// # Errors
    ///
    /// [`ApplyError::MissingCoin`], [`ApplyError::DuplicateCoin`] or
    /// [`ApplyError::AmountAboveMaxMoney`]: the set is unchanged. [`ApplyError::Storage`]: the
    /// store stops.
    fn apply_block(&mut self, changes: &BlockChanges) -> Result<SpentCoins, ApplyError>;

    /// Undoes the last block applied, from what [`UtxoStore::apply_block`] returned.
    ///
    /// The set knows the coins, and not the blocks: one that shares no coin with those after it is
    /// undone before them without an error. [`UtxoStore::undo_tagged_block`] says which block it is.
    ///
    /// # Errors
    ///
    /// [`ApplyError::UndoMismatch`]: the set does not hold what this block left, or the coins are
    /// not one for each output that it spent; the set is unchanged. [`ApplyError::Storage`]: the
    /// store stops.
    fn undo_block(
        &mut self,
        changes: &BlockChanges,
        spent_coins: &SpentCoins,
    ) -> Result<(), ApplyError>;

    /// [`UtxoStore::apply_block`], for a caller who knows the block: a store that says which block it stands
    /// after keeps `tag`. By default it is left out.
    ///
    /// # Errors
    ///
    /// Those of [`UtxoStore::apply_block`].
    fn apply_tagged_block(
        &mut self,
        changes: &BlockChanges,
        _tag: BlockTag,
    ) -> Result<SpentCoins, ApplyError> {
        self.apply_block(changes)
    }

    /// [`UtxoStore::undo_block`] for the block `_tag`; the set then stands after `_tag_before`. A store that keeps tags
    /// refuses a block that is not its last one. By default both are left out.
    ///
    /// # Errors
    ///
    /// Those of [`UtxoStore::undo_block`], and [`ApplyError::NotTheLastBlock`].
    fn undo_tagged_block(
        &mut self,
        changes: &BlockChanges,
        spent_coins: &SpentCoins,
        _tag: BlockTag,
        _tag_before: BlockTag,
    ) -> Result<(), ApplyError> {
        self.undo_block(changes, spent_coins)
    }

    /// The unspent output at `outpoint`, if any.
    ///
    /// # Errors
    ///
    /// [`ApplyError::Storage`]: the storage cannot be read. A coin that could not be read is
    /// never said to be absent.
    fn coin(&self, outpoint: &OutPoint) -> Result<Option<Coin>, ApplyError>;

    /// Number of unspent outputs.
    fn coin_count(&self) -> usize;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outpoint() -> OutPoint {
        let mut txid = [0; 32];
        txid[31] = 0xab;
        OutPoint {
            txid,
            output_index: 3,
        }
    }

    /// Whoever applies blocks returns it from every function: a large one is copied at each return.
    #[test]
    fn derived_an_error_takes_no_more_than_a_cache_line() {
        const CACHE_LINE_BYTES: usize = 64;

        assert!(size_of::<ApplyError>() <= CACHE_LINE_BYTES);
    }

    #[test]
    fn inverse_an_outpoint_converts_to_the_other_type_and_back() {
        let converted = bitcoin2050_primitives::OutPoint::from(outpoint());
        assert_eq!(converted.output_index, 3);
        assert_eq!(OutPoint::from(converted), outpoint());
    }

    #[test]
    fn derived_an_outpoint_is_shown_as_explorers_show_it() {
        assert_eq!(
            outpoint().to_string(),
            format!("ab{}:3", "00".repeat(31)),
            "the last byte in memory comes first"
        );
    }

    #[test]
    fn derived_errors_name_the_output_and_the_transaction() {
        let missing = ApplyError::MissingCoin {
            outpoint: outpoint(),
            transaction_position: 12,
        };
        assert_eq!(
            missing.to_string(),
            format!(
                "transaction 12 spends {}, which is not in the set",
                outpoint()
            )
        );
    }

    #[test]
    fn breaking_only_op_return_and_oversized_scripts_are_unspendable() {
        assert!(is_unspendable(&[OP_RETURN]));
        assert!(is_unspendable(&vec![0x51; MAX_SCRIPT_SIZE_BYTES + 1]));
        assert!(!is_unspendable(&vec![0x51; MAX_SCRIPT_SIZE_BYTES]));
        assert!(!is_unspendable(&[]));
        assert!(!is_unspendable(&[0x51, OP_RETURN]));
    }
}
