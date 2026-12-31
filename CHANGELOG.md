# Changelog

Versions follow [semantic versioning](https://semver.org).

## 1.0.0

First version. Keeps the unspent coins of Bitcoin on your disk, finds any of them, and follows the chain block after block.

### Open and close

- Open a store, or create an empty one after the block you choose: `PageStore::open`, `PageStore::open_or_create`.
- Read a store in a folder where nothing is written, several programs at a time: `ReadOnlyStore`.
- Keep the coins in memory, for a test or a set that fits there: `ReferenceStore`.
- Know the last block that the store holds: `PageStore::last_commit`, `UnitCommit`, `BlockTag`.
- Take a store away to start again from nothing: `PageStore::remove`.
- Write your own store, and use it wherever one is asked for: `UtxoStore`, `UndoCursor`.

### Blocks

- Read from a block the coins that it spends and creates: `BlockChanges::of_block`.
- Write the changes by hand, for a block or for things of your own: `BlockChanges`, `TransactionChanges`, `CoinCreation`.
- Apply a block, whole or not at all: `PageStore::apply_block_at`.
- Undo the last block, from the coins that it spent: `PageStore::undo_block_at`.
- Keep these coins as bytes in a file of yours, and read them back: `SpentCoins::to_bytes`, `SpentCoins::from_bytes`.
- Let a block replace a coin that is already there, as two old blocks of the main network did: `CreationRule::MayReplaceExisting`.
- Tell a coin spent twice by a block from one that never existed: `ApplyError::MissingCoin`, `BlockChanges::spends_twice`.
- Know whether an output can never be spent, and is left out: `is_unspendable`.

### Look coins up

- Find a coin by the transaction and the output that made it: `PageStore::coin`, `OutPoint`, `Coin`.
- Find many coins at once, on your thread or on the reading threads: `PageStore::coins`, `PageStore::coins_read_together`.
- Read the coins of the next blocks ahead: `PageStore::read_ahead`, `CoinsAhead`, `PageStore::prefetch_next_block`.
- Count the coins: `PageStore::coin_count`.

### Go through the coins

- Go through every coin in the order of their names: `PageStore::for_each_coin_in_key_order`.
- Go through the coins of a range, or of all names that start alike: `PageStore::for_each_coin_in_range`, `OutPoint::starting_with`.
- Take the coins as they are at one block, and walk them on another thread while blocks go on: `PageStore::coin_walk_snapshot`.
- Walk them on several threads, part by part: `CoinWalkSnapshot::walk_in_parts`, `WalkedCoins`.

### Fill a store

- Make a store from a whole set, one coin after the other in the order of their names: `BulkLoad`.
- Fill it from several threads, with a set cut in parts: `BulkLoad::push_in_parts`, `SetInParts`.
- Find the scripts that many coins share, to keep each once: `ScriptCensus`, `SharedCensus`, `ScriptRanking`, `ScriptTable`.
- Make that table again from the coins of today, at once or while blocks go on: `PageStore::rebuild_script_table`, `PageStore::start_script_table_rebuild`.

### Crashes and damage

- Make every block applied so far safe on the disk: `PageStore::flush`. A crash may take back those applied since.
- Choose when the disk is synced, at each block or from time to time: `Durability`.
- Open again after a crash, at one of the last blocks, and learn what was found: `RecoveryReport`.
- Go back to the last block before a damaged file, when you ask for it: `DamagedJournal::GoBack`.
- Tell a damaged store from one written by a later version: `EngineError::is_damage`, `EngineError::is_of_a_later_version`.
- Call a function of yours before each write, to try crashes: `PageStore::before_each_write`.

### Memory and disk

- Choose how much memory keeps pages already read: `PageStoreOptions::page_cache_bytes`.
- Choose how long new coins stay in memory: `PageStoreOptions::young_age_blocks`, `PageStore::set_young_age_blocks`.
- Write the new coins to the disk when you want, in sorted files: `YoungZonePolicy::SortedRuns`, `PageStore::flush_young_zone`.
- Write the changes of a cache of your own in one step: `RunSource`, `PageStore::write_run_at`, `PageStore::start_run_write`.
- Choose the size of the files, and so how many are open: `PageStoreOptions::segment_target_bytes`.
- Choose how many threads read ahead and merge: `PageStoreOptions::read_ahead_threads`, `PageStoreOptions::compacting_threads`.
- Make the store as small on the disk as it can be: `PageStore::compact`.
- Run the upkeep of the files when you want, or wait for it: `PageStore::checkpoint`, `PageStore::maintain`, `PageStore::wait_for_maintenance`.
- Choose whether blocks wait for this upkeep, and when it takes in the sorted files: `MaintenanceMode`, `RoundStart`.
- Choose the layout of the filters that say which file may hold a coin: `TxidFilterLayout`.
- Mask the files with a random key, or leave them in clear: `FileObfuscation`, `PageStore::is_obfuscated`.
- Measure the disk, the memory, the reads and the waits: `PageStore::disk_usage`, `PageStore::statistics`, `PageStore::layer_counts`, `ReadBytes`.
- Know what a round of upkeep did, and how long blocks waited for it: `CheckpointReport`, `MaintenanceWaits`.

### Tools for your program

- Do jobs on several threads, and take the results in order: `make_in_order`, `start_up_to`.
- Open, rename or remove a file that another program holds for a moment: `held_files`.
- Know the folders that a system makes by itself at the root of a disk: `system_folders`.

### Errors, tests and limits

- Know why a store does not open or a block is refused: `EngineError`, `ApplyError`, `error`.
- Inject faults in the middle of a write, for tests only, with the feature `test-support`.
- Signatures, scripts and the sum of the amounts are not checked: apply blocks that you have validated.
- One program opens a store at a time to write, and there is no index by script or address.
- The mask of the files is not encryption: its key is beside them.
- Rust 1.89 or later, on Linux, macOS and Windows, without `unsafe` code.
