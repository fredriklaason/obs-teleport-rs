//! A network link between receiver and sender: `--link <Mbit/s>`.
//!
//! Localhost moves a frame in microseconds, but a 1440p JPEG frame is about
//! half a megabyte, which takes over 4 ms to cross gigabit Ethernet. This
//! relay sits between the receiver and the sender and lets the sender's
//! bytes through no faster than the given payload rate, the way a NIC
//! serialises them at line rate. Gigabit Ethernet carries about 940 Mbit/s
//! of TCP payload, so `--link 940` models it. The receiver's direction
//! (pings, keyframe requests) is not limited; it is a few bytes a second.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Bytes forwarded at a time: 16 KiB is 0.14 ms at 940 Mbit/s, so a frame
/// is released within a fraction of a millisecond of a real link.
const CHUNK: usize = 16 * 1024;

pub struct Link {
    port: u16,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl Link {
    /// Listens on a free localhost port and relays every connection to
    /// `upstream`, its downstream direction limited to `mbps`.
    pub fn start(upstream: SocketAddr, mbps: f64) -> io::Result<Link> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let bytes_per_s = mbps * 1e6 / 8.0;
        let accept = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut relays = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            if let Ok(relay) = Relay::start(client, upstream, bytes_per_s) {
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
            stop,
            accept: Some(accept),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Link {
    fn drop(&mut self) {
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
    fn start(client: TcpStream, upstream: SocketAddr, bytes_per_s: f64) -> io::Result<Relay> {
        client.set_nonblocking(false)?;
        let server = TcpStream::connect(upstream)?;
        client.set_nodelay(true)?;
        server.set_nodelay(true)?;
        let down = {
            let (from, to) = (server.try_clone()?, client.try_clone()?);
            std::thread::spawn(move || forward(from, to, Some(bytes_per_s)))
        };
        let up = {
            let (from, to) = (client.try_clone()?, server.try_clone()?);
            std::thread::spawn(move || forward(from, to, None))
        };
        Ok(Relay {
            client,
            server,
            threads: vec![down, up],
        })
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
fn forward(mut from: TcpStream, mut to: TcpStream, bytes_per_s: Option<f64>) {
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
            let begin = if got - asked > 50e-6 { got } else { free_at };
            free_at = begin + n as f64 / rate;
            wait_until(start + Duration::from_secs_f64(free_at));
        }
        if to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

/// Sleeps most of the way, then spins: a sleep alone can overshoot by more
/// than a chunk's time.
fn wait_until(deadline: Instant) {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        if left > Duration::from_micros(300) {
            std::thread::sleep(left - Duration::from_micros(200));
        } else {
            std::hint::spin_loop();
        }
    }
}
