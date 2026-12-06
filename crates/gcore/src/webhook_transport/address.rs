//! Target address resolution and Python `ipaddress.is_global` classification.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use super::{Resolver, WebhookError};

/// Python `IPv4Address._constants._private_networks`.
const V4_PRIVATE: [(Ipv4Addr, u8); 14] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 0, 170), 31),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
    (Ipv4Addr::new(255, 255, 255, 255), 32),
];
/// Python `IPv4Address._constants._private_networks_exceptions`.
const V4_EXCEPTIONS: [(Ipv4Addr, u8); 2] = [
    (Ipv4Addr::new(192, 0, 0, 9), 32),
    (Ipv4Addr::new(192, 0, 0, 10), 32),
];
/// Python `IPv4Address._constants._public_network`: shared address space, neither private
/// nor global.
const V4_SHARED: (Ipv4Addr, u8) = (Ipv4Addr::new(100, 64, 0, 0), 10);
/// Python `IPv6Address._constants._private_networks`.
const V6_PRIVATE: [(Ipv6Addr, u8); 11] = [
    (Ipv6Addr::LOCALHOST, 128),
    (Ipv6Addr::UNSPECIFIED, 128),
    (Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0, 0), 96),
    (Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0), 48),
    (Ipv6Addr::new(0x100, 0, 0, 0, 0, 0, 0, 0), 64),
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23),
    (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16),
    (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
    (Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7),
    (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
];
/// Python `IPv6Address._constants._private_networks_exceptions`.
const V6_EXCEPTIONS: [(Ipv6Addr, u8); 6] = [
    (Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 1), 128),
    (Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 2), 128),
    (Ipv6Addr::new(0x2001, 3, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2001, 4, 0x112, 0, 0, 0, 0, 0), 48),
    (Ipv6Addr::new(0x2001, 0x20, 0, 0, 0, 0, 0, 0), 28),
    (Ipv6Addr::new(0x2001, 0x30, 0, 0, 0, 0, 0, 0), 28),
];

/// Returns the target's addresses, in answer order without duplicates, at the URL's port.
///
/// An IP literal is its own answer and is never looked up. A failed or empty lookup is an
/// invalid request, as Python's `ValueError`.
pub(super) async fn lookup(
    resolver: &dyn Resolver,
    host: &str,
    literal: Option<IpAddr>,
    port: u16,
) -> Result<Vec<SocketAddr>, WebhookError> {
    if let Some(ip) = literal {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let answers = resolver
        .resolve(host, port)
        .await
        .map_err(|_| WebhookError::InvalidRequest)?;
    let mut seen = HashSet::new();
    let addresses: Vec<SocketAddr> = answers
        .into_iter()
        .filter(|answer| seen.insert(answer.ip()))
        .map(|mut answer| {
            answer.set_port(port);
            answer
        })
        .collect();
    if addresses.is_empty() {
        return Err(WebhookError::InvalidRequest);
    }
    Ok(addresses)
}

/// Refuses the whole answer when any address is not global, unless private targets are
/// allowed. Runs before any connection, so one bad answer refuses every address.
pub(super) fn check(addresses: &[SocketAddr], allow_private: bool) -> Result<(), WebhookError> {
    if allow_private || addresses.iter().all(|address| is_global(address.ip())) {
        Ok(())
    } else {
        Err(WebhookError::AddressRefused)
    }
}

/// Python `ipaddress.ip_address(...).is_global`; an IPv4-mapped address takes its IPv4 value.
fn is_global(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => v4_global(ip),
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(mapped) => v4_global(mapped),
            None => {
                let bits = u128::from(ip);
                let within = |&(net, prefix): &(Ipv6Addr, u8)| {
                    let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
                    bits & mask == u128::from(net)
                };
                !(V6_PRIVATE.iter().any(within) && !V6_EXCEPTIONS.iter().any(within))
            }
        },
    }
}

fn v4_global(ip: Ipv4Addr) -> bool {
    let bits = u32::from(ip);
    let within = |&(net, prefix): &(Ipv4Addr, u8)| {
        let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
        bits & mask == u32::from(net)
    };
    let private = V4_PRIVATE.iter().any(within) && !V4_EXCEPTIONS.iter().any(within);
    !within(&V4_SHARED) && !private
}

#[cfg(test)]
mod tests {
    use super::is_global;

    /// Each vector is Python 3.14 `ipaddress.ip_address(address).is_global`.
    #[test]
    fn global_classification_matches_python() {
        let vectors = [
            ("8.8.8.8", true),
            ("224.0.0.1", true),
            ("255.255.255.255", false),
            ("192.0.0.9", true),
            ("192.0.0.10", true),
            ("192.0.0.11", false),
            ("192.0.0.170", false),
            ("100.64.0.1", false),
            ("172.31.255.255", false),
            ("172.32.0.0", true),
            ("::ffff:8.8.8.8", true),
            ("::ffff:127.0.0.1", false),
            ("ff02::1", true),
            ("fec0::1", true),
            ("64:ff9b::808:808", true),
            ("64:ff9b:1::1", false),
            ("::8.8.8.8", true),
            ("::1", false),
            ("::", false),
            ("2001:3::1", true),
            ("2001:1::1", true),
            ("2001:1::3", false),
            ("2001:db8::1", false),
            ("3fff::1", false),
            ("2002::1", false),
            ("fe80::1", false),
            ("fd00::1", false),
            ("2606:4700::1", true),
        ];
        for (address, expected) in vectors {
            let ip = address.parse().expect("vector address");
            assert_eq!(is_global(ip), expected, "{address}");
        }
    }
}
