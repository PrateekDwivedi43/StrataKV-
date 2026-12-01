# Quick start

This takes a database from nothing to reopened, using the `stratakv` command-line program.

## 1. Build

You need a recent stable Rust toolchain (developed with 1.100.0). The project is tested on Linux; on Windows, run these commands inside WSL.

```bash
cargo build --release --bin stratakv
```

The program is `target/release/stratakv`. To put it on your `PATH` instead, run `cargo install --path .`.

## 2. Create a database and write to it

Give the database a directory of its own. It is created if it does not exist. Under WSL, keep a database you care about on the Linux filesystem (for example `--path ~/stratakv-data`): the durability assumptions have not been verified for Windows drives mounted under `/mnt`.

```text
$ target/release/stratakv --path ./data
StrataKV 0.1.0 at ./data
Type HELP for commands, EXIT to leave.
stratakv> PUT name Prateek
OK
stratakv> GET name
"Prateek"
stratakv> PUT greeting "hello world"
OK
stratakv> PUT note ""
OK
stratakv> GET note
""
stratakv> GET nothing
(not found)
```

`OK` means the write is saved to disk. Quotes let a value contain spaces or be empty.

## 3. Delete, flush and compact

```text
stratakv> FLUSH
OK: tables on disk: 1
stratakv> DELETE note
OK
stratakv> GET note
(not found)
stratakv> FLUSH
OK: tables on disk: 2
stratakv> COMPACT
OK: compacted tables: 2 -> 1 (... -> ... bytes); old versions dropped: 1; delete markers dropped: 1, kept: 0
stratakv> STATS
...
stratakv> EXIT
```

Neither `FLUSH` nor `COMPACT` is needed for safety. `FLUSH` moves recent writes from memory into a table file; `COMPACT` merges table files and reclaims space.

## 4. Reopen

```text
$ target/release/stratakv --path ./data -c 'GET name' -c 'GET note'
"Prateek"
(not found)
```

## 5. Run a script

```bash
target/release/stratakv --path ./demo < examples/cli/quickstart.stratakv
target/release/stratakv --path ./demo < examples/cli/reopen.stratakv
```

The expected output of these two is in [`examples/cli/`](../examples/cli/). `examples/cli/demo.sh` builds the program and runs both in a temporary directory.

## Next

- [Command-line reference](cli.md): every command, option and exit status.
- [README](../README.md): durability guarantees and using StrataKV as a Rust library.
