// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Pass 2 of the building of a table of shared scripts (`script_census.rs`): every script of the
//! set is offered again, and the first one met for each ranked key fills its entry.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicUsize, Ordering};

use bitcoin2050_compact_encoding::{OutputScriptKind, classify_output_script};

use crate::engine::script_census::{census_key, stored_size_of};
use crate::engine::set_in_parts::SetInParts;
use crate::in_order::make_in_order;
use crate::script_table::{PlacedTable, ScriptTable, ScriptTableError};

/// The scripts worth sharing, by key, with their rank, and the table they fill at their
/// places (or why it could not be placed).
#[derive(Debug)]
pub struct ScriptRanking {
    ranks: HashMap<u64, u32>,
    placed: Result<PlacedTable, ScriptTableError>,
}

/// The ranking of the keys of `worth_sharing`, most used first.
pub(crate) fn ranking_of(mut worth_sharing: Vec<(u64, u64)>) -> ScriptRanking {
    worth_sharing.sort_unstable_by(|first, second| second.cmp(first));
    let sizes_bytes = worth_sharing
        .iter()
        .map(|(_, key)| usize::try_from(stored_size_of(*key)).unwrap_or(usize::MAX));
    let placed = PlacedTable::with_sizes(sizes_bytes);
    let mut ranks = HashMap::with_capacity(worth_sharing.len());
    for (rank, (_, key)) in (0_u32..).zip(&worth_sharing) {
        ranks.insert(*key, rank);
    }
    ScriptRanking { ranks, placed }
}

impl ScriptRanking {
    /// Pass 2: offers the script of one coin; the first script met for a ranked key fills
    /// its entry.
    pub fn offer(&mut self, script_pubkey: &[u8]) {
        let Some(offered) = RankedScript::find(&self.ranks, script_pubkey) else {
            return;
        };
        if let Ok(placed) = self.placed.as_mut() {
            placed.fill(offered.position, offered.kind, offered.stored_bytes);
        }
    }

    /// Pass 2 on `thread_count` threads: offers the script of every coin of `set`. The table is
    /// the one [`ScriptRanking::offer`] makes of the same coins in key order.
    ///
    /// # Errors
    ///
    /// The first part of `set`, in key order, that could not be read.
    pub fn offer_in_parts<Set: SetInParts>(
        &mut self,
        set: &Set,
        thread_count: NonZeroUsize,
    ) -> Result<(), Set::Failure> {
        let ScriptRanking { ranks, placed } = self;
        let Ok(placed) = placed.as_mut() else {
            return Ok(());
        };
        let first_parts = FirstParts::for_entries(ranks.len());
        let read_part = |part_position: usize| -> Result<FoundScripts, Set::Failure> {
            let mut found = FoundScripts::default();
            set.read_part(part_position, &mut |_outpoint, coin| {
                if let Some(offered) = RankedScript::find(ranks, &coin.script_pubkey)
                    && first_parts.is_first_seen_in(part_position, offered.position)
                {
                    found.keep(&offered);
                }
                Ok(())
            })?;
            Ok(found)
        };
        let mut part_positions = 0..set.part_count();
        // Once every entry is found, the parts to come, all after those begun, fill none.
        let mut next_part = || {
            if first_parts.is_every_entry_seen() {
                None
            } else {
                part_positions.next()
            }
        };
        // The caller never ends the pass before that.
        let _offered = make_in_order(thread_count, &mut next_part, &read_part, &mut |found| {
            found.fill(placed);
            ControlFlow::Continue(())
        })?;
        Ok(())
    }

    /// The table, entries in rank order. An entry no script filled (pass 2 saw other
    /// coins than pass 1) is left out.
    ///
    /// # Errors
    ///
    /// [`ScriptTableError`] from the table.
    pub fn into_table(self) -> Result<ScriptTable, ScriptTableError> {
        let ScriptRanking { ranks, placed } = self;
        // The ranks are of no use once the entries are placed: they go before the index
        // is built.
        drop(ranks);
        placed?.into_table()
    }
}

/// A script whose key is ranked, and the place of its entry.
struct RankedScript<'script> {
    position: usize,
    kind: OutputScriptKind,
    stored_bytes: &'script [u8],
}

impl<'script> RankedScript<'script> {
    /// `script_pubkey` if its key is in `ranks`.
    fn find(
        ranks: &HashMap<u64, u32>,
        script_pubkey: &'script [u8],
    ) -> Option<RankedScript<'script>> {
        let classified = classify_output_script(script_pubkey);
        let key = census_key(classified.kind, classified.stored_bytes);
        let rank = ranks.get(&key)?;
        Some(RankedScript {
            position: usize::try_from(*rank).ok()?,
            kind: classified.kind,
            stored_bytes: classified.stored_bytes,
        })
    }
}

/// The first part, among those read so far, where each entry's script was seen. Most scripts of a
/// set were met before: a thread passes over them without a word to the others.
struct FirstParts {
    of_entries: Vec<AtomicUsize>,
    unseen_entry_count: AtomicUsize,
}

impl FirstParts {
    const NOT_SEEN: usize = usize::MAX;

    fn for_entries(entry_count: usize) -> FirstParts {
        let mut first_parts = Vec::with_capacity(entry_count);
        first_parts.resize_with(entry_count, || AtomicUsize::new(FirstParts::NOT_SEEN));
        FirstParts {
            of_entries: first_parts,
            unseen_entry_count: AtomicUsize::new(entry_count),
        }
    }

    /// Whether the entry at `entry_position` was seen in no part up to `part_position`, this one
    /// included. A later part may have seen it already: this one comes first and fills the entry.
    fn is_first_seen_in(&self, part_position: usize, entry_position: usize) -> bool {
        let Some(first_part) = self.of_entries.get(entry_position) else {
            return false;
        };
        // Alone on its cache line in the common case, a read costs nothing to the other threads.
        if first_part.load(Ordering::Relaxed) <= part_position {
            return false;
        }
        let first_seen_in = first_part.fetch_min(part_position, Ordering::Relaxed);
        if first_seen_in == FirstParts::NOT_SEEN {
            self.unseen_entry_count.fetch_sub(1, Ordering::Relaxed);
        }
        first_seen_in > part_position
    }

    fn is_every_entry_seen(&self) -> bool {
        self.unseen_entry_count.load(Ordering::Relaxed) == 0
    }
}

/// The scripts a part offers to the table, their bytes end to end.
#[derive(Default)]
struct FoundScripts {
    scripts: Vec<FoundScript>,
    stored_bytes: Vec<u8>,
}

struct FoundScript {
    position: usize,
    kind: OutputScriptKind,
    size_bytes: usize,
}

impl FoundScripts {
    fn keep(&mut self, offered: &RankedScript<'_>) {
        self.scripts.push(FoundScript {
            position: offered.position,
            kind: offered.kind,
            size_bytes: offered.stored_bytes.len(),
        });
        self.stored_bytes.extend_from_slice(offered.stored_bytes);
    }

    fn fill(&self, placed: &mut PlacedTable) {
        let mut bytes_left = self.stored_bytes.as_slice();
        for script in &self.scripts {
            let Some((stored_bytes, after)) = bytes_left.split_at_checked(script.size_bytes) else {
                return;
            };
            placed.fill(script.position, script.kind, stored_bytes);
            bytes_left = after;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        reason = "helpers of the tests: a failure is the test failure, with its location"
    )]

    use std::num::NonZeroUsize;

    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{FirstParts, ScriptRanking};
    use crate::contract::{Coin, OutPoint};
    use crate::engine::error::EngineError;
    use crate::engine::script_census::ScriptCensus;
    use crate::engine::set_in_parts::SetInParts;

    const SEVERAL_THREADS: NonZeroUsize = NonZeroUsize::new(4).unwrap();
    const COINS_PER_PART: usize = 7;
    const COIN_COUNT: u16 = 900;
    /// Fewer scripts than coins: each comes back in many parts.
    const SCRIPT_COUNT: u16 = 130;

    /// Coins in parts, one of which may be unreadable.
    struct CoinsInParts {
        coins: Vec<(OutPoint, Coin)>,
        unreadable_part: Option<usize>,
    }

    impl SetInParts for CoinsInParts {
        type Failure = EngineError;

        fn part_count(&self) -> usize {
            self.coins.chunks(COINS_PER_PART).count()
        }

        fn read_part(
            &self,
            position: usize,
            visit: &mut dyn FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
        ) -> Result<(), EngineError> {
            if self.unreadable_part == Some(position) {
                return Err(EngineError::WalkStopped {
                    reason: format!("part {position}"),
                });
            }
            for (outpoint, coin) in self.coins.chunks(COINS_PER_PART).nth(position).unwrap() {
                visit(outpoint, coin)?;
            }
            Ok(())
        }
    }

    fn coins_in_parts() -> CoinsInParts {
        let mut coins = Vec::new();
        for number in 0..COIN_COUNT {
            let mut txid = [0; 32];
            txid[..2].copy_from_slice(&number.to_be_bytes());
            let script_number = number.wrapping_mul(31) % SCRIPT_COUNT;
            let outpoint = OutPoint {
                txid,
                output_index: 0,
            };
            let coin = Coin {
                height: 1,
                is_coinbase: false,
                amount_sats: 1,
                script_pubkey: [&[0x00, 0x14][..], &[7; 18], &script_number.to_be_bytes()]
                    .concat()
                    .into(),
            };
            coins.push((outpoint, coin));
        }
        CoinsInParts {
            coins,
            unreadable_part: None,
        }
    }

    fn ranking_of(set: &CoinsInParts) -> ScriptRanking {
        let mut census = ScriptCensus::default();
        for (_outpoint, coin) in &set.coins {
            census.add(&coin.script_pubkey);
        }
        census.into_ranking()
    }

    fn table_on(set: &CoinsInParts, thread_count: NonZeroUsize) -> Vec<u8> {
        let mut ranking = ranking_of(set);
        ranking.offer_in_parts(set, thread_count).unwrap();
        ranking.into_table().unwrap().encode()
    }

    #[test]
    fn passing_scripts_offered_in_parts_make_the_table_of_scripts_offered_one_by_one() {
        let set = coins_in_parts();
        let mut ranking = ranking_of(&set);
        for (_outpoint, coin) in &set.coins {
            ranking.offer(&coin.script_pubkey);
        }
        let table = ranking.into_table().unwrap();
        assert_eq!(table.len(), usize::from(SCRIPT_COUNT));
        assert_eq!(table_on(&set, SEVERAL_THREADS), table.encode());
    }

    #[test]
    fn neutral_the_number_of_threads_changes_no_entry() {
        let set = coins_in_parts();
        assert_eq!(
            table_on(&set, NonZeroUsize::MIN),
            table_on(&set, SEVERAL_THREADS)
        );
    }

    #[test]
    fn breaking_the_first_part_that_cannot_be_read_is_the_failure() {
        let mut set = coins_in_parts();
        let mut ranking = ranking_of(&set);
        set.unreadable_part = Some(3);
        let refusal = ranking.offer_in_parts(&set, SEVERAL_THREADS).unwrap_err();
        let expected = EngineError::WalkStopped {
            reason: "part 3".to_owned(),
        };
        assert_eq!(refusal.to_string(), expected.to_string());
    }

    /// An entry seen again in an earlier part is still one entry: the pass goes on until each is
    /// found.
    #[test]
    fn neutral_an_entry_seen_in_two_parts_counts_once() {
        let first_parts = FirstParts::for_entries(2);
        assert!(first_parts.is_first_seen_in(5, 0));
        assert!(first_parts.is_first_seen_in(3, 0));
        assert!(!first_parts.is_first_seen_in(4, 0));
        assert!(!first_parts.is_every_entry_seen());
        assert!(first_parts.is_first_seen_in(9, 1));
        assert!(first_parts.is_every_entry_seen());
    }

    /// Coins in parts, and how many parts were read.
    struct CountedParts {
        parts: CoinsInParts,
        read_count: AtomicUsize,
    }

    impl SetInParts for CountedParts {
        type Failure = EngineError;

        fn part_count(&self) -> usize {
            self.parts.part_count()
        }

        fn read_part(
            &self,
            position: usize,
            visit: &mut dyn FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
        ) -> Result<(), EngineError> {
            self.read_count.fetch_add(1, Ordering::Relaxed);
            self.parts.read_part(position, visit)
        }
    }

    /// The parts after the one that shows the last script are not read, and the table is the same.
    #[test]
    fn derived_the_pass_stops_once_every_script_is_found() {
        let set = CountedParts {
            parts: coins_in_parts(),
            read_count: AtomicUsize::new(0),
        };
        let mut census = ScriptCensus::default();
        let mut offered_one_by_one = ScriptCensus::default();
        for (_, coin) in &set.parts.coins {
            census.add(&coin.script_pubkey);
            offered_one_by_one.add(&coin.script_pubkey);
        }
        let mut ranking = census.into_ranking();
        let mut expected = offered_one_by_one.into_ranking();
        for (_, coin) in &set.parts.coins {
            expected.offer(&coin.script_pubkey);
        }

        ranking.offer_in_parts(&set, NonZeroUsize::MIN).unwrap();

        // The scripts come back every 130 coins, 7 to a part.
        let parts_with_every_script = usize::from(SCRIPT_COUNT).div_ceil(COINS_PER_PART);
        assert_eq!(set.read_count.into_inner(), parts_with_every_script);
        assert!(parts_with_every_script < set.parts.part_count() / 2);
        let table = ranking.into_table().unwrap();
        assert_eq!(table.encode(), expected.into_table().unwrap().encode());
    }
}
