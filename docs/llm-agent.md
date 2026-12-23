# LLM / Agent 模块

> 目标：把 `router` 里的 agent 能力抽成可独立运行的 `bicycle-llm`，router 只负责
> 对外提供 OpenAI / Anthropic 兼容 API，agent 通过 provider API 访问模型。

## 1. Crate 命名与边界

推荐：

| 层 | 名称 | 作用 |
|---|---|---|
| 仓库路径 | `crates/llm` | 独立开发、独立测试 |
| package | `bicycle-llm` | workspace 依赖名 |
| library target | `bicycle_llm` | router 依赖的 **llm-core** 边界 |
| binary target | `bicycle-llm` | 独立启动的 CLI / 后续服务入口 |

一个 package 同时提供 `lib.rs` 与 `main.rs`，满足「既能作为库，也能独立启动」。
如果以后需要严格的物理隔离，再拆成：

```text
crates/llm-core/   # bicycle-llm-core：纯库，router 只依赖它
crates/llm/        # bicycle-llm：bin + 运行时装配，依赖 llm-core
```

当前阶段不必拆两个 crate：`bicycle_llm` 这个 library target 就是 core 边界，
router 可以通过 `bicycle-llm = { path = "../llm" }` 依赖它，再
`tokio::spawn` 一个 `AgentRuntime::spawn(...)` 即可。

### 依赖方向

```text
                 OpenAI / Anthropic 兼容 HTTP
 desktop ──┐                 ▲
           ├── router ───────┘（对外只暴露 provider API）
           │      │
           │      └── bicycle-llm（lib）
           │              │
           └──────────────┴── bicycle-llm（bin）
```

`bicycle-llm` **不依赖 router 的内部状态**：不引用 `AppState`、`SessionStore`、
`InferenceContext` 或 worker 链路。router 嵌入它时只传：

- provider 端点、API key、模型名；
- workspace 根目录；
- 上下文预算、工具轮数等运行时参数。

这样 standalone 模式可以指向任意 OpenAI / Anthropic 兼容服务，router 模式则指向
本机 `/v1`。

## 2. 为什么小模型需要不同的上下文工程

端侧 1.5B～7B 模型的可用上下文和注意力都有限。把 192 行 Markdown 或整个
`read_file` 结果一次性塞进去，常见结果是：

- prompt 超长，prefill 慢，首 token 超时；
- 关键指令被长文件淹没，模型答非所问；
- 工具输出越来越大，后面几轮没有空间；
- 一次回答多个问题，错误无法定位。

因此上下文不是「聊天记录」，而是需要调度的资源。`bicycle-llm` 用三层模型：

```text
┌──────────────────────────────── prompt ────────────────────────────────┐
│ 固定层：system + 工具协议 + 当前目标（pinned）                           │
│ 摘要层：历史摘要（旧对话压缩后的稳定事实）                               │
│ 工作层：最近若干轮 + 本轮工具证据（按预算从新到旧装入）                    │
└────────────────────────────────────────────────────────────────────────┘
              │ 放不下
              ▼
┌────────────────────── 证据仓库（不进 prompt） ─────────────────────────┐
│ 完整工具输出 / 长文件窗口 / 原始长输入，按 id 可再次读取                 │
└────────────────────────────────────────────────────────────────────────┘
```

### 2.1 硬预算

- `ContextBudget` = 模型窗口 − 预留输出 − 安全余量。
- token 估算不依赖具体 tokenizer：CJK 按 1 字 ≈ 1 token，其他文本约 4 字符 ≈
  1 token；宁可高估。
- 每次 provider 调用前都重新 `prepare()`，而不是只在请求开始时裁剪一次。

### 2.2 分段而不是截断

- 长文本按段落 → 换行 → 句子 → 字符边界依次回退，切成带**原始行号**的窗口。
- 窗口之间有重叠，避免答案正好落在切口。
- 文件读取工具返回 `start_line/end_line/total_lines/next_start_line`，模型可以继续读。
- `outline_file` 先给结构，`search_file` 定位行，再 `read_file` 只读相关窗口。

### 2.3 工具输出只进证据仓库

`read_file`、MCP、搜索的结果先写入 `ObservationStore`；prompt 里只放：

```text
【工具结果：read_file】
<前 N 个 token 的预览>
（完整输出：obs-12，可用 read_observation 工具读取）
```

这样一次大输出不会挤掉后续轮次，也不会让模型反复「读完整文件」。

### 2.4 历史摘要

被预算淘汰的旧消息（以及旧摘要）通过一次 map-reduce 压缩成新摘要，保留：

- 用户目标与约束；
- 已确认事实、文件名、行号；
- 工具结论；
- 未解决问题。

摘要本身也被限制在 prompt 的约 1/3，避免摘要反过来吃掉当前任务。

### 2.5 分层 map-reduce

对超大输入（文件问答、长用户输入、历史压缩）使用：

```text
map:    每个窗口 → 只提取与问题相关的事实（带行号）
merge:  多段摘录 → 去重、合并（直到放得下）
reduce: 摘录 + 问题 → 最终回答（要求引用行号）
```

map 阶段不要求模型「一次答对」，只要求它做一个局部、可验证的小任务；最终答案
由 reduce 阶段基于带行号的摘录生成。这就是让小模型也能处理大文件的关键。

### 2.6 单步工具循环

- 一轮只做一个决定：调用一个工具，或 final。
- 工具调用用固定 JSON envelope，OpenAI / Anthropic 两个 provider 都能用。
- 最后一轮的工具调用**不执行**，原样交还调用方，避免副作用执行两次。
- 工具失败作为文本回填，而不是终止整个 run。

## 3. 代码结构

```text
crates/llm/
├── Cargo.toml
└── src/
    ├── lib.rs                 # 库入口 / 公开 API
    ├── main.rs                # bicycle-llm CLI（独立启动）
    ├── runtime.rs             # RuntimeConfig、AgentRuntime::spawn
    ├── mcp.rs                 # stdio MCP client + McpTools（Toolset）
    ├── provider/
    │   ├── mod.rs             # ChatProvider、Message、Usage、ProviderConfig
    │   ├── openai.rs          # 基于 async-openai 的 /v1/chat/completions
    │   └── anthropic.rs       # 基于官方 anthropic SDK 的 /v1/messages
    ├── context/
    │   ├── budget.rs          # token 估算、ContextBudget
    │   ├── chunk.rs           # 带行号的重叠分段
    │   ├── manager.rs         # 工作集、淘汰、摘要
    │   └── observation.rs     # 工具输出证据仓库
    ├── agent/
    │   ├── tools.rs           # envelope、工具 schema、ToolPolicy、解析
    │   └── loop.rs            # Agent、Toolset、deep_read、map-reduce
    └── workspace.rs           # 沙箱文件访问、窗口读取、outline、search，
                               # 以及 router 控制面复用的路径解析/目录选择
```

`Toolset` 是嵌入方的扩展点：内置文件工具先处理，未知工具名交给嵌入方
（MCP、知识库、审计包装器等）。`McpTools` 和 `(A, B)` 组合实现已经内置。

## 4. Router 接入方式

目标形态（当前 router 已共享 context/tools/workspace，尚未启动内嵌 agent）：

router 不需要把 agent 的内部实现搬进来，只需：

```rust
let runtime = bicycle_llm::AgentRuntime::new(bicycle_llm::RuntimeConfig {
    provider: bicycle_llm::ProviderConfig::new(
        bicycle_llm::ProviderKind::OpenAi,
        format!("http://127.0.0.1:{}", config.port),
        model_id,
    )
    .with_api_key(/* router 的 API key */),
    agent: bicycle_llm::AgentOptions {
        budget: bicycle_llm::ContextBudget::new(config.worker.default_ctx as usize, 1024),
        ..Default::default()
    },
    workspace: config.data_dir.join("workspace"),
});

let handle = runtime.spawn(prompt); // tokio::spawn inside
```

如果 router 需要流式事件，用 `Agent::with_events` 接一个
`tokio::sync::mpsc::UnboundedReceiver<AgentEvent>`，再把事件映射成现有的 SSE。

### 迁移进度

1. **已完成：上下文层**。router 在回放历史前用 `bicycle_llm::context` 做 token
   预算裁剪；`read_file` 的窗口实现由独立 crate 提供。
2. **已完成：移除 router 的 agent 执行器**。`agent/host.rs`、`agent/runner.rs`
   已删除，`/v1` 不再在服务端执行工具，`auto_execute_tools` 只是兼容字段。
3. **已完成：MCP / workspace / policy / 工具信封 / GBNF / 档案模型迁入 llm**。
   router 对它们的引用变成 `bicycle_llm` 的 re-export；`McpTools` 可以把 MCP
   直接挂到独立 agent。router 的 `agent` 模块已删除，档案存储移到
   `control/agents`。
4. **控制面收尾**：`/control/audit` 与 `/control/mcp` 已移除；`AgentProfile`
   模型和 SQLite `AgentStore` 也迁入 llm（`store` feature），router 只保留
   `/control/agents` HTTP 适配器和会话上的 `agent_id` 元数据。
5. **下一步**：在 router 侧实现 `Toolset` 适配器包装 KB，再由
   `AgentRuntime::spawn` 启动完整 agent；之后可把 `/control/agents` 和桌面端
   agent selector 一并迁到独立 llm 服务（或删除）。

### 决策：Agent Profile 先保留为 UI preset

`AgentProfile` 模型与 SQLite `AgentStore` 已在 `bicycle-llm`（`store` feature），
但 `/control/agents` HTTP 适配器和会话 `agent_id` 元数据暂时留在 router，原因是：

- 桌面端已有档案选择器与 CRUD 页面；
- 独立 llm 目前没有自己的 HTTP 控制服务；
- router 推理路径已经不读取档案，保留它不会造成 agent 逻辑耦合。

等 `bicycle-llm` 提供控制 API 后，再把这两个端点与桌面 selector 一起迁走。

## 5. 独立运行

```bash
# OpenAI 兼容端点（默认 http://127.0.0.1:8443）
bicycle-llm --provider openai --model phi-4-mini-instruct-q4_k_m "你好"

# Anthropic 兼容端点
bicycle-llm --provider anthropic --base-url http://127.0.0.1:8443 \
  --model phi-4-mini-instruct-q4_k_m "你好"

# 对大文件提问：自动 outline / 分段 / map-reduce
bicycle-llm --read android-app.md "这个文件讲了什么？"

# 交互模式
bicycle-llm
```

也可以全部用环境变量：

```text
BICYCLE_LLM_PROVIDER=openai
BICYCLE_LLM_BASE_URL=http://127.0.0.1:8443
BICYCLE_LLM_API_KEY=sk-...
BICYCLE_LLM_MODEL=phi-4-mini-instruct-q4_k_m
BICYCLE_LLM_WORKSPACE=.
BICYCLE_LLM_CONTEXT=8192
BICYCLE_LLM_MAX_OUTPUT=512
BICYCLE_LLM_MAX_ROUNDS=4
BICYCLE_LLM_MCP_CONFIG=./mcp.toml
```

## 6. 当前边界与后续

已实现：

- OpenAI / Anthropic 两种 provider 的聚合调用与 SSE 流式调用；
- Anthropic 原生 `tool_use`（含流式 input JSON）折叠为 agent envelope；
- token 预算、工作集淘汰、摘要、证据仓库；
- 带行号的重叠分段、文件窗口、outline、search；
- 单步工具循环、长输入分级压缩、文件 map-reduce 问答、坏信封修复轮；
- `Toolset` 扩展点、MCP client 与 `McpTools`、MCP 配置加载；
- 共享 workspace 沙箱、`ToolPolicy`、工具信封与 GBNF grammar；
- `AgentProfile` / `AgentInput` 预设模型与可选 SQLite `AgentStore`（`store` feature）；
- lib + bin、`AgentRuntime::spawn`、CLI；
- router 接入：历史 token 预算、移除 router 的 agent 执行循环。

尚未做（下一步）：

- router 侧 KB 的 `Toolset` 适配器；
- router 用 `AgentRuntime::spawn` 启动完整 agent，并把事件映射成 SSE；
- 把 `/control/agents` 与会话 `agent_id` 迁到独立 llm 服务，或删除桌面 selector；
- 跨进程会话持久化（standalone 目前是内存会话；router 继续用 `sessions.db`）。
