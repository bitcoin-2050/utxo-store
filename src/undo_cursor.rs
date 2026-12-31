// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What undoing a block needs, walked backwards as the undo goes: the coins must be those of the
//! block, one for each output it spent or replaced, and none more.

use std::collections::HashMap;

use crate::contract::{
    ApplyError, BlockChanges, Coin, OutPoint, SpentCoins, is_storable, is_unspendable,
};

/// The coins to put back while a block is undone, taken from the last one to the first, for a
/// [`UtxoStore`](crate::UtxoStore) of your own.
///
/// Go through the transactions backwards. For each, first take out what it created, backwards, and
/// put back what each output replaced ([`UndoCursor::take_replaced`]); then put back what it spent,
/// backwards ([`UndoCursor::take_spent`]). At the end, nothing is left ([`UndoCursor::expect_end`]).
/// On any error, leave the set as it was.
#[derive(Debug)]
pub struct UndoCursor<'undo> {
    spent: &'undo [(OutPoint, Coin)],
    replaced: &'undo [(OutPoint, Coin)],
    /// For each output created that can be spent, in block order, whether it replaced a coin. `None`: nothing was
    /// replaced, or the block is not known.
    has_replaced: Option<Vec<bool>>,
}

impl<'undo> UndoCursor<'undo> {
    /// The coins of `spent_coins`, none taken yet. When the block may create the same output twice, take
    /// [`UndoCursor::of_block`]: the coins alone do not say which of the two replaced one.
    #[must_use]
    pub fn new(spent_coins: &'undo SpentCoins) -> UndoCursor<'undo> {
        UndoCursor {
            spent: &spent_coins.spent,
            replaced: &spent_coins.replaced,
            has_replaced: None,
        }
    }

    /// The coins of `spent_coins`, none taken yet, to undo the block of these `changes`. Ask
    /// [`UndoCursor::take_replaced`] for each output that can be spent, and for no other.
    #[must_use]
    pub fn of_block(changes: &BlockChanges, spent_coins: &'undo SpentCoins) -> UndoCursor<'undo> {
        let is_nothing_replaced = spent_coins.replaced.is_empty();
        UndoCursor {
            has_replaced: (!is_nothing_replaced)
                .then(|| creations_that_replaced(changes, &spent_coins.replaced)),
            ..UndoCursor::new(spent_coins)
        }
    }

    /// The coin spent at `outpoint`, which must be the next one backwards.
    ///
    /// # Errors
    ///
    /// [`ApplyError::UndoMismatch`]: it is another output's, there is none left, or no set can hold
    /// it.
    pub fn take_spent(&mut self, outpoint: &OutPoint) -> Result<Coin, ApplyError> {
        let mismatch = ApplyError::UndoMismatch {
            outpoint: *outpoint,
        };
        let Some(((spent_outpoint, coin), earlier)) = self.spent.split_last() else {
            return Err(mismatch);
        };
        if spent_outpoint != outpoint || !is_storable(coin) {
            return Err(mismatch);
        }
        self.spent = earlier;
        Ok(coin.clone())
    }

    /// The coin that the output created at `outpoint` replaced, if it replaced one: it is then the
    /// next one backwards.
    ///
    /// # Errors
    ///
    /// [`ApplyError::UndoMismatch`]: no set can hold it.
    pub fn take_replaced(&mut self, outpoint: &OutPoint) -> Result<Option<Coin>, ApplyError> {
        let has_replaced = self.has_replaced.as_mut().and_then(Vec::pop);
        if has_replaced == Some(false) {
            return Ok(None);
        }
        let Some(((replaced_outpoint, coin), earlier)) = self.replaced.split_last() else {
            return Ok(None);
        };
        if replaced_outpoint != outpoint {
            return Ok(None);
        }
        if !is_storable(coin) {
            return Err(ApplyError::UndoMismatch {
                outpoint: *outpoint,
            });
        }
        self.replaced = earlier;
        Ok(Some(coin.clone()))
    }

    /// Checks that every coin was taken: one more is of another block.
    ///
    /// # Errors
    ///
    /// [`ApplyError::UndoMismatch`], at the output of a coin left.
    pub fn expect_end(&self) -> Result<(), ApplyError> {
        match self.spent.last().or(self.replaced.last()) {
            Some((outpoint, _)) => Err(ApplyError::UndoMismatch {
                outpoint: *outpoint,
            }),
            None => Ok(()),
        }
    }
}

/// What the block says of an output, beside its first creation: that one alone may have replaced a coin that was there
/// before the block.
#[derive(Default)]
struct OutputInBlock {
    /// Whether it is unspent at this point of the block; `None` until the block touches it.
    is_unspent: Option<bool>,
    /// The place of its creation, when nothing in the block touched it before.
    first_creation: Option<usize>,
    /// How many coins were replaced there, before the creations known to have replaced one are counted out.
    unexplained_count: usize,
}

/// For each output created that can be spent, in block order, whether it replaced a coin. A creation replaced one when
/// the output was unspent just before it. The block says so for all but the first creation of an output that nothing
/// spent before: that one replaced a coin if the others leave one of `replaced` unexplained.
fn creations_that_replaced(changes: &BlockChanges, replaced: &[(OutPoint, Coin)]) -> Vec<bool> {
    let mut outputs: HashMap<OutPoint, OutputInBlock> = HashMap::new();
    for (outpoint, _coin) in replaced {
        outputs.entry(*outpoint).or_default().unexplained_count += 1;
    }
    let mut has_replaced = Vec::new();
    for transaction in &changes.transactions {
        for outpoint in &transaction.spent {
            if let Some(output) = outputs.get_mut(outpoint) {
                output.is_unspent = Some(false);
            }
        }
        for creation in &transaction.created {
            if is_unspendable(&creation.coin.script_pubkey) {
                continue;
            }
            let place = has_replaced.len();
            let Some(output) = outputs.get_mut(&creation.outpoint) else {
                has_replaced.push(false);
                continue;
            };
            let was_unspent = output.is_unspent.replace(true);
            if was_unspent.is_none() {
                output.first_creation = Some(place);
            }
            let is_replacement = was_unspent == Some(true);
            if is_replacement {
                output.unexplained_count = output.unexplained_count.saturating_sub(1);
            }
            has_replaced.push(is_replacement);
        }
    }
    for output in outputs.values() {
        let first_place = output
            .first_creation
            .and_then(|place| has_replaced.get_mut(place));
        if let Some(first_has_replaced) = first_place {
            *first_has_replaced = output.unexplained_count > 0;
        }
    }
    has_replaced
}
