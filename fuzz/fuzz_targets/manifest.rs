// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The manifest decoder on arbitrary bytes: it never panics, and a manifest it accepts encodes
//! back to the same bytes (every length is in its shortest form, so the encoding is canonical).

#![no_main]

use bitcoin2050_utxo_store::test_support::{decode_manifest, encode_manifest};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let Ok(manifest) = decode_manifest(bytes) else {
        return;
    };
    assert_eq!(encode_manifest(&manifest), bytes, "re-encoded manifest");
});
