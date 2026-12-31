// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Sizes in memory, as the files and the counters hold them.

/// A size in memory as a `u64`: exact on every 32- and 64-bit target.
pub(crate) fn size_as_u64(size: usize) -> u64 {
    u64::try_from(size).unwrap_or(u64::MAX)
}
