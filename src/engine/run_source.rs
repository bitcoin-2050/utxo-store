// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A sorted run written chunk by chunk from what holds its entries in no order,
//! without a second copy of its coins: the frozen young zone, or a cache that the caller keeps
//! in front of the store.
//!
//! The run needs its coins and its deletions in key order; a hash table holds them in
//! none. A first pass counts the entries of each 16-bit key prefix; consecutive prefixes
//! are grouped into chunks whose references take about [`RUN_CHUNK_BYTES`]; then each
//! chunk takes one more pass, sorts the references to its entries, and writes them.
//! Besides the source, only the references of one chunk are held: the write adds 32 MiB of
//! memory at most. A chunk measured by the references it holds, not by the bytes it writes,
//! keeps the passes few, and its references sort by a prefix held beside them.
//!
//! A run of several segments is written by several threads at once (`run_strands.rs`).

use std::time::{Duration, Instant};

use crate::contract::{Coin, OutPoint};
use crate::engine::error::EngineError;
use crate::engine::fault::WriteStep;
use crate::engine::journal_format::UnitCommit;
use crate::engine::merge::MergeContext;
use crate::engine::run_strands::{StrandLimits, strands_of, write_strands};
use crate::engine::segment_format::SegmentNumber;
use crate::engine::sorted_run::{RunWriter, WrittenRun};
use crate::sizes::size_as_u64;

/// The bytes of references a chunk of a run's write holds at once, at most: 32 MiB.
pub const RUN_CHUNK_BYTES: u64 = 32 << 20;
/// Key prefixes a run's entries are counted by: the first two bytes of the txid, so
/// that a chunk can be far smaller than the run.
pub(crate) const KEY_PREFIX_COUNT: usize = 1 << 16;
/// The bytes a chunk holds for each coin: its sort prefix and its references, to its
/// outpoint and its coin.
const COIN_REFERENCE_BYTES: usize = size_of::<(u64, &OutPoint, &Coin)>();
/// The bytes a chunk holds for each deletion: its sort prefix and its reference.
const DELETION_REFERENCE_BYTES: usize = size_of::<(u64, &OutPoint)>();

/// How many entries a source gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunCounts {
    /// The coins the run holds.
    pub coins: u64,
    /// The outpoints the run deletes from the older layers.
    pub deletions: u64,
}

/// What a run is written from: its coins and the outpoints it deletes, each given in any
/// order, as many times as the write asks. A coin may also be deleted: the run then
/// replaces an older layer's coin at its outpoint.
pub trait RunSource: Send + Sync {
    /// Gives every coin of the run to `visit`.
    fn for_each_coin<'source>(
        &'source self,
        visit: &mut dyn FnMut(&'source OutPoint, &'source Coin),
    );

    /// Gives every outpoint the run deletes to `visit`.
    fn for_each_deletion<'source>(&'source self, visit: &mut dyn FnMut(&'source OutPoint));

    /// How many coins and deletions the run holds.
    fn counts(&self) -> RunCounts;

    /// Waits, on the thread that writes, until the run may be written: a caller whose run stands on
    /// files of its own waits there until they are durable. At once by default.
    ///
    /// # Errors
    ///
    /// Why the run must not be written: the write fails with it, and the store stops.
    fn wait_until_ready(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Consecutive key prefixes whose entries are written together, from `first` to `last`,
/// and how many coins and deletions they hold: the chunk's references are held at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PrefixChunk {
    pub(crate) first: usize,
    pub(crate) last: usize,
    coin_count: usize,
    deletion_count: usize,
}

/// What each key prefix of a source holds: the bytes of its references in a chunk, and its
/// entries.
pub(crate) struct PrefixTally {
    bytes: Vec<u64>,
    coin_counts: Vec<u32>,
    deletion_counts: Vec<u32>,
}

impl PrefixTally {
    pub(crate) fn empty() -> PrefixTally {
        PrefixTally {
            bytes: vec![0; KEY_PREFIX_COUNT],
            coin_counts: vec![0; KEY_PREFIX_COUNT],
            deletion_counts: vec![0; KEY_PREFIX_COUNT],
        }
    }

    /// Adds an entry at `prefix`, counted for the reference a chunk holds of it.
    #[cfg(test)]
    pub(crate) fn add_entry(&mut self, prefix: usize, entry: EntryKind) {
        let reference_bytes = match entry {
            EntryKind::Coin => COIN_REFERENCE_BYTES,
            EntryKind::Deletion => DELETION_REFERENCE_BYTES,
        };
        self.add(prefix, size_as_u64(reference_bytes), entry);
    }

    /// Adds an entry of `entry_bytes` at `prefix`, a coin or a deletion.
    fn add(&mut self, prefix: usize, entry_bytes: u64, entry: EntryKind) {
        if let Some(bytes) = self.bytes.get_mut(prefix) {
            *bytes = bytes.saturating_add(entry_bytes);
        }
        let counts = match entry {
            EntryKind::Coin => &mut self.coin_counts,
            EntryKind::Deletion => &mut self.deletion_counts,
        };
        if let Some(count) = counts.get_mut(prefix) {
            *count = count.saturating_add(1);
        }
    }

    /// What the prefixes `first` to `last` hold, of the coins alone or of the deletions alone.
    pub(crate) fn only(&self, kind: EntryKind, first: usize, last: usize) -> PrefixTally {
        let (counts, reference_bytes) = match kind {
            EntryKind::Coin => (&self.coin_counts, COIN_REFERENCE_BYTES),
            EntryKind::Deletion => (&self.deletion_counts, DELETION_REFERENCE_BYTES),
        };
        let mut tally = PrefixTally::empty();
        for prefix in first..=last {
            let count = counts.get(prefix).copied().unwrap_or(0);
            let bytes = u64::from(count).saturating_mul(size_as_u64(reference_bytes));
            if let Some(held) = tally.bytes.get_mut(prefix) {
                *held = bytes;
            }
            let kept_counts = match kind {
                EntryKind::Coin => &mut tally.coin_counts,
                EntryKind::Deletion => &mut tally.deletion_counts,
            };
            if let Some(kept) = kept_counts.get_mut(prefix) {
                *kept = count;
            }
        }
        tally
    }

    /// How many entries there are.
    pub(crate) fn entry_count(&self) -> u64 {
        let counts = self.coin_counts.iter().chain(&self.deletion_counts);
        counts.map(|count| u64::from(*count)).sum()
    }

    /// The bytes of every reference.
    pub(crate) fn total_bytes(&self) -> u64 {
        self.bytes.iter().sum()
    }

    /// The entries of the prefixes `first` to `last`: coins, then deletions.
    fn entries_between(&self, first: usize, last: usize) -> (usize, usize) {
        let mut coins: usize = 0;
        let mut deletions: usize = 0;
        for prefix in first..=last {
            let prefix_coins = self.coin_counts.get(prefix).copied().unwrap_or(0);
            let prefix_deletions = self.deletion_counts.get(prefix).copied().unwrap_or(0);
            coins = coins.saturating_add(usize::try_from(prefix_coins).unwrap_or(usize::MAX));
            deletions =
                deletions.saturating_add(usize::try_from(prefix_deletions).unwrap_or(usize::MAX));
        }
        (coins, deletions)
    }
}

/// An entry of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Coin,
    Deletion,
}

impl PrefixChunk {
    /// The bytes of the references to its entries.
    #[cfg(test)]
    pub(crate) fn reference_bytes(&self) -> u64 {
        let coins = self.coin_count * COIN_REFERENCE_BYTES;
        size_as_u64(coins + self.deletion_count * DELETION_REFERENCE_BYTES)
    }

    /// Whether `outpoint`'s key starts with one of the chunk's prefixes.
    fn holds(self, outpoint: &OutPoint) -> bool {
        let prefix = key_prefix_of(outpoint);
        prefix >= self.first && prefix <= self.last
    }
}

/// The bytes of a txid a chunk's references sort by first.
const PREFIX_BYTE_COUNT: usize = 8;

/// The first eight bytes of `outpoint`'s txid as a number, in the key order: a chunk's
/// references are sorted by it, held beside them, and by the whole outpoint only when
/// it ties. Sorting by the outpoints themselves would read each through its reference, one
/// cache miss per comparison.
fn txid_order_prefix(outpoint: &OutPoint) -> u64 {
    let mut prefix_bytes = [0_u8; PREFIX_BYTE_COUNT];
    for (target, byte) in prefix_bytes.iter_mut().zip(outpoint.txid) {
        *target = byte;
    }
    u64::from_be_bytes(prefix_bytes)
}

/// The first two bytes of `outpoint`'s key, its txid's, as a number: keys compare as
/// bytes, so the prefixes keep their order.
fn key_prefix_of(outpoint: &OutPoint) -> usize {
    let [first_byte, second_byte, ..] = outpoint.txid;
    usize::from(u16::from_be_bytes([first_byte, second_byte]))
}

/// What each key prefix of `source` holds.
fn tally_by_prefix(source: &dyn RunSource) -> PrefixTally {
    let mut tally = PrefixTally::empty();
    let coin_reference_bytes = size_as_u64(COIN_REFERENCE_BYTES);
    let deletion_reference_bytes = size_as_u64(DELETION_REFERENCE_BYTES);
    source.for_each_coin(&mut |outpoint, _| {
        tally.add(
            key_prefix_of(outpoint),
            coin_reference_bytes,
            EntryKind::Coin,
        );
    });
    source.for_each_deletion(&mut |outpoint| {
        tally.add(
            key_prefix_of(outpoint),
            deletion_reference_bytes,
            EntryKind::Deletion,
        );
    });
    tally
}

/// The chunks that cover every prefix with entries, in key order, each of about
/// `chunk_target_bytes` at most; a prefix larger than that makes a chunk of its own.
pub(crate) fn chunks_of(tally: &PrefixTally, chunk_target_bytes: u64) -> Vec<PrefixChunk> {
    let mut bounds = Vec::new();
    let mut open_chunk: Option<(usize, u64)> = None;
    for (prefix, bytes) in tally.bytes.iter().enumerate() {
        if *bytes == 0 {
            continue;
        }
        open_chunk = match open_chunk {
            None => Some((prefix, *bytes)),
            Some((first, chunk_bytes))
                if chunk_bytes.saturating_add(*bytes) <= chunk_target_bytes =>
            {
                Some((first, chunk_bytes.saturating_add(*bytes)))
            }
            Some((first, _)) => {
                bounds.push((first, prefix.saturating_sub(1)));
                Some((prefix, *bytes))
            }
        };
    }
    if let Some((first, _)) = open_chunk {
        bounds.push((first, KEY_PREFIX_COUNT.saturating_sub(1)));
    }
    let mut chunks = Vec::with_capacity(bounds.len());
    for (first, last) in bounds {
        let (coin_count, deletion_count) = tally.entries_between(first, last);
        chunks.push(PrefixChunk {
            first,
            last,
            coin_count,
            deletion_count,
        });
    }
    chunks
}

/// Writes `source` as a sorted run that holds the units up to `commit`, chunk by chunk, the references
/// held at once within `limits`, its files synced and open for reading.
///
/// # Errors
///
/// A file that cannot be written, a coin the current table cannot encode, or the fault a
/// crash test injects before a chunk ([`WriteStep::RunChunkWrite`]).
pub(crate) fn write_run_from(
    context: &MergeContext,
    source: &dyn RunSource,
    (number, commit): (SegmentNumber, UnitCommit),
    limits: StrandLimits,
) -> Result<RunFromSource, EngineError> {
    let tally_start = Instant::now();
    let tally = tally_by_prefix(source);
    if let Some(strands) = strands_of(&tally, context.segment_target_bytes, limits) {
        drop(tally);
        let tally_time = tally_start.elapsed();
        let mut written = write_strands(context, source, (number, commit), strands)?;
        written.scan_time += tally_time;
        return Ok(written);
    }
    let chunks = chunks_of(&tally, limits.chunk_bytes);
    drop(tally);
    let mut scan_time = tally_start.elapsed();
    let mut writer = RunWriter::create(context, number)?;
    for chunk in chunks {
        context.faults.check(WriteStep::RunChunkWrite)?;
        scan_time += for_each_coin_of(source, chunk, |outpoint, coin| {
            writer.push_coin(outpoint, coin)
        })?;
        scan_time +=
            for_each_deletion_of(source, chunk, |outpoint| writer.push_deletion(outpoint))?;
    }
    Ok(RunFromSource {
        written: writer.finish(commit)?,
        scan_time,
    })
}

/// A run written from a source, and the time its passes over the source took.
pub(crate) struct RunFromSource {
    pub(crate) written: WrittenRun,
    /// The passes over the source's entries and the sorting of each chunk's references:
    /// the part of the write that a source's size, not the disk, sets.
    pub(crate) scan_time: Duration,
}

/// Gives the coins of `source` in `chunk` to `push`, in key order; the time the pass over the source
/// and the sort took.
pub(crate) fn for_each_coin_of(
    source: &dyn RunSource,
    chunk: PrefixChunk,
    mut push: impl FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
) -> Result<Duration, EngineError> {
    let coins_start = Instant::now();
    let mut coins: Vec<(u64, &OutPoint, &Coin)> = Vec::with_capacity(chunk.coin_count);
    source.for_each_coin(&mut |outpoint, coin| {
        if chunk.holds(outpoint) {
            coins.push((txid_order_prefix(outpoint), outpoint, coin));
        }
    });
    coins.sort_unstable_by(|left, right| {
        let by_prefix = left.0.cmp(&right.0);
        by_prefix.then_with(|| left.1.cmp(right.1))
    });
    let scan_time = coins_start.elapsed();
    for (_, outpoint, coin) in coins {
        push(outpoint, coin)?;
    }
    Ok(scan_time)
}

/// Gives the deletions of `source` in `chunk` to `push`, in key order; the time the pass over the source
/// and the sort took.
pub(crate) fn for_each_deletion_of(
    source: &dyn RunSource,
    chunk: PrefixChunk,
    mut push: impl FnMut(&OutPoint) -> Result<(), EngineError>,
) -> Result<Duration, EngineError> {
    let deletions_start = Instant::now();
    let mut deletions: Vec<(u64, &OutPoint)> = Vec::with_capacity(chunk.deletion_count);
    source.for_each_deletion(&mut |outpoint| {
        if chunk.holds(outpoint) {
            deletions.push((txid_order_prefix(outpoint), outpoint));
        }
    });
    deletions.sort_unstable_by(|left, right| {
        let by_prefix = left.0.cmp(&right.0);
        by_prefix.then_with(|| left.1.cmp(right.1))
    });
    let scan_time = deletions_start.elapsed();
    for (_, outpoint) in deletions {
        push(outpoint)?;
    }
    Ok(scan_time)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outpoint_with_prefix(first_byte: u8, second_byte: u8) -> OutPoint {
        let mut txid = [0_u8; 32];
        txid[0] = first_byte;
        txid[1] = second_byte;
        OutPoint {
            txid,
            output_index: 0,
        }
    }

    /// A tally of one coin of `bytes` at each prefix given.
    fn tally_of(entries: &[(usize, u64)]) -> PrefixTally {
        let mut tally = PrefixTally::empty();
        for (prefix, bytes) in entries {
            tally.add(*prefix, *bytes, EntryKind::Coin);
        }
        tally
    }

    fn chunk(first: usize, last: usize, coin_count: usize) -> PrefixChunk {
        PrefixChunk {
            first,
            last,
            coin_count,
            deletion_count: 0,
        }
    }

    #[test]
    fn passing_small_prefixes_share_one_chunk_up_to_the_target() {
        let tally = tally_of(&[(3, 40), (9, 50), (20, 30)]);

        assert_eq!(
            chunks_of(&tally, 100),
            vec![chunk(3, 19, 2), chunk(20, KEY_PREFIX_COUNT - 1, 1)]
        );
    }

    #[test]
    fn breaking_a_prefix_larger_than_the_target_makes_a_chunk_of_its_own() {
        let tally = tally_of(&[(1, 10), (2, 500), (3, 10)]);

        assert_eq!(
            chunks_of(&tally, 100),
            vec![
                chunk(1, 1, 1),
                chunk(2, 2, 1),
                chunk(3, KEY_PREFIX_COUNT - 1, 1)
            ]
        );
    }

    #[test]
    fn neutral_an_empty_source_writes_no_chunk() {
        let tally = PrefixTally::empty();

        assert_eq!(chunks_of(&tally, RUN_CHUNK_BYTES), Vec::new());
    }

    #[test]
    fn inverse_each_outpoint_falls_in_exactly_one_chunk() {
        let tally = tally_of(&[(0, 60), (256, 60), (65_535, 60)]);
        let chunks = chunks_of(&tally, 100);

        for outpoint in [
            outpoint_with_prefix(0, 0),
            outpoint_with_prefix(0, 255),
            outpoint_with_prefix(1, 0),
            outpoint_with_prefix(255, 255),
        ] {
            let holding = chunks.iter().filter(|chunk| chunk.holds(&outpoint)).count();
            assert_eq!(holding, 1, "{outpoint:?}");
        }
    }

    #[test]
    fn derived_the_prefixes_keep_the_key_order_and_the_chunks_count_their_entries() {
        let lower = outpoint_with_prefix(1, 255);
        let higher = outpoint_with_prefix(2, 0);
        let mut tally = tally_of(&[(5, 10), (6, 10)]);
        tally.add(6, 36, EntryKind::Deletion);

        assert!(lower < higher);
        assert!(key_prefix_of(&lower) < key_prefix_of(&higher));
        assert!(txid_order_prefix(&lower) < txid_order_prefix(&higher));
        let chunks = chunks_of(&tally, RUN_CHUNK_BYTES);
        assert_eq!(chunks.len(), 1);
        assert_eq!((chunks[0].coin_count, chunks[0].deletion_count), (2, 1));
    }
}
