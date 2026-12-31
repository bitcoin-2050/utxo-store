// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Files whose checksums are right and whose contents contradict each other: pages, segments and deletions that
//! are not in the order of the keys, and a table of scripts that is none. All are refused when the store opens,
//! with the file or the page at fault: a coin looked up in the wrong place would be missing from the set.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "helpers of this test file: a failure is the test failure, with its location"
)]

mod support;

use std::path::Path;

use bitcoin2050_utxo_store::error::{ContentKind, SegmentNumber};
use bitcoin2050_utxo_store::test_support::{
    FaultPlan, Manifest, PageDirectory, WriteStep, decode_manifest, encode_manifest,
    encode_segment_tail, seal_record,
};
use bitcoin2050_utxo_store::{EngineError, PageStore, PageStoreOptions, YoungZonePolicy};
use support::{
    ChainGenerator, ENGINE_SEED, TestDirectory, files_with_extension, load_engine, small_options,
};

const INITIAL_COINS: usize = 900;
const KEY_SIZE_BYTES: usize = 36;

fn runs_options() -> PageStoreOptions {
    PageStoreOptions {
        young_zone_policy: YoungZonePolicy::SortedRuns,
        ..small_options()
    }
}

/// Changes the manifest of the closed store in `directory`, and seals it again.
fn forge_manifest(directory: &Path, change: impl FnOnce(&mut Manifest)) {
    let path = directory.join("MANIFEST");
    let mut manifest = decode_manifest(&std::fs::read(&path).unwrap()).unwrap();
    change(&mut manifest);
    std::fs::write(&path, encode_manifest(&manifest)).unwrap();
}

/// A closed store with coins in its segments, and one run of the last blocks: stopped before the round that
/// would have merged them.
fn closed_store_with_a_run(label: &str) -> TestDirectory {
    let directory = TestDirectory::new(label);
    let mut generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let options = PageStoreOptions {
        faults: FaultPlan::stop_before(WriteStep::ManifestWrite, 2),
        ..runs_options()
    };
    let (mut store, _) = PageStore::open(directory.path(), options).unwrap();
    for _ in 0..3 {
        let (changes, tag, _) = generator.next_block();
        store.apply_block_at(&changes, tag).unwrap();
    }
    let step = WriteStep::ManifestWrite;
    assert_eq!(
        store.flush_young_zone(),
        Err(EngineError::InjectedFault { step })
    );
    directory
}

fn key(first_byte: u8) -> Vec<u8> {
    vec![first_byte; KEY_SIZE_BYTES]
}

/// A deletion list of one key a page, each page found by its separator.
fn deletion_list(pages: &[(&[u8], u8)]) -> Vec<u8> {
    let mut file = Vec::new();
    let mut directory = PageDirectory::default();
    for (separator, first_byte) in pages {
        let record = seal_record(ContentKind::DeletionPage, &key(*first_byte)).unwrap();
        directory.push_page(separator, u64::try_from(record.len()).unwrap());
        file.extend(record);
    }
    file.extend(encode_segment_tail(&directory));
    file
}

/// The first segment ends after the second one starts: a coin between the two would be looked for in one only.
#[test]
fn breaking_two_segments_that_overlap_are_refused() {
    let directory = TestDirectory::new("forged-overlap");
    let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let mut first_number = SegmentNumber(0);
    forge_manifest(directory.path(), |manifest| {
        assert!(manifest.segments.len() > 2);
        first_number = manifest.segments[0].number;
        manifest.segments[1].lower_bound = vec![0, 1];
    });

    let refusal = PageStore::open(directory.path(), small_options()).err();

    let Some(EngineError::PageOutOfOrder { number, .. }) = refusal else {
        unreachable!("two segments overlap: {refusal:?}");
    };
    assert_eq!(number, first_number);
}

/// A key beyond the page after it, then a key before its own page.
#[test]
fn breaking_a_deletion_list_out_of_order_is_refused_at_its_page() {
    let beyond_the_next_page = [(&[][..], 9), (&[2][..], 3)];
    let before_its_page = [(&[][..], 1), (&[4][..], 3)];
    for (pages, page_position) in [(beyond_the_next_page, 0), (before_its_page, 1)] {
        let directory = closed_store_with_a_run("forged-deletions");
        let list = deletion_list(&pages);
        let mut number = SegmentNumber(0);
        forge_manifest(directory.path(), |manifest| {
            let run = &mut manifest.runs[0];
            run.deletions_file_size_bytes = u64::try_from(list.len()).unwrap();
            number = run.deletions_number;
        });
        let file_name = format!("{:016x}.deletions", number.0);
        std::fs::write(directory.path().join(file_name), &list).unwrap();

        let refusal = PageStore::open(directory.path(), runs_options()).err();

        let expected = EngineError::PageOutOfOrder {
            number,
            page_position,
        };
        assert_eq!(refusal, Some(expected));
    }
}

/// Without its table of scripts, a page cannot say what its coins ask for.
#[test]
fn breaking_a_file_that_is_no_table_of_scripts_is_refused_with_what_it_lacks() {
    let directory = TestDirectory::new("forged-table");
    let generator = ChainGenerator::new(ENGINE_SEED, INITIAL_COINS);
    drop(load_engine(directory.path(), &generator, small_options()));
    let tables = files_with_extension(directory.path(), "table");
    let whole = std::fs::read(&tables[0]).unwrap();
    let mut another_magic = whole.clone();
    another_magic[0] ^= 1;
    for (bytes, lacking) in [
        (&another_magic[..], "no table magic"),
        (&whole[..3], "no table magic"),
        (&whole[..10], "no checksum"),
    ] {
        std::fs::write(&tables[0], bytes).unwrap();
        let expected = EngineError::TableFile {
            description: lacking.to_owned(),
        };
        let refusal = PageStore::open(directory.path(), small_options()).err();
        assert_eq!(refusal, Some(expected));
    }
}
