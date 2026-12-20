//! Generate prost/tonic bindings for the worker protocol.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Use the bundled protoc so the build works without a system install.
    let protoc = protoc_bin_vendored::protoc_bin_path()?;
    // SAFETY: build scripts run single-threaded before any other thread exists.
    unsafe { std::env::set_var("PROTOC", protoc) };

    let proto = "proto/bicycle/v1/worker.proto";
    println!("cargo:rerun-if-changed={proto}");
    tonic_prost_build::configure()
        .build_client(true)
        .build_server(true)
        .compile_protos(&[proto], &["proto"])?;
    Ok(())
}
