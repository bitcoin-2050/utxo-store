# bitcoin2050-utxo-store

[![tests](https://github.com/bitcoin-2050/utxo-store/actions/workflows/tests.yml/badge.svg?branch=main)](https://github.com/bitcoin-2050/utxo-store/actions/workflows/tests.yml) [![crates.io](https://img.shields.io/crates/v/bitcoin2050-utxo-store)](https://crates.io/crates/bitcoin2050-utxo-store) [![docs.rs](https://img.shields.io/docsrs/bitcoin2050-utxo-store)](https://docs.rs/bitcoin2050-utxo-store) [![license](https://img.shields.io/badge/license-AGPL--3.0--or--later-blue)](https://github.com/bitcoin-2050/utxo-store/blob/main/LICENSE)

![bitcoin2050-utxo-store keeps the 160 million unspent coins of Bitcoin on your disk, follows the chain block after block, and says whether a coin is still there.](https://bitcoin2050.org/pictures/utxo-store/cover.svg)

To know whether a Bitcoin payment is possible, you need the coins nobody has spent yet: about 160 million of them. This crate keeps them on your disk, finds any of them, and follows the chain block after block.

```sh
cargo add bitcoin2050-utxo-store bitcoin2050-primitives
```

License: GNU AGPL, version 3 or later. Whoever gets your program, or uses it over a network, must be offered its whole source under the same license ([License](#license)).

Paste this in `src/main.rs`, then `cargo run --release`:

```rust,no_run
use bitcoin2050_primitives::{BlockView, hex};
use bitcoin2050_utxo_store::{BlockChanges, BlockTag, CreationRule, PageStore};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The folder `coins`. The first time, it is made, and no coin is in it: it stands after block 0.
    let first = "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f".parse()?;
    let start = BlockTag::of_block(0, &first);
    let (mut store, _) = PageStore::open_or_create("coins".as_ref(), start, Default::default())?;
    println!("after block {}: {} coin", store.last_commit().tag.height, store.coin_count());

    if store.coin_count() == 0 {
        // Block 1, as `getblock <hash> 0` gives it.
        let bytes = hex::decode(
            "010000006fe28c0ab6f1b372c1a6a246ae63f74f931e8365e15a089c68d6190000000000982051fd1e4ba744\
             bbbe680e1fee14677ba1a3c3540bf7b1cdb606e857233e0e61bc6649ffff001d01e3629901010000000100000\
             00000000000000000000000000000000000000000000000000000000000ffffffff0704ffff001d0104ffffff\
             ff0100f2052a0100000043410496b538e853519c726a2c91e61ec11600ae1390813a627c66fb8be7947be63c5\
             2da7589379515d4e0a604f8141781e62294721166bf621e73a82cbf2342c858eeac00000000",
        )?;
        let block = BlockView::decode_exact(&bytes)?;
        let changes = BlockChanges::of_block(&block, 1, CreationRule::MustBeNew)?;
        store.apply_block_at(&changes, BlockTag::of_block(1, &block.block_hash()))?;
        store.flush()?; // on the disk for good
    }
    Ok(())
}
```

```text
after block 0: 0 coin
```

Run it again. The coin of block 1 is there:

```text
after block 1: 1 coin
```

Use it when you write a node, a wallet server, an explorer or a tool that needs the balance of the whole network at a given block. It serves as well for anything that must be used once and never twice: gift cards, tickets, invitations, messages that must not count twice.

| You want to | Look at |
| --- | --- |
| follow the chain, block after block | [the chain](#follow-the-chain) |
| go back when the chain takes another way | [undo a block](#apply-a-block-and-undo-it) |
| know whether a coin is still there | [one coin](#is-this-coin-still-there), or [many at once](#look-many-coins-up) |
| keep gift cards, tickets or anything used once | [the same words for your things](#something-else-than-coins) |
| know what a power cut may take back | [what a crash can cost](#what-a-crash-can-cost) |
| add up the coins of an address, or all of them | [a balance](#the-balance-of-an-address), [every coin](#go-through-every-coin), [those that start alike](#all-that-starts-alike) |
| fill it from a table that you have | [a load](#start-from-a-table-that-you-have) |
| read an archive where nothing may be written | [a folder to read](#read-a-folder-where-nothing-may-be-written) |
| use less memory, or several threads | [the memory](#use-less-memory), [the threads](#use-it-from-several-threads), [the next blocks read ahead](#read-the-next-blocks-ahead) |
| compare it with RocksDB, LMDB, redb and fjall | [its speed](#speed) |

**Want a whole program?** The [cookbook](https://bitcoin2050.org/cookbook/utxo-store/) has whole programs made with this crate, to run as they are and to take in your project: [recipes](#recipes).

## Speed

| | **This crate** | RocksDB | LMDB | redb | fjall |
| --- | ---: | ---: | ---: | ---: | ---: |
| Apply a block of 6,000 inputs, without waiting for the disk | **3.1 ms** | 7.0 ms | 27 ms | 93.2 ms | 11.3 ms |
| Find 1,000 coins on the disk, 1 thread | **104 ms** | 116 ms | 122 ms | 169 ms | 115 ms |
| Find 1,000 coins on the disk, 16 threads | **7.6 ms** | 10.7 ms | 17.3 ms | 16.9 ms | 11.4 ms |
| Find 1,000 coins in memory, 1 thread | **230 µs** | 940 µs | 660 µs | 510 µs | 1.2 ms |
| Find 1,000 coins in memory, 16 threads | **90 µs** | 290 µs | 180 µs | 250 µs | 570 µs |
| The same, each store as it comes, 1 thread | **260 µs** | 1.6 ms | 680 µs | 500 µs | 73.5 ms |
| The same, each store as it comes, 16 threads | **110 µs** | 640 µs | 170 µs | 250 µs | 39.4 ms |
| Load 20 million coins, given in batches | **1.4 s** | 1.6 s | 2.8 s | 17.7 s | 4.3 s |
| Size on disk | **1.2 GB** | 1.8 GB | 3.7 GB | 4.6 GB | 1.8 GB |
| Most memory taken | **750 MB** | 755 MB | 4.0 GB | 2.1 GB | 813 MB |

Each store holds the same 20 million coins, applies the same 300 blocks and gives back the coins that each block spends: the program stops if one of them answers otherwise. RocksDB receives its coins in tables already sorted, made from batches of a million (`SstFileWriter`, then `ingest_external_file`). On ARM the two loads take the same time, to two tenths of a second from one pass to the next; a program whose threads write these tables as the rows come loads RocksDB sooner than this crate. All load the coins and read a block with 16 threads, and none syncs the disk at each block. "On the disk": the system has forgotten the files just before. "In memory": a set of one million coins, read once already, with a cache of 512 MiB for each store that has one. "As it comes": the same set, with the cache each store takes when it is not told, which costs 137 MB of memory here, 70 for RocksDB, 104 for LMDB, the file it maps included, 132 for redb and 136 for fjall. The most memory is what the process took while it loaded the coins and applied the blocks. All the cores of a 64-bit ARM processor, RocksDB (`rocksdb`) 0.25.0, LMDB (`heed`) 0.23.1, `redb` 5.0.1, `fjall` 3.1.13. Measure it again: `cd comparison && cargo run --release -- <empty directory>`. Built with `lto = "fat"` and `codegen-units = 1`: put both in the `[profile.release]` of your program to get these times.

<!-- x86-64 -->
The same on an x86-64 processor:

| | **This crate** | RocksDB | LMDB | redb | fjall |
| --- | ---: | ---: | ---: | ---: | ---: |
| Apply a block of 6,000 inputs, without waiting for the disk | **8.5 ms** | 21.8 ms | 46.5 ms | 101 ms | 21.7 ms |
| Find 1,000 coins on the disk, 1 thread | **107 ms** | 157 ms | 366 ms | 152 ms | 150 ms |
| Find 1,000 coins on the disk, 16 threads | 26.7 ms | 27.9 ms | 25.5 ms | 38.1 ms | 28.4 ms |
| Find 1,000 coins in memory, 1 thread | **620 µs** | 2.4 ms | 780 µs | 1.2 ms | 2.3 ms |
| Find 1,000 coins in memory, 16 threads | **240 µs** | 910 µs | 490 µs | 690 µs | 960 µs |
| The same, each store as it comes, 1 thread | **710 µs** | 3.7 ms | 760 µs | 1.1 ms | 106 ms |
| The same, each store as it comes, 16 threads | **280 µs** | 1.6 ms | 470 µs | 690 µs | 27.5 ms |
| Load 20 million coins, given in batches | **2.1 s** | 3.0 s | 6.3 s | 19.4 s | 7.0 s |
| Size on disk | **1.2 GB** | 1.9 GB | 3.3 GB | 4.6 GB | 1.8 GB |
| Most memory taken | **435 MB** | 488 MB | 3.4 GB | 965 MB | 719 MB |

On the disk with 16 threads, the disk of that server decides: it gives only so many reads a second, and four of the five take them all.

<!-- end of x86-64 -->

This crate is made for a set larger than your memory, that changes at each block. In memory it keeps the coins of the last 1,000 blocks, the young ones, which are spent first, about 500 bytes each: see [below](#use-less-memory) if you make many. It keeps up to 64 MiB of pages too. `PageStoreOptions::page_cache_bytes` changes that: give it more if you look the same coins up again and again, or 0 to save the memory. Without a cache, each page asked is a call to the system, about a microsecond even when the system holds it in memory, where LMDB reads its mapped file without one.

## Follow the chain

This applies the blocks one after the other. Give it the blocks from block 1 on: each time it starts, it passes over those that it has already:

```rust,no_run
use std::error::Error;
use std::path::Path;

use bitcoin2050_primitives::BlockView;
use bitcoin2050_utxo_store::{BlockChanges, BlockTag, CreationRule, PageStore, PageStoreOptions};

/// Follows the main network. `blocks` gives each block with its height, from block 1 on, in raw bytes.
fn follow(blocks: impl Iterator<Item = (u32, Vec<u8>)>) -> Result<(), Box<dyn Error>> {
    // The coin of block 0 can never be spent: the store starts empty, after it.
    let first = "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f".parse()?;
    let start = BlockTag::of_block(0, &first);
    let options = PageStoreOptions::default();
    let (mut store, _) = PageStore::open_or_create(Path::new("coins"), start, options)?;

    let last_height = store.last_commit().tag.height;
    println!("starting again after block {last_height}");
    for (height, bytes) in blocks.skip_while(|(height, _)| *height <= last_height) {
        let block = BlockView::decode_exact(&bytes)?;
        let coinbase_rule = match height {
            91_842 | 91_880 => CreationRule::MayReplaceExisting, // two old blocks repeat a coinbase
            _ => CreationRule::MustBeNew,
        };
        let changes = BlockChanges::of_block(&block, height, coinbase_rule)?;
        store.apply_block_at(&changes, BlockTag::of_block(height, &block.block_hash()))?;
        if height % 100 == 0 {
            store.flush()?; // on the disk for good
        }
    }
    store.flush()?;
    println!("{} coins", store.coin_count());
    Ok(())
}
```

Stop it at any moment, a power cut included: it goes on after one of its last blocks. The blocks of a node come, in order, from [`bitcoin2050-block-files`](https://github.com/bitcoin-2050/block-files); the program with both, which also goes back when the chain takes another way, is in the [cookbook](https://bitcoin2050.org/cookbook/utxo-store/).

Coins are found by the transaction and the output that made them. For those of an address, see [its balance](#the-balance-of-an-address).

## Is this coin still there?

This looks for the coin of block 1 in the folder that the first program of this page made. A transaction identifier is shown in one order and written in blocks in the other: `parse` turns it round.

```rust,no_run
use bitcoin2050_primitives::Txid;
use bitcoin2050_utxo_store::{OutPoint, PageStore};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (store, _) = PageStore::open("coins".as_ref(), Default::default())?;

    // As an explorer shows it.
    let txid: Txid = "0e3e2357e806b6cdb1f70b54c3a3a17b6714ee1f0e68bebb44a74b1efd512098".parse()?;
    let outpoint = OutPoint::from(bitcoin2050_primitives::OutPoint { txid, output_index: 0 });
    match store.coin(&outpoint)? {
        Some(coin) => println!("{} satoshis, since block {}", coin.amount_sats, coin.height),
        None => println!("spent, or never there"),
    }
    Ok(())
}
```

```text
5000000000 satoshis, since block 1
```

## Apply a block, and undo it

![A block is applied whole or not at all, and the last one can be undone.](https://bitcoin2050.org/pictures/utxo-store/undo.svg)

A block is applied whole, or not at all. When the chain takes another way, undo its last blocks, the last one first:

```rust
use bitcoin2050_utxo_store::{
    BlockChanges, BlockTag, Coin, CoinCreation, CreationRule, OutPoint, PageStore,
    TransactionChanges,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let folder = "undo-example".as_ref();
    PageStore::remove(folder)?; // from nothing each time
    let start = BlockTag { height: 0, block_hash: [0; 32] };
    let (mut store, _) = PageStore::open_or_create(folder, start, Default::default())?;
    let before = store.last_commit().tag;
    let height = before.height + 1;

    // What `BlockChanges::of_block` reads from a block, written by hand.
    let outpoint = OutPoint { txid: [7; 32], output_index: 0 };
    let coin = Coin {
        height,
        is_coinbase: true,
        amount_sats: 5_000_000_000,
        script_pubkey: vec![0x51].into(),
    };
    let created = CoinCreation { outpoint, coin, rule: CreationRule::MustBeNew };
    let block = BlockChanges {
        transactions: vec![TransactionChanges { spent: vec![], created: vec![created] }],
    };

    let tag = BlockTag { height, block_hash: [1; 32] };
    let undo = store.apply_block_at(&block, tag)?;
    println!("applied: {:?}", store.coin(&outpoint)?.map(|coin| coin.amount_sats));

    store.undo_block_at(&block, &undo, tag, before)?;
    println!("undone: {:?}", store.coin(&outpoint)?.map(|coin| coin.amount_sats));

    drop(store);
    std::fs::remove_dir_all(folder)?; // the example leaves nothing behind
    Ok(())
}
```

```text
applied: Some(5000000000)
undone: None
```

The store does not keep `undo`, the coins that the block spent. To go back after your program has started again, keep two things in files of your own: what you made `block` from, and `undo.to_bytes()`. `SpentCoins::from_bytes` reads it back, and refuses a file that was damaged. A node keeps the same thing in its files `rev*.dat`, which `block-files` reads.

**Write both before you apply the block.** A program that is killed between the two then leaves a file too many, and never a block that nobody can undo. You know `undo` before: it is `SpentCoins { spent, replaced: vec![] }`, where `spent` has each coin that the block takes, in its order, as `store.coins` gives it, without those that the block itself makes. Then `sync_all` the files, `apply_block_at`, and `flush`. Only two old blocks of the main network, those that repeat a coinbase, have something in `replaced`: the coin that was there.

A block that spends a coin twice, or one that never existed, is refused with its name and changes nothing: `spends_twice` tells which of the two it is. So is an undo of another block than the last one. What the spent coins held, their amounts for instance, comes back as you give it: the set no longer has it.

The height and the hash that you give with a block are kept for you, and nothing checks that they follow those before. The number of the steps, one more for each block applied or undone, is `last_commit().sequence`.

To start again from nothing, `PageStore::remove(directory)` takes the store away, and leaves what else is in the folder. Killed in the middle, it leaves the whole store, or a place where `open_or_create` makes a new one. A folder that you remove file by file does not promise that.

Outputs that nobody can ever spend are left out, without an error: `coin` answers that nothing is there. Their script starts with `OP_RETURN`, the byte `0x6a`, or is longer than 10,000 bytes; `is_unspendable` tells.

## Something else than coins

![The card of Ada goes to Ben, and cannot be given once more to Carl.](https://bitcoin2050.org/pictures/utxo-store/once.svg)

A coin is a thing that exists until somebody takes it, and the store gives it to one only. These are the same words for the rest.

**Call `flush` before you say yes to somebody.** A power cut may take back the steps made since the last one, and give again a card that was taken: see [what a crash can cost](#what-a-crash-can-cost).

**Put a byte of your own, 0 for example, before each value**: one that begins with `j`, the byte `0x6a`, would be left out as those of the section above, and nothing would say so. A load of a whole table refuses it.

| Here | For you |
| --- | --- |
| coin | a gift card, a ticket, a row: a number, `amount_sats`, up to 2,100,000,000,000,000, and up to 10,000 bytes, `script_pubkey` |
| outpoint | its name: 32 bytes, the hash of yours for instance, and a number |
| created, spent | it appears, it is taken |
| block | one step, applied whole or not at all, and never by halves: take a card, give the change |
| height and hash of a block | the number of the step, and 32 bytes of your choice |

Ada gives her card to Ben. In one step, hers goes and his comes:

```rust
use bitcoin2050_utxo_store::{
    ApplyError, BlockChanges, BlockTag, Coin, CoinCreation, CreationRule, OutPoint, PageStore,
    TransactionChanges,
};

fn card(name: [u8; 32], cents: u64, owner: &str) -> CoinCreation {
    let coin = Coin {
        height: 0, // this one and the next are kept for you, and mean nothing here
        is_coinbase: false,
        amount_sats: cents,
        script_pubkey: [&[0], owner.as_bytes()].concat().into(),
    };
    let outpoint = OutPoint { txid: name, output_index: 0 };
    CoinCreation { outpoint, coin, rule: CreationRule::MustBeNew }
}

fn step(store: &mut PageStore, spent: Vec<OutPoint>, created: Vec<CoinCreation>) -> Result<(), ApplyError> {
    let number = store.last_commit().tag.height + 1;
    let changes = BlockChanges { transactions: vec![TransactionChanges { spent, created }] };
    store.apply_block_at(&changes, BlockTag { height: number, block_hash: [0; 32] })?;
    store.flush().map_err(ApplyError::from) // on the disk before anybody is told
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let folder = "cards-example".as_ref();
    PageStore::remove(folder)?; // from nothing each time
    let start = BlockTag { height: 0, block_hash: [0; 32] };
    let (mut store, _) = PageStore::open_or_create(folder, start, Default::default())?;

    let (hers, his) = (card([1; 32], 5_000, "ada"), card([2; 32], 5_000, "ben"));
    let the_card_of_ada = hers.outpoint;
    step(&mut store, vec![], vec![hers])?;
    step(&mut store, vec![the_card_of_ada], vec![his])?;
    println!("Ben has it");

    // She tries to give it once more.
    match step(&mut store, vec![the_card_of_ada], vec![card([3; 32], 5_000, "carl")]) {
        Err(ApplyError::MissingCoin { .. }) => println!("Carl does not: it is gone"),
        other => other?,
    }

    drop(store);
    std::fs::remove_dir_all(folder)?; // the example leaves nothing behind
    Ok(())
}
```

```text
Ben has it
Carl does not: it is gone
```

Two threads that take the same card at the same instant, with the store in a `Mutex`: one gets it, the other is told that it is gone. The [cookbook](https://bitcoin2050.org/cookbook/utxo-store/) has the whole programs.

In the tests of your program, [`ReferenceStore`](https://docs.rs/bitcoin2050-utxo-store/latest/bitcoin2050_utxo_store/struct.ReferenceStore.html) is the same store without a folder: it applies and undoes the same blocks, in memory.

## All that starts alike

The coins are in the order of their names. Start the name of each row with that of its customer, and ask for these rows alone. For a coin, it gives every output of one transaction:

```rust,no_run
use bitcoin2050_utxo_store::{EngineError, OutPoint, PageStore};

/// What the rows whose names start with `customer` hold, together.
fn points_of(store: &PageStore, customer: &[u8; 16]) -> Result<u64, EngineError> {
    let mut points = 0;
    store.for_each_coin_in_range(OutPoint::starting_with(customer), |_name, row| {
        points += row.amount_sats;
        Ok(())
    })?;
    Ok(points)
}
```

It takes any range, `first..=last` too, and reads the pages of that range. The rows made lately are in memory in no order, and each of them is looked at: a hundred thousand of them take less than a millisecond.

## The balance of an address

The store has no index by script. Go through every coin once, then follow what each block makes and spends: `created` is in the changes that you apply, `spent` in what `apply_block_at` gives back.

```rust,no_run
use bitcoin2050_utxo_store::{ApplyError, BlockChanges, BlockTag, EngineError, PageStore};

/// What `script` holds now, in satoshis. An address becomes a script with `decode_destination`, in
/// `bitcoin2050-primitives`.
fn balance_of(store: &PageStore, script: &[u8]) -> Result<u64, EngineError> {
    let mut balance_sats = 0;
    store.coin_walk_snapshot()?.for_each_coin_in_key_order(|_outpoint, coin| {
        if coin.script_pubkey[..] == *script {
            balance_sats += coin.amount_sats;
        }
        Ok(())
    })?;
    Ok(balance_sats)
}

/// Applies a block, and gives what `script` holds after it.
fn balance_after(
    store: &mut PageStore,
    (block, tag): (&BlockChanges, BlockTag),
    script: &[u8],
    mut balance_sats: u64,
) -> Result<u64, ApplyError> {
    let undo = store.apply_block_at(block, tag)?;
    let created = block.transactions.iter().flat_map(|transaction| &transaction.created);
    for coin in created.map(|creation| &creation.coin) {
        if coin.script_pubkey[..] == *script {
            balance_sats += coin.amount_sats;
        }
    }
    for (_outpoint, coin) in &undo.spent {
        if coin.script_pubkey[..] == *script {
            balance_sats -= coin.amount_sats;
        }
    }
    Ok(balance_sats)
}
```

A coin made and spent in the same block counts on both sides. For a hundred scripts, keep a map of their balances and go through the coins once.

## Look many coins up

Ask for them together. `coins_read_together` shares them between the thread that asks and the reading threads, `coins` keeps to the thread that asks:

```rust,no_run
use bitcoin2050_utxo_store::{ApplyError, OutPoint, PageStore};

fn total_of(store: &PageStore, outpoints: &[OutPoint]) -> Result<u64, ApplyError> {
    let coins = store.coins_read_together(outpoints)?;
    // In the order they were asked; `None` for a coin already spent, or that never was.
    Ok(coins.iter().flatten().map(|coin| coin.amount_sats).sum())
}
```

A page is read once for all the coins it holds, and coins whose pages are in memory are found several at a time: it is faster than one coin after the other.

## What a crash can cost

![After a power cut, all that came before the last flush is there, and the blocks since are applied again.](https://bitcoin2050.org/pictures/utxo-store/crash.svg)

A power cut takes nothing of what came before the last `flush`. The blocks applied since may be lost, and the store says which one it is at: apply those after it again. For nothing to be lost at all, have each block synced, which is slower:

```rust,no_run
use bitcoin2050_utxo_store::{Durability, EngineError, PageStore, PageStoreOptions};

fn main() -> Result<(), EngineError> {
    let options = PageStoreOptions { durability: Durability::EveryUnit, ..Default::default() };
    let (store, _) = PageStore::open("coins".as_ref(), options)?;
    println!("the coins after block {}", store.last_commit().tag.height);
    Ok(())
}
```

```text
the coins after block 1
```

A disk may also fail, and change what was on it for good. The store then refuses to open, and changes nothing. `JournalDamaged` names the journal that is damaged, or missing, and the last block that can be read. If you have the blocks after it, open with `damaged_journal: DamagedJournal::GoBack`: the store goes back to that block, and you apply them again.

It goes back a few blocks, and no further than the last round of its upkeep, one every 144 blocks. A round writes all that is still in memory in one piece, and deletes what was before. When that piece is damaged, or a page, only a copy brings the store back, and a small store is nearly all in that piece: keep one. `cp -R` makes it, while no program has the folder open. If the store has rewritten its pages since the block to go back to, `NoWayBack` says so.

A bad copy may miss a file. The store then refuses to open, changes nothing, and names what is missing: put a whole copy back. `ManifestMissing` is that error for the file `MANIFEST`; a folder where there never was a store gives `NoManifest`. Every file is masked with the key of the file `OBFUSCATION`: when that one is damaged, it is the manifest that is said not to be one. One file is different, `SYNCED`, which says up to which block nothing can be lost. The store opens without it, but could not see that a journal was cut: `is_synced_mark_lost` says so in the `RecoveryReport` that comes with the store. Look then at `last_commit`.

The store keeps one file open for each 64 MiB that it holds. A system counts them: most Linux allow a program 1,024 open files, which is a set of 60 GB, and a terminal of macOS 256, which is 14 GB. The sorted files of the next section take some forty more while they are merged. For a larger set, ask for more (`ulimit -n 4096`, or `LimitNOFILE=4096` in a service of systemd), or take larger files with `PageStoreOptions::segment_target_bytes`. When none is left, the store stops with `Too many open files`, and nothing is lost: open it again.

## Read a folder where nothing may be written

`PageStore` needs to write in its folder, if only to say that it is taken. For the archive of last year, on a disk that takes no writing, or in a folder that you may only read:

```rust,no_run
use std::path::Path;

use bitcoin2050_utxo_store::{ApplyError, OutPoint, PageStoreOptions, ReadOnlyStore};

fn was_left_at_the_end_of_the_year(folder: &Path, name: &OutPoint) -> Result<bool, ApplyError> {
    let archive = ReadOnlyStore::open(folder, &PageStoreOptions::default())?;
    Ok(archive.coin(name)?.is_some())
}
```

It has the same lookups, ranges and walks. Several programs may read one folder at a time, while none has it as a `PageStore`.

## Use less memory

A set that grows by thousands of coins a second fills the memory with recent ones. Write them to the disk yourself, as often as you like:

```rust,no_run
use bitcoin2050_utxo_store::{
    ApplyError, BlockChanges, BlockTag, PageStore, PageStoreOptions, YoungZonePolicy,
};

const MOST_COINS_IN_MEMORY: usize = 200_000;

/// Coins made lately, the young ones, stay in memory. Here you say when they leave it, for sorted files that the store
/// merges by itself later. Open the store with the same options each time: the usual ones do not read these files.
fn options() -> PageStoreOptions {
    PageStoreOptions { young_zone_policy: YoungZonePolicy::SortedRuns, ..Default::default() }
}

fn apply(store: &mut PageStore, block: &BlockChanges, tag: BlockTag) -> Result<(), ApplyError> {
    store.apply_block_at(block, tag)?;
    if store.layer_counts().young_coins >= MOST_COINS_IN_MEMORY {
        store.flush_young_zone()?;
    }
    Ok(())
}
```

Two million coins made in 40 blocks take 250 MB this way, and 986 MB without it. In exchange, everything is written twice or more, and these 40 blocks take several times as long. And a block sometimes waits for the sorted files to be merged: half a second at worst in 2,000 blocks of 1,000 changes, and a tenth without it. A set of a few thousand coins never reaches that number, however often they change: the store then writes them by itself, before its journal takes 20 MB.

## Use it from several threads

A store belongs to one thread at a time: put it in a `Mutex`. `coins_read_together` uses the reading threads by itself, a walk has its pages read and decoded ahead by several, and it goes on in another thread while blocks are applied.

## Start from a table that you have

`BulkLoad` makes a store from a whole set. The coins come in the order of their names: by the bytes of the identifier, then by the number of the output. With several threads, give a set cut in parts to `push_in_parts`, and each is read by a thread of its own: that is the load of the tables above, with sixteen of them. Your set says how many parts it has, and reads one of them: that is the trait `SetInParts`.

```rust,no_run
use std::path::Path;

use bitcoin2050_utxo_store::{
    BlockTag, BulkLoad, Coin, EngineError, OutPoint, PageStore, PageStoreOptions, ScriptTable,
};

/// Each row: its name in 32 bytes, an amount, and what goes with it.
fn load(folder: &Path, mut rows: Vec<([u8; 32], u64, Vec<u8>)>) -> Result<PageStore, EngineError> {
    rows.sort();
    let start = BlockTag { height: 0, block_hash: [0; 32] };
    // The table is for contents that many coins share. Without one, each coin holds its own.
    let options = PageStoreOptions::default();
    let mut load = BulkLoad::create(folder, ScriptTable::new(), start, options)?;
    for (txid, amount_sats, content) in rows {
        // The byte 0 before each content: one that begins with the letter `j` would be refused.
        let marked_content = [vec![0], content].concat();
        let coin = Coin {
            height: 0,
            is_coinbase: false,
            amount_sats,
            script_pubkey: marked_content.into(),
        };
        load.push(OutPoint { txid, output_index: 0 }, coin)?;
    }
    let (store, _) = load.finish()?;
    Ok(store)
}
```

The coins of the whole network, in a file made by `dumptxoutset`, come from [`bitcoin2050-snapshot`](https://github.com/bitcoin-2050/snapshot).

## Go through every coin

The walk sees the coins as they were when you asked, on any thread, while blocks go on being applied:

```rust,no_run
use bitcoin2050_utxo_store::{EngineError, PageStore};

fn total_satoshis(store: &PageStore) -> Result<u64, EngineError> {
    let mut total = 0;
    store.coin_walk_snapshot()?.for_each_coin_in_key_order(|_outpoint, coin| {
        total += coin.amount_sats;
        Ok(())
    })?;
    Ok(total)
}
```

## Read the next blocks ahead

Most of the time of a block goes into waiting for the disk. If you know the blocks to come, ask for their coins while you work on the one before:

```rust,no_run
use bitcoin2050_utxo_store::{ApplyError, Coin, OutPoint, PageStore};

fn coins_of_next_block(
    store: &mut PageStore,
    next_inputs: Vec<OutPoint>,
) -> Result<Vec<Option<Coin>>, ApplyError> {
    let ahead = store.read_ahead(next_inputs.clone());
    // Work on the current block here: the disk is read meanwhile.
    store.coins_read_together_after(&next_inputs, ahead)
}
```

The answer is the same as without it. What was read ahead serves only while it is still true, and a coin that could not be read is an error, never "absent".

## Recipes

Whole programs made with this crate, to run as they are and to take in your project: `cookbook play follow-chain` shows the first one at work, once you have [the command](https://bitcoin2050.org/cookbook/#play-one).

| You want to | Take |
| --- | --- |
| keep the coins of a chain up to date | [follow-chain](https://bitcoin2050.org/cookbook/utxo-store/follow-chain/) |
| sell gift cards that never pay twice | [gift-cards](https://bitcoin2050.org/cookbook/utxo-store/gift-cards/) |
| send invitations that work once, and end | [invitations](https://bitcoin2050.org/cookbook/utxo-store/invitations/) |
| know whether a coin is still there | [is-it-spent](https://bitcoin2050.org/cookbook/utxo-store/is-it-spent/) |
| load millions of things from a CSV file | [load-parts](https://bitcoin2050.org/cookbook/utxo-store/load-parts/) |
| count loyalty points, and take a day back | [loyalty-points](https://bitcoin2050.org/cookbook/utxo-store/loyalty-points/) |
| drop what was seen already | [seen-before](https://bitcoin2050.org/cookbook/utxo-store/seen-before/) |
| sell the seats, when everybody comes at once | [sell-seats](https://bitcoin2050.org/cookbook/utxo-store/sell-seats/) |
| let each ticket in once, at any door | [ticket-doors](https://bitcoin2050.org/cookbook/utxo-store/ticket-doors/) |

It is also in [branch-ledger](https://bitcoin2050.org/cookbook/trades/branch-ledger/), [meter-readings](https://bitcoin2050.org/cookbook/trades/meter-readings/), [till-closing](https://bitcoin2050.org/cookbook/trades/till-closing/), [trade-items](https://bitcoin2050.org/cookbook/trades/trade-items/). [Every recipe](https://bitcoin2050.org/cookbook/all/), by trade or by a word.

## Check it yourself

```sh
git clone https://github.com/bitcoin-2050/utxo-store && cd utxo-store
cargo test
```

It takes five to ten minutes. Two more:

| Command | What it does |
| --- | --- |
| `cargo test --manifest-path comparison/Cargo.toml` | gives the same work to the other stores, and compares what they answer |
| `(cd fuzz && cargo +nightly fuzz run --fuzz-dir . journal_frame)` | tries bytes of its own for as long as you like, once you have `cargo install cargo-fuzz` and a nightly Rust |

- A fault before each step that touches the disk, a journal cut at every byte, a process killed for good: the store opens each time on the coins of one of its last blocks, compared one by one.
- Random sequences of blocks, undos, writes, crashes and openings, checked at each step against a plain sorted map.
- Every file read as if someone hostile had written it: refused with its exact error, or read back whole.
- Stores written by the first version, which open for ever.
- The memory of a load, a merge and a walk, measured, so that it does not grow unseen.

To read the code, start with `src/contract.rs`, what the store promises, then `src/engine/recovery.rs`, what it does when it opens.

## Limits

It checks no signature, and does not add the amounts up: give it blocks you have validated. One program at a time has a folder open to write in it, and none reads it meanwhile. Your files are masked by a key kept beside them, so that no antivirus takes a script for a virus; it is not encryption. Whoever has the folder reads it: put it on a disk that is encrypted.

Rust 1.89 or later, on Linux, macOS and Windows.

## License

Copyright 2026 Mounir R'Quiba. GNU Affero General Public License, version 3 or later. If you give others a program built with this code, or let them use it over a network, you owe them its source under the same license.

To report a bug or send a change, read [CONTRIBUTING.md](CONTRIBUTING.md) first. Part of [Bitcoin 2050](https://bitcoin2050.org).
