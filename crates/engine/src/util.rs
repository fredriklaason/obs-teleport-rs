use std::io::{self, Read};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

/// Locks, ignoring poisoning: a panicked worker must not wedge shutdown.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Read-locks an `RwLock`, ignoring poisoning.
pub(crate) fn read_lock<T>(rw: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    rw.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Write-locks an `RwLock`, ignoring poisoning.
pub(crate) fn write_lock<T>(rw: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    rw.write().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Sleeps up to `total`, returning early once `stop` is set.
pub(crate) fn sleep_unless(stop: &AtomicBool, total: Duration) {
    let deadline = Instant::now() + total;
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

/// How often senders and receivers log a stats line per connection: often
/// enough to place a problem in a stream, little enough that a 10-hour
/// stream adds about 150 KB to OBS's log.
pub(crate) const STATS_LOG_INTERVAL_NS: u64 = 60_000_000_000;

/// A connection's age for the log, like "2h05m", "42m10s" or "12s".
pub(crate) fn duration(ns: u64) -> String {
    let s = ns / 1_000_000_000;
    match (s / 3600, s / 60 % 60, s % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m{s:02}s"),
        (h, m, _) => format!("{h}h{m:02}m"),
    }
}

/// Logs a recurring condition once when it starts and once when it ends,
/// with the number of occurrences, instead of once per occurrence.
pub(crate) struct Episode {
    what: &'static str,
    active: AtomicBool,
    count: AtomicU64,
}

impl Episode {
    pub(crate) const fn new(what: &'static str) -> Episode {
        Episode {
            what,
            active: AtomicBool::new(false),
            count: AtomicU64::new(0),
        }
    }

    /// `context` is formatted only when a line is logged, so a hot path can
    /// pass `format_args!` for free.
    pub(crate) fn hit(&self, context: impl std::fmt::Display) {
        self.count.fetch_add(1, Ordering::Relaxed);
        if !self.active.swap(true, Ordering::AcqRel) {
            log::warn!("{context}: {} started", self.what);
        }
    }

    pub(crate) fn clear(&self, context: impl std::fmt::Display) {
        if self.active.swap(false, Ordering::AcqRel) {
            let n = self.count.swap(0, Ordering::Relaxed);
            log::info!("{context}: {} ended after {n}", self.what);
        }
    }
}

/// Turns on TCP keepalive with short timers, so a peer that vanishes (power
/// loss, cable pulled) is noticed within about 5 s rather than the OS default
/// of hours. Media flows continuously, so idle probes cost nothing.
pub(crate) fn keepalive(stream: &std::net::TcpStream) -> std::io::Result<()> {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(2))
        .with_interval(Duration::from_secs(1));
    #[cfg(not(windows))]
    let keepalive = keepalive.with_retries(3);
    socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive)
}

/// Ensures a receiver's TCP receive buffer is large enough for >1 Gbps bursts
/// without stalling on initial window ramp. Only applied on Windows (where
/// Winsock defaults start at 64 KiB); Linux and macOS autotune automatically,
/// and sender-side `SO_SNDBUF` is deliberately left untouched to avoid kernel
/// bufferbloat that would hide queues from audio priority and frame dropping.
pub(crate) fn tune_recv_buffer(stream: &std::net::TcpStream) {
    #[cfg(windows)]
    {
        const MIN_RECV_BUF: usize = 1024 * 1024;
        let sock = socket2::SockRef::from(stream);
        if sock.recv_buffer_size().is_ok_and(|sz| sz < MIN_RECV_BUF) {
            let _ = sock.set_recv_buffer_size(MIN_RECV_BUF);
        }
    }
    #[cfg(not(windows))]
    let _ = stream;
}

/// How long each end of a connection waits with nothing from the other
/// before it ends the connection. A receiver pings every 500 ms and a sender
/// answers each ping ahead of its media, so an end silent for this long has
/// hung, or the path to it carries nothing.
pub(crate) const SILENCE_TIMEOUT: Duration = Duration::from_secs(5);

/// The handle a connection is read through, shared with whoever sets how
/// long a read on it may wait.
///
/// On Unix a read timeout belongs to the socket: set through any handle of
/// it (`TcpStream::try_clone`), every handle has it. On Windows each handle
/// keeps its own, copied from the handle it was cloned from, so a timeout
/// set through another handle never reaches the reader. Connections there
/// kept their handshake's 2 s for as long as they lasted. Set through this
/// handle, a timeout is the reader's on both.
#[derive(Clone)]
pub(crate) struct ReadHandle(Arc<TcpStream>);

impl ReadHandle {
    /// Another handle of `socket`, whose reads wait `timeout` at most.
    pub(crate) fn new(socket: &TcpStream, timeout: Duration) -> io::Result<ReadHandle> {
        let handle = ReadHandle(Arc::new(socket.try_clone()?));
        handle.set_timeout(timeout)?;
        Ok(handle)
    }

    /// From the next read on, a read waits `timeout` at most.
    pub(crate) fn set_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.0.set_read_timeout(Some(timeout))
    }
}

impl Read for ReadHandle {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(buf)
    }
}

/// Whether a read ended because nothing arrived within its timeout:
/// `WouldBlock` on Unix, `TimedOut` on Windows.
pub(crate) fn timed_out(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Ends a connection from a thread other than the one reading it: shuts
/// the socket down both ways, after which the thread in a read on it
/// returns and every later read or write fails.
///
/// On Unix the shutdown alone wakes that read. On Windows it does not: a
/// read already waiting stays until something arrives or its timeout
/// passes, and over a path that carries nothing (a pulled cable) nothing
/// arrives. So the waiting read is cancelled there as well. Shut down
/// first, the socket then refuses the read that follows, whatever the
/// cancelled one returned.
pub(crate) fn hang_up(socket: &std::net::TcpStream) {
    let _ = socket.shutdown(std::net::Shutdown::Both);
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::IO::CancelIoEx;
        // SAFETY: the handle is this open socket's for as long as `socket`
        // is borrowed, and a null OVERLAPPED asks for every operation this
        // process has waiting on it. Nothing is read or written through
        // the pointers. A clone of the socket is another handle to the
        // same socket, so this reaches a read made through any of them.
        unsafe {
            CancelIoEx(socket.as_raw_socket() as usize as HANDLE, std::ptr::null());
        }
    }
}

/// Cuts `name` to the protocol's string limit at a character boundary.
pub(crate) fn fit_name(mut name: String) -> String {
    let max = proto::limits::STRING;
    if name.len() > max {
        let mut end = max;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
    }
    name
}

/// Noise prologue: the receiver's Hello then the sender's, encoded. Both
/// sides re-encode the parsed Hellos, so tampering with either in transit
/// fails the handshake (docs/DESIGN.md §10).
pub(crate) fn prologue(receiver: &proto::Hello, sender: &proto::Hello) -> Vec<u8> {
    let mut bytes = Vec::new();
    for hello in [receiver, sender] {
        // Cannot fail: a Hello that was decoded or built from a fitted config
        // is within the limits encoding checks.
        let _ = proto::encode(&proto::Message::Hello(hello.clone()), &mut bytes);
    }
    bytes
}

/// Whether a non-blocking `connect` error means the handshake is still in progress.
pub(crate) fn connect_in_progress(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(libc::EINPROGRESS)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Networking::WinSock::{WSAEINPROGRESS, WSAEWOULDBLOCK};
        matches!(err.raw_os_error(), Some(WSAEWOULDBLOCK | WSAEINPROGRESS))
    }
}

/// Polls non-blocking sockets waiting for TCP connect completion (writable or
/// error/hangup) up to `timeout`. Writes `true` into `ready[i]` for every
/// socket that completed.
pub(crate) fn poll_connect(sockets: &[&socket2::Socket], timeout: Duration, ready: &mut [bool]) {
    debug_assert_eq!(sockets.len(), ready.len());
    ready.fill(false);
    if sockets.is_empty() {
        return;
    }
    let timeout_ms = i32::try_from(timeout.as_millis().max(1)).unwrap_or(i32::MAX);
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let mut fds: Vec<libc::pollfd> = sockets
            .iter()
            .map(|s| libc::pollfd {
                fd: s.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            })
            .collect();
        // SAFETY: `fds` is valid for `fds.len()` entries for the duration of the call.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if n > 0 {
            for (fd, slot) in fds.iter().zip(ready.iter_mut()) {
                *slot = fd.revents != 0;
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{POLLWRNORM, WSAPOLLFD, WSAPoll};
        let mut fds: Vec<WSAPOLLFD> = sockets
            .iter()
            .map(|s| WSAPOLLFD {
                fd: s.as_raw_socket() as usize,
                events: POLLWRNORM as i16,
                revents: 0,
            })
            .collect();
        // SAFETY: `fds` is valid for `fds.len()` entries for the duration of the call.
        let n = unsafe { WSAPoll(fds.as_mut_ptr(), fds.len() as u32, timeout_ms) };
        if n > 0 {
            for (fd, slot) in fds.iter().zip(ready.iter_mut()) {
                *slot = fd.revents != 0;
            }
        }
    }
}

/// Polls non-blocking TCP listeners for incoming connections up to `timeout`.
/// Returns early as soon as any listener is readable, avoiding fixed sleep
/// latency on connect/failover while staying idle when nothing connects.
pub(crate) fn poll_accept(listeners: &[std::net::TcpListener], timeout: Duration) {
    if listeners.is_empty() {
        std::thread::sleep(timeout);
        return;
    }
    let timeout_ms = i32::try_from(timeout.as_millis().max(1)).unwrap_or(i32::MAX);
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let mut fds: Vec<libc::pollfd> = listeners
            .iter()
            .map(|l| libc::pollfd {
                fd: l.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: `fds` is valid for `fds.len()` entries for the duration of the call.
        let _ = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{POLLRDNORM, WSAPOLLFD, WSAPoll};
        let mut fds: Vec<WSAPOLLFD> = listeners
            .iter()
            .map(|l| WSAPOLLFD {
                fd: l.as_raw_socket() as usize,
                events: POLLRDNORM as i16,
                revents: 0,
            })
            .collect();
        // SAFETY: `fds` is valid for `fds.len()` entries for the duration of the call.
        let _ = unsafe { WSAPoll(fds.as_mut_ptr(), fds.len() as u32, timeout_ms) };
    }
}

/// Runs a worker loop until it returns, starting it again after a panic
/// (docs/DESIGN.md D7): the panic costs the item it was on, not the source
/// or sender. Whatever state the worker keeps (a codec, a reused frame)
/// starts fresh.
pub(crate) fn keep_running(what: &str, mut worker: impl FnMut()) {
    while std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut worker)).is_err() {
        log::error!("the {what} stopped after a panic; starting it again");
        // An item that panics every time costs a pause, not a busy core.
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Lock-free bounded pool of reusable `Vec<u8>` media payload buffers, so
/// frame parts and audio packets, coming in or going out, avoid ~3,000+
/// heap allocations per second at 1440p60.
#[derive(Clone)]
pub(crate) struct BufferPool {
    tx: crossbeam_channel::Sender<Vec<u8>>,
    rx: crossbeam_channel::Receiver<Vec<u8>>,
}

impl BufferPool {
    const SLOTS: usize = 96;
    /// Never retain buffers larger than this (e.g. a huge whole frame) so the
    /// pool's memory footprint stays bounded (~24 MiB worst case, ~2 MiB typical).
    const MAX_CAP: usize = 256 * 1024;
    const MAX_PREALLOC: usize = 1024 * 1024;

    pub(crate) fn new() -> Self {
        let (tx, rx) = crossbeam_channel::bounded(Self::SLOTS);
        BufferPool { tx, rx }
    }

    pub(crate) fn take(&self, len: usize) -> Vec<u8> {
        let cap = len.min(Self::MAX_PREALLOC);
        if cap <= Self::MAX_CAP
            && let Ok(mut buf) = self.rx.try_recv()
        {
            buf.clear();
            if buf.capacity() < cap {
                buf.reserve(cap - buf.capacity());
            }
            return buf;
        }
        Vec::with_capacity(cap)
    }

    pub(crate) fn put(&self, mut buf: Vec<u8>) {
        if buf.capacity() > 0 && buf.capacity() <= Self::MAX_CAP {
            buf.clear();
            let _ = self.tx.try_send(buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// The timeout a reader has is the one set last through its handle, and
    /// not the one its socket had when the handle was made (which is what a
    /// Windows handle keeps when a timeout is set through another).
    #[test]
    fn a_timeout_set_through_the_read_handle_is_the_readers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let handle = ReadHandle::new(&socket, Duration::from_secs(1)).unwrap();
        let mut reader = handle.clone();
        handle.set_timeout(Duration::from_secs(3)).unwrap();

        let started = Instant::now();
        let read = reader.read(&mut [0u8; 1]);
        let took = started.elapsed();
        assert!(
            read.as_ref().is_err_and(timed_out),
            "read returned {read:?}"
        );
        assert!(
            took >= Duration::from_millis(2900),
            "a read waited {took:?} where 3 s was set"
        );
    }
}
