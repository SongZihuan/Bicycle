# HTTP API 与路由设计

> 版本：v0.1
> 范围：PC 路由端（`crates/router`）对外暴露的全部 HTTP 端点。

## 1. 三层鉴权

同一端口上同时服务三类调用方，按前缀分层：

| 前缀 | 调用方 | 凭证 | 中间件/校验 |
|---|---|---|---|
| `/v1/*` | 桌面/本地应用、脚本、OpenAI 客户端 | API key（`sk-bicycle-…`），或旧的单一 key | `require_api_key` 中间件 |
| `/control/*` | 桌面 Tauri UI | 配对令牌（`pairing.json` 的 `token`） | 各 handler 调用 `authorize` |
| `/healthz`、`/models`、`/models/*` | 手机 worker、探活 | 仓库列表与文件下载：`auth_token`、设备 token 或带 `files` 权限的 API key | `authorized` |
| `/bicycle.v1.Worker/*`（gRPC，独立端口） | 手机 worker | `Hello` 中的配对 secret / 设备 token | worker link |

原则：

- 三类凭证互不复用：API key 只进 `/v1`，配对令牌只进 `/control`，设备 token 只用于 worker/文件同步。
- 未配置任何 key 时 `/v1` 保持开放（开发模式）；**一旦创建过 key，即使全部删除也不会重新开放**（`api_keys.json` 的 `require_auth` 标记）。
- 错误统一使用 OpenAI 错误体：`{ "error": { "message", "type", "param", "code" } }`。

传输安全（已决）：

- 本系统面向局域网自托管，HTTP API 面（`/v1`、`/control`、`/models` 文件服务）默认为**明文 HTTP**；设置 `http_tls = true` 后使用与 worker 链路相同的自签证书提供 HTTPS（客户端按指纹固定证书），也可继续通过反向代理（nginx/Caddy）加 TLS。
- worker ↔ router 的 gRPC 链路始终使用 TLS 并固定证书指纹（见 `docs/worker-protocol.md` §9）。
- Bearer token 在明文局域网内可见：请只在可信网络中使用，生产环境开启 `http_tls` 或反向代理。

## 2. 路由总表

### 2.1 `/v1`：OpenAI 兼容面

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/v1/models` | 当前已加载的模型列表（在线设备内存中已加载的模型，设备上线/切换/卸载自动同步）；`?all=true` 返回全仓库，`?downloaded=true` 只保留 PC 已有权重 |
| GET | `/v1/models/{model_id}` | 单个模型（默认仅返回在线设备已加载的模型，`?all=true` 可查全仓库）；不存在或未加载返回 `model_not_found` |
| POST | `/v1/chat/completions` | 对话补全，支持 SSE 流式 |
| POST | `/v1/responses` | [Responses API](https://platform.openai.com/docs/api-reference/responses) 文本子集，支持 SSE 流式（见 2.2） |
| POST | `/v1/completions` | legacy 文本补全，支持 SSE 流式（见 2.2） |
| POST | `/v1/embeddings` | 文本嵌入，单条或批量输入（见 2.4） |
| GET | `/v1/conversations` | 会话列表（`limit`、`after`、`order`、`q`） |
| POST | `/v1/conversations` | 创建会话（可带 `metadata`、`items`、`model`） |
| GET | `/v1/conversations/{id}` | 会话详情 |
| POST/PATCH | `/v1/conversations/{id}` | 更新会话（`metadata`；`title` 同步为标题） |
| DELETE | `/v1/conversations/{id}` | 删除会话及其消息 |
| GET | `/v1/conversations/{id}/items` | 消息列表（`limit`、`after`、`order`） |
| POST | `/v1/conversations/{id}/items` | 追加消息 |
| GET | `/v1/conversations/{id}/items/{item_id}` | 单条消息（`item_id` 形如 `msg_12`） |
| DELETE | `/v1/conversations/{id}/items/{item_id}` | 删除单条消息 |

`/v1/chat/completions` 的 Bicycle 扩展字段：

- `session_id`：会话 id；不存在时自动创建（兼容旧客户端）。
- `conversation_id`：Conversations API 的会话 id，语义同上但**必须已存在**（否则 404 `conversation_not_found`）；`session_id` 优先。
- 两者存在且请求只带一条新消息时，路由端自动回放历史；`user` 仍可作为旧式亲和键。
- `top_k`、`repeat_penalty`：llama.cpp 风格采样扩展。

`/v1/chat/completions` 与 [OpenAI OpenAPI 规范](https://github.com/openai/openai-openapi) 对齐的细节：

- `messages` 至少包含一条消息（`minItems: 1`）；`seed` 接受有符号 64 位整数（`int64`）。
- 接受客户端常用的无操作默认值：`response_format: {"type": "text"}`、`tools: []`、`tool_choice: "none"`；工具调用与 JSON 约束输出见 2.7。
- `stream_options.include_usage: true` 时，中间 chunk 显式携带 `"usage": null`，顺序为 finish chunk → usage-only chunk（`choices: []`）→ `data: [DONE]`；SSE 流启用了 keep-alive 注释帧。
- JSON 语法错误、字段类型/枚举值不匹配返回结构化 400（`code: "invalid_json"` / `"invalid_parameter"`），Content-Type 非 JSON 返回 415。

以下 OpenAI 端点有路由但返回结构化 501（`code: "not_supported"`），因为 worker 只跑文本生成 GGUF 模型：`/v1/images/generations`、`/v1/images/edits`、`/v1/audio/speech`、`/v1/audio/transcriptions`、`/v1/audio/translations`、`/v1/images/variations`、`/v1/moderations`。

### 2.2 `/v1/responses` 与 `/v1/completions`

**Responses API**（`POST /v1/responses`）实现文本子集：

- `input`：纯字符串或 message item 列表（`role` + `content`，content 可为字符串或 `input_text`/`output_text` block）；`function_call` 类 item 明确拒绝。
- `instructions` 映射为 system 消息；`max_output_tokens`、`temperature`、`top_p`、`stop` 直接映射。
- `stream: true` 时按 Responses API 事件流输出：`response.created` → `response.output_item.done` → `response.content_part.added` → `response.output_text.delta` × N → `response.output_text.done` → `response.content_part.done` → `response.output_item.done` → `response.completed` → `data: [DONE]`。
- `tools` / `tool_choice` 明确拒绝（400）；`session_id`（Bicycle 扩展）与会话持久化语义同 `/v1/chat/completions`。
- 未实现：reasoning、background、encrypted `store`、function calling。

**legacy completions**（`POST /v1/completions`）：`prompt`（单字符串；批量数组与 `n>1` 拒绝）包装为单条 user 消息走聊天管线——**包括模型的 chat template**，不是真正的裸补全（worker 协议无法表达）；响应为标准 `text_completion` 形状，支持 SSE 流式（含 `stream_options.include_usage`、SSE keep-alive）。OpenAPI 中的 token ID 数组 `prompt`、`best_of > 1`、`echo: true` 返回 400 `unsupported_parameter`。

### 2.3 `/v1/messages`：Anthropic 兼容面

`POST /v1/messages` 实现 [Anthropic Messages API](https://docs.anthropic.com/en/api/messages) 的文本子集，可直接接入 Anthropic SDK 与 Claude Code 等客户端。鉴权与 `/v1/chat/completions` 相同（API key 放 `x-api-key` 或 `Authorization: Bearer` 头）。

| 特性 | 支持情况 |
|---|---|
| `system`（字符串或 text block 数组） | 映射为 worker 的 system 消息 |
| `messages`（字符串或 content block 数组） | 只取 text block；图片/tool block 忽略 |
| `max_tokens`、`temperature`、`top_p`、`top_k` | 直接映射到采样参数；`max_tokens` 缺省时用配置默认值 |
| `stop_sequences` | 截断输出并返回 `stop_reason: "stop_sequence"` + `stop_sequence` |
| `stream: true` | SSE，事件序：`message_start` → `content_block_start` → `content_block_delta` × N → `content_block_stop` → `message_delta` → `message_stop` → `data: [DONE]` |
| `tools` / `tool_choice` | 支持 `auto` / `none` / `any` / `tool`；模型决策映射为 `tool_use` 内容块（`stop_reason: "tool_use"`），历史里的 `tool_use` / `tool_result` 块会回放（见 2.7） |
| `session_id`（Bicycle 扩展） | 同 `/v1/chat/completions` 的会话扩展；`metadata.user_id` 也可作亲和键 |

响应为 Anthropic 标准形状：`type: "message"`、`content: [{type: "text", ...}]`、`stop_reason: "end_turn" | "max_tokens" | "stop_sequence"`、`usage: {input_tokens, output_tokens}`。错误返回 `{"type": "error", "error": {"type": ..., "message": ...}}`。

未实现：`POST /v1/messages/count_tokens`（router 侧无 tokenizer，token 数在生成开始后才由 worker 给出）。

### 2.4 `/v1/embeddings`：文本嵌入

`POST /v1/embeddings` 实现 [OpenAI Embeddings API](https://platform.openai.com/docs/api-reference/embeddings)：

- `input`：非空单条字符串或非空字符串数组，批量输入一次性下发、按序返回；空字符串与 token ID 数组输入返回 400。
- `encoding_format`：`"float"`（默认）或 `"base64"`（f32 小端字节的 base64，与 OpenAI 线格式一致）；其他值返回结构化 400（`code: "invalid_parameter"`）。
- `dimensions`：作为上限截断更长的向量（不补零）。
- `user`：接受并忽略。
- 响应为标准 `list` 形状：`data: [{object: "embedding", index, embedding}]` + `usage: {prompt_tokens, total_tokens}`。
- worker 需要模型支持嵌入（llama.cpp 引擎按模型的 pooling 类型取序列向量，NONE 时取末 token 向量）；引擎不支持时返回结构化错误。无需会话状态， embedding 请求之间不共享 KV。

协议层与路由层测试直接引入 `async-openai = "0.43.0"`（仅按需启用 types / client feature）做双向线格式校验：既验证 `async-openai` 构造的请求可被解析，也通过真实的 `async_openai::Client`（见 `crates/router/tests/openai_sdk_e2e.rs`）跑通 models、chat/completions、completions 与 embeddings 的非流式和 SSE 流式调用。

### 2.5 `/control`：桌面端控制面

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/control/overview` | 路由身份、worker（含 `engine_params` 与握手上报的 `default_sampling`）、模型仓库快照 |
| POST | `/control/workers/{device_id}/load` | 加载模型 |
| POST | `/control/workers/{device_id}/unload` | 卸载模型 |
| POST | `/control/workers/{device_id}/switch` | 切换模型 |
| POST | `/control/workers/{device_id}/sync` | 同步模型到手机 |
| POST | `/control/workers/{device_id}/delete-model` | 删除手机上的模型 |
| GET | `/control/pairing` | 配对二维码、载荷 JSON 与 `bicycle://pair` 配对链接 |
| POST | `/control/pairing/rotate` | 轮换配对 secret |
| GET | `/control/pairing/requests` | 等待审批的发现式配对请求 |
| POST | `/control/pairing/requests/{id}` | 审批 `{ "approve": true }`（策略见 `[pairing] approval`） |
| GET/DELETE | `/control/downloads` | 下载任务列表 / 清理已结束任务 |
| GET | `/control/downloads/events` | 下载进度 SSE |
| POST | `/control/downloads/{model_id}` | 开始下载（可选 `{ "source": "<url>" }` 优先使用该地址，其余源回退） |
| POST | `/control/downloads/{model_id}/cancel` | 取消下载 |
| POST | `/control/models/{model_id}/sources/probe` | 并行检测该模型各下载源在当前网络是否可达（1 字节 Range 请求） |
| DELETE | `/control/models/{model_id}` | 删除本机缓存的模型文件（保留 `catalog.json` 与 `manifest.json`，可重新下载） |
| GET/POST | `/control/sessions` | 会话列表 / 创建 |
| GET/PATCH/DELETE | `/control/sessions/{id}` | 会话详情 / 改名、换模型、换工作区 / 删除 |
| POST | `/control/sessions/{id}/messages` | 发送消息（SSE，原生事件；未填写的采样字段用目标设备上报的 `default_sampling` 补齐） |
| GET/POST | `/control/api-keys` | 列出 / 创建 API key |
| GET/PATCH/DELETE | `/control/api-keys/{id}` | 查看 / 修改 / 删除 key |
| POST | `/control/api-keys/{id}/rotate` | 轮换 key secret |
| GET | `/control/audit` | 工具执行审计（`limit` / `offset`，最新优先） |
| GET | `/control/mcp` | 已连接 MCP 服务器及其工具（命名空间名、原始名、描述） |
| GET | `/control/workspace` | 工作区文件列表（`root` 子目录、`q` 过滤、`limit` 截断；相对路径 + 大小） |
| GET | `/control/workspace/file?path=…` | 读取工作区内的文本文件（`root` 子目录；最多 256 KiB，超出截断） |
| GET/POST | `/control/workspace/dirs` | 列出可选的子目录 / 新建子目录（`{ "path": "project-a" }`） |
| POST | `/control/workspace/roots` | 授权并持久化一个外部工作目录（`{ "path": "/abs/dir" }`），返回 `{ "root", "directories" }` |

`/control/workspace` 与路由端工具共用 `<data_dir>/workspace` 沙箱：绝对路径、`..` 和指向沙箱外的符号链接都会被拒绝。桌面端聊天输入框的 `@` 文件选择就调用这些接口：选中的文件以标签形式锁定在输入框（按会话保存草稿，可点 × 移除），发送时才读取内容并以 `【文件：路径】` 代码块加入消息。

会话可以选定一个工作区目录（`PATCH /control/sessions/{id}` 的 `workspace` 字段，存于会话 metadata）：可以是 `<data_dir>/workspace` 内的相对子目录，也可以是外部已授权目录（或其子目录）。外部目录来源有两个：`config.toml` 的 `[agent] workspace_roots`，以及会话页输入框 `+` →「选择工作目录…」（或 `POST /control/workspace/roots`）动态添加的目录；后者存在 `sessions.db` 的 `workspace_roots` 表中，重启后仍然有效，无需重启即可使用。`@` 文件选择、文件读取和 `read_file` 工具都以它为根，未设置时为工作区根目录；未授权的外部路径一律拒绝。

`/control/sessions` 是桌面端的富界面；`/v1/conversations` 是同一份 SQLite 历史的 OpenAI 兼容视图，两者读写同一份数据。

### 2.6 公开面

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/healthz` | 存活探针，返回 `ok` |
| GET | `/models` | 模型仓库 JSON 列表（manifest 字段 + `downloaded`、`download_path`、`remote_sources`、`download_state`、`download_error`、`pc_received_bytes`），手机可直接浏览仓库 |
| GET | `/models/{id}/{file}` | 模型文件下载，支持单段 `Range`（断点续传） |
| GET | `/model-logos/{id}` | 模型的 logo：本地图片文件，或内置的系列标记 SVG（公开，供 `<img>` 直接加载） |

### 2.7 工具调用与 JSON 约束输出

`POST /v1/chat/completions` 支持 OpenAI 风格的 `tools` + `tool_choice`：

- `tools: [{ "type": "function", "function": { "name", "description", "parameters" } }]`，`parameters` 为 JSON Schema；
- `tool_choice`：`auto`（默认）、`none`、`required` 或 `{"type":"function","function":{"name":"..."}}`；
- 模型回复被转换为标准 `tool_calls`（`finish_reason: "tool_calls"`）；客户端执行工具后，按 OpenAI 语义回传 `assistant.tool_calls` 与 `role: "tool"` 的结果即可多轮继续；
- worker 协议没有原生工具通道，路由端用紧凑 JSON 信封约束输出：`{"action":"tool","name":...,"arguments":{...}}` 或 `{"action":"final","content":"..."}`，由 GBNF 语法保证格式；
- 带 `tools` 的请求是缓冲式流式（先生成完整信封，再回放 SSE）；不带 tools 时保持逐 token 流式；
- `response_format` 单独使用时支持 `{"type":"json_object"}` 与 `{"type":"json_schema","json_schema":{"schema":{...}}}`（JSON Schema 子集：object/array/string/number/integer/boolean/null、properties/required、items、enum、const、anyOf/oneOf），同样通过 GBNF 约束；与 `tools` 互斥；
- Bicycle 扩展 `auto_execute_tools: true`：路由端自己执行工具并继续生成，直到模型给出最终回答（每个请求最多 4 轮）；轮数用尽时把最后一次工具调用**不再执行、直接以 `tool_calls` 交还客户端**。支持 `stream: true`（缓冲式流式：先跑完整个工具循环，再把最终回答或交还的 `tool_calls` 作为标准 SSE chunk 回放并发送 `[DONE]`，`stream_options.include_usage` 同样支持；循环中途失败在 SSE 开始前直接返回对应非 200 错误 JSON）；
- 每次执行都写入审计：`bicycle::audit` 日志 + `sessions.db` 中的 `tool_audit` 表持久化记录，可通过 `GET /control/audit` 查询（工具名、参数、结果摘要、耗时、会话）；
- 工具权限由 `[agent]` 配置：`allowed_tools`（空 = 全部）、`denied_tools`（优先于 allow，支持 `"*"`）、`max_tool_rounds`；未授权的工具会以工具错误回填给模型，而不是执行；工具循环最后一轮的工具调用不再执行、直接交还客户端；`tool_choice` 为 `required` / 指定函数时第一轮强制调用工具，已有工具执行后放宽为允许最终回答；
- MCP：配置 `[mcp.servers.<name>]`（stdio，`command` / `args` / `env` / `cwd`）后，`auto_execute_tools` 请求会自动把外部工具 `mcp__<server>__<tool>` 并入工具表，由路由端转发 `tools/call`；连接失败的服务器会被跳过，不影响路由端启动；
- `/v1/messages` 同样支持 tools：请求中的 `tool_use` / `tool_result` 内容块会回放给模型，回复映射为 `tool_use` 内容块与 `stop_reason: "tool_use"`；带 tools 的流式请求同样是缓冲式（`content_block_start` → `input_json_delta` → `content_block_stop`）。

### 2.8 小模型路由（`"model": "auto"`）

`/v1/chat/completions` 与 `/v1/kb/query` 接受 Bicycle 扩展 `"model": "auto"`：

- 路由端先用 `[routing] classifier_model` 做一次短分类（GBNF 约束到 `small_talk` / `kb_question` / `tool_use` / `long_context` / `code` / `other` 之一，默认最多 8 token）；分类模型不可达或输出不合法时退回关键词启发式；
- 意图按 `[[routing.rules]]`（`intent` → `model`，可选 `device`）选择执行模型与优先节点；未命中规则时用 `default_model`；`device` 只是偏好，该节点不能服务或不健康时回退到正常调度；
- 响应里的 `model` 是真正执行的模型；配置示例见 `examples/config.toml` 的 `[routing]`；
- 工具级联：配置 `tool_selector_model`（留空则复用 `classifier_model`）后，带 `auto_execute_tools` 的请求先由 SLM 选第一个工具并执行，再把工具结果交给执行模型；SLM 失败或不选工具时回退到原有 agent loop；
- `enabled = false` 时 `"auto"` 返回 400 `routing_failed`；具体模型 id 不受影响，原样透传。

## 3. API key 设计

### 3.1 格式

```
sk-bicycle-<64 hex chars>     # 32 字节随机熵
```

- 只展示一次；列表里只保留可识别前缀（`sk-bicycle-a1b2c3…`）。
- 磁盘上只存 SHA-256 哈希（`api_keys.json`），不存明文。
- 请求头：`Authorization: Bearer <key>`，同时接受 Azure 风格的 `api-key: <key>`。

### 3.2 记录字段（`~/.bicycle/api_keys.json`）

```json
{
  "schema_version": 1,
  "require_auth": true,
  "keys": [
    {
      "id": "key_1a2b3c4d5e6f7788",
      "name": "laptop",
      "prefix": "sk-bicycle-a1b2c3…",
      "hash": "<sha256 hex>",
      "created_at": 1766000000,
      "last_used_at": 1766000100,
      "expires_at": null,
      "scopes": ["inference", "conversations"],
      "enabled": true
    }
  ]
}
```

### 3.3 权限（scope）

| scope | 覆盖 |
|---|---|
| `inference` | `/v1/models*`、`/v1/chat/completions` |
| `conversations` | `/v1/conversations*` |
| `files` | `/models`、`/models/{id}/{file}` |

空 scope 列表 = 全部权限。旧 `[api] key` / `auth_token` 视为无限制。缺权限返回 403 `insufficient_permissions`。

### 3.4 生命周期

1. UI 调 `POST /control/api-keys` 创建 → 拿到一次性 secret；
2. 客户端使用 secret；
3. 可禁用（`enabled=false`）、设过期时间、改 scope；
4. 泄露时 `rotate`（旧 secret 立即失效）或删除。

`last_used_at` 在内存中实时更新，最多每分钟落盘一次，避免高频请求写文件。

## 4. 会话映射

| OpenAI Conversations | Router/SQLite |
|---|---|
| `conversation.id` | `sessions.id`（32 hex） |
| `conversation.metadata` | `sessions.metadata`（JSON；`title` 由 `sessions.title` 覆盖） |
| `conversation.created_at` | `sessions.created_at`（毫秒 → 秒） |
| `item.id` | `msg_<messages.id>` |
| `item.role` | `messages.role` |
| `item.content[].text` | `messages.content` |
| `item.status` | `complete → completed`、`partial → incomplete`、`error → failed` |

分页：`after` 为上一页最后一个 id，`order=desc`（默认）按最新优先，`order=asc` 反向；`has_more` 表示还有下一页。

## 5. 配置

```toml
[router]
bind = "0.0.0.0"
port = 8443

[api]
# 旧式单一 key，仍兼容；新 key 建议通过 /control/api-keys 管理。
key = "sk-..."
max_body_mb = 16
default_max_tokens = 4096
ttft_timeout_secs = 60
token_timeout_secs = 30

[api.sampling]
temperature = 0.8
top_p = 0.95
top_k = 40
repeat_penalty = 1.1
```
