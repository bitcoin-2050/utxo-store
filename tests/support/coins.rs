// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Coins built from a fixed seed, covering every script the pages know and the near misses they
//! must keep as they are. The same seed always gives the same coins.

#![allow(
    clippy::unwrap_used,
    reason = "test helpers on generated data: a failure is the test failure, with its location"
)]

use bitcoin2050_utxo_store::test_support::StoredCoin;
use bitcoin2050_utxo_store::{Coin, OutPoint};

/// The largest amount of an output, in satoshis.
pub(crate) const MAX_MONEY_SATS: u64 = 21_000_000 * 100_000_000;

/// The seed of every generated case of the suite.
pub(crate) const GATE_SEED: u64 = 0x5eed_0010_c0de_2026;

/// A xorshift64* generator: deterministic, no dependency, good enough to spread cases.
pub(crate) struct SeededRandom {
    state: u64,
}

impl SeededRandom {
    pub(crate) fn new(seed: u64) -> SeededRandom {
        SeededRandom { state: seed | 1 }
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.state ^= self.state >> 12;
        self.state ^= self.state << 25;
        self.state ^= self.state >> 27;
        self.state.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// A value in `0..bound`.
    pub(crate) fn below(&mut self, bound: usize) -> usize {
        let bound_u64 = u64::try_from(bound.max(1)).unwrap();
        usize::try_from(self.next_u64() % bound_u64).unwrap()
    }

    pub(crate) fn bytes(&mut self, size_bytes: usize) -> Vec<u8> {
        (0..size_bytes)
            .map(|_| self.next_u64().to_le_bytes()[0])
            .collect()
    }

    pub(crate) fn array32(&mut self) -> [u8; 32] {
        let mut array = [0; 32];
        array.copy_from_slice(&self.bytes(32));
        array
    }
}

pub(crate) fn compressed_key(random: &mut SeededRandom) -> Vec<u8> {
    let parity = if random.below(2) == 0 { 0x02 } else { 0x03 };
    [&[parity][..], &random.array32()].concat()
}

/// One output script: each template, near misses, and arbitrary scripts.
pub(crate) fn output_script(random: &mut SeededRandom) -> Vec<u8> {
    let hash20 = random.bytes(20);
    let hash32 = random.bytes(32);
    match random.below(13) {
        0 => [&[0x76, 0xa9, 0x14][..], &hash20, &[0x88, 0xac]].concat(),
        1 => [&[0xa9, 0x14][..], &hash20, &[0x87]].concat(),
        2 => [&[0x00, 0x14][..], &hash20].concat(),
        3 => [&[0x00, 0x20][..], &hash32].concat(),
        4 => [&[0x51, 0x20][..], &hash32].concat(),
        5 => [&[0x21][..], &compressed_key(random), &[0xac]].concat(),
        6 => [&[0x41, 0x04][..], &random.bytes(64), &[0xac]].concat(),
        7 => vec![0x51, 0x02, 0x4e, 0x73],
        8 => [&[0x6a, 0x10][..], &random.bytes(16)].concat(),
        9 => [&[0x00, 0x14][..], &hash20, &[0x00]].concat(),
        10 => Vec::new(),
        11 => [&[0x21, 0x04][..], &hash32, &[0xac]].concat(),
        _ => {
            let size_bytes = random.below(120);
            random.bytes(size_bytes)
        }
    }
}

/// One amount: zero, dust, round values, odd values, the largest.
pub(crate) fn amount_sats(random: &mut SeededRandom) -> u64 {
    match random.below(6) {
        0 => 0,
        1 => 546,
        2 => 100_000 * u64::try_from(random.below(1_000) + 1).unwrap(),
        3 => MAX_MONEY_SATS,
        4 => 330,
        _ => random.next_u64() % (MAX_MONEY_SATS + 1),
    }
}

/// Coins in groups of one to five per transaction, heights shared except in a few
/// groups, every script kind.
pub(crate) fn generated_coins(random: &mut SeededRandom, group_count: usize) -> Vec<StoredCoin> {
    let mut coins = Vec::new();
    for _ in 0..group_count {
        let txid = random.array32();
        let height = u32::try_from(random.below(1_000_000)).unwrap();
        let is_coinbase = random.below(10) == 0;
        let has_mixed_heights = random.below(20) == 0;
        let coin_count = 1 + random.below(5);
        let mut output_index = u32::try_from(random.below(3)).unwrap();
        for position in 0..coin_count {
            let coin_height = if has_mixed_heights {
                height + u32::try_from(position).unwrap()
            } else {
                height
            };
            coins.push(StoredCoin {
                outpoint: OutPoint { txid, output_index },
                coin: Coin {
                    height: coin_height,
                    is_coinbase,
                    amount_sats: amount_sats(random),
                    script_pubkey: output_script(random).into(),
                },
            });
            output_index += 1 + u32::try_from(random.below(3)).unwrap();
        }
    }
    coins
}

/// LEB128 of `value`, written independently of the crate for forged containers.
pub(crate) fn leb128(value: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut rest = value;
    loop {
        let low_bits = u8::try_from(rest & 0x7f).unwrap();
        rest >>= 7;
        if rest == 0 {
            bytes.push(low_bits);
            return bytes;
        }
        bytes.push(low_bits | 0x80);
    }
}

/// A container written by hand: format byte, stream lengths, streams.
pub(crate) fn forged_container(format_version: u8, streams: &[&[u8]]) -> Vec<u8> {
    let mut container = vec![format_version];
    for stream in streams {
        container.extend(leb128(u64::try_from(stream.len()).unwrap()));
    }
    for stream in streams {
        container.extend_from_slice(stream);
    }
    container
}
