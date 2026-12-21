import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { fetchLogs } from "../api";
import type { LogPage } from "../types";
import { Icon } from "./Icon";
import { useToast } from "./Toast";

const POLL_MS = 3000;
const LIMIT = 500;

type LevelFilter = "" | "info" | "warn" | "error";

const LEVELS: { key: LevelFilter; label: string }[] = [
  { key: "", label: "全部" },
  { key: "info", label: "信息" },
  { key: "warn", label: "警告" },
  { key: "error", label: "错误" },
];

/** `2026-12-20T04:50:32.379042Z` -> `04:50:32`. */
function shortTime(ts: string): string {
  const time = ts.split("T")[1] ?? ts;
  return time.slice(0, 8);
}

function levelClass(level: string): string {
  const value = level.toLowerCase();
  return ["trace", "debug", "info", "warn", "error"].includes(value) ? value : "other";
}

/**
 * Router log viewer: tails the newest rolling file from `/control/logs`.
 *
 * Polls while visible, keeps the newest line in view only while the reader is
 * already at the bottom, and filters by minimum level and free text.
 */
export function Logs() {
  const [page, setPage] = useState<LogPage | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [level, setLevel] = useState<LevelFilter>("");
  const [query, setQuery] = useState("");
  const [follow, setFollow] = useState(true);
  const listRef = useRef<HTMLDivElement>(null);
  const notify = useToast();

  const refresh = useCallback(async () => {
    try {
      const data = await fetchLogs(LIMIT, level || undefined);
      setPage(data);
      setError(null);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  }, [level]);

  useEffect(() => {
    void refresh();
    const timer = window.setInterval(() => {
      if (!document.hidden) void refresh();
    }, POLL_MS);
    return () => window.clearInterval(timer);
  }, [refresh]);

  const lines = useMemo(() => {
    const needle = query.trim().toLowerCase();
    const all = page?.lines ?? [];
    if (!needle) return all;
    return all.filter(
      (line) =>
        line.message.toLowerCase().includes(needle) ||
        line.level.toLowerCase().includes(needle),
    );
  }, [page, query]);

  useEffect(() => {
    if (!follow) return;
    const list = listRef.current;
    if (list) list.scrollTop = list.scrollHeight;
  }, [lines, follow]);

  function onScroll() {
    const list = listRef.current;
    if (!list) return;
    setFollow(list.scrollHeight - list.scrollTop - list.clientHeight < 40);
  }

  async function copyAll() {
    if (lines.length === 0) return;
    const text = lines
      .map((line) => `${line.ts} ${line.level} ${line.message}`)
      .join("\n");
    try {
      await navigator.clipboard.writeText(text);
      notify(`已复制 ${lines.length} 行日志`, "ok");
    } catch {
      notify("复制失败：剪贴板不可用", "danger");
    }
  }

  return (
    <div className="logs-page">
      <div className="logs-toolbar">
        <div className="search-field">
          <Icon name="search" size={15} />
          <input
            className="filter"
            placeholder="搜索日志…"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
          />
          {query && (
            <button className="icon-btn" title="清空" onClick={() => setQuery("")}>
              <Icon name="x" size={13} />
            </button>
          )}
        </div>
        <div className="seg">
          {LEVELS.map((item) => (
            <button
              key={item.key || "all"}
              className={level === item.key ? "on" : ""}
              onClick={() => setLevel(item.key)}
            >
              {item.label}
            </button>
          ))}
        </div>
        <span className="logs-file muted tiny mono" title={page?.file ?? undefined}>
          {page?.file ?? "文件日志未启用"}
        </span>
        <button className="ghost small" onClick={() => void refresh()} title="立即刷新">
          <Icon name="refresh" size={14} />
          刷新
        </button>
        <button
          className="ghost small"
          onClick={() => void copyAll()}
          disabled={lines.length === 0}
        >
          <Icon name="copy" size={14} />
          复制
        </button>
      </div>

      {error && (
        <div className="banner error">
          <Icon name="alert" size={15} />
          <span>{error}</span>
          <button className="ghost small" onClick={() => void refresh()}>
            重试
          </button>
        </div>
      )}

      <div className="logs-list" ref={listRef} onScroll={onScroll}>
        {lines.length === 0 ? (
          <div className="logs-empty">
            <Icon name="activity" size={22} />
            <p>暂无日志</p>
            <span className="muted tiny">
              路由端运行后，连接、调度、下载和推理事件会出现在这里。
            </span>
          </div>
        ) : (
          lines.map((line, index) => (
            <div
              className={`log-line ${levelClass(line.level)}`}
              key={`${line.ts}-${index}`}
            >
              <span className="log-time">{shortTime(line.ts)}</span>
              <span className="log-level">{line.level}</span>
              <span className="log-message">{line.message}</span>
            </div>
          ))
        )}
      </div>

      {!follow && lines.length > 0 && (
        <button
          className="ghost small logs-follow"
          onClick={() => {
            setFollow(true);
            const list = listRef.current;
            if (list) list.scrollTop = list.scrollHeight;
          }}
        >
          <Icon name="arrowDown" size={13} />
          跳到最新
        </button>
      )}
    </div>
  );
}
