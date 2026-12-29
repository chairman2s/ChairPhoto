//! Which address is the home network's, and who is on it.
//!
//! A review listens on one interface's own IPv4 address, never on all of them, and answers
//! only peers of that interface's network. The rules are LocalSend's (docs/localsend.md,
//! "Privacy posture"): no loopback, no point-to-point interface (a VPN or a tunnel), and
//! nothing wider than a /24 — on a wider network only the 256 addresses around the
//! computer's own are answered. On top of that the address must be a private one (RFC 1918
//! or link-local): a computer with a public address has no home network to keep to.

use std::net::{IpAddr, Ipv4Addr};

/// The network a review is open to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lan {
    /// This computer's address there: what the review listens on.
    pub address: Ipv4Addr,
    /// The network's mask, at least 255.255.255.0.
    pub mask: Ipv4Addr,
}

const SLASH_24: u32 = 0xFFFF_FF00;

impl Lan {
    /// Whether `peer` is on this network.
    pub fn holds(&self, peer: IpAddr) -> bool {
        let peer = match peer {
            IpAddr::V4(v4) => v4,
            // A v4 peer on a dual-stack socket; a review never binds one, so this is caution.
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => v4,
                None => return false,
            },
        };
        let mask = u32::from(self.mask);
        u32::from(peer) & mask == u32::from(self.address) & mask
    }

    /// For the owner: "192.168.178.x".
    pub fn label(&self) -> String {
        let [a, b, c, _] = self.address.octets();
        format!("{a}.{b}.{c}.x")
    }

    /// The computer itself, for tests: `127.0.0.1` and nothing else.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn loopback() -> Lan {
        Lan { address: Ipv4Addr::LOCALHOST, mask: Ipv4Addr::new(255, 255, 255, 255) }
    }
}

/// Why an interface is not offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotHome {
    Down,
    Loopback,
    /// A VPN or a tunnel.
    PointToPoint,
    /// Not an address of a private network.
    Public,
    NoMask,
}

/// Interface flags as `getifaddrs(3)` gives them, named so the rule can be tested without one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flags {
    pub up: bool,
    pub running: bool,
    pub loopback: bool,
    pub point_to_point: bool,
}

/// The network of an interface with this address, mask and flags, when a review may open on it.
pub fn home_network(address: Ipv4Addr, mask: Option<Ipv4Addr>, flags: Flags) -> Result<Lan, NotHome> {
    if flags.loopback || address.is_loopback() {
        return Err(NotHome::Loopback);
    }
    if !flags.up || !flags.running {
        return Err(NotHome::Down);
    }
    if flags.point_to_point {
        return Err(NotHome::PointToPoint);
    }
    if !(address.is_private() || address.is_link_local()) {
        return Err(NotHome::Public);
    }
    let mask = mask.map(u32::from).filter(|m| *m != 0).ok_or(NotHome::NoMask)?;
    Ok(Lan { address, mask: Ipv4Addr::from(mask | SLASH_24) })
}

/// A network a review can open on, with what tells the owner which one it is.
///
/// "Private address, not a tunnel" is all the rule can see. It is also true of a container
/// or virtual-machine bridge on this computer, and of a café's Wi-Fi: so the form names the
/// interface and the address, puts the network the computer reaches the internet through
/// first, and the owner chooses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Network {
    pub lan: Lan,
    /// The interface's name as the system has it: `wlan0`, `enp3s0`, `docker0`.
    pub interface: String,
    /// The computer's default route goes through it: the network it is "on".
    pub default_route: bool,
    /// Made by software on this computer (a bridge for containers or virtual machines),
    /// not a network card.
    pub made_up: bool,
}

impl Network {
    /// For the owner: "wlan0 · 192.168.178.24", with what kind it is when that is known.
    pub fn label(&self) -> String {
        let kind = match (self.default_route, self.made_up) {
            (true, _) => " (this computer's network)",
            (false, true) => " (virtual: containers or a virtual machine)",
            (false, false) => "",
        };
        format!("{} \u{b7} {}{kind}", self.interface, self.lan.address)
    }
}

/// The order networks are offered in: the default route's first, a made-up one last.
fn offer_order(mut networks: Vec<Network>) -> Vec<Network> {
    networks.sort_by_key(|n| (!n.default_route, n.made_up));
    networks
}

/// The networks a review can open on, the one the computer's default route goes through
/// first and virtual ones last. Empty when there is none (no Wi-Fi or cable, only a VPN, or
/// not a unix system).
pub fn home_networks() -> Vec<Network> {
    let default = default_route_interface();
    let mut out: Vec<Network> = Vec::new();
    for (interface, address, mask, flags) in interfaces() {
        if let Ok(lan) = home_network(address, mask, flags) {
            if !out.iter().any(|n| n.lan == lan) {
                let made_up = is_made_up(&interface);
                out.push(Network { lan, default_route: default.as_deref() == Some(interface.as_str()), made_up, interface });
            }
        }
    }
    // Test builds only (the `test-hooks` feature never reaches the shipped binary): the
    // app can be tried on a computer that is on no home network, such as a build machine.
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("CHAIRPHOTO_REVIEW_ON_LOOPBACK").is_some() {
        out.push(Network { lan: Lan::loopback(), interface: "lo".into(), default_route: false, made_up: true });
    }
    offer_order(out)
}

/// Whether `lan` is one of this computer's home networks now.
pub fn is_home_network(lan: Lan) -> bool {
    #[cfg(any(test, feature = "test-hooks"))]
    if lan == Lan::loopback() {
        return true;
    }
    home_networks().iter().any(|n| n.lan == lan)
}

/// The interface of the default route with the lowest metric, from a routing table in the
/// form of Linux's `/proc/net/route`.
fn default_route_of(table: &str) -> Option<String> {
    let mut best: Option<(u64, String)> = None;
    for line in table.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [interface, destination, _gateway, flags, _, _, metric, mask, ..] = fields.as_slice() else { continue };
        // Up (1), and to everywhere.
        let up = u32::from_str_radix(flags, 16).is_ok_and(|f| f & 1 == 1);
        if *destination != "00000000" || *mask != "00000000" || !up {
            continue;
        }
        let metric: u64 = metric.parse().unwrap_or(u64::MAX);
        if best.as_ref().is_none_or(|(m, _)| metric < *m) {
            best = Some((metric, interface.to_string()));
        }
    }
    best.map(|(_, interface)| interface)
}

/// `None` where the system has no such table to read (then no network is put first).
fn default_route_interface() -> Option<String> {
    default_route_of(&std::fs::read_to_string("/proc/net/route").ok()?)
}

/// Linux lists the interfaces that are no device under `/sys/devices/virtual/net`. An
/// interface name comes from the system's own list, not from anyone on the network.
fn is_made_up(interface: &str) -> bool {
    !interface.is_empty() && !interface.contains(['/', '.']) && std::path::Path::new("/sys/devices/virtual/net").join(interface).exists()
}

/// Whether this computer has `address` on an interface that is up now. `None` where that
/// cannot be told (not a unix system, or the system would not list its interfaces).
pub fn has_address(address: Ipv4Addr) -> Option<bool> {
    let all = interfaces();
    if all.is_empty() {
        return None;
    }
    Some(all.iter().any(|(_, a, _, flags)| *a == address && flags.up))
}

/// Every IPv4 address of this computer with its mask and flags.
#[cfg(unix)]
fn interfaces() -> Vec<(String, Ipv4Addr, Option<Ipv4Addr>, Flags)> {
    let mut out = Vec::new();
    // SAFETY: `getifaddrs` either fails and leaves `head` null, which is not read, or gives
    // a linked list that stays valid until `freeifaddrs`, called once below. Of each node
    // only fields `getifaddrs(3)` documents are read; `ifa_addr`, `ifa_netmask` and
    // `ifa_name` may be null and are checked, and each is read as a `sockaddr_in` only when its family says so.
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return out;
        }
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            cur = ifa.ifa_next;
            if ifa.ifa_addr.is_null() || i32::from((*ifa.ifa_addr).sa_family) != libc::AF_INET {
                continue;
            }
            let v4 = |sa: *const libc::sockaddr| Ipv4Addr::from(u32::from_be((*(sa as *const libc::sockaddr_in)).sin_addr.s_addr));
            let mask = (!ifa.ifa_netmask.is_null() && i32::from((*ifa.ifa_netmask).sa_family) == libc::AF_INET).then(|| v4(ifa.ifa_netmask));
            let has = |flag: libc::c_int| ifa.ifa_flags & flag as libc::c_uint != 0;
            let flags = Flags { up: has(libc::IFF_UP), running: has(libc::IFF_RUNNING), loopback: has(libc::IFF_LOOPBACK), point_to_point: has(libc::IFF_POINTOPOINT) };
            // `ifa_name` is a NUL-terminated name owned by the list (`getifaddrs(3)`).
            let name = if ifa.ifa_name.is_null() { String::new() } else { std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned() };
            out.push((name, v4(ifa.ifa_addr), mask, flags));
        }
        libc::freeifaddrs(head);
    }
    out
}

#[cfg(not(unix))]
fn interfaces() -> Vec<(String, Ipv4Addr, Option<Ipv4Addr>, Flags)> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    const UP: Flags = Flags { up: true, running: true, loopback: false, point_to_point: false };

    fn ip(text: &str) -> Ipv4Addr {
        text.parse().unwrap()
    }

    #[test]
    fn a_home_network_is_private_up_and_not_a_tunnel() {
        let home = home_network(ip("192.168.178.24"), Some(ip("255.255.255.0")), UP).unwrap();
        assert_eq!(home, Lan { address: ip("192.168.178.24"), mask: ip("255.255.255.0") });
        assert_eq!(home.label(), "192.168.178.x");
        assert!(home_network(ip("10.0.0.5"), Some(ip("255.255.255.0")), UP).is_ok());
        assert!(home_network(ip("172.20.1.5"), Some(ip("255.255.255.0")), UP).is_ok());
        assert!(home_network(ip("169.254.3.4"), Some(ip("255.255.0.0")), UP).is_ok(), "two devices with no router");

        assert_eq!(home_network(ip("127.0.0.1"), Some(ip("255.0.0.0")), Flags { loopback: true, ..UP }), Err(NotHome::Loopback));
        assert_eq!(home_network(ip("127.0.0.1"), Some(ip("255.0.0.0")), UP), Err(NotHome::Loopback), "whatever the flags say");
        assert_eq!(home_network(ip("10.8.0.2"), Some(ip("255.255.255.0")), Flags { point_to_point: true, ..UP }), Err(NotHome::PointToPoint), "a VPN");
        assert_eq!(home_network(ip("192.168.1.2"), Some(ip("255.255.255.0")), Flags { running: false, ..UP }), Err(NotHome::Down), "a cable that is not plugged in");
        assert_eq!(home_network(ip("192.168.1.2"), Some(ip("255.255.255.0")), Flags { up: false, ..UP }), Err(NotHome::Down));
        assert_eq!(home_network(ip("203.0.113.7"), Some(ip("255.255.255.0")), UP), Err(NotHome::Public));
        assert_eq!(home_network(ip("100.64.0.7"), Some(ip("255.192.0.0")), UP), Err(NotHome::Public), "a carrier's shared address space is not a home");
        assert_eq!(home_network(ip("192.168.1.2"), None, UP), Err(NotHome::NoMask));
        assert_eq!(home_network(ip("192.168.1.2"), Some(ip("0.0.0.0")), UP), Err(NotHome::NoMask));
    }

    #[test]
    fn only_the_networks_own_addresses_are_answered() {
        let home = home_network(ip("192.168.178.24"), Some(ip("255.255.255.0")), UP).unwrap();
        assert!(home.holds(IpAddr::V4(ip("192.168.178.1"))));
        assert!(home.holds(IpAddr::V4(ip("192.168.178.255"))));
        assert!(!home.holds(IpAddr::V4(ip("192.168.179.1"))));
        assert!(!home.holds(IpAddr::V4(ip("8.8.8.8"))));
        assert!(!home.holds(IpAddr::V4(ip("127.0.0.1"))));
        assert!(!home.holds("::1".parse().unwrap()));
        assert!(!home.holds("fe80::1".parse().unwrap()));
        assert!(home.holds("::ffff:192.168.178.9".parse().unwrap()));
        assert!(!home.holds("::ffff:192.168.9.9".parse().unwrap()));
    }

    #[test]
    fn a_wide_network_is_answered_a_slash_24_around_this_computer() {
        let wide = home_network(ip("10.3.7.20"), Some(ip("255.0.0.0")), UP).unwrap();
        assert_eq!(wide.mask, ip("255.255.255.0"));
        assert!(wide.holds(IpAddr::V4(ip("10.3.7.200"))));
        assert!(!wide.holds(IpAddr::V4(ip("10.3.8.20"))));
        // A smaller one keeps its own size.
        let small = home_network(ip("192.168.1.130"), Some(ip("255.255.255.128")), UP).unwrap();
        assert!(small.holds(IpAddr::V4(ip("192.168.1.200"))));
        assert!(!small.holds(IpAddr::V4(ip("192.168.1.20"))));
    }

    #[test]
    fn the_real_interfaces_never_offer_loopback_or_a_public_address() {
        for network in home_networks() {
            let lan = network.lan;
            assert!(is_home_network(lan) && has_address(lan.address) == Some(true), "{network:?}");
            assert!(!lan.address.is_loopback() && (lan.address.is_private() || lan.address.is_link_local()), "{lan:?}");
            assert!(u32::from(lan.mask) >= SLASH_24, "{lan:?}");
        }
    }

    #[test]
    fn the_network_the_computer_is_on_comes_first_and_a_made_up_one_last() {
        let table = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                     docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n\
                     eth0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
                     wlan0\t00000000\t01B2A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
                     tun0\t00000000\t00000000\t0002\t0\t0\t1\t00000000\t0\t0\t0\n\
                     wlan0\t00B2A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n";
        assert_eq!(default_route_of(table).as_deref(), Some("wlan0"), "the lowest metric of the routes that are up");
        assert_eq!(default_route_of("Iface\tDestination\n"), None);
        assert_eq!(default_route_of("nonsense\n\u{0}\u{0}\n"), None);
        let network = |interface: &str, address: &str, default_route, made_up| Network { lan: home_network(ip(address), Some(ip("255.255.255.0")), UP).unwrap(), interface: interface.into(), default_route, made_up };
        let offered = offer_order(vec![network("docker0", "172.17.0.1", false, true), network("eth1", "10.0.0.5", false, false), network("wlan0", "192.168.178.24", true, false)]);
        assert_eq!(offered.iter().map(|n| n.interface.as_str()).collect::<Vec<_>>(), ["wlan0", "eth1", "docker0"]);
        assert_eq!(offered[0].label(), "wlan0 \u{b7} 192.168.178.24 (this computer's network)");
        assert_eq!(offered[1].label(), "eth1 \u{b7} 10.0.0.5");
        assert_eq!(offered[2].label(), "docker0 \u{b7} 172.17.0.1 (virtual: containers or a virtual machine)");
        assert!(!is_made_up("../../etc") && !is_made_up(""));
    }

    #[test]
    fn an_address_the_computer_does_not_have_is_known_to_be_gone() {
        if cfg!(unix) {
            assert_eq!(has_address(Ipv4Addr::LOCALHOST), Some(true));
            assert_eq!(has_address(ip("203.0.113.9")), Some(false));
            assert!(!is_home_network(Lan { address: ip("192.168.250.250"), mask: ip("255.255.255.0") }) || has_address(ip("192.168.250.250")) == Some(true));
        }
    }

    #[test]
    fn the_test_network_is_this_computer_alone() {
        let lo = Lan::loopback();
        assert!(lo.holds(IpAddr::V4(ip("127.0.0.1"))));
        assert!(!lo.holds(IpAddr::V4(ip("127.0.0.2"))));
        assert!(!lo.holds(IpAddr::V4(ip("192.168.1.1"))));
    }
}
