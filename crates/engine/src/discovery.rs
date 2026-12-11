//! LAN discovery over mDNS-SD (docs/DESIGN.md §5, decision D6).
//!
//! One [`Discovery`] per OBS process: it owns the mDNS daemon thread and a
//! browse thread. The plugin creates it at module load and drops it at module
//! unload, so no thread outlives the plugin's code.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use proto::announce::{Announce, SERVICE_TYPE};

const POLL: Duration = Duration::from_millis(200);
const UNREGISTER_WAIT: Duration = Duration::from_millis(500);

/// A sender seen on the network.
#[derive(Clone, Debug, PartialEq)]
pub struct Peer {
    pub announce: Announce,
    /// Where it was announced, at its port. An IPv6 link-local address
    /// carries the scope id of the local interface it was heard on, which
    /// it needs to be reached.
    pub addresses: Vec<SocketAddr>,
    pub port: u16,
}

impl Peer {
    /// Its addresses, the kind people recognise first: routable IPv4, then
    /// IPv4 link-local, routable IPv6, IPv6 link-local. The receiver tries
    /// them all at once and ranks the paths that answer; this order is for
    /// showing one.
    pub fn socket_addrs(&self) -> Vec<SocketAddr> {
        let mut addrs = self.addresses.clone();
        addrs.sort_by_key(|a| (!a.is_ipv4(), is_link_local(a.ip()), *a));
        addrs
    }
}

/// Whether `ip` is link-local (169.254.0.0/16 or fe80::/10): the addresses
/// a bare cable between two PCs gets with no DHCP server.
pub fn is_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => is_link_local_v6(v6),
    }
}

fn is_link_local_v6(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

/// A resolved address as a socket address: an IPv6 link-local one gets the
/// index of the interface it was heard on as its scope id, or is useless
/// (`None`) without one.
fn socket_addr(ip: &mdns_sd::ScopedIp, port: u16) -> Option<SocketAddr> {
    match ip {
        mdns_sd::ScopedIp::V4(v4) => Some(SocketAddr::new(IpAddr::V4(*v4.addr()), port)),
        mdns_sd::ScopedIp::V6(v6) => scoped(*v6.addr(), v6.scope_id().index, port),
        _ => None,
    }
}

/// An IPv6 socket address; a link-local one keeps `scope` (0 is none).
fn scoped(ip: Ipv6Addr, scope: u32, port: u16) -> Option<SocketAddr> {
    if !is_link_local_v6(ip) {
        return Some(SocketAddrV6::new(ip, port, 0, 0).into());
    }
    (scope != 0).then(|| SocketAddrV6::new(ip, port, 0, scope).into())
}

/// The process-wide mDNS browser and announcer.
pub struct Discovery {
    daemon: ServiceDaemon,
    peers: Arc<Mutex<Peers>>,
    stop: Arc<AtomicBool>,
    browser: Mutex<Option<JoinHandle<()>>>,
}

/// Most announced records kept: far more senders than any network has.
const MAX_RECORDS: usize = 256;
/// Most addresses kept per record. Each is tried on its own thread at
/// every connection attempt; a PC with many adapters has a dozen or two.
const MAX_ADDRESSES: usize = 32;

/// Announced records by instance name, newest first per sender id.
#[derive(Default)]
struct Peers {
    resolved: u64,
    by_name: HashMap<String, (u64, Peer)>,
}

impl Peers {
    fn resolved(&mut self, fullname: String, peer: Peer) {
        self.resolved += 1;
        // A LAN flooded with announcements keeps its newest records, not
        // every one ever seen.
        if self.by_name.len() >= MAX_RECORDS
            && !self.by_name.contains_key(&fullname)
            && let Some(oldest) = self
                .by_name
                .iter()
                .min_by_key(|(_, (seq, _))| *seq)
                .map(|(name, _)| name.clone())
        {
            self.by_name.remove(&oldest);
        }
        self.by_name.insert(fullname, (self.resolved, peer));
    }

    fn removed(&mut self, fullname: &str) {
        self.by_name.remove(fullname);
    }

    /// One peer per sender id, from its most recently resolved record. A
    /// restarted sender announces under a new name (from its port) while
    /// the old one is answered until its goodbye expires. One from 1.2.2 or
    /// earlier renames its announcement ("<id> (2)"), and the old name may
    /// still resolve, to the old port or the new one, until it expires.
    fn current(&self) -> Vec<Peer> {
        let mut newest: HashMap<&str, &(u64, Peer)> = HashMap::new();
        for record in self.by_name.values() {
            let id = record.1.announce.id.as_str();
            if newest.get(id).is_none_or(|kept| kept.0 < record.0) {
                newest.insert(id, record);
            }
        }
        newest.into_values().map(|(_, peer)| peer.clone()).collect()
    }
}

impl Discovery {
    pub fn new() -> io::Result<Discovery> {
        let daemon = ServiceDaemon::new().map_err(io::Error::other)?;
        let events = daemon.browse(SERVICE_TYPE).map_err(io::Error::other)?;
        let peers = Arc::new(Mutex::new(Peers::default()));
        let stop = Arc::new(AtomicBool::new(false));

        let browser = {
            let (peers, stop) = (peers.clone(), stop.clone());
            std::thread::Builder::new()
                .name("teleport-discovery".into())
                .spawn(move || browse(events, peers, stop))?
        };

        Ok(Discovery {
            daemon,
            peers,
            stop,
            browser: Mutex::new(Some(browser)),
        })
    }

    /// Every sender currently announced, sorted by name then id.
    pub fn peers(&self) -> Vec<Peer> {
        let mut peers = lock(&self.peers).current();
        peers.sort_by(|a, b| {
            (&a.announce.name, &a.announce.id).cmp(&(&b.announce.name, &b.announce.id))
        });
        peers
    }

    /// The sender with this id, if announced.
    pub fn find(&self, id: &str) -> Option<Peer> {
        lock(&self.peers)
            .current()
            .into_iter()
            .find(|p| p.announce.id == id)
    }

    /// Announces a sender until the returned guard drops: on every interface,
    /// or with `only` just on the interface that has that address (mdns-sd
    /// announces an explicit address only where it is valid).
    pub fn announce(
        &self,
        announce: &Announce,
        port: u16,
        only: Option<IpAddr>,
    ) -> io::Result<Announcer> {
        // Each start of a sender gets its own instance and host name, from
        // its port. OBS restarts a sender under the same id on a new port
        // whenever its codec changes. Under the same names, the new records
        // would match the old ones but for the SRV port: the old one's
        // goodbyes (sent twice, the second 120 ms after the first) would
        // mark them expiring, and mdns-sd's one-multicast-per-second limit
        // would strip them from the new one's first announcement. A
        // receiver then got no event for the new port and could keep
        // listing the old one. Receivers keep one entry per sender id.
        let instance = instance_name(&announce.id, port);
        let host = format!("obs-teleport-rs-{}-{port}.local.", short(&announce.id));
        let properties: Vec<(&str, String)> = announce.to_txt();
        let info = match only {
            Some(ip) => ServiceInfo::new(SERVICE_TYPE, &instance, &host, ip, port, &properties[..])
                .map_err(io::Error::other)?,
            None => ServiceInfo::new(SERVICE_TYPE, &instance, &host, (), port, &properties[..])
                .map_err(io::Error::other)?
                .enable_addr_auto(),
        };
        // No probing: the instance name identifies the sender and a port this sender
        // holds, so no other sender claims it.
        let mut info = info;
        info.set_requires_probe(false);
        let fullname = info.get_fullname().to_owned();
        self.daemon.register(info).map_err(io::Error::other)?;
        Ok(Announcer {
            daemon: self.daemon.clone(),
            fullname,
        })
    }

    /// Stops browsing and the mDNS daemon and joins their threads. Idempotent.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(browser) = lock(&self.browser).take() {
            let _ = self.daemon.stop_browse(SERVICE_TYPE);
            let _ = browser.join();
            if let Ok(status) = self.daemon.shutdown() {
                let _ = status.recv_timeout(Duration::from_secs(1));
            }
        }
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Keeps a sender announced; unregisters on drop.
pub struct Announcer {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Drop for Announcer {
    fn drop(&mut self) {
        if let Ok(status) = self.daemon.unregister(&self.fullname) {
            let _ = status.recv_timeout(UNREGISTER_WAIT);
        }
    }
}

fn browse(
    events: mdns_sd::Receiver<ServiceEvent>,
    peers: Arc<Mutex<Peers>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Acquire) {
        let event = match events.recv_timeout(POLL) {
            Ok(event) => event,
            Err(mdns_sd::RecvTimeoutError::Timeout) => continue,
            Err(mdns_sd::RecvTimeoutError::Disconnected) => break,
        };
        // A panic costs this event, not discovery (docs/DESIGN.md D7): the
        // Stream list keeps updating.
        let handled =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(event, &peers)));
        if handled.is_err() {
            log::error!("discovery skipped an announcement after a panic");
        }
    }
}

/// Records one browse event.
fn handle(event: ServiceEvent, peers: &Mutex<Peers>) {
    match event {
        ServiceEvent::ServiceResolved(service) => {
            let txt = service
                .txt_properties
                .iter()
                .map(|p| (p.key().to_owned(), p.val_str().to_owned()));
            let Ok(announce) = Announce::from_txt(txt) else {
                return;
            };
            let mut addresses: Vec<SocketAddr> = service
                .addresses
                .iter()
                .filter_map(|a| socket_addr(a, service.port))
                .collect();
            addresses.sort();
            addresses.dedup();
            addresses.truncate(MAX_ADDRESSES);
            lock(peers).resolved(
                service.fullname.clone(),
                Peer {
                    announce,
                    addresses,
                    port: service.port,
                },
            );
        }
        ServiceEvent::ServiceRemoved(_, fullname) => {
            lock(peers).removed(&fullname);
        }
        _ => {}
    }
}

/// DNS labels have 63 bytes. Hash the entire id for extra canvases
/// (two UUIDs), keeping the full id in TXT and Hello for saved sources.
fn instance_name(id: &str, port: u16) -> String {
    if id.len() <= 57 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return format!("{id}-{port}");
    }
    format!("rs-{}-{port}", &blake3::hash(id.as_bytes()).to_hex()[..32])
}

fn short(id: &str) -> String {
    id.chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .collect()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A local network interface address the user can pin a sender or receiver to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub ip: IpAddr,
}

/// This machine's interface addresses: IPv4 and global IPv6, loopback
/// excluded, sorted by name then address.
pub fn interfaces() -> Vec<Interface> {
    let mut list: Vec<Interface> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .filter(|i| match i.ip() {
            IpAddr::V4(_) => true,
            // Link-local IPv6 needs a scope id to connect to; leave it out.
            IpAddr::V6(v6) => !is_link_local_v6(v6),
        })
        .map(|i| Interface {
            ip: i.ip(),
            name: i.name,
        })
        .collect();
    list.sort_by(|a, b| (&a.name, a.ip).cmp(&(&b.name, b.ip)));
    list
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::announce::Auth;
    use std::net::Ipv4Addr;

    #[test]
    fn canvas_labels_fit_dns_and_distinguish_sibling_canvases() {
        let base = "12345678-1234-1234-1234-123456789012";
        let a = instance_name(&format!("{base}-{base}"), 65535);
        assert!(a.len() <= 63);
        assert_ne!(a, instance_name(&format!("{base}-{base}a"), 65535));
        assert_eq!(instance_name(base, 42), format!("{base}-42"));
    }

    fn peer(id: &str, port: u16) -> Peer {
        Peer {
            announce: Announce {
                id: id.into(),
                name: "Gaming PC".into(),
                protocol: proto::PROTOCOL_VERSION,
                auth: Auth::Open,
                codecs: Vec::new(),
                has_audio: true,
                has_video: true,
                version: "1.2.2".into(),
            },
            addresses: vec![SocketAddr::new([192, 168, 1, 20].into(), port)],
            port,
        }
    }

    fn ports(peers: &Peers) -> Vec<(String, u16)> {
        let mut list: Vec<_> = peers
            .current()
            .into_iter()
            .map(|p| (p.announce.id, p.port))
            .collect();
        list.sort();
        list
    }

    #[test]
    fn addresses_list_routable_ipv4_first_and_link_local_last() {
        let v6 =
            |s: &str, scope| SocketAddr::V6(SocketAddrV6::new(s.parse().unwrap(), 7000, 0, scope));
        let mut p = peer("a", 7000);
        p.addresses = vec![
            v6("fe80::1", 4),
            SocketAddr::new(Ipv4Addr::new(169, 254, 3, 9).into(), 7000),
            v6("2001:db8::7", 0),
            SocketAddr::new(Ipv4Addr::new(192, 168, 1, 20).into(), 7000),
        ];
        let order: Vec<String> = p.socket_addrs().iter().map(ToString::to_string).collect();
        assert_eq!(
            order,
            [
                "192.168.1.20:7000",
                "169.254.3.9:7000",
                "[2001:db8::7]:7000",
                "[fe80::1%4]:7000"
            ]
        );
    }

    #[test]
    fn a_link_local_ipv6_address_keeps_the_interface_it_was_heard_on() {
        let ll: Ipv6Addr = "fe80::aa:1".parse().unwrap();
        assert_eq!(
            scoped(ll, 7, 7000).map(|a| a.to_string()).as_deref(),
            Some("[fe80::aa:1%7]:7000")
        );
        // Without an interface it cannot be reached.
        assert_eq!(scoped(ll, 0, 7000), None);
        // A routable one needs none.
        assert_eq!(
            scoped("2001:db8::7".parse().unwrap(), 7, 7000),
            Some("[2001:db8::7]:7000".parse().unwrap())
        );
        // The way mdns-sd hands addresses over.
        let v4 = mdns_sd::ScopedIp::from(IpAddr::V4([169, 254, 3, 9].into()));
        assert_eq!(
            socket_addr(&v4, 7000),
            Some("169.254.3.9:7000".parse().unwrap())
        );
    }

    #[test]
    fn a_restarted_sender_is_listed_once_at_its_new_port_until_its_old_name_expires() {
        let mut peers = Peers::default();
        peers.resolved("a-7000._obsteleport-rs._tcp.local.".into(), peer("a", 7000));
        // Restarted: announced under a name from its new port while the old
        // one is still answered.
        peers.resolved("a-7001._obsteleport-rs._tcp.local.".into(), peer("a", 7001));
        assert_eq!(ports(&peers), [("a".into(), 7001)]);
        peers.removed("a-7000._obsteleport-rs._tcp.local.");
        assert_eq!(ports(&peers), [("a".into(), 7001)]);
    }

    #[test]
    fn an_older_sender_renamed_after_a_restart_is_listed_once_at_its_newest_port() {
        let mut peers = Peers::default();
        peers.resolved("a._obsteleport-rs._tcp.local.".into(), peer("a", 7000));
        peers.resolved("b._obsteleport-rs._tcp.local.".into(), peer("b", 7100));
        // The restarted sender's record came back renamed, on its new port,
        // while the old name still resolves to the old one.
        peers.resolved("a (2)._obsteleport-rs._tcp.local.".into(), peer("a", 7001));
        assert_eq!(ports(&peers), [("a".into(), 7001), ("b".into(), 7100)]);
        // The old name then resolves again, to the new port, before the
        // renamed record expires.
        peers.resolved("a._obsteleport-rs._tcp.local.".into(), peer("a", 7001));
        peers.removed("a (2)._obsteleport-rs._tcp.local.");
        assert_eq!(ports(&peers), [("a".into(), 7001), ("b".into(), 7100)]);
        peers.removed("a._obsteleport-rs._tcp.local.");
        assert_eq!(ports(&peers), [("b".into(), 7100)]);
    }
}
