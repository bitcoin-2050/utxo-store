// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A program killed in the middle of its work: at a point it reached, never at a time of the clock, so that it is
//! killed in the same places on a fast machine and on a slow one.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

use super::SeededRandom;

/// The longest time between the last report awaited and the kill, which then falls anywhere in what follows.
const LONGEST_PAUSE_MICROS: usize = 3_000;
/// Past it, the child is said to stand still.
const PATIENCE: Duration = Duration::from_mins(2);

/// Where a child is killed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct KillPoint {
    /// Once it made this many reports.
    report_count: usize,
    /// And this much later.
    pause: Duration,
}

impl KillPoint {
    /// A point before the end of a child that makes `most_reports`.
    pub(crate) fn drawn(random: &mut SeededRandom, most_reports: usize) -> KillPoint {
        let pause_micros = u64::try_from(random.below(LONGEST_PAUSE_MICROS)).unwrap();
        KillPoint {
            report_count: random.below(most_reports),
            pause: Duration::from_micros(pause_micros),
        }
    }
}

/// The test `test_name` of this very program, to run as a child.
pub(crate) fn test_as_child(test_name: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", test_name, "--nocapture", "--test-threads", "1"]);
    command
}

/// Runs `command` until `point`, kills it, and gives the last number it wrote after `prefix`; zero when it was
/// killed before the first.
pub(crate) fn last_report_before_kill<Number>(
    mut command: Command,
    prefix: &'static str,
    point: KillPoint,
) -> Number
where
    Number: FromStr<Err: std::fmt::Debug> + Default + Send + 'static,
{
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (sender, reports) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if let Some(number) = line.unwrap().strip_prefix(prefix) {
                sender.send(number.trim().parse().unwrap()).unwrap();
            }
        }
    });
    let mut last_report = Number::default();
    for _ in 0..point.report_count {
        let Some(report) = next_report(&reports) else {
            break;
        };
        last_report = report;
    }
    std::thread::sleep(point.pause);
    // SIGKILL on Unix, `TerminateProcess` on Windows: the child gets no chance to flush anything.
    let _already_exited = child.kill().is_err();
    child.wait().unwrap();
    reader.join().unwrap();
    // What it still reported between the point and the kill.
    reports.into_iter().last().unwrap_or(last_report)
}

/// The child's next report; none once it ended.
fn next_report<Number>(reports: &Receiver<Number>) -> Option<Number> {
    match reports.recv_timeout(PATIENCE) {
        Ok(report) => Some(report),
        Err(RecvTimeoutError::Disconnected) => None,
        Err(RecvTimeoutError::Timeout) => panic!("the child reports nothing for {PATIENCE:?}"),
    }
}
