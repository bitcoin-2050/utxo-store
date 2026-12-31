// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The coins that a block spent, kept in a file until somebody goes back.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use bitcoin2050_utxo_store::error::SpentCoinsError;
use bitcoin2050_utxo_store::test_support::content_checksum;
use bitcoin2050_utxo_store::{Coin, OutPoint, PageStore, SpentCoins};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, load_engine, small_options, walk,
};

const INITIAL_COINS: usize = 2_000;

fn two_coins() -> SpentCoins {
    let coin = |height: u32, is_coinbase: bool, script: &[u8]| Coin {
        height,
        is_coinbase,
        amount_sats: 5_000,
        script_pubkey: script.into(),
    };
    let outpoint = |byte: u8, output_index: u32| OutPoint {
        txid: [byte; 32],
        output_index,
    };
    SpentCoins {
        spent: vec![(outpoint(7, 1), coin(300, false, &[0x51]))],
        replaced: vec![(outpoint(8, 0), coin(200, true, b""))],
    }
}

/// These bytes with the checksum that they should have.
fn sealed(content: &[u8]) -> Vec<u8> {
    [content, &content_checksum(content).to_le_bytes()].concat()
}

/// A program applies blocks, keeps in files what they spent, and is closed. Started again, it goes back to the first
/// of them.
#[test]
fn passing_blocks_are_undone_after_the_program_started_again() {
    let directory = TestDirectory::new("undo-bytes");
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let mut store = load_engine(directory.path(), &generator, small_options());
    let mut kept = Vec::new();
    for _ in 0..6 {
        let coins_before = as_list(&generator.sorted_set);
        let tag_before = store.last_commit().tag;
        let (block, tag, _) = generator.next_block();
        let spent = store.apply_block_at(&block, tag).unwrap();
        assert_ne!(spent.spent, vec![], "a block that spends");
        kept.push((block, spent.to_bytes(), tag, tag_before, coins_before));
    }
    store.flush().unwrap();
    drop(store);

    let (mut reopened, _) = PageStore::open(directory.path(), small_options()).unwrap();
    for (block, bytes, tag, tag_before, coins_before) in kept.into_iter().rev() {
        let spent = SpentCoins::from_bytes(&bytes).unwrap();
        reopened
            .undo_block_at(&block, &spent, tag, tag_before)
            .unwrap();
        assert_eq!(walk(&reopened), coins_before);
    }
}

#[test]
fn breaking_bytes_changed_or_cut_anywhere_are_refused() {
    let sound = two_coins().to_bytes();
    for place in 0..sound.len() {
        let mut changed = sound.clone();
        changed[place] ^= 1;
        for damaged in [&changed[..], &sound[..place]] {
            let refusal = SpentCoins::from_bytes(damaged).unwrap_err();
            assert!(
                matches!(refusal, SpentCoinsError::Damaged { .. }),
                "{place}: {refusal}"
            );
        }
    }
}

/// What is wrong with the bytes is the cause of the error, for a program that shows causes.
#[test]
fn derived_bytes_that_stop_too_soon_give_their_cause() {
    use std::error::Error as _;

    let sound = two_coins().to_bytes();
    let without_its_last_script = sealed(&sound[..sound.len() - 8 - 1]);
    let refusal = SpentCoins::from_bytes(&without_its_last_script).unwrap_err();

    assert!(refusal.source().is_some(), "{refusal}");
    let damaged = SpentCoins::from_bytes(&sound[1..]).unwrap_err();
    assert!(damaged.source().is_none(), "{damaged}");
}

/// Bytes that something else wrote, with a checksum that is right.
#[test]
fn breaking_other_bytes_say_what_they_are_not() {
    let sound = two_coins().to_bytes();
    let content = &sound[..sound.len() - 8];
    let said = |forged: &[u8]| {
        SpentCoins::from_bytes(&sealed(forged))
            .unwrap_err()
            .to_string()
    };

    let mut other_form = content.to_vec();
    other_form[0] = 2;
    assert_eq!(
        said(&other_form),
        "coins that a block spent in the form 2, which this version does not know"
    );
    // The form, the count, the txid, the output, the height: then the byte of the coinbase.
    let mut other_flag = content.to_vec();
    other_flag[1 + 8 + 32 + 4 + 4] = 9;
    assert_eq!(
        said(&other_flag),
        "not the coins that a block spent: 9 where 0 or 1 is expected"
    );
    // A count of coins that no memory would hold.
    let lie = [&[1][..], &u64::MAX.to_le_bytes()].concat();
    assert!(said(&lie).starts_with("not the coins that a block spent: "));
    let too_long = [content, &[0]].concat();
    assert!(said(&too_long).starts_with("not the coins that a block spent: "));
    assert!(matches!(
        SpentCoins::from_bytes(b""),
        Err(SpentCoinsError::Damaged { stored: 0, .. })
    ));
}

/// Most blocks replace nothing, and the first ones spend nothing.
#[test]
fn neutral_a_block_that_spends_nothing_has_its_bytes_too() {
    let nothing = SpentCoins::default();
    let bytes = nothing.to_bytes();
    assert_eq!(bytes.len(), 1 + 8 + 8 + 8);
    assert_eq!(SpentCoins::from_bytes(&bytes), Ok(nothing));
}

#[test]
fn inverse_what_is_written_is_read_the_same() {
    let coins = two_coins();
    assert_eq!(SpentCoins::from_bytes(&coins.to_bytes()), Ok(coins));
}

/// These files are kept for years: the bytes never change.
#[test]
fn derived_the_bytes_are_those_that_the_page_describes() {
    let mut expected = vec![1];
    expected.extend(1_u64.to_le_bytes());
    expected.extend([7; 32]);
    expected.extend(1_u32.to_le_bytes());
    expected.extend(300_u32.to_le_bytes());
    expected.push(0);
    expected.extend(5_000_u64.to_le_bytes());
    expected.extend(1_u32.to_le_bytes());
    expected.push(0x51);
    expected.extend(1_u64.to_le_bytes());
    expected.extend([8; 32]);
    expected.extend(0_u32.to_le_bytes());
    expected.extend(200_u32.to_le_bytes());
    expected.push(1);
    expected.extend(5_000_u64.to_le_bytes());
    expected.extend(0_u32.to_le_bytes());
    assert_eq!(two_coins().to_bytes(), sealed(&expected));
}
