// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A large run written by several threads.
//!
//! The next write waits for the end of this one: on a computer whose processors are busy with the
//! blocks, one thread that sorts, looks up and packs two million coins takes longer than the blocks
//! take to change as many. The key space is cut in strands of as many coins each. A strand writes its
//! own segments, the first of them from the strand's first key, and another thread writes the
//! deletions, which are one file. Together the files are those of any run: coins in segments that
//! do not overlap, in key order.
//!
//! A strand has half a segment to write at least, so that a run has at most one file more than its bytes
//! call for in each strand: a small run has one strand, on the thread that asks (`run_source.rs`).

use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::time::Duration;

use crate::engine::deletion_list::DeletionList;
use crate::engine::error::EngineError;
use crate::engine::fault::WriteStep;
use crate::engine::journal_format::UnitCommit;
use crate::engine::maintenance::{MaintenanceMode, WorkerSettings};
use crate::engine::merge::{MergeContext, MergeOutput};
use crate::engine::run_source::{
    EntryKind, KEY_PREFIX_COUNT, PrefixChunk, PrefixTally, RunFromSource, RunSource, chunks_of,
    for_each_coin_of, for_each_deletion_of,
};
use crate::engine::segment_file::WrittenSegment;
use crate::engine::segment_format::SegmentNumber;
use crate::engine::sorted_run::{RunDeletionsWriter, WrittenRun};
use crate::in_order::make_in_order;

/// The bytes a coin takes in the pages of a run, about: 56 on mainnet.
const STORED_COIN_BYTES: u64 = 56;
/// The strands a segment's bytes are shared by, at most.
const STRANDS_PER_SEGMENT: u64 = 2;
/// A strand aims at this part more than its share, in hundredths: without it, what the cuts round off
/// would make one more strand, of a few coins.
const STRAND_MARGIN_PERCENT: u64 = 1;
const PERCENT: u64 = 100;

/// What bounds a run's write.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StrandLimits {
    /// The bytes of references held at once, by all the strands together.
    pub(crate) chunk_bytes: u64,
    /// The threads that write coins at once.
    pub(crate) most_coin_strands: NonZeroUsize,
}

/// The coin strands of a run's write under `settings`: one more than the threads that compact, which grow
/// with the processors. In lockstep one: the steps follow one order.
pub(crate) fn most_coin_strands(settings: &WorkerSettings) -> NonZeroUsize {
    match settings.maintenance {
        MaintenanceMode::Lockstep => NonZeroUsize::MIN,
        MaintenanceMode::Background => settings.compacting_threads.saturating_add(1),
    }
}

/// Entries that one thread writes, chunk by chunk, in key order.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Strand {
    /// Coins, in segments of their own, the first of which starts at `lower_bound`.
    Coins {
        lower_bound: Vec<u8>,
        chunks: Vec<PrefixChunk>,
    },
    /// Every deletion of the run.
    Deletions { chunks: Vec<PrefixChunk> },
}

/// The strands of a run of the entries of `tally`; `None` for a run that one thread writes, too small for
/// two strands of half a segment each.
pub(crate) fn strands_of(
    tally: &PrefixTally,
    segment_target_bytes: u64,
    limits: StrandLimits,
) -> Option<Vec<Strand>> {
    let last_prefix = KEY_PREFIX_COUNT.saturating_sub(1);
    let coins = tally.only(EntryKind::Coin, 0, last_prefix);
    let stored_bytes = coins.entry_count().saturating_mul(STORED_COIN_BYTES);
    let least_strand_bytes = (segment_target_bytes / STRANDS_PER_SEGMENT).max(1);
    let coin_strands = usize::try_from(stored_bytes / least_strand_bytes)
        .unwrap_or(usize::MAX)
        .min(limits.most_coin_strands.get());
    if coin_strands < 2 {
        return None;
    }
    let thread_count = u64::try_from(coin_strands.saturating_add(1)).unwrap_or(u64::MAX);
    let chunk_bytes = limits.chunk_bytes / thread_count;
    let share_bytes = coins
        .total_bytes()
        .div_ceil(thread_count.saturating_sub(1).max(1));
    let strand_bytes = share_bytes.saturating_add(
        share_bytes
            .saturating_mul(STRAND_MARGIN_PERCENT)
            .div_ceil(PERCENT),
    );
    let deletions = tally.only(EntryKind::Deletion, 0, last_prefix);
    let mut strands = vec![Strand::Deletions {
        chunks: chunks_of(&deletions, chunk_bytes),
    }];
    for (position, range) in chunks_of(&coins, strand_bytes).into_iter().enumerate() {
        strands.push(Strand::Coins {
            lower_bound: if position == 0 {
                Vec::new()
            } else {
                separator_of(range.first)
            },
            chunks: coin_chunks_within(tally, range, chunk_bytes),
        });
    }
    Some(strands)
}

/// The chunks of the coins of `range` alone. The last chunk of a whole run answers for every key after
/// it; that of a strand stops where the next strand starts.
fn coin_chunks_within(
    tally: &PrefixTally,
    range: PrefixChunk,
    chunk_bytes: u64,
) -> Vec<PrefixChunk> {
    let coins = tally.only(EntryKind::Coin, range.first, range.last);
    let mut chunks = chunks_of(&coins, chunk_bytes);
    if let Some(last_chunk) = chunks.last_mut() {
        last_chunk.last = range.last;
    }
    chunks
}

/// The separator that admits the keys from `prefix` on.
fn separator_of(prefix: usize) -> Vec<u8> {
    let first_bytes = u16::try_from(prefix).unwrap_or(u16::MAX);
    first_bytes.to_be_bytes().to_vec()
}

/// What a thread wrote of a strand, synced, and the time its passes and its sorts took.
enum WrittenStrand {
    Coins(Vec<WrittenSegment>, Duration),
    Deletions(DeletionList, Duration),
}

/// Writes the entries of `source` as the run `number`, which holds the units up to `commit`, each of
/// `strands` on a thread of its own.
///
/// # Errors
///
/// The first failure of a strand: a storage failure, or a coin the current table cannot encode.
pub(crate) fn write_strands(
    context: &MergeContext,
    source: &dyn RunSource,
    (number, commit): (SegmentNumber, UnitCommit),
    strands: Vec<Strand>,
) -> Result<RunFromSource, EngineError> {
    let thread_count = NonZeroUsize::new(strands.len()).unwrap_or(NonZeroUsize::MIN);
    let mut next_strand = strands.into_iter();
    let write = |strand: Strand| write_strand(context, source, number, strand);
    let mut coins = Vec::new();
    let mut deletion_list = None;
    let mut scan_time = Duration::ZERO;
    // Every strand is written: the caller never ends the work before the last.
    let _written = make_in_order(
        thread_count,
        &mut || next_strand.next(),
        &write,
        &mut |written| {
            let strand_scan_time = match written {
                WrittenStrand::Coins(segments, strand_scan_time) => {
                    coins.extend(segments);
                    strand_scan_time
                }
                WrittenStrand::Deletions(list, strand_scan_time) => {
                    deletion_list = Some(list);
                    strand_scan_time
                }
            };
            // The strands scan at once: the longest is what the write waits for.
            scan_time = scan_time.max(strand_scan_time);
            ControlFlow::Continue(())
        },
    )?;
    let deletion_list = deletion_list.ok_or(EngineError::MaintenanceVanished)?;
    Ok(RunFromSource {
        written: WrittenRun::of_files(context, coins, deletion_list, commit)?,
        scan_time,
    })
}

fn write_strand(
    context: &MergeContext,
    source: &dyn RunSource,
    number: SegmentNumber,
    strand: Strand,
) -> Result<WrittenStrand, EngineError> {
    let mut scan_time = Duration::ZERO;
    match strand {
        Strand::Coins {
            lower_bound,
            chunks,
        } => {
            let mut output = MergeOutput::starting_at(context, lower_bound);
            for chunk in chunks {
                context.faults.check(WriteStep::RunChunkWrite)?;
                scan_time += for_each_coin_of(source, chunk, |outpoint, coin| {
                    output.emit_coin(outpoint, coin)
                })?;
            }
            Ok(WrittenStrand::Coins(output.finish()?, scan_time))
        }
        Strand::Deletions { chunks } => {
            let mut deletions = RunDeletionsWriter::create(context, number)?;
            for chunk in chunks {
                context.faults.check(WriteStep::RunChunkWrite)?;
                scan_time +=
                    for_each_deletion_of(source, chunk, |outpoint| deletions.push(outpoint))?;
            }
            Ok(WrittenStrand::Deletions(deletions.finish()?, scan_time))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::run_source::PrefixTally;
    use crate::engine::runs_maintenance::tests::settings;

    const SEGMENT_BYTES: u64 = 1_000 * STORED_COIN_BYTES;
    const THREE_COIN_STRANDS: StrandLimits = StrandLimits {
        chunk_bytes: 1 << 20,
        most_coin_strands: NonZeroUsize::new(3).unwrap(),
    };

    /// `coin_count` coins spread over every prefix, and a deletion for each ten.
    fn tally_of_coins(coin_count: usize) -> PrefixTally {
        let mut tally = PrefixTally::empty();
        for position in 0..coin_count {
            let prefix = position * KEY_PREFIX_COUNT / coin_count;
            tally.add_entry(prefix, EntryKind::Coin);
            if position % 10 == 0 {
                tally.add_entry(prefix, EntryKind::Deletion);
            }
        }
        tally
    }

    /// The first and last prefix of each strand of coins, and its lower bound.
    fn coin_ranges(strands: &[Strand]) -> Vec<(Vec<u8>, usize, usize)> {
        let mut ranges = Vec::new();
        for strand in strands {
            if let Strand::Coins {
                lower_bound,
                chunks,
            } = strand
            {
                let first = chunks.first().unwrap().first;
                let last = chunks.last().unwrap().last;
                ranges.push((lower_bound.clone(), first, last));
            }
        }
        ranges
    }

    /// Three strands of a third of the coins each, and one of the deletions, however the coins fall on the
    /// prefixes: what the cuts leave makes no strand of its own.
    #[test]
    fn passing_a_large_run_has_as_many_strands_as_asked() {
        let third = KEY_PREFIX_COUNT / 3;
        for coin_count in [30_000, 200_000, 250_001] {
            let tally = tally_of_coins(coin_count);
            let strands = strands_of(&tally, SEGMENT_BYTES, THREE_COIN_STRANDS).unwrap();

            let ranges = coin_ranges(&strands);
            assert_eq!((strands.len(), ranges.len()), (4, 3), "{coin_count}");
            for (position, (_, first, _)) in ranges.iter().enumerate() {
                let is_a_third_after = first.abs_diff(position * third) < KEY_PREFIX_COUNT / 50;
                assert!(is_a_third_after, "{coin_count}: {first}");
            }
        }
    }

    /// Two halves of a segment make two strands; one coin less is written by one thread.
    #[test]
    fn breaking_a_run_under_a_segment_is_not_cut() {
        assert!(strands_of(&tally_of_coins(999), SEGMENT_BYTES, THREE_COIN_STRANDS).is_none());
        let strands = strands_of(&tally_of_coins(1_000), SEGMENT_BYTES, THREE_COIN_STRANDS);
        assert_eq!(coin_ranges(&strands.unwrap()).len(), 2);
    }

    /// One strand asked, as in lockstep, is the write of one thread, whatever the run holds.
    #[test]
    fn neutral_one_strand_asked_leaves_the_run_to_one_thread() {
        let limits = StrandLimits {
            most_coin_strands: NonZeroUsize::MIN,
            ..THREE_COIN_STRANDS
        };
        assert!(strands_of(&tally_of_coins(30_000), SEGMENT_BYTES, limits).is_none());
    }

    /// In lockstep the steps of a run follow one order: one strand of coins. Beside the blocks, one more than
    /// the threads that compact.
    #[test]
    fn neutral_in_lockstep_a_run_has_one_strand() {
        let lockstep = settings(MaintenanceMode::Lockstep);
        let beside_the_blocks = settings(MaintenanceMode::Background);
        assert_eq!(most_coin_strands(&lockstep).get(), 1);
        let compacting = beside_the_blocks.compacting_threads.get();
        assert_eq!(most_coin_strands(&beside_the_blocks).get(), compacting + 1);
    }

    /// Each strand starts right after the one before, at the key its lower bound says: every key is in one
    /// strand, and in one only.
    #[test]
    fn inverse_the_strands_cover_every_key_once() {
        let strands = strands_of(&tally_of_coins(30_000), SEGMENT_BYTES, THREE_COIN_STRANDS);

        let ranges = coin_ranges(&strands.unwrap());
        assert_eq!(ranges[0].0, Vec::<u8>::new());
        for pair in ranges.windows(2) {
            let (_, _, last_before) = &pair[0];
            let (lower_bound, first, _) = &pair[1];
            assert_eq!(*first, last_before + 1);
            assert_eq!(*lower_bound, separator_of(*first));
        }
        assert_eq!(ranges.last().unwrap().2, KEY_PREFIX_COUNT - 1);
    }

    /// The references that all the strands hold at once stay within the bytes given.
    #[test]
    fn derived_the_strands_share_the_memory_of_one_write() {
        let limits = StrandLimits {
            chunk_bytes: 64 * 1024,
            ..THREE_COIN_STRANDS
        };
        let strands = strands_of(&tally_of_coins(30_000), SEGMENT_BYTES, limits).unwrap();

        let held_at_once: u64 = strands.iter().map(largest_chunk_bytes).sum();
        assert!(held_at_once <= limits.chunk_bytes, "{held_at_once}");
    }

    fn largest_chunk_bytes(strand: &Strand) -> u64 {
        let (Strand::Coins { chunks, .. } | Strand::Deletions { chunks }) = strand;
        chunks
            .iter()
            .map(PrefixChunk::reference_bytes)
            .max()
            .unwrap()
    }
}
