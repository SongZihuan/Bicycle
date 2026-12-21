import { useCallback, useEffect, useMemo, useState } from "react";

import {
  cancelDownload,
  clearDownloads,
  deleteModel,
  fetchDownloads,
  startDownload,
} from "../api";
import { Icon } from "./Icon";
import { ModelLogo } from "./ModelLogo";
import type { DownloadList, DownloadSnapshot, DownloadState, ModelView } from "../types";

const GB = 1024 ** 3;
const POLL_MS = 1000;
const ACTIVE = new Set<DownloadState>(["queued", "downloading", "verifying"]);

const STATE_LABEL: Record<DownloadState, string> = {
  queued: "排队中",
  downloading: "下载中",
  verifying: "校验中",
  done: "已下载",
  failed: "下载失败",
  cancelled: "已取消",
};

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
    const timer = window.setInterval(() => void refresh(), POLL_MS);
    return () => window.clearInterval(timer);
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
                        onClick={() => void act(model.id, () => deleteModel(model.id), true)}
                      >
                        <Icon name="trash" size={13} />
                        删除
                      </button>
                    ) : (
                      <button
                        className="small"
                        disabled={busy === model.id}
                        onClick={() => void act(model.id, () => startDownload(model.id))}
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
    </div>
  );
}
