// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `bitcoin2050-utxo-store` beside `RocksDB`, LMDB, redb and fjall, on the same coins and the same blocks,
//! read by the same number of threads:
//!
//! ```sh
//! cargo run --release -- <empty directory> [millions of coins] [blocks] [cache in MiB] [threads]
//! ```
//!
//! Each step of each store has a process of its own, one after the other, and its files are removed after
//! it. The program stops if one of them answers otherwise than the first.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use bitcoin2050_utxo_store_comparison::work::{
    COINS_IN_MEMORY, COINS_OF_A_SMALL_STORE, COINS_PER_LOOKUP, Contender, LookupTimes, Measured,
    WholeSetTimes, WorkSize, load_for_later, measure, measure_as_it_comes, measure_creation,
    measure_in_memory,
};

type Outcome<Value> = Result<Value, Box<dyn Error>>;

const DEFAULT_MILLIONS_OF_COINS: u64 = 20;
const DEFAULT_BLOCK_COUNT: u64 = 300;
const DEFAULT_CACHE_MIB: u64 = 512;
const DEFAULT_READING_THREADS: u64 = 16;
const BYTES_PER_MIB: u64 = 1 << 20;
const BYTES_PER_MB: u64 = 1_000_000;

/// What a process does with one store: this program calls itself once for each, so that the memory it
/// counts is that of the step alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The load, the blocks, the lookups from the disk, then those in memory with the cache given.
    Work,
    /// Loads the small set the last step looks coins up in.
    LoadForLater,
    /// The lookups in memory of the store opened as it comes.
    AsItComes,
}

impl Step {
    const ALL: [Step; 3] = [Step::Work, Step::LoadForLater, Step::AsItComes];

    /// What the program calls itself with.
    fn flag(self) -> &'static str {
        match self {
            Step::Work => "--work",
            Step::LoadForLater => "--load-for-later",
            Step::AsItComes => "--as-it-comes",
        }
    }
}

struct Arguments {
    directory: PathBuf,
    numbers: [u64; 4],
}

impl Arguments {
    fn read(texts: &[String]) -> Outcome<Arguments> {
        let (directory, given_numbers) = texts.split_first().ok_or("give an empty directory")?;
        let mut numbers = [
            DEFAULT_MILLIONS_OF_COINS,
            DEFAULT_BLOCK_COUNT,
            DEFAULT_CACHE_MIB,
            DEFAULT_READING_THREADS,
        ];
        for (number, text) in numbers.iter_mut().zip(given_numbers) {
            *number = text.parse()?;
        }
        Ok(Arguments {
            directory: PathBuf::from(directory),
            numbers,
        })
    }

    fn work_size(&self) -> Outcome<WorkSize> {
        let [millions_of_coins, block_count, cache_mib, reading_threads] = self.numbers;
        Ok(WorkSize {
            coin_count: millions_of_coins * 1_000_000,
            block_count: usize::try_from(block_count)?,
            cache_bytes: usize::try_from(cache_mib * BYTES_PER_MIB)?,
            reading_threads: usize::try_from(reading_threads)?,
        })
    }
}

/// What the processes of one store print.
struct Report {
    /// What it answered: the same for the five.
    answers: String,
    /// Its line in the table of the work.
    work_line: String,
    /// Its line in the table of the lookups.
    lookup_line: String,
    /// Its line in the table of the whole sets.
    whole_set_line: String,
}

impl Report {
    /// Does every step of `contender`, each in its own process.
    fn of_contender(contender: Contender, arguments: &Arguments) -> Outcome<Report> {
        let directory = arguments.directory.join(contender.name());
        std::fs::create_dir(&directory)?;
        let mut printed = String::new();
        for step in Step::ALL {
            printed.push_str(&run_in_its_own_process(
                contender, step, &directory, arguments,
            )?);
        }
        std::fs::remove_dir_all(&directory)?;
        let mut lines = printed.lines();
        let mut next_line = || lines.next().ok_or("a store did not print its lines");
        let [work_answers, work_line, lookup_cells] = [next_line()?, next_line()?, next_line()?];
        let whole_set_line = next_line()?.to_owned();
        let [later_answers, later_cells] = [next_line()?, next_line()?];
        Ok(Report {
            answers: format!("{work_answers} and {later_answers}"),
            work_line: work_line.to_owned(),
            lookup_line: format!("{lookup_cells} {later_cells}"),
            whole_set_line,
        })
    }
}

fn main() -> Outcome<()> {
    let texts: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, name, rest @ ..] = texts.as_slice()
        && let Some(step) = Step::ALL.into_iter().find(|step| step.flag() == flag)
    {
        return do_step(step, name, &Arguments::read(rest)?);
    }
    let arguments = Arguments::read(&texts)?;
    let threads = arguments.work_size()?.reading_threads;
    println!("| Store | Load | Median block | Slowest block | Every block | Disk | Peak memory |");
    println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: |");
    let mut reports: Vec<Report> = Vec::new();
    for contender in Contender::ALL {
        let report = Report::of_contender(contender, &arguments)?;
        if let Some(first) = reports.first()
            && first.answers != report.answers
        {
            let (name, own, others) = (contender.name(), &report.answers, &first.answers);
            return Err(format!("{name} answers {own}, the first store {others}").into());
        }
        println!("{}", report.work_line);
        reports.push(report);
    }
    println!();
    println!(
        "| {COINS_PER_LOOKUP} old coins | In memory, 1 thread | In memory, {threads} threads | \
         From the disk, 1 thread | From the disk, {threads} threads | \
         As it comes, 1 thread | As it comes, {threads} threads | Its peak memory |"
    );
    println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
    for report in &reports {
        println!("{}", report.lookup_line);
    }
    println!();
    println!(
        "| The whole set | Create one of {COINS_OF_A_SMALL_STORE} coins | Open | \
         Open, every page checked | Go through every coin, in order |"
    );
    println!("| --- | ---: | ---: | ---: | ---: |");
    for report in &reports {
        println!("{}", report.whole_set_line);
    }
    Ok(())
}

/// What `step` prints.
fn run_in_its_own_process(
    contender: Contender,
    step: Step,
    directory: &Path,
    arguments: &Arguments,
) -> Outcome<String> {
    let numbers = arguments.numbers.map(|number| number.to_string());
    let output = Command::new(std::env::current_exe()?)
        .args([step.flag(), contender.name()])
        .arg(directory)
        .args(numbers)
        .output()?;
    if !output.status.success() {
        let reason = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{}: {reason}", contender.name()).into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn do_step(step: Step, name: &str, arguments: &Arguments) -> Outcome<()> {
    let contender = Contender::ALL
        .into_iter()
        .find(|contender| contender.name() == name)
        .ok_or_else(|| format!("no store is named {name}"))?;
    let size = arguments.work_size()?;
    let small_size = WorkSize {
        coin_count: COINS_IN_MEMORY,
        block_count: 0,
        ..size
    };
    let later_folder = arguments.directory.join("for-later");
    match step {
        Step::Work => do_the_work(contender, arguments, size, small_size),
        Step::LoadForLater => {
            std::fs::create_dir(&later_folder)?;
            load_for_later(contender, &later_folder, small_size)
        }
        Step::AsItComes => {
            let measured = measure_as_it_comes(contender, &later_folder, small_size)?;
            println!("{:016x}", measured.in_memory.answers);
            let peak_memory_mb = measured.peak_memory_bytes / BYTES_PER_MB;
            println!(
                "{} {peak_memory_mb} MB |",
                cells(measured.in_memory.lookups)
            );
            Ok(())
        }
    }
}

fn do_the_work(
    contender: Contender,
    arguments: &Arguments,
    size: WorkSize,
    small_size: WorkSize,
) -> Outcome<()> {
    let measured = measure(contender, &fresh_folder(arguments, "blocks")?, size)?;
    let small_folder = fresh_folder(arguments, "in-memory")?;
    let in_memory = measure_in_memory(contender, &small_folder, small_size)?;
    println!(
        "{:016x}, {:016x}, {} coins",
        measured.answers, in_memory.answers, measured.coin_count
    );
    println!("{}", work_line(contender, &measured));
    let in_memory_cells = cells(in_memory.lookups);
    let disk_cells = cells(measured.from_the_disk);
    println!("| {} | {in_memory_cells} {disk_cells}", contender.name());
    let shop_size = WorkSize {
        coin_count: COINS_OF_A_SMALL_STORE,
        ..small_size
    };
    let creation = measure_creation(contender, &fresh_folder(arguments, "small")?, shop_size)?;
    println!(
        "{}",
        whole_set_line(contender, creation, measured.as_a_whole)
    );
    Ok(())
}

fn whole_set_line(contender: Contender, creation: Duration, times: WholeSetTimes) -> String {
    let open_checked = times.open_checked.map_or_else(
        || "no call for it".to_owned(),
        |open_checked| format!("{:.1} ms", milliseconds(open_checked)),
    );
    format!(
        "| {} | {:.1} ms | {:.1} ms | {open_checked} | {:.0} ms |",
        contender.name(),
        milliseconds(creation),
        milliseconds(times.open),
        milliseconds(times.walk)
    )
}

fn fresh_folder(arguments: &Arguments, name: &str) -> Outcome<PathBuf> {
    let folder = Path::join(&arguments.directory, name);
    std::fs::create_dir(&folder)?;
    Ok(folder)
}

fn milliseconds(time: Duration) -> f64 {
    time.as_secs_f64() * 1e3
}

fn work_line(contender: Contender, measured: &Measured) -> String {
    format!(
        "| {} | {:.1} s | {:.2} ms | {:.1} ms | {:.1} s | {} MB | {} MB |",
        contender.name(),
        measured.load.as_secs_f64(),
        milliseconds(measured.median_block),
        milliseconds(measured.slowest_block),
        measured.every_block.as_secs_f64(),
        measured.disk_bytes / BYTES_PER_MB,
        measured.peak_memory_bytes / BYTES_PER_MB
    )
}

/// Two cells of the table of the lookups.
fn cells(times: LookupTimes) -> String {
    let one_thread = milliseconds(times.one_thread);
    let every_thread = milliseconds(times.every_thread);
    format!("{one_thread:.2} ms | {every_thread:.2} ms |")
}
