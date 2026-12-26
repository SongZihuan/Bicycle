import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import {
  cancelDownload,
  clearDownloads,
  deleteModel,
  fetchDownloads,
  probeModelSources,
  startDownload,
  subscribeDownloads,
} from "../api";
import { Icon } from "./Icon";
import { Modal } from "./Modal";
import { ModelLogo } from "./ModelLogo";
import type {
  DownloadList,
  DownloadSnapshot,
  DownloadState,
  ModelSource,
  ModelView,
  SourceProbe,
} from "../types";

const GB = 1024 ** 3;
const ACTIVE = new Set<DownloadState>(["queued", "downloading", "verifying"]);

const STATE_LABEL: Record<DownloadState, string> = {
  queued: "排队中",
  downloading: "下载中",
  verifying: "校验中",
  done: "已下载",
  failed: "下载失败",
  cancelled: "已取消",
};

const SOURCE_KIND_LABEL: Record<ModelSource["kind"], string> = {
  hf: "HF",
  lan: "局域网",
  local: "本地",
};

/** Friendly name for known mirrors; otherwise the URL's host. */
function sourceLabel(url: string): string {
  try {
    const host = new URL(url).hostname;
    const known: Record<string, string> = {
      "huggingface.co": "Hugging Face",
      "hf-mirror.com": "HF Mirror",
      "modelscope.cn": "ModelScope",
      "www.modelscope.cn": "ModelScope",
    };
    return known[host] ?? host;
  } catch {
    // Local paths are not URLs.
    return url;
  }
}

type Filter = "all" | "downloaded" | "pending" | "active";

const FILTERS: { key: Filter; label: string }[] = [
  { key: "all", label: "全部" },
  { key: "downloaded", label: "已下载" },
  { key: "pending", label: "未下载" },
  { key: "active", label: "下载中" },
];

function formatBytes(bytes: number): string {
  if (bytes >= GB) return `${(bytes / GB).toFixed(2)} GB`;
  if (bytes >= 1024 ** 2) return `${(bytes / 1024 ** 2).toFixed(1)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${bytes} B`;
}

function formatCtx(tokens: number): string {
  if (tokens >= 1024) {
    const k = tokens / 1024;
    return `${Number.isInteger(k) ? k : k.toFixed(1)}K`;
  }
  return `${tokens}`;
}

function percent(job: DownloadSnapshot): number {
  if (job.total_bytes === 0) return 0;
  return Math.min(100, Math.round((job.received_bytes / job.total_bytes) * 100));
}

/**
 * Download-source picker: probes every mirror from the PC's network and
 * starts the download from the chosen address (others stay as fallback).
 */
function DownloadPicker({
  model,
  onClose,
  onStarted,
}: {
  model: ModelView;
  onClose: () => void;
  onStarted: () => void;
}) {
  const sources = useMemo(
    () => [...model.sources].sort((a, b) => a.priority - b.priority),
    [model.sources],
  );
  const [probes, setProbes] = useState<Record<string, SourceProbe>>({});
  const [probing, setProbing] = useState(false);
  const [selected, setSelected] = useState(sources[0]?.url ?? "");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // A source the user picked by hand is not replaced by the auto-suggestion.
  const touched = useRef(false);

  const probe = useCallback(async () => {
    setProbing(true);
    setError(null);
    try {
      const report = await probeModelSources(model.id);
      const byUrl: Record<string, SourceProbe> = {};
      for (const result of report.results) byUrl[result.url] = result;
      setProbes(byUrl);
      // Keep a hand-picked working source; otherwise suggest the
      // highest-priority one that answered.
      setSelected((current) => {
        if (touched.current && byUrl[current]?.reachable) return current;
        const best = sources.find((source) => byUrl[source.url]?.reachable);
        return best?.url ?? current;
      });
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setProbing(false);
    }
  }, [model.id, sources]);

  useEffect(() => {
    void probe();
    // Probe once when the dialog opens.
  }, [probe]);

  const selectedProbe = probes[selected];
  const reachable = sources.filter((source) => probes[source.url]?.reachable).length;

  const start = async () => {
    setBusy(true);
    setError(null);
    try {
      await startDownload(model.id, selected || undefined);
      onStarted();
      onClose();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal title={`下载 ${model.display_name}`} onClose={onClose}>
      <p className="modal-note muted">
        选择一个在当前网络可正常访问的下载源。检测会对每个地址发送 1 字节的 Range
        请求，不会下载模型。
      </p>

      <div className="source-summary">
        <span className="muted tiny">
          {probing
            ? "正在检测各下载源…"
            : Object.keys(probes).length > 0
              ? `${reachable} / ${sources.length} 个源可用`
              : "尚未检测"}
        </span>
        <button className="ghost small" onClick={() => void probe()} disabled={probing || busy}>
          <Icon name="refresh" size={13} />
          {probing ? "检测中…" : "重新检测"}
        </button>
      </div>

      <div className="source-list">
        {sources.map((source) => {
          const result = probes[source.url];
          return (
            <label
              key={source.url}
              className={`source-item ${selected === source.url ? "on" : ""}`}
            >
              <input
                type="radio"
                name="download-source"
                checked={selected === source.url}
                onChange={() => {
                  touched.current = true;
                  setSelected(source.url);
                }}
              />
              <div className="source-main">
                <div className="source-head">
                  <span className="source-name">{sourceLabel(source.url)}</span>
                  <span className="chip">{SOURCE_KIND_LABEL[source.kind]}</span>
                  <span className="chip">优先级 {source.priority}</span>
                  {result ? (
                    result.reachable ? (
                      <span className="badge ok">{result.latency_ms} ms</span>
                    ) : (
                      <span className="badge danger">不可用</span>
                    )
                  ) : probing ? (
                    <span className="badge">检测中…</span>
                  ) : null}
                </div>
                <div className="source-url mono">{source.url}</div>
                {result?.error && <div className="inline-error">{result.error}</div>}
                {result?.reachable && result.status != null && (
                  <div className="source-meta muted tiny">
                    HTTP {result.status} · 响应 {result.latency_ms} ms
                  </div>
                )}
              </div>
            </label>
          );
        })}
      </div>

      {selectedProbe && !selectedProbe.reachable && (
        <p className="modal-note source-warning">
          所选地址当前不可用；下载会先尝试它，失败后自动回退到其他源。
        </p>
      )}

      {error && (
        <div className="banner error">
          <Icon name="alert" size={15} />
          <span>{error}</span>
        </div>
      )}

      <div className="modal-actions">
        <button className="ghost" onClick={onClose} disabled={busy}>
          取消
        </button>
        <button onClick={() => void start()} disabled={busy || !selected}>
          <Icon name="download" size={13} />
          {busy ? "创建任务…" : "开始下载"}
        </button>
      </div>
    </Modal>
  );
}

export function Models({
  models,
  onChanged,
}: {
  models: ModelView[];
  onChanged: () => void;
}) {
  const [downloads, setDownloads] = useState<DownloadList | null>(null);
  const [jobs, setJobs] = useState<Record<string, DownloadSnapshot>>({});
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState<Filter>("all");
  // Model whose download-source picker is open.
  const [picker, setPicker] = useState<ModelView | null>(null);

  const refresh = useCallback(async () => {
    try {
      const list = await fetchDownloads();
      setDownloads(list);
      setJobs(
        Object.fromEntries(list.downloads.map((job) => [job.model_id, job] as const)),
      );
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  }, []);

  useEffect(() => {
    void refresh();
    let closed = false;
    let unsubscribe: (() => void) | null = null;
    let retryTimer: number | null = null;

    const connect = async () => {
      try {
        unsubscribe = await subscribeDownloads((snapshot) => {
          setJobs((prev) => ({ ...prev, [snapshot.model_id]: snapshot }));
        }, () => {
          if (!closed) {
            retryTimer = window.setTimeout(() => void connect(), 2000);
          }
        });
      } catch {
        if (!closed) {
          retryTimer = window.setTimeout(() => void connect(), 2000);
        }
      }
    };

    void connect();
    // Fallback poll in case SSE drops or the browser misses an event.
    const timer = window.setInterval(() => void refresh(), 5000);
    return () => {
      closed = true;
      unsubscribe?.();
      if (retryTimer !== null) window.clearTimeout(retryTimer);
      window.clearInterval(timer);
    };
  }, [refresh]);

  const act = async (modelId: string, action: () => Promise<unknown>, reload = false) => {
    setBusy(modelId);
    setError(null);
    try {
      await action();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(null);
      await refresh();
      if (reload) onChanged();
    }
  };

  const clearRecords = async () => {
    setError(null);
    try {
      await clearDownloads();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
    await refresh();
  };

  const counts = useMemo(() => {
    const result: Record<Filter, number> = {
      all: models.length,
      downloaded: 0,
      pending: 0,
      active: 0,
    };
    for (const model of models) {
      const job = jobs[model.id];
      if (job && ACTIVE.has(job.state)) result.active += 1;
      else if (model.downloaded || job?.state === "done") result.downloaded += 1;
      else result.pending += 1;
    }
    return result;
  }, [models, jobs]);

  const visible = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return models.filter((model) => {
      const job = jobs[model.id];
      const active = job !== undefined && ACTIVE.has(job.state);
      const downloaded = model.downloaded || job?.state === "done";
      if (filter === "downloaded" && !downloaded) return false;
      if (filter === "active" && !active) return false;
      if (filter === "pending" && (downloaded || active)) return false;
      if (!needle) return true;
      return (
        model.display_name.toLowerCase().includes(needle) ||
        model.id.toLowerCase().includes(needle) ||
        (model.family ?? "").toLowerCase().includes(needle) ||
        (model.quant ?? "").toLowerCase().includes(needle)
      );
    });
  }, [models, jobs, filter, query]);

  const usage =
    downloads && downloads.max_bytes > 0
      ? Math.min(100, (downloads.usage_bytes / downloads.max_bytes) * 100)
      : 0;

  if (models.length === 0) {
    return (
      <div className="empty card">
        <span className="empty-icon">
          <Icon name="models" size={26} />
        </span>
        <h2>模型仓库为空</h2>
        <p className="muted">
          在 <code>catalog.json</code> 里添加模型，然后重启 Bicycle。
        </p>
      </div>
    );
  }

  return (
    <div className="models">
      <div className="repo-head card">
        <div className="repo-head-top">
          <div className="repo-summary">
            <span className="repo-count">{models.length}</span>
            <div className="repo-summary-text">
              <span>个模型</span>
              <span className="muted">
                已下载 {counts.downloaded}
                {counts.active > 0 ? ` · ${counts.active} 个下载中` : ""}
              </span>
            </div>
          </div>
          {downloads && (
            <div className="repo-usage">
              <div className="repo-usage-text">
                <span className="muted">仓库已用</span>
                <span className="mono">
                  {formatBytes(downloads.usage_bytes)} / {formatBytes(downloads.max_bytes)}
                </span>
              </div>
              <div className="progress">
                <div className="progress-fill" style={{ width: `${usage}%` }} />
              </div>
            </div>
          )}
        </div>

        <div className="repo-tools">
          <div className="search-field">
            <Icon name="search" size={15} />
            <input
              className="filter"
              type="search"
              placeholder="搜索模型名称、ID、系列或量化…"
              value={query}
              onChange={(event) => setQuery(event.target.value)}
            />
          </div>
          <div className="seg" role="tablist" aria-label="按状态筛选">
            {FILTERS.map((item) => (
              <button
                key={item.key}
                role="tab"
                aria-selected={filter === item.key}
                className={filter === item.key ? "on" : undefined}
                onClick={() => setFilter(item.key)}
              >
                {item.label}
                <span className="seg-count">{counts[item.key]}</span>
              </button>
            ))}
          </div>
          {downloads?.downloads.some((job) => !ACTIVE.has(job.state)) && (
            <button className="ghost small" onClick={() => void clearRecords()}>
              清除记录
            </button>
          )}
        </div>
      </div>

      {error && (
        <div className="banner error">
          <Icon name="alert" size={15} />
          <span>{error}</span>
        </div>
      )}

      <div className="card table-card">
        <table className="model-table">
          <thead>
            <tr>
              <th>模型</th>
              <th className="num">大小</th>
              <th className="num">上下文</th>
              <th className="status-col">状态</th>
              <th className="actions-col" />
            </tr>
          </thead>
          <tbody>
            {visible.map((model) => {
              const job = jobs[model.id];
              const state = job?.state;
              const active = state !== undefined && ACTIVE.has(state);
              const downloaded = model.downloaded || state === "done";
              const failed = state === "failed";
              return (
                <tr key={model.id}>
                  <td className="model-cell">
                    <div className="model-row">
                      <ModelLogo model={model} />
                      <div className="model-text">
                        <div className="model-name">{model.display_name}</div>
                        <div className="model-id mono" title={model.id}>
                          {model.id}
                        </div>
                        <div className="chips">
                          {model.family && <span className="chip">{model.family}</span>}
                          {model.quant && <span className="chip">{model.quant}</span>}
                          {model.params_b != null && <span className="chip">{model.params_b}B</span>}
                          {model.sources.length > 0 && (
                            <span className="chip" title="可在下载时选择来源地址">
                              {model.sources.length} 个下载源
                            </span>
                          )}
                        </div>
                      </div>
                    </div>
                  </td>

                  <td className="num">{formatBytes(model.size_bytes)}</td>

                  <td className="num">
                    <div className="ctx-main">
                      {model.n_ctx_default != null
                        ? `${formatCtx(model.n_ctx_default)} / ${formatCtx(model.n_ctx_max)}`
                        : formatCtx(model.n_ctx_max)}
                    </div>
                    <div className="ctx-sub">
                      {model.n_ctx_default != null ? "默认 / 最大" : "最大"}
                    </div>
                  </td>

                  <td className="status-col">
                    {active && job ? (
                      <div className="job">
                        <div className="job-head">
                          <span className="state-label">{STATE_LABEL[job.state]}</span>
                          {job.state === "downloading" && (
                            <span className="mono tiny">{percent(job)}%</span>
                          )}
                        </div>
                        {job.state === "queued" ? (
                          <div className="progress indeterminate">
                            <div className="progress-fill" />
                          </div>
                        ) : job.state === "verifying" ? (
                          <div className="progress verifying">
                            <div className="progress-fill" />
                          </div>
                        ) : (
                          <div className="progress">
                            <div className="progress-fill" style={{ width: `${percent(job)}%` }} />
                          </div>
                        )}
                        <div className="job-meta mono">
                          {job.state === "queued"
                            ? "等待开始…"
                            : `${formatBytes(job.received_bytes)} / ${formatBytes(job.total_bytes)}`}
                        </div>
                        {job.source && (
                          <div className="job-source mono" title={job.source}>
                            {sourceLabel(job.source)}
                          </div>
                        )}
                      </div>
                    ) : downloaded ? (
                      <span className="badge ok">已下载</span>
                    ) : failed ? (
                      <div className="job">
                        <span className="badge danger">下载失败</span>
                        {job?.error && (
                          <div className="inline-error clamped" title={job.error}>
                            {job.error}
                          </div>
                        )}
                      </div>
                    ) : state === "cancelled" ? (
                      <span className="badge">已取消</span>
                    ) : (
                      <span className="badge">未下载</span>
                    )}
                  </td>

                  <td className="actions-col">
                    {active ? (
                      <button
                        className="ghost small"
                        disabled={busy === model.id}
                        onClick={() => void act(model.id, () => cancelDownload(model.id))}
                      >
                        <Icon name="x" size={13} />
                        取消
                      </button>
                    ) : downloaded ? (
                      <button
                        className="ghost small danger-ghost"
                        disabled={busy === model.id}
                        title="仅删除本机已下载的模型文件，保留仓库清单"
                        onClick={() => void act(model.id, () => deleteModel(model.id), true)}
                      >
                        <Icon name="trash" size={13} />
                        删除
                      </button>
                    ) : (
                      <button
                        className="small"
                        disabled={busy === model.id}
                        onClick={() => setPicker(model)}
                      >
                        <Icon name={failed ? "refresh" : "download"} size={13} />
                        {failed ? "重试" : "下载"}
                      </button>
                    )}
                  </td>
                </tr>
              );
            })}

            {visible.length === 0 && (
              <tr className="empty-row">
                <td colSpan={5}>
                  <Icon name="search" size={16} />
                  没有匹配的模型
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>

      {picker && (
        <DownloadPicker
          model={picker}
          onClose={() => setPicker(null)}
          onStarted={() => void refresh()}
        />
      )}
    </div>
  );
}
