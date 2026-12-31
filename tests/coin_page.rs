// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The coin page format: exact round trip, sharing, refusals with the exact error.

#![allow(
    clippy::unwrap_used,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

#[path = "support/coins.rs"]
mod coins;

use bitcoin2050_compact_encoding::{OutputScriptKind, classify_output_script};
use bitcoin2050_primitives::constants::MAX_SCRIPT_SIZE_BYTES;
use bitcoin2050_utxo_store::error::{
    AmountError, CoinPageDecodeError, CoinPageEncodeError, CoinPageStream, StreamReadError,
};
use bitcoin2050_utxo_store::test_support::{
    COIN_PAGE_FORMAT_VERSION, MAX_COIN_PAGE_SIZE_BYTES, SHARED_SCRIPT_CODE, StoredCoin,
    decode_coin_page, decode_coin_page_with_table, encode_coin_page, encode_coin_page_with_table,
    find_coin_in_page, find_coin_in_page_with_table,
};
use bitcoin2050_utxo_store::{Coin, OutPoint, ScriptTable};
use coins::{GATE_SEED, MAX_MONEY_SATS, SeededRandom, forged_container, generated_coins, leb128};

fn coin(txid_byte: u8, output_index: u32, height: u32, script_pubkey: Vec<u8>) -> StoredCoin {
    StoredCoin {
        outpoint: OutPoint {
            txid: [txid_byte; 32],
            output_index,
        },
        coin: Coin {
            height,
            is_coinbase: false,
            amount_sats: 1_000,
            script_pubkey: script_pubkey.into(),
        },
    }
}

fn p2wpkh() -> Vec<u8> {
    [&[0x00, 0x14][..], &[0x33; 20]].concat()
}

#[test]
fn passing_coins_of_one_transaction_share_txid_and_height() {
    let one_coin = encode_coin_page(&[coin(1, 0, 900_000, p2wpkh())]).unwrap();
    let three_coins = encode_coin_page(&[
        coin(1, 0, 900_000, p2wpkh()),
        coin(1, 1, 900_000, p2wpkh()),
        coin(1, 2, 900_000, p2wpkh()),
    ])
    .unwrap();
    // Each further coin costs its index, kind and amount, and its 20-byte payload: no txid,
    // no height (one stream length may grow by a byte).
    let further_coin_bytes = (three_coins.len() - one_coin.len()) / 2;
    assert!(
        further_coin_bytes <= 25,
        "{further_coin_bytes} bytes per further coin"
    );
}

#[test]
fn inverse_generated_coins_round_trip_exactly() {
    let mut random = SeededRandom::new(GATE_SEED);
    for case in 0..100 {
        let group_count = random.below(80);
        let coins = generated_coins(&mut random, group_count);
        let page = encode_coin_page(&coins).unwrap();
        assert_eq!(decode_coin_page(&page).unwrap(), coins, "case {case}");
    }
}

#[test]
fn neutral_order_is_kept_when_a_transaction_comes_back_later() {
    let coins = vec![
        coin(1, 3, 10, p2wpkh()),
        coin(2, 0, 11, Vec::new()),
        coin(1, 1, 10, vec![0x6a]),
    ];
    let page = encode_coin_page(&coins).unwrap();
    assert_eq!(decode_coin_page(&page).unwrap(), coins);
}

#[test]
fn breaking_amount_above_max_money_is_refused_with_its_coin() {
    let mut too_rich = coin(1, 0, 10, p2wpkh());
    too_rich.coin.amount_sats = MAX_MONEY_SATS + 1;
    assert_eq!(
        encode_coin_page(std::slice::from_ref(&too_rich)),
        Err(CoinPageEncodeError::Amount {
            outpoint: too_rich.outpoint,
            error: AmountError::AboveMaxMoney {
                amount_sats: MAX_MONEY_SATS + 1
            }
        })
    );
}

#[test]
fn breaking_script_above_max_script_size_is_refused_with_its_coin() {
    let unspendable = coin(1, 0, 10, vec![0x51; MAX_SCRIPT_SIZE_BYTES + 1]);
    assert_eq!(
        encode_coin_page(std::slice::from_ref(&unspendable)),
        Err(CoinPageEncodeError::ScriptAboveMaxSize {
            outpoint: unspendable.outpoint,
            size_bytes: MAX_SCRIPT_SIZE_BYTES + 1
        })
    );
}

#[test]
fn breaking_page_above_its_maximum_is_refused() {
    let coins: Vec<StoredCoin> = (0..8)
        .map(|position| coin(position, 0, 10, vec![0x51; MAX_SCRIPT_SIZE_BYTES]))
        .collect();
    let Err(CoinPageEncodeError::PageAboveMaxSize { size_bytes }) = encode_coin_page(&coins) else {
        panic!("eight coins of 10 000-byte scripts do not fit one page");
    };
    assert!(size_bytes > MAX_COIN_PAGE_SIZE_BYTES);
}

/// The largest page there may be is one: only a byte more is refused.
#[test]
fn neutral_a_page_of_exactly_its_maximum_is_encoded() {
    let page_with_last_script = |size_bytes: usize| {
        let mut coins: Vec<StoredCoin> = (0..6)
            .map(|position| coin(position, 0, 10, vec![0x51; MAX_SCRIPT_SIZE_BYTES]))
            .collect();
        coins.push(coin(6, 0, 10, vec![0x51; size_bytes]));
        encode_coin_page(&coins)
    };
    let room_bytes = MAX_COIN_PAGE_SIZE_BYTES - page_with_last_script(1_000).unwrap().len();
    let largest = page_with_last_script(1_000 + room_bytes).unwrap();
    assert_eq!(largest.len(), MAX_COIN_PAGE_SIZE_BYTES);
    assert_eq!(decode_coin_page(&largest).unwrap().len(), 7);
    let refused = Err(CoinPageEncodeError::PageAboveMaxSize {
        size_bytes: MAX_COIN_PAGE_SIZE_BYTES + 1,
    });
    assert_eq!(page_with_last_script(1_001 + room_bytes), refused);
}

/// A page whose structure stream is given, every other stream empty.
fn page_with_structure(structure: &[u8], txids: &[u8]) -> Vec<u8> {
    forged_container(COIN_PAGE_FORMAT_VERSION, &[structure, txids, &[], &[], &[]])
}

#[test]
fn breaking_forged_coin_count_is_refused_before_any_loop() {
    let structure = [leb128(1), leb128(1 << 41)].concat();
    assert_eq!(
        decode_coin_page(&page_with_structure(&structure, &[])),
        Err(CoinPageDecodeError::Stream(
            StreamReadError::CountAboveStreamBytes {
                stream: CoinPageStream::Structure,
                count: 1 << 40,
                available_bytes: 0
            }
        ))
    );
}

/// What no coin reads says that the page is not the one written, whichever stream it is in.
#[test]
fn breaking_a_byte_after_the_last_coin_is_refused_with_its_stream() {
    let structure = [leb128(1), leb128(2), leb128(20), leb128(0), vec![1]].concat();
    let streams = [
        structure,
        vec![7; 32],
        leb128(1),
        vec![0x33; 20],
        Vec::new(),
    ];
    let page_of = |parts: &[Vec<u8>; 5]| {
        forged_container(
            COIN_PAGE_FORMAT_VERSION,
            &parts.each_ref().map(Vec::as_slice),
        )
    };
    assert_eq!(decode_coin_page(&page_of(&streams)).unwrap().len(), 1);
    for (position, stream) in [
        CoinPageStream::Structure,
        CoinPageStream::Txids,
        CoinPageStream::Amounts,
        CoinPageStream::ScriptPayloads,
        CoinPageStream::Verbatim,
    ]
    .into_iter()
    .enumerate()
    {
        let mut longer = streams.clone();
        longer.get_mut(position).unwrap().push(0);
        let expected = CoinPageDecodeError::Stream(StreamReadError::UnconsumedBytes {
            stream,
            unread_bytes: 1,
        });
        assert_eq!(decode_coin_page(&page_of(&longer)), Err(expected));
    }
}

#[test]
fn breaking_empty_group_is_refused() {
    let structure = [leb128(1), leb128(0)].concat();
    assert_eq!(
        decode_coin_page(&page_with_structure(&structure, &[])),
        Err(CoinPageDecodeError::EmptyGroup)
    );
}

#[test]
fn breaking_unknown_script_kind_is_refused_with_its_code() {
    // Code 10 is the reference to the script table: 11 is the first code nothing uses.
    let structure = [leb128(1), leb128(2), leb128(20), leb128(0), vec![11]].concat();
    let amounts = leb128(1);
    let page = forged_container(
        COIN_PAGE_FORMAT_VERSION,
        &[&structure, &[0; 32], &amounts, &[], &[]],
    );
    assert_eq!(
        decode_coin_page(&page),
        Err(CoinPageDecodeError::UnknownOutputScriptKind { code: 11 })
    );
}

/// Heights are read as 64 bits, and kept on 32.
#[test]
fn breaking_a_height_above_32_bits_is_refused_with_its_code() {
    let height_code = 1 << 33;
    let structure = [
        leb128(1),
        leb128(2),
        leb128(height_code),
        leb128(0),
        vec![1],
    ]
    .concat();
    let page = forged_container(
        COIN_PAGE_FORMAT_VERSION,
        &[&structure, &[0; 32], &leb128(1), &[0x33; 20], &[]],
    );
    assert_eq!(
        decode_coin_page(&page),
        Err(CoinPageDecodeError::HeightAboveU32 { height_code })
    );
}

#[test]
fn breaking_verbatim_script_above_max_script_size_is_refused_before_reading_it() {
    let announced = u64::try_from(MAX_SCRIPT_SIZE_BYTES).unwrap() + 1;
    let structure = [
        leb128(1),
        leb128(2),
        leb128(20),
        leb128(0),
        vec![0],
        leb128(announced),
    ]
    .concat();
    let page = forged_container(
        COIN_PAGE_FORMAT_VERSION,
        &[&structure, &[0; 32], &leb128(1), &[], &[]],
    );
    assert_eq!(
        decode_coin_page(&page),
        Err(CoinPageDecodeError::ScriptAboveMaxSize {
            size_bytes: MAX_SCRIPT_SIZE_BYTES + 1
        })
    );
}

#[test]
fn derived_largest_storable_coin_fits_a_page() {
    let mut largest = coin(
        1,
        u32::MAX,
        u32::MAX >> 1,
        vec![0x51; MAX_SCRIPT_SIZE_BYTES],
    );
    largest.coin.amount_sats = MAX_MONEY_SATS - 1;
    let page = encode_coin_page(std::slice::from_ref(&largest)).unwrap();
    assert!(page.len() <= MAX_COIN_PAGE_SIZE_BYTES);
    assert_eq!(decode_coin_page(&page).unwrap(), vec![largest]);
}

#[test]
fn passing_each_coin_is_found_in_its_page_and_absent_ones_are_not() {
    let mut random = SeededRandom::new(GATE_SEED ^ 6);
    let coins = generated_coins(&mut random, 40);
    let page = encode_coin_page(&coins).unwrap();
    for stored in &coins {
        let found = find_coin_in_page(&page, &stored.outpoint).unwrap();
        assert_eq!(found.as_ref(), Some(&stored.coin));
    }
    let absent = OutPoint {
        txid: [0xee; 32],
        output_index: 0,
    };
    assert_eq!(find_coin_in_page(&page, &absent), Ok(None));
}

/// A page of the generated coins, its scripts in a table when `table` is given.
fn table_of_every_script(coins: &[StoredCoin]) -> ScriptTable {
    let mut table = ScriptTable::new();
    for stored in coins {
        let classified = classify_output_script(&stored.coin.script_pubkey);
        table
            .push(classified.kind, classified.stored_bytes)
            .unwrap();
    }
    table
}

#[test]
fn inverse_coins_come_back_through_the_script_table() {
    let mut random = SeededRandom::new(GATE_SEED ^ 8);
    let coins = generated_coins(&mut random, 50);
    let table = table_of_every_script(&coins);
    let page = encode_coin_page_with_table(&coins, &table).unwrap();
    assert_eq!(decode_coin_page_with_table(&page, &table).unwrap(), coins);
    for stored in &coins {
        let found = find_coin_in_page_with_table(&page, &table, &stored.outpoint).unwrap();
        assert_eq!(found.as_ref(), Some(&stored.coin));
    }
}

#[test]
fn passing_shared_scripts_make_the_page_smaller() {
    let shared_script = p2wpkh();
    let coins: Vec<StoredCoin> = (0..20)
        .map(|position| coin(position, 0, 10, shared_script.clone()))
        .collect();
    let table = table_of_every_script(&coins);
    let inline_page = encode_coin_page(&coins).unwrap();
    let shared_page = encode_coin_page_with_table(&coins, &table).unwrap();
    // Each coin trades a 20-byte payload for a one-byte entry number, and the payload
    // stream, now empty, has a one-byte length instead of the two bytes of 400.
    let payload_stream_length_saving = 1;
    assert_eq!(
        inline_page.len() - shared_page.len(),
        20 * 19 + payload_stream_length_saving
    );
}

#[test]
fn neutral_table_without_the_page_scripts_changes_nothing() {
    let mut random = SeededRandom::new(GATE_SEED ^ 9);
    let coins = generated_coins(&mut random, 20);
    let mut unrelated_table = ScriptTable::new();
    unrelated_table
        .push(OutputScriptKind::PayToTaproot, &[0xab; 32])
        .unwrap();
    assert_eq!(
        encode_coin_page_with_table(&coins, &unrelated_table).unwrap(),
        encode_coin_page(&coins).unwrap()
    );
}

#[test]
fn breaking_reference_without_table_or_to_a_missing_entry_is_refused() {
    let coins = vec![coin(1, 0, 10, p2wpkh())];
    let table = table_of_every_script(&coins);
    let page = encode_coin_page_with_table(&coins, &table).unwrap();
    assert_eq!(
        decode_coin_page(&page),
        Err(CoinPageDecodeError::SharedScriptWithoutTable { entry_number: 0 })
    );
    assert_eq!(
        decode_coin_page_with_table(&page, &ScriptTable::new()),
        Err(CoinPageDecodeError::UnknownSharedScript { entry_number: 0 })
    );
}

#[test]
fn derived_shared_code_follows_the_last_script_kind() {
    assert_eq!(OutputScriptKind::from_code(SHARED_SCRIPT_CODE), None);
    assert_eq!(
        OutputScriptKind::from_code(SHARED_SCRIPT_CODE - 1),
        Some(OutputScriptKind::PayToAnchor)
    );
}
