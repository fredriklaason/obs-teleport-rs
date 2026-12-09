//! Golden fixtures: `fixtures/proto/<type>.bin`, one per message type.
//! `UPDATE_FIXTURES=1 cargo test -p proto` rewrites them; a format change must
//! also bump `PROTOCOL_VERSION`, unless it only adds a message type that is
//! sent to peers that ask for it (see the crate docs).

mod support;

use std::fs;
use std::path::PathBuf;

use proto::read_message;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/proto")
}

#[test]
fn every_message_type_encodes_to_its_golden_fixture_and_decodes_back() {
    let update = std::env::var_os("UPDATE_FIXTURES").is_some_and(|v| v == "1");
    for (name, message) in support::golden_messages() {
        let path = fixture_dir().join(format!("{name}.bin"));
        let bytes = support::encoded(&message);
        if update {
            fs::write(&path, &bytes).unwrap();
        }
        let golden = fs::read(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        assert_eq!(
            bytes,
            golden,
            "{name}: encoding differs from {}",
            path.display()
        );

        let mut reader = golden.as_slice();
        assert_eq!(
            read_message(&mut reader).unwrap(),
            Some(message),
            "{name}: fixture decodes differently"
        );
        assert!(
            reader.is_empty(),
            "{name}: fixture holds more than one message"
        );
    }
}
