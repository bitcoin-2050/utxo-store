// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The engine's on-disk decoders as hostile-data readers: what they write comes back
//! exactly, and every malformed input is refused with its exact error.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

use bitcoin2050_primitives::constants::MAX_SCRIPT_SIZE_BYTES;
use bitcoin2050_utxo_store::error::{
    DeletionPageError, JournalEncodeError, JournalFrameError, ManifestError, SegmentFormatError,
    SegmentNumber,
};
use bitcoin2050_utxo_store::test_support::{
    JournalFrame, MANIFEST_MAGIC, MAX_JOURNAL_PAYLOAD_BYTES, MAX_MANIFEST_BODY_BYTES, Manifest,
    MergeCommit, MergeEffect, PageDirectory, RunEntry, SEGMENT_FOOTER_SIZE_BYTES,
    SEGMENT_FORMAT_VERSION, SEGMENT_MAGIC, SegmentEntry, StoredCoin, UnitDelta,
    checked_deletion_keys, content_checksum, decode_journal_frame, decode_manifest,
    decode_segment_tail, encode_continuation_header, encode_manifest, encode_merge_record,
    encode_segment_tail, encode_unit,
};
use bitcoin2050_utxo_store::{BlockTag, Coin, OutPoint, UnitCommit};

fn outpoint(seed: u8, output_index: u32) -> OutPoint {
    OutPoint {
        txid: [seed; 32],
        output_index,
    }
}

fn coin(script_pubkey: Vec<u8>) -> Coin {
    Coin {
        height: 900_000,
        is_coinbase: false,
        amount_sats: 12_345,
        script_pubkey: script_pubkey.into(),
    }
}

fn commit() -> UnitCommit {
    UnitCommit {
        sequence: 7,
        tag: BlockTag {
            height: 980_121,
            block_hash: [0xab; 32],
        },
    }
}

/// Every frame of `unit`, decoded in order.
fn decode_all(unit: &[u8]) -> Vec<JournalFrame> {
    let mut frames = Vec::new();
    let mut rest = unit;
    while !rest.is_empty() {
        let (frame, size) = decode_journal_frame(rest).unwrap();
        frames.push(frame);
        rest = &rest[size..];
    }
    frames
}

/// A frame around `payload`, checksum right.
fn frame_of(payload: &[u8]) -> Vec<u8> {
    let mut frame = u32::try_from(payload.len()).unwrap().to_le_bytes().to_vec();
    frame.extend_from_slice(payload);
    frame.extend_from_slice(&content_checksum(payload).to_le_bytes());
    frame
}

#[test]
fn inverse_unit_frames_decode_to_the_same_delta_and_commit() {
    let delta = UnitDelta {
        young_coins: vec![
            StoredCoin {
                outpoint: outpoint(2, 1),
                coin: coin(vec![
                    0x00, 0x14, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19,
                    20,
                ]),
            },
            StoredCoin {
                outpoint: outpoint(1, 0),
                coin: coin(vec![0x6a]),
            },
            StoredCoin {
                outpoint: outpoint(2, 0),
                coin: coin(Vec::new()),
            },
        ],
        young_removals: vec![outpoint(3, 70_000)],
        tombstones: vec![outpoint(4, 0), outpoint(5, 1)],
    };
    let frames = decode_all(&encode_unit(&delta, commit()).unwrap());
    let mut sorted_coins = delta.young_coins.clone();
    sorted_coins.sort_by_key(|stored| stored.outpoint);
    assert_eq!(
        frames,
        vec![
            JournalFrame::YoungCoins(sorted_coins),
            JournalFrame::YoungRemovals(delta.young_removals),
            JournalFrame::Tombstones(delta.tombstones),
            JournalFrame::Commit(commit()),
        ]
    );
}

#[test]
fn derived_a_large_unit_is_split_under_the_payload_bound() {
    let young_coins: Vec<StoredCoin> = (0..300_u32)
        .map(|position| StoredCoin {
            outpoint: outpoint(u8::try_from(position % 250).unwrap(), position),
            coin: coin(vec![0x51; MAX_SCRIPT_SIZE_BYTES]),
        })
        .collect();
    let delta = UnitDelta {
        young_coins,
        ..UnitDelta::default()
    };
    let unit = encode_unit(&delta, commit()).unwrap();
    let frames = decode_all(&unit);
    assert!(frames.len() > 3, "{} frames", frames.len());
    let mut decoded_coins = 0;
    for frame in &frames {
        if let JournalFrame::YoungCoins(coins) = frame {
            decoded_coins += coins.len();
        }
    }
    assert_eq!(decoded_coins, 300);
}

/// Found by the first mainnet load: with one coin per transaction, the group headers were
/// not all counted, and a frame passed the payload bound by twelve bytes; the engine then
/// refused its own journal (`CheckpointUnitMissing`).
#[test]
fn derived_a_unit_of_many_small_groups_keeps_every_frame_under_the_bound() {
    let young_coins: Vec<StoredCoin> = (0..200_000_u32)
        .map(|position| {
            let mut txid = [0_u8; 32];
            txid[..4].copy_from_slice(&position.to_be_bytes());
            StoredCoin {
                outpoint: OutPoint {
                    txid,
                    output_index: position % 3,
                },
                coin: coin([&[0x00, 0x14][..], &[7; 20]].concat()),
            }
        })
        .collect();
    let delta = UnitDelta {
        young_coins,
        ..UnitDelta::default()
    };
    let frames = decode_all(&encode_unit(&delta, commit()).unwrap());
    let mut decoded_coins = 0;
    for frame in &frames {
        if let JournalFrame::YoungCoins(coins) = frame {
            decoded_coins += coins.len();
        }
    }
    assert_eq!(decoded_coins, 200_000);
}

/// What the reader refuses is not written: a journal that could not be read back would stop the store.
#[test]
fn breaking_a_script_above_its_maximum_never_enters_the_journal() {
    let delta = UnitDelta {
        young_coins: vec![StoredCoin {
            outpoint: outpoint(1, 0),
            coin: coin(vec![0x51; MAX_SCRIPT_SIZE_BYTES + 1]),
        }],
        ..UnitDelta::default()
    };
    assert_eq!(
        encode_unit(&delta, commit()),
        Err(JournalEncodeError::ScriptAboveMaxSize {
            outpoint: outpoint(1, 0),
            size_bytes: MAX_SCRIPT_SIZE_BYTES + 1
        })
    );
}

#[test]
fn breaking_hostile_journal_frames_are_refused_exactly() {
    let unit = encode_unit(&UnitDelta::default(), commit()).unwrap();
    assert_eq!(
        decode_journal_frame(&unit[..unit.len() - 1]).err(),
        Some(JournalFrameError::Truncated {
            needed_bytes: unit.len(),
            available_bytes: unit.len() - 1
        })
    );
    let above_bound = u32::try_from(MAX_JOURNAL_PAYLOAD_BYTES + 1).unwrap();
    assert_eq!(
        decode_journal_frame(&above_bound.to_le_bytes()).err(),
        Some(JournalFrameError::PayloadSizeOutOfBounds {
            announced_bytes: above_bound
        })
    );
    assert_eq!(
        decode_journal_frame(&[0, 0, 0, 0]).err(),
        Some(JournalFrameError::PayloadSizeOutOfBounds { announced_bytes: 0 })
    );
    let mut damaged = unit.clone();
    damaged[5] ^= 1;
    assert!(matches!(
        decode_journal_frame(&damaged).err(),
        Some(JournalFrameError::ChecksumMismatch { .. })
    ));
    assert_eq!(
        decode_journal_frame(&frame_of(&[9])).err(),
        Some(JournalFrameError::UnknownFrameKind { code: 9 })
    );
}

#[test]
fn breaking_hostile_journal_bodies_are_refused_exactly() {
    let forged_count = frame_of(&[2, 0x80, 0x01]);
    assert_eq!(
        decode_journal_frame(&forged_count).err(),
        Some(JournalFrameError::CountAboveBodyBytes {
            count: 128,
            available_bytes: 0
        })
    );
    let mut empty_group = vec![1, 1];
    empty_group.extend_from_slice(&[7; 32]);
    empty_group.push(0);
    empty_group.extend_from_slice(&[0; 3]);
    assert_eq!(
        decode_journal_frame(&frame_of(&empty_group)).err(),
        Some(JournalFrameError::EmptyGroup)
    );
    let mut long_script = vec![1, 1];
    long_script.extend_from_slice(&[7; 32]);
    long_script.extend_from_slice(&[1, 0, 2, 0, 0]);
    long_script.extend_from_slice(&[0x91, 0x4e]);
    assert_eq!(
        decode_journal_frame(&frame_of(&long_script)).err(),
        Some(JournalFrameError::ScriptAboveMaxSize { size_bytes: 10_001 })
    );
    let mut trailing = vec![4];
    trailing.extend_from_slice(&[0; 45]);
    assert_eq!(
        decode_journal_frame(&frame_of(&trailing)).err(),
        Some(JournalFrameError::TrailingBodyBytes { unread_bytes: 1 })
    );
    let mut wide_index = vec![3, 1];
    wide_index.extend_from_slice(&[7; 32]);
    wide_index.extend_from_slice(&[0x80, 0x80, 0x80, 0x80, 0x10]);
    assert_eq!(
        decode_journal_frame(&frame_of(&wide_index)).err(),
        Some(JournalFrameError::ValueAboveU32 { value: 1 << 32 })
    );
}

/// The longest payload is read like any other: only what it holds is refused.
#[test]
fn neutral_the_longest_journal_payload_is_read() {
    let frame = frame_of(&vec![9; MAX_JOURNAL_PAYLOAD_BYTES]);
    assert_eq!(
        decode_journal_frame(&frame).err(),
        Some(JournalFrameError::UnknownFrameKind { code: 9 })
    );
}

/// Memory is asked for as many entries as announced: a count is believed up to what the bytes after it
/// can hold, 33 for an outpoint or a group, 4 for a coin, 25 for a segment, and not one entry more.
#[test]
fn breaking_a_count_one_above_what_its_bytes_can_hold_is_refused() {
    let txid = [7; 32];
    let merge_commit = [6_u8; 17];
    for (before_the_count, entry_bytes) in [
        (vec![2], 33),
        (vec![1], 33),
        ([&[1, 1][..], &txid].concat(), 4),
        (merge_commit.to_vec(), 25),
    ] {
        let refusal_with = |available_bytes: usize| {
            let payload = [&before_the_count[..], &[2], &vec![0; available_bytes]].concat();
            decode_journal_frame(&frame_of(&payload)).err()
        };
        let available_bytes = 2 * entry_bytes - 1;
        let above_what_is_there = JournalFrameError::CountAboveBodyBytes {
            count: 2,
            available_bytes,
        };
        assert_eq!(refusal_with(available_bytes), Some(above_what_is_there));
        let is_count_refused = matches!(
            refusal_with(2 * entry_bytes),
            Some(JournalFrameError::CountAboveBodyBytes { .. })
        );
        assert!(!is_count_refused, "{entry_bytes} bytes for each entry");
    }
}

fn manifest() -> Manifest {
    Manifest {
        commit: commit(),
        next_file_number: 9,
        journal_file_number: 8,
        table_file_number: 1,
        merge_cursor: vec![0x40],
        segments: vec![
            SegmentEntry {
                number: SegmentNumber(2),
                lower_bound: Vec::new(),
                file_size_bytes: 4_096,
                table_file_number: 1,
            },
            SegmentEntry {
                number: SegmentNumber(5),
                lower_bound: vec![0x80, 0x01],
                file_size_bytes: 8_192,
                table_file_number: 3,
            },
        ],
        merged_through_runs: Vec::new(),
        runs: Vec::new(),
        coin_count_at_commit: None,
    }
}

/// A manifest around `body`, checksum right.
fn manifest_bytes_of(body: &[u8]) -> Vec<u8> {
    let mut bytes = MANIFEST_MAGIC.to_vec();
    bytes.extend_from_slice(&u32::try_from(body.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(body);
    bytes.extend_from_slice(&content_checksum(body).to_le_bytes());
    bytes
}

/// The body of the test manifest.
fn manifest_body() -> Vec<u8> {
    let encoded = encode_manifest(&manifest());
    encoded[12..encoded.len() - 8].to_vec()
}

#[test]
fn inverse_manifest_decodes_to_the_same_manifest() {
    assert_eq!(
        decode_manifest(&encode_manifest(&manifest())),
        Ok(manifest())
    );
}

#[test]
fn breaking_hostile_manifests_are_refused_exactly() {
    let encoded = encode_manifest(&manifest());
    let mut bad_magic = encoded.clone();
    bad_magic[0] = b'X';
    assert_eq!(decode_manifest(&bad_magic), Err(ManifestError::BadMagic));
    let mut huge = MANIFEST_MAGIC.to_vec();
    let announced_bytes = u32::try_from(MAX_MANIFEST_BODY_BYTES + 1).unwrap();
    huge.extend_from_slice(&announced_bytes.to_le_bytes());
    assert_eq!(
        decode_manifest(&huge),
        Err(ManifestError::BodyAboveBound { announced_bytes })
    );
    let mut damaged = encoded.clone();
    damaged[20] ^= 1;
    assert!(matches!(
        decode_manifest(&damaged),
        Err(ManifestError::ChecksumMismatch { .. })
    ));
    let mut trailing = encoded.clone();
    trailing.push(0);
    assert_eq!(
        decode_manifest(&trailing),
        Err(ManifestError::TrailingBytes { unread_bytes: 1 })
    );
    assert_eq!(
        decode_manifest(&encoded[..encoded.len() - 1]),
        Err(ManifestError::Truncated)
    );
}

#[test]
fn breaking_a_manifest_without_segment_is_refused() {
    let mut without_segment = manifest();
    without_segment.segments.clear();
    assert_eq!(
        decode_manifest(&encode_manifest(&without_segment)),
        Err(ManifestError::NoSegment)
    );
}

#[test]
fn breaking_manifest_with_inconsistent_segments_or_files_is_refused() {
    let mut out_of_order = manifest();
    out_of_order.segments[1].lower_bound = Vec::new();
    assert_eq!(
        decode_manifest(&encode_manifest(&out_of_order)),
        Err(ManifestError::LowerBoundLengthOutOfBounds {
            segment_position: 1,
            length_bytes: 0
        })
    );
    let mut same_bound_twice = manifest();
    let mut third = same_bound_twice.segments[1].clone();
    third.number = SegmentNumber(6);
    same_bound_twice.segments.push(third);
    assert_eq!(
        decode_manifest(&encode_manifest(&same_bound_twice)),
        Err(ManifestError::LowerBoundsOutOfOrder {
            segment_position: 2
        })
    );
    let mut reused_number = manifest();
    reused_number.segments[1].number = SegmentNumber(8);
    assert_eq!(
        decode_manifest(&encode_manifest(&reused_number)),
        Err(ManifestError::FileNumberOutOfRange { file_number: 8 })
    );
    let mut beyond_next = manifest();
    beyond_next.journal_file_number = 9;
    assert_eq!(
        decode_manifest(&encode_manifest(&beyond_next)),
        Err(ManifestError::FileNumberOutOfRange { file_number: 9 })
    );
    let mut body = manifest_body();
    body[0] = 2;
    assert_eq!(
        decode_manifest(&manifest_bytes_of(&body)),
        Err(ManifestError::UnknownVersion { found: 2 })
    );
}

/// The longest body, and the longest merge cursor, a whole key: only longer ones are refused.
#[test]
fn neutral_the_longest_manifest_and_the_longest_cursor_are_read() {
    assert_eq!(
        decode_manifest(&manifest_bytes_of(&vec![9; MAX_MANIFEST_BODY_BYTES])),
        Err(ManifestError::UnknownVersion { found: 9 })
    );
    let with_whole_key = Manifest {
        merge_cursor: vec![0x40; 36],
        ..manifest()
    };
    let encoded = encode_manifest(&with_whole_key);
    assert_eq!(decode_manifest(&encoded), Ok(with_whole_key));
}

/// The test manifest with two runs, the newest first.
fn manifest_with_runs() -> Manifest {
    let run = |sequence, coins_number, deletions_number| RunEntry {
        commit: UnitCommit {
            sequence,
            ..commit()
        },
        coins: vec![SegmentEntry {
            number: SegmentNumber(coins_number),
            lower_bound: Vec::new(),
            file_size_bytes: 1_024,
            table_file_number: 1,
        }],
        deletions_number: SegmentNumber(deletions_number),
        deletions_file_size_bytes: 512,
    };
    Manifest {
        next_file_number: 20,
        merged_through_runs: vec![0, 0],
        runs: vec![run(6, 14, 15), run(5, 10, 11)],
        coin_count_at_commit: Some(3),
        ..manifest()
    }
}

#[test]
fn inverse_a_manifest_with_runs_decodes_to_the_same_manifest() {
    let with_runs = manifest_with_runs();
    assert_eq!(decode_manifest(&encode_manifest(&with_runs)), Ok(with_runs));
}

#[test]
fn breaking_a_manifest_whose_runs_disagree_is_refused_exactly() {
    let refusal_of = |manifest: &Manifest| decode_manifest(&encode_manifest(manifest)).unwrap_err();

    let mut newest_last = manifest_with_runs();
    newest_last.runs.reverse();
    assert_eq!(
        refusal_of(&newest_last),
        ManifestError::RunsOutOfOrder { run_position: 1 }
    );

    let mut one_segment_forgotten = manifest_with_runs();
    one_segment_forgotten.merged_through_runs.pop();
    assert_eq!(
        refusal_of(&one_segment_forgotten),
        ManifestError::MergedThroughCountMismatch {
            segment_count: 2,
            merged_through_count: 1
        }
    );

    let mut cursor_too_long = manifest();
    cursor_too_long.merge_cursor = vec![0x40; 37];
    assert_eq!(
        refusal_of(&cursor_too_long),
        ManifestError::MergeCursorAboveKeySize { length_bytes: 37 }
    );
}

/// Once a run is merged, its number stays with the segments: it is written though no run is left.
#[test]
fn inverse_the_runs_merged_into_the_segments_are_kept_without_any_run() {
    let position_of_the_version = 12;
    let without_runs = Manifest {
        runs: Vec::new(),
        ..manifest_with_runs()
    };
    let merged = Manifest {
        merged_through_runs: vec![0, 7],
        ..without_runs.clone()
    };
    for written in [without_runs, merged] {
        let encoded = encode_manifest(&written);
        assert_eq!(encoded[position_of_the_version], 3);
        assert_eq!(decode_manifest(&encoded), Ok(written.clone()));
        let without_count = encode_manifest(&Manifest {
            coin_count_at_commit: None,
            ..written.clone()
        });
        let has_merged_runs = written.merged_through_runs != [0, 0];
        assert_eq!(without_count[position_of_the_version] == 3, has_merged_runs);
    }
}

/// Each run is older than the one before it by its block and by its files: one of the two is not enough.
#[test]
fn breaking_a_run_that_is_older_by_half_is_refused() {
    let mut of_the_same_block = manifest_with_runs();
    of_the_same_block.runs[1].commit.sequence = of_the_same_block.runs[0].commit.sequence;
    let mut of_newer_files = manifest_with_runs();
    of_newer_files.runs[1].deletions_number = SegmentNumber(16);
    let mut of_the_same_files = manifest_with_runs();
    of_the_same_files.runs[1].deletions_number = of_the_same_files.runs[0].deletions_number;
    for manifest in [of_the_same_block, of_newer_files, of_the_same_files] {
        assert_eq!(
            decode_manifest(&encode_manifest(&manifest)),
            Err(ManifestError::RunsOutOfOrder { run_position: 1 })
        );
    }
}

/// A run takes 61 bytes at least, a segment 25: a count is believed up to what the body can hold.
#[test]
fn breaking_a_count_one_above_what_the_body_can_hold_is_refused() {
    let without_runs = encode_manifest(&Manifest {
        runs: Vec::new(),
        ..manifest_with_runs()
    });
    let up_to_the_runs = without_runs[12..without_runs.len() - 9].to_vec();
    let up_to_the_segments = manifest_body()[..1 + 44 + 24 + 2].to_vec();
    for (before_the_count, entry_bytes) in [(up_to_the_runs, 61), (up_to_the_segments, 25)] {
        let refusal_with = |available_bytes: usize| {
            let body = [&before_the_count[..], &[2], &vec![0; available_bytes]].concat();
            decode_manifest(&manifest_bytes_of(&body)).unwrap_err()
        };
        let available_bytes = 2 * entry_bytes - 1;
        let above_what_is_there = ManifestError::CountAboveBodyBytes {
            count: 2,
            available_bytes,
        };
        assert_eq!(refusal_with(available_bytes), above_what_is_there);
        let is_count_refused = matches!(
            refusal_with(2 * entry_bytes),
            ManifestError::CountAboveBodyBytes { count: 2, .. }
        );
        assert!(!is_count_refused, "{entry_bytes} bytes for each entry");
    }
}

/// The checksum is right: only the count, or what comes after it, is wrong.
#[test]
fn breaking_a_manifest_that_announces_more_runs_than_it_holds_is_refused_before_any_loop() {
    let without_runs = Manifest {
        runs: Vec::new(),
        ..manifest_with_runs()
    };
    let encoded = encode_manifest(&without_runs);
    let mut body = encoded[12..encoded.len() - 8].to_vec();
    // The count of runs is the last byte of the body.
    *body.last_mut().unwrap() = 5;
    assert_eq!(
        decode_manifest(&manifest_bytes_of(&body)),
        Err(ManifestError::CountAboveBodyBytes {
            count: 5,
            available_bytes: 0
        })
    );

    // The count of segments follows the version, the commit, three numbers and the cursor.
    let position_of_the_segment_count = 1 + 44 + 24 + 2;
    let mut too_many_segments = manifest_body();
    too_many_segments[position_of_the_segment_count] = 100;
    let refusal = decode_manifest(&manifest_bytes_of(&too_many_segments)).unwrap_err();
    assert!(
        matches!(
            refusal,
            ManifestError::CountAboveBodyBytes { count: 100, .. }
        ),
        "{refusal:?}"
    );

    let mut followed_by_a_byte = manifest_body();
    followed_by_a_byte.push(0);
    assert_eq!(
        decode_manifest(&manifest_bytes_of(&followed_by_a_byte)),
        Err(ManifestError::TrailingBodyBytes { unread_bytes: 1 })
    );
}

fn directory_of(separators: &[&[u8]], record_sizes: &[u64]) -> PageDirectory {
    let mut directory = PageDirectory::default();
    for (separator, size) in separators.iter().zip(record_sizes) {
        directory.push_page(separator, *size);
    }
    directory
}

/// A segment file: records of zeros (their content is not read here), then the tail.
fn segment_file(directory: &PageDirectory) -> Vec<u8> {
    let records_bytes = usize::try_from(directory.records_end_bytes()).unwrap();
    let mut file = vec![0; records_bytes];
    file.extend_from_slice(&encode_segment_tail(directory));
    file
}

#[test]
fn inverse_segment_tail_decodes_to_the_same_directory() {
    let directory = directory_of(
        &[&[], &[0x10], &[0x10, 0x20], &[0xf0]],
        &[100, 4_000, 37, 1],
    );
    let file = segment_file(&directory);
    let length = u64::try_from(file.len()).unwrap();
    assert_eq!(decode_segment_tail(&file, length), Ok(directory));
}

/// The coins that a run deletes, read back from the disk: a page that is not whole keys, in their order,
/// would leave spent coins in the set.
#[test]
fn breaking_hostile_deletion_pages_are_refused_exactly() {
    let keys = [[1; 36], [2; 36], [3; 36]];
    let page = keys.concat();
    assert_eq!(checked_deletion_keys(&page), Ok(keys.to_vec()));

    assert_eq!(checked_deletion_keys(&[]), Err(DeletionPageError::Empty));
    assert_eq!(
        checked_deletion_keys(&page[..page.len() - 1]),
        Err(DeletionPageError::PartialKey { size_bytes: 107 })
    );
    for out_of_order in [[keys[0], keys[2], keys[1]], [keys[0], keys[1], keys[1]]] {
        assert_eq!(
            checked_deletion_keys(&out_of_order.concat()),
            Err(DeletionPageError::KeysOutOfOrder { key_position: 2 })
        );
    }
}

#[test]
fn breaking_hostile_segment_tails_are_refused_exactly() {
    let directory = directory_of(&[&[], &[0x10]], &[100, 200]);
    let file = segment_file(&directory);
    let length = u64::try_from(file.len()).unwrap();
    let mut bad_magic = file.clone();
    *bad_magic.last_mut().unwrap() ^= 1;
    assert_eq!(
        decode_segment_tail(&bad_magic, length),
        Err(SegmentFormatError::BadMagic)
    );
    let mut damaged = file.clone();
    damaged[301] ^= 1;
    assert!(matches!(
        decode_segment_tail(&damaged, length),
        Err(SegmentFormatError::ChecksumMismatch { .. })
    ));
    let short = &file[file.len() - SEGMENT_FOOTER_SIZE_BYTES..];
    let short_length = u64::try_from(short.len()).unwrap();
    assert!(matches!(
        decode_segment_tail(short, short_length),
        Err(SegmentFormatError::Truncated { .. })
    ));
    let missing_record_bytes = &file[1..];
    assert_eq!(
        decode_segment_tail(missing_record_bytes, length - 1),
        Err(SegmentFormatError::RecordsDoNotFillTheFile {
            records_end_bytes: 300,
            directory_offset_bytes: 299
        })
    );
}

/// The footer is right, and what is read before it is not the whole directory: the reader is told how much
/// to read.
#[test]
fn breaking_a_tail_without_its_whole_directory_says_what_it_needs() {
    let file = segment_file(&directory_of(&[&[], &[0x10]], &[100, 200]));
    let directory_bytes = file.len() - 300 - SEGMENT_FOOTER_SIZE_BYTES;
    let tail = &file[file.len() - SEGMENT_FOOTER_SIZE_BYTES - 1..];
    let as_u64 = |size: usize| u64::try_from(size).unwrap();
    assert_eq!(
        decode_segment_tail(tail, as_u64(file.len())),
        Err(SegmentFormatError::Truncated {
            needed_bytes: as_u64(directory_bytes + SEGMENT_FOOTER_SIZE_BYTES),
            file_bytes: as_u64(tail.len()),
        })
    );
}

/// Only the first page has an empty separator, and none is longer than a key.
#[test]
fn breaking_a_separator_empty_or_longer_than_a_key_is_refused() {
    for length_bytes in [0, 37] {
        let separator = vec![0x10; usize::from(length_bytes)];
        let second_page = [&[length_bytes][..], &separator, &[10]].concat();
        let directory = [&[SEGMENT_FORMAT_VERSION, 2, 0, 10][..], &second_page].concat();
        let file = segment_with_directory(&directory);
        assert_eq!(
            decode_segment_tail(&file, u64::try_from(file.len()).unwrap()),
            Err(SegmentFormatError::SeparatorLengthOutOfBounds {
                page_position: 1,
                length_bytes: u64::from(length_bytes),
            })
        );
    }
    let whole_key = segment_file(&directory_of(&[&[], &[0x10; 36]], &[10, 10]));
    let decoded = decode_segment_tail(&whole_key, u64::try_from(whole_key.len()).unwrap());
    assert_eq!(decoded.unwrap().page_count(), 2);
}

/// The largest page in the longest record, 65,536 bytes and 17 around them, is the last that is read.
#[test]
fn neutral_the_longest_page_record_is_read() {
    let longest = 65_536 + 17;
    let decoded_with = |size_bytes| {
        let file = segment_file(&directory_of(&[&[]], &[size_bytes]));
        decode_segment_tail(&file, u64::try_from(file.len()).unwrap())
    };
    assert_eq!(decoded_with(longest).unwrap().records_end_bytes(), longest);
    assert_eq!(
        decoded_with(longest + 1),
        Err(SegmentFormatError::RecordSizeOutOfBounds {
            page_position: 0,
            size_bytes: longest + 1,
        })
    );
}

/// A segment without page whose directory is `directory_bytes`, checksum and footer right.
fn segment_with_directory(directory_bytes: &[u8]) -> Vec<u8> {
    let mut file = directory_bytes.to_vec();
    file.extend(u32::try_from(directory_bytes.len()).unwrap().to_le_bytes());
    file.extend(content_checksum(directory_bytes).to_le_bytes());
    file.extend(SEGMENT_MAGIC);
    file
}

#[test]
fn breaking_a_segment_directory_that_lies_about_itself_is_refused_exactly() {
    let refusal_of = |directory_bytes: &[u8]| {
        let file = segment_with_directory(directory_bytes);
        decode_segment_tail(&file, u64::try_from(file.len()).unwrap()).unwrap_err()
    };
    let another_version = SEGMENT_FORMAT_VERSION + 1;
    assert_eq!(
        refusal_of(&[another_version, 0]),
        SegmentFormatError::UnknownVersion {
            found: Some(another_version)
        }
    );
    assert_eq!(
        refusal_of(&[SEGMENT_FORMAT_VERSION, 100]),
        SegmentFormatError::CountAboveDirectoryBytes {
            count: 100,
            available_bytes: 0
        }
    );
    assert_eq!(
        refusal_of(&[SEGMENT_FORMAT_VERSION, 0, 0xee]),
        SegmentFormatError::TrailingDirectoryBytes { unread_bytes: 1 }
    );

    // The footer announces a directory longer than the file.
    let mut file = segment_with_directory(&[SEGMENT_FORMAT_VERSION, 0]);
    file[2..6].copy_from_slice(&1_000_u32.to_le_bytes());
    let file_bytes = u64::try_from(file.len()).unwrap();
    assert_eq!(
        decode_segment_tail(&file, file_bytes),
        Err(SegmentFormatError::Truncated {
            needed_bytes: 1_000 + u64::try_from(SEGMENT_FOOTER_SIZE_BYTES).unwrap(),
            file_bytes
        })
    );
}

#[test]
fn breaking_segment_directories_out_of_order_or_out_of_bounds_are_refused() {
    let unordered = directory_of(&[&[], &[0x20], &[0x10, 0xff]], &[10, 10, 10]);
    let file = segment_file(&unordered);
    assert_eq!(
        decode_segment_tail(&file, u64::try_from(file.len()).unwrap()),
        Err(SegmentFormatError::SeparatorsOutOfOrder { page_position: 2 })
    );
    let first_not_empty = directory_of(&[&[0x01]], &[10]);
    let first_file = segment_file(&first_not_empty);
    assert_eq!(
        decode_segment_tail(&first_file, u64::try_from(first_file.len()).unwrap()),
        Err(SegmentFormatError::SeparatorLengthOutOfBounds {
            page_position: 0,
            length_bytes: 1
        })
    );
    let empty_record = directory_of(&[&[]], &[0]);
    let empty_file = segment_file(&empty_record);
    assert_eq!(
        decode_segment_tail(&empty_file, u64::try_from(empty_file.len()).unwrap()),
        Err(SegmentFormatError::RecordSizeOutOfBounds {
            page_position: 0,
            size_bytes: 0
        })
    );
}

#[test]
fn neutral_an_empty_segment_has_a_directory_and_no_page() {
    let directory = PageDirectory::default();
    let file = segment_file(&directory);
    let decoded = decode_segment_tail(&file, u64::try_from(file.len()).unwrap()).unwrap();
    assert_eq!(decoded.page_count(), 0);
    assert_eq!(decoded.page_for(&[0; 36]), None);
}

#[test]
fn passing_a_key_is_routed_to_the_page_whose_separator_admits_it_last() {
    let directory = directory_of(&[&[], &[0x10], &[0x10, 0x20], &[0xf0]], &[1, 1, 1, 1]);
    let key_with = |first: u8, second: u8| {
        let mut key = [0_u8; 36];
        key[0] = first;
        key[1] = second;
        key
    };
    assert_eq!(directory.page_for(&key_with(0x00, 0x00)), Some(0));
    assert_eq!(directory.page_for(&key_with(0x10, 0x1f)), Some(1));
    assert_eq!(directory.page_for(&key_with(0x10, 0x20)), Some(2));
    assert_eq!(directory.page_for(&key_with(0xef, 0xff)), Some(2));
    assert_eq!(directory.page_for(&key_with(0xff, 0xff)), Some(3));
}

/// A merge record decodes to the effect and the commit it was written from, its lists in replay
/// order.
#[test]
fn inverse_a_merge_record_decodes_to_its_effect_and_commit() {
    let effect = MergeEffect {
        young_removals: vec![outpoint(1, 0), outpoint(1, 1)],
        tombstone_removals: vec![outpoint(2, 3)],
        tombstone_additions: vec![outpoint(4, 0)],
    };
    let commit = MergeCommit {
        follows_sequence: 42,
        replaced_segment: SegmentNumber(9),
        replacements: vec![
            SegmentEntry {
                number: SegmentNumber(12),
                lower_bound: vec![0x40],
                file_size_bytes: 4_096,
                table_file_number: 1,
            },
            SegmentEntry {
                number: SegmentNumber(13),
                lower_bound: vec![0x41, 0x07],
                file_size_bytes: 8_192,
                table_file_number: 1,
            },
        ],
    };
    let frames = decode_all(&encode_merge_record(&effect, &commit));
    assert_eq!(
        frames,
        vec![
            JournalFrame::YoungRemovals(effect.young_removals.clone()),
            JournalFrame::TombstoneRemovals(effect.tombstone_removals.clone()),
            JournalFrame::Tombstones(effect.tombstone_additions.clone()),
            JournalFrame::MergeCommit(commit),
        ]
    );
}

/// A segment may start at a whole key, as when it was cut between two outputs of one transaction.
#[test]
fn neutral_a_replacement_that_starts_at_a_whole_key_is_read() {
    let commit = MergeCommit {
        follows_sequence: 42,
        replaced_segment: SegmentNumber(9),
        replacements: vec![SegmentEntry {
            number: SegmentNumber(12),
            lower_bound: vec![0x40; 36],
            file_size_bytes: 4_096,
            table_file_number: 1,
        }],
    };
    let frames = decode_all(&encode_merge_record(&MergeEffect::default(), &commit));
    assert_eq!(frames, vec![JournalFrame::MergeCommit(commit)]);
}

#[test]
fn inverse_a_continuation_header_decodes_to_its_first_sequence() {
    let header = encode_continuation_header(980_265);
    assert_eq!(
        decode_journal_frame(&header).unwrap(),
        (
            JournalFrame::Continuation {
                first_sequence: 980_265
            },
            header.len()
        )
    );
}

/// The body of a merge commit frame: follows sequence, replaced segment, then `rest`.
fn merge_commit_frame(rest: &[u8]) -> Vec<u8> {
    let mut payload = vec![6];
    payload.extend_from_slice(&42_u64.to_le_bytes());
    payload.extend_from_slice(&9_u64.to_le_bytes());
    payload.extend_from_slice(rest);
    frame_of(&payload)
}

#[test]
fn breaking_hostile_merge_commits_and_headers_are_refused_exactly() {
    assert_eq!(
        decode_journal_frame(&merge_commit_frame(&[0])).err(),
        Some(JournalFrameError::NoReplacement)
    );
    let mut long_bound = vec![1];
    long_bound.extend_from_slice(&12_u64.to_le_bytes());
    long_bound.push(37);
    long_bound.extend_from_slice(&[0xaa; 37 + 16]);
    assert_eq!(
        decode_journal_frame(&merge_commit_frame(&long_bound)).err(),
        Some(JournalFrameError::LowerBoundAboveKeySize { length_bytes: 37 })
    );
    assert_eq!(
        decode_journal_frame(&merge_commit_frame(&[5])).err(),
        Some(JournalFrameError::CountAboveBodyBytes {
            count: 5,
            available_bytes: 0
        })
    );
    assert_eq!(
        decode_journal_frame(&frame_of(&[6, 1, 2, 3])).err(),
        Some(JournalFrameError::BodyTruncated)
    );
    assert_eq!(
        decode_journal_frame(&frame_of(&[7, 1, 2])).err(),
        Some(JournalFrameError::BodyTruncated)
    );
}
