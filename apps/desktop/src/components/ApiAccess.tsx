import { useCallback, useEffect, useState } from "react";

import { getAccess } from "../api";
import { copyText } from "../clipboard";
import { Icon } from "./Icon";

type Status = "checking" | "open" | "locked" | "unreachable";

const STATUS: Record<Status, { label: string; tone: string }> = {
  checking: { label: "检测中…", tone: "" },
  open: { label: "开放（开发模式）", tone: "ok" },
  locked: { label: "需要 API key", tone: "accent" },
  unreachable: { label: "无法连接路由端", tone: "danger" },
};

const ENDPOINTS: { method: string; path: string; desc: string }[] = [
  { method: "GET", path: "/v1/models", desc: "模型列表" },
  { method: "GET", path: "/v1/models/{model_id}", desc: "单个模型（仅已加载模型）；未加载或不存在返回 model_not_found" },
  { method: "POST", path: "/v1/chat/completions", desc: "对话补全，支持 SSE 流式" },
  { method: "GET", path: "/v1/conversations", desc: "会话列表（limit、after、order、q）" },
  { method: "POST", path: "/v1/conversations", desc: "创建会话（可带 metadata、items、model）" },
  { method: "GET", path: "/v1/conversations/{id}", desc: "会话详情" },
  { method: "POST/PATCH", path: "/v1/conversations/{id}", desc: "更新会话（metadata、title）" },
  { method: "DELETE", path: "/v1/conversations/{id}", desc: "删除会话及其消息" },
  { method: "GET", path: "/v1/conversations/{id}/items", desc: "消息列表" },
  { method: "POST", path: "/v1/conversations/{id}/items", desc: "追加消息" },
  { method: "GET", path: "/v1/conversations/{id}/items/{item_id}", desc: "单条消息" },
  { method: "DELETE", path: "/v1/conversations/{id}/items/{item_id}", desc: "删除单条消息" },
];

const SCOPES: { scope: string; covers: string }[] = [
  { scope: "inference", covers: "/v1/models*、/v1/chat/completions" },
  { scope: "conversations", covers: "/v1/conversations*" },
  { scope: "files", covers: "/models/{id}/{file}" },
];

function methodClass(method: string): string {
  const first = method.split("/")[0].toLowerCase();
  if (first === "post") return "post";
  if (first === "delete") return "delete";
  if (first === "patch") return "patch";
  return "get";
}

function CopyButton({ text }: { text: string }) {
  const [copied, setCopied] = useState(false);

  async function copy() {
    try {
      await copyText(text);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1200);
    } catch {
      // Clipboard access can be denied; the text stays selectable.
    }
  }

  return (
    <button className="icon-btn" onClick={() => void copy()} title={copied ? "已复制" : "复制"}>
      <Icon name={copied ? "check" : "copy"} size={14} />
    </button>
  );
}

function CodeBlock({ code, label }: { code: string; label?: string }) {
  return (
    <div className="code-block">
      <div className="code-block-head">
        <span className="code-block-label">{label ?? "代码"}</span>
        <CopyButton text={code} />
      </div>
      <pre>
        <code>{code}</code>
      </pre>
    </div>
  );
}

export function ApiAccess() {
  const [endpoint, setEndpoint] = useState("");
  const [status, setStatus] = useState<Status>("checking");

  const probe = useCallback(async () => {
    setStatus("checking");
    try {
      const access = await getAccess();
      setEndpoint(access.endpoint);
      // Anonymous probe: 401 means keys (or a legacy key) now guard /v1.
      const res = await fetch(`${access.endpoint}/v1/models`);
      if (res.status === 401 || res.status === 403) setStatus("locked");
      else if (res.ok) setStatus("open");
      else setStatus("unreachable");
    } catch {
      setStatus("unreachable");
    }
  }, []);

  useEffect(() => {
    void probe();
  }, [probe]);

  const base = endpoint || "http://127.0.0.1:8443";
  const statusMeta = STATUS[status];

  const curlChat = `curl ${base}/v1/chat/completions \\
  -H "Authorization: Bearer $BICYCLE_API_KEY" \\
  -H "Content-Type: application/json" \\
  -d '{"model": "<model-id>", "messages": [{"role": "user", "content": "你好"}], "stream": true}'`;

  const pythonSdk = `from openai import OpenAI

client = OpenAI(
    base_url="${base}/v1",
    api_key="sk-bicycle-...",
)

reply = client.chat.completions.create(
    model="<model-id>",
    messages=[{"role": "user", "content": "你好"}],
)
print(reply.choices[0].message.content)`;

  const curlConversations = `curl "${base}/v1/conversations?limit=20" \\
  -H "Authorization: Bearer $BICYCLE_API_KEY"`;

  return (
    <div className="api-page">
      <div className="card page-head">
        <div>
          <h3>对外 API 接入</h3>
          <p className="muted">
            外部 agent、脚本和 OpenAI 客户端访问 <code>/v1</code>（OpenAI 兼容）；
            桌面 UI 的 <code>/ui</code> 控制面使用配对令牌。两类凭证互不复用。
          </p>
        </div>
        <div className="page-head-actions">
          <span className={`badge ${statusMeta.tone}`}>{statusMeta.label}</span>
          <button
            className="ghost small"
            onClick={() => void probe()}
            disabled={status === "checking"}
          >
            <Icon name="refresh" size={14} />
            重新检测
          </button>
        </div>
      </div>

      <div className="api-grid">
        <div className="card">
          <h3>接入地址</h3>
          <div className="kv">
            <span className="muted">路由端</span>
            <span className="mono">{base}</span>
            <CopyButton text={base} />
          </div>
          <div className="kv">
            <span className="muted">OpenAI Base URL</span>
            <span className="mono">{base}/v1</span>
            <CopyButton text={`${base}/v1`} />
          </div>
          <p className="muted tiny api-note">
            状态来自匿名请求 <code>GET /v1/models</code>：401 表示已要求 API key，200
            表示开发模式下仍然开放。创建第一个 key 后不会自动重新开放。
          </p>
        </div>

        <div className="card">
          <h3>鉴权</h3>
          <p className="muted tiny">任选一个请求头：</p>
          <CodeBlock label="Authorization header" code="Authorization: Bearer sk-bicycle-..." />
          <CodeBlock label="api-key header" code="api-key: sk-bicycle-..." />
          <p className="muted tiny api-note">
            key 在「API 密钥」页创建；<code>config.toml</code> 里的旧式单一 key
            仍然兼容，但不在本页面管理。
          </p>
        </div>
      </div>

      <div className="card">
        <h3>权限 scope</h3>
        <table className="scope-table">
          <thead>
            <tr>
              <th>scope</th>
              <th>覆盖</th>
            </tr>
          </thead>
          <tbody>
            {SCOPES.map((item) => (
              <tr key={item.scope}>
                <td className="mono">{item.scope}</td>
                <td className="muted">{item.covers}</td>
              </tr>
            ))}
          </tbody>
        </table>
        <p className="muted tiny api-note">
          空 scope = 全部权限；缺权限返回 403 <code>insufficient_permissions</code>。
        </p>
      </div>

      <div className="card table-card">
        <table className="endpoint-table">
          <thead>
            <tr>
              <th>方法</th>
              <th>路径</th>
              <th>说明</th>
            </tr>
          </thead>
          <tbody>
            {ENDPOINTS.map((item) => (
              <tr key={`${item.method} ${item.path}`}>
                <td>
                  <span className={`method ${methodClass(item.method)}`}>{item.method}</span>
                </td>
                <td className="mono endpoint-path">{item.path}</td>
                <td className="muted tiny">{item.desc}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      <div className="card api-docs">
        <h3>快速开始</h3>

        <h4>curl：流式对话</h4>
        <CodeBlock label="bash" code={curlChat} />

        <h4>Python：OpenAI SDK</h4>
        <CodeBlock label="python" code={pythonSdk} />

        <h4>curl：会话列表</h4>
        <CodeBlock label="bash" code={curlConversations} />

        <p className="muted tiny api-note">
          Bicycle 扩展字段：<code>session_id</code>、<code>conversation_id</code>、
          <code>top_k</code>、<code>repeat_penalty</code>。完整说明见仓库的{" "}
          <code>docs/http-api.md</code>。
        </p>
      </div>
    </div>
  );
}
