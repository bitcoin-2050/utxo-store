// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a block does to the set, read from the block itself.

use std::fmt;

use bitcoin2050_primitives::{BlockHash, BlockView, Hash256, TransactionView, Txid};

use crate::contract::{
    BlockChanges, Coin, CoinCreation, CreationRule, OutPoint, TransactionChanges,
};
use crate::engine::BlockTag;

/// An output that writes an amount below zero, which bytes can and no valid block does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegativeAmount {
    /// The output.
    pub outpoint: OutPoint,
    /// Its amount.
    pub amount_sats: i64,
}

impl fmt::Display for NegativeAmount {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let outpoint = bitcoin2050_primitives::OutPoint::from(self.outpoint);
        write!(
            formatter,
            "output {} of transaction {} is of {} satoshis",
            outpoint.output_index, outpoint.txid, self.amount_sats
        )
    }
}

impl std::error::Error for NegativeAmount {}

impl BlockChanges {
    /// What `block`, at `height`, spends and creates.
    ///
    /// `coinbase_rule` is [`CreationRule::MustBeNew`], but for two blocks of the main network, 91,842 and 91,880,
    /// whose coinbases repeat earlier ones: [`CreationRule::MayReplaceExisting`]. The outputs that nobody can
    /// spend are listed as the others are: the store leaves them out by itself.
    ///
    /// Nothing is checked here: give it blocks that you have validated.
    ///
    /// # Errors
    ///
    /// [`NegativeAmount`], for the first output that has one.
    pub fn of_block(
        block: &BlockView<'_>,
        height: u32,
        coinbase_rule: CreationRule,
    ) -> Result<BlockChanges, NegativeAmount> {
        let identifiers = block.transaction_identifiers();
        let mut transactions = Vec::with_capacity(block.transactions.len());
        let named = block.transactions.iter().zip(identifiers);
        for (position, (transaction, names)) in named.enumerate() {
            let origin = CoinOrigin {
                height,
                is_coinbase: position == 0,
                rule: if position == 0 {
                    coinbase_rule
                } else {
                    CreationRule::MustBeNew
                },
            };
            transactions.push(TransactionChanges {
                spent: outputs_spent_by(transaction, origin),
                created: coins_created_by(transaction, names.txid, origin)?,
            });
        }
        Ok(BlockChanges { transactions })
    }
}

/// Where the coins of a transaction come from.
#[derive(Clone, Copy)]
struct CoinOrigin {
    height: u32,
    is_coinbase: bool,
    rule: CreationRule,
}

/// The one input of a coinbase names no output.
fn outputs_spent_by(transaction: &TransactionView<'_>, origin: CoinOrigin) -> Vec<OutPoint> {
    if origin.is_coinbase {
        return Vec::new();
    }
    let inputs = transaction.inputs().iter();
    inputs
        .map(|input| OutPoint::from(input.previous_output()))
        .collect()
}

fn coins_created_by(
    transaction: &TransactionView<'_>,
    txid: Txid,
    origin: CoinOrigin,
) -> Result<Vec<CoinCreation>, NegativeAmount> {
    let mut created = Vec::with_capacity(transaction.outputs().len());
    for (output_index, output) in (0_u32..).zip(transaction.outputs()) {
        let outpoint = OutPoint {
            txid: *txid.as_hash().as_bytes(),
            output_index,
        };
        let amount_sats = output.value().0;
        let coin = Coin {
            height: origin.height,
            is_coinbase: origin.is_coinbase,
            amount_sats: u64::try_from(amount_sats).map_err(|_| NegativeAmount {
                outpoint,
                amount_sats,
            })?,
            script_pubkey: output.script_pubkey().into(),
        };
        created.push(CoinCreation {
            outpoint,
            coin,
            rule: origin.rule,
        });
    }
    Ok(created)
}

impl BlockTag {
    /// The tag of the block called `block_hash`, at `height`.
    #[must_use]
    pub fn of_block(height: u32, block_hash: &BlockHash) -> BlockTag {
        BlockTag {
            height,
            block_hash: *block_hash.as_hash().as_bytes(),
        }
    }
}

impl fmt::Display for BlockTag {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let block_hash = Hash256::from_bytes(self.block_hash).to_display_hex();
        write!(formatter, "block {} ({block_hash})", self.height)
    }
}
