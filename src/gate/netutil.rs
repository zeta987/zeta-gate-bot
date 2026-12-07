//! Client IP derivation behind Traefik and Cloudflare.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::LazyLock;

use axum::http::HeaderMap;
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use thiserror::Error;

// Cloudflare's ips-v4 and ips-v6 lists, as pinned by the legacy implementation.
static CLOUDFLARE_RANGES: LazyLock<Vec<IpNet>> = LazyLock::new(|| {
    parse_networks(&[
        "173.245.48.0/20",
        "103.21.244.0/22",
        "103.22.200.0/22",
        "103.31.4.0/22",
        "141.101.64.0/18",
        "108.162.192.0/18",
        "190.93.240.0/20",
        "188.114.96.0/20",
        "197.234.240.0/22",
        "198.41.128.0/17",
        "162.158.0.0/15",
        "104.16.0.0/13",
        "104.24.0.0/14",
        "172.64.0.0/13",
        "131.0.72.0/22",
        "2400:cb00::/32",
        "2606:4700::/32",
        "2803:f800::/32",
        "2405:b500::/32",
        "2405:8100::/32",
        "2a06:98c0::/29",
        "2c0f:f248::/32",
    ])
    .expect("valid Cloudflare networks")
});

// CPython 3.13 ipaddress.is_private includes more than RFC 1918 and IPv6 ULA.
// Mapped addresses are normalized to IPv4 before proxy trust is assessed.
static PRIVATE_NETWORKS: LazyLock<Vec<IpNet>> = LazyLock::new(|| {
    parse_networks(&[
        "0.0.0.0/8",
        "10.0.0.0/8",
        "127.0.0.0/8",
        "169.254.0.0/16",
        "172.16.0.0/12",
        "192.0.0.0/24",
        "192.0.2.0/24",
        "192.168.0.0/16",
        "198.18.0.0/15",
        "198.51.100.0/24",
        "203.0.113.0/24",
        "240.0.0.0/4",
        "::/128",
        "::1/128",
        "64:ff9b:1::/48",
        "100::/64",
        "2001::/23",
        "2001:db8::/32",
        "2002::/16",
        "3fff::/20",
        "fc00::/7",
        "fe80::/10",
    ])
    .expect("valid private networks")
});

static PRIVATE_EXCEPTIONS: LazyLock<Vec<IpNet>> = LazyLock::new(|| {
    parse_networks(&[
        "192.0.0.9/32",
        "192.0.0.10/32",
        "2001:1::1/128",
        "2001:1::2/128",
        "2001:3::/32",
        "2001:4:112::/48",
        "2001:20::/28",
        "2001:30::/28",
    ])
    .expect("valid private network exceptions")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("invalid network at entry {index}")]
pub struct NetworkError {
    pub index: usize,
}

pub fn parse_networks(values: &[impl AsRef<str>]) -> Result<Vec<IpNet>, NetworkError> {
    values
        .iter()
        .enumerate()
        .map(|(index, value)| (index, value.as_ref().trim()))
        .filter(|(_, value)| !value.is_empty())
        .map(|(index, value)| parse_network(value).ok_or(NetworkError { index: index + 1 }))
        .collect()
}

fn parse_network(value: &str) -> Option<IpNet> {
    let Some((addr, mask)) = value.split_once('/') else {
        return Some(IpNet::from(parse_address(value)?.addr));
    };
    let addr = parse_address(addr)?.addr;
    if mask.bytes().all(|byte| byte.is_ascii_digit()) {
        return IpNet::new(addr, mask.parse().ok()?).ok().map(|net| net.trunc());
    }
    let IpAddr::V4(addr) = addr else {
        return None;
    };
    let mask = mask.parse::<Ipv4Addr>().ok()?;
    Ipv4Net::with_netmask(addr, mask)
        .or_else(|_| Ipv4Net::with_netmask(addr, Ipv4Addr::from(!u32::from(mask))))
        .ok()
        .map(|net| IpNet::V4(net.trunc()))
}

#[derive(Clone, Copy)]
struct Address<'a> {
    addr: IpAddr,
    scope: Option<&'a str>,
}

impl std::fmt::Display for Address<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.addr)?;
        if let Some(scope) = self.scope {
            write!(f, "%{scope}")?;
        }
        Ok(())
    }
}

fn parse_address(value: &str) -> Option<Address<'_>> {
    if let Some((addr, scope)) = value.split_once('%') {
        if scope.is_empty() || scope.contains('%') {
            return None;
        }
        return Some(Address {
            addr: IpAddr::V6(addr.parse::<Ipv6Addr>().ok()?),
            scope: Some(scope),
        });
    }
    Some(Address {
        addr: value.parse().ok()?,
        scope: None,
    })
}

fn parse_ip(value: &str) -> Option<Address<'_>> {
    let addr = parse_address(value.trim())?;
    let canon = addr.addr.to_canonical();
    Some(Address {
        addr: canon,
        scope: addr.scope.filter(|_| canon.is_ipv6()),
    })
}

fn contains(networks: &[IpNet], address: IpAddr) -> bool {
    networks.iter().any(|net| net.contains(&address))
}

pub fn is_cloudflare(addr: IpAddr) -> bool {
    contains(&CLOUDFLARE_RANGES, addr.to_canonical())
}

pub fn ip_bucket(ip: &str) -> String {
    match parse_ip(ip) {
        Some(
            address @ Address {
                addr: IpAddr::V6(addr), ..
            },
        ) => {
            let network = Ipv6Net::new_assert(addr, 64).trunc();
            if addr == network.network() {
                return format!("{address}/64");
            }
            network.to_string()
        }
        Some(addr) => addr.to_string(),
        None => ip.to_owned(),
    }
}

/// Rate limits combine IPv6 subnets within a /56. Farm evidence keeps its /64.
pub(crate) fn rate_ip_bucket(ip: &str) -> String {
    match parse_ip(ip) {
        Some(Address {
            addr: IpAddr::V6(addr), ..
        }) => Ipv6Net::new_assert(addr, 56).trunc().to_string(),
        Some(address) => address.to_string(),
        None => ip.to_owned(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientAddress {
    pub ip: String,
    pub peer: String,
    pub via_cloudflare: bool,
}

pub fn resolve_client(
    headers: &HeaderMap,
    socket_ip: Option<&str>,
    trust_cloudflare: bool,
    trusted_networks: &[IpNet],
) -> ClientAddress {
    let socket = socket_ip.and_then(parse_ip);
    let mut peer = socket.unwrap_or(Address {
        addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        scope: None,
    });
    if let Some(socket) = socket {
        let trusted = if trusted_networks.is_empty() {
            contains(&PRIVATE_NETWORKS, socket.addr) && !contains(&PRIVATE_EXCEPTIONS, socket.addr)
        } else {
            contains(trusted_networks, socket.addr)
        };
        if trusted {
            // Traefik supplies the last hop. Treat repeated XFF lines as one ordered list.
            let last = headers.get_all("x-forwarded-for").iter().rev().find_map(|header| {
                header
                    .as_bytes()
                    .rsplit(|byte| *byte == b',')
                    .find(|part| !std::str::from_utf8(part).is_ok_and(|part| part.trim().is_empty()))
            });
            peer = last
                .and_then(|part| std::str::from_utf8(part).ok())
                .and_then(parse_ip)
                .unwrap_or(socket);
        }
    }
    let via_cloudflare = is_cloudflare(peer.addr);
    let ip = if trust_cloudflare && via_cloudflare {
        headers
            .get("cf-connecting-ip")
            .and_then(|value| std::str::from_utf8(value.as_bytes()).ok())
            .and_then(parse_ip)
            .unwrap_or(peer)
    } else {
        peer
    };
    ClientAddress {
        ip: ip.to_string(),
        peer: peer.to_string(),
        via_cloudflare,
    }
}
