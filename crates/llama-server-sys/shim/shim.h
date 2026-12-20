// Minimal C ABI over the llama.cpp server (tools/server).
//
// The server is a C++ application with no public C interface: the entry
// points live in server.cpp with external linkage but no header. This shim
// converts the Rust-friendly argument arrays and exposes those entry points.
#pragma once

#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

// Run llama-server on the calling thread, HTTP API included.
//
// `argv` uses the usual llama-server flags (`--model`, `--host`, `--port`,
// `--ctx-size`, `--parallel`, ...). Returns the server exit code.
//
// This uses the embedded entry point `llama_server(common_params&, argc,
// argv)`: no signal handlers are installed and the model path must already be
// resolved (it is, when passed explicitly with --model).
int bicycle_llama_server_main(int argc, const char ** argv);

// Same, through the CLI entry point `llama_server(argc, argv)`: installs
// signal handlers and resolves -hf / docker model names. Use it when the
// process is dedicated to the server.
int bicycle_llama_server_main_cli(int argc, const char ** argv);

// Ask a running server entry point to shut down (llama_server_terminate()).
void bicycle_llama_server_main_stop(void);

#ifdef __cplusplus
}
#endif
