#include "shim.h"

#include "arg.h"
#include "common.h"
#include "llama.h"

#include <string>
#include <vector>

// Defined in server.cpp. There is no header for them, only external linkage.
// The common_params overload is the embedded entry point used by llama-cli;
// the argc/argv overload is the full CLI entry used by main.cpp.
int llama_server(int argc, char ** argv);
int llama_server(common_params & params, int argc, char ** argv);
void llama_server_terminate();

namespace {

std::vector<std::string> copy_args(int argc, const char ** argv) {
    std::vector<std::string> args;
    args.reserve(argc);
    for (int i = 0; i < argc; i++) {
        args.emplace_back(argv[i] ? argv[i] : "");
    }
    return args;
}

std::vector<char *> to_argv(std::vector<std::string> & args) {
    std::vector<char *> argv;
    argv.reserve(args.size());
    for (auto & arg : args) {
        argv.push_back(arg.data());
    }
    return argv;
}

} // namespace

extern "C" int bicycle_llama_server_main(int argc, const char ** argv) {
    auto args = copy_args(argc, argv);
    auto cargs = to_argv(args);

    // The embedded overload skips what main.cpp does, so repeat it here
    // without the signal handlers.
    common_init();
    common_params params{};
    if (!common_params_parse((int) cargs.size(), cargs.data(), params, LLAMA_EXAMPLE_SERVER)) {
        return 1;
    }
    llama_backend_init();
    llama_numa_init(params.numa);
    return llama_server(params, (int) cargs.size(), cargs.data());
}

extern "C" int bicycle_llama_server_main_cli(int argc, const char ** argv) {
    auto args = copy_args(argc, argv);
    auto cargs = to_argv(args);
    return llama_server((int) cargs.size(), cargs.data());
}

extern "C" void bicycle_llama_server_main_stop(void) {
    llama_server_terminate();
}
