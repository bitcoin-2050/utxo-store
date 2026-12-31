// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The memory a store is said to take: the most it held, whenever the question is asked.

use std::hint::black_box;
use std::process::Command;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;

use bitcoin2050_utxo_store_comparison::footprint::peak_memory_bytes_of_this_process;

const HELD_BYTES: usize = 256 << 20;
const HELD_BYTES_COUNTED: u64 = HELD_BYTES as u64;
/// What the process holds besides, and what the system rounds.
const MARGIN_BYTES: u64 = 64 << 20;

/// The tests share one process, hence one memory: one at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Memory really taken: every page is written.
fn hold_memory() -> Vec<u8> {
    black_box(vec![0x5a; HELD_BYTES])
}

/// Memory taken, then given back to the system at once: the stack of a thread that ends. What is freed on
/// the heap may stay with the process.
#[expect(
    clippy::large_stack_arrays,
    reason = "the array is what fills the stack"
)]
fn hold_memory_then_give_it_back() {
    let thread = thread::Builder::new()
        .stack_size(2 * HELD_BYTES)
        .spawn(|| {
            // Filled as the program runs: a constant array would be a part of the program instead.
            let mut on_the_stack = [0_u8; HELD_BYTES];
            on_the_stack.fill(black_box(0x5a));
            black_box(&on_the_stack);
        })
        .unwrap();
    thread.join().unwrap();
}

fn peak() -> u64 {
    peak_memory_bytes_of_this_process().unwrap()
}

/// What `ps` says the process holds now.
fn held_now() -> u64 {
    let process_id = std::process::id().to_string();
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &process_id])
        .output()
        .unwrap();
    let kibibytes: u64 = String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    kibibytes * 1024
}

#[test]
fn passing_the_memory_held_is_counted() {
    let _alone = alone();
    let held = hold_memory();
    assert!(peak() >= HELD_BYTES_COUNTED);
    drop(held);
}

/// A store that gives its working memory back just before the question still took it.
#[test]
fn breaking_memory_given_back_does_not_hide() {
    let _alone = alone();
    let before = held_now();
    hold_memory_then_give_it_back();
    assert!(
        held_now() < before + MARGIN_BYTES,
        "the memory was not given back"
    );
    assert!(peak() >= HELD_BYTES_COUNTED);
}

#[test]
fn neutral_asking_does_not_change_the_answer() {
    let _alone = alone();
    drop(hold_memory());
    let first = peak();
    let second = peak();
    assert!(second >= first && second - first < MARGIN_BYTES);
}

/// The other way: taking less afterwards never lowers it.
#[test]
fn inverse_the_peak_never_goes_down() {
    let _alone = alone();
    drop(hold_memory());
    let after_much = peak();
    drop(black_box(vec![0x5a_u8; HELD_BYTES / 16]));
    assert!(peak() >= after_much);
}

/// Bytes, on every system: some count in KiB.
#[test]
fn derived_the_unit_is_the_byte() {
    let _alone = alone();
    let held = hold_memory();
    let held_now = held_now();
    let peak = peak();
    assert!(
        peak + MARGIN_BYTES >= held_now,
        "{peak} for {held_now} held"
    );
    assert!(peak < held_now * 8, "{peak} for {held_now} held");
    drop(held);
}
