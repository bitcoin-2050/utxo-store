// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The decoder of the table of shared scripts on arbitrary bytes: it never panics, and a table it
//! accepts encodes back to the same bytes.

#![no_main]

use bitcoin2050_utxo_store::ScriptTable;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let Ok(table) = ScriptTable::decode(bytes) else {
        return;
    };
    assert_eq!(table.encode(), bytes, "re-encoded table");
});
