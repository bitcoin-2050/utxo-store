// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A whole set that several threads read at once.

use crate::contract::{Coin, OutPoint};
use crate::engine::error::EngineError;

/// A set cut in parts of whole transactions: every coin of a part comes before those of the next,
/// and any thread may read any part, more than once.
pub trait SetInParts: Sync {
    /// Why a part was not gone through: it could not be read, or the store refused a coin.
    type Failure: From<EngineError> + Send;

    /// How many parts there are.
    fn part_count(&self) -> usize;

    /// Gives every coin of the part at `position` to `visit`, in key order.
    ///
    /// # Errors
    ///
    /// The part cannot be read, or `visit` failed.
    fn read_part(
        &self,
        position: usize,
        visit: &mut dyn FnMut(&OutPoint, &Coin) -> Result<(), EngineError>,
    ) -> Result<(), Self::Failure>;
}
