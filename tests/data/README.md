# Test data

`first-version` holds four small stores written by the first version of this crate, from blocks that the tests generate: every later version opens them, and finds the same coins.

| Store | Coins that leave the memory | Files |
| --- | --- | --- |
| `by-age` | by age | in clear |
| `by-age-masked` | by age | masked by the key in `OBFUSCATION` |
| `runs` | in sorted runs | in clear |
| `runs-masked` | in sorted runs | masked |

`second-format` holds two more, `by-age` and `runs`, in clear, of a thousand coins: their files of pages have the second format, where no page of 4,096 bytes lies across two blocks of that size.

The last blocks of each are in its journal only. `stores.txt` says what each holds: its name, the height of its last block, the number of its coins, and the SHA-256 of all of them in key order.
