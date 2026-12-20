# HTTP API 与路由设计

> 版本：v0.1
> 范围：PC 路由端（`crates/router`）对外暴露的全部 HTTP 端点。

## 1. 三层鉴权

同一端口上同时服务三类调用方，按前缀分层：

| 前缀 | 调用方 | 凭证 | 中间件/校验 |
|---|---|---|---|
| `/v1/*` | 桌面/本地应用、脚本、OpenAI 客户端 | API key（`sk-bicycle-…`），或旧的单一 key | `require_api_key` 中间件 |
| `/ui/*` | 桌面 Tauri UI | 配对令牌（`pairing.json` 的 `token`） | 各 handler 调用 `authorize` |
| `/healthz`、`/models/*` | 手机 worker、探活 | 文件下载：`auth_token`、设备 token 或带 `files` 权限的 API key | `authorized` |
| `/bicycle.v1.Worker/*`（gRPC，独立端口） | 手机 worker | `Hello` 中的配对 secret / 设备 token | worker link |

原则：

- 三类凭证互不复用：API key 只进 `/v1`，配对令牌只进 `/ui`，设备 token 只用于 worker/文件同步。
- 未配置任何 key 时 `/v1` 保持开放（开发模式）；**一旦创建过 key，即使全部删除也不会重新开放**（`api_keys.json` 的 `require_auth` 标记）。
- 错误统一使用 OpenAI 错误体：`{ "error": { "message", "type", "param", "code" } }`。

## 2. 路由总表

### 2.1 `/v1`：OpenAI 兼容面

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/v1/models` | 当前可用的模型列表（在线设备已部署）；`?all=true` 返回全仓库，`?downloaded=true` 只保留 PC 已有权重 |
| GET | `/v1/models/{model_id}` | 单个模型；不存在返回 `model_not_found` |
| POST | `/v1/chat/completions` | 对话补全，支持 SSE 流式 |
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

### 2.2 `/ui`：桌面端控制面

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/ui/overview` | 路由身份、worker、模型仓库快照 |
| POST | `/ui/workers/{device_id}/load` | 加载模型 |
| POST | `/ui/workers/{device_id}/unload` | 卸载模型 |
| POST | `/ui/workers/{device_id}/switch` | 切换模型 |
| POST | `/ui/workers/{device_id}/sync` | 同步模型到手机 |
| POST | `/ui/workers/{device_id}/delete-model` | 删除手机上的模型 |
| GET | `/ui/pairing` | 配对二维码/载荷 |
| POST | `/ui/pairing/rotate` | 轮换配对 secret |
| GET/DELETE | `/ui/downloads` | 下载任务列表 / 清理已结束任务 |
| GET | `/ui/downloads/events` | 下载进度 SSE |
| POST | `/ui/downloads/{model_id}` | 开始下载 |
| POST | `/ui/downloads/{model_id}/cancel` | 取消下载 |
| DELETE | `/ui/models/{model_id}` | 删除仓库模型 |
| GET/POST | `/ui/sessions` | 会话列表 / 创建 |
| GET/PATCH/DELETE | `/ui/sessions/{id}` | 会话详情 / 改名换模型 / 删除 |
| POST | `/ui/sessions/{id}/messages` | 发送消息（SSE，原生事件） |
| GET/POST | `/ui/api-keys` | 列出 / 创建 API key |
| GET/PATCH/DELETE | `/ui/api-keys/{id}` | 查看 / 修改 / 删除 key |
| POST | `/ui/api-keys/{id}/rotate` | 轮换 key secret |

`/ui/sessions` 是桌面端的富界面；`/v1/conversations` 是同一份 SQLite 历史的 OpenAI 兼容视图，两者读写同一份数据。

### 2.3 公开面

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/healthz` | 存活探针，返回 `ok` |
| GET | `/models/{id}/{file}` | 模型文件下载，支持单段 `Range`（断点续传） |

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
| `files` | `/models/{id}/{file}` |

空 scope 列表 = 全部权限。旧 `[api] key` / `auth_token` 视为无限制。缺权限返回 403 `insufficient_permissions`。

### 3.4 生命周期

1. UI 调 `POST /ui/api-keys` 创建 → 拿到一次性 secret；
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
# 旧式单一 key，仍兼容；新 key 建议通过 /ui/api-keys 管理。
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
