// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Mixes the bits of a hash: one bit changed in it changes about half of the bits of the result.

const FIRST_MULTIPLIER: u64 = 0xff51_afd7_ed55_8ccd;
const SECOND_MULTIPLIER: u64 = 0xc4ce_b9fe_1a85_ec53;
const SHIFT_BITS: u32 = 33;

/// `value`, its bits mixed.
pub(crate) fn finalize(mut value: u64) -> u64 {
    value ^= value >> SHIFT_BITS;
    value = value.wrapping_mul(FIRST_MULTIPLIER);
    value ^= value >> SHIFT_BITS;
    value = value.wrapping_mul(SECOND_MULTIPLIER);
    value ^ (value >> SHIFT_BITS)
}

#[cfg(test)]
mod tests {
    use super::finalize;

    /// Over 64 words, each bit in turn: from 24 to 40 bits of the result change, 32 on average for a
    /// perfect mix. Keys that differ by little then fall far from each other.
    #[test]
    fn derived_one_bit_changed_changes_about_half_of_the_result() {
        const WORD_COUNT: u32 = 64;
        const WORD_STEP: u64 = 0x9e37_79b9_7f4a_7c15;
        for bit in 0..u64::BITS {
            let changed_bits = |number: u32| {
                let word = u64::from(number).wrapping_mul(WORD_STEP);
                (finalize(word) ^ finalize(word ^ (1 << bit))).count_ones()
            };
            let average = (0..WORD_COUNT).map(changed_bits).sum::<u32>() / WORD_COUNT;
            assert!((24..=40).contains(&average), "bit {bit}: {average} bits");
        }
    }
}
