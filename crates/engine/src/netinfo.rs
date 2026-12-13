//! What kind of link a local address is on: wired, Wi-Fi or virtual, and
//! how fast. The receiver ranks the paths
//! to a sender by it. Every answer may be [`Medium::Unknown`] and no speed:
//! the OS may not say, and ranking copes.

use std::fmt;
use std::net::IpAddr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Medium {
    Wired,
    Wireless,
    /// Loopback, VPN tunnels, VM and container bridges.
    Virtual,
    Unknown,
}

/// The link under one local address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Link {
    pub medium: Medium,
    /// Link speed in Mbit/s, if the OS reports one.
    pub mbps: Option<u64>,
}

impl Link {
    pub const UNKNOWN: Link = Link {
        medium: Medium::Unknown,
        mbps: None,
    };
}

impl fmt::Display for Link {
    /// "wired 2.5 Gbit/s", "Wi-Fi 866 Mbit/s", "virtual", or "" if nothing
    /// is known.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let medium = match self.medium {
            Medium::Wired => "wired",
            Medium::Wireless => "Wi-Fi",
            Medium::Virtual => "virtual",
            Medium::Unknown => "",
        };
        let speed = match self.mbps {
            Some(mbps) if mbps >= 1000 => {
                let gbps = mbps as f64 / 1000.0;
                if mbps % 1000 == 0 {
                    format!("{gbps:.0} Gbit/s")
                } else {
                    format!("{gbps:.1} Gbit/s")
                }
            }
            Some(mbps) => format!("{mbps} Mbit/s"),
            None => String::new(),
        };
        match (medium, speed.as_str()) {
            ("", "") => Ok(()),
            (m, "") => f.write_str(m),
            ("", s) => f.write_str(s),
            (m, s) => write!(f, "{m} {s}"),
        }
    }
}

/// The link of the local interface that has `ip`.
pub fn link_of(ip: IpAddr) -> Link {
    let ip = ip.to_canonical();
    if ip.is_loopback() {
        return Link {
            medium: Medium::Virtual,
            mbps: None,
        };
    }
    let Some(interface) = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .find(|i| i.ip() == ip)
    else {
        return Link::UNKNOWN;
    };
    // The OS calls can misbehave on odd drivers; never let that unwind.
    std::panic::catch_unwind(|| imp::link(&interface.name, interface.index))
        .unwrap_or(Link::UNKNOWN)
}

/// Whether the interface that has `ip` has only link-local addresses: a
/// bare cable to another PC, with no DHCP server on it.
pub fn bare_link(ip: IpAddr) -> bool {
    let all = if_addrs::get_if_addrs().unwrap_or_default();
    let ip = ip.to_canonical();
    let Some(name) = all.iter().find(|i| i.ip() == ip).map(|i| i.name.clone()) else {
        return false;
    };
    all.iter()
        .filter(|i| i.name == name)
        .all(|i| crate::discovery::is_link_local(i.ip()))
}

#[cfg(target_os = "macos")]
mod imp {
    //! `getifaddrs` gives each interface's `if_data` (type and baud rate);
    //! the functional type (as `ifconfig -v` prints it) tells Wi-Fi from
    //! wired, since macOS reports both as Ethernet.

    use std::ffi::CString;

    use super::{Link, Medium};

    /// `_IOWR('i', 173, struct ifreq)`.
    const SIOCGIFFUNCTIONALTYPE: libc::c_ulong = 0xC020_69AD;
    const IFRTYPE_FUNCTIONAL_LOOPBACK: u32 = 1;
    const IFRTYPE_FUNCTIONAL_WIRED: u32 = 2;
    const IFRTYPE_FUNCTIONAL_WIFI_INFRA: u32 = 3;
    const IFRTYPE_FUNCTIONAL_WIFI_AWDL: u32 = 4;
    const IFT_LOOP: u8 = 0x18;
    const IFT_GIF: u8 = 0x37;
    const IFT_STF: u8 = 0x39;
    const IFT_OTHER: u8 = 0x01;
    const IFT_BRIDGE: u8 = 0xd1;

    #[repr(C)]
    struct IfreqFunctionalType {
        name: [libc::c_char; libc::IFNAMSIZ],
        functional_type: u32,
        _pad: [u8; 12],
    }

    pub fn link(name: &str, _index: Option<u32>) -> Link {
        let (ty, baud) = if_data(name).unwrap_or((0, 0));
        classify(ty, baud, functional_type(name))
    }

    fn classify(ty: u8, baud: u64, functional: Option<u32>) -> Link {
        // macOS reports a VM bridge as functionally wired. Trust the
        // bridge type first or starting a VM can pull a working stream
        // off Wi-Fi until the bridge disappears and failover kicks in.
        if ty == IFT_BRIDGE {
            return Link {
                medium: Medium::Virtual,
                mbps: None,
            };
        }
        let medium = match functional {
            Some(IFRTYPE_FUNCTIONAL_WIRED) => Medium::Wired,
            Some(IFRTYPE_FUNCTIONAL_WIFI_INFRA | IFRTYPE_FUNCTIONAL_WIFI_AWDL) => Medium::Wireless,
            Some(IFRTYPE_FUNCTIONAL_LOOPBACK) => Medium::Virtual,
            _ => match ty {
                IFT_LOOP | IFT_GIF | IFT_STF | IFT_OTHER => Medium::Virtual,
                _ => Medium::Unknown,
            },
        };
        Link {
            medium,
            mbps: (baud > 0 && medium != Medium::Virtual).then_some(baud / 1_000_000),
        }
    }

    #[test]
    fn a_virtual_bridge_reporting_wired_does_not_outrank_wifi() {
        // Observed on bridge100 while an Apple container was running.
        let bridge = classify(IFT_BRIDGE, 0, Some(IFRTYPE_FUNCTIONAL_WIRED));
        assert_eq!(
            bridge,
            Link {
                medium: Medium::Virtual,
                mbps: None
            }
        );
        // Both physical links report Ethernet at the link layer.
        let ethernet = 0x06;
        assert_eq!(
            classify(ethernet, 748_000_000, Some(IFRTYPE_FUNCTIONAL_WIFI_INFRA)),
            Link {
                medium: Medium::Wireless,
                mbps: Some(748)
            },
        );
        assert_eq!(
            classify(ethernet, 1_000_000_000, Some(IFRTYPE_FUNCTIONAL_WIRED)),
            Link {
                medium: Medium::Wired,
                mbps: Some(1000)
            },
        );
    }

    /// (`ifi_type`, `ifi_baudrate`) of the interface's link-layer entry.
    fn if_data(name: &str) -> Option<(u8, u64)> {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: getifaddrs fills `list`, freed below; entries are only
        // read while it lives.
        if unsafe { libc::getifaddrs(&mut list) } != 0 {
            return None;
        }
        let mut found = None;
        let mut entry = list;
        while !entry.is_null() {
            // SAFETY: `entry` is a node of the list getifaddrs returned.
            let ifa = unsafe { &*entry };
            entry = ifa.ifa_next;
            if ifa.ifa_addr.is_null() || ifa.ifa_data.is_null() || ifa.ifa_name.is_null() {
                continue;
            }
            // SAFETY: non-null pointers into the live list.
            let (family, ifa_name) = unsafe {
                (
                    i32::from((*ifa.ifa_addr).sa_family),
                    std::ffi::CStr::from_ptr(ifa.ifa_name),
                )
            };
            if family != libc::AF_LINK || ifa_name.to_bytes() != name.as_bytes() {
                continue;
            }
            // SAFETY: for AF_LINK entries ifa_data points to an if_data.
            let data = unsafe { &*(ifa.ifa_data as *const libc::if_data) };
            found = Some((data.ifi_type, u64::from(data.ifi_baudrate)));
            break;
        }
        // SAFETY: the list from getifaddrs, freed once.
        unsafe { libc::freeifaddrs(list) };
        found
    }

    fn functional_type(name: &str) -> Option<u32> {
        let cname = CString::new(name).ok()?;
        let bytes = cname.as_bytes_with_nul();
        if bytes.len() > libc::IFNAMSIZ {
            return None;
        }
        let mut request = IfreqFunctionalType {
            name: [0; libc::IFNAMSIZ],
            functional_type: 0,
            _pad: [0; 12],
        };
        for (to, from) in request.name.iter_mut().zip(bytes) {
            *to = *from as libc::c_char;
        }
        // SAFETY: a datagram socket only for the ioctl, closed below; the
        // request is an ifreq-sized buffer the ioctl reads and writes.
        unsafe {
            let socket = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
            if socket < 0 {
                return None;
            }
            let ok = libc::ioctl(socket, SIOCGIFFUNCTIONALTYPE, &mut request) == 0;
            libc::close(socket);
            ok.then_some(request.functional_type)
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    //! sysfs: `speed` in Mbit/s, `wireless` (or `phy80211`) for Wi-Fi, and
    //! no `device` for virtual interfaces (bridges, tunnels, veth).

    use std::path::Path;

    use super::{Link, Medium};

    pub fn link(name: &str, _index: Option<u32>) -> Link {
        if name.contains('/') || name.starts_with('.') {
            return super::Link::UNKNOWN;
        }
        let dir = Path::new("/sys/class/net").join(name);
        let medium = if dir.join("wireless").exists() || dir.join("phy80211").exists() {
            Medium::Wireless
        } else if !dir.join("device").exists() {
            Medium::Virtual
        } else {
            Medium::Wired
        };
        let mbps = std::fs::read_to_string(dir.join("speed"))
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .filter(|&mbps| mbps > 0)
            .map(|mbps| mbps as u64);
        Link { medium, mbps }
    }
}

#[cfg(windows)]
mod imp {
    //! `GetIfEntry2`: the interface type (71 is Wi-Fi), whether it is
    //! hardware, and its transmit speed in bit/s.

    use windows_sys::Win32::NetworkManagement::IpHelper::{GetIfEntry2, MIB_IF_ROW2};

    use super::{Link, Medium};

    const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    const IF_TYPE_IEEE80211: u32 = 71;
    const IF_TYPE_TUNNEL: u32 = 131;
    /// `InterfaceAndOperStatusFlags`: bit 0 is `HardwareInterface`.
    const HARDWARE_INTERFACE: u8 = 1;

    pub fn link(_name: &str, index: Option<u32>) -> Link {
        let Some(index) = index else {
            return Link::UNKNOWN;
        };
        // SAFETY: MIB_IF_ROW2 is plain data; all-zero is a valid value to
        // fill in, and GetIfEntry2 reads only InterfaceIndex/Luid from it.
        let mut row: MIB_IF_ROW2 = unsafe { std::mem::zeroed() };
        row.InterfaceIndex = index;
        // SAFETY: `row` is a valid, writable MIB_IF_ROW2.
        if unsafe { GetIfEntry2(&mut row) } != 0 {
            return Link::UNKNOWN;
        }
        let hardware = row.InterfaceAndOperStatusFlags._bitfield & HARDWARE_INTERFACE != 0;
        let medium = match row.Type {
            IF_TYPE_IEEE80211 => Medium::Wireless,
            IF_TYPE_SOFTWARE_LOOPBACK | IF_TYPE_TUNNEL => Medium::Virtual,
            IF_TYPE_ETHERNET_CSMACD if hardware => Medium::Wired,
            // Hyper-V's vEthernet, VPN adapters and the like.
            IF_TYPE_ETHERNET_CSMACD => Medium::Virtual,
            _ => Medium::Unknown,
        };
        let mbps = (row.TransmitLinkSpeed > 0 && row.TransmitLinkSpeed != u64::MAX)
            .then_some(row.TransmitLinkSpeed / 1_000_000);
        Link {
            medium,
            mbps: if medium == Medium::Virtual {
                None
            } else {
                mbps
            },
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod imp {
    use super::Link;

    pub fn link(_name: &str, _index: Option<u32>) -> Link {
        Link::UNKNOWN
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_reads_as_medium_and_speed() {
        let link = |medium, mbps| Link { medium, mbps }.to_string();
        assert_eq!(link(Medium::Wired, Some(2500)), "wired 2.5 Gbit/s");
        assert_eq!(link(Medium::Wired, Some(1000)), "wired 1 Gbit/s");
        assert_eq!(link(Medium::Wireless, Some(866)), "Wi-Fi 866 Mbit/s");
        assert_eq!(link(Medium::Virtual, None), "virtual");
        assert_eq!(link(Medium::Unknown, Some(100)), "100 Mbit/s");
        assert_eq!(Link::UNKNOWN.to_string(), "");
    }

    #[test]
    fn loopback_is_virtual_and_an_address_nobody_has_is_unknown() {
        assert_eq!(link_of([127, 0, 0, 1].into()).medium, Medium::Virtual);
        assert_eq!(link_of([192, 0, 2, 77].into()), Link::UNKNOWN);
    }

    /// `cargo test -p engine netinfo -- --ignored --nocapture` lists what
    /// this machine says about its interfaces.
    #[test]
    #[ignore]
    fn print_this_machines_links() {
        for i in if_addrs::get_if_addrs().unwrap() {
            println!(
                "{:10} {:40} {:?} bare={}",
                i.name,
                i.ip().to_string(),
                link_of(i.ip()),
                bare_link(i.ip())
            );
        }
    }
}
