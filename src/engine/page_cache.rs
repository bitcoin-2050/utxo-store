// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Pages kept in memory once read and checked, up to a bound. A page found here costs no call to
//! the system, and is not checked again: it is the very bytes that passed the check.
//!
//! A page is known by its address, whose segment number makes it safe to keep. A segment never
//! changes once written, an engine never gives a number twice, and each engine that opens starts
//! with an empty cache. What a merge replaces is therefore never asked again: it only waits here
//! to make room.
//!
//! The cache is split in parts, each with its lock, so that the reading threads seldom wait for each
//! other. A part that is full lets its oldest page go, unless it was asked since: then it goes to the
//! back once more.

use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, BuildHasherDefault, Hasher};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use crate::coin_page::PageGroups;
use crate::engine::bit_mixer::finalize;
use crate::engine::segment_format::PageAddress;
use crate::page_record::ContentKind;

/// More parts than the threads that read at once on most machines.
const PART_COUNT: usize = 64;
/// About what a page costs beside its bytes: its address, twice, and its place in the table.
const ENTRY_OVERHEAD_BYTES: usize = 128;

/// The part is chosen by bits of the hash that neither the place in its table, the lowest ones, nor
/// the mark beside it, the highest seven, are made of.
const PART_CHOICE_SHIFT: u32 = 40;
/// An odd constant that spreads each number of an address (the 64-bit golden ratio).
const ADDRESS_SPREAD: u64 = 0x9e37_79b9_7f4a_7c15;

/// Hashes the address of a page, without a secret: nobody chooses where the store puts its pages.
#[derive(Debug, Clone, Default)]
struct PageAddressHasher {
    state: u64,
}

type PageAddressState = BuildHasherDefault<PageAddressHasher>;

impl Hasher for PageAddressHasher {
    fn finish(&self) -> u64 {
        finalize(self.state)
    }

    fn write_u64(&mut self, number: u64) {
        self.state = (self.state ^ number).wrapping_mul(ADDRESS_SPREAD);
    }

    fn write_u32(&mut self, number: u32) {
        self.write_u64(u64::from(number));
    }

    /// The numbers of an address come through the two above; anything else is taken byte by byte.
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }
}

/// The pages kept, for the reading threads and the block's thread alike.
#[derive(Debug)]
pub(crate) struct PageCache {
    parts: Vec<Mutex<CachePart>>,
    part_bound_bytes: usize,
    address_hashes: PageAddressState,
}

#[derive(Debug, Default)]
struct CachePart {
    pages: HashMap<PageAddress, KeptPage, PageAddressState>,
    /// Every page of the part, the next to go first.
    order: VecDeque<PageAddress>,
    held_bytes: usize,
}

#[derive(Debug)]
struct KeptPage {
    kind: ContentKind,
    content: Arc<KeptContent>,
    was_asked_since: bool,
}

/// The bytes of a page, and where its groups are when it is of coins. Both are held through one count: whoever takes a
/// count waits for the memory, and on x86-64 every other wait stands behind that one.
#[derive(Debug)]
struct KeptContent {
    groups: GroupsOnceAsked,
    bytes: Arc<[u8]>,
}

impl KeptPage {
    /// The groups are counted from the start: the bound holds whenever they are found.
    fn cost_bytes(&self) -> usize {
        let bytes = &self.content.bytes;
        let groups_bytes = match self.kind {
            ContentKind::CoinPage => PageGroups::memory_bytes_in(bytes),
            ContentKind::DeletionPage => 0,
        };
        cost_bytes(bytes).saturating_add(groups_bytes)
    }
}

/// The groups of a page, found the first time a coin is asked of the page kept: many pages are read
/// for one coin, and never asked again. `None` for a page to search from its start.
type GroupsOnceAsked = OnceLock<Option<PageGroups>>;

/// A page of coins that is kept, and where its groups are.
#[derive(Debug, Clone)]
pub(crate) struct KeptCoinPage {
    kept: Arc<KeptContent>,
}

impl KeptCoinPage {
    /// The bytes of the page.
    pub(crate) fn content(&self) -> &[u8] {
        &self.kept.bytes
    }

    /// Where the groups are; `None` when the page must be searched from its start.
    pub(crate) fn groups(&self) -> Option<&PageGroups> {
        self.kept
            .groups
            .get_or_init(|| PageGroups::of_page(&self.kept.bytes))
            .as_ref()
    }
}

/// What a page takes in the cache.
fn cost_bytes(content: &[u8]) -> usize {
    content.len().saturating_add(ENTRY_OVERHEAD_BYTES)
}

impl PageCache {
    /// A cache of at most `bound_bytes`; `None` for zero: no cache.
    pub(crate) fn with_bound(bound_bytes: usize) -> Option<PageCache> {
        if bound_bytes == 0 {
            return None;
        }
        let mut parts = Vec::with_capacity(PART_COUNT);
        parts.resize_with(PART_COUNT, Mutex::default);
        Some(PageCache {
            parts,
            part_bound_bytes: bound_bytes / PART_COUNT,
            address_hashes: PageAddressState::default(),
        })
    }

    /// The content of the page at `address`, if it is kept and holds what is looked for.
    pub(crate) fn page(&self, address: PageAddress, kind: ContentKind) -> Option<Arc<[u8]>> {
        self.kept(address, kind, |kept| Arc::clone(&kept.content.bytes))
    }

    /// The page of coins at `address`, if it is kept, with where its groups are.
    pub(crate) fn coin_page(&self, address: PageAddress) -> Option<KeptCoinPage> {
        self.kept(address, ContentKind::CoinPage, |kept| KeptCoinPage {
            kept: Arc::clone(&kept.content),
        })
    }

    /// What `take` takes of the page at `address`, if it is kept and holds what is looked for.
    fn kept<Taken>(
        &self,
        address: PageAddress,
        kind: ContentKind,
        take: impl FnOnce(&KeptPage) -> Taken,
    ) -> Option<Taken> {
        let mut part = self.part_of(address)?;
        let kept = part.pages.get_mut(&address)?;
        if kept.kind != kind {
            return None;
        }
        kept.was_asked_since = true;
        Some(take(kept))
    }

    /// Keeps `content`, that was just read at `address` and checked. A page larger than a part is
    /// not kept.
    pub(crate) fn keep(&self, address: PageAddress, kind: ContentKind, content: &[u8]) {
        let kept = KeptPage {
            kind,
            content: Arc::new(KeptContent {
                groups: GroupsOnceAsked::new(),
                bytes: Arc::from(content),
            }),
            was_asked_since: false,
        };
        let added_bytes = kept.cost_bytes();
        if added_bytes > self.part_bound_bytes {
            return;
        }
        let Some(mut part) = self.part_of(address) else {
            return;
        };
        if part.pages.contains_key(&address) {
            // Another thread read it at the same time.
            return;
        }
        part.make_room(self.part_bound_bytes - added_bytes);
        part.held_bytes += added_bytes;
        part.order.push_back(address);
        part.pages.insert(address, kept);
    }

    /// The bytes held now.
    pub(crate) fn held_bytes(&self) -> usize {
        self.parts.iter().map(|part| lock(part).held_bytes).sum()
    }

    fn part_of(&self, address: PageAddress) -> Option<MutexGuard<'_, CachePart>> {
        let part_choice = self.address_hashes.hash_one(address) >> PART_CHOICE_SHIFT;
        let position = usize::try_from(part_choice).ok()? % self.parts.len().max(1);
        self.parts.get(position).map(lock)
    }
}

/// A thread that panicked while it held the lock left the part whole: each change is made of steps
/// that cannot fail.
fn lock(part: &Mutex<CachePart>) -> MutexGuard<'_, CachePart> {
    part.lock().unwrap_or_else(PoisonError::into_inner)
}

impl CachePart {
    /// Lets pages go until at most `bound_bytes` are held.
    fn make_room(&mut self, bound_bytes: usize) {
        while self.held_bytes > bound_bytes {
            let Some(address) = self.order.pop_front() else {
                return;
            };
            let Some(kept) = self.pages.get_mut(&address) else {
                continue;
            };
            if kept.was_asked_since {
                kept.was_asked_since = false;
                self.order.push_back(address);
                continue;
            }
            let freed_bytes = kept.cost_bytes();
            self.pages.remove(&address);
            self.held_bytes = self.held_bytes.saturating_sub(freed_bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coin_page::{StoredCoin, encode_coin_page};
    use crate::contract::{Coin, OutPoint};
    use crate::engine::segment_format::SegmentNumber;

    const PAGE_BYTES: usize = 1_000;
    const BOUND_BYTES: usize = 1 << 20;

    fn address(segment: u64, page: u64) -> PageAddress {
        PageAddress {
            segment: SegmentNumber(segment),
            offset_bytes: page * 4_096,
            size_bytes: 4_096,
        }
    }

    fn content(page: u64) -> Vec<u8> {
        page.to_le_bytes().repeat(PAGE_BYTES / 8)
    }

    fn cache() -> PageCache {
        PageCache::with_bound(BOUND_BYTES).unwrap()
    }

    #[test]
    fn passing_a_page_kept_is_given_back() {
        let cache = cache();
        cache.keep(address(1, 1), ContentKind::CoinPage, &content(1));
        let found = cache.page(address(1, 1), ContentKind::CoinPage);
        assert_eq!(found.as_deref(), Some(content(1).as_slice()));
    }

    /// The page of another segment at the same place, and a page of another kind, are not it.
    #[test]
    fn breaking_another_page_is_never_given_for_the_one_asked() {
        let cache = cache();
        cache.keep(address(1, 1), ContentKind::CoinPage, &content(1));
        for other in [address(2, 1), address(1, 2)] {
            assert_eq!(cache.page(other, ContentKind::CoinPage), None);
        }
        let longer = PageAddress {
            size_bytes: 4_097,
            ..address(1, 1)
        };
        assert_eq!(cache.page(longer, ContentKind::CoinPage), None);
        assert_eq!(cache.page(address(1, 1), ContentKind::DeletionPage), None);
    }

    #[test]
    fn neutral_no_bound_is_no_cache() {
        assert!(PageCache::with_bound(0).is_none());
        // Too small for a page: nothing is kept, and nothing fails.
        let cache = PageCache::with_bound(1).unwrap();
        cache.keep(address(1, 1), ContentKind::CoinPage, &content(1));
        assert_eq!(cache.page(address(1, 1), ContentKind::CoinPage), None);
        assert_eq!(cache.held_bytes(), 0);
    }

    #[test]
    fn inverse_a_page_kept_twice_counts_once() {
        let cache = cache();
        for _ in 0..2 {
            cache.keep(address(1, 1), ContentKind::CoinPage, &content(1));
        }
        assert_eq!(cache.held_bytes(), cost_bytes(&content(1)));
    }

    /// Ten times more pages than there is room for: the bound holds after each, what is held is what
    /// the pages found again take, and the page asked all along stays.
    #[test]
    fn derived_the_bound_holds_and_the_page_asked_stays() {
        let cache = cache();
        let page_count = u64::try_from(10 * BOUND_BYTES / PAGE_BYTES).unwrap();
        let asked = address(7, 0);
        cache.keep(asked, ContentKind::CoinPage, &content(0));
        for page in 1..page_count {
            cache.keep(address(7, page), ContentKind::CoinPage, &content(page));
            assert!(cache.held_bytes() <= BOUND_BYTES);
            let found = cache.page(asked, ContentKind::CoinPage);
            assert_eq!(found.as_deref(), Some(content(0).as_slice()));
        }
        let mut found_bytes = 0;
        for page in 0..page_count {
            if let Some(found) = cache.page(address(7, page), ContentKind::CoinPage) {
                assert_eq!(*found, *content(page));
                found_bytes += cost_bytes(&found);
            }
        }
        assert_eq!(found_bytes, cache.held_bytes());
        assert!(found_bytes > BOUND_BYTES / 2, "{found_bytes} bytes");
    }

    /// A page of one coin, whose txid starts with `number`.
    fn coin_page(number: u64) -> Vec<u8> {
        let mut txid = [1; 32];
        txid[..8].copy_from_slice(&number.to_be_bytes());
        encode_coin_page(&[StoredCoin {
            outpoint: OutPoint {
                txid,
                output_index: 0,
            },
            coin: Coin {
                height: 1,
                is_coinbase: false,
                amount_sats: number,
                script_pubkey: vec![0x51; 900].into(),
            },
        }])
        .unwrap()
    }

    /// Eight threads that keep and ask pages at once, far more than there is room for: the bound
    /// holds at every moment, and no page is given for another.
    #[test]
    fn derived_the_bound_holds_whatever_the_number_of_threads() {
        let cache = cache();
        let page_count = u64::try_from(2 * BOUND_BYTES / PAGE_BYTES).unwrap();
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let cache = &cache;
                scope.spawn(move || {
                    for step in 0..page_count {
                        let page = (step * 7 + thread * 131) % page_count;
                        cache.keep(address(1, page), ContentKind::CoinPage, &coin_page(page));
                        assert!(cache.held_bytes() <= BOUND_BYTES);
                        if let Some(found) = cache.coin_page(address(1, page)) {
                            assert_eq!(*found.content(), *coin_page(page));
                        }
                    }
                });
            }
        });
        assert!(cache.held_bytes() > BOUND_BYTES / 2);
    }

    /// Fewer pages than there is room for take what they are, their groups included, and no more.
    #[test]
    fn neutral_a_small_set_takes_its_size_alone() {
        let cache = cache();
        let mut expected_bytes = 0;
        for page in 0..100 {
            let content = coin_page(page);
            cache.keep(address(1, page), ContentKind::CoinPage, &content);
            expected_bytes += cost_bytes(&content) + PageGroups::memory_bytes_in(&content);
        }
        assert_eq!(cache.held_bytes(), expected_bytes);
    }

    /// A page of deletions is no page to look a coin up in, and one that does not read as coins has no
    /// groups to look in.
    #[test]
    fn breaking_a_page_without_groups_is_no_page_of_coins() {
        let cache = cache();
        cache.keep(address(1, 1), ContentKind::DeletionPage, &coin_page(1));
        assert_eq!(cache.held_bytes(), cost_bytes(&coin_page(1)));
        cache.keep(address(1, 2), ContentKind::CoinPage, &content(2));
        assert!(cache.coin_page(address(1, 1)).is_none());
        let not_in_order = cache.coin_page(address(1, 2)).unwrap();
        assert_eq!(not_in_order.groups(), None);
        let kept = cache.page(address(1, 2), ContentKind::CoinPage);
        assert_eq!(kept.as_deref(), Some(content(2).as_slice()));
    }

    /// Pages that take the room of a part to its last byte all stay in it, one as large as a part included.
    #[test]
    fn neutral_a_part_is_filled_to_its_last_byte() {
        let page_bytes = cost_bytes(&content(0));
        for pages_in_a_part in [1, 3] {
            let part_bytes = pages_in_a_part * page_bytes;
            let cache = PageCache::with_bound(PART_COUNT * part_bytes).unwrap();
            for page in 0..2_000 {
                cache.keep(address(1, page), ContentKind::DeletionPage, &content(page));
            }
            assert_eq!(cache.held_bytes(), PART_COUNT * part_bytes);
        }
    }

    /// What a page is kept for: a coin is then looked for in its groups, and not from the start.
    #[test]
    fn passing_a_page_of_coins_that_is_kept_gives_its_groups() {
        let cache = cache();
        cache.keep(address(1, 1), ContentKind::CoinPage, &coin_page(1));
        let kept = cache.coin_page(address(1, 1)).unwrap();
        assert!(kept.groups().is_some());
    }
}
