# Bicycle 架构总览

> 本文档描述仓库**当前实际落地**的架构、目录分层、运行时进程模型、通信协议与核心数据流（已迁移至 `apps/` + `crates/` 结构，并已合入 `router` 分层重构、`bicycle-llm`、`bicycle-kb` 与本地嵌入节点）。模型生命周期与温控策略见 [docs/model-lifecycle.md](docs/model-lifecycle.md)，硬件估算与 V2/V3 演进路线见 [docs/roadmap.md](docs/roadmap.md)。

---

## 1. 概述与核心设计原则

**Bicycle** 是一个局域网内自托管的大模型推理系统：把 Android 手机作为大模型推理节点（Worker），由 PC 路由端（Router）统一管理、同步模型和调度请求，并对外提供 OpenAI / Anthropic 兼容的 HTTP 推理服务与私有知识库问答能力（PC 无独立显卡也可用）。

四大核心设计原则：

1. **控制面与数据面分离**：PC 负责模型仓库、设备发现、配对鉴权、请求调度、知识库与会话历史持久化；Worker（Android 手机或 PC 本机 Worker / 本地嵌入节点）负责模型加载、分词/聊天模板渲染与推理计算。
2. **协议先行且前后端解耦**：两端通过强类型 gRPC 双向长流通信；PC 桌面前端与 Router 通过标准 HTTP API 通信，`crates/router` 可完全脱离桌面端无头运行。
3. **把手机当不可靠节点**：任何手机操作都可能因锁屏、杀后台、断网、过热或 OOM 失败；PC 端持久化全部历史（SQLite `sessions.db`）与知识库（SQLite `kb.db`），手机仅持临时 KV 缓存，并配备心跳超时、指数退避重连与结构化错误帧。
4. **Android 推理进程隔离**：手机端将 `llama.cpp` 推理隔离在独立 `:llm` 进程中，native 崩溃或 OOM 不会拖垮主进程与下载服务，卸载模型时可彻底归还内存。

---

## 2. 代码仓库分层与模块依赖

仓库按职责拆分为两层：**`crates/`**（纯 Rust 核心引擎、核心业务、协议与桥接，全部无 GUI；`crates/llm` 含 CLI/TUI）与 **`apps/`**（终端壳层：界面交互与操作系统集成）。

### 2.1 内部目录依赖图

```
          [PC 桌面端]                              [Android 手机端]
         apps/desktop                                apps/android
               │                                           │ (Gradle 构建为 .so)
               ▼                                           ▼
         crates/router                           crates/worker-android
          │    │    │                                      │
  ┌───────┘    │    └───────────────┐          ┌───────────┤
  ▼            ▼                    ▼          ▼           │
crates/llm  crates/kb         crates/worker-llama          │
               │                    │          │           │
               │                    ▼          ▼           │
               │           crates/llama-sys  crates/worker-core
               │                    │          │           │
               │                    ▼          │           │
               │          third_party/llama.cpp│           │
               │                               │           │
               └──────────────────► crates/protocol ◄──────┘
```

### 2.2 各目录职责速查

| 目录 | 语言 / 技术栈 | 职责 |
|---|---|---|
| `crates/protocol` | Rust / Protobuf (`prost`, `tonic`) | 最底层共享底座（无内部依赖）：gRPC `worker.proto`（`PROTOCOL_VERSION = 2`）、OpenAI（`async-openai` 0.43）/ Anthropic（`anthropic` 0.5）线格式与共享类型、模型清单（`MANIFEST_SCHEMA_VERSION = 1`）、配对/TLS 证书工具、状态枚举与错误码 |
| `crates/llama-sys` | Rust / CMake / `bindgen` | 最底层 FFI 底座（无内部依赖）：`third_party/llama.cpp`（固定 `v1.2.0`，按需 shallow clone）的原始绑定，支持 CPU、Vulkan 与 macOS Metal |
| `crates/llm` | Rust / `tokio` / `ratatui` / `rmcp` | 独立 LLM/agent 核心（`bicycle-llm` lib + CLI/TUI bin，无内部依赖）：OpenAI / Anthropic provider 客户端、上下文预算与压缩、MCP 客户端、小模型工具循环、可选 SQLite `store` feature |
| `crates/kb` | Rust / `sqlx` | 独立私有知识库核心（仅依赖 `crates/protocol`）：文档分块、SQLite（`kb.db`）向量/BM25 混合检索、带引用 RAG 编排 |
| `crates/worker-core` | Rust / `tokio` / `tonic` | 平台无关的 Worker 核心：gRPC 会话与自动重连、HTTP Range 模型同步与 SHA-256 校验、存储配额与 LRU 淘汰、模型加载/切换/卸载状态机、请求队列与 `Engine` 抽象 |
| `crates/worker-llama` | Rust / `minijinja` | 基于 `llama-sys` 实现 `worker-core` 的 `Engine` trait：GGUF 加载、mmap、聊天模板渲染、流式生成、取消与 Embedding |
| `crates/worker-android` | Rust / `jni` (`cdylib`) | Android JNI 胶水层，将 `worker-core` 与 `worker-llama` 导出为 `libbicycle_worker_android.so`，并提供跨进程引擎适配（`engine_service.rs` / `remote_engine.rs`） |
| `crates/router` | Rust / `axum` / `tonic` / `sqlx` | PC 控制面核心（可独立无头运行），采用领域服务 + 薄 HTTP 传输分层：`state.rs`（共享 `AppState`）、`server.rs`（组合根）、`db.rs`（`sqlx::migrate!`）、`control/{access,models,nodes}`、`inference/`（含 `kb.rs` 宿主桥、`routing.rs` SLM 级联、`grammar.rs`、`tools.rs`、`upstream/`）、`conversations/`、`workspace.rs` 与 `api/{v1,control,public,server}`。Cargo features：`default = ["local-embeddings"]`（KB 专用回环嵌入节点），可选 `local-worker`（完整 PC 聊天 Worker） |
| `apps/desktop` | Tauri v2 + React 19 + TypeScript + Vite 7 + `pnpm` | PC 桌面控制台：`src-tauri` 为极薄外壳，进程内 `spawn` 启动 `bicycle-router` 并仅暴露 `router_access` 与 `pick_directory` IPC；`src/` 为管理前端（含知识库、Agent Trace 等视图，通过 HTTP 访问 `/control/*` 与 `/v1/*`） |
| `apps/android` | Kotlin + Jetpack Compose + Gradle | Android Worker 应用：Compose 界面、扫码配对、前台常驻服务（`WorkerService`）、系统 NSD 发现、仓库浏览与同步队列，以及通过 AIDL 隔离托管的 `:llm` 推理进程 |
| `evals/` | Markdown / JSON | 私有知识库评测语料与评测集（`evals/kb/`） |

---

## 3. 运行时拓扑与进程模型

### 3.1 逻辑拓扑

```
                         [ 互联网模型源 ]
                     (Hugging Face / 国内镜像)
                                │
                                │ HTTPS 下载（仅 PC 下载一次）
                                ▼
  [ 外部 AI 客户端 ]                                    [ PC 管理前端 ]
  (OpenAI / Anthropic SDK、                             (桌面控制台 Web UI)
   Claude Code、脚本)                                          │
          │                                                    │
          │ HTTP + JSON / SSE                                  │ HTTP + JSON / SSE
          │ :8443 (/v1/*, API Key)                             │ :8443 (/control/*, 配对令牌)
          └───────────────────────┐   ┌────────────────────────┘
                                  ▼   ▼
                  ┌───────────────────────────────────┐
                  │           PC Router 核心           │
                  │  • HTTP API / 会话(sessions.db)    │
                  │  • 私有知识库 (kb.db, bicycle-kb)  │
                  │  • 设备注册表 & 请求调度器         │
                  │  • 模型仓库 & Range 文件服务       │
                  │  • mDNS / UDP 局域网广播           │
                  └──────┬──────────▲──────────┬──────┘
                         │          │          │
        ┌────────────────┘          │          └────────────────┐
        │ 本机回环 gRPC :8444        │                           │
        │ (local-embeddings 默认；   │  局域网 (LAN)              │
        │  local-worker 可选)        │                           │
        ▼                           │                           │
 ┌──────────────┐    ┌──────────────┴──────────────┐            │
 │ PC 本机节点   │    │ ① 控制/推理: 手机主动拨号    │            │
 │ (llama.cpp)  │    │    gRPC over TLS (:8444)    │            │
 └──────────────┘    │    单条双向长连接            │            │
                     │                             │            │
                     │ ② 模型分发: 手机拉取 GGUF    │            │
                     │    HTTP Range (:8443)       │            │
                     │                             │            │
                     │ ③ 服务发现: PC 广播地址      │            │
                     │    mDNS(:5353) / UDP(:37020)│            │
                     └──────────────┬──────────────┘            │
                                    │                           │
                     ┌──────────────┴──────────────┐            │ (多台手机时
                     ▼                             ▼            │  同样接入)
      ┌─────────────────────────────┐  ┌─────────────────────────────┐
      │      Android 手机 #1         │  │      Android 手机 #2 ...     │
      │                             │  │                             │
      │  [App 主进程]               │  │  [App 主进程]               │
      │   UI + 前台服务(worker-core) │  │   UI + 前台服务(worker-core) │
      │         ▲                   │  │         ▲                   │
      │         │ AIDL / Binder     │  │         │ AIDL / Binder     │
      │         ▼                   │  │         ▼                   │
      │  [:llm 推理进程]            │  │  [:llm 推理进程]            │
      │   llama.cpp (CPU/Vulkan)    │  │   llama.cpp (CPU/Vulkan)    │
      └─────────────────────────────┘  └─────────────────────────────┘
```

### 3.2 真实操作系统进程

- **PC 端：1 个主进程**
  - **桌面模式**：Tauri 应用（`apps/desktop/src-tauri/src/main.rs`）启动时在**同一进程内** `spawn` 运行 `bicycle_router::server::run(config)`（附带系统 WebView 渲染进程显示 React 页面）。
  - **无头模式**：直接运行 `bicycle-router` 可执行文件，仅 1 个后台进程。
  - **本机嵌入节点 / 本机 Worker**：**不是独立进程**，而是 `crates/router/src/control/nodes/local_worker.rs` 在同进程内 `tokio::spawn` 出的异步任务，经回环地址 `127.0.0.1:8444` 走真实 gRPC 协议连回自身，直接读取 PC 仓库中的 GGUF 文件。默认开启 Cargo feature `local-embeddings`，在 `local_worker.enabled && kb.local_embedding` 时通过 `spawn_embedding_node` 启动专用嵌入节点（仅上报已下载的嵌入模型，不被聊天请求挤占）；完整 PC 聊天 Worker（`local_worker::spawn`）位于可选 feature `local-worker` 下。
- **Android 端：每台手机 2 个进程**（见 `apps/android/app/src/main/AndroidManifest.xml`）
  - **主进程 `dev.bicycle.app`**：托管 Compose UI 与前台常驻服务 `WorkerService`（通过 JNI 运行 `worker-core`）。
  - **推理进程 `dev.bicycle.app:llm`**：托管 `LlmService`（`android:process=":llm"`，通过 JNI 运行 `llama.cpp`）。卸载模型或发生 native 崩溃/OOM 时仅影响 `:llm` 进程。

---

## 4. 通信协议与安全边界

### 4.1 通信链路一览

| 通信双方 | 协议 / 传输 | 端口 / 方式 | 用途 | 鉴权与加密 |
|---|---|---|---|---|
| 外部客户端 ↔ PC Router | HTTP + JSON / SSE | `:8443`（`/v1/*`） | OpenAI 兼容（`models`、`chat/completions`、`completions`、`responses/*`、`embeddings`、`conversations`）、Anthropic 兼容（`messages`、`messages/count_tokens`）与知识库问答（`kb/query`）；请求/响应类型直接使用 `async-openai` 0.43 与 `anthropic` 0.5 SDK | API Key（`sk-bicycle-…`）；默认局域网明文 HTTP，可选 `http_tls = true` 复用自签证书 |
| PC 管理前端 ↔ PC Router | Tauri IPC + HTTP + JSON / SSE | 本机 IPC + `:8443`（`/control/*`、`/v1/*`） | 启动时通过 `router_access` 取端口与令牌（纯浏览器开发回退 `localStorage`），`pick_directory` 选择工作目录；其余操作（含 `/control/kb/*`、`/control/agents/*`、`/control/workspace/*` 等）全走 HTTP | 配对令牌（`pairing.json`） |
| Worker ↔ PC Router（控制/推理） | gRPC（Protobuf over HTTP/2） | `:8444`（Worker 主动拨号） | 单条双向流 `Router.Connect` 多路复用握手、心跳、状态、同步/加载/切换、流式生成、取消、Embedding 与仓库清单（`request_id` + `seq` 关联） | TLS + 自签证书指纹固定（pinning）+ 设备 Token / 配对 secret |
| Worker ↔ PC Router（大文件） | HTTP Range | `:8443`（`/models/*`） | GGUF 模型权重断点续传下载与仓库列表查询 | 设备 Token（或带权限 API Key / auth token）；SHA-256 校验 |
| 局域网服务发现 | mDNS + UDP 广播 | UDP `5353` / `37020` | PC 广播 `_bicycle-router._tcp.local.`，手机 NSD 监听；mDNS 被屏蔽时用 UDP `37020` 广播兜底 | 仅作地址线索，永不建立信任 |
| 手机主进程 ↔ `:llm` 进程 | Android AIDL / Binder | 本机跨进程 IPC | `ILlmService` 下发加载/卸载/预热/生成/停止；`ILlmCallback` 通过 `oneway` 回调流式吐 token | `exported=false` 进程隔离 |
| Android Kotlin ↔ Rust | JNI | 进程内函数调用 | `NativeWorker`（主进程 → `worker-core`）与 `NativeEngine`（`:llm` 进程 → `llama.cpp`） | 进程内 |

### 4.2 三层鉴权隔离

三类凭证按路径前缀严格隔离、互不复用：

- **`/v1/*`**：仅接受 API Key（`Authorization: Bearer` 或 Anthropic 的 `x-api-key`）。未创建过任何 key 时处于开发开放模式；**一旦创建过 key，即使删光也不会回到开放模式**（`api_keys.json` 的 `require_auth` 标记）。
- **`/control/*`**：仅接受配对令牌（`~/.bicycle/pairing.json` 中的 `token`）。
- **`/models/*` 与 `:8444` gRPC**：使用按设备签发的 `device_token`（首次扫码时使用短期 `pairing_secret` 或局域网发现 + 控制台审批换取）。

> **传输安全边界**：按自托管局域网定位，`:8443` HTTP API 面默认为明文 HTTP（可设置 `http_tls = true` 复用路由端自签证书，或置于反向代理 TLS 之后）；`:8444` Worker gRPC 链路强制启用基于 `rustls`（`ring`）的 TLS 与证书指纹固定。

---

## 5. 关键数据流

### 5.1 模型三段式流转

1. **互联网 / 镜像 → PC 仓库**：PC 端多源下载器（支持 `.part` 断点续传与国内镜像）只下载一次，校验 SHA-256 后原子落盘并索引（目录元数据位于 `catalog.json`）。
2. **PC 仓库 → 手机存储**：手机通过 `:8443` 的 HTTP Range 接口断点续传（进度经 gRPC 上报），落盘到 `/sdcard/Bicycle/models/<id>/`（无“所有文件访问”权限时回退应用外部目录），完成二次 SHA-256 校验，受配额与 LRU 策略约束。
3. **手机存储 → `:llm` 运行**：`worker-core` 驱动加载/切换/卸载状态机（支持 `drain` / `cancel` / `queue` 与失败回滚），`:llm` 进程通过 mmap 加载模型并常驻。

### 5.2 会话与推理编排

- **历史在 PC，KV 在手机**：`~/.bicycle/sessions.db`（SQLite WAL）持久化所有会话与消息，迁移由 `crates/router/src/db.rs` 通过内嵌 `sqlx::migrate!` 执行；每次请求受每会话单飞锁保护。
- **统一编排入口**：推理放置与流式 pump 位于 `crates/router/src/inference/chat.rs`，会话轮次编排位于 `crates/router/src/conversations/service.rs`，薄 HTTP handler 位于 `crates/router/src/api/`。
- **分词与模板在 Worker**：tokenizer 与聊天模板存在于 GGUF 内，由 `crates/worker-llama`（`minijinja`）在 Worker 侧执行，Router 不引入 tokenizer。

### 5.3 私有知识库（KB）数据流

- **入库**：文档经 `/control/kb/*` 提交 → `crates/kb` 分块 → `crates/router/src/inference/kb.rs` 通过 `KbHost` 桥调用本地嵌入节点（`dispatch_embed_on`）生成向量 → 原子写入 `~/.bicycle/kb.db`。
- **检索与回答**：问题经 `/v1/kb/query` 或控制台发起 → 向量 + BM25 混合检索 top-k → 拼入带编号参考资料 → 调度聊天 Worker / 上游生成带引用 `[n]` 的回答。

### 5.4 配对、发现与自动重连

- **首次配对**：手机扫描 PC 控制台二维码（携带地址、证书指纹与 `pairing_secret`）或经局域网发现并在控制台审批 → 建立 TLS 连接并校验证书指纹 → 发送 `Hello` → PC 返回并保存该设备专属的 `device_token`。
- **后续上线**：mDNS / UDP 发现新地址 → 指纹校验通过 → `Hello(device_token)` 自动注册上线；断线后指数退避重连，网络切换或地址变化立即重试。

---

## 6. 延伸文档索引

- 开发者与 Agent 协作规范：[AGENTS.md](AGENTS.md)
- 快速开始与配置示例：[README.md](README.md)
- 开发环境搭建（Node 22 + pnpm / Rust / Android）：[docs/development.md](docs/development.md)
- HTTP API 与三层鉴权明细：[docs/http-api.md](docs/http-api.md)
- Worker ↔ Router gRPC 协议：[docs/worker-protocol.md](docs/worker-protocol.md)
- 会话历史与编排设计：[docs/chat-sessions.md](docs/chat-sessions.md)
- 私有知识库助手：[docs/kb-assistant.md](docs/kb-assistant.md)
- 独立 LLM/Agent 核心：[docs/llm-agent.md](docs/llm-agent.md)
- Android App 页面与状态流：[docs/android-app.md](docs/android-app.md)
- `llama.cpp` 集成与构建说明：[docs/llama-cpp.md](docs/llama-cpp.md)
- 模型生命周期、同步与温控策略：[docs/model-lifecycle.md](docs/model-lifecycle.md)
- 硬件估算、V1–V3 路线图与已决设计：[docs/roadmap.md](docs/roadmap.md)
