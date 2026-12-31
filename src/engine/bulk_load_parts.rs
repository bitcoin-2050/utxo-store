// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A load whose segments are written by several threads: each part of the set makes its own, and
//! the load puts them one after the other once they are all written.

use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::sync::Arc;

use crate::coin_page::RawCoin;
use crate::contract::{Coin, OutPoint};
use crate::engine::bulk_load::{BulkLoad, FIRST_TABLE_FILE_NUMBER, check_is_spendable};
use crate::engine::error::EngineError;
use crate::engine::fault::{FaultPlan, WriteStep};
use crate::engine::files::FileNumbers;
use crate::engine::files::UnsyncedFile;
use crate::engine::segment_file::{FileTarget, SegmentWriter, WrittenSegment};
use crate::engine::segment_format::SegmentNumber;
use crate::engine::set_in_parts::SetInParts;
use crate::in_order::make_in_order;
use crate::script_table::ScriptTable;

/// A part makes one segment as long as it stays below this many times a segment's usual size: cut
/// at that size, a part a little larger would leave a crumb of a segment behind it.
const LARGEST_SEGMENT_PER_TARGET: u64 = 2;

impl BulkLoad {
    /// Adds every coin of `set`, on `thread_count` threads. Each part of the set makes a segment of
    /// its own: parts of about [`segment_target_bytes`] make segments of the usual size.
    ///
    /// [`segment_target_bytes`]: crate::PageStoreOptions::segment_target_bytes
    ///
    /// # Errors
    ///
    /// The first part, in key order, that could not be read or written,
    /// [`EngineError::KeysOutOfOrder`] or [`EngineError::CoinNeverSpendable`]: the load is then of no
    /// use, nor is its directory.
    pub fn push_in_parts<Set: SetInParts>(
        &mut self,
        set: &Set,
        thread_count: NonZeroUsize,
    ) -> Result<(), Set::Failure> {
        if let Some(writer) = self.writer.take() {
            self.end_segment(writer)?;
        }
        let segments = SegmentMaker {
            target: self.file_target(),
            file_numbers: &self.file_numbers,
            table: &self.table,
            largest_segment_bytes: self
                .options
                .segment_target_bytes
                .saturating_mul(LARGEST_SEGMENT_PER_TARGET),
            young_from_height: self.young_from_height,
            faults: &self.faults,
        };
        let load_part = |position: usize| -> Result<LoadedPart, Set::Failure> {
            let mut part = PartLoad::new(&segments);
            set.read_part(position, &mut |outpoint, coin| part.push(outpoint, coin))?;
            Ok(part.finish()?)
        };
        let mut positions = 0..set.part_count();
        let mut loaded_parts = Vec::with_capacity(set.part_count());
        // Every part is kept: the caller never ends the load before the last.
        let _loaded = make_in_order(
            thread_count,
            &mut || positions.next(),
            &load_part,
            &mut |loaded: LoadedPart| {
                loaded_parts.push(loaded);
                ControlFlow::Continue(())
            },
        )?;
        for loaded in loaded_parts {
            self.add_part(loaded)?;
        }
        Ok(())
    }

    /// Puts the segments and the young coins of `loaded` after everything pushed before.
    fn add_part(&mut self, loaded: LoadedPart) -> Result<(), EngineError> {
        let Some((first, last)) = loaded.first_and_last else {
            return Ok(());
        };
        if let Some(previous) = self.last_pushed
            && previous.txid >= first.txid
        {
            return Err(EngineError::KeysOutOfOrder {
                previous,
                next: first,
            });
        }
        self.last_pushed = Some(last);
        for segment in loaded.segments {
            let mut written = segment.written;
            written.cold.lower_bound = self.lower_bound_from(&segment.first);
            self.last_cold = Some(segment.last);
            self.add_segment(written, segment.unsynced);
        }
        for (outpoint, coin) in loaded.young {
            self.young.insert_loaded(outpoint, coin);
        }
        Ok(())
    }
}

/// What every thread needs to write a segment.
struct SegmentMaker<'load> {
    target: FileTarget<'load>,
    file_numbers: &'load FileNumbers,
    table: &'load Arc<ScriptTable>,
    largest_segment_bytes: u64,
    young_from_height: u32,
    faults: &'load FaultPlan,
}

/// The segments of one part being written.
struct PartLoad<'load> {
    maker: &'load SegmentMaker<'load>,
    current: Option<CurrentSegment>,
    loaded: LoadedPart,
}

struct CurrentSegment {
    writer: SegmentWriter,
    first: OutPoint,
    last: OutPoint,
}

/// What a part gave: its segments, without their lower bounds, which the part before decides.
#[derive(Default)]
struct LoadedPart {
    first_and_last: Option<(OutPoint, OutPoint)>,
    segments: Vec<PartSegment>,
    young: Vec<(OutPoint, Coin)>,
}

struct PartSegment {
    written: WrittenSegment,
    unsynced: UnsyncedFile,
    first: OutPoint,
    last: OutPoint,
}

impl<'load> PartLoad<'load> {
    fn new(maker: &'load SegmentMaker<'load>) -> PartLoad<'load> {
        PartLoad {
            maker,
            current: None,
            loaded: LoadedPart::default(),
        }
    }

    fn push(&mut self, outpoint: &OutPoint, coin: &Coin) -> Result<(), EngineError> {
        check_is_spendable(outpoint, coin)?;
        let first = match self.loaded.first_and_last {
            Some((_first, previous)) if previous >= *outpoint => {
                return Err(EngineError::KeysOutOfOrder {
                    previous,
                    next: *outpoint,
                });
            }
            Some((first, _previous)) => first,
            None => *outpoint,
        };
        self.loaded.first_and_last = Some((first, *outpoint));
        if coin.height >= self.maker.young_from_height {
            self.loaded.young.push((*outpoint, coin.clone()));
            return Ok(());
        }
        let raw = RawCoin::of_coin(*outpoint, coin, Some(self.maker.table))
            .map_err(EngineError::PageEncode)?;
        let segment = self.segment_for(outpoint)?;
        segment.last = *outpoint;
        segment.writer.push_raw(&raw)
    }

    /// The segment `next` goes to: the current one unless it is too large, a new one otherwise.
    fn segment_for(&mut self, next: &OutPoint) -> Result<&mut CurrentSegment, EngineError> {
        let mut current = self.current.take();
        if let Some(full) = current.take_if(|segment| self.maker.is_full_before(segment, next)) {
            self.end_segment(full)?;
        }
        let segment = match current {
            Some(segment) => segment,
            None => self.maker.start_segment(next)?,
        };
        Ok(self.current.insert(segment))
    }

    fn end_segment(&mut self, segment: CurrentSegment) -> Result<(), EngineError> {
        let (written, unsynced) = segment.writer.finish_unsynced()?;
        self.loaded.segments.push(PartSegment {
            written,
            unsynced,
            first: segment.first,
            last: segment.last,
        });
        Ok(())
    }

    fn finish(mut self) -> Result<LoadedPart, EngineError> {
        if let Some(segment) = self.current.take() {
            self.end_segment(segment)?;
        }
        Ok(self.loaded)
    }
}

impl SegmentMaker<'_> {
    /// Whether `segment` ends before `next`: a transaction is never cut between two.
    fn is_full_before(&self, segment: &CurrentSegment, next: &OutPoint) -> bool {
        let is_new_transaction = segment.last.txid != next.txid;
        is_new_transaction && segment.writer.size_estimate_bytes() >= self.largest_segment_bytes
    }

    fn start_segment(&self, first: &OutPoint) -> Result<CurrentSegment, EngineError> {
        self.faults.check(WriteStep::LoadSegmentWrite)?;
        let number = SegmentNumber(self.file_numbers.take()?);
        let writer = SegmentWriter::create(
            self.target,
            number,
            Vec::new(),
            (Arc::clone(self.table), FIRST_TABLE_FILE_NUMBER),
        )?;
        Ok(CurrentSegment {
            writer,
            first: *first,
            last: *first,
        })
    }
}
