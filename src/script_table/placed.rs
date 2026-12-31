// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A table whose entries' places are fixed before their bytes are known.
//!
//! The census ranks the scripts worth sharing before its second pass meets them, in the
//! set's order, not the table's: each entry's size is known from its key, so every entry
//! has its place in the table's bytes before its script is met, and is written there. No
//! script is held apart, then copied: on mainnet that second copy would take a gigabyte.

use std::hash::RandomState;
use std::ops::Range;

use bitcoin2050_compact_encoding::OutputScriptKind;

use super::{
    ScriptId, ScriptIndex, ScriptTable, ScriptTableError, check_entry, entry_hash, next_script_id,
    start_of_next_entry,
};

/// The entries of a table at their places, filled in any order.
#[derive(Debug)]
pub(crate) struct PlacedTable {
    /// Each entry's kind once filled; `None` until then.
    kinds: Vec<Option<OutputScriptKind>>,
    starts: Vec<u32>,
    bytes: Vec<u8>,
    /// The first entry refused by the table's rules, returned by
    /// [`PlacedTable::into_table`].
    first_refusal: Option<ScriptTableError>,
}

impl PlacedTable {
    /// Places entries of `sizes_bytes`, in the table's order, all empty.
    ///
    /// # Errors
    ///
    /// [`ScriptTableError::Full`] for more entries than a table numbers, or
    /// [`ScriptTableError::BytesAboveStartWidth`] for entries whose bytes pass
    /// `u32::MAX`: checked before the bytes are allocated.
    pub(crate) fn with_sizes(
        sizes_bytes: impl IntoIterator<Item = usize>,
    ) -> Result<PlacedTable, ScriptTableError> {
        let sizes_bytes = sizes_bytes.into_iter();
        let (expected_count, _) = sizes_bytes.size_hint();
        let mut starts = Vec::with_capacity(expected_count);
        let mut total_bytes = 0_usize;
        for size_bytes in sizes_bytes {
            next_script_id(starts.len())?;
            starts.push(start_of_next_entry(total_bytes, size_bytes)?);
            total_bytes = total_bytes.saturating_add(size_bytes);
        }
        Ok(PlacedTable {
            kinds: vec![None; starts.len()],
            starts,
            bytes: vec![0; total_bytes],
            first_refusal: None,
        })
    }

    /// Writes `kind` and `stored_bytes` at place `position`, when the place is empty and
    /// of their size; returns whether it did. An entry the table's rules refuse is not
    /// written, and its refusal is kept for [`PlacedTable::into_table`].
    pub(crate) fn fill(
        &mut self,
        position: usize,
        kind: OutputScriptKind,
        stored_bytes: &[u8],
    ) -> bool {
        let Some(range) = self.range_of(position) else {
            return false;
        };
        let is_empty_place = matches!(self.kinds.get(position), Some(None));
        if !is_empty_place || range.len() != stored_bytes.len() {
            return false;
        }
        if let Err(refusal) = check_entry(kind, stored_bytes) {
            self.first_refusal.get_or_insert(refusal);
            return false;
        }
        let Some(place_bytes) = self.bytes.get_mut(range) else {
            return false;
        };
        place_bytes.copy_from_slice(stored_bytes);
        if let Some(place_kind) = self.kinds.get_mut(position) {
            *place_kind = Some(kind);
        }
        true
    }

    /// The table of the filled entries, in their order: an empty place is left out, the
    /// entries after it numbered one less, their bytes moved into its place.
    ///
    /// # Errors
    ///
    /// The first refusal [`PlacedTable::fill`] met, or
    /// [`ScriptTableError::DuplicateEntry`] for a script filled at two places.
    pub(crate) fn into_table(self) -> Result<ScriptTable, ScriptTableError> {
        if let Some(refusal) = self.first_refusal {
            return Err(refusal);
        }
        let (kinds, starts, bytes) = self.into_filled_entries();
        ScriptTable::indexed(kinds, starts, bytes)
    }

    /// The bytes of place `position`.
    fn range_of(&self, position: usize) -> Option<Range<usize>> {
        place_range(&self.starts, self.bytes.len(), position)
    }

    /// The kinds, starts and bytes of the filled entries, the bytes moved down over the
    /// empty places within the same allocation.
    fn into_filled_entries(self) -> (Vec<OutputScriptKind>, Vec<u32>, Vec<u8>) {
        let PlacedTable {
            kinds: placed_kinds,
            starts: placed_starts,
            mut bytes,
            ..
        } = self;
        let filled_count = placed_kinds.iter().flatten().count();
        let mut kinds = Vec::with_capacity(filled_count);
        let mut starts = Vec::with_capacity(filled_count);
        let mut kept_bytes = 0_usize;
        for (position, placed_kind) in placed_kinds.iter().enumerate() {
            let Some(kind) = placed_kind else {
                continue;
            };
            let Some(range) = place_range(&placed_starts, bytes.len(), position) else {
                continue;
            };
            // The kept bytes never pass this entry's start, which fits in four bytes.
            let Ok(start) = u32::try_from(kept_bytes) else {
                continue;
            };
            let length_bytes = range.len();
            bytes.copy_within(range, kept_bytes);
            kinds.push(*kind);
            starts.push(start);
            kept_bytes = kept_bytes.saturating_add(length_bytes);
        }
        bytes.truncate(kept_bytes);
        (kinds, starts, bytes)
    }
}

/// The bytes of place `position` among `starts`, in bytes of `bytes_len`: from its start to
/// the next place's, or to the end; `None` for a place that is not there.
fn place_range(starts: &[u32], bytes_len: usize, position: usize) -> Option<Range<usize>> {
    let start = usize::try_from(*starts.get(position)?).ok()?;
    let end = match starts.get(position.saturating_add(1)) {
        Some(next_start) => usize::try_from(*next_start).ok()?,
        None => bytes_len,
    };
    let is_within = start <= end && end <= bytes_len;
    is_within.then_some(start..end)
}

impl ScriptTable {
    /// The table of `kinds`, `starts` and `bytes`, entries in that order, indexed.
    ///
    /// # Errors
    ///
    /// [`ScriptTableError::DuplicateEntry`] for a script at two places.
    fn indexed(
        kinds: Vec<OutputScriptKind>,
        starts: Vec<u32>,
        bytes: Vec<u8>,
    ) -> Result<ScriptTable, ScriptTableError> {
        let mut table = ScriptTable {
            kinds,
            starts,
            bytes,
            index: ScriptIndex::default(),
            hash_secret: RandomState::new(),
        };
        let mut index = ScriptIndex::with_capacity(table.len());
        for position in 0..table.len() {
            let script_id = next_script_id(position)?;
            let Some((kind, stored_bytes)) = table.entry(script_id) else {
                continue;
            };
            let hash = entry_hash(&table.hash_secret, kind, stored_bytes);
            let is_same_script = |other: ScriptId| table.entry(other) == Some((kind, stored_bytes));
            if index.find(hash, is_same_script).is_some() {
                return Err(ScriptTableError::DuplicateEntry { script_id });
            }
            index.place(hash, script_id);
        }
        table.index = index;
        Ok(table)
    }
}

#[cfg(test)]
mod tests {
    use bitcoin2050_primitives::constants::MAX_SCRIPT_SIZE_BYTES;

    use super::*;

    const P2WPKH: OutputScriptKind = OutputScriptKind::PayToWitnessPublicKeyHash;
    const P2TR: OutputScriptKind = OutputScriptKind::PayToTaproot;

    /// Entries of the tests: payloads of two kinds and a verbatim script, of three sizes.
    fn entries() -> Vec<(OutputScriptKind, Vec<u8>)> {
        vec![
            (P2WPKH, vec![1; 20]),
            (OutputScriptKind::Verbatim, vec![0x6a, 0x01, 0x02]),
            (P2TR, vec![3; 32]),
            (P2WPKH, vec![4; 20]),
        ]
    }

    fn sizes_of(entries: &[(OutputScriptKind, Vec<u8>)]) -> Vec<usize> {
        entries.iter().map(|(_, bytes)| bytes.len()).collect()
    }

    fn pushed_in_order(entries: &[(OutputScriptKind, Vec<u8>)]) -> ScriptTable {
        let mut table = ScriptTable::new();
        for (kind, bytes) in entries {
            table.push(*kind, bytes).unwrap();
        }
        table
    }

    /// Entries filled in any order make the table their pushes in the table's order make:
    /// same entries, same numbers, same encoding, every one found by its script.
    #[test]
    fn passing_entries_filled_out_of_order_make_the_table_pushed_in_order() {
        let entries = entries();
        let mut placed = PlacedTable::with_sizes(sizes_of(&entries)).unwrap();
        for position in [2, 0, 3, 1] {
            let (kind, bytes) = &entries[position];
            assert!(placed.fill(position, *kind, bytes));
        }

        let table = placed.into_table().unwrap();

        let expected = pushed_in_order(&entries);
        assert_eq!(table.encode(), expected.encode());
        for (position, (kind, bytes)) in entries.iter().enumerate() {
            let script_id = ScriptId(u32::try_from(position).unwrap());
            assert_eq!(table.id_of(*kind, bytes), Some(script_id));
        }
    }

    /// A place is filled once, by an entry of its size: a second fill, or one of another
    /// size, leaves it as it is.
    #[test]
    fn breaking_a_filled_place_or_one_of_another_size_is_not_filled_again() {
        let entries = entries();
        let mut placed = PlacedTable::with_sizes(sizes_of(&entries)).unwrap();
        assert!(placed.fill(0, P2WPKH, &[1; 20]));

        let refilled = placed.fill(0, P2WPKH, &[9; 20]);
        let other_size = placed.fill(1, P2TR, &[9; 32]);
        let beyond = placed.fill(entries.len(), P2WPKH, &[9; 20]);

        assert_eq!((refilled, other_size, beyond), (false, false, false));
        let table = placed.into_table().unwrap();
        assert_eq!(table.len(), 1);
        assert_eq!(table.id_of(P2WPKH, &[1; 20]), Some(ScriptId(0)));
    }

    /// An entry the table's rules refuse is the table's refusal, with its variant; a
    /// script filled at two places is refused as a duplicate, by the second's number.
    #[test]
    fn breaking_a_refused_or_duplicated_entry_refuses_the_table() {
        let mut oversized = PlacedTable::with_sizes([MAX_SCRIPT_SIZE_BYTES + 1]).unwrap();
        let mut duplicated = PlacedTable::with_sizes([20, 20]).unwrap();

        oversized.fill(
            0,
            OutputScriptKind::Verbatim,
            &vec![0x6a; MAX_SCRIPT_SIZE_BYTES + 1],
        );
        duplicated.fill(0, P2WPKH, &[5; 20]);
        duplicated.fill(1, P2WPKH, &[5; 20]);

        assert_eq!(
            oversized.into_table().unwrap_err(),
            ScriptTableError::ScriptAboveMaxSize {
                size_bytes: MAX_SCRIPT_SIZE_BYTES + 1
            }
        );
        assert_eq!(
            duplicated.into_table().unwrap_err(),
            ScriptTableError::DuplicateEntry {
                script_id: ScriptId(1)
            }
        );
    }

    /// Places whose bytes would pass the width of a start are refused before any byte is
    /// allocated.
    #[test]
    fn breaking_places_past_the_start_width_are_refused_before_allocating() {
        let half_width = usize::try_from(u32::MAX / 2).unwrap();

        let refused = PlacedTable::with_sizes([half_width, half_width, half_width]);

        assert_eq!(
            refused.unwrap_err(),
            ScriptTableError::BytesAboveStartWidth {
                size_bytes: 3 * half_width
            }
        );
    }

    /// An empty place leaves the other entries as they were, in their order, the ones
    /// after it numbered one less: the table the filled ones pushed in order make.
    #[test]
    fn neutral_an_empty_place_leaves_the_other_entries_in_their_order() {
        let entries = entries();
        let mut placed = PlacedTable::with_sizes(sizes_of(&entries)).unwrap();
        for position in [0, 2, 3] {
            let (kind, bytes) = &entries[position];
            placed.fill(position, *kind, bytes);
        }

        let table = placed.into_table().unwrap();

        let filled: Vec<_> = [0, 2, 3]
            .iter()
            .map(|position| entries[*position].clone())
            .collect();
        assert_eq!(table.encode(), pushed_in_order(&filled).encode());
    }

    /// A placed table encodes, decodes, and encodes again to the same bytes.
    #[test]
    fn inverse_a_placed_table_decodes_back_to_itself() {
        let entries = entries();
        let mut placed = PlacedTable::with_sizes(sizes_of(&entries)).unwrap();
        for (position, (kind, bytes)) in entries.iter().enumerate() {
            placed.fill(position, *kind, bytes);
        }
        let encoded = placed.into_table().unwrap().encode();

        let decoded = ScriptTable::decode(&encoded).unwrap();

        assert_eq!(decoded.encode(), encoded);
    }

    /// A placed table holds its entries without slack: its bytes are the sum of the sizes,
    /// one kind and one start per entry, and the index a decoded table of as many entries
    /// has.
    #[test]
    fn derived_a_placed_table_holds_its_entries_without_slack() {
        let entries = entries();
        let mut placed = PlacedTable::with_sizes(sizes_of(&entries)).unwrap();
        for (position, (kind, bytes)) in entries.iter().enumerate() {
            placed.fill(position, *kind, bytes);
        }

        let table = placed.into_table().unwrap();

        let decoded = ScriptTable::decode(&table.encode()).unwrap();
        let entry_bytes: usize = sizes_of(&entries).iter().sum();
        assert_eq!(table.bytes.capacity(), entry_bytes);
        assert_eq!(table.kinds.capacity(), entries.len());
        assert_eq!(table.starts.capacity(), entries.len());
        assert_eq!(table.index_bytes(), decoded.index_bytes());
    }
}
