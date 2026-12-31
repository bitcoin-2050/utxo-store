// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Putting the entries of a hash table in the order of their outpoints.
//!
//! The first bits of a txid spread the entries evenly, as those of any hash do: they are counted, put
//! straight in as many groups as there are entries, and each group, of one entry or two, is sorted by whole
//! keys. Twice as fast as a sort of the whole at any size. Txids that start alike, which nothing forbids,
//! make large groups: the sort of the whole, then, and the same order.

use crate::contract::OutPoint;

/// The most groups made: past the cache of a processor, their count costs more than it saves.
const MOST_GROUP_BITS: u32 = 16;

/// An entry with the first bytes of its key, which tell nearly all of them apart.
#[derive(Clone, Copy)]
struct Placed<Entry> {
    first_bytes: u64,
    entry: Entry,
}

/// `entries` in the order of the outpoints that `outpoint_of` gives.
pub(crate) fn in_key_order<Entry: Copy>(
    entries: impl Iterator<Item = Entry>,
    outpoint_of: impl Fn(&Entry) -> &OutPoint,
) -> Vec<Entry> {
    let unsorted: Vec<Placed<Entry>> = entries
        .map(|entry| Placed {
            first_bytes: first_bytes_of(outpoint_of(&entry)),
            entry,
        })
        .collect();
    let mut grouped = Grouped::from_unsorted(&unsorted);
    for group in grouped.groups_mut() {
        group.sort_unstable_by(|left, right| {
            let by_first_bytes = left.first_bytes.cmp(&right.first_bytes);
            by_first_bytes.then_with(|| outpoint_of(&left.entry).cmp(outpoint_of(&right.entry)))
        });
    }
    grouped.placed.iter().map(|placed| placed.entry).collect()
}

fn first_bytes_of(outpoint: &OutPoint) -> u64 {
    let first_bytes = outpoint.txid.first_chunk().copied();
    u64::from_be_bytes(first_bytes.unwrap_or_default())
}

/// Entries put together by the first bits of their keys, the groups in the order of these bits.
struct Grouped<Entry> {
    placed: Vec<Placed<Entry>>,
    /// The entries of each group.
    counts: Vec<usize>,
}

impl<Entry: Copy> Grouped<Entry> {
    fn from_unsorted(unsorted: &[Placed<Entry>]) -> Grouped<Entry> {
        let group_bits = unsorted
            .len()
            .checked_ilog2()
            .unwrap_or(0)
            .clamp(1, MOST_GROUP_BITS);
        let group_of = |placed: &Placed<Entry>| {
            let first_bits = placed.first_bytes >> (u64::BITS - group_bits);
            usize::try_from(first_bits).unwrap_or(0)
        };
        let mut counts = vec![0; 1 << group_bits];
        for placed in unsorted {
            if let Some(count) = counts.get_mut(group_of(placed)) {
                *count += 1;
            }
        }
        let mut next_places = Vec::with_capacity(counts.len());
        let mut entries_before = 0;
        for count in &counts {
            next_places.push(entries_before);
            entries_before += count;
        }
        // Every place is written once: what is there before serves for its size alone.
        let mut grouped = unsorted.to_vec();
        for placed in unsorted {
            let Some(next_place) = next_places.get_mut(group_of(placed)) else {
                continue;
            };
            if let Some(place) = grouped.get_mut(*next_place) {
                *place = *placed;
            }
            *next_place += 1;
        }
        Grouped {
            placed: grouped,
            counts,
        }
    }

    /// The groups of several entries.
    fn groups_mut(&mut self) -> impl Iterator<Item = &mut [Placed<Entry>]> {
        let mut rest = self.placed.as_mut_slice();
        let groups = self.counts.iter().map(move |count| {
            let (group, after) = std::mem::take(&mut rest).split_at_mut(*count);
            rest = after;
            group
        });
        groups.filter(|group| group.len() > 1)
    }
}

#[cfg(test)]
mod tests {
    use super::{MOST_GROUP_BITS, in_key_order};
    use crate::contract::OutPoint;

    /// `count` outpoints whose txids start with what `first_bytes_of` makes of their position.
    fn outpoints(count: u64, first_bytes_of: impl Fn(u64) -> u64) -> Vec<OutPoint> {
        let positions = 0..count;
        positions
            .map(|position| {
                let mut txid = [0; 32];
                txid[..8].copy_from_slice(&first_bytes_of(position).to_be_bytes());
                txid[24..].copy_from_slice(&(count - position).to_le_bytes());
                OutPoint {
                    txid,
                    output_index: u32::try_from(position % 3).unwrap_or_default(),
                }
            })
            .collect()
    }

    /// A multiplier whose products spread over the 64 bits, as the txids do.
    const SPREAD: u64 = 0x9e37_79b9_7f4a_7c15;

    fn sorted_as_a_whole(unsorted: &[OutPoint]) -> Vec<OutPoint> {
        let mut sorted = unsorted.to_vec();
        sorted.sort_unstable();
        sorted
    }

    #[test]
    fn passing_txids_spread_evenly_come_in_key_order() {
        let more_than_groups = 3 << MOST_GROUP_BITS;
        for count in [0, 1, 2, 3, 1_000, more_than_groups] {
            let unsorted = outpoints(count, |position| position.wrapping_mul(SPREAD));
            let sorted = in_key_order(unsorted.iter(), |outpoint| *outpoint);
            let expected = sorted_as_a_whole(&unsorted);
            assert!(sorted.into_iter().eq(&expected), "{count} outpoints");
        }
    }

    /// Whoever chooses the txids may make them all start alike, or go from the first group to the last.
    #[test]
    fn breaking_txids_that_start_alike_come_in_key_order_too() {
        let same_start: fn(u64) -> u64 = |_| u64::MAX;
        let two_ends: fn(u64) -> u64 = |position| if position % 2 == 0 { 0 } else { u64::MAX };
        let one_after_the_other: fn(u64) -> u64 = |position| position;
        for first_bytes in [same_start, two_ends, one_after_the_other] {
            let unsorted = outpoints(5_000, first_bytes);
            let sorted = in_key_order(unsorted.iter(), |outpoint| *outpoint);
            assert!(sorted.into_iter().eq(&sorted_as_a_whole(&unsorted)));
        }
    }
}
