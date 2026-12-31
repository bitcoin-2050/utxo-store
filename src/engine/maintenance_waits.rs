// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! How long the thread that applies the blocks waited for the maintenance thread, and why.

use std::time::Duration;

/// What the thread that applies the blocks waits for, when it waits for the maintenance thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaintenanceWait {
    RunUnderWay,
    TooManyRuns,
    TooLargeRuns,
    EveryJob,
}

/// The time the thread that applies the blocks waited for the maintenance thread since the store was
/// opened, by what it waited for. The waits never overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MaintenanceWaits {
    /// For the run of the write before, still being written.
    pub run_under_way: Duration,
    /// For merges, too many runs being on the disk to add one.
    pub too_many_runs: Duration,
    /// For a round, the runs being too large, against the segments, to add one.
    pub too_large_runs: Duration,
    /// For every job due, asked by [`PageStore::wait_for_maintenance`](crate::PageStore::wait_for_maintenance)
    /// or by a table rebuild.
    pub every_job: Duration,
}

impl MaintenanceWaits {
    /// Every wait.
    #[must_use]
    pub fn total(&self) -> Duration {
        self.run_under_way
            .saturating_add(self.too_many_runs)
            .saturating_add(self.too_large_runs)
            .saturating_add(self.every_job)
    }

    /// What was waited since `earlier`, a reading of the same store.
    #[must_use]
    pub fn since(&self, earlier: &MaintenanceWaits) -> MaintenanceWaits {
        MaintenanceWaits {
            run_under_way: self.run_under_way.saturating_sub(earlier.run_under_way),
            too_many_runs: self.too_many_runs.saturating_sub(earlier.too_many_runs),
            too_large_runs: self.too_large_runs.saturating_sub(earlier.too_large_runs),
            every_job: self.every_job.saturating_sub(earlier.every_job),
        }
    }

    pub(crate) fn add(&mut self, waited_for: MaintenanceWait, waited: Duration) {
        let total = match waited_for {
            MaintenanceWait::RunUnderWay => &mut self.run_under_way,
            MaintenanceWait::TooManyRuns => &mut self.too_many_runs,
            MaintenanceWait::TooLargeRuns => &mut self.too_large_runs,
            MaintenanceWait::EveryJob => &mut self.every_job,
        };
        *total = total.saturating_add(waited);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERY_WAIT: [MaintenanceWait; 4] = [
        MaintenanceWait::RunUnderWay,
        MaintenanceWait::TooManyRuns,
        MaintenanceWait::TooLargeRuns,
        MaintenanceWait::EveryJob,
    ];

    /// One second for the first cause, two for the second, and so on.
    fn a_wait_of_each() -> MaintenanceWaits {
        let mut waits = MaintenanceWaits::default();
        for (seconds, waited_for) in (1..).zip(EVERY_WAIT) {
            waits.add(waited_for, Duration::from_secs(seconds));
        }
        waits
    }

    #[test]
    fn derived_the_total_counts_each_cause_once() {
        assert_eq!(a_wait_of_each().total(), Duration::from_secs(1 + 2 + 3 + 4));
    }

    #[test]
    fn inverse_what_was_waited_since_a_reading_leaves_the_reading_out() {
        let earlier = a_wait_of_each();
        let mut later = earlier;
        later.add(MaintenanceWait::TooManyRuns, Duration::from_secs(5));

        let since = later.since(&earlier);

        assert_eq!(since.too_many_runs, Duration::from_secs(5));
        assert_eq!(since.total(), Duration::from_secs(5));
    }
}
