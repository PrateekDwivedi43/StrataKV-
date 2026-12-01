# Command-line reference

`stratakv` is a front end to the `strata_kv` library: it parses input, calls the public API and prints the result. All storage behaviour, including durability and recovery, is the library's. New to it? Start with the [quick start](quickstart.md).

```text
stratakv --path <DIR> [OPTIONS]
```

`stratakv --help` prints this summary at the terminal; `HELP` and `HELP <command>` work at the prompt.

## Three ways to run commands

| Way | Example | On a failed command |
|---|---|---|
| Interactive prompt (standard input is a terminal) | `stratakv --path ./data` | reports it and continues |
| Script from a pipe or file | `stratakv --path ./data < commands.stratakv` | **stops**; exit status 1 |
| Arguments | `stratakv --path ./data -c 'PUT a 1' -c 'GET a'` | **stops**; exit status 1 |

With `--keep-going`, scripts and `-c` commands continue past failures and still exit with status 1. With `-c`, standard input is not read.

## Commands

Command names are not case-sensitive. Keys and values are.

| Command | Effect | Prints |
|---|---|---|
| `PUT <key> <value>` | store or replace | `OK` |
| `GET <key>` | read | the quoted value, or `(not found)` |
| `DELETE <key>` | remove; succeeds even if absent | `OK` |
| `FLUSH` | write in-memory data to a table file | `OK: tables on disk: N` |
| `COMPACT` | merge **all** tables | what was merged and dropped |
| `COMPACT STEP` | at most one merge chosen by the size-based policy | the same, or that nothing qualified |
| `STATS` | statistics | see below |
| `HELP [command]` | help | |
| `EXIT`, `QUIT` | close and leave | nothing |

`COMPACT` works on table files only. Recent writes still in memory are not touched; run `FLUSH` first to include them.

## Keys and values

Keys and values are arbitrary bytes. Each argument is one of:

- **A bare word**, taken literally, without spaces or quotes. Backslashes are ordinary characters.
- **A quoted string** in double quotes, which may be empty and may use these escapes:

| Escape | Byte |
|---|---|
| `\"` | double quote |
| `\\` | backslash |
| `\n`, `\r`, `\t` | newline, carriage return, tab |
| `\0` | zero byte |
| `\xHH` | the byte with that hexadecimal value |

```text
PUT greeting "hello world"
PUT empty ""
PUT "" "the empty key is allowed too"
PUT binary "\x00\xff"
```

`GET` always prints a quoted string that can be typed back unchanged. Readable UTF-8 is shown as it is; control characters, invisible direction-changing characters and bytes that are not UTF-8 are escaped, so stored data cannot send escape sequences to your terminal. An empty value prints as `""`, which is different from `(not found)`.

Limits: keys up to 1 MiB, values up to 64 MiB. Typing non-UTF-8 bytes requires `\xHH`.

## Script files

- One command per line.
- Blank lines, and lines whose first non-blank character is `#`, are ignored. `#` elsewhere is ordinary data.
- Unix or Windows line endings; a leading byte-order mark is accepted.
- Errors name the line: `error: line 3: ...`.

## Output and exit status

Results go to standard output, one reply per command, sent as soon as the command finishes. Errors go to standard error, starting with `error:`.

| Status | Meaning |
|---|---|
| 0 | every command succeeded |
| 1 | a command failed, or the database could not be opened or closed, or output could not be written |
| 2 | invalid arguments; nothing was opened or created |

If the program reading the output goes away (for example `| head`), `stratakv` closes the database and exits with status 1 without a message.

## Configuration

Options apply to the current run. **Nothing is stored in the database**, so pass them each time. There is no configuration file and there are no environment variables.

| Option | Default | Meaning |
|---|---|---|
| `-p`, `--path <DIR>` | required | database directory |
| `--must-exist` | off | fail instead of creating a missing directory (an existing empty directory is accepted) |
| `--sync always` | default | sync every write to disk before `OK` |
| `--sync never` | | `OK` once the operating system has the write; faster, but recent writes can be lost if the machine loses power |
| `--flush-bytes <SIZE>` | `4M` | flush the in-memory table when it reaches this size |
| `--block-bytes <SIZE>` | `4K` | block size of new table files (64 bytes to 64 MiB) |
| `--bloom-fp <RATE>` | `0.01` | Bloom filter false-positive rate of new tables, `1e-9` to `0.5`, or `off` |
| `--auto-compaction` | off | compact after flushes |
| `--background` | off | flush and compact on background threads; failures appear under `STATS` |
| `--max-immutable <N>` | `2` | full in-memory tables that may wait to be flushed |

`SIZE` is a whole number of bytes, optionally followed by `K`, `M` or `G` (also `KB`, `KiB`, and so on), all powers of 1024. `--name value` and `--name=value` both work. The compaction selection policy cannot be changed from the command line.

## Statistics

`STATS` prints groups of `name  value` rows:

| Group | Contents |
|---|---|
| database | path, sync policy, background and auto-compaction settings, last sequence number |
| storage | table count and bytes, in-memory table size, tables awaiting flush, index and filter memory |
| reads since open | lookups, tables skipped by key range or filter, filter false positives, block read requests (to the operating system, not physical disk reads) |
| writes since open | bytes written by you, to the log, by flushes and compactions; write amplification |
| recovery at open | what was loaded, replayed and cleaned up |
| background | the last background failure, or `none` |

Counters start at zero each run. Row names are meant for people; they are not a stable interface.

## Closing, interrupting and recovery

- `EXIT`, `QUIT` and end of input (Ctrl+D; Ctrl+Z then Enter on Windows) sync the log and close the database.
- **Ctrl+C ends the program immediately**, without that final step. With `--sync always` every write that answered `OK` is already on disk. With `--sync never` it is in the operating system's cache, which survives the program ending but not a power failure.
- The next run recovers automatically. If it removed the remains of an interrupted write, an interactive session says so.

## The database directory

- Use a directory for the database alone. The program creates `LOCK`, `MANIFEST`, `NNNNNN.wal` and `NNNNNN.sst` files there.
- Recovery removes only its own leftovers: unlisted `NNNNNN.sst` and `NNNNNN.wal` files and its temporary files (`MANIFEST.tmp`, `NNNNNN.sst.tmp`, `NNNNNN.wal.tmp`). Do not keep files of your own with such names there. Other files are never touched.
- Only one program can have a database open.
- If opening reports corruption, back up the directory before doing anything else. There is no repair tool.
