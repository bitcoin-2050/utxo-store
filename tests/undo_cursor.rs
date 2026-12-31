// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The coins that undo a block, taken backwards by a store of another's making: each is asked for by its
//! output, and what does not match is refused with the output it was asked for.

#![allow(
    clippy::unwrap_used,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

use bitcoin2050_utxo_store::{ApplyError, Coin, OutPoint, SpentCoins, UndoCursor};

const FIRST: OutPoint = output(1);
const SECOND: OutPoint = output(2);
const NOT_IN_THE_BLOCK: OutPoint = output(9);

const fn output(output_index: u32) -> OutPoint {
    OutPoint {
        txid: [7; 32],
        output_index,
    }
}

fn coin(amount_sats: u64) -> Coin {
    Coin {
        height: 5,
        is_coinbase: false,
        amount_sats,
        script_pubkey: vec![0x51].into(),
    }
}

/// `OP_RETURN` first: nobody can spend it, and no set holds it.
fn coin_no_set_holds() -> Coin {
    Coin {
        script_pubkey: vec![0x6a].into(),
        ..coin(1)
    }
}

fn spent(coins: &[(OutPoint, Coin)]) -> SpentCoins {
    SpentCoins {
        spent: coins.to_vec(),
        ..SpentCoins::default()
    }
}

fn replaced(coins: &[(OutPoint, Coin)]) -> SpentCoins {
    SpentCoins {
        replaced: coins.to_vec(),
        ..SpentCoins::default()
    }
}

fn mismatch_at(outpoint: OutPoint) -> ApplyError {
    ApplyError::UndoMismatch { outpoint }
}

#[test]
fn passing_the_coins_come_back_from_the_last_to_the_first() {
    let undo = spent(&[(FIRST, coin(10)), (SECOND, coin(20))]);
    let mut cursor = UndoCursor::new(&undo);
    assert_eq!(cursor.take_spent(&SECOND), Ok(coin(20)));
    assert_eq!(cursor.take_spent(&FIRST), Ok(coin(10)));
    assert_eq!(cursor.expect_end(), Ok(()));

    let replacing = replaced(&[(FIRST, coin(30))]);
    let mut replaced_coins = UndoCursor::new(&replacing);
    assert_eq!(replaced_coins.take_replaced(&FIRST), Ok(Some(coin(30))));
    assert_eq!(replaced_coins.expect_end(), Ok(()));
}

#[test]
fn breaking_a_coin_that_is_not_the_next_one_is_refused_and_stays() {
    let undo = spent(&[(FIRST, coin(10)), (SECOND, coin(20))]);
    let mut cursor = UndoCursor::new(&undo);
    assert_eq!(cursor.take_spent(&FIRST), Err(mismatch_at(FIRST)));
    assert_eq!(cursor.take_spent(&SECOND), Ok(coin(20)));
}

#[test]
fn breaking_one_coin_more_than_the_block_spent_is_refused() {
    let undo = SpentCoins::default();
    let mut cursor = UndoCursor::new(&undo);
    let refused = cursor.take_spent(&NOT_IN_THE_BLOCK);
    assert_eq!(refused, Err(mismatch_at(NOT_IN_THE_BLOCK)));
}

#[test]
fn breaking_a_coin_that_no_set_holds_is_refused() {
    let coins = [(FIRST, coin_no_set_holds())];
    let spent_coin = UndoCursor::new(&spent(&coins)).take_spent(&FIRST);
    assert_eq!(spent_coin, Err(mismatch_at(FIRST)));
    let replaced_coin = UndoCursor::new(&replaced(&coins)).take_replaced(&FIRST);
    assert_eq!(replaced_coin, Err(mismatch_at(FIRST)));
}

/// Most outputs replaced none: asking for one says so, and takes nothing.
#[test]
fn neutral_an_output_that_replaced_no_coin_takes_none() {
    let undo = replaced(&[(FIRST, coin(30))]);
    let mut cursor = UndoCursor::new(&undo);
    assert_eq!(cursor.take_replaced(&SECOND), Ok(None));
    assert_eq!(cursor.take_replaced(&FIRST), Ok(Some(coin(30))));
    assert_eq!(cursor.take_replaced(&FIRST), Ok(None));
}

/// Coins that nobody asked for are of another block, whichever list they are in.
#[test]
fn derived_a_coin_left_at_the_end_is_named() {
    for undo in [spent(&[(FIRST, coin(10))]), replaced(&[(FIRST, coin(30))])] {
        let refused = UndoCursor::new(&undo).expect_end();
        assert_eq!(refused, Err(mismatch_at(FIRST)));
    }
}
