//! End-to-end smoke test of the C++ server binding.
//!
//! Set `BICYCLE_TEST_MODEL` to a small `.gguf` file to run it; the test is
//! skipped otherwise:
//!
//! ```text
//! $env:BICYCLE_TEST_MODEL = "target/test-models/stories15M-q4_0.gguf"
//! cargo test -p bicycle-llama-server-sys --test smoke -- --nocapture
//! ```

use std::{
    ffi::CString,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::raw::c_char,
    path::PathBuf,
    time::{Duration, Instant},
};

use bicycle_llama_server_sys as sys;

/// A port that is free right now (the server binds it moments later).
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn llama_server_serves_health_over_http() {
    let Some(model) = std::env::var_os("BICYCLE_TEST_MODEL").map(PathBuf::from) else {
        eprintln!("skipped: set BICYCLE_TEST_MODEL to a GGUF file");
        return;
    };
    let model = model.to_str().expect("model path is UTF-8");
    let port = free_port().to_string();

    let args: Vec<CString> = [
        "llama-server",
        "--model",
        model,
        "--host",
        "127.0.0.1",
        "--port",
        &port,
        "--ctx-size",
        "256",
        "--threads",
        "2",
        "--sleep-idle-seconds",
        "-1",
    ]
    .iter()
    .map(|arg| CString::new(*arg).expect("arg without NUL"))
    .collect();
    let mut argv: Vec<*const c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
    let argc = argv.len() as i32;
    // Raw pointers are not Send; the argument array outlives the thread.
    let argv_ptr = argv.as_mut_ptr() as usize;

    // SAFETY: args outlive the thread; the entry point owns the server.
    let server_thread = std::thread::spawn(move || unsafe {
        sys::bicycle_llama_server_main(argc, argv_ptr as *mut *const c_char)
    });

    // Wait for the HTTP listener and the loaded model.
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut health = String::new();
    while Instant::now() < deadline {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port.parse::<u16>().unwrap())) {
            stream
                .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                .unwrap();
            health.clear();
            stream.read_to_string(&mut health).unwrap();
            if health.contains("\"ok\"") {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(health.contains("\"ok\""), "health response: {health:?}");

    // SAFETY: the server is running and stopped from this thread.
    unsafe { sys::bicycle_llama_server_main_stop() };
    let code = server_thread.join().expect("server thread");
    assert_eq!(code, 0, "server exit code");
}
