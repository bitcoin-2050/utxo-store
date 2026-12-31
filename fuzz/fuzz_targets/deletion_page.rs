// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The decoder of a page of deletion markers on arbitrary bytes: it never panics, the keys it
//! accepts are whole coin keys, at least one, in strictly increasing order, and they encode back
//! to the same bytes.

#![no_main]

use bitcoin2050_utxo_store::test_support::checked_deletion_keys;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let Ok(keys) = checked_deletion_keys(bytes) else {
        return;
    };
    assert!(!keys.is_empty(), "an accepted page holds a key");
    for pair in keys.windows(2) {
        let [previous, next] = pair else {
            continue;
        };
        assert!(previous < next, "keys strictly increase");
    }
    assert_eq!(keys.concat(), bytes, "re-encoded page");
});
