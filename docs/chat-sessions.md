# 会话与模型调用设计

> 版本：v0.1
> 日期：2026-12-18
> 范围：PC Router 的会话历史、`/control/sessions` API、模型调用编排与 KV 复用

---

## 1. 分层

```
React 会话页
  │  /control/sessions/*（历史 CRUD）
  │  /control/sessions/{id}/messages（生成，SSE）
  ▼
Router HTTP（薄 handler）
  ▼
chat.rs：模型调用编排
  ├─ Scheduler      选 worker、会话亲和、容量预留
  ├─ SessionStore   SQLite 历史
  ├─ SessionRuntimes 每会话单飞锁
  └─ WorkerLink     Generate / Switch / Stop
```

原则：

1. HTTP 层不直接操作 `worker_link`。
2. `/v1/chat/completions`（OpenAI 兼容）与 `/control/sessions/{id}/messages`（原生事件）共用 `chat::dispatch_chat` 与 `chat::TurnRecorder`。
3. 手机端只持有临时 KV，历史永远在 PC 端 SQLite（[roadmap.md](roadmap.md) D6）。

---

## 2. 存储模型

`~/.bicycle/sessions.db`（WAL）：

```sql
sessions(id TEXT PK, model_id, title, metadata,
         agent_id,          -- NULL = 默认 Agent 档案
         created_at, updated_at)
messages(id INTEGER PK AUTOINCREMENT,
         session_id REFERENCES sessions(id) ON DELETE CASCADE,
         role, content, created_at,
         status,            -- complete | partial | error
         model_id, device_id,
         prompt_tokens, completion_tokens,
         finish_reason, error)
agents(id TEXT PK, name, description, system_prompt, model_id,
       allowed_tools, denied_tools,   -- JSON 数组
       max_tool_rounds, created_at, updated_at)
```

规则：

- `sessions.db` 同时存放历史工具审计表 `tool_audit`（已无写入）、外部工作区表 `workspace_roots` 与 Agent 档案表 `agents`（共享连接池）；迁移使用嵌入二进制的 `sqlx::migrate!`（`migrations/app/`），通过 `_sqlx_migrations` 表记录版本。
- 首条用户消息自动成为会话标题（标题仍为 `新对话` 时）。
- 只有 `status = complete` 的消息会回放进下一轮 prompt；失败或部分的回复只用于展示。
- PC 会话已迁移到 `bicycle-llm` `Agent` 引擎：历史由会话缓存的 `ContextManager` 维护并与 SQLite `complete` 历史对账（缓存未命中/模型或工作区或档案变化时从 DB 重新水合），不再固定只回放最近 20 条。

---

## 3. HTTP API

所有 `/control/*` 端点使用 pairing token（`Authorization: Bearer <token>`）。

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/control/sessions?limit=&cursor=&q=` | 会话列表，键集分页，`q` 过滤标题 |
| POST | `/control/sessions` | `{ model_id, title?, workspace?, agent_id? }` 创建 |
| GET | `/control/sessions/{id}?before=&limit=` | 会话摘要 + 消息分页（旧 → 新） |
| PATCH | `/control/sessions/{id}` | `{ title?, model_id?, workspace?, agent_id? }` |
| DELETE | `/control/sessions/{id}` | 删除会话与消息，释放调度亲和 |
| POST | `/control/sessions/{id}/messages` | 发送消息并流式生成 |
| GET/POST | `/control/agents` | Agent 档案列表 / 创建 |
| GET/PATCH/DELETE | `/control/agents/{id}` | 档案详情 / 修改 / 删除 |

生成请求体：

```json
{
  "content": "你好",
  "model_id": "可选，覆盖并写回会话模型",
  "max_tokens": 512,
  "temperature": 0.8,
  "top_p": 0.95,
  "top_k": 40,
  "repeat_penalty": 1.1,
  "seed": 0
}
```

`/v1/chat/completions` 仍然可用；显式传 SDK 字段 `prompt_cache_key`（或 `user`）时，只发一条新用户消息即可，Router 会从数据库回放历史。私有 `session_id` / `conversation_id` 请求扩展已按上游 SDK 移除。

`/v1` 兼容接口（`/v1/chat/completions`、`/v1/completions`、`/v1/messages`、`/v1/responses`）的亲和键分别为 `prompt_cache_key`/`user`、`user`、`metadata.user_id`、`prompt_cache_key`/`previous_response_id`：**提供非空亲和键**才创建/复用持久会话并写入会话库（同亲和键并发请求在会话锁上排队至 `ttft_timeout_secs + token_timeout_secs` 秒，超时才返回 `409 session_busy`）；**不传亲和键**的请求按无状态处理，不持有共享会话锁、不写入会话库。

---

## 4. 原生流事件

`POST /control/sessions/{id}/messages` 返回 SSE，每帧 `data: <json>`：

```
data: {"type":"started","request_id":"...","device_id":"phone-1","model_id":"...","prompt_tokens":123,"kv_reused":true}
data: {"type":"token","text":"你"}
data: {"type":"tool_call","name":"read_file","arguments":{"path":"notes.txt"}}
data: {"type":"tool_result","name":"read_file","ok":true,"output":"..."}
data: {"type":"finished","prompt_tokens":123,"completion_tokens":2,"finish_reason":"stop"}
data: {"type":"saved","user_message_id":1,"assistant_message_id":2}
data: [DONE]
```

- `started`：真正开始解码后才有，携带服务设备和 KV 命中。
- `error`：`{ "type": "error", "code": 7, "message": "..." }`，之后仍有 `saved`。
- `tool_call` / `tool_result`：仅当会话绑定的 Agent 档案开启工具（`max_tool_rounds > 0`）时出现；`token` 只输出最终答复正文，绝不泄露工具信封 JSON。默认档案 `max_tool_rounds = 0` 为纯对话模式，直接流式输出纯文本。工作区根目录自动创建 `.bicycleignore`（gitignore 风格过滤规则）与标准 `AGENTS.md`（AI 规则，自动注入 system prompt，默认模板全为注释、0 额外 token）；修改这两份文件后下一轮消息会自动重建会话 Agent 生效。 会话内支持斜杠指令 `/init`：自动扫描工作区目录与清单脚本生成 `AGENTS.md` 并立即在当前会话生效（若已有实质规则正文则不覆盖，可用 `/init force` 重新生成覆盖）；该轮交互与普通对话一样持久化为 user/assistant 两条消息。目录树 `list_tree` 属只读工具默认开放；写文件 / 编辑文件 / 建目录 / 移动工具（`write_file` / `edit_file` / `make_dir` / `move_file`）需在档案 `allowed_tools` 中点名（或 `"*"`）才会开放；`delete_file` 必须显式写进 `allowed_tools`（`"*"` 也不含），且只删单文件或空目录、绝不递归删除。
- 客户端断开：Router 关闭生成，`Generation` Drop 自动向 worker 发 `Stop`。

---

## 5. 调用流程

```
POST /control/sessions/{id}/messages
 1. 鉴权、校验会话与模型
 2. 获取会话锁（已有一个生成时返回 409 session_busy）
 3. 解析 Agent 档案（AgentStore::effective）与工作区沙箱，计算 ContextBudget
 4. 复用或重建会话 Agent：与 DB `complete` 历史比对（条数、尾部 id/时间、内容哈希、配置指纹），
    不一致则从 DB 水合；AgentOptions.apply_profile 应用档案（工具策略 / 纯对话 / system prompt）
 5. 先落库用户消息（失败也保留），后台任务运行 agent.run(&content)，
    模型调用经 WorkerChatProvider 直连 dispatch_chat_with_sampling（继承调度器路由、换机、指标）：
      route（ready 优先）→ Switch 加载模型 → dispatch Generate → 逐 token 流
 6. 实时转发 started（仅首次）/ token / tool_call / tool_result / finished / error；
    水位压缩、原子工具对折叠成证据卡、摘要与召回索引在 Agent 上下文内自动完成
 7. 终态落库 assistant 消息（complete / partial / error），并把成功且上下文一致的 Agent 放回缓存
 8. 发送 saved，结束
```

---

## 6. 路由与放置

选择顺序（`scheduler.rs`）：

1. 在线且已安装该模型的 worker；
2. 健康（电量 ≥ 20%、温度 ≤ 45°C）且不在切换中；
3. 会话亲和——仅当该 worker 已加载同一模型（KV 才有意义）；
4. 已就绪（`active_model` 匹配）的 worker，按负载分最低；
5. 都未加载时选负载最低者，由 `dispatch_chat` 触发 Switch。

容量：每个 worker 的 `inflight` 由 `WorkerLease` 在请求结束时释放，参与负载评分，避免并发都压到同一台。

放置失效：模型切换、卸载、设备断开、会话改模型或删除时，对应亲和立即清除。

---

## 7. KV 复用

Worker 端（`worker-llama`）：

- `LlamaEngine` 记录当前 KV 中完整的 token 序列 `cached_tokens`。
- 新请求 tokenize 后求最长公共前缀（至少保留 1 个 token 以产生 logits）。
- 命中则 `llama_memory_seq_rm(mem, 0, prefix, -1)` 截断后只 prefill 后缀；否则清空全量 prefill。
- 每次成功 prefill/decode 都把 token 记入缓存；失败时保守丢弃，下次自动全量。
- `GenStart { prompt_tokens, reused_tokens }` 在解码前回调，Runner 据此发 `GenStarted { kv_reused }`。

Router 端只负责“让同一会话尽量留在同一台设备”，不跨设备迁移 KV。

---

## 8. 超时与错误

| 场景 | 行为 |
|---|---|
| 首帧超时 | `worker_timeout`，已生成文本按 `error` 落库 |
| token 间隔超时 | 同上 |
| worker 断线 | `worker_disconnected`，部分文本落库 |
| 首 token 前可重试错误 | 换一台 worker 重试一次 |
| 首 token 后错误 | 不重试，返回部分结果 |
| 会话已有生成 | `409 session_busy` |
| 上下文溢出 | 返回 `context_overflow`（后续可加自动裁剪重试） |

---

## 9. 配置

`~/.bicycle/config.toml`：

```toml
[worker]
default_ctx = 8192
switch_busy_policy = "drain"

[api]
ttft_timeout_secs = 60
token_timeout_secs = 30
default_max_tokens = 512
```

---

## 10. 后续

- 上下文溢出时自动裁剪最旧消息并重试；
- 会话事件广播（多客户端同步）；
- 跨会话前缀缓存、FTS 搜索、会话导出；
- 多 worker 队列与限流。
