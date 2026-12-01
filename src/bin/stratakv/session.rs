//! Running commands against an open database. Every effect on data goes through
//! the public `strata_kv` API.

use std::io::{self, BufRead, Write};

use strata_kv::record::{MAX_KEY_LEN, MAX_VALUE_LEN};
use strata_kv::{CompactionReport, Error, Options, StrataKV, SyncPolicy};

use crate::command::{self, quote, Command, CompactScope, Topic};

/// Longest accepted input line: room for the largest key and value with every
/// byte written as a four-character escape.
const MAX_LINE: usize = 4 * (MAX_KEY_LEN + MAX_VALUE_LEN) + 1024;

const PROMPT: &str = "stratakv> ";

/// One line of input.
pub enum Line {
    Text(Vec<u8>),
    /// Longer than the limit; it has been discarded.
    TooLong,
}

/// How failures affect the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A person at a prompt: report errors and carry on.
    Interactive,
    /// A script: stop at the first failure unless told to keep going.
    Script { keep_going: bool },
}

/// Lines of a reader, each at most [`MAX_LINE`] bytes.
pub fn lines(reader: impl BufRead) -> impl Iterator<Item = io::Result<Line>> {
    bounded_lines(reader, MAX_LINE)
}

fn bounded_lines(mut reader: impl BufRead, limit: usize) -> impl Iterator<Item = io::Result<Line>> {
    std::iter::from_fn(move || {
        let mut line = Vec::new();
        let mut too_long = false;
        loop {
            let buffer = match reader.fill_buf() {
                Ok(buffer) => buffer,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Some(Err(err)),
            };
            if buffer.is_empty() {
                if line.is_empty() && !too_long {
                    return None;
                }
                break;
            }
            let newline = buffer.iter().position(|&b| b == b'\n');
            let part = &buffer[..newline.unwrap_or(buffer.len())];
            if !too_long && part.len() <= limit - line.len() {
                line.extend_from_slice(part);
            } else {
                too_long = true;
                line = Vec::new();
            }
            let used = newline.map_or(buffer.len(), |at| at + 1);
            reader.consume(used);
            if newline.is_some() {
                break;
            }
        }
        if too_long {
            return Some(Ok(Line::TooLong));
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Some(Ok(Line::Text(line)))
    })
}

/// A command that did not succeed.
enum Failure {
    Engine(Error),
    /// Standard output could not be written.
    Output(io::Error),
}

impl From<Error> for Failure {
    fn from(err: Error) -> Self {
        Self::Engine(err)
    }
}

impl From<io::Error> for Failure {
    fn from(err: io::Error) -> Self {
        Self::Output(err)
    }
}

/// Read and run commands until `EXIT`, the end of input, or a failure that ends
/// a script. Returns whether every command succeeded. An `Err` means input or
/// output itself failed.
pub fn run(
    db: &StrataKV,
    options: &Options,
    input: impl Iterator<Item = io::Result<Line>>,
    mode: Mode,
    out: &mut impl Write,
    errors: &mut impl Write,
) -> io::Result<bool> {
    let interactive = mode == Mode::Interactive;
    let stop_on_failure = mode == Mode::Script { keep_going: false };
    let mut succeeded = true;
    let mut input = input.enumerate();
    loop {
        if interactive {
            write!(out, "{PROMPT}")?;
            out.flush()?;
        }
        let Some((index, line)) = input.next() else {
            if interactive {
                writeln!(out)?;
            }
            break;
        };
        let problem = match line? {
            Line::TooLong => Some("the line is too long".to_string()),
            Line::Text(mut text) => {
                // Some editors and shells start text with a byte-order mark.
                if index == 0 && text.starts_with(b"\xEF\xBB\xBF") {
                    text.drain(..3);
                }
                match command::parse(&text) {
                    Ok(None) => None,
                    Ok(Some(command)) => match execute(db, options, command, out) {
                        Ok(Flow::Continue) => None,
                        Ok(Flow::Exit) => break,
                        Err(Failure::Engine(err)) => Some(explain(&err)),
                        Err(Failure::Output(err)) => return Err(err),
                    },
                    Err(message) => Some(message),
                }
            }
        };
        // Responses appear as soon as the command is done, in order with errors.
        out.flush()?;
        if let Some(message) = problem {
            succeeded = false;
            if interactive {
                writeln!(errors, "error: {message}")?;
            } else {
                writeln!(errors, "error: line {}: {message}", index + 1)?;
            }
            errors.flush()?;
            if stop_on_failure {
                break;
            }
        }
    }
    out.flush()?;
    Ok(succeeded)
}

/// An engine error with advice about what to do next.
pub fn explain(err: &Error) -> String {
    match err {
        Error::WalPoisoned => {
            format!("{err}\nExit and start stratakv again.")
        }
        Error::Corruption { .. } => format!(
            "{err}\nStored data is damaged. Back up the database directory before doing anything else."
        ),
        Error::Locked(_) => format!("{err}\nIs another stratakv or program using it?"),
        Error::FlushFailed(cause) | Error::CompactionFailed(cause) if cause.is_corruption() => {
            format!(
                "{err}\nStored data is damaged. Back up the database directory before doing anything else."
            )
        }
        _ => err.to_string(),
    }
}

enum Flow {
    Continue,
    Exit,
}

fn execute(
    db: &StrataKV,
    options: &Options,
    command: Command,
    out: &mut impl Write,
) -> Result<Flow, Failure> {
    match command {
        Command::Put { key, value } => {
            db.put(&key, &value)?;
            writeln!(out, "OK")?;
        }
        Command::Get { key } => match db.get(&key)? {
            Some(value) => writeln!(out, "{}", quote(&value))?,
            None => writeln!(out, "(not found)")?,
        },
        Command::Delete { key } => {
            db.delete(&key)?;
            writeln!(out, "OK")?;
        }
        Command::Flush => {
            db.flush()?;
            writeln!(out, "OK: tables on disk: {}", db.table_count()?)?;
        }
        Command::Compact(scope) => {
            let report = match scope {
                CompactScope::All => db.compact_all()?,
                CompactScope::Step => db.compact()?,
            };
            match report {
                Some(report) => describe_compaction(&report, out)?,
                None if scope == CompactScope::All => writeln!(
                    out,
                    "OK: nothing to compact: there are no tables (FLUSH writes in-memory data to one)"
                )?,
                None => writeln!(
                    out,
                    "OK: nothing to compact: the selection policy found no tables to merge"
                )?,
            }
        }
        Command::Stats => stats(db, options, out)?,
        Command::Help(topic) => writeln!(out, "{}", help(topic))?,
        Command::Exit => return Ok(Flow::Exit),
    }
    Ok(Flow::Continue)
}

fn describe_compaction(report: &CompactionReport, out: &mut impl Write) -> io::Result<()> {
    writeln!(
        out,
        "OK: compacted tables: {} -> {} ({} -> {} bytes); old versions dropped: {}; \
         delete markers dropped: {}, kept: {}",
        report.input_tables,
        report.output_tables,
        report.input_bytes,
        report.output_bytes,
        report.shadowed_versions_dropped,
        report.tombstones_dropped,
        report.tombstones_retained,
    )
}

fn stats(db: &StrataKV, options: &Options, out: &mut impl Write) -> Result<(), Failure> {
    let on = |enabled: bool| if enabled { "on" } else { "off" };
    let sizes = db.table_sizes()?;
    let memory = db.table_memory()?;
    let reads = db.metrics();
    let writes = db.storage_metrics()?;
    let recovery = db.recovery_info();

    let mut section = |title: &str, rows: &[(&str, String)]| -> io::Result<()> {
        writeln!(out, "{title}")?;
        for (name, value) in rows {
            writeln!(out, "  {name:<30}{value}")?;
        }
        Ok(())
    };
    section(
        "database",
        &[
            ("path", db.path().display().to_string()),
            (
                "sync",
                match options.sync_policy {
                    SyncPolicy::Always => "always".into(),
                    SyncPolicy::Never => "never".into(),
                },
            ),
            ("background work", on(options.background_work).into()),
            ("auto compaction", on(options.auto_compaction).into()),
            (
                "last sequence",
                db.last_sequence()?.unwrap_or(0).to_string(),
            ),
        ],
    )?;
    section(
        "storage",
        &[
            ("tables", sizes.len().to_string()),
            ("table bytes", sizes.iter().sum::<u64>().to_string()),
            (
                "memtable bytes (approx.)",
                db.approximate_memory_usage()?.to_string(),
            ),
            (
                "memtables awaiting flush",
                db.immutable_count()?.to_string(),
            ),
            ("table index memory bytes", memory.index_bytes.to_string()),
            ("table filter memory bytes", memory.filter_bytes.to_string()),
        ],
    )?;
    section(
        "reads since open",
        &[
            ("gets", reads.gets.to_string()),
            ("table lookups", reads.table_lookups.to_string()),
            ("skipped by key range", reads.range_rejections.to_string()),
            (
                "skipped by Bloom filter",
                reads.filter_negatives.to_string(),
            ),
            (
                "filter false positives",
                reads.filter_false_positives.to_string(),
            ),
            // Requests to the operating system, which may serve them from cache.
            ("block read requests", reads.block_reads.to_string()),
        ],
    )?;
    section(
        "writes since open",
        &[
            ("key and value bytes", writes.user_bytes.to_string()),
            ("log bytes", writes.wal_bytes.to_string()),
            ("flushes", writes.flushes.to_string()),
            ("flush bytes", writes.flush_bytes.to_string()),
            ("compactions", writes.compactions.to_string()),
            (
                "compaction output bytes",
                writes.compaction_output_bytes.to_string(),
            ),
            (
                "write amplification",
                writes
                    .write_amplification()
                    .map_or("n/a".into(), |a| format!("{a:.2}")),
            ),
        ],
    )?;
    section(
        "recovery at open",
        &[
            ("tables loaded", recovery.tables_loaded.to_string()),
            (
                "log records replayed",
                recovery.records_replayed.to_string(),
            ),
            (
                "incomplete log bytes removed",
                recovery.torn_tail_bytes_discarded.to_string(),
            ),
            (
                "leftover files removed",
                (recovery.orphan_files_removed + recovery.obsolete_wal_files_removed).to_string(),
            ),
        ],
    )?;
    section(
        "background",
        &[(
            "last error",
            db.background_error()?.unwrap_or_else(|| "none".into()),
        )],
    )?;
    Ok(())
}

/// Help for one command, or the overview.
pub fn help(topic: Option<Topic>) -> String {
    const ALL: [Topic; 8] = [
        Topic::Put,
        Topic::Get,
        Topic::Delete,
        Topic::Flush,
        Topic::Compact,
        Topic::Stats,
        Topic::Help,
        Topic::Exit,
    ];
    let summary = |topic| match topic {
        Topic::Put => "store a value",
        Topic::Get => "print a value",
        Topic::Delete => "remove a key",
        Topic::Flush => "write in-memory data to a table",
        Topic::Compact => "merge tables and discard old data",
        Topic::Stats => "show database statistics",
        Topic::Help => "show help",
        Topic::Exit => "close the database and leave (also QUIT or end of input)",
    };
    let Some(topic) = topic else {
        let mut text = String::from("Commands (names are not case-sensitive; keys are):\n");
        for topic in ALL {
            text.push_str(&format!("  {:<20}{}\n", topic.usage(), summary(topic)));
        }
        text.push_str(
            "\nQuote an argument to include spaces or to make it empty: PUT greeting \"hello world\"\n\
             Inside quotes: \\\" \\\\ \\n \\r \\t \\0 and \\xHH (any byte). Lines starting with # are ignored.\n\
             Type HELP <command> for details.",
        );
        return text;
    };
    let detail = match topic {
        Topic::Put => {
            "Stores <value> under <key>, replacing any earlier value. Either may be empty (\"\").\n\
             OK means the write is saved according to --sync."
        }
        Topic::Get => {
            "Prints the value as a quoted string, which can be typed back as it is.\n\
             Prints (not found) for a key that was never written or was deleted.\n\
             An empty value prints as \"\"."
        }
        Topic::Delete => {
            "Removes <key>. Succeeds whether or not the key existed.\n\
             Space is reclaimed later, by compaction."
        }
        Topic::Flush => {
            "Writes the in-memory data to a new table file and discards the log it covered.\n\
             Not needed for safety: writes are already in the log."
        }
        Topic::Compact => {
            "COMPACT merges all tables, dropping replaced values and deleted keys.\n\
             COMPACT STEP performs at most one merge chosen by the size-based policy.\n\
             Only tables are merged: use FLUSH first to include recent writes."
        }
        Topic::Stats => {
            "Shows settings, table and memory sizes, and what has happened since the database\n\
             was opened. Counters restart with each run."
        }
        Topic::Help => "HELP lists the commands. HELP <command> describes one.",
        Topic::Exit => {
            "Syncs the log, closes the database and leaves. QUIT and end of input\n\
             (Ctrl+D, or Ctrl+Z then Enter on Windows) do the same."
        }
    };
    format!("{}\n{detail}", topic.usage())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(input: &[u8], limit: usize) -> Vec<Option<Vec<u8>>> {
        // A tiny buffer, so that lines span several reads.
        bounded_lines(io::BufReader::with_capacity(3, input), limit)
            .map(|line| match line.unwrap() {
                Line::Text(text) => Some(text),
                Line::TooLong => None,
            })
            .collect()
    }

    #[test]
    fn splits_lines_with_either_ending_and_without_a_final_one() {
        let expected: Vec<Option<Vec<u8>>> = [&b"one"[..], b"", b"two", b"three"]
            .iter()
            .map(|l| Some(l.to_vec()))
            .collect();
        assert_eq!(read(b"one\n\r\ntwo\r\nthree", 100), expected);
        assert!(read(b"", 100).is_empty());
    }

    #[test]
    fn an_over_long_line_is_discarded_and_reading_continues() {
        assert_eq!(
            read(b"12345\n123456789012\nok\n1234567", 5),
            vec![Some(b"12345".to_vec()), None, Some(b"ok".to_vec()), None]
        );
    }

    #[test]
    fn every_command_has_help() {
        let overview = help(None);
        for name in [
            "PUT", "GET", "DELETE", "FLUSH", "COMPACT", "STATS", "HELP", "EXIT",
        ] {
            assert!(overview.contains(name), "{name}");
            let topic = Topic::from_name(name.as_bytes()).unwrap();
            assert!(help(Some(topic)).starts_with(topic.usage()));
        }
    }
}
