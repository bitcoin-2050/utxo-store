// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Where the groups of a page are, found once for a page that is kept in memory: a lookup then goes
//! straight to the group of its txid, without reading the coins before it.
//!
//! The txids of a page lie one after the other, in order, and are spread evenly between the first
//! and the last: where one is gets guessed from its first bytes, and is found a few places away.

use bitcoin2050_compact_encoding::{StreamCursor, open_container};

use super::{
    COIN_PAGE_FORMAT_VERSION, COIN_PAGE_STREAM_COUNT, CoinPageCursors, CoinPageDecodeError,
    CoinPageStream, PageEntries, PassedCoins, find_in_entries,
};
use crate::contract::{Coin, OutPoint, TXID_SIZE_BYTES};
use crate::script_table::ScriptTable;

type Txid = [u8; TXID_SIZE_BYTES];

/// A place is kept for one group in four: the three others are a few coins away, and the places of a
/// page take 3 % of its size instead of 12 %.
const GROUPS_PER_PLACE: usize = 4;

/// Where the groups of a page start in each of its streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageGroups {
    /// Where the txids start in the page.
    txids_start: usize,
    /// The first bytes of the first txid, as a number.
    first_txid_prefix: u64,
    /// How many groups follow each other while the first bytes of their txids go through every
    /// value: a guess, from those of the page.
    groups_over_every_prefix: u64,
    group_count: usize,
    /// Those of the groups 0, 4, 8 and so on.
    places: Box<[GroupPlace]>,
    ends: GroupPlace,
}

/// The place of a group in the page: of its header in the structure, and of its first coin in the
/// streams beside it. A page is at most 65,536 bytes, and no group starts at its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GroupPlace {
    structure: u16,
    amounts: u16,
    script_payloads: u16,
    verbatim: u16,
}

impl GroupPlace {
    /// Where `entries` is in `container`, `passed` being the coins it went past.
    fn reached_by(
        entries: &PageEntries<'_>,
        passed: &PassedCoins,
        streams: &[&[u8]; COIN_PAGE_STREAM_COUNT],
        container: &[u8],
    ) -> Option<GroupPlace> {
        let [structure, _, amounts, script_payloads, verbatim] = streams;
        let structure_read = structure.len() - entries.cursors.structure.unread_byte_count();
        let amounts_read = amounts.len() - entries.cursors.amounts.unread_byte_count();
        let place_in = |stream: &[u8], bytes_read: usize| {
            u16::try_from(start_in(container, stream).checked_add(bytes_read)?).ok()
        };
        Some(GroupPlace {
            structure: place_in(structure, structure_read)?,
            amounts: place_in(amounts, amounts_read)?,
            script_payloads: place_in(script_payloads, passed.script_payload_bytes)?,
            verbatim: place_in(verbatim, passed.verbatim_bytes)?,
        })
    }
}

impl PageGroups {
    /// The groups of a page of coins. `None` for one whose txids are not in order, or that does not
    /// read: it is searched from its start, which says what is wrong with it.
    pub(crate) fn of_page(container: &[u8]) -> Option<PageGroups> {
        let streams = open_container(container, COIN_PAGE_FORMAT_VERSION).ok()?;
        let mut entries = PageEntries::open(container, None).ok()?;
        let group_count = entries.groups_left;
        let mut places = Vec::with_capacity(group_count.div_ceil(GROUPS_PER_PLACE));
        let mut passed = PassedCoins::default();
        let mut group_position = 0;
        let mut first_and_last: Option<(&Txid, &Txid)> = None;
        loop {
            let place = GroupPlace::reached_by(&entries, &passed, &streams, container)?;
            let Some(group) = entries.next_group().ok()? else {
                let (first, last) = first_and_last?;
                let steps = group_count.checked_sub(1)?;
                return Some(PageGroups {
                    txids_start: start_in(container, streams[1]),
                    first_txid_prefix: txid_prefix(first),
                    groups_over_every_prefix: groups_over_every_prefix(first, last, steps),
                    group_count,
                    places: places.into(),
                    ends: place,
                });
            };
            if first_and_last.is_some_and(|(_, last)| last >= group.txid) {
                return None;
            }
            let first = first_and_last.map_or(group.txid, |(first, _)| first);
            first_and_last = Some((first, group.txid));
            if places.len() * GROUPS_PER_PLACE == group_position {
                places.push(place);
            }
            group_position += 1;
            let coins_before = passed.coin_count;
            for _ in 0..group.coins_left {
                entries.cursors.structure.read_leb128_u32().ok()?;
                entries
                    .pass_one_coin(group.shared_height_code, &mut passed)
                    .ok()?;
            }
            let coins_in_group = passed.coin_count - coins_before;
            entries.cursors.amounts.skip_leb128(coins_in_group).ok()?;
        }
    }

    /// Bytes of memory the groups of a page of coins take, before they are looked for: none for one
    /// that does not read.
    pub(crate) fn memory_bytes_in(container: &[u8]) -> usize {
        PageEntries::open(container, None).map_or(0, |entries| {
            let place_count = entries.groups_left.div_ceil(GROUPS_PER_PLACE);
            size_of::<PageGroups>() + place_count * size_of::<GroupPlace>()
        })
    }

    /// The coin at `outpoint` in `container`, the page these groups are of.
    ///
    /// # Errors
    ///
    /// Any [`CoinPageDecodeError`] met in the group of the coin.
    pub(crate) fn find_coin(
        &self,
        container: &[u8],
        table: &ScriptTable,
        outpoint: &OutPoint,
    ) -> Result<Option<Coin>, CoinPageDecodeError> {
        let guess = self.guess_position(&outpoint.txid);
        match self.find_group(container, &outpoint.txid, guess) {
            Some(position) => self.find_in_group(container, table, outpoint, position),
            None => Ok(None),
        }
    }

    /// About where the group of `txid` is, if the page holds it: past the last group for a txid that
    /// comes after them all.
    pub(crate) fn guess_position(&self, txid: &Txid) -> usize {
        let distance = txid_prefix(txid).saturating_sub(self.first_txid_prefix);
        let product = u128::from(distance) * u128::from(self.groups_over_every_prefix);
        usize::try_from(product >> u64::BITS).unwrap_or(usize::MAX)
    }

    /// The group of `txid`, looked for around `guess`.
    pub(crate) fn find_group(&self, container: &[u8], txid: &Txid, guess: usize) -> Option<usize> {
        let txids = self.txids(container);
        let wanted = txid_prefix(txid);
        let mut position = guess;
        while let Some(before) = position.checked_sub(1)
            && txids
                .get(before)
                .is_some_and(|other| txid_prefix(other) >= wanted)
        {
            position = before;
        }
        while let Some(other) = txids.get(position)
            && txid_prefix(other) <= wanted
        {
            if other == txid {
                return Some(position);
            }
            position += 1;
        }
        None
    }

    fn txids<'container>(&self, container: &'container [u8]) -> &'container [Txid] {
        let from_the_first = container.get(self.txids_start..).unwrap_or_default();
        let (txids, _) = from_the_first.as_chunks();
        txids.get(..self.group_count).unwrap_or_default()
    }

    /// The coin at `outpoint`, whose group is at `position`.
    ///
    /// # Errors
    ///
    /// Any [`CoinPageDecodeError`] met from the place before it.
    pub(crate) fn find_in_group(
        &self,
        container: &[u8],
        table: &ScriptTable,
        outpoint: &OutPoint,
        position: usize,
    ) -> Result<Option<Coin>, CoinPageDecodeError> {
        let groups_before = position % GROUPS_PER_PLACE;
        let Some(place) = self.places.get(position / GROUPS_PER_PLACE) else {
            return Ok(None);
        };
        let txids = self
            .txids(container)
            .get(position - groups_before..=position);
        let from = |start: u16, end: u16| {
            container
                .get(usize::from(start)..usize::from(end))
                .unwrap_or_default()
        };
        let ends = &self.ends;
        let structure = from(place.structure, ends.structure);
        let amounts = from(place.amounts, ends.amounts);
        let script_payloads = from(place.script_payloads, ends.script_payloads);
        let verbatim = from(place.verbatim, ends.verbatim);
        let entries = PageEntries {
            cursors: CoinPageCursors {
                structure: StreamCursor::new(CoinPageStream::Structure, structure),
                txids: StreamCursor::new(
                    CoinPageStream::Txids,
                    txids.unwrap_or_default().as_flattened(),
                ),
                amounts: StreamCursor::new(CoinPageStream::Amounts, amounts),
                script_payloads: StreamCursor::new(CoinPageStream::ScriptPayloads, script_payloads),
                verbatim: StreamCursor::new(CoinPageStream::Verbatim, verbatim),
            },
            table: Some(table),
            groups_left: groups_before + 1,
            group: None,
        };
        find_in_entries(entries, Some(table), outpoint)
    }

    /// Reads a byte near `guess` in what a search reads first, so that it is there when the search
    /// comes to it.
    pub(crate) fn touch_group(&self, container: &[u8], guess: usize) -> u8 {
        let txid_byte = self.txids(container).get(guess).map_or(0, |txid| txid[0]);
        let place = self.places.get(guess / GROUPS_PER_PLACE);
        let place = place.map_or(0, |place| place.structure);
        txid_byte ^ place.to_le_bytes()[0]
    }

    /// Reads a byte of each stream near the group at `position`, for the same reason.
    pub(crate) fn touch_streams(&self, container: &[u8], position: usize) -> u8 {
        let Some(place) = self.places.get(position / GROUPS_PER_PLACE) else {
            return 0;
        };
        let byte_at = |start: u16| container.get(usize::from(start)).copied().unwrap_or(0);
        byte_at(place.structure) ^ byte_at(place.amounts) ^ byte_at(place.script_payloads)
    }
}

/// The coin at `outpoint` in a page, found through its groups; `None` for a page that has none.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn find_coin_by_groups(
    container: &[u8],
    table: &ScriptTable,
    outpoint: &OutPoint,
) -> Option<Result<Option<Coin>, CoinPageDecodeError>> {
    let groups = PageGroups::of_page(container)?;
    Some(groups.find_coin(container, table, outpoint))
}

/// The first eight bytes of a txid as a number: it is ordered as they are.
fn txid_prefix(txid: &Txid) -> u64 {
    txid.first_chunk()
        .map_or(0, |bytes| u64::from_be_bytes(*bytes))
}

/// How many of the `steps` from the group of `first` to that of `last` there would be over the whole
/// range of a prefix.
fn groups_over_every_prefix(first: &Txid, last: &Txid, steps: usize) -> u64 {
    let distance = u128::from(txid_prefix(last) - txid_prefix(first));
    let steps = u128::try_from(steps).unwrap_or(0) << u64::BITS;
    let groups = steps.checked_div(distance).unwrap_or(0);
    u64::try_from(groups).unwrap_or(u64::MAX)
}

/// Where `stream`, a part of `container`, starts in it.
fn start_in(container: &[u8], stream: &[u8]) -> usize {
    stream.as_ptr().addr() - container.as_ptr().addr()
}

#[cfg(test)]
pub(super) mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        reason = "helpers of the tests: a failure is the test failure, with its location"
    )]

    use super::PageGroups;
    use crate::coin_page::{
        PageBuilder, RawCoin, StoredCoin, encode_coin_page_with_table, find_coin_in_page_with_table,
    };
    use crate::contract::{Coin, OutPoint};
    use crate::engine::ScriptCensus;
    use crate::script_table::ScriptTable;

    /// A script of each way a page stores one: a payload, a whole script, a reference to the table.
    fn script(number: u8) -> Vec<u8> {
        match number % 4 {
            0 => [&[0x00, 0x14][..], &[number; 20]].concat(),
            1 => vec![0x52; 3 + usize::from(number)],
            2 => shared_script(),
            _ => [&[0x51, 0x20][..], &[number; 32]].concat(),
        }
    }

    fn shared_script() -> Vec<u8> {
        [&[0xa9, 0x14][..], &[0x77; 20], &[0x87]].concat()
    }

    pub(in crate::coin_page) fn table() -> ScriptTable {
        let mut census = ScriptCensus::default();
        census.add(&shared_script());
        census.add(&shared_script());
        let mut ranking = census.into_ranking();
        ranking.offer(&shared_script());
        ranking.into_table().unwrap()
    }

    /// The coins of the transactions `first_bytes` start the txids of: one to three each, some of
    /// one transaction at two heights, their indices apart.
    pub(in crate::coin_page) fn coins(first_bytes: &[[u8; 9]]) -> Vec<StoredCoin> {
        let mut coins = Vec::new();
        for (number, txid_start) in (0_u8..).zip(first_bytes) {
            let mut txid = [number; 32];
            txid[..9].copy_from_slice(txid_start);
            for output in 0..=number % 3 {
                let has_other_height = number % 5 == 0;
                coins.push(StoredCoin {
                    outpoint: OutPoint {
                        txid,
                        output_index: u32::from(output) * 200,
                    },
                    coin: Coin {
                        height: 800_000 + u32::from(output) * u32::from(has_other_height),
                        is_coinbase: number % 7 == 0,
                        amount_sats: u64::from(number) * 12_345 + u64::from(output),
                        script_pubkey: script(number.wrapping_add(output)).into(),
                    },
                });
            }
        }
        coins
    }

    /// Txids spread evenly, as those of a real page.
    pub(in crate::coin_page) fn spread_txids(count: u8) -> Vec<[u8; 9]> {
        let spread = |number: u8| {
            let step = u64::MAX / u64::from(count);
            let prefix = u64::from(number) * step + u64::from(number) * 997;
            let mut first_bytes = [0; 9];
            first_bytes[..8].copy_from_slice(&prefix.to_be_bytes());
            first_bytes
        };
        (0..count).map(spread).collect()
    }

    /// Txids no guess is good for: many that start with the same eight bytes, and one far away.
    fn gathered_txids() -> Vec<[u8; 9]> {
        let mut txids = vec![[0; 9]];
        for last in 0..40 {
            txids.push([9, 9, 9, 9, 9, 9, 9, 9, last]);
        }
        txids.push([9, 9, 9, 9, 9, 9, 9, 10, 0]);
        txids.push([0xff; 9]);
        txids
    }

    fn assert_every_coin_is_found(coins: &[StoredCoin]) {
        let page = encode_coin_page_with_table(coins, &table()).unwrap();
        let groups = PageGroups::of_page(&page).unwrap();
        for StoredCoin { outpoint, coin } in coins {
            let found = groups.find_coin(&page, &table(), outpoint);
            assert_eq!(found, Ok(Some(coin.clone())), "{outpoint}");
        }
    }

    /// From one coin, the smallest page, to a hundred transactions.
    #[test]
    fn passing_every_coin_of_a_page_is_found() {
        for transaction_count in [1, 2, 3, 100] {
            assert_every_coin_is_found(&coins(&spread_txids(transaction_count)));
        }
    }

    #[test]
    fn derived_a_wrong_guess_only_takes_longer() {
        assert_every_coin_is_found(&coins(&gathered_txids()));
        let same_first_bytes = &gathered_txids()[1..41];
        assert_every_coin_is_found(&coins(same_first_bytes));
    }

    /// Whatever the guess, from the first group to the end of the last.
    #[test]
    fn neutral_every_guess_leads_to_the_group() {
        for txids in [spread_txids(12), gathered_txids()] {
            let page = encode_coin_page_with_table(&coins(&txids), &table()).unwrap();
            let groups = PageGroups::of_page(&page).unwrap();
            for (position, txid) in groups.txids(&page).iter().enumerate() {
                for guess in 0..=txids.len() {
                    let found = groups.find_group(&page, txid, guess);
                    assert_eq!(found, Some(position), "from {guess}");
                }
            }
        }
    }

    /// What the guess is for: with txids spread evenly, the search ends next to where it starts.
    #[test]
    fn derived_the_guess_is_next_to_the_group_of_a_spread_txid() {
        let txids = spread_txids(200);
        let page = encode_coin_page_with_table(&coins(&txids), &table()).unwrap();
        let groups = PageGroups::of_page(&page).unwrap();
        for (position, txid) in groups.txids(&page).iter().enumerate() {
            let guess = groups.guess_position(txid);
            assert!(guess.abs_diff(position) <= 1, "{guess} for {position}");
        }
    }

    /// The bytes read beforehand are those that the search then reads: the txid guessed, and the first of
    /// the group in each stream.
    #[test]
    fn derived_the_bytes_touched_are_those_of_the_group() {
        let txids = spread_txids(60);
        let page = encode_coin_page_with_table(&coins(&txids), &table()).unwrap();
        let groups = PageGroups::of_page(&page).unwrap();
        for position in [0, 5, 58] {
            let place = groups.places[position / 4];
            let [structure_low_byte, _] = place.structure.to_le_bytes();
            let expected = txids[position][0] ^ structure_low_byte;
            assert_eq!(groups.touch_group(&page, position), expected);
            let first_bytes = [place.structure, place.amounts, place.script_payloads]
                .map(|start| page[usize::from(start)]);
            let mixed = first_bytes.into_iter().fold(0, std::ops::BitXor::bitxor);
            assert_eq!(groups.touch_streams(&page, position), mixed);
        }
        assert_eq!(groups.touch_streams(&page, 60), 0);
    }

    /// Said before the groups are looked for, so that the cache keeps to its room.
    #[test]
    fn derived_the_memory_said_beforehand_is_that_of_the_groups() {
        let page = encode_coin_page_with_table(&coins(&spread_txids(60)), &table()).unwrap();
        let groups = PageGroups::of_page(&page).unwrap();
        let taken_bytes = size_of_val(&groups) + size_of_val(&*groups.places);
        assert_eq!(PageGroups::memory_bytes_in(&page), taken_bytes);
        assert_eq!(PageGroups::memory_bytes_in(&page[1..]), 0);
    }

    /// Before the first txid, between two, after the last, and another output of one that is there.
    #[test]
    fn breaking_a_coin_the_page_does_not_hold_is_not_found() {
        for txids in [spread_txids(50), gathered_txids(), vec![[8; 9]]] {
            let coins = coins(&txids);
            let page = encode_coin_page_with_table(&coins, &table()).unwrap();
            let groups = PageGroups::of_page(&page).unwrap();
            for StoredCoin { outpoint, .. } in &coins {
                let mut others = [*outpoint; 4];
                others[0].output_index += 1;
                others[1].txid[31] ^= 1;
                others[2].txid[0] ^= 0x80;
                others[3].txid[8] ^= 0x40;
                for other in others {
                    let found = groups.find_coin(&page, &table(), &other);
                    let searched = find_coin_in_page_with_table(&page, &table(), &other);
                    assert_eq!(found, Ok(None), "{other}");
                    assert_eq!(found, searched, "{other}");
                }
            }
        }
    }

    /// A page cut short, or whose txids are not in order, is left to the search from its start.
    #[test]
    fn neutral_a_page_that_is_not_in_order_has_no_groups() {
        let mut coins = coins(&spread_txids(20));
        let page = encode_coin_page_with_table(&coins, &table()).unwrap();
        for size_bytes in 0..page.len() {
            assert_eq!(PageGroups::of_page(&page[..size_bytes]), None);
        }
        coins.reverse();
        let backwards = encode_coin_page_with_table(&coins, &table()).unwrap();
        assert_eq!(PageGroups::of_page(&backwards), None);
    }

    /// The coins of one transaction in two groups are in order, and the first group does not hold them
    /// all: the page is searched from its start, and each is found.
    #[test]
    fn neutral_a_transaction_in_two_groups_is_left_to_the_whole_search() {
        let coins = coins(&spread_txids(3));
        let of_one_transaction = &coins[1..3];
        assert_eq!(
            of_one_transaction[0].outpoint.txid,
            of_one_transaction[1].outpoint.txid
        );
        let mut builder = PageBuilder::default();
        for stored in of_one_transaction {
            builder.push(&RawCoin::of_stored(stored, None).unwrap());
            builder.close_group();
        }
        let page = builder.end_page();
        assert_eq!(PageGroups::of_page(&page), None);
        for StoredCoin { outpoint, coin } in of_one_transaction {
            let found = find_coin_in_page_with_table(&page, &table(), outpoint);
            assert_eq!(found, Ok(Some(coin.clone())));
        }
    }

    /// Each group starts where the one before ends: the last one leads to the end of the page.
    #[test]
    fn inverse_the_places_follow_each_other_to_the_end_of_the_page() {
        let coins = coins(&spread_txids(60));
        let page = encode_coin_page_with_table(&coins, &table()).unwrap();
        let groups = PageGroups::of_page(&page).unwrap();
        assert_eq!((groups.group_count, groups.places.len()), (60, 15));
        let ends = groups.places[1..].iter().chain([&groups.ends]);
        for (place, end) in groups.places.iter().zip(ends) {
            assert!(place.structure < end.structure);
            assert!(place.amounts < end.amounts);
            assert!(place.script_payloads <= end.script_payloads);
            assert!(place.verbatim <= end.verbatim);
        }
        assert_eq!(usize::from(groups.ends.verbatim), page.len());
    }
}
