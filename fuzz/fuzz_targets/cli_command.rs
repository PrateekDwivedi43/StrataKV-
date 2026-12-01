#![no_main]

use libfuzzer_sys::fuzz_target;

// The program's parser, compiled into the fuzzer as it is.
#[allow(dead_code)]
#[path = "../../src/bin/stratakv/command.rs"]
mod command;

use command::{parse, quote, Command};

fuzz_target!(|data: &[u8]| {
    // Any line parses or is refused, without printing raw control characters.
    if let Err(message) = parse(data) {
        assert!(!message.chars().any(char::is_control), "{message:?}");
    }
    // Any bytes can be written in a command and read back unchanged.
    let (key, value) = data.split_at(data.len() / 2);
    let (quoted_key, quoted_value) = (quote(key), quote(value));
    assert!(!quoted_key.chars().chain(quoted_value.chars()).any(char::is_control));
    let line = format!("PUT {quoted_key} {quoted_value}");
    assert_eq!(
        parse(line.as_bytes()),
        Ok(Some(Command::Put {
            key: key.to_vec(),
            value: value.to_vec()
        }))
    );
});
