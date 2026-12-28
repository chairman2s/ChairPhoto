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

/// The networks a review can open on, in the order the system lists its interfaces. Empty
/// when there is none (no Wi-Fi or cable, only a VPN, or not a unix system).
pub fn home_networks() -> Vec<Lan> {
    let mut out: Vec<Lan> = Vec::new();
    for (address, mask, flags) in interfaces() {
        if let Ok(lan) = home_network(address, mask, flags) {
            if !out.contains(&lan) {
                out.push(lan);
            }
        }
    }
    out
}

/// Every IPv4 address of this computer with its mask and flags.
#[cfg(unix)]
fn interfaces() -> Vec<(Ipv4Addr, Option<Ipv4Addr>, Flags)> {
    let mut out = Vec::new();
    // SAFETY: `getifaddrs` either fails and leaves `head` null, which is not read, or gives
    // a linked list that stays valid until `freeifaddrs`, called once below. Of each node
    // only fields `getifaddrs(3)` documents are read; `ifa_addr` and `ifa_netmask` may be
    // null and are checked, and each is read as a `sockaddr_in` only when its family says so.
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
            out.push((v4(ifa.ifa_addr), mask, flags));
        }
        libc::freeifaddrs(head);
    }
    out
}

#[cfg(not(unix))]
fn interfaces() -> Vec<(Ipv4Addr, Option<Ipv4Addr>, Flags)> {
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
        for lan in home_networks() {
            assert!(!lan.address.is_loopback() && (lan.address.is_private() || lan.address.is_link_local()), "{lan:?}");
            assert!(u32::from(lan.mask) >= SLASH_24, "{lan:?}");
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
