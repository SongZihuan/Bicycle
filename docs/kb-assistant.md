# 私有知识库助手（KB Assistant）

> 状态：MVP 已在路由端落地（入库 / 检索 / 带引用的回答）；工具调用、桌面 UI 与评测为下一步。
> 相关代码：独立 crate `crates/kb`（`bicycle-kb`：chunk / store / service），路由 HTTP 适配层 `crates/router/src/api/control/kb.rs`、`crates/router/src/api/v1/kb.rs`，模型宿主桥 `crates/router/src/inference/kb.rs`，测试 `crates/router/tests/kb_e2e.rs`。

## 1. 定位

**一台常开的 PC + 若干手机 = 一套数据不出局域网的 RAG 助手。**

目标客户是数据敏感、没有 GPU 预算、但已有内网和旧手机/小主机的组织：

- 律所：案卷、合同、内部制度问答；
- 医疗机构：科室规范、诊疗指南、设备手册；
- 制造企业：工艺文件、设备维保记录、质量体系文档。

卖点是 **私有 + 便宜 + 够用**，不是"最强模型"：文档、向量、会话、日志全部留在客户内网，推理跑在客户自己的手机上。

## 2. 工作流

```
文档入库 → 检索 → 带引用的回答 → 调用工具（读写文件、查询工单）
   |          |          |                    |
 PC 本地嵌入 PC 本地嵌入  手机/云端生成     路由端执行/沙箱
```

- **自动选模型**：创建集合时 `embedding_model` 省略、留空或填 `"auto"`，自动绑定路由端固定默认嵌入模型（默认 `bge-m3-q4_k_m`）。绑定结果写入 `kb_collections.embedding_model` 后不再改变；PC 原生 `/embeddings`、`/rerank` 未指定 `model` 时也使用同一默认模型，不会随某个 worker 当前加载的模型漂移。
- **本地嵌入模型启动**：`kb.local_embedding = true`（默认）时，路由器在 PC 回环地址启动一个专用嵌入 worker（复用同一套 gRPC 会话协议与 `LlamaEngine`），只上报仓库中已下载的嵌入模型，不上报聊天模型——因此聊天请求不会调度到它、也不会把它加载的嵌入模型挤掉。模型未下载且 `kb.auto_download_embedding_model = true` 时自动后台下载，完成后 2 秒内自动上线；下载完成或路由器启动后会预热加载默认模型。
- **入库**：文档在路由端按段落与中文句读（`。！？；` 等）切分成长度不超过 800 字、重叠 120 字的块，优先交给本地嵌入节点计算向量，向量条数与维度一致校验通过后才原子写入向量库。
- **问答**：问题同样嵌入，按余弦相似度取 top-k，拼进带编号的参考资料，由 worker 生成回答。
- **引用**：回答中的 `[n]` 对应 `citations[n-1]`，前端可展开原文。
- **工具**（路线图）：回答之后或过程中调用 `read_file` / `write_file` / `query_tickets`，由路由端执行并审计。

## 3. 架构

```
┌──────────────────── PC 路由端 ────────────────────┐
│  /control/kb/*   管理面（配对令牌）                  │
│  /v1/kb/query    问答面（API key）                   │
│  ┌─────────────┐   ┌──────────────┐                │
│  │ kb.db       │   │ 调度器 / 会话  │                │
│  │ 集合/文档/块 │   │ 嵌入 / 生成    │                │
│  └─────────────┘   └───────┬──────┘                │
└────────────────────────────┼───────────────────────┘
                             │ gRPC（TLS，局域网）
                 ┌───────────▼───────────┐
                 │ Android Worker        │
                 │ llama.cpp：嵌入/生成   │
                 └───────────────────────┘
```

要点：

- 复用 `POST /v1/embeddings` 同一条 worker 调度路径（`dispatch_embed_on` 支持优先本地嵌入节点，本地忙/离线时回退其它 worker），不新增协议；
- 文档和问题都只在局域网内传输；
- 向量存 SQLite（`kb.db`），与聊天记录（`sessions.db`）分开，便于单独备份/清理。

## 4. 数据模型（`~/.bicycle/kb.db`）

| 表 | 字段 | 说明 |
|---|---|---|
| `kb_collections` | `id`, `name`, `embedding_model`, `created_at` | 一个知识库绑定一个嵌入模型 |
| `kb_documents` | `id`, `collection_id`, `name`, `created_at` | 原始文档（正文不入库，只留切块） |
| `kb_chunks` | `id`, `document_id`, `collection_id`, `chunk_index`, `text`, `dims`, `embedding` | 向量为 L2 归一化后的 f32 LE BLOB |

检索为按集合的暴力余弦扫描（点积）。目标规模是几万块以内；后续可用 `sqlite-vec` 替换扫描而不改 API。

## 5. HTTP API

### 5.1 管理面（`/control/kb/*`，Bearer 配对令牌）

| 方法 | 路径 | 说明 |
|---|---|---|
| GET/POST | `/control/kb/collections` | 列出 / 创建集合（`name` 必填；`embedding_model` 可省略 / `""` / `"auto"` 自动选默认嵌入模型） |

默认嵌入模型与本地嵌入节点配置（`~/.bicycle/config.toml`）：

```toml
[kb]
embedding_model = "bge-m3-q4_k_m"      # 短期内固定默认向量模型
auto_download_embedding_model = true
local_embedding = true
```
| DELETE | `/control/kb/collections/{id}` | 删除集合及其文档、切块 |
| GET/POST | `/control/kb/collections/{id}/documents` | 列出 / 入库文档（`name`, `content`） |
| POST | `/control/kb/collections/{id}/search` | 只做检索（`query`, `top_k`），用于 UI 预览与调参 |
| DELETE | `/control/kb/documents/{id}` | 删除文档及其切块 |

### 5.2 问答面（`/v1/kb/query`，API key）

```json
{
  "model": "qwen2.5-7b-instruct-q4_k_m",
  "collection_id": "kb_9f2c…",
  "query": "年假有几天？",
  "top_k": 4,
  "max_tokens": 512,
  "temperature": 0.2,
  "instructions": "回答时优先引用制度条款。"
}
```

响应：

```json
{
  "answer": "员工每年享有 10 天带薪年假 [1]。",
  "citations": [
    {
      "index": 1,
      "chunk_id": 12,
      "document_id": "doc_…",
      "document_name": "员工手册.md",
      "chunk_index": 0,
      "score": 0.83,
      "text": "员工每年享有 10 天带薪年假。"
    }
  ],
  "usage": { "prompt_tokens": 980, "completion_tokens": 42 },
  "model": "qwen2.5-7b-instruct-q4_k_m"
}
```

引用契约：

- 提示词要求模型在事实句末标 `[n]`；
- 路由端只返回回答真正引用的来源；回答没有标注时返回全部检索结果，便于调用方展示"模型看过什么"；
- 检索为空时返回 200 + 空 `answer`/`citations`，不浪费一次生成。

## 6. 当前限制

- 只支持纯文本 / Markdown；PDF、DOCX 需要先转换；
- 单文档受 `[api] max_body_mb`（默认 16MB）限制；
- 检索为按集合的暴力扫描；已融合 BM25（向量 0.7 / 关键词 0.3）并对原文短语命中加分，但还没有 cross-encoder rerank，几万块以上建议换 `sqlite-vec`；
- 工具调用已在 `/v1/chat/completions` 落地（Phase 0），KB 问答面接入工具是下一步；
- `/v1` 与 `/control` 按设计是明文 HTTP，生产部署需反向代理加 TLS；
- 桌面端已有知识库页面（集合管理、文档入库 / 删除、检索预览、文件选择），带引用的问答在聊天页；命令行示例仍是 `examples/kb_assistant.py`。

## 7. 工具调用与 Agent 循环

> 现状：router 已不再在服务端执行工具，只把模型输出转换成 OpenAI / Anthropic 的 tool 调用；执行循环在独立的 [`bicycle-llm`](../crates/llm) crate，见 [llm-agent.md](llm-agent.md)。

工具是"助手"变成"agent"的分界线。worker 协议支持 GBNF（`GenerateRequest.grammar_gbnf`），因此可以用约束式信封表达工具调用：

1. 把工具 schema 转成 GBNF，约束模型输出
   `{"tool": "query_tickets", "arguments": {"status": "open"}}`；
2. 路由端解析、校验参数、执行工具（本地函数或 MCP server）；
3. 工具结果作为 `tool` 消息回填，继续生成，最多 N 轮；
4. 全程写入审计日志（谁、何时、调用了什么、参数与结果摘要）。

首批工具：

| 工具 | 用途 | 权限 |
|---|---|---|
| `read_file` | 读取工作区内的文档（可按会话选目录） | 只读，限于工作区或已授权的外部目录（`[agent] workspace_roots` 或会话页 `+` 添加） |
| `write_file` | 生成报告 / 导出回答 | 写入单独的输出目录 |
| `query_tickets` | 查询工单系统（先用 SQLite 模拟） | 只读 |

### 小模型路由（第一版已落地）

请求带 `"model": "auto"` 时，路由端先让 `[routing] classifier_model` 做一次短分类（GBNF 约束到 6 个意图标签之一，默认最多 8 token），分类模型不可达时退化为关键词启发式；意图再按 `[[routing.rules]]` 映射到执行模型，节点选择仍交给 `scheduler`（模型匹配 → 健康度 → 会话亲和 → 负载）。

- 支持面：`/v1/chat/completions` 与 `/v1/kb/query`；具体模型 id 原样透传，不受影响；
- 配置：`[routing] enabled / classifier_model / default_model / rules`，规则可带 `device` 指定优先节点（不可用时自动回退到正常调度），见 `examples/config.toml`；
- 对比：`kb_eval --route` 用同一评测集跑路由版本，报告记录每个用例实际使用的模型与 token 数，可直接和不带 `--route` 的直出结果比较质量 / 延迟 / 成本；
- 尚未做：按数据并行度动态重排节点。

## 8. 评测集（`evals/kb`）

金标准集 `evals/kb/dataset.json` 配一份虚构公司的制度语料，用来回答"换模型或换检索策略后到底变好了没有"：

- 用例：14 个可回答问答（带金标准文档 + 原文片段）、4 个语料无法回答的拒答、6 个工具选择（含"不该调用工具"）、2 个真正执行工具并校验最终答案的用例（含一次预期的工具失败）；
- 指标：recall@1 / recall@k、答案要点、引用文档正确率、引用精确率、拒答正确率、工具选择 / 参数 / 执行正确率、工具结果与最终答案要点，以及请求延迟、SSE 首 token 时间（TTFT）与 tok/s；
- 跑法：与 `kb_e2e` 相同的 loopback worker 夹具做冒烟，`--base-url` 指向真实路由端跑基线；报告汇总到 `target/kb-eval/report-<mode>[-<label>].{json,md}`。

```sh
cargo test -p bicycle-router --test kb_eval -- --gate
cargo test -p bicycle-router --test kb_eval -- --route --gate   # 走 [routing] 策略
cargo test -p bicycle-router --test kb_eval -- \
  --base-url http://127.0.0.1:8443 --control-token "$TOKEN" --api-key "$KEY" \
  --chat-model qwen2.5-7b-instruct-q4_k_m --embedding-model bge-small-zh \
  --label baseline --gate
```

用例格式与扩充方法见 `evals/kb/README.md`。Mock 模式下 `answer_terms` / 引用 / 工具指标必然很低（固定回复），它只用于验证评测管线与召回基线；质量数字以真实模型运行结果为准。

## 9. 商业化注意事项

| 主题 | 要求 |
|---|---|
| 数据合规 | 全链路本地；提供审计日志、按集合的访问控制、备份/清理说明 |
| 传输安全 | 生产必须 TLS（反代或内置），当前明文只适合可信内网 |
| 模型许可证 | 入库前校验 manifest 的 `license`，避免分发不可商用模型 |
| 引用准确性 | 建立评测集：召回率、引用正确率、拒答率，每次换模型都回归 |
| 可解释性 | 回答必须能展开到原文片段（已支持），医疗/法律场景尤其重要 |
| 部署 | 一键安装、开机自启、升级通道、日志与诊断包 |

## 10. 里程碑

| 阶段 | 内容 | 验收 |
|---|---|---|
| M1（已完成） | 集合/文档管理、切块、嵌入、检索、带引用回答 | `kb_e2e` 全链路通过 |
| M2 | 桌面 UI：集合管理、文档上传、检索预览、问答引用展开 | 不写命令行跑通入库 → 问答 |
| M3 | 工具调用：`read_file` / `write_file` / `query_tickets` + 审计 | 路由端 `read_file` / `kb_search` 与审计已落地；`query_tickets` 与 UI 待做 |
| M4 | 评测与调优：评测集、混合检索、rerank | 评测集与运行器已落地（`evals/kb`）；混合检索 + 短语重排已实现，真实模型基线与 cross-encoder rerank 待做 |
| M5 | 商业封装：TLS、权限、安装器、许可证检查 | 可在客户内网交付 |
