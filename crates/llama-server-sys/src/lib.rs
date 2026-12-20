//! Raw FFI bindings to the llama.cpp server.
//!
//! The C++ server (`third_party/llama.cpp/tools/server`) has no public C API,
//! so this crate ships a small C shim (`shim/shim.cpp`) over the entry points
//! of `server.cpp` and generates bindings for that shim only. `build.rs`
//! compiles the vendored llama.cpp `llama-server-impl` target as static
//! libraries (desktop and Android).
//!
//! [`bicycle_llama_server_main`] runs the complete server (HTTP API included)
//! on the calling thread using the embedded entry point, without installing
//! signal handlers. [`bicycle_llama_server_main_cli`] forwards to the CLI
//! entry point instead (signal handlers, `-hf` resolution).
//! [`bicycle_llama_server_main_stop`] shuts a running server down from
//! another thread.

#![allow(
    non_camel_case_types,
    non_snake_case,
    dead_code,
    missing_docs,
    clippy::all
)]

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
