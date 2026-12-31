// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The keys a census counted, in sorted runs, on the disk or in memory, read back a range of keys at a
//! time.
//!
//! The keys are hashes, so a range of them holds about the same count as another. Each range is
//! counted alone, on any thread, once its keys are gathered from every run and sorted.

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::engine::positioned_read::PositionedRead;
use crate::held_files;
use crate::sizes::size_as_u64;

/// The bytes of a key in a run file.
const KEY_BYTES: usize = size_of::<u64>();
/// Bytes written to a run at once.
const RUN_WRITE_BUFFER_BYTES: usize = 64 * 1024;
/// The start of a run file's name, in the census's directory.
const RUN_FILE_PREFIX: &str = "census-run-";
/// The ranges the keys are cut in, by their highest bits: some 20 MB of keys in each on mainnet.
pub(crate) const KEY_RANGE_COUNT: usize = 1 << KEY_RANGE_BITS;
const KEY_RANGE_BITS: u32 = 6;

/// Why a spilling census could not rank its scripts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CensusSpillError {
    /// A run file could not be written or read.
    RunFile {
        /// The file.
        path: PathBuf,
        /// What was done to it.
        operation: &'static str,
        /// What the system answered.
        kind: io::ErrorKind,
    },
}

impl CensusSpillError {
    fn run_file(path: &Path, operation: &'static str) -> impl FnOnce(io::Error) -> Self {
        let path = path.to_path_buf();
        move |error| CensusSpillError::RunFile {
            path,
            operation,
            kind: error.kind(),
        }
    }
}

impl std::fmt::Display for CensusSpillError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CensusSpillError::RunFile {
                path,
                operation,
                kind,
            } => write!(formatter, "{operation} {}: {kind}", path.display()),
        }
    }
}

impl std::error::Error for CensusSpillError {}

/// A run of sorted keys.
#[derive(Debug)]
pub(crate) struct CensusRun {
    keys: RunKeys,
    /// Where each range starts, in keys, then where the last one ends.
    range_starts: Vec<usize>,
}

/// Where the keys of a run are.
#[derive(Debug)]
enum RunKeys {
    InMemory(Vec<u64>),
    InFile(RunFile),
}

/// The file of a run, which goes with it: it is of no use once the census is gone.
///
/// It is open only while a range is read from it. There may be thousands of runs when the memory holds few keys, and a system
/// gives a program 256 open files, or 1,024.
#[derive(Debug)]
struct RunFile {
    path: PathBuf,
}

impl Drop for RunFile {
    /// A file already removed is no failure.
    fn drop(&mut self) {
        let _was_removed = held_files::remove_file(&self.path).is_ok();
    }
}

impl RunFile {
    /// Adds to `keys` the `key_count` keys from the one at `start`.
    fn read_keys(
        &self,
        start: usize,
        key_count: usize,
        keys: &mut Vec<u64>,
    ) -> Result<(), CensusSpillError> {
        let mut key_bytes = vec![0; key_count.saturating_mul(KEY_BYTES)];
        let offset_bytes = size_as_u64(start.saturating_mul(KEY_BYTES));
        held_files::open(&self.path)
            .and_then(|file| file.read_exact_at(&mut key_bytes, offset_bytes))
            .map_err(CensusSpillError::run_file(&self.path, "reading"))?;
        let (whole_keys, _none_left) = key_bytes.as_chunks::<KEY_BYTES>();
        keys.extend(whole_keys.iter().map(|key| u64::from_le_bytes(*key)));
        Ok(())
    }
}

impl CensusRun {
    /// The run of `keys`, kept in memory.
    pub(crate) fn in_memory(mut keys: Vec<u64>) -> CensusRun {
        keys.sort_unstable();
        CensusRun {
            range_starts: range_starts_of(&keys),
            keys: RunKeys::InMemory(keys),
        }
    }

    /// Writes `sorted_keys` to the run file `run_number` of `directory`, created if absent.
    pub(crate) fn write(
        directory: &Path,
        run_number: usize,
        sorted_keys: &[u64],
    ) -> Result<CensusRun, CensusSpillError> {
        fs::create_dir_all(directory).map_err(CensusSpillError::run_file(directory, "creating"))?;
        let path = directory.join(format!("{RUN_FILE_PREFIX}{run_number:06}"));
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .map_err(CensusSpillError::run_file(&path, "creating"))?;
        let run_file = RunFile { path };
        let mut writer = BufWriter::with_capacity(RUN_WRITE_BUFFER_BYTES, file);
        for key in sorted_keys {
            writer
                .write_all(&key.to_le_bytes())
                .map_err(CensusSpillError::run_file(&run_file.path, "writing"))?;
        }
        writer
            .flush()
            .map_err(CensusSpillError::run_file(&run_file.path, "writing"))?;
        drop(writer);
        Ok(CensusRun {
            keys: RunKeys::InFile(run_file),
            range_starts: range_starts_of(sorted_keys),
        })
    }

    /// Adds to `keys` those of the run in range `range_position`.
    fn read_range(
        &self,
        range_position: usize,
        keys: &mut Vec<u64>,
    ) -> Result<(), CensusSpillError> {
        let start = self.range_starts.get(range_position);
        let end = self.range_starts.get(range_position.saturating_add(1));
        let (Some(start), Some(end)) = (start, end) else {
            return Ok(());
        };
        match &self.keys {
            RunKeys::InMemory(sorted_keys) => {
                keys.extend_from_slice(sorted_keys.get(*start..*end).unwrap_or_default());
                Ok(())
            }
            RunKeys::InFile(run_file) => {
                run_file.read_keys(*start, end.saturating_sub(*start), keys)
            }
        }
    }
}

/// Where the keys of each range start among `sorted_keys`, then where they end.
fn range_starts_of(sorted_keys: &[u64]) -> Vec<usize> {
    let mut range_starts = Vec::with_capacity(KEY_RANGE_COUNT.saturating_add(1));
    for range_position in 0..KEY_RANGE_COUNT {
        let first_key = size_as_u64(range_position) << (u64::BITS - KEY_RANGE_BITS);
        range_starts.push(sorted_keys.partition_point(|key| *key < first_key));
    }
    range_starts.push(sorted_keys.len());
    range_starts
}

/// The keys of range `range_position` in every run, sorted.
pub(crate) fn sorted_range_of(
    runs: &[CensusRun],
    range_position: usize,
) -> Result<Vec<u64>, CensusSpillError> {
    let mut keys = Vec::new();
    for run in runs {
        run.read_range(range_position, &mut keys)?;
    }
    // The sort that takes advantage of runs already sorted: it merges them.
    #[expect(
        clippy::stable_sort_primitive,
        reason = "the unstable sort starts from nothing: it takes twice as long on sorted runs"
    )]
    keys.sort();
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::{CensusRun, KEY_RANGE_COUNT, sorted_range_of};
    use crate::sizes::size_as_u64;

    /// A memory of a few keys makes thousands of runs. With a file open for each, the system refused the thousandth.
    #[cfg(unix)]
    #[test]
    fn breaking_more_runs_than_a_program_may_open_files_are_read() {
        const RUN_COUNT: usize = 600;
        /// What the other tests of this program may open meanwhile.
        const OTHERS_OPEN: usize = 200;
        let open_files = || std::fs::read_dir("/dev/fd").unwrap().count();
        let directory =
            crate::test_folders::own_folder().join(format!("census-runs-{}", std::process::id()));
        let open_before = open_files();
        let runs: Vec<CensusRun> = (0..RUN_COUNT)
            .map(|number| CensusRun::write(&directory, number, &[size_as_u64(number)]).unwrap())
            .collect();
        assert!(open_files() < open_before + OTHERS_OPEN);
        let expected: Vec<u64> = (0..size_as_u64(RUN_COUNT)).collect();
        assert_eq!(sorted_range_of(&runs, 0), Ok(expected));
        drop(runs);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
        std::fs::remove_dir(&directory).unwrap();
    }

    /// The first keys of each range, and the last one before the next: each range has its own, from every
    /// run, in order.
    #[test]
    fn passing_each_range_holds_the_keys_that_start_with_its_bits() {
        let keys_of_range = |range_position: usize| {
            let first = size_as_u64(range_position) << 58;
            [first, first + 1, first + ((1 << 58) - 1)]
        };
        let all_keys: Vec<u64> = (0..KEY_RANGE_COUNT).flat_map(keys_of_range).collect();
        let some_keys = [3, 5 << 58];
        let runs = [
            CensusRun::in_memory(all_keys),
            CensusRun::in_memory(some_keys.to_vec()),
        ];
        for range_position in 0..KEY_RANGE_COUNT {
            let mut expected = keys_of_range(range_position).to_vec();
            expected.extend(
                some_keys
                    .iter()
                    .filter(|key| **key >> 58 == size_as_u64(range_position)),
            );
            expected.sort_unstable();
            assert_eq!(sorted_range_of(&runs, range_position), Ok(expected));
        }
    }
}
