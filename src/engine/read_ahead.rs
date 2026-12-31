// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Reading and searching a block's cold pages ahead, on a pool of persistent threads: a
//! solid-state drive serves many reads at once, and a recent mainnet block looks up about 1,200
//! cold coins. Each reading job reads its pages once and searches every coin wanted in them, so
//! that the ordered application of the block only finds its answers in a map.
//!
//! The reads are the largest part of what a block costs, so:
//! - the threads are started once, when the engine opens, and wait for jobs;
//! - the next block can be planned and read on the pool while the block's thread applies
//!   the current one ([`ReaderPool::prefetch`]): the read waits behind the work in RAM
//!   instead of before it. The plan of a prefetch uses the cold index alone
//!   (`ColdIndex::plan_lookups`), since the young zone belongs to the block's thread.
//!
//! A coin read ahead is kept with the address of the page it came from. A merge installed
//! between the read and the application moves pages: the application then asks for an
//! address the prefetch did not read, and the coin is read again on demand. A read ahead
//! is only ever an optimisation.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::coin_page::find_coin_in_page_with_table;
use crate::contract::{ApplyError, BlockChanges, Coin, OutPoint};
use crate::engine::coins_ahead::{AheadReading, CoinsAhead, ReadCoins, WantedCoins};
use crate::engine::cold::{
    ColdIndex, ColdLookup, PageKind, PageSource, PlannedLookups, damaged_page,
};
use crate::engine::deletion_list::page_holds;
use crate::engine::kept_lookups::KeptJob;
use crate::engine::page_reading::ReadingPart;
use crate::engine::segment_file::SegmentFiles;
use crate::engine::segment_format::PageAddress;
use crate::page_record::ContentKind;
use crate::script_table::ScriptTable;

/// Below this many lookups per job, handing a job to another thread costs more than it
/// saves.
const MIN_LOOKUPS_PER_JOB: usize = 16;

/// The bytes of scripts kept for each coin looked up for a block to come, on the average
/// of a reading job: ten times an ordinary script, of 22 to 34 bytes.
const AHEAD_SCRIPT_BYTES_PER_LOOKUP: usize = 256;

/// What a page said of a coin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PageAnswer {
    /// A page of coins: the coin, or `None` when it does not hold it.
    Coin(Option<Coin>),
    /// A page of deletions: whether it deletes the coin.
    IsDeleted(bool),
}

/// The answers read ahead, by the coin and the page asked: a coin may be asked of several
/// pages, a filter saying "maybe" for a sorted run as for the segments.
pub(crate) type FoundAhead = HashMap<(OutPoint, PageAddress), PageAnswer>;

/// Where the reading threads spent their time, for the measurements: reading a page
/// record (`pread` and its envelope check) and searching it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ReaderTimes {
    pub(crate) read_time: Duration,
    pub(crate) search_time: Duration,
}

/// Where a block's read-ahead spent its time.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ReadAheadTimes {
    /// Jobs the block's lookups were split into.
    pub(crate) jobs: usize,
    /// Lookups planned.
    pub(crate) lookups: usize,
    /// Txid filters probed by the plan.
    pub(crate) filter_probes: u64,
    /// Planning, when a reading thread planned.
    pub(crate) plan_time: Duration,
    /// Reading and searching, summed over the jobs.
    pub(crate) total: ReaderTimes,
    /// The longest job's reading and searching.
    pub(crate) longest_job: Duration,
}

impl ReadAheadTimes {
    fn add_job(&mut self, job_times: ReaderTimes) {
        self.total.read_time += job_times.read_time;
        self.total.search_time += job_times.search_time;
        let job_busy = job_times.read_time + job_times.search_time;
        self.longest_job = self.longest_job.max(job_busy);
    }
}

/// What was found ahead, and the files for any other lookup.
pub(crate) struct LookedUpAhead<'files> {
    pub(crate) found: &'files FoundAhead,
    pub(crate) fallback: &'files SegmentFiles,
    /// Lookups the prefetch did not answer, read on demand (for the measurements).
    pub(crate) read_on_demand: Cell<u64>,
}

impl PageSource for LookedUpAhead<'_> {
    fn deletion_holds(
        &self,
        address: PageAddress,
        outpoint: &OutPoint,
    ) -> Result<bool, ApplyError> {
        if let Some(PageAnswer::IsDeleted(is_deleted)) = self.found.get(&(*outpoint, address)) {
            return Ok(*is_deleted);
        }
        self.read_on_demand.set(self.read_on_demand.get() + 1);
        self.fallback.deletion_holds(address, outpoint)
    }

    fn cold_coin(
        &self,
        address: PageAddress,
        outpoint: &OutPoint,
        table: &ScriptTable,
    ) -> Result<Option<Coin>, ApplyError> {
        if let Some(PageAnswer::Coin(found)) = self.found.get(&(*outpoint, address)) {
            return Ok(found.clone());
        }
        self.read_on_demand.set(self.read_on_demand.get() + 1);
        self.fallback.cold_coin(address, outpoint, table)
    }
}

/// What one job found, and where it spent its time.
pub(crate) type JobResult = Result<(FoundAhead, ReaderTimes), ApplyError>;

/// A message to the block's thread about one block's read-ahead.
enum ReadReport {
    /// A reading thread planned the block. Its jobs may be reported before it.
    Planned(ReportedPlan),
    Job(JobResult),
}

/// The plan a reading thread made for a block.
struct ReportedPlan {
    jobs: usize,
    lookups: usize,
    filter_probes: u64,
    plan_time: Duration,
}

impl ReportedPlan {
    fn record_in(&self, times: &mut ReadAheadTimes) {
        times.lookups = self.lookups;
        times.filter_probes = self.filter_probes;
        times.plan_time = self.plan_time;
    }
}

/// How many bytes of scripts a reading job may keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScriptsKept {
    /// All of them: the block being applied needs every coin.
    All,
    /// [`AHEAD_SCRIPT_BYTES_PER_LOOKUP`] for each lookup of the job, on the average: a coin
    /// past them is left out, and read again at its block's turn. Blocks made to spend
    /// the largest scripts would otherwise fill the memory, many blocks at a time.
    UpToAverage,
}

impl ScriptsKept {
    /// The bytes a job of `lookup_count` lookups may keep.
    fn most_bytes(self, lookup_count: usize) -> usize {
        match self {
            ScriptsKept::All => usize::MAX,
            ScriptsKept::UpToAverage => lookup_count.saturating_mul(AHEAD_SCRIPT_BYTES_PER_LOOKUP),
        }
    }
}

/// Work for the pool.
enum ReaderJob {
    /// Plan a block from the cold index, then queue its reading jobs.
    Plan {
        changes: Arc<BlockChanges>,
        cold: ColdIndex,
        reading: Reading,
    },
    /// Read pages and search them.
    Read {
        lookups: Vec<ColdLookup>,
        reading: Reading,
    },
    /// Plan the coins of a block that waits for its turn, then queue its reading jobs.
    PlanAhead(Arc<AheadReading>),
    /// Read pages for a block that waits for its turn.
    ReadAhead {
        lookups: Vec<ColdLookup>,
        reading: Arc<AheadReading>,
    },
    /// Look coins up in the pages kept in memory.
    LookUpKept(KeptJob),
    /// Take part in the reading of the pages a list of coins needs.
    ReadPages(ReadingPart),
}

impl ReaderJob {
    /// The number of the reading ahead the job is for, if it is for one.
    fn reading_number(&self) -> Option<u64> {
        match self {
            ReaderJob::Plan { .. }
            | ReaderJob::Read { .. }
            | ReaderJob::LookUpKept(_)
            | ReaderJob::ReadPages(_) => None,
            ReaderJob::PlanAhead(reading) | ReaderJob::ReadAhead { reading, .. } => {
                Some(reading.number())
            }
        }
    }
}

/// What the reading jobs of one block share: the files, and where they report.
#[derive(Clone)]
struct Reading {
    files: Arc<SegmentFiles>,
    reply: Sender<ReadReport>,
}

/// Whether a job queued wakes a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Waking {
    OneThread,
    None,
}

/// Which jobs the reading threads take first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Urgency {
    /// The block's thread waits for them.
    Now,
    /// For a block that waits for its turn.
    Ahead,
}

/// The jobs waiting for a reading thread. A block whose thread waits goes before those read
/// ahead: queued behind them, the first block of each batch would wait for the pages of all
/// the others.
#[derive(Default)]
struct ReaderQueue {
    waiting: Mutex<WaitingJobs>,
    has_work: Condvar,
}

#[derive(Default)]
struct WaitingJobs {
    now: VecDeque<ReaderJob>,
    ahead: VecDeque<ReaderJob>,
    /// The last reading ahead a block's thread came to wait for.
    awaited: Option<u64>,
    is_closed: bool,
}

impl WaitingJobs {
    /// Adds `jobs`; how many there were.
    fn extend(&mut self, jobs: Vec<ReaderJob>, urgency: Urgency) -> usize {
        let job_count = jobs.len();
        match urgency {
            Urgency::Now => self.now.extend(jobs),
            Urgency::Ahead => self.ahead.extend(jobs),
        }
        job_count
    }
}

impl ReaderQueue {
    fn push(&self, jobs: Vec<ReaderJob>, urgency: Urgency) {
        let mut waiting = self.lock();
        let job_count = waiting.extend(jobs, urgency);
        drop(waiting);
        self.wake(job_count);
    }

    /// Queues the jobs that read `reading`'s pages: first if its block's turn has come since.
    fn push_reads_of(&self, reading: &AheadReading, jobs: Vec<ReaderJob>) {
        let mut waiting = self.lock();
        let urgency = if waiting.awaited == Some(reading.number()) {
            Urgency::Now
        } else {
            Urgency::Ahead
        };
        let job_count = waiting.extend(jobs, urgency);
        drop(waiting);
        self.wake(job_count);
    }

    /// The turn of the block that waits for the reading `number` has come: its jobs, queued
    /// or to be queued, go before the others'.
    fn put_first(&self, number: u64) {
        let mut waiting = self.lock();
        waiting.awaited = Some(number);
        let (awaited, others): (VecDeque<ReaderJob>, VecDeque<ReaderJob>) =
            std::mem::take(&mut waiting.ahead)
                .into_iter()
                .partition(|job| job.reading_number() == Some(number));
        waiting.ahead = others;
        waiting.now.extend(awaited);
    }

    /// Takes back the last job of the request `number` that no thread has taken.
    fn take_back(&self, number: u64) -> Option<KeptJob> {
        let mut waiting = self.lock();
        let is_of_request =
            |job: &ReaderJob| matches!(job, ReaderJob::LookUpKept(job) if job.request == number);
        let position = waiting.now.iter().rposition(is_of_request)?;
        match waiting.now.remove(position) {
            Some(ReaderJob::LookUpKept(job)) => Some(job),
            _ => None,
        }
    }

    fn wake(&self, job_count: usize) {
        for _ in 0..job_count {
            self.has_work.notify_one();
        }
    }

    /// The next job, once there is one; `None` once the queue is closed.
    fn take(&self) -> Option<(ReaderJob, Urgency)> {
        let mut waiting = self.lock();
        loop {
            if waiting.is_closed {
                return None;
            }
            if let Some(job) = waiting.now.pop_front() {
                return Some((job, Urgency::Now));
            }
            if let Some(job) = waiting.ahead.pop_front() {
                return Some((job, Urgency::Ahead));
            }
            waiting = self
                .has_work
                .wait(waiting)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Closes the queue: the jobs waiting are dropped, and their blocks told so by it.
    fn close(&self) {
        let mut waiting = self.lock();
        waiting.is_closed = true;
        waiting.now.clear();
        waiting.ahead.clear();
        drop(waiting);
        self.has_work.notify_all();
    }

    fn lock(&self) -> MutexGuard<'_, WaitingJobs> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What the block's thread planned itself: the jobs to collect, the lookups and probes.
#[derive(Debug, Clone, Copy)]
struct KnownPlan {
    jobs: usize,
    lookups: usize,
    filter_probes: u64,
}

/// The block's thread's claim on one block's read-ahead.
pub(crate) struct ReadTicket {
    replies: Receiver<ReadReport>,
    /// Known at submission when the block's thread planned; otherwise the reading thread
    /// that plans reports it first.
    known_plan: Option<KnownPlan>,
}

impl ReadTicket {
    /// Waits for every job of the block, and gathers what they found.
    ///
    /// The reports come in any order. The thread that plans a block queues its reading
    /// jobs before it reports the plan, so another thread may finish a job and report it
    /// first: on a loaded machine, the planning thread can wait a long time between the two.
    pub(crate) fn collect(self) -> Result<(FoundAhead, ReadAheadTimes), ApplyError> {
        let mut collected = Collected::starting_from(self.known_plan);
        while !collected.is_complete() {
            let report = self.receive()?;
            collected.take(report)?;
        }
        collected.times.jobs = collected.received_jobs;
        Ok((collected.found, collected.times))
    }

    fn receive(&self) -> Result<ReadReport, ApplyError> {
        self.replies.recv().map_err(|_| reader_vanished())
    }
}

/// What one block's read-ahead has reported so far.
struct Collected {
    /// Known once the block's thread or a reading thread has planned the block.
    expected_jobs: Option<usize>,
    received_jobs: usize,
    found: FoundAhead,
    times: ReadAheadTimes,
}

impl Collected {
    fn starting_from(known_plan: Option<KnownPlan>) -> Collected {
        let mut times = ReadAheadTimes::default();
        let mut expected_jobs = None;
        if let Some(plan) = known_plan {
            times.lookups = plan.lookups;
            times.filter_probes = plan.filter_probes;
            expected_jobs = Some(plan.jobs);
        }
        Collected {
            expected_jobs,
            received_jobs: 0,
            found: FoundAhead::new(),
            times,
        }
    }

    fn is_complete(&self) -> bool {
        self.expected_jobs == Some(self.received_jobs)
    }

    fn take(&mut self, report: ReadReport) -> Result<(), ApplyError> {
        match report {
            ReadReport::Planned(plan) => self.take_plan(&plan),
            ReadReport::Job(job_result) => {
                let (job_found, job_times) = job_result?;
                self.found.extend(job_found);
                self.times.add_job(job_times);
                self.received_jobs += 1;
                Ok(())
            }
        }
    }

    fn take_plan(&mut self, plan: &ReportedPlan) -> Result<(), ApplyError> {
        if self.expected_jobs.is_some() {
            return Err(plan_reported_twice());
        }
        self.expected_jobs = Some(plan.jobs);
        plan.record_in(&mut self.times);
        Ok(())
    }
}

pub(crate) fn reader_vanished() -> ApplyError {
    ApplyError::Storage {
        description: "a page reading thread stopped".to_string(),
    }
}

/// A block has one plan: a second one means the reading threads lost track of their
/// blocks, and nothing they read for it can be trusted.
fn plan_reported_twice() -> ApplyError {
    ApplyError::Storage {
        description: "a page reading thread reported a second plan for one block".to_string(),
    }
}

/// The reading threads, started once.
pub(crate) struct ReaderPool {
    queue: Arc<ReaderQueue>,
    threads: Vec<JoinHandle<()>>,
    thread_count: usize,
    /// The number of the next reading ahead.
    next_reading: AtomicU64,
}

impl ReaderPool {
    /// Starts `thread_count` reading threads (at least one).
    pub(crate) fn start(thread_count: usize) -> Result<ReaderPool, std::io::Error> {
        let queue = Arc::new(ReaderQueue::default());
        let thread_count = thread_count.max(1);
        let mut threads = Vec::with_capacity(thread_count);
        for _ in 0..thread_count {
            let own_queue = Arc::clone(&queue);
            let thread = std::thread::Builder::new()
                .name("utxo-reader".to_string())
                .spawn(move || run_reader(&own_queue, thread_count))?;
            threads.push(thread);
        }
        Ok(ReaderPool {
            queue,
            threads,
            thread_count,
            next_reading: AtomicU64::new(0),
        })
    }

    /// How many threads read.
    pub(crate) fn thread_count(&self) -> usize {
        self.thread_count
    }

    /// A number no other request goes by.
    pub(crate) fn next_request_number(&self) -> u64 {
        self.next_reading.fetch_add(1, Ordering::Relaxed)
    }

    /// Queues `parts` of a reading that a thread waits for, each for one thread.
    pub(crate) fn queue_reading_parts(&self, parts: Vec<ReadingPart>) {
        let jobs = parts.into_iter().map(ReaderJob::ReadPages).collect();
        self.queue.push(jobs, Urgency::Now);
    }

    /// Queues `job`; a thread already awake may take it even if none is woken for it.
    pub(crate) fn queue_kept_job(&self, job: KeptJob, waking: Waking) {
        self.queue.lock().now.push_back(ReaderJob::LookUpKept(job));
        if waking == Waking::OneThread {
            self.queue.wake(1);
        }
    }

    /// Takes back the last job of the request `number` that no thread has taken.
    pub(crate) fn take_back(&self, number: u64) -> Option<KeptJob> {
        self.queue.take_back(number)
    }

    /// Reads `planned` (sorted by page) on the pool, the block's thread waiting.
    pub(crate) fn read(&self, planned: &PlannedLookups, files: &Arc<SegmentFiles>) -> ReadTicket {
        let (reply, replies) = mpsc::channel();
        let reading = Reading {
            files: Arc::clone(files),
            reply,
        };
        let jobs = read_jobs(&planned.lookups, self.thread_count, |lookups| {
            ReaderJob::Read {
                lookups,
                reading: reading.clone(),
            }
        });
        let known_plan = KnownPlan {
            jobs: jobs.len(),
            lookups: planned.lookups.len(),
            filter_probes: planned.filter_probes,
        };
        self.queue.push(jobs, Urgency::Now);
        ReadTicket {
            replies,
            known_plan: Some(known_plan),
        }
    }

    /// Plans `changes` from `cold` and reads its pages, all on the pool.
    pub(crate) fn prefetch(
        &self,
        changes: Arc<BlockChanges>,
        cold: ColdIndex,
        files: Arc<SegmentFiles>,
    ) -> ReadTicket {
        let (reply, replies) = mpsc::channel();
        let plan = ReaderJob::Plan {
            changes,
            cold,
            reading: Reading { files, reply },
        };
        self.queue.push(vec![plan], Urgency::Ahead);
        ReadTicket {
            replies,
            known_plan: None,
        }
    }

    /// Finds the coins at `outpoints` in `cold`, all on the pool, once the blocks before
    /// theirs are served.
    pub(crate) fn read_ahead(
        &self,
        outpoints: Vec<OutPoint>,
        cold: &ColdIndex,
        files: &Arc<SegmentFiles>,
    ) -> CoinsAhead {
        let (reply, answer) = mpsc::channel();
        let number = self.next_request_number();
        let wanted = WantedCoins { number, outpoints };
        let reading = AheadReading::new(wanted, cold.clone(), Arc::clone(files), reply);
        let plan = ReaderJob::PlanAhead(Arc::new(reading));
        self.queue.push(vec![plan], Urgency::Ahead);
        CoinsAhead::new(number, answer, cold.clone())
    }

    /// The coins `ahead` found, its reads put first if they are not all back: its block's
    /// turn has come.
    pub(crate) fn collect(&self, ahead: CoinsAhead) -> Result<ReadCoins, ApplyError> {
        if let Some(found) = ahead.found_already() {
            return found;
        }
        self.queue.put_first(ahead.number());
        ahead.collect()
    }
}

impl Drop for ReaderPool {
    /// Closes the queue and waits for the threads: none reads a file after the engine.
    fn drop(&mut self) {
        self.queue.close();
        for thread in self.threads.drain(..) {
            // A panicked reader has reported nothing; its block reported the error.
            let _panicked = thread.join().is_err();
        }
    }
}

/// Splits sorted lookups into jobs at page boundaries, each made by `job_of`.
fn read_jobs(
    lookups: &[ColdLookup],
    thread_count: usize,
    job_of: impl Fn(Vec<ColdLookup>) -> ReaderJob,
) -> Vec<ReaderJob> {
    let job_count = (lookups.len() / MIN_LOOKUPS_PER_JOB).clamp(1, thread_count);
    let job_size = lookups.len().div_ceil(job_count).max(1);
    let mut jobs = Vec::with_capacity(job_count);
    let mut rest = lookups;
    while !rest.is_empty() {
        let split = page_boundary_at_or_after(rest, job_size);
        let (job_lookups, after) = rest.split_at(split);
        jobs.push(job_of(job_lookups.to_vec()));
        rest = after;
    }
    jobs
}

/// The first position at or after `wanted` where the page changes, or the end: a page is
/// read by one job only.
fn page_boundary_at_or_after(lookups: &[ColdLookup], wanted: usize) -> usize {
    let mut position = wanted.min(lookups.len());
    while let (Some(before), Some(current)) =
        (lookups.get(position.wrapping_sub(1)), lookups.get(position))
    {
        if before.address != current.address {
            break;
        }
        position += 1;
    }
    position
}

fn run_reader(queue: &ReaderQueue, thread_count: usize) {
    while let Some((job, urgency)) = queue.take() {
        match job {
            ReaderJob::Plan {
                changes,
                cold,
                reading,
            } => {
                let planned = plan_timed(&changes, &cold);
                let jobs = read_jobs(&planned.lookups.lookups, thread_count, |lookups| {
                    ReaderJob::Read {
                        lookups,
                        reading: reading.clone(),
                    }
                });
                let report = ReadReport::Planned(ReportedPlan {
                    jobs: jobs.len(),
                    lookups: planned.lookup_count,
                    filter_probes: planned.lookups.filter_probes,
                    plan_time: planned.plan_time,
                });
                queue.push(jobs, urgency);
                // A block's thread that stopped waiting drops its ticket: nothing to tell.
                let _ticket_dropped = reading.reply.send(report).is_err();
            }
            ReaderJob::Read { lookups, reading } => {
                let job_result = look_up(&reading.files, &lookups, ScriptsKept::All);
                // A block's thread that stopped waiting drops its ticket: nothing to tell.
                let _ticket_dropped = reading.reply.send(ReadReport::Job(job_result)).is_err();
            }
            ReaderJob::PlanAhead(reading) => {
                let planned = reading.plan();
                let jobs = read_jobs(&planned.lookups, thread_count, |lookups| {
                    ReaderJob::ReadAhead {
                        lookups,
                        reading: Arc::clone(&reading),
                    }
                });
                reading.expect_jobs(jobs.len());
                queue.push_reads_of(&reading, jobs);
            }
            ReaderJob::ReadAhead { lookups, reading } => reading.read(&lookups),
            ReaderJob::LookUpKept(job) => job.run(),
            ReaderJob::ReadPages(part) => part.run(),
        }
    }
}

/// A plan made on a reading thread, and its cost.
struct TimedPlan {
    lookups: PlannedLookups,
    lookup_count: usize,
    plan_time: Duration,
}

fn plan_timed(changes: &BlockChanges, cold: &ColdIndex) -> TimedPlan {
    let plan_start = Instant::now();
    let lookups = cold.plan_lookups(changes);
    TimedPlan {
        lookup_count: lookups.lookups.len(),
        lookups,
        plan_time: plan_start.elapsed(),
    }
}

/// Reads each page of `lookups` once, and searches every coin wanted in it; the coins past
/// what `scripts_kept` allows are left out.
pub(crate) fn look_up(
    files: &SegmentFiles,
    lookups: &[ColdLookup],
    scripts_kept: ScriptsKept,
) -> JobResult {
    let mut answers = JobAnswers {
        found: FoundAhead::with_capacity(lookups.len()),
        script_bytes_left: scripts_kept.most_bytes(lookups.len()),
    };
    let mut times = ReaderTimes::default();
    let mut record = Vec::new();
    for page_lookups in lookups.chunk_by(|first, second| first.address == second.address) {
        let Some(first) = page_lookups.first() else {
            continue;
        };
        let read_start = Instant::now();
        let search_time = match first.page_kind {
            PageKind::Coins => {
                let table = files.table_of(first.address.segment)?;
                let search = |content: &[u8]| answers.add_coins(content, table, page_lookups);
                files.search_page(first.address, ContentKind::CoinPage, &mut record, search)??
            }
            PageKind::Deletions => {
                let search = |page: &[u8]| answers.add_deletions(page, page_lookups);
                files.search_page(
                    first.address,
                    ContentKind::DeletionPage,
                    &mut record,
                    search,
                )?
            }
        };
        times.search_time += search_time;
        times.read_time += read_start.elapsed().saturating_sub(search_time);
    }
    Ok((answers.found, times))
}

/// What a job has found, and the bytes of scripts it may still keep.
struct JobAnswers {
    found: FoundAhead,
    script_bytes_left: usize,
}

impl JobAnswers {
    /// The coins of a page; how long the search took.
    fn add_coins(
        &mut self,
        content: &[u8],
        table: &ScriptTable,
        page_lookups: &[ColdLookup],
    ) -> Result<Duration, ApplyError> {
        let search_start = Instant::now();
        for lookup in page_lookups {
            let coin = find_coin_in_page_with_table(content, table, &lookup.outpoint)
                .map_err(|error| damaged_page(lookup.address, error))?;
            let script_bytes = coin.as_ref().map_or(0, |coin| coin.script_pubkey.len());
            let Some(bytes_left) = self.script_bytes_left.checked_sub(script_bytes) else {
                continue;
            };
            self.script_bytes_left = bytes_left;
            let place = (lookup.outpoint, lookup.address);
            self.found.insert(place, PageAnswer::Coin(coin));
        }
        Ok(search_start.elapsed())
    }

    /// Whether each coin is on a page of deletions; how long the search took.
    fn add_deletions(&mut self, page: &[u8], page_lookups: &[ColdLookup]) -> Duration {
        let search_start = Instant::now();
        for lookup in page_lookups {
            let is_deleted = page_holds(page, &lookup.outpoint);
            let place = (lookup.outpoint, lookup.address);
            self.found.insert(place, PageAnswer::IsDeleted(is_deleted));
        }
        search_start.elapsed()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc::{self, Sender};
    use std::time::Duration;

    use super::{
        AheadReading, ColdIndex, FoundAhead, KnownPlan, PageAnswer, ReadAheadTimes, ReadReport,
        ReadTicket, ReaderJob, ReaderPool, ReaderQueue, ReaderTimes, Reading, ReportedPlan,
        ScriptTable, SegmentFiles, Urgency, WantedCoins, page_boundary_at_or_after,
        plan_reported_twice, read_jobs, reader_vanished,
    };
    use crate::contract::{ApplyError, Coin, OutPoint};
    use crate::engine::cold::{ColdLookup, PageKind};
    use crate::engine::hashed_key::KeyHasher;
    use crate::engine::segment_format::{PageAddress, SegmentNumber};

    /// The size of each test page record.
    const TEST_PAGE_SIZE_BYTES: u32 = 512;
    /// What each test plan reports, distinct values so that a figure recorded in the
    /// wrong place shows.
    const LOOKUPS_PER_TEST_JOB: usize = 3;
    const TEST_FILTER_PROBES: u64 = 7;
    const TEST_PLAN_TIME: Duration = Duration::from_micros(11);

    /// A job that reads nothing, for a block that waits or not.
    fn empty_job() -> ReaderJob {
        ReaderJob::Read {
            lookups: Vec::new(),
            reading: Reading {
                files: Arc::new(SegmentFiles::default()),
                reply: mpsc::channel().0,
            },
        }
    }

    /// The pages the block's thread waits for go before those read ahead, queued earlier.
    #[test]
    fn passing_the_block_being_applied_goes_before_the_blocks_that_wait() {
        let queue = ReaderQueue::default();

        queue.push(vec![empty_job(), empty_job()], Urgency::Ahead);
        queue.push(vec![empty_job()], Urgency::Now);
        let mut taken = Vec::new();
        for _ in 0..3 {
            taken.push(queue.take().unwrap().1);
        }

        assert_eq!(taken, [Urgency::Now, Urgency::Ahead, Urgency::Ahead]);
    }

    /// A reading ahead named `number`, whose answer nobody waits for.
    fn reading_ahead(number: u64) -> Arc<AheadReading> {
        let wanted = WantedCoins {
            number,
            outpoints: Vec::new(),
        };
        let cold = ColdIndex {
            segments: Vec::new(),
            runs: Vec::new(),
            current_table: Arc::new(ScriptTable::default()),
            current_table_number: 0,
            key_hasher: KeyHasher::default(),
        };
        let files = Arc::new(SegmentFiles::default());
        Arc::new(AheadReading::new(wanted, cold, files, mpsc::channel().0))
    }

    /// The block announced last, whose turn has come: what it still has to read goes before
    /// the pages of the blocks announced before it, queued already or planned afterwards.
    #[test]
    fn derived_the_block_whose_turn_has_come_reads_before_those_announced_before_it() {
        let queue = ReaderQueue::default();
        let (others, awaited) = (reading_ahead(1), reading_ahead(2));
        let page_job = |reading: &Arc<AheadReading>| ReaderJob::ReadAhead {
            lookups: Vec::new(),
            reading: Arc::clone(reading),
        };
        queue.push(
            vec![page_job(&others), page_job(&others), page_job(&awaited)],
            Urgency::Ahead,
        );

        queue.put_first(2);
        queue.push_reads_of(&others, vec![page_job(&others)]);
        queue.push_reads_of(&awaited, vec![page_job(&awaited)]);
        let mut order = Vec::new();
        for _ in 0..5 {
            order.push(queue.take().unwrap().0.reading_number().unwrap());
        }

        assert_eq!(order, [2, 2, 1, 1, 1]);
    }

    /// A closed queue gives no job any more, those waiting included: the threads end.
    #[test]
    fn breaking_a_closed_queue_drops_the_jobs_that_wait() {
        let queue = ReaderQueue::default();
        queue.push(vec![empty_job()], Urgency::Ahead);

        queue.close();

        assert!(queue.take().is_none());
    }

    /// What one job found: one coin, alone on its page.
    fn job_finding(coin_number: u8) -> ReadReport {
        let outpoint = OutPoint {
            txid: [coin_number; 32],
            output_index: 0,
        };
        let address = PageAddress {
            segment: SegmentNumber(1),
            offset_bytes: u64::from(coin_number) * u64::from(TEST_PAGE_SIZE_BYTES),
            size_bytes: TEST_PAGE_SIZE_BYTES,
        };
        let coin = Coin {
            height: 1,
            is_coinbase: false,
            amount_sats: 1_000,
            script_pubkey: vec![0x51].into(),
        };
        let mut found = FoundAhead::new();
        found.insert((outpoint, address), PageAnswer::Coin(Some(coin)));
        ReadReport::Job(Ok((found, ReaderTimes::default())))
    }

    fn plan_of(jobs: usize) -> ReadReport {
        ReadReport::Planned(ReportedPlan {
            jobs,
            lookups: jobs * LOOKUPS_PER_TEST_JOB,
            filter_probes: TEST_FILTER_PROBES,
            plan_time: TEST_PLAN_TIME,
        })
    }

    /// A ticket for a prefetched block, whose plan a reading thread reports, and the
    /// sender the reading threads hold.
    fn prefetch_ticket() -> (ReadTicket, Sender<ReadReport>) {
        let (reply, replies) = mpsc::channel();
        let ticket = ReadTicket {
            replies,
            known_plan: None,
        };
        (ticket, reply)
    }

    /// Sends `reports` in this order, then lets the channel close, as the reading threads
    /// do once they hold no job of the block.
    fn collect_after(reports: Vec<ReadReport>) -> Result<(FoundAhead, ReadAheadTimes), ApplyError> {
        let (ticket, reply) = prefetch_ticket();
        for report in reports {
            reply.send(report).unwrap();
        }
        drop(reply);
        ticket.collect()
    }

    fn found_coins(reports: Vec<ReadReport>) -> FoundAhead {
        let (found, _times) = collect_after(reports).unwrap();
        found
    }

    #[test]
    fn passing_a_plan_reported_before_its_jobs_collects_every_job() {
        let (found, times) =
            collect_after(vec![plan_of(2), job_finding(1), job_finding(2)]).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(times.jobs, 2);
    }

    #[test]
    fn breaking_a_second_plan_for_one_block_is_refused() {
        let collected = collect_after(vec![plan_of(1), plan_of(1), job_finding(1)]);
        assert_eq!(collected.err(), Some(plan_reported_twice()));
    }

    #[test]
    fn breaking_reports_that_end_before_the_planned_jobs_are_a_stopped_reader() {
        let collected = collect_after(vec![plan_of(2), job_finding(1)]);
        assert_eq!(collected.err(), Some(reader_vanished()));
    }

    #[test]
    fn neutral_the_order_of_the_reports_does_not_change_what_is_collected() {
        let plan_first = found_coins(vec![plan_of(2), job_finding(1), job_finding(2)]);
        let plan_between = found_coins(vec![job_finding(1), plan_of(2), job_finding(2)]);
        let plan_last = found_coins(vec![job_finding(1), job_finding(2), plan_of(2)]);
        assert_eq!(plan_between, plan_first);
        assert_eq!(plan_last, plan_first);
    }

    #[test]
    fn inverse_a_block_planned_by_the_block_thread_collects_its_known_jobs_without_a_report() {
        let (reply, replies) = mpsc::channel();
        let ticket = ReadTicket {
            replies,
            known_plan: Some(KnownPlan {
                jobs: 2,
                lookups: 2,
                filter_probes: 0,
            }),
        };
        reply.send(job_finding(1)).unwrap();
        reply.send(job_finding(2)).unwrap();
        let (found, times) = ticket.collect().unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(times.jobs, 2);
        drop(reply);
    }

    /// On a loaded machine, the planning thread queues the jobs, another thread reads one and
    /// reports it, and only then does the plan arrive.
    #[test]
    fn derived_a_job_reported_before_its_plan_is_still_collected() {
        let (found, times) =
            collect_after(vec![job_finding(1), plan_of(2), job_finding(2)]).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(times.jobs, 2);
        assert_eq!(times.lookups, 2 * LOOKUPS_PER_TEST_JOB);
        assert_eq!(times.filter_probes, TEST_FILTER_PROBES);
        assert_eq!(times.plan_time, TEST_PLAN_TIME);
    }

    /// One lookup in the page of each of these numbers.
    fn lookups_in(pages: &[u8]) -> Vec<ColdLookup> {
        let lookup_in = |(position, page): (u32, &u8)| ColdLookup {
            address: PageAddress {
                segment: SegmentNumber(1),
                offset_bytes: u64::from(*page) * u64::from(TEST_PAGE_SIZE_BYTES),
                size_bytes: TEST_PAGE_SIZE_BYTES,
            },
            outpoint: OutPoint {
                txid: [*page; 32],
                output_index: position,
            },
            page_kind: PageKind::Coins,
        };
        (0..).zip(pages).map(lookup_in).collect()
    }

    #[test]
    fn passing_a_job_ends_where_the_page_changes() {
        let lookups = lookups_in(&[1, 1, 1, 2, 2, 3]);
        let boundaries =
            [1, 3, 4, 5, 6, 9].map(|wanted| page_boundary_at_or_after(&lookups, wanted));
        assert_eq!(boundaries, [3, 3, 5, 5, 6, 6]);
    }

    /// As many jobs as there are threads when there is enough to read, one when there is little; and each
    /// page is in one job only.
    #[test]
    fn derived_the_lookups_are_shared_between_the_threads() {
        const THREAD_COUNT: usize = 4;
        let sizes_of = |lookup_count: usize| {
            let pages: Vec<u8> = (0..=u8::MAX).cycle().take(lookup_count).collect();
            let sizes = std::cell::RefCell::new(Vec::new());
            read_jobs(&lookups_in(&pages), THREAD_COUNT, |lookups| {
                sizes.borrow_mut().push(lookups.len());
                empty_job()
            });
            sizes.into_inner()
        };
        let least = super::MIN_LOOKUPS_PER_JOB;
        assert_eq!(sizes_of(least), [least]);
        assert_eq!(sizes_of(2 * least), [least; 2]);
        assert_eq!(sizes_of(40 * least), [10 * least; THREAD_COUNT]);
    }

    /// Each request has a number of its own: the jobs of one are never taken back by another.
    #[test]
    fn derived_no_two_requests_have_the_same_number() {
        let pool = ReaderPool::start(1).unwrap();
        let numbers = [(); 3].map(|()| pool.next_request_number());
        assert_eq!(numbers, [0, 1, 2]);
    }

    /// Once the pool is gone its threads are too: none reads a file that the store has closed.
    #[test]
    fn inverse_a_pool_dropped_has_no_thread_left() {
        let pool = ReaderPool::start(3).unwrap();
        let queue = Arc::clone(&pool.queue);
        drop(pool);
        assert_eq!(Arc::strong_count(&queue), 1);
    }

    /// The longest job is what a block waited for; the sums are what the threads did.
    #[test]
    fn derived_the_times_of_the_jobs_are_added_and_the_longest_kept() {
        let of_micros = |read, search| ReaderTimes {
            read_time: Duration::from_micros(read),
            search_time: Duration::from_micros(search),
        };
        let mut times = ReadAheadTimes::default();
        for job in [of_micros(10, 1), of_micros(20, 2), of_micros(5, 3)] {
            times.add_job(job);
        }
        assert_eq!(times.total.read_time, Duration::from_micros(35));
        assert_eq!(times.total.search_time, Duration::from_micros(6));
        assert_eq!(times.longest_job, Duration::from_micros(22));
    }
}
