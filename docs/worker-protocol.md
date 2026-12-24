# Worker ↔ Router 协议与运行时设计

> 版本：v0.2（草案）
> 日期：2026-12-18
> 关联：[ARCHITECTURE.md](../ARCHITECTURE.md)（当前系统架构总览）
> 范围：PC Router ↔ Android Worker 的控制面与推理通道（V1 单 worker，为 V2 多 worker 预留）

---

## 0. 摘要

手机与 PC 之间只保持**一条长连接**：worker 主动拨号，router 作为 gRPC 服务端，双方通过一条双向流（`Connect`）多路复用所有逻辑请求，用 `request_id` 关联。

这一模型同时解决四件事：

1. 配对方向一致：二维码由 PC 出示，token 由 PC 签发，注册表在 PC。
2. 双向主动：router 可以下发“同步/加载/切换/生成/取消”，worker 可以上报“进度/状态/token”。
3. 重连简单：断线后重新握手一次，所有逻辑通道按 id 重新关联。
4. 大文件不挤占控制通道：模型文件走独立的 HTTPS Range 下载，进度通过会话上报。

本文档是协议与两端运行时的设计基线。附录 A 是修订后的 `worker.proto`，落地时替换现有文件。协议已随实现发布：`PROTOCOL_VERSION` 在新增嵌入请求（`EmbedRequest`，协议 v1 的对端会静默忽略该帧）时升为 2；此后字段只增不改，语义破坏才继续升版本。

---

## 1. 现状与缺口

### 1.1 已有实现（另一 agent 完成的部分）

| 模块 | 内容 | 处置 |
|---|---|---|
| `crates/protocol/src/manifest.rs` | manifest 校验、id/sha256 规则 | 保留 |
| `crates/protocol/src/pairing.rs` | 二维码载荷、指纹格式 | 保留字段，语义调整为 pairing secret |
| `crates/protocol/src/state.rs` | `DiskState` / `RuntimeState` / `SyncPhase` / `SwitchPhase` / `BusyPolicy` / `Backend` | 保留，补齐会话状态 |
| `crates/protocol/src/config.rs` | `LoadConfig` / `SamplingParams` 及校验 | 保留 |
| `crates/protocol/src/error.rs` | 结构化错误码 | 扩展（见 §8） |
| `crates/protocol/src/index.rs` | 仓库索引 | 保留 |
| `crates/router/src/http.rs` | 文件服务（Range）+ OpenAI 兼容占位 | 文件服务保留；推理接口接入会话 |
| `crates/router/src/pairing.rs` | router 身份、token、Hello 校验 | 拆分为配对密钥 + 设备 token |
| `crates/router/src/registry.rs` | `devices.json` 设备注册表 | 保留，token 按设备 |
| `crates/router/src/repo.rs` | 模型仓库 | 保留 |
| `crates/router/src/scheduler.rs` | worker 池、会话亲和、健康度 | 保留，`WorkerInfo` 由 `DeviceStatus` 填充 |
| `crates/worker-core/src/store.rs` | 手机模型存储、配额、LRU | 保留 |
| `crates/worker-core/src/lifecycle.rs` | 加载生命周期状态机 | 保留，由 Runner 使用 |

### 1.2 主要缺口

- **方向矛盾**：`worker.proto` 把手机定义为服务端，而配对流程要求手机连 PC。
- **分词器错位**：`GenReq.prompt_tokens` 假设 PC 分词，但 tokenizer 在手机的 GGUF 里。
- **缺少会话语义**：没有请求 id、序号、心跳、错误帧、取消、背压和超时。
- **两端运行时缺失**：`worker-core` 没有网络与推理调度；`router` 的 `/v1/chat/completions` 仍是 503 占位。

---

## 2. 目标与非目标

### 目标

| # | 目标 |
|---|---|
| P1 | 一条连接承载同步、生命周期、推理、状态四类请求 |
| P2 | 断线可重连，已配对设备无需重新扫码 |
| P3 | 流式输出端到端可取消，超时可检测 |
| P4 | 协议按多 worker 设计，V2 只改调度不改协议 |
| P5 | 桌面端可无 Android 跑通全链路（MockEngine） |
| P6 | 认证、指纹、nonce、哈希校验闭环 |

### 非目标（V1）

- 多 slot、KV 迁移、流水线并行、跨设备前缀共享；
- mTLS / 硬件密钥（V2）；
- iOS worker；
- 手机直连互联网下载模型。

---

## 3. 关键决策

| ID | 决策 | 理由 |
|---|---|---|
| W1 | **worker 主动拨号，router 是服务端** | 二维码/Token/注册表都在 PC；手机处于 NAT 与休眠下不适合监听入站 |
| W2 | **单条双向流 `Connect` 多路复用所有请求** | router 需要主动下发，worker 需要主动上报；重连只需一次握手 |
| W3 | tonic gRPC over HTTP/2 + rustls TLS；UI 侧继续 axum + SSE | 二进制流式、强类型、与现有 axum 共存 |
| W4 | **router 生成 `request_id`**（UUID v4 字符串），所有帧携带 | 幂等、取消、去重、日志关联 |
| W5 | **分词与聊天模板在 worker** | tokenizer 在 GGUF 内；router 不引入 tokenizer 依赖 |
| W6 | **router 持久化会话历史（SQLite），worker 只持有临时 KV** | 手机随时可能被杀；KV 只是缓存 |
| W7 | **模型文件走独立 HTTPS Range 下载** | 断点续传复用现有文件服务，不把 GB 级数据塞进控制流 |
| W8 | **二维码携带短期 pairing secret，首次 Hello 换取 per-device token** | 长期 token 不暴露在二维码里；可单设备吊销 |
| W9 | **逻辑错误不关闭会话**（Error 帧）；只有版本/认证/协议违例才断开 | 一次推理失败不应让设备掉线 |
| W10 | HTTP/2 流控 + 有界 channel；消费端停滞则取消 | 防止 token 堆积导致 OOM |
| W11 | worker 每 10s 心跳，router 30s 无帧判定离线 | 快速失败、快速重派 |
| W12 | 状态机以 `protocol::state` 与 `worker-core::lifecycle` 为唯一事实来源 | 两端一致，已有测试 |
| W13 | V1 单 slot、FIFO 队列、队列上限 4 | 12GB 手机只常驻一个模型 |
| W14 | 同一 worker 的 load/unload/switch 串行；切换期间新请求返回 `model_switching` | 避免状态机竞态 |
| W15 | `Engine` trait 隔离 llama.cpp / JNI / AIDL | 桌面 MockEngine 可测 |
| W16 | 字段只增不改；删除用 `reserved`；语义破坏才升 `PROTOCOL_VERSION` | 前后兼容 |
| W17 | V1 只由 router 广播 `_bicycle-router._tcp`，手机浏览 | 连接方向反转后，手机无需被连接 |
| W18 | router 端 SQLite（历史/会话），worker 端 `state.json`（已有） | 各存各的 |
| W19 | device token：PC 用 DPAPI，手机用 Keystore（V1 可明文 + TODO） | 与现有代码保持一致 |
| W20 | 每个请求带 tracing span（request_id/session_id/device_id） | 可观测性 |

---

## 4. 连接模型

### 4.1 方向

```
┌──────────── PC Router ────────────┐          ┌──────── Android Worker ────────┐
│  tonic server :8443 (TLS)         │◄─────────│  tonic client                   │
│  ConnectionManager               │  worker   │  Session task                   │
│  File server (HTTPS Range)       │  dials    │  Runner actor                   │
└──────────────────────────────────┘          └────────────────────────────────┘
```

配对：手机扫描 PC 二维码 → 得到 `host/port/pairing_secret/fingerprint` → 建立 TLS（校验证书指纹）→ 打开 `Connect` → 发送 `Hello{pairing_secret}` → 收到 `HelloAck{issued_device_token}` 并保存。

### 4.2 为什么是单会话多路复用

若拆成独立 RPC，router 无法向 worker 主动下发（切换模型、停止生成），除非 worker 长轮询。单条 bidi 流把两个方向统一成 `RouterMessage` / `WorkerMessage` 两类帧，用 `request_id` 关联，天然支持并发请求和断线重连。

### 4.3 传输栈

| 层 | 选择 |
|---|---|
| 传输 | HTTP/2（单 TCP 连接，多路复用） |
| RPC | gRPC（tonic / prost） |
| 安全 | TLS 1.3，自签证书，指纹 pinning |
| 保活 | 应用层心跳（§5.3），HTTP/2 keepalive 作为兜底 |
| UI | axum + SSE（OpenAI 兼容流） |

### 4.4 生命周期与重连

```
DISCOVERED_UNPAIRED ──扫码──> PAIRED ──连接+Hello──> ONLINE
       ▲                                    │  断线/心跳超时
       │                                    ▼
       └──────────── 移除设备 ──────── OFFLINE ──退避重连(1s..30s)──┐
                                                 ▲                 │
                                                 └─────────────────┘
```

- mDNS 地址变化或网络切换立即重试，忽略退避。
- 重连成功后 router 用 `device_id` 恢复会话记录（历史在 SQLite，KV 已失效）。
- 重连期间未完成的请求一律标记失败（不自动重放生成请求，见 §7）。

---

## 5. 会话协议

### 5.1 帧结构

两类帧都是 `request_id + seq + oneof body`：

| 字段 | 含义 |
|---|---|
| `request_id` | 关联一次逻辑请求；会话级帧（Hello/心跳/状态）为空 |
| `seq` | 同一请求内从 1 递增，用于排序与日志；不用于重传 |
| `body` | 见附录 A |

约定：

- 每个 `RouterMessage` 请求最多产生一个终态：`...Finished` 或 `RequestError`；
- worker 对终态后到达的重复请求（相同 `request_id`）直接忽略；
- 未知字段/未知 oneof 分支必须忽略（proto3 默认行为）。

### 5.2 握手

```
worker                                    router
  │ ── Hello{device_id, client_name, ver,  │
  │          nonce, caps,                  │
  │          pairing_secret | device_token}│
  │                                        │ 校验版本、token、nonce 重放缓存
  │ ◄── HelloAck{router_id, ver,           │
  │          server_nonce, heartbeat_secs, │
  │          issued_device_token?}         │
  │                                        │
  │ ── DeviceStatus{...} ────────────────► │ 注册到 ConnectionManager / Scheduler
```

规则：

- 版本不匹配 → `HelloAck` 后立即关闭（或返回 `ERROR_CODE_PROTOCOL` 帧再关）；
- token 错误 → 关闭；连续 5 次失败同一 `device_id` 进入 60s 冷却；
- 首次配对成功后 `pairing_secret` 立即失效并轮换；
- `client_nonce` 必须唯一：router 按设备缓存最近 nonce（10 分钟），重复即拒绝。

### 5.3 心跳与状态

- worker 每 `heartbeat_secs`（默认 10s）发送 `Heartbeat`；
- router 30s 未收到任何帧 → 判定离线，取消该连接上的所有请求；
- router 可发 `Ping` 测 RTT（用于调度权重）；
- worker 在状态变化时推送 `DeviceStatus`（模型加载/卸载/切换、安装列表、电量/温度/内存/磁盘越过阈值），普通遥测最快 1 条/3 秒，生命周期与健康阈值变化立即推送；内容未变化不重复发送，重连后重新发送一次全量快照；`GetStatusRequest` 可随时拉取。

### 5.4 关闭语义

| 原因 | 行为 |
|---|---|
| 正常退出 | worker 发完终态后关闭；router `offline` |
| 网络断开 | router 30s 内判定 `offline`，进行中的请求失败 |
| 认证失败 | 立即关闭，记录审计 |
| 协议违例（如不支持的消息） | 发 `RequestError{protocol}`，重复违例则关闭 |
| 版本不匹配 | 关闭并提示升级 |

---

## 6. 逻辑请求

### 6.1 状态查询

`GetStatusRequest` → `DeviceStatus`。字段直接映射到 `scheduler::WorkerInfo`：

| DeviceStatus | WorkerInfo |
|---|---|
| `installed_models` | `installed_models` |
| `active_model` | `active_model` |
| `queue_depth` | `queue_depth` |
| `battery_percent` / `temp_c` | 同名 |
| `tokens_per_sec` | 同名 |
| `backend` | 同名 |

### 6.2 模型同步（router → worker）

```
router                                    worker
  │ ── SyncRequest{ModelInfo, url, token} ►│
  │                                        │ 检查磁盘/配额 → LRU 淘汰 → .part 续传
  │ ◄── SyncProgress{downloading, x/y} ────│   (HTTPS Range, 独立连接)
  │ ◄── SyncProgress{verifying} ───────────│   sha256 校验
  │ ◄── SyncProgress{done} ────────────────│
  │                                        │
  │ ◄── DeviceStatus{installed_models} ────│
```

规则：

- worker 通过 `download_url`（router 文件服务）下载，`download_token` 即设备 token；
- `SyncProgress.url` 上报本次下载实际使用的地址（router 或镜像），手机端据此显示同步 URL；
- 断点：`<root>/<id>/.part` + 已收字节数；重启后按 offset 续传；
- 校验失败：删除 `.part` 与文件，重下一次，再失败报 `sync_failed`；
- 配额不足且无可淘汰模型 → `RequestError{out_of_memory}`（或新增 `disk_full`）；
- 淘汰列表随 `SyncProgress.evicted_models` 上报；
- 手机可以主动 `RepoListRequest` 获取 router 仓库清单（`RepoModels`：大小、量化、PC 是否已下载、手机是否已安装、PC 下载状态、manifest 来源 `sources`）；
- 手机可以主动 `ModelWanted{model_id}` 请求同步，router 决定是否下发 `SyncRequest`（后台任务处理，不阻塞会话读循环）：
  - 同一 `(device_id, model_id)` 的并发/重复 `ModelWanted` 会合并（只保留一个在途拉取）；
  - PC 已有文件（大小与 manifest 一致）：立即下发 `SyncRequest`；
  - PC 没有文件：先启动 PC 端下载，按可达源延迟探测排序选择源，完成后自动下发（等待上限 1 小时，每 2 秒推送一次带 `pc_received_bytes` 的 `RepoModels` 供手机显示 PC 进度）；
  - 同一台手机的多路 PC 下载完成后按设备串行下发 `SyncRequest`（手机一次只跑一个同步）；router 主动推送同样走 `SyncRequest` 单槽位；
  - `SyncRequest` 的 `download_url` 优先取本机到该手机路由可达网卡地址（通常为 Wi-Fi IP），其次才是 `advertise_host`；`port 8443` 为 HTTP 文件服务（非 TLS）；
  - 同一手机已有模型在同步时再次收到 `SyncRequest`，手机回推 `SyncProgress{phase: failed}` 说明原因（同时上报本地 `ProgressSink`），无 model store 时同样回推 `failed`；
  - PC 下载失败/超时、下发 `SyncRequest` 失败或完成结果（含错误）通过 `RepoModels.error` 回推给手机；传输进度与终态 `SyncProgress` 也会同时回调本地 `ProgressSink`；
  - 手机断线/会话结束时会取消并短暂等待在途 `run_sync` 落盘收尾（避免孤儿子任务继续写 `.part`）；手机重连/重启打开 `ModelStore` 时把残留的 `Syncing` 记录重置为 `Failed` 并按磁盘真实 `.part` 字节刷新 `partial_bytes`，`SyncProgress` 同一 `.part` 同时只允许一个写任务，`run_sync` 校验最终文件大小与 `.verified` 标记不符时重下；
  - `SyncProgress` 全部阶段（含 `done`/`failed`）同时发送给会话 `WorkerMessage` 与本地 `ProgressSink`。

### 6.3 加载 / 卸载 / 切换

`LoadRequest`、`UnloadRequest`、`SwitchRequest` 串行执行（W14）。

切换状态机（复用 `SwitchPhase`）：

```
DRAINING ──► UNLOADING ──► LOADING ──► WARMUP ──► READY
    │            │             │           │
    └────────────┴─────────────┴───────────┴──► FAILED（回滚旧模型）
```

规则：

- `on_busy`：`drain`（默认，等进行中的请求完成，上限 300s 后强制取消）、`cancel`、`queue`；
- 切换期间新生成请求返回 `model_switching`；
- 目标模型未安装：`auto_sync=true` 先同步，否则 `model_not_present`；
- 加载失败：回滚旧模型；回滚也失败则 `unloaded` 并上报错误；
- 切换成功：旧会话 KV 全部标记 stale，下次请求重新 prefill；
- 进程被杀后重启：读 `state.json`，active 模型标记为未加载，等待 router 重新下发；
- 每次 `Load` / `Switch` 成功后，手机把该模型记为默认模型（`state.json` 的 `active_model`，同时受 LRU 保护不被淘汰），并在下次 `Hello.caps.default_model` 上报给 router；router 存入设备注册表并展示在 PC 控制台。App 内显式设置的默认模型优先于 `state.json`。
- 每次连接/重连握手（`Hello.caps.default_sampling`）设备主动上报默认采样参数（`temperature/top_p/top_k/repeat_penalty/max_tokens/seed`，`seed=0` 表示随机）。router 按连接保存这些默认值，在 `/control/overview` 的 `workers[].default_sampling` 中暴露给 PC 控制台；控制台会话（`/control/sessions/{id}/messages`）派发时，对未显式填写的采样字段按最终选中的目标设备上报值补齐（设备未上报时回落到路由端配置默认值）。
### 6.4 生成

```
router                                      worker
  │ ── GenerateRequest{session_id,model,     │
  │       messages, sampling, grammar} ────► │
  │                                        │ 模板渲染 → 分词 → 前缀复用 → prefill
  │ ◄── GenEvent.started{prompt_tokens,     │
  │       kv_reused} ───────────────────────│
  │ ◄── GenEvent.token{seq, text} ──────────│ decode loop
  │ ◄── GenEvent.token{...} ────────────────│
  │ ◄── GenEvent.finished{...} ─────────────│
```

- 模板优先级：`chat_template_override` > manifest `chat_template` > GGUF 内置；
- 采样在 worker 完成（logits 不跨网）；
- `Token.text` 是增量文本（UTF-8 边界由 worker 保证）；
- `GenFinished` 带 `ttft_ms`、`decode_ms`、`prompt_tokens`、`completion_tokens`、`finish_reason`；
- 上下文溢出：worker 返回 `RequestError{context_overflow, prompt_tokens, n_ctx}`（message 里带数字），router 按策略截断最旧消息（保留 system）后重试，最多 2 次。

### 6.5 取消

`StopRequest{target_request_id}`：

| 目标 | 语义 |
|---|---|
| 生成 | 设置 abort 标志，llama.cpp abort callback 立即中断；终态 `finished{cancelled}` 或 `error{cancelled}` |
| 同步/加载/切换 | 在下一个安全点取消；切换取消视为失败并回滚 |
| 未知 id | 幂等空操作 |

router 在客户端断开 SSE 时自动发送 Stop。

### 6.6 删除 / 淘汰

- `DeleteModelRequest{model_id}`：worker 删除文件与记录，回 `DeviceStatus`；active 模型拒绝删除（`model_switching` 或 `internal`）。
- 淘汰只发生在同步前的配额检查，结果随 `SyncProgress.evicted_models` 上报。

---

## 7. 流控、超时、幂等与重试

### 7.1 流控

- gRPC 层：HTTP/2 窗口 + tonic 的 `send().await` 背压；
- worker 侧 token → 会话 writer 的有界 channel（1024）；
- channel 满且 5s 无法写出 → 取消生成并 `error{internal, "consumer stalled"}`，防止 decode 线程无限阻塞。

### 7.2 超时

| 阶段 | 默认 | 动作 |
|---|---|---|
| Hello | 5 s | 关闭 |
| 心跳 | 10 s / 30 s 判定 | 离线，请求失败 |
| 重连退避 | 1s → 30s 指数 | 网络变化立即重试 |
| 同步停滞 | 30 s 无字节 | 中止，可续传 |
| 加载 + 预热 | 120 s | 回滚 |
| TTFT | 60 s | 取消，重试一次 |
| token 间隔 | 30 s | 取消 |
| drain | 300 s | 强制取消 |
| Stop 生效 | 2 s 软 / 5 s 硬 | 强杀 `:llm` 进程 |

### 7.3 幂等与重试

| 请求 | 重试策略 |
|---|---|
| Generate | **最多一次**：断线后不自动重放，向客户端返回错误 |
| Sync / Load / Switch / Status / Delete | 安全重试；worker 按 `request_id` 去重（最近 256 个 / 10 分钟） |
| Stop | 幂等，可重复发送 |

---

## 8. 错误模型

`RequestError{code, message, retryable}` 是唯一逻辑错误载体。映射：

| ErrorCode | 场景 | OpenAI 等价 | 可重试 |
|---|---|---|---|
| `unauthorized` | token 错误 | 401 invalid_api_key | 否 |
| `model_not_present` | 模型未同步 | 404 model_not_found | 同步后 |
| `model_switching` | 切换中 | 503 | 是 |
| `out_of_memory` | 手机内存不足 | 503 | 是（换小模型/上下文） |
| `queue_full` | 队列满 | 429 | 是 |
| `cancelled` | 用户取消 | 客户端已断开 | 否 |
| `thermal_limit` | 过热 | 503 | 是 |
| `battery_low` | 电量低 | 503 | 是 |
| `context_overflow` | 超出 n_ctx | 400 context_length_exceeded | 截断后 |
| `sync_failed` | 下载/校验失败 | 503 | 是 |
| `protocol` | 不支持的消息/字段 | 400 | 否 |
| `internal` | 其它 | 500 | 视情况 |

`ERROR_CODE_*` 的数值在 proto 中固定，新增用新值；Rust `ErrorCode` 需同步。

---

## 9. 安全模型

| 层面 | V1 | V2 |
|---|---|---|
| 传输 | TLS 1.3，自签证书 | 同 |
| 主机认证 | 二维码携带证书指纹，worker pinning | 同 |
| 设备认证 | pairing secret → per-device token | mTLS（设备证书） |
| 重放 | client/server nonce + 每设备 nonce 缓存 | nonce + HMAC proof |
| 授权 | 设备 token（Hello 与文件下载共用） | 短期下载 token |
| 存储 | PC：DPAPI；手机：Keystore | 同 |
| 配对 | 只能人工扫码，secret 10 分钟有效、单次使用 | 同 |
| 吊销 | 注册表删除设备 / 轮换 secret | per-device 吊销 |

威胁与缓解：

| 威胁 | 缓解 |
|---|---|
| mDNS 伪造 | 只做发现；指纹不符不连接 |
| 二维码泄露 | secret 短期 + 一次性；换取长期 token 后作废 |
| token 泄露 | 按设备 token，可单独吊销 |
| 中间人 | 证书指纹 pinning |
| 恶意 worker 上传损坏模型 | sha256 双向校验 |

---

## 10. 数据与 KV 归属

| 数据 | 位置 | 生命周期 |
|---|---|---|
| 会话历史 / 消息 | router SQLite | 持久 |
| 当前会话 → 模型绑定 | router SQLite | 持久 |
| 设备状态快照 | router 内存 | 连接期 |
| 设备 token / 指纹 | router `devices.json` | 持久 |
| 模型文件 | PC 仓库（事实来源）+ 手机副本 | PC 持久；手机 LRU |
| KV cache | 手机内存 | 临时，卸载/切换即失效 |
| 模型磁盘状态 | 手机 `state.json`（已有 ModelStore） | 持久 |

### KV 复用策略（V1）

单 slot 只有一份 KV：

1. worker 用模板渲染并分词完整 prompt → `tokens`；
2. 与当前 KV 的 `(session_id, model_id, tokens)` 做最长公共前缀；
3. 模型不同或会话不同 → 重置，全量 prefill；
4. 前缀命中且 `lcp >= 32 tokens` → 保留 KV，只 prefill 增量；
5. 生成结束后把 `tokens + completion` 记为当前 KV 内容；
6. 多会话 KV 并存、前缀缓存、KV 迁移都是 V2。

---

## 11. Worker 运行时设计

### 11.1 任务结构

```
                    ┌──────────────────────────────┐
  gRPC session ───► │  Runner actor（单线程状态机）  │
  (tonic client)    │  lifecycle / queue / switch  │
        ▲           │  active model / KV 元数据     │
        │           └───────┬──────────────┬───────┘
        │ events            │ job          │ 命令
        │                   ▼              ▼
        │           ┌──────────────┐  ┌──────────────┐
        └───────────│ Engine 线程   │  │ Sync task     │
                    │ (blocking)    │  │ (HTTPS Range) │
                    └──────────────┘  └──────────────┘
```

- **Runner actor**：拥有全部状态，接收命令（Load/Unload/Switch/Generate/Stop/PeerLost），串行处理，杜绝竞态；
- **Engine 线程**：阻塞式 decode，通过 `Engine` trait 访问后端；abort 用 `Arc<AtomicBool>`；
- **Sync task**：独立的 tokio 任务，上报进度；
- **Watchdog**：每请求截止时间（§7.2），超时发 Stop，最坏强杀引擎进程；
- **模型常驻**：空闲不卸载模型，避免卸载后突然到达的任务返回 `model_not_present`；只有显式切换/卸载或进程退出才释放。意外卸载后，下一个任务会自动重新加载。

### 11.2 Engine 抽象

```rust
pub trait Engine: Send {
    fn load(&mut self, model: &LoadedModel, cfg: &LoadConfig) -> Result<(), EngineError>;
    fn unload(&mut self);
    /// 阻塞解码；每个 token 回调；abort 由 flag 中断。
    fn generate(&mut self, prompt: &[Token], params: &SamplingParams,
                abort: &AtomicBool, on_token: &mut dyn FnMut(Token) -> bool)
        -> Result<GenStats, EngineError>;
    fn memory(&self) -> MemoryInfo;
}
```

实现：

| 实现 | 用途 |
|---|---|
| `MockEngine` | 桌面测试，可注入延迟/错误/固定输出 |
| `LlamaEngine` | llama.cpp FFI（桌面/Android 同进程） |
| `RemoteEngine` | Android `:llm` 进程，通过 AIDL 转发（生产形态） |

`:llm` 进程与 App 进程隔离：崩溃/OOM 不杀 UI，卸载即杀进程。

### 11.3 模块划分

```
crates/worker-core/src/
├── lib.rs
├── session.rs     # gRPC 客户端循环、握手、心跳、帧分发
├── runner.rs      # Runner actor：队列、生命周期、切换、KV 元数据
├── engine.rs      # Engine trait、MockEngine、错误类型
├── sync.rs        # HTTPS Range 下载、sha256、续传
├── store.rs       # （已有）磁盘状态、配额、LRU
├── lifecycle.rs   # （已有）加载状态机
├── state.rs       # state.json 快照（active model、KV 元数据）
└── config.rs      # worker 端配置（路径、配额、线程数）
```

---

## 12. Router 运行时设计

### 12.1 任务结构

```
 axum HTTP (:8443)
   ├── /v1/models            → ConnectionManager(active_model) + ModelRepository
   ├── /v1/chat/completions  → SessionStore + Scheduler + ConnectionManager
   ├── /models/{id}/{file}   → ModelRepository（Range + device token）
   └── /control/*                → SSE 事件
                │
   ┌────────────▼──────────────┐      ┌─────────────────────────┐
   │ Scheduler (已有)           │─────►│ ConnectionManager        │
   │ route(session, model)      │      │ device_id → WorkerHandle │
   └───────────────────────────┘      │  tx: mpsc<RouterMessage> │
                                      │  status: DeviceStatus    │
   ┌───────────────────────────┐      │  pending: Map<req_id,…>  │
   │ SessionStore (SQLite)     │      └───────────┬─────────────┘
   │ sessions / messages       │                  │
   └───────────────────────────┘                  ▼
                                        tonic server：每设备一个
                                        Connect 流 + 读写任务
```

### 12.2 ConnectionManager

```rust
struct WorkerHandle {
    device_id: String,
    tx: mpsc::Sender<RouterMessage>,
    status: DeviceStatus,
    last_seen: Instant,
    pending: HashMap<RequestId, PendingRequest>, // 事件转发 / 取消
}

struct PendingRequest {
    tx: mpsc::Sender<WorkerMessage>, // 流式事件
    kind: RequestKind,              // Generate | Sync | Load | Switch | Status
}
```

读循环：收到 `WorkerMessage` → 按 `request_id` 投递到 pending；会话级帧（HelloAck 之后只可能是心跳/状态）更新 `status` 并喂给 Scheduler。

写循环：`mpsc<RouterMessage>` → gRPC stream；连接断开时清空 pending 并通知所有等待者。

### 12.3 OpenAI 兼容层

| 端点 | 行为 |
|---|---|
| `GET /v1/models` | 在线设备已加载的模型（来自 `DeviceStatus.active_model`）；`?all=true` 返回全仓库 |
| `POST /v1/chat/completions` | 会话 → 调度 → Generate → SSE 或聚合 JSON |
| `POST /v1/completions`（可选） | 同上，单 prompt |

映射：

| OpenAI 字段 | 内部 |
|---|---|
| `model` | `model_id`（不在仓库 → 404） |
| `messages` | 原样下发（worker 渲染模板） |
| `stream` | SSE 转发 token |
| `max_tokens`、`temperature`、`top_p`、`top_k`、`seed`、`stop` | `SamplingParams`（`stop` 由 router 侧截断） |
| `finish_reason` | `GenFinished.finish_reason` 映射 |

客户端断开 → drop SSE → 自动 Stop。

### 12.4 模块划分

```
crates/router/src/
├── main.rs
├── config.rs        # （已有）
├── http.rs          # （已有）axum 路由组装
├── http/
│   ├── openai.rs    # /v1/* 转发与 SSE
│   └── files.rs     # 模型文件服务（Range）
├── worker_link/
│   ├── mod.rs       # tonic server、Connect 接入
│   ├── connection.rs# WorkerHandle 读写循环、pending 表
│   └── frames.rs    # request_id 生成、帧构造
├── session.rs       # SQLite 会话历史
├── registry.rs      # （已有）
├── pairing.rs       # （已有，拆 pairing secret / device token）
├── repo.rs          # （已有）
└── scheduler.rs     # （已有）
```

---

## 13. 状态机汇总

| 状态机 | 位置 | 状态 |
|---|---|---|
| 设备注册 | `protocol::state` 扩展 / registry | unpaired → paired → connecting → online → offline → removed |
| 磁盘模型 | `protocol::state::DiskState` | not_present → syncing → present → evicted / failed |
| 运行时 | `protocol::state::RuntimeState` | unloaded → loading → ready → unloading |
| 加载生命周期 | `worker-core::lifecycle::Lifecycle` | 同上 + failed → reset |
| 同步阶段 | `protocol::state::SyncPhase` | downloading → verifying → done / failed |
| 切换阶段 | `protocol::state::SwitchPhase` | draining → unloading → loading → warmup → ready / failed |

不变式：

- `Ready` 的模型必须在磁盘上是 `Present`；
- 同一时刻只有一个 active 模型；
- 切换中不得 evict active 或目标模型；
- 会话请求只能路由到 `can_serve(model)` 且 `is_healthy()` 的 worker（已有 Scheduler 逻辑）。

---

## 14. 可观测性

指标（router 聚合，per device + global）：

- 会话：在线时长、重连次数、心跳 RTT；
- 推理：TTFT、prompt tok/s、decode tok/s、队列等待、并发、取消率；
- 同步：吞吐、续传次数、校验失败；
- 切换：各阶段耗时、失败率、回滚次数；
- 错误：按 `ErrorCode` 计数；
- 容量：手机可用内存/磁盘、温度、电量。

日志：`tracing` span 携带 `request_id`、`session_id`、`device_id`、`model_id`；协议帧只记录元数据（不记录 prompt 正文）。

---

## 15. 代码结构（目标）

```
Bicycle/
├── apps/
│   ├── desktop/           # 前端（后续）
│   └── android/           # 前台服务、AIDL、:llm 进程（后续）
├── crates/
│   ├── protocol/          # proto + 共享类型 + 状态机（已有）
│   ├── router/            # PC 控制面（已有，新增 worker_link、session）
│   ├── worker-core/       # 平台无关 worker 逻辑（已有，新增 session/runner/engine/sync）
│   └── llama-sys/         # llama.cpp FFI（后续）
├── docs/
│   ├── model-lifecycle.md # 模型管理与运行策略
│   ├── roadmap.md         # 路线图、容量估算与已决设计
│   └── worker-protocol.md # 本文档
├── ARCHITECTURE.md        # 当前系统架构总览
└── Cargo.toml
```

---

## 16. 测试与验收

### 单元测试

- 帧编解码（prost/serde）roundtrip、未知字段兼容；
- `request_id` 去重窗口；
- Range 下载器：续传、校验失败重下、配额淘汰；
- KV 最长公共前缀；
- 状态机非法迁移（已有测试）；
- 错误码映射。

### 集成测试（桌面，无 Android）

在 loopback 上起真实的 router（tonic server + axum）和一个 `MockEngine` worker：

1. 配对 → Hello → 状态注册；
2. 同步（本地文件服务）→ 校验 → 安装；
3. 加载 → 生成流式 → 取消；
4. 切换模型（成功、失败回滚）；
5. 断线重连，会话恢复、进行中请求失败；
6. 队列满（429）、上下文溢出截断重试；
7. 伪造 token / 错误指纹被拒绝。

### 验收标准

| # | 标准 |
|---|---|
| A1 | 扫码一次后重启/换 IP 自动重连 |
| A2 | 同步中断后续传，sha256 错误的模型被拒绝 |
| A3 | 生成流式可取消，Stop 后 2s 内停止吐 token |
| A4 | 客户端断开 SSE 后 worker 自动停止生成 |
| A5 | 切换失败回滚到旧模型，状态机不卡在中间态 |
| A6 | 断线 30s 内设备标记离线，请求得到明确错误 |
| A7 | 手机过热/低电量时新请求被拒绝并给出可解释错误 |
| A8 | 桌面 MockEngine 全链路测试通过 |

---

## 17. 落地增量

| 阶段 | 内容 | 产出 |
|---|---|---|
| P0 | 替换 proto（附录 A）、prost/tonic 代码生成、帧辅助类型 | `protocol` 可生成两端桩 |
| P1 | router `worker_link` + worker `session` + `MockEngine` | 握手/心跳/状态在 loopback 跑通 |
| P2 | 同步（文件服务 + Range + sha256） | 手机可安装模型 |
| P3 | 加载/卸载/切换 | 生命周期闭环 |
| P4 | 生成流 + OpenAI SSE + 取消 + 超时 | `/v1/chat/completions` 可用 |
| P5 | TLS + 配对密钥/设备 token + SQLite 历史 | 安全与持久化 |
| P6 | Android 集成（前台服务、AIDL、`:llm`、llama.cpp） | 真机可用 |

每个阶段都可独立验收；P1–P4 全部在桌面上完成。

---

## 18. 未决问题

| # | 问题 | 倾向 |
|---|---|---|
| O1 | SQLite 驱动 | 已定：`sqlx`（异步 + 连接池，不阻塞 Tokio 线程） |
| O2 | TLS 证书生成 | `rcgen` + rustls，首次运行生成 |
| O3 | 生成请求是否支持 `prompt_tokens` 直传（调试/基准） | 加可选字段，正常路径不传 |
| O4 | 多 worker 时 KV 亲和与负载均衡的权重 | V2 实测后再定 |
| O5 | 是否在 V1 就做 mTLS | 否，token + pinning 足够 |
| O6 | 前缀缓存是否用 llama.cpp 自带 slot 复用 | 先用本文的 LCP 方案，实测后再换 |
| O7 | Android `:llm` 的 AIDL 接口粒度 | 与 `Engine` trait 对齐（load/generate/stop/stats） |
| O8 | 是否支持 PC 无手机时的本地 llama.cpp 后端 | 架构上留 `Engine` 实现位，V2 再评估 |

---

## 附录 A：修订后的 `worker.proto`（会话模型）

> 落地时替换 `crates/protocol/proto/bicycle/v1/worker.proto`。

```proto
syntax = "proto3";

package bicycle.v1;

option java_package = "dev.bicycle.protocol.v1";
option java_multiple_files = true;

// ============================================================================
// Bicycle worker protocol: PC router <-> phone worker.
//
// Connection model: the WORKER dials the ROUTER and opens one long-lived
// bidirectional session (`Connect`). Every logical request is multiplexed over
// that session and correlated by `request_id`.
//
// Versioning: both ends exchange `protocol_version` in Hello. A mismatch is a
// fatal handshake error. Breaking changes bump PROTOCOL_VERSION.
// ============================================================================

service Router {
  rpc Connect(stream WorkerMessage) returns (stream RouterMessage);
}

// ---------------------------------------------------------------------------
// Envelope
// ---------------------------------------------------------------------------

message WorkerMessage {
  // Correlates with the RouterMessage that started the request.
  // Empty for session-level frames (hello, heartbeat, status).
  string request_id = 1;
  // Monotonic per request, starting at 1 (streamed events only).
  uint64 seq = 2;
  oneof body {
    Hello hello = 10;
    Heartbeat heartbeat = 11;
    DeviceStatus status = 12;
    ModelWanted model_wanted = 13;
    SyncProgress sync_progress = 14;
    ModelState model_state = 15;
    SwitchEvent switch_event = 16;
    GenEvent gen_event = 17;
    RequestError error = 18;
    RepoListRequest repo_list_request = 19;
    EmbedResponse embed_response = 20;
  }
}

message RouterMessage {
  string request_id = 1;
  oneof body {
    HelloAck hello_ack = 10;
    Ping ping = 11;
    SyncRequest sync = 12;
    LoadRequest load = 13;
    UnloadRequest unload = 14;
    SwitchRequest switch = 15;
    GenerateRequest generate = 16;
    StopRequest stop = 17;
    GetStatusRequest get_status = 18;
    DeleteModelRequest delete_model = 19;
    RepoModels repo_models = 20;
    EmbedRequest embed = 21;
  }
}

// ---------------------------------------------------------------------------
// Common
// ---------------------------------------------------------------------------

message Empty {}

enum Backend {
  BACKEND_UNSPECIFIED = 0;
  BACKEND_CPU = 1;
  BACKEND_VULKAN = 2;
  BACKEND_METAL = 3;
  BACKEND_QNN = 4;
  BACKEND_COREML = 5;
}

enum ErrorCode {
  ERROR_CODE_UNSPECIFIED = 0;
  ERROR_CODE_UNAUTHORIZED = 1;
  ERROR_CODE_MODEL_NOT_PRESENT = 2;
  ERROR_CODE_MODEL_SWITCHING = 3;
  ERROR_CODE_OUT_OF_MEMORY = 4;
  ERROR_CODE_QUEUE_FULL = 5;
  ERROR_CODE_CANCELLED = 6;
  ERROR_CODE_THERMAL_LIMIT = 7;
  ERROR_CODE_BATTERY_LOW = 8;
  ERROR_CODE_INTERNAL = 9;
  ERROR_CODE_CONTEXT_OVERFLOW = 10;
  ERROR_CODE_PROTOCOL = 11;
  ERROR_CODE_SYNC_FAILED = 12;
}

message RequestError {
  // request_id comes from the envelope.
  ErrorCode code = 1;
  string message = 2;
  bool retryable = 3;
}

message Capabilities {
  repeated string installed_models = 1;
  uint64 ram_free_bytes = 2;
  uint64 disk_free_bytes = 3;
  Backend backend = 4;
  uint32 max_context = 5;
  string llama_cpp_build = 6;
  // 设备身份：App 启动时自动采集，不需要用户填写。
  string platform = 7;      // android | ios | windows | linux | macos
  string os_version = 8;    // 例如 "Android 14 (SDK 34)"
  string device_model = 9;  // 例如 "Pixel 8"
  string manufacturer = 10; // 例如 "Google"
  string app_version = 11;  // 例如 "0.1.0 (1)"
  string cpu_abi = 12;      // 例如 "arm64-v8a"
  // 手机默认模型：最近一次加载的模型，持久化在 state.json；当前可能未加载。
  string default_model = 13;
  // Whether the engine can serve `EmbedRequest` (llama.cpp embedding path).
  // Reported in Hello so the router can reject embedding requests for
  // workers that cannot serve them; the router fails embedding requests
  // before dispatch.
  bool supports_embeddings = 14;
  // Device-reported default sampling parameters, sent proactively in Hello
  // on every (re)connect so the router and console can use them for unset fields.
  SamplingParams default_sampling = 15;
}

// ---------------------------------------------------------------------------
// Handshake / liveness
// ---------------------------------------------------------------------------

message Hello {
  string device_id = 1;
  string client_name = 2;
  uint32 protocol_version = 3;
  bytes client_nonce = 4;
  // Exactly one of the two is set:
  string pairing_secret = 5; // first contact, from the QR code
  string device_token = 6;   // every later contact
  Capabilities caps = 7;
  // True when the endpoint was chosen from LAN discovery (mDNS/UDP), not from
  // the QR code or a pasted pairing link. The router may require its console
  // to confirm such a first-time pairing.
  bool discovered = 8;
  // True when the worker asks to pair without a pairing secret: the router's
  // console confirms the device instead (discovery pairing only).
  bool pair_request = 9;
}

message HelloAck {
  string router_id = 1;
  string router_name = 2;
  uint32 protocol_version = 3;
  bytes server_nonce = 4;
  uint32 heartbeat_secs = 5;
  // Present only on first contact: store this token for reconnects.
  string issued_device_token = 6;
}

message Heartbeat {
  string device_id = 1;
  uint64 sent_unix_ms = 2;
}

message Ping {
  uint64 sent_unix_ms = 1;
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

enum RuntimeState {
  RUNTIME_STATE_UNSPECIFIED = 0;
  RUNTIME_STATE_UNLOADED = 1;
  RUNTIME_STATE_LOADING = 2;
  RUNTIME_STATE_READY = 3;
  RUNTIME_STATE_UNLOADING = 4;
  RUNTIME_STATE_FAILED = 5;
}

message DeviceStatus {
  string device_id = 1;
  string active_model = 2;
  repeated string installed_models = 3;
  uint64 disk_free_bytes = 4;
  uint64 ram_free_bytes = 5;
  float temp_c = 6;
  uint32 battery_percent = 7;
  uint32 queue_depth = 8;
  float tokens_per_sec = 9;
  Backend backend = 10;
  RuntimeState runtime_state = 11;
  uint32 n_ctx = 12;
}

message GetStatusRequest {}

// ---------------------------------------------------------------------------
// Model sync (router repository -> phone)
// ---------------------------------------------------------------------------

message ModelInfo {
  string id = 1;
  string display_name = 2;
  string file = 3;
  uint64 size_bytes = 4;
  string sha256 = 5;
  string quant = 6;
  uint32 n_ctx_max = 7;
  uint64 min_ram_mb = 8;
  uint64 min_free_disk_mb = 9;
}

message SyncRequest {
  ModelInfo model = 1;
  bool wifi_only = 2;
  bool charging_only = 3;
  // Router file server URL for the model file.
  string download_url = 4;
  // Bearer token for the download (the device token).
  string download_token = 5;
  // Extra HTTP(S) URLs serving the same file, tried in order when the router
  // URL fails (external mirrors). The token is never sent to them.
  repeated string mirror_urls = 6;
}

// Phone-initiated: ask the router to push a model.
message ModelWanted {
  string model_id = 1;
}

// Phone-initiated: ask for the router's model repository listing.
message RepoListRequest {}

// One download source of a repository model (manifest `sources`).
message ModelSource {
  string kind = 1;     // lan | hf | local
  string url = 2;
  uint32 priority = 3; // lower is tried first
}

// One entry of the router's model repository, as shown in the phone app.
message RepoModel {
  string id = 1;
  string display_name = 2;
  string quant = 3;
  uint64 size_bytes = 4;
  uint32 n_ctx_max = 5;
  uint32 n_ctx_default = 6;
  bool downloaded = 7;       // the complete GGUF is in the PC repository
  bool installed = 8;        // already present on this phone
  string download_state = 9; // PC downloader: queued|downloading|verifying|done|failed|cancelled
  string download_error = 10;
  repeated ModelSource sources = 11; // sorted by priority
  string file = 12;
  string sha256 = 13;
  uint64 pc_received_bytes = 14;
}

// Router reply to RepoListRequest (and a refresh after ModelWanted).
message RepoModels {
  repeated RepoModel models = 1;
  string error = 2;
}

enum SyncPhase {
  SYNC_PHASE_UNSPECIFIED = 0;
  SYNC_PHASE_DOWNLOADING = 1;
  SYNC_PHASE_VERIFYING = 2;
  SYNC_PHASE_DONE = 3;
  SYNC_PHASE_FAILED = 4;
}

message SyncProgress {
  string model_id = 1;
  uint64 received_bytes = 2;
  uint64 total_bytes = 3;
  SyncPhase phase = 4;
  string error = 5;
  repeated string evicted_models = 6;
  // URL the bytes come from (router file server or a mirror).
  string url = 7;
}

message DeleteModelRequest {
  string model_id = 1;
}

// ---------------------------------------------------------------------------
// Model lifecycle / switching
// ---------------------------------------------------------------------------

enum KvType {
  KV_TYPE_UNSPECIFIED = 0;
  KV_TYPE_F16 = 1;
  KV_TYPE_Q8_0 = 2;
  KV_TYPE_Q4_0 = 3;
}

message LoadOptions {
  uint32 n_ctx = 1;
  uint32 n_threads = 2; // 0 = auto
  uint32 n_gpu_layers = 3;
  KvType kv_type = 4;
  bool use_mmap = 5;
  bool use_mlock = 6;
}

message LoadRequest {
  string model_id = 1;
  LoadOptions options = 2;
}

message UnloadRequest {}

message ModelState {
  string model_id = 1;
  RuntimeState state = 2;
  string error = 3;
}

enum BusyPolicy {
  BUSY_POLICY_UNSPECIFIED = 0;
  BUSY_POLICY_DRAIN = 1;
  BUSY_POLICY_CANCEL = 2;
  BUSY_POLICY_QUEUE = 3;
}

enum SwitchPhase {
  SWITCH_PHASE_UNSPECIFIED = 0;
  SWITCH_PHASE_DRAINING = 1;
  SWITCH_PHASE_UNLOADING = 2;
  SWITCH_PHASE_LOADING = 3;
  SWITCH_PHASE_WARMUP = 4;
  SWITCH_PHASE_READY = 5;
  SWITCH_PHASE_FAILED = 6;
}

message SwitchRequest {
  string model_id = 1;
  BusyPolicy on_busy = 2;
  bool auto_sync = 3;
  // Context size for the new model; 0 keeps the current one (or the
  // engine default when nothing is loaded).
  uint32 n_ctx = 4;
}

message SwitchEvent {
  string model_id = 1;
  SwitchPhase phase = 2;
  string error = 3;
}

// ---------------------------------------------------------------------------
// Inference
// ---------------------------------------------------------------------------

message SamplingParams {
  float temperature = 1;
  float top_p = 2;
  uint32 top_k = 3;
  float repeat_penalty = 4;
  uint64 seed = 5; // 0 = random
  uint32 max_tokens = 6;
}

message ChatMessage {
  string role = 1;
  string content = 2;
}

message GenerateRequest {
  string session_id = 1;
  string model_id = 2;
  repeated ChatMessage messages = 3;
  SamplingParams sampling = 4;
  string grammar_gbnf = 5;
  string chat_template_override = 6;
}

message GenStarted {
  string model_id = 1;
  uint32 prompt_tokens = 2;
  bool kv_reused = 3;
}

message Token {
  uint32 token_id = 1;
  // Incremental UTF-8 text.
  string text = 2;
}

enum FinishReason {
  FINISH_REASON_UNSPECIFIED = 0;
  FINISH_REASON_STOP = 1;
  FINISH_REASON_LENGTH = 2;
  FINISH_REASON_CANCELLED = 3;
  FINISH_REASON_ERROR = 4;
}

message GenFinished {
  uint32 prompt_tokens = 1;
  uint32 completion_tokens = 2;
  double ttft_ms = 3;
  double decode_ms = 4;
  FinishReason finish_reason = 5;
}

message GenEvent {
  oneof event {
    GenStarted started = 1;
    Token token = 2;
    GenFinished finished = 3;
    RequestError error = 4;
  }
}

// ---------------------------------------------------------------------------
// Embeddings
//
// Sent over the same request/response correlation as generate: the router
// sends one EmbedRequest and the worker answers with one EmbedResponse (or an
// error frame). Engines without an embedding backend reject the request.
// ---------------------------------------------------------------------------

message EmbedRequest {
  string model_id = 1;
  // Raw texts; no chat template is applied.
  repeated string inputs = 2;
}

message Embedding {
  uint32 index = 1;
  repeated float vector = 2;
}

message EmbedResponse {
  repeated Embedding embeddings = 1;
  uint32 prompt_tokens = 2;
}

message StopRequest {
  string target_request_id = 1;
}
```

---

## 附录 B：会话历史（SQLite）草案

```sql
CREATE TABLE sessions (
    id          TEXT PRIMARY KEY,              -- UUID
    model_id    TEXT NOT NULL,
    title       TEXT,
    created_at  INTEGER NOT NULL,              -- unix ms
    updated_at  INTEGER NOT NULL
);

CREATE TABLE messages (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    role        TEXT NOT NULL,                 -- system | user | assistant | tool
    content     TEXT NOT NULL,
    token_count INTEGER,
    created_at  INTEGER NOT NULL
);

CREATE INDEX messages_by_session ON messages(session_id, id);

CREATE TABLE devices (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    last_addr   TEXT,
    last_seen   INTEGER
);
-- devices.json 仍是配对信息（token/指纹）的事实来源；此表只存运行期状态。
```

---

## 附录 C：术语

| 术语 | 含义 |
|---|---|
| Router | PC 端控制面进程 |
| Worker | 手机端运行进程 |
| Session（会话连接） | worker ↔ router 之间的一条 gRPC 双向流 |
| Session（聊天会话） | 一段对话历史，`session_id` 标识 |
| Logical request | 会话内一次带 `request_id` 的请求 |
| prefill / decode | 处理 prompt / 逐 token 生成 |
| KV cache | 注意力键值缓存 |
| slot | llama.cpp 的一个并发序列 |
| stale KV | 模型切换或会话变更后不可复用的 KV |
