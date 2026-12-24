# AGENTS.md — Bicycle 开发与协作指南

本文档为 AI Agent 与开发者提供仓库结构、架构不变量、常用命令与常见踩坑点。系统架构详见 [ARCHITECTURE.md](ARCHITECTURE.md)。

---

## 1. 目录结构

- **`apps/`** — 终端壳层（UI + 操作系统集成）
  - `apps/desktop/`：Tauri v2 桌面壳（`src-tauri/`）+ React 19 / TypeScript / Vite 7 前端（`src/`，包管理器 `pnpm`）
  - `apps/android/`：Gradle + Kotlin / Jetpack Compose Android Worker 应用（含独立 `:llm` 进程与 AIDL 接口）
- **`crates/`** — 纯 Rust 核心层（无 GUI；`crates/llm` 含 CLI/TUI）
  - `crates/protocol/`：gRPC Protobuf 定义、OpenAI / Anthropic 协议类型、清单、TLS 工具、版本与错误码
  - `crates/llama-sys/`：`third_party/llama.cpp` 的 CMake 构建与 `bindgen` 原始 FFI 绑定
  - `crates/llm/`：独立 LLM/agent 核心（`bicycle-llm` lib + CLI/TUI bin：provider 客户端、上下文预算、MCP 客户端、小模型工具循环）
  - `crates/kb/`：独立知识库核心（`bicycle-kb`：分块、SQLite `kb.db` 向量/BM25 混合检索、带引用 RAG 编排）
  - `crates/worker-core/`：平台无关的 Worker 核心（会话、同步、存储/LRU、状态机、队列、`Engine` trait）
  - `crates/worker-llama/`：基于 `llama-sys` 的 `Engine` 实现与 `minijinja` 聊天模板
  - `crates/worker-android/`：Android JNI 桥接（导出 `libbicycle_worker_android.so`）
  - `crates/router/`：PC 控制面（分层结构：`state.rs`、`server.rs`、`db.rs`、`control/{access,models,nodes}`、`inference/`、`conversations/`、`workspace.rs` 与薄 HTTP 层 `api/{v1,control,public,server}`）
- **`evals/`**：私有知识库评测语料与数据集（`evals/kb/`）
- **`docs/`**：开发环境、协议、HTTP API、会话、知识库、Agent、Android App 与 `llama.cpp` 等专题文档
- **`examples/`**：配置模板与 Python 调用 / 端到端示例
- **`branding/`**：品牌 SVG 与应用图标资源
- **`third_party/llama.cpp/`**：未入库；缺失时由 `crates/llama-sys/build.rs` 自动 shallow clone 固定标签 `v1.2.0`（可用 `BICYCLE_LLAMA_CPP_DIR` 指定本地路径）

---

## 2. 架构边界与不变量（Invariants）

改动代码时必须遵守以下约束：

1. **目录分层**：`crates/` 保持纯 Rust 无 GUI（`crates/llm` 可含 CLI/TUI）；平台 GUI 与操作系统集成代码放入 `apps/`。
2. **依赖底座**：`crates/protocol`、`crates/llama-sys` 与 `crates/llm` 不得依赖任何其他内部 crate；`crates/kb` 仅依赖 `crates/protocol`。
3. **极薄桌面壳**：`apps/desktop/src-tauri/src/main.rs` 仅负责加载配置、进程内拉起 `bicycle-router` 以及暴露 `router_access` 与 `pick_directory` IPC。**禁止**将路由端业务逻辑写入 `apps/desktop/src-tauri`。前端 `apps/desktop/src/api.ts` 通过 HTTP 访问 Router，并保留纯浏览器开发时的 `localStorage` 回退。
4. **单一 Worker 链路**：PC 本机嵌入节点 / 本机 Worker（`crates/router/src/control/nodes/local_worker.rs`，Cargo feature `local-embeddings` 默认开启，`local-worker` 可选）必须复用 `worker-core` + `worker-llama` 并经回环 gRPC 连接自身，不要新增第二套推理路径。
5. **三层鉴权隔离**：`/v1/*`（API Key）、`/control/*`（配对令牌）与 `/models/*` 及 gRPC（设备 Token）三类凭证严格隔离、互不复用；`api_keys.json` 的 `require_auth` 一旦置位，不得回退到开放模式。
6. **分词与模板留在 Worker 侧**：tokenizer 与聊天模板位于 GGUF 内，由 `crates/worker-llama` 处理；不要在 `crates/router` 引入 tokenizer 依赖。
7. **薄 HTTP handler 与增量迁移**：`crates/router/src/api/` 的 HTTP handler 仅做传输适配，委托领域服务（`control/`、`inference/`、`conversations/`、`bicycle-kb`）处理，不直接操作 `worker_link`；SQLite 迁移通过内嵌 `sqlx::migrate!`（`crates/router/migrations/app` 管理 `sessions.db`，`crates/kb/migrations` 管理 `kb.db`）执行，且只增不破坏旧库。

---

## 3. 常用开发、编译与测试命令

### Rust Workspace（仓库根目录执行）

```bash
cargo check --workspace          # 快速类型与构建脚本检查
cargo build --workspace          # 完整编译（含 apps/desktop/src-tauri 与全部 crates/*）
cargo test --workspace           # 全量单元与集成测试
cargo run -p bicycle-router      # 无头启动 PC Router（默认数据目录 ~/.bicycle）
```

单包测试与真实模型测试：

```bash
cargo test -p bicycle-protocol
cargo test -p bicycle-llm
cargo test -p bicycle-kb
cargo test -p bicycle-router
BICYCLE_TEST_MODEL=/path/to/model.gguf cargo test -p bicycle-worker-llama --test real_model
```

### PC 桌面端（`apps/desktop/`）

依赖与脚本以 `pnpm`（`pnpm-lock.yaml` 与 `tauri.conf.json`）为准，**不要混用 `npm` 与 `pnpm`**。

```bash
pnpm --dir apps/desktop run build   # tsc && vite build
cd apps/desktop && pnpm dev         # 纯浏览器调前端（localhost:1420）
cd apps/desktop && pnpm tauri dev   # Tauri 窗口 + Vite HMR
```

### Android 端（`apps/android/`）

环境要求：JDK 17+、Android SDK 36、NDK `28.2.13676358`（macOS/Linux 用 `./apps/android/gradlew`，Windows 用 `gradlew.bat`）。

```bash
./apps/android/gradlew -p apps/android :app:testDebugUnitTest
./apps/android/gradlew -p apps/android :app:assembleDebug -PskipRust=true   # 仅编 Kotlin/Compose
./apps/android/gradlew -p apps/android :app:assembleDebug                  # 完整 APK（默认 arm64-v8a）
./apps/android/gradlew -p apps/android :app:assembleDebug -PrustAbis=x86_64
./apps/android/gradlew -p apps/android :app:assembleDebug -Pvulkan=true
```

---

## 4. 高频踩坑点（Gotchas）

- **gRPC `Connect` 命名冲突**：`crates/protocol/proto/bicycle/v1/worker.proto` 只暴露单条双向流 `Router.Connect`。`crates/protocol/Cargo.toml` 刻意对 `tonic-prost-build` 设置 `default-features = false` 关闭 transport codegen，否则生成的客户端 `connect` 会与 `Connect` RPC 冲突。
- **协议兼容与版本门禁**：字段遵循只增不改；修改或新增需要严格对端支持的语义时同步提升 `crates/protocol/src/version.rs` 中的 `PROTOCOL_VERSION`（当前为 `2`）。改动 OpenAI / Anthropic 线格式后，务必跑通 `crates/protocol/tests/`（基于 `async-openai` 与 `async-anthropic`）及 `crates/router/tests/`。
- **桌面端包管理器**：`apps/desktop/src-tauri/tauri.conf.json` 使用 `pnpm` 作为 `beforeDevCommand` / `beforeBuildCommand`，请始终使用 `pnpm`（`pnpm-lock.yaml`），避免混用 `npm`。
- **Android JNI 符号绑定**：`apps/android/app/src/main/java/dev/bicycle/app/NativeWorker.kt` 和 `NativeEngine.kt` 必须留在根包 `dev.bicycle.app`，其包名与方法签名直接对应 `crates/worker-android` 的 JNI 导出符号，重命名或挪包必须双端同步修改。
- **Android 多进程与 AIDL**：`LlmService` 运行在 `android:process=":llm"`，跨进程契约位于 `apps/android/app/src/main/aidl/dev/bicycle/app/worker/`（`ILlmService.aidl`、`ILlmCallback.aidl`）。
- **Gradle `repoRoot` 路径深度**：`apps/android/app/build.gradle.kts` 通过 `rootProject.projectDir.parentFile.parentFile` 定位仓库根目录（用于调用 `cargo build` 与 `git rev-parse`）。如再调整 `apps/android` 目录层级，必须同步更新该行与根目录 `.gitignore`。
- **TLS 提供方与 HTTP 传输模式**：全工作区统一使用 `rustls` + `ring` 作为唯一加密后端；`:8443` HTTP 面默认为局域网明文（可通过 `http_tls = true` 启用自签证书 TLS），`:8444` gRPC 面强制自签 TLS + 证书指纹固定。
- **运行时数据目录**：PC 默认 `~/.bicycle`（可用 `BICYCLE_HOME` 覆盖）；Android 模型默认存储于 `/sdcard/Bicycle/models`（API 30+ 无“所有文件访问”权限时回退应用外部目录）。
- **已移除的 crate**：`llama-server-sys` 已从仓库和工作区移除，请勿重新引用。

---

## 5. 代码与提交规范

- **Rust 工具链**：Edition 2024，MSRV 1.94.1；跨 crate 共享依赖统一在根 `Cargo.toml` 的 `[workspace.dependencies]` 中声明。
- **Commit 规范**：遵循 Conventional Commits，例如 `feat(router): ...`、`fix(android): ...`、`refactor: ...`。
- **严禁提交**：`third_party/llama.cpp/`、`*.gguf`、`apps/android/local.properties`、`apps/android/keystore/`、`apps/android/keystore.properties`。
- **变更验证**：
  - 修改 Rust 代码后运行 `cargo test --workspace`（或至少覆盖受影响 crate）与 `cargo check --workspace`。
  - 修改 `apps/desktop/src/` 后运行 `pnpm --dir apps/desktop run build`。
  - 修改 `apps/android/` 后在具备 JDK/SDK 的环境运行 `:app:testDebugUnitTest` 与 `:app:assembleDebug`；若环境缺少 JDK/SDK，在回复中明确说明仅做了静态复核。

---

## 6. 文档入口

- 系统架构总览：[ARCHITECTURE.md](ARCHITECTURE.md)
- 用户指南与配置：[README.md](README.md)
- 开发环境搭建：[docs/development.md](docs/development.md)
- 专题设计：[docs/http-api.md](docs/http-api.md)、[docs/worker-protocol.md](docs/worker-protocol.md)、[docs/chat-sessions.md](docs/chat-sessions.md)、[docs/kb-assistant.md](docs/kb-assistant.md)、[docs/llm-agent.md](docs/llm-agent.md)、[docs/model-lifecycle.md](docs/model-lifecycle.md)、[docs/android-app.md](docs/android-app.md)、[docs/llama-cpp.md](docs/llama-cpp.md)、[docs/roadmap.md](docs/roadmap.md)
