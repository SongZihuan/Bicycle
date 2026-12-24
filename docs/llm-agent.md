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

#### 写 / 编辑工具（默认关闭，需档案显式授权）

只读与记忆工具（`outline_file`、`search_file`、`read_file`、`list_dir`、`list_tree`、
`read_observation`、`recall_context`）默认全部可用（含目录树 `list_tree`，一次看多级结构，
省去逐层 `list_dir` 的工具轮次）。变更文件系统状态的工具按权限分三层：

| 层级 | 工具 | 开放条件（`allowed_tools`） |
|---|---|---|
| 只读（默认） | `outline_file`、`search_file`、`read_file`、`list_dir`、`list_tree`、`read_observation`、`recall_context` | 默认开放；`allowed_tools` 非空时需在其中（或 `"*"`） |
| 普通写入/目录 | `write_file`、`edit_file`、`make_dir`、`move_file` | 需显式点名工具名或 `"*"`；空列表不开放 |
| 破坏删除 | `delete_file` | **必须显式写 `"delete_file"`**；连 `"*"` 都不自动放行；`denied_tools` 始终优先否决 |

- `edit_file(path, old_text, new_text, replace_all?)`：面向小模型的精确子串替换（不用 unified diff，
  也不靠行号偏移）。`old_text` 默认必须在文件中**唯一匹配**，0 处或多处都返回中文纠错指引，让模型
  先 `read_file` 看原文或补充上下文；`new_text=""` 合法（删除该片段）。
- `write_file(path, content, append?)`：新建或整文件覆盖（自动创建父目录），`append=true` 追加（适合
  分段写长文件）；`content=""` 可创建空文件。
- `make_dir(path)`：创建目录（含父目录，幂等）；`move_file(from, to, overwrite?)`：移动或重命名
  文件/目录，目标已存在默认拒绝覆盖（文件可设 `overwrite=true`，目录目标已存在一律要求换名）。
- `delete_file(path)`：仅删除**单个文件或空目录**（拒绝工作区根目录），非空目录报错并引导先查看；
  **绝不递归删除**，不提供 `rm -rf` 能力。
- 参数容错：文件工具的 `path` 兼容 `file_path` / `filename` 别名，`old_text` 兼容 `old_string` /
  `old_str`，`new_text` 兼容 `new_string` / `new_str`；`move_file` 的 `from`/`to` 兼容
  `source`/`path` 与 `destination`/`new_path`。
- 工作区自描述过滤配置（`.bicycleignore`）：`Workspace::open` / `open_with_config` 首次打开目录时自动在
  根目录生成 `.bicycleignore`（gitignore 风格，默认包含 `node_modules/`、`target/`、`build/`、`dist/`、
  `.git/`、`vendor/`、`Pods/`、`.venv/` 等常见依赖/构建目录与 `*.min.js`、`*.map` 大文件模式），并支持
  目录规则（`name/`）、文件名通配（`*.log`、`secret?.txt`）、根锚定（`/root_only/`）与 `!` 反选
  （如 `!important.log`）。命中规则的路径在所有模型工具（`list_dir`/`list_tree` 直接不展示，
  `read_file`/`search_file`/`outline_file`/`write_file`/`edit_file`/`make_dir`/`move_file`/`delete_file`
  直接拒绝并返回命中规则名）生效；用户删掉某条默认规则即可放开对应目录。UI 文件浏览等自由函数不受此
  过滤限制。
- 工作区 AI 规则配置（标准 `AGENTS.md`）：首次打开工作区且没有 `AGENTS.md`（也没有兼容备选 `AGENT.md`）
  时自动生成模板文件（默认模板全部包在 `<!-- ... -->` 注释里，未填写时注入 0 token）。Agent 构建
  system prompt 时自动读取并注入有效规则正文（自动剔除 HTML 注释块、按 `agents_rules_max_tokens`
  默认 800 tokens 截断），兼容 Codex 等工具的 AGENTS.md 规范；已有 `AGENTS.md` 绝不覆盖。PC 会话缓存
  指纹纳入 `.bicycleignore` 与 `AGENTS.md` 内容哈希，修改配置文件后下一条消息自动重建 Agent 生效。
- 会话内 `/init` 指令（TUI 与 PC 会话均支持）：输入 `/init` 会先用确定性代码扫描工作区目录树（已过滤依赖/产物目录）
  与工程清单（`Cargo.toml`/`package.json`/`go.mod`/`pyproject.toml`/`Makefile`/`README.md` 的脚本与命令），
  再让模型单次生成精简的中文 `AGENTS.md` 草稿；模型报错、超时截断或返回信封 JSON 时自动回退为基于扫描事实
  的本地模板，保证稳定产出真实规则。`AGENTS.md` 不存在或仍是无效注释模板时直接写入；已有实质正文时不覆盖，
  发送 `/init force`（或 `/init --force`、`/init -f`）才会覆盖。写入后当前活跃会话会立即重载工作区配置并替换
  pinned system prompt 中的规则段，无需重开会话；TUI 和 PC 会话都会把这次交互记入上下文与持久历史。
- Rust 层配置接口：`WorkspaceConfig { ignore_patterns, agents_rules, agents_rules_max_tokens }` 支持
  `WorkspaceConfig::default()`、`Workspace::open_with_config(root, defaults)` 自定义默认配置，以及
  `workspace.set_config(...)` 运行时即时替换规则。
- 安全与上下文保护：仅限工作区相对路径（拒绝 `..`、绝对路径及指向工作区外的符号链接），覆盖写采用
  临时文件原子替换，单文件上限 256 KiB、单次参数上限 128 KiB；工具回执只返回简短摘要 + 局部预览，
  不把整份文件塞回上下文。不提供 Shell 命令执行工具，避免小模型执行不可控指令。
- 截断与收尾：若输出因 `max_tokens` 截断导致信封未闭合，重试提示会明确引导模型用 `write_file`
  分段 `append=true` 或 `edit_file` 小步修改；`finalize_after_tools = true`（PC 端会话已开启）时，
  最后一轮工具仍会执行并追加一次总结生成，避免用户看到空白答复。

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

### 2.7 自动重试策略

会话里的单次模型调用遇到**瞬时故障**会自动重试（默认最多重试 **3 次**，即含首次最多 4 次尝试），
不需要用户手动整轮重来，也不会重复执行已经完成的工具：

- **会重试的错误**：网络传输错误、HTTP `408/409/425/429/500/502/503/504`（超时、限流、网关/上游过载）、
  流式响应中断（含未收到 `Finished` 就断流）。
- **不重试的错误**：参数/协议错误（400 等）、鉴权失败、模型不存在（404）、上下文超限、空请求等业务错误；
  以及工具本身返回失败（工具失败已作为证据回填给模型自行修正）。
- **防重复原则**：只有当本次模型调用**还没有向用户输出任何正文**（`TokenDelta` 为空）时才重试。
  因此工具调用轮、prefill/首 token 超时、连接失败都能安全自动重试；一旦正文已经流式展示给用户，
  断流不会重试拼接，而是保留已输出内容并标记错误，交给用户手动重试。
- **退避与可见性**：指数退避 `1s → 2s → 4s`（封顶 8s）。每次重试会发出 `AgentEvent::Retrying`
  与 `SessionEvent::Retrying`，并作为一条「自动重试」步骤写入消息持久化链路 `tool_trace`：
  执行中链路实时展示，成功后自动收起，失败/部分回复保持展开。
- **配置**（router TOML `[agent]` 段）：`max_retries = 3`、`retry_base_delay_ms = 1000`、`retry_max_delay_ms = 8000`；
  `RetryPolicy` 也可直接在 `AgentOptions.retry` 上调整。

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
   已删除，`/v1` 不再在服务端执行工具；`auto_execute_tools` 扩展字段也已按上游 SDK 请求类型移除（作为未知键忽略）。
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

## 4.5 SLM 级联：路由器 → SLM 执行 → 验证器 → 失败升级 LLM

针对端侧小模型「直接上工具循环容易漏参数、重复无效调用或产出坏 JSON」的问题，核心层提供
一条可复用的级联流水线（默认不开启升级目标时保持原有单模型行为）：

```text
auto / slm_model
       │
       ▼
  路由器选定 SLM（session 的 model_id 或 routing.slm_model）
       │
       ▼
  SLM 执行（GBNF 约束信封 + 每个工具独立的 arguments JSON Schema + 预算上下文）
       │
       ▼
  确定性验证器（agent/verify.rs，0 额外模型调用）
  ├─ 通过：把缓冲的最终文本一次性发出并返回（流式文本与持久化结果严格一致）
  └─ 失败：把失败原因 + 执行概况写入 ephemeral 交接说明，切换到目标 LLM 继续本轮
           （ingest_input / recall / 上下文证据保留，不重复追加用户输入；
            升级后还有独立工具轮次预算，后置摘要仍回到便宜的 SLM 执行）
```

- **模块划分**：`agent/verify.rs`（`VerifierPolicy`、`TurnMetrics`、`verify_outcome`、
  `handoff_prompt`）只负责检测与生成中文交接原因；`agent/escalate.rs`（`EscalationPolicy`）
  只负责目标序列、`max_escalations` 与去重（避免 A→B→A 循环）；`agent/loop.rs` 负责把两者
  串进 `run_cascade` 并通过 `CompletionRequest.model` 切换本次尝试的模型。
- **防重复流式输出**：只要本轮还有可用升级目标，SLM 候选答案的 `TokenDelta` 会先缓冲而不
  发往 UI；验证通过或不再可升级时才一次性 flush。因此即使 SLM 先输出了半截坏信封，UI 也
  只会看到最终通过验证的答案。非长度截断的未闭合信封在缓冲模式下会先走格式修复预算。
- **GBNF 参数级约束**：`tool_envelope_grammar` 不再对所有工具共用泛型 `json-value`，而是
  为每个工具生成独立的参数规则（由 `parameters` JSON Schema 编译，缺 required 或类型错误
  在采样阶段就被屏蔽），修复了 `SchemaBuilder` 末尾少空格导致 `s0ws` 粘连、`InvalidGrammar`
  的潜在 bug；无工具时退化为纯 `final` 规则。
- **Provider 要求**：模型切换通过 `CompletionRequest.model` 传递。`HttpProvider`（OpenAI /
  Anthropic）天然按 `request.model` 发送；router 的 `WorkerChatProvider` 也已改为优先采用
  非空 `request.model`（worker 端 KV 复用同时校验 `session_id` 与 `model_id`，切换安全）。
- **Router 配置与事件**：在 `[routing]` 中设置 `slm_model` 与 `escalation_model` 即开启会话
  级联（无需 `enabled = true`）。`"auto"` 会话与显式选择 `slm_model` 的会话都会自动挂上升级
  策略；升级发生时发出 `AgentEvent::Escalating` / `SessionEvent` `type: "escalating"`，并写入
  消息 `tool_trace`（步骤名「模型升级」），桌面端工具轨迹实时与历史回放均可见。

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
