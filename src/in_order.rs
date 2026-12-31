// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Work shared between threads, its results taken one after the other in the order of the work.
//! Reading a set, decoding its coins and laying out its pages can be done anywhere; hashing them,
//! or naming the segments, follows one order.

use std::collections::BTreeMap;
use std::io;
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::panic::resume_unwind;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

/// The results made ahead of the one the caller takes, for each thread: what bounds the memory.
const RESULTS_AHEAD_PER_THREAD: usize = 2;

/// Makes something of each job on `thread_count` threads, and gives it to `take`, on the calling
/// thread, in the order `next_job` gave the jobs. The threads call `next_job` in turn, until it
/// gives none; `take` may end the work before.
///
/// # Errors
///
/// The first failure of `make`, in the order of the jobs: what came before it was taken.
pub fn make_in_order<Job, Made: Send, Failure: Send>(
    thread_count: NonZeroUsize,
    next_job: &mut (dyn FnMut() -> Option<Job> + Send),
    make: &(dyn Fn(Job) -> Result<Made, Failure> + Sync),
    take: &mut dyn FnMut(Made) -> ControlFlow<()>,
) -> Result<ControlFlow<()>, Failure> {
    make_on_threads(thread_count.get(), next_job, make, take)
}

/// Starts `wanted` threads, or as many as the system gives: the calling thread does the work of those
/// missing, all of it when there is none. `Scope::spawn` panics instead, and a node short of threads
/// would stop.
pub fn start_up_to<Handle>(
    wanted: usize,
    mut start: impl FnMut() -> io::Result<Handle>,
) -> Vec<Handle> {
    let mut started = Vec::with_capacity(wanted);
    for _ in 0..wanted {
        let Ok(handle) = start() else {
            break;
        };
        started.push(handle);
    }
    started
}

/// The threads worth starting for `job_count` jobs: one for each, no more than there are processors, and
/// none for a single job, which the calling thread does as fast.
pub(crate) fn threads_worth(job_count: usize) -> usize {
    if job_count <= 1 {
        return 0;
    }
    let processors = thread::available_parallelism().map_or(1, NonZeroUsize::get);
    job_count.min(processors)
}

/// [`make_in_order`] on `thread_count` threads, or on the calling one when there is none.
///
/// # Errors
///
/// Those of [`make_in_order`].
pub(crate) fn make_on_threads<Job, Made: Send, Failure: Send>(
    thread_count: usize,
    next_job: &mut (dyn FnMut() -> Option<Job> + Send),
    make: &(dyn Fn(Job) -> Result<Made, Failure> + Sync),
    take: &mut dyn FnMut(Made) -> ControlFlow<()>,
) -> Result<ControlFlow<()>, Failure> {
    let work = OrderedWork {
        jobs: Mutex::new(JobSource {
            next_job,
            next_position: 0,
        }),
        ahead_limit: thread_count.saturating_mul(RESULTS_AHEAD_PER_THREAD),
        progress: Mutex::new(Progress {
            next_to_take: 0,
            job_count: None,
            made: BTreeMap::new(),
            is_over: false,
        }),
        changed: Condvar::new(),
    };
    thread::scope(|scope| {
        let _end_with_the_caller = EndsTheWork(&work);
        let make_every_job = || {
            let _end_on_panic = EndsTheWorkOnPanic(&work);
            while let Some((position, job)) = work.next_job() {
                work.give(position, make(job));
            }
        };
        let threads = start_up_to(thread_count, || {
            thread::Builder::new().spawn_scoped(scope, make_every_job)
        });
        if threads.is_empty() {
            return work.make_here(make, take);
        }
        while let Some(made) = work.take_next() {
            if take(made?).is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    })
}

/// Does `beside` on a thread of its own while the calling one does `here`, or one after the other when the
/// system gives no thread.
pub(crate) fn at_the_same_time<Beside: Send, Here>(
    beside: &(dyn Fn() -> Beside + Sync),
    here: impl FnOnce() -> Here,
) -> (Beside, Here) {
    thread::scope(|scope| {
        let Ok(started) = thread::Builder::new().spawn_scoped(scope, beside) else {
            return (beside(), here());
        };
        let done_here = here();
        match started.join() {
            Ok(done_beside) => (done_beside, done_here),
            Err(panic) => resume_unwind(panic),
        }
    })
}

/// The jobs, their results, and which one comes next.
struct OrderedWork<'jobs, Job, Made> {
    jobs: Mutex<JobSource<'jobs, Job>>,
    ahead_limit: usize,
    progress: Mutex<Progress<Made>>,
    changed: Condvar,
}

struct JobSource<'jobs, Job> {
    next_job: &'jobs mut (dyn FnMut() -> Option<Job> + Send),
    next_position: usize,
}

struct Progress<Made> {
    next_to_take: usize,
    /// Known once the last job was given.
    job_count: Option<usize>,
    made: BTreeMap<usize, Made>,
    is_over: bool,
}

fn lock<Guarded>(mutex: &Mutex<Guarded>) -> MutexGuard<'_, Guarded> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<Job, Made> OrderedWork<'_, Job, Made> {
    /// The next job, once it is near enough to the result taken next; `None` after the last, or
    /// once the work is over.
    fn next_job(&self) -> Option<(usize, Job)> {
        let mut jobs = lock(&self.jobs);
        let position = jobs.next_position;
        if !self.wait_for_room(position) {
            return None;
        }
        let Some(job) = (jobs.next_job)() else {
            lock(&self.progress).job_count = Some(position);
            self.changed.notify_all();
            return None;
        };
        jobs.next_position = position.saturating_add(1);
        Some((position, job))
    }

    /// Waits until the result at `position` may be made; `false` when there is no more to make.
    fn wait_for_room(&self, position: usize) -> bool {
        let mut progress = lock(&self.progress);
        while !progress.is_over && progress.job_count.is_none() {
            if position < progress.next_to_take.saturating_add(self.ahead_limit) {
                return true;
            }
            progress = self.wait(progress);
        }
        false
    }

    fn wait<'guard>(
        &self,
        progress: MutexGuard<'guard, Progress<Made>>,
    ) -> MutexGuard<'guard, Progress<Made>> {
        self.changed
            .wait(progress)
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn give(&self, position: usize, made: Made) {
        lock(&self.progress).made.insert(position, made);
        self.changed.notify_all();
    }

    /// The result after the last one taken, once it is made; `None` after the last, or when a
    /// thread panicked: the scope then panics in turn.
    fn take_next(&self) -> Option<Made> {
        let mut progress = lock(&self.progress);
        loop {
            let position = progress.next_to_take;
            if let Some(made) = progress.made.remove(&position) {
                progress.next_to_take = position.saturating_add(1);
                drop(progress);
                self.changed.notify_all();
                return Some(made);
            }
            if progress.is_over || progress.job_count == Some(position) {
                return None;
            }
            progress = self.wait(progress);
        }
    }

    fn end(&self) {
        lock(&self.progress).is_over = true;
        self.changed.notify_all();
    }
}

impl<Job, Made, Failure> OrderedWork<'_, Job, Result<Made, Failure>> {
    /// Makes and takes every result on the calling thread, one after the other.
    fn make_here(
        &self,
        make: &dyn Fn(Job) -> Result<Made, Failure>,
        take: &mut dyn FnMut(Made) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Failure> {
        let mut jobs = lock(&self.jobs);
        while let Some(job) = (jobs.next_job)() {
            if take(make(job)?).is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

/// Ends the work when the calling thread leaves it, however it does: the others wait for it.
struct EndsTheWork<'work, 'jobs, Job, Made>(&'work OrderedWork<'jobs, Job, Made>);

impl<Job, Made> Drop for EndsTheWork<'_, '_, Job, Made> {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// Ends the work when a thread panics: the caller would wait for its result for ever.
struct EndsTheWorkOnPanic<'work, 'jobs, Job, Made>(&'work OrderedWork<'jobs, Job, Made>);

impl<Job, Made> Drop for EndsTheWorkOnPanic<'_, '_, Job, Made> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.end();
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::panic,
        reason = "tests: a failure is the test failure, and one of them needs a thread that panics"
    )]

    use std::num::NonZeroUsize;
    use std::ops::ControlFlow;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::{
        RESULTS_AHEAD_PER_THREAD, at_the_same_time, make_in_order, make_on_threads, threads_worth,
    };

    const JOB_COUNT: u64 = 200;
    const THREADS: NonZeroUsize = NonZeroUsize::new(4).unwrap();

    /// Doubles the numbers below `JOB_COUNT`, the first of each four being the slowest.
    fn doubled(thread_count: NonZeroUsize) -> Vec<u64> {
        doubled_on(thread_count.get())
    }

    fn doubled_on(thread_count: usize) -> Vec<u64> {
        let mut numbers = 0..JOB_COUNT;
        let mut taken = Vec::new();
        let done: Result<_, ()> = make_on_threads(
            thread_count,
            &mut || numbers.next(),
            &|number| {
                if number % 4 == 0 {
                    std::thread::sleep(Duration::from_micros(200));
                }
                Ok(number * 2)
            },
            &mut |made| {
                taken.push(made);
                ControlFlow::Continue(())
            },
        );
        assert_eq!(done, Ok(ControlFlow::Continue(())));
        taken
    }

    #[test]
    fn passing_the_results_come_in_the_order_of_the_jobs() {
        let expected: Vec<u64> = (0..JOB_COUNT).map(|number| number * 2).collect();
        assert_eq!(doubled(THREADS), expected);
    }

    #[test]
    fn neutral_one_thread_gives_the_same_results() {
        assert_eq!(doubled(NonZeroUsize::MIN), doubled(THREADS));
    }

    /// The system gives no thread: the work is done all the same.
    #[test]
    fn breaking_threads_refused_leave_the_work_to_the_caller() {
        assert_eq!(doubled_on(0), doubled(THREADS));
    }

    #[test]
    fn breaking_the_first_failure_ends_the_work_after_what_came_before() {
        let mut numbers = 0..JOB_COUNT;
        let mut taken = Vec::new();
        let done = make_in_order(
            THREADS,
            &mut || numbers.next(),
            &|number| {
                if number >= 10 {
                    Err(number)
                } else {
                    Ok(number)
                }
            },
            &mut |made| {
                taken.push(made);
                ControlFlow::Continue(())
            },
        );
        assert_eq!(done, Err(10));
        assert_eq!(taken, (0..10).collect::<Vec<u64>>());
    }

    #[test]
    #[should_panic(expected = "a scoped thread panicked")]
    fn breaking_a_thread_that_panics_does_not_leave_the_caller_waiting() {
        let mut numbers = 0..JOB_COUNT;
        let _done: Result<_, ()> = make_in_order(
            THREADS,
            &mut || numbers.next(),
            &|number| {
                assert!(number != 7, "the seventh job fails");
                Ok(number)
            },
            &mut |_made| ControlFlow::Continue(()),
        );
    }

    #[test]
    fn inverse_a_caller_that_has_enough_ends_the_work() {
        let started = AtomicUsize::new(0);
        let mut jobs = 0..JOB_COUNT;
        let done: Result<_, ()> = make_in_order(
            THREADS,
            &mut || jobs.next(),
            &|number| {
                started.fetch_add(1, Ordering::Relaxed);
                Ok(number)
            },
            &mut |_made| ControlFlow::Break(()),
        );
        assert_eq!(done, Ok(ControlFlow::Break(())));
        let most_started = THREADS.get() * RESULTS_AHEAD_PER_THREAD + 1;
        assert!(started.into_inner() <= most_started);
    }

    #[test]
    fn passing_two_works_are_both_done_whatever_ends_first() {
        for (beside_ms, here_ms) in [(0, 2), (2, 0)] {
            let work = |pause_ms, made| {
                std::thread::sleep(Duration::from_millis(pause_ms));
                made
            };
            let done = at_the_same_time(&|| work(beside_ms, "beside"), || work(here_ms, "here"));
            assert_eq!(done, ("beside", "here"));
        }
    }

    #[test]
    #[should_panic(expected = "beside")]
    fn breaking_a_work_that_panics_beside_is_not_passed_over() {
        let fails = || -> u8 { panic!("beside") };
        at_the_same_time(&fails, || ());
    }

    /// A single job is not worth a thread.
    #[test]
    fn derived_the_threads_are_no_more_than_the_jobs_nor_the_processors() {
        assert_eq!([0, 1].map(threads_worth), [0, 0]);
        let processors = std::thread::available_parallelism().unwrap().get();
        assert_eq!(threads_worth(2), processors.min(2));
        assert_eq!(threads_worth(usize::MAX), processors);
    }

    /// While the caller takes nothing, the threads stop at the limit: the results never pile up.
    #[test]
    fn derived_the_threads_wait_for_a_slow_caller() {
        let started = AtomicUsize::new(0);
        let mut jobs = 0..JOB_COUNT;
        let mut taken = 0;
        let mut most_ahead = 0;
        let done: Result<_, ()> = make_in_order(
            THREADS,
            &mut || jobs.next(),
            &|number| {
                started.fetch_add(1, Ordering::Relaxed);
                Ok(number)
            },
            &mut |_made| {
                taken += 1;
                std::thread::sleep(Duration::from_micros(200));
                most_ahead = most_ahead.max(started.load(Ordering::Relaxed) - taken);
                ControlFlow::Continue(())
            },
        );
        assert!(done.is_ok());
        assert!(most_ahead <= THREADS.get() * RESULTS_AHEAD_PER_THREAD);
    }
}
