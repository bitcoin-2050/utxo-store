// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Every error says which file, page or coin is wrong and with which values, and is a standard
//! error, so that it goes through `Box<dyn Error>`.

use std::error::Error;
use std::io;
use std::path::PathBuf;

use bitcoin2050_utxo_store::error::{
    AmountError, CensusSpillError, CoinPageDecodeError, CoinPageEncodeError, ContainerError,
    ContentKind, DeletionPageError, JournalEncodeError, JournalFrameError, KeyFileError,
    Leb128Error, ManifestError, MergeRecordFault, OutputScriptKind, PayloadSizeMismatch,
    RecordError, ScriptId, ScriptTableError, SegmentFormatError, SegmentNumber,
};
use bitcoin2050_utxo_store::{ApplyError, EngineError, OutPoint};

const SEGMENT: SegmentNumber = SegmentNumber(7);
const COIN: OutPoint = OutPoint {
    txid: [0xab; 32],
    output_index: 3,
};
const ABOVE_MAX_MONEY: AmountError = AmountError::AboveMaxMoney {
    amount_sats: 2_100_000_000_000_001,
};
const WRONG_SCRIPT: PayloadSizeMismatch = PayloadSizeMismatch {
    kind: OutputScriptKind::PayToPublicKeyHash,
    size_bytes: 19,
};
const DAMAGED: &str = "damaged: checksum 0x00000000000000ff where 0x0000000000000001 is written";

fn assert_texts(cases: &[(&dyn Error, &str)]) {
    for (error, expected_text) in cases {
        assert_eq!(error.to_string(), *expected_text);
    }
}

fn path() -> PathBuf {
    PathBuf::from("/store/file")
}

fn shown(coin: &OutPoint, after: &str) -> String {
    format!("coin {coin}: {after}")
}

#[test]
fn derived_a_block_that_does_not_apply_says_which_output_is_wrong() {
    assert_texts(&[
        (
            &ApplyError::DuplicateCoin {
                outpoint: COIN,
                transaction_position: 12,
            },
            &format!("transaction 12 creates {COIN}, which is already unspent"),
        ),
        (
            &ApplyError::AmountAboveMaxMoney {
                outpoint: COIN,
                amount_sats: 9,
            },
            &format!("output {COIN} of 9 satoshis, above 21 million coins"),
        ),
        (
            &ApplyError::UndoMismatch { outpoint: COIN },
            &format!("the undo data does not match the set at {COIN}"),
        ),
        (
            &ApplyError::Storage {
                description: "no room".to_owned(),
            },
            "storage: no room",
        ),
    ]);
}

#[test]
fn derived_a_file_that_does_not_open_is_named() {
    let bound = EngineError::FileAboveBound {
        path: path(),
        size_bytes: 9,
        bound_bytes: 8,
    };
    let system = EngineError::FileSystem {
        operation: "reading",
        path: path(),
        kind: io::ErrorKind::NotFound,
        message: "not there".to_owned(),
    };
    let key = KeyFileError::RandomSourceFailed;
    assert_texts(&[
        (&system, "reading /store/file: not there"),
        (
            &EngineError::DirectoryNotEmpty { path: path() },
            "/store/file already holds files",
        ),
        (
            &bound,
            "/store/file is 9 bytes long, more than the 8 ever written",
        ),
        (
            &EngineError::DirectoryLocked { path: path() },
            "/store/file is open already, in this program or in another",
        ),
        (
            &EngineError::NoManifest { path: path() },
            "/store/file holds no store",
        ),
        (
            &EngineError::ManifestMissing { path: path() },
            "/store/file holds the files of a store, without the one named MANIFEST: put a whole copy back",
        ),
        (
            &EngineError::ObfuscationKeyMissing { path: path() },
            "the files are masked and their key, /store/file, is gone",
        ),
        (&EngineError::ObfuscationKey(key.clone()), &key.to_string()),
        (
            &EngineError::DeletingNamedFile {
                step: "a merge",
                path: path(),
            },
            "a merge was about to delete /store/file, which the manifest names",
        ),
        (
            &CensusSpillError::RunFile {
                path: path(),
                operation: "writing",
                kind: io::ErrorKind::StorageFull,
            },
            "writing /store/file: no storage space",
        ),
    ]);
}

#[test]
fn derived_a_load_that_does_not_match_its_manifest_says_both_sides() {
    assert_texts(&[
        (
            &EngineError::AdoptedSegmentsMismatch {
                adopted_count: 2,
                named_count: 3,
            },
            "the load wrote 2 segments, the manifest names 3",
        ),
        (
            &EngineError::AdoptedSegmentNumber {
                adopted: SEGMENT,
                named: SegmentNumber(8),
            },
            "the load wrote segment 7 where the manifest names 8",
        ),
        (
            &EngineError::AdoptedTableMismatch {
                adopted: 2,
                named: 3,
            },
            "the load wrote script table 2, the manifest names 3",
        ),
        (
            &EngineError::AdoptedTableFileSize {
                number: 2,
                expected_bytes: 10,
                found_bytes: 9,
            },
            "script table 2 is 9 bytes long, 10 were written",
        ),
        (
            &EngineError::SegmentFileSize {
                number: SEGMENT,
                expected_bytes: 10,
                found_bytes: 9,
            },
            "segment 7 is 9 bytes long, 10 were written",
        ),
    ]);
}

#[test]
fn derived_a_page_that_does_not_read_is_told_with_its_place() {
    let record = RecordError::UnknownContentKind { code: 9 };
    assert_texts(&[
        (
            &EngineError::PageRecord {
                number: SEGMENT,
                page_position: 3,
                error: record,
            },
            "segment 7, page 3: unknown page content 9",
        ),
        (
            &EngineError::DeletionPage {
                number: SEGMENT,
                page_position: 3,
                error: DeletionPageError::Empty,
            },
            "deletion list 7, page 3: no key",
        ),
        (
            &EngineError::PageOutOfOrder {
                number: SEGMENT,
                page_position: 3,
            },
            "segment 7, page 3: coins out of order or out of its range",
        ),
        (
            &DeletionPageError::PartialKey { size_bytes: 37 },
            "37 bytes are not whole coin keys",
        ),
        (
            &DeletionPageError::KeysOutOfOrder { key_position: 5 },
            "key 5 is not after the one before",
        ),
    ]);
}

#[test]
fn derived_a_part_of_the_store_is_named_before_its_error() {
    let journal = JournalEncodeError::ScriptAboveMaxSize {
        outpoint: COIN,
        size_bytes: 10_001,
    };
    let journal_text = shown(&COIN, "a script of 10001 bytes, which nobody can spend");
    assert_texts(&[
        (
            &EngineError::Manifest(ManifestError::NoSegment),
            "manifest: it names no segment",
        ),
        (
            &EngineError::PageEncode(CoinPageEncodeError::PageAboveMaxSize { size_bytes: 9 }),
            "coins not written: a page of 9 bytes, too large",
        ),
        (
            &EngineError::Table(ScriptTableError::Truncated),
            "script table: a script ends early",
        ),
        (
            &EngineError::TableFile {
                description: "cut".to_owned(),
            },
            "script table file: cut",
        ),
        (
            &EngineError::JournalEncode(journal),
            &format!("journal: {journal_text}"),
        ),
        (
            &EngineError::Apply(ApplyError::UndoMismatch { outpoint: COIN }),
            &format!("the undo data does not match the set at {COIN}"),
        ),
        (
            &EngineError::InvalidMergeRecord {
                replaced_segment: SEGMENT,
                fault: MergeRecordFault::UnknownSegment,
            },
            "the journal replaces segment 7 wrongly: the store has no such segment",
        ),
    ]);
}

#[test]
fn derived_a_load_that_refuses_a_coin_says_what_to_change() {
    assert_texts(&[(
        &EngineError::CoinNeverSpendable { outpoint: COIN },
        &format!(
            "what {COIN} holds begins with the byte 0x6a, the letter j: that marks a coin that nobody can spend, and no \
             store keeps one. Put a byte of yours before it"
        ),
    )]);
}

#[test]
fn derived_a_store_that_stops_says_why() {
    let next = OutPoint {
        output_index: 2,
        ..COIN
    };
    assert_texts(&[
        (
            &EngineError::CheckpointUnitMissing {
                expected_sequence: 4,
            },
            "the journal does not hold unit 4, which the manifest names",
        ),
        (
            &EngineError::KeysOutOfOrder {
                previous: COIN,
                next,
            },
            &format!("{next} given after {COIN}: not in key order"),
        ),
        (
            &EngineError::InconsistentMerge { outpoint: COIN },
            &format!("the layers of the store do not agree on {COIN}"),
        ),
        (
            &EngineError::Stopped {
                first_failure: "no room".to_owned(),
            },
            "the store stopped, open it again: no room",
        ),
        (
            &EngineError::FileNumbersExhausted,
            "no file number is left for a new file",
        ),
        (
            &EngineError::WalkStopped {
                reason: "asked".to_owned(),
            },
            "walk stopped: asked",
        ),
        (
            &EngineError::MaintenanceVanished,
            "the maintenance thread ended without a reason",
        ),
        (
            &EngineError::MaintenanceOutOfStep { segment: SEGMENT },
            "the maintenance thread has another view of segment 7",
        ),
        (
            &EngineError::RunsWithoutTheirPolicy { runs: 2 },
            "the store holds 2 sorted runs: open it with YoungZonePolicy::SortedRuns",
        ),
        (
            &EngineError::RunWriteWithoutItsPolicy,
            "a run is written only with YoungZonePolicy::SortedRuns",
        ),
    ]);
}

#[test]
fn derived_a_record_that_does_not_open_says_why() {
    let checksum = RecordError::ChecksumMismatch {
        stored: 1,
        computed: 0xff,
    };
    assert_texts(&[
        (
            &RecordError::Truncated {
                needed_bytes: 8,
                available_bytes: 3,
            },
            "the page record ends early: 8 bytes needed, 3 left",
        ),
        (
            &RecordError::UnknownRecordVersion { found: 9 },
            "not a page record: its first byte is 9",
        ),
        (
            &RecordError::UnknownCompression { code: 9 },
            "unknown page compression 9",
        ),
        (
            &RecordError::SizeField(Leb128Error::Truncated),
            &format!("size of the page: {}", Leb128Error::Truncated),
        ),
        (
            &RecordError::ContentSizeAboveBound {
                announced_bytes: 9,
                bound_bytes: 8,
            },
            "a page of 9 bytes, larger than the largest (8)",
        ),
        (
            &RecordError::SizeMismatch {
                content_bytes: 9,
                payload_bytes: 8,
            },
            "a page of 9 bytes and of 8 bytes at once",
        ),
        (
            &RecordError::TrailingBytes { unread_bytes: 2 },
            "2 bytes after the checksum of the page",
        ),
        (&checksum, &DAMAGED.replace("damaged", "damaged page")),
    ]);
}

#[test]
fn derived_a_page_of_the_other_content_says_what_it_holds() {
    for (kind, found) in [
        (ContentKind::CoinPage, "coins"),
        (ContentKind::DeletionPage, "deletions"),
    ] {
        assert_texts(&[(
            &RecordError::UnexpectedContent { kind },
            &format!("the page holds {found}, which is not what is read here"),
        )]);
    }
}

#[test]
fn derived_a_page_of_coins_says_what_is_wrong_in_it() {
    let other_format = ContainerError::UnknownFormatVersion {
        found: 9,
        expected: 1,
    };
    assert_texts(&[
        (
            &CoinPageEncodeError::Amount {
                outpoint: COIN,
                error: ABOVE_MAX_MONEY,
            },
            &shown(&COIN, &ABOVE_MAX_MONEY.to_string()),
        ),
        (
            &CoinPageEncodeError::ScriptAboveMaxSize {
                outpoint: COIN,
                size_bytes: 10_001,
            },
            &shown(&COIN, "a script of 10001 bytes, which nobody can spend"),
        ),
        (
            &CoinPageDecodeError::Container(other_format),
            &other_format.to_string(),
        ),
        (
            &CoinPageDecodeError::EmptyGroup,
            "a transaction without a coin",
        ),
        (
            &CoinPageDecodeError::UnknownOutputScriptKind { code: 99 },
            "unknown script kind 99",
        ),
        (
            &CoinPageDecodeError::HeightAboveU32 { height_code: 99 },
            "height code 99 is above any height",
        ),
        (
            &CoinPageDecodeError::Script(WRONG_SCRIPT),
            &WRONG_SCRIPT.to_string(),
        ),
        (
            &CoinPageDecodeError::Amount(ABOVE_MAX_MONEY),
            &ABOVE_MAX_MONEY.to_string(),
        ),
        (
            &CoinPageDecodeError::ScriptAboveMaxSize { size_bytes: 10_001 },
            "a script of 10001 bytes, too large",
        ),
        (
            &CoinPageDecodeError::SharedScriptWithoutTable { entry_number: 4 },
            "script 4 of the table, and no table is given",
        ),
    ]);
}

#[test]
fn derived_a_frame_of_the_journal_says_what_is_wrong_in_it() {
    assert_texts(&[
        (
            &JournalEncodeError::Amount {
                outpoint: COIN,
                error: ABOVE_MAX_MONEY,
            },
            &shown(&COIN, &ABOVE_MAX_MONEY.to_string()),
        ),
        (
            &JournalFrameError::Truncated {
                needed_bytes: 8,
                available_bytes: 3,
            },
            "a frame ends early: 8 bytes needed, 3 left",
        ),
        (
            &JournalFrameError::PayloadSizeOutOfBounds { announced_bytes: 0 },
            "a frame of 0 bytes is never written",
        ),
        (
            &JournalFrameError::ChecksumMismatch {
                stored: 1,
                computed: 0xff,
            },
            DAMAGED,
        ),
        (
            &JournalFrameError::UnknownFrameKind { code: 9 },
            "unknown frame kind 9",
        ),
        (
            &JournalFrameError::CountAboveBodyBytes {
                count: 9,
                available_bytes: 8,
            },
            "a list of 9 entries in 8 bytes",
        ),
    ]);
}

#[test]
fn derived_an_entry_of_the_journal_says_what_is_wrong_in_it() {
    let size_field = Leb128Error::Truncated;
    assert_texts(&[
        (
            &JournalFrameError::Leb128(size_field),
            &size_field.to_string(),
        ),
        (
            &JournalFrameError::EmptyGroup,
            "a transaction without a coin",
        ),
        (&JournalFrameError::BodyTruncated, "an entry ends early"),
        (
            &JournalFrameError::TrailingBodyBytes { unread_bytes: 2 },
            "2 bytes after the last entry",
        ),
        (
            &JournalFrameError::ValueAboveU32 { value: 9 },
            "9 is above any height and any output index",
        ),
        (
            &JournalFrameError::Script(WRONG_SCRIPT),
            &WRONG_SCRIPT.to_string(),
        ),
        (
            &JournalFrameError::Amount(ABOVE_MAX_MONEY),
            &ABOVE_MAX_MONEY.to_string(),
        ),
        (
            &JournalFrameError::UnknownScriptKind { code: 99 },
            "unknown script kind 99",
        ),
        (
            &JournalFrameError::ScriptAboveMaxSize { size_bytes: 10_001 },
            "a script of 10001 bytes, too large",
        ),
        (
            &JournalFrameError::NoReplacement,
            "a merge replaces a segment by none",
        ),
        (
            &JournalFrameError::LowerBoundAboveKeySize { length_bytes: 37 },
            "a segment starts at a key of 37 bytes, too long",
        ),
    ]);
}

#[test]
fn derived_a_manifest_that_does_not_read_says_why() {
    let size_field = Leb128Error::Truncated;
    assert_texts(&[
        (&ManifestError::Truncated, "it ends early"),
        (&ManifestError::BadMagic, "not a manifest"),
        (
            &ManifestError::BodyAboveBound { announced_bytes: 9 },
            "9 bytes, too large",
        ),
        (
            &ManifestError::ChecksumMismatch {
                stored: 1,
                computed: 0xff,
            },
            DAMAGED,
        ),
        (
            &ManifestError::TrailingBytes { unread_bytes: 2 },
            "2 bytes after its checksum",
        ),
        (
            &ManifestError::UnknownVersion { found: 9 },
            "unknown format 9",
        ),
        (&ManifestError::Leb128(size_field), &size_field.to_string()),
        (
            &ManifestError::CountAboveBodyBytes {
                count: 9,
                available_bytes: 8,
            },
            "a list of 9 entries in 8 bytes",
        ),
        (
            &ManifestError::TrailingBodyBytes { unread_bytes: 2 },
            "2 bytes after its last entry",
        ),
    ]);
}

#[test]
fn derived_a_manifest_that_contradicts_itself_says_where() {
    assert_texts(&[
        (
            &ManifestError::LowerBoundLengthOutOfBounds {
                segment_position: 1,
                length_bytes: 37,
            },
            "segment 1 starts at a key of 37 bytes",
        ),
        (
            &ManifestError::MergeCursorAboveKeySize { length_bytes: 37 },
            "the merges stand at a key of 37 bytes, too long",
        ),
        (
            &ManifestError::LowerBoundsOutOfOrder {
                segment_position: 1,
            },
            "segment 1 does not start after the one before",
        ),
        (
            &ManifestError::MergedThroughCountMismatch {
                segment_count: 2,
                merged_through_count: 3,
            },
            "the merges of 3 segments, and 2 segments",
        ),
        (
            &ManifestError::RunsOutOfOrder { run_position: 1 },
            "run 1 is not older than the one before",
        ),
        (
            &ManifestError::FileNumberOutOfRange { file_number: 9 },
            "file number 9 is used twice, or was never given",
        ),
        (
            &MergeRecordFault::LowerBoundMismatch,
            "the first new segment does not start where it started",
        ),
        (
            &MergeRecordFault::BoundsOutOfOrder,
            "the new segments are out of order",
        ),
        (
            &MergeRecordFault::NumberInUse,
            "a new segment has the number of another",
        ),
    ]);
}

#[test]
fn derived_a_segment_that_does_not_open_says_why() {
    let size_field = Leb128Error::Truncated;
    assert_texts(&[
        (
            &SegmentFormatError::Truncated {
                needed_bytes: 9,
                file_bytes: 8,
            },
            "a file of 8 bytes, 9 needed",
        ),
        (&SegmentFormatError::BadMagic, "not a file of the store"),
        (
            &SegmentFormatError::UnknownVersion { found: Some(9) },
            "unknown format 9",
        ),
        (
            &SegmentFormatError::UnknownVersion { found: None },
            "empty, without its format",
        ),
        (
            &SegmentFormatError::Leb128(size_field),
            &size_field.to_string(),
        ),
        (
            &SegmentFormatError::DirectoryTruncated,
            "the list of the pages ends early",
        ),
        (
            &SegmentFormatError::TrailingDirectoryBytes { unread_bytes: 2 },
            "2 bytes after the list of the pages",
        ),
    ]);
}

#[test]
fn derived_a_list_of_pages_that_is_wrong_says_where() {
    let page_position = 3;
    assert_texts(&[
        (
            &SegmentFormatError::CountAboveDirectoryBytes {
                count: 9,
                available_bytes: 8,
            },
            "a list of 9 pages in 8 bytes",
        ),
        (
            &SegmentFormatError::SeparatorLengthOutOfBounds {
                page_position,
                length_bytes: 37,
            },
            "page 3 starts at a key of 37 bytes",
        ),
        (
            &SegmentFormatError::SeparatorsOutOfOrder { page_position },
            "page 3 does not start after the one before",
        ),
        (
            &SegmentFormatError::RecordSizeOutOfBounds {
                page_position,
                size_bytes: 9,
            },
            "page 3 of 9 bytes is never written",
        ),
        (
            &SegmentFormatError::RecordsDoNotFillTheFile {
                records_end_bytes: 9,
                directory_offset_bytes: 8,
            },
            "the pages end at byte 9, their list starts at byte 8",
        ),
        (
            &SegmentFormatError::PaddingNotEmpty { page_position },
            "bytes before page 3 are not zeros",
        ),
    ]);
}

#[test]
fn derived_a_table_of_scripts_says_what_is_wrong_in_it() {
    let size_field = Leb128Error::Truncated;
    assert_texts(&[
        (&ScriptTableError::Full, "no more than 4294967295 scripts"),
        (
            &ScriptTableError::ScriptAboveMaxSize { size_bytes: 10_001 },
            "a script of 10001 bytes, too large",
        ),
        (
            &ScriptTableError::PayloadSizeMismatch {
                kind: OutputScriptKind::PayToPublicKeyHash,
                size_bytes: 19,
            },
            "a script of kind PayToPublicKeyHash kept in 19 bytes",
        ),
        (
            &ScriptTableError::UnknownFormatVersion { found: Some(9) },
            "unknown format 9",
        ),
        (
            &ScriptTableError::Leb128(size_field),
            &size_field.to_string(),
        ),
        (
            &ScriptTableError::CountAboveTableBytes {
                count: 9,
                available_bytes: 8,
            },
            "a list of 9 scripts in 8 bytes",
        ),
        (
            &ScriptTableError::UnknownKind { code: 99 },
            "unknown script kind 99",
        ),
        (
            &ScriptTableError::TrailingBytes { unread_bytes: 2 },
            "2 bytes after the last script",
        ),
        (
            &ScriptTableError::DuplicateEntry {
                script_id: ScriptId(4),
            },
            "script 4 is there twice",
        ),
        (
            &ScriptTableError::BytesAboveStartWidth { size_bytes: 9 },
            "9 bytes of scripts, above 4 GiB",
        ),
    ]);
}

#[test]
fn derived_a_run_that_must_not_be_written_says_why() {
    assert_texts(&[(
        &EngineError::RunSourceNotReady {
            reason: "the blocks are not on the disk".to_owned(),
        },
        "the run must not be written: the blocks are not on the disk",
    )]);
}
