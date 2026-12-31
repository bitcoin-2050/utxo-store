// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A census that several threads take at once: each borrows one of its own, and the keys of all of
//! them are counted together.

use std::fs;
use std::num::NonZeroUsize;
use std::ops::{ControlFlow, Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::engine::census_runs::CensusSpillError;
use crate::engine::script_census::{ScriptCensus, ranking_from_runs};
use crate::engine::script_ranking::ScriptRanking;
use crate::in_order::make_in_order;

/// The most keys left in memory for the ranking, all censuses together: 32 million, 256 MiB, a fifth
/// of those of mainnet. They are there already when the count ends, and more would add to what the
/// ranking takes.
const MOST_KEYS_IN_MEMORY: usize = 32 * 1024 * 1024;

/// Whether no census has written keys yet, and those of all of them are few enough to rank from the
/// memory.
fn can_stay_in_memory(censuses: &[ScriptCensus]) -> bool {
    let mut key_count = 0_usize;
    for census in censuses {
        let Some(in_memory) = census.key_count_in_memory() else {
            return false;
        };
        key_count = key_count.saturating_add(in_memory);
    }
    key_count <= MOST_KEYS_IN_MEMORY
}

/// Pass 1 of a [`ScriptCensus`] on several threads.
#[derive(Debug)]
pub struct SharedCensus {
    directory: PathBuf,
    chunk_keys: usize,
    censuses: Mutex<Censuses>,
}

#[derive(Debug, Default)]
struct Censuses {
    idle: Vec<ScriptCensus>,
    started_count: usize,
}

impl SharedCensus {
    /// An empty census whose threads each keep at most `chunk_keys` keys in memory, and write the
    /// others under `directory`, created by the first of them if absent. The ranking takes away all that they
    /// wrote, and `directory` with it when nothing else is there.
    #[must_use]
    pub fn spilling_into(directory: &Path, chunk_keys: usize) -> SharedCensus {
        SharedCensus {
            directory: directory.to_path_buf(),
            chunk_keys,
            censuses: Mutex::new(Censuses::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Censuses> {
        self.censuses.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The census of the calling thread until it drops it: borrow it for many scripts at once.
    #[must_use]
    pub fn borrow(&self) -> BorrowedCensus<'_> {
        let mut censuses = self.lock();
        let census = censuses.idle.pop().unwrap_or_else(|| {
            censuses.started_count = censuses.started_count.saturating_add(1);
            let directory = self.directory.join(censuses.started_count.to_string());
            ScriptCensus::spilling_into(&directory, self.chunk_keys)
        });
        BorrowedCensus {
            shared: self,
            census,
        }
    }

    /// The scripts whose sharing saves bytes, ranked by use, counted on `thread_count` threads.
    ///
    /// # Errors
    ///
    /// [`CensusSpillError`]: keys that could not be written or read.
    pub fn into_ranking(
        self,
        thread_count: NonZeroUsize,
    ) -> Result<ScriptRanking, CensusSpillError> {
        let censuses = self
            .censuses
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        let runs_of = if can_stay_in_memory(&censuses.idle) {
            |census: ScriptCensus| Ok(vec![census.into_run_in_memory()])
        } else {
            ScriptCensus::into_runs
        };
        let mut idle = censuses.idle.into_iter();
        let mut runs = Vec::new();
        // The caller never ends the work before the last census.
        let _made = make_in_order(
            thread_count,
            &mut || idle.next(),
            &runs_of,
            &mut |of_census| {
                runs.extend(of_census);
                ControlFlow::Continue(())
            },
        )?;
        let ranking = ranking_from_runs(&runs, thread_count);
        drop(runs); // their files go with them
        remove_empty_directories(&self.directory, censuses.started_count);
        ranking
    }
}

/// Takes away the directory of each census, then the one that holds them. One that is not empty stays: something else is
/// there. One that was never made is nothing to remove.
fn remove_empty_directories(directory: &Path, census_count: usize) {
    for number in 1..=census_count {
        fs::remove_dir(directory.join(number.to_string())).ok();
    }
    fs::remove_dir(directory).ok();
}

/// A [`ScriptCensus`] of a [`SharedCensus`], given back when it is dropped.
#[derive(Debug)]
pub struct BorrowedCensus<'shared> {
    shared: &'shared SharedCensus,
    census: ScriptCensus,
}

impl Deref for BorrowedCensus<'_> {
    type Target = ScriptCensus;

    fn deref(&self) -> &ScriptCensus {
        &self.census
    }
}

impl DerefMut for BorrowedCensus<'_> {
    fn deref_mut(&mut self) -> &mut ScriptCensus {
        &mut self.census
    }
}

impl Drop for BorrowedCensus<'_> {
    fn drop(&mut self) {
        let census = std::mem::take(&mut self.census);
        self.shared.lock().idle.push(census);
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        reason = "helpers of the tests: a failure is the test failure, with its location"
    )]

    use std::fs;
    use std::num::NonZeroUsize;
    use std::path::PathBuf;

    use super::{MOST_KEYS_IN_MEMORY, SharedCensus};
    use crate::engine::script_census::ScriptCensus;
    use crate::engine::script_ranking::ScriptRanking;

    const TWO_THREADS: NonZeroUsize = NonZeroUsize::new(2).unwrap();

    fn scratch_directory(name: &str) -> PathBuf {
        let name = format!("utxo-store-shared-census-{}-{name}", std::process::id());
        let directory = crate::test_folders::own_folder().join(name);
        fs::remove_dir_all(&directory).ok();
        directory
    }

    /// Forty scripts, each used as many times as its number.
    fn scripts() -> Vec<Vec<u8>> {
        let script_of = |byte| [&[0x00, 0x14][..], &[byte; 20]].concat();
        (1..=40_u8)
            .flat_map(|byte| vec![script_of(byte); usize::from(byte)])
            .collect()
    }

    /// The table of the ranking, encoded: its entries, in their order.
    fn table_of(mut ranking: ScriptRanking) -> Vec<u8> {
        for script in scripts() {
            ranking.offer(&script);
        }
        ranking.into_table().unwrap().encode()
    }

    fn table_of_one_census() -> Vec<u8> {
        let mut census = ScriptCensus::default();
        for script in scripts() {
            census.add(&script);
        }
        table_of(census.into_ranking())
    }

    /// Two borrowed at once, as by two threads, each half of the scripts.
    fn counted_by_two(directory: &std::path::Path, chunk_keys: usize) -> SharedCensus {
        let shared = SharedCensus::spilling_into(directory, chunk_keys);
        {
            let mut borrowed = [shared.borrow(), shared.borrow()];
            for (position, script) in scripts().iter().enumerate() {
                if let Some(census) = borrowed.get_mut(position % 2) {
                    census.add(script);
                }
            }
        }
        shared
    }

    /// Keys written to the disk, and those still in memory at the end, are all counted.
    #[test]
    fn inverse_two_censuses_that_wrote_their_keys_rank_as_one() {
        let directory = scratch_directory("written");
        let shared = counted_by_two(&directory, 97);
        assert_ne!(fs::read_dir(&directory).unwrap().count(), 0);
        let ranking = shared.into_ranking(TWO_THREADS).unwrap();
        assert_eq!(table_of(ranking), table_of_one_census());
        assert!(!directory.exists());
    }

    /// What the census wrote goes away, and what somebody else put beside does not.
    #[test]
    fn neutral_another_file_of_the_directory_stays() {
        let directory = scratch_directory("beside");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("notes"), "mine").unwrap();
        let shared = counted_by_two(&directory, 97);
        shared.into_ranking(TWO_THREADS).unwrap();
        let left = fs::read_dir(&directory).unwrap();
        let names: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(names, ["notes"]);
        fs::remove_dir_all(&directory).unwrap();
    }

    /// Few enough keys are ranked where they are: the disk is not touched.
    #[test]
    fn neutral_keys_that_fit_in_memory_are_never_written() {
        let directory = scratch_directory("in-memory");
        let shared = counted_by_two(&directory, 10_000);
        let ranking = shared.into_ranking(TWO_THREADS).unwrap();
        assert_eq!(table_of(ranking), table_of_one_census());
        assert!(!directory.exists());
    }

    #[test]
    fn derived_the_keys_ranked_from_memory_take_256_mebibytes_at_most() {
        assert_eq!(MOST_KEYS_IN_MEMORY * size_of::<u64>(), 256 << 20);
    }
}
