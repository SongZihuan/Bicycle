# Bicycle 架构设计文档

> 版本：v0.1（草案）
> 日期：2026-12-18
> 技术栈：Rust + Tauri + llama.cpp
> 范围：PC 路由端 + Android 手机运行端（V1 单机，V2 多机）

---

## 1. 概述

Bicycle 的目标是：**把手机变成大模型推理节点，由 PC 统一管理和调度，为 PC 上的应用提供 OpenAI 兼容的推理服务。**

- **PC 端**：Tauri 应用，负责模型仓库、设备发现、调度、会话管理、UI。PC 可以不装显卡。
- **手机端**：Android 应用（Rust 核心 + llama.cpp），负责下载/存储模型、加载运行、后台常驻。
- **V1**：只接一台手机，打通全链路。
- **V2**：多台手机组成 worker 池，PC 做调度。
- **V3**：NPU 后端与高级推理能力。

---

## 2. 目标与非目标

### 目标

| # | 目标 | 版本 |
|---|---|---|
| G1 | 手机跑 GGUF 模型，PC 通过统一接口调用 | V1 |
| G2 | 模型只在 PC 下载一次，手机从局域网同步 | V1 |
| G3 | 模型可切换（设备级与会话级） | V1 |
| G4 | 手机后台常驻运行，锁屏不中断 | V1 |
| G5 | 扫码配对 + mDNS 自动发现/注册/重连 | V1 |
| G6 | 多手机数据并行，PC 调度 | V2 |
| G7 | 大模型按层流水线拆分（手机 + PC） | V2.2 |
| G8 | NPU（QNN / CoreML）后端 | V3 |

### 非目标

- 跨手机张量并行（网络带宽不可行，见 §11.4）。
- 手机直连互联网下载模型（统一走 PC）。
- V1 支持 iOS（Android 跑通后再做）。
- 云端推理（这是一个局域网内自托管系统）。

---

## 3. 硬件约束与关键判断

| 事实 | 影响 |
|---|---|
| PC 可能没有显卡 | PC 只做控制面；需要算力时，外包给手机 |
| 手机 12GB 内存，其中约 4–5GB 被系统占用 | 单机权重预算约 5.5GB（保守） |
| "内存扩展 8GB" 是 UFS 上的 swap | **不能当推理内存**，只适合冷模型/冷权重 |
| 手机 Wi-Fi 带宽 5–80MB/s | 数据并行可行；流水线勉强；张量并行不可行 |
| 手机随时被杀后台、过热降频 | 必须把手机当"不可靠节点"设计 |
| Android 后台限制严格（Doze、厂商杀进程） | 必须前台服务 + WakeLock + 白名单引导 |

**核心判断**：

1. 分布式推理默认**数据并行**（每台跑完整副本），只有模型单机放不下时才做**流水线并行**。
2. NPU 不是第一优先级，V1/V2 用 CPU + GPU（Vulkan），V3 再评估 NPU。
3. PC 无显卡时，最优解是"所有 transformer 层都在手机上"，PC 只做调度与存储。

---

## 4. 总体架构

```
┌────────────────────────── PC 路由端 (Tauri, Rust) ──────────────────────────┐
│  Tauri UI (WebView)                                                          │
│                                                                              │
│  Router Core (axum + tonic)                                                  │
│  ├─ Device Registry     设备能力/状态/指纹                                     │
│  ├─ Discovery            mDNS 浏览 + 注册                                      │
│  ├─ Session Manager      会话 → 设备 → KV 归属                                 │
│  ├─ Model Repository     清单索引、PC 下载器                                    │
│  ├─ File Server          局域网分发（HTTP Range + TLS）                         │
│  ├─ Scheduler            V1 单机队列；V2 多机路由                              │
│  └─ Observability        指标、日志、事件推送                                    │
└──────────────────────────────────┬───────────────────────────────────────────┘
                                   │ TLS + WebSocket/gRPC（局域网）
┌──────────────────────────────────▼───────────────────────────────────────────┐
│                              Android 手机端                                  │
│  App 进程 (UI 极简)                                                           │
│  └─ Foreground Service（通知栏常驻、WakeLock、MulticastLock）                  │
│      ├─ Discovery Client   找 PC、自动注册                                     │
│      ├─ Sync Manager       从 PC 拉模型（断点续传 + sha256）                    │
│      ├─ Model Store        filesDir/models + 配额 + LRU                        │
│      └─ Runner (Rust)      状态机、队列、KV 管理、切换                           │
│           │ Binder/AIDL                                                       │
│           ▼                                                                  │
│      :llm 进程                                                               │
│      └─ llama.cpp (.so, JNI)  CPU / Vulkan                                    │
└──────────────────────────────────────────────────────────────────────────────┘
```

设计原则：

1. **控制面与数据面分离**：PC 管调度，手机管计算。
2. **协议先行**：V1 的协议和数据结构按多设备设计，V2 只加调度器，不改协议。
3. **不可靠节点**：任何手机操作都可能失败，PC 端必须有超时、重试、重派。
4. **进程隔离**：推理放在独立进程，崩溃/OOM 不影响 UI 和下载服务。

---

## 5. 角色与职责

### 5.1 PC 路由端

| 模块 | 职责 |
|---|---|
| Device Registry | 记录已配对设备：id、名称、指纹、token、最后地址、能力 |
| Discovery | mDNS 浏览手机与 PC 自身广播；把发现的设备与注册表匹配 |
| Model Repository | 维护 `index.json`，从互联网下载模型，校验哈希 |
| File Server | 对手机提供带 Range 的模型文件下载 |
| Session Manager | 维护 `session_id → (device_id, kv_ref, model_id)`；会话历史持久化在 PC 端 SQLite |
| Scheduler | V1：单设备队列；V2：按模型/负载/电量/温度路由 |
| API | 对外提供 OpenAI 兼容 `/v1/*`（models、chat/completions、conversations）；API key 管理与路由分层见 `docs/http-api.md` |
| UI | 仓库管理、手机管理、模型切换、聊天、状态面板 |

PC 端默认同时作为本机 worker 参与推理（`[local_worker]`，无手机时也能全链路）；关闭后只做 I/O、调度、存储。

### 5.2 手机运行端

| 模块 | 职责 |
|---|---|
| Foreground Service | 保活、通知、锁、生命周期 |
| Discovery Client | 发现 PC，已完成配对则自动连接注册 |
| Sync Manager | 从 PC 同步模型，续传、校验、进度上报 |
| Model Store | 磁盘配额、LRU、状态持久化（`state.json`） |
| Runner | 模型状态机、切换、请求队列、KV 生命周期 |
| :llm 进程 | llama.cpp 加载、prefill、decode、采样 |

---

## 6. 模型管理

### 6.1 三段式流转

```
① 互联网 ──> PC 仓库        下载 / 校验 / 索引（每个模型只做一次）
② PC   ──> 手机           局域网同步（Range 续传 + sha256）
③ 手机 ──> 运行           加载 / 切换 / 卸载
```

好处：

- 同一模型多台手机共享一次外网下载；
- 手机端不处理 HF/ModelScope 的认证、镜像、重定向；
- 可离线重同步；
- 双重哈希校验。

### 6.2 PC 仓库布局

```
%USERPROFILE%/.bicycle/
├── config.toml
├── devices.json            # 已配对设备（token 加密）
├── pairing.json            # 本机路由身份与证书
└── repo/
    ├── catalog.json         # 模型目录（含 catalog_version，版本不一致时由内置目录刷新）
    └── models/
        └── qwen2.5-7b-instruct-q4_k_m/
            ├── manifest.json
            └── qwen2.5-7b-instruct-q4_k_m.gguf
```

### 6.3 模型清单 manifest

```json
{
  "id": "qwen2.5-7b-instruct-q4_k_m",
  "display_name": "Qwen2.5 7B Instruct (Q4_K_M)",
  "model_type": "chat",
  "family": "qwen2.5",
  "params_b": 7.6,
  "quant": "Q4_K_M",
  "file": "qwen2.5-7b-instruct-q4_k_m.gguf",
  "size_bytes": 4683072000,
  "sha256": "9f2c...",
  "n_ctx_max": 32768,
  "n_ctx_default": 8192,
  "chat_template": "chatml",
  "mmproj": null,
  "min_ram_mb": 6144,
  "min_free_disk_mb": 5500,
  "llama_cpp_min_build": "b4000",
  "sources": [
    { "kind": "lan", "url": "http://pc.local:8443/models/qwen2.5-7b-q4_k_m.gguf", "priority": 0 },
    { "kind": "hf",  "url": "https://huggingface.co/...", "priority": 1 },
    { "kind": "hf",  "url": "https://modelscope.cn/...", "priority": 2 }
  ],
  "license": "apache-2.0"
}
```

字段约束：

- `model_type` 区分模型用途：`chat`（对话/文本生成，缺省默认）或 `embedding`（文本嵌入模型）。`ModelRepository::list_by_type` 按类型查询；聊天会话与 `"auto"` 回退只选 `chat` 模型，知识库创建 collection 时要求 `embedding_model` 必须是 `embedding` 模型，`/v1/models` 支持 `?model_type=` 过滤并返回该字段；Android 端优先读 `model_type`，缺失时才回退到名称启发式判断；
- `sha256` 必填，否则拒绝入库；
- `min_ram_mb` 用于手机端"能不能跑"的预判；
- `llama_cpp_min_build` 约束 GGUF 兼容性；
- `sources` 按 priority 回退。

### 6.4 PC 端下载器

| 功能 | 方案 |
|---|---|
| 多源回退 | 本地 → 局域网 → HF → ModelScope |
| 断点续传 | `.part` 文件 + HTTP Range |
| 校验 | 下载完成后 sha256 比对，通过后原子 rename |
| 并发 | 同时最多 2 个任务 |
| 进度 | Tauri event 推送 UI |
| 取消/删除 | 删除前检查手机引用关系 |
| 配额 | 默认 200GB，可配 |

### 6.5 手机端同步

状态机：

```
NOT_PRESENT ──sync──> SYNCING ──verify──> PRESENT ──load──> READY(active)
                         │                    │              │
                         └── FAILED           └── EVICTED ◄──unload
```

规则：

| 点 | 方案 |
|---|---|
| 来源 | 只从 PC 同步（局域网） |
| 路径 | `/sdcard/Bicycle/models/<id>/`（公共目录，卸载不删除；API 30+ 需“所有文件访问”，26-29 需存储权限，未授权时退回 `getExternalFilesDir()/models`） |
| 续传 | `.part` + offset + Range |
| 校验 | sha256 不匹配删除重下一次 |
| 空间 | 先检查 `disk_free >= size + 预留`，不足则提示/LRU 淘汰 |
| 条件 | 仅 Wi-Fi、可要求充电（可配） |
| 保活 | 同步期间前台服务（`dataSync` 类型） |
| 并发 | 一次一个模型 |
| 进度 | 通过同一连接推送 PC UI |

触发方式：PC 推送、手机拉取、切换时按需（`auto_sync`）。

### 6.6 存储管理

| 层级 | 策略 |
|---|---|
| PC 仓库 | 唯一事实来源；大配额，手动删除为主，删除前检查手机引用（V1 不做反向引用） |
| 手机磁盘 | 软配额：默认 20GB，可配置；有效值 = min(配置值, 可用空间 − 10GB 预留)。按"最久未用且非 active"淘汰 |
| `.part` 残片 | 启动时清理 7 天以上 |
| 同步中 | 禁止淘汰 |

---

## 7. 模型运行

### 7.1 进程结构

```
App 进程 (UI + 服务)              :llm 进程
  ├─ 前台服务                       └─ llama.cpp .so
  ├─ Sync Manager                       ├─ mmap 权重
  └─ Runner ──Binder/AIDL──→            └─ KV cache
```

选择独立进程的理由：

- native crash / OOM 不杀 UI；
- 卸载 = 杀进程，内存彻底归还；
- 可单独调整优先级。

### 7.2 加载配置

```rust
struct LoadConfig {
    n_ctx: u32,        // 默认 8192
    n_threads: u32,    // 大核数 - 1
    n_gpu_layers: u32, // Vulkan 下尽量多
    kv_type: KvType,   // Q8_0 省内存
    use_mmap: true,
    use_mlock: false,
}
```

- 必须 mmap 权重；不要 mlock。
- 加载后做 warmup，避免首请求超时。
- 12GB 手机同一时间只常驻一个模型。

### 7.3 推理执行

- V1 单 slot，请求排队；V2 可开 `n_seq_max` 多 slot。
- 流式 token 回调 → Rust → WebSocket → PC。
- 采样在手机端完成（logits 不跨网）。
- 取消：`StopGeneration` 设置 abort flag，llama.cpp 的 abort callback 中断 decode。
- 看门狗：生成卡死时强制终止并上报。

### 7.4 模型切换

两级：

| 级别 | 含义 | 版本 |
|---|---|---|
| 设备级 | 手机当前加载哪个模型 | V1 |
| 会话级 | 某个对话使用哪个模型 | V1 |
| 设备级（多机） | 请求切到另一台手机 | V2 |

设备级切换流程：

```
SwitchModel(target):
  1. target 未同步？auto_sync 则先同步，否则返回 NOT_PRESENT
  2. 处理进行中的请求：drain（默认）| cancel | queue
  3. 卸载当前模型（llama_free + 杀 :llm 进程）
  4. 启动 :llm，加载 target
  5. warmup
  6. 设 active，持久化 state.json，上报 ModelStateChanged
  失败：回滚加载旧模型，失败则停在 UNLOADED 并上报错误
```

边界情况：

- 切到当前模型 → no-op；
- 切换中收到请求 → 返回 `MODEL_SWITCHING`；
- 加载失败 → 回滚或明确报错，不能卡在中间态；
- 同步中只允许切到 `PRESENT` 的模型；
- 切换后旧 KV 失效，相关会话标记 `stale`，下次请求重新 prefill；
- 进程被杀 → 启动时读 `state.json`，标记 stale 并按需重载。

会话级切换：每个 `session_id` 记录 `model_id`；切换后用完整历史重新 prefill，UI 提示"可能较慢"。

### 7.5 后台运行（Android）

| 问题 | 方案 |
|---|---|
| 前台服务类型（Android 14+） | 下载 `dataSync`；推理 `specialUse`（manifest 声明用途） |
| 通知 | 常驻通知：模型名、tok/s、温度、电量；按钮：停止/卸载 |
| CPU 不休眠 | `PARTIAL_WAKE_LOCK`，仅推理期间持有 |
| Doze | 前台服务规避大部分；建议申请电池优化白名单 |
| 厂商杀后台 | 引导用户手动加白名单（小米/华为/OPPO/vivo），App 内给步骤 |
| 锁屏降频 | 实测；必要时提示插电 |
| 空闲 | 模型常驻，不因空闲自动卸载（卸载后才来的任务会触发自动重载） |
| 开机/重连恢复 | 重连 PC 后按 state.json 恢复，不自动开机运行 |

### 7.6 资源与温控

| 信号 | 动作 |
|---|---|
| 温度 > 45°C（Thermal API） | 降线程 / 暂停新请求 |
| 电量 < 20% | 停止接新任务，完成当前 |
| 内存不足（onTrimMemory） | 未生成时卸载模型、清 KV |
| 屏幕关闭 | WakeLock 继续跑，监控降频 |

---

## 8. 发现、配对与自动注册

三个概念分开：

| 概念 | 作用 | 手段 | 需要信任 |
|---|---|---|---|
| 发现 | 局域网里有谁、地址是什么 | mDNS | 否（只是线索） |
| 配对 | 一次性建立信任 | 二维码 | 人工确认 |
| 注册/重连 | 已配对设备自动上线 | TLS + Hello(token) | 复用配对 |

**原则：mDNS 只负责发现，永不负责信任。**

### 8.1 服务记录

手机：

```
_bicycle-worker._tcp.local.
  SRV: 0 0 7443 pixel-8.local.
  TXT: id=... name=Pixel 8 plat=android ver=1 fp=sha256:...
```

PC：

```
_bicycle-router._tcp.local.
  SRV: 0 0 8443 desktop.local.
  TXT: id=... name=Dev-PC ver=1 fp=sha256:...
```

两端互相广播、互相浏览：手机需要找 PC 同步模型，PC 需要找手机下发请求。

### 8.2 生命周期

```
① 首次：扫码配对 { ip, port, token, cert_fingerprint } → 保存 pairing.json
② 以后：mDNS 发现 → 指纹匹配 → TLS → Hello(token) → registered
③ 断线：指数退避重连（1s…30s），网络变化立即重扫
④ 换 IP：mDNS 提供新地址，自动重连，无需重新扫码
```

### 8.3 注册表状态机

```
DISCOVERED_UNPAIRED ──扫码──> PAIRED
PAIRED ──发现──> CONNECTING ──Hello OK──> ONLINE
CONNECTING ──失败──> OFFLINE（退避）
ONLINE ──心跳超时──> OFFLINE
ONLINE ──用户移除──> REMOVED
```

`devices.json` 字段：`id, name, fingerprint, token(加密), last_addr, last_seen`。

### 8.4 平台细节

**Android**
- 使用系统 `NsdManager`（Kotlin 薄桥接，Rust 经 JNI 调用）；
- 组播由系统服务托管，**无需自行持有 `MulticastLock`**；
- 两端通过 `Discovery` trait 抽象：PC 端为 Rust `mdns-sd` 实现，Android 为 NsdManager 实现；
- 新系统需声明 nearby 设备相关权限。

**Windows**
- `mdns-sd` crate 可用；
- 首次运行会弹防火墙授权（UDP 5353），需引导；
- 多网卡去重：按 device_id，优先默认路由网卡；
- IPv4 优先，IPv6 兜底。

**网络限制**：AP 隔离/访客网络/企业组播过滤会让 mDNS 失效 → 回退 `last_addr` 或二维码。二维码永远是兜底。

### 8.5 可选：UDP 广播兜底

mDNS 不稳时，向 `255.255.255.255:37020` 周期 ANNOUNCE，PC 回 OFFER。约 20 行代码，与 mDNS 共用注册表。

---

## 9. 通信协议

传输：gRPC over HTTP/2（二进制、流式），UI 侧用 WebSocket/SSE。

```protobuf
syntax = "proto3";
package bicycle.v1;

service Worker {
  rpc Hello(HelloReq) returns (HelloResp);

  // 模型同步
  rpc ListModels(Empty) returns (ModelList);
  rpc SyncModel(SyncReq) returns (stream SyncProgress);
  rpc DeleteModel(ModelId) returns (Empty);

  // 运行与切换
  rpc LoadModel(LoadReq) returns (stream ModelState);
  rpc UnloadModel(Empty) returns (Empty);
  rpc SwitchModel(SwitchReq) returns (stream SwitchEvent);
  rpc GetStatus(Empty) returns (DeviceStatus);

  // 推理
  rpc Generate(GenReq) returns (stream GenEvent);
  rpc Stop(StopReq) returns (Empty);
}

message HelloReq {
  string device_id = 1;
  string token = 2;
  uint32 protocol_version = 3;
  string client_name = 4;
  bytes nonce = 5;
  Capabilities caps = 6;
}

message Capabilities {
  repeated string models = 1;      // 已安装
  uint64 ram_free = 2;
  uint64 disk_free = 3;
  string backend = 4;              // cpu | vulkan
}

message SyncProgress {
  string model_id = 1;
  uint64 received = 2;
  uint64 total = 3;
  string phase = 4;                // downloading | verifying | done | failed
  string error = 5;
}

message SwitchEvent {
  string model_id = 1;
  string phase = 2;                // draining | unloading | loading | warmup | ready | failed
  string error = 3;
}

message GenReq {
  string session_id = 1;
  string model_id = 2;
  repeated int32 tokens = 3;
  SamplingParams sampling = 4;
  string grammar = 5;              // GBNF，可空
}

message DeviceStatus {
  string active_model = 1;
  repeated string installed = 2;
  uint64 disk_free = 3;
  uint64 ram_free = 4;
  float  temp_c = 5;
  uint32 battery = 6;
  uint32 queue_depth = 7;
  float  tokens_per_sec = 8;
}
```

握手校验 `protocol_version`，不匹配则拒绝并提示升级。

---

## 10. 安全模型

| 层面 | 措施 |
|---|---|
| 传输 | worker gRPC 链路：TLS，自签 CA，证书指纹固定（pinning）；HTTP API 面为局域网明文（已决，不启用 TLS） |
| 设备身份 | 每设备一对密钥/证书，指纹写入注册表 |
| 鉴权 | 配对时生成 Bearer token，Hello 时校验 |
| 重放 | nonce 挑战应答 |
| 模型完整性 | sha256 双重校验（PC 入库、手机落盘） |
| 发现欺骗 | mDNS 仅作线索，指纹不符不自动连接 |
| 存储 | token 用 DPAPI（Windows）/ Keystore（Android）加密 |
| 配对 | 只能人工扫码，禁止自动配对 |

---

## 11. 调度与并行

### 11.1 V1：单机

- 单设备 FIFO 队列；
- 会话亲和（V1 只有一台，天然成立）；
- 指标：TTFT、tok/s、队列深度。

### 11.2 V2.1：数据并行（默认）

每台手机跑完整模型副本，PC 按以下顺序路由：

1. 模型匹配（有该模型）；
2. 会话亲和（同会话粘原设备，复用 KV）；
3. 估算完成时间（队列深度 × 设备算力系数）；
4. 健康度（电量、温度、在线）；
5. 前缀缓存命中优先。

效果：并发线性增长，单请求延迟不变。

### 11.3 V2.2：流水线并行（仅模型放不下时）

- 按层切分，KV 留在各设备；
- 每 token 只传隐藏状态（7B 约 8KB/token）；
- prefill 传整批隐藏状态（数 MB）；
- 优先验证 llama.cpp 原生 RPC 后端（`rpc-server` + `--rpc` + `-ts`），把 `rpc-server` 交叉编译到 Android；
- 必须做 micro-batch 流水线填充，否则 decode 延迟是 N 段 RTT 之和；
- 只在 5GHz Wi-Fi / 有线启用，UI 明示延迟代价。

延迟示意（3 段、RTT 5ms）：每 token 多约 20–30ms，生成速度下降 20–40%。

### 11.4 不采用：跨手机张量并行

每层都要 all-reduce，Wi-Fi 带宽与延迟完全不够，实测会慢几十倍。明确排除。

---

## 12. NPU 策略

| 阶段 | 后端 | 理由 |
|---|---|---|
| V1/V2 | CPU + Vulkan/Metal | llama.cpp 支持成熟、跨机型通用 |
| V3 | QNN/Hexagon、CoreML/ANE | 省电降温，但算子覆盖有限、需模型转换 |

设计上后端可插拔：`Backend::Cpu | Vulkan | Metal | Qnn | CoreMl`，由 PC 按机型下发。混合执行常见做法：matmul 在 GPU/NPU，采样与 KV 管理在 CPU。

---

## 13. 可观测性与容错

指标（PC 端聚合）：

- 首 token 延迟（TTFT）
- 生成速度（tok/s）
- prompt 处理速度（tok/s）
- 队列深度、并发数
- 内存峰值、温度、电量
- 同步/切换耗时与失败率
- 前缀缓存命中率（V2）

容错：

- 心跳超时 → 标记离线 → 请求重派；
- 生成中断 → 返回部分结果 + 错误；
- 切换失败 → 回滚；
- 同步损坏 → 重下一次后报错；
- 所有错误带结构化错误码，UI 可解释。

---

## 14. 容量估算

单台 12GB 手机的内存预算：

```
物理 12GB − 系统 3.5GB − 运行时 0.7GB − KV(8K) 0.8GB − 计算缓冲 1.2GB ≈ 5.5GB 权重
```

Q4_K_M 大小参考（约 4.5 bit/参数）：

| 模型 | Q4_K_M | 单机 12GB | 3 台流水线 |
|---|---|---|---|
| 3B | 1.9 GB | ✅ | ✅ |
| 7B | 4.3 GB | ✅ | ✅ |
| 8B | 4.9 GB | ✅ | ✅ |
| 13B | 7.9 GB | ⚠️ 极限 | ✅ |
| 14B | 8.6 GB | ❌ | ✅ 稳 |
| 30B | 17.5 GB | ❌ | ⚠️ 勉强（4K ctx） |
| 32B | 19 GB | ❌ | ❌（需 PC 参与） |

结论：单机甜点是 7B/8B Q4；3 台流水线可到 14B 稳、30B 勉强。

---

## 15. 版本路线图

### V1：单机全链路

**做**

- Android 手机端（先 CPU，V1 内补 Vulkan）
- 二维码配对、mDNS 发现、自动注册/重连
- PC 仓库：互联网下载、索引、Range 文件服务
- 手机同步：续传、校验、配额
- 前台服务、通知、WakeLock
- 单 slot 流式生成、取消
- 模型切换（设备级 + 会话级，drain）
- 模型常驻：空闲不卸载，意外卸载后任务到达时自动重载
- PC Tauri UI：仓库、设备、切换、聊天

**不做**：多手机、流水线并行、NPU、iOS、前缀缓存、KV 迁移、多 slot。

**完成标准**

1. 扫码一次后，重启/换 IP 能自动重连。
2. PC 下载模型一次，手机从 PC 同步；中断后可续传。
3. sha256 错误的模型被拒绝。
4. 冷启动 → 下载 → 加载 → 请求 → 流式输出，全程无需命令行。
5. 锁屏后生成继续，通知栏可见 tok/s。
6. PC UI 一键切换模型，显示卸载/加载/预热阶段。
7. 切换失败可回滚。
8. mDNS 被禁的网络下可用缓存地址或手动地址连接。
9. 伪造 mDNS 记录（指纹不符）不会被自动注册。

### V2：多机

- V2.1 数据并行：worker 池、会话亲和、前缀缓存、失败重派
- V2.2 流水线并行：RPC 后端验证、层切分、micro-batch
- 多 slot 并发

### V3

- NPU 后端（QNN / CoreML）
- Speculative decoding、多模态（mmproj）、embedding worker
- 分页 KV、KV 迁移

---

## 16. 代码结构

```
bicycle/
├── crates/
│   ├── protocol/          # protobuf、共享类型、版本号
│   ├── router/            # PC 控制面：仓库、文件服务、发现、调度
│   ├── worker-core/       # 手机端 Rust：同步、存储、状态机、队列、KV
│   ├── worker-llama/      # LlamaEngine：llama.cpp 的 Engine 实现
│   ├── worker-android/    # Android JNI 桥（前台服务调用）
│   ├── llama-sys/         # llama.cpp / GGUF 原始 FFI 绑定
│   ├── llama-server-sys/  # llama-server 入口的 C shim 绑定（HTTP 服务）
│   └── ui/                # Tauri 桌面端（src-tauri + React）
├── android/               # Gradle 工程：前台服务、通知、权限、NSD
├── third_party/llama.cpp  # 固定 v1.2.0（未提交，见 docs/llama-cpp.md）
├── docs/
│   ├── architecture.md    # 本文档
│   ├── worker-protocol.md # Worker ↔ Router 协议
│   └── llama-cpp.md       # llama.cpp 集成与绑定范围
└── Cargo.toml
```

---

## 17. 风险与未决问题

| # | 风险 | 缓解 |
|---|---|---|
| R1 | Android 后台被杀 | 前台服务 + 白名单引导 + 独立进程 |
| R2 | Vulkan 驱动在不同机型差异大 | 机型能力表 + 自动回退 CPU |
| R3 | Wi-Fi 抖动导致流水线全挂 | 只在 5GHz/有线启用，快速回退数据并行 |
| R4 | GGUF 与 llama.cpp 版本不兼容 | manifest 约束最低 build |
| R5 | 模型文件损坏 | 双重 sha256 |
| R6 | 手机过热降频 | 温控策略 + UI 提示 |
| R7 | mDNS 被网络策略屏蔽 | 缓存地址、二维码兜底、UDP 广播 |

已决设计（2026-12-18）：

| # | 问题 | 决定 |
|---|---|---|
| D1 | Android mDNS 实现 | 系统 `NsdManager`（Kotlin 桥接）；PC 用 Rust `mdns-sd` |
| D2 | 推理前台服务类型 | `specialUse`；下载用 `dataSync` |
| D3 | V1 推理后端顺序 | 先 CPU 跑通，再上 Vulkan |
| D4 | 手机模型磁盘配额 | 默认 20GB，按设备可配置；有效值 = min(配置值, 可用空间 − 10GB 预留)（当前设备 128GB 可用） |
| D5 | PC 仓库反向引用（文件在手机） | V1 不做，PC 为唯一事实来源 |
| D6 | 会话历史存储 | PC 端 SQLite；手机只保留临时 KV |
| D7 | PC 本地推理 | 默认启用本机 worker（`[local_worker]`），与手机共用同一套 gRPC/runner/LlamaEngine |

默认运行参数：

| 项 | 默认值 |
|---|---|
| 上下文长度 | 8192（自动模式下按可用内存与模型推导上限） |
| KV cache 类型 | Q8_0（自动模式下内存不足时降为 Q4_0） |
| 采样 | temp 0.7 / top_p 0.95 / top_k 40 / repeat 1.1 |
| 聊天模板 | 优先 GGUF 自带，manifest 字段仅作覆盖 |
| 开发/验收模型 | 3B 快速迭代 / 7B 最终验收 |

---

## 附录 A：PC 端配置示例

```toml
# ~/.bicycle/config.toml
[router]
bind = "0.0.0.0"
port = 8443
mdns = true
udp_discovery = true

[repo]
path = "D:/models"
max_size_gb = 200

[[repo.sources]]
kind = "local"
path = "D:/models"

[[repo.sources]]
kind = "huggingface"
token = "hf_xxx"

[[repo.sources]]
kind = "modelscope"
enabled = true

[worker]
default_ctx = 8192
switch_busy_policy = "drain"

[local_worker]
enabled = true
device_id = "pc-local"
n_gpu_layers = -1
quota_gb = 200
```

---

## 附录 B：术语表

| 术语 | 含义 |
|---|---|
| 数据并行 | 每台设备跑完整模型副本，请求分发 |
| 流水线并行 | 模型按层切分到多台设备，接力推理 |
| 张量并行 | 单层内部切分，需频繁 all-reduce（不采用） |
| prefill | 处理输入 prompt，建立 KV cache |
| decode | 逐 token 生成 |
| KV cache | 注意力键值缓存，决定上下文内存 |
| mmap | 把模型文件映射进内存，避免整份拷贝 |
| slot | llama.cpp 的一个并发序列 |
| active model | 手机当前加载在内存里的模型 |
