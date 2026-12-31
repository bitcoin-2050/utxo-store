// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The bytes the engine reads from its files, by purpose, counted by every thread that
//! reads: the coins' lookups, the maintenance's merges, the walks of the whole set.
//! The counters of the system cannot tell a lookup's page from a merge's segment. The largest
//! single read of the maintenance tells whether a merge reads a whole segment at once.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::sizes::size_as_u64;

/// Why a file of the engine is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadPurpose {
    /// A page or a deletion list's page, for a coin a block spends.
    Lookup,
    /// A segment or a run read by the maintenance thread to merge it.
    Maintenance,
    /// A segment or a run read whole by a walk of the set (its fingerprint, its statistics).
    Walk,
}

/// The counters, shared by the block's thread, the reading threads and the maintenance
/// thread of one engine.
#[derive(Debug, Default)]
#[expect(
    clippy::struct_field_names,
    reason = "each counter names its unit: a count of bytes is not a count of reads"
)]
pub(crate) struct ReadCounters {
    lookup_bytes: AtomicU64,
    maintenance_bytes: AtomicU64,
    walk_bytes: AtomicU64,
    largest_maintenance_read_bytes: AtomicU64,
}

/// What the engine read so far, by purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadBytes {
    /// Pages read for the coins blocks spend.
    pub lookup_bytes: u64,
    /// Segments and runs read by the merges.
    pub maintenance_bytes: u64,
    /// Segments and runs read by the walks of the whole set.
    pub walk_bytes: u64,
    /// The largest single read of the merges: a whole segment when a merge reads one at
    /// once.
    pub largest_maintenance_read_bytes: u64,
}

impl ReadCounters {
    /// Counts a read of `read_bytes` for `purpose`.
    pub(crate) fn count(&self, purpose: ReadPurpose, read_bytes: usize) {
        let bytes = size_as_u64(read_bytes);
        // Counters only: no other memory is ordered by them.
        match purpose {
            ReadPurpose::Lookup => {
                self.lookup_bytes.fetch_add(bytes, Ordering::Relaxed);
            }
            ReadPurpose::Maintenance => {
                self.maintenance_bytes.fetch_add(bytes, Ordering::Relaxed);
                self.largest_maintenance_read_bytes
                    .fetch_max(bytes, Ordering::Relaxed);
            }
            ReadPurpose::Walk => {
                self.walk_bytes.fetch_add(bytes, Ordering::Relaxed);
            }
        }
    }

    /// What was read so far.
    pub(crate) fn read_bytes(&self) -> ReadBytes {
        ReadBytes {
            lookup_bytes: self.lookup_bytes.load(Ordering::Relaxed),
            maintenance_bytes: self.maintenance_bytes.load(Ordering::Relaxed),
            walk_bytes: self.walk_bytes.load(Ordering::Relaxed),
            largest_maintenance_read_bytes: self
                .largest_maintenance_read_bytes
                .load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ReadBytes, ReadCounters, ReadPurpose};

    #[test]
    fn passing_each_purpose_counts_its_own_bytes() {
        let counters = ReadCounters::default();

        counters.count(ReadPurpose::Lookup, 4_096);
        counters.count(ReadPurpose::Maintenance, 1_000);
        counters.count(ReadPurpose::Walk, 7);

        assert_eq!(
            counters.read_bytes(),
            ReadBytes {
                lookup_bytes: 4_096,
                maintenance_bytes: 1_000,
                walk_bytes: 7,
                largest_maintenance_read_bytes: 1_000,
            }
        );
    }

    #[test]
    fn derived_the_largest_maintenance_read_is_the_largest_single_read() {
        let counters = ReadCounters::default();

        counters.count(ReadPurpose::Maintenance, 300);
        counters.count(ReadPurpose::Maintenance, 900);
        counters.count(ReadPurpose::Maintenance, 200);

        let read = counters.read_bytes();
        assert_eq!(read.maintenance_bytes, 1_400);
        assert_eq!(read.largest_maintenance_read_bytes, 900);
    }

    #[test]
    fn neutral_lookups_and_walks_leave_the_largest_maintenance_read_alone() {
        let counters = ReadCounters::default();

        counters.count(ReadPurpose::Lookup, 10_000);
        counters.count(ReadPurpose::Walk, 20_000);

        assert_eq!(counters.read_bytes().largest_maintenance_read_bytes, 0);
    }
}
