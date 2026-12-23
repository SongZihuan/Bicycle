# KB 评测集（金标准 v1）

私有知识库助手的回归评测：同一份语料、同一组问题，换模型或换检索策略后比较指标，
回答"这次改动到底变好了没有"。

## 目录

```
evals/kb/
├── dataset.json          # 语料清单 + QA/拒答/工具选择用例
└── corpus/*.md           # 虚构公司的制度文档（入库语料）
```

## 用例类型

| 字段 | 类型 | 说明 |
|---|---|---|
| `qa[].gold_document` / `gold_snippet` | 检索金标准 | 片段必须能在该文档的切块中找到；用于 recall@k 与引用正确率 |
| `qa[].answer_terms` | 同义词组数组 | 每组至少命中一个词才算回答正确；比较时忽略空白与大小写 |
| `qa[].expect_refusal` | 拒答用例 | 语料无法回答的问题；回答需包含 `refusal_markers` 之一（或为空）才算正确 |
| `tool[].tools` | 工具表 | 该轮提供给模型的工具名（内置 `read_file` / `write_file` / `kb_search`） |
| `tool[].expected_tool` | 工具选择金标准 | `null` 表示应当直接回答、不调用工具 |
| `tool[].expected_arguments` | 参数金标准 | 每个键都必须出现，值按"包含"匹配（如 `query: "年假"` 匹配 "年假制度"） |
| `tool[].execute` | 真正执行工具 | `true` 时发 `auto_execute_tools` 请求，用审计记录校验执行，并把最终回答纳入评分 |
| `tool[].workspace` | 工作区夹具 | 用例执行前写入的文件（`路径: 内容`）；Mock 模式写进夹具目录，真实模式需 `--workspace <data_dir>/workspace` |
| `tool[].expected_tool_result_terms` | 工具结果金标准 | 审计记录里的工具输出必须包含每组同义词之一 |
| `tool[].expected_answer_terms` | 最终答案金标准 | 执行模型拿着工具结果写出的回答必须包含每组同义词之一 |
| `tool[].expect_tool_error` | 期望工具失败 | 审计记录的 `ok` 必须为 `false`（如文件不存在、权限拒绝） |

## 指标

- **recall@k**：金标准片段是否出现在检索 top-k 中（衡量嵌入 + 混合检索 + 重排）。
- **answer terms**：答案是否包含每组同义词中的至少一个。
- **citation doc accuracy**：返回的引用中是否至少有一条指向金标准文档且包含金标准片段。
- **citation precision**：指向金标准的引用数 / 全部引用数（答案不标注时路由端返回全部检索结果，会被自然惩罚）。
- **refusal accuracy**：应拒答的答成拒答，且不应拒答的没有拒答。
- **tool selection / arguments**：首个工具调用是否与金标准一致，参数是否满足要求。
- **tool execution**：审计记录里是否真的执行了该工具，成功/失败是否与期望一致。
- **tool result / answer terms**：工具输出与最终回答是否包含金标准要点（专抓"选对工具但忽略结果"）。
- **latency / TTFT / tok/s**：每次请求的墙钟延迟；工具选择走 SSE 时记录首 token 时间；吞吐由 worker 返回的 usage 估算。

## 运行

在仓库根目录：

```sh
# CI / 本机冒烟：loopback worker 夹具 + MockEngine（只对召回率设门槛）
cargo test -p bicycle-router --test kb_eval -- --gate

# 同一评测集走 [routing] 策略（"model": "auto"），与直出结果对比
cargo test -p bicycle-router --test kb_eval -- --route --gate

# 真实模型基线：对已启动的路由端跑（需要 /control 配对令牌与模型）
cargo test -p bicycle-router --test kb_eval -- \
  --base-url http://127.0.0.1:8443 \
  --control-token "$BICYCLE_PAIRING_TOKEN" \
  --api-key "$BICYCLE_API_KEY" \
  --chat-model qwen2.5-7b-instruct-q4_k_m \
  --embedding-model bge-small-zh \
  --label baseline --gate
```

报告写到 `target/kb-eval/report-<mode>[-routed][-<label>].json` 与同名 `.md` 文件；
`--out <path>` 可指定位置，`--keep` 保留评测用的知识库集合。
`--route` 的报告会记录每个用例实际执行的模型（`models_used`、逐用例 `model`）与 prompt/completion token 总数，作为质量、延迟和成本的对比输入；真实路由端需要先配置 `[routing]`（`examples/config.toml` 有示例），Mock 模式下所有意图都落到 mock 模型。

常用参数：`--top-k N`、`--min-recall 0.8`、`--min-citation 0.8`、
`--min-tool 0.8`、`--min-refusal 0.8`、`--min-answer 0.8`。

## 扩充用例

1. 新事实写进 `corpus/` 的文档（片段之间用空行分段，避免被切块拆开）；
2. 在 `dataset.json` 里加用例，`gold_snippet` 必须是原文的精确子串；
3. 用 `--min-recall` 之类的门槛把当前基线固定下来。

`execute: true` 的用例原本经过 router 的 agent loop 与审计；该执行循环已迁到
`crates/llm`，在独立 agent 接回评测之前，这些用例只用于检查管线。
Mock 模式固定回复不会调用工具，因此这些指标在 Mock 报告里必然很低。
真实模式跑执行用例时，`--workspace` 要指向路由端 `<data_dir>/workspace`，否则用例会被标记为 skipped。
