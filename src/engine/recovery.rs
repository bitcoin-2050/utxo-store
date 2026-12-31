// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Opening an engine: the manifest, the journal chain replayed (units and merge records),
//! the leftovers of interrupted steps deleted, the tables and segments read back.
//!
//! The order matters for crash safety. The directory and the journals kept are synced
//! before anything is deleted: a file is only deleted once the state that no longer names
//! it is durable, even when that state was only in the system's cache when the engine was
//! last stopped (a merge record written, then the process ended before its sync). With nothing
//! to delete, and a mark that says the last unit is synced, there is nothing to wait for; the
//! names of the files are then synced with the first flush.

use std::collections::{BTreeSet, HashMap};
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;

use crate::engine::coin_set::CoinSet;
use crate::engine::cold::{ColdIndex, ColdSegment};
use crate::engine::deletion_list::{deletion_list_file_name, open_deletion_list};
use crate::engine::error::{EngineError, JournalFault, io_error};
use crate::engine::fault::FaultPlan;
use crate::engine::files::{
    DeletionDurability, DiskSync, delete_files, highest_file_number, named_files, sync_directory,
    sync_together, table_file_name, unnamed_files,
};
use crate::engine::hashed_key::KeyHasher;
use crate::engine::journal_file::{
    ChainFiles, ChainReplay, discover_chain, replay_chain, sync_journal_file,
};
use crate::engine::journal_format::UnitCommit;
use crate::engine::manifest::{Manifest, SegmentEntry};
use crate::engine::obfuscation::ObfuscationKey;
use crate::engine::open_files::OpenFiles;
use crate::engine::options::DamagedJournal;
use crate::engine::segment_file::{SegmentFiles, open_segment_file_checked, segment_file_name};
use crate::engine::segment_opening::SegmentOpening;
use crate::engine::sorted_run::SortedRun;
use crate::engine::synced_mark::read_synced_mark;
use crate::engine::table_file::read_table_file;
use crate::engine::txid_filter::TxidFilterBuilder;
use crate::engine::young::{ChangeLog, TouchedKeys, YoungZone};
use crate::held_files;
use crate::in_order::at_the_same_time;
use crate::script_table::ScriptTable;

/// The tables of an engine, by file number, with the size of each file.
pub(crate) type ReadTables = HashMap<u64, (Arc<ScriptTable>, u64)>;

/// What a bulk load wrote and still holds, adopted by the opening instead of read back
/// ([`crate::engine::BulkLoad::finish_adopting_written`]): its table, with the number and
/// size of its file, and its segments, each with its directory of pages and its filter,
/// in the order the manifest names them; and the secret hash their filters were built
/// with, which the opened engine must query them with.
pub(crate) struct AdoptedSegments {
    pub(crate) key_hasher: KeyHasher,
    pub(crate) table_file_number: u64,
    pub(crate) table: Arc<ScriptTable>,
    pub(crate) table_size_bytes: u64,
    pub(crate) segments: Vec<ColdSegment>,
}

/// What opening recovered, before the engine is assembled.
pub(crate) struct Recovered {
    pub(crate) replay: ChainReplay,
    pub(crate) coin_set: CoinSet,
    pub(crate) files: SegmentFiles,
    /// The size of each table file, by file number.
    pub(crate) table_file_bytes: HashMap<u64, u64>,
    /// Whether the opening brought the names of the files to the disk.
    pub(crate) is_directory_synced: bool,
    pub(crate) deleted_files: Vec<String>,
    pub(crate) next_file_number: u64,
    /// The last unit that the mark beside the journals says is synced; `None` when the mark is lost.
    pub(crate) synced_sequence: Option<u64>,
}

/// What an opening reads the durable state with: its directory, its manifest, the
/// builder of its filters, its faults (in tests) and the key its files are obfuscated by.
#[derive(Clone, Copy)]
pub(crate) struct RecoveryInputs<'inputs> {
    pub(crate) directory: &'inputs Path,
    pub(crate) manifest: &'inputs Manifest,
    pub(crate) filter_builder: &'inputs TxidFilterBuilder,
    pub(crate) faults: &'inputs FaultPlan,
    pub(crate) obfuscation: ObfuscationKey,
    pub(crate) damaged_journal: DamagedJournal,
}

/// Replays the chain the manifest starts, cleans the directory, and reads every table and
/// segment the durable state names, or adopts those `adopted` holds.
///
/// The disk is waited for while the pages are read: neither needs the other.
pub(crate) fn recover(
    inputs: RecoveryInputs<'_>,
    adopted: Option<AdoptedSegments>,
) -> Result<Recovered, EngineError> {
    let replayed = replay(inputs)?;
    let (cleaned, read) = at_the_same_time(&|| sync_then_clean(inputs, &replayed), || {
        read_files(inputs, adopted, &replayed.replay)
    });
    let cleaned = cleaned?;
    let read = read?;
    let table_file_bytes = file_sizes_of(&read.tables);
    let last_commit = replayed.replay.report.last_commit;
    let (coin_set, files) = read.into_coin_set(inputs, replayed.young, last_commit)?;
    Ok(Recovered {
        replay: replayed.replay,
        coin_set,
        files,
        table_file_bytes,
        is_directory_synced: cleaned.is_directory_synced,
        deleted_files: cleaned.deleted_files,
        next_file_number: cleaned.next_file_number,
        synced_sequence: replayed.synced_sequence,
    })
}

/// The coins of the state that the chain and its manifest give, and the files their pages are in. Nothing is
/// written, nor synced: what the state does not name is left there.
pub(crate) fn recover_to_read(
    inputs: RecoveryInputs<'_>,
) -> Result<(CoinSet, SegmentFiles), EngineError> {
    let replayed = replay(inputs)?;
    let read = read_files(inputs, None, &replayed.replay)?;
    let last_commit = replayed.replay.report.last_commit;
    read.into_coin_set(inputs, replayed.young, last_commit)
}

/// The tables, the segments and the runs of the durable state, their pages checked.
struct ReadFiles {
    tables: ReadTables,
    segments: Vec<Arc<ColdSegment>>,
    /// Newest first.
    runs: Vec<Arc<SortedRun>>,
    files: SegmentFiles,
}

impl ReadFiles {
    /// The set of these files under `young`, at `last_commit`.
    fn into_coin_set(
        self,
        inputs: RecoveryInputs<'_>,
        young: YoungZone,
        last_commit: UnitCommit,
    ) -> Result<(CoinSet, SegmentFiles), EngineError> {
        let manifest = inputs.manifest;
        let current_table_number = manifest.table_file_number;
        let current_table = self
            .tables
            .get(&current_table_number)
            .map(|(table, _)| Arc::clone(table))
            .ok_or_else(|| missing_table(current_table_number))?;
        let coin_set = CoinSet {
            cold: ColdIndex {
                runs: self.runs,
                segments: self.segments,
                current_table,
                current_table_number,
                key_hasher: inputs.filter_builder.key_hasher.clone(),
            },
            young,
            frozen: None,
            cold_coin_count_at_flush: manifest.coin_count_at_commit,
            last_commit,
            scratch_log: ChangeLog::default(),
            scratch_touched: TouchedKeys::default(),
        };
        Ok((coin_set, self.files))
    }
}

/// The size of the file of each table.
fn file_sizes_of(tables: &ReadTables) -> HashMap<u64, u64> {
    let sizes = tables.iter();
    sizes
        .map(|(number, (_, size_bytes))| (*number, *size_bytes))
        .collect()
}

fn read_files(
    inputs: RecoveryInputs<'_>,
    adopted: Option<AdoptedSegments>,
    replay: &ChainReplay,
) -> Result<ReadFiles, EngineError> {
    let (tables, adopted_segments) = tables_and_adopted_segments(inputs, adopted, replay)?;
    let opener = SegmentOpener {
        directory: inputs.directory,
        tables: &tables,
        filter_builder: inputs.filter_builder,
        obfuscation: inputs.obfuscation,
    };
    let mut files = SegmentFiles {
        open: OpenFiles::default(),
        obfuscation: inputs.obfuscation,
        read_counters: Arc::default(),
        page_cache: None,
    };
    let entries = &replay.segments;
    let mut segments = match adopted_segments {
        Some(written) => opener.adopt_segments(written, entries, &mut files.open)?,
        None => opener.open_segments(entries, &mut files.open)?,
    };
    mark_merged_through(&mut segments, &inputs.manifest.merged_through_runs);
    let runs = opener.open_runs(inputs.manifest, &mut files)?;
    Ok(ReadFiles {
        tables,
        segments,
        runs,
        files,
    })
}

/// The journal chain replayed.
struct Replayed {
    replay: ChainReplay,
    young: YoungZone,
    synced_sequence: Option<u64>,
}

/// Replays the chain the manifest starts into a young zone, and refuses it when what it lacks was on the
/// disk for good. Nothing is changed.
fn replay(inputs: RecoveryInputs<'_>) -> Result<Replayed, EngineError> {
    let RecoveryInputs {
        directory,
        manifest,
        filter_builder,
        obfuscation,
        damaged_journal,
        ..
    } = inputs;
    let chain = discover_chain(directory, manifest, obfuscation)?;
    let mut young = YoungZone::with_hasher(filter_builder.key_hasher.clone());
    let replay = replay_chain(&chain, manifest, &mut young, obfuscation, damaged_journal)?;
    let synced_sequence = read_synced_mark(directory, obfuscation)?;
    if damaged_journal == DamagedJournal::Refuse {
        refuse_missing_units(&chain, &replay, synced_sequence)?;
    }
    refuse_missing_files(directory, manifest, &replay.segments, damaged_journal)?;
    Ok(Replayed {
        replay,
        young,
        synced_sequence,
    })
}

/// The directory once cleaned of what the durable state no longer names.
struct Cleaned {
    is_directory_synced: bool,
    deleted_files: Vec<String>,
    next_file_number: u64,
}

/// Syncs the state that replay found, then deletes the files it does not name. A store that was closed after a
/// flush needs neither: its mark says that its last unit is on the disk, and nothing is left to delete.
fn sync_then_clean(
    inputs: RecoveryInputs<'_>,
    replayed: &Replayed,
) -> Result<Cleaned, EngineError> {
    let RecoveryInputs {
        directory,
        manifest,
        faults,
        ..
    } = inputs;
    let replay = &replayed.replay;
    let kept_paths: Vec<_> = replay.kept.iter().map(|kept| kept.path.clone()).collect();
    let named = named_files(manifest, &replay.segments, &kept_paths);
    let unnamed = unnamed_files(directory, &named)?;
    let is_all_synced = replayed.synced_sequence == Some(replay.report.last_commit.sequence);
    let is_directory_synced = !unnamed.is_empty() || !is_all_synced;
    if is_directory_synced {
        sync_state(directory, replay, faults)?;
    }
    let deleted_files = delete_files(directory, &unnamed, faults, DeletionDurability::Synced)?;
    let next_file_number = highest_file_number(directory)?
        .map_or(0, |highest| highest.saturating_add(1))
        .max(manifest.next_file_number);
    Ok(Cleaned {
        is_directory_synced,
        deleted_files,
        next_file_number,
    })
}

/// Syncs the directory and the journals kept.
fn sync_state(
    directory: &Path,
    replay: &ChainReplay,
    faults: &FaultPlan,
) -> Result<(), EngineError> {
    let mut syncs: Vec<DiskSync<'_>> = vec![Box::new(|| sync_directory(directory, faults))];
    for kept in &replay.kept {
        syncs.push(Box::new(|| {
            // Windows refuses to flush a file opened for reading alone.
            let file = held_files::open_with(OpenOptions::new().write(true), &kept.path)
                .map_err(io_error("opening journal", &kept.path))?;
            sync_journal_file(&file, &kept.path, faults)
        }));
    }
    sync_together(syncs)
}

/// Refuses a chain that ends before the last unit marked as synced: a journal was cut, or is missing.
fn refuse_missing_units(
    chain: &ChainFiles,
    replay: &ChainReplay,
    synced_sequence: Option<u64>,
) -> Result<(), EngineError> {
    let last_readable = replay.report.last_commit;
    let Some(synced_sequence) = synced_sequence else {
        return Ok(());
    };
    let Some(last_journal) = replay.kept.last() else {
        return Ok(());
    };
    if synced_sequence <= last_readable.sequence {
        return Ok(());
    }
    let is_cut = replay.report.dropped_tail.is_some();
    let (path, fault) = match &chain.unreadable {
        Some(unreadable) if !is_cut => (unreadable, JournalFault::DamagedAfter { offset_bytes: 0 }),
        _ if is_cut => {
            let offset_bytes = last_journal.valid_length_bytes;
            (
                &last_journal.path,
                JournalFault::DamagedAfter { offset_bytes },
            )
        }
        _ => (&last_journal.path, JournalFault::NextOneMissing),
    };
    Err(EngineError::JournalDamaged {
        path: path.clone(),
        fault,
        last_readable,
        synced_sequence,
    })
}

/// Refuses a state that names a file which is gone, before anything is deleted: what replaced it is then named
/// by nothing, and would be deleted too.
fn refuse_missing_files(
    directory: &Path,
    manifest: &Manifest,
    segments: &[SegmentEntry],
    damaged_journal: DamagedJournal,
) -> Result<(), EngineError> {
    for segment in segments {
        let path = directory.join(segment_file_name(segment.number));
        let Err(error) = std::fs::metadata(&path) else {
            continue;
        };
        let is_gone = error.kind() == ErrorKind::NotFound;
        if is_gone && damaged_journal == DamagedJournal::GoBack {
            return Err(EngineError::NoWayBack { missing: path });
        }
        return Err(io_error("opening segment", &path)(error));
    }
    for (operation, file_name) in tables_and_files_of_runs(manifest, segments) {
        let path = directory.join(file_name);
        std::fs::metadata(&path).map_err(io_error(operation, &path))?;
    }
    Ok(())
}

/// The tables of `segments` and of the runs, and the files of the runs, each with what an error calls its
/// opening. No journal changes them: they are those of the manifest.
fn tables_and_files_of_runs(
    manifest: &Manifest,
    segments: &[SegmentEntry],
) -> Vec<(&'static str, String)> {
    let mut files = Vec::new();
    let mut tables = BTreeSet::from([manifest.table_file_number]);
    tables.extend(segments.iter().map(|segment| segment.table_file_number));
    for run in &manifest.runs {
        for segment in &run.coins {
            tables.insert(segment.table_file_number);
            files.push(("opening segment", segment_file_name(segment.number)));
        }
        let deletions = deletion_list_file_name(run.deletions_number);
        files.push(("opening deletion list", deletions));
    }
    files.extend(
        tables
            .into_iter()
            .map(|number| ("reading table size", table_file_name(number))),
    );
    files
}

/// The tables the durable state names, read; or adopted, with the segments to adopt.
fn tables_and_adopted_segments(
    inputs: RecoveryInputs<'_>,
    adopted: Option<AdoptedSegments>,
    replay: &ChainReplay,
) -> Result<(ReadTables, Option<Vec<ColdSegment>>), EngineError> {
    let manifest = inputs.manifest;
    let run_segments = manifest
        .runs
        .iter()
        .flat_map(|run| run.coins.iter().cloned());
    let table_entries: Vec<SegmentEntry> = replay
        .segments
        .iter()
        .cloned()
        .chain(run_segments)
        .collect();
    if let Some(adopted) = adopted {
        return adopted_tables(
            inputs.directory,
            adopted,
            manifest.table_file_number,
            &table_entries,
        );
    }
    let tables = read_tables(
        inputs.directory,
        manifest.table_file_number,
        &table_entries,
        inputs.obfuscation,
    )?;
    Ok((tables, None))
}

/// The tables of `adopted`, its one table, which must be every table the state names, its
/// file of the size the load wrote; and its segments, to adopt.
fn adopted_tables(
    directory: &Path,
    adopted: AdoptedSegments,
    current_table_number: u64,
    segments: &[SegmentEntry],
) -> Result<(ReadTables, Option<Vec<ColdSegment>>), EngineError> {
    let named_tables = std::iter::once(current_table_number)
        .chain(segments.iter().map(|segment| segment.table_file_number));
    for named in named_tables {
        if named != adopted.table_file_number {
            return Err(EngineError::AdoptedTableMismatch {
                adopted: adopted.table_file_number,
                named,
            });
        }
    }
    let path = directory.join(table_file_name(adopted.table_file_number));
    let found_bytes = std::fs::metadata(&path)
        .map_err(io_error("reading table size", &path))?
        .len();
    if found_bytes != adopted.table_size_bytes {
        return Err(EngineError::AdoptedTableFileSize {
            number: adopted.table_file_number,
            expected_bytes: adopted.table_size_bytes,
            found_bytes,
        });
    }
    let mut tables = ReadTables::new();
    tables.insert(
        adopted.table_file_number,
        (adopted.table, adopted.table_size_bytes),
    );
    Ok((tables, Some(adopted.segments)))
}

/// The file of the adopted segment `cold`, the one `entry` names: the same number, the
/// size the manifest records, and the file checked as any segment's
/// ([`open_segment_file_checked`]).
fn adopted_segment_file(
    directory: &Path,
    cold: &ColdSegment,
    entry: &SegmentEntry,
) -> Result<std::fs::File, EngineError> {
    if cold.number != entry.number {
        return Err(EngineError::AdoptedSegmentNumber {
            adopted: cold.number,
            named: entry.number,
        });
    }
    if cold.file_size_bytes != entry.file_size_bytes {
        return Err(EngineError::SegmentFileSize {
            number: entry.number,
            expected_bytes: entry.file_size_bytes,
            found_bytes: cold.file_size_bytes,
        });
    }
    open_segment_file_checked(directory, entry)
}

/// The tables the durable state names: the current one and those of the segments.
fn read_tables(
    directory: &Path,
    current_table_number: u64,
    segments: &[SegmentEntry],
    obfuscation: ObfuscationKey,
) -> Result<ReadTables, EngineError> {
    let mut tables = ReadTables::new();
    let segment_tables = segments.iter().map(|segment| segment.table_file_number);
    for number in std::iter::once(current_table_number).chain(segment_tables) {
        if tables.contains_key(&number) {
            continue;
        }
        let (table, size_bytes) = read_table_file(directory, number, obfuscation)?;
        tables.insert(number, (Arc::new(table), size_bytes));
    }
    Ok(tables)
}

pub(crate) fn missing_table(number: u64) -> EngineError {
    EngineError::TableFile {
        description: format!("table {number} is named but not read"),
    }
}

/// Records in each segment the newest run merged into it, as the manifest lists
/// them (none under the default policy, whose manifest lists no number).
fn mark_merged_through(segments: &mut [Arc<ColdSegment>], merged_through_runs: &[u64]) {
    for (segment, merged_through) in segments.iter_mut().zip(merged_through_runs) {
        Arc::make_mut(segment).merged_through_run = *merged_through;
    }
}

/// What opening the files of a state needs: its directory, its tables, its filters' hash
/// and the key its files are obfuscated by.
struct SegmentOpener<'recovery> {
    directory: &'recovery Path,
    tables: &'recovery ReadTables,
    filter_builder: &'recovery TxidFilterBuilder,
    obfuscation: ObfuscationKey,
}

impl SegmentOpener<'_> {
    /// Opens the sorted runs `manifest` names, their files added to `files`.
    fn open_runs(
        &self,
        manifest: &Manifest,
        files: &mut SegmentFiles,
    ) -> Result<Vec<Arc<SortedRun>>, EngineError> {
        let mut runs = Vec::with_capacity(manifest.runs.len());
        for entry in &manifest.runs {
            let coins = self.open_segments(&entry.coins, &mut files.open)?;
            let (deletions_file, deletions) = open_deletion_list(
                self.directory,
                entry.deletions_number,
                entry.deletions_file_size_bytes,
                &self.filter_builder.key_hasher,
                self.obfuscation,
            )?;
            files
                .open
                .add_deletions(entry.deletions_number, deletions_file);
            runs.push(Arc::new(SortedRun {
                commit: entry.commit,
                coins,
                deletions,
            }));
        }
        Ok(runs)
    }

    /// Adopts `written`, the segments a bulk load wrote and still holds, for `entries`, the
    /// segments the manifest names: each must be the entry's, by number and size, and its
    /// file is opened for the reads to come, never read back here. The load encoded and
    /// checked their pages as it wrote them, and kept their directories and filters.
    fn adopt_segments(
        &self,
        written: Vec<ColdSegment>,
        entries: &[SegmentEntry],
        open_files: &mut OpenFiles,
    ) -> Result<Vec<Arc<ColdSegment>>, EngineError> {
        if written.len() != entries.len() {
            return Err(EngineError::AdoptedSegmentsMismatch {
                adopted_count: written.len(),
                named_count: entries.len(),
            });
        }
        let mut segments = Vec::with_capacity(entries.len());
        for (cold, entry) in written.into_iter().zip(entries) {
            let file = adopted_segment_file(self.directory, &cold, entry)?;
            open_files.add_segment(&cold, file);
            segments.push(Arc::new(cold));
        }
        Ok(segments)
    }

    /// Opens every segment of `entries`, its file added to `open_files`, and checks every page.
    fn open_segments(
        &self,
        entries: &[SegmentEntry],
        open_files: &mut OpenFiles,
    ) -> Result<Vec<Arc<ColdSegment>>, EngineError> {
        let opening = SegmentOpening {
            directory: self.directory,
            tables: self.tables,
            filter_builder: self.filter_builder,
            obfuscation: self.obfuscation,
        };
        let mut segments = Vec::with_capacity(entries.len());
        for opened in opening.open(entries)? {
            open_files.add_segment(&opened.cold, opened.file);
            segments.push(Arc::new(opened.cold));
        }
        Ok(segments)
    }
}
