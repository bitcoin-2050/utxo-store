// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Keeping the shared-scripts table up to date: a new generation, built from the set as
//! it is, that segments move to one by one as the round of merges reaches them.
//!
//! The table frozen at the load misses scripts that addresses reuse afterwards, and keeps entries
//! whose coins are all spent. Counting references would free dead entries but never find new
//! shared scripts. A rebuild finds both: two walks of the set (count, then fill), as at the load
//! (`script_census.rs`), on several threads. The new table becomes the current one in the manifest; a segment keeps
//! naming its old table until its next merge, which writes its coins against the new one
//! (`merge.rs`); an old table file is deleted when no segment names it. The disk holds two tables
//! during the round, one more table (about 200 MB on the mainnet).
//!
//! Under the runs policy it is made on a thread of its own, while blocks are applied, runs written, and
//! rounds go on ([`PageStore::start_script_table_rebuild`]). It reads the pages as they are when it
//! comes to them (`pages_while_open.rs`): a table is right whatever the set, only more or less useful.
//! With a snapshot, the rounds would have to stand still until its end, or write the segments again
//! while it keeps the old ones on the disk, a second copy of the pages. On a computer whose memory does
//! not hold the set, two walks of it take minutes: the runs would pile up, then the blocks wait.
//!
//! The choice of a rebuild over reference counts follows the drift measured on mainnet.

use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use std::{fs, io, thread};

use crate::engine::census_runs::CensusSpillError;
use crate::engine::error::{EngineError, io_error};
use crate::engine::fault::FaultPlan;
use crate::engine::files::{FileNumbers, replace_manifest};
use crate::engine::maintenance::MaintenanceMode;
use crate::engine::manifest::Manifest;
use crate::engine::obfuscation::ObfuscationKey;
use crate::engine::runs_threads::TableSource;
use crate::engine::script_census::CENSUS_SPILL_CHUNK_KEYS;
use crate::engine::set_in_parts::SetInParts;
use crate::engine::shared_census::SharedCensus;
use crate::engine::store::PageStore;
use crate::engine::table_file::write_table_file;
use crate::engine::walk_in_parts::{SnapshotInParts, ranges_without_cut_transactions};
use crate::held_files;
use crate::in_order::make_in_order;
use crate::script_table::ScriptTable;

/// The threads that walk the set: past these, they wait for the disk.
const MOST_WALKING_THREADS: NonZeroUsize = NonZeroUsize::new(8).unwrap();
/// Where the census writes the keys the memory has no room for, in the engine's directory, during a
/// rebuild.
pub(crate) const CENSUS_DIRECTORY_NAME: &str = "table-census";

/// Removes what a census left in `directory`, one that a stop cut short included; whether there was
/// one.
pub(crate) fn remove_census(directory: &Path) -> Result<bool, EngineError> {
    match held_files::remove_dir_all(directory) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error("removing the keys of a census", directory)(error)),
    }
}

/// The table of the scripts worth sharing in `set`, read twice on several threads, and how many
/// coins it holds.
///
/// # Errors
///
/// A storage failure, or that of `set`, which may end the walk.
fn table_of<Set: SetInParts<Failure = EngineError> + Sync>(
    set: &Set,
    census_directory: &Path,
    threads: NonZeroUsize,
) -> Result<(ScriptTable, u64), EngineError> {
    let census = SharedCensus::spilling_into(census_directory, CENSUS_SPILL_CHUNK_KEYS / threads);
    let count_part = |position: usize| -> Result<u64, EngineError> {
        let mut counted = census.borrow();
        let mut coin_count = 0;
        set.read_part(position, &mut |_outpoint, coin| {
            counted.add(&coin.script_pubkey);
            coin_count += 1;
            Ok(())
        })?;
        Ok(coin_count)
    };
    let mut positions = 0..set.part_count();
    let mut coins_walked = 0;
    // Every part is counted: the caller never ends the walk before the last.
    let _counted = make_in_order(
        threads,
        &mut || positions.next(),
        &count_part,
        &mut |coin_count| {
            coins_walked += coin_count;
            ControlFlow::Continue(())
        },
    )?;
    let mut ranking = census.into_ranking(threads).map_err(spill_error)?;
    ranking.offer_in_parts(set, threads)?;
    let table = ranking.into_table().map_err(EngineError::Table)?;
    Ok((table, coins_walked))
}

/// The threads that walk the set when nothing else goes on.
pub(crate) fn every_walking_thread() -> NonZeroUsize {
    let available = thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
    available.min(MOST_WALKING_THREADS)
}

/// A table made from a set, its file synced, named by no manifest yet.
pub(crate) struct WrittenTable {
    pub(crate) table: ScriptTable,
    pub(crate) number: u64,
    pub(crate) file_bytes: u64,
    pub(crate) coins_walked: u64,
}

/// Makes the table of `set` on `threads`, and writes its file in the engine's directory.
///
/// # Errors
///
/// A storage failure, or that of `set`, which may end the walk.
pub(crate) fn write_table_of<Set: SetInParts<Failure = EngineError> + Sync>(
    set: &Set,
    context: &TableContext<'_>,
) -> Result<WrittenTable, EngineError> {
    let census_directory = context.directory.join(CENSUS_DIRECTORY_NAME);
    remove_census(&census_directory)?;
    fs::create_dir(&census_directory).map_err(io_error(
        "creating the place of a census",
        &census_directory,
    ))?;
    let counted = table_of(set, &census_directory, context.threads);
    // Stopped by the end of the store, the census stays: it tells the next opening that a table was being
    // made. Whatever else the walks came to, it goes: the keys written there may take a gigabyte.
    let is_cut_short = matches!(counted, Err(EngineError::WalkStopped { .. }));
    if !is_cut_short {
        remove_census(&census_directory)?;
    }
    let (table, coins_walked) = counted?;
    let number = context.file_numbers.take()?;
    let file_bytes = write_table_file(
        context.directory,
        number,
        &table,
        context.faults,
        context.obfuscation,
    )?;
    Ok(WrittenTable {
        table,
        number,
        file_bytes,
        coins_walked,
    })
}

/// Where a table is written, and how.
pub(crate) struct TableContext<'engine> {
    pub(crate) directory: &'engine Path,
    pub(crate) file_numbers: &'engine FileNumbers,
    pub(crate) faults: &'engine FaultPlan,
    pub(crate) obfuscation: ObfuscationKey,
    pub(crate) threads: NonZeroUsize,
}

/// The rebuilds of a store's table: whether one is under way, and what the last one did.
#[derive(Debug, Default)]
pub(crate) struct TableRebuilds {
    pub(crate) is_under_way: bool,
    /// Until it is asked for.
    pub(crate) last_report: Option<TableRebuildReport>,
}

fn spill_error(error: CensusSpillError) -> EngineError {
    let message = error.to_string();
    let CensusSpillError::RunFile {
        path,
        operation,
        kind,
    } = error;
    EngineError::FileSystem {
        operation,
        path,
        kind,
        message,
    }
}

/// What a rebuild did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableRebuildReport {
    /// Entries of the table before.
    pub previous_entries: usize,
    /// Entries of the new table.
    pub entries: usize,
    /// Bytes of the new table's file.
    pub table_file_bytes: u64,
    /// Coins walked by each of the two passes.
    pub coins_walked: u64,
}

/// A table named by a manifest: the current one from then on.
pub(crate) struct MadeTable {
    pub(crate) table: Arc<ScriptTable>,
    pub(crate) number: u64,
    pub(crate) file_bytes: u64,
    pub(crate) coins_walked: u64,
    pub(crate) manifest: Manifest,
    pub(crate) manifest_bytes: u64,
}

impl PageStore {
    /// Builds a new generation of the script table from the set as it is, and makes it
    /// the current one; the segments move to it at their next merge.
    ///
    /// # Errors
    ///
    /// A storage error; the engine then stops, and reopening it finds the last manifest
    /// (with the old table current, when the new one was not yet named).
    pub fn rebuild_script_table(&mut self) -> Result<TableRebuildReport, EngineError> {
        self.wait_for_maintenance()?;
        let result = if self.has_sorted_runs_policy() {
            self.make_table_and_wait()
        } else {
            self.run_table_rebuild()
        };
        if let Err(failure) = &result {
            self.stop(failure);
        }
        result
    }

    /// Starts what [`PageStore::rebuild_script_table`] does, and returns: blocks are applied, and the
    /// maintenance goes on. [`PageStore::take_table_report`] tells once the table is the current one. The
    /// scripts counted are those of the coins on the disk; the coins still in memory are left out. A rebuild
    /// asked for during another does nothing.
    ///
    /// Under [`YoungZonePolicy::AgeInMemory`](crate::YoungZonePolicy::AgeInMemory), or
    /// [`MaintenanceMode::Lockstep`], the table is made before this returns.
    ///
    /// # Errors
    ///
    /// Those of [`PageStore::rebuild_script_table`].
    pub fn start_script_table_rebuild(&mut self) -> Result<(), EngineError> {
        self.ensure_running()?;
        let is_made_at_once =
            !self.has_sorted_runs_policy() || self.options.maintenance == MaintenanceMode::Lockstep;
        if is_made_at_once {
            let report = self.rebuild_script_table()?;
            self.table_rebuilds.last_report = Some(report);
            return Ok(());
        }
        if self.table_rebuilds.is_under_way {
            return Ok(());
        }
        let source = TableSource::PagesAsTheyAre {
            ranges: ranges_without_cut_transactions(
                &self.coin_set.cold.segments,
                self.options.merge_span_bytes,
            ),
        };
        let started = self.start_table(source, self.options.compacting_threads_now());
        if let Err(failure) = &started {
            self.stop(failure);
        }
        started
    }

    /// Whether a rebuild started is not done yet.
    pub fn is_table_rebuild_in_progress(&mut self) -> bool {
        self.service_maintenance();
        self.stopped_by.is_none() && self.table_rebuilds.is_under_way
    }

    /// What the last rebuild that ended did; asked for again, nothing until another ends.
    pub fn take_table_report(&mut self) -> Option<TableRebuildReport> {
        self.service_maintenance();
        self.table_rebuilds.last_report.take()
    }

    fn make_table_and_wait(&mut self) -> Result<TableRebuildReport, EngineError> {
        let set = Box::new(SnapshotInParts::cut_from(self.coin_walk_snapshot()?));
        self.start_table(TableSource::Snapshot(set), every_walking_thread())?;
        self.wait_for_every_job()?;
        self.table_rebuilds
            .last_report
            .take()
            .ok_or(EngineError::MaintenanceVanished)
    }

    /// Has the table of `source` made on `threads`.
    fn start_table(
        &mut self,
        source: TableSource,
        threads: NonZeroUsize,
    ) -> Result<(), EngineError> {
        self.maintenance.make_table(source, threads)?;
        self.count_runs_request();
        self.table_rebuilds.is_under_way = true;
        Ok(())
    }

    /// The table made on its thread is named: it is the current one.
    pub(crate) fn install_table(&mut self, made: MadeTable) {
        let MadeTable {
            table,
            number,
            file_bytes,
            coins_walked,
            manifest,
            manifest_bytes,
        } = made;
        self.table_rebuilds.last_report = Some(TableRebuildReport {
            previous_entries: self.coin_set.cold.current_table.len(),
            entries: table.len(),
            table_file_bytes: file_bytes,
            coins_walked,
        });
        self.coin_set.cold.current_table = table;
        self.coin_set.cold.current_table_number = number;
        self.table_file_bytes.insert(number, file_bytes);
        self.manifest = manifest;
        self.manifest_bytes = manifest_bytes;
        self.table_rebuilds.is_under_way = false;
    }

    /// The rebuild of the default policy, on the block's thread.
    fn run_table_rebuild(&mut self) -> Result<TableRebuildReport, EngineError> {
        let set = SnapshotInParts::cut_from(self.coin_walk_snapshot()?);
        let context = TableContext {
            directory: &self.directory,
            file_numbers: &self.file_numbers,
            faults: &self.faults,
            obfuscation: self.obfuscation,
            threads: every_walking_thread(),
        };
        let written = write_table_of(&set, &context)?;
        // The manifest keeps its base and its segments as of the base: only the current
        // table changes. Merge records after the base keep naming their own tables.
        let manifest = Manifest {
            table_file_number: written.number,
            next_file_number: self.file_numbers.peek(),
            ..self.manifest.clone()
        };
        let manifest_bytes =
            replace_manifest(&self.directory, &manifest, &self.faults, self.obfuscation)?;
        self.install_table(MadeTable {
            table: Arc::new(written.table),
            number: written.number,
            file_bytes: written.file_bytes,
            coins_walked: written.coins_walked,
            manifest,
            manifest_bytes,
        });
        self.table_rebuilds
            .last_report
            .take()
            .ok_or(EngineError::MaintenanceVanished)
    }

    /// Segments whose pages still refer to an older table than the current one.
    #[must_use]
    pub fn segments_on_older_tables(&self) -> usize {
        let current = self.coin_set.cold.current_table_number;
        let older = self
            .coin_set
            .cold
            .segments
            .iter()
            .filter(|segment| segment.table_file_number != current);
        older.count()
    }

    /// Bytes of the table files still named: the current one and those of segments.
    pub(crate) fn named_table_bytes(&self) -> u64 {
        let current = self.coin_set.cold.current_table_number;
        let mut named = vec![current];
        for segment in &self.coin_set.cold.segments {
            if !named.contains(&segment.table_file_number) {
                named.push(segment.table_file_number);
            }
        }
        named
            .iter()
            .filter_map(|number| self.table_file_bytes.get(number))
            .sum()
    }
}
