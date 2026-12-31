// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Coins read ahead for a block that waits for its turn: found by the reading threads down to
//! the answer, so that the block's thread only takes it.
//!
//! The reading threads look the coins up in the cold index as it stood when they were asked,
//! with the very function the block's thread uses ([`ColdIndex::coin`]). The answer is used
//! only while the engine still answers from that index alone: once a run is written or a merge
//! installed, or while coins wait in the young zone, what was read is dropped and the coins
//! are looked up again. Reading ahead is only ever an optimisation: a coin that was not read is
//! never said to be absent.

use std::cell::Cell;
use std::collections::HashSet;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};

use crate::contract::{ApplyError, Coin, OutPoint};
use crate::engine::cold::{ColdIndex, ColdLookup, PlannedLookups};
use crate::engine::read_ahead::{FoundAhead, LookedUpAhead, ScriptsKept, look_up, reader_vanished};
use crate::engine::segment_file::SegmentFiles;

/// The coins to look up ahead for one block, and the number their reading goes by.
pub(crate) struct WantedCoins {
    pub(crate) number: u64,
    pub(crate) outpoints: Vec<OutPoint>,
}

/// The coins asked ahead for one block, shared by the reading jobs.
pub(crate) struct AheadReading {
    number: u64,
    /// In key order, each once.
    outpoints: Vec<OutPoint>,
    cold: ColdIndex,
    files: Arc<SegmentFiles>,
    gathered: Mutex<Gathered>,
    reply: Sender<Result<ReadCoins, ApplyError>>,
}

/// What the jobs of a block read so far.
#[derive(Default)]
struct Gathered {
    jobs_left: usize,
    found: FoundAhead,
    left_out: HashSet<OutPoint>,
    failure: Option<ApplyError>,
}

impl AheadReading {
    /// The reading of the coins `wanted` from `cold`, whose answer goes to `reply`.
    pub(crate) fn new(
        wanted: WantedCoins,
        cold: ColdIndex,
        files: Arc<SegmentFiles>,
        reply: Sender<Result<ReadCoins, ApplyError>>,
    ) -> AheadReading {
        let WantedCoins {
            number,
            mut outpoints,
        } = wanted;
        outpoints.sort_unstable();
        outpoints.dedup();
        AheadReading {
            number,
            outpoints,
            cold,
            files,
            gathered: Mutex::new(Gathered::default()),
            reply,
        }
    }

    /// The number the reading goes by.
    pub(crate) fn number(&self) -> u64 {
        self.number
    }

    /// The pages to read, sorted.
    pub(crate) fn plan(&self) -> PlannedLookups {
        self.cold.plan_lookups_of(&self.outpoints)
    }

    /// Notes that `job_count` jobs will read; with none, the answer is given at once.
    pub(crate) fn expect_jobs(&self, job_count: usize) {
        if job_count == 0 {
            self.answer(Gathered::default());
            return;
        }
        let mut gathered = self.gathered.lock().unwrap_or_else(PoisonError::into_inner);
        gathered.jobs_left = job_count;
    }

    /// Reads the pages of `lookups`; the last job to end gives the answer.
    pub(crate) fn read(&self, lookups: &[ColdLookup]) {
        let read = look_up(&self.files, lookups, ScriptsKept::UpToAverage);
        let mut gathered = self.gathered.lock().unwrap_or_else(PoisonError::into_inner);
        match read {
            Ok((found, _times)) => {
                gathered.left_out.extend(left_out_of(lookups, &found));
                gathered.found.extend(found);
            }
            Err(failure) => gathered.failure = Some(failure),
        }
        gathered.jobs_left = gathered.jobs_left.saturating_sub(1);
        if gathered.jobs_left > 0 {
            return;
        }
        let whole = std::mem::take(&mut *gathered);
        drop(gathered);
        self.answer(whole);
    }

    fn answer(&self, gathered: Gathered) {
        let answer = match gathered.failure {
            Some(failure) => Err(failure),
            None => self.resolve(&gathered),
        };
        // A block that no longer waits dropped its claim: nothing to tell.
        let _claim_dropped = self.reply.send(answer).is_err();
    }

    /// The coin at each outpoint, from the pages read.
    fn resolve(&self, gathered: &Gathered) -> Result<ReadCoins, ApplyError> {
        let source = LookedUpAhead {
            found: &gathered.found,
            fallback: &self.files,
            read_on_demand: Cell::new(0),
        };
        let mut answers = Vec::with_capacity(self.outpoints.len());
        for outpoint in &self.outpoints {
            let answer = if gathered.left_out.contains(outpoint) {
                ReadCoin::Unread
            } else {
                ReadCoin::Answered(
                    self.cold
                        .coin(&self.cold.key_hasher.key(outpoint), &source)?,
                )
            };
            answers.push((*outpoint, answer));
        }
        Ok(ReadCoins {
            answers,
            next_position: 0,
        })
    }
}

/// The outpoints of `lookups` whose page was read and whose answer `found` lacks: their
/// scripts passed what a job may keep.
fn left_out_of(lookups: &[ColdLookup], found: &FoundAhead) -> Vec<OutPoint> {
    if found.len() == lookups.len() {
        return Vec::new();
    }
    let mut left_out = Vec::new();
    for lookup in lookups {
        if !found.contains_key(&(lookup.outpoint, lookup.address)) {
            left_out.push(lookup.outpoint);
        }
    }
    left_out
}

/// What the reading threads say of a coin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReadCoin {
    /// The coin, or that no page holds it.
    Answered(Option<Coin>),
    /// Never asked, given already, or of a script too large to be kept: to be read at its
    /// block's turn.
    Unread,
}

/// The coins read for a block, in key order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReadCoins {
    answers: Vec<(OutPoint, ReadCoin)>,
    /// Where the next coin asked for stands, when they are asked for in key order.
    next_position: usize,
}

impl ReadCoins {
    /// The answer for `outpoint`, given once.
    pub(crate) fn take(&mut self, outpoint: &OutPoint) -> ReadCoin {
        let is_next = self
            .answers
            .get(self.next_position)
            .is_some_and(|(read, _)| read == outpoint);
        if !is_next {
            let found = self
                .answers
                .binary_search_by_key(outpoint, |(read, _)| *read);
            let Ok(position) = found else {
                return ReadCoin::Unread;
            };
            self.next_position = position;
        }
        let Some((_, answer)) = self.answers.get_mut(self.next_position) else {
            return ReadCoin::Unread;
        };
        self.next_position = self.next_position.saturating_add(1);
        std::mem::replace(answer, ReadCoin::Unread)
    }

    /// The coins asked for.
    pub(crate) fn len(&self) -> usize {
        self.answers.len()
    }
}

/// Coins being read on the reading threads for a block to come
/// ([`crate::engine::PageStore::read_ahead`]). Dropped before it is used, it costs the reads
/// and nothing else.
pub struct CoinsAhead {
    /// The number of the reading, for the reading threads.
    number: u64,
    answer: Receiver<Result<ReadCoins, ApplyError>>,
    /// The index the coins are looked up in.
    cold: ColdIndex,
}

impl CoinsAhead {
    pub(crate) fn new(
        number: u64,
        answer: Receiver<Result<ReadCoins, ApplyError>>,
        cold: ColdIndex,
    ) -> CoinsAhead {
        CoinsAhead {
            number,
            answer,
            cold,
        }
    }

    /// The number of the reading.
    pub(crate) fn number(&self) -> u64 {
        self.number
    }

    /// The coins, if every read is back already.
    pub(crate) fn found_already(&self) -> Option<Result<ReadCoins, ApplyError>> {
        self.answer.try_recv().ok()
    }

    /// Whether the coins were looked up in `cold`, the very same segments and runs.
    pub(crate) fn is_of(&self, cold: &ColdIndex) -> bool {
        self.cold.is_the_same_as(cold)
    }

    /// The coins, once every read is back.
    pub(crate) fn collect(self) -> Result<ReadCoins, ApplyError> {
        self.answer.recv().map_err(|_| reader_vanished())?
    }
}

impl std::fmt::Debug for CoinsAhead {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CoinsAhead(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::{ReadCoin, ReadCoins, left_out_of};
    use crate::contract::{Coin, OutPoint};
    use crate::engine::cold::{ColdLookup, PageKind};
    use crate::engine::read_ahead::{FoundAhead, PageAnswer};
    use crate::engine::segment_format::{PageAddress, SegmentNumber};

    fn outpoint(number: u8) -> OutPoint {
        OutPoint {
            txid: [number; 32],
            output_index: 0,
        }
    }

    fn coin(amount_sats: u64) -> Coin {
        Coin {
            height: 1,
            is_coinbase: false,
            amount_sats,
            script_pubkey: vec![0x51].into(),
        }
    }

    /// Coins 1 and 5 found, 3 nowhere, 7 left out for its size.
    fn read_coins() -> ReadCoins {
        ReadCoins {
            answers: vec![
                (outpoint(1), ReadCoin::Answered(Some(coin(10)))),
                (outpoint(3), ReadCoin::Answered(None)),
                (outpoint(5), ReadCoin::Answered(Some(coin(50)))),
                (outpoint(7), ReadCoin::Unread),
            ],
            next_position: 0,
        }
    }

    #[test]
    fn passing_coins_asked_in_key_order_are_all_given() {
        let mut read = read_coins();

        assert_eq!(read.take(&outpoint(1)), ReadCoin::Answered(Some(coin(10))));
        assert_eq!(read.take(&outpoint(3)), ReadCoin::Answered(None));
        assert_eq!(read.take(&outpoint(5)), ReadCoin::Answered(Some(coin(50))));
    }

    /// Never asked, left out, or given already: read at the block's turn, never "no coin".
    #[test]
    fn breaking_a_coin_not_read_is_never_said_absent() {
        let mut read = read_coins();

        assert_eq!(read.take(&outpoint(2)), ReadCoin::Unread);
        assert_eq!(read.take(&outpoint(7)), ReadCoin::Unread);
        assert_eq!(read.take(&outpoint(1)), ReadCoin::Answered(Some(coin(10))));
        assert_eq!(read.take(&outpoint(1)), ReadCoin::Unread);
        assert_eq!(read.take(&outpoint(9)), ReadCoin::Unread);
    }

    #[test]
    fn inverse_coins_asked_backwards_are_found_too() {
        let mut read = read_coins();

        assert_eq!(read.take(&outpoint(5)), ReadCoin::Answered(Some(coin(50))));
        assert_eq!(read.take(&outpoint(3)), ReadCoin::Answered(None));
        assert_eq!(read.take(&outpoint(1)), ReadCoin::Answered(Some(coin(10))));
    }

    /// A page read without an answer for its coin: the script was too large to be kept. A coin that no page
    /// holds has an answer, and is not left out.
    #[test]
    fn derived_the_coins_left_out_are_those_without_an_answer() {
        let address = PageAddress {
            segment: SegmentNumber(1),
            offset_bytes: 0,
            size_bytes: 512,
        };
        let lookups = [1, 2, 3].map(|number| ColdLookup {
            address,
            outpoint: outpoint(number),
            page_kind: PageKind::Coins,
        });
        let mut found = FoundAhead::new();
        found.insert((outpoint(1), address), PageAnswer::Coin(Some(coin(10))));
        found.insert((outpoint(3), address), PageAnswer::Coin(None));
        assert_eq!(left_out_of(&lookups, &found), [outpoint(2)]);
        found.insert((outpoint(2), address), PageAnswer::Coin(None));
        assert_eq!(left_out_of(&lookups, &found), []);
        assert_eq!(read_coins().len(), 4);
    }
}
