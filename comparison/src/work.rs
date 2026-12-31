// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The work, the same for the five: load the coins, apply the blocks, look old coins up. What a
//! store answers goes into a digest, so that no time is compared when an answer differs.
//!
//! Old coins are looked up twice. From the disk: the store is closed and opened again after the
//! blocks, and its files are taken out of the memory of the system. In memory: a set of
//! [`COINS_IN_MEMORY`] coins, each lookup made once before it is timed.
//!
//! The store of this repository has its own cache, of 64 MiB, for the blocks and from the disk. In
//! memory it has the one the others are given; then each store is opened once more as it comes, with
//! the cache it takes when it is not told, and the memory it took is counted.

use std::error::Error;
use std::hash::{DefaultHasher, Hasher};
use std::hint::black_box;
use std::path::Path;
use std::time::{Duration, Instant};

use bitcoin2050_utxo_store::{Coin, OutPoint, PageStore, SpentCoins, UtxoStore};
use rayon::iter::{IntoParallelIterator, ParallelIterator};

use crate::cold_files::forget_cached_files;
use crate::databases::{Fjall, Lmdb, Redb, RocksDb};
use crate::footprint::{disk_bytes, peak_memory_bytes_of_this_process};
use crate::key_value::{KeyValueCoins, OpenDatabase};
use crate::page_store::{default_page_store_options, loaded_page_store, page_store_options};
use crate::workload::{BlockMaker, SeededRandom, loaded_coin};

type Outcome<Value> = Result<Value, Box<dyn Error>>;

/// Coins given at once to the databases for the load.
const LOAD_BATCH_COINS: usize = 1_000_000;
/// The coins of one lookup, asked together as a block asks for them.
pub const COINS_PER_LOOKUP: usize = 1_000;
/// The coins of the set that memory holds whole.
pub const COINS_IN_MEMORY: u64 = 1_000_000;
/// The coins of a store that a shop would have, rather than a chain.
pub const COINS_OF_A_SMALL_STORE: u64 = 20_000;
/// How many times each whole store is opened, gone through or made.
pub const WHOLE_SET_PASSES: usize = 5;
/// The lookups timed in memory.
const LOOKUPS_IN_MEMORY: usize = 200;
/// The lookups timed from the disk: so few that they seldom meet a page already read.
const LOOKUPS_FROM_THE_DISK: usize = 20;
const IN_MEMORY_SEED: u64 = 0x100c;
/// Another draw for each way to read: the second does not find what the first has just read.
const ONE_THREAD_SEED: u64 = 0x100d;
const EVERY_THREAD_SEED: u64 = 0x100e;

/// One of the five stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Contender {
    /// The store of this repository.
    UtxoStore,
    /// `RocksDB`.
    RocksDb,
    /// LMDB.
    Lmdb,
    /// redb.
    Redb,
    /// fjall.
    Fjall,
}

impl Contender {
    /// The five, this repository's first.
    pub const ALL: [Contender; 5] = [
        Contender::UtxoStore,
        Contender::RocksDb,
        Contender::Lmdb,
        Contender::Redb,
        Contender::Fjall,
    ];

    /// Its name in the table and on the command line.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Contender::UtxoStore => "utxo-store",
            Contender::RocksDb => "RocksDB",
            Contender::Lmdb => "LMDB",
            Contender::Redb => "redb",
            Contender::Fjall => "fjall",
        }
    }
}

/// How much work, and with what.
#[derive(Debug, Clone, Copy)]
pub struct WorkSize {
    /// The coins of the set before the first block.
    pub coin_count: u64,
    /// The blocks.
    pub block_count: usize,
    /// The cache given to a store that has one.
    pub cache_bytes: usize,
    /// The threads that read, for a block as for a lookup.
    pub reading_threads: usize,
}

/// The mean time to look [`COINS_PER_LOOKUP`] coins up.
#[derive(Debug, Clone, Copy)]
pub struct LookupTimes {
    /// By the thread that asks.
    pub one_thread: Duration,
    /// By every reading thread.
    pub every_thread: Duration,
}

/// What a store took, and the digest of what it answered.
#[derive(Debug)]
pub struct Measured {
    /// Loading the coins, until they are durable.
    pub load: Duration,
    /// The median time of a block.
    pub median_block: Duration,
    /// The longest.
    pub slowest_block: Duration,
    /// Every block, with what the store does behind and a last sync.
    pub every_block: Duration,
    /// The files after the blocks.
    pub disk_bytes: u64,
    /// The most memory the process took, until the end of the blocks.
    pub peak_memory_bytes: u64,
    /// Opening the store again, and going through its coins.
    pub as_a_whole: WholeSetTimes,
    /// Old coins, from the disk.
    pub from_the_disk: LookupTimes,
    /// The coins at the end.
    pub coin_count: usize,
    /// The digest of the coins spent and of those looked up.
    pub answers: u64,
}

/// What the whole set takes, its files in the memory of the system. Medians of [`WHOLE_SET_PASSES`].
#[derive(Debug, Clone, Copy)]
pub struct WholeSetTimes {
    /// Opening the store, closed after a last sync.
    pub open: Duration,
    /// The same, until every page is read and checked: `None` for a store that has no call for it.
    pub open_checked: Option<Duration>,
    /// Giving every coin to the caller, in the order of the outpoints.
    pub walk: Duration,
}

/// The lookups of a store opened as it comes, and the most memory its process took.
#[derive(Debug)]
pub struct MeasuredAsItComes {
    /// The lookups, and what they gave.
    pub in_memory: MeasuredInMemory,
    /// The most memory the process took: that of a file mapped in it counts.
    pub peak_memory_bytes: u64,
}

/// The lookups in a set that memory holds whole, and the digest of what they gave.
#[derive(Debug)]
pub struct MeasuredInMemory {
    /// The lookups.
    pub lookups: LookupTimes,
    /// The digest of the coins looked up.
    pub answers: u64,
}

/// Which threads look the coins up.
#[derive(Debug, Clone, Copy)]
enum Readers {
    /// The one that asks.
    Alone,
    /// All of them.
    Together,
}

/// What the work needs of a store besides the blocks.
trait MeasuredStore: UtxoStore + Sized {
    /// The loaded coins, durable, in an empty directory.
    fn load(directory: &Path, size: WorkSize) -> Outcome<Self>;
    /// The same, with a cache even if the store has none by default.
    fn load_with_a_cache(directory: &Path, size: WorkSize) -> Outcome<Self> {
        Self::load(directory, size)
    }
    /// The store of `directory`, closed since, which held `coin_count` coins.
    fn open_again(directory: &Path, size: WorkSize, coin_count: usize) -> Outcome<Self>;
    /// Has every page read and checked, if there is a way to ask for it; whether there is one.
    fn check_every_page(&mut self) -> Outcome<bool>;
    /// Gives every coin to `visit`, in the order of the outpoints.
    fn for_each_coin(&self, visit: &mut dyn FnMut(&OutPoint, &Coin)) -> Outcome<()>;
    /// The store of `directory`, with the cache it takes when it is not told.
    fn open_as_it_comes(directory: &Path, reading_threads: usize) -> Outcome<Self>;
    fn look_up(&self, outpoints: &[OutPoint], readers: Readers) -> Outcome<Vec<Option<Coin>>>;
    fn finish_background_work(&mut self) -> Outcome<()>;
    fn make_durable(&mut self) -> Outcome<()>;
}

impl MeasuredStore for PageStore {
    fn load(directory: &Path, size: WorkSize) -> Outcome<PageStore> {
        let options = default_page_store_options(size.reading_threads);
        loaded_page_store(directory, size.coin_count, options)
    }

    fn load_with_a_cache(directory: &Path, size: WorkSize) -> Outcome<PageStore> {
        let options = page_store_options(size.reading_threads, size.cache_bytes);
        loaded_page_store(directory, size.coin_count, options)
    }

    fn open_again(directory: &Path, size: WorkSize, _coin_count: usize) -> Outcome<PageStore> {
        PageStore::open_as_it_comes(directory, size.reading_threads)
    }

    /// Done already: no opening goes without it.
    fn check_every_page(&mut self) -> Outcome<bool> {
        Ok(true)
    }

    fn for_each_coin(&self, visit: &mut dyn FnMut(&OutPoint, &Coin)) -> Outcome<()> {
        self.for_each_coin_in_key_order(|outpoint, coin| {
            visit(outpoint, coin);
            Ok(())
        })?;
        Ok(())
    }

    fn open_as_it_comes(directory: &Path, reading_threads: usize) -> Outcome<PageStore> {
        let options = default_page_store_options(reading_threads);
        Ok(PageStore::open(directory, options)?.0)
    }

    fn look_up(&self, outpoints: &[OutPoint], readers: Readers) -> Outcome<Vec<Option<Coin>>> {
        match readers {
            Readers::Alone => Ok(self.coins(outpoints)?),
            Readers::Together => Ok(self.coins_read_together(outpoints)?),
        }
    }

    fn finish_background_work(&mut self) -> Outcome<()> {
        Ok(self.wait_for_maintenance()?)
    }

    fn make_durable(&mut self) -> Outcome<()> {
        Ok(self.flush()?)
    }
}

impl<Database: OpenDatabase> MeasuredStore for KeyValueCoins<Database> {
    fn load(directory: &Path, size: WorkSize) -> Outcome<KeyValueCoins<Database>> {
        let database = Database::open(directory, size.cache_bytes)?;
        let mut store = KeyValueCoins::new(database, 0, size.reading_threads)?;
        for start in (0..size.coin_count).step_by(LOAD_BATCH_COINS) {
            let end = size.coin_count.min(start + LOAD_BATCH_COINS as u64);
            let batch: Vec<_> = (start..end)
                .into_par_iter()
                .map(|position| loaded_coin(position, size.coin_count))
                .collect();
            store.load_sorted(&batch)?;
        }
        store.sync()?;
        Ok(store)
    }

    fn check_every_page(&mut self) -> Outcome<bool> {
        Ok(KeyValueCoins::check_every_page(self)?)
    }

    fn for_each_coin(&self, visit: &mut dyn FnMut(&OutPoint, &Coin)) -> Outcome<()> {
        Ok(KeyValueCoins::for_each_coin(self, visit)?)
    }

    fn open_again(
        directory: &Path,
        size: WorkSize,
        coin_count: usize,
    ) -> Outcome<KeyValueCoins<Database>> {
        let database = Database::open(directory, size.cache_bytes)?;
        Ok(KeyValueCoins::new(
            database,
            coin_count,
            size.reading_threads,
        )?)
    }

    fn open_as_it_comes(directory: &Path, reading_threads: usize) -> Outcome<Self> {
        let database = Database::open_as_it_comes(directory)?;
        // No block is applied: how many coins there are is not asked.
        Ok(KeyValueCoins::new(database, 0, reading_threads)?)
    }

    fn look_up(&self, outpoints: &[OutPoint], readers: Readers) -> Outcome<Vec<Option<Coin>>> {
        match readers {
            Readers::Alone => Ok(self.coins_alone(outpoints)?),
            Readers::Together => Ok(self.coins_together(outpoints)?),
        }
    }

    fn finish_background_work(&mut self) -> Outcome<()> {
        Ok(KeyValueCoins::finish_background_work(self)?)
    }

    fn make_durable(&mut self) -> Outcome<()> {
        Ok(self.sync()?)
    }
}

/// Does the whole work on one store, in `directory`, which must be empty.
///
/// # Errors
///
/// The store fails.
pub fn measure(contender: Contender, directory: &Path, size: WorkSize) -> Outcome<Measured> {
    match contender {
        Contender::UtxoStore => measure_store::<PageStore>(directory, size),
        Contender::RocksDb => measure_store::<KeyValueCoins<RocksDb>>(directory, size),
        Contender::Lmdb => measure_store::<KeyValueCoins<Lmdb>>(directory, size),
        Contender::Redb => measure_store::<KeyValueCoins<Redb>>(directory, size),
        Contender::Fjall => measure_store::<KeyValueCoins<Fjall>>(directory, size),
    }
}

/// Looks the coins of a loaded set up once nothing is left to read from the disk, in `directory`,
/// which must be empty. No block is applied.
///
/// # Errors
///
/// The store fails.
pub fn measure_in_memory(
    contender: Contender,
    directory: &Path,
    size: WorkSize,
) -> Outcome<MeasuredInMemory> {
    match contender {
        Contender::UtxoStore => measure_store_in_memory::<PageStore>(directory, size),
        Contender::RocksDb => measure_store_in_memory::<KeyValueCoins<RocksDb>>(directory, size),
        Contender::Lmdb => measure_store_in_memory::<KeyValueCoins<Lmdb>>(directory, size),
        Contender::Redb => measure_store_in_memory::<KeyValueCoins<Redb>>(directory, size),
        Contender::Fjall => measure_store_in_memory::<KeyValueCoins<Fjall>>(directory, size),
    }
}

/// Loads the coins of the lookups in memory in `directory`, which must be empty, for
/// [`measure_as_it_comes`] in another process.
///
/// # Errors
///
/// The store fails.
pub fn load_for_later(contender: Contender, directory: &Path, size: WorkSize) -> Outcome<()> {
    fn load<Store: MeasuredStore>(directory: &Path, size: WorkSize) -> Outcome<()> {
        let mut store = Store::load(directory, size)?;
        store.finish_background_work()?;
        store.make_durable()
    }
    match contender {
        Contender::UtxoStore => load::<PageStore>(directory, size),
        Contender::RocksDb => load::<KeyValueCoins<RocksDb>>(directory, size),
        Contender::Lmdb => load::<KeyValueCoins<Lmdb>>(directory, size),
        Contender::Redb => load::<KeyValueCoins<Redb>>(directory, size),
        Contender::Fjall => load::<KeyValueCoins<Fjall>>(directory, size),
    }
}

/// The lookups of [`measure_in_memory`] in the store of `directory`, opened as it comes by a process
/// that did nothing before.
///
/// # Errors
///
/// The store fails.
pub fn measure_as_it_comes(
    contender: Contender,
    directory: &Path,
    size: WorkSize,
) -> Outcome<MeasuredAsItComes> {
    fn look_up<Store: MeasuredStore>(
        directory: &Path,
        size: WorkSize,
    ) -> Outcome<MeasuredInMemory> {
        let store = Store::open_as_it_comes(directory, size.reading_threads)?;
        time_lookups_in_memory(&store, size)
    }
    let in_memory = match contender {
        Contender::UtxoStore => look_up::<PageStore>(directory, size),
        Contender::RocksDb => look_up::<KeyValueCoins<RocksDb>>(directory, size),
        Contender::Lmdb => look_up::<KeyValueCoins<Lmdb>>(directory, size),
        Contender::Redb => look_up::<KeyValueCoins<Redb>>(directory, size),
        Contender::Fjall => look_up::<KeyValueCoins<Fjall>>(directory, size),
    }?;
    Ok(MeasuredAsItComes {
        in_memory,
        peak_memory_bytes: peak_memory_bytes_of_this_process()?,
    })
}

fn measure_store<Store: MeasuredStore>(directory: &Path, size: WorkSize) -> Outcome<Measured> {
    let load_start = Instant::now();
    let mut store = Store::load(directory, size)?;
    let load = load_start.elapsed();
    let mut answers = AnswerDigest::default();
    let mut block_times = time_blocks(&mut store, size, &mut answers)?;
    let ending_start = Instant::now();
    store.finish_background_work()?;
    store.make_durable()?;
    let every_block = block_times.iter().sum::<Duration>() + ending_start.elapsed();
    block_times.sort_unstable();
    let disk_bytes = disk_bytes(directory)?;
    let peak_memory_bytes = peak_memory_bytes_of_this_process()?;
    let (store, as_a_whole) = time_the_whole_set(store, directory, size, &mut answers)?;
    let (store, from_the_disk) = time_lookups_from_the_disk(store, directory, size, &mut answers)?;
    Ok(Measured {
        load,
        median_block: block_times
            .get(block_times.len() / 2)
            .copied()
            .unwrap_or_default(),
        slowest_block: block_times.last().copied().unwrap_or_default(),
        every_block,
        disk_bytes,
        peak_memory_bytes,
        as_a_whole,
        from_the_disk,
        coin_count: store.coin_count(),
        answers: answers.0.finish(),
    })
}

fn measure_store_in_memory<Store: MeasuredStore>(
    directory: &Path,
    size: WorkSize,
) -> Outcome<MeasuredInMemory> {
    let mut store = Store::load_with_a_cache(directory, size)?;
    store.finish_background_work()?;
    time_lookups_in_memory(&store, size)
}

fn time_lookups_in_memory(store: &impl MeasuredStore, size: WorkSize) -> Outcome<MeasuredInMemory> {
    let lookups = lookups_of(IN_MEMORY_SEED, LOOKUPS_IN_MEMORY, size.coin_count);
    let mut answers = AnswerDigest::default();
    // The first time fills the caches.
    time_lookups(store, &lookups, Readers::Alone, &mut answers)?;
    Ok(MeasuredInMemory {
        lookups: LookupTimes {
            one_thread: time_lookups(store, &lookups, Readers::Alone, &mut answers)?,
            every_thread: time_lookups(store, &lookups, Readers::Together, &mut answers)?,
        },
        answers: answers.0.finish(),
    })
}

/// The time of each block, in order. Making the block and reading the answer are not counted.
fn time_blocks(
    store: &mut impl UtxoStore,
    size: WorkSize,
    answers: &mut AnswerDigest,
) -> Outcome<Vec<Duration>> {
    let mut maker = BlockMaker::new(size.coin_count);
    let mut times = Vec::with_capacity(size.block_count);
    for _ in 0..size.block_count {
        let changes = maker.next_block();
        let start = Instant::now();
        let spent_coins = store.apply_block(&changes)?;
        times.push(start.elapsed());
        answers.add_spent(&spent_coins);
    }
    Ok(times)
}

fn time_the_whole_set<Store: MeasuredStore>(
    mut store: Store,
    directory: &Path,
    size: WorkSize,
    answers: &mut AnswerDigest,
) -> Outcome<(Store, WholeSetTimes)> {
    let coin_count = store.coin_count();
    let mut opens = Vec::new();
    let mut checked_opens = Vec::new();
    let mut walks = Vec::new();
    for _ in 0..WHOLE_SET_PASSES {
        drop(store);
        let start = Instant::now();
        store = Store::open_again(directory, size, coin_count)?;
        opens.push(start.elapsed());
        if store.check_every_page()? {
            checked_opens.push(start.elapsed());
        }
        store.finish_background_work()?;
        let walk_start = Instant::now();
        let mut sum = CoinSum::default();
        store.for_each_coin(&mut |outpoint, coin| sum.add(outpoint, coin))?;
        walks.push(walk_start.elapsed());
        if sum.coin_count != coin_count {
            return Err(format!("{} coins walked of {coin_count}", sum.coin_count).into());
        }
        answers.0.write_u64(sum.total);
    }
    let open_checked = (!checked_opens.is_empty()).then(|| median(checked_opens));
    let times = WholeSetTimes {
        open: median(opens),
        open_checked,
        walk: median(walks),
    };
    Ok((store, times))
}

/// Every coin of a walk counted, in a sum so short that the walk is what takes the time.
#[derive(Default)]
struct CoinSum {
    coin_count: usize,
    total: u64,
}

impl CoinSum {
    fn add(&mut self, outpoint: &OutPoint, coin: &Coin) {
        self.coin_count += 1;
        let script_bytes = coin.script_pubkey.len() as u64;
        let place = u64::from(outpoint.output_index) ^ u64::from(coin.height);
        // Not commutative: another order gives another sum.
        self.total = self.total.rotate_left(5) ^ coin.amount_sats ^ script_bytes ^ place;
    }
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort_unstable();
    times.get(times.len() / 2).copied().unwrap_or_default()
}

/// The time to make a store of `size` in an empty directory, durable: the median of
/// [`WHOLE_SET_PASSES`], each in a folder of its own under `directory`.
///
/// # Errors
///
/// The store fails.
pub fn measure_creation(
    contender: Contender,
    directory: &Path,
    size: WorkSize,
) -> Outcome<Duration> {
    fn create<Store: MeasuredStore>(directory: &Path, size: WorkSize) -> Outcome<Duration> {
        let mut times = Vec::new();
        for pass in 0..WHOLE_SET_PASSES {
            let folder = directory.join(pass.to_string());
            std::fs::create_dir(&folder)?;
            let start = Instant::now();
            let store = Store::load(&folder, size)?;
            times.push(start.elapsed());
            drop(store);
        }
        Ok(median(times))
    }
    match contender {
        Contender::UtxoStore => create::<PageStore>(directory, size),
        Contender::RocksDb => create::<KeyValueCoins<RocksDb>>(directory, size),
        Contender::Lmdb => create::<KeyValueCoins<Lmdb>>(directory, size),
        Contender::Redb => create::<KeyValueCoins<Redb>>(directory, size),
        Contender::Fjall => create::<KeyValueCoins<Fjall>>(directory, size),
    }
}

fn time_lookups_from_the_disk<Store: MeasuredStore>(
    store: Store,
    directory: &Path,
    size: WorkSize,
    answers: &mut AnswerDigest,
) -> Outcome<(Store, LookupTimes)> {
    let store = opened_on_a_cold_disk(store, directory, size)?;
    let first_lookups = lookups_of(ONE_THREAD_SEED, LOOKUPS_FROM_THE_DISK, size.coin_count);
    let one_thread = time_lookups(&store, &first_lookups, Readers::Alone, answers)?;
    let store = opened_on_a_cold_disk(store, directory, size)?;
    let other_lookups = lookups_of(EVERY_THREAD_SEED, LOOKUPS_FROM_THE_DISK, size.coin_count);
    let every_thread = time_lookups(&store, &other_lookups, Readers::Together, answers)?;
    let times = LookupTimes {
        one_thread,
        every_thread,
    };
    Ok((store, times))
}

/// The same store, and nothing of its files in the memory of the system. It is closed first: the system forgets no page
/// that a process has in sight, and a store that maps its file would find again those of the time before. Opening one may
/// read its files whole: they leave the memory after it.
fn opened_on_a_cold_disk<Store: MeasuredStore>(
    store: Store,
    directory: &Path,
    size: WorkSize,
) -> Outcome<Store> {
    let coin_count = store.coin_count();
    drop(store);
    let mut reopened = Store::open_again(directory, size, coin_count)?;
    reopened.finish_background_work()?;
    forget_cached_files(directory)?;
    Ok(reopened)
}

/// `lookup_count` times [`COINS_PER_LOOKUP`] coins among those loaded; some are spent by then.
fn lookups_of(seed: u64, lookup_count: usize, loaded_coin_count: u64) -> Vec<Vec<OutPoint>> {
    let mut random = SeededRandom::new(seed);
    let mut lookups = Vec::with_capacity(lookup_count);
    for _ in 0..lookup_count {
        let mut outpoints = Vec::with_capacity(COINS_PER_LOOKUP);
        for _ in 0..COINS_PER_LOOKUP {
            let position = random.below(loaded_coin_count);
            outpoints.push(loaded_coin(position, loaded_coin_count).0);
        }
        lookups.push(outpoints);
    }
    lookups
}

/// The mean time of `lookups`.
fn time_lookups(
    store: &impl MeasuredStore,
    lookups: &[Vec<OutPoint>],
    readers: Readers,
    answers: &mut AnswerDigest,
) -> Outcome<Duration> {
    let mut elapsed = Duration::ZERO;
    for outpoints in lookups {
        let start = Instant::now();
        let found = black_box(store.look_up(outpoints, readers)?);
        elapsed += start.elapsed();
        for coin in &found {
            answers.add_answer(coin.as_ref());
        }
    }
    Ok(elapsed / u32::try_from(lookups.len())?)
}

/// Every answer of a store, in order. The same in every run of this program, which is all it is for.
#[derive(Default)]
struct AnswerDigest(DefaultHasher);

impl AnswerDigest {
    fn add_spent(&mut self, spent_coins: &SpentCoins) {
        for (outpoint, coin) in spent_coins.spent.iter().chain(&spent_coins.replaced) {
            self.0.write(&outpoint.txid);
            self.0.write_u32(outpoint.output_index);
            self.add_answer(Some(coin));
        }
    }

    fn add_answer(&mut self, answer: Option<&Coin>) {
        let Some(coin) = answer else {
            self.0.write_u8(0);
            return;
        };
        self.0.write_u8(1);
        self.0.write_u32(coin.height);
        self.0.write_u8(u8::from(coin.is_coinbase));
        self.0.write_u64(coin.amount_sats);
        self.0.write_usize(coin.script_pubkey.len());
        self.0.write(&coin.script_pubkey);
    }
}
