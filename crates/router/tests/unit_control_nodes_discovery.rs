//! Unit tests extracted from `src/` module `control::nodes::discovery`.
//! Source module: `control::nodes::discovery`

use bicycle_protocol::version::PROTOCOL_VERSION;
use bicycle_router::control::access::pairing::RouterIdentity;
use bicycle_router::control::nodes::discovery::*;
use std::net::{IpAddr, Ipv4Addr};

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
