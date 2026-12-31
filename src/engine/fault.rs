// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The durable steps of the engine, their order, and the hook that stops the engine
//! before one of them, so that a test can reopen the files a crash at that point leaves.
//!
//! The order of the steps is the crash-safety argument; each is cited where it is done.
//! On the block's thread:
//!
//! 1. a block's unit is appended to the current journal; with [`Durability::EveryUnit`]
//!    the journal is synced after it;
//! 2. at the start of a round of maintenance, a new journal file is opened to continue the
//!    chain (its first frame names the sequence it starts at): the units before it are
//!    now immutable, and the maintenance thread may read them;
//! 3. a finished merge is installed: its record (the young-zone effect and the segments it
//!    replaces) is appended to the current journal.
//!
//! On the maintenance thread, one round at a time:
//!
//! 4. the young zone at the start of the round is rebuilt from the closed journals and
//!    written as a new base, synced;
//! 5. the new manifest, which names that base and the segments as of it, is written
//!    beside, synced, renamed over the old one, and the directory synced (`SetCurrentFile`,
//!    `SyncDirIfManifest`); only then are the old base and the closed journals deleted
//!    (`DeleteObsoleteFiles` after `LogAndApply`);
//! 6. each segment of the round's turn is merged on its own: the new segment files are
//!    written and synced, and the directory synced, before the block's thread installs
//!    them (`FinishCompactionOutputFile`, `outfile->Sync()`); once the merge record is in
//!    the journal, the journal and the directory are synced, and only then is the old
//!    segment deleted. A merge record is therefore durable before the file it replaces
//!    disappears, and at most one merge has its files on the disk at a time.
//!
//! A load ([`BulkLoad`](crate::BulkLoad)) waits for the disk three times:
//!
//! 1. its mark, which says that what is there belongs to an unfinished load, with the names of the
//!    directories it made: before any other file, or a power cut could leave files that no load would dare to
//!    delete;
//! 2. every file it wrote, their names, and the manifest beside its place, all together: nothing of it is read
//!    before the manifest has its name, so that no order between them matters;
//! 3. the name of the manifest, which makes them a store.
//!
//! Stopped before the last one, it leaves no store, never one with a coin less, and starts again.
//!
//! At opening, any file that neither the manifest nor a replayed merge record names, and
//! no journal of the chain, is a leftover of an interrupted step and is deleted.
//!
//! On macOS, Rust's `File::sync_all` and `sync_data` issue `F_FULLFSYNC`: the drive empties its own
//! cache too.

#[cfg(not(any(test, feature = "test-support")))]
use std::path::Path;

use crate::engine::error::EngineError;
#[cfg(not(any(test, feature = "test-support")))]
use crate::engine::write_observer::WriteObserver;

/// A durable step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriteStep {
    /// Appending a unit to the journal.
    JournalAppend,
    /// Syncing the journal.
    JournalSync,
    /// Writing a new segment file.
    SegmentWrite,
    /// Writing the key of a load, the first file it makes under its mark.
    LoadKeyWrite,
    /// Writing a segment of a load.
    LoadSegmentWrite,
    /// Writing the journal of a load, with its young coins.
    LoadJournalWrite,
    /// Syncing a segment of a load, once all of them are written.
    LoadSegmentSync,
    /// Syncing the directory of a load, before a manifest names its files.
    LoadDirectorySync,
    /// Writing the deletion list of a sorted run.
    DeletionListWrite,
    /// Writing the next chunk of a sorted run's entries (`run_source.rs`).
    RunChunkWrite,
    /// Reading the next part of the set for a script table: nothing is written, but a round may go on
    /// between two parts.
    TablePartRead,
    /// Telling the block's thread that a job failed: nothing is written, but another job may wait to name what
    /// it wrote.
    FailureReport,
    /// Writing the script table file.
    TableWrite,
    /// Writing the new base of a round (the young zone as of its start).
    CheckpointJournalWrite,
    /// Writing the manifest beside the old one.
    ManifestWrite,
    /// Renaming the manifest over the old one.
    ManifestRename,
    /// Deleting a file no durable state names any more.
    ObsoleteFileDeletion,
    /// Opening a new journal file that continues the chain, at the start of a round.
    JournalRotation,
    /// Appending a merge record to the journal, when a merge is installed.
    MergeRecordAppend,
    /// Syncing the journal that holds a merge record, before the segment it replaces is
    /// deleted.
    MergeRecordSync,
}

impl WriteStep {
    /// Whether the step changes a file or a directory: two of them only wait there for a test.
    const fn is_a_write(self) -> bool {
        !matches!(self, WriteStep::TablePartRead | WriteStep::FailureReport)
    }
}

#[cfg(any(test, feature = "test-support"))]
pub use injected::FaultPlan;

/// Outside the crash tests, no step ever fails on purpose, and nothing is counted.
#[cfg(not(any(test, feature = "test-support")))]
#[derive(Debug, Clone, Default)]
pub(crate) struct FaultPlan {
    observer: WriteObserver,
}

#[cfg(not(any(test, feature = "test-support")))]
#[allow(
    clippy::unused_self,
    clippy::unnecessary_wraps,
    reason = "the shape of the plan of the crash tests, which takes its place there"
)]
impl FaultPlan {
    pub(crate) fn none() -> FaultPlan {
        FaultPlan::default()
    }

    pub(crate) fn observer(&self) -> &WriteObserver {
        &self.observer
    }

    pub(crate) fn check(&self, step: WriteStep) -> Result<(), EngineError> {
        if step.is_a_write() {
            self.observer.note_write();
        }
        Ok(())
    }

    pub(crate) fn note_synced(&self, _path: &Path) {}

    pub(crate) fn release(&self) {}
}

/// The plan of the crash tests.
#[cfg(any(test, feature = "test-support"))]
mod injected {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    use super::{EngineError, WriteStep};
    use crate::engine::write_observer::WriteObserver;

    /// What a plan does when its step is reached.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum FaultAction {
        /// The step fails with [`EngineError::InjectedFault`].
        Stop,
        /// The step waits until the plan's hold is released, then goes on.
        Hold,
    }

    /// The gate a held step waits behind.
    #[derive(Debug, Default)]
    struct HoldGate {
        is_released: Mutex<bool>,
        released: Condvar,
    }

    /// How long a held step waits between two looks at its gate: a release is never missed,
    /// even when its notification comes before the wait.
    const HOLD_POLL_INTERVAL: Duration = Duration::from_millis(10);

    /// Acts the `occurrence`-th time the engine reaches `step` (counted from 1). Clones share
    /// their count and their hold: the block's thread and the maintenance thread see one plan.
    #[derive(Debug, Clone, Default)]
    pub struct FaultPlan {
        planned: Option<(WriteStep, u32, FaultAction)>,
        reached: Arc<AtomicU32>,
        gate: Arc<HoldGate>,
        /// Whether the planned step has been reached and is waiting (or has waited) at its
        /// hold.
        is_holding: Arc<AtomicBool>,
        /// The step to stop at as soon as it is reached, asked for since the engine was opened.
        next_stop: Arc<Mutex<Option<WriteStep>>>,
        /// The files and the directories brought to the disk, in order.
        synced: Arc<Mutex<Vec<PathBuf>>>,
        observer: WriteObserver,
    }

    impl FaultPlan {
        /// The same plan for a store that opens: nobody observes its writes yet.
        pub(crate) fn unobserved(&self) -> FaultPlan {
            FaultPlan {
                observer: WriteObserver::default(),
                ..self.clone()
            }
        }

        pub(crate) fn observer(&self) -> &WriteObserver {
            &self.observer
        }

        /// No fault: the plan of every engine outside the crash tests.
        #[must_use]
        pub fn none() -> FaultPlan {
            FaultPlan::default()
        }

        /// Stops before the `occurrence`-th `step`.
        #[must_use]
        pub fn stop_before(step: WriteStep, occurrence: u32) -> FaultPlan {
            FaultPlan {
                planned: Some((step, occurrence, FaultAction::Stop)),
                ..FaultPlan::default()
            }
        }

        /// Holds the engine before the `occurrence`-th `step` until [`FaultPlan::release`]:
        /// how a test shows that the block's thread never waits for the maintenance thread.
        #[must_use]
        pub fn hold_before(step: WriteStep, occurrence: u32) -> FaultPlan {
            FaultPlan {
                planned: Some((step, occurrence, FaultAction::Hold)),
                ..FaultPlan::default()
            }
        }

        /// Stops before the next `step`, whichever job reaches it: a test that holds one job cuts the
        /// other there.
        pub fn stop_at_the_next(&self, step: WriteStep) {
            let mut next_stop = self
                .next_stop
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *next_stop = Some(step);
        }

        /// The files that a creation, an opening, a flush or a merge's install brought to the disk since the last
        /// time this was asked, and every directory, in order. A power cut may lose the rest: this is how a test
        /// knows what a step may count on.
        #[must_use]
        pub fn take_synced(&self) -> Vec<PathBuf> {
            let mut synced = self
                .synced
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut synced)
        }

        /// Called once `path` is on the disk for good.
        pub(crate) fn note_synced(&self, path: &Path) {
            let mut synced = self
                .synced
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            synced.push(path.to_path_buf());
        }

        /// Lets a held step go on; dropping an engine releases its plan too, so that its
        /// maintenance thread can stop.
        pub fn release(&self) {
            let mut is_released = self
                .gate
                .is_released
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *is_released = true;
            self.gate.released.notify_all();
        }

        /// Whether the planned step has been reached by a hold.
        #[must_use]
        pub fn is_holding(&self) -> bool {
            self.is_holding.load(Ordering::Acquire)
        }

        /// Called before each durable step.
        ///
        /// # Errors
        ///
        /// [`EngineError::InjectedFault`] when the plan stops here.
        pub(crate) fn check(&self, step: WriteStep) -> Result<(), EngineError> {
            if step.is_a_write() {
                self.observer.note_write();
            }
            let is_next_stop = self
                .next_stop
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take_if(|next_stop| *next_stop == step)
                .is_some();
            if is_next_stop {
                return Err(EngineError::InjectedFault { step });
            }
            let Some((planned_step, occurrence, action)) = self.planned else {
                return Ok(());
            };
            if planned_step != step {
                return Ok(());
            }
            let reached = self
                .reached
                .fetch_add(1, Ordering::AcqRel)
                .saturating_add(1);
            if reached != occurrence {
                return Ok(());
            }
            match action {
                FaultAction::Stop => Err(EngineError::InjectedFault { step }),
                FaultAction::Hold => {
                    self.wait_for_release();
                    Ok(())
                }
            }
        }

        fn wait_for_release(&self) {
            self.is_holding.store(true, Ordering::Release);
            let mut is_released = self
                .gate
                .is_released
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*is_released {
                let (next_guard, _timed_out) = self
                    .gate
                    .released
                    .wait_timeout(is_released, HOLD_POLL_INTERVAL)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                is_released = next_guard;
            }
        }
    }
}
