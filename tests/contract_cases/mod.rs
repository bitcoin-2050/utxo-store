// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What every [`UtxoStore`] promises, checked on each store that `every_store` gives: the file
//! that includes this one says which.

mod callers_mistakes;

use bitcoin2050_primitives::constants::MAX_SCRIPT_SIZE_BYTES;
use bitcoin2050_utxo_store::{
    ApplyError, BlockChanges, BlockTag, Coin, CoinCreation, CreationRule, OutPoint,
    TransactionChanges, UtxoStore,
};

use super::every_store;

/// A store, its name in the messages, and what must live as long as it: its directory.
pub(crate) struct StoreUnderTest {
    pub(crate) name: &'static str,
    pub(crate) store: Box<dyn UtxoStore>,
    pub(crate) _kept: Option<Box<dyn std::any::Any>>,
}

fn outpoint(transaction_number: u8, output_index: u32) -> OutPoint {
    OutPoint {
        txid: [transaction_number; 32],
        output_index,
    }
}

fn coin(height: u32, amount_sats: u64) -> Coin {
    Coin {
        height,
        is_coinbase: false,
        amount_sats,
        script_pubkey: vec![0x51].into(),
    }
}

fn creation(outpoint: OutPoint, coin: Coin) -> CoinCreation {
    CoinCreation {
        outpoint,
        coin,
        rule: CreationRule::MustBeNew,
    }
}

/// A block of one transaction that spends `spent` and creates `created`.
fn one_transaction_block(spent: Vec<OutPoint>, created: Vec<CoinCreation>) -> BlockChanges {
    BlockChanges {
        transactions: vec![TransactionChanges { spent, created }],
    }
}

/// Two coins `(1, 0)` and `(1, 1)` at height 10.
fn funding_block() -> BlockChanges {
    one_transaction_block(
        Vec::new(),
        vec![
            creation(outpoint(1, 0), coin(10, 5_000)),
            creation(outpoint(1, 1), coin(10, 7_000)),
        ],
    )
}

#[test]
fn passing_created_coin_is_found_until_it_is_spent() {
    for mut under_test in every_store() {
        let name = under_test.name;
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        assert_eq!(
            store.coin(&outpoint(1, 0)).unwrap(),
            Some(coin(10, 5_000)),
            "{name}"
        );
        let spending = one_transaction_block(vec![outpoint(1, 0)], Vec::new());
        store.apply_block(&spending).unwrap();
        assert_eq!(store.coin(&outpoint(1, 0)).unwrap(), None, "{name}");
        assert_eq!(
            store.coin(&outpoint(1, 1)).unwrap(),
            Some(coin(10, 7_000)),
            "{name}"
        );
    }
}

#[test]
fn breaking_spending_a_missing_coin_is_refused_and_changes_nothing() {
    for mut under_test in every_store() {
        let name = under_test.name;
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        let block = BlockChanges {
            transactions: vec![
                TransactionChanges {
                    spent: vec![outpoint(1, 0)],
                    created: vec![creation(outpoint(2, 0), coin(11, 4_000))],
                },
                TransactionChanges {
                    spent: vec![outpoint(9, 0)],
                    created: Vec::new(),
                },
            ],
        };
        let expected = ApplyError::MissingCoin {
            outpoint: outpoint(9, 0),
            transaction_position: 1,
        };
        assert_eq!(store.apply_block(&block), Err(expected), "{name}");
        assert_eq!(
            store.coin(&outpoint(1, 0)).unwrap(),
            Some(coin(10, 5_000)),
            "{name}"
        );
        assert_eq!(store.coin(&outpoint(2, 0)).unwrap(), None, "{name}");
        assert_eq!(store.coin_count(), 2, "{name}");
    }
}

#[test]
fn breaking_creating_an_unspent_outpoint_again_is_refused() {
    for mut under_test in every_store() {
        let name = under_test.name;
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        let block = one_transaction_block(Vec::new(), vec![creation(outpoint(1, 1), coin(12, 1))]);
        let expected = ApplyError::DuplicateCoin {
            outpoint: outpoint(1, 1),
            transaction_position: 0,
        };
        assert_eq!(store.apply_block(&block), Err(expected), "{name}");
        assert_eq!(
            store.coin(&outpoint(1, 1)).unwrap(),
            Some(coin(10, 7_000)),
            "{name}"
        );
    }
}

/// An output created by an earlier transaction of the block can be spent by a later one.
#[test]
fn neutral_output_created_and_spent_in_the_same_block_leaves_no_trace() {
    for mut under_test in every_store() {
        let name = under_test.name;
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        let block = BlockChanges {
            transactions: vec![
                TransactionChanges {
                    spent: vec![outpoint(1, 0)],
                    created: vec![creation(outpoint(2, 0), coin(11, 4_000))],
                },
                TransactionChanges {
                    spent: vec![outpoint(2, 0)],
                    created: vec![creation(outpoint(3, 0), coin(11, 3_000))],
                },
            ],
        };
        store.apply_block(&block).unwrap();
        assert_eq!(store.coin(&outpoint(2, 0)).unwrap(), None, "{name}");
        assert_eq!(
            store.coin(&outpoint(3, 0)).unwrap(),
            Some(coin(11, 3_000)),
            "{name}"
        );
        assert_eq!(store.coin_count(), 2, "{name}");
    }
}

/// The two exceptions to BIP30 (heights 91,842 and 91,880 of mainnet) replaced unspent coinbase
/// outputs: undoing them must bring the replaced coin back.
#[test]
fn inverse_undo_restores_the_set_even_after_a_replacement() {
    for mut under_test in every_store() {
        let name = under_test.name;
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        let replacing = CoinCreation {
            outpoint: outpoint(1, 1),
            coin: coin(91_880, 50),
            rule: CreationRule::MayReplaceExisting,
        };
        let block = BlockChanges {
            transactions: vec![
                TransactionChanges {
                    spent: Vec::new(),
                    created: vec![replacing],
                },
                TransactionChanges {
                    spent: vec![outpoint(1, 0)],
                    created: vec![creation(outpoint(4, 0), coin(91_880, 4_999))],
                },
            ],
        };
        let spent_coins = store.apply_block(&block).unwrap();
        assert_eq!(
            store.coin(&outpoint(1, 1)).unwrap(),
            Some(coin(91_880, 50)),
            "{name}"
        );
        store.undo_block(&block, &spent_coins).unwrap();
        assert_eq!(
            store.coin(&outpoint(1, 0)).unwrap(),
            Some(coin(10, 5_000)),
            "{name}"
        );
        assert_eq!(
            store.coin(&outpoint(1, 1)).unwrap(),
            Some(coin(10, 7_000)),
            "{name}"
        );
        assert_eq!(store.coin(&outpoint(4, 0)).unwrap(), None, "{name}");
        assert_eq!(store.coin_count(), 2, "{name}");
    }
}

/// Undo with coins that do not match what the block spent is refused, and the set
/// stays as the block left it.
#[test]
fn breaking_undo_with_foreign_spent_coins_is_refused_and_changes_nothing() {
    for mut under_test in every_store() {
        let name = under_test.name;
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        let block = one_transaction_block(
            vec![outpoint(1, 0)],
            vec![creation(outpoint(5, 0), coin(11, 1_000))],
        );
        let mut spent_coins = store.apply_block(&block).unwrap();
        spent_coins.spent[0].0 = outpoint(7, 7);
        let expected = ApplyError::UndoMismatch {
            outpoint: outpoint(1, 0),
        };
        assert_eq!(
            store.undo_block(&block, &spent_coins),
            Err(expected),
            "{name}"
        );
        assert_eq!(
            store.coin(&outpoint(5, 0)).unwrap(),
            Some(coin(11, 1_000)),
            "{name}"
        );
        assert_eq!(store.coin(&outpoint(1, 0)).unwrap(), None, "{name}");
    }
}

/// The count follows the arithmetic of the blocks: created minus spent.
#[test]
fn derived_coin_count_is_created_minus_spent() {
    for mut under_test in every_store() {
        let name = under_test.name;
        let store = &mut under_test.store;
        let mut expected_count = 0_usize;
        for transaction_number in 1..=20_u8 {
            let mut spent = Vec::new();
            if transaction_number > 1 {
                spent.push(outpoint(transaction_number - 1, 0));
                expected_count -= 1;
            }
            let created = vec![
                creation(
                    outpoint(transaction_number, 0),
                    coin(u32::from(transaction_number), 9),
                ),
                creation(
                    outpoint(transaction_number, 1),
                    coin(u32::from(transaction_number), 8),
                ),
            ];
            expected_count += created.len();
            store
                .apply_block(&one_transaction_block(spent, created))
                .unwrap();
            assert_eq!(store.coin_count(), expected_count, "{name}");
        }
    }
}

/// Outputs that can never be spent never enter the set, and undoing their block finds nothing
/// missing.
#[test]
fn neutral_unspendable_outputs_never_enter_the_set() {
    for mut under_test in every_store() {
        let op_return = Coin {
            script_pubkey: vec![0x6a, 0x01, 0x02].into(),
            ..coin(10, 0)
        };
        let oversized = Coin {
            script_pubkey: vec![0x51; MAX_SCRIPT_SIZE_BYTES + 1].into(),
            ..coin(10, 1)
        };
        let changes = one_transaction_block(
            Vec::new(),
            vec![
                creation(outpoint(9, 0), op_return),
                creation(outpoint(9, 1), oversized),
                creation(outpoint(9, 2), coin(10, 5)),
            ],
        );
        let name = under_test.name;
        let store = &mut under_test.store;
        let spent = store.apply_block(&changes).unwrap();
        assert_eq!(store.coin_count(), 1, "{name}");
        assert_eq!(store.coin(&outpoint(9, 0)).unwrap(), None, "{name}");
        assert_eq!(store.coin(&outpoint(9, 1)).unwrap(), None, "{name}");
        assert_eq!(
            store.coin(&outpoint(9, 2)).unwrap(),
            Some(coin(10, 5)),
            "{name}"
        );
        store.undo_block(&changes, &spent).unwrap();
        assert_eq!(store.coin_count(), 0, "{name}");
    }
}

/// Undoing puts back the coins a block spent, and refuses when one is already there: the set
/// would hold it twice, and a double spend would pass.
#[test]
fn breaking_undo_restoring_a_coin_already_present_is_refused() {
    for mut under_test in every_store() {
        let name = under_test.name;
        let store = &mut under_test.store;
        store.apply_block(&funding_block()).unwrap();
        let spender = one_transaction_block(vec![outpoint(1, 0)], Vec::new());
        let spent = store.apply_block(&spender).unwrap();
        store.undo_block(&spender, &spent).unwrap();
        assert_eq!(
            store.undo_block(&spender, &spent),
            Err(ApplyError::UndoMismatch {
                outpoint: outpoint(1, 0)
            }),
            "{name}"
        );
        assert_eq!(store.coin_count(), 2, "{name}");
        store.apply_block(&spender).unwrap();
        assert_eq!(
            store.apply_block(&spender),
            Err(ApplyError::MissingCoin {
                outpoint: outpoint(1, 0),
                transaction_position: 0
            }),
            "{name}"
        );
    }
}

/// A caller who names its blocks gets the coins spent and the set as one who does not, there and back.
#[test]
fn inverse_a_block_applied_with_its_name_is_undone_with_it() {
    let [funding, spending] = [10, 11].map(|height| BlockTag {
        height,
        block_hash: [0; 32],
    });
    for mut under_test in every_store() {
        let name = under_test.name;
        let store = &mut under_test.store;
        store.apply_tagged_block(&funding_block(), funding).unwrap();
        let spender = one_transaction_block(vec![outpoint(1, 0)], Vec::new());

        let spent = store.apply_tagged_block(&spender, spending).unwrap();

        assert_eq!(spent.spent, [(outpoint(1, 0), coin(10, 5_000))], "{name}");
        assert_eq!(store.coin(&outpoint(1, 0)), Ok(None), "{name}");
        store
            .undo_tagged_block(&spender, &spent, spending, funding)
            .unwrap();
        assert_eq!(
            store.coin(&outpoint(1, 0)),
            Ok(Some(coin(10, 5_000))),
            "{name}"
        );
    }
}
