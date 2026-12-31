// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The order of the coins at rest, and the short separators that route a key to its page.
//!
//! A coin's key is its txid followed by its output index in big-endian: comparing keys as
//! bytes is comparing outpoints by txid, then by index (the derived `Ord` of `OutPoint`).
//! The outputs of one transaction are therefore neighbours, and a page stores their txid
//! once.
//!
//! A page is found by the separator stored for it in its segment's directory: the shortest prefix
//! of its first key that is larger than the last key of the page before. Between two random txids it
//! is a few bytes long, where a full key takes 36.

use crate::contract::OutPoint;
use crate::contract::TXID_SIZE_BYTES;

/// Bytes of a coin's key: txid, then output index.
pub(crate) const COIN_KEY_SIZE_BYTES: usize = TXID_SIZE_BYTES + OUTPUT_INDEX_SIZE_BYTES;

const OUTPUT_INDEX_SIZE_BYTES: usize = 4;

/// The key of `outpoint`: its byte order is the order of the coins at rest.
#[must_use]
pub(crate) fn coin_key(outpoint: &OutPoint) -> [u8; COIN_KEY_SIZE_BYTES] {
    let mut key = [0_u8; COIN_KEY_SIZE_BYTES];
    let (txid_part, index_part) = key.split_at_mut(TXID_SIZE_BYTES);
    txid_part.copy_from_slice(&outpoint.txid);
    index_part.copy_from_slice(&outpoint.output_index.to_be_bytes());
    key
}

/// The key right after `key`, `None` after the last there is.
#[must_use]
pub(crate) fn key_after(key: &[u8; COIN_KEY_SIZE_BYTES]) -> Option<[u8; COIN_KEY_SIZE_BYTES]> {
    let mut next = *key;
    for byte in next.iter_mut().rev() {
        let (raised, is_carried) = byte.overflowing_add(1);
        *byte = raised;
        if !is_carried {
            return Some(next);
        }
    }
    None
}

/// The shortest prefix of `next_first`'s key that is larger than `previous_last`'s key,
/// as bytes compared on the prefix's length. `previous_last` must come before
/// `next_first`; when it does not, the whole key of `next_first` is returned, which
/// still admits `next_first` and is checked by the callers' order checks.
#[must_use]
pub(crate) fn shortest_separator(previous_last: &OutPoint, next_first: &OutPoint) -> Vec<u8> {
    let previous_key = coin_key(previous_last);
    let next_key = coin_key(next_first);
    let differing_position = previous_key
        .iter()
        .zip(next_key.iter())
        .position(|(previous_byte, next_byte)| previous_byte != next_byte)
        .unwrap_or(COIN_KEY_SIZE_BYTES - 1);
    let separator_length = differing_position + 1;
    next_key
        .get(..separator_length)
        .map_or_else(|| next_key.to_vec(), <[u8]>::to_vec)
}

/// The key a separator stands for: itself padded with zero bytes. A key is admitted by
/// the separator exactly when it is at least this key, so separators compare as these.
#[must_use]
pub(crate) fn separator_threshold(separator: &[u8]) -> [u8; COIN_KEY_SIZE_BYTES] {
    let mut threshold = [0_u8; COIN_KEY_SIZE_BYTES];
    for (target, byte) in threshold.iter_mut().zip(separator) {
        *target = *byte;
    }
    threshold
}

/// Whether `key` comes at or after `separator`: its first bytes, as many as the
/// separator has, are not smaller. An empty separator admits every key.
#[must_use]
pub(crate) fn separator_admits(separator: &[u8], key: &[u8; COIN_KEY_SIZE_BYTES]) -> bool {
    let compared_length = separator.len().min(COIN_KEY_SIZE_BYTES);
    let key_prefix = key.get(..compared_length).unwrap_or(key);
    key_prefix >= separator
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outpoint(first_txid_bytes: &[u8], output_index: u32) -> OutPoint {
        let mut txid = [0_u8; 32];
        txid[..first_txid_bytes.len()].copy_from_slice(first_txid_bytes);
        OutPoint { txid, output_index }
    }

    #[test]
    fn passing_separator_is_one_byte_past_the_common_prefix() {
        let previous = outpoint(&[0x12, 0x34, 0x56], 0);
        let next = outpoint(&[0x12, 0x35, 0x00], 0);
        assert_eq!(shortest_separator(&previous, &next), vec![0x12, 0x35]);
    }

    #[test]
    fn breaking_separator_refuses_the_previous_page_last_key() {
        let previous = outpoint(&[0x12, 0x34, 0xff], 7);
        let next = outpoint(&[0x12, 0x35], 0);
        let separator = shortest_separator(&previous, &next);
        assert!(!separator_admits(&separator, &coin_key(&previous)));
        assert!(separator_admits(&separator, &coin_key(&next)));
    }

    #[test]
    fn neutral_empty_separator_admits_every_key() {
        assert!(separator_admits(&[], &coin_key(&outpoint(&[], 0))));
        assert!(separator_admits(&[], &[0xff; COIN_KEY_SIZE_BYTES]));
    }

    #[test]
    fn inverse_outputs_of_one_transaction_are_separated_by_their_index() {
        let previous = outpoint(&[0xab; 32], 255);
        let next = outpoint(&[0xab; 32], 256);
        let separator = shortest_separator(&previous, &next);
        assert_eq!(separator.len(), COIN_KEY_SIZE_BYTES - 1);
        assert!(!separator_admits(&separator, &coin_key(&previous)));
        assert!(separator_admits(&separator, &coin_key(&next)));
    }

    #[test]
    fn derived_key_order_is_the_outpoint_order() {
        let mut outpoints = vec![
            outpoint(&[2], 0),
            outpoint(&[1], 70_000),
            outpoint(&[1], 300),
            outpoint(&[1], 16_512),
            outpoint(&[0xff], 0),
        ];
        let mut by_key = outpoints.clone();
        outpoints.sort();
        by_key.sort_by_key(coin_key);
        assert_eq!(outpoints, by_key);
    }
}
