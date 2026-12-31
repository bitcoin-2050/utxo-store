// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The coins that a block spent, as bytes to keep in a file.
//!
//! One byte for the form, then two lists, the coins spent and the coins replaced. Each starts with its count, on
//! eight bytes. A coin is its txid, the number of the output, its height, one byte for the coinbase, its amount, the
//! size of its script and the script. Eight bytes of XXH64 end the whole. Numbers have their least significant byte
//! first.

use std::fmt;

use bitcoin2050_primitives::{ByteReader, DecodeError};

use crate::contract::{Coin, OutPoint, SpentCoins};
use crate::page_record::content_checksum;
use crate::sizes::size_as_u64;

/// The only form there is.
const FORM: u8 = 1;
const CHECKSUM_SIZE_BYTES: usize = 8;
/// What a coin takes without its script.
const SMALLEST_COIN_BYTES: usize = 32 + 4 + 4 + 1 + 8 + 4;

/// Why bytes are not the coins that a block spent.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SpentCoinsError {
    /// Bytes were changed or cut since they were written.
    Damaged {
        /// The checksum written at their end.
        stored: u64,
        /// That of the bytes before it.
        computed: u64,
    },
    /// The checksum is right, and the first byte is none that this version knows.
    UnknownForm {
        /// That byte.
        form: u8,
    },
    /// The checksum is right, and the bytes are something else than coins.
    NotCoins(DecodeError),
    /// The checksum is right, and the byte that tells a coinbase is neither 0 nor 1.
    NotAFlag {
        /// That byte.
        found: u8,
    },
}

impl fmt::Display for SpentCoinsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpentCoinsError::Damaged { stored, computed } => write!(
                formatter,
                "the coins that a block spent are damaged: checksum {computed:#018x} where {stored:#018x} is written"
            ),
            SpentCoinsError::UnknownForm { form } => write!(
                formatter,
                "coins that a block spent in the form {form}, which this version does not know"
            ),
            SpentCoinsError::NotCoins(error) => {
                write!(formatter, "not the coins that a block spent: {error}")
            }
            SpentCoinsError::NotAFlag { found } => write!(
                formatter,
                "not the coins that a block spent: {found} where 0 or 1 is expected"
            ),
        }
    }
}

impl std::error::Error for SpentCoinsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SpentCoinsError::NotCoins(error) => Some(error),
            SpentCoinsError::Damaged { .. }
            | SpentCoinsError::UnknownForm { .. }
            | SpentCoinsError::NotAFlag { .. } => None,
        }
    }
}

impl From<DecodeError> for SpentCoinsError {
    fn from(error: DecodeError) -> SpentCoinsError {
        SpentCoinsError::NotCoins(error)
    }
}

impl SpentCoins {
    /// The coins as bytes, to keep in a file beside the block that spent them: a program that starts again can then
    /// still undo it. The same coins always give the same bytes.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = vec![FORM];
        write_coins(&mut bytes, &self.spent);
        write_coins(&mut bytes, &self.replaced);
        let checksum = content_checksum(&bytes);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        bytes
    }

    /// The coins that [`SpentCoins::to_bytes`] wrote.
    ///
    /// # Errors
    ///
    /// [`SpentCoinsError::Damaged`] when a byte was changed or is missing. The others are for bytes that something
    /// else wrote.
    pub fn from_bytes(bytes: &[u8]) -> Result<SpentCoins, SpentCoinsError> {
        let content = checked_content(bytes)?;
        let mut reader = ByteReader::new(content);
        let form = reader.read_u8()?;
        if form != FORM {
            return Err(SpentCoinsError::UnknownForm { form });
        }
        let spent = read_coins(&mut reader)?;
        let replaced = read_coins(&mut reader)?;
        reader.expect_end()?;
        Ok(SpentCoins { spent, replaced })
    }
}

/// What stands before the checksum, once it is the right one.
fn checked_content(bytes: &[u8]) -> Result<&[u8], SpentCoinsError> {
    let (content, stored) = match bytes.split_last_chunk::<CHECKSUM_SIZE_BYTES>() {
        Some((content, stored)) => (content, u64::from_le_bytes(*stored)),
        None => (bytes, 0),
    };
    let computed = content_checksum(content);
    if stored != computed {
        return Err(SpentCoinsError::Damaged { stored, computed });
    }
    Ok(content)
}

fn write_coins(bytes: &mut Vec<u8>, coins: &[(OutPoint, Coin)]) {
    bytes.extend_from_slice(&size_as_u64(coins.len()).to_le_bytes());
    for (outpoint, coin) in coins {
        // No script is above 4 GiB: a block is far smaller.
        let script_size = u32::try_from(coin.script_pubkey.len()).unwrap_or(u32::MAX);
        bytes.extend_from_slice(&outpoint.txid);
        bytes.extend_from_slice(&outpoint.output_index.to_le_bytes());
        bytes.extend_from_slice(&coin.height.to_le_bytes());
        bytes.push(u8::from(coin.is_coinbase));
        bytes.extend_from_slice(&coin.amount_sats.to_le_bytes());
        bytes.extend_from_slice(&script_size.to_le_bytes());
        bytes.extend_from_slice(&coin.script_pubkey);
    }
}

fn read_coins(reader: &mut ByteReader<'_>) -> Result<Vec<(OutPoint, Coin)>, SpentCoinsError> {
    let count = reader.read_u64_le()?;
    // A count can lie: the room taken follows the bytes that are there.
    let most_coins = reader.unread_byte_count() / SMALLEST_COIN_BYTES;
    let mut coins =
        Vec::with_capacity(most_coins.min(usize::try_from(count).unwrap_or(usize::MAX)));
    for _ in 0..count {
        coins.push(read_coin(reader)?);
    }
    Ok(coins)
}

fn read_coin(reader: &mut ByteReader<'_>) -> Result<(OutPoint, Coin), SpentCoinsError> {
    let outpoint = OutPoint {
        txid: reader.read_array()?,
        output_index: reader.read_u32_le()?,
    };
    let height = reader.read_u32_le()?;
    let is_coinbase = match reader.read_u8()? {
        0 => false,
        1 => true,
        found => return Err(SpentCoinsError::NotAFlag { found }),
    };
    let amount_sats = reader.read_u64_le()?;
    let script_size = usize::try_from(reader.read_u32_le()?).unwrap_or(usize::MAX);
    let coin = Coin {
        height,
        is_coinbase,
        amount_sats,
        script_pubkey: reader.read_bytes(script_size)?.into(),
    };
    Ok((outpoint, coin))
}
