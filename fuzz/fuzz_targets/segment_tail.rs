// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The decoder of a segment's directory and footer on arbitrary bytes, read as a whole segment
//! file: it never panics, every page address it gives lies inside the records and after the page
//! before, no page of the second format lies across two blocks unless it is larger than one, and a
//! directory it accepts encodes back to the same bytes.

#![no_main]
#![expect(
    clippy::panic,
    reason = "a broken promise must stop the fuzzer, which keeps the input"
)]

use bitcoin2050_utxo_store::error::SegmentNumber;
use bitcoin2050_utxo_store::test_support::{
    PageAddress, SEGMENT_FORMAT_VERSION, decode_segment_tail, encode_segment_tail,
};
use libfuzzer_sys::fuzz_target;

const BLOCK_SIZE_BYTES: u64 = 4_096;

fn end_of(page: PageAddress) -> u64 {
    page.offset_bytes + u64::from(page.size_bytes)
}

/// Whether the page is in one block, or starts one that is too small for it.
fn is_within_blocks(page: PageAddress) -> bool {
    let last_block = (end_of(page) - 1) / BLOCK_SIZE_BYTES;
    let is_in_one_block = page.offset_bytes / BLOCK_SIZE_BYTES == last_block;
    is_in_one_block || page.offset_bytes.is_multiple_of(BLOCK_SIZE_BYTES)
}

fuzz_target!(|bytes: &[u8]| {
    let file_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let Ok(directory) = decode_segment_tail(bytes, file_bytes) else {
        return;
    };
    let records_end = directory.records_end_bytes();
    let encoded = encode_segment_tail(&directory);
    let has_second_format = encoded.first() == Some(&SEGMENT_FORMAT_VERSION);
    let mut previous_end = 0;
    for page_position in 0..directory.page_count() {
        let Some(page) = directory.address(SegmentNumber(0), page_position) else {
            panic!("page {page_position} has an address");
        };
        assert!(
            page.offset_bytes >= previous_end,
            "page {page_position} follows"
        );
        previous_end = end_of(page);
        assert!(
            previous_end <= records_end,
            "page {page_position} is inside"
        );
        let is_well_placed = !has_second_format || is_within_blocks(page);
        assert!(is_well_placed, "page {page_position} is within blocks");
    }
    let records_size = usize::try_from(records_end).unwrap_or(usize::MAX);
    let tail = bytes.get(records_size..).unwrap_or_default();
    assert_eq!(encoded, tail, "re-encoded tail");
});
