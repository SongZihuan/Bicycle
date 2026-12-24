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
| GET | `/v1/models` | **OpenAI `Model` 与 Anthropic `ModelInfo` 双兼容 JSON**（含 `type: "model"`、`display_name`、`created_at` 等字段，`async-openai` `client.models().list()` 与 `anthropic` `client.models().list()` 均可直接解析）：当前已加载的本地模型 + 配置的外部上游模型（上游模型始终列出）；`?all=true` 返回全仓库，`?downloaded=true` 只保留 PC 已有权重，`?model_type=chat|embedding` 按模型类型过滤（返回字段含 `model_type`）；支持 Anthropic 游标分页 `?limit=&after_id=&before_id=`（响应带 `has_more`、`first_id`、`last_id`；仅传分页参数时生效） |
| GET | `/v1/models/{model_id}` | 单个模型（同上双兼容形状，默认仅返回在线设备已加载的模型，`?all=true` 可查全仓库）；不存在或未加载返回 404，错误体同时含 OpenAI `code: "model_not_found"` 与 Anthropic `{"type":"error","error":{"type":"not_found_error",...}}` 字段 |
| POST | `/v1/chat/completions` | 对话补全，支持 SSE 流式 |
| POST | `/v1/responses` | [Responses API](https://platform.openai.com/docs/api-reference/responses) 本地文本与 function tools 子集 + OpenAI 上游原生透传，支持 SSE 流式（见 2.2） |
| GET / DELETE | `/v1/responses/{response_id}` | 取回 / 删除已存储的 Response（本地 `store` 记录或 Anthropic 上游桥接缓存），或代理到缓存来源的 OpenAI 上游 `GET/DELETE /responses/{id}`（`GET` 支持 `?stream=true`：OpenAI 上游转发流式 retrieve，本地记录按存储结果合成完整 Responses SSE 生命周期并在后台任务运行期间等待其完成后收尾）；不存在返回 404 `response_not_found` |
| POST | `/v1/responses/{response_id}/cancel` | 取消响应：本地正在运行的 `background: true` 响应会中止后台生成任务（worker 收到 Stop）并持久化 `cancelled` 状态、返回更新后的 Response JSON；非后台或已完成的本地记录返回 400 `response_not_in_background`（已取消的后台记录重复 cancel 幂等返回 `cancelled`）；原生 OpenAI 上游记录代理到上游 `/responses/{id}/cancel` |
| GET | `/v1/responses/{response_id}/input_items` | 列出该响应的输入项（`ResponseItemList` 形状，`object: "list"`、`data`）；本地记录直接返回，原生上游记录代理到上游 |
| POST | `/v1/messages` | Anthropic Messages API 兼容接口，支持 SSE 流式（见 2.3） |
| POST | `/v1/messages/count_tokens` | Anthropic 输入 token 计数：命中 Anthropic 上游时转发，否则本地估算（见 2.3） |
| POST | `/v1/completions` | legacy 文本补全，支持 SSE 流式（见 2.2） |
| POST | `/v1/embeddings` | 文本嵌入，单条或批量输入（见 2.4） |
| GET | `/v1/conversations` | 会话列表（`limit`、`after`、`order`、`q`） |
| POST | `/v1/conversations` | 创建会话（SDK `CreateConversationRequest`：可带 `metadata`、`items`；私有 `model` 扩展已移除） |
| GET | `/v1/conversations/{id}` | 会话详情 |
| POST/PATCH | `/v1/conversations/{id}` | 更新会话（`metadata`；`title` 同步为标题） |
| DELETE | `/v1/conversations/{id}` | 删除会话及其消息 |
| GET | `/v1/conversations/{id}/items` | 消息列表（`limit`、`after`、`order`） |
| POST | `/v1/conversations/{id}/items` | 追加消息 |
| GET | `/v1/conversations/{id}/items/{item_id}` | 单条消息（`item_id` 形如 `msg_12`） |
| DELETE | `/v1/conversations/{id}/items/{item_id}` | 删除单条消息 |

所有 OpenAI 兼容请求体直接反序列化为 **`async-openai` 0.43 SDK 类型**（`CreateChatCompletionRequest`、`CreateCompletionRequest`、`CreateEmbeddingRequest`、`CreateResponse`），Anthropic 请求体使用 **`anthropic` 0.5 SDK 类型**（`MessageCreateParams`、`MessageCountTokensParams`）。为保持与上游 SDK 完全一致，以下私有 Bicycle 扩展已**破坏性移除**：

- Chat：`session_id`、`conversation_id`（不再做 404 会话校验）、`top_k`、`repeat_penalty`、`auto_execute_tools` 不再是请求字段；按未知 JSON 键忽略（不报错、不转发上游）。KV/会话亲和键改用 SDK 自带的 `prompt_cache_key`（优先）或 `user`：提供非空亲和键时请求绑定到持久会话（只带一条新消息会自动回放数据库历史），并在会话锁上排队等待（最长 `ttft_timeout_secs + token_timeout_secs` 秒，超时才返回 `409 session_busy`）；不带亲和键的请求是**无状态**的——使用每次请求独立的 worker `session_id`、不持有会话锁、不写入 SQLite 会话库，也不会污染 `/v1/conversations` 或调度器的亲和映射，因此任意数量的无状态请求可并发执行。`top_k` / `repeat_penalty` 本地采样取 `[api.sampling]` 配置默认值。
- Conversations：`POST /v1/conversations` 不再接受 `model` 扩展字段；`PATCH /v1/conversations/{id}` 使用 SDK `UpdateConversationRequest`（`metadata` 为必填字段，符合 OpenAI 定义）。

`/v1/completions` 同理以 `user` 作为可选会话亲和键（缺省无状态）。模型冷启动加载期间并发到达的同模型请求会等待在途模型切换完成（预算 `min(ttft_timeout_secs, 120)` 秒），不再直接报 503 `worker_busy`。

`/v1/chat/completions` 与 [OpenAI OpenAPI 规范](https://github.com/openai/openai-openapi) 对齐的细节：

- `messages` 至少包含一条消息（`minItems: 1`）；`seed` 接受有符号 64 位整数（`int64`）。
- 接受客户端常用的无操作默认值：`response_format: {"type": "text"}`、`tools: []`、`tool_choice: "none"`；工具调用与 JSON 约束输出见 2.7。
- `stream_options.include_usage: true` 时，中间 chunk 显式携带 `"usage": null`，顺序为 finish chunk → usage-only chunk（`choices: []`）→ `data: [DONE]`；SSE 流启用了 keep-alive 注释帧。
- JSON 语法错误、字段类型/枚举值不匹配返回结构化 400（`code: "invalid_json"` / `"invalid_parameter"`），Content-Type 非 JSON 返回 415。`tools`、`tool_choice`、`response_format` 由 SDK 强类型在请求提取阶段校验：形状非法（如非数组 `tools`、未知 `tool_choice.type`）直接返回 400 `invalid_request_error`（`error.param` 为 `null`，`error.message` 含 serde 字段路径），不会进入路由或转发上游。

以下 OpenAI 端点有路由但返回结构化 501（`code: "not_supported"`），因为 worker 只跑文本生成 GGUF 模型：`/v1/images/generations`、`/v1/images/edits`、`/v1/audio/speech`、`/v1/audio/transcriptions`、`/v1/audio/translations`、`/v1/images/variations`、`/v1/moderations`。

### 2.2 `/v1/responses` 与 `/v1/completions`

**Responses API**（`POST /v1/responses`）支持文本与 function tools：

- 本地 `input`：纯字符串或 item 列表——支持 `message`（`role` + `content`，字符串或 `input_text`/`output_text` block）、`function_call`（回放为 assistant 工具信封）、`function_call_output`（回放为工具结果消息）；其他 item 类型（如 `reasoning`）在本地路径返回 400 `unsupported_parameter`（OpenAI 原生上游透传不受此限）。
- `input` 为 SDK 必填字段（缺省由 SDK serde 直接返回 400 `invalid_parameter`）；`instructions` 映射为 system 消息；`max_output_tokens`、`temperature`、`top_p` 直接映射；支持 `"model": "auto"`（见 2.8）。Responses SDK 没有 `stop` 字段，`stop` 与 `session_id` 私有扩展均已移除并按未知键忽略。
- 本地 function tools：`tools` 严格使用 SDK `Tool` 枚举的 Responses 扁平写法 `{ "type": "function", "name", "description", "parameters" }`（chat 的嵌套 `{"function":{...}}` 写法会被 SDK 拒绝并返回 400），`tool_choice` 支持 `"auto"` / `"none"` / `"required"` / `{"type":"function","name":"..."}`。非 function 工具（如 `web_search`、`file_search`）返回 400。
- 工具结果映射为非流式 `output: [{type: "function_call", call_id, name, arguments, status: "completed", ...}]`（多个调用按顺序输出多个 item；文本回复为 `type: "message"`）；带工具的 `stream: true` 采用**实时增量流式**（`ToolEnvelopeStream` 随 token 到达逐段解析信封）：每个工具按 `response.created` → `response.output_item.added`（`output_index` 递增）→ 多条 `response.function_call_arguments.delta` → `response.function_call_arguments.done` → `response.output_item.done` 顺序发出，最后发送 `response.completed`（落库完成后发送）与 `data: [DONE]`；文本回复同样逐 token 发送 `output_text.delta`。
- `text.format` 支持 `{"type":"json_object"}` 与 `{"type":"json_schema","name":...,"schema":{...}}`，本地通过 GBNF 约束输出，与 `tools` 互斥（同时开启返回 400）。
- 不带工具的本地 `stream: true` 事件序：`response.created` → `response.output_item.added` → `response.content_part.added` → `response.output_text.delta` × N → `response.output_text.done` → `response.content_part.done` → `response.output_item.done` → `response.completed` → `data: [DONE]`。
- 会话亲和键使用 SDK `prompt_cache_key`（有值时绑定持久会话、回放会话历史并在会话锁上串行，缺省为无状态请求）；`previous_response_id` 则优先从本地已存储响应的 `context_messages` 拼接上一轮上下文（插在 system 提示之后、当前输入之前），实现多轮链式对话。
- **本地 `store` 持久化**：`store` 缺省为 `true`（含非流式、纯文本流式与工具流式；工具流与纯文本流在发出 `response.completed` 前先落库），响应 JSON、`input_items` 与完整上下文消息序列持久化到 SQLite `stored_responses` 表（上限 10000 条滚动清理），可直接用官方 `async-openai` SDK 的 `retrieve`、`list_input_items`、`delete`（返回 `{"object":"response.deleted","deleted":true,"id":...}`）；`store: false` 不落库（`background: true` 强制开启存储）。
- 本地 `background: true` 支持：立即返回 `status: "in_progress"`、`background: true` 的响应对象并在后台独立任务中继续生成（落库结果强制保存，不受 `store: false` 影响）；可用 `cancel` 中止、用 `retrieve` 轮询结果，或用 `GET /v1/responses/{id}?stream=true`（官方 SDK `retrieve_stream`）等待完成并接收完整 Responses SSE 事件。非流式后台完成的响应若因达到 `max_output_tokens` 截断，状态记为 `incomplete` 并带 `incomplete_details.reason = "max_output_tokens"`。本地 `reasoning` 输入项/参数仍不支持（加密 reasoning 回传未实现），请使用 OpenAI 原生上游。
- **`/v1/responses/input_tokens`**（同时挂在 `/responses/input_tokens`）：`model` 命中 OpenAI 原生上游时转发上游 `POST /responses/input_tokens`（并映射上游模型名），否则返回本地启发式估算 `{"object":"response.input_tokens","input_tokens":N}`（无需 worker 在线）。

**legacy completions**（`POST /v1/completions`）：`prompt`（单字符串；批量数组与 `n>1` 拒绝）包装为单条 user 消息走聊天管线——**包括模型的 chat template**，不是真正的裸补全（worker 协议无法表达）；响应为标准 `text_completion` 形状，支持 SSE 流式（含 `stream_options.include_usage`、SSE keep-alive）。OpenAPI 中的 token ID 数组 `prompt`、`best_of > 1`、`echo: true` 返回 400 `unsupported_parameter`。

### 2.3 `/v1/messages`：Anthropic 兼容面

`POST /v1/messages` 实现 [Anthropic Messages API](https://docs.anthropic.com/en/api/messages) 的文本子集，可直接接入 Anthropic SDK 与 Claude Code 等客户端。鉴权与 `/v1/chat/completions` 相同（API key 放 `x-api-key` 或 `Authorization: Bearer` 头）。

| 特性 | 支持情况 |
|---|---|
| `system`（字符串或 text block 数组） | 映射为 worker 的 system 消息 |
| `messages`（字符串或 content block 数组） | text 与 `tool_use` / `tool_result` block 映射为模型信封文本；本地路径遇到 `image` / `document` block 返回 400 `invalid_request_error`（不再静默丢弃，上游透传/桥接不受此限），其他非文本 block（如历史中的 thinking）忽略 |
| `max_tokens`、`temperature`、`top_p`、`top_k` | `max_tokens` 为 SDK 必填字段（非正数回退配置默认值）；`temperature`/`top_p`/`top_k` 作为 Anthropic 扩展采样键由 SDK 保留并映射到本地采样，非数值类型的 `top_k` 等返回 400 |
| `stop_sequences` | 截断输出并返回 `stop_reason: "stop_sequence"` + `stop_sequence` |
| `stream: true` | SSE，事件序：`message_start` → `content_block_start` → `content_block_delta` × N → `content_block_stop` → `message_delta` → `message_stop`，随后直接结束流（关闭连接），**不发送 `[DONE]`**（与官方 Anthropic 一致；OpenAI 上游桥接到 `/v1/messages` 同样以 `message_stop` 收尾，原生 Anthropic 上游透传保留上游原始 SSE 字节；流内错误以 `event: error` 帧结束）。SDK `MessageCreateParams` 本身忽略 `stream` 键，router 的 HTTP 提取器额外从原始 body 解析 `stream` 布尔值（非布尔 `stream` 返回 Anthropic 形状 400） |
| `tools` / `tool_choice` | 支持 `auto` / `none` / `any` / `tool`；模型决策映射为 `tool_use` 内容块（`stop_reason: "tool_use"`），历史里的 `tool_use` / `tool_result` 块会回放（见 2.7） |
| `metadata.user_id` | 非空时作为会话亲和键（`session_id` 私有扩展已移除）：持久化轮次、只带一条新消息时回放历史并在会话锁上排队；未提供时按无状态请求处理（不加会话锁、不写会话库） |

响应为 Anthropic 标准形状：`type: "message"`、`content: [{type: "text", ...}]`、`stop_reason: "end_turn" | "max_tokens" | "stop_sequence"`、`usage: {input_tokens, output_tokens}`。错误返回 `{"type": "error", "error": {"type": ..., "message": ...}}`。

**`POST /v1/messages/count_tokens`**：

- `model` 命中 Anthropic 类型上游（且本地仓库无同名模型或上游 `prefer = true`）时，直接转发到该上游的 `/v1/messages/count_tokens` 并原样返回响应；
- 否则返回本地启发式估算 `{ "input_tokens": N }`（无需 worker 在线，按文本长度 + 每条消息 framing 开销估算，与真实 tokenizer 计数存在误差）；
- 模型不存在返回 Anthropic `not_found_error`（404）；JSON 语法/字段错误或缺 `content-type: application/json` 也返回 Anthropic 形状错误（400 / 415），而非纯文本。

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
| GET/PATCH/DELETE | `/control/sessions/{id}` | 会话详情 / 改名、换模型、换工作区、换 Agent 档案 / 删除 |
| POST | `/control/sessions/{id}/messages` | 发送消息（SSE，原生事件；未填写的采样字段用目标设备上报的 `default_sampling` 补齐） |
| GET/POST | `/control/agents` | Agent 档案列表 / 创建 |
| GET/PATCH/DELETE | `/control/agents/{id}` | 档案详情 / 修改 / 删除（引用它的会话回落到默认档案） |
| GET/POST | `/control/api-keys` | 列出 / 创建 API key |
| GET/PATCH/DELETE | `/control/api-keys/{id}` | 查看 / 修改 / 删除 key |
| POST | `/control/api-keys/{id}/rotate` | 轮换 key secret |
| GET | `/control/workspace` | 工作区文件列表（`root` 子目录、`q` 过滤、`limit` 截断；相对路径 + 大小） |
| GET | `/control/workspace/file?path=…` | 读取工作区内的文本文件（`root` 子目录；最多 256 KiB，超出截断） |
| GET/POST | `/control/workspace/dirs` | 列出可选的子目录 / 新建子目录（`{ "path": "project-a" }`） |
| POST | `/control/workspace/roots` | 授权并持久化一个外部工作目录（`{ "path": "/abs/dir" }`），返回 `{ "root", "directories" }` |

`/control/workspace` 使用 `<data_dir>/workspace` 沙箱：绝对路径、`..` 和指向沙箱外的符号链接都会被拒绝。桌面端聊天输入框的 `@` 文件选择就调用这些接口：选中的文件以标签形式锁定在输入框（按会话保存草稿，可点 × 移除），发送时才读取内容并以 `【文件：路径】` 代码块加入消息。

会话可以选定一个工作区目录（`PATCH /control/sessions/{id}` 的 `workspace` 字段，存于会话 metadata）：可以是 `<data_dir>/workspace` 内的相对子目录，也可以是外部已授权目录（或其子目录）。外部目录来源有两个：`config.toml` 的 `[agent] workspace_roots`，以及会话页输入框 `+` →「选择工作目录…」（或 `POST /control/workspace/roots`）动态添加的目录；后者存在 `sessions.db` 的 `workspace_roots` 表中，重启后仍然有效，无需重启即可使用。`@` 文件选择和文件读取都以它为根，未设置时为工作区根目录；未授权的外部路径一律拒绝。

会话还可以绑定一个 Agent 档案（`agent_id`，创建或 `PATCH` 时传入；空值 = 默认档案）。档案保存「系统提示词 + 模型偏好 + 工具 allow/deny + 工具轮数上限」，但 **router 不再读取档案来执行生成**：`/control/sessions/{id}/messages` 只做普通生成，档案与会话绑定作为控制面元数据留给独立的 `bicycle-llm` 服务。模型优先级：请求体的 `model_id` > 会话 `model_id`。

`/control/sessions` 是桌面端的富界面；`/v1/conversations` 是同一份 SQLite 历史的 OpenAI 兼容视图，两者读写同一份数据。

### 2.6 公开面

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/healthz` | 存活探针，返回 `ok` |
| GET | `/health`、`/v1/health` | llama-server 风格健康探针（公开，无 API key），返回 `{"status": "ok"}` |
| GET | `/models` | 模型仓库 JSON 列表（manifest 字段 + `downloaded`、`download_path`、`remote_sources`、`download_state`、`download_error`、`pc_received_bytes`），手机可直接浏览仓库 |
| GET | `/models/{id}/{file}` | 模型文件下载，支持单段 `Range`（断点续传） |
| GET | `/model-logos/{id}` | 模型的 logo：本地图片文件，或内置的系列标记 SVG（公开，供 `<img>` 直接加载） |

### 2.7 工具调用与 JSON 约束输出

`POST /v1/chat/completions` 支持 OpenAI 风格的 `tools` + `tool_choice`：

- `tools: [{ "type": "function", "function": { "name", "description", "parameters" } }]`，`parameters` 为 JSON Schema；
- `tool_choice`：`auto`（默认）、`none`、`required` 或 `{"type":"function","function":{"name":"..."}}`；
- 模型回复被转换为标准 `tool_calls`（`finish_reason: "tool_calls"`）；客户端执行工具后，按 OpenAI 语义回传 `assistant.tool_calls` 与 `role: "tool"` 的结果即可多轮继续；
- worker 协议没有原生工具通道，路由端在 PC 侧用紧凑 JSON 信封约束输出（GBNF 由路由侧生成、Android worker 仅做语法约束解码与模板渲染）：`{"action":"final","content":"..."}`、单工具 `{"action":"tool","name":...,"arguments":{...}}`，以及在 `parallel_tool_calls`（默认 `true`）允许时并行调用 `{"action":"tool","calls":[{"name":...,"arguments":...}, ...]}`；路由器在 `/v1` 侧解析信封并转换为原生 OpenAI/Anthropic/Responses 工具结构，无需修改 `worker.proto` 或 Android 端；
- 工具系统提示使用路由侧通用提示词（列出工具名、描述与参数 JSON Schema，不含内置知识库 agent 的 `outline_file` 等规则）；
- 带 `tools` 的流式请求使用路由侧增量信封解析器（`ToolEnvelopeStream`）**实时流式转发**：`final.content` 字符串逐段 JSON 反转义后作为文本增量发出，`tool` 的参数值按原始 JSON 片段增量发出，不再先聚合再回放；不带 tools 时同样逐 token 流式；
- `response_format` 单独使用时支持 `{"type":"json_object"}` 与 `{"type":"json_schema","json_schema":{"schema":{...}}}`（JSON Schema 子集：object/array/string/number/integer/boolean/null、properties/required、items、enum、const、anyOf/oneOf），同样通过 GBNF 约束；与 `tools` 互斥；
- **router 不执行工具**，也不会把 MCP 工具并入请求；工具调用以 `tool_calls` 交还客户端，由独立 `bicycle-llm` agent（`crates/llm`）或其他客户端执行。`auto_execute_tools` 私有扩展字段已移除（作为未知键忽略）；
- Agent 档案控制面（`/control/agents`）仍然存在，供桌面端配置系统提示词与模型偏好；它已不在 router 的推理路径上；
- `tool_choice` 为 `required` / 指定函数时，GBNF 仍会在本轮强制工具信封；路由器不会在服务端续跑工具结果；
- `/v1/messages` 同样支持 tools 与并行调用：请求中的 `tool_use` / `tool_result` 内容块会回放给模型，回复可包含多个 `tool_use` 内容块与 `stop_reason: "tool_use"`（`tool_choice` 中的 `disable_parallel_tool_use: true` 会限制为单工具信封）；带 tools 的流式请求实时输出 `content_block_start` → 多条 `input_json_delta`（`partial_json` 片段）→ `content_block_stop`，每个工具块拥有独立的 `index`，整流以 `message_delta` → `message_stop` 收尾且不发送 `[DONE]`；
- `/v1/responses` 支持 Responses 扁平 `function` 工具与 `function_call` / `function_call_output` 历史回放（见 2.2）。

### 2.8 小模型路由（`"model": "auto"`）

`/v1/chat/completions`、`/v1/messages`、`/v1/responses` 与 `/v1/kb/query` 接受 Bicycle 扩展 `"model": "auto"`：

- 路由端先用 `[routing] classifier_model` 做一次短分类（GBNF 约束到 `small_talk` / `kb_question` / `tool_use` / `long_context` / `code` / `other` 之一，默认最多 8 token）；分类模型不可达或输出不合法时退回关键词启发式；
- 意图按 `[[routing.rules]]`（`intent` → `model`，可选 `device`）选择执行模型与优先节点；未命中规则时用 `default_model`；`device` 只是偏好，该节点不能服务或不健康时回退到正常调度；若规则指向外部上游模型，`/v1/chat/completions`、`/v1/messages`、`/v1/responses` 会按上游目标转发；
- 响应里的 `model` 是真正执行的模型；配置示例见 `examples/config.toml` 的 `[routing]`；
- `enabled = false` 时 `"auto"` 返回 400 `routing_failed`；具体模型 id 不受影响，原样透传。

### 2.9 外部上游 provider 路由与转接（`[[upstreams]]`）

在配置文件中添加一个或多个 `[[upstreams]]`，router 即可把 `/v1` 请求转发给外部 OpenAI 兼容或 Anthropic 兼容服务，或在跨协议时做双向转换。上游转接实现在 `crates/router/src/inference/upstream/`（router 侧入站网关能力，不属于客户端 `bicycle-llm`）。

```toml
[[upstreams]]
name = "openai"
kind = "openai"                  # "openai"（默认）或 "anthropic"
base_url = "https://api.openai.com"  # 不带 /v1 会自动补 /v1；已带 /v1 原样使用
api_key_env = "OPENAI_API_KEY"   # 或写死 api_key = "sk-..."（api_key 优先）
models = ["gpt-4o-mini"]         # 声明接管的模型；支持 "*" 通配（精确匹配优先于通配）
# model_map = { "public-name" = "upstream-real-model-id" }  # 对外别名 → 上游真实模型 id

[[upstreams]]
name = "claude"
kind = "anthropic"
base_url = "https://api.anthropic.com"
api_key_env = "ANTHROPIC_API_KEY"
models = ["claude-sonnet-4-5"]
prefer = false                   # true：即使本地仓库有同名模型也优先走上游
timeout_secs = 300               # 连接/首包超时（秒）；SSE 流式正文不受总时长超时截断
```

注：根路径 `GET /models` 仍是 Bicycle 仓库 manifest 接口（供手机端模型下载同步使用），llama-server 风格的模型状态列表在 `GET /models/status`；OpenAI 与 Anthropic SDK 的模型列表/详情请使用 `/v1/models` 与 `/v1/models/{id}`。

模型解析优先级（对 `/v1/chat/completions`、`/v1/messages`、`/v1/responses`、`/v1/completions`、`/v1/embeddings` 生效）：

1. `"model": "auto"` 先经 `[routing]` 解析为具体模型 id（`count_tokens` 若分类成功也使用解析后的模型）。
2. 模型不在本地仓库中：有匹配上游则直接走上游，否则返回 404。
3. 模型在本地仓库中：默认走本地 worker（`prefer = true` 时改走上游）；若本地派发在发出任何响应字节前因无可用节点 / 节点全忙 / worker 离线失败，且配置了匹配该模型的上游，则自动回退到上游重试，不写入本地失败会话记录。

各端点的转接方式：

| 入口端点 | OpenAI 上游 | Anthropic 上游 |
|---|---|---|
| `/v1/chat/completions` | 原生 `/chat/completions` 透传（非流式 JSON / 原始 SSE） | `/messages`，请求与响应双向转换（含 tools、`tool_choice`、SSE） |
| `/v1/messages` | `/chat/completions` 桥接（Anthropic 请求 ↔ chat JSON / SSE ↔ `tool_use` / `tool_result`） | 原生 `/messages` 透传（带 `x-api-key`、`Authorization: Bearer`、`anthropic-version: 2023-06-01`） |
| `/v1/responses` | **原生 `/responses` 透传**（非流式 JSON 原样返回并缓存 `id → provider` 映射，SSE 原始字节透传；`reasoning`、`background`、`previous_response_id`、原生 tools 全部保留） | 经 `/chat/completions` → `/messages` 链式桥接（非流式与流式结果都缓存到本地 `stored_responses`，含 `input_items` 与 `context_messages`） |
| `/v1/completions` | 原生 `/completions` 透传 | 包装为单条 user 消息走 `/messages`，再映射回 `text_completion`（含流式） |
| `/v1/embeddings` | 原生 `/embeddings` 转发 | 不支持（Anthropic 无 embeddings API），返回 400 `not_supported` |
| `/v1/messages/count_tokens` | 本地启发式估算 | `/messages/count_tokens` 转发 |
| `/v1/responses/{id}`、`/cancel`、`/input_items` | 原生代理（`GET/DELETE /responses/{id}`、`POST .../cancel`、`GET .../input_items`），优先路由到缓存来源的上游，未缓存 id 依次探测已配置的 OpenAI 上游 | 不支持远端子资源透传（本地缓存记录直接从本地 SQLite 完成 retrieve/delete/input_items，以及 retrieve 的 `?stream=true` 事件回放） |

其他行为：

- 发往上游的请求体直接由 SDK 请求类型序列化生成，天然不包含 Bicycle 私有扩展字段；Anthropic `/v1/messages` 的 `top_k`/`temperature`/`top_p` 作为 SDK 保留扩展键，发往 Anthropic 上游时原样保留，跨协议桥到 OpenAI chat 时会去掉 `top_k`（OpenAI 不支持）。`api_key` / `api_key_env` 作为上游凭证（Bearer / `x-api-key`），与客户端访问 Bicycle 的 API key 相互独立。
- Anthropic 原生 `/v1/messages` 与 `/v1/messages/count_tokens` 透传 Anthropic 上游时会转发客户端的 `anthropic-beta` 请求头，并优先使用客户端的 `anthropic-version`（未提供时用 `2023-06-01`），保证 beta 特性（如长上下文、interleaved thinking）不被剥头拒绝。
- `/v1/responses` 桥接到 Anthropic 上游（经 chat 中间格式）时，历史中的 `function_call` / `function_call_output` 会转换为原生 `assistant.tool_calls`（相邻调用合并到一条 assistant 消息）与 `role: "tool"`（带 `tool_call_id`），跨到 Anthropic 上游时再转为 `tool_use` / `tool_result` block（`input` 保证为 JSON 对象，非法历史参数回退 `{}`）；不再拍平为纯文本。本地 worker 路径仍沿用原有文本提示约定。
- OpenAI chat SSE → Anthropic Messages SSE 转换时，为避免并行工具调用交错导致向已关闭 `content_block` 写入增量（Anthropic 协议不允许），文本实时流式发送，各工具参数先按 `index` 累积并在 `finish_reason`/结束时依次输出完整连续的 `content_block_start` → `input_json_delta` → `content_block_stop`。桥接到 Anthropic 的 SSE 流同样以 `message_stop` 结束而不附加 `[DONE]`。Chat → Responses SSE 转换保证每个 `output_index` 的 `output_item.added → … → output_item.done` 生命周期连续，`response.completed.output` 与 `output_index` 顺序一致，所有 text/part 事件携带正确的 `output_index`。本地 `/v1/responses` 流同样保证 `response.output_item.added` 在文本增量前发送且 `output_item.done` 只发一次、`sequence_number` 单调递增。
- 若上游 SSE 中途发生传输错误/异常断连，协议转换桥会向客户端发送对应协议的错误事件（chat `{"error":...}`、Anthropic `event: error`、Responses `response.failed`），**不会**伪造正常完成（不合成 `finish_reason: "stop"`、`message_stop` 或 `response.completed`）。SSE 解析器在 EOF 时只解析尚未消费的字节，不会重复拼接最后一个事件，且保留 `event:` 名称。
- Anthropic 上游的 `cache_read_input_tokens` 与 `cache_creation_input_tokens` 在 Anthropic → OpenAI 协议桥接（非流式与流式）时会计入 OpenAI `prompt_tokens` 与 `total_tokens`（Anthropic 的 `input_tokens` 本身不含缓存 token）。`GET /v1/models/{id}` 对上游只做精确匹配（`models` 或 `model_map` 键），配置了 `models = ["*"]` 通配上游时任意不存在的模型 id 仍返回 404 `model_not_found`；实际推理请求（chat/messages/responses）仍按通配规则匹配上游。
- 上游非 2xx 响应按入口协议转换为统一错误形状（OpenAI `ErrorResponse` 或 Anthropic `{"type":"error","error":{...}}`），状态码与上游错误类型尽量保留。
- 上游 base URL 支持 https（rustls `ring` provider，与 worker 端一致）。

### 2.10 llama-server 原生兼容面（`third_party/llama.cpp/tools/server`）

参照 `llama-server` 的非 OpenAI（native）HTTP 面与模型路由器（model router）管理面实现，放在 `bicycle-router` 内，复用现有 worker 调度、生成泵、`[[upstreams]]` 外部转接与 API key 体系，不改动 `worker.proto`。

**鉴权与错误形状**

- 公开（不校验 API key）：`GET /health`、`GET /v1/health`（返回 `{"status":"ok"}`），以及原有的 `GET /healthz`。
- 其余 llama-server 风格端点均要求 `require_api_key`（`SCOPE_INFERENCE`），支持 `Authorization: Bearer <key>` 及 `[api] key` / `auth_token`。
- 原生端点的参数错误与不支持能力返回 llama-server 原生错误信封（而非 OpenAI `code` 字符串形式）：

```json
{ "error": { "code": 400, "message": "...", "type": "invalid_request_error" } }
```

`type` 取值与 `format_error_response` 对齐：`invalid_request_error`（400）、`authentication_error`（401）、`not_found_error`（404）、`not_supported_error`（501）、`unavailable_error`（503）、`server_error`（500/502）。

**推理与文本端点**

| 方法 | 路径 | 实现说明 |
|---|---|---|
| POST | `/completion`、`/completions` | llama.cpp native 补全（非 OAI）。`prompt` 支持单字符串或字符串数组（多 prompt 串行执行，单结果返回对象、多结果返回数组）；`n_predict`（或 `max_tokens`，未给则用 `api.default_max_tokens`）、`temperature`/`top_p`/`top_k`/`repeat_penalty`/`seed`、`stop`（字符串或数组）、`grammar`（GBNF）、`json_schema`（自动转 GBNF）、`id_slot`、`timings_per_token`、`response_fields`（字段过滤，支持 `/` 分隔的嵌套路径如 `generation_settings/n_predict`，键名为原路径字符串；空数组 `[]` 表示不过滤，与 llama-server `json_get_nested_values` 一致）；`model` 省略时取默认/已加载模型，`"auto"` 时走 `[routing]` 自动路由（未开启或失败返回 native 400）。本地 worker 通过 `chat_template_override` 原样透传原始 prompt（不加聊天角色包装），客户端断连时通过 `StopRequest` 取消 worker 生成。响应含 `index`、`content`、`tokens`（固定 `[]`，worker 不回传 token id）、`stop`（bool）、`model`、`tokens_predicted`、`tokens_evaluated`、`generation_settings`、`prompt`、`truncated`、`stop_type`（`eos`/`limit`/`word`/`none`）、`stopping_word`、`tokens_cached`、`timings`。`stream: true` 时返回 `text/event-stream`（`data: {...}` 帧，最后一帧 `stop: true`，**不发送 `[DONE]`**，与 native llama.cpp 一致），错误以 `data: {"error":...}` 帧结束。若模型路由到 OpenAI 类上游，直接透传到上游根路径 `/completion`（保留 `model_map` 映射与上游 SSE），本地失败可按 `can_fallback_to_upstream` 回退上游 |
| POST | `/infill` | FIM 补全：必填 `input_prefix`、`input_suffix`；可选 `prompt`（引导提示，默认空）、`input_extra`（`[{filename, text}]` 额外上下文片段）、`spm_infill`（默认 `false`）。默认按 llama-server PSM 顺序拼为 `<|fim_sep|>filename\ntext...<|fim_prefix|>prefix<prompt><|fim_suffix|>suffix<|fim_middle|>`；`spm_infill: true` 时按 SPM 顺序 `<suffix><prefix>` 拼装。可通过 `fim_prefix_token` / `fim_suffix_token` / `fim_middle_token` 覆盖标签字符串以适配不同模型词表，随后走 `/completion` 同一原生生成通道。注意：FIM 标签文本能否映射为词表特殊 token id 取决于模型 tokenizer |
| POST | `/chat/completions`、`/responses` | llama-server 同样注册的非 `/v1` 别名，直接复用 `/v1/chat/completions`、`/v1/responses` 处理逻辑 |
| POST | `/chat/completions/input_tokens`、`/v1/chat/completions/input_tokens` | 输入 token 估算：返回 `{"object":"response.input_tokens","input_tokens":N}`（本地启发式估算，与本地 `/v1/messages/count_tokens` 一致，非精确 BPE） |
| POST | `/responses/input_tokens`、`/v1/responses/input_tokens` | 同上；`model` 命中 OpenAI 原生上游时转发上游 `/responses/input_tokens`，本地模型返回估算 `{"object":"response.input_tokens","input_tokens":N}` |
| POST | `/v1/chat/completions/control` | 校验 `id`（缺失返回 400 `"missing completion id"`）与 `action`（非 `reasoning_end` 返回 400 `"unknown control action"`）。因 Bicycle worker 无 reasoning-budget 采样器，按 llama.cpp 未启用控制时的运行时结果返回 200 `{"success":false,"message":"reasoning control not enabled for this completion"}` |

**服务端状态、指标与模型生命周期**

| 方法 | 路径 | 实现说明 |
|---|---|---|
| GET | `/props` | 返回 `default_generation_settings: { params, n_ctx }`、`total_slots`、`model_alias`、`model_ftype`、`model_path`、`modalities`（`vision` 由 manifest `mmproj` 决定）、`endpoint_slots/props/metrics`、`chat_template`、`build_info`、`is_sleeping` 等。支持 `?model=` 查询参数；无活动模型时 `is_sleeping: true` |
| POST | `/props` | 与 llama-server 一致，返回 `{"success": true}`（不修改运行时全局设置） |
| GET | `/slots` | 按在线 worker 已加载模型生成 slot 列表（`id`、`n_ctx`、`model`、`is_processing`、`params` 等）。支持 `?model=` 过滤；`?fail_on_no_slot=1` 且无空闲 slot 时返回 503 `unavailable_error`（`"no slot available"`） |
| POST | `/slots/{id_slot}?action=save\|restore\|erase` | 非法 slot id 或 `action` 返回 400；合法请求因 worker 协议不支持 KV 文件持久化返回 501 `not_supported_error` |
| GET | `/metrics` | Prometheus 文本（`text/plain; version=0.0.4`，带 `Process-Start-Time-Unix` 头），暴露全部 `llamacpp:*` counter/gauge 名称（`prompt_tokens_total`、`prompt_seconds_total`、`tokens_predicted_total`、`tokens_predicted_seconds_total`、`n_decode_total`、`n_tokens_max`、`prompt_tokens_seconds`、`predicted_tokens_seconds`、`requests_processing`、`requests_deferred` 等）。`prompt_tokens_total`、`tokens_predicted_total`、`prompt_seconds_total`、`tokens_predicted_seconds_total`、`n_decode_total`、`n_tokens_max` 均在共享 chat 泵中累计，覆盖所有本地生成入口（`/v1/chat/completions`、Anthropic messages、`/v1/responses`、native `/completion` 等）；`requests_processing` 取自调度器实时租约，`requests_deferred` 取自 worker `queue_depth`。支持 `?model=` |
| GET / POST | `/lora-adapters` | GET 返回 `[]`（无已加载 LoRA）；POST 非数组返回 400，数组返回 501（worker 协议不支持 LoRA 热切换） |
| POST | `/models/load` | body `{"model": "<id>", "device_id"?: "..."}`。桥接在线 worker 的 `LoadRequest` 并等待 `ModelState::Ready`（最长 120s），成功返回 `{"success": true}`。模型未知返回 404 `not_found_error`（`"model is not found"`）；已在所有在线节点上运行（或未指定 `device_id` 时全部在线节点都已运行该模型）返回 400 `"model is already running"`。未指定 `device_id` 时按「已安装该模型的空闲节点 → 其他空闲节点 → 已安装该模型的其他节点 → 其他未运行该模型的在线节点」顺序挑选；传入 `device_id` 时该节点必须在线 |
| POST | `/models/unload` | body `{"model": "<id>"}`（`?wait=1` 兼容接受）。卸载运行该模型的在线 worker 并返回 `{"success": true}`；未运行返回 400 `"model is not running"`，完全未知返回 400 `"model is not found"` |
| POST | `/models` | body `{"model": "<id>"}`。从仓库 manifest 目录启动模型下载（`DownloadManager`），返回 `{"success": true}`。目前只支持仓库内已知 model id（不支持直接拉 HuggingFace repo 字符串） |
| DELETE | `/models?model=<id>` | 取消活动下载、卸载运行中的 worker 并删除本地缓存模型文件（`DownloadManager::delete`），返回 `{"success": true}` |
| GET | `/models/status` | llama-server model-router 风格的 `{"object":"list","data":[{"id","status":{"value":"loaded\|unloaded\|loading\|downloading"},"context_length",...}]}`。**注意**：`GET /models` 保留给手机端仓库清单接口（`GET /models/{id}/{file}` 也不变），因此模型路由器状态列表放在 `/models/status`，OAI 模型列表仍在 `/v1/models` |
| GET | `/models/sse` | SSE 流，帧格式与 llama-server 一致：`data: {"model":"<id>","event":"<type>","data":{...}}\n\n`（不单独写 `event:` 字段）。连接建立先发送所有已知模型的 `model_status` 快照，随后转发下载事件（`download_progress` / `download_finished` / `download_failed`）并每 3s 推送 worker 模型状态变化（`model_status`），带 keep-alive |

**嵌入、重排、模板与词表边界**

- `POST /embedding`、非 OAI `POST /embeddings`：输入支持 `input` 或 `content`（字符串、字符串数组或 text content parts）。默认按 `embd_normalize=2` 做 L2 归一化（`0` 或负值关闭）。输出为 llama.cpp native 形状数组：`[{"index":0,"embedding":[[...]]}]`（每个输入一个向量包在数组里）。本地走 `dispatch_embed`（自动确保模型加载），OpenAI 上游则请求 `/v1/embeddings` 后重包为 native 形状。
- `POST /rerank`、`/reranking`、`/v1/rerank`、`/v1/reranking`：
  - 严格区分 Jina（`documents` 键，返回 `{"model","object":"list","usage":{"prompt_tokens","total_tokens"},"results":[{"index","relevance_score"}]}`）与 TEI（`texts` 键，返回裸数组 `[{"index","score","text"?}]`）格式；支持 `top_n`（`<0` 报 400）、`return_text`、按分数降序排列，与 `format_response_rerank` 一致。
  - OpenAI 类上游匹配到模型时直接转发到上游根路径 `/rerank`。
  - 本地 worker 没有 cross-encoder rerank RPC，因此本地重排使用 `dispatch_embed` 批量计算 query 与文档的 embedding，以 `(1 + cosine) / 2`（映射到 `[0,1]`，单调等价于余弦相似度）作为相关性分数。**这是语义向量重排而非 cross-encoder logits**；分数语义在此显式说明。
- `POST /apply-template`：使用请求中的 `chat_template`（优先）或模型 manifest 中内联的 Jinja 模板（含 `{{`/`{%`）渲染 `messages`，返回 `{"prompt":"..."}`；可通过 `tools`、`bos_token`、`eos_token`、`add_generation_prompt` 传参。GGUF 内嵌模板只存在于 worker 端 llama.cpp 引擎中，因此当没有内联模板可用时返回 501 `not_supported_error`，而不是编造 prompt。
- `POST /tokenize`、`POST /detokenize`：worker 协议没有词表 tokenize/detokenize RPC，路由端也不伪造 token id。省略 `content`/`tokens` 字段时按 llama.cpp 分支习惯返回 `{"tokens":[]}` / `{"content":""}`；传入文本或 token 列表时返回明确的 501 `not_supported_error`。
- 音频/TTS 缺口：`/tts`、`/audio/speech` 返回 native 501 `not_supported_error`；`/audio/transcriptions` 返回 OpenAI 501；`/v1/audio/speech`、`/v1/audio/transcriptions` 沿用原有 501。WebSocket `/v1/realtime`、`/v1/systemone`、Vertex AI `:rawPredict`、resumable `/v1/stream` 未实现（返回路由默认 404）。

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
