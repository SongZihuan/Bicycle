//! HTTP API over TLS: the router identity is pinned by the client.

use std::sync::Arc;

use axum::{Router, routing::get};
use bicycle_protocol::tls::{TlsIdentity, install_crypto_provider, pinned_client_config};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{TlsConnector, rustls::pki_types::ServerName};

#[tokio::test]
async fn http_api_serves_over_tls() {
    install_crypto_provider();
    let identity = TlsIdentity::generate().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/healthz", get(|| async { "ok" }));
    let server_identity = identity.clone();
    tokio::spawn(async move {
        bicycle_router::server::serve_http(app, listener, Some(server_identity))
            .await
            .unwrap();
    });

    // The same fingerprint pinning workers use, with HTTP/1.1 ALPN.
    let mut client = pinned_client_config(&identity.fingerprint).unwrap();
    client.alpn_protocols = vec![b"http/1.1".to_vec()];
    let connector = TlsConnector::from(Arc::new(client));
    let stream = TcpStream::connect(addr).await.unwrap();
    let mut tls = connector
        .connect(ServerName::try_from("bicycle-router").unwrap(), stream)
        .await
        .unwrap();
    tls.write_all(b"GET /healthz HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    tls.read_to_end(&mut response).await.unwrap();

    let response = String::from_utf8_lossy(&response);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("ok"), "{response}");
}
