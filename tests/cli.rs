//! End-to-end tests that run the `stratakv` program.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use strata_kv::StrataKV;

const PROGRAM: &str = env!("CARGO_BIN_EXE_stratakv");

struct Run {
    code: i32,
    out: String,
    err: String,
}

fn run(arguments: &[&str], input: &[u8]) -> Run {
    let mut child = Command::new(PROGRAM)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // The program may exit before reading everything.
    let _ = stdin.write_all(input);
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    Run {
        code: output.status.code().expect("terminated by a signal"),
        out: String::from_utf8(output.stdout).unwrap(),
        err: String::from_utf8(output.stderr).unwrap(),
    }
}

/// Run a script against `dir`.
fn script(dir: &Path, extra: &[&str], input: &str) -> Run {
    let mut arguments = vec!["--path", dir.to_str().unwrap()];
    arguments.extend_from_slice(extra);
    run(&arguments, input.as_bytes())
}

/// A script that must succeed; returns its output.
fn ok(dir: &Path, extra: &[&str], input: &str) -> String {
    let result = script(dir, extra, input);
    assert_eq!(
        (result.code, result.err.as_str()),
        (0, ""),
        "{}",
        result.out
    );
    result.out
}

/// The value of a `STATS` row.
fn stat(output: &str, name: &str) -> String {
    output
        .lines()
        .find_map(|line| line.trim_start().strip_prefix(name))
        .unwrap_or_else(|| panic!("no row {name:?} in\n{output}"))
        .trim()
        .to_string()
}

// -------------------------------------------------------------- the workflow

#[test]
fn create_write_read_delete_flush_compact_and_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");

    let out = ok(
        &dir,
        &[],
        "PUT name Prateek\nPUT city Delhi\nGET name\nGET city\n\
         FLUSH\nDELETE city\nGET city\nFLUSH\nEXIT\n",
    );
    assert_eq!(
        out,
        "OK\nOK\n\"Prateek\"\n\"Delhi\"\nOK: tables on disk: 1\nOK\n(not found)\n\
         OK: tables on disk: 2\n"
    );
    assert!(dir.join("MANIFEST").is_file());

    let out = ok(
        &dir,
        &[],
        "GET name\nGET city\nCOMPACT\nGET name\nGET city\nSTATS\n",
    );
    assert!(
        out.starts_with("\"Prateek\"\n(not found)\nOK: compacted tables: 2 -> 1 ("),
        "{out}"
    );
    assert!(out.contains("old versions dropped: 1; delete markers dropped: 1, kept: 0"));
    assert!(out.contains("\n\"Prateek\"\n(not found)\ndatabase\n"));
    assert_eq!(stat(&out, "tables "), "1");
    assert_eq!(stat(&out, "last sequence"), "3");
    assert_eq!(stat(&out, "compactions"), "1");

    // Reopen once more: everything is still as left.
    assert_eq!(
        ok(&dir, &[], "GET name\nGET city\n"),
        "\"Prateek\"\n(not found)\n"
    );
}

#[test]
fn the_library_reads_what_the_program_wrote() {
    let tmp = tempfile::tempdir().unwrap();
    ok(
        tmp.path(),
        &[],
        "PUT \"two words\" \"\\x00\\xff\\n\"\nPUT \"\" \"\"\nPUT gone x\nDELETE gone\n",
    );
    let db = StrataKV::open(tmp.path(), Default::default()).unwrap();
    assert_eq!(db.get(b"two words").unwrap(), Some(vec![0, 0xFF, b'\n']));
    assert_eq!(db.get(b"").unwrap(), Some(Vec::new()));
    assert_eq!(db.get(b"gone").unwrap(), None);
}

#[test]
fn empty_keys_and_values_are_distinct_from_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let out = ok(
        tmp.path(),
        &[],
        "PUT empty \"\"\nGET empty\nGET never\nPUT \"\" nameless\nGET \"\"\nFLUSH\n",
    );
    assert_eq!(
        out,
        "OK\n\"\"\n(not found)\nOK\n\"nameless\"\nOK: tables on disk: 1\n"
    );
    assert_eq!(
        ok(
            tmp.path(),
            &[],
            "GET empty\nGET \"\"\nDELETE empty\nGET empty\n"
        ),
        "\"\"\n\"nameless\"\nOK\n(not found)\n"
    );
}

#[test]
fn printed_values_can_be_fed_back_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let original = r#""line1\nline2\t\"quoted\" \\ \x1b[31m \xff héllo""#;
    let printed = ok(tmp.path(), &[], &format!("PUT a {original}\nGET a\n"));
    let value = printed.lines().nth(1).unwrap();
    assert!(
        !value.contains('\x1b'),
        "escape sequences must not reach a terminal"
    );
    let again = ok(tmp.path(), &[], &format!("PUT b {value}\nGET b\n"));
    assert_eq!(again.lines().nth(1).unwrap(), value);
    let db = StrataKV::open(tmp.path(), Default::default()).unwrap();
    assert_eq!(db.get(b"a").unwrap(), db.get(b"b").unwrap());
}

#[test]
fn large_values_work_and_oversized_keys_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let value = "v".repeat(2 * 1024 * 1024);
    let out = ok(tmp.path(), &[], &format!("PUT big {value}\nGET big\n"));
    assert_eq!(out, format!("OK\n\"{value}\"\n"));

    let key = "k".repeat(1024 * 1024 + 1);
    let result = script(tmp.path(), &[], &format!("PUT {key} v\n"));
    assert_eq!(result.code, 1);
    assert!(result.err.contains("exceeds maximum"), "{}", result.err);
}

// ------------------------------------------------------------------- scripts

#[test]
fn a_script_stops_at_the_first_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let result = script(tmp.path(), &[], "PUT a 1\nBOGUS\nPUT b 2\n");
    assert_eq!(result.code, 1);
    assert_eq!(result.out, "OK\n");
    assert!(
        result
            .err
            .starts_with("error: line 2: unknown command \"BOGUS\""),
        "{}",
        result.err
    );
    assert_eq!(
        ok(tmp.path(), &[], "GET a\nGET b\n"),
        "\"1\"\n(not found)\n"
    );
}

#[test]
fn keep_going_runs_the_rest_and_still_reports_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let result = script(
        tmp.path(),
        &["--keep-going"],
        "PUT a\nPUT b 2\nGET \"b\nGET b\n",
    );
    assert_eq!(result.code, 1);
    assert_eq!(result.out, "OK\n\"2\"\n");
    assert!(result
        .err
        .contains("error: line 1: wrong number of arguments"));
    assert!(result.err.contains("error: line 3: missing closing quote"));
}

#[test]
fn comments_blank_lines_windows_endings_and_a_byte_order_mark_are_accepted() {
    let tmp = tempfile::tempdir().unwrap();
    let out = ok(
        tmp.path(),
        &[],
        "\u{FEFF}# a script\r\n\r\n   # indented comment\r\nPUT a 1\r\nGET a\r\n",
    );
    assert_eq!(out, "OK\n\"1\"\n");
}

#[test]
fn the_last_line_needs_no_newline_and_exit_ignores_what_follows() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(ok(tmp.path(), &[], "PUT a 1"), "OK\n");
    assert_eq!(ok(tmp.path(), &[], "quit\nPUT a 2\n"), "");
    assert_eq!(ok(tmp.path(), &[], "GET a"), "\"1\"\n");
}

#[test]
fn commands_can_be_given_as_arguments() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().to_str().unwrap();
    let result = run(
        &[
            "--path",
            path,
            "-c",
            "PUT greeting \"hello world\"",
            "-c",
            "GET greeting",
        ],
        b"PUT ignored 1\n",
    );
    assert_eq!(result.code, 0, "{}", result.err);
    assert_eq!(result.out, "OK\n\"hello world\"\n");
    assert_eq!(ok(tmp.path(), &[], "GET ignored\n"), "(not found)\n");

    let result = run(&["--path", path, "-c", "NOPE", "-c", "PUT x y"], b"");
    assert_eq!((result.code, result.out.as_str()), (1, ""));
}

// ------------------------------------------------------------------- options

#[test]
fn options_change_how_the_engine_runs() {
    let tmp = tempfile::tempdir().unwrap();
    // Every write fills the MemTable, so every write makes a table.
    let out = ok(
        tmp.path(),
        &["--flush-bytes", "1", "--bloom-fp=off", "--sync", "never"],
        "PUT a 1\nPUT b 2\nPUT c 3\nSTATS\n",
    );
    assert_eq!(stat(&out, "tables "), "3");
    assert_eq!(stat(&out, "table filter memory bytes"), "0");
    assert_eq!(stat(&out, "sync"), "never");

    let out = ok(
        tmp.path(),
        &["--flush-bytes", "1", "--auto-compaction", "--background"],
        "PUT d 4\nPUT e 5\nFLUSH\nGET a\nSTATS\n",
    );
    assert_eq!(stat(&out, "background work"), "on");
    assert_eq!(stat(&out, "auto compaction"), "on");
    assert_eq!(stat(&out, "last error"), "none");
    assert!(out.contains("\"1\""));
    assert_eq!(
        ok(tmp.path(), &[], "GET a\nGET e\nCOMPACT STEP\n")
            .lines()
            .count(),
        3
    );
}

#[test]
fn compact_explains_when_there_is_nothing_to_do() {
    let tmp = tempfile::tempdir().unwrap();
    let out = ok(tmp.path(), &[], "COMPACT\nCOMPACT STEP\nFLUSH\n");
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].contains("there are no tables"));
    assert!(lines[1].contains("selection policy"));
    assert_eq!(lines[2], "OK: tables on disk: 0");
}

#[test]
fn paths_with_spaces_and_non_ascii_names_work() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("my data ✓").join("nested");
    ok(&dir, &[], "PUT a 1\n");
    assert_eq!(ok(&dir, &[], "GET a\n"), "\"1\"\n");
}

// -------------------------------------------------------------------- errors

#[test]
fn argument_mistakes_exit_with_status_2_and_touch_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    let path = dir.to_str().unwrap();
    for arguments in [
        &[][..],
        &["--path"],
        &["--path", path, "--sync", "sometimes"],
        &["--path", path, "--what"],
    ] {
        let result = run(arguments, b"PUT a 1\n");
        assert_eq!(result.code, 2, "{arguments:?}");
        assert!(result.out.is_empty());
        assert!(
            result.err.contains("Try 'stratakv --help'"),
            "{}",
            result.err
        );
    }
    assert!(!dir.exists());
}

#[test]
fn open_failures_are_explained_with_status_1() {
    let tmp = tempfile::tempdir().unwrap();

    let missing = tmp.path().join("missing");
    let result = script(&missing, &["--must-exist"], "");
    assert_eq!(result.code, 1);
    assert!(
        result.err.contains("there is no database directory"),
        "{}",
        result.err
    );
    assert!(!missing.exists());

    let file = tmp.path().join("file");
    fs::write(&file, "x").unwrap();
    let result = script(&file, &[], "");
    assert_eq!(result.code, 1);
    assert!(result.err.contains("is not a directory"), "{}", result.err);

    let result = script(&tmp.path().join("bad"), &["--bloom-fp", "7"], "");
    assert_eq!(result.code, 1);
    assert!(
        result.err.contains("invalid configuration"),
        "{}",
        result.err
    );
}

#[test]
fn a_damaged_database_is_reported_and_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    ok(tmp.path(), &[], "PUT a 1\nFLUSH\n");
    let manifest = tmp.path().join("MANIFEST");
    let mut bytes = fs::read(&manifest).unwrap();
    bytes[10] ^= 0xFF;
    fs::write(&manifest, &bytes).unwrap();

    let result = script(tmp.path(), &[], "GET a\n");
    assert_eq!(result.code, 1);
    assert!(result.out.is_empty());
    assert!(result.err.contains("corruption"), "{}", result.err);
    assert!(result.err.contains("Back up the database directory"));
    assert_eq!(fs::read(&manifest).unwrap(), bytes);
}

/// Start a session and wait until it has acknowledged a write.
fn running_session(dir: &Path) -> (Child, std::process::ChildStdin) {
    let mut child = Command::new(PROGRAM)
        .args(["--path", dir.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"PUT held yes\n").unwrap();
    let mut reply = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut reply)
        .unwrap();
    assert_eq!(
        reply, "OK\n",
        "each reply is sent as soon as its command is done"
    );
    (child, stdin)
}

#[test]
fn a_second_program_cannot_use_an_open_database() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut first, stdin) = running_session(tmp.path());

    let second = script(tmp.path(), &[], "GET held\n");
    assert_eq!(second.code, 1);
    assert!(second.err.contains("locked"), "{}", second.err);

    drop(stdin); // end of input closes the first session
    assert!(first.wait().unwrap().success());
    assert_eq!(ok(tmp.path(), &[], "GET held\n"), "\"yes\"\n");
}

#[test]
fn acknowledged_writes_survive_killing_the_program() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut child, _stdin) = running_session(tmp.path());
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(ok(tmp.path(), &[], "GET held\n"), "\"yes\"\n");
}

#[test]
fn a_closed_output_pipe_ends_the_program_quietly() {
    let tmp = tempfile::tempdir().unwrap();
    let mut child = Command::new(PROGRAM)
        .args(["--path", tmp.path().to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let mut stdin = child.stdin.take().unwrap();
    let _ = stdin.write_all(&b"PUT a 1\nGET a\n".repeat(1000));
    drop(stdin);
    let mut errors = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut errors)
        .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(1));
    assert_eq!(errors, "");
    // The database was closed properly and holds the write.
    assert_eq!(ok(tmp.path(), &[], "GET a\n"), "\"1\"\n");
}

// ---------------------------------------------------------- help and examples

#[test]
fn help_and_version_describe_the_program() {
    let help = run(&["--help"], b"");
    assert_eq!(help.code, 0);
    for expected in [
        "USAGE:",
        "--path <DIR>",
        "--sync",
        "EXIT STATUS:",
        "EXAMPLES:",
    ] {
        assert!(help.out.contains(expected), "{expected}");
    }
    let version = run(&["--version"], b"");
    assert_eq!(
        version.out,
        concat!("stratakv ", env!("CARGO_PKG_VERSION"), "\n")
    );

    let tmp = tempfile::tempdir().unwrap();
    let out = ok(tmp.path(), &[], "HELP\nHELP compact\n");
    assert!(out.contains("PUT <key> <value>"));
    assert!(out.contains("COMPACT STEP performs at most one merge"));
}

#[test]
fn the_example_scripts_produce_the_documented_output() {
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/cli");
    let tmp = tempfile::tempdir().unwrap();
    // Checked-out text may have Windows line endings.
    let read = |name: &str| {
        fs::read_to_string(examples.join(name))
            .unwrap()
            .replace("\r\n", "\n")
    };
    for name in ["quickstart", "reopen"] {
        let out = ok(tmp.path(), &[], &read(&format!("{name}.stratakv")));
        assert_eq!(out, read(&format!("{name}.out")), "{name}");
    }
}
