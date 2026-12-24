#!/usr/bin/env python3
"""多轮工具调用 demo agent：在本地执行工具，模型只负责决策。

这是 Phase 0 的验收脚本：模型通过 Bicycle 的 /v1/chat/completions 发起
tool_calls，脚本执行工具、把结果回填，循环直到模型给出最终回答。

准备:
    pip install openai

环境变量（都有默认值）:
    BICYCLE_BASE_URL         默认 http://127.0.0.1:8443/v1
    BICYCLE_API_KEY          在 PC 控制台「API 密钥」页创建的 key
    BICYCLE_MODEL            指定模型；默认取 /v1/models 第一个
    BICYCLE_AGENT_WORKSPACE  工具可访问的目录，默认当前目录

运行:
    python examples/tool_agent.py "看看 README.md 里项目是做什么的"
"""

import json
import os
import sys
from pathlib import Path

from openai import OpenAI

client = OpenAI(
    base_url=os.environ.get("BICYCLE_BASE_URL", "http://127.0.0.1:8443/v1"),
    api_key=os.environ.get("BICYCLE_API_KEY", "sk-bicycle-..."),
)
WORKSPACE = Path(os.environ.get("BICYCLE_AGENT_WORKSPACE", ".")).resolve()
MAX_ROUNDS = 6
MAX_FILE_CHARS = 4000

TOOLS = [
    {
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "读取工作区内的一个文本文件",
            "parameters": {
                "type": "object",
                "properties": {"path": {"type": "string", "description": "相对路径"}},
                "required": ["path"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "list_dir",
            "description": "列出工作区内一个目录的文件",
            "parameters": {
                "type": "object",
                "properties": {"path": {"type": "string", "description": "相对路径，默认 ."}},
            },
        },
    },
]


def workspace_path(relative: str) -> Path:
    """把相对路径限制在工作区内，防止 ../ 逃逸。"""
    candidate = (WORKSPACE / relative).resolve()
    if candidate != WORKSPACE and WORKSPACE not in candidate.parents:
        raise ValueError(f"路径越界：{relative}")
    return candidate


def run_tool(name: str, arguments: dict) -> str:
    try:
        if name == "read_file":
            path = workspace_path(arguments["path"])
            text = path.read_text(encoding="utf-8", errors="replace")
            if len(text) > MAX_FILE_CHARS:
                text = text[:MAX_FILE_CHARS] + "\n…（已截断）"
            return text
        if name == "list_dir":
            path = workspace_path(arguments.get("path", "."))
            entries = sorted(
                f"{entry.name}/" if entry.is_dir() else entry.name
                for entry in path.iterdir()
            )
            return "\n".join(entries) or "（空目录）"
        return f"未知工具：{name}"
    except Exception as error:  # 工具错误也回填给模型，让它自己纠正
        return f"工具执行失败：{error}"


def pick_model() -> str:
    if model := os.environ.get("BICYCLE_MODEL"):
        return model
    models = client.models.list()
    if not models.data:
        raise SystemExit("路由端没有可用模型：请先让设备在线并加载模型。")
    return models.data[0].id


def main() -> None:
    question = " ".join(sys.argv[1:]) or "列出当前目录，并总结 README.md 的内容。"
    model = pick_model()
    print(f"model: {model}\nworkspace: {WORKSPACE}\n")

    messages = [
        {
            "role": "system",
            "content": "你是一个会使用工具的助手。需要事实时先调用工具，不要猜测；"
            "拿到工具结果后再回答。",
        },
        {"role": "user", "content": question},
    ]

    for _ in range(MAX_ROUNDS):
        response = client.chat.completions.create(
            model=model,
            messages=messages,
            tools=TOOLS,
            tool_choice="auto",
        )
        message = response.choices[0].message
        messages.append(message.model_dump(exclude_none=True))

        if not message.tool_calls:
            print(message.content or "")
            return

        for call in message.tool_calls:
            arguments = json.loads(call.function.arguments or "{}")
            result = run_tool(call.function.name, arguments)
            print(f"[tool] {call.function.name}({arguments}) -> {result[:60]!r}")
            messages.append(
                {
                    "role": "tool",
                    "tool_call_id": call.id,
                    "content": result,
                }
            )

    raise SystemExit(f"超过 {MAX_ROUNDS} 轮仍未得到最终回答")


if __name__ == "__main__":
    main()
