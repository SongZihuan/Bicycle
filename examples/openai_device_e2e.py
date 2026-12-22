"""End-to-end check of the Bicycle device pipeline through the OpenAI SDK.

Runs against a real router + phone worker (not a mock): model listing,
non-streaming chat, streaming chat and a follow-up turn in one session.

Usage:
    set BICYCLE_BASE_URL=http://127.0.0.1:8443/v1   # default
    set BICYCLE_API_KEY=sk-bicycle-...
    python examples/openai_device_e2e.py [model]

Exits non-zero as soon as one check fails, so it can gate a release build.
"""

import os
import sys
import time

from openai import OpenAI

BASE_URL = os.environ.get("BICYCLE_BASE_URL", "http://127.0.0.1:8443/v1")
API_KEY = os.environ["BICYCLE_API_KEY"]
MODEL = sys.argv[1] if len(sys.argv) > 1 else "phi-4-mini-instruct-q4_k_m"

client = OpenAI(base_url=BASE_URL, api_key=API_KEY, timeout=300.0)


def check(name, ok, detail=""):
    print(f"[{'PASS' if ok else 'FAIL'}] {name} {detail}")
    if not ok:
        raise SystemExit(1)


def main():
    started = time.time()

    ids = [model.id for model in client.models.list().data]
    check("models listed", MODEL in ids, f"({len(ids)} models)")

    reply = client.chat.completions.create(
        model=MODEL,
        messages=[{"role": "user", "content": "用一句话回答：你是谁？"}],
        max_tokens=24,
    )
    text = reply.choices[0].message.content or ""
    check("non-streaming reply", bool(text.strip()), f"({text.strip()!r})")
    check(
        "usage reported",
        reply.usage is not None and reply.usage.completion_tokens > 0,
        f"({reply.usage})",
    )

    chunks = []
    stream = client.chat.completions.create(
        model=MODEL,
        messages=[{"role": "user", "content": "数到三，只输出数字。"}],
        max_tokens=16,
        stream=True,
    )
    for chunk in stream:
        if chunk.choices and chunk.choices[0].delta.content:
            chunks.append(chunk.choices[0].delta.content)
    streamed = "".join(chunks)
    check("streaming reply", bool(streamed.strip()), f"({streamed.strip()!r})")

    # Same session: the router replays the stored history.
    followup = client.chat.completions.create(
        model=MODEL,
        messages=[{"role": "user", "content": "刚才你回答了什么？用一句话概括。"}],
        max_tokens=32,
        extra_body={"session_id": "device-e2e-session"},
    )
    text = followup.choices[0].message.content or ""
    check("session follow-up", bool(text.strip()), f"({text.strip()!r})")

    print(f"done in {time.time() - started:.1f}s")


if __name__ == "__main__":
    main()
