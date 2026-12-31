// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The journal frame decoder on arbitrary bytes:
//!
//! - it never panics, and never allocates past the payload bound on a forged count;
//! - a frame it accepts re-encodes, through the unit encoder, to frames that decode to
//!   the same entries (coins come back sorted by outpoint, as the encoder writes them);
//! - a merge commit, a tombstone removal list, a continuation header and the mark of a sync
//!   re-encode, through their own encoders, to the same frame.

#![no_main]
#![expect(
    clippy::panic,
    reason = "a broken promise must stop the fuzzer, which keeps the input"
)]

use bitcoin2050_utxo_store::error::SegmentNumber;
use bitcoin2050_utxo_store::test_support::{
    JournalFrame, MergeCommit, MergeEffect, UnitDelta, decode_journal_frame,
    encode_continuation_header, encode_merge_record, encode_synced, encode_unit,
};
use bitcoin2050_utxo_store::{BlockTag, OutPoint, UnitCommit};
use libfuzzer_sys::fuzz_target;

const PROBE_COMMIT: UnitCommit = UnitCommit {
    sequence: 1,
    tag: BlockTag {
        height: 1,
        block_hash: [0; 32],
    },
};

fuzz_target!(|bytes: &[u8]| {
    let Ok((frame, size)) = decode_journal_frame(bytes) else {
        return;
    };
    assert!(
        size <= bytes.len(),
        "a frame is never larger than its input"
    );
    match &frame {
        JournalFrame::YoungCoins(coins) => check_unit(UnitDelta {
            young_coins: coins.clone(),
            ..UnitDelta::default()
        }),
        JournalFrame::YoungRemovals(outpoints) => check_unit(UnitDelta {
            young_removals: outpoints.clone(),
            ..UnitDelta::default()
        }),
        JournalFrame::Tombstones(outpoints) => check_unit(UnitDelta {
            tombstones: outpoints.clone(),
            ..UnitDelta::default()
        }),
        JournalFrame::TombstoneRemovals(outpoints) => check_tombstone_removals(outpoints),
        JournalFrame::Commit(commit) => {
            let Ok(unit) = encode_unit(&UnitDelta::default(), *commit) else {
                panic!("a commit always encodes");
            };
            check_first_frame(&unit, &frame);
        }
        JournalFrame::MergeCommit(commit) => {
            let record = encode_merge_record(&MergeEffect::default(), commit);
            check_first_frame(&record, &frame);
        }
        JournalFrame::Continuation { first_sequence } => {
            check_first_frame(&encode_continuation_header(*first_sequence), &frame);
        }
        JournalFrame::Synced { sequence } => check_first_frame(&encode_synced(*sequence), &frame),
    }
});

/// `encoded` starts with `frame`.
fn check_first_frame(encoded: &[u8], frame: &JournalFrame) {
    let decoded = decode_journal_frame(encoded).map(|(first, _)| first);
    assert_eq!(decoded.as_ref(), Ok(frame), "re-encoded frame");
}

/// The entries of one frame, written as a unit, decode to the same entries.
fn check_unit(delta: UnitDelta) {
    let Ok(unit) = encode_unit(&delta, PROBE_COMMIT) else {
        panic!("entries read from a frame always encode");
    };
    let mut expected = delta;
    expected.young_coins.sort_by_key(|stored| stored.outpoint);
    assert_eq!(decoded_unit(&unit), expected, "re-encoded frame");
}

fn decoded_unit(unit: &[u8]) -> UnitDelta {
    let mut decoded = UnitDelta::default();
    let mut rest = unit;
    while let Ok((next, next_size)) = decode_journal_frame(rest) {
        match next {
            JournalFrame::YoungCoins(coins) => decoded.young_coins.extend(coins),
            JournalFrame::YoungRemovals(outpoints) => decoded.young_removals.extend(outpoints),
            JournalFrame::Tombstones(outpoints) => decoded.tombstones.extend(outpoints),
            JournalFrame::Commit(_) => break,
            JournalFrame::TombstoneRemovals(_)
            | JournalFrame::MergeCommit(_)
            | JournalFrame::Continuation { .. }
            | JournalFrame::Synced { .. } => panic!("a unit holds no merge frame, header nor mark"),
        }
        rest = rest.get(next_size..).unwrap_or_default();
    }
    decoded
}

/// A tombstone removal list, written back as a merge record's, decodes to the same list.
fn check_tombstone_removals(outpoints: &[OutPoint]) {
    let effect = MergeEffect {
        tombstone_removals: outpoints.to_vec(),
        ..MergeEffect::default()
    };
    let commit = MergeCommit {
        follows_sequence: 1,
        replaced_segment: SegmentNumber(1),
        replacements: Vec::new(),
    };
    let record = encode_merge_record(&effect, &commit);
    let mut decoded = Vec::new();
    let mut rest = record.as_slice();
    while let Ok((next, next_size)) = decode_journal_frame(rest) {
        if let JournalFrame::TombstoneRemovals(removed) = next {
            decoded.extend(removed);
        }
        rest = rest.get(next_size..).unwrap_or_default();
    }
    assert_eq!(decoded, outpoints, "re-encoded tombstone removals");
}
