// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A set of coins and blocks shaped as those of mainnet are today, always the same for the same
//! sizes. From 350 recent blocks: a third of the coins spent were created in the same block, and
//! 85 % of all of them are less than 1,000 blocks old. Four coins out of ten pay a script that
//! other coins pay too.

use std::collections::VecDeque;

use bitcoin2050_utxo_store::{
    BlockChanges, Coin, CoinCreation, CreationRule, OutPoint, TransactionChanges,
};

/// Height of the block the set stands after.
pub const BASE_HEIGHT: u32 = 900_000;
/// Blocks over which the loaded coins were created.
const LOADED_AGE_SPAN_BLOCKS: u64 = 500_000;
const TRANSACTIONS_PER_BLOCK: usize = 3_000;
const INPUTS_PER_TRANSACTION: usize = 2;
const OUTPUTS_PER_TRANSACTION: u32 = 2;
/// Out of 100 inputs: those that spend the same block, then those that spend a recent one.
const SAME_BLOCK_SHARE: u64 = 33;
const RECENT_SHARE: u64 = 52;
/// How many recent coins stay candidates: about 1,000 blocks of them.
const RECENT_COIN_LIMIT: usize = 2_000_000;
const REUSED_SCRIPT_COUNT: u64 = 50_000;
const REUSED_SCRIPT_SHARE: u64 = 40;

/// A xorshift64* generator: the same seed, the same work for every store.
pub struct SeededRandom(u64);

impl SeededRandom {
    /// The numbers of `seed`.
    #[must_use]
    pub fn new(seed: u64) -> SeededRandom {
        SeededRandom(seed | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// A number below `bound`, or 0 when `bound` is 0.
    pub fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }

    fn array32(&mut self) -> [u8; 32] {
        let mut array = [0; 32];
        for chunk in array.chunks_mut(8) {
            chunk.copy_from_slice(&self.next().to_le_bytes());
        }
        array
    }
}

/// The coin number `position` of a set of `coin_count`: the numbers follow the order of the keys.
#[must_use]
pub fn loaded_coin(position: u64, coin_count: u64) -> (OutPoint, Coin) {
    let mut random = SeededRandom::new(position.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let mut txid = random.array32();
    let spacing = u64::MAX / coin_count.max(1);
    txid[..8].copy_from_slice(&(position * spacing).to_be_bytes());
    let age = random.below(LOADED_AGE_SPAN_BLOCKS);
    let height = BASE_HEIGHT - u32::try_from(age).unwrap_or(0);
    let outpoint = OutPoint {
        txid,
        output_index: 0,
    };
    (outpoint, new_coin(&mut random, height))
}

fn new_coin(random: &mut SeededRandom, height: u32) -> Coin {
    let hash = if random.below(100) < REUSED_SCRIPT_SHARE {
        SeededRandom::new(1 + random.below(REUSED_SCRIPT_COUNT)).array32()
    } else {
        random.array32()
    };
    let script_pubkey = if hash[0] & 1 == 0 {
        [&[0x51, 0x20][..], &hash].concat()
    } else {
        [&[0x00, 0x14][..], &hash[..20]].concat()
    };
    Coin {
        height,
        is_coinbase: false,
        amount_sats: 1_000 + random.below(1_000_000) * 100,
        script_pubkey: script_pubkey.into(),
    }
}

/// Makes the blocks, one after the other.
pub struct BlockMaker {
    random: SeededRandom,
    recent: VecDeque<OutPoint>,
    /// Loaded coins are spent once each: in steps that share no factor with their count.
    next_old_coin: u64,
    loaded_coin_count: u64,
    height: u32,
}

/// A step through the loaded coins: a large prime.
const OLD_COIN_STEP: u64 = 1_000_000_007;

impl BlockMaker {
    /// Blocks on top of a set of `loaded_coin_count` coins.
    #[must_use]
    pub fn new(loaded_coin_count: u64) -> BlockMaker {
        BlockMaker {
            random: SeededRandom::new(0x5eed_2050),
            recent: VecDeque::new(),
            next_old_coin: 0,
            loaded_coin_count,
            height: BASE_HEIGHT,
        }
    }

    /// The next block.
    pub fn next_block(&mut self) -> BlockChanges {
        self.height += 1;
        let mut of_this_block = Vec::new();
        let mut transactions = Vec::with_capacity(TRANSACTIONS_PER_BLOCK);
        for _ in 0..TRANSACTIONS_PER_BLOCK {
            let spent = (0..INPUTS_PER_TRANSACTION)
                .map(|_| self.spendable(&mut of_this_block))
                .collect();
            let txid = self.random.array32();
            let created: Vec<CoinCreation> = (0..OUTPUTS_PER_TRANSACTION)
                .map(|output_index| CoinCreation {
                    outpoint: OutPoint { txid, output_index },
                    coin: new_coin(&mut self.random, self.height),
                    rule: CreationRule::MustBeNew,
                })
                .collect();
            of_this_block.extend(created.iter().map(|creation| creation.outpoint));
            transactions.push(TransactionChanges { spent, created });
        }
        self.recent.extend(of_this_block);
        while self.recent.len() > RECENT_COIN_LIMIT {
            self.recent.pop_front();
        }
        BlockChanges { transactions }
    }

    /// A coin of this block, a recent one or an old one, taken so that it is spent once.
    fn spendable(&mut self, of_this_block: &mut Vec<OutPoint>) -> OutPoint {
        let choice = self.random.below(100);
        if choice < SAME_BLOCK_SHARE && !of_this_block.is_empty() {
            let position = self.random.below(of_this_block.len() as u64);
            return of_this_block.swap_remove(usize::try_from(position).unwrap_or(0));
        }
        if choice < SAME_BLOCK_SHARE + RECENT_SHARE && !self.recent.is_empty() {
            let position = self.random.below(self.recent.len() as u64);
            let taken = usize::try_from(position).unwrap_or(0);
            if let Some(outpoint) = self.recent.swap_remove_back(taken) {
                return outpoint;
            }
        }
        self.next_old_coin = (self.next_old_coin + OLD_COIN_STEP) % self.loaded_coin_count;
        loaded_coin(self.next_old_coin, self.loaded_coin_count).0
    }
}
