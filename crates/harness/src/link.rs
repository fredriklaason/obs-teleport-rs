//! A network link between receiver and sender: `--link <Mbit/s>`.
//!
//! Localhost moves a frame in microseconds, but a 1440p JPEG frame is about
//! half a megabyte, which takes over 4 ms to cross gigabit Ethernet. This
//! relay sits between the receiver and the sender and lets the sender's
//! bytes through no faster than the given payload rate, the way a NIC
//! serialises them at line rate. Gigabit Ethernet carries about 940 Mbit/s
//! of TCP payload, so `--link 940` models it. The receiver's direction
//! (pings, keyframe requests) is not limited; it is a few bytes a second.
//!
//! `--chaos` gives the link [`Faults`]: it then relays whole protocol
//! messages instead of bytes, so it can cut a connection in the middle of a
//! video message, stall it, slow it down, follow a restarted sender to its
//! new port, and run the sender's clock fast or slow by rewriting every
//! sender timestamp. The stream is in Open mode there, so messages are
//! readable. Two links can share one [`Faults`], as two paths to one
//! sender, and either can go silent on its own ([`Link::set_silent`]).

use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Bytes forwarded at a time: 16 KiB is 0.14 ms at 940 Mbit/s, so a frame
/// is released within a fraction of a millisecond of a real link.
const CHUNK: usize = 16 * 1024;

/// A read that waits longer than this found the link idle.
const IDLE: Duration = Duration::from_micros(50);

pub struct Link {
    port: u16,
    /// Nothing passes either way while set, and nothing is closed: a path
    /// whose cable was pulled.
    silent: Arc<AtomicBool>,
    upstream_silent: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

/// What `--chaos` does to a link. Shared with the relay threads; every
/// setter takes effect on the next message.
pub struct Faults {
    upstream: Mutex<SocketAddr>,
    /// Bumped to cut every open connection in its next video message.
    cut: AtomicU64,
    /// No sender byte passes before this (`stall`).
    stalled_until: Mutex<Option<Instant>>,
    /// Share of the link's rate available, as f64 bits (1.0 normally).
    rate_share: AtomicU64,
    /// The sender's clock runs this many parts per million fast (negative:
    /// slow) from `drift_epoch_ns` on, as f64 bits.
    drift_ppm: AtomicU64,
    drift_epoch_ns: u64,
}

impl Faults {
    pub fn new(upstream: SocketAddr) -> Arc<Faults> {
        Arc::new(Faults {
            upstream: Mutex::new(upstream),
            cut: AtomicU64::new(0),
            stalled_until: Mutex::new(None),
            rate_share: AtomicU64::new(1.0f64.to_bits()),
            drift_ppm: AtomicU64::new(0.0f64.to_bits()),
            drift_epoch_ns: engine::clock::now(),
        })
    }

    /// New connections go to this sender.
    pub fn set_upstream(&self, addr: SocketAddr) {
        *self.upstream.lock().unwrap() = addr;
    }

    /// Closes every open connection, both sides, partway through its next
    /// video message.
    pub fn cut(&self) {
        self.cut.fetch_add(1, Ordering::AcqRel);
    }

    pub fn stall(&self, for_: Duration) {
        *self.stalled_until.lock().unwrap() = Some(Instant::now() + for_);
    }

    pub fn set_rate_share(&self, share: f64) {
        self.rate_share.store(share.to_bits(), Ordering::Release);
    }

    pub fn set_drift_ppm(&self, ppm: f64) {
        self.drift_ppm.store(ppm.to_bits(), Ordering::Release);
    }

    /// A sender-clock time as the drifting sender clock reads it.
    pub fn drifted(&self, t: u64) -> u64 {
        let ppm = f64::from_bits(self.drift_ppm.load(Ordering::Acquire));
        let since = t as f64 - self.drift_epoch_ns as f64;
        (t as f64 + since * ppm * 1e-6).round().max(0.0) as u64
    }

    fn rate_share(&self) -> f64 {
        f64::from_bits(self.rate_share.load(Ordering::Acquire))
    }

    fn wait_while_stalled(&self) {
        let until = *self.stalled_until.lock().unwrap();
        if let Some(until) = until {
            wait_until(until);
        }
    }

    /// Rewrites every sender-clock time in `message`.
    fn drift(&self, message: &mut engine::proto::Message) {
        use engine::proto::Message;
        match message {
            Message::Video(v) => v.timestamp_ns = self.drifted(v.timestamp_ns),
            Message::VideoPart(p) => p.timestamp_ns = self.drifted(p.timestamp_ns),
            Message::Audio(a) => a.timestamp_ns = self.drifted(a.timestamp_ns),
            Message::Pong(p) => {
                p.t2 = self.drifted(p.t2);
                p.t3 = self.drifted(p.t3);
            }
            _ => {}
        }
    }
}

impl Link {
    /// Listens on a free localhost port and relays every connection to
    /// `upstream`, its downstream direction limited to `mbps`.
    pub fn start(upstream: SocketAddr, mbps: f64) -> io::Result<Link> {
        Link::listen("127.0.0.1:0", mbps, None, upstream)
    }

    /// The same, relaying messages with `faults` applied; the upstream
    /// address is the one `faults` holds. Listens on `on` (an address with
    /// port 0).
    pub fn with_faults(faults: Arc<Faults>, mbps: f64, on: &str) -> io::Result<Link> {
        let upstream = *faults.upstream.lock().unwrap();
        Link::listen(on, mbps, Some(faults), upstream)
    }

    fn listen(
        on: &str,
        mbps: f64,
        faults: Option<Arc<Faults>>,
        upstream: SocketAddr,
    ) -> io::Result<Link> {
        let listener = TcpListener::bind(on)?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let silent = Arc::new(AtomicBool::new(false));
        let bytes_per_s = mbps * 1e6 / 8.0;
        let upstream_silent = Arc::new(AtomicBool::new(false));
        let accept = {
            let upstream_silent = upstream_silent.clone();
            let (stop, silent) = (stop.clone(), silent.clone());
            std::thread::spawn(move || {
                let mut relays: Vec<Relay> = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            let upstream = faults
                                .as_ref()
                                .map_or(upstream, |f| *f.upstream.lock().unwrap());
                            // Connections that ended are joined here, so a
                            // long chaos run does not collect them.
                            relays.retain(|r| !r.finished());
                            if let Ok(relay) = Relay::start(
                                client,
                                upstream,
                                bytes_per_s,
                                faults.clone(),
                                silent.clone(),
                                upstream_silent.clone(),
                            ) {
                                relays.push(relay);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
                drop(relays);
            })
        };
        Ok(Link {
            port,
            silent,
            upstream_silent,
            stop,
            accept: Some(accept),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Stops or restarts everything on this link, both ways, closing
    /// nothing.
    pub fn set_silent(&self, silent: bool) {
        self.silent.store(silent, Ordering::Release);
        self.set_upstream_silent(silent);
    }

    pub fn set_upstream_silent(&self, silent: bool) {
        self.upstream_silent.store(silent, Ordering::Release);
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // Held bytes go on, so the relays see their sockets closed.
        self.set_silent(false);
        self.stop.store(true, Ordering::Release);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

/// One relayed connection; closes both sockets on drop.
struct Relay {
    client: TcpStream,
    server: TcpStream,
    threads: Vec<JoinHandle<()>>,
}

impl Relay {
    fn start(
        client: TcpStream,
        upstream: SocketAddr,
        bytes_per_s: f64,
        faults: Option<Arc<Faults>>,
        silent: Arc<AtomicBool>,
        upstream_silent: Arc<AtomicBool>,
    ) -> io::Result<Relay> {
        client.set_nonblocking(false)?;
        let server = TcpStream::connect(upstream)?;
        client.set_nodelay(true)?;
        server.set_nodelay(true)?;
        let down = {
            let (from, to) = (server.try_clone()?, client.try_clone()?);
            let silent = silent.clone();
            match faults {
                None => std::thread::spawn(move || forward(from, to, Some(bytes_per_s), &silent)),
                Some(faults) => std::thread::spawn(move || {
                    forward_messages(from, to, bytes_per_s, &faults, &silent)
                }),
            }
        };
        let up = {
            let (from, to) = (client.try_clone()?, server.try_clone()?);
            std::thread::spawn(move || forward(from, to, None, &upstream_silent))
        };
        Ok(Relay {
            client,
            server,
            threads: vec![down, up],
        })
    }
}

impl Relay {
    fn finished(&self) -> bool {
        self.threads.iter().all(JoinHandle::is_finished)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.client.shutdown(Shutdown::Both);
        let _ = self.server.shutdown(Shutdown::Both);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Copies `from` to `to` until either closes. With a rate, each chunk
/// leaves once the link would have finished serialising it.
fn forward(mut from: TcpStream, mut to: TcpStream, bytes_per_s: Option<f64>, silent: &AtomicBool) {
    let mut buf = vec![0u8; CHUNK];
    let start = Instant::now();
    // When the link is next free, in seconds since `start`.
    let mut free_at = 0.0f64;
    loop {
        let asked = start.elapsed().as_secs_f64();
        let n = match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if let Some(rate) = bytes_per_s {
            // Bytes that were already waiting go out back to back after the
            // previous chunk, so a late wake-up does not slow the link; a
            // read that had to wait means the link went idle.
            let got = start.elapsed().as_secs_f64();
            let begin = if got - asked > IDLE.as_secs_f64() {
                got
            } else {
                free_at
            };
            free_at = begin + n as f64 / rate;
            wait_until(start + Duration::from_secs_f64(free_at));
        }
        wait_while_silent(silent);
        if to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

/// Relays whole messages from the sender with `faults` applied, paced at
/// the link's rate (times its current share).
fn forward_messages(
    from: TcpStream,
    mut to: TcpStream,
    bytes_per_s: f64,
    faults: &Faults,
    silent: &AtomicBool,
) {
    let mut reader = BufReader::with_capacity(256 * 1024, &from);
    let mut cut_seen = faults.cut.load(Ordering::Acquire);
    let mut free_at = Instant::now();
    let mut bytes = Vec::new();
    loop {
        let asked = Instant::now();
        let Ok(Some(mut message)) = engine::proto::read_message(&mut reader) else {
            break;
        };
        faults.drift(&mut message);
        bytes.clear();
        if engine::proto::encode(&message, &mut bytes).is_err() {
            break;
        }
        let read = Instant::now();
        faults.wait_while_stalled();
        wait_while_silent(silent);
        // A message that had to be waited for, or that a stall or silence
        // held, finds the link idle and starts now. One already waiting goes
        // out right after the previous one, so a late wake-up does not slow
        // the link.
        let now = Instant::now();
        if read - asked > IDLE || now - read > IDLE {
            free_at = free_at.max(now);
        }
        let video = matches!(
            message,
            engine::proto::Message::Video(_) | engine::proto::Message::VideoPart(_)
        );
        let cut = faults.cut.load(Ordering::Acquire);
        let send = if video && cut != cut_seen {
            cut_seen = cut;
            // Half a message, then both sides closed: the receiver reads a
            // truncated frame, the sender a reset.
            &bytes[..bytes.len() / 2]
        } else {
            &bytes[..]
        };
        let rate = bytes_per_s * faults.rate_share();
        let mut failed = false;
        for chunk in send.chunks(CHUNK) {
            free_at += Duration::from_secs_f64(chunk.len() as f64 / rate);
            wait_until(free_at);
            if to.write_all(chunk).is_err() {
                failed = true;
                break;
            }
        }
        if failed || send.len() < bytes.len() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Both);
    let _ = from.shutdown(Shutdown::Both);
}

/// Holds what was read while the link is silent.
fn wait_while_silent(silent: &AtomicBool) {
    while silent.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Sleeps until `deadline`. A sleep can wake later than asked; the relays
/// schedule each chunk from the previous chunk's deadline, not from when
/// they woke, so the chunks after a late wake-up go out back to back and
/// the link keeps its rate. (Spinning out the last 200 µs instead kept a
/// core busy, since a chunk takes 140 µs at gigabit.)
fn wait_until(deadline: Instant) {
    let left = deadline.saturating_duration_since(Instant::now());
    if !left.is_zero() {
        std::thread::sleep(left);
    }
}
