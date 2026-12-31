// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The coin page decoder on arbitrary bytes:
//!
//! - it never panics and never loops on a forged count;
//! - every page it accepts re-encodes (when its coins are storable) to a page that decodes
//!   to the same coins, and each of those coins is found by `find_coin_in_page` (the first
//!   occurrence of an outpoint, as the search returns it);
//! - when its txids are in order, the search through its groups finds the same coins, and no coin
//!   beside them;
//! - the same bytes sealed in a record are read back;
//! - read with a small script table (one entry of each templated kind), the page either is
//!   refused or gives coins that re-encode with the table to a page that decodes to them.

#![no_main]
#![expect(
    clippy::panic,
    reason = "a broken promise must stop the fuzzer, which keeps the input"
)]

use bitcoin2050_compact_encoding::OutputScriptKind;
use bitcoin2050_utxo_store::error::ContentKind;
use bitcoin2050_utxo_store::test_support::{
    MAX_COIN_PAGE_SIZE_BYTES, StoredCoin, decode_coin_page, decode_coin_page_with_table,
    encode_coin_page, encode_coin_page_with_table, find_coin_by_groups, find_coin_in_page,
    open_record, seal_record,
};
use bitcoin2050_utxo_store::{OutPoint, ScriptTable};
use libfuzzer_sys::fuzz_target;

/// Kinds of the fixed table, with the size of their payload.
const TABLE_KINDS: [(OutputScriptKind, usize); 4] = [
    (OutputScriptKind::PayToWitnessPublicKeyHash, 20),
    (OutputScriptKind::PayToTaproot, 32),
    (OutputScriptKind::PayToPublicKeyHash, 20),
    (OutputScriptKind::PayToAnchor, 0),
];

fuzz_target!(|bytes: &[u8]| {
    check_with_table(bytes);
    let Ok(coins) = decode_coin_page(bytes) else {
        return;
    };
    check_search(bytes, &coins);
    if let Ok(page) = encode_coin_page(&coins) {
        assert_eq!(
            decode_coin_page(&page).as_ref(),
            Ok(&coins),
            "re-encoded page"
        );
    }
    if bytes.len() <= MAX_COIN_PAGE_SIZE_BYTES {
        let Ok(record) = seal_record(ContentKind::CoinPage, bytes) else {
            panic!("a page within the page bound is sealed");
        };
        let read_back = open_record(&record, ContentKind::CoinPage);
        assert_eq!(read_back, Ok(bytes), "sealed page");
    }
});

fn check_search(page: &[u8], coins: &[StoredCoin]) {
    for stored in coins {
        let first_with_outpoint = coins.iter().find(|other| other.outpoint == stored.outpoint);
        let expected = first_with_outpoint.map(|first| first.coin.clone());
        let found = find_coin_in_page(page, &stored.outpoint);
        assert_eq!(found, Ok(expected), "search of {:?}", stored.outpoint);
        check_search_by_groups(page, stored.outpoint);
    }
}

/// The coin at `outpoint`, and those around it, are what a search from the start of the page finds.
fn check_search_by_groups(page: &[u8], outpoint: OutPoint) {
    let mut others = [outpoint; 4];
    others[1].output_index ^= 1;
    others[2].txid[0] ^= 1;
    others[3].txid[31] ^= 1;
    for other in others {
        if let Some(found) = find_coin_by_groups(page, &ScriptTable::new(), &other) {
            let searched = find_coin_in_page(page, &other);
            assert_eq!(found, searched, "search of {other:?} by groups");
        }
    }
}

fn check_with_table(page: &[u8]) {
    let mut table = ScriptTable::new();
    for (kind, payload_size_bytes) in TABLE_KINDS {
        let pushed = table.push(kind, &vec![0x11; payload_size_bytes]);
        assert!(pushed.is_ok(), "the fixed table is valid");
    }
    let Ok(coins) = decode_coin_page_with_table(page, &table) else {
        return;
    };
    if let Ok(reencoded) = encode_coin_page_with_table(&coins, &table) {
        let decoded = decode_coin_page_with_table(&reencoded, &table);
        assert_eq!(
            decoded.as_ref(),
            Ok(&coins),
            "page re-encoded with the table"
        );
    }
}
