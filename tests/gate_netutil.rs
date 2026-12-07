use axum::http::HeaderMap;
use zeta_gate::gate::netutil::{ip_bucket, parse_networks, resolve_client};

fn proxy_headers(forwarded: &'static str, cf: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-for", forwarded.parse().unwrap());
    headers.insert("cf-connecting-ip", cf.parse().unwrap());
    headers
}

#[test]
fn uses_cloudflare_header_only_for_a_cloudflare_edge() {
    for edge in ["172.64.10.10", "2606:4700::1", "::ffff:172.64.10.10"] {
        let mut headers = proxy_headers("198.51.100.1", "2001:db8::5");
        headers.append("x-forwarded-for", edge.parse().unwrap());
        let result = resolve_client(&headers, Some("10.0.1.5"), true, &[]);
        assert!(result.via_cloudflare);
        assert_eq!(result.ip, "2001:db8::5");
        let disabled = resolve_client(&headers, Some("10.0.1.5"), false, &[]);
        assert!(disabled.via_cloudflare);
        assert_eq!(disabled.ip, result.peer);
    }
    let headers = proxy_headers("172.64.0.1, 9.9.9.9, ", "203.0.113.9");
    let result = resolve_client(&headers, Some("10.0.1.5"), true, &[]);
    assert!(!result.via_cloudflare);
    assert_eq!(result.ip, "9.9.9.9");
}

#[test]
fn trusts_only_configured_proxy_networks_when_present() {
    let headers = proxy_headers("172.64.1.1", "203.0.113.9");
    let nets = parse_networks(&["10.0.1.8/24"]).unwrap();
    assert_eq!(
        resolve_client(&headers, Some("::ffff:10.0.1.3"), true, &nets).ip,
        "203.0.113.9"
    );
    assert_eq!(
        resolve_client(&headers, Some("172.18.0.7"), true, &nets).ip,
        "172.18.0.7"
    );
    for peer in ["8.8.8.8", "100.64.0.1", "192.0.0.9", "192.0.0.10", "2001:1::1"] {
        let result = resolve_client(&headers, Some(peer), true, &[]);
        assert!(!result.via_cloudflare);
        assert_eq!(result.ip, peer);
    }
    for peer in ["192.0.0.8", "64:ff9b:1::1", "2002::1", "127.0.0.1"] {
        assert_eq!(resolve_client(&headers, Some(peer), true, &[]).ip, "203.0.113.9");
    }
}

#[test]
fn preserves_fallback_for_missing_or_invalid_addresses() {
    let headers = proxy_headers("172.64.1.1, invalid", "203.0.113.9");
    assert_eq!(resolve_client(&headers, Some("10.0.1.5"), true, &[]).ip, "10.0.1.5");
    assert_eq!(resolve_client(&headers, None, true, &[]).ip, "0.0.0.0");
    let headers = proxy_headers("ignored", "invalid");
    let result = resolve_client(&headers, Some("172.64.10.10"), true, &[]);
    assert_eq!(result.ip, "172.64.10.10");
    assert!(result.via_cloudflare);
}

#[test]
fn buckets_ipv6_per_64_and_canonicalizes_mapped_ipv4() {
    assert_eq!(ip_bucket("2001:db8:1:2:aaaa::1"), "2001:db8:1:2::/64");
    assert_eq!(ip_bucket("2001:db8:1:2:bbbb::9"), "2001:db8:1:2::/64");
    assert_eq!(ip_bucket("203.0.113.9"), "203.0.113.9");
    assert_eq!(ip_bucket(" ::ffff:203.0.113.9 "), "203.0.113.9");
    assert_eq!(ip_bucket("bad input"), "bad input");
}

#[test]
fn retains_legacy_ipv6_scope_in_addresses_and_normalizes_host_buckets() {
    assert_eq!(ip_bucket("fe80::1%eth0"), "fe80::/64");
    assert_eq!(ip_bucket("fe80::%eth0"), "fe80::%eth0/64");
    assert_eq!(ip_bucket("::ffff:203.0.113.7%eth0"), "203.0.113.7");
    let socket = resolve_client(&HeaderMap::new(), Some("fe80::1%eth0"), true, &[]);
    assert_eq!(socket.ip, "fe80::1%eth0");
    assert_eq!(socket.peer, "fe80::1%eth0");
    let networks = parse_networks(&["fe80::1%eth0/64"]).unwrap();
    assert_eq!(networks[0].to_string(), "fe80::/64");
}

#[test]
fn parses_cidr_addresses_masks_and_hostmasks() {
    let networks = parse_networks(&[
        "  198.51.100.9 ",
        " ",
        "2001:db8::1",
        "10.0.1.99/24",
        "10.0.1.99/255.255.255.0",
        "10.0.1.99/0.0.0.255",
    ])
    .unwrap();
    let networks: Vec<_> = networks.iter().map(ToString::to_string).collect();
    assert_eq!(
        networks,
        [
            "198.51.100.9/32",
            "2001:db8::1/128",
            "10.0.1.0/24",
            "10.0.1.0/24",
            "10.0.1.0/24"
        ]
    );
    let error = parse_networks(&["127.0.0.1", "secret-invalid-value"])
        .unwrap_err()
        .to_string();
    assert!(error.contains('2'));
    assert!(!error.contains("secret-invalid-value"));
}
