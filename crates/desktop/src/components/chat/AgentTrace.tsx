import { useEffect, useRef, useState } from "react";

import type { ToolTraceItem } from "../../types";
import { Icon } from "../Icon";

const RETRY_STEP_NAME = "自动重试";

/** Parse the JSON column stored on an assistant message into tool steps. */
export function parseToolTrace(raw: string | null | undefined): ToolTraceItem[] {
  if (!raw) return [];
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    const items: ToolTraceItem[] = [];
    for (const item of parsed) {
      if (!item || typeof item !== "object") continue;
      const record = item as Record<string, unknown>;
      if (typeof record.name !== "string" || !record.name) continue;
      items.push({
        name: record.name,
        arguments: record.arguments,
        ok: typeof record.ok === "boolean" ? record.ok : undefined,
        output: typeof record.output === "string" ? record.output : undefined,
      });
    }
    return items;
  } catch {
    return [];
  }
}

function compactValue(value: unknown): string {
  if (typeof value === "string") return `"${value}"`;
  if (value === undefined) return "";
  const text = typeof value === "object" ? JSON.stringify(value) : String(value);
  return text ?? "";
}

/** One-line argument preview, e.g. `path="." query="README"`. */
function argsSummary(args: unknown): string {
  if (args == null) return "";
  if (typeof args !== "object" || Array.isArray(args)) {
    return compactValue(args).slice(0, 100);
  }
  const entries = Object.entries(args as Record<string, unknown>);
  const text = entries.map(([k, v]) => `${k}=${compactValue(v)}`).join(" ");
  return text.length > 96 ? `${text.slice(0, 96)}…` : text;
}

function prettyJson(value: unknown): string {
  if (value == null) return "{}";
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

/**
 * Agent tool execution chain.
 *
 * Expanded while running and on failed/partial turns; collapsed to a single
 * summary row after a successful turn. Both the chain and each step's
 * parameters/result can be toggled independently.
 */
export function AgentTrace({
  items,
  defaultOpen,
}: {
  items: ToolTraceItem[];
  defaultOpen: boolean;
}) {
  const [open, setOpen] = useState(defaultOpen);
  const [openSteps, setOpenSteps] = useState<Record<number, boolean>>({});
  const prevDefault = useRef(defaultOpen);

  // Auto-collapse when a turn succeeds; expand when a turn fails.
  useEffect(() => {
    if (prevDefault.current !== defaultOpen) {
      prevDefault.current = defaultOpen;
      setOpen(defaultOpen);
    }
  }, [defaultOpen]);

  // Expand the detail of newly failed steps so the error is immediately visible.
  const failedKey = items
    .map((item, index) => (item.ok === false ? index : ""))
    .join(",");
  useEffect(() => {
    if (!failedKey) return;
    const indices = failedKey.split(",").map((part) => Number(part));
    setOpenSteps((prev) => {
      const next = { ...prev };
      for (const index of indices) {
        if (next[index] === undefined) next[index] = true;
      }
      return next;
    });
  }, [failedKey]);


  if (items.length === 0) return null;

  const toolItems = items.filter((item) => item.name !== RETRY_STEP_NAME);
  const retryCount = items.length - toolItems.length;
  const doneCount = items.filter((item) => item.ok !== undefined).length;
  const failedCount = toolItems.filter((item) => item.ok === false).length;
  const runningItem = items.find((item) => item.ok === undefined);

  const retrySuffix = retryCount > 0 ? ` · 自动重试 ${retryCount} 次` : "";
  let summary = `${toolItems.length} 步工具调用${retrySuffix}`;
  if (toolItems.length === 0 && retryCount > 0) summary = `自动重试 ${retryCount} 次`;
  if (runningItem) {
    summary = `正在执行 ${runningItem.name}（${doneCount}/${items.length}）${retrySuffix}`;
  } else if (failedCount > 0) {
    summary = `${toolItems.length} 步工具调用 · ${failedCount} 个失败${retrySuffix}`;
  }

  return (
    <div className={`agent-trace ${open ? "open" : "closed"}`}>
      <button
        type="button"
        className="agent-trace-bar"
        aria-expanded={open}
        onClick={() => setOpen((prev) => !prev)}
      >
        <span className="agent-trace-icon">
          <Icon name="terminal" size={13} />
        </span>
        <strong className="agent-trace-title">执行链路</strong>
        <span className="agent-trace-summary">{summary}</span>
        <span className="agent-trace-spacer" />
        <span
          className={`agent-trace-badge ${
            runningItem ? "running" : failedCount > 0 ? "failed" : "ok"
          }`}
        >
          {runningItem ? "进行中" : failedCount > 0 ? "含失败" : "已完成"}
        </span>
        <Icon name={open ? "chevronDown" : "chevronRight"} size={13} />
      </button>

      {open && (
        <ol className="agent-trace-list">
          {items.map((item, index) => {
            const isRetry = item.name === RETRY_STEP_NAME;
            const state =
              item.ok === undefined ? "running" : item.ok ? "ok" : "failed";
            const statusLabel = isRetry
              ? "自动重试"
              : item.ok === undefined
                ? "执行中"
                : item.ok
                  ? "成功"
                  : "失败";
            const argsInline = argsSummary(item.arguments);
            const stepOpen = Boolean(openSteps[index]);
            return (
              <li
                key={`${item.name}-${index}`}
                className={`agent-trace-step ${state} ${isRetry ? "retry" : ""}`}
              >
                <button
                  type="button"
                  className="agent-trace-step-head"
                  aria-expanded={stepOpen}
                  onClick={() =>
                    setOpenSteps((prev) => ({ ...prev, [index]: !prev[index] }))
                  }
                >
                  <span className="agent-trace-step-status">
                    <Icon
                      name={
                        isRetry
                          ? "refresh"
                          : item.ok === undefined
                            ? "clock"
                            : item.ok
                              ? "check"
                              : "alert"
                      }
                      size={12}
                    />
                  </span>
                  <span className="agent-trace-name mono">{item.name}</span>
                  {argsInline && (
                    <span className="agent-trace-args mono" title={argsInline}>
                      {argsInline}
                    </span>
                  )}
                  <span className="agent-trace-spacer" />
                  <span className="agent-trace-state">{statusLabel}</span>
                  <Icon
                    name={stepOpen ? "chevronDown" : "chevronRight"}
                    size={11}
                  />
                </button>
                {stepOpen && (
                  <div className="agent-trace-detail">
                    <div className="agent-trace-field">
                      <span className="agent-trace-label muted tiny">参数</span>
                      <pre className="agent-trace-pre mono">
                        {prettyJson(item.arguments)}
                      </pre>
                    </div>
                    <div className="agent-trace-field">
                      <span className="agent-trace-label muted tiny">返回结果</span>
                      <pre className="agent-trace-pre mono">
                        {item.output ||
                          (item.ok === undefined ? "等待工具执行完成…" : "（无输出）")}
                      </pre>
                    </div>
                  </div>
                )}
              </li>
            );
          })}
        </ol>
      )}
    </div>
  );
}
