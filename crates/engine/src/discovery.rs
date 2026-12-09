//! LAN discovery over mDNS-SD (docs/DESIGN.md §5, decision D6).
//!
//! One [`Discovery`] per OBS process: it owns the mDNS daemon thread and a
//! browse thread. The plugin creates it at module load and drops it at module
//! unload, so no thread outlives the plugin's code.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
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
    pub addresses: Vec<IpAddr>,
    pub port: u16,
}

impl Peer {
    /// Addresses to try, IPv4 first.
    pub fn socket_addrs(&self) -> Vec<SocketAddr> {
        let mut addrs: Vec<SocketAddr> = self
            .addresses
            .iter()
            .map(|ip| SocketAddr::new(*ip, self.port))
            .collect();
        addrs.sort_by_key(|a| !a.is_ipv4());
        addrs
    }
}

/// The process-wide mDNS browser and announcer.
pub struct Discovery {
    daemon: ServiceDaemon,
    peers: Arc<Mutex<HashMap<String, Peer>>>,
    stop: Arc<AtomicBool>,
    browser: Mutex<Option<JoinHandle<()>>>,
}

impl Discovery {
    pub fn new() -> io::Result<Discovery> {
        let daemon = ServiceDaemon::new().map_err(io::Error::other)?;
        let events = daemon.browse(SERVICE_TYPE).map_err(io::Error::other)?;
        let peers = Arc::new(Mutex::new(HashMap::new()));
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
        let mut peers: Vec<Peer> = lock(&self.peers).values().cloned().collect();
        peers.sort_by(|a, b| {
            (&a.announce.name, &a.announce.id).cmp(&(&b.announce.name, &b.announce.id))
        });
        peers
    }

    /// The sender with this id, if announced.
    pub fn find(&self, id: &str) -> Option<Peer> {
        lock(&self.peers)
            .values()
            .find(|p| p.announce.id == id)
            .cloned()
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
        let host = format!("obs-teleport-rs-{}.local.", short(&announce.id));
        let properties: Vec<(&str, String)> = announce.to_txt();
        let info = match only {
            Some(ip) => {
                ServiceInfo::new(SERVICE_TYPE, &announce.id, &host, ip, port, &properties[..])
                    .map_err(io::Error::other)?
            }
            None => ServiceInfo::new(SERVICE_TYPE, &announce.id, &host, (), port, &properties[..])
                .map_err(io::Error::other)?
                .enable_addr_auto(),
        };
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
    peers: Arc<Mutex<HashMap<String, Peer>>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Acquire) {
        let event = match events.recv_timeout(POLL) {
            Ok(event) => event,
            Err(mdns_sd::RecvTimeoutError::Timeout) => continue,
            Err(mdns_sd::RecvTimeoutError::Disconnected) => break,
        };
        match event {
            ServiceEvent::ServiceResolved(service) => {
                let txt = service
                    .txt_properties
                    .iter()
                    .map(|p| (p.key().to_owned(), p.val_str().to_owned()));
                let Ok(announce) = Announce::from_txt(txt) else {
                    continue;
                };
                let mut addresses: Vec<IpAddr> =
                    service.addresses.iter().map(|a| a.to_ip_addr()).collect();
                addresses.sort();
                lock(&peers).insert(
                    service.fullname.clone(),
                    Peer {
                        announce,
                        addresses,
                        port: service.port,
                    },
                );
            }
            ServiceEvent::ServiceRemoved(_, fullname) => {
                lock(&peers).remove(&fullname);
            }
            _ => {}
        }
    }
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
            IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) != 0xfe80,
        })
        .map(|i| Interface {
            ip: i.ip(),
            name: i.name,
        })
        .collect();
    list.sort_by(|a, b| (&a.name, a.ip).cmp(&(&b.name, b.ip)));
    list
}
