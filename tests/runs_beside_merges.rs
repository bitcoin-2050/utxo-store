// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A run written while runs are merged or segments compacted: the write waits for neither, and a stop
//! at any step of either leaves a whole set.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use bitcoin2050_utxo_store::test_support::{FaultPlan, WriteStep};
use bitcoin2050_utxo_store::{
    Coin, MaintenanceMode, OutPoint, PageStore, PageStoreOptions, RoundStart, YoungZonePolicy,
};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, load_engine, small_options, walk,
};

const INITIAL_COINS: usize = 2_500;
/// Far above every file of these stores: a run has one segment, and so has the set.
const ONE_SEGMENT_BYTES: u64 = 1 << 20;
const LONGEST_WAIT: Duration = Duration::from_secs(30);
/// Far more than a merge or a step of a round of these small stores takes.
const TIME_FOR_A_JOB: Duration = Duration::from_millis(50);
/// A thread left behind may be quick: one store would not always show it.
const STORES_CLOSED_AT_WORK: usize = 5;

/// A job of the maintenance held at its first step, while runs are written.
#[derive(Debug, Clone, Copy)]
struct HeldJob {
    name: &'static str,
    step: WriteStep,
    occurrence: u32,
    /// The blocks of each run written before the job starts.
    blocks_of_runs_before: &'static [usize],
}

/// The merge of the four newest runs, each a little larger than the one before: it starts with the
/// fifth deletion list.
const MERGE: HeldJob = HeldJob {
    name: "merge",
    step: WriteStep::DeletionListWrite,
    occurrence: 5,
    blocks_of_runs_before: &[1, 2, 3, 4],
};
/// The round that a large run calls for: the first segment written after that run's.
const ROUND_STEP: HeldJob = HeldJob {
    name: "round",
    step: WriteStep::SegmentWrite,
    occurrence: 2,
    blocks_of_runs_before: &[36],
};
/// The durable steps of a run, in their order.
const RUN_STEPS: [WriteStep; 7] = [
    WriteStep::JournalRotation,
    WriteStep::DeletionListWrite,
    WriteStep::RunChunkWrite,
    WriteStep::SegmentWrite,
    WriteStep::CheckpointJournalWrite,
    WriteStep::ManifestWrite,
    WriteStep::ManifestRename,
];
/// The runs written while the job is held.
const RUNS_BESIDE: usize = 3;

fn options(faults: FaultPlan) -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        maintenance: MaintenanceMode::Background,
        round_start: RoundStart::AtAQuarter,
        segment_target_bytes: ONE_SEGMENT_BYTES,
        faults,
        ..small_options()
    }
}

/// A store and the set after each height a run of it ends at.
struct Chain {
    directory: TestDirectory,
    store: Option<PageStore>,
    generator: ChainGenerator,
    sets: BTreeMap<u32, Vec<(OutPoint, Coin)>>,
}

impl Chain {
    fn opened_with(label: &str, faults: FaultPlan) -> Chain {
        let directory = TestDirectory::new(label);
        let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
        let every_coin_in_pages = PageStoreOptions {
            segment_target_bytes: ONE_SEGMENT_BYTES,
            young_age_blocks: 0,
            ..small_options()
        };
        drop(load_engine(
            directory.path(),
            &generator,
            every_coin_in_pages,
        ));
        let (store, _) = PageStore::open(directory.path(), options(faults)).unwrap();
        let sets = BTreeMap::from([(generator.height, as_list(&generator.sorted_set))]);
        Chain {
            directory,
            store: Some(store),
            generator,
            sets,
        }
    }

    fn store(&mut self) -> &mut PageStore {
        self.store.as_mut().unwrap()
    }

    /// Applies `block_count` blocks and has them written as one run; whether the engine still goes.
    fn write_run(&mut self, block_count: usize) -> bool {
        for _ in 0..block_count {
            let (changes, tag, _) = self.generator.next_block();
            if self.store().apply_block_at(&changes, tag).is_err() {
                return false;
            }
        }
        let set = as_list(&self.generator.sorted_set);
        self.sets.insert(self.generator.height, set);
        self.store().flush_young_zone().is_ok() && self.store().wait_for_flush().is_ok()
    }

    /// Writes the runs that start `job`, then waits until it is held.
    fn bring_to(&mut self, job: HeldJob, hold: &FaultPlan) {
        for block_count in job.blocks_of_runs_before {
            assert!(self.write_run(*block_count), "{}", job.name);
        }
        let start = Instant::now();
        while !hold.is_holding() {
            assert!(start.elapsed() < LONGEST_WAIT, "{}: never held", job.name);
            thread::yield_now();
        }
    }

    /// Opens what a cut of the power now would leave, in a copy, and gives the height it stands at.
    fn height_after_a_cut(&self, label: &str) -> u32 {
        let copy = TestDirectory::new(label);
        copy_files(self.directory.path(), copy.path());
        self.height_reopened_in(copy.path(), label)
    }

    /// Opens the store in `directory`: its set must be that of one of the runs' ends.
    fn height_reopened_in(&self, directory: &Path, label: &str) -> u32 {
        let (mut reopened, _) = PageStore::open(directory, options(FaultPlan::none())).unwrap();
        let height = reopened.last_commit().tag.height;
        assert_eq!(walk(&reopened), self.sets[&height], "{label}: at {height}");
        // The jobs left undone are made again, on the same set.
        reopened.wait_for_maintenance().unwrap();
        assert_eq!(walk(&reopened), self.sets[&height], "{label}: merged");
        height
    }
}

fn copy_files(from: &Path, copy: &Path) {
    fs::create_dir_all(copy).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), copy.join(entry.file_name())).unwrap();
    }
}

/// The names of the files of `directory` and their sizes: read at once, before a thread left behind has done its work.
fn sizes_in(directory: &Path) -> BTreeMap<OsString, u64> {
    let entries = fs::read_dir(directory).unwrap();
    entries
        .map(|entry| entry.unwrap())
        .map(|entry| (entry.file_name(), entry.metadata().unwrap().len()))
        .collect()
}

/// Closing waits for the step under way, on threads that were there before a table was made on one of its own: another
/// program may take the directory as soon as it is closed.
#[test]
fn neutral_a_closed_store_writes_nothing_more() {
    for job in [MERGE, ROUND_STEP].repeat(STORES_CLOSED_AT_WORK) {
        let hold = FaultPlan::hold_before(job.step, job.occurrence);
        let mut chain = Chain::opened_with("closed-at-work", hold.clone());
        chain.store().start_script_table_rebuild().unwrap();
        chain.store().wait_for_maintenance().unwrap();
        chain.bring_to(job, &hold);

        drop(chain.store.take());

        let left = sizes_in(chain.directory.path());
        thread::sleep(TIME_FOR_A_JOB);
        assert_eq!(sizes_in(chain.directory.path()), left, "{}", job.name);
    }
}

/// While a merge or a round step stands still, runs are written and named: the thread of the blocks waits
/// for none of the two.
#[test]
fn passing_runs_are_named_while_a_merge_or_a_round_step_stands_still() {
    for job in [MERGE, ROUND_STEP] {
        let hold = FaultPlan::hold_before(job.step, job.occurrence);
        let mut chain = Chain::opened_with(&format!("beside-{}", job.name), hold.clone());
        chain.bring_to(job, &hold);

        for _ in 0..RUNS_BESIDE {
            assert!(chain.write_run(1), "{}", job.name);
        }

        assert!(hold.is_holding());
        let did = chain.store().statistics();
        assert_eq!((did.runs_merged, did.segments_compacted), (0, 0));
        let height = chain.generator.height;
        let expected = chain.sets[&height].clone();
        assert_eq!(walk(chain.store()), expected, "{}", job.name);
        assert_eq!(chain.height_after_a_cut("beside-image"), height);
    }
}

/// The job that was held ends after the runs written beside it: its result takes the place of what it
/// read, behind those runs, in memory as on the disk.
#[test]
fn inverse_a_job_that_ends_last_goes_behind_the_runs_written_beside_it() {
    for job in [MERGE, ROUND_STEP] {
        let hold = FaultPlan::hold_before(job.step, job.occurrence);
        let mut chain = Chain::opened_with(&format!("behind-{}", job.name), hold.clone());
        chain.bring_to(job, &hold);
        for _ in 0..RUNS_BESIDE {
            assert!(chain.write_run(1));
        }
        let height = chain.generator.height;
        let expected = chain.sets[&height].clone();

        hold.release();
        chain.store().wait_for_maintenance().unwrap();

        let did = chain.store().statistics();
        assert!(did.runs_merged + did.segments_compacted > 0);
        assert_eq!(walk(chain.store()), expected, "{}", job.name);
        drop(chain.store.take());
        let directory = chain.directory.path().to_path_buf();
        assert_eq!(chain.height_reopened_in(&directory, job.name), height);
    }
}

/// A run cut at any of its steps while another job stands still: the store reopens on the set of that run or of
/// the one before, whatever the other job had written.
#[test]
fn breaking_a_run_cut_beside_a_held_job_leaves_the_set_of_a_whole_run() {
    for job in [MERGE, ROUND_STEP] {
        for step in RUN_STEPS {
            let label = format!("cut-{}-{step:?}", job.name);
            let hold = FaultPlan::hold_before(job.step, job.occurrence);
            let mut chain = Chain::opened_with(&label, hold.clone());
            chain.bring_to(job, &hold);
            assert!(chain.write_run(1), "{label}");
            let last_named = chain.generator.height;
            hold.stop_at_the_next(step);

            assert!(!chain.write_run(1), "{label}: not cut");

            let in_progress = chain.generator.height;
            let image_height = chain.height_after_a_cut("cut-image");
            drop(chain.store.take());
            let directory = chain.directory.path().to_path_buf();
            let height = chain.height_reopened_in(&directory, &label);
            assert_eq!(height, image_height, "{label}");
            assert!([last_named, in_progress].contains(&height), "{label}");
        }
    }
}

/// The other way round: the job goes on once runs were written beside it, and is cut at each of its steps. The
/// runs named meanwhile stay.
#[test]
fn derived_a_job_cut_after_runs_were_named_beside_it_takes_none_of_them_away() {
    let steps_to_its_end = [
        WriteStep::ManifestWrite,
        WriteStep::ManifestRename,
        WriteStep::ObsoleteFileDeletion,
    ];
    for job in [MERGE, ROUND_STEP] {
        for step in steps_to_its_end {
            let label = format!("job-cut-{}-{step:?}", job.name);
            let hold = FaultPlan::hold_before(job.step, job.occurrence);
            let mut chain = Chain::opened_with(&label, hold.clone());
            chain.bring_to(job, &hold);
            for _ in 0..RUNS_BESIDE {
                assert!(chain.write_run(1), "{label}");
            }
            let last_named = chain.generator.height;
            hold.stop_at_the_next(step);

            hold.release();

            assert!(chain.store().wait_for_maintenance().is_err(), "{label}");
            drop(chain.store.take());
            let directory = chain.directory.path().to_path_buf();
            assert_eq!(chain.height_reopened_in(&directory, &label), last_named);
        }
    }
}

/// In lockstep nothing goes on beside a run: the same writes leave the same set, and one file number after
/// the other, as before there were several threads.
#[test]
fn neutral_the_two_modes_leave_the_same_set() {
    let mut in_background = Chain::opened_with("modes-background", FaultPlan::none());
    let mut in_lockstep = Chain::opened_with("modes-lockstep", FaultPlan::none());
    drop(in_lockstep.store.take());
    let lockstep_options = PageStoreOptions {
        maintenance: MaintenanceMode::Lockstep,
        ..options(FaultPlan::none())
    };
    let (store, _) = PageStore::open(in_lockstep.directory.path(), lockstep_options).unwrap();
    in_lockstep.store = Some(store);

    for _ in 0..20 {
        assert!(in_background.write_run(1));
        assert!(in_lockstep.write_run(1));
        assert_eq!(walk(in_background.store()), walk(in_lockstep.store()));
    }
    in_background.store().wait_for_maintenance().unwrap();
    assert_eq!(walk(in_background.store()), walk(in_lockstep.store()));
}
