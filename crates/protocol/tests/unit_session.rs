
use bicycle_protocol::session::*;
use bicycle_protocol::v1::RouterMessage;
use bicycle_protocol::v1::WorkerMessage;
use bicycle_protocol::v1::router_message;
use bicycle_protocol::v1::worker_message;
use std::time::Duration;
use std::time::Instant;
use prost::Message;
use bicycle_protocol::v1::Capabilities;
use bicycle_protocol::v1::ErrorCode;
use bicycle_protocol::v1::Hello;
use bicycle_protocol::v1::HelloAck;
use bicycle_protocol::v1::Ping;
use bicycle_protocol::v1::RequestError;

#[test]
fn frames_roundtrip() {
    let hello = WorkerMessage::session(worker_message::Body::Hello(Hello {
        device_id: "phone-1".into(),
        client_name: "Pixel".into(),
        protocol_version: 1,
        client_nonce: vec![1, 2, 3],
        pairing_secret: "secret".into(),
        device_token: String::new(),
        discovered: false,
        pair_request: false,
        caps: Some(Capabilities {
            installed_models: vec!["qwen".into()],
            ram_free_bytes: 1 << 30,
            disk_free_bytes: 2 << 30,
            backend: 1,
            max_context: 8192,
            llama_cpp_build: "b6000".into(),
            platform: "android".into(),
            os_version: "Android 14 (SDK 34)".into(),
            device_model: "Pixel 8".into(),
            manufacturer: "Google".into(),
            app_version: "0.1.0 (1)".into(),
            cpu_abi: "arm64-v8a".into(),
            default_model: "qwen".into(),
            supports_embeddings: true,
        }),
    }));
    let bytes = hello.encode_to_vec();
    assert_eq!(WorkerMessage::decode(&*bytes).unwrap(), hello);

    let ping = RouterMessage::request(
        "req-1",
        router_message::Body::Ping(Ping { sent_unix_ms: 42 }),
    );
    let bytes = ping.encode_to_vec();
    assert_eq!(RouterMessage::decode(&*bytes).unwrap(), ping);

    let ack = RouterMessage::request(
        "req-1",
        router_message::Body::HelloAck(HelloAck {
            router_id: "pc".into(),
            router_name: "Dev-PC".into(),
            protocol_version: 1,
            server_nonce: vec![9],
            heartbeat_secs: 10,
            issued_device_token: String::new(),
        }),
    );
    assert_eq!(RouterMessage::decode(&*ack.encode_to_vec()).unwrap(), ack);

    let err = WorkerMessage::event(
        "req-1",
        2,
        worker_message::Body::Error(RequestError {
            code: ErrorCode::Protocol as i32,
            message: "unsupported".into(),
            retryable: false,
        }),
    );
    assert_eq!(WorkerMessage::decode(&*err.encode_to_vec()).unwrap(), err);
}

#[test]
fn unknown_fields_are_ignored() {
    // A field added by a newer peer (number 999) must not break decoding.
    let ping = RouterMessage::request("r", router_message::Body::Ping(Ping { sent_unix_ms: 1 }));
    let mut bytes = ping.encode_to_vec();
    // Append an unknown varint field: tag = (999 << 3) | 0.
    bytes.extend_from_slice(&[0xB8, 0x3E, 0x07]);
    let decoded = RouterMessage::decode(&*bytes).unwrap();
    assert_eq!(decoded.request_id, "r");
}

#[test]
fn dedupe_window_forgets_by_capacity_and_age() {
    let ttl = Duration::from_secs(600);
    let mut window = DedupeWindow::new(2, ttl);
    let now = Instant::now();

    assert!(!window.check("a", now));
    assert!(window.check("a", now));
    assert!(!window.check("b", now));
    // Capacity 2: "a" is evicted by "c".
    assert!(!window.check("c", now));
    assert!(!window.check("a", now));

    // Age: everything expires after the ttl.
    let later = now + Duration::from_secs(601);
    assert!(!window.check("c", later));
}
