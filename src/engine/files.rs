// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The engine's directory: file names, the script table file, the manifest's atomic
//! replacement, and the removal of files no manifest names.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::engine::deletion_list::{DELETION_LIST_EXTENSION, deletion_list_file_name};
use crate::engine::directory_lock::LOCK_FILE_NAME;
use crate::engine::error::{EngineError, io_error};
use crate::engine::fault::{FaultPlan, WriteStep};
use crate::engine::journal_file::{JOURNAL_EXTENSION, journal_file_name};
use crate::engine::manifest::{
    MANIFEST_MAGIC, MAX_MANIFEST_FILE_BYTES, Manifest, SegmentEntry, decode_manifest,
    encode_manifest,
};
use crate::engine::obfuscation::{OBFUSCATION_KEY_FILE_NAME, ObfuscationKey};
use crate::engine::segment_file::{SEGMENT_EXTENSION, segment_file_name};
use crate::engine::synced_mark::SYNCED_MARK_FILE_NAME;
use crate::engine::unfinished_load::LOAD_MARK_FILE_NAME;
use crate::held_files;
use crate::in_order::make_on_threads;
use crate::sizes::size_as_u64;

/// The manifest's file name.
pub(crate) const MANIFEST_FILE_NAME: &str = "MANIFEST";
/// The largest segment file the engine reads whole: a storage choice, sixteen times the
/// 64 MiB target (a segment only passes its target by the outputs of one transaction).
pub(crate) const MAX_SEGMENT_FILE_BYTES: u64 = 1 << 30;
/// Where a new manifest is written before it is renamed.
const PARTIAL_MANIFEST_FILE_NAME: &str = "MANIFEST.partial";
/// Digits of the hexadecimal number every numbered file name starts with.
const FILE_NUMBER_DIGITS: usize = 16;
const HEXADECIMAL_RADIX: u32 = 16;

/// The extension of every table file.
const TABLE_EXTENSION: &str = "table";

/// The file name of table `number`.
pub(crate) fn table_file_name(number: u64) -> String {
    format!("{number:016x}.{TABLE_EXTENSION}")
}

/// Whether the engine writes files of this name: a manifest, a mark, or a numbered file with one of its
/// extensions.
fn is_engine_file_name(file_name: &str) -> bool {
    const NUMBERED_EXTENSIONS: [&str; 4] = [
        TABLE_EXTENSION,
        SEGMENT_EXTENSION,
        JOURNAL_EXTENSION,
        DELETION_LIST_EXTENSION,
    ];
    const NAMED_ALONE: [&str; 4] = [
        MANIFEST_FILE_NAME,
        PARTIAL_MANIFEST_FILE_NAME,
        LOAD_MARK_FILE_NAME,
        SYNCED_MARK_FILE_NAME,
    ];
    if NAMED_ALONE.contains(&file_name) {
        return true;
    }
    let has_engine_extension = file_name
        .split_once('.')
        .is_some_and(|(_, extension)| NUMBERED_EXTENSIONS.contains(&extension));
    has_engine_extension && file_number_of(file_name).is_some()
}

/// A file written whole, that a power cut may still lose: no manifest may name it yet.
pub(crate) struct UnsyncedFile {
    file: File,
    path: PathBuf,
    /// What syncing it is called, in an error.
    syncing: &'static str,
}

impl UnsyncedFile {
    /// `file`, found at `path`, whose sync an error calls `syncing`.
    pub(crate) fn new(file: File, path: PathBuf, syncing: &'static str) -> UnsyncedFile {
        UnsyncedFile {
            file,
            path,
            syncing,
        }
    }

    /// Brings the file to the disk for good.
    ///
    /// # Errors
    ///
    /// The file's failure.
    pub(crate) fn sync(self) -> Result<(), EngineError> {
        self.sync_and_note(&FaultPlan::none())
    }

    /// The same, noted in `faults` for the tests of a power cut.
    pub(crate) fn sync_and_note(self, faults: &FaultPlan) -> Result<(), EngineError> {
        self.file
            .sync_all()
            .map_err(io_error(self.syncing, &self.path))?;
        faults.note_synced(&self.path);
        Ok(())
    }
}

/// Replaces the manifest: written beside, synced, renamed over the old one, then the
/// directory synced so that the rename itself is durable. Returns its size.
pub(crate) fn replace_manifest(
    directory: &Path,
    manifest: &Manifest,
    faults: &FaultPlan,
    obfuscation: ObfuscationKey,
) -> Result<u64, EngineError> {
    let (written, size_bytes) = write_manifest_beside(directory, manifest, faults, obfuscation)?;
    written.sync()?;
    put_manifest_in_place(directory, faults)?;
    Ok(size_bytes)
}

/// Writes the manifest beside the one in use, where nothing reads it. Returns its file, to sync before it is
/// put in place, and its size.
pub(crate) fn write_manifest_beside(
    directory: &Path,
    manifest: &Manifest,
    faults: &FaultPlan,
    obfuscation: ObfuscationKey,
) -> Result<(UnsyncedFile, u64), EngineError> {
    faults.check(WriteStep::ManifestWrite)?;
    let partial_path = directory.join(PARTIAL_MANIFEST_FILE_NAME);
    let mut encoded = encode_manifest(manifest);
    obfuscation.apply(&mut encoded, 0);
    let mut file =
        held_files::create(&partial_path).map_err(io_error("creating manifest", &partial_path))?;
    file.write_all(&encoded)
        .map_err(io_error("writing manifest", &partial_path))?;
    let written = UnsyncedFile::new(file, partial_path, "syncing manifest");
    Ok((written, size_as_u64(encoded.len())))
}

/// Gives the manifest written beside, and synced, the place of the one in use, durably.
pub(crate) fn put_manifest_in_place(
    directory: &Path,
    faults: &FaultPlan,
) -> Result<(), EngineError> {
    faults.check(WriteStep::ManifestRename)?;
    let partial_path = directory.join(PARTIAL_MANIFEST_FILE_NAME);
    let manifest_path = directory.join(MANIFEST_FILE_NAME);
    // Waits for the end of a copy, though every round may wait with it: none can go on before this file is
    // replaced, and it is a small one.
    held_files::rename(&partial_path, &manifest_path)
        .map_err(io_error("renaming manifest", &manifest_path))?;
    sync_directory(directory, faults)
}

/// Creates `directory` and those above it that are missing. Returns those that got a new name, to sync
/// ([`sync_new_name`]) before the store is said to be durable: the name of a directory is in the one above,
/// and without it on the disk a power cut would take away the whole store.
pub(crate) fn create_directory(directory: &Path) -> Result<Vec<PathBuf>, EngineError> {
    let given_new_names = directories_given_new_names(directory);
    fs::create_dir_all(directory).map_err(io_error("creating engine directory", directory))?;
    Ok(given_new_names)
}

/// Syncs `above`, where the name of a directory was written.
pub(crate) fn sync_new_name(above: &Path, faults: &FaultPlan) -> Result<(), EngineError> {
    match sync_directory(above, faults) {
        // Whoever may create here may not always open: the system writes the name in its own time.
        Err(EngineError::FileSystem {
            kind: io::ErrorKind::PermissionDenied,
            ..
        }) => Ok(()),
        synced => synced,
    }
}

/// The directories, some of them still missing, where creating `directory` writes a name.
fn directories_given_new_names(directory: &Path) -> Vec<PathBuf> {
    let missing = directory.ancestors().take_while(|path| !path.exists());
    missing
        .filter_map(Path::parent)
        .map(|above| {
            if above.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                above.to_path_buf()
            }
        })
        .collect()
}

/// Something to bring to the disk for good.
pub(crate) type DiskSync<'sync> = Box<dyn FnOnce() -> Result<(), EngineError> + Send + 'sync>;

/// The syncs waited for at once: past a few, they wait for each other in the drive.
const MOST_SYNCS_AT_ONCE: usize = 16;

/// Does `syncs` at the same time: a drive that empties its cache for one of them empties it for those that
/// wait beside it, and eight files take the time of two or three. None is on the disk before the others: what
/// must come after them all is not to be among them.
///
/// # Errors
///
/// The first failure, in their order; each of them has been tried or has ended by then.
pub(crate) fn sync_together(syncs: Vec<DiskSync<'_>>) -> Result<(), EngineError> {
    let thread_count = match syncs.len() {
        0 | 1 => 0,
        several => several.min(MOST_SYNCS_AT_ONCE),
    };
    let mut waiting = syncs.into_iter();
    // The caller never ends the work before the last sync.
    let _synced = make_on_threads(
        thread_count,
        &mut || waiting.next(),
        &|sync: DiskSync<'_>| sync(),
        &mut |()| ControlFlow::Continue(()),
    )?;
    Ok(())
}

/// Makes the directory's entries (created, renamed, deleted files) durable.
pub(crate) fn sync_directory(directory: &Path, faults: &FaultPlan) -> Result<(), EngineError> {
    open_directory(directory)
        .and_then(|opened| opened.sync_all())
        .map_err(io_error("syncing directory", directory))?;
    faults.note_synced(directory);
    Ok(())
}

#[cfg(not(windows))]
fn open_directory(directory: &Path) -> io::Result<File> {
    held_files::open(directory)
}

/// Windows opens a directory as a file only when told so, and brings to the disk only what is open for
/// writing.
#[cfg(windows)]
fn open_directory(directory: &Path) -> io::Result<File> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    /// `CreateFileW`'s flag for a directory.
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    held_files::open_with(
        OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS),
        directory,
    )
}

/// Reads the manifest, `None` when the directory has none.
pub(crate) fn read_manifest(
    directory: &Path,
    obfuscation: ObfuscationKey,
) -> Result<Option<(Manifest, u64)>, EngineError> {
    let path = directory.join(MANIFEST_FILE_NAME);
    let size_bytes = match fs::metadata(&path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error("reading manifest size", &path)(error)),
    };
    if size_bytes > MAX_MANIFEST_FILE_BYTES {
        return Err(EngineError::FileAboveBound {
            path,
            size_bytes,
            bound_bytes: MAX_MANIFEST_FILE_BYTES,
        });
    }
    let read = held_files::read(&path).map_err(io_error("reading manifest", &path))?;
    let bytes = obfuscation.applied_to_file(read);
    let manifest = decode_manifest(&bytes).map_err(EngineError::Manifest)?;
    Ok(Some((manifest, size_as_u64(bytes.len()))))
}

/// Whether the manifest of `directory`, a directory without a key file, reads with the
/// key its first bytes give: its magic masked by a key. Then its files are masked and
/// the key is lost; a manifest damaged in clear gives no key that reads it, since its
/// checksum would have to match too.
///
/// # Errors
///
/// The manifest cannot be read.
pub(crate) fn manifest_reads_with_a_lost_key(directory: &Path) -> Result<bool, EngineError> {
    let path = directory.join(MANIFEST_FILE_NAME);
    let bytes = held_files::read(&path).map_err(io_error("reading manifest", &path))?;
    let Some(first_bytes) = bytes.first_chunk::<{ MANIFEST_MAGIC.len() }>() else {
        return Ok(false);
    };
    let mut candidate_key = [0_u8; MANIFEST_MAGIC.len()];
    for (position, key_byte) in candidate_key.iter_mut().enumerate() {
        let read_byte = first_bytes.get(position).copied().unwrap_or_default();
        let magic_byte = MANIFEST_MAGIC.get(position).copied().unwrap_or_default();
        *key_byte = read_byte ^ magic_byte;
    }
    let key = ObfuscationKey::from_bytes(candidate_key);
    if key.is_none() {
        return Ok(false);
    }
    let unmasked = key.applied_to_file(bytes);
    Ok(decode_manifest(&unmasked).is_ok())
}

/// The names of every file the durable state needs: the manifest, the lock, the mark, the journals
/// of the chain, the segments as replay left them (the manifest's, edited by the merge
/// records), their tables and the current table.
pub(crate) fn named_files(
    manifest: &Manifest,
    segments: &[SegmentEntry],
    chain_journals: &[PathBuf],
) -> HashSet<String> {
    let mut names = HashSet::new();
    names.insert(MANIFEST_FILE_NAME.to_string());
    names.insert(LOCK_FILE_NAME.to_string());
    names.insert(OBFUSCATION_KEY_FILE_NAME.to_string());
    names.insert(SYNCED_MARK_FILE_NAME.to_string());
    names.insert(table_file_name(manifest.table_file_number));
    for journal in chain_journals {
        if let Some(name) = journal.file_name() {
            names.insert(name.to_string_lossy().into_owned());
        }
    }
    for segment in segments {
        names.insert(segment_file_name(segment.number));
        names.insert(table_file_name(segment.table_file_number));
    }
    for run in &manifest.runs {
        for segment in &run.coins {
            names.insert(segment_file_name(segment.number));
            names.insert(table_file_name(segment.table_file_number));
        }
        names.insert(deletion_list_file_name(run.deletions_number));
    }
    names
}

/// Deletes `paths`, obsolete under the durable `manifest`, as [`delete_files`]
/// does; first refuses them all when one of them is a file `manifest` still names (its
/// segments, its runs' files, its base journal, its tables). A durable manifest then never
/// names a file gone, whatever a defect elsewhere.
///
/// # Errors
///
/// [`EngineError::DeletingNamedFile`], nothing deleted; or the deletion's failure.
pub(crate) fn delete_files_unnamed_by(
    manifest: &Manifest,
    step: &'static str,
    directory: &Path,
    paths: &[PathBuf],
    faults: &FaultPlan,
) -> Result<Vec<String>, EngineError> {
    let base = directory.join(journal_file_name(manifest.journal_file_number));
    let named = named_files(manifest, &manifest.segments, &[base]);
    for path in paths {
        let name = path
            .file_name()
            .map_or_else(String::new, |found| found.to_string_lossy().into_owned());
        if named.contains(&name) {
            return Err(EngineError::DeletingNamedFile {
                step,
                path: path.clone(),
            });
        }
    }
    delete_files(directory, paths, faults, DeletionDurability::Lazy)
}

/// Deletes every file of the engine in `directory` that `named` does not hold: what an
/// interrupted step left. Returns their names, sorted. Anything else there is left alone: a
/// file somebody keeps there, or a directory (`lost+found`, on a disk of its own).
pub(crate) fn delete_unnamed_files(
    directory: &Path,
    named: &HashSet<String>,
    faults: &FaultPlan,
) -> Result<Vec<String>, EngineError> {
    let unnamed = unnamed_files(directory, named)?;
    delete_files(directory, &unnamed, faults, DeletionDurability::Synced)
}

/// Every file of the engine in `directory` that `named` does not hold.
pub(crate) fn unnamed_files(
    directory: &Path,
    named: &HashSet<String>,
) -> Result<Vec<PathBuf>, EngineError> {
    let mut unnamed = Vec::new();
    let entries =
        fs::read_dir(directory).map_err(io_error("listing engine directory", directory))?;
    for entry in entries {
        let entry = entry.map_err(io_error("listing engine directory", directory))?;
        let file_type = entry
            .file_type()
            .map_err(io_error("listing engine directory", directory))?;
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let is_engine_file = file_type.is_file() && is_engine_file_name(&file_name);
        if is_engine_file && !named.contains(&file_name) {
            unnamed.push(entry.path());
        }
    }
    Ok(unnamed)
}

/// The files that a store at work could not delete, because another program held them: a backup that
/// copies one, for instance. They go at the next deletion.
#[derive(Debug, Default)]
pub(crate) struct HeldObsoleteFiles {
    paths: Mutex<Vec<PathBuf>>,
}

impl HeldObsoleteFiles {
    /// What `delete` deletes of `paths`, those of earlier deletions first, and what it leaves kept for
    /// the next one.
    ///
    /// # Errors
    ///
    /// Those of `delete`.
    pub(crate) fn after_deleting(
        &self,
        paths: &[PathBuf],
        delete: impl FnOnce() -> Result<Vec<String>, EngineError>,
    ) -> Result<Vec<String>, EngineError> {
        // Whatever else refuses one now, nothing names it: the next opening deletes it.
        self.lock().retain(|path| {
            let removed = held_files::remove_file_unless_held(path);
            removed.is_err_and(|refusal| refusal.kind() == io::ErrorKind::ResourceBusy)
        });
        let deleted = delete()?;
        if deleted.len() < paths.len() {
            let left = paths.iter().filter(|path| path.exists()).cloned();
            self.lock().extend(left);
        }
        Ok(deleted)
    }

    fn lock(&self) -> MutexGuard<'_, Vec<PathBuf>> {
        self.paths.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Whether a deletion is made durable before going on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeletionDurability {
    /// The directory is synced after the deletions: what opening does.
    Synced,
    /// Not synced: a file that comes back after a crash is named by nothing durable, and the next
    /// opening deletes it again. On macOS every sync is a full flush of the drive's cache, that the
    /// block's reads wait behind.
    Lazy,
}

/// Deletes `paths`, each after the fault check of its step, then, when `durability` asks
/// for it, syncs the directory. Returns the names deleted, sorted: one that another program holds is
/// not among them, and stays ([`HeldObsoleteFiles`]).
pub(crate) fn delete_files(
    directory: &Path,
    paths: &[PathBuf],
    faults: &FaultPlan,
    durability: DeletionDurability,
) -> Result<Vec<String>, EngineError> {
    let mut deleted = Vec::new();
    for path in paths {
        faults.check(WriteStep::ObsoleteFileDeletion)?;
        match held_files::remove_file_unless_held(path) {
            // Without waiting: the caller may hold the lock of the state. Nothing durable names the file, and the
            // next opening would delete it.
            Err(refusal) if refusal.kind() == io::ErrorKind::ResourceBusy => continue,
            removed => removed.map_err(io_error("deleting obsolete file", path))?,
        }
        let name = path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        deleted.push(name);
    }
    if durability == DeletionDurability::Synced && !deleted.is_empty() {
        sync_directory(directory, faults)?;
    }
    deleted.sort();
    Ok(deleted)
}

/// The file numbers of one engine, shared by the block's thread (which numbers the
/// journals it opens) and the maintenance thread (bases and segments).
#[derive(Debug, Clone)]
pub(crate) struct FileNumbers {
    next: Arc<AtomicU64>,
}

impl FileNumbers {
    /// Numbers starting at `next`.
    pub(crate) fn starting_at(next: u64) -> FileNumbers {
        FileNumbers {
            next: Arc::new(AtomicU64::new(next)),
        }
    }

    /// Takes the next number, refusing to wrap (a forged manifest could name the last one).
    #[allow(
        deprecated,
        reason = "its new name, `try_update`, asks for Rust 1.95; the function is the same"
    )]
    pub(crate) fn take(&self) -> Result<u64, EngineError> {
        self.next
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |next| {
                next.checked_add(1)
            })
            .map_err(|_| EngineError::FileNumbersExhausted)
    }

    /// The number the next file will take: what a manifest records.
    pub(crate) fn peek(&self) -> u64 {
        self.next.load(Ordering::Acquire)
    }
}

/// The number a file name of the engine starts with, if it has one: 16 hexadecimal digits
/// before its extension, as the engine writes them, without a sign and in lower case
/// (`from_str_radix` reads both).
pub(crate) fn file_number_of(file_name: &str) -> Option<u64> {
    let (stem, _extension) = file_name.split_once('.')?;
    let is_as_written = stem.len() == FILE_NUMBER_DIGITS
        && stem
            .bytes()
            .all(|digit| matches!(digit, b'0'..=b'9' | b'a'..=b'f'));
    if !is_as_written {
        return None;
    }
    u64::from_str_radix(stem, HEXADECIMAL_RADIX).ok()
}

/// The highest file number used by the engine's files in `directory`, if any. A file that
/// is not the engine's counts for nothing: one named after the last number there is would leave
/// no number for the next file, and stop the writes.
pub(crate) fn highest_file_number(directory: &Path) -> Result<Option<u64>, EngineError> {
    let mut highest = None;
    let entries =
        fs::read_dir(directory).map_err(io_error("listing engine directory", directory))?;
    for entry in entries {
        let entry = entry.map_err(io_error("listing engine directory", directory))?;
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if !is_engine_file_name(&file_name) {
            continue;
        }
        if let Some(number) = file_number_of(&file_name) {
            highest = highest.max(Some(number));
        }
    }
    Ok(highest)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::engine::journal_format::{BlockTag, UnitCommit};
    use crate::engine::segment_format::SegmentNumber;

    const NAMED_SEGMENT: u64 = 5;

    /// A place of its own, taken away at the end.
    struct Place(PathBuf);

    impl Place {
        fn new(name: &str) -> Place {
            let place = crate::test_folders::own_folder()
                .join(format!("files-{}-{name}", std::process::id()));
            fs::create_dir_all(&place).unwrap();
            Place(place)
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn passing_each_directory_that_gets_a_new_name_is_brought_to_the_disk() {
        let place = Place::new("new-names");
        let store = place.0.join("of-the-shop").join("coins");

        let above = directories_given_new_names(&store);

        assert_eq!(above, [place.0.join("of-the-shop"), place.0.clone()]);
        create_directory(&store).unwrap();
        assert!(store.is_dir());
    }

    #[test]
    fn neutral_a_directory_already_there_gives_nobody_a_new_name() {
        let place = Place::new("no-new-name");

        assert_eq!(directories_given_new_names(&place.0), [] as [PathBuf; 0]);
        create_directory(&place.0).unwrap();
    }

    /// A name alone is one in the current directory.
    #[test]
    fn derived_a_name_alone_is_written_in_the_current_directory() {
        let above = directories_given_new_names(Path::new("no-such-store"));

        assert_eq!(above, [PathBuf::from(".")]);
    }

    /// Creating is allowed, listing is not: the store is made all the same.
    #[cfg(unix)]
    #[test]
    fn inverse_a_directory_that_may_not_be_opened_still_gets_its_store() {
        use std::os::unix::fs::PermissionsExt;

        let place = Place::new("write-only");
        let above = place.0.join("above");
        fs::create_dir(&above).unwrap();
        fs::set_permissions(&above, fs::Permissions::from_mode(0o300)).unwrap();

        let created = create_directory(&above.join("coins")).and_then(|given_new_names| {
            given_new_names
                .iter()
                .try_for_each(|name| sync_new_name(name, &FaultPlan::none()))
        });

        fs::set_permissions(&above, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(created, Ok(()));
        assert!(above.join("coins").is_dir());
    }
    const OBSOLETE_SEGMENT: u64 = 6;
    const STEP: &str = "a test step";

    fn scratch_directory(name: &str) -> PathBuf {
        let directory = crate::test_folders::own_folder()
            .join(format!("utxo-store-files-{}-{name}", std::process::id()));
        fs::remove_dir_all(&directory).ok();
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    /// A manifest naming segment `NAMED_SEGMENT` only.
    fn manifest_naming_one_segment() -> Manifest {
        Manifest {
            commit: UnitCommit {
                sequence: 1,
                tag: BlockTag {
                    height: 1,
                    block_hash: [0; 32],
                },
            },
            next_file_number: 10,
            journal_file_number: 9,
            table_file_number: 1,
            merge_cursor: Vec::new(),
            segments: vec![SegmentEntry {
                number: SegmentNumber(NAMED_SEGMENT),
                lower_bound: Vec::new(),
                file_size_bytes: 1,
                table_file_number: 1,
            }],
            merged_through_runs: vec![0],
            runs: Vec::new(),
            coin_count_at_commit: Some(0),
        }
    }

    /// More syncs than there are threads for them, one of which fails: the others are done all the same.
    #[test]
    fn breaking_a_sync_that_fails_is_told_once_the_others_are_done() {
        const SYNC_COUNT: usize = 3 * MOST_SYNCS_AT_ONCE;
        const FAILING: usize = SYNC_COUNT - 1;
        let done = AtomicUsize::new(0);
        let failure = || EngineError::InjectedFault {
            step: WriteStep::LoadSegmentSync,
        };
        let syncs_failing_at = |failing: Option<usize>| {
            let mut syncs: Vec<DiskSync<'_>> = Vec::new();
            for position in 0..SYNC_COUNT {
                let done = &done;
                syncs.push(Box::new(move || {
                    if Some(position) == failing {
                        return Err(failure());
                    }
                    done.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }));
            }
            syncs
        };

        assert_eq!(sync_together(syncs_failing_at(None)), Ok(()));
        assert_eq!(done.swap(0, Ordering::Relaxed), SYNC_COUNT);
        assert_eq!(
            sync_together(syncs_failing_at(Some(FAILING))),
            Err(failure())
        );
        assert_eq!(done.into_inner(), SYNC_COUNT - 1);
        assert_eq!(sync_together(Vec::new()), Ok(()));
    }

    fn segment_path(directory: &Path, number: u64) -> PathBuf {
        let path = directory.join(segment_file_name(SegmentNumber(number)));
        fs::write(&path, b"segment").unwrap();
        path
    }

    #[test]
    fn passing_a_file_the_manifest_does_not_name_is_deleted() {
        let directory = scratch_directory("unnamed-deleted");
        let obsolete = segment_path(&directory, OBSOLETE_SEGMENT);

        let deleted = delete_files_unnamed_by(
            &manifest_naming_one_segment(),
            STEP,
            &directory,
            std::slice::from_ref(&obsolete),
            &FaultPlan::none(),
        );

        assert_eq!(
            deleted,
            Ok(vec![segment_file_name(SegmentNumber(OBSOLETE_SEGMENT))])
        );
        assert!(!obsolete.exists());
    }

    #[test]
    fn breaking_a_file_the_manifest_names_is_never_deleted() {
        let directory = scratch_directory("named-kept");
        let obsolete = segment_path(&directory, OBSOLETE_SEGMENT);
        let named = segment_path(&directory, NAMED_SEGMENT);

        let refused = delete_files_unnamed_by(
            &manifest_naming_one_segment(),
            STEP,
            &directory,
            &[obsolete.clone(), named.clone()],
            &FaultPlan::none(),
        );

        assert_eq!(
            refused,
            Err(EngineError::DeletingNamedFile {
                step: STEP,
                path: named.clone()
            })
        );
        assert!(named.exists(), "the named file stays");
        assert!(
            obsolete.exists(),
            "nothing is deleted once one file is refused"
        );
    }

    #[test]
    fn neutral_the_base_journal_a_manifest_names_is_kept_too() {
        let directory = scratch_directory("named-journal-kept");
        let manifest = manifest_naming_one_segment();
        let base = directory.join(journal_file_name(manifest.journal_file_number));
        fs::write(&base, b"journal").unwrap();

        let refused = delete_files_unnamed_by(
            &manifest,
            STEP,
            &directory,
            std::slice::from_ref(&base),
            &FaultPlan::none(),
        );

        assert!(matches!(
            refused,
            Err(EngineError::DeletingNamedFile { .. })
        ));
        assert!(base.exists());
    }

    /// The largest manifest there can be is read; a byte more is refused before a byte of it is. Neither is
    /// one here: they are zeros.
    #[test]
    fn breaking_a_manifest_larger_than_any_is_refused_on_its_size() {
        const LARGEST_BYTES: u64 = 8 + 4 + 8_388_608 + 8;
        let directory = scratch_directory("manifest-size");
        let path = directory.join(MANIFEST_FILE_NAME);
        let refusal_of = |size_bytes| {
            File::create(&path).unwrap().set_len(size_bytes).unwrap();
            read_manifest(&directory, ObfuscationKey::NONE).unwrap_err()
        };
        assert_eq!(
            refusal_of(LARGEST_BYTES),
            EngineError::Manifest(crate::engine::manifest::ManifestError::BadMagic)
        );
        assert_eq!(
            refusal_of(LARGEST_BYTES + 1),
            EngineError::FileAboveBound {
                path: path.clone(),
                size_bytes: LARGEST_BYTES + 1,
                bound_bytes: LARGEST_BYTES,
            }
        );
        fs::remove_dir_all(&directory).unwrap();
    }

    /// Only a manifest that is not there says that the directory holds no store: one that cannot be asked
    /// for would otherwise be written over.
    #[cfg(unix)]
    #[test]
    fn breaking_a_manifest_that_cannot_be_asked_for_is_not_an_absent_one() {
        let directory = scratch_directory("manifest-asked");
        let read = |place: &Path| read_manifest(place, ObfuscationKey::NONE);
        assert_eq!(read(&directory), Ok(None));
        let file_in_place = directory.join("not-a-directory");
        fs::write(&file_in_place, b"").unwrap();
        let refusal = read(&file_in_place).unwrap_err();
        assert!(
            matches!(refusal, EngineError::FileSystem { .. }),
            "{refusal}"
        );
        fs::remove_dir_all(&directory).unwrap();
    }

    /// The next file takes the number after it: one the engine would not have written counts for nothing.
    #[test]
    fn passing_the_highest_number_is_that_of_the_engines_files() {
        let directory = scratch_directory("highest-number");
        fs::write(directory.join(MANIFEST_FILE_NAME), b"").unwrap();
        assert_eq!(highest_file_number(&directory), Ok(None));
        for number in [7, 12, 9] {
            segment_path(&directory, number);
        }
        fs::write(directory.join("ffffffffffffffff.txt"), b"").unwrap();
        assert_eq!(highest_file_number(&directory), Ok(Some(12)));
        fs::remove_dir_all(&directory).unwrap();
    }
}
