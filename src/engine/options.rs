// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a store is opened with.

use std::num::NonZeroUsize;
use std::thread;

use crate::engine::fault::FaultPlan;
use crate::engine::maintenance::MaintenanceMode;
use crate::engine::merge::MERGE_SPAN_BYTES;
use crate::engine::obfuscation::FileObfuscation;
use crate::engine::run_source::RUN_CHUNK_BYTES;
use crate::engine::runs_maintenance::{ROUND_WRITE_AMPLIFICATION_TARGET, RUN_BYTES_STOP_DIVISOR};
use crate::engine::txid_filter::TxidFilterLayout;

/// How the store lays out its files, and when it writes and merges them. The defaults suit the
/// set of mainnet on a solid-state drive.
#[derive(Debug, Clone)]
pub struct PageStoreOptions {
    /// Target size of a page record, in bytes.
    pub page_target_bytes: usize,
    /// Target size of a segment file: a merge rewrites one at a time, so this is the
    /// extra disk a merge needs.
    pub segment_target_bytes: u64,
    /// A young coin goes to the pages once it is this many blocks old.
    pub young_age_blocks: u32,
    /// A round of maintenance every this many units.
    pub checkpoint_interval_units: u64,
    /// Every segment is merged once per this many rounds.
    pub merge_cycle_checkpoints: u32,
    /// When the journal is synced.
    pub durability: Durability,
    /// What opening does when blocks that were on the disk for good can no longer be read.
    pub damaged_journal: DamagedJournal,
    /// Threads that read a block's pages ahead.
    pub read_ahead_threads: usize,
    /// The most memory for pages already read and checked, in bytes: 64 MiB by default, 0 for none. A
    /// set smaller than that takes its size alone. A coin whose page is here is found without a call
    /// to the system. The coins that the blocks of a large set spend are seldom on a page read
    /// before: a program that only applies them may do without.
    pub page_cache_bytes: usize,
    /// Faults injected by the crash tests; none otherwise.
    #[cfg(any(test, feature = "test-support"))]
    pub faults: FaultPlan,
    /// Whether the block's thread waits for the rounds it starts.
    pub maintenance: MaintenanceMode,
    /// How the txid filters of the segments lay out their bits.
    pub txid_filter: TxidFilterLayout,
    /// Where young coins go once they leave the memory.
    pub young_zone_policy: YoungZonePolicy,
    /// How many runs wait before a round takes them into the segments, under
    /// [`YoungZonePolicy::SortedRuns`], until
    /// [`PageStore::start_rounds_at`](crate::PageStore::start_rounds_at) says otherwise.
    pub round_start: RoundStart,
    /// The threads that merge the runs and take them into the segments under
    /// [`YoungZonePolicy::SortedRuns`], beside the one that writes the runs: one for four processors
    /// or fewer by default, two for eight or fewer, three at most. While a write waits for them, as many
    /// threads as there are processors take steps of the round. One alone under
    /// [`MaintenanceMode::Lockstep`].
    pub compacting_threads: NonZeroUsize,
    /// Whether a new store masks its files with a random key; an existing one keeps what its
    /// directory holds.
    pub file_obfuscation: FileObfuscation,
    /// The bytes of entries a run is written by, one chunk at a time: 32 MiB by default, until
    /// [`PageStore::set_run_chunk_bytes`](crate::PageStore::set_run_chunk_bytes) says otherwise.
    pub run_chunk_bytes: u64,
    /// The bytes of a segment a merge reads at once, 4 MiB by default: a merge never holds a
    /// whole segment, nor its coins decoded.
    pub merge_span_bytes: u64,
}

/// Where young coins go once they leave the memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum YoungZonePolicy {
    /// Young coins stay in memory by age (`young_age_blocks`), and the merges take them to the
    /// pages.
    #[default]
    AgeInMemory,
    /// The whole young zone is frozen and written as a sorted run when the caller asks
    /// ([`PageStore::flush_young_zone`](crate::PageStore::flush_young_zone)), and the runs are
    /// merged into the segments in the background, one segment at a time. The young zone is as
    /// large as the caller lets it grow, whatever the merges cost.
    SortedRuns,
}

/// How large the runs grow, against the segments, before a round takes them in. A round rewrites
/// every segment: the later it starts, the less is written in all, and the more room the runs take
/// on the disk meanwhile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RoundStart {
    /// At a tenth of the segments' bytes: for a set that is kept.
    #[default]
    AtATenth,
    /// At a quarter: for a set built from old blocks, which writes far more than it keeps.
    AtAQuarter,
}

impl RoundStart {
    /// The bytes a round writes for each byte of run it takes in, at most.
    pub(crate) const fn write_amplification_target(self) -> u64 {
        match self {
            RoundStart::AtATenth => ROUND_WRITE_AMPLIFICATION_TARGET,
            RoundStart::AtAQuarter => 4,
        }
    }

    /// A flush waits for compactions while the runs hold this part of the segments' bytes: a bound
    /// on the runs waiting, at twice what starts a round.
    pub(crate) const fn stop_divisor(self) -> u64 {
        match self {
            RoundStart::AtATenth => RUN_BYTES_STOP_DIVISOR,
            RoundStart::AtAQuarter => 2,
        }
    }
}

/// 4 KiB: reading one coin reads and decodes little.
const DEFAULT_PAGE_TARGET_BYTES: usize = 4096;
/// 64 MiB segments: about a hundred for the mainnet set.
const DEFAULT_SEGMENT_TARGET_BYTES: u64 = 64 << 20;
/// 85.3 % of the coins that recent blocks of mainnet spend are younger.
const DEFAULT_YOUNG_AGE_BLOCKS: u32 = 1_000;
/// A day of blocks between rounds: the journal stays under about 80 MB.
const DEFAULT_CHECKPOINT_INTERVAL_UNITS: u64 = 144;
/// Seven rounds, a week of blocks, per cycle of merges.
const DEFAULT_MERGE_CYCLE_CHECKPOINTS: u32 = 7;
/// Reading threads: they wait for the drive, not for the processor, and a solid-state drive
/// serves many reads at once.
const DEFAULT_READ_AHEAD_THREADS: usize = 32;
/// 64 MiB, a coin in four of a set of four million: without a cache, each coin asked costs a call to
/// the system, even when the system holds its page in memory.
const DEFAULT_PAGE_CACHE_BYTES: usize = 64 << 20;

/// Past these, the rounds wait for the disk, and take processors from the caller.
const MOST_COMPACTING_THREADS: NonZeroUsize = NonZeroUsize::new(3).unwrap();
/// The processors one thread compacts for, by default.
const PROCESSORS_PER_COMPACTING_THREAD: usize = 4;

/// The threads that compact on a computer of `processors`. A round must end before the runs written
/// meanwhile hold as much as those it takes in. On the set of mainnet, one thread that shares six
/// processors with the checks of the blocks takes longer than that: a part of four counts for a whole.
fn compacting_threads_for(processors: NonZeroUsize) -> NonZeroUsize {
    let threads = processors.get().div_ceil(PROCESSORS_PER_COMPACTING_THREAD);
    NonZeroUsize::new(threads)
        .unwrap_or(NonZeroUsize::MIN)
        .min(MOST_COMPACTING_THREADS)
}

fn default_compacting_threads() -> NonZeroUsize {
    let processors = thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
    compacting_threads_for(processors)
}

impl PageStoreOptions {
    /// The compacting threads the store starts: in lockstep one, whose jobs follow one order.
    pub(crate) fn compacting_threads_now(&self) -> NonZeroUsize {
        match self.maintenance {
            MaintenanceMode::Background => self.compacting_threads,
            MaintenanceMode::Lockstep => NonZeroUsize::MIN,
        }
    }
}

impl Default for PageStoreOptions {
    fn default() -> Self {
        PageStoreOptions {
            page_target_bytes: DEFAULT_PAGE_TARGET_BYTES,
            segment_target_bytes: DEFAULT_SEGMENT_TARGET_BYTES,
            young_age_blocks: DEFAULT_YOUNG_AGE_BLOCKS,
            checkpoint_interval_units: DEFAULT_CHECKPOINT_INTERVAL_UNITS,
            merge_cycle_checkpoints: DEFAULT_MERGE_CYCLE_CHECKPOINTS,
            durability: Durability::AtCheckpoints,
            damaged_journal: DamagedJournal::Refuse,
            read_ahead_threads: DEFAULT_READ_AHEAD_THREADS,
            page_cache_bytes: DEFAULT_PAGE_CACHE_BYTES,
            #[cfg(any(test, feature = "test-support"))]
            faults: FaultPlan::none(),
            maintenance: MaintenanceMode::Background,
            txid_filter: TxidFilterLayout::Blocked,
            young_zone_policy: YoungZonePolicy::AgeInMemory,
            round_start: RoundStart::AtATenth,
            compacting_threads: default_compacting_threads(),
            file_obfuscation: FileObfuscation::RandomKey,
            run_chunk_bytes: RUN_CHUNK_BYTES,
            merge_span_bytes: MERGE_SPAN_BYTES,
        }
    }
}

impl PageStoreOptions {
    /// The faults to inject: always none outside the crash tests, where no option asks for any.
    #[cfg_attr(
        not(any(test, feature = "test-support")),
        expect(
            clippy::unused_self,
            reason = "the option exists for the crash tests only"
        )
    )]
    pub(crate) fn fault_plan(&self) -> FaultPlan {
        #[cfg(any(test, feature = "test-support"))]
        let plan = self.faults.unobserved();
        #[cfg(not(any(test, feature = "test-support")))]
        let plan = FaultPlan::none();
        plan
    }
}

/// When the journal is synced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// At each round of maintenance and each [`PageStore::flush`](crate::PageStore::flush): a
    /// crash loses at most the blocks since, which you apply again.
    AtCheckpoints,
    /// After every unit: a crash loses nothing that was committed.
    EveryUnit,
}

/// What opening does when a file is damaged before blocks that were on the disk for good: no crash
/// did that, but a failing disk, or another program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DamagedJournal {
    /// Nothing is opened nor changed: [`EngineError::JournalDamaged`](crate::EngineError::JournalDamaged)
    /// says where the damage is.
    #[default]
    Refuse,
    /// The store opens at the last block before the damage, and drops those after it: for a caller
    /// who has them all and applies them again from
    /// [`PageStore::last_commit`](crate::PageStore::last_commit).
    ///
    /// It goes back to the last round of maintenance at most. A round writes the coins still in memory at the
    /// start of a new journal, all in one unit, and what was before is deleted: damage in that unit leaves
    /// nothing to go back to, and the answer is
    /// [`EngineError::CheckpointUnitMissing`](crate::EngineError::CheckpointUnitMissing), whatever this option
    /// says. A small store is nearly all in that unit: only a copy brings it back.
    GoBack,
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use super::{PageStoreOptions, compacting_threads_for};

    /// Six processors have two threads that compact, as eight do.
    #[test]
    fn derived_a_part_of_four_processors_has_a_compacting_thread() {
        let threads = [1, 4, 5, 6, 8, 9, 12, 64].map(|processors| {
            let processors = NonZeroUsize::new(processors).unwrap();
            compacting_threads_for(processors).get()
        });
        assert_eq!(threads, [1, 1, 2, 2, 2, 3, 3, 3]);
    }

    /// The sizes that the documentation of the options gives.
    #[test]
    fn derived_the_default_sizes_are_those_documented() {
        const MEBIBYTE: usize = 1_048_576;
        let options = PageStoreOptions::default();
        assert_eq!(options.page_target_bytes, 4_096);
        assert_eq!(options.segment_target_bytes, 67_108_864);
        assert_eq!(options.page_cache_bytes, 64 * MEBIBYTE);
        assert_eq!(options.merge_span_bytes, 4_194_304);
    }
}
