//! The addresses other devices can reach this server at, as
//! `DirectEndpoints.ts` advertises them. Credentials travel over HTTP to these,
//! so only private network and tailnet addresses are named.

use std::net::IpAddr;

use serde_json::{Value, json};

use crate::peer;

/// One network adapter that is up.
struct Adapter {
    name: String,
    mac: Vec<u8>,
    loopback: bool,
    addresses: Vec<IpAddr>,
}

#[cfg(windows)]
fn adapters() -> Vec<Adapter> {
    ocean_windows::adapters()
        .unwrap_or_default()
        .into_iter()
        .map(|found| Adapter {
            name: found.name,
            mac: found.mac,
            loopback: found.loopback,
            addresses: found.addresses,
        })
        .collect()
}

/// Ocean's Rust server is built for Windows only so far.
#[cfg(not(windows))]
fn adapters() -> Vec<Adapter> {
    Vec::new()
}

/// Container, VM and Kubernetes networks have private addresses only this
/// machine reaches.
fn is_virtual(name: &str) -> bool {
    const PREFIXES: [&str; 14] = [
        "docker",
        "veth",
        "virbr",
        "vmnet",
        "vboxnet",
        "vEthernet",
        "podman",
        "cni",
        "flannel",
        "cali",
        "tunl",
        "kube-ipvs",
        "lxcbr",
        "lxdbr",
    ];
    let docker_bridge = name.strip_prefix("br-").is_some_and(|id| {
        id.len() == 12
            && id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    });
    let numbered_bridge = name.strip_prefix("bridge").is_some_and(|number| {
        matches!(
            number.as_bytes(),
            [b'1'..=b'9', b'0'..=b'9', b'0'..=b'9', ..]
        )
    });
    docker_bridge || numbered_bridge || PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

/// VirtualBox and VMware host-only adapters. Their names can be changed.
fn host_only(mac: &[u8]) -> bool {
    mac.starts_with(&[0x0a, 0x00, 0x27]) || mac.starts_with(&[0x00, 0x50, 0x56, 0xc0, 0x00])
}

fn advertisable(address: IpAddr) -> bool {
    matches!(address, IpAddr::V4(v4)
        if !v4.is_loopback() && !v4.is_link_local() && peer::private_v4(v4))
}

fn resolve(host: IpAddr, port: u16, adapters: &[Adapter]) -> Value {
    if host.is_loopback() {
        return json!([]);
    }
    let on_tailscale: Vec<IpAddr> = adapters
        .iter()
        .filter(|adapter| {
            adapter.name.to_ascii_lowercase().starts_with("tailscale")
                || adapter.addresses.iter().any(|one| peer::tailnet(*one))
        })
        .flat_map(|adapter| adapter.addresses.clone())
        .collect();
    let candidates: Vec<IpAddr> = if host.is_unspecified() {
        adapters
            .iter()
            .filter(|adapter| {
                !adapter.loopback && !is_virtual(&adapter.name) && !host_only(&adapter.mac)
            })
            .flat_map(|adapter| adapter.addresses.clone())
            .filter(|address| advertisable(*address))
            .collect()
    } else {
        std::iter::once(host)
            .filter(|address| advertisable(*address) || peer::tailnet(*address))
            .collect()
    };
    let mut named: Vec<IpAddr> = Vec::new();
    for address in candidates {
        if !named.contains(&address) {
            named.push(address);
        }
    }
    named
        .into_iter()
        .map(|address| {
            let kind = if on_tailscale.contains(&address) {
                "tailnet"
            } else {
                "lan"
            };
            json!({
                "kind": kind,
                "httpBaseUrl": format!("http://{}/", std::net::SocketAddr::new(address, port)),
            })
        })
        .collect()
}

pub(crate) fn bound(host: IpAddr, port: u16) -> Value {
    if host.is_loopback() {
        return json!([]);
    }
    resolve(host, port, &adapters())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, reason = "a test stops where it fails")]

    use super::*;

    #[test]
    fn only_addresses_other_devices_can_use_are_named() {
        let adapter = |name: &str, mac: u8, address: &str| Adapter {
            name: name.to_string(),
            mac: vec![mac, 0, 0x27, 0, 0, 0],
            loopback: false,
            addresses: vec![address.parse().expect("address")],
        };
        let adapters = [
            adapter("Ethernet", 1, "192.168.1.4"),
            adapter("Ethernet 2", 1, "203.0.113.4"),
            adapter("vEthernet (WSL)", 1, "172.20.0.1"),
            adapter("VirtualBox Host-Only", 0x0a, "192.168.56.1"),
            adapter("Wi-Fi", 1, "169.254.3.3"),
            adapter("Tailscale", 1, "100.64.0.7"),
        ];
        let named = resolve("0.0.0.0".parse().expect("host"), 3773, &adapters);
        assert_eq!(
            named,
            json!([
                { "kind": "lan", "httpBaseUrl": "http://192.168.1.4:3773/" },
                { "kind": "tailnet", "httpBaseUrl": "http://100.64.0.7:3773/" },
            ])
        );
        assert_eq!(
            resolve("127.0.0.1".parse().expect("host"), 3773, &adapters),
            json!([])
        );
    }
}
