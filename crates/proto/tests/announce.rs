//! mDNS TXT records for sender discovery.

use proto::announce::{Announce, AnnounceError, Auth};
use proto::{Codec, PROTOCOL_VERSION};

fn sample() -> Announce {
    Announce {
        id: "3f6c2a9e-sender".into(),
        name: "Studio PC".into(),
        protocol: PROTOCOL_VERSION,
        auth: Auth::Open,
        codecs: vec![Codec::Jpeg],
        has_audio: true,
        has_video: true,
        version: "0.1.0".into(),
    }
}

#[test]
fn announce_round_trips_through_txt_pairs() {
    for announce in [
        sample(),
        Announce {
            auth: Auth::Paired,
            has_audio: false,
            codecs: Vec::new(),
            ..sample()
        },
    ] {
        assert_eq!(Announce::from_txt(announce.to_txt()), Ok(announce));
    }
}

#[test]
fn unknown_keys_are_ignored() {
    let mut txt = sample().to_txt();
    txt.insert(0, ("future", "anything".into()));
    txt.push(("streams", "hevc,jpeg".into()));
    assert_eq!(Announce::from_txt(txt), Ok(sample()));
}

#[test]
fn unknown_codec_names_are_dropped() {
    let txt = sample().to_txt().into_iter().map(|(key, value)| {
        if key == "codecs" {
            (key, "hevc, jpeg,av2,vvc".to_owned())
        } else {
            (key, value)
        }
    });
    assert_eq!(
        Announce::from_txt(txt).unwrap().codecs,
        [Codec::Hevc, Codec::Jpeg]
    );
}

#[test]
fn record_without_an_id_is_rejected() {
    let txt = sample()
        .to_txt()
        .into_iter()
        .filter(|(key, _)| *key != "id");
    assert_eq!(Announce::from_txt(txt), Err(AnnounceError::Missing("id")));
}

#[test]
fn name_too_long_for_one_txt_string_is_cut_at_a_character_boundary() {
    let announce = Announce {
        name: "é".repeat(200),
        ..sample()
    };
    let (_, name) = announce
        .to_txt()
        .into_iter()
        .find(|(key, _)| *key == "name")
        .unwrap();
    assert!("name=".len() + name.len() <= 255);
    assert!(announce.name.starts_with(&name));
}
