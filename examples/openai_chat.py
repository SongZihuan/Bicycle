#!/usr/bin/env python3
"""用 OpenAI SDK 调用 Bicycle 的 OpenAI 兼容接口。

准备:
    pip install openai

环境变量（都有默认值）:
    BICYCLE_BASE_URL  默认 http://127.0.0.1:8443/v1
    BICYCLE_API_KEY   在 PC 控制台「API 密钥」页创建的 key（sk-bicycle-...）
    BICYCLE_MODEL     指定模型；默认取 /v1/models 返回的第一个

运行:
    python examples/openai_chat.py "你好，介绍一下你自己"
"""

import os
import sys

from openai import OpenAI

client = OpenAI(
    base_url=os.environ.get("BICYCLE_BASE_URL", "http://127.0.0.1:8443/v1"),
    api_key=os.environ.get("BICYCLE_API_KEY", "sk-bicycle-..."),
)


def pick_model() -> str:
    """优先用环境变量，否则用路由端当前可用的第一个模型。"""
    if model := os.environ.get("BICYCLE_MODEL"):
        return model
    models = client.models.list()
    if not models.data:
        raise SystemExit("路由端没有可用模型：请先让设备在线并加载模型。")
    return models.data[0].id


def main() -> None:
    prompt = " ".join(sys.argv[1:]) or "你好，用一句话介绍你自己。"
    model = pick_model()
    print(f"model: {model}\n")

    stream = client.chat.completions.create(
        model=model,
        messages=[{"role": "user", "content": prompt}],
        stream=True,
    )
    for chunk in stream:
        if chunk.choices and chunk.choices[0].delta.content:
            print(chunk.choices[0].delta.content, end="", flush=True)
    print()


if __name__ == "__main__":
    main()
