//! A path to a sender for the smoke test's failover check: relays every
//! connection it accepts to the sender, and can go silent both ways without
//! closing anything, as a pulled cable does.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

pub struct Relay {
    port: u16,
    state: Arc<State>,
    accept: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct State {
    silent: AtomicBool,
    stop: AtomicBool,
    /// Bytes passed from the sender, over every connection.
    carried: AtomicU64,
    sockets: std::sync::Mutex<Vec<TcpStream>>,
}

impl Relay {
    /// Listens on `on` (an address with port 0) and relays to `upstream`.
    pub fn start(on: &str, upstream: SocketAddr) -> io::Result<Relay> {
        let listener = TcpListener::bind(on)?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let state = Arc::new(State::default());
        let accept = {
            let state = state.clone();
            std::thread::spawn(move || {
                let mut threads = Vec::new();
                while !state.stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            if let Ok(pair) = connect(client, upstream, &state) {
                                threads.extend(pair);
                            }
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
                for thread in threads {
                    let _ = thread.join();
                }
            })
        };
        Ok(Relay {
            port,
            state,
            accept: Some(accept),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Stops or restarts everything on this path, both ways.
    pub fn set_silent(&self, silent: bool) {
        self.state.silent.store(silent, Ordering::Release);
    }

    /// Bytes carried from the sender so far.
    pub fn carried(&self) -> u64 {
        self.state.carried.load(Ordering::Relaxed)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        self.set_silent(false);
        for socket in self.state.sockets.lock().unwrap().iter() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

fn connect(
    client: TcpStream,
    upstream: SocketAddr,
    state: &Arc<State>,
) -> io::Result<[JoinHandle<()>; 2]> {
    client.set_nonblocking(false)?;
    let server = TcpStream::connect_timeout(&upstream, Duration::from_secs(1))?;
    for socket in [&client, &server] {
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(Duration::from_millis(100)))?;
        state.sockets.lock().unwrap().push(socket.try_clone()?);
    }
    let down = {
        let (from, to, state) = (server.try_clone()?, client.try_clone()?, state.clone());
        std::thread::spawn(move || forward(from, to, &state, true))
    };
    let up = {
        let state = state.clone();
        std::thread::spawn(move || forward(client, server, &state, false))
    };
    Ok([down, up])
}

/// Copies `from` to `to` until either closes or the relay stops; while
/// silent, what was read waits.
fn forward(mut from: TcpStream, mut to: TcpStream, state: &State, down: bool) {
    let mut buf = vec![0u8; 64 * 1024];
    while !state.stop.load(Ordering::Acquire) {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        };
        while state.silent.load(Ordering::Acquire) && !state.stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        if to.write_all(&buf[..n]).is_err() {
            break;
        }
        if down {
            state.carried.fetch_add(n as u64, Ordering::Relaxed);
        }
    }
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}
