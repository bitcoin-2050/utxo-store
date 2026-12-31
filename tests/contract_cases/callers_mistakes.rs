// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a store answers to a block nobody validated, and to an undo made with the data of another
//! block: a refusal that names the output, the set as it was, and the store goes on.

use bitcoin2050_utxo_store::{
    ApplyError, BlockChanges, Coin, CoinCreation, CreationRule, OutPoint, SpentCoins,
    TransactionChanges, UtxoStore,
};

use super::{coin, creation, every_store, funding_block, one_transaction_block, outpoint};

/// 21 million coins, in satoshis.
const MAX_MONEY_SATS: u64 = 21_000_000 * 100_000_000;

/// Spends coin `(1, 0)` of the funding block, and creates `(2, 0)`.
fn spending_block() -> BlockChanges {
    one_transaction_block(
        vec![outpoint(1, 0)],
        vec![creation(outpoint(2, 0), coin(11, 4_000))],
    )
}

/// Checks that `store` refuses the undo at `expected`, and still undoes the block as it should.
fn assert_refused_then_undone(
    name: &str,
    store: &mut dyn UtxoStore,
    (wrong_block, wrong_coins): (&BlockChanges, &SpentCoins),
    expected: OutPoint,
    right_coins: &SpentCoins,
) {
    let refused = store.undo_block(wrong_block, wrong_coins);
    let mismatch = ApplyError::UndoMismatch { outpoint: expected };
    assert_eq!(refused, Err(mismatch), "{name}");
    assert_eq!(store.coin(&outpoint(1, 0)).unwrap(), None, "{name}");
    let left = store.coin(&outpoint(2, 0)).unwrap();
    assert_eq!(left, Some(coin(11, 4_000)), "{name}");
    assert_eq!(store.coin_count(), 2, "{name}");

    store.undo_block(&spending_block(), right_coins).unwrap();
    let restored = store.coin(&outpoint(1, 0)).unwrap();
    assert_eq!(restored, Some(coin(10, 5_000)), "{name}");
    assert_eq!(store.coin_count(), 2, "{name}");
}

/// Twenty-one million coins are an amount; one satoshi more is the mistake of who gave the block,
/// not a failure of the disk.
#[test]
fn breaking_an_impossible_amount_is_refused_and_the_store_goes_on() {
    for mut under_test in every_store() {
        let name = under_test.name;
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        let too_much = one_transaction_block(
            vec![outpoint(1, 0)],
            vec![
                creation(outpoint(3, 0), coin(11, MAX_MONEY_SATS)),
                creation(outpoint(3, 1), coin(11, MAX_MONEY_SATS + 1)),
            ],
        );
        let expected = ApplyError::AmountAboveMaxMoney {
            outpoint: outpoint(3, 1),
            amount_sats: MAX_MONEY_SATS + 1,
        };
        assert_eq!(store.apply_block(&too_much), Err(expected), "{name}");
        assert_eq!(store.coin(&outpoint(3, 0)).unwrap(), None, "{name}");
        assert_eq!(store.coin_count(), 2, "{name}");

        store.apply_block(&spending_block()).unwrap();
        let created = store.coin(&outpoint(2, 0)).unwrap();
        assert_eq!(created, Some(coin(11, 4_000)), "{name}");
    }
}

#[test]
fn breaking_an_undo_with_one_coin_too_many_is_refused() {
    for mut under_test in every_store() {
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        let block = spending_block();
        let spent_coins = store.apply_block(&block).unwrap();
        let mut one_too_many = spent_coins.clone();
        one_too_many.spent.insert(0, (outpoint(9, 9), coin(9, 9)));
        assert_refused_then_undone(
            under_test.name,
            store.as_mut(),
            (&block, &one_too_many),
            outpoint(9, 9),
            &spent_coins,
        );
    }
}

/// Nothing was replaced: a coin said to have been would be lost in silence.
#[test]
fn breaking_an_undo_with_a_replaced_coin_that_no_output_replaced_is_refused() {
    for mut under_test in every_store() {
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        let block = spending_block();
        let spent_coins = store.apply_block(&block).unwrap();
        let mut one_too_many = spent_coins.clone();
        one_too_many.replaced.push((outpoint(9, 9), coin(9, 9)));
        assert_refused_then_undone(
            under_test.name,
            store.as_mut(),
            (&block, &one_too_many),
            outpoint(9, 9),
            &spent_coins,
        );
    }
}

/// The set holds what the last block created: another amount, height or script is of another block.
#[test]
fn breaking_an_undo_of_a_block_that_created_other_coins_is_refused() {
    let other_coins = [
        coin(11, 4_001),
        coin(12, 4_000),
        Coin {
            is_coinbase: true,
            ..coin(11, 4_000)
        },
        Coin {
            script_pubkey: vec![0x52].into(),
            ..coin(11, 4_000)
        },
    ];
    for other_coin in other_coins {
        for mut under_test in every_store() {
            let store = &mut under_test.store;
            store.apply_block(&funding_block()).unwrap();
            let spent_coins = store.apply_block(&spending_block()).unwrap();
            let other_block = one_transaction_block(
                vec![outpoint(1, 0)],
                vec![creation(outpoint(2, 0), other_coin.clone())],
            );
            assert_refused_then_undone(
                under_test.name,
                store.as_mut(),
                (&other_block, &spent_coins),
                outpoint(2, 0),
                &spent_coins,
            );
        }
    }
}

/// A coin that no set holds cannot have been spent.
#[test]
fn breaking_an_undo_with_a_coin_nobody_can_hold_is_refused() {
    let impossible_coins = [
        coin(10, MAX_MONEY_SATS + 1),
        Coin {
            script_pubkey: vec![0x6a].into(),
            ..coin(10, 5_000)
        },
    ];
    for impossible_coin in impossible_coins {
        for mut under_test in every_store() {
            let store = &mut under_test.store;
            store.apply_block(&funding_block()).unwrap();
            let block = spending_block();
            let spent_coins = store.apply_block(&block).unwrap();
            let mut wrong_coins = spent_coins.clone();
            wrong_coins.spent[0].1 = impossible_coin.clone();
            assert_refused_then_undone(
                under_test.name,
                store.as_mut(),
                (&block, &wrong_coins),
                outpoint(1, 0),
                &spent_coins,
            );
        }
    }
}

/// An output replaced twice in one block: each creation gives back the coin it replaced, not the
/// last one of the list.
#[test]
fn inverse_an_output_replaced_twice_in_a_block_comes_back_as_it_was() {
    let replacing = |amount_sats| CoinCreation {
        outpoint: outpoint(1, 1),
        coin: coin(91_842, amount_sats),
        rule: CreationRule::MayReplaceExisting,
    };
    for mut under_test in every_store() {
        let name = under_test.name;
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        let block = one_transaction_block(Vec::new(), vec![replacing(1), replacing(2)]);
        let spent_coins = store.apply_block(&block).unwrap();
        let replaced = [
            (outpoint(1, 1), coin(10, 7_000)),
            (outpoint(1, 1), coin(91_842, 1)),
        ];
        assert_eq!(spent_coins.replaced, replaced, "{name}");

        store.undo_block(&block, &spent_coins).unwrap();
        let restored = store.coin(&outpoint(1, 1)).unwrap();
        assert_eq!(restored, Some(coin(10, 7_000)), "{name}");
        assert_eq!(store.coin_count(), 2, "{name}");
    }
}

/// An output put, taken and put again, in every order that a block allows, whether or not it was there before: undone,
/// each of them leaves the set that it found. The coins alone do not say which creation replaced one.
#[test]
fn inverse_an_output_put_and_taken_many_times_in_a_block_comes_back_as_it_was() {
    /// What a block does to one output, one transaction for each.
    #[derive(Clone, Copy)]
    enum Step {
        Take,
        Put,
        Replace,
    }
    const STEPS: [Step; 3] = [Step::Take, Step::Put, Step::Replace];
    const STEP_COUNT: u32 = 4;
    let contested = outpoint(1, 1);
    let transaction_of = |(place, step): (u64, Step)| {
        let rule = match step {
            Step::Take => {
                return TransactionChanges {
                    spent: vec![contested],
                    created: Vec::new(),
                };
            }
            Step::Put => CreationRule::MustBeNew,
            Step::Replace => CreationRule::MayReplaceExisting,
        };
        TransactionChanges {
            spent: Vec::new(),
            created: vec![CoinCreation {
                outpoint: contested,
                coin: coin(91_842, place + 1),
                rule,
            }],
        }
    };
    let block_of = |number: usize| {
        let steps = (0..STEP_COUNT).map(|digit| STEPS[number / 3_usize.pow(digit) % 3]);
        BlockChanges {
            transactions: (0..).zip(steps).map(transaction_of).collect(),
        }
    };
    for mut under_test in every_store() {
        let name = under_test.name;
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        let mut undone_count = 0;
        for is_there_before in [true, false] {
            let before = store.coin(&contested).unwrap();
            assert_eq!(before.is_some(), is_there_before, "{name}");
            for number in 0..3_usize.pow(STEP_COUNT) {
                let block = block_of(number);
                let Ok(spent_coins) = store.apply_block(&block) else {
                    continue;
                };
                store.undo_block(&block, &spent_coins).unwrap();
                assert_eq!(store.coin(&contested).unwrap(), before, "{name}: {number}");
                undone_count += 1;
            }
            if is_there_before {
                store
                    .apply_block(&one_transaction_block(vec![contested], Vec::new()))
                    .unwrap();
            }
        }
        assert!(undone_count > 30, "{name}: {undone_count} blocks undone");
    }
}

/// The undo record of a block does not say what its creations replaced: the undo goes on without,
/// and the coins replaced stay lost.
#[test]
fn neutral_an_undo_without_the_replaced_coins_is_accepted() {
    for mut under_test in every_store() {
        let name = under_test.name;
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        let block = one_transaction_block(
            Vec::new(),
            vec![CoinCreation {
                rule: CreationRule::MayReplaceExisting,
                ..creation(outpoint(1, 1), coin(91_842, 50))
            }],
        );
        store.apply_block(&block).unwrap();
        store.undo_block(&block, &SpentCoins::default()).unwrap();
        assert_eq!(store.coin(&outpoint(1, 1)).unwrap(), None, "{name}");
        assert_eq!(store.coin_count(), 1, "{name}");
    }
}

/// The set answers the same to an output spent twice in a block and to one that never was. The block tells which
/// it is.
#[test]
fn breaking_an_output_spent_twice_in_a_block_is_told_from_one_that_never_was() {
    let taken = outpoint(1, 0);
    let spending = |spent: Vec<OutPoint>| TransactionChanges {
        spent,
        created: Vec::new(),
    };
    let twice_at_once = BlockChanges {
        transactions: vec![spending(vec![taken, outpoint(1, 1), taken])],
    };
    let by_two_transactions = BlockChanges {
        transactions: vec![spending(vec![taken]), spending(vec![taken])],
    };
    let never_there = BlockChanges {
        transactions: vec![spending(vec![taken]), spending(vec![outpoint(9, 0)])],
    };
    for (block, missing, transaction_position, is_twice) in [
        (twice_at_once, taken, 0, true),
        (by_two_transactions, taken, 1, true),
        (never_there, outpoint(9, 0), 1, false),
    ] {
        for mut under_test in every_store() {
            let name = under_test.name;
            let store = &mut under_test.store;
            store.apply_block(&funding_block()).unwrap();
            let refused = ApplyError::MissingCoin {
                outpoint: missing,
                transaction_position,
            };
            assert_eq!(store.apply_block(&block), Err(refused), "{name}");
            assert_eq!(store.coin_count(), 2, "{name}");
        }
        assert_eq!(block.spends_twice(&missing), is_twice);
    }
}

/// Spent, made again, then spent again: each time, it was there.
#[test]
fn neutral_an_output_made_again_between_two_spends_is_not_spent_twice() {
    let taken = outpoint(1, 0);
    let and_back = TransactionChanges {
        spent: vec![taken],
        created: vec![creation(taken, coin(11, 5_000))],
    };
    let block = BlockChanges {
        transactions: vec![and_back.clone(), and_back],
    };
    assert!(!block.spends_twice(&taken));
    for mut under_test in every_store() {
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        store.apply_block(&block).unwrap();
        assert_eq!(store.coin_count(), 2, "{}", under_test.name);
    }
}
