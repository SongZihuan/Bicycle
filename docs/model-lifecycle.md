# 模型生命周期与运行策略

> 范围：模型仓库管理、三段式流转、手机端同步与配额/LRU、`:llm` 进程运行、模型切换边界、Android 后台保活与温控策略、可观测性与容错原则。
> 全局架构与通信协议见 [ARCHITECTURE.md](../ARCHITECTURE.md)，硬件估算与 V2/V3 演进见 [roadmap.md](roadmap.md)。

---

## 1. 三段式流转

```
① 互联网 / 镜像 ──> PC 仓库      下载 / 校验 / 索引（每个模型只做一次）
② PC 仓库       ──> 手机存储     局域网 HTTP Range 断点续传 + SHA-256
③ 手机存储       ──> :llm 运行    mmap 加载 / 切换 / 卸载
```

好处：

- 同一模型多台手机共享一次外网下载；
- 手机端不处理 Hugging Face / ModelScope 的认证、镜像与重定向；
- 支持离线重同步；
- PC 入库与手机落盘双重 SHA-256 校验。

---

## 2. PC 仓库与下载器

### 2.1 仓库布局

```
~/.bicycle/                  # 可用 BICYCLE_HOME 覆盖
├── config.toml
├── devices.json             # 已配对设备与令牌
├── pairing.json             # 本机路由身份与配对令牌
├── api_keys.json            # API Key 与 require_auth 状态
├── sessions.db              # SQLite 会话与消息历史（WAL）
├── kb.db                    # SQLite 知识库集合/文档/块与向量（WAL）
└── repo/
    ├── catalog.json         # 模型目录（含 catalog_version，版本不一致时由内置目录刷新）
    └── models/
        └── <model-id>/
            ├── manifest.json
            └── <model-id>.gguf
```

### 2.2 模型清单 `manifest.json`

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
- `sources` 按 `priority` 升序回退。

### 2.3 PC 端下载器

| 功能 | 方案 |
|---|---|
| 多源回退 | 本地 → 局域网 → Hugging Face → 国内镜像（ModelScope 等），按 `priority` 尝试 |
| 断点续传 | `.part` 文件 + HTTP Range（本地源使用 seek） |
| 校验 | 流式写入同时计算 SHA-256，校验通过后原子 rename |
| 并发 | 最多同时 2 个下载任务，其余排队 |
| 进度与持久化 | 状态快照写入 `<repo>/downloads.json`，并通过事件推送桌面控制台 |
| 删除与配额 | 默认仓库配额 200GB，可配置；PC 为唯一事实来源 |

---

## 3. 手机端同步与存储

### 3.1 同步状态机

```
NOT_PRESENT ──sync──> SYNCING ──verify──> PRESENT ──load──> READY (active)
                         │                    │              │
                         └── FAILED           └── EVICTED ◄──unload
```

### 3.2 同步规则

| 项 | 方案 |
|---|---|
| 来源 | 优先从 PC `:8443` 的 `/models/*` 拉取（局域网明文 HTTP Range）；失败时按 `mirror_urls` 回退外部镜像（不转发设备 Token） |
| 存储路径 | `/sdcard/Bicycle/models/<id>/`（公共目录，卸载不丢失）；API 30+ 需“所有文件访问”，API 26–29 需存储权限，未授权时回退应用外部目录 |
| 续传与校验 | `.part` + offset + HTTP Range；SHA-256 不匹配则删除并重下一次 |
| 空间检查 | 先检查 `disk_free >= size + 预留`，不足时提示或触发 LRU 淘汰 |
| 网络/供电条件 | 支持仅 Wi-Fi、仅充电（可配） |
| 保活与并发 | 同步期间使用前台服务（`dataSync`）；同一时间只执行一个同步任务（由 `SyncTasks` 队列持久化调度） |
| 进度上报 | 通过 Worker ↔ Router 的 gRPC 双向长流实时上报 `SyncProgress` |

### 3.3 配额与 LRU 淘汰

| 层级 | 策略 |
|---|---|
| PC 仓库 | 唯一事实来源；大配额，手动删除为主（不做反向引用计数，见 [roadmap.md](roadmap.md) D5） |
| 手机磁盘 | 软配额默认 20GB（可配）；**有效值 = `min(配置值, 可用空间 − 10GB 预留)`**（见 [roadmap.md](roadmap.md) D4）。按“最久未用且非 active”淘汰 |
| `.part` 残片 | 启动时清理 7 天以上的残留文件；暂停同步时保留以支持续传 |
| 同步中 | 禁止淘汰 |

---

## 4. 模型运行与进程隔离

### 4.1 进程模型

```
App 主进程 (UI + WorkerService)      :llm 独立进程
  ├─ 前台服务                          └─ LlmService (AIDL)
  ├─ Sync Manager                          └─ llama.cpp (.so, JNI)
  └─ Runner ── AIDL/Binder ──>                 ├─ mmap 权重
                                               └─ KV cache
```

隔离收益：

- native 崩溃或 OOM 不杀死 UI 与网络会话；
- 卸载模型时可直接终止 `:llm` 进程，将内存彻底归还系统；
- 主进程与推理进程可独立管理优先级与恢复策略。

### 4.2 加载配置与执行

```rust
struct LoadConfig {
    n_ctx: u32,        // 默认 8192（自动模式下按可用内存与模型推导上限）
    n_threads: u32,    // 默认大核数 - 1（可在 App 调优页配置）
    n_gpu_layers: i32, // Vulkan / Metal 下按配置卸载（自动模式 -1）
    kv_type: KvType,   // 默认 Q8_0（自动模式下内存不足时降为 Q4_0，head 维度不兼容时回退 F16）
    use_mmap: true,
    use_mlock: false,
}
```

- 权重必须 `mmap`，禁用 `mlock`；
- 加载后执行 warmup，避免首请求超时；
- 12GB 手机同一时间只常驻一个模型，空闲不自动卸载（若 `:llm` 意外重启或被杀，新任务到达时按需重载）；
- 单 slot、FIFO 队列（上限 4），采样与聊天模板在 Worker 侧完成（logits 不跨网）；
- 生成的 token 经 `ILlmCallback.onToken` 传回主进程，再通过 **gRPC 双向流**推送给 PC Router；
- 取消：Router 下发 `StopRequest`，通过 `llama_set_abort_callback` 与原子标志中断 decode；看门狗检测卡死并强制终止上报。

---

## 5. 模型切换

支持两级切换：

- **设备级**：切换某台 Worker 当前常驻的模型；
- **会话级**：切换某个对话使用的模型（历史留在 PC SQLite，切换后用完整历史重新 prefill）。

设备级切换流程：

```
SwitchModel(target):
  1. target 未同步？auto_sync 则先同步，否则返回 MODEL_NOT_PRESENT
  2. 处理进行中的请求：drain（默认）| cancel | queue
  3. 卸载当前模型（llama_free + 释放 :llm 进程资源）
  4. 加载 target 并执行 warmup
  5. 设 active，持久化 state.json，上报 ModelState / SwitchEvent
  失败：回滚重新加载旧模型；若回滚也失败，停在 UNLOADED 并上报结构化错误
```

边界情况：

- 切到当前已加载模型 → no-op；
- 切换中收到推理请求 → 返回 `MODEL_SWITCHING`；
- 同步中仅允许切到 `PRESENT` 的模型；
- 切换后旧 KV 失效，相关会话下次请求重新 prefill；
- 进程被杀重启后读取 `state.json` 恢复状态并按需重载。

---

## 6. Android 后台运行、资源与温控

### 6.1 后台保活

| 问题 | 方案 |
|---|---|
| 前台服务类型（Android 14+） | 同步用 `dataSync`；推理用 `specialUse`（`AndroidManifest.xml` 已声明用途） |
| 通知栏 | 常驻通知展示模型名、tok/s、同步进度与状态，支持快捷操作 |
| CPU 防休眠 | 仅在推理期间持有 `PARTIAL_WAKE_LOCK` |
| Doze / 厂商杀后台 | 前台服务 + 引导用户配置电池优化白名单与自启动 |
| 恢复 | 配合 `BootReceiver` 与重连后按 `state.json` 恢复 |

### 6.2 资源与温控策略

| 信号 | 动作 |
|---|---|
| 温度 > 45°C（Thermal API） | 降线程 / 暂停接收新请求 |
| 电量 < 20% | 停止接收新任务，完成当前任务 |
| 内存压力（`onTrimMemory`） | 未生成时卸载模型、清理 KV |
| 屏幕关闭 | 保持 WakeLock 运行并监控降频 |

---

## 7. 可观测性与容错原则

核心观测指标（PC 端聚合）：

- 首 token 延迟（TTFT）、生成速度（tok/s）、prompt 处理速度（tok/s）
- 队列深度、并发数
- 内存峰值、温度、电量
- 同步 / 切换耗时与失败率
- 前缀缓存命中率（V2）

容错原则：

- 心跳超时（30s 无帧）→ 标记离线，未完成请求失败或按策略重派；
- 生成中断 → 返回已输出部分与结构化错误（不静默丢弃）；
- 切换失败 → 尝试回滚，不滞留中间态；
- 同步损坏 → 删除重下一次后报错；
- 逻辑错误通过 `RequestError` 帧返回，不断开 gRPC 会话；仅版本/认证/协议违例才断开重连。
