//! What the OS's TCP stack counts for one connection: segments sent again,
//! retransmission timeouts and the smoothed round trip
//! (docs/DESIGN.md §7, "Field log"). Each side's minute log line carries
//! them, so a log from a stream over Wi-Fi shows how often TCP resends.
//!
//! Every number is optional: each OS reports a different set, and a call
//! that fails reports none. Only `std` and the OS bindings are used here,
//! so this file type-checks on its own for the other systems.

use std::net::TcpStream;

/// One reading: counters since the connection opened, and the round trip
/// now. Also used for the counters' change between two readings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcpInfo {
    /// Segments sent again (Linux, macOS).
    pub resent: Option<u64>,
    /// Bytes sent again, where the OS counts bytes but not segments
    /// (Windows).
    pub resent_bytes: Option<u64>,
    /// Retransmission timeouts (Linux 6.7 and later, Windows).
    pub timeouts: Option<u64>,
    /// Smoothed round trip in microseconds (macOS reports whole
    /// milliseconds).
    pub srtt_us: Option<u64>,
}

/// Reads the counters of `socket`'s connection; `None` if the OS will not
/// say. Never blocks.
pub fn read(socket: &TcpStream) -> Option<TcpInfo> {
    // The OS calls can misbehave on odd systems; never let that unwind.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| imp::read(socket)))
        .ok()
        .flatten()
}

impl TcpInfo {
    /// The counters' change from `before` (zero when there is none), and
    /// this reading's round trip.
    fn since(&self, before: Option<&TcpInfo>) -> TcpInfo {
        let change = |now: Option<u64>, then: fn(&TcpInfo) -> Option<u64>| {
            now.map(|now| counted(now, before.and_then(then).unwrap_or(0)))
        };
        TcpInfo {
            resent: change(self.resent, |b| b.resent),
            resent_bytes: change(self.resent_bytes, |b| b.resent_bytes),
            timeouts: change(self.timeouts, |b| b.timeouts),
            srtt_us: self.srtt_us,
        }
    }

    /// The counters of both added; the round trip is `other`'s.
    fn plus(&self, other: &TcpInfo) -> TcpInfo {
        let add = |a: Option<u64>, b: Option<u64>| b.map(|b| a.unwrap_or(0).saturating_add(b));
        TcpInfo {
            resent: add(self.resent, other.resent),
            resent_bytes: add(self.resent_bytes, other.resent_bytes),
            timeouts: add(self.timeouts, other.timeouts),
            srtt_us: other.srtt_us,
        }
    }

    /// For the sender's lines, whose socket carries the video:
    /// "TCP 3 resent, 0 timeouts, srtt 0.42 ms", leaving out what this OS
    /// does not report. `None` if it reports nothing.
    pub fn sender_text(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(segments) = self.resent {
            parts.push(format!("{segments} resent"));
        } else if let Some(bytes) = self.resent_bytes {
            parts.push(format!("{} resent", bytes_text(bytes)));
        }
        if let Some(timeouts) = self.timeouts {
            parts.push(timeouts_text(timeouts));
        }
        if let Some(us) = self.srtt_us {
            parts.push(format!("srtt {}", ms_text(us)));
        }
        (!parts.is_empty()).then(|| format!("TCP {}", parts.join(", ")))
    }

    /// For the receiver's lines. Its socket sends only pings and reports,
    /// so its zeros say nothing about loss on the video: the round trip,
    /// and what it resent only when it did, as in
    /// "TCP srtt 0.42 ms, receiver resent 2, 1 timeout".
    pub fn receiver_text(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(us) = self.srtt_us {
            parts.push(format!("srtt {}", ms_text(us)));
        }
        match (self.resent, self.resent_bytes) {
            (Some(segments), _) if segments > 0 => {
                parts.push(format!("receiver resent {segments}"));
            }
            (None, Some(bytes)) if bytes > 0 => {
                parts.push(format!("receiver resent {}", bytes_text(bytes)));
            }
            _ => {}
        }
        if let Some(timeouts) = self.timeouts.filter(|&t| t > 0) {
            parts.push(timeouts_text(timeouts));
        }
        (!parts.is_empty()).then(|| format!("TCP {}", parts.join(", ")))
    }
}

/// How much a counter grew from `before` to `now`. The OS counters are 16,
/// 32 or 64 bits wide, and one that went backwards wrapped: at 2^16 if it
/// was below that before, else at 2^32 (only a 32-bit counter, or wider,
/// gets past 2^16, and only a 64-bit one past 2^32, which never wraps).
fn counted(now: u64, before: u64) -> u64 {
    if now >= before {
        now - before
    } else if before <= u64::from(u16::MAX) {
        now + (1 << 16) - before
    } else {
        now.wrapping_add(1 << 32).wrapping_sub(before)
    }
}

fn bytes_text(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} bytes"),
        1_000..1_000_000 => format!("{:.0} KB", bytes as f64 / 1e3),
        _ => format!("{:.1} MB", bytes as f64 / 1e6),
    }
}

fn timeouts_text(timeouts: u64) -> String {
    if timeouts == 1 {
        "1 timeout".to_owned()
    } else {
        format!("{timeouts} timeouts")
    }
}

/// "0.42 ms", "12.5 ms", or "1 ms" for a whole number, as macOS reports.
fn ms_text(us: u64) -> String {
    if us.is_multiple_of(1_000) {
        format!("{} ms", us / 1_000)
    } else if us < 10_000 {
        format!("{:.2} ms", us as f64 / 1e3)
    } else {
        format!("{:.1} ms", us as f64 / 1e3)
    }
}

/// One connection's readings for the log: the change since the last line,
/// and totals when it ends.
#[derive(Debug, Default)]
pub struct TcpLog {
    /// The reading the last line was made from.
    logged: Option<TcpInfo>,
    /// The counters up to `logged`, added up line by line, so a 16- or
    /// 32-bit OS counter that wraps does not lose the total.
    sum: TcpInfo,
}

impl TcpLog {
    /// What changed since the last line, from a fresh `reading`, with its
    /// round trip. A reading that failed gives `None` and changes nothing,
    /// so the next line covers both minutes.
    pub fn minute(&mut self, reading: Option<TcpInfo>) -> Option<TcpInfo> {
        let reading = reading?;
        let change = reading.since(self.logged.as_ref());
        self.sum = self.sum.plus(&change);
        self.logged = Some(reading);
        Some(change)
    }

    /// Totals since the connection opened, from a last `reading`, or up to
    /// the last line if that failed. `None` if no reading ever worked.
    pub fn total(&self, reading: Option<TcpInfo>) -> Option<TcpInfo> {
        let reading = reading.or(self.logged)?;
        Some(self.sum.plus(&reading.since(self.logged.as_ref())))
    }
}

#[cfg(target_os = "linux")]
mod imp {
    //! `getsockopt(TCP_INFO)` into `struct tcp_info` (linux/tcp.h):
    //! `tcpi_total_retrans` (segments), `tcpi_rtt` (smoothed, µs) and,
    //! from Linux 6.7, `tcpi_total_rto` (16 bits). An older kernel fills a
    //! shorter struct and says how much it wrote; a field past that is
    //! left out.

    use std::mem::{offset_of, size_of};
    use std::net::TcpStream;
    use std::os::fd::AsRawFd;

    use super::TcpInfo;

    pub fn read(socket: &TcpStream) -> Option<TcpInfo> {
        // SAFETY: tcp_info is plain integers; all-zero is a valid value.
        let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
        let mut len = size_of::<libc::tcp_info>() as libc::socklen_t;
        // SAFETY: `info` is a writable buffer of `len` bytes; the kernel
        // writes at most that many and stores how many in `len`.
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                (&raw mut info).cast(),
                &mut len,
            )
        };
        if result != 0 {
            return None;
        }
        let filled = |offset: usize, size: usize| len as usize >= offset + size;
        Some(TcpInfo {
            resent: filled(offset_of!(libc::tcp_info, tcpi_total_retrans), 4)
                .then_some(u64::from(info.tcpi_total_retrans)),
            resent_bytes: None,
            timeouts: filled(offset_of!(libc::tcp_info, tcpi_total_rto), 2)
                .then_some(u64::from(info.tcpi_total_rto)),
            srtt_us: filled(offset_of!(libc::tcp_info, tcpi_rtt), 4)
                .then_some(u64::from(info.tcpi_rtt)),
        })
    }
}

#[cfg(target_os = "macos")]
mod imp {
    //! `getsockopt(TCP_CONNECTION_INFO)` into `struct tcp_connection_info`
    //! (netinet/tcp.h): `tcpi_txretransmitpackets` (segments) and
    //! `tcpi_srtt` (smoothed, whole milliseconds). It counts no timeouts.

    use std::mem::{offset_of, size_of};
    use std::net::TcpStream;
    use std::os::fd::AsRawFd;

    use super::TcpInfo;

    /// `struct tcp_connection_info` as the macOS SDK's netinet/tcp.h has
    /// it. Declared here because libc 0.2's copy spells the 32-bit field of
    /// TFO flag bits after `tcpi_rttvar` as fifteen `u32`s, which moves
    /// every field after it. Size and offsets checked with `offsetof`
    /// against the MacOSX SDK of Xcode 26 (112 bytes, `tcpi_srtt` at 44,
    /// `tcpi_txretransmitpackets` at 104).
    #[repr(C)]
    #[allow(dead_code)]
    struct TcpConnectionInfo {
        tcpi_state: u8,
        tcpi_snd_wscale: u8,
        tcpi_rcv_wscale: u8,
        pad1: u8,
        tcpi_options: u32,
        tcpi_flags: u32,
        tcpi_rto: u32,
        tcpi_maxseg: u32,
        tcpi_snd_ssthresh: u32,
        tcpi_snd_cwnd: u32,
        tcpi_snd_wnd: u32,
        tcpi_snd_sbbytes: u32,
        tcpi_rcv_wnd: u32,
        tcpi_rttcur: u32,
        tcpi_srtt: u32,
        tcpi_rttvar: u32,
        /// `tcpi_tfo_cookie_req:1` … `__pad2:17`.
        tfo_bits: u32,
        tcpi_txpackets: u64,
        tcpi_txbytes: u64,
        tcpi_txretransmitbytes: u64,
        tcpi_rxpackets: u64,
        tcpi_rxbytes: u64,
        tcpi_rxoutoforderbytes: u64,
        tcpi_txretransmitpackets: u64,
    }

    const _: () = {
        assert!(size_of::<TcpConnectionInfo>() == 112);
        assert!(offset_of!(TcpConnectionInfo, tcpi_srtt) == 44);
        assert!(offset_of!(TcpConnectionInfo, tcpi_txpackets) == 56);
        assert!(offset_of!(TcpConnectionInfo, tcpi_txretransmitpackets) == 104);
    };

    pub fn read(socket: &TcpStream) -> Option<TcpInfo> {
        // SAFETY: the struct is plain integers; all-zero is a valid value.
        let mut info: TcpConnectionInfo = unsafe { std::mem::zeroed() };
        let mut len = size_of::<TcpConnectionInfo>() as libc::socklen_t;
        // SAFETY: `info` is a writable buffer of `len` bytes laid out as
        // the kernel's struct; it writes at most that many and stores how
        // many in `len`.
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_CONNECTION_INFO,
                (&raw mut info).cast(),
                &mut len,
            )
        };
        if result != 0 {
            return None;
        }
        let filled = |offset: usize, size: usize| len as usize >= offset + size;
        Some(TcpInfo {
            resent: filled(offset_of!(TcpConnectionInfo, tcpi_txretransmitpackets), 8)
                .then_some(info.tcpi_txretransmitpackets),
            resent_bytes: None,
            timeouts: None,
            srtt_us: filled(offset_of!(TcpConnectionInfo, tcpi_srtt), 4)
                .then_some(u64::from(info.tcpi_srtt) * 1_000),
        })
    }
}

#[cfg(windows)]
mod imp {
    //! `WSAIoctl(SIO_TCP_INFO)`, version 0, into `TCP_INFO_v0` (mstcpip.h):
    //! `BytesRetrans` (32 bits), `TimeoutEpisodes` and `RttUs` (smoothed,
    //! µs). Windows 10 1703 and later; older ones refuse the call. It
    //! counts fast retransmits but not every segment resent, so the line
    //! reads bytes.

    use std::mem::{offset_of, size_of};
    use std::net::TcpStream;
    use std::os::windows::io::AsRawSocket;

    use windows_sys::Win32::Networking::WinSock::{SIO_TCP_INFO, TCP_INFO_v0, WSAIoctl};

    use super::TcpInfo;

    /// windows-sys's `TCP_INFO_v0` with `TimestampsEnabled` as a byte: the
    /// OS writes a `BOOLEAN`, and a Rust `bool` must hold 0 or 1. The
    /// checks below hold it to the crate's layout.
    #[repr(C)]
    #[allow(dead_code)]
    struct TcpInfoV0 {
        state: i32,
        mss: u32,
        connection_time_ms: u64,
        timestamps_enabled: u8,
        rtt_us: u32,
        min_rtt_us: u32,
        bytes_in_flight: u32,
        cwnd: u32,
        snd_wnd: u32,
        rcv_wnd: u32,
        rcv_buf: u32,
        bytes_out: u64,
        bytes_in: u64,
        bytes_reordered: u32,
        bytes_retrans: u32,
        fast_retrans: u32,
        dup_acks_in: u32,
        timeout_episodes: u32,
        syn_retrans: u8,
    }

    const _: () = {
        assert!(size_of::<TcpInfoV0>() == size_of::<TCP_INFO_v0>());
        assert!(offset_of!(TcpInfoV0, rtt_us) == offset_of!(TCP_INFO_v0, RttUs));
        assert!(offset_of!(TcpInfoV0, bytes_retrans) == offset_of!(TCP_INFO_v0, BytesRetrans));
        assert!(
            offset_of!(TcpInfoV0, timeout_episodes) == offset_of!(TCP_INFO_v0, TimeoutEpisodes)
        );
    };

    pub fn read(socket: &TcpStream) -> Option<TcpInfo> {
        let version: u32 = 0;
        // SAFETY: the struct is plain integers; all-zero is a valid value.
        let mut info: TcpInfoV0 = unsafe { std::mem::zeroed() };
        let mut returned: u32 = 0;
        // SAFETY: a synchronous call (no OVERLAPPED) on a socket that
        // `socket` keeps open; the input is the 4-byte version, the output
        // a writable buffer of the size given, and Windows stores how many
        // bytes it wrote in `returned`.
        let result = unsafe {
            WSAIoctl(
                socket.as_raw_socket() as usize,
                SIO_TCP_INFO,
                (&raw const version).cast(),
                size_of::<u32>() as u32,
                (&raw mut info).cast(),
                size_of::<TcpInfoV0>() as u32,
                &mut returned,
                std::ptr::null_mut(),
                None,
            )
        };
        if result != 0 {
            return None;
        }
        let filled = |offset: usize, size: usize| returned as usize >= offset + size;
        Some(TcpInfo {
            resent: None,
            resent_bytes: filled(offset_of!(TcpInfoV0, bytes_retrans), 4)
                .then_some(u64::from(info.bytes_retrans)),
            timeouts: filled(offset_of!(TcpInfoV0, timeout_episodes), 4)
                .then_some(u64::from(info.timeout_episodes)),
            srtt_us: filled(offset_of!(TcpInfoV0, rtt_us), 4).then_some(u64::from(info.rtt_us)),
        })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    use std::net::TcpStream;

    use super::TcpInfo;

    pub fn read(_socket: &TcpStream) -> Option<TcpInfo> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(resent: u64, timeouts: Option<u64>, srtt_us: u64) -> TcpInfo {
        TcpInfo {
            resent: Some(resent),
            resent_bytes: None,
            timeouts,
            srtt_us: Some(srtt_us),
        }
    }

    #[test]
    fn a_minute_shows_what_changed_since_the_last_line_and_the_round_trip_now() {
        let mut log = TcpLog::default();
        let first = log.minute(Some(info(3, Some(1), 420))).unwrap();
        assert_eq!(
            first.sender_text().as_deref(),
            Some("TCP 3 resent, 1 timeout, srtt 0.42 ms")
        );
        let second = log.minute(Some(info(10, Some(1), 12_500))).unwrap();
        assert_eq!(
            second.sender_text().as_deref(),
            Some("TCP 7 resent, 0 timeouts, srtt 12.5 ms")
        );
        assert_eq!(
            log.total(Some(info(11, Some(4), 2_000)))
                .unwrap()
                .sender_text()
                .as_deref(),
            Some("TCP 11 resent, 4 timeouts, srtt 2 ms")
        );
    }

    #[test]
    fn a_failed_reading_leaves_tcp_out_and_the_next_line_covers_both_minutes() {
        let mut log = TcpLog::default();
        assert_eq!(log.total(None), None, "no reading ever worked");
        log.minute(Some(info(2, None, 1_000)));
        assert_eq!(log.minute(None), None);
        let next = log.minute(Some(info(5, None, 1_000))).unwrap();
        assert_eq!(next.resent, Some(3));
        // The last reading failed too: totals up to the last line.
        assert_eq!(
            log.total(None).unwrap().sender_text().as_deref(),
            Some("TCP 5 resent, srtt 1 ms")
        );
    }

    #[test]
    fn what_the_os_does_not_report_is_left_out_not_zero() {
        // macOS: no timeouts.
        assert_eq!(
            info(0, None, 1_000).sender_text().as_deref(),
            Some("TCP 0 resent, srtt 1 ms")
        );
        // Windows: bytes, not segments.
        let windows = TcpInfo {
            resent: None,
            resent_bytes: Some(12_345),
            timeouts: Some(0),
            srtt_us: Some(380),
        };
        assert_eq!(
            windows.sender_text().as_deref(),
            Some("TCP 12 KB resent, 0 timeouts, srtt 0.38 ms")
        );
        assert_eq!(TcpInfo::default().sender_text(), None);
        assert_eq!(TcpInfo::default().receiver_text(), None);
    }

    #[test]
    fn the_receiver_shows_its_round_trip_and_only_resends_it_made() {
        assert_eq!(
            info(0, Some(0), 420).receiver_text().as_deref(),
            Some("TCP srtt 0.42 ms")
        );
        assert_eq!(
            info(2, Some(1), 420).receiver_text().as_deref(),
            Some("TCP srtt 0.42 ms, receiver resent 2, 1 timeout")
        );
        let windows = TcpInfo {
            resent: None,
            resent_bytes: Some(640),
            timeouts: None,
            srtt_us: None,
        };
        assert_eq!(
            windows.receiver_text().as_deref(),
            Some("TCP receiver resent 640 bytes")
        );
    }

    #[test]
    fn counters_that_wrap_still_count_up() {
        assert_eq!(counted(7, 3), 4);
        // Linux's 16-bit tcpi_total_rto.
        assert_eq!(counted(2, 65_534), 4);
        // Windows's 32-bit BytesRetrans.
        assert_eq!(counted(10, u64::from(u32::MAX) - 5), 16);
        // Summed line by line, the total survives the wrap.
        let mut log = TcpLog::default();
        let bytes = |n: u64| TcpInfo {
            resent_bytes: Some(n),
            ..TcpInfo::default()
        };
        log.minute(Some(bytes(u64::from(u32::MAX) - 999)));
        log.minute(Some(bytes(1_000)));
        assert_eq!(
            log.total(None).unwrap().resent_bytes,
            Some(u64::from(u32::MAX) + 1_001)
        );
    }

    #[test]
    fn bytes_and_round_trips_read_in_their_units() {
        assert_eq!(bytes_text(999), "999 bytes");
        assert_eq!(bytes_text(1_500), "2 KB");
        assert_eq!(bytes_text(2_500_000), "2.5 MB");
        assert_eq!(ms_text(35), "0.04 ms");
        assert_eq!(ms_text(3_000), "3 ms");
        assert_eq!(ms_text(250_400), "250.4 ms");
    }

    /// A real connection over loopback: after 8 MB one way and a few
    /// exchanges both ways, each end reports a round trip and how much it
    /// resent. That is usually nothing, but not always: a minute of
    /// 720p60 over loopback on macOS read 2 segments resent, so only a
    /// count out of all proportion fails.
    #[test]
    fn a_loopback_connection_reports_a_round_trip_and_few_resends() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let writer = std::thread::spawn(move || {
            server.write_all(&vec![7u8; 8 << 20]).unwrap();
            let mut byte = [0u8];
            for _ in 0..20 {
                server.read_exact(&mut byte).unwrap();
                server.write_all(&byte).unwrap();
            }
            server
        });
        let mut data = vec![0u8; 8 << 20];
        client.read_exact(&mut data).unwrap();
        let mut byte = [1u8];
        for _ in 0..20 {
            client.write_all(&byte).unwrap();
            client.read_exact(&mut byte).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let server = writer.join().unwrap();

        for (side, socket) in [("sender", &server), ("receiver", &client)] {
            let info = read(socket);
            eprintln!("{side}: {info:?}");
            if cfg!(not(any(target_os = "linux", target_os = "macos", windows))) {
                assert_eq!(info, None);
                continue;
            }
            let info = info.unwrap_or_else(|| panic!("{side}: the OS gave no TCP counters"));
            // macOS reads 1 ms here. Whether Windows's estimate over
            // loopback can be 0 µs is not known, so there it need only be
            // present.
            assert!(
                info.srtt_us.is_some_and(|us| us > 0 || cfg!(windows)),
                "{side}: no round trip: {info:?}"
            );
            // 8 MB went one way: at most a few segments of it again.
            match (info.resent, info.resent_bytes) {
                (Some(segments), _) => assert!(segments <= 32, "{side}: {info:?}"),
                (None, Some(bytes)) => assert!(bytes <= 1 << 20, "{side}: {info:?}"),
                (None, None) => panic!("{side}: no resend count: {info:?}"),
            }
            assert!(info.timeouts.is_none_or(|t| t <= 4), "{side}: {info:?}");
        }
    }
}
