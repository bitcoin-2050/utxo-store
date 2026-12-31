// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Many coins looked up at once, by the thread that asks and by the reading threads.
//!
//! What the memory knows comes first: the coins not written yet, then the pages kept. The pages left
//! are read together. The thread that asks works as the others do, and takes back what none of them
//! has started: it never waits for a thread the system has not woken yet.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};

use crate::contract::{ApplyError, Coin, OutPoint};
use crate::engine::coin_set::{AboveSegments, CoinSet};
use crate::engine::kept_lookups::{
    AnswerAtPlace, KeptJob, LOOKUPS_SIDE_BY_SIDE, WantedInSegments, look_up_side_by_side,
};
use crate::engine::page_cache::PageCache;
use crate::engine::page_reading::{LayerAge, PageReading, PagesRead, PlannedPages, ReadingPart};
use crate::engine::read_ahead::{ReaderPool, Waking, reader_vanished};
use crate::engine::segment_file::SegmentFiles;

/// Under this many batches of coins to look up in the memory, waking a thread takes longer than
/// looking them up.
const MIN_SHARED_BATCHES: usize = 4;
/// The most threads woken for coins looked up in the memory: each costs the one that asks a call to
/// the system, and a few already share all there is to do.
const MOST_THREADS_IN_MEMORY: usize = 8;
/// Pages to read for each thread woken, at least: a page the system holds in its memory takes less
/// time than waking a thread, one on the disk far more.
const MIN_PAGES_PER_THREAD: usize = 4;

/// Which threads look coins up.
#[derive(Clone, Copy)]
pub(crate) enum Readers<'pool> {
    /// The one that asks.
    Alone,
    /// It, and those of the pool.
    With(&'pool ReaderPool),
}

impl Readers<'_> {
    /// How many threads read at the same moment, at most.
    fn most_threads(self) -> usize {
        match self {
            Readers::Alone => 1,
            Readers::With(pool) => pool.thread_count(),
        }
    }
}

/// What is known of a coin that was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Answer {
    /// Nothing yet: at the end, no layer holds it.
    Unknown,
    /// The coin, or `None` when the set does not hold it.
    Known(Option<Coin>),
    /// The same, from a layer: a newer one may say otherwise.
    FromLayer(LayerAge, Option<Coin>),
}

/// Coins asked together, and what is known of each so far.
pub(crate) struct CoinsAsked<'asked> {
    coin_set: &'asked CoinSet,
    files: &'asked Arc<SegmentFiles>,
    outpoints: &'asked [OutPoint],
    readers: Readers<'asked>,
    answers: Vec<Answer>,
}

impl<'asked> CoinsAsked<'asked> {
    pub(crate) fn new(
        coin_set: &'asked CoinSet,
        files: &'asked Arc<SegmentFiles>,
        outpoints: &'asked [OutPoint],
        readers: Readers<'asked>,
    ) -> CoinsAsked<'asked> {
        CoinsAsked {
            coin_set,
            files,
            outpoints,
            readers,
            answers: vec![Answer::Unknown; outpoints.len()],
        }
    }

    /// The coins, in the order they were asked.
    ///
    /// # Errors
    ///
    /// A page that cannot be read or decoded.
    pub(crate) fn find(mut self) -> Result<Vec<Option<Coin>>, ApplyError> {
        if let Some(cache) = &self.files.page_cache {
            self.look_up_in_memory(cache)?;
        }
        self.read_pages()?;
        let mut coins = Vec::with_capacity(self.answers.len());
        for answer in self.answers {
            coins.push(match answer {
                Answer::Known(coin) | Answer::FromLayer(_, coin) => coin,
                Answer::Unknown => None,
            });
        }
        Ok(coins)
    }

    /// Asks the layers above the segments, then the pages of `cache`.
    fn look_up_in_memory(&mut self, cache: &Arc<PageCache>) -> Result<(), ApplyError> {
        let batch_count = self.outpoints.len().div_ceil(LOOKUPS_SIDE_BY_SIDE);
        if let Readers::With(pool) = self.readers
            && batch_count >= MIN_SHARED_BATCHES
        {
            return self.look_up_in_memory_with(pool, cache);
        }
        for batch_start in (0..self.outpoints.len()).step_by(LOOKUPS_SIDE_BY_SIDE) {
            let wanted = self.wanted_in_segments(batch_start);
            let answered = look_up_side_by_side(&self.coin_set.cold, cache, &wanted)?;
            self.take_kept(answered);
        }
        Ok(())
    }

    /// The same, the pages of each batch looked up by whichever thread is free. The coins not
    /// written yet are asked by this one alone: they are not shared.
    fn look_up_in_memory_with(
        &mut self,
        pool: &ReaderPool,
        cache: &Arc<PageCache>,
    ) -> Result<(), ApplyError> {
        let request = pool.next_request_number();
        let cold = Arc::new(self.coin_set.cold.clone());
        let (reply, replies) = mpsc::channel();
        let mut batch_count = 0;
        for batch_start in (0..self.outpoints.len()).step_by(LOOKUPS_SIDE_BY_SIDE) {
            let job = KeptJob {
                request,
                cold: Arc::clone(&cold),
                cache: Arc::clone(cache),
                wanted: self.wanted_in_segments(batch_start),
                reply: reply.clone(),
            };
            let waking = if batch_count < MOST_THREADS_IN_MEMORY {
                Waking::OneThread
            } else {
                Waking::None
            };
            pool.queue_kept_job(job, waking);
            batch_count += 1;
        }
        drop(reply);
        while let Some(job) = pool.take_back(request) {
            job.run();
        }
        for _ in 0..batch_count {
            let answered = replies.recv().map_err(|_| reader_vanished())??;
            self.take_kept(answered);
        }
        Ok(())
    }

    /// Asks the layers above the segments for the batch of coins from `batch_start`, and gives those
    /// they say nothing of. A coin a run may tell of is left to the reading of its pages.
    fn wanted_in_segments(&mut self, batch_start: usize) -> Vec<WantedInSegments> {
        let outpoints = self.outpoints.get(batch_start..).unwrap_or_default();
        let mut wanted = Vec::with_capacity(LOOKUPS_SIDE_BY_SIDE);
        for (position, outpoint) in (batch_start..).zip(outpoints).take(LOOKUPS_SIDE_BY_SIDE) {
            match self.coin_set.answer_above_segments(outpoint) {
                AboveSegments::Coin(coin) => self.answer(position, Answer::Known(coin)),
                AboveSegments::RunsToRead => {}
                AboveSegments::Silent => wanted.push(WantedInSegments {
                    position,
                    outpoint: *outpoint,
                }),
            }
        }
        wanted
    }

    /// Reads the pages that may hold the coins still unknown.
    fn read_pages(&mut self) -> Result<(), ApplyError> {
        let most_threads = self.readers.most_threads();
        let reading = Arc::new(self.planned_reading());
        let page_count = reading.page_count();
        let (reply, replies) = mpsc::channel();
        if let Readers::With(pool) = self.readers {
            let thread_count = (page_count / MIN_PAGES_PER_THREAD).min(most_threads);
            // This thread is one of them.
            let parts = (1..thread_count).map(|_| ReadingPart {
                reading: Arc::clone(&reading),
                reply: reply.clone(),
            });
            pool.queue_reading_parts(parts.collect());
        }
        drop(reply);
        let read = reading.read_pages_left()?;
        drop(reading);
        self.gather(read, page_count, &replies)
    }

    /// The pages to read, in the order the threads take them.
    fn planned_reading(&mut self) -> PageReading {
        let most_threads = self.readers.most_threads();
        self.plan_pages()
            .into_reading(Arc::clone(self.files), most_threads)
    }

    fn plan_pages(&mut self) -> PlannedPages {
        let coin_set = self.coin_set;
        let is_memory_asked = self.files.page_cache.is_some();
        let mut planned = PlannedPages::with_capacity(self.outpoints.len());
        for (position, outpoint) in self.outpoints.iter().enumerate() {
            if self.answers.get(position) != Some(&Answer::Unknown) {
                continue;
            }
            let key = coin_set.cold.key_hasher.key(outpoint);
            if !is_memory_asked && let Some(coin) = coin_set.answer_in_memory(&key) {
                self.answer(position, Answer::Known(coin));
                continue;
            }
            planned.add(&coin_set.cold, &key, position);
        }
        planned
    }

    /// Takes what this thread `read`, then what the others did, until every page is read.
    fn gather(
        &mut self,
        mut read: PagesRead,
        page_count: usize,
        replies: &Receiver<Result<PagesRead, ApplyError>>,
    ) -> Result<(), ApplyError> {
        let mut pages_left = page_count;
        loop {
            pages_left = pages_left.saturating_sub(read.page_count);
            for told in read.answers {
                let is_newest = match self.answers.get(told.position) {
                    Some(Answer::FromLayer(age, _)) => told.age < *age,
                    Some(Answer::Known(_)) | None => false,
                    Some(Answer::Unknown) => true,
                };
                if is_newest {
                    self.answer(told.position, Answer::FromLayer(told.age, told.coin));
                }
            }
            if pages_left == 0 {
                return Ok(());
            }
            read = replies.recv().map_err(|_| reader_vanished())??;
        }
    }

    fn take_kept(&mut self, answered: Vec<AnswerAtPlace>) {
        for (position, coin) in answered {
            self.answer(position, Answer::Known(coin));
        }
    }

    fn answer(&mut self, position: usize, answer: Answer) {
        if let Some(place) = self.answers.get_mut(position) {
            *place = answer;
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

    use super::{CoinsAsked, Readers};
    use crate::contract::{Coin, OutPoint};
    use crate::engine::bulk_load::BulkLoad;
    use crate::engine::journal_format::BlockTag;
    use crate::engine::options::PageStoreOptions;
    use crate::engine::segment_format::PageAddress;
    use crate::engine::store::PageStore;
    use crate::script_table::ScriptTable;

    const THREADS: usize = 16;
    const COIN_COUNT: u32 = 20_000;

    /// A store of a few hundred pages in several segments, and its coins in key order.
    fn store_and_outpoints(name: &str) -> (std::path::PathBuf, PageStore, Vec<OutPoint>) {
        let directory = format!("utxo-store-reads-{}-{name}", std::process::id());
        let directory = crate::test_folders::own_folder().join(directory);
        std::fs::remove_dir_all(&directory).ok();
        let options = PageStoreOptions {
            segment_target_bytes: 256 * 1_024,
            read_ahead_threads: THREADS,
            page_cache_bytes: 0,
            ..PageStoreOptions::default()
        };
        let base = BlockTag {
            height: 1_000_000,
            block_hash: [0; 32],
        };
        let mut load = BulkLoad::create(&directory, ScriptTable::new(), base, options).unwrap();
        let mut outpoints = Vec::new();
        for number in 0..COIN_COUNT {
            let mut txid = [0x5a; 32];
            txid[..4].copy_from_slice(&(number * (u32::MAX / COIN_COUNT)).to_be_bytes());
            let outpoint = OutPoint {
                txid,
                output_index: 0,
            };
            let coin = Coin {
                height: 1,
                is_coinbase: false,
                amount_sats: u64::from(number),
                script_pubkey: vec![0x52; 25].into(),
            };
            load.push(outpoint, coin).unwrap();
            outpoints.push(outpoint);
        }
        (directory, load.finish().unwrap().0, outpoints)
    }

    /// The least number of pages between two that threads read at the same moment, whichever of them
    /// is ahead: any [`THREADS`] taken in a row may be in flight together.
    fn least_distance_in_flight(taken: &[PageAddress]) -> usize {
        let mut in_files = taken.to_vec();
        in_files.sort_unstable();
        let places: Vec<usize> = taken
            .iter()
            .map(|address| in_files.binary_search(address).unwrap())
            .collect();
        let mut least = usize::MAX;
        for in_flight in places.windows(THREADS) {
            let mut in_flight = in_flight.to_vec();
            in_flight.sort_unstable();
            for neighbours in in_flight.windows(2) {
                least = least.min(neighbours[1] - neighbours[0]);
            }
        }
        least
    }

    /// The pages of a list in key order, the worst there is, then backwards: those in flight together
    /// are as far apart as so many can be, but for one page. Side by side, they came from the disk more
    /// than twice slower.
    #[test]
    fn derived_the_reads_in_flight_are_far_apart_in_the_files() {
        let (directory, store, mut outpoints) = store_and_outpoints("far-apart");
        for _ in 0..2 {
            let readers = Readers::With(&store.readers);
            let mut asked = CoinsAsked::new(&store.coin_set, &store.files, &outpoints, readers);
            let taken = asked.planned_reading().addresses_as_taken();
            assert!(taken.len() > 300, "{} pages", taken.len());
            assert!(least_distance_in_flight(&taken) + 1 >= taken.len() / THREADS);
            outpoints.reverse();
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// The thread that asks, alone, reads the pages in the order of the files.
    #[test]
    fn neutral_one_thread_reads_the_pages_in_the_order_of_the_files() {
        let (directory, store, outpoints) = store_and_outpoints("in-order");
        let mut asked = CoinsAsked::new(&store.coin_set, &store.files, &outpoints, Readers::Alone);
        let taken = asked.planned_reading().addresses_as_taken();
        assert!(taken.is_sorted());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
