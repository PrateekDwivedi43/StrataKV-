//! `stratakv`: a command-line interface to a StrataKV database.
//!
//! This program only parses input and prints results. All storage behaviour is
//! the `strata_kv` library's.

#![forbid(unsafe_code)]

mod args;
mod command;
mod session;

use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

use strata_kv::{Error, StrataKV};

use args::{Config, Invocation};
use session::{Line, Mode};

const FAILURE: u8 = 1;
const USAGE_ERROR: u8 = 2;

fn main() -> ExitCode {
    match args::parse(std::env::args_os().skip(1)) {
        Ok(Invocation::Help) => print(args::USAGE),
        Ok(Invocation::Version) => print(concat!("stratakv ", env!("CARGO_PKG_VERSION"), "\n")),
        Ok(Invocation::Run(config)) => run(*config),
        Err(message) => {
            report(&format!("{message}\nTry 'stratakv --help'."));
            ExitCode::from(USAGE_ERROR)
        }
    }
}

fn print(text: &str) -> ExitCode {
    // A closed pipe (for example `| head`) is not an error here.
    let _ = io::stdout().write_all(text.as_bytes());
    ExitCode::SUCCESS
}

fn report(message: &str) {
    // Nothing useful can be done if standard error is unavailable.
    let _ = writeln!(io::stderr(), "error: {message}");
}

fn run(config: Config) -> ExitCode {
    let db = match StrataKV::open(&config.path, config.options.clone()) {
        Ok(db) => db,
        Err(err) => {
            let message = match &err {
                Error::InvalidConfig(_)
                    if !config.options.create_if_missing && !config.path.exists() =>
                {
                    format!(
                        "there is no database directory at {} (omit --must-exist to create it)",
                        config.path.display()
                    )
                }
                _ => session::explain(&err),
            };
            report(&format!("cannot open the database: {message}"));
            return ExitCode::from(FAILURE);
        }
    };

    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    let mut errors = io::stderr();
    let outcome = if config.commands.is_empty() {
        let mode = if stdin.is_terminal() {
            Mode::Interactive
        } else {
            Mode::Script {
                keep_going: config.keep_going,
            }
        };
        let greeting = if mode == Mode::Interactive {
            greet(&db, &mut out)
        } else {
            Ok(())
        };
        greeting.and_then(|()| {
            let input = session::lines(stdin.lock());
            session::run(&db, &config.options, input, mode, &mut out, &mut errors)
        })
    } else {
        let input = config.commands.into_iter().map(|c| Ok(Line::Text(c)));
        let mode = Mode::Script {
            keep_going: config.keep_going,
        };
        session::run(&db, &config.options, input, mode, &mut out, &mut errors)
    };

    // Close whatever happened above, so that acknowledged writes are synced.
    let closed = db.close();
    let mut succeeded = match outcome {
        Ok(succeeded) => succeeded,
        Err(err) => {
            // The reader of a pipe going away needs no message.
            if err.kind() != io::ErrorKind::BrokenPipe {
                report(&format!("input or output failed: {err}"));
            }
            false
        }
    };
    if let Err(err) = closed {
        report(&format!(
            "the database did not close cleanly: {}",
            session::explain(&err)
        ));
        succeeded = false;
    }
    if succeeded {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(FAILURE)
    }
}

fn greet(db: &StrataKV, out: &mut impl Write) -> io::Result<()> {
    let recovery = db.recovery_info();
    writeln!(
        out,
        "StrataKV {} at {}",
        env!("CARGO_PKG_VERSION"),
        db.path().display()
    )?;
    if recovery.torn_tail_bytes_discarded > 0 {
        writeln!(
            out,
            "Recovered after an interrupted write: removed {} incomplete bytes from the log.",
            recovery.torn_tail_bytes_discarded
        )?;
    }
    writeln!(out, "Type HELP for commands, EXIT to leave.")
}
