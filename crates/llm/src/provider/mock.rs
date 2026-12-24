//! Tiny raw HTTP/1.1 server for provider wire tests.
//!
//! One request, one response. Keeping it dependency-free means the tests
//! exercise the real reqwest stack without adding axum/hyper to the LLM crate.

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

/// What the client sent.
#[derive(Debug, Clone)]
pub struct CapturedRequest {
    pub method: String,
    pub path: String,
    pub headers: String,
    pub body: String,
}

impl CapturedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        let prefix = format!("{}:", name.to_ascii_lowercase());
        self.headers.lines().find_map(|line| {
            let lower = line.to_ascii_lowercase();
            lower.starts_with(&prefix).then(|| {
                line.split_once(':')
                    .map(|(_, value)| value.trim())
                    .unwrap_or("")
            })
        })
    }
}

/// Serve exactly one JSON response.
pub async fn spawn(status: u16, response_body: &str) -> (String, JoinHandle<CapturedRequest>) {
    spawn_with_type(status, "application/json", response_body).await
}

/// Serve exactly one `text/event-stream` response.
pub async fn spawn_sse(status: u16, response_body: &str) -> (String, JoinHandle<CapturedRequest>) {
    spawn_with_type(status, "text/event-stream", response_body).await
}

async fn spawn_with_type(
    status: u16,
    content_type: &str,
    response_body: &str,
) -> (String, JoinHandle<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let response_body = response_body.to_owned();
    let content_type = content_type.to_owned();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut received = Vec::new();
        let mut buffer = [0u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut buffer).await.unwrap();
            assert!(read > 0, "client closed before sending headers");
            received.extend_from_slice(&buffer[..read]);
            if let Some(position) = find(&received, b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers = String::from_utf8_lossy(&received[..header_end]).into_owned();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while received.len() < header_end + content_length {
            let read = stream.read(&mut buffer).await.unwrap();
            assert!(read > 0, "client closed before sending the body");
            received.extend_from_slice(&buffer[..read]);
        }
        let body = String::from_utf8_lossy(&received[header_end..header_end + content_length])
            .into_owned();
        let request_line = headers.lines().next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let path = parts.next().unwrap_or_default().to_owned();

        let response = format!(
            "HTTP/1.1 {status} Mock\r\n\
             Content-Type: {content_type}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        CapturedRequest {
            method,
            path,
            headers,
            body,
        }
    });
    (format!("http://{address}"), handle)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
