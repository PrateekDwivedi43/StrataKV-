//! Command-line arguments.

use std::ffi::OsString;
use std::path::PathBuf;

use strata_kv::{Options, SyncPolicy};

pub const USAGE: &str = "\
stratakv - command-line interface to a StrataKV database

USAGE:
    stratakv --path <DIR> [OPTIONS]

Without -c, commands are read from standard input: interactively at a prompt, or
from a pipe or redirected file. Type HELP at the prompt for the commands.

REQUIRED:
    -p, --path <DIR>          Database directory (use a directory of its own)

RUNNING COMMANDS:
    -c, --command <COMMAND>   Run one command and exit; repeat to run several
        --keep-going          In scripts, continue after a failed command

DATABASE OPTIONS (apply to this run only; nothing is stored in the database):
        --must-exist          Fail if the directory does not exist
        --sync <POLICY>       always (default): every write is synced to disk
                              never: faster; recent writes can be lost on
                              power failure
        --flush-bytes <SIZE>  Flush the MemTable at this size [default: 4M]
        --block-bytes <SIZE>  Block size of new tables [default: 4K]
        --bloom-fp <RATE>     Bloom filter false-positive rate of new tables,
                              or 'off' [default: 0.01]
        --auto-compaction     Compact automatically after flushes
        --background          Flush and compact on background threads
        --max-immutable <N>   Full MemTables that may await flushing [default: 2]

    -h, --help                Print this help
    -V, --version             Print the version

SIZE is a number of bytes, optionally followed by K, M or G (powers of 1024).

EXIT STATUS:
    0  success
    1  a command failed, or the database could not be opened or closed
    2  invalid arguments

EXAMPLES:
    stratakv --path ./data
    stratakv --path ./data -c 'PUT name Prateek' -c 'GET name'
    stratakv --path ./data < commands.stratakv
";

/// How to run.
#[derive(Debug)]
pub struct Config {
    pub path: PathBuf,
    pub options: Options,
    /// Commands given with `-c`; if empty, read standard input.
    pub commands: Vec<Vec<u8>>,
    pub keep_going: bool,
}

#[derive(Debug)]
pub enum Invocation {
    Help,
    Version,
    Run(Box<Config>),
}

/// Parse the arguments after the program name.
pub fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Invocation, String> {
    let mut arguments = arguments.into_iter();
    let mut path: Option<PathBuf> = None;
    let mut options = Options::default();
    let mut commands = Vec::new();
    let mut keep_going = false;

    while let Some(argument) = arguments.next() {
        let Some(text) = argument.to_str() else {
            return Err(format!(
                "unexpected argument {}",
                argument.to_string_lossy()
            ));
        };
        // Accept both `--name value` and `--name=value`.
        let (name, attached) = match text.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(OsString::from(value))),
            _ => (text, None),
        };
        let mut value = || {
            attached
                .clone()
                .or_else(|| arguments.next())
                .ok_or_else(|| format!("{name} needs a value"))
        };
        let no_value = || match &attached {
            Some(_) => Err(format!("{name} takes no value")),
            None => Ok(()),
        };

        match name {
            "-h" | "--help" => {
                no_value()?;
                return Ok(Invocation::Help);
            }
            "-V" | "--version" => {
                no_value()?;
                return Ok(Invocation::Version);
            }
            "-p" | "--path" => {
                let given = value()?;
                if given.is_empty() {
                    return Err("--path must not be empty".into());
                }
                if path.replace(given.into()).is_some() {
                    return Err("--path was given more than once".into());
                }
            }
            "-c" | "--command" => commands.push(value()?.into_encoded_bytes()),
            "--keep-going" => {
                no_value()?;
                keep_going = true;
            }
            "--must-exist" => {
                no_value()?;
                options.create_if_missing = false;
            }
            "--auto-compaction" => {
                no_value()?;
                options.auto_compaction = true;
            }
            "--background" => {
                no_value()?;
                options.background_work = true;
            }
            "--sync" => {
                options.sync_policy = match value()?.to_str() {
                    Some("always") => SyncPolicy::Always,
                    Some("never") => SyncPolicy::Never,
                    _ => return Err("--sync must be 'always' or 'never'".into()),
                }
            }
            "--flush-bytes" => options.memtable_flush_bytes = size(name, &value()?)?,
            "--block-bytes" => options.table_block_bytes = size(name, &value()?)?,
            "--max-immutable" => {
                options.max_immutable_memtables = value()?
                    .to_str()
                    .and_then(|v| v.parse().ok())
                    .ok_or("--max-immutable must be a whole number")?;
            }
            "--bloom-fp" => {
                let given = value()?;
                options.bloom_false_positive_rate = match given.to_str() {
                    Some("off") => None,
                    other => Some(
                        other
                            .and_then(|v| v.parse::<f64>().ok())
                            .ok_or("--bloom-fp must be a number or 'off'")?,
                    ),
                };
            }
            _ => return Err(format!("unexpected argument '{text}'")),
        }
    }

    // Ranges are checked by the engine when it opens the database.
    let path = path.ok_or("--path <DIR> is required")?;
    Ok(Invocation::Run(Box::new(Config {
        path,
        options,
        commands,
        keep_going,
    })))
}

/// A byte count with an optional K, M or G suffix (also KB or KiB, and so on).
fn size(name: &str, value: &OsString) -> Result<usize, String> {
    let invalid = || format!("{name} must be a size such as 4096, 64K or 4M");
    let text = value.to_str().ok_or_else(invalid)?;
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let (number, suffix) = text.split_at(digits);
    let factor: usize = match suffix.to_ascii_lowercase().as_str() {
        "" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        _ => return Err(invalid()),
    };
    number
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(factor))
        .ok_or_else(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(arguments: &[&str]) -> Result<Invocation, String> {
        parse(arguments.iter().map(OsString::from))
    }

    fn config(arguments: &[&str]) -> Config {
        match run(arguments).unwrap() {
            Invocation::Run(config) => *config,
            other => panic!("expected a run, got {other:?}"),
        }
    }

    #[test]
    fn path_alone_uses_the_engine_defaults() {
        let config = config(&["--path", "./data"]);
        assert_eq!(config.path, PathBuf::from("./data"));
        assert!(config.commands.is_empty() && !config.keep_going);
        let defaults = Options::default();
        assert_eq!(config.options.sync_policy, defaults.sync_policy);
        assert_eq!(
            config.options.memtable_flush_bytes,
            defaults.memtable_flush_bytes
        );
        assert!(config.options.create_if_missing);
    }

    #[test]
    fn every_option_reaches_the_engine_options() {
        let config = config(&[
            "-p",
            "d b",
            "--must-exist",
            "--sync=never",
            "--flush-bytes",
            "64K",
            "--block-bytes=8KiB",
            "--bloom-fp",
            "0.001",
            "--auto-compaction",
            "--background",
            "--max-immutable",
            "5",
            "--keep-going",
            "-c",
            "PUT a b",
            "--command=GET a",
        ]);
        assert_eq!(config.path, PathBuf::from("d b"));
        let o = config.options;
        assert!(!o.create_if_missing && o.auto_compaction && o.background_work);
        assert_eq!(o.sync_policy, SyncPolicy::Never);
        assert_eq!(o.memtable_flush_bytes, 64 * 1024);
        assert_eq!(o.table_block_bytes, 8 * 1024);
        assert_eq!(o.bloom_false_positive_rate, Some(0.001));
        assert_eq!(o.max_immutable_memtables, 5);
        assert!(config.keep_going);
        assert_eq!(config.commands, [b"PUT a b".to_vec(), b"GET a".to_vec()]);
    }

    #[test]
    fn bloom_filter_can_be_switched_off() {
        let config = config(&["-p", "d", "--bloom-fp", "off"]);
        assert_eq!(config.options.bloom_false_positive_rate, None);
    }

    #[test]
    fn paths_may_contain_an_equals_sign() {
        assert_eq!(config(&["--path=a=b"]).path, PathBuf::from("a=b"));
        assert_eq!(config(&["-p", "a=b"]).path, PathBuf::from("a=b"));
    }

    #[test]
    fn help_and_version_need_no_path() {
        assert!(matches!(run(&["--help"]), Ok(Invocation::Help)));
        assert!(matches!(run(&["-h"]), Ok(Invocation::Help)));
        assert!(matches!(run(&["--version"]), Ok(Invocation::Version)));
        assert!(matches!(run(&["-V"]), Ok(Invocation::Version)));
    }

    #[test]
    fn mistakes_are_explained() {
        let cases: [(&[&str], &str); 13] = [
            (&[], "--path <DIR> is required"),
            (&["--path"], "needs a value"),
            (&["--path="], "must not be empty"),
            (&["-p", "a", "-p", "b"], "more than once"),
            (&["-p", "a", "--sync", "sometimes"], "'always' or 'never'"),
            (&["-p", "a", "--flush-bytes", "big"], "must be a size"),
            (&["-p", "a", "--flush-bytes", "4T"], "must be a size"),
            (&["-p", "a", "--flush-bytes", "-1"], "must be a size"),
            (
                &["-p", "a", "--flush-bytes", "99999999999999999999G"],
                "must be a size",
            ),
            (&["-p", "a", "--bloom-fp", "low"], "number or 'off'"),
            (&["-p", "a", "--background=yes"], "takes no value"),
            (&["-p", "a", "--frobnicate"], "unexpected argument"),
            (&["./data"], "unexpected argument"),
        ];
        for (arguments, reason) in cases {
            let message = run(arguments).unwrap_err();
            assert!(message.contains(reason), "{arguments:?}: {message}");
        }
    }
}
