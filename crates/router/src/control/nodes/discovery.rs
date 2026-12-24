//! mDNS advertisement of the router on the LAN.
//!
//! Phones browse `_bicycle-router._tcp` to find the PC (docs/architecture.md
//! §8.1, worker-protocol W17: in V1 only the router broadcasts). mDNS is
//! discovery only and never establishes trust: a worker still pins the
//! router certificate fingerprint and presents a device token.
//!
//! The SRV port is the **worker gRPC port** (the endpoint phones dial for the
//! `Connect` session). The architecture doc's `8443` example predates the
//! split between the HTTP API port and the worker port.
//!
//! TXT records mirror the documented payload:
//! `id`, `name`, `ver`, `plat` and (when TLS identity exists) `fp`.

use std::net::{IpAddr, Ipv4Addr};

use bicycle_protocol::version::PROTOCOL_VERSION;
use mdns_sd::{ServiceDaemon, ServiceInfo};
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;

use crate::control::access::pairing::RouterIdentity;

/// Service type phones browse for.
pub const SERVICE_TYPE: &str = "_bicycle-router._tcp.local.";
/// Fallback host label when the machine name is unusable.
const FALLBACK_HOST: &str = "bicycle-router";

/// A registered mDNS service; unregisters and stops the daemon on drop.
///
/// Kept alive for the lifetime of the router. Failures are non-fatal: the
/// router still works with a cached address or a manual QR entry.
pub struct MdnsBroadcast {
    daemon: ServiceDaemon,
    fullname: String,
}

impl MdnsBroadcast {
    /// Register `_bicycle-router._tcp` on `port` with the router identity.
    pub fn start(
        identity: &RouterIdentity,
        port: u16,
        ip: Option<Ipv4Addr>,
    ) -> Result<Self, MdnsError> {
        let daemon = ServiceDaemon::new()?;
        let info = service_info(identity, port, ip)?;
        let fullname = info.get_fullname().to_owned();
        daemon.register(info)?;
        Ok(Self { daemon, fullname })
    }

    /// Fully qualified instance name, e.g. `Dev-PC._bicycle-router._tcp.local.`.
    pub fn fullname(&self) -> &str {
        &self.fullname
    }

    /// Best-effort unregister and shutdown.
    pub fn shutdown(&self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

impl Drop for MdnsBroadcast {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Build the service record advertised for this router.
///
/// Only the given IPv4 address is published. Phones resolve one address for
/// the host, and on dual-stack networks NSD often hands them an IPv6
/// link-local one, which cannot reach a worker port bound on IPv4. `None`
/// advertises no address; the UDP fallback and the QR code still carry the
/// endpoint.
pub fn service_info(
    identity: &RouterIdentity,
    port: u16,
    ip: Option<Ipv4Addr>,
) -> Result<ServiceInfo, MdnsError> {
    let properties = txt_properties(identity);
    let addresses: Vec<IpAddr> = ip.map(IpAddr::V4).into_iter().collect();
    let info = ServiceInfo::new(
        SERVICE_TYPE,
        &instance_name(identity),
        &hostname(),
        &addresses[..],
        port,
        &properties[..],
    )?;
    Ok(info)
}

/// TXT records: identity and version, never secrets.
pub fn txt_properties(identity: &RouterIdentity) -> Vec<(&'static str, String)> {
    let mut properties = vec![
        ("id", identity.router_id.clone()),
        ("name", identity.router_name.clone()),
        ("ver", PROTOCOL_VERSION.to_string()),
        ("plat", std::env::consts::OS.to_owned()),
    ];
    if let Some(fingerprint) = &identity.cert_fingerprint {
        properties.push(("fp", fingerprint.clone()));
    }
    properties
}

/// Instance name shown to browsing phones; the TXT `id` is the identity.
pub fn instance_name(identity: &RouterIdentity) -> String {
    let name = identity.router_name.trim();
    if name.is_empty() {
        "Bicycle Router".to_owned()
    } else {
        name.to_owned()
    }
}

/// Host name in the DNS sense (`<machine>.local.`).
pub fn hostname() -> String {
    let raw = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    let label = sanitize_host_label(&raw);
    let label = if label.is_empty() {
        FALLBACK_HOST.to_owned()
    } else {
        label
    };
    format!("{label}.local.")
}

/// Reduce a machine name to one valid DNS label (lowercase, `[a-z0-9-]`,
/// at most 63 bytes, no leading/trailing hyphen).
pub fn sanitize_host_label(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if out.len() >= 63 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if matches!(ch, '-' | '_' | ' ' | '.') && !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

#[derive(Debug, thiserror::Error)]
pub enum MdnsError {
    #[error("mdns: {0}")]
    Mdns(#[from] mdns_sd::Error),
}

// ---------------------------------------------------------------------------
// UDP broadcast fallback
// ---------------------------------------------------------------------------

/// Port phones broadcast to when mDNS is filtered (architecture §8.5).
pub const UDP_DISCOVERY_PORT: u16 = 37020;
/// Protocol marker carried in every datagram.
const UDP_DISCOVERY_MAGIC: u32 = 1;

/// Phone probe: `{"bicycle":1,"type":"announce"}`.
#[derive(Debug, Deserialize)]
struct UdpAnnounce {
    bicycle: u32,
    #[serde(rename = "type")]
    kind: String,
}

/// Router reply: identity and worker endpoint, never secrets.
#[derive(Debug, Serialize)]
struct UdpOffer<'a> {
    bicycle: u32,
    #[serde(rename = "type")]
    kind: &'static str,
    ver: u32,
    id: &'a str,
    name: &'a str,
    port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    fp: Option<&'a str>,
}

/// The identity fields a reply carries, copied out of the pairing record so
/// the responder task never holds pairing secrets.
#[derive(Clone)]
pub struct UdpAdvert {
    id: String,
    name: String,
    fingerprint: Option<String>,
}

impl UdpAdvert {
    pub fn from_identity(identity: &RouterIdentity) -> Self {
        Self {
            id: identity.router_id.clone(),
            name: identity.router_name.clone(),
            fingerprint: identity.cert_fingerprint.clone(),
        }
    }

    /// Builds the reply to a phone ANNOUNCE, or `None` for any other datagram.
    pub fn offer(&self, request: &[u8], port: u16) -> Option<Vec<u8>> {
        let announce: UdpAnnounce = serde_json::from_slice(request).ok()?;
        if announce.bicycle != UDP_DISCOVERY_MAGIC || announce.kind != "announce" {
            return None;
        }
        serde_json::to_vec(&UdpOffer {
            bicycle: UDP_DISCOVERY_MAGIC,
            kind: "offer",
            ver: PROTOCOL_VERSION,
            id: &self.id,
            name: &self.name,
            port,
            fp: self.fingerprint.as_deref(),
        })
        .ok()
    }
}

/// Answers UDP discovery probes until dropped.
pub struct UdpResponder {
    task: tokio::task::JoinHandle<()>,
}

impl UdpResponder {
    /// Binds `0.0.0.0:37020` and answers ANNOUNCE datagrams.
    pub async fn start(identity: &RouterIdentity, port: u16) -> std::io::Result<Self> {
        let socket = UdpSocket::bind(("0.0.0.0", UDP_DISCOVERY_PORT)).await?;
        let advert = UdpAdvert::from_identity(identity);
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            loop {
                let Ok((len, peer)) = socket.recv_from(&mut buf).await else {
                    break;
                };
                if let Some(reply) = advert.offer(&buf[..len], port) {
                    let _ = socket.send_to(&reply, peer).await;
                }
            }
        });
        Ok(Self { task })
    }
}

impl Drop for UdpResponder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// ============================================================================
// Advertised host resolution

/// Host the phone should dial: explicit config first, then a concrete bind
/// address, then the best LAN address of this machine.
pub fn advertise_host(config: &crate::config::RouterConfig) -> String {
    if let Some(host) = &config.advertise_host {
        return host.clone();
    }
    if config.bind != "0.0.0.0"
        && config.bind != "::"
        && let Ok(ip) = config.bind.parse::<std::net::IpAddr>()
    {
        return ip.to_string();
    }
    auto_host().unwrap_or_else(|| "127.0.0.1".to_owned())
}

/// Default-route local IP chosen by the OS routing table.
///
/// Binding and `connect`ing a UDP socket only makes the kernel pick the source
/// address for the route; no packet is ever sent. `192.0.2.1` is TEST-NET-1
/// (RFC 5737), which is never a local subnet address, so the lookup always
/// exercises the default route.
pub(crate) fn default_route_ip() -> Option<std::net::Ipv4Addr> {
    let socket = std::net::UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    socket.connect(("192.0.2.1", 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) => Some(ip),
        std::net::IpAddr::V6(_) => None,
    }
}

/// Best guess for the address a phone on the LAN can reach.
///
/// The default-route address wins when it is a private IPv4 (the usual Wi-Fi
/// case). VPN adapters (e.g. `198.18.0.0/15`) are skipped in favour of a
/// private interface address.
fn auto_host() -> Option<String> {
    let routed = default_route_ip();

    if let Some(ip) = routed
        && ip.is_private()
        && !ip.is_link_local()
    {
        return Some(ip.to_string());
    }
    if let Some(ip) = private_interface_ip() {
        return Some(ip.to_string());
    }
    routed.map(|ip| ip.to_string())
}

/// Lowercase name fragments of adapters that belong to virtual networks
/// (VMs, containers, VPN tunnels). A phone on the LAN cannot reach them.
const VIRTUAL_INTERFACE_HINTS: &[&str] = &[
    "vethernet",
    "hyper-v",
    "wsl",
    "vmware",
    "virtualbox",
    "vbox",
    "docker",
    "tailscale",
    "zerotier",
    "wireguard",
    "tun",
    "tap",
    "wg",
];

/// True for adapter names that look like a virtual network interface.
fn is_virtual_interface(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    VIRTUAL_INTERFACE_HINTS
        .iter()
        .any(|hint| name.contains(hint))
}

/// First non-loopback, non-link-local private IPv4 from the interface list.
///
/// Virtual adapters are skipped while a physical one is available: their
/// addresses (e.g. WSL's `172.26.80.1`) would win the numeric sort over the
/// real Wi-Fi address (`192.168.1.105`) even though no phone can reach them.
fn private_interface_ip() -> Option<std::net::Ipv4Addr> {
    let interfaces = if_addrs::get_if_addrs().ok()?;
    let candidates: Vec<(&str, std::net::Ipv4Addr)> = interfaces
        .iter()
        .filter(|iface| !iface.is_loopback())
        .filter_map(|iface| match &iface.addr {
            if_addrs::IfAddr::V4(v4) => Some((iface.name.as_str(), v4.ip)),
            if_addrs::IfAddr::V6(_) => None,
        })
        .filter(|(_, ip)| ip.is_private() && !ip.is_link_local())
        .collect();
    let mut ips: Vec<_> = candidates
        .iter()
        .filter(|(name, _)| !is_virtual_interface(name))
        .map(|(_, ip)| *ip)
        .collect();
    if ips.is_empty() {
        ips = candidates.iter().map(|(_, ip)| *ip).collect();
    }
    ips.sort();
    ips.dedup();
    ips.first().copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::access::pairing::RouterIdentity;
    use bicycle_protocol::version::PROTOCOL_VERSION;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn default_route_ip_returns_ipv4_or_none() {
        if let Some(ip) = default_route_ip() {
            assert!(!ip.is_unspecified());
        }
    }

    fn identity() -> RouterIdentity {
        RouterIdentity {
            schema_version: 2,
            router_id: "0123456789abcdef0123456789abcdef".into(),
            router_name: "Dev-PC".into(),
            token: "t".into(),
            pairing_secret: "s".into(),
            pairing_expires_unix: 0,
            cert_fingerprint: None,
            created_at_unix: 0,
        }
    }

    #[test]
    fn txt_records_carry_identity_and_version() {
        let mut id = identity();
        let props = txt_properties(&id);
        assert!(props.contains(&("id", id.router_id.clone())));
        assert!(props.contains(&("name", "Dev-PC".to_owned())));
        assert!(props.contains(&("ver", PROTOCOL_VERSION.to_string())));
        assert!(props.contains(&("plat", std::env::consts::OS.to_owned())));
        assert!(
            !props.iter().any(|(key, _)| *key == "fp"),
            "no fingerprint before TLS"
        );

        id.cert_fingerprint = Some("sha256:ab".into());
        assert!(txt_properties(&id).contains(&("fp", "sha256:ab".to_owned())));
    }

    #[test]
    fn service_info_publishes_only_the_given_ipv4() {
        let ip = Ipv4Addr::new(192, 168, 1, 50);
        let info = service_info(&identity(), 8444, Some(ip)).unwrap();
        assert!(!info.is_addr_auto());
        assert_eq!(info.get_port(), 8444);
        assert!(info.get_fullname().starts_with("Dev-PC."));
        assert!(info.get_fullname().ends_with(SERVICE_TYPE));
        assert_eq!(info.get_hostname(), hostname());
        assert_eq!(
            info.get_addresses(),
            &std::collections::HashSet::from([IpAddr::V4(ip)])
        );
    }

    #[test]
    fn service_info_without_ip_advertises_no_address() {
        let info = service_info(&identity(), 8444, None).unwrap();
        assert!(info.get_addresses().is_empty());
    }

    #[test]
    fn empty_router_name_falls_back() {
        let mut id = identity();
        id.router_name = "  ".into();
        assert_eq!(instance_name(&id), "Bicycle Router");
    }

    #[test]
    fn host_labels_are_sanitized() {
        assert_eq!(sanitize_host_label("Dev-PC"), "dev-pc");
        assert_eq!(sanitize_host_label("My Laptop!"), "my-laptop");
        assert_eq!(sanitize_host_label("--"), "");
        assert_eq!(sanitize_host_label(&"A".repeat(100)).len(), 63);
        assert!(!sanitize_host_label(&"x ".repeat(10)).ends_with('-'));
        assert!(hostname().ends_with(".local."));
        assert!(hostname().len() > ".local.".len());
    }

    #[test]
    fn udp_offer_answers_announce() {
        let identity = identity();
        let advert = UdpAdvert::from_identity(&identity);
        let reply = advert
            .offer(br#"{"bicycle":1,"type":"announce"}"#, 8444)
            .expect("announce is answered");
        let value: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(value["bicycle"], 1);
        assert_eq!(value["type"], "offer");
        assert_eq!(value["ver"], PROTOCOL_VERSION);
        assert_eq!(value["id"], identity.router_id);
        assert_eq!(value["name"], identity.router_name);
        assert_eq!(value["port"], 8444);
        assert!(value.get("fp").is_none(), "no fingerprint without TLS");
    }

    #[test]
    fn udp_offer_includes_the_tls_fingerprint() {
        let mut identity = identity();
        identity.cert_fingerprint = Some("sha256:ab".into());
        let advert = UdpAdvert::from_identity(&identity);
        let reply = advert
            .offer(br#"{"bicycle":1,"type":"announce"}"#, 8444)
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(value["fp"], "sha256:ab");
    }

    #[test]
    fn udp_offer_ignores_other_datagrams() {
        let advert = UdpAdvert::from_identity(&identity());
        assert!(advert.offer(b"not json", 8444).is_none());
        assert!(
            advert
                .offer(br#"{"bicycle":1,"type":"offer"}"#, 8444)
                .is_none()
        );
        assert!(
            advert
                .offer(br#"{"bicycle":2,"type":"announce"}"#, 8444)
                .is_none()
        );
        assert!(advert.offer(br#"{"type":"announce"}"#, 8444).is_none());
    }
}
