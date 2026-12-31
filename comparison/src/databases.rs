// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `RocksDB`, LMDB, redb and fjall, each set up as its documentation advises for this work: the whole set
//! loaded in the order of its keys, by the way each has for it, then the blocks. `RocksDB`, redb
//! and fjall have a cache of the size asked; LMDB has none of its own, it uses what the system leaves.
//!
//! None syncs the disk at each block. A process killed loses nothing in `RocksDB`, LMDB and fjall, and
//! the blocks since the last sync in redb.

use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fjall::{KeyspaceCreateOptions, PersistMode};
use heed::types::Bytes;
use heed::{CommitOrAbort, EnvFlags, PutFlags};
use rayon::iter::{IndexedParallelIterator, ParallelIterator};
use rayon::slice::ParallelSlice;
use redb::{ReadableDatabase, ReadableTable, TableDefinition};
use rocksdb::{
    BlockBasedOptions, Cache, IngestExternalFileOptions, ReadOptions, SstFileWriter,
    WaitForCompactOptions, WriteBatch,
};

use crate::key_value::{Change, EntryVisitor, Key, KeyValueDatabase, OpenDatabase, StoredCoin};

/// Filter bits per key: most lookups of a new output then skip the disk.
const BLOOM_BITS_PER_KEY: f64 = 10.0;
/// The most LMDB may grow to; the file takes what it uses.
const LMDB_MAP_SIZE_BYTES: usize = 1 << 38;
/// What `RocksDB` reads at once when it goes through its files in order.
const WALK_READAHEAD_BYTES: usize = 2 << 20;
/// How long to wait before fjall is asked again whether its own threads are done.
const FJALL_WAIT: Duration = Duration::from_millis(1);
const REDB_COINS: TableDefinition<'_, &[u8], &[u8]> = TableDefinition::new("coins");

fn text(error: impl Display) -> String {
    error.to_string()
}

/// `RocksDB`: sorted files ingested for the load, one `multi_get` for the reads of a block, one
/// `WriteBatch` for its writes.
pub struct RocksDb {
    database: rocksdb::DB,
    options: rocksdb::Options,
    directory: PathBuf,
    ingested_file_count: usize,
}

impl OpenDatabase for RocksDb {
    fn open(directory: &Path, cache_bytes: usize) -> Result<RocksDb, String> {
        let mut table_options = BlockBasedOptions::default();
        table_options.set_block_cache(&Cache::new_lru_cache(cache_bytes));
        RocksDb::open_with(directory, table_options)
    }

    fn open_as_it_comes(directory: &Path) -> Result<RocksDb, String> {
        RocksDb::open_with(directory, BlockBasedOptions::default())
    }
}

impl RocksDb {
    fn open_with(
        directory: &Path,
        mut table_options: BlockBasedOptions,
    ) -> Result<RocksDb, String> {
        table_options.set_bloom_filter(BLOOM_BITS_PER_KEY, false);
        let mut options = rocksdb::Options::default();
        options.create_if_missing(true);
        options.set_block_based_table_factory(&table_options);
        let threads = std::thread::available_parallelism().map_err(text)?.get();
        options.increase_parallelism(i32::try_from(threads).map_err(text)?);
        Ok(RocksDb {
            database: rocksdb::DB::open(&options, directory).map_err(text)?,
            options,
            directory: directory.to_path_buf(),
            ingested_file_count: 0,
        })
    }

    /// Writes `coins` to a sorted file the database can take, and gives its path.
    fn write_sorted_file(&self, number: usize, coins: &[StoredCoin]) -> Result<PathBuf, String> {
        let file_path = self.directory.join(format!("loaded-{number}.sst"));
        let mut writer = SstFileWriter::create(&self.options);
        writer.open(&file_path).map_err(text)?;
        for (key, value) in coins {
            writer.put(key, value).map_err(text)?;
        }
        writer.finish().map_err(text)?;
        Ok(file_path)
    }
}

impl KeyValueDatabase for RocksDb {
    fn load_sorted(&mut self, coins: &[StoredCoin]) -> Result<(), String> {
        if coins.is_empty() {
            return Ok(());
        }
        // One file on each thread: it is how the database takes a sorted set the fastest.
        let coins_per_file = coins.len().div_ceil(rayon::current_num_threads());
        let first_file_number = self.ingested_file_count;
        let file_paths: Vec<PathBuf> = coins
            .par_chunks(coins_per_file)
            .enumerate()
            .map(|(index, of_file)| self.write_sorted_file(first_file_number + index, of_file))
            .collect::<Result<_, _>>()?;
        self.ingested_file_count += file_paths.len();
        let mut ingestion = IngestExternalFileOptions::default();
        ingestion.set_move_files(true);
        self.database
            .ingest_external_file_opts(&ingestion, file_paths)
            .map_err(text)
    }

    fn get_all(&self, keys: &[Key]) -> Result<Vec<Option<Vec<u8>>>, String> {
        let values = self.database.multi_get(keys).into_iter();
        values.map(|value| value.map_err(text)).collect()
    }

    fn for_each(&self, visit: &mut EntryVisitor<'_>) -> Result<(), String> {
        let mut options = ReadOptions::default();
        options.set_readahead_size(WALK_READAHEAD_BYTES);
        let mut coins = self.database.raw_iterator_opt(options);
        coins.seek_to_first();
        while let (Some(key), Some(value)) = (coins.key(), coins.value()) {
            visit(key, value)?;
            coins.next();
        }
        coins.status().map_err(text)
    }

    fn write_all(&mut self, changes: &[Change]) -> Result<(), String> {
        let mut batch = WriteBatch::default();
        for (key, value) in changes {
            match value {
                Some(value) => batch.put(key, value),
                None => batch.delete(key),
            }
        }
        self.database.write(batch).map_err(text)
    }

    fn finish_background_work(&mut self) -> Result<(), String> {
        self.database
            .wait_for_compact(&WaitForCompactOptions::default())
            .map_err(text)
    }

    fn sync(&mut self) -> Result<(), String> {
        self.database.flush_wal(true).map_err(text)
    }
}

/// LMDB: keys appended for the load, one read transaction, one write transaction for each block.
pub struct Lmdb {
    environment: heed::Env,
    coins: heed::Database<'static, Bytes, Bytes>,
}

impl OpenDatabase for Lmdb {
    fn open(directory: &Path, _cache_bytes: usize) -> Result<Lmdb, String> {
        Lmdb::open_as_it_comes(directory)
    }

    fn open_as_it_comes(directory: &Path) -> Result<Lmdb, String> {
        let environment = open_environment(directory)?;
        let transaction = environment.write_txn().map_err(text)?;
        let created = environment.create_databases_and_commit(transaction, |opener, writing| {
            let coins = opener.create_database::<Bytes, Bytes>(writing, None)?;
            Ok::<_, heed::Error>(CommitOrAbort::<_, ()>::Commit(coins))
        });
        let coins = created.map_err(text)?.commit();
        let coins = coins.ok_or("LMDB did not commit its database")?;
        Ok(Lmdb { environment, coins })
    }
}

/// Not synced at each commit, as the other databases of the comparison.
#[expect(
    unsafe_code,
    reason = "LMDB maps its file: opening it is sound only if nothing else changes that file"
)]
fn open_environment(directory: &Path) -> Result<heed::Env, String> {
    let mut options = heed::EnvOpenOptions::new();
    options.map_size(LMDB_MAP_SIZE_BYTES);
    // SAFETY: this program made the directory, nothing else uses it, and it is never opened twice at
    // the same time. Without the syncs, a power cut may damage the file: the comparison opens it
    // again only after a sync, in the same run.
    let opened = unsafe {
        options.flags(EnvFlags::NO_SYNC | EnvFlags::NO_META_SYNC);
        options.open(directory)
    };
    opened.map_err(text)
}

impl KeyValueDatabase for Lmdb {
    fn load_sorted(&mut self, coins: &[StoredCoin]) -> Result<(), String> {
        let mut transaction = self.environment.write_txn().map_err(text)?;
        for (key, value) in coins {
            self.coins
                .put_with_flags(&mut transaction, PutFlags::APPEND, key, value)
                .map_err(text)?;
        }
        transaction.commit().map_err(text)
    }

    fn get_all(&self, keys: &[Key]) -> Result<Vec<Option<Vec<u8>>>, String> {
        let transaction = self.environment.read_txn().map_err(text)?;
        let mut values = Vec::with_capacity(keys.len());
        for key in keys {
            let value = self.coins.get(&transaction, key).map_err(text)?;
            values.push(value.map(<[u8]>::to_vec));
        }
        Ok(values)
    }

    fn for_each(&self, visit: &mut EntryVisitor<'_>) -> Result<(), String> {
        let transaction = self.environment.read_txn().map_err(text)?;
        for coin in self.coins.iter(&transaction).map_err(text)? {
            let (key, value) = coin.map_err(text)?;
            visit(key, value)?;
        }
        Ok(())
    }

    fn write_all(&mut self, changes: &[Change]) -> Result<(), String> {
        let mut transaction = self.environment.write_txn().map_err(text)?;
        for (key, value) in changes {
            match value {
                Some(value) => self.coins.put(&mut transaction, key, value).map_err(text)?,
                None => {
                    self.coins.delete(&mut transaction, key).map_err(text)?;
                }
            }
        }
        transaction.commit().map_err(text)
    }

    fn sync(&mut self) -> Result<(), String> {
        self.environment.force_sync().map_err(text)
    }
}

/// redb: one read transaction, one write transaction for each block, durable only when asked.
pub struct Redb(redb::Database);

impl OpenDatabase for Redb {
    fn open(directory: &Path, cache_bytes: usize) -> Result<Redb, String> {
        let mut builder = redb::Database::builder();
        builder.set_cache_size(cache_bytes);
        Redb::open_with(directory, &builder)
    }

    fn open_as_it_comes(directory: &Path) -> Result<Redb, String> {
        Redb::open_with(directory, &redb::Database::builder())
    }
}

impl Redb {
    fn open_with(directory: &Path, builder: &redb::Builder) -> Result<Redb, String> {
        let database = Redb(builder.create(directory.join("coins.redb")).map_err(text)?);
        // The table exists once something is written: reading before would be an error.
        database.write(&[], redb::Durability::Immediate)?;
        Ok(database)
    }

    fn write(&self, changes: &[Change], durability: redb::Durability) -> Result<(), String> {
        let mut transaction = self.0.begin_write().map_err(text)?;
        transaction.set_durability(durability).map_err(text)?;
        {
            let mut coins = transaction.open_table(REDB_COINS).map_err(text)?;
            for (key, value) in changes {
                match value {
                    Some(value) => coins.insert(key.as_slice(), value.as_slice()),
                    None => coins.remove(key.as_slice()),
                }
                .map_err(text)?;
            }
        }
        transaction.commit().map_err(text)
    }
}

impl KeyValueDatabase for Redb {
    fn load_sorted(&mut self, coins: &[StoredCoin]) -> Result<(), String> {
        let mut transaction = self.0.begin_write().map_err(text)?;
        transaction
            .set_durability(redb::Durability::None)
            .map_err(text)?;
        {
            let mut table = transaction.open_table(REDB_COINS).map_err(text)?;
            for (key, value) in coins {
                table
                    .insert(key.as_slice(), value.as_slice())
                    .map_err(text)?;
            }
        }
        transaction.commit().map_err(text)
    }

    fn get_all(&self, keys: &[Key]) -> Result<Vec<Option<Vec<u8>>>, String> {
        let transaction = self.0.begin_read().map_err(text)?;
        let coins = transaction.open_table(REDB_COINS).map_err(text)?;
        let mut values = Vec::with_capacity(keys.len());
        for key in keys {
            let value = coins.get(key.as_slice()).map_err(text)?;
            values.push(value.map(|stored| stored.value().to_vec()));
        }
        Ok(values)
    }

    fn for_each(&self, visit: &mut EntryVisitor<'_>) -> Result<(), String> {
        let transaction = self.0.begin_read().map_err(text)?;
        let coins = transaction.open_table(REDB_COINS).map_err(text)?;
        for coin in coins.iter().map_err(text)? {
            let (key, value) = coin.map_err(text)?;
            visit(key.value(), value.value())?;
        }
        Ok(())
    }

    fn write_all(&mut self, changes: &[Change]) -> Result<(), String> {
        self.write(changes, redb::Durability::None)
    }

    fn check_every_page(&mut self) -> Result<bool, String> {
        let is_sound = self.0.check_integrity().map_err(text)?;
        is_sound
            .then_some(true)
            .ok_or_else(|| "redb had to repair its file".to_owned())
    }

    fn sync(&mut self) -> Result<(), String> {
        self.write(&[], redb::Durability::Immediate)
    }
}

/// fjall: the sorted ingestion it has for the load, one write batch for each block.
pub struct Fjall {
    database: fjall::Database,
    coins: fjall::Keyspace,
}

impl OpenDatabase for Fjall {
    fn open(directory: &Path, cache_bytes: usize) -> Result<Fjall, String> {
        let cache_bytes = u64::try_from(cache_bytes).map_err(text)?;
        Fjall::open_with(fjall::Database::builder(directory).cache_size(cache_bytes))
    }

    fn open_as_it_comes(directory: &Path) -> Result<Fjall, String> {
        Fjall::open_with(fjall::Database::builder(directory))
    }
}

impl Fjall {
    fn open_with(builder: fjall::DatabaseBuilder<fjall::Database>) -> Result<Fjall, String> {
        let threads = std::thread::available_parallelism().map_err(text)?.get();
        let database = builder.worker_threads(threads).open().map_err(text)?;
        let coins = database
            .keyspace("coins", KeyspaceCreateOptions::default)
            .map_err(text)?;
        Ok(Fjall { database, coins })
    }

    fn is_working(&self) -> bool {
        self.database.outstanding_flushes() > 0 || self.database.active_compactions() > 0
    }
}

impl KeyValueDatabase for Fjall {
    fn load_sorted(&mut self, coins: &[StoredCoin]) -> Result<(), String> {
        let mut ingestion = self.coins.start_ingestion().map_err(text)?;
        for (key, value) in coins {
            ingestion
                .write(key.as_slice(), value.as_slice())
                .map_err(text)?;
        }
        ingestion.finish().map_err(text)
    }

    fn get_all(&self, keys: &[Key]) -> Result<Vec<Option<Vec<u8>>>, String> {
        let mut values = Vec::with_capacity(keys.len());
        for key in keys {
            let value = self.coins.get(key).map_err(text)?;
            values.push(value.map(|stored| stored.to_vec()));
        }
        Ok(values)
    }

    fn for_each(&self, visit: &mut EntryVisitor<'_>) -> Result<(), String> {
        for coin in self.coins.iter() {
            let (key, value) = coin.into_inner().map_err(text)?;
            visit(&key, &value)?;
        }
        Ok(())
    }

    fn write_all(&mut self, changes: &[Change]) -> Result<(), String> {
        let mut batch = self.database.batch();
        for (key, value) in changes {
            match value {
                Some(value) => batch.insert(&self.coins, key.as_slice(), value.as_slice()),
                None => batch.remove(&self.coins, key.as_slice()),
            }
        }
        batch.commit().map_err(text)
    }

    fn finish_background_work(&mut self) -> Result<(), String> {
        while self.is_working() {
            std::thread::sleep(FJALL_WAIT);
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<(), String> {
        self.database.persist(PersistMode::SyncAll).map_err(text)
    }
}
