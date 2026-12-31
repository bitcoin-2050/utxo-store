// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a system makes by itself at the root of each disk. A directory where a new disk was mounted holds
//! nothing else, and is as empty as another: a store is made there.

use std::ffi::OsStr;

const NAMES: [&str; 6] = [
    // Linux, on ext4 and those before it.
    "lost+found",
    // macOS.
    ".fseventsd",
    ".Spotlight-V100",
    ".Trashes",
    // Windows.
    "System Volume Information",
    "$RECYCLE.BIN",
];

/// Whether an entry called `name` is one of those that a system makes by itself at the root of a disk.
#[must_use]
pub fn is_made_by_the_system(name: &OsStr) -> bool {
    NAMES.iter().any(|known| name == *known)
}
