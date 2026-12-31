// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The threads that maintain the runs, and the state they share.
//!
//! One thread writes the runs the block's thread orders, others merge and compact
//! ([`RunsWork`]): a write never waits for the merge or the round step under way, and two steps of a
//! round go on at once. When the runs grew faster than the rounds and a write waits for one, the
//! processors the blocks kept busy are free: more threads take its steps, until the write goes on.
//! A job goes in three parts:
//!
//! 1. it is taken, with all it reads, under the lock of the shared state;
//! 2. its files are written and synced without the lock, beside the other jobs: nothing names them
//!    yet;
//! 3. under the lock again, the next manifest is made from the one before, names the new files, and
//!    takes its place; then the files it no longer names are deleted.
//!
//! So the manifests follow one another, each from the state the one before left, whatever the order
//! the jobs end in. A cut before the third part of a job leaves files that no manifest names, which
//! the opening deletes; the other jobs named before it stay. The reports go to the block's thread
//! under the same lock: it learns of the jobs in the order of the manifests.
//!
//! A job that fails in its third part ends the work before it lets the lock go. Its manifest may be in place
//! and some of the files before it deleted: a job that named its own then, from the state as it was, would
//! name files that are gone, and the store would never open again.

use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::contract::{Coin, OutPoint};
use crate::engine::error::{EngineError, io_error};
use crate::engine::fault::WriteStep;
use crate::engine::files::sync_directory;
use crate::engine::maintenance::{MaintenanceMode, WorkerReport, WorkerSettings};
use crate::engine::options::RoundStart;
use crate::engine::pages_while_open::pages_of_range;
use crate::engine::run_layers::KeyRange;
use crate::engine::runs_maintenance::{
    FilesOfARun, FlushOrder, RunsState, RunsWork, TakenJob, WrittenJob, write_ordered_run,
};
use crate::engine::set_in_parts::SetInParts;
use crate::engine::table_rebuild::{TableContext, write_table_of};
use crate::engine::walk::CoinWalkSnapshot;
use crate::engine::walk_in_parts::SnapshotInParts;

/// The thread that writes the runs, as the system shows it.
const WRITING_THREAD_NAME: &str = "utxo-write";
/// The one that makes a script table, while it does.
const TABLE_THREAD_NAME: &str = "utxo-table";
/// Those that merge and compact.
const COMPACTING_THREAD_NAME: &str = "utxo-maintain";
/// Those that do while a write waits for the round.
const HELPING_THREAD_NAME: &str = "utxo-help";
/// Past these, the steps of a round wait for the disk.
const MOST_HELPING_THREADS: usize = 5;

/// When a thread takes the jobs due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TakesJobs {
    Always,
    /// Only while the block's thread waits for them: the processors it kept busy are free.
    WhileAWriteWaits,
}

/// The state the threads share, and the way to the block's thread.
struct RunsBoard {
    settings: WorkerSettings,
    reports: Sender<WorkerReport>,
    shared: Mutex<SharedWork>,
    /// Told when a job may have become due, or when the store is dropped.
    changed: Condvar,
}

struct SharedWork {
    /// `None` before the state is handed over, and after a failure.
    work: Option<RunsWork>,
    /// The requests handled: the state handed over, each flush, and each change of the rounds' start.
    requests_handled: u64,
    /// Whether the block's thread waits for the runs to be taken in.
    is_a_write_waiting: bool,
    /// Whether anything was done since the last report that nothing is left to do.
    owes_idle_report: bool,
    is_stopping: bool,
}

impl SharedWork {
    fn gives_jobs_to(&self, takes_jobs: TakesJobs) -> bool {
        match takes_jobs {
            TakesJobs::Always => true,
            TakesJobs::WhileAWriteWaits => self.is_a_write_waiting,
        }
    }
}

/// The block's thread's end of the threads.
pub(crate) struct RunsThreads {
    board: Arc<RunsBoard>,
    /// `None` once they are asked to stop.
    orders: Option<Sender<FlushOrder>>,
    threads: Vec<JoinHandle<()>>,
}

impl RunsThreads {
    /// Starts the threads; they wait for the state.
    pub(crate) fn start(
        settings: WorkerSettings,
        reports: Sender<WorkerReport>,
    ) -> Result<RunsThreads, EngineError> {
        let compacting_threads = settings.compacting_threads.get();
        let helping_threads = helping_threads_beside(&settings);
        let board = Arc::new(RunsBoard {
            settings,
            reports,
            shared: Mutex::new(SharedWork {
                work: None,
                requests_handled: 0,
                is_a_write_waiting: false,
                owes_idle_report: false,
                is_stopping: false,
            }),
            changed: Condvar::new(),
        });
        let (orders, ordered) = mpsc::channel();
        let mut started = RunsThreads {
            board: Arc::clone(&board),
            orders: Some(orders),
            threads: Vec::new(),
        };
        // Those already started stop with `started` when one cannot.
        started.start_thread(WRITING_THREAD_NAME, move |shared_board| {
            shared_board.write_runs_until_closed(&ordered);
        })?;
        for _ in 0..compacting_threads {
            started.start_thread(COMPACTING_THREAD_NAME, |shared_board| {
                shared_board.compact_until_stopped(TakesJobs::Always);
            })?;
        }
        for _ in 0..helping_threads {
            started.start_thread(HELPING_THREAD_NAME, |shared_board| {
                shared_board.compact_until_stopped(TakesJobs::WhileAWriteWaits);
            })?;
        }
        Ok(started)
    }

    fn start_thread(
        &mut self,
        name: &str,
        work: impl FnOnce(&RunsBoard) + Send + 'static,
    ) -> Result<(), EngineError> {
        let board = Arc::clone(&self.board);
        let thread = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let telling = TellsOfItsPanic { board: &board };
                work(telling.board);
            })
            .map_err(io_error("starting a maintenance thread", self.directory()))?;
        self.threads.push(thread);
        Ok(())
    }

    fn directory(&self) -> &Path {
        &self.board.settings.directory
    }

    /// Hands the threads the state they work on from now on.
    pub(crate) fn adopt(&self, state: RunsState, round_start: RoundStart) {
        let mut shared = self.board.lock();
        shared.work = Some(RunsWork::adopting(state, round_start));
        self.board.count_request(&mut shared);
    }

    /// Has the rounds start as `round_start` says from now on; the round under way goes on.
    pub(crate) fn start_rounds_at(&self, round_start: RoundStart) {
        let mut shared = self.board.lock();
        if let Some(work) = shared.work.as_mut() {
            work.start_rounds_at(round_start);
        }
        self.board.count_request(&mut shared);
    }

    /// Has the runs of now taken in, however few.
    pub(crate) fn ask_for_a_round(&self) {
        let mut shared = self.board.lock();
        if let Some(work) = shared.work.as_mut() {
            work.ask_for_a_round();
        }
        self.board.count_request(&mut shared);
    }

    /// The block's thread waits for the runs to be taken in: more threads take the steps of the round.
    pub(crate) fn start_helping(&self) {
        self.board.lock().is_a_write_waiting = true;
        self.board.changed.notify_all();
    }

    /// It waits no more: the threads that helped end their step, and take no other.
    pub(crate) fn stop_helping(&self) {
        self.board.lock().is_a_write_waiting = false;
    }

    /// Has a new script table made from `source` by `threads`, on a thread of its own, then named.
    ///
    /// # Errors
    ///
    /// The system gives no thread.
    pub(crate) fn make_table(
        &mut self,
        source: TableSource,
        threads: NonZeroUsize,
    ) -> Result<(), EngineError> {
        if let Some(work) = self.board.lock().work.as_mut() {
            match source {
                TableSource::Snapshot(_) => work.start_a_table(),
                TableSource::PagesAsTheyAre { .. } => work.start_a_table_beside_the_rounds(),
            }
        }
        self.threads.retain(|thread| !thread.is_finished());
        self.start_thread(TABLE_THREAD_NAME, move |board| {
            if let Err(failure) = board.make_table(source, threads) {
                board.fail(failure);
            }
        })
    }

    /// Has a sorted run written and named: a frozen young zone's, or a cache's.
    ///
    /// # Errors
    ///
    /// [`EngineError::MaintenanceVanished`]: the thread that writes them is gone.
    pub(crate) fn order_flush(&self, order: FlushOrder) -> Result<(), EngineError> {
        let orders = self
            .orders
            .as_ref()
            .ok_or(EngineError::MaintenanceVanished)?;
        orders
            .send(order)
            .map_err(|_| EngineError::MaintenanceVanished)
    }
}

impl Drop for RunsThreads {
    /// Stops the threads, each at the end of the job it is in, and waits for them: no file of this
    /// engine is written after the directory lock is released. A job lasts the writing of one run, one
    /// merge of runs, or one step of a round; one held by a test's `FaultPlan` was let go by
    /// `PageStore::drop` before this runs.
    fn drop(&mut self) {
        self.board.lock().is_stopping = true;
        self.board.changed.notify_all();
        drop(self.orders.take());
        for thread in self.threads.drain(..) {
            // A panicked thread has nothing left to write; its files are cleaned at the
            // next opening.
            let _panicked = thread.join().is_err();
        }
    }
}

/// Stops the engine when its thread panics: the block's thread would wait for ever for its report.
struct TellsOfItsPanic<'board> {
    board: &'board RunsBoard,
}

impl Drop for TellsOfItsPanic<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.board.fail(EngineError::MaintenanceVanished);
        }
    }
}

/// Where the coins of a new script table are read.
pub(crate) enum TableSource {
    /// In a snapshot, those of the memory included. No step of a round starts meanwhile.
    Snapshot(Box<SnapshotInParts>),
    /// In the pages as they are when each of these ranges is read (`pages_while_open.rs`), while the
    /// rounds go on.
    PagesAsTheyAre { ranges: Vec<KeyRange> },
}

/// A set to walk while the store is open: its drop ends the walk at the next part.
struct SetWhileOpen<'board> {
    source: TableSource,
    board: &'board RunsBoard,
}

impl SetInParts for SetWhileOpen<'_> {
    type Failure = EngineError;

    fn part_count(&self) -> usize {
        match &self.source {
            TableSource::Snapshot(set) => set.part_count(),
            TableSource::PagesAsTheyAre { ranges } => ranges.len(),
        }
    }

    fn read_part(
        &self,
        position: usize,
        visit: &mut dyn FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        self.board.settings.faults.check(WriteStep::TablePartRead)?;
        match &self.source {
            TableSource::Snapshot(set) => {
                if self.board.lock().is_stopping {
                    return Err(walk_of_a_closed_store());
                }
                set.read_part(position, visit)
            }
            TableSource::PagesAsTheyAre { ranges } => {
                let Some(range) = ranges.get(position) else {
                    return Ok(());
                };
                let pages = self.board.pages_of_range(range)?;
                pages.for_each_coin_in(range, &mut |outpoint, coin| visit(outpoint, coin))
            }
        }
    }
}

/// The threads that help while a write waits: with those that always compact, one for each processor,
/// and one at least. None in lockstep, where the jobs follow one order.
fn helping_threads_beside(settings: &WorkerSettings) -> usize {
    match settings.maintenance {
        MaintenanceMode::Lockstep => 0,
        MaintenanceMode::Background => {
            let processors = thread::available_parallelism().map_or(1, NonZeroUsize::get);
            processors
                .saturating_sub(settings.compacting_threads.get())
                .clamp(1, MOST_HELPING_THREADS)
        }
    }
}

/// The walk of a store that closes, or that a failure stopped, ends there.
fn walk_of_a_closed_store() -> EngineError {
    EngineError::WalkStopped {
        reason: "the store is closed".to_owned(),
    }
}

impl RunsBoard {
    /// The shared state. A thread that panicked with the lock left it as its last manifest says, or
    /// ended the work: [`RunsBoard::change_state`].
    fn lock(&self) -> MutexGuard<'_, SharedWork> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends `report`; a block's thread that is gone waits for none.
    fn send(&self, report: WorkerReport) {
        self.reports.send(report).ok();
    }

    fn count_request(&self, shared: &mut SharedWork) {
        shared.requests_handled = shared.requests_handled.saturating_add(1);
        shared.owes_idle_report = true;
        self.changed.notify_all();
    }

    /// Stops the work on the first failure, and tells the block's thread of it; what the other jobs
    /// under way write stays unnamed.
    fn fail(&self, failure: EngineError) {
        let mut shared = self.lock();
        if shared.work.is_some() {
            self.end_work(&mut shared, failure);
        }
    }

    fn end_work(&self, shared: &mut SharedWork, failure: EngineError) {
        let told = self.settings.faults.check(WriteStep::FailureReport);
        shared.work = None;
        self.send(WorkerReport::Failed(told.err().unwrap_or(failure)));
        self.changed.notify_all();
    }

    /// Has `change` name what a job wrote and give its report, which goes to the block's thread; the shared
    /// state, still locked, or `None` when the work had ended or ends there.
    ///
    /// A change that fails, or panics, may leave its manifest in place of the one its state was made from: the
    /// work ends under the same lock, before any other job can name a manifest made from that state.
    fn change_state(
        &self,
        change: impl FnOnce(&mut RunsWork) -> Result<WorkerReport, EngineError>,
    ) -> Option<MutexGuard<'_, SharedWork>> {
        let mut shared = self.lock();
        let work = shared.work.as_mut()?;
        // Nobody sees the state a panic leaves: the work ends with it.
        let changed = catch_unwind(AssertUnwindSafe(|| change(work)));
        match changed.unwrap_or(Err(EngineError::MaintenanceVanished)) {
            Ok(report) => {
                self.send(report);
                Some(shared)
            }
            Err(failure) => {
                self.end_work(&mut shared, failure);
                None
            }
        }
    }

    fn write_runs_until_closed(&self, ordered: &Receiver<FlushOrder>) {
        for order in ordered {
            if self.lock().is_stopping {
                return;
            }
            // Whoever waits for the run is told that it failed when the last end of its channel goes: after
            // the failure is on its way, or a block would still be applied to a store that has stopped.
            let _told_after_the_failure = order.named.clone();
            if let Err(failure) = self.write_run(order) {
                self.fail(failure);
            }
        }
    }

    /// Writes the run of `order`, once its source is ready, and names it.
    fn write_run(&self, order: FlushOrder) -> Result<(), EngineError> {
        let source_wait_time = order.wait_for_the_source()?;
        let place = {
            let mut shared = self.lock();
            let Some(work) = shared.work.as_mut() else {
                // The state was never handed over, or a failure stopped the engine: the first is told
                // now, the second already was.
                drop(shared);
                self.send(WorkerReport::Failed(EngineError::MaintenanceVanished));
                return Ok(());
            };
            work.start_a_run(&self.settings)?
        };
        let files = write_ordered_run(&self.settings, &place, &order)?;
        self.name_run(files, order, source_wait_time);
        Ok(())
    }

    /// Names the run written for `order`, whose source was waited for `source_wait_time`; nothing after a
    /// failure of another job.
    fn name_run(&self, files: FilesOfARun, order: FlushOrder, source_wait_time: Duration) {
        let named = self.change_state(|work| {
            let mut flushed = work.name_run(&self.settings, files, &order)?;
            flushed.source_wait_time = source_wait_time;
            order.tell_it_is_named();
            // The source goes before the report: the block's thread, told its run is named, may
            // take the source's coins back whole (a cache that keeps them).
            drop(order);
            Ok(WorkerReport::RunFlushed(Box::new(flushed)))
        });
        if let Some(mut shared) = named {
            self.count_request(&mut shared);
        }
    }

    /// What the pages hold in `range` now, their files open.
    ///
    /// # Errors
    ///
    /// The store closes or stopped, or a file cannot be opened.
    fn pages_of_range(&self, range: &KeyRange) -> Result<CoinWalkSnapshot, EngineError> {
        let shared = self.lock();
        if shared.is_stopping {
            return Err(walk_of_a_closed_store());
        }
        let work = shared.work.as_ref().ok_or_else(walk_of_a_closed_store)?;
        pages_of_range(&self.settings, work.state(), range)
    }

    /// Makes the script table of the coins of `source`, and names it. A snapshot keeps the files it reads on
    /// the disk: it goes before the rounds go on.
    fn make_table(&self, source: TableSource, threads: NonZeroUsize) -> Result<(), EngineError> {
        let settings = &self.settings;
        let context = TableContext {
            directory: &settings.directory,
            file_numbers: &settings.file_numbers,
            faults: &settings.faults,
            obfuscation: settings.obfuscation,
            threads,
        };
        let while_open = SetWhileOpen {
            source,
            board: self,
        };
        let written = write_table_of(&while_open, &context);
        drop(while_open);
        if self.lock().is_stopping {
            return Ok(());
        }
        let written = written?;
        sync_directory(&settings.directory, &settings.faults)?;
        let named = self.change_state(|work| {
            let made = work.name_table(settings, written)?;
            Ok(WorkerReport::TableMade(Box::new(made)))
        });
        if let Some(mut shared) = named {
            self.count_request(&mut shared);
        }
        Ok(())
    }

    fn compact_until_stopped(&self, takes_jobs: TakesJobs) {
        while let Some(job) = self.wait_for_a_job(takes_jobs) {
            match job.write() {
                Ok(written) => self.name_job(written),
                Err(failure) => self.fail(failure),
            }
        }
    }

    /// The next job, once one is due; `None` once the store is dropped. With nothing under way and
    /// nothing due, tells the block's thread so, once.
    fn wait_for_a_job(&self, takes_jobs: TakesJobs) -> Option<TakenJob> {
        let mut shared = self.lock();
        loop {
            if shared.is_stopping {
                return None;
            }
            if shared.gives_jobs_to(takes_jobs) {
                match self.take_job(&mut shared) {
                    Ok(Some(job)) => return Some(job),
                    Ok(None) => {}
                    Err(failure) => self.end_work(&mut shared, failure),
                }
            }
            shared = self
                .changed
                .wait(shared)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn take_job(&self, shared: &mut SharedWork) -> Result<Option<TakenJob>, EngineError> {
        let Some(work) = shared.work.as_mut() else {
            return Ok(None);
        };
        if let Some(job) = work.take_next_job(&self.settings)? {
            shared.owes_idle_report = true;
            return Ok(Some(job));
        }
        if shared.owes_idle_report && !work.has_a_job_under_way() {
            shared.owes_idle_report = false;
            self.send(WorkerReport::RunsIdle {
                requests_handled: shared.requests_handled,
            });
        }
        Ok(None)
    }

    /// Names what a job wrote; nothing after a failure of another job.
    fn name_job(&self, written: WrittenJob) {
        let named = self.change_state(|work| work.name_job(&self.settings, written));
        if named.is_some() {
            self.changed.notify_all();
        }
    }
}

#[cfg(test)]
mod after_a_failure;

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::sync::mpsc::{RecvError, RecvTimeoutError, TryRecvError};

    use super::*;
    use crate::engine::journal_file::ChainFiles;
    use crate::engine::journal_format::{BlockTag, UnitCommit};
    use crate::engine::run_source::{RunCounts, RunSource};
    use crate::engine::runs_maintenance::tests::{settings, work_with_runs};

    /// A run that is never written. The thread that writes says when it asks, and is answered when the test
    /// wants.
    struct NeverReady {
        asked: Barrier,
        answered: Barrier,
    }

    impl RunSource for NeverReady {
        fn for_each_coin<'source>(
            &'source self,
            _visit: &mut dyn FnMut(&'source OutPoint, &'source Coin),
        ) {
        }

        fn for_each_deletion<'source>(&'source self, _visit: &mut dyn FnMut(&'source OutPoint)) {}

        fn counts(&self) -> RunCounts {
            RunCounts {
                coins: 0,
                deletions: 0,
            }
        }

        fn wait_until_ready(&self) -> Result<(), String> {
            self.asked.wait();
            self.answered.wait();
            Err("never ready".to_owned())
        }
    }

    /// Who waits for a run learns that it failed once the block's thread can know it. The test holds the
    /// board, without which no failure is told: the wait must go on until it lets go.
    #[test]
    fn breaking_a_run_that_fails_is_told_to_the_store_before_the_one_who_waits() {
        let (reports, received) = mpsc::channel();
        let threads = RunsThreads::start(settings(MaintenanceMode::Background), reports).unwrap();
        threads.board.lock().work = Some(work_with_runs(&[]));
        let (name_sender, named) = mpsc::channel();
        let source = Arc::new(NeverReady {
            asked: Barrier::new(2),
            answered: Barrier::new(2),
        });
        let order = FlushOrder {
            source: Arc::clone(&source) as Arc<dyn RunSource>,
            commit: UnitCommit {
                sequence: 1,
                tag: BlockTag {
                    height: 1,
                    block_hash: [1; 32],
                },
            },
            chain: ChainFiles::default(),
            coin_count_at_commit: 0,
            named: Some(name_sender),
        };
        threads.order_flush(order).unwrap();
        source.asked.wait();

        let held = threads.board.lock();
        source.answered.wait();
        let while_held = named.recv_timeout(Duration::from_millis(100));
        assert_eq!(while_held, Err(RecvTimeoutError::Timeout));
        assert!(matches!(received.try_recv(), Err(TryRecvError::Empty)));
        drop(held);

        assert_eq!(named.recv(), Err(RecvError));
        assert!(matches!(
            received.try_recv(),
            Ok(WorkerReport::Failed(EngineError::RunSourceNotReady { .. }))
        ));
    }

    /// The threads that help take jobs from the moment a write waits to the moment it goes on; the others
    /// always do.
    #[test]
    fn inverse_the_help_ends_with_the_wait() {
        let (reports, _received) = mpsc::channel();
        let threads = RunsThreads::start(settings(MaintenanceMode::Background), reports).unwrap();
        let takes = || {
            let shared = threads.board.lock();
            [TakesJobs::Always, TakesJobs::WhileAWriteWaits].map(|who| shared.gives_jobs_to(who))
        };

        assert_eq!(takes(), [true, false]);
        threads.start_helping();
        assert_eq!(takes(), [true, true]);
        threads.stop_helping();
        assert_eq!(takes(), [true, false]);
    }

    /// In lockstep the jobs follow one order: nobody helps. Beside the blocks, one thread at least does.
    #[test]
    fn neutral_in_lockstep_nobody_helps() {
        assert_eq!(
            helping_threads_beside(&settings(MaintenanceMode::Lockstep)),
            0
        );
        let beside_the_blocks = helping_threads_beside(&settings(MaintenanceMode::Background));
        assert!((1..=MOST_HELPING_THREADS).contains(&beside_the_blocks));
    }
}
