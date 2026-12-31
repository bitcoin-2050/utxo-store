// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The cold coins: sorted segments of pages, and how a key finds its page.
//!
//! Routing is two binary searches on separators held in RAM: the segment, by the lower
//! bounds of the manifest, then the page, by the segment's directory. Reading the page is
//! the caller's business ([`PageSource`]): this module does no input or output.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::contract::{ApplyError, BlockChanges, Coin, OutPoint};
use crate::engine::hashed_key::{HashedOutPoint, KeyHasher, TxidHashes};
use crate::engine::key::{COIN_KEY_SIZE_BYTES, coin_key, separator_admits};
use crate::engine::segment_format::{PageAddress, PageDirectory, SegmentNumber};
use crate::engine::sorted_run::{RunAnswer, SortedRun};
use crate::engine::txid_filter::TxidFilter;
use crate::script_table::ScriptTable;

/// Answers from the pages: the file layer, which reads them, or what was found in them ahead.
pub(crate) trait PageSource {
    /// The coin at `outpoint` in the page at `address`, whose scripts refer to `table`.
    ///
    /// # Errors
    ///
    /// [`ApplyError::Storage`] when the page cannot be read or decoded.
    fn cold_coin(
        &self,
        address: PageAddress,
        outpoint: &OutPoint,
        table: &ScriptTable,
    ) -> Result<Option<Coin>, ApplyError>;

    /// Whether the deletion list's page at `address` holds `outpoint`.
    ///
    /// # Errors
    ///
    /// The page cannot be read, or its envelope is damaged.
    fn deletion_holds(&self, address: PageAddress, outpoint: &OutPoint)
    -> Result<bool, ApplyError>;
}

/// What a page to read holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageKind {
    /// Coins.
    Coins,
    /// The keys a sorted run deletes.
    Deletions,
}

/// A coin to look up in a page: the one that holds it, or its deletion, if any page does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ColdLookup {
    pub(crate) address: PageAddress,
    pub(crate) outpoint: OutPoint,
    pub(crate) page_kind: PageKind,
}

/// The cold lookups a block will need, and how many txid filters were probed to find
/// them (for the measurements).
#[derive(Debug, Default)]
pub(crate) struct PlannedLookups {
    pub(crate) lookups: Vec<ColdLookup>,
    pub(crate) filter_probes: u64,
}

impl PlannedLookups {
    /// Sorts the lookups by page, so that each page is read once, and drops duplicates.
    pub(crate) fn sort_by_page(&mut self) {
        self.lookups
            .sort_unstable_by_key(|lookup| (lookup.address, lookup.outpoint));
        self.lookups.dedup();
    }
}

/// One segment as the engine holds it in RAM.
#[derive(Debug, Clone)]
pub(crate) struct ColdSegment {
    pub(crate) number: SegmentNumber,
    pub(crate) lower_bound: Vec<u8>,
    pub(crate) directory: PageDirectory,
    pub(crate) filter: TxidFilter,
    pub(crate) coin_count: u64,
    pub(crate) file_size_bytes: u64,
    /// The script table its pages refer to, and its file.
    pub(crate) table: Arc<ScriptTable>,
    pub(crate) table_file_number: u64,
    /// The number of the newest sorted run merged into this segment (0 for none). Always 0 under
    /// the default policy.
    pub(crate) merged_through_run: u64,
}

impl AsRef<ColdSegment> for ColdSegment {
    fn as_ref(&self) -> &ColdSegment {
        self
    }
}

/// The segments, in key order, and the table their pages refer to. Each segment is shared
/// with the maintenance thread, which merges it, and with the reading threads.
#[derive(Debug, Clone)]
pub(crate) struct ColdIndex {
    pub(crate) segments: Vec<Arc<ColdSegment>>,
    /// The sorted runs, newest first, read before the segments. Empty under the default policy.
    pub(crate) runs: Vec<Arc<SortedRun>>,
    /// The table new pages refer to, and its file.
    pub(crate) current_table: Arc<ScriptTable>,
    pub(crate) current_table_number: u64,
    pub(crate) key_hasher: KeyHasher,
}

/// The segment of `segments` (non-overlapping, in key order, the first from the smallest
/// key) whose range holds `key`: the last whose lower bound admits it.
pub(crate) fn segment_admitting<'segments>(
    segments: &'segments [Arc<ColdSegment>],
    key: &[u8; COIN_KEY_SIZE_BYTES],
) -> Option<&'segments ColdSegment> {
    let later_segments = segments.get(1..)?;
    let admitting_count =
        later_segments.partition_point(|segment| separator_admits(&segment.lower_bound, key));
    segments.get(admitting_count).map(AsRef::as_ref)
}

/// The storage error of a page that cannot be read, which names it.
pub(crate) fn damaged_page(address: PageAddress, reason: impl std::fmt::Display) -> ApplyError {
    ApplyError::Storage {
        description: format!(
            "page at byte {} of segment {} cannot be read: {reason}",
            address.offset_bytes, address.segment.0
        ),
    }
}

impl ColdIndex {
    /// The segment whose range holds `key`, `None` without segments.
    pub(crate) fn segment_for(&self, key: &[u8; COIN_KEY_SIZE_BYTES]) -> Option<&ColdSegment> {
        segment_admitting(&self.segments, key)
    }

    /// The segment and the page that would hold the coin at `outpoint`, `None` when there is none.
    pub(crate) fn page_for(&self, outpoint: &OutPoint) -> Option<(&ColdSegment, PageAddress)> {
        let key = coin_key(outpoint);
        let segment = self.segment_for(&key)?;
        let page_position = segment.directory.page_for(&key)?;
        let address = segment.directory.address(segment.number, page_position)?;
        Some((segment, address))
    }

    /// The page of the segments that may hold the coin at `key`; `None` when none does.
    pub(crate) fn segment_page_that_may_hold(&self, key: &HashedOutPoint) -> Option<PageAddress> {
        if !self.segments_may_hold_txid_of(key) {
            return None;
        }
        self.address_for(&key.outpoint)
    }

    /// Where the coin at `outpoint` would be, `None` when its segment has no page.
    pub(crate) fn address_for(&self, outpoint: &OutPoint) -> Option<PageAddress> {
        self.page_for(outpoint).map(|(_, address)| address)
    }

    /// False when no cold coin has the txid of `key`; true when one may.
    pub(crate) fn may_hold_txid_of(&self, key: &HashedOutPoint) -> bool {
        if self.runs.iter().any(|run| run.may_hold_txid_of(key)) {
            return true;
        }
        self.segments_may_hold_txid_of(key)
    }

    /// The same of the segments alone.
    fn segments_may_hold_txid_of(&self, key: &HashedOutPoint) -> bool {
        let coin_key_bytes = coin_key(&key.outpoint);
        self.segment_for(&coin_key_bytes)
            .is_some_and(|segment| segment.filter.may_contain(key.txid_hash))
    }

    /// Adds the lookup of `key` when its txid may be in the pages: one for each page
    /// [`ColdIndex::coin`] may ask for, those of a filter's false positive included. Each
    /// page left out is read alone, while the block waits.
    pub(crate) fn push_lookup_when_maybe(
        &self,
        key: &HashedOutPoint,
        planned: &mut PlannedLookups,
    ) {
        planned.filter_probes += 1;
        for run in &self.runs {
            if run.may_hold_txid_of(key)
                && let Some(address) = run.coin_address_for(&key.outpoint)
            {
                planned.lookups.push(ColdLookup {
                    address,
                    outpoint: key.outpoint,
                    page_kind: PageKind::Coins,
                });
            }
            if let Some(address) = run.deletion_address_for(key) {
                planned.lookups.push(ColdLookup {
                    address,
                    outpoint: key.outpoint,
                    page_kind: PageKind::Deletions,
                });
            }
        }
        // A coin a run holds is in no segment, whose filter says so: no page to read there.
        if !self.segments_may_hold_txid_of(key) {
            return;
        }
        if let Some(address) = self.address_for(&key.outpoint) {
            planned.lookups.push(ColdLookup {
                address,
                outpoint: key.outpoint,
                page_kind: PageKind::Coins,
            });
        }
    }

    /// The cold lookups of `changes` planned from the cold index alone, without the young
    /// zone: what the reading threads plan for the next block while the block's thread
    /// applies the current one. A spend of a young coin is looked up only when
    /// a filter answers "maybe" for its txid (a false positive, or outputs of one txid
    /// split between the zone and the pages): a few wasted reads, never a wrong answer,
    /// since the application asks the young zone first.
    pub(crate) fn plan_lookups(&self, changes: &BlockChanges) -> PlannedLookups {
        let mut planned = PlannedLookups::default();
        for transaction in &changes.transactions {
            for outpoint in &transaction.spent {
                let key = self.key_hasher.key(outpoint);
                self.push_lookup_when_maybe(&key, &mut planned);
            }
            let mut txid_hashes = TxidHashes::default();
            for creation in &transaction.created {
                let key = txid_hashes.key(&self.key_hasher, &creation.outpoint);
                self.push_lookup_when_maybe(&key, &mut planned);
            }
        }
        planned.sort_by_page();
        planned
    }

    /// The lookups of `outpoints`, sorted by page: what [`ColdIndex::plan_lookups`] plans
    /// for a block, for any list of coins.
    pub(crate) fn plan_lookups_of(&self, outpoints: &[OutPoint]) -> PlannedLookups {
        let mut planned = PlannedLookups::default();
        for outpoint in outpoints {
            let key = self.key_hasher.key(outpoint);
            self.push_lookup_when_maybe(&key, &mut planned);
        }
        planned.sort_by_page();
        planned
    }

    /// Whether this index and `other` are the very same segments and runs: neither holds a
    /// segment the other does not. A segment never changes once in an index, and one held by
    /// an index is never freed: the same place in memory is the same segment.
    pub(crate) fn is_the_same_as(&self, other: &ColdIndex) -> bool {
        let has_same_counts =
            self.segments.len() == other.segments.len() && self.runs.len() == other.runs.len();
        let mut segments = self.segments.iter().zip(&other.segments);
        let mut runs = self.runs.iter().zip(&other.runs);
        has_same_counts
            && segments.all(|(own, others)| Arc::ptr_eq(own, others))
            && runs.all(|(own, others)| Arc::ptr_eq(own, others))
    }

    /// The cold coin at `key`, tombstoned or not.
    ///
    /// # Errors
    ///
    /// A page that cannot be read or decoded: [`ApplyError::Storage`].
    pub(crate) fn coin(
        &self,
        key: &HashedOutPoint,
        source: &dyn PageSource,
    ) -> Result<Option<Coin>, ApplyError> {
        for run in &self.runs {
            match run.answer(key, source)? {
                RunAnswer::Live(coin) => return Ok(Some(coin)),
                RunAnswer::Deleted => return Ok(None),
                RunAnswer::Absent => {}
            }
        }
        // A txid the segment's filter rules out is not there: no page to read. Without
        // this, a lookup the plan had skipped by the same filter would be read on demand: a
        // page for each new coin a block looks up for BIP30.
        if !self.segments_may_hold_txid_of(key) {
            return Ok(None);
        }
        let Some((segment, address)) = self.page_for(&key.outpoint) else {
            return Ok(None);
        };
        source.cold_coin(address, &key.outpoint, &segment.table)
    }

    /// Coins of every segment, tombstoned ones included.
    pub(crate) fn coin_count(&self) -> u64 {
        self.segments.iter().map(|segment| segment.coin_count).sum()
    }

    /// Bytes of the segment files.
    pub(crate) fn file_bytes(&self) -> u64 {
        self.segments
            .iter()
            .map(|segment| segment.file_size_bytes)
            .sum()
    }

    /// Bytes of RAM of the directories and filters.
    pub(crate) fn memory_bytes(&self) -> usize {
        self.segments
            .iter()
            .map(|segment| segment.directory.memory_bytes() + segment.filter.memory_bytes())
            .sum()
    }

    /// Bytes of RAM of the runs' directories and filters.
    pub(crate) fn runs_memory_bytes(&self) -> usize {
        self.runs.iter().map(|run| run.memory_bytes()).sum()
    }

    /// The heap bytes of the script tables the engine holds: the current one, and those
    /// the segments of the set and of the runs name, each once however many segments
    /// share it (a table is shared through its `Arc`, its file number names it).
    pub(crate) fn tables_heap_bytes(&self) -> usize {
        let run_segments = self.runs.iter().flat_map(|run| run.coins.iter());
        let mut counted_tables = BTreeSet::from([self.current_table_number]);
        let mut heap_bytes = self.current_table.heap_bytes();
        for segment in self.segments.iter().chain(run_segments) {
            if counted_tables.insert(segment.table_file_number) {
                heap_bytes = heap_bytes.saturating_add(segment.table.heap_bytes());
            }
        }
        heap_bytes
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        reason = "helpers of the tests: a failure is the test failure, with its location"
    )]

    use std::sync::Arc;

    use bitcoin2050_compact_encoding::OutputScriptKind;

    use super::{ColdIndex, ColdSegment};
    use crate::engine::deletion_list::DeletionList;
    use crate::engine::hashed_key::KeyHasher;
    use crate::engine::journal_format::{BlockTag, UnitCommit};
    use crate::engine::segment_format::{PageDirectory, SegmentNumber};
    use crate::engine::sorted_run::SortedRun;
    use crate::engine::txid_filter::{TxidFilterBuilder, TxidFilterLayout};
    use crate::script_table::ScriptTable;

    /// A table of `entry_count` scripts: each table of these tests has another size.
    fn table_of(entry_count: u8) -> Arc<ScriptTable> {
        let mut table = ScriptTable::new();
        for byte in 0..entry_count {
            let kind = OutputScriptKind::PayToWitnessPublicKeyHash;
            table.push(kind, &[byte; 20]).unwrap();
        }
        Arc::new(table)
    }

    /// A segment of `page_count` pages, that refers to `table`.
    fn segment_of(page_count: u8, table: &Arc<ScriptTable>, number: u64) -> Arc<ColdSegment> {
        let mut directory = PageDirectory::default();
        for page in 0..page_count {
            let separator: &[u8] = if page == 0 { &[] } else { &[page] };
            directory.push_page(separator, 100);
        }
        let builder = TxidFilterBuilder {
            key_hasher: KeyHasher::default(),
            layout: TxidFilterLayout::Blocked,
        };
        Arc::new(ColdSegment {
            number: SegmentNumber(1),
            lower_bound: Vec::new(),
            directory,
            filter: builder.build(&[[7; 32]]),
            coin_count: 0,
            file_size_bytes: 0,
            table: Arc::clone(table),
            table_file_number: number,
            merged_through_run: 0,
        })
    }

    fn index_of(segments: Vec<Arc<ColdSegment>>, runs: Vec<Arc<SortedRun>>) -> ColdIndex {
        ColdIndex {
            segments,
            runs,
            current_table: table_of(3),
            current_table_number: 3,
            key_hasher: KeyHasher::default(),
        }
    }

    fn run_of(coins: Vec<Arc<ColdSegment>>) -> Arc<SortedRun> {
        Arc::new(SortedRun {
            commit: UnitCommit {
                sequence: 1,
                tag: BlockTag::default(),
            },
            coins,
            deletions: DeletionList::sized_for_tests(SegmentNumber(9), 0),
        })
    }

    /// What was read ahead in one index serves in another only when they are the very same: as many segments,
    /// or the same runs, are not enough.
    #[test]
    fn breaking_an_index_of_other_segments_is_not_the_same() {
        let table = table_of(1);
        let [first, second] = [segment_of(1, &table, 1), segment_of(1, &table, 1)];
        let [run, newer_run] = [run_of(Vec::new()), run_of(Vec::new())];
        let index = index_of(vec![Arc::clone(&first)], vec![Arc::clone(&run)]);
        assert!(index.is_the_same_as(&index.clone()));
        for (segments, runs) in [
            (vec![Arc::clone(&second)], vec![Arc::clone(&run)]),
            (vec![Arc::clone(&first)], vec![newer_run]),
            (vec![Arc::clone(&first)], vec![]),
            (vec![Arc::clone(&first), second], vec![run]),
        ] {
            assert!(!index.is_the_same_as(&index_of(segments, runs)));
        }
    }

    /// A table is counted once, however many segments refer to it, and the current one with them.
    #[test]
    fn derived_the_memory_said_counts_each_part_once() {
        let tables = [table_of(1), table_of(20), table_of(3)];
        let [first, second, _] = &tables;
        let segments = vec![segment_of(2, first, 1), segment_of(5, first, 1)];
        let run = run_of(vec![segment_of(3, second, 2), segment_of(1, first, 1)]);
        let index = index_of(segments.clone(), vec![Arc::clone(&run)]);
        let segment_bytes = segments
            .iter()
            .map(|segment| segment.directory.memory_bytes() + segment.filter.memory_bytes());
        assert_eq!(index.memory_bytes(), segment_bytes.sum::<usize>());
        assert_eq!(index.runs_memory_bytes(), run.memory_bytes());
        assert!(run.memory_bytes() > 1);
        let table_bytes = tables.iter().map(|table| table.heap_bytes());
        assert_eq!(index.tables_heap_bytes(), table_bytes.sum::<usize>());
    }
}
