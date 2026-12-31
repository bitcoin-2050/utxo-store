// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Building the table of shared scripts from a whole set, in two passes over its coins.
//!
//! Pass 1 counts how often each script comes back, by a 64-bit key: 48 bits of XXH64 of its kind
//! and stored bytes, and 16 bits of its size. Two equal keys are taken for the same script: about
//! n²/2⁴⁹ false pairs, some 50 on 160 million scripts, and a false pair only costs a reference,
//! since the table itself is exact. A script enters the table when sharing it saves bytes;
//! entries are numbered by use, most used first, so that the commonest references take one or two
//! LEB128 bytes.
//!
//! Pass 2 offers every script again; the first one met for each ranked key fills its
//! entry, written at its place in the table's bytes: the key gives its size, so every
//! entry's place is known before pass 2 (`PlacedTable`).
//!
//! A census of a whole set holds one key per coin, 8 bytes each: more than a gigabyte for
//! mainnet. A census that spills ([`ScriptCensus::spilling_into`]) keeps one chunk of keys in
//! memory, writes each chunk sorted to a run file of its directory, and counts the keys a range
//! at a time (`census_runs.rs`).

use std::hash::Hasher;
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use bitcoin2050_compact_encoding::{OutputScriptKind, classify_output_script};
use twox_hash::XxHash64;

use crate::engine::census_runs::{CensusRun, CensusSpillError, KEY_RANGE_COUNT, sorted_range_of};
use crate::engine::script_ranking::{ScriptRanking, ranking_of};
use crate::in_order::make_in_order;
use crate::sizes::size_as_u64;

/// The low bits of a key hold the stored size, capped.
const SIZE_BITS_MASK: u64 = 0xffff;
/// Seed of the key hash.
const KEY_HASH_SEED: u64 = 0;
/// Bytes a reference is assumed to cost when deciding what to share: a LEB128 number
/// below 2²¹ (the most used take fewer).
const REFERENCE_ESTIMATE_BYTES: u64 = 3;

/// Keys a spilling census holds in memory before it writes them sorted to a run: 8
/// million keys, 64 MiB.
pub const CENSUS_SPILL_CHUNK_KEYS: usize = 8 * 1024 * 1024;
/// Pass 1: the key of every script of the set.
#[derive(Debug, Default)]
pub struct ScriptCensus {
    keys: Vec<u64>,
    spill: Option<CensusSpill>,
}

/// Where a spilling census writes its sorted runs, and what it wrote.
#[derive(Debug)]
struct CensusSpill {
    directory: PathBuf,
    chunk_keys: usize,
    runs: Vec<CensusRun>,
    /// The first failure to write a run: [`ScriptCensus::add`] cannot report it, so the
    /// ranking does.
    failure: Option<CensusSpillError>,
}

/// The key of a script.
pub(crate) fn census_key(kind: OutputScriptKind, stored_bytes: &[u8]) -> u64 {
    let mut hasher = XxHash64::with_seed(KEY_HASH_SEED);
    hasher.write_u8(kind.code());
    hasher.write(stored_bytes);
    let size_bits = size_as_u64(stored_bytes.len()).min(SIZE_BITS_MASK);
    (hasher.finish() & !SIZE_BITS_MASK) | size_bits
}

impl ScriptCensus {
    /// An empty census with room for `coin_count` scripts.
    #[must_use]
    pub fn with_capacity(coin_count: usize) -> ScriptCensus {
        ScriptCensus {
            keys: Vec::with_capacity(coin_count),
            spill: None,
        }
    }

    /// An empty census that keeps at most `chunk_keys` keys in memory, writing each full
    /// chunk sorted to a run file in `directory` (created if absent); rank it with
    /// [`ScriptCensus::into_ranking_from_runs`].
    #[must_use]
    pub fn spilling_into(directory: &Path, chunk_keys: usize) -> ScriptCensus {
        let chunk_keys = chunk_keys.max(1);
        ScriptCensus {
            keys: Vec::with_capacity(chunk_keys),
            spill: Some(CensusSpill {
                directory: directory.to_path_buf(),
                chunk_keys,
                runs: Vec::new(),
                failure: None,
            }),
        }
    }

    /// Counts the script of one coin.
    pub fn add(&mut self, script_pubkey: &[u8]) {
        let classified = classify_output_script(script_pubkey);
        self.keys
            .push(census_key(classified.kind, classified.stored_bytes));
        let is_chunk_full = self
            .spill
            .as_ref()
            .is_some_and(|spill| self.keys.len() >= spill.chunk_keys);
        if is_chunk_full {
            self.spill_chunk();
        }
    }

    /// Writes the keys in memory, sorted, to a new run file, and empties them; a failure
    /// is kept for the ranking, and the later chunks are dropped.
    fn spill_chunk(&mut self) {
        let Some(spill) = self.spill.as_mut() else {
            return;
        };
        if spill.failure.is_none() {
            self.keys.sort_unstable();
            if let Err(failure) = spill.write_run(&self.keys) {
                spill.failure = Some(failure);
            }
        }
        self.keys.clear();
    }

    /// The scripts whose sharing saves bytes, ranked by use.
    #[must_use]
    pub fn into_ranking(mut self) -> ScriptRanking {
        self.keys.sort_unstable();
        let mut counter = KeyCounter::default();
        for key in std::mem::take(&mut self.keys) {
            counter.take(key);
        }
        ranking_of(counter.finish())
    }

    /// The scripts whose sharing saves bytes, ranked by use, the keys counted from
    /// the runs a spilling census wrote (and those it still holds); a census that does
    /// not spill ranks as [`ScriptCensus::into_ranking`]. The run files are removed.
    ///
    /// # Errors
    ///
    /// [`CensusSpillError`]: a run that could not be written or read.
    pub fn into_ranking_from_runs(self) -> Result<ScriptRanking, CensusSpillError> {
        if self.spill.is_none() {
            return Ok(self.into_ranking());
        }
        let runs = self.into_runs()?;
        ranking_from_runs(&runs, NonZeroUsize::MIN)
    }

    /// How many keys are counted, if all of them are in memory.
    pub(crate) fn key_count_in_memory(&self) -> Option<usize> {
        let has_spilled = self
            .spill
            .as_ref()
            .is_some_and(|spill| !spill.runs.is_empty() || spill.failure.is_some());
        (!has_spilled).then_some(self.keys.len())
    }

    /// The run of the keys in memory, left there.
    pub(crate) fn into_run_in_memory(self) -> CensusRun {
        CensusRun::in_memory(self.keys)
    }

    /// Every key counted, in runs on the disk: none for a census that does not spill.
    pub(crate) fn into_runs(mut self) -> Result<Vec<CensusRun>, CensusSpillError> {
        self.spill_chunk();
        let Some(spill) = self.spill else {
            return Ok(Vec::new());
        };
        spill.failure.map_or(Ok(spill.runs), Err)
    }
}

impl CensusSpill {
    /// Writes `sorted_keys` to the next run file.
    fn write_run(&mut self, sorted_keys: &[u64]) -> Result<(), CensusSpillError> {
        let run = CensusRun::write(&self.directory, self.runs.len(), sorted_keys)?;
        self.runs.push(run);
        Ok(())
    }
}

/// The ranking of the keys of `runs`, each range of keys counted on one of `thread_count` threads.
pub(crate) fn ranking_from_runs(
    runs: &[CensusRun],
    thread_count: NonZeroUsize,
) -> Result<ScriptRanking, CensusSpillError> {
    let mut range_positions = 0..KEY_RANGE_COUNT;
    let mut worth_sharing = Vec::new();
    let count_range = |range_position: usize| {
        let mut counter = KeyCounter::default();
        for key in sorted_range_of(runs, range_position)? {
            counter.take(key);
        }
        Ok(counter.finish())
    };
    // The caller never ends the count before its last range.
    let _counted = make_in_order(
        thread_count,
        &mut || range_positions.next(),
        &count_range,
        &mut |of_range| {
            worth_sharing.extend(of_range);
            ControlFlow::Continue(())
        },
    )?;
    Ok(ranking_of(worth_sharing))
}

/// Counts the runs of equal keys of a sorted sequence, keeping those worth sharing.
#[derive(Default)]
struct KeyCounter {
    current: Option<(u64, u64)>,
    worth_sharing: Vec<(u64, u64)>,
}

impl KeyCounter {
    /// The next key of the sequence.
    fn take(&mut self, key: u64) {
        match self.current.as_mut() {
            Some((current_key, occurrences)) if *current_key == key => {
                *occurrences = occurrences.saturating_add(1);
            }
            Some(_) | None => {
                self.close_current();
                self.current = Some((key, 1));
            }
        }
    }

    /// Ends the current run, keeping its key when its script is worth sharing.
    fn close_current(&mut self) {
        let Some((key, occurrences)) = self.current.take() else {
            return;
        };
        let size_bytes = stored_size_of(key);
        let inline_bytes = occurrences.saturating_mul(size_bytes);
        let shared_bytes = size_bytes + occurrences.saturating_mul(REFERENCE_ESTIMATE_BYTES);
        if shared_bytes < inline_bytes {
            self.worth_sharing.push((occurrences, key));
        }
    }

    /// The keys worth sharing, with their occurrences.
    fn finish(mut self) -> Vec<(u64, u64)> {
        self.close_current();
        self.worth_sharing
    }
}

/// The stored size a key holds in its low bits.
pub(crate) fn stored_size_of(key: u64) -> u64 {
    key & SIZE_BITS_MASK
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p2wpkh(byte: u8) -> Vec<u8> {
        let mut script = vec![0x00, 0x14];
        script.extend_from_slice(&[byte; 20]);
        script
    }

    #[test]
    fn passing_a_repeated_script_enters_the_table_and_a_unique_one_does_not() {
        let scripts = [p2wpkh(1), p2wpkh(1), p2wpkh(2)];
        let mut census = ScriptCensus::default();
        for script in &scripts {
            census.add(script);
        }
        let mut ranking = census.into_ranking();
        for script in &scripts {
            ranking.offer(script);
        }
        let table = ranking.into_table().unwrap();
        assert_eq!(table.len(), 1);
        assert!(
            table
                .id_of(OutputScriptKind::PayToWitnessPublicKeyHash, &[1; 20])
                .is_some()
        );
    }

    #[test]
    fn derived_entries_are_numbered_by_use() {
        let mut scripts = vec![p2wpkh(1); 2];
        scripts.extend(vec![p2wpkh(2); 5]);
        let mut census = ScriptCensus::default();
        for script in &scripts {
            census.add(script);
        }
        let mut ranking = census.into_ranking();
        for script in &scripts {
            ranking.offer(script);
        }
        let table = ranking.into_table().unwrap();
        let most_used = table.id_of(OutputScriptKind::PayToWitnessPublicKeyHash, &[2; 20]);
        assert_eq!(most_used.map(|script_id| script_id.0), Some(0));
    }
    /// A reference is counted for three bytes, and the script once: six bytes used twice cost as much either
    /// way, and stay where they are.
    #[test]
    fn neutral_a_script_that_sharing_does_not_shorten_is_not_shared() {
        let six_bytes = vec![0x6a, 1, 2, 3, 4, 5];
        for (use_count, expected_entries) in [(2, 0), (3, 1)] {
            let mut census = ScriptCensus::default();
            for _ in 0..use_count {
                census.add(&six_bytes);
            }
            let mut ranking = census.into_ranking();
            ranking.offer(&six_bytes);
            assert_eq!(ranking.into_table().unwrap().len(), expected_entries);
        }
    }
}

/// The census that spills its keys to sorted runs.
#[cfg(test)]
mod spilling_tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::script_table::ScriptTable;

    /// Scripts of the spilling tests: each byte value used as often as its value, so that
    /// the ranking has many entries and a set of unique scripts besides.
    const REPEATED_BYTE_VALUES: u8 = 60;
    const UNIQUE_SCRIPT_COUNT: u16 = 500;
    /// Keys a test chunk holds: several runs for the scripts above.
    const TEST_CHUNK_KEYS: usize = 97;

    fn p2wpkh(byte: u8) -> Vec<u8> {
        let mut script = vec![0x00, 0x14];
        script.extend_from_slice(&[byte; 20]);
        script
    }

    fn unique_script(number: u16) -> Vec<u8> {
        let mut script = vec![0x00, 0x14];
        script.extend_from_slice(&number.to_le_bytes());
        script.extend_from_slice(&[0xee; 18]);
        script
    }

    fn scripts() -> Vec<Vec<u8>> {
        let mut scripts = Vec::new();
        for byte in 1..=REPEATED_BYTE_VALUES {
            for _ in 0..byte {
                scripts.push(p2wpkh(byte));
            }
        }
        for number in 0..UNIQUE_SCRIPT_COUNT {
            scripts.push(unique_script(number));
        }
        scripts
    }

    fn scratch_directory(name: &str) -> PathBuf {
        let directory = crate::test_folders::own_folder()
            .join(format!("utxo-store-census-{}-{name}", std::process::id()));
        fs::remove_dir_all(&directory).ok();
        directory
    }

    /// The table a ranking gives once every script is offered.
    fn table_of(mut ranking: ScriptRanking, scripts: &[Vec<u8>]) -> ScriptTable {
        for script in scripts {
            ranking.offer(script);
        }
        ranking.into_table().unwrap()
    }

    fn census_of(mut census: ScriptCensus, scripts: &[Vec<u8>]) -> ScriptCensus {
        for script in scripts {
            census.add(script);
        }
        census
    }

    fn entries_of(table: &ScriptTable) -> Vec<(OutputScriptKind, Vec<u8>)> {
        let mut entries = Vec::new();
        for position in 0..u32::try_from(table.len()).unwrap() {
            let (kind, stored_bytes) = table
                .entry(crate::script_table::ScriptId(position))
                .unwrap();
            entries.push((kind, stored_bytes.to_vec()));
        }
        entries
    }

    #[test]
    fn passing_a_spilled_census_ranks_as_the_census_in_memory() {
        let scripts = scripts();
        let directory = scratch_directory("same-ranking");

        let in_memory = census_of(ScriptCensus::default(), &scripts).into_ranking();
        let spilled = census_of(
            ScriptCensus::spilling_into(&directory, TEST_CHUNK_KEYS),
            &scripts,
        )
        .into_ranking_from_runs()
        .unwrap();

        let in_memory_table = table_of(in_memory, &scripts);
        let spilled_table = table_of(spilled, &scripts);
        assert_eq!(entries_of(&spilled_table), entries_of(&in_memory_table));
        assert!(spilled_table.len() > 10, "{}", spilled_table.len());
        fs::remove_dir_all(&directory).ok();
    }

    /// A directory that cannot hold the runs (a file stands at its path) makes the
    /// ranking fail with the run's path and the operation, never a silent partial count.
    #[test]
    fn breaking_runs_that_cannot_be_written_fail_the_ranking_with_their_path() {
        let directory = scratch_directory("not-a-directory");
        fs::write(&directory, b"a file where the runs would go").unwrap();

        let refused = census_of(
            ScriptCensus::spilling_into(&directory, TEST_CHUNK_KEYS),
            &scripts(),
        )
        .into_ranking_from_runs();

        let Err(CensusSpillError::RunFile {
            path, operation, ..
        }) = refused
        else {
            panic!("{:?}", refused.map(|_| ()));
        };
        assert_eq!(path, directory);
        assert_eq!(operation, "creating");
        fs::remove_file(&directory).ok();
    }

    /// The size of the chunks changes nothing to the ranking.
    #[test]
    fn neutral_the_chunk_size_changes_no_entry() {
        let scripts = scripts();
        let small_chunks = scratch_directory("small-chunks");
        let large_chunks = scratch_directory("large-chunks");

        let from_small = census_of(ScriptCensus::spilling_into(&small_chunks, 23), &scripts)
            .into_ranking_from_runs()
            .unwrap();
        let from_large = census_of(ScriptCensus::spilling_into(&large_chunks, 10_000), &scripts)
            .into_ranking_from_runs()
            .unwrap();

        assert_eq!(
            entries_of(&table_of(from_small, &scripts)),
            entries_of(&table_of(from_large, &scripts))
        );
        fs::remove_dir_all(&small_chunks).ok();
        fs::remove_dir_all(&large_chunks).ok();
    }

    /// The runs written go once ranked, and with a census dropped unranked.
    #[test]
    fn inverse_the_runs_written_are_removed_ranked_or_not() {
        let ranked_directory = scratch_directory("runs-ranked");
        let dropped_directory = scratch_directory("runs-dropped");

        let ranked = census_of(
            ScriptCensus::spilling_into(&ranked_directory, TEST_CHUNK_KEYS),
            &scripts(),
        );
        let runs_before_ranking = fs::read_dir(&ranked_directory).unwrap().count();
        ranked.into_ranking_from_runs().unwrap();
        let dropped = census_of(
            ScriptCensus::spilling_into(&dropped_directory, TEST_CHUNK_KEYS),
            &scripts(),
        );
        drop(dropped);

        assert!(runs_before_ranking > 1, "{runs_before_ranking}");
        assert_eq!(fs::read_dir(&ranked_directory).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&dropped_directory).unwrap().count(), 0);
        fs::remove_dir_all(&ranked_directory).ok();
        fs::remove_dir_all(&dropped_directory).ok();
    }

    /// A spilling census holds at most one chunk of keys in memory, however many scripts
    /// it counted.
    #[test]
    fn derived_a_spilling_census_holds_one_chunk_of_keys_at_most() {
        let directory = scratch_directory("one-chunk");
        let census = census_of(
            ScriptCensus::spilling_into(&directory, TEST_CHUNK_KEYS),
            &scripts(),
        );

        assert!(census.keys.len() < TEST_CHUNK_KEYS);
        assert_eq!(census.keys.capacity(), TEST_CHUNK_KEYS);
        drop(census);
        fs::remove_dir_all(&directory).ok();
    }

    /// Below a chunk nothing is written, and at a chunk everything is: then the keys are no longer all in
    /// memory, nor are they once a chunk could not be written.
    #[test]
    fn derived_the_keys_are_said_to_be_in_memory_until_the_first_chunk() {
        let directory = scratch_directory("count-in-memory");
        let mut census = ScriptCensus::spilling_into(&directory, 3);
        for (number, expected) in (0..).zip([Some(1), Some(2), None, None]) {
            census.add(&unique_script(number));
            assert_eq!(census.key_count_in_memory(), expected, "script {number}");
        }
        drop(census);
        fs::remove_dir_all(&directory).unwrap();

        fs::write(&directory, b"a file where the runs would go").unwrap();
        let failed = census_of(ScriptCensus::spilling_into(&directory, 3), &scripts());
        assert_eq!(failed.key_count_in_memory(), None);
        fs::remove_file(&directory).unwrap();
        assert_eq!(ScriptCensus::default().key_count_in_memory(), Some(0));
    }

    #[test]
    fn derived_a_chunk_of_keys_takes_64_mebibytes() {
        assert_eq!(CENSUS_SPILL_CHUNK_KEYS * size_of::<u64>(), 64 << 20);
    }
}
