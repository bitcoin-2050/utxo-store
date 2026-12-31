// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Coins looked up in the pages kept in memory, many side by side.
//!
//! A lookup reads a few places of a set far larger than the processor's caches: its page, the txids,
//! the place of its group, its streams. Each of them is a wait for the memory, and the next one is
//! known only once it is over. Coins that do not depend on each other wait together: each step is
//! done for all of them before the next one, so that the processor asks the memory for many at once.

use std::hint::black_box;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use crate::contract::{ApplyError, Coin, OutPoint};
use crate::engine::cold::{ColdIndex, ColdSegment, damaged_page};
use crate::engine::page_cache::{KeptCoinPage, PageCache};
use crate::engine::segment_format::PageAddress;

/// The coins looked up side by side: enough for the waits to overlap, few enough for what is held
/// from one step to the next to stay in the fastest cache.
pub(crate) const LOOKUPS_SIDE_BY_SIDE: usize = 64;

/// A coin only the segments can tell of, and its place in the list it was asked in.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WantedInSegments {
    pub(crate) position: usize,
    pub(crate) outpoint: OutPoint,
}

/// A coin and its place in the list it was asked in: what a lookup answers, a coin whose page is
/// not kept left out.
pub(crate) type AnswerAtPlace = (usize, Option<Coin>);

/// Coins to look up by any thread, for the one that reads `reply`.
pub(crate) struct KeptJob {
    /// The number of the request the coins are of.
    pub(crate) request: u64,
    pub(crate) cold: Arc<ColdIndex>,
    pub(crate) cache: Arc<PageCache>,
    pub(crate) wanted: Vec<WantedInSegments>,
    pub(crate) reply: Sender<Result<Vec<AnswerAtPlace>, ApplyError>>,
}

impl KeptJob {
    pub(crate) fn run(self) {
        let answers = look_up_side_by_side(&self.cold, &self.cache, &self.wanted);
        // The thread that asked and no longer waits has dropped its end: nothing to tell.
        let _nobody_waits = self.reply.send(answers).is_err();
    }
}

/// A coin to look up in a page that is kept.
struct KeptLookup<'asked> {
    wanted: &'asked WantedInSegments,
    segment: &'asked ColdSegment,
    address: PageAddress,
    page: KeptCoinPage,
}

/// A coin whose group is known.
struct FoundGroup<'asked> {
    lookup: KeptLookup<'asked>,
    group_position: usize,
}

/// What the pages of `cache` say of each of `wanted`, at most [`LOOKUPS_SIDE_BY_SIDE`] coins that no
/// layer above the segments of `cold` tells of.
///
/// # Errors
///
/// A page that cannot be decoded.
pub(crate) fn look_up_side_by_side(
    cold: &ColdIndex,
    cache: &PageCache,
    wanted: &[WantedInSegments],
) -> Result<Vec<AnswerAtPlace>, ApplyError> {
    let mut answers = Vec::with_capacity(wanted.len());
    let lookups = find_pages(cold, cache, wanted, &mut answers);
    let found_groups = find_groups(lookups, &mut answers);
    read_coins(found_groups, &mut answers)?;
    Ok(answers)
}

/// The first step: the lookups of the coins whose page is kept. One no segment has a page for is
/// answered.
fn find_pages<'asked>(
    cold: &'asked ColdIndex,
    cache: &PageCache,
    wanted: &'asked [WantedInSegments],
    answers: &mut Vec<AnswerAtPlace>,
) -> Vec<KeptLookup<'asked>> {
    let mut addresses = Vec::with_capacity(wanted.len());
    for coin in wanted {
        addresses.push(cold.page_for(&coin.outpoint));
    }
    // Apart from the search above: the lock of the cache ends every wait that overlaps with another.
    let mut lookups = Vec::with_capacity(wanted.len());
    for (coin, address) in wanted.iter().zip(addresses) {
        let Some((segment, address)) = address else {
            answers.push((coin.position, None));
            continue;
        };
        if let Some(page) = cache.coin_page(address) {
            lookups.push(KeptLookup {
                wanted: coin,
                segment,
                address,
                page,
            });
        }
    }
    lookups
}

/// The second step: the group of each coin in its page. A coin of a txid its page does not hold is
/// answered; one whose page has no groups to look in is left out.
fn find_groups<'asked>(
    lookups: Vec<KeptLookup<'asked>>,
    answers: &mut Vec<AnswerAtPlace>,
) -> Vec<FoundGroup<'asked>> {
    let mut bytes_read = 0;
    let mut guessed = Vec::with_capacity(lookups.len());
    for lookup in lookups {
        let Some(groups) = lookup.page.groups() else {
            continue;
        };
        let guess = groups.guess_position(&lookup.wanted.outpoint.txid);
        bytes_read ^= groups.touch_group(lookup.page.content(), guess);
        guessed.push((lookup, guess));
    }
    let mut found_groups = Vec::with_capacity(guessed.len());
    for (lookup, guess) in guessed {
        let Some(groups) = lookup.page.groups() else {
            continue;
        };
        let content = lookup.page.content();
        let txid = &lookup.wanted.outpoint.txid;
        let Some(group_position) = groups.find_group(content, txid, guess) else {
            answers.push((lookup.wanted.position, None));
            continue;
        };
        bytes_read ^= groups.touch_streams(content, group_position);
        found_groups.push(FoundGroup {
            lookup,
            group_position,
        });
    }
    // Read only to be near when the next steps come to them: the compiler would leave them out.
    black_box(bytes_read);
    found_groups
}

/// The last step: the coins.
fn read_coins(
    found_groups: Vec<FoundGroup<'_>>,
    answers: &mut Vec<AnswerAtPlace>,
) -> Result<(), ApplyError> {
    for FoundGroup {
        lookup,
        group_position,
    } in found_groups
    {
        let Some(groups) = lookup.page.groups() else {
            continue;
        };
        let content = lookup.page.content();
        let table = &lookup.segment.table;
        let WantedInSegments { position, outpoint } = lookup.wanted;
        let coin = groups
            .find_in_group(content, table, outpoint, group_position)
            .map_err(|error| damaged_page(lookup.address, error))?;
        answers.push((*position, coin));
    }
    Ok(())
}
