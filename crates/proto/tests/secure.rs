//! Pairing codes and the Noise channel (docs/DESIGN.md §10), over real sockets.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;

use proto::pairing::PairingCode;
use proto::secure::{HandshakeError, Session};
use proto::{Message, Ping, read_message, write_message};

#[test]
fn a_code_survives_display_and_sloppy_typing() {
    let code = PairingCode::generate().unwrap();
    let shown = code.to_string();
    assert_eq!(shown.len(), 26 + 5, "26 characters in groups of 5: {shown}");
    assert_eq!(PairingCode::parse(&shown), Some(code));
    let typed = shown
        .to_lowercase()
        .replace('-', " ")
        .replace('o', "0")
        .replace('i', "1");
    assert_eq!(PairingCode::parse(&typed), Some(code), "typed as {typed}");
}

#[test]
fn malformed_codes_are_refused() {
    let shown = PairingCode::generate().unwrap().to_string();
    assert_eq!(PairingCode::parse(&shown[..shown.len() - 1]), None, "short");
    assert_eq!(PairingCode::parse(&format!("{shown}A")), None, "long");
    assert_eq!(
        PairingCode::parse(&shown.replacen(|c: char| c.is_ascii_alphanumeric(), "!", 1)),
        None
    );
    // Non-ASCII letters must not alias ASCII ones ('Ł' is U+0141).
    assert_eq!(PairingCode::parse(&format!("Ł{}", &shown[1..])), None);
    // 26 × 5 bits is 130; the first character carries only the top 3.
    assert_eq!(PairingCode::parse(&format!("Z{}", "A".repeat(25))), None);
}

#[test]
fn debug_output_never_shows_the_code() {
    let code = PairingCode::generate().unwrap();
    assert!(!format!("{code:?}").contains(&code.to_string()[..5]));
}

/// Runs a responder on a socket; returns the session or error and the
/// plaintext it then reads.
fn serve(
    code: PairingCode,
    prologue: &'static [u8],
) -> (u16, thread::JoinHandle<Result<Message, HandshakeError>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let session = Session::respond(&mut stream, &code, prologue)?;
        let mut reader = session.reader(stream.try_clone().unwrap());
        let message = read_message(&mut reader).unwrap().unwrap();
        let mut writer = session.writer(stream);
        write_message(&mut writer, &message).unwrap();
        Ok(message)
    });
    (port, handle)
}

#[test]
fn matching_codes_carry_messages_both_ways_including_ones_larger_than_a_noise_message() {
    let code = PairingCode::generate().unwrap();
    let (port, server) = serve(code, b"hellos");
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let session = Session::initiate(&mut stream, &code, b"hellos").unwrap();

    let big = Message::Video(proto::Video {
        timestamp_ns: 7,
        keyframe: true,
        catch_up: false,
        data: (0..200_000u32).map(|i| i as u8).collect(),
        alpha: Vec::new(),
    });
    let mut writer = session.writer(stream.try_clone().unwrap());
    write_message(&mut writer, &big).unwrap();
    let mut reader = session.reader(stream);
    let echoed = read_message(&mut reader).unwrap().unwrap();
    assert_eq!(echoed, big);
    assert_eq!(server.join().unwrap().unwrap(), big);
}

#[test]
fn a_wrong_code_is_rejected_on_both_sides() {
    let (port, server) = serve(PairingCode::generate().unwrap(), b"hellos");
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let ours = PairingCode::generate().unwrap();
    assert!(matches!(
        Session::initiate(&mut stream, &ours, b"hellos"),
        Err(HandshakeError::Rejected)
    ));
    assert!(matches!(
        server.join().unwrap(),
        Err(HandshakeError::Rejected)
    ));
}

#[test]
fn tampered_hellos_fail_the_handshake() {
    let code = PairingCode::generate().unwrap();
    let (port, server) = serve(code, b"hellos");
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    assert!(Session::initiate(&mut stream, &code, b"hel1os").is_err());
    assert!(server.join().unwrap().is_err());
}

#[test]
fn a_flipped_ciphertext_bit_is_an_error_not_bad_data() {
    let code = PairingCode::generate().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let session = Session::respond(&mut stream, &code, b"").unwrap();
        let mut encrypted = Vec::new();
        write_message(
            &mut session.writer(&mut encrypted),
            &Message::Ping(Ping { t1: 1 }),
        )
        .unwrap();
        let last = encrypted.len() - 1;
        encrypted[last] ^= 1;
        stream.write_all(&encrypted).unwrap();
    });
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let session = Session::initiate(&mut stream, &code, b"").unwrap();
    server.join().unwrap();
    let mut reader = session.reader(stream);
    let mut buf = [0u8; 8];
    let error = reader.read(&mut buf).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}
