// Copyright 2026 Mounir R'Quiba
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a block spends and creates, read from its bytes.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "a failure is the test failure, with its location"
)]

use bitcoin2050_primitives::{
    Block, BlockHash, BlockHeader, BlockView, Hash256, MerkleRoot, SerializedAmount, Transaction,
    TransactionEncoding, TransactionInput, TransactionOutput, Witness,
};
use bitcoin2050_utxo_store::{
    BlockChanges, BlockTag, Coin, CreationRule, NegativeAmount, OutPoint, ReferenceStore, UtxoStore,
};

const HEIGHT: u32 = 170;
/// `OP_TRUE`, that anybody spends, and `OP_RETURN`, that nobody can.
const OP_TRUE: u8 = 0x51;
const OP_RETURN: u8 = 0x6a;

fn transaction(spent: bitcoin2050_primitives::OutPoint, outputs: &[(i64, u8)]) -> Transaction {
    let outputs = outputs
        .iter()
        .map(|(amount_sats, opcode)| TransactionOutput {
            value: SerializedAmount(*amount_sats),
            script_pubkey: vec![*opcode].into(),
        });
    Transaction {
        version: 2,
        inputs: vec![TransactionInput {
            previous_output: spent,
            script_sig: vec![0x01, 0x02],
            sequence: u32::MAX,
            witness: Witness::default(),
        }],
        outputs: outputs.collect(),
        lock_time: 0,
    }
}

/// A coinbase, and a transaction that spends its first output.
fn block_of_two(second_outputs: &[(i64, u8)]) -> Block {
    let coinbase = transaction(
        bitcoin2050_primitives::OutPoint::NULL,
        &[(5_000, OP_TRUE), (0, OP_RETURN)],
    );
    let first_output = bitcoin2050_primitives::OutPoint {
        txid: coinbase.txid(),
        output_index: 0,
    };
    Block {
        header: BlockHeader {
            version: 1,
            previous_block_hash: BlockHash::default(),
            merkle_root: MerkleRoot::default(),
            time: 0,
            bits: 0,
            nonce: 0,
        },
        transactions: vec![coinbase, transaction(first_output, second_outputs)],
    }
}

fn changes_of(block: &Block, rule: CreationRule) -> Result<BlockChanges, NegativeAmount> {
    let bytes = block.encode(TransactionEncoding::WithWitness);
    BlockChanges::of_block(&BlockView::decode_exact(&bytes).unwrap(), HEIGHT, rule)
}

fn first_output_of(transaction: &Transaction) -> OutPoint {
    OutPoint {
        txid: *transaction.txid().as_hash().as_bytes(),
        output_index: 0,
    }
}

#[test]
fn passing_a_block_gives_the_coins_it_spends_and_creates() {
    let block = block_of_two(&[(3_000, OP_TRUE), (1_500, OP_TRUE)]);

    let changes = changes_of(&block, CreationRule::MustBeNew).unwrap();

    let mut store = ReferenceStore::new();
    store.apply_block(&changes).unwrap();
    let expected = Coin {
        height: HEIGHT,
        is_coinbase: false,
        amount_sats: 3_000,
        script_pubkey: vec![OP_TRUE].into(),
    };
    let first_output = first_output_of(&block.transactions[1]);
    assert_eq!(store.coin(&first_output), Ok(Some(expected)));
    assert_eq!(
        store.coin(&first_output_of(&block.transactions[0])),
        Ok(None)
    );
}

/// The input of a coinbase names no coin, and what nobody can spend takes no room in the store.
#[test]
fn neutral_a_coinbase_spends_nothing_and_its_commitment_is_no_coin() {
    let block = block_of_two(&[(3_000, OP_TRUE)]);

    let changes = changes_of(&block, CreationRule::MustBeNew).unwrap();

    assert_eq!(changes.transactions[0].spent, []);
    assert_eq!(changes.transactions[0].created.len(), 2);
    let mut store = ReferenceStore::new();
    store.apply_block(&changes).unwrap();
    assert_eq!(store.coin_count(), 1);
}

#[test]
fn inverse_the_block_undone_leaves_nothing() {
    let block = block_of_two(&[(3_000, OP_TRUE)]);
    let changes = changes_of(&block, CreationRule::MustBeNew).unwrap();
    let mut store = ReferenceStore::new();

    let spent = store.apply_block(&changes).unwrap();
    store.undo_block(&changes, &spent).unwrap();

    assert_eq!(store.coin_count(), 0);
}

#[test]
fn breaking_an_amount_below_zero_is_refused_with_its_output() {
    let block = block_of_two(&[(3_000, OP_TRUE), (-1, OP_TRUE)]);
    let txid = block.transactions[1].txid();

    let refused = changes_of(&block, CreationRule::MustBeNew).unwrap_err();

    assert_eq!(refused.amount_sats, -1);
    assert_eq!(
        refused.to_string(),
        format!("output 1 of transaction {txid} is of -1 satoshis")
    );
}

/// Two blocks of the main network repeat the coinbase of another, and nothing else.
#[test]
fn derived_the_rule_given_is_that_of_the_coinbase_alone() {
    let block = block_of_two(&[(3_000, OP_TRUE)]);

    let changes = changes_of(&block, CreationRule::MayReplaceExisting).unwrap();

    let rule_of = |position: usize| changes.transactions[position].created[0].rule;
    assert_eq!(rule_of(0), CreationRule::MayReplaceExisting);
    assert_eq!(rule_of(1), CreationRule::MustBeNew);
}

#[test]
fn derived_a_tag_holds_the_hash_as_blocks_write_it() {
    let block_hash = BlockHash::from_hash(Hash256::from_bytes([3; 32]));

    let tag = BlockTag::of_block(HEIGHT, &block_hash);

    assert_eq!(tag.height, HEIGHT);
    assert_eq!(tag.block_hash, [3; 32]);
}

/// Its hash is written as block explorers do, the last byte first.
#[test]
fn derived_a_tag_is_shown_with_its_height_and_its_hash() {
    let mut block_hash = [0; 32];
    block_hash[31] = 0xab;
    let tag = BlockTag {
        height: 840_000,
        block_hash,
    };

    let zeros = "00".repeat(31);
    assert_eq!(tag.to_string(), format!("block 840000 (ab{zeros})"));
}
