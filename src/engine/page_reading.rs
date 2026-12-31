// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The pages a list of coins needs, read by several threads at once. Each takes the next page that
//! none has taken: a page that takes long to come holds up its thread alone, and a thread that
//! starts late finds less to do.
//!
//! A coin may be asked of several pages, a filter saying "maybe" for a sorted run as for the
//! segments: the newest layer that says something has the last word.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;

use crate::coin_page::find_coin_in_page_with_table;
use crate::contract::{ApplyError, Coin, OutPoint};
use crate::engine::cold::{ColdIndex, PageKind, damaged_page};
use crate::engine::deletion_list::page_holds;
use crate::engine::hashed_key::HashedOutPoint;
use crate::engine::segment_file::SegmentFiles;
use crate::engine::segment_format::PageAddress;
use crate::page_record::ContentKind;

/// How far a layer is from the newest: of two layers that tell of a coin, the smaller is right.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LayerAge(usize);

impl LayerAge {
    /// The coins and the deletions of the run at `position`, the newest at 0. In one run, a coin was
    /// written after the deletion of an older one.
    fn of_run(position: usize, kind: PageKind) -> LayerAge {
        let coins_age = position.saturating_mul(2);
        match kind {
            PageKind::Coins => LayerAge(coins_age),
            PageKind::Deletions => LayerAge(coins_age.saturating_add(1)),
        }
    }

    /// The segments, older than every run.
    const SEGMENTS: LayerAge = LayerAge(usize::MAX);
}

/// A coin to look up in a page.
#[derive(Debug, Clone, Copy)]
struct PageLookup {
    address: PageAddress,
    kind: PageKind,
    age: LayerAge,
    /// The coin's place in the list it was asked in.
    position: usize,
    outpoint: OutPoint,
}

/// What a layer tells of a coin: a layer that says nothing of it tells nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LayerAnswer {
    pub(crate) position: usize,
    pub(crate) age: LayerAge,
    /// `None` when the layer deletes it.
    pub(crate) coin: Option<Coin>,
}

/// The lookups a list of coins needs, before they are sorted by page.
pub(crate) struct PlannedPages {
    lookups: Vec<PageLookup>,
}

impl PlannedPages {
    pub(crate) fn with_capacity(coin_count: usize) -> PlannedPages {
        PlannedPages {
            lookups: Vec::with_capacity(coin_count),
        }
    }

    /// Adds the pages of `cold` that may tell of the coin at `key`, `position` in the list.
    pub(crate) fn add(&mut self, cold: &ColdIndex, key: &HashedOutPoint, position: usize) {
        let mut add = |address: Option<PageAddress>, kind, age| {
            self.lookups.extend(address.map(|address| PageLookup {
                address,
                kind,
                age,
                position,
                outpoint: key.outpoint,
            }));
        };
        for (run_position, run) in cold.runs.iter().enumerate() {
            let [coins, deletions] = [PageKind::Coins, PageKind::Deletions];
            let coins_age = LayerAge::of_run(run_position, coins);
            add(run.coin_page_that_may_hold(key), coins, coins_age);
            let deletions_age = LayerAge::of_run(run_position, deletions);
            add(run.deletion_address_for(key), deletions, deletions_age);
        }
        let in_segments = cold.segment_page_that_may_hold(key);
        add(in_segments, PageKind::Coins, LayerAge::SEGMENTS);
    }

    /// The reading of these pages in `files` by at most `thread_count` threads.
    pub(crate) fn into_reading(self, files: Arc<SegmentFiles>, thread_count: usize) -> PageReading {
        let mut lookups = self.lookups;
        lookups.sort_unstable_by_key(|lookup| lookup.address);
        let mut pages = Vec::with_capacity(lookups.len());
        let mut start = 0;
        for of_page in lookups.chunk_by(|first, second| first.address == second.address) {
            let end = start + of_page.len();
            pages.push(start..end);
            start = end;
        }
        PageReading {
            files,
            lookups,
            pages: spread_out(&pages, thread_count),
            next_page: AtomicUsize::new(0),
        }
    }
}

/// The pages to read, and those that threads have taken.
pub(crate) struct PageReading {
    files: Arc<SegmentFiles>,
    /// Sorted by page.
    lookups: Vec<PageLookup>,
    /// The lookups of each page, in the order the pages are taken.
    pages: Vec<Range<usize>>,
    next_page: AtomicUsize,
}

/// `pages`, that follow each other in the files, in an order that keeps those `thread_count` threads
/// read at the same moment far apart: one of each part of the list, then the next of each, with at
/// least as many parts as threads. Pages near each other on the disk come more than twice slower when
/// several threads ask for them together.
fn spread_out(pages: &[Range<usize>], thread_count: usize) -> Vec<Range<usize>> {
    let part_page_count = (pages.len() / thread_count.max(1)).max(1);
    let mut spread_out = Vec::with_capacity(pages.len());
    for place_in_part in 0..part_page_count {
        let one_of_each_part = pages.iter().skip(place_in_part).step_by(part_page_count);
        spread_out.extend(one_of_each_part.cloned());
    }
    spread_out
}

/// What a thread read, and in how many pages.
#[derive(Debug, Default)]
pub(crate) struct PagesRead {
    pub(crate) page_count: usize,
    pub(crate) answers: Vec<LayerAnswer>,
}

/// A thread's part in a reading.
pub(crate) struct ReadingPart {
    pub(crate) reading: Arc<PageReading>,
    pub(crate) reply: Sender<Result<PagesRead, ApplyError>>,
}

impl ReadingPart {
    pub(crate) fn run(self) {
        let read = self.reading.read_pages_left();
        // The thread that asked and no longer waits has dropped its end: nothing to tell.
        let _nobody_waits = self.reply.send(read).is_err();
    }
}

impl PageReading {
    pub(crate) fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Reads the pages that no thread has taken, until none is left.
    ///
    /// # Errors
    ///
    /// A page that cannot be read or decoded.
    pub(crate) fn read_pages_left(&self) -> Result<PagesRead, ApplyError> {
        let mut read = PagesRead::default();
        let mut record = Vec::new();
        while let Some(lookups) = self.take_page() {
            self.read_page(lookups, &mut record, &mut read.answers)?;
            read.page_count += 1;
        }
        Ok(read)
    }

    /// The lookups of the next page that no thread has taken.
    fn take_page(&self) -> Option<&[PageLookup]> {
        let page_position = self.next_page.fetch_add(1, Ordering::Relaxed);
        let lookups = self.pages.get(page_position)?;
        self.lookups.get(lookups.clone())
    }

    /// Reads the page of `lookups` into `record`, and adds what it tells to `answers`.
    fn read_page(
        &self,
        lookups: &[PageLookup],
        record: &mut Vec<u8>,
        answers: &mut Vec<LayerAnswer>,
    ) -> Result<(), ApplyError> {
        let Some(PageLookup { address, kind, .. }) = lookups.first() else {
            return Ok(());
        };
        match kind {
            PageKind::Coins => {
                let table = self.files.table_of(address.segment)?;
                let search = |page: &[u8]| {
                    for lookup in lookups {
                        let coin = find_coin_in_page_with_table(page, table, &lookup.outpoint)
                            .map_err(|error| damaged_page(*address, error))?;
                        answers.extend(coin.map(|coin| lookup.answer(Some(coin))));
                    }
                    Ok(())
                };
                let content_kind = ContentKind::CoinPage;
                self.files
                    .search_page(*address, content_kind, record, search)?
            }
            PageKind::Deletions => {
                let search = |page: &[u8]| {
                    let deleted = lookups
                        .iter()
                        .filter(|lookup| page_holds(page, &lookup.outpoint));
                    answers.extend(deleted.map(|lookup| lookup.answer(None)));
                };
                let content_kind = ContentKind::DeletionPage;
                self.files
                    .search_page(*address, content_kind, record, search)
            }
        }
    }
}

impl PageLookup {
    fn answer(&self, coin: Option<Coin>) -> LayerAnswer {
        LayerAnswer {
            position: self.position,
            age: self.age,
            coin,
        }
    }
}

impl PageReading {
    /// Where each page lies, in the order threads take them: what a test compares.
    #[cfg(test)]
    pub(crate) fn addresses_as_taken(&self) -> Vec<PageAddress> {
        let taken = std::iter::from_fn(|| self.take_page());
        taken
            .filter_map(|lookups| lookups.first().map(|lookup| lookup.address))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::spread_out;

    /// Lists of every length around the number of threads: each page once, whatever is left over.
    #[test]
    fn neutral_every_page_is_taken_once() {
        for page_count in (0..200).chain([1_000, 4_097]) {
            let pages: Vec<_> = (0..page_count).map(|page| page..page + 1).collect();
            for thread_count in [0, 1, 3, 16, 32] {
                let mut taken = spread_out(&pages, thread_count);
                taken.sort_unstable_by_key(|page| page.start);
                assert_eq!(taken, pages, "{thread_count} threads");
            }
        }
    }

    /// One thread reads them as they lie.
    #[test]
    fn inverse_one_thread_takes_the_pages_in_their_order() {
        let pages: Vec<_> = (0..100).map(|page| page..page + 1).collect();
        assert_eq!(spread_out(&pages, 1), pages);
    }
}
