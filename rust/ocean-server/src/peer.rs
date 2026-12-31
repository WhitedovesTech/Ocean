//! Who is at the other end of a request, as `auth/utils.ts` tells it. The
//! address of the connection is stamped on each request here, and what a client
//! sent under that name is dropped, so no handler can be told another one.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use axum::{
    extract::{ConnectInfo, Request},
    http::{HeaderMap, HeaderValue},
    middleware::Next,
    response::Response,
};

/// The server's own header: it is never stored or passed on.
pub(crate) const PEER: &str = "x-ocean-peer";

/// Needs the router served with each connection's address.
pub(crate) async fn stamp(mut request: Request, next: Next) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        // An IPv4 client of an IPv6 listener is that IPv4 address.
        .map(|info| info.0.ip().to_canonical());
    let headers = request.headers_mut();
    headers.remove(PEER);
    if let Some(value) = peer.and_then(|peer| HeaderValue::from_str(&peer.to_string()).ok()) {
        headers.insert(PEER, value);
    }
    next.run(request).await
}

fn peer(headers: &HeaderMap) -> Option<IpAddr> {
    headers.get(PEER)?.to_str().ok()?.parse().ok()
}

/// The client's address. A loopback peer is a local reverse proxy (Tailscale
/// Serve), so only the entry it appended is believed; anyone else is who the
/// connection says.
pub(crate) fn client_ip(headers: &HeaderMap) -> Option<IpAddr> {
    let peer = peer(headers)?;
    if !peer.is_loopback() {
        return Some(peer);
    }
    let forwarded = headers
        .get("x-forwarded-for")
        .and_then(|all| all.to_str().ok())
        .and_then(|all| all.rsplit(',').next())
        .and_then(|address| address.trim().trim_start_matches("::ffff:").parse().ok());
    Some(forwarded.unwrap_or(peer))
}

fn forwarded(headers: &HeaderMap) -> bool {
    headers.contains_key("x-forwarded-for") || headers.contains_key("forwarded")
}

/// Tailscale's own address ranges.
pub(crate) fn tailnet(address: IpAddr) -> bool {
    matches!(address, IpAddr::V6(v6) if v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0])
}

/// 100.64.0.0/10.
fn shared(address: Ipv4Addr) -> bool {
    let [first, second, ..] = address.octets();
    first == 100 && (64..=127).contains(&second)
}

pub(crate) fn private_v4(address: Ipv4Addr) -> bool {
    let [first, second, ..] = address.octets();
    matches!(first, 0 | 10 | 127)
        || shared(address)
        || (first == 172 && (16..=31).contains(&second))
        || (first == 192 && second == 168)
        || (first == 169 && second == 254)
        || (first == 198 && (18..=19).contains(&second))
}

fn private_v6(address: Ipv6Addr) -> bool {
    let first = address.segments()[0];
    address.is_loopback()
        || address.is_unspecified()
        || first & 0xfe00 == 0xfc00
        || first & 0xffc0 == 0xfe80
}

fn private(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(v4) => private_v4(v4),
        IpAddr::V6(v6) => private_v6(v6),
    }
}

fn on_tailscale(address: IpAddr) -> bool {
    tailnet(address) || matches!(address, IpAddr::V4(v4) if shared(v4))
}

/// Whether the client reaches this server without a relay or tunnel that would
/// limit what one request carries.
pub(crate) fn is_direct_route(headers: &HeaderMap) -> bool {
    // Cloudflare tunnels can look like loopback even with no forwarded address.
    if headers.contains_key("cf-ray") {
        return false;
    }
    let Some(address) = client_ip(headers) else {
        return false;
    };
    // A proxy can carry public traffic even on loopback. Tailscale Serve
    // forwards a tailnet address.
    if forwarded(headers) {
        on_tailscale(address)
    } else {
        private(address)
    }
}

/// The client itself has a Tailscale address and nothing forwarded the request.
pub(crate) fn is_tailscale_peer(headers: &HeaderMap) -> bool {
    peer(headers).is_some_and(on_tailscale) && !forwarded(headers)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, reason = "a test stops where it fails")]

    use super::*;

    fn headers(fields: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in fields {
            headers.insert(*name, HeaderValue::from_str(value).expect("header"));
        }
        headers
    }

    #[test]
    fn a_forwarded_address_is_believed_only_from_this_computer() {
        let ip = |fields: &[(&'static str, &str)]| {
            client_ip(&headers(fields)).map(|address| address.to_string())
        };
        let claimed = ("x-forwarded-for", "100.64.0.9, 10.1.1.1");
        assert_eq!(
            ip(&[(PEER, "127.0.0.1"), claimed]),
            Some("10.1.1.1".to_string())
        );
        assert_eq!(
            ip(&[(PEER, "203.0.113.5"), claimed]),
            Some("203.0.113.5".to_string())
        );
        assert_eq!(ip(&[claimed]), None);
    }

    #[test]
    fn only_private_and_tailnet_routes_are_direct() {
        let direct = |fields: &[(&'static str, &str)]| is_direct_route(&headers(fields));
        assert!(direct(&[(PEER, "127.0.0.1")]));
        assert!(direct(&[(PEER, "192.168.1.9")]));
        assert!(!direct(&[(PEER, "203.0.113.5")]));
        assert!(!direct(&[
            (PEER, "203.0.113.5"),
            ("x-forwarded-for", "192.168.1.9")
        ]));
        assert!(direct(&[
            (PEER, "127.0.0.1"),
            ("x-forwarded-for", "100.64.0.9")
        ]));
        assert!(!direct(&[
            (PEER, "127.0.0.1"),
            ("x-forwarded-for", "192.168.1.9")
        ]));
        assert!(!direct(&[(PEER, "127.0.0.1"), ("cf-ray", "x")]));
    }
}
