// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Frames that are whole and well sealed, but cannot be where they are: replay stops before the
//! first of them, says which it was, and the store opens on the last unit before it.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use bitcoin2050_utxo_store::error::{
    JournalFault, JournalFrameError, MisplacedFrame, SegmentNumber, TailReason,
};
use bitcoin2050_utxo_store::test_support::{
    MergeCommit, MergeEffect, SegmentEntry, StoredCoin, UnitDelta, encode_continuation_header,
    encode_merge_record, encode_synced, encode_unit,
};
use bitcoin2050_utxo_store::{
    BlockTag, Coin, DamagedJournal, Durability, EngineError, FileObfuscation, OutPoint, PageStore,
    PageStoreOptions, RecoveryReport, UnitCommit,
};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, as_list, files_with_extension, load_engine,
    only_journal_path, overwrite_at, size_of_file, small_options, walk,
};

const INITIAL_COINS: usize = 200;
/// The unit the journal ends with before anything is added to it.
const LAST_SEQUENCE: u64 = 2;
const SOME_OUTPUT: OutPoint = OutPoint {
    txid: [7; 32],
    output_index: 0,
};

/// A store of two blocks, closed, whose journal is in clear and has never been cut.
struct ClosedStore {
    directory: TestDirectory,
    journal: PathBuf,
    coins: Vec<(OutPoint, Coin)>,
}

fn options() -> PageStoreOptions {
    let mut options = small_options();
    options.checkpoint_interval_units = 1_000;
    options
}

impl ClosedStore {
    fn of_two_blocks(name: &str) -> ClosedStore {
        let directory = TestDirectory::new(name);
        let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
        let mut store = load_engine(directory.path(), &generator, options());
        for _ in 0..LAST_SEQUENCE {
            let (changes, tag, _) = generator.next_block();
            store.apply_block_at(&changes, tag).unwrap();
        }
        store.flush().unwrap();
        drop(store);
        ClosedStore {
            journal: only_journal_path(directory.path()),
            directory,
            coins: as_list(&generator.sorted_set),
        }
    }

    /// Opens the store with `frames` at the end of its journal: they change nothing in the set, and
    /// are cut from the file.
    fn assert_stopped_by(&self, frames: &[u8], expected: &TailReason) {
        let length_before = std::fs::metadata(&self.journal).unwrap().len();
        append(&self.journal, frames);
        let (store, report) = self.open().unwrap();
        let dropped_bytes = u64::try_from(frames.len()).unwrap();
        let expected_tail = Some((dropped_bytes, expected.clone()));
        assert_eq!(report.journal.dropped_tail, expected_tail);
        assert_eq!(store.last_commit().sequence, LAST_SEQUENCE);
        assert_eq!(walk(&store), self.coins, "{expected:?}");
        drop(store);
        let length_after = std::fs::metadata(&self.journal).unwrap().len();
        assert_eq!(length_after, length_before, "{expected:?}");
    }

    fn open(&self) -> Result<(PageStore, RecoveryReport), EngineError> {
        PageStore::open(self.directory.path(), options())
    }
}

fn append(path: &Path, bytes: &[u8]) {
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
}

fn unit(sequence: u64, delta: &UnitDelta) -> Vec<u8> {
    let tag = BlockTag {
        height: 3,
        block_hash: [3; 32],
    };
    encode_unit(delta, UnitCommit { sequence, tag }).unwrap()
}

fn merge_commit(follows_sequence: u64) -> MergeCommit {
    let replacement = SegmentEntry {
        number: SegmentNumber(1_000),
        lower_bound: Vec::new(),
        file_size_bytes: 0,
        table_file_number: 0,
    };
    MergeCommit {
        follows_sequence,
        replaced_segment: SegmentNumber(999),
        replacements: vec![replacement],
    }
}

/// The frames of `with_commit` without the last one, which `last_frame` makes.
fn without_its_commit(with_commit: &[u8], last_frame: &[u8]) -> Vec<u8> {
    let frames = with_commit.strip_suffix(last_frame).unwrap();
    frames.to_vec()
}

#[test]
fn breaking_a_unit_that_skips_or_repeats_a_sequence_is_dropped() {
    let store = ClosedStore::of_two_blocks("sequence");
    for found in [LAST_SEQUENCE, LAST_SEQUENCE + 2, u64::MAX] {
        let expected = TailReason::SequenceGap {
            expected: LAST_SEQUENCE + 1,
            found,
        };
        store.assert_stopped_by(&unit(found, &UnitDelta::default()), &expected);
    }
}

#[test]
fn breaking_a_unit_without_its_end_is_dropped() {
    let delta = UnitDelta {
        young_removals: vec![SOME_OUTPUT],
        ..UnitDelta::default()
    };
    let next = LAST_SEQUENCE + 1;
    let frames = without_its_commit(&unit(next, &delta), &unit(next, &UnitDelta::default()));
    let store = ClosedStore::of_two_blocks("no-commit");
    store.assert_stopped_by(&frames, &TailReason::UnitWithoutCommit);
}

/// Only a merge removes tombstones, and only a block's unit brings coins.
#[test]
fn breaking_a_frame_of_the_other_record_is_dropped() {
    let store = ClosedStore::of_two_blocks("other-record");
    let next = LAST_SEQUENCE + 1;
    let end_of_unit = unit(next, &UnitDelta::default());
    let end_of_merge = encode_merge_record(&MergeEffect::default(), &merge_commit(LAST_SEQUENCE));

    let removals = MergeEffect {
        tombstone_removals: vec![SOME_OUTPUT],
        ..MergeEffect::default()
    };
    let record = encode_merge_record(&removals, &merge_commit(LAST_SEQUENCE));
    let removals_in_a_unit = [
        without_its_commit(&record, &end_of_merge),
        end_of_unit.clone(),
    ];
    let of_a_merge = TailReason::Misplaced(MisplacedFrame::TombstoneRemovalsInUnit);
    store.assert_stopped_by(&removals_in_a_unit.concat(), &of_a_merge);

    let coins = UnitDelta {
        young_coins: vec![StoredCoin {
            outpoint: SOME_OUTPUT,
            coin: store.coins[0].1.clone(),
        }],
        ..UnitDelta::default()
    };
    let coins_in_a_merge = [
        without_its_commit(&unit(next, &coins), &end_of_unit),
        end_of_merge,
    ];
    let of_a_unit = TailReason::Misplaced(MisplacedFrame::YoungCoinsInMergeRecord);
    store.assert_stopped_by(&coins_in_a_merge.concat(), &of_a_unit);
}

#[test]
fn breaking_a_merge_of_another_moment_is_dropped() {
    let store = ClosedStore::of_two_blocks("merge-sequence");
    for follows_sequence in [LAST_SEQUENCE - 1, LAST_SEQUENCE + 1] {
        let record = encode_merge_record(&MergeEffect::default(), &merge_commit(follows_sequence));
        let expected = TailReason::Misplaced(MisplacedFrame::MergeOutOfSequence {
            last_sequence: LAST_SEQUENCE,
            follows_sequence,
        });
        store.assert_stopped_by(&record, &expected);
    }
}

/// The header of a continued journal starts a file, and stands nowhere else.
#[test]
fn breaking_a_continuation_inside_a_file_is_dropped() {
    let store = ClosedStore::of_two_blocks("continuation-inside");
    let expected = TailReason::Misplaced(MisplacedFrame::ContinuationInsideFile);
    store.assert_stopped_by(&encode_continuation_header(LAST_SEQUENCE + 1), &expected);
}

/// What a frame out of place stops is never the whole journal: a base that starts with one holds no
/// unit, and the store does not open.
#[test]
fn breaking_a_base_that_starts_with_a_merge_does_not_open() {
    let store = ClosedStore::of_two_blocks("merge-first");
    let units = std::fs::read(&store.journal).unwrap();
    let record = encode_merge_record(&MergeEffect::default(), &merge_commit(0));
    std::fs::write(&store.journal, [record, units].concat()).unwrap();
    let expected = EngineError::CheckpointUnitMissing {
        expected_sequence: 0,
    };
    assert_eq!(store.open().err(), Some(expected));
}

/// A continued journal that starts after a unit nobody has is dropped with all it holds.
#[test]
fn breaking_a_continuation_after_a_missing_unit_is_dropped() {
    let store = ClosedStore::of_two_blocks("continuation-gap");
    let first_sequence = LAST_SEQUENCE + 2;
    let continuation = store.directory.path().join("00000000000003e8.journal");
    let frames = [
        encode_continuation_header(first_sequence),
        unit(first_sequence, &UnitDelta::default()),
    ]
    .concat();
    std::fs::write(&continuation, &frames).unwrap();

    let (opened, report) = store.open().unwrap();
    let reason = TailReason::SequenceGap {
        expected: LAST_SEQUENCE + 1,
        found: first_sequence,
    };
    let dropped_bytes = u64::try_from(frames.len()).unwrap();
    assert_eq!(report.journal.dropped_tail, Some((dropped_bytes, reason)));
    assert_eq!(walk(&opened), store.coins);
    assert!(!continuation.exists());
}

/// The same frames in their place are taken.
#[test]
fn inverse_a_continuation_after_the_last_unit_is_replayed() {
    let store = ClosedStore::of_two_blocks("continuation");
    let next = LAST_SEQUENCE + 1;
    let continuation = store.directory.path().join("00000000000003e8.journal");
    let frames = [
        encode_continuation_header(next),
        unit(next, &UnitDelta::default()),
    ];
    std::fs::write(&continuation, frames.concat()).unwrap();

    let (opened, report) = store.open().unwrap();
    assert_eq!(report.journal.dropped_tail, None);
    assert_eq!(opened.last_commit().sequence, next);
    assert_eq!(walk(&opened), store.coins);
}

/// A sync is over between two units, never in the middle of one, and no unit it names is missing.
#[test]
fn breaking_a_mark_out_of_place_is_dropped() {
    let store = ClosedStore::of_two_blocks("mark");
    let delta = UnitDelta {
        young_removals: vec![SOME_OUTPUT],
        ..UnitDelta::default()
    };
    let next = LAST_SEQUENCE + 1;
    let started = without_its_commit(&unit(next, &delta), &unit(next, &UnitDelta::default()));
    let inside_a_unit = [started, encode_synced(LAST_SEQUENCE)].concat();
    let misplaced = TailReason::Misplaced(MisplacedFrame::SyncedInsideUnit);
    store.assert_stopped_by(&inside_a_unit, &misplaced);
}

/// Blocks 1 to 5, each on the disk for good, in files masked or not; the journal's length after
/// each, and what the set then was.
struct SyncedStore {
    directory: TestDirectory,
    options: PageStoreOptions,
    journal: PathBuf,
    lengths: Vec<usize>,
    snapshots: Vec<Vec<(OutPoint, Coin)>>,
}

const SYNCED_BLOCKS: usize = 5;

impl SyncedStore {
    fn new(name: &str, file_obfuscation: FileObfuscation) -> SyncedStore {
        let directory = TestDirectory::new(name);
        let options = PageStoreOptions {
            durability: Durability::EveryUnit,
            file_obfuscation,
            ..options()
        };
        let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
        let mut store = load_engine(directory.path(), &generator, options.clone());
        let journal = only_journal_path(directory.path());
        let length_of = |path: &Path| std::fs::read(path).unwrap().len();
        let mut lengths = vec![length_of(&journal)];
        let mut snapshots = vec![as_list(&generator.sorted_set)];
        for _ in 0..SYNCED_BLOCKS {
            let (changes, tag, _) = generator.next_block();
            store.apply_block_at(&changes, tag).unwrap();
            lengths.push(length_of(&journal));
            snapshots.push(as_list(&generator.sorted_set));
        }
        drop(store);
        SyncedStore {
            directory,
            options,
            journal,
            lengths,
            snapshots,
        }
    }

    /// Changes one bit of the journal, which lies in the unit of `block`; gives the block.
    fn change_one_bit(&self, place: usize) -> usize {
        let mut content = std::fs::read(&self.journal).unwrap();
        content[place] ^= 1;
        std::fs::write(&self.journal, content).unwrap();
        self.lengths.partition_point(|length| *length <= place)
    }

    fn open(&self, damaged_journal: DamagedJournal) -> Result<PageStore, EngineError> {
        let options = PageStoreOptions {
            damaged_journal,
            ..self.options.clone()
        };
        PageStore::open(self.directory.path(), options).map(|(store, _)| store)
    }
}

/// An old disk changes a bit of a block that was on it for good, with others after it: opening says
/// so, and changes nothing. It went back in silence, and cut the sound blocks off the file.
#[test]
fn breaking_damage_before_a_synced_block_is_refused_and_changes_nothing() {
    for file_obfuscation in [FileObfuscation::Clear, FileObfuscation::RandomKey] {
        let store = SyncedStore::new("damage", file_obfuscation);
        let sound = std::fs::read(&store.journal).unwrap();
        // From the first byte of block 1 to the last but one of its marks.
        let damaged_places = (store.lengths[0]..store.lengths[SYNCED_BLOCKS - 1]).step_by(97);
        for place in damaged_places {
            let block = store.change_one_bit(place);
            let damaged = std::fs::read(&store.journal).unwrap();
            let refusal = store.open(DamagedJournal::Refuse).err().unwrap();
            let EngineError::JournalDamaged {
                path,
                last_readable,
                synced_sequence,
                ..
            } = &refusal
            else {
                unreachable!("{place}: {refusal}");
            };
            assert_eq!(*path, store.journal, "{place}");
            // The mark of a block is after it: changed, the block itself still reads.
            let last = usize::try_from(last_readable.sequence).unwrap();
            assert!(
                last + 1 == block || last == block,
                "{place}: {last_readable:?}"
            );
            assert_eq!(*synced_sequence, SYNCED_BLOCKS as u64, "{place}");
            assert!(std::fs::read(&store.journal).unwrap() == damaged, "{place}");
            std::fs::write(&store.journal, &sound).unwrap();
        }
        let opened = store.open(DamagedJournal::Refuse).unwrap();
        assert_eq!(walk(&opened), store.snapshots[SYNCED_BLOCKS]);
    }
}

/// Whoever has every block may go back, and apply them again.
#[test]
fn inverse_a_caller_who_has_the_blocks_goes_back_before_the_damage() {
    let store = SyncedStore::new("go-back", FileObfuscation::RandomKey);
    store.change_one_bit(usize::midpoint(store.lengths[2], store.lengths[3]));
    assert!(store.open(DamagedJournal::Refuse).is_err());
    let opened = store.open(DamagedJournal::GoBack).unwrap();
    assert_eq!(opened.last_commit().sequence, 2);
    assert_eq!(walk(&opened), store.snapshots[2]);
    drop(opened);
    // What was damaged is gone: the store is sound again.
    let opened_again = store.open(DamagedJournal::Refuse).unwrap();
    assert_eq!(walk(&opened_again), store.snapshots[2]);
}

/// Blocks that were never synced may be lost to a crash, in any order: the store goes back to the last
/// one before them, as ever.
#[test]
fn neutral_damage_to_blocks_never_synced_is_a_crash() {
    let store = ClosedStore::of_two_blocks("never-synced");
    let next = LAST_SEQUENCE + 1;
    let mut damaged = unit(next, &UnitDelta::default());
    damaged[7] ^= 1;
    let after = unit(next + 1, &UnitDelta::default());
    append(&store.journal, &[damaged, after].concat());
    let (opened, report) = store.open().unwrap();
    let (_, reason) = report.journal.dropped_tail.unwrap();
    assert!(
        matches!(
            reason,
            TailReason::Frame(JournalFrameError::ChecksumMismatch { .. })
        ),
        "{reason:?}"
    );
    assert_eq!(opened.last_commit().sequence, LAST_SEQUENCE);
    assert_eq!(walk(&opened), store.coins);
}

/// The blocks of a later file were on the disk for good too: a gap before it is damage.
#[test]
fn breaking_a_synced_continuation_after_a_missing_unit_is_refused() {
    let store = ClosedStore::of_two_blocks("synced-gap");
    let first_sequence = LAST_SEQUENCE + 2;
    let continuation = store.directory.path().join("00000000000003e8.journal");
    let frames = [
        encode_continuation_header(first_sequence),
        unit(first_sequence, &UnitDelta::default()),
        encode_synced(first_sequence),
    ];
    std::fs::write(&continuation, frames.concat()).unwrap();
    let refusal = store.open().err().unwrap();
    let EngineError::JournalDamaged {
        last_readable,
        synced_sequence,
        ..
    } = &refusal
    else {
        unreachable!("{refusal}");
    };
    assert_eq!(
        (last_readable.sequence, *synced_sequence),
        (LAST_SEQUENCE, first_sequence)
    );
    let said = refusal.to_string();
    assert!(
        said.contains("2 units that were on the disk for good cannot be read"),
        "{said}"
    );
    assert!(said.ends_with("Nothing was changed"), "{said}");
    assert!(continuation.exists());
}

/// A flush without a new block leaves no second mark: a program may flush as often as it likes.
#[test]
fn derived_flushing_again_writes_nothing_more() {
    let store = ClosedStore::of_two_blocks("flush-again");
    let (mut opened, _) = store.open().unwrap();
    opened.flush().unwrap();
    let length = std::fs::metadata(&store.journal).unwrap().len();
    for _ in 0..10 {
        opened.flush().unwrap();
    }
    assert_eq!(std::fs::metadata(&store.journal).unwrap().len(), length);
}

/// Six units on the disk for good, the last ones in the journal that a round of maintenance opened: that journal.
fn store_with_a_closed_journal(name: &str) -> (TestDirectory, PathBuf, PageStoreOptions) {
    let directory = TestDirectory::new(name);
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    let every_unit = PageStoreOptions {
        checkpoint_interval_units: 4,
        durability: Durability::EveryUnit,
        ..small_options()
    };
    let mut store = load_engine(directory.path(), &generator, every_unit.clone());
    for _ in 0..6 {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }
    store.wait_for_maintenance().unwrap();
    drop(store);
    let mut journals: Vec<PathBuf> = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "journal")
        })
        .collect();
    journals.sort();
    // The round opens the journal of the units after it, then writes the one it starts from.
    let [last_journal, _base] = <[PathBuf; 2]>::try_from(journals).unwrap();
    (directory, last_journal, every_unit)
}

/// A journal that continues another has its header at its start, and no second one.
#[test]
fn breaking_a_second_header_in_a_continued_journal_is_dropped() {
    let (directory, journal, options) = store_with_a_closed_journal("two-headers");
    let header = encode_continuation_header(7);
    append(&journal, &header);

    let (opened, report) = PageStore::open(directory.path(), options).unwrap();

    let dropped_bytes = u64::try_from(header.len()).unwrap();
    let reason = TailReason::Misplaced(MisplacedFrame::ContinuationInsideFile);
    assert_eq!(report.journal.dropped_tail, Some((dropped_bytes, reason)));
    assert_eq!(opened.last_commit().sequence, 6);
}

/// A journal takes its own word away with it: what was on the disk for good is said beside it too.
#[test]
fn breaking_a_journal_that_is_missing_or_cut_is_refused_with_what_is_lost() {
    for what in ["missing", "cut", "emptied"] {
        let (directory, journal, options) = store_with_a_closed_journal(what);
        let sound = std::fs::read(&journal).unwrap();
        match what {
            "missing" => std::fs::remove_file(&journal).unwrap(),
            "cut" => std::fs::write(&journal, &sound[..sound.len() / 2]).unwrap(),
            _ => std::fs::write(&journal, []).unwrap(),
        }
        let refusal = PageStore::open(directory.path(), options.clone())
            .map(|_| ())
            .unwrap_err();
        let EngineError::JournalDamaged {
            last_readable,
            synced_sequence,
            ..
        } = &refusal
        else {
            unreachable!("{what}: {refusal}");
        };
        assert_eq!(*synced_sequence, 6, "{what}");
        assert!(last_readable.sequence < 6, "{what}: {last_readable:?}");

        std::fs::write(&journal, &sound).unwrap();
        let (opened, _) = PageStore::open(directory.path(), options).unwrap();
        assert_eq!(
            opened.last_commit().sequence,
            6,
            "{what}: nothing was changed"
        );
    }
}

/// Whoever has a copy looks there for the file that is named: the one that is missing, empty or cut, and never the
/// whole one beside it.
#[test]
fn derived_the_journal_that_is_told_is_the_one_to_bring_back() {
    for what in ["missing", "cut", "emptied", "first bytes changed"] {
        let (directory, journal, options) = store_with_a_closed_journal(&format!("told-{what}"));
        let mut journals = files_with_extension(directory.path(), "journal");
        journals.sort();
        let base = journals.pop().unwrap();
        assert_ne!(base, journal);
        let sound = std::fs::read(&journal).unwrap();
        match what {
            "missing" => std::fs::remove_file(&journal).unwrap(),
            "cut" => std::fs::write(&journal, &sound[..sound.len() / 2]).unwrap(),
            "emptied" => std::fs::write(&journal, []).unwrap(),
            _ => overwrite_at(&journal, &[0xff; 16], 0),
        }

        let refusal = PageStore::open(directory.path(), options).err().unwrap();

        let EngineError::JournalDamaged { path, fault, .. } = &refusal else {
            unreachable!("{what}: {refusal}");
        };
        let said = refusal.to_string();
        match (what, fault) {
            ("missing", JournalFault::NextOneMissing) => {
                assert_eq!(*path, base);
                let words = format!("the journal that follows {} is missing: ", base.display());
                assert!(said.starts_with(&words), "{said}");
            }
            ("cut", JournalFault::DamagedAfter { offset_bytes: 1.. })
            | ("emptied" | "first bytes changed", JournalFault::DamagedAfter { offset_bytes: 0 }) =>
            {
                assert_eq!(*path, journal, "{what}");
                let words = format!("the journal {} is damaged after byte ", journal.display());
                assert!(said.starts_with(&words), "{said}");
            }
            _ => unreachable!("{what}: {refusal}"),
        }
    }
}

/// The journal that is lost had the word of a merge, whose segments of before are deleted: going back is refused,
/// and what replaced them is left there.
#[test]
fn breaking_a_way_back_through_a_lost_merge_is_refused_and_deletes_nothing() {
    let (directory, journal, options) = store_with_a_closed_journal("no-way-back");
    let sound = std::fs::read(&journal).unwrap();
    std::fs::remove_file(&journal).unwrap();
    let names_before = names_in(directory.path());
    let going_back = PageStoreOptions {
        damaged_journal: DamagedJournal::GoBack,
        ..options.clone()
    };
    let refusal = PageStore::open(directory.path(), going_back)
        .map(|_| ())
        .unwrap_err();
    let EngineError::NoWayBack { missing } = &refusal else {
        unreachable!("{refusal}");
    };
    assert!(!missing.exists());
    assert!(
        refusal.to_string().contains("Load the set again"),
        "{refusal}"
    );
    assert_eq!(names_in(directory.path()), names_before);

    std::fs::write(&journal, sound).unwrap();
    let (opened, _) = PageStore::open(directory.path(), options).unwrap();
    assert_eq!(opened.last_commit().sequence, 6);
}

/// A round writes every coin still in memory at the start of a new journal, in one unit, and deletes what was
/// before: whoever goes back does not go past it. The store says so, and changes nothing.
#[test]
fn breaking_damage_in_the_unit_of_a_round_leaves_no_way_back() {
    let (directory, _, options) = store_with_a_closed_journal("damaged-base");
    let mut journals = files_with_extension(directory.path(), "journal");
    journals.sort();
    let base = journals.pop().unwrap();
    overwrite_at(&base, &[0x5a; 4], size_of_file(&base) / 2);
    let names_before = names_in(directory.path());

    for damaged_journal in [DamagedJournal::Refuse, DamagedJournal::GoBack] {
        let options = PageStoreOptions {
            damaged_journal,
            ..options.clone()
        };
        let refusal = PageStore::open(directory.path(), options).err().unwrap();
        assert!(
            matches!(refusal, EngineError::CheckpointUnitMissing { .. }),
            "{refusal:?}"
        );
        assert!(refusal.is_damage());
    }
    assert_eq!(names_in(directory.path()), names_before);
}

/// A copy missed `MANIFEST`: "no store here" would make somebody start a new one, over the only copy of the old.
#[test]
fn breaking_a_store_whose_manifest_is_missing_is_not_taken_for_an_empty_folder() {
    let store = SyncedStore::new("no-manifest", FileObfuscation::RandomKey);
    let manifest = store.directory.path().join("MANIFEST");
    let sound = std::fs::read(&manifest).unwrap();
    std::fs::remove_file(&manifest).unwrap();
    let names_before = names_in(store.directory.path());

    for damaged_journal in [DamagedJournal::Refuse, DamagedJournal::GoBack] {
        assert_eq!(
            store.open(damaged_journal).err(),
            Some(EngineError::ManifestMissing {
                path: store.directory.path().to_path_buf()
            })
        );
    }

    assert_eq!(names_in(store.directory.path()), names_before);
    std::fs::write(&manifest, sound).unwrap();
    let opened = store.open(DamagedJournal::Refuse).unwrap();
    assert_eq!(walk(&opened), store.snapshots[SYNCED_BLOCKS]);
}

/// The mark beside the journal is gone too: the journal holds one after each block, and tells the damage by itself.
#[test]
fn breaking_damage_is_told_by_the_journal_alone() {
    let store = SyncedStore::new("damage-without-mark", FileObfuscation::RandomKey);
    std::fs::remove_file(store.directory.path().join("SYNCED")).unwrap();
    store.change_one_bit(store.lengths[1]);

    let refusal = store.open(DamagedJournal::Refuse).err().unwrap();

    let EngineError::JournalDamaged {
        last_readable,
        synced_sequence,
        ..
    } = refusal
    else {
        unreachable!("{refusal}");
    };
    assert_eq!(last_readable.sequence, 1);
    assert_eq!(synced_sequence, SYNCED_BLOCKS as u64);
}

/// Without the mark of what is synced, a journal that was cut looks like a crash. The store opens, and says that it
/// could not check, once.
#[test]
fn breaking_a_mark_that_is_missing_or_damaged_is_told() {
    let store = SyncedStore::new("no-mark", FileObfuscation::RandomKey);
    let mark = store.directory.path().join("SYNCED");
    let is_mark_lost = || {
        let (opened, report) =
            PageStore::open(store.directory.path(), store.options.clone()).unwrap();
        assert_eq!(walk(&opened), store.snapshots[SYNCED_BLOCKS]);
        report.is_synced_mark_lost
    };
    assert!(!is_mark_lost(), "a sound store");

    std::fs::remove_file(&mark).unwrap();
    assert!(is_mark_lost(), "missing");
    assert!(!is_mark_lost(), "it was written again");
    std::fs::write(&mark, b"").unwrap();
    assert!(is_mark_lost(), "empty");
    let mut damaged = std::fs::read(&mark).unwrap();
    damaged[6] ^= 1;
    std::fs::write(&mark, damaged).unwrap();
    assert!(is_mark_lost(), "one bit changed");
}

/// A store that was just made has its mark before its manifest: whenever the power fails, there is nothing to tell.
#[test]
fn neutral_a_new_store_has_its_mark_from_the_start() {
    let directory = TestDirectory::new("new-mark");
    let base = BlockTag {
        height: 0,
        block_hash: [0xaa; 32],
    };
    let (store, report) =
        PageStore::open_or_create(directory.path(), base, small_options()).unwrap();
    assert!(!report.is_synced_mark_lost);
    drop(store);
    let (_, reopened) = PageStore::open_or_create(directory.path(), base, small_options()).unwrap();
    assert!(!reopened.is_synced_mark_lost);
}

fn names_in(directory: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(directory).unwrap();
    let mut names: Vec<String> = entries
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The mark is a help, never a need: older stores have none, and a power cut may bring back an older one, or a
/// torn one.
#[test]
fn neutral_a_store_without_its_mark_or_with_an_older_one_opens_as_before() {
    let (directory, _, options) = store_with_a_closed_journal("mark-older");
    let mark = directory.path().join("SYNCED");
    let of_the_sixth_block = std::fs::read(&mark).unwrap();
    for (what, content) in [
        ("none", None),
        ("older", Some(encode_synced(3))),
        ("torn", Some(of_the_sixth_block[..9].to_vec())),
        ("empty", Some(Vec::new())),
    ] {
        match content {
            None => std::fs::remove_file(&mark).unwrap(),
            Some(bytes) => std::fs::write(&mark, bytes).unwrap(),
        }
        let (opened, _) = PageStore::open(directory.path(), options.clone()).unwrap();
        assert_eq!(opened.last_commit().sequence, 6, "{what}");
        drop(opened);
        assert_eq!(
            std::fs::read(&mark).unwrap(),
            of_the_sixth_block,
            "{what}: written again"
        );
    }
}
