// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `bitcoin2050-utxo-store` beside `RocksDB`, LMDB, redb and fjall, each keeping the coins as it does best.
//!
//! The five hold the same coins, apply the same blocks and give back the coins each block spends;
//! `tests/same_work.rs` compares their answers, and the program compares them again at each run.

pub mod cold_files;
pub mod databases;
pub mod footprint;
pub mod key_value;
pub mod page_store;
pub mod work;
pub mod workload;
