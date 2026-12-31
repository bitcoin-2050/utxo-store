// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The whole set walked on several threads: it is cut in parts that no transaction spans, each
//! thread reads one part at a time and makes of its coins what the caller asks, and the caller
//! receives the parts one after the other, in key order. A hash of the set needs its coins in one
//! order, but reading and decoding them takes most of the time.

use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::sync::Arc;

use crate::contract::{Coin, OutPoint, TXID_SIZE_BYTES};
use crate::engine::cold::ColdSegment;
use crate::engine::error::EngineError;
use crate::engine::key::separator_threshold;
use crate::engine::merge::spans_of;
use crate::engine::run_layers::{CoinKey, KeyRange};
use crate::engine::set_in_parts::SetInParts;
use crate::engine::walk::CoinWalkSnapshot;
use crate::in_order::make_in_order;

/// A part covers half the bytes a merge reads at once, 2 MiB of pages: some fifty thousand coins.
const PARTS_PER_MERGE_SPAN: u64 = 2;

/// What a walk makes of a part of the set.
pub trait WalkedCoins: Send {
    /// Takes the next coin of the part, in key order.
    fn add(&mut self, outpoint: &OutPoint, coin: &Coin);
}

impl CoinWalkSnapshot {
    /// Walks the snapshot on `thread_count` threads: each part starts with `new_part`, takes its
    /// coins in key order, and goes to `take`, on the calling thread, after those before it. The
    /// walk ends as soon as `take` breaks.
    ///
    /// # Errors
    ///
    /// Those of [`CoinWalkSnapshot::for_each_coin_in_key_order`].
    pub fn walk_in_parts<Part: WalkedCoins>(
        &self,
        thread_count: NonZeroUsize,
        new_part: &(dyn Fn() -> Part + Sync),
        take: &mut dyn FnMut(Part) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, EngineError> {
        let ranges = ranges_without_cut_transactions(self.segments(), self.read_span_bytes());
        let mut next_range = ranges.iter();
        let read_part = |range: &KeyRange| {
            let mut part = new_part();
            self.for_each_coin_in(range, &mut |outpoint, coin| {
                part.add(outpoint, coin);
                Ok(())
            })?;
            Ok(part)
        };
        make_in_order(thread_count, &mut || next_range.next(), &read_part, take)
    }
}

/// The key space cut at the first pages of the spans of each of `segments`, read `read_span_bytes` at a
/// time, each cut moved back to the first output of its transaction.
pub(crate) fn ranges_without_cut_transactions(
    segments: &[Arc<ColdSegment>],
    read_span_bytes: u64,
) -> Vec<KeyRange> {
    let part_page_bytes = read_span_bytes / PARTS_PER_MERGE_SPAN;
    let mut cut_keys: Vec<CoinKey> = Vec::new();
    for (position, segment) in segments.iter().enumerate() {
        let segment_range = KeyRange::of_segment(segments, position);
        for span in spans_of(segment, &segment_range, part_page_bytes) {
            cut_keys.push(start_of_transaction(&span.range.start()));
        }
    }
    KeyRange::every_key().cut_at(&cut_keys)
}

/// A snapshot cut in parts that any thread may read, more than once.
pub(crate) struct SnapshotInParts {
    snapshot: CoinWalkSnapshot,
    ranges: Vec<KeyRange>,
}

impl SnapshotInParts {
    pub(crate) fn cut_from(snapshot: CoinWalkSnapshot) -> SnapshotInParts {
        SnapshotInParts {
            ranges: ranges_without_cut_transactions(
                snapshot.segments(),
                snapshot.read_span_bytes(),
            ),
            snapshot,
        }
    }
}

impl SetInParts for SnapshotInParts {
    type Failure = EngineError;

    fn part_count(&self) -> usize {
        self.ranges.len()
    }

    fn read_part(
        &self,
        position: usize,
        visit: &mut dyn FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let Some(range) = self.ranges.get(position) else {
            return Ok(());
        };
        self.snapshot
            .for_each_coin_in(range, &mut |outpoint, coin| visit(outpoint, coin))
    }
}

/// The first key the transaction of `key` may have.
fn start_of_transaction(key: &CoinKey) -> CoinKey {
    let txid = key.get(..TXID_SIZE_BYTES).unwrap_or_default();
    separator_threshold(txid)
}
