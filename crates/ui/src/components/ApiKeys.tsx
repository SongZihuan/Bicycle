import { useCallback, useEffect, useMemo, useState } from "react";

import {
  createApiKey,
  deleteApiKey,
  fetchApiKeys,
  rotateApiKey,
  updateApiKey,
} from "../api";
import { copyText } from "../clipboard";
import { Icon } from "./Icon";
import { Modal } from "./Modal";
import { useToast } from "./Toast";
import type { ApiKeyView, ApiScope, CreatedApiKey } from "../types";

const SCOPES: { key: ApiScope; hint: string }[] = [
  { key: "inference", hint: "/v1/models、/v1/chat/completions" },
  { key: "conversations", hint: "/v1/conversations" },
  { key: "files", hint: "/models/{id}/{file}" },
];

const SCOPE_KEYS: string[] = SCOPES.map((scope) => scope.key);

function isScope(value: string): value is ApiScope {
  return SCOPE_KEYS.includes(value);
}

interface Editor {
  /** `null` while creating a new key. */
  id: string | null;
  name: string;
  scopes: ApiScope[];
  /** `datetime-local` value; empty means no expiry. */
  expires: string;
}

const EMPTY_EDITOR: Editor = { id: null, name: "", scopes: [], expires: "" };

function formatTime(sec?: number | null): string {
  if (sec == null) return "—";
  return new Date(sec * 1000).toLocaleString();
}

/** Unix seconds → the value a `datetime-local` input expects. */
function localInput(sec?: number | null): string {
  if (sec == null) return "";
  const date = new Date(sec * 1000);
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(
    date.getHours(),
  )}:${pad(date.getMinutes())}`;
}

/** `datetime-local` value → Unix seconds, or `null` when empty/invalid. */
function toUnix(value: string): number | null {
  if (!value) return null;
  const ms = new Date(value).getTime();
  return Number.isFinite(ms) ? Math.floor(ms / 1000) : null;
}

function keyState(key: ApiKeyView): { label: string; tone: "ok" | "danger" } {
  if (!key.enabled) return { label: "已停用", tone: "danger" };
  if (key.expires_at != null && key.expires_at * 1000 <= Date.now()) {
    return { label: "已过期", tone: "danger" };
  }
  return { label: "有效", tone: "ok" };
}

function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

export function ApiKeys() {
  const [keys, setKeys] = useState<ApiKeyView[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [editor, setEditor] = useState<Editor | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [minted, setMinted] = useState<CreatedApiKey | null>(null);
  const [copied, setCopied] = useState(false);
  const notify = useToast();

  const refresh = useCallback(async () => {
    try {
      setKeys(await fetchApiKeys());
      setError(null);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const active = useMemo(
    () => keys.filter((key) => keyState(key).label === "有效").length,
    [keys],
  );

  async function run(id: string, action: () => Promise<unknown>) {
    setBusy(id);
    setError(null);
    try {
      await action();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(null);
      await refresh();
    }
  }

  function openCreate() {
    setEditor({ ...EMPTY_EDITOR });
    setMinted(null);
  }

  function openEdit(key: ApiKeyView) {
    setEditor({
      id: key.id,
      name: key.name,
      scopes: key.scopes.filter(isScope),
      expires: localInput(key.expires_at),
    });
    setMinted(null);
  }

  async function save() {
    if (!editor) return;
    setError(null);
    try {
      if (editor.id) {
        await updateApiKey(editor.id, {
          name: editor.name.trim() || undefined,
          scopes: editor.scopes,
          expires_at: toUnix(editor.expires),
        });
        notify("API key 已更新", "ok");
      } else {
        const expires = toUnix(editor.expires);
        const created = await createApiKey({
          name: editor.name.trim() || undefined,
          scopes: editor.scopes,
          ...(expires != null ? { expires_at: expires } : {}),
        });
        setMinted(created);
        setCopied(false);
      }
      setEditor(null);
      await refresh();
    } catch (err) {
      setError(errorText(err));
    }
  }

  async function toggle(key: ApiKeyView) {
    await run(key.id, () => updateApiKey(key.id, { enabled: !key.enabled }));
  }

  async function rotate(key: ApiKeyView) {
    if (!window.confirm(`轮换「${key.name}」的 secret？旧 key 会立即失效。`)) return;
    await run(key.id, async () => {
      const created = await rotateApiKey(key.id);
      setMinted(created);
      setCopied(false);
    });
  }

  async function remove(key: ApiKeyView) {
    if (!window.confirm(`删除 API key「${key.name}」？使用它的客户端会立即失去访问权限。`)) {
      return;
    }
    await run(key.id, () => deleteApiKey(key.id));
    notify("API key 已删除");
  }

  async function copySecret() {
    if (!minted) return;
    try {
      await copyText(minted.secret);
      setCopied(true);
    } catch (err) {
      setError(errorText(err));
    }
  }

  return (
    <div className="api-page">
      <div className="card page-head">
        <div>
          <h3>客户端 API key</h3>
          <p className="muted">
            外部 agent、脚本和 OpenAI 客户端用这些 key 访问 <code>/v1</code>。桌面 UI
            的管理请求走配对令牌，不使用这里的 key。
          </p>
        </div>
        <div className="page-head-actions">
          <span className="muted">
            {keys.length} 个 · {active} 个有效
          </span>
          <button className="small" onClick={openCreate}>
            <Icon name="plus" size={14} />
            创建 Key
          </button>
        </div>
      </div>

      {error && (
        <div className="banner error">
          <Icon name="alert" size={15} />
          <span>{error}</span>
        </div>
      )}

      <div className="card table-card">
        <table className="key-table">
          <thead>
            <tr>
              <th>名称 / 前缀</th>
              <th>权限</th>
              <th>状态</th>
              <th>最后使用</th>
              <th>过期</th>
              <th className="actions-col">操作</th>
            </tr>
          </thead>
          <tbody>
            {loading && (
              <tr className="empty-row">
                <td colSpan={6}>加载中…</td>
              </tr>
            )}
            {!loading && keys.length === 0 && (
              <tr className="empty-row">
                <td colSpan={6}>
                  <div className="table-empty">
                    <Icon name="key" size={18} />
                    <span>
                      还没有 API key。创建第一个后，<code>/v1</code> 会立即要求鉴权。
                    </span>
                    <button className="ghost small" onClick={openCreate}>
                      创建第一个 Key
                    </button>
                  </div>
                </td>
              </tr>
            )}
            {keys.map((key) => {
              const state = keyState(key);
              return (
                <tr key={key.id}>
                  <td>
                    <div className="key-name">{key.name}</div>
                    <div className="key-prefix mono">{key.prefix}</div>
                    <div className="muted tiny">创建于 {formatTime(key.created_at)}</div>
                  </td>
                  <td>
                    <div className="chips">
                      {key.scopes.length === 0 ? (
                        <span className="chip">全部权限</span>
                      ) : (
                        key.scopes.map((scope) => (
                          <span key={scope} className="chip">
                            {scope}
                          </span>
                        ))
                      )}
                    </div>
                  </td>
                  <td>
                    <span className={`badge ${state.tone}`}>{state.label}</span>
                  </td>
                  <td className="muted tiny">
                    {key.last_used_at ? formatTime(key.last_used_at) : "从未使用"}
                  </td>
                  <td className="muted tiny">
                    {key.expires_at ? formatTime(key.expires_at) : "永不过期"}
                  </td>
                  <td className="actions-col">
                    <div className="row-actions">
                      <button
                        className="icon-btn"
                        title={key.enabled ? "停用" : "启用"}
                        disabled={busy !== null}
                        onClick={() => void toggle(key)}
                      >
                        <Icon name="power" size={15} />
                      </button>
                      <button
                        className="icon-btn"
                        title="编辑"
                        disabled={busy !== null}
                        onClick={() => openEdit(key)}
                      >
                        <Icon name="edit" size={15} />
                      </button>
                      <button
                        className="icon-btn"
                        title="轮换 secret"
                        disabled={busy !== null}
                        onClick={() => void rotate(key)}
                      >
                        <Icon name="refresh" size={15} />
                      </button>
                      <button
                        className="icon-btn danger"
                        title="删除"
                        disabled={busy !== null}
                        onClick={() => void remove(key)}
                      >
                        <Icon name="trash" size={15} />
                      </button>
                    </div>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>

      {minted && (
        <Modal title={`新的 API key：${minted.name}`} onClose={() => setMinted(null)}>
          <p className="muted modal-note">
            secret 只显示这一次，关闭后无法再查看。请立即复制并保存到安全的地方。
          </p>
          <div className="secret-row">
            <code className="secret">{minted.secret}</code>
            <button className="ghost small" onClick={() => void copySecret()}>
              <Icon name={copied ? "check" : "copy"} size={14} />
              {copied ? "已复制" : "复制"}
            </button>
          </div>
        </Modal>
      )}

      {editor && (
        <Modal
          title={editor.id ? "编辑 API key" : "创建 API key"}
          onClose={() => setEditor(null)}
        >
          <div className="api-editor">
            <label className="field">
              <span>名称</span>
              <input
                value={editor.name}
                placeholder="例如 laptop、agent、ci"
                onChange={(event) =>
                  setEditor((prev) => prev && { ...prev, name: event.target.value })
                }
              />
            </label>

            <div className="field">
              <span>权限（不勾选 = 全部权限）</span>
              <div className="scope-list">
                {SCOPES.map((scope) => (
                  <label key={scope.key} className="check-row">
                    <input
                      type="checkbox"
                      checked={editor.scopes.includes(scope.key)}
                      onChange={(event) =>
                        setEditor(
                          (prev) =>
                            prev && {
                              ...prev,
                              scopes: event.target.checked
                                ? [...prev.scopes, scope.key]
                                : prev.scopes.filter((item) => item !== scope.key),
                            },
                        )
                      }
                    />
                    <span className="mono">{scope.key}</span>
                    <span className="muted">{scope.hint}</span>
                  </label>
                ))}
              </div>
            </div>

            <label className="field">
              <span>过期时间（留空 = 永不过期）</span>
              <input
                type="datetime-local"
                value={editor.expires}
                onChange={(event) =>
                  setEditor((prev) => prev && { ...prev, expires: event.target.value })
                }
              />
            </label>

            <div className="modal-actions">
              <button className="ghost small" onClick={() => setEditor(null)}>
                取消
              </button>
              <button className="small" onClick={() => void save()}>
                {editor.id ? "保存" : "创建"}
              </button>
            </div>
          </div>
        </Modal>
      )}
    </div>
  );
}
