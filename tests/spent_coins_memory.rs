// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The room that is taken to read the coins of a block follows the bytes that are there, not the count that they say.
//! Alone in its program: every allocation is counted.
#![allow(clippy::unwrap_used, reason = "a test stops at the first surprise")]

use bitcoin2050_utxo_store::error::SpentCoinsError;
use bitcoin2050_utxo_store::test_support::content_checksum;
use bitcoin2050_utxo_store::{Coin, OutPoint, SpentCoins};

#[global_allocator]
static RECORDING_ALLOCATOR: dhat::Alloc = dhat::Alloc;

const FIRST_FORM: u8 = 1;
/// What follows the count: as many bytes as a large block spends.
const CONTENT_BYTES: usize = 200_000;
/// The fewest bytes of a coin: its output, its height, its flag, its amount and the size of its script.
const SMALLEST_COIN_BYTES: usize = 36 + 4 + 1 + 8 + 4;

#[test]
fn breaking_a_count_that_lies_takes_no_more_room_than_its_bytes_can_fill() {
    let mut content = vec![FIRST_FORM];
    content.extend_from_slice(&u64::MAX.to_le_bytes());
    content.resize(content.len() + CONTENT_BYTES, 0);
    let bytes = [&content[..], &content_checksum(&content).to_le_bytes()].concat();
    let profiler = dhat::Profiler::builder().testing().build();

    let refusal = SpentCoins::from_bytes(&bytes).unwrap_err();

    let most_bytes = dhat::HeapStats::get().max_bytes;
    drop(profiler);
    assert!(matches!(refusal, SpentCoinsError::NotCoins(_)), "{refusal}");
    let most_coins = CONTENT_BYTES / SMALLEST_COIN_BYTES;
    let room_of_the_coins = (most_coins + 1) * size_of::<(OutPoint, Coin)>();
    assert!(
        most_bytes <= room_of_the_coins,
        "{most_bytes} bytes for {room_of_the_coins}"
    );
}
