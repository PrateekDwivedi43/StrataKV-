//! Parsing command lines and printing keys and values.
//!
//! Keys and values are bytes. An argument is either a bare word (taken
//! literally) or a double-quoted string with escapes, which is how to write
//! spaces, empty values and arbitrary bytes.

use std::fmt::Write as _;

/// A parsed command.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Put { key: Vec<u8>, value: Vec<u8> },
    Get { key: Vec<u8> },
    Delete { key: Vec<u8> },
    Flush,
    Compact(CompactScope),
    Stats,
    Help(Option<Topic>),
    Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactScope {
    /// Merge every table.
    All,
    /// One merge chosen by the engine's selection policy.
    Step,
}

/// Commands that have a help page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Topic {
    Put,
    Get,
    Delete,
    Flush,
    Compact,
    Stats,
    Help,
    Exit,
}

impl Topic {
    pub fn from_name(name: &[u8]) -> Option<Self> {
        let topic = match name.to_ascii_uppercase().as_slice() {
            b"PUT" => Self::Put,
            b"GET" => Self::Get,
            b"DELETE" => Self::Delete,
            b"FLUSH" => Self::Flush,
            b"COMPACT" => Self::Compact,
            b"STATS" => Self::Stats,
            b"HELP" => Self::Help,
            b"EXIT" | b"QUIT" => Self::Exit,
            _ => return None,
        };
        Some(topic)
    }

    pub fn usage(self) -> &'static str {
        match self {
            Self::Put => "PUT <key> <value>",
            Self::Get => "GET <key>",
            Self::Delete => "DELETE <key>",
            Self::Flush => "FLUSH",
            Self::Compact => "COMPACT [STEP]",
            Self::Stats => "STATS",
            Self::Help => "HELP [command]",
            Self::Exit => "EXIT",
        }
    }
}

/// Parse one line. `Ok(None)` for a blank line or a comment (a line whose first
/// non-blank character is `#`).
pub fn parse(line: &[u8]) -> Result<Option<Command>, String> {
    if line.trim_ascii_start().starts_with(b"#") {
        return Ok(None);
    }
    let mut words = tokenize(line)?.into_iter();
    let Some(name) = words.next() else {
        return Ok(None);
    };
    let Some(topic) = Topic::from_name(&name) else {
        return Err(format!(
            "unknown command {}; type HELP for the list",
            quote(&name)
        ));
    };
    let arguments: Vec<Vec<u8>> = words.collect();
    let wrong_count = || {
        let hint = if arguments.len() > 1 {
            "; put double quotes around an argument that contains spaces"
        } else {
            ""
        };
        format!(
            "wrong number of arguments ({}); usage: {}{hint}",
            arguments.len(),
            topic.usage()
        )
    };

    let command = match (topic, arguments.as_slice()) {
        (Topic::Put, [key, value]) => Command::Put {
            key: key.clone(),
            value: value.clone(),
        },
        (Topic::Get, [key]) => Command::Get { key: key.clone() },
        (Topic::Delete, [key]) => Command::Delete { key: key.clone() },
        (Topic::Flush, []) => Command::Flush,
        (Topic::Compact, []) => Command::Compact(CompactScope::All),
        (Topic::Compact, [scope]) if scope.eq_ignore_ascii_case(b"STEP") => {
            Command::Compact(CompactScope::Step)
        }
        (Topic::Compact, [_]) => {
            return Err(format!("usage: {}", topic.usage()));
        }
        (Topic::Stats, []) => Command::Stats,
        (Topic::Help, []) => Command::Help(None),
        (Topic::Help, [about]) => match Topic::from_name(about) {
            Some(about) => Command::Help(Some(about)),
            None => return Err(format!("no help for unknown command {}", quote(about))),
        },
        (Topic::Exit, []) => Command::Exit,
        _ => return Err(wrong_count()),
    };
    Ok(Some(command))
}

/// Split a line into arguments.
fn tokenize(line: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let mut words = Vec::new();
    let mut rest = line;
    loop {
        rest = rest.trim_ascii_start();
        match rest.first() {
            None => return Ok(words),
            Some(b'"') => {
                let (word, after) = quoted(&rest[1..])?;
                if after.first().is_some_and(|b| !b.is_ascii_whitespace()) {
                    return Err("a closing quote must be followed by a space".into());
                }
                words.push(word);
                rest = after;
            }
            Some(_) => {
                let end = rest
                    .iter()
                    .position(u8::is_ascii_whitespace)
                    .unwrap_or(rest.len());
                let (word, after) = rest.split_at(end);
                if word.contains(&b'"') {
                    return Err(
                        "a quote inside a bare word; quote the whole argument and write \\\" for a quote"
                            .into(),
                    );
                }
                words.push(word.to_vec());
                rest = after;
            }
        }
    }
}

/// Read a quoted string whose opening quote has been consumed. Returns the bytes
/// and what follows the closing quote.
fn quoted(mut rest: &[u8]) -> Result<(Vec<u8>, &[u8]), String> {
    let mut word = Vec::new();
    loop {
        match rest {
            [] => return Err("missing closing quote".into()),
            [b'"', after @ ..] => return Ok((word, after)),
            [b'\\', escape, after @ ..] => {
                rest = after;
                word.push(match escape {
                    b'"' => b'"',
                    b'\\' => b'\\',
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'0' => 0,
                    b'x' => {
                        let [high, low, after @ ..] = rest else {
                            return Err("\\x needs two hexadecimal digits".into());
                        };
                        rest = after;
                        match (hex(*high), hex(*low)) {
                            (Some(high), Some(low)) => high * 16 + low,
                            _ => return Err("\\x needs two hexadecimal digits".into()),
                        }
                    }
                    other => {
                        return Err(format!(
                            "unknown escape \\{}; use \\\\ for a backslash",
                            char::from(*other).escape_default()
                        ))
                    }
                });
            }
            [b'\\'] => return Err("missing closing quote".into()),
            [byte, after @ ..] => {
                word.push(*byte);
                rest = after;
            }
        }
    }
}

fn hex(digit: u8) -> Option<u8> {
    char::from(digit).to_digit(16).map(|d| d as u8)
}

/// Characters that could rewrite or disguise terminal output.
fn is_unsafe_to_print(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

/// Render bytes as a quoted string that [`parse`] reads back exactly. Readable
/// UTF-8 is kept; control characters and other bytes are escaped, so stored data
/// cannot send escape sequences to the terminal.
pub fn quote(bytes: &[u8]) -> String {
    let mut out = String::from("\"");
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\0' => out.push_str("\\0"),
                c if is_unsafe_to_print(c) => {
                    let mut buffer = [0u8; 4];
                    for byte in c.encode_utf8(&mut buffer).bytes() {
                        push_hex(&mut out, byte);
                    }
                }
                c => out.push(c),
            }
        }
        for &byte in chunk.invalid() {
            push_hex(&mut out, byte);
        }
    }
    out.push('"');
    out
}

fn push_hex(out: &mut String, byte: u8) {
    // Writing to a String cannot fail.
    let _ = write!(out, "\\x{byte:02x}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(line: &str) -> Command {
        parse(line.as_bytes()).unwrap().unwrap()
    }

    fn error(line: &str) -> String {
        parse(line.as_bytes()).unwrap_err()
    }

    fn put(key: &[u8], value: &[u8]) -> Command {
        Command::Put {
            key: key.to_vec(),
            value: value.to_vec(),
        }
    }

    #[test]
    fn parses_every_command_in_any_letter_case() {
        assert_eq!(command("PUT name Prateek"), put(b"name", b"Prateek"));
        assert_eq!(
            command("get name"),
            Command::Get {
                key: b"name".to_vec()
            }
        );
        assert_eq!(
            command("Delete name"),
            Command::Delete {
                key: b"name".to_vec()
            }
        );
        assert_eq!(command("flush"), Command::Flush);
        assert_eq!(command("COMPACT"), Command::Compact(CompactScope::All));
        assert_eq!(
            command("compact step"),
            Command::Compact(CompactScope::Step)
        );
        assert_eq!(command("STATS"), Command::Stats);
        assert_eq!(command("help"), Command::Help(None));
        assert_eq!(command("help PUT"), Command::Help(Some(Topic::Put)));
        assert_eq!(command("exit"), Command::Exit);
        assert_eq!(command("QUIT"), Command::Exit);
    }

    #[test]
    fn keys_keep_their_case_and_whitespace_is_flexible() {
        assert_eq!(command("  put\t Name   VALUE \r"), put(b"Name", b"VALUE"));
    }

    #[test]
    fn quoting_expresses_empty_spaced_and_binary_data() {
        assert_eq!(command(r#"PUT k """#), put(b"k", b""));
        assert_eq!(command(r#"PUT "" v"#), put(b"", b"v"));
        assert_eq!(command(r#"PUT "a b" " c  d ""#), put(b"a b", b" c  d "));
        assert_eq!(
            command(r#"PUT k "\"\\\n\r\t\0\x00\xfF""#),
            put(b"k", &[b'"', b'\\', b'\n', b'\r', b'\t', 0, 0, 0xFF])
        );
        // Bare words are literal, including backslashes and '#'.
        assert_eq!(command(r"PUT C:\tmp #1"), put(br"C:\tmp", b"#1"));
        assert_eq!(command(r#"PUT k "x # y""#), put(b"k", b"x # y"));
    }

    #[test]
    fn blank_lines_and_comments_are_ignored() {
        for line in [
            "",
            "   ",
            "\r",
            "# a comment",
            "   # PUT a b",
            "#\"unbalanced",
        ] {
            assert_eq!(parse(line.as_bytes()).unwrap(), None, "{line:?}");
        }
    }

    #[test]
    fn rejects_malformed_input_with_a_reason() {
        for (line, reason) in [
            ("FOO", "unknown command"),
            ("PUT k", "usage: PUT <key> <value>"),
            ("PUT name Prateek Dwivedi", "double quotes"),
            ("GET", "usage: GET <key>"),
            ("GET a b", "usage: GET <key>"),
            ("FLUSH now", "usage: FLUSH"),
            ("COMPACT everything", "usage: COMPACT"),
            ("STATS x", "usage: STATS"),
            ("EXIT 1", "usage: EXIT"),
            ("HELP frobnicate", "no help"),
            (r#"PUT k "open"#, "missing closing quote"),
            (r#"PUT k "ends\"#, "missing closing quote"),
            (r#"PUT k "a"b"#, "followed by a space"),
            (r#"PUT k a"b"#, "quote inside a bare word"),
            (r#"PUT k "\q""#, "unknown escape"),
            (r#"PUT k "\x1""#, "hexadecimal"),
            (r#"PUT k "\xzz""#, "hexadecimal"),
        ] {
            let message = error(line);
            assert!(message.contains(reason), "{line:?}: {message}");
        }
    }

    #[test]
    fn an_unprintable_command_name_is_escaped_in_the_error() {
        let message = parse(b"\x1b[2J").unwrap_err();
        assert!(!message.contains('\x1b'), "{message:?}");
    }

    #[test]
    fn printed_values_hide_control_and_disguising_characters() {
        assert_eq!(quote(b"Prateek"), "\"Prateek\"");
        assert_eq!(quote(b""), "\"\"");
        assert_eq!(quote("héllo ✓".as_bytes()), "\"héllo ✓\"");
        assert_eq!(quote(b"\x1b[31m"), "\"\\x1b[31m\"");
        assert_eq!(quote("\u{202E}".as_bytes()), "\"\\xe2\\x80\\xae\"");
        assert_eq!(quote("\u{9b}".as_bytes()), "\"\\xc2\\x9b\"");
        assert_eq!(quote(&[0xff, b'a']), "\"\\xffa\"");
    }

    #[test]
    fn printed_values_can_be_typed_back() {
        let mut samples: Vec<Vec<u8>> = (0..=255u8).map(|b| vec![b]).collect();
        samples.push((0..=255u8).collect());
        samples.push("mixed \"text\" \\ \u{202E} ✓\n".into());
        // Pseudo-random byte strings.
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for length in 0..400 {
            samples.push(
                (0..length % 37)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        state as u8
                    })
                    .collect(),
            );
        }
        for bytes in samples {
            let line = format!("PUT {} {}", quote(&bytes), quote(&bytes));
            assert!(
                line.chars().all(|c| !c.is_control()),
                "control character in {line:?}"
            );
            assert_eq!(command(&line), put(&bytes, &bytes), "{line}");
        }
    }
}
