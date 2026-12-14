//! `web_fetch`: read a public web page as text, without becoming a proxy into private
//! networks.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// What kind of network an IP address belongs to, for server-side request forgery checks.
///
/// Only [`AddressClass::Public`] addresses are reachable by default.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddressClass {
    /// Globally routable.
    Public,
    /// `0.0.0.0/8` and `::`, which commonly reach the local host.
    Unspecified,
    /// `127.0.0.0/8` and `::1`.
    Loopback,
    /// RFC 1918 networks, IPv6 unique-local and the deprecated site-local range.
    Private,
    /// `100.64.0.0/10`, shared address space used behind carrier-grade NAT and by overlays.
    CarrierGradeNat,
    /// `169.254.0.0/16` and `fe80::/10`.
    LinkLocal,
    /// Cloud instance metadata endpoints.
    Metadata,
    /// `224.0.0.0/4` and `ff00::/8`.
    Multicast,
    /// `255.255.255.255`.
    Broadcast,
    /// Documentation, benchmarking, protocol-assignment and other ranges that are never a
    /// legitimate public destination.
    Reserved,
}

impl AddressClass {
    #[must_use]
    pub fn is_public(self) -> bool {
        self == Self::Public
    }

    /// A short lower-case description suitable for error messages.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Unspecified => "unspecified",
            Self::Loopback => "loopback",
            Self::Private => "private network",
            Self::CarrierGradeNat => "carrier-grade NAT",
            Self::LinkLocal => "link-local",
            Self::Metadata => "cloud metadata",
            Self::Multicast => "multicast",
            Self::Broadcast => "broadcast",
            Self::Reserved => "reserved",
        }
    }
}

/// Classify an address, looking through every IPv6 form that embeds an IPv4 address.
///
/// IPv4-mapped (`::ffff:a.b.c.d`), IPv4-compatible (`::a.b.c.d`), NAT64 (`64:ff9b::/96`
/// and `64:ff9b:1::/48`) and 6to4 (`2002::/16`) addresses take the class of the IPv4
/// address they carry, so they cannot be used to disguise a private destination.
#[must_use]
pub fn classify_address(address: IpAddr) -> AddressClass {
    match address {
        IpAddr::V4(address) => classify_v4(address),
        IpAddr::V6(address) => classify_v6(address),
    }
}

fn classify_v4(address: Ipv4Addr) -> AddressClass {
    let [a, b, c, d] = address.octets();
    match (a, b, c, d) {
        (169, 254, 169, 254) | (100, 100, 100, 200) | (192, 0, 0, 192) => AddressClass::Metadata,
        (255, 255, 255, 255) => AddressClass::Broadcast,
        (0, ..) => AddressClass::Unspecified,
        (127, ..) => AddressClass::Loopback,
        (10, ..) | (192, 168, ..) => AddressClass::Private,
        (172, 16..=31, ..) => AddressClass::Private,
        (100, 64..=127, ..) => AddressClass::CarrierGradeNat,
        (169, 254, ..) => AddressClass::LinkLocal,
        (224..=239, ..) => AddressClass::Multicast,
        // Protocol assignments, documentation (TEST-NET-1/2/3), 6to4 relay anycast,
        // benchmarking, and the former class E.
        (192, 0, 0, _)
        | (192, 0, 2, _)
        | (198, 51, 100, _)
        | (203, 0, 113, _)
        | (192, 88, 99, _)
        | (198, 18..=19, ..)
        | (240..=255, ..) => AddressClass::Reserved,
        _ => AddressClass::Public,
    }
}

fn classify_v6(address: Ipv6Addr) -> AddressClass {
    let segments = address.segments();
    let embedded = |high: u16, low: u16| {
        let [a, b] = high.to_be_bytes();
        let [c, d] = low.to_be_bytes();
        Ipv4Addr::new(a, b, c, d)
    };
    if address.is_unspecified() {
        return AddressClass::Unspecified;
    }
    if address.is_loopback() {
        return AddressClass::Loopback;
    }
    match segments {
        // IPv4-mapped and the deprecated IPv4-compatible form.
        [0, 0, 0, 0, 0, 0xffff, high, low] | [0, 0, 0, 0, 0, 0, high, low] => {
            classify_v4(embedded(high, low))
        }
        // NAT64 well-known and local-use prefixes.
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] | [0x64, 0xff9b, 1, _, _, _, high, low] => {
            classify_v4(embedded(high, low))
        }
        // 6to4 carries the IPv4 address right after the prefix.
        [0x2002, high, low, ..] => classify_v4(embedded(high, low)),
        // AWS IMDS over IPv6.
        [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254] => AddressClass::Metadata,
        [first, ..] if first & 0xfe00 == 0xfc00 => AddressClass::Private,
        [first, ..] if first & 0xffc0 == 0xfe80 => AddressClass::LinkLocal,
        [first, ..] if first & 0xffc0 == 0xfec0 => AddressClass::Private,
        [first, ..] if first & 0xff00 == 0xff00 => AddressClass::Multicast,
        // Documentation, discard-only, Teredo, ORCHID and benchmarking prefixes.
        [0x2001, 0x0db8, ..] | [0x0100, 0, 0, 0, ..] | [0x2001, 0, ..] => AddressClass::Reserved,
        [0x2001, second, ..] if second & 0xfff0 == 0x0010 || second & 0xfff0 == 0x0020 => {
            AddressClass::Reserved
        }
        [0x2001, 0x0002, 0, ..] => AddressClass::Reserved,
        _ => AddressClass::Public,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_ipv4_addresses() {
        use AddressClass::{
            Broadcast, CarrierGradeNat, LinkLocal, Loopback, Metadata, Multicast, Private, Public,
            Reserved, Unspecified,
        };
        for (address, expected) in [
            ("8.8.8.8", Public),
            ("1.1.1.1", Public),
            ("93.184.216.34", Public),
            ("172.15.255.255", Public),
            ("172.32.0.1", Public),
            ("100.63.255.255", Public),
            ("100.128.0.1", Public),
            ("169.253.1.1", Public),
            ("192.0.1.1", Public),
            ("198.17.255.255", Public),
            ("198.20.0.1", Public),
            ("223.255.255.255", Public),
            ("0.0.0.0", Unspecified),
            ("0.1.2.3", Unspecified),
            ("127.0.0.1", Loopback),
            ("127.255.255.254", Loopback),
            ("10.0.0.1", Private),
            ("10.255.255.255", Private),
            ("172.16.0.1", Private),
            ("172.31.255.255", Private),
            ("192.168.0.1", Private),
            ("192.168.255.255", Private),
            ("100.64.0.1", CarrierGradeNat),
            ("100.127.255.255", CarrierGradeNat),
            ("169.254.0.1", LinkLocal),
            ("169.254.170.2", LinkLocal),
            ("169.254.169.254", Metadata),
            ("100.100.100.200", Metadata),
            ("192.0.0.192", Metadata),
            ("224.0.0.1", Multicast),
            ("239.255.255.255", Multicast),
            ("255.255.255.255", Broadcast),
            ("240.0.0.1", Reserved),
            ("192.0.0.8", Reserved),
            ("192.0.2.1", Reserved),
            ("198.51.100.7", Reserved),
            ("203.0.113.9", Reserved),
            ("198.18.0.1", Reserved),
            ("198.19.255.255", Reserved),
            ("192.88.99.1", Reserved),
        ] {
            let parsed: IpAddr = address.parse().unwrap();
            assert_eq!(classify_address(parsed), expected, "{address}");
        }
    }

    #[test]
    fn classifies_ipv6_addresses() {
        use AddressClass::{
            LinkLocal, Loopback, Metadata, Multicast, Private, Public, Reserved, Unspecified,
        };
        for (address, expected) in [
            ("2606:4700:4700::1111", Public),
            ("2001:4860:4860::8888", Public),
            ("2a00:1450:4001:81b::200e", Public),
            ("::", Unspecified),
            ("::1", Loopback),
            ("fc00::1", Private),
            ("fd12:3456:789a::1", Private),
            ("fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", Private),
            ("fec0::1", Private),
            ("fe80::1", LinkLocal),
            ("febf::1", LinkLocal),
            ("ff02::1", Multicast),
            ("ff0e::1", Multicast),
            ("fd00:ec2::254", Metadata),
            ("2001:db8::1", Reserved),
            ("100::1", Reserved),
            ("2001::1", Reserved),
            ("2001:10::1", Reserved),
            ("2001:20::1", Reserved),
            ("2001:2::1", Reserved),
        ] {
            let parsed: IpAddr = address.parse().unwrap();
            assert_eq!(classify_address(parsed), expected, "{address}");
        }
    }

    #[test]
    fn ipv6_forms_embedding_ipv4_take_the_embedded_class() {
        use AddressClass::{
            CarrierGradeNat, LinkLocal, Loopback, Metadata, Private, Public, Unspecified,
        };
        for (address, expected) in [
            // IPv4-mapped.
            ("::ffff:127.0.0.1", Loopback),
            ("::ffff:7f00:1", Loopback),
            ("::ffff:10.0.0.1", Private),
            ("::ffff:192.168.1.1", Private),
            ("::ffff:169.254.169.254", Metadata),
            ("::ffff:100.64.0.1", CarrierGradeNat),
            ("::ffff:0.0.0.0", Unspecified),
            ("::ffff:8.8.8.8", Public),
            // IPv4-compatible (deprecated).
            ("::127.0.0.1", Loopback),
            ("::10.1.2.3", Private),
            ("::169.254.1.1", LinkLocal),
            // NAT64.
            ("64:ff9b::127.0.0.1", Loopback),
            ("64:ff9b::a00:1", Private),
            ("64:ff9b::808:808", Public),
            ("64:ff9b:1::169.254.169.254", Metadata),
            // 6to4.
            ("2002:7f00:1::1", Loopback),
            ("2002:c0a8:101::1", Private),
            ("2002:808:808::1", Public),
        ] {
            let parsed: IpAddr = address.parse().unwrap();
            assert_eq!(classify_address(parsed), expected, "{address}");
        }
    }

    #[test]
    fn only_public_addresses_are_public() {
        assert!(AddressClass::Public.is_public());
        for class in [
            AddressClass::Unspecified,
            AddressClass::Loopback,
            AddressClass::Private,
            AddressClass::CarrierGradeNat,
            AddressClass::LinkLocal,
            AddressClass::Metadata,
            AddressClass::Multicast,
            AddressClass::Broadcast,
            AddressClass::Reserved,
        ] {
            assert!(!class.is_public());
            assert!(!class.describe().is_empty());
        }
    }
}
