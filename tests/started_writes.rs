// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A cache's run whose write is started, then finished later: the store goes on answering between the
//! two, and a crash there leaves the set of one block or of the other.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{
    BlockChanges, BlockTag, Coin, MaintenanceMode, MaintenanceWaits, OutPoint, PageStore,
    PageStoreOptions, RunCounts, RunSource, YoungZonePolicy,
};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, load_engine, small_options, walk,
};

const INITIAL_COINS: usize = 900;
/// The writes of a chain, enough for merges between them.
const WRITES: usize = 12;
/// The durable steps of a write, in their order.
const WRITE_STEPS: [WriteStep; 7] = [
    WriteStep::JournalRotation,
    WriteStep::DeletionListWrite,
    WriteStep::RunChunkWrite,
    WriteStep::CheckpointJournalWrite,
    WriteStep::ManifestWrite,
    WriteStep::ManifestRename,
    WriteStep::ObsoleteFileDeletion,
];

/// The coins a block created and those it spent, whose write waits for a word.
struct HeldChange {
    created: Vec<(OutPoint, Coin)>,
    spent: Vec<OutPoint>,
    /// What the write waits for: nothing at all when it is `None`.
    word: Option<Mutex<Receiver<Result<(), String>>>>,
}

impl RunSource for HeldChange {
    fn for_each_coin<'source>(
        &'source self,
        visit: &mut dyn FnMut(&'source OutPoint, &'source Coin),
    ) {
        for (outpoint, coin) in &self.created {
            visit(outpoint, coin);
        }
    }

    fn for_each_deletion<'source>(&'source self, visit: &mut dyn FnMut(&'source OutPoint)) {
        for outpoint in &self.spent {
            visit(outpoint);
        }
    }

    fn counts(&self) -> RunCounts {
        RunCounts {
            coins: u64::try_from(self.created.len()).unwrap(),
            deletions: u64::try_from(self.spent.len()).unwrap(),
        }
    }

    fn wait_until_ready(&self) -> Result<(), String> {
        match &self.word {
            Some(word) => word.lock().unwrap().recv().unwrap(),
            None => Ok(()),
        }
    }
}

/// A chain whose every block is one write.
struct Chain {
    generator: ChainGenerator,
    /// The set after each write, by the height of its block.
    sets: BTreeMap<u32, Vec<(OutPoint, Coin)>>,
}

impl Chain {
    fn new() -> Chain {
        let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
        let first = (generator.height, as_list(&generator.sorted_set));
        Chain {
            generator,
            sets: BTreeMap::from([first]),
        }
    }

    /// The change of the next block, its write waiting for `word`.
    fn next_write(&mut self, word: Option<Receiver<Result<(), String>>>) -> (HeldChange, BlockTag) {
        self.next_write_of(1, word)
    }

    /// The change of the next `block_count` blocks, one at least, its write waiting for `word`.
    fn next_write_of(
        &mut self,
        block_count: usize,
        word: Option<Receiver<Result<(), String>>>,
    ) -> (HeldChange, BlockTag) {
        let before = self.generator.sorted_set.clone();
        let (_, mut tag, _) = self.generator.next_block();
        for _ in 1..block_count {
            (_, tag, _) = self.generator.next_block();
        }
        let after = &self.generator.sorted_set;
        let mut created = Vec::new();
        for (outpoint, coin) in after {
            if before.get(outpoint) != Some(coin) {
                created.push((*outpoint, coin.clone()));
            }
        }
        let mut spent = Vec::new();
        for (outpoint, coin) in &before {
            if after.get(outpoint) != Some(coin) {
                spent.push(*outpoint);
            }
        }
        self.sets.insert(tag.height, as_list(after));
        let word = word.map(Mutex::new);
        (
            HeldChange {
                created,
                spent,
                word,
            },
            tag,
        )
    }

    /// The next write and the end that lets it go.
    fn next_held_write(&mut self) -> (HeldChange, BlockTag, Sender<Result<(), String>>) {
        let (word_sender, word) = channel();
        let (change, tag) = self.next_write(Some(word));
        (change, tag, word_sender)
    }
}

fn options(faults: FaultPlan) -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        maintenance: MaintenanceMode::Background,
        faults,
        ..small_options()
    }
}

fn loaded_store(label: &str, faults: FaultPlan) -> (TestDirectory, PageStore, Chain) {
    loaded_store_with(label, options(faults))
}

fn loaded_store_with(label: &str, options: PageStoreOptions) -> (TestDirectory, PageStore, Chain) {
    let directory = TestDirectory::new(label);
    let chain = Chain::new();
    drop(load_engine(
        directory.path(),
        &chain.generator,
        small_options(),
    ));
    let (store, _) = PageStore::open(directory.path(), options).unwrap();
    (directory, store, chain)
}

/// Between its start and its end, a write changes nothing the store answers; its end brings the new
/// set, and another thread is told the run is named.
#[test]
fn passing_the_store_answers_as_before_until_a_started_write_is_named() {
    let (_directory, mut store, mut chain) = loaded_store("started-answers", FaultPlan::none());
    let tag_before = store.last_commit().tag;
    let (change, tag, word) = chain.next_held_write();
    let (created, spent) = (change.created[0].clone(), change.spent[0]);

    let named = store.start_run_write(Arc::new(change), tag).unwrap();

    assert!(store.is_run_write_in_progress());
    assert_eq!(store.last_commit().tag, tag_before);
    assert_eq!(store.coin(&created.0).unwrap(), None);
    assert!(store.coin(&spent).unwrap().is_some());
    word.send(Ok(())).unwrap();
    assert!(named.wait());
    store.finish_run_write().unwrap();
    assert!(!store.is_run_write_in_progress());
    assert_eq!(store.last_commit().tag, tag);
    assert_eq!(store.coin(&created.0).unwrap(), Some(created.1));
    assert_eq!(store.coin(&spent).unwrap(), None);
    assert_eq!(walk(&store), chain.sets[&tag.height]);
}

/// A source that says no stops the store with its reason: nothing is named, the thread told is told
/// nothing, and the set of the block before is read back.
#[test]
fn breaking_a_source_not_ready_leaves_the_set_of_the_block_before() {
    let (directory, mut store, mut chain) = loaded_store("started-not-ready", FaultPlan::none());
    let tag_before = store.last_commit().tag;
    let (change, tag, word) = chain.next_held_write();
    let named = store.start_run_write(Arc::new(change), tag).unwrap();

    word.send(Err("the blocks are not stored".to_owned()))
        .unwrap();

    assert!(!named.wait());
    // The refusal itself, or the store stopped by it when its report came first.
    let refused = store.finish_run_write().unwrap_err().to_string();
    assert!(
        refused.ends_with("the run must not be written: the blocks are not stored"),
        "{refused}"
    );
    drop(store);
    let (reopened, _) = PageStore::open(directory.path(), options(FaultPlan::none())).unwrap();
    assert_eq!(reopened.last_commit().tag, tag_before);
    assert_eq!(walk(&reopened), chain.sets[&tag_before.height]);
}

/// Started then finished, the writes leave the set, the place and the counts that writes made at one
/// go leave.
#[test]
fn neutral_writes_started_then_finished_are_those_made_at_one_go() {
    let (_first, mut in_two_steps, mut chain) = loaded_store("started-two", FaultPlan::none());
    let (_second, mut at_one_go, mut same_chain) = loaded_store("started-one", FaultPlan::none());

    for _ in 0..WRITES {
        let (change, tag) = chain.next_write(None);
        let _named = in_two_steps.start_run_write(Arc::new(change), tag).unwrap();
        in_two_steps.finish_run_write().unwrap();
        let (same_change, same_tag) = same_chain.next_write(None);
        at_one_go
            .write_run_at(Arc::new(same_change), same_tag)
            .unwrap();

        assert_eq!(in_two_steps.last_commit(), at_one_go.last_commit());
        assert_eq!(in_two_steps.coin_count(), at_one_go.coin_count());
        assert_eq!(walk(&in_two_steps), walk(&at_one_go));
    }
}

/// A store dropped between the two steps, or whose write fails at any of its durable steps, reopens
/// on the set of the block before or of the block itself, whole.
#[test]
fn inverse_a_store_cut_during_a_started_write_reopens_on_a_whole_set() {
    let mut plans = vec![FaultPlan::none()];
    for step in WRITE_STEPS {
        for occurrence in 1..=3 {
            plans.push(FaultPlan::stop_before(step, occurrence));
        }
    }
    for (number, faults) in plans.into_iter().enumerate() {
        let label = format!("started-cut-{number}");
        let (directory, mut store, mut chain) = loaded_store(&label, faults);
        let mut heights = vec![store.last_commit().tag.height];
        for _ in 0..WRITES {
            let (change, tag) = chain.next_write(None);
            heights.push(tag.height);
            // The write before is finished here: its failure, if any, comes now.
            if store.start_run_write(Arc::new(change), tag).is_err() {
                break;
            }
        }

        drop(store);

        let (reopened, _) = PageStore::open(directory.path(), options(FaultPlan::none())).unwrap();
        let found = reopened.last_commit().tag.height;
        let last_three = &heights[heights.len().saturating_sub(3)..];
        assert!(
            last_three.contains(&found),
            "{label}: {found} of {last_three:?}"
        );
        assert_eq!(walk(&reopened), chain.sets[&found], "{label}");
    }
}

/// What follows a started write stands on it: another write, a block applied, a walk.
#[test]
fn derived_what_follows_a_started_write_waits_for_it() {
    let (_directory, mut store, mut chain) = loaded_store("started-follows", FaultPlan::none());
    let (first, first_tag) = chain.next_write(None);
    let (second, second_tag) = chain.next_write(None);

    for (change, tag) in [(first, first_tag), (second, second_tag)] {
        let _named = store.start_run_write(Arc::new(change), tag).unwrap();
    }
    let sequence_of_the_second = store.last_commit().sequence;
    let empty_tag = BlockTag {
        height: second_tag.height + 1,
        ..second_tag
    };
    store
        .apply_block_at(&BlockChanges::default(), empty_tag)
        .unwrap();

    assert_eq!(store.last_commit().tag, empty_tag);
    assert_eq!(store.last_commit().sequence, sequence_of_the_second + 2);
    assert_eq!(walk(&store), chain.sets[&second_tag.height]);
}

/// How long the maintenance thread is held in the tests of what the store waits for.
const HELD_FOR: Duration = Duration::from_millis(60);
/// A clock that ticks between two readings may lose a little of it.
const LEAST_WAIT: Duration = Duration::from_millis(50);

/// A store whose load is all in its files, with nothing left to do: the first write brings the young
/// coins of the load with it.
fn settled_store(label: &str) -> (TestDirectory, PageStore, Chain) {
    let (directory, mut store, mut chain) = loaded_store(label, FaultPlan::none());
    let (change, tag) = chain.next_write(None);
    store.write_run_at(Arc::new(change), tag).unwrap();
    store.wait_for_maintenance().unwrap();
    (directory, store, chain)
}

/// Waits until the maintenance thread stands at the step `hold` names.
fn wait_until_held(hold: &FaultPlan) {
    const LONGEST_WAY_THERE: Duration = Duration::from_secs(30);
    let start = Instant::now();
    while !hold.is_holding() {
        assert!(start.elapsed() < LONGEST_WAY_THERE, "the step never came");
        thread::yield_now();
    }
}

/// Gives a waiting write its word after [`HELD_FOR`].
fn send_later(word: Sender<Result<(), String>>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        thread::sleep(HELD_FOR);
        word.send(Ok(())).unwrap();
    })
}

/// What the store waited for a write is counted, as waited for that write.
#[test]
fn passing_the_wait_for_a_started_write_is_counted() {
    let (_directory, mut store, mut chain) = loaded_store("waits-write", FaultPlan::none());
    let (change, tag, word) = chain.next_held_write();
    let _named = store.start_run_write(Arc::new(change), tag).unwrap();
    let sender = send_later(word);

    store.finish_run_write().unwrap();

    sender.join().unwrap();
    let statistics = store.statistics();
    let waits = statistics.maintenance_waits;
    assert!(waits.run_under_way >= LEAST_WAIT, "{waits:?}");
    assert_eq!(waits.total(), waits.run_under_way);
    assert!(statistics.source_wait_time >= LEAST_WAIT);
}

/// Runs too large against the segments hold the next write back until a round took them in, and the
/// wait says so: neither the write before nor the number of runs is the cause.
#[test]
fn breaking_a_write_behind_runs_too_large_waits_for_the_round() {
    /// Enough blocks for one run past the share that stops a write.
    const BLOCKS_OF_A_LARGE_RUN: usize = 12;
    /// The young coins of the load come first, then the run, then the round.
    const FIRST_SEGMENT_OF_THE_ROUND: u32 = 3;
    const SEGMENT_OF_A_WHOLE_RUN_BYTES: u64 = 256 << 10;
    let hold = FaultPlan::hold_before(WriteStep::SegmentWrite, FIRST_SEGMENT_OF_THE_ROUND);
    let options = PageStoreOptions {
        segment_target_bytes: SEGMENT_OF_A_WHOLE_RUN_BYTES,
        ..options(hold.clone())
    };
    let (_directory, mut store, mut chain) = loaded_store_with("waits-large", options);
    let (large, large_tag) = chain.next_write_of(BLOCKS_OF_A_LARGE_RUN, None);
    store.write_run_at(Arc::new(large), large_tag).unwrap();
    wait_until_held(&hold);
    let waits_before = store.statistics().maintenance_waits;
    let releaser = thread::spawn(move || {
        thread::sleep(HELD_FOR);
        hold.release();
    });
    let (next, next_tag) = chain.next_write(None);

    store.write_run_at(Arc::new(next), next_tag).unwrap();

    releaser.join().unwrap();
    let waits = store.statistics().maintenance_waits.since(&waits_before);
    assert!(waits.too_large_runs >= LEAST_WAIT, "{waits:?}");
    assert_eq!(waits.too_many_runs, Duration::ZERO);
    assert_eq!(walk(&store), chain.sets[&next_tag.height]);
}

/// A write that ended before anything asked for it made nobody wait.
#[test]
fn neutral_a_write_ended_by_itself_is_no_wait() {
    let (_directory, mut store, mut chain) = settled_store("waits-none");
    let waits_before = store.statistics().maintenance_waits;
    let (change, tag) = chain.next_write(None);
    let _named = store.start_run_write(Arc::new(change), tag).unwrap();
    while store.is_run_write_in_progress() {
        thread::yield_now();
    }

    store.finish_run_write().unwrap();

    let waits = store.statistics().maintenance_waits.since(&waits_before);
    assert_eq!(waits, MaintenanceWaits::default());
}

/// Asked for every job, the store counts the wait apart from those of its writes.
#[test]
fn derived_the_wait_for_every_job_is_counted_apart() {
    let (_directory, mut store, mut chain) = settled_store("waits-all");
    let waits_before = store.statistics().maintenance_waits;
    let (change, tag, word) = chain.next_held_write();
    let _named = store.start_run_write(Arc::new(change), tag).unwrap();
    let sender = send_later(word);

    store.wait_for_maintenance().unwrap();

    sender.join().unwrap();
    let waits = store.statistics().maintenance_waits.since(&waits_before);
    assert!(waits.every_job >= LEAST_WAIT, "{waits:?}");
    assert_eq!(waits.total(), waits.every_job);
}
