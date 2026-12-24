#!/usr/bin/env python3
"""局域网私有知识库助手：入库 → 检索 → 带引用的回答。

只用标准库（urllib），不需要额外依赖。

环境变量（都有默认值）:
    BICYCLE_BASE_URL        默认 http://127.0.0.1:8443
    BICYCLE_PAIRING_TOKEN   ~/.bicycle/pairing.json 里的 token（/control/* 用）
    BICYCLE_API_KEY         控制台「API 密钥」页创建的 key（/v1/* 用）
    BICYCLE_MODEL           回答用的聊天模型；默认取 /v1/models 第一个
    BICYCLE_EMBED_MODEL     入库用的嵌入模型；默认同 BICYCLE_MODEL

运行:
    python examples/kb_assistant.py docs/model-lifecycle.md "手机端如何做模型切换？"
"""

import json
import os
import sys
import urllib.request

BASE = os.environ.get("BICYCLE_BASE_URL", "http://127.0.0.1:8443").rstrip("/")
CONTROL_TOKEN = os.environ.get("BICYCLE_PAIRING_TOKEN", "")
API_KEY = os.environ.get("BICYCLE_API_KEY", "")


def call(method: str, path: str, body=None, control=False):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(BASE + path, data=data, method=method)
    request.add_header("Content-Type", "application/json")
    token = CONTROL_TOKEN if control else API_KEY
    if token:
        request.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(request) as response:
            return json.loads(response.read() or b"null")
    except urllib.error.HTTPError as error:
        raise SystemExit(f"{method} {path} -> {error.code}: {error.read().decode()}")


def pick_model() -> str:
    if model := os.environ.get("BICYCLE_MODEL"):
        return model
    models = call("GET", "/v1/models")["data"]
    if not models:
        raise SystemExit("路由端没有可用模型：请先让设备在线并加载模型。")
    return models[0]["id"]


def main() -> None:
    if len(sys.argv) < 3:
        raise SystemExit(__doc__)
    path, question = sys.argv[1], " ".join(sys.argv[2:])
    model = pick_model()
    embed_model = os.environ.get("BICYCLE_EMBED_MODEL", model)

    with open(path, encoding="utf-8") as file:
        content = file.read()

    collection = call(
        "POST",
        "/control/kb/collections",
        {"name": os.path.basename(path), "embedding_model": embed_model},
        control=True,
    )
    print(f"collection: {collection['id']}")

    document = call(
        "POST",
        f"/control/kb/collections/{collection['id']}/documents",
        {"name": os.path.basename(path), "content": content},
        control=True,
    )
    print(f"ingested:   {document['name']} ({document['chunk_count']} chunks)\n")

    answer = call(
        "POST",
        "/v1/kb/query",
        {
            "model": model,
            "collection_id": collection["id"],
            "query": question,
            "top_k": 4,
        },
    )
    print(answer["answer"])
    if answer["citations"]:
        print("\n引用:")
        for citation in answer["citations"]:
            preview = citation["text"][:60].replace("\n", " ")
            print(
                f"  [{citation['index']}] {citation['document_name']} "
                f"#片段{citation['chunk_index']} (score {citation['score']:.3f}) "
                f"{preview}…"
            )


if __name__ == "__main__":
    main()
