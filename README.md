# Bicycle

**把手机变成大模型推理节点，由 PC 统一管理和调度，对外提供 OpenAI / Anthropic 兼容的推理服务。**

Bicycle 是一个局域网内自托管的推理系统：

- **PC 端（Router + 控制台）**：Rust（axum / tonic）+ Tauri + React，负责模型仓库、设备发现、配对、调度、会话历史和对外 API。PC 没有显卡也能用。
- **手机端（Android Worker）**：Kotlin/Compose 界面 + Rust 核心 + llama.cpp，负责下载/存储模型、加载运行、后台常驻推理。
- **协议**：手机与 PC 之间走 gRPC（TLS），PC 对应用暴露 OpenAI / Anthropic 兼容的 HTTP API。

![PC 控制台概览](docs/images/pc-console/overview.png)

---

## 目录

- [功能特性](#功能特性)
- [界面预览](#界面预览)
- [架构总览](#架构总览)
- [快速开始](#快速开始)
- [配置](#配置)
- [使用示例](#使用示例)
- [目录结构](#目录结构)
- [文档](#文档)
- [常见问题](#常见问题)
- [许可](#许可)

## 功能特性

- **手机即推理节点**：GGUF 模型在手机上通过 llama.cpp 运行（CPU / Vulkan），PC 只做控制面。
- **本机 Worker（可选特性）**：`router` 默认只做控制面与路由，不编译 llama.cpp；需要 PC 本机推理时可开启 Cargo feature `local-worker`（当前 bootstrap 中暂停挂载，见 [crates/router/src/server.rs](crates/router/src/server.rs)）。
- **模型只在 PC 下载一次**：PC 维护模型仓库，手机通过局域网同步（断点续传 + sha256 校验）。
- **扫码配对 + 自动重连**：二维码一次性配对，之后 mDNS 自动发现、TLS 指纹校验、断线指数退避重连；mDNS 被屏蔽时可用缓存地址或 UDP 广播兜底。
- **OpenAI / Anthropic 兼容接口**：`/v1/models`、`/v1/chat/completions`（SSE 流式）、`/v1/conversations` 全套会话 API，以及 `/v1/messages`（Anthropic Messages，SSE 流式），可直接接入 OpenAI SDK、Anthropic SDK（含 Claude Code）、脚本和 Agent。
- **工具调用与 JSON 约束输出**：`/v1/chat/completions` 支持 OpenAI `tools` / `tool_choice`，以及 `response_format`（JSON 对象 / JSON Schema）；worker 端用 GBNF 语法约束小模型输出，工具历史自动回放。
- **多层鉴权**：`/v1` 用 API key，`/control` 用配对令牌，手机端用设备令牌，互不复用。
- **桌面控制台**：设备管理、模型仓库、对话、日志、API 密钥一屏管理。

## 界面预览

### PC 控制台（真实截图）

| 概览 | 设备（配对二维码与设备列表） |
|---|---|
| ![概览](docs/images/pc-console/overview.png) | ![设备](docs/images/pc-console/devices.png) |
| **对话** | **日志** |
| ![对话](docs/images/pc-console/chat.png) | ![日志](docs/images/pc-console/logs.png) |
| **模型仓库** | **API 密钥** |
| ![模型仓库](docs/images/pc-console/models.png) | ![API 密钥](docs/images/pc-console/api-keys.png) |
| **API 接入** | **命令面板（Ctrl+K）** |
| ![API 接入](docs/images/pc-console/api-access.png) | ![命令面板](docs/images/pc-console/command-palette.png) |

### Android App（真机截图）

> Redmi 22041211AC · Android 14。

| 概览 | 配对与连接 |
|---|---|
| ![概览](docs/images/android/home.png) | ![配对与连接](docs/images/android/connect.png) |
| **模型** | **日志** |
| ![模型](docs/images/android/models.png) | ![日志](docs/images/android/logs.png) |
| **设置** | |
| ![设置](docs/images/android/settings.png) | |

## 架构总览

```
┌──────────────────── PC 路由端（Tauri + Rust） ────────────────────┐
│  控制台 UI（React）                                                │
│                                                                    │
│  Router Core（axum + tonic）                                       │
│  ├─ Device Registry   已配对设备、能力、在线状态                     │
│  ├─ Discovery         mDNS 浏览/广播 + UDP 广播兜底                  │
│  ├─ Session Manager   会话 → 设备 → KV 归属（SQLite 持久化）         │
│  ├─ Model Repository  模型清单、下载、校验                          │
│  ├─ File Server       局域网分发（HTTP Range + TLS）                │
│  ├─ Scheduler        V1 单机队列；后续多机路由                       │
│  └─ Observability    日志、指标、事件推送                            │
└───────────────────────────────┬────────────────────────────────────┘
                                │ TLS + gRPC / WebSocket（局域网）
┌───────────────────────────────▼────────────────────────────────────┐
│                          Android 手机端                           │
│  App 进程（Compose UI）                                             │
│  └─ 前台服务（通知常驻、WakeLock）                                   │
│      ├─ Discovery Client   发现 PC、自动注册                         │
│      ├─ Sync Manager       从 PC 拉取模型（续传 + sha256）           │
│      ├─ Model Store        配额 + LRU 淘汰                           │
│      └─ Runner            状态机、队列、KV 管理、模型切换            │
│           │ AIDL/Binder                                            │
│           ▼                                                        │
│      :llm 进程 ── llama.cpp（CPU / Vulkan）                          │
└────────────────────────────────────────────────────────────────────┘
```

设计原则：控制面与数据面分离、协议先行、把手机当不可靠节点、推理进程隔离。完整架构见 [ARCHITECTURE.md](ARCHITECTURE.md)。

端口约定：

| 端口 | 用途 |
|---|---|
| `8443` | Router HTTP API（`/v1`、`/control`、`/healthz`、模型文件下载） |
| `8444` | Worker gRPC 链路（手机连接，TLS） |
| `37020` | UDP 发现兜底 |

## 快速开始

### 环境要求

| 组件 | 要求 |
|---|---|
| PC | Windows / Linux / macOS，Rust 1.94.1+ |
| 前端 | Node.js 20+（推荐 nvm 管理） |
| Android | JDK 17+、Android SDK 36、NDK（交叉编译 Rust 时需要） |

### 1. 运行 PC 路由端

```powershell
# 编译并启动 router（首次运行会在 ~/.bicycle 生成默认配置）
cargo run -p bicycle-router
```

启动后：

- HTTP API：`http://127.0.0.1:8443`
- 配置目录：`%USERPROFILE%\.bicycle`（Windows）或 `~/.bicycle`，可用 `BICYCLE_HOME` 覆盖
- 配对身份与令牌：`~/.bicycle/pairing.json`

### 无界面部署（仅路由端）

不需要 Tauri 控制台时，`bicycle-router` 本身就是完整的控制面，适合部署在常开的 PC、小主机或服务器上：

```powershell
bicycle-router.exe                          # 读取默认配置 ~/.bicycle/config.toml
bicycle-router.exe D:\bicycle\config.toml    # 或指定配置文件
bicycle-router --version                    # 查看版本与 Git 提交
bicycle-router --help
```

- 数据目录 `~/.bicycle`（可用 `BICYCLE_HOME` 覆盖）：配置、配对身份、模型仓库、日志与会话数据库都在这里
- `bind = "0.0.0.0"` 时手机才能从局域网连入；端口 `8443`（HTTP API）、`8444`（worker gRPC）
- 无界面时用 curl 或任意 OpenAI 客户端访问 `/v1`；配对二维码由 `GET /control/pairing` 返回：

```bash
curl http://127.0.0.1:8443/control/pairing \
  -H "Authorization: Bearer <pairing.json 中的 token>"
```

- 手机也可以不扫码：手动填写路由端地址与 `pairing.json` 中的配对令牌即可
- 开机自启：Windows 可用任务计划程序或 NSSM 注册为服务；Linux/macOS 从源码 `cargo build -p bicycle-router --release` 后用 systemd/launchd

### 2. 运行 PC 控制台

```powershell
cd apps/desktop
npm install
npm run tauri dev        # Tauri 窗口 + Vite HMR
```

只调前端时用 `npm run dev` 打开 `http://localhost:1420`，并在浏览器 localStorage 中设置：

- `bicycle.endpoint`：router 地址，默认 `http://127.0.0.1:8443`
- `bicycle.token`：`pairing.json` 里的 `token`

### 3. 构建 Android App

```powershell
# 只编译 Kotlin/Compose（不构建 Rust .so，UI 迭代最快）
gradlew.bat -p apps/android :app:assembleDebug -PskipRust=true

# 完整 APK（默认 arm64-v8a）
gradlew.bat -p apps/android :app:assembleDebug
```

### 4. 配对手机

1. 手机与 PC 连接同一局域网；
2. 打开 PC 控制台的「设备」页，显示配对二维码；
3. 在手机 App 中扫码（或手动填写地址与配对令牌）；
4. 配对成功后手机自动注册上线，之后断线会自动重连。

## 配置

配置文件：`~/.bicycle/config.toml`（不存在时自动生成默认值）。完整字段见 [crates/router/src/config.rs](crates/router/src/config.rs)，常用示例：

```toml
bind = "0.0.0.0"          # 监听所有网卡，手机才能连进来
port = 8443              # HTTP API
worker_port = 8444       # 手机 gRPC
tls = true               # worker 链路 TLS（仅调试时可关闭）
router_name = "Bicycle Router"
mdns = true
udp_discovery = true

[repo]
path = "D:/models"       # 模型仓库目录
max_size_gb = 200

[worker]
default_ctx = 8192       # 默认上下文长度
switch_busy_policy = "drain"

# [local_worker]          # 预留配置段；需编译时加 `--features local-worker` 并启用代码中的 local_worker 启动项
# enabled = false
# n_gpu_layers = 0

[api]
# key = "sk-..."         # 旧式单一 key；新 key 建议在 UI 里创建
max_body_mb = 16
default_max_tokens = 4096

[api.sampling]
temperature = 0.8
top_p = 0.95
top_k = 40
repeat_penalty = 1.1

[log]
level = "info"
file = true              # 同时写入 ~/.bicycle/logs/router.<日期>
max_files = 7
```

完整示例见 [examples/config.toml](examples/config.toml)。

## 使用示例

以下示例假设 router 运行在 `http://127.0.0.1:8443`。API key 在控制台「API 密钥」页创建（格式 `sk-bicycle-…`）；未创建任何 key 时 `/v1` 在开发模式下保持开放。

### 列出可用模型

```bash
curl http://127.0.0.1:8443/v1/models \
  -H "Authorization: Bearer sk-bicycle-..."
```

只列出在线设备已加载（在内存中运行）的模型，设备端未加载的模型不会出现在这里；`?all=true` 返回整个仓库，`?downloaded=true` 只保留 PC 已有权重的模型。

### 对话补全

```bash
curl http://127.0.0.1:8443/v1/chat/completions \
  -H "Authorization: Bearer sk-bicycle-..." \
  -H "Content-Type: application/json" \
  -d '{
    "model": "phi-4-mini-instruct-q4_k_m",
    "messages": [
      {"role": "system", "content": "你是一个简洁的中文助手。"},
      {"role": "user", "content": "用一句话解释什么是 KV cache。"}
    ]
  }'
```

### 流式输出（SSE）

```bash
curl -N http://127.0.0.1:8443/v1/chat/completions \
  -H "Authorization: Bearer sk-bicycle-..." \
  -H "Content-Type: application/json" \
  -d '{
    "model": "phi-4-mini-instruct-q4_k_m",
    "messages": [{"role": "user", "content": "写一首关于自行车的短诗"}],
    "stream": true
  }'
```

### Python（OpenAI SDK）

```python
from openai import OpenAI

client = OpenAI(
    base_url="http://127.0.0.1:8443/v1",
    api_key="sk-bicycle-...",
)

stream = client.chat.completions.create(
    model="phi-4-mini-instruct-q4_k_m",
    messages=[{"role": "user", "content": "你好，介绍一下你自己"}],
    stream=True,
)
for chunk in stream:
    if chunk.choices and chunk.choices[0].delta.content:
        print(chunk.choices[0].delta.content, end="", flush=True)
```

可运行版本见 [examples/openai_chat.py](examples/openai_chat.py)。

### Python（Anthropic SDK）

```python
import anthropic

client = anthropic.Anthropic(
    base_url="http://127.0.0.1:8443",
    api_key="sk-bicycle-...",
)

message = client.messages.create(
    model="phi-4-mini-instruct-q4_k_m",
    max_tokens=512,
    messages=[{"role": "user", "content": "你好，介绍一下你自己"}],
)
print(message.content[0].text)
```

`POST /v1/messages` 支持非流式与 `stream=True` SSE；`system`、`stop_sequences`、`metadata.user_id` 等字段语义与 Anthropic API 一致，详见 [docs/http-api.md](docs/http-api.md)。

### 会话（Conversations API）

```bash
# 创建会话
curl http://127.0.0.1:8443/v1/conversations \
  -H "Authorization: Bearer sk-bicycle-..." \
  -H "Content-Type: application/json" \
  -d '{"metadata": {"title": "调试会话"}}'

# 追加消息
curl http://127.0.0.1:8443/v1/conversations/<conversation_id>/items \
  -H "Authorization: Bearer sk-bicycle-..." \
  -H "Content-Type: application/json" \
  -d '{"role": "user", "content": [{"type": "input_text", "text": "继续上个话题"}]}'
```

在 `/v1/chat/completions` 中带上 `conversation_id`（或 `session_id`）即可复用历史。完整端点表见 [docs/http-api.md](docs/http-api.md)。

## 目录结构

```
bicycle/
├── apps/
│   ├── desktop/           # Tauri 桌面端（src-tauri + React 前端 src/）
│   └── android/           # Gradle 工程：Compose UI、前台服务、通知、权限、NSD
├── crates/
│   ├── protocol/          # protobuf、OpenAI/Anthropic wire 类型、TLS 与配对协议
│   ├── llm/               # 独立 LLM/agent core（lib）+ bicycle-llm（bin）
│   ├── kb/                # 独立知识库 core（分块、SQLite 向量/BM25 混合检索、带引用 RAG 编排）
│   ├── router/            # PC 端（bicycle-router）：领域服务 + HTTP 适配层
│   │   └── src/
│   │       ├── state.rs   # 共享 AppState（HTTP 组合根注入，提供各领域 Context）
│   │       ├── server.rs  # 组合根：装配各服务并启动监听
│   │       ├── control/   # 控制面领域：access/（配对、API Key）、agents/（Agent 档案）、models/（仓库、下载）、nodes/（发现、注册、worker_link、调度）
│   │       ├── inference/ # 推理领域：InferenceContext、放置与流式 pump（chat.rs）、embeddings.rs、SLM 路由、GBNF、tools.rs
│   │       ├── conversations/ # 会话领域：store.rs（SQLite）+ service.rs（ConversationContext、轮次编排）
│   │       ├── inference/kb.rs # 知识库模型宿主桥（KbHost → 路由 worker 调度/嵌入/生成）
│   │       └── api/       # 薄传输适配层：v1/、control/、public.rs + auth.rs / errors.rs / sse.rs
│   ├── worker-core/       # 手机端 Rust：同步、存储、状态机、队列、KV
│   ├── worker-llama/      # LlamaEngine：llama.cpp 的 Engine 实现
│   ├── worker-android/    # Android JNI 桥
│   └── llama-sys/         # llama.cpp / GGUF 原始 FFI 绑定
├── docs/                  # 架构、协议、API、Android App 等文档
├── examples/              # 配置与调用示例
└── third_party/llama.cpp   # 固定的 llama.cpp（未提交，见 docs/llama-cpp.md）
```

## 文档

| 文档 | 内容 |
|---|---|
| [ARCHITECTURE.md](ARCHITECTURE.md) | 当前系统架构总览、目录依赖、进程模型与通信协议 |
| [AGENTS.md](AGENTS.md) | 开发者与 AI Agent 协作规范、常用命令与踩坑点 |
| [docs/development.md](docs/development.md) | 开发环境搭建：Node 22 + pnpm、Rust、Tauri CLI、Android Studio |
| [docs/model-lifecycle.md](docs/model-lifecycle.md) | 模型仓库、同步与配额/LRU、运行隔离、切换与温控策略 |
| [docs/roadmap.md](docs/roadmap.md) | 硬件约束、容量估算、V1–V3 路线图与已决设计记录 |
| [docs/android-app.md](docs/android-app.md) | Android App 页面结构、状态流、依赖与目录 |
| [docs/http-api.md](docs/http-api.md) | HTTP API、三层鉴权、API key 设计、会话映射 |
| [docs/worker-protocol.md](docs/worker-protocol.md) | Worker ↔ Router gRPC 协议 |
| [docs/chat-sessions.md](docs/chat-sessions.md) | 会话与消息存储 |
| [docs/kb-assistant.md](docs/kb-assistant.md) | 私有知识库助手：入库、检索、带引用回答与工具路线 |
| [docs/llm-agent.md](docs/llm-agent.md) | 独立 LLM/agent core：crate 边界、小模型上下文工程、router 接入 |
| [docs/llama-cpp.md](docs/llama-cpp.md) | llama.cpp 集成与绑定范围 |

## 常见问题

- **手机连不上 / 设备不在线**：确认同一局域网、PC 防火墙放行 `8443/8444`（首次运行会弹授权），必要时关闭 AP 隔离/访客网络。mDNS 被屏蔽时可在手机端手动填写地址，或依赖 UDP 广播兜底。
- **`/v1` 返回 401**：已在控制台创建过 API key，请求需带 `Authorization: Bearer <key>`。即使删光 key 也不会回到开放模式（`api_keys.json` 的 `require_auth`）。
- **`/v1/models` 为空**：默认只列出在线设备已加载的模型（已下载到磁盘但未加载的模型不列出）。先在手机端加载模型，或用 `?all=true` 查看整个仓库。
- **修改端口后手机连不上**：重新配对或让手机端自动发现新地址；二维码里携带了地址与令牌。

## 许可

Rust 代码遵循 `MIT OR Apache-2.0`（见各 crate 的 `Cargo.toml`）。llama.cpp 及其子模块遵循其上游许可证。
