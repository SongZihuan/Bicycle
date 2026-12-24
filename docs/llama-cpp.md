# llama.cpp 集成

> 版本：v1.2.0（`ggml-org/llama.cpp`，注释标签指向 commit `7b923e6`）
> 位置：`third_party/llama.cpp`（未提交；缺失时 `llama-sys/build.rs` 自动 shallow clone）
> 绑定：`crates/llama-sys`（核心原始 FFI）、`crates/llama-server-sys`（server 原始 FFI）、`crates/worker-llama`（`LlamaEngine`）

## 1. 获取源码

`llama-sys` 的 `build.rs` 检测到 `third_party/llama.cpp/include/llama.h` 缺失时，
会自动执行等价于下面的 shallow clone（固定 tag `v1.2.0`，见 `LLAMA_CPP_TAG`）：

```powershell
git clone --depth 1 --branch v1.2.0 https://github.com/ggml-org/llama.cpp third_party/llama.cpp

git fetch --depth 1 origin tag v1.2.0
```

手动获取也是一样的结果。设置了 `BICYCLE_LLAMA_CPP_DIR` 时**不会**自动克隆——
显式指定的目录缺失直接报错。

`llama-sys` 的 `build.rs` 用 CMake 编译其中的 `llama`、`ggml`、`ggml-base`、
`ggml-cpu` 静态库，并用 bindgen 从 `include/llama.h` 生成绑定：

- 桌面：Visual Studio 2022 的 CMake/Ninja 自动发现；
- Android：NDK 工具链（`ANDROID_NDK_HOME` 或 `$ANDROID_HOME/ndk/*`）。

环境开关：`BICYCLE_LLAMA_CPP_DIR`（源码位置）、`BICYCLE_LLAMA_VULKAN=1`、
`BICYCLE_LLAMA_OPENMP=1`、`BICYCLE_LLAMA_PROFILE`、`BICYCLE_LLAMA_METAL=0`。

**Mac 端 Metal 加速（默认开启）**：`*-apple-darwin` 目标默认启用 `GGML_METAL=ON`
与 `GGML_METAL_EMBED_LIBRARY=ON`（shader 内嵌进二进制，运行时不依赖外部 `.metallib`），
并自动链接 `ggml-metal`、`Metal`、`MetalKit`、`Foundation`、`Accelerate` 框架。
PC 本地节点（`local_worker` / 本地嵌入节点）默认 `n_gpu_layers = -1`，即全部模型层
卸载到 Apple GPU；把 `[local_worker] n_gpu_layers` 设为 `0` 可退回纯 CPU。
设置 `BICYCLE_LLAMA_METAL=0` 重新编译可关闭 Metal 后端。

## 2. 绑定范围：库，而不是可执行文件

llama.cpp 的 `tools/` 和 `app/` 都是**可执行程序**，它们链接同一批库。
Bicycle 优先绑定它们底下的库接口；`llama-server` 例外，见 §3。

| 目录 | 内容 | 对 Bicycle 的处置 |
|---|---|---|
| `app/` | 统一的 `llama` 可执行文件，聚合 server/cli/completion/bench/quantize/perplexity 子命令 | 不绑定（只是入口壳） |
| `tools/tokenize` | 分词演示 CLI | 不绑定；核心 `llama_tokenize` 已绑定 |
| `tools/quantize` | 量化 CLI | 不绑定；`llama_model_quantize` 已在核心绑定，供 PC 仓库后续使用 |
| `tools/gguf-split` | GGUF 拆分/合并 | 绑定其底层 `gguf_*` C API（模型文件校验/元数据读取） |
| `tools/llama-bench`、`batched-bench`、`perplexity`、`imatrix` | 基准与评估 | 不绑定；用 `LlamaEngine` 自身的统计指标代替 |
| `tools/rpc` | `rpc-server`，跨设备流水线并行 | V2.2 再接入（Android 上交叉编译 `rpc-server`，见 [roadmap.md](roadmap.md) §4.1） |
| `tools/mtmd` | 多模态（mmproj） | V3 |
| `tools/fit-params` | 按内存推算加载参数 | 不绑定 CLI；`worker-llama` 自己按模型元数据与可用内存推导（见 §4） |
| `tools/server` | `llama-server`：核心调度（`server-context`）与 HTTP/OAI 应用（`server.cpp` + `main.cpp`） | 由 `crates/llama-server-sys` 经 C shim 绑定 `server.cpp` 的入口，见 §3 |
| `cli`、`completion`、`connect`、`tts`、`cvector-generator`、`export-lora`、`tuning`、`results` | 上层应用与实验工具 | 不绑定（router 自己实现 OpenAI API） |
| `common/` | 工具共用的 C++ 库：Jinja 聊天模板、采样封装、语法转换等 | 仅作为 `server-context` 的依赖被链接（`llama-server-sys`）；`worker-llama` 不直接使用 |

结论：`third_party/llama.cpp/tools` 里的东西不需要逐个“生成绑定”，
需要的是它们依赖的库函数。当前已绑定 `llama_*`（推理、分词、模板、采样、
量化、元数据）与 `gguf_*`（文件检查）。

## 3. llama-server 绑定（`crates/llama-server-sys`）

`tools/server` 是 C++ 应用，没有公开 C API。`server.cpp` 的入口只有外部链接，
没有任何头文件声明它们，直接 `bindgen` 也不可行（参数含 `common_params` 等 C++
类型）。因此该 crate 自带一个很小的 C shim（`shim/shim.cpp`），只转接这些入口：

| C API | 对应的 C++ 入口 | 说明 |
|---|---|---|
| `bicycle_llama_server_main()` | `llama_server(common_params&, argc, argv)` | 嵌入式入口：不安装信号处理器，模型路径需已解析（显式 `--model` 即可）。shim 补齐 `common_init`、参数解析、`llama_backend_init` / `llama_numa_init` |
| `bicycle_llama_server_main_cli()` | `llama_server(argc, argv)` | 完整 CLI 入口：安装信号处理器、支持 `-hf` / docker 模型名 |
| `bicycle_llama_server_main_stop()` | `llama_server_terminate()` | 从其他线程停止正在运行的服务 |

HTTP API 由 llama-server 自己提供，调用方通过 `--host` / `--port` 访问。
这也意味着它与 router 的 HTTP 职责重叠。如果以后需要进程内、类型化的调度，
应在公开的 `llama_*` C API 上实现，而不是绑定 C++ 内部结构。

构建方式：`build.rs` 用 CMake 编译 vendored llama.cpp 的 `llama-server-impl`
目标（含 `server-context`、`llama-common`、`mtmd`、`llama`、`ggml` 等静态库），
再用 `cc` 编译 shim，`bindgen` 只解析 `shim/shim.h`。

注意：

- 这是**第二份** llama.cpp 构建（`llama-sys` 已经构建过核心库），Cargo 的
  build script 之间无法共享静态库，短期可以接受，长期应合并成一个 CMake 树。
- 绑定的是 llama.cpp 内部 C++ 符号（`server.cpp` 的入口没有公开头文件），上游
  重构会导致 shim 编译或链接失败；升级 `third_party/llama.cpp` 时需要同步检查
  `server.cpp` 里的入口签名。
- UI 资源不参与构建（`LLAMA_BUILD_UI=OFF`、`LLAMA_USE_PREBUILT_UI=OFF`），
  HTTP API 可用，内嵌聊天页面为空。
- `llama-server-sys` 的 `build.rs` **不做**自动克隆：checkout 缺失时直接报错。
  通常 `llama-sys` 会先触发克隆；只构建 server crate 时需按第 1 节手动 clone。

端到端测试（设置 `BICYCLE_TEST_MODEL` 后运行）：

```powershell
$env:BICYCLE_TEST_MODEL = "target/test-models/stories15M-q4_0.gguf"
cargo test -p bicycle-llama-server-sys --test smoke -- --nocapture
```

## 4. 运行时要点

- `LlamaEngine` 实现 `worker_core::engine::Engine`，在 runner 的专用线程上
  调用 llama.cpp，原始指针不跨线程。
- 默认自动调优（Android 端 `EnginePrefs.autoTune`）：按 `/proc/meminfo` 的
  `MemAvailable`、模型元数据（权重大小、层数、KV 头数、head 维度、
  训练上下文）推导 KV 精度、上下文上限、批大小、加载方式与 GPU 卸载。
  规则在 `crates/worker-llama/src/tuning.rs`，纯函数并有单测。
- 参数优先级统一为：**用户指定 > CPU 校准 > 引擎自动**。`EnginePrefs` 只把
  需要覆盖的值放进 options JSON；未下发的字段才由引擎推导或校准。
- CPU 校准（`ThreadCalibration` / `LlamaEngine::calibrate_threads`）用 32 token
  预填 + 4 token 解码实测若干线程数：解码吞吐选 `n_threads`，预填吞吐选
  `n_threads_batch`，候选需快 5% 才替换当前值。校准后 KV 清空、线程恢复，
  结果按 SoC/机型/ABI 与模型 id 保存。多数手机没有 GPU 后端，因此不校准 GPU。
- 手动模式下：KV 默认 Q8_0（模型 head 维度不兼容时自动回退 F16）、上下文默认
  8192、加载方式默认 mlock（放不下时回退 mmap）。
- 取消通过 `llama_set_abort_callback` + 原子标志，采样后按 UTF-8 边界输出。
- 桌面测试用 `target/test-models/stories15M-q4_0.gguf`：
  `$env:BICYCLE_TEST_MODEL = "..."; cargo test -p bicycle-worker-llama --test real_model`
