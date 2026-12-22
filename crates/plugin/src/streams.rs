//! The streams discovery has found on the network.

use engine::proto::announce::Auth;

/// One sender on the network, as the Stream lists show it.
pub struct Stream {
    pub id: String,
    pub name: String,
    /// Its name, what it lacks and its address.
    pub label: String,
    /// It asks receivers for a pairing code.
    pub paired: bool,
    pub has_video: bool,
}

/// Every sender discovery knows, sorted by label.
pub fn found() -> Vec<Stream> {
    let Some(discovery) = crate::discovery() else {
        return Vec::new();
    };
    let mut streams: Vec<Stream> = discovery
        .peers()
        .into_iter()
        .map(|peer| {
            let what = match (peer.announce.has_video, peer.announce.has_audio) {
                (true, false) => " (video)",
                (false, true) => " (audio)",
                _ => "",
            };
            let addr = peer
                .socket_addrs()
                .first()
                .map(|a| format!(" — {a}"))
                .unwrap_or_default();
            Stream {
                label: format!("{}{what}{addr}", peer.announce.name),
                id: peer.announce.id,
                name: peer.announce.name,
                paired: peer.announce.auth == Auth::Paired,
                has_video: peer.announce.has_video,
            }
        })
        .collect();
    streams.sort_by(|a, b| (&a.label, &a.id).cmp(&(&b.label, &b.id)));
    streams
}
