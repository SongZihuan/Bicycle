import { useMemo, useState } from "react";

import { removeDevice, renameDevice } from "../api";
import { DevicePanel } from "./DevicePanel";
import { Icon } from "./Icon";
import { Modal } from "./Modal";
import { PairingCard } from "./PairingCard";
import { useToast } from "./Toast";
import type { ModelView, WorkerView } from "../types";

type DeviceFilter = "all" | "online" | "offline";

const FILTERS: { key: DeviceFilter; label: string }[] = [
  { key: "all", label: "全部" },
  { key: "online", label: "在线" },
  { key: "offline", label: "离线" },
];

const NAME_MAX = 64;

function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

/** Unix-seconds string from the router → a short relative label. */
function relativeTime(unixSeconds: string | null): string | null {
  if (!unixSeconds) return null;
  const value = Number(unixSeconds);
  if (!Number.isFinite(value) || value <= 0) return null;
  const delta = Math.max(0, Math.floor(Date.now() / 1000) - value);
  if (delta < 60) return "刚刚";
  if (delta < 3600) return `${Math.floor(delta / 60)} 分钟前`;
  if (delta < 86400) return `${Math.floor(delta / 3600)} 小时前`;
  return `${Math.floor(delta / 86400)} 天前`;
}

function deviceMeta(worker: WorkerView): string[] {
  return [worker.platform, worker.model, worker.os_version, worker.app_version].filter(
    (value): value is string => Boolean(value),
  );
}

export function Devices({
  workers,
  models,
  onChanged,
}: {
  workers: WorkerView[];
  models: ModelView[];
  onChanged: () => Promise<void>;
}) {
  const [filter, setFilter] = useState<DeviceFilter>("all");
  const [query, setQuery] = useState("");
  const [expanded, setExpanded] = useState<string | null>(null);
  const [renaming, setRenaming] = useState<WorkerView | null>(null);
  const [draft, setDraft] = useState("");
  const [removing, setRemoving] = useState<WorkerView | null>(null);
  const [pairingOpen, setPairingOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const notify = useToast();

  const onlineCount = workers.filter((worker) => worker.online).length;
  const offlineCount = workers.length - onlineCount;

  const filtered = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return workers
      .filter((worker) =>
        filter === "all" ? true : filter === "online" ? worker.online : !worker.online,
      )
      .filter((worker) => {
        if (!needle) return true;
        return [
          worker.name,
          worker.device_id,
          worker.platform,
          worker.model,
          worker.os_version,
          worker.active_model,
          ...worker.installed_models,
        ]
          .filter((value): value is string => Boolean(value))
          .some((value) => value.toLowerCase().includes(needle));
      })
      .sort(
        (a, b) =>
          Number(b.online) - Number(a.online) || a.name.localeCompare(b.name, "zh-CN"),
      );
  }, [workers, filter, query]);

  const groups = [
    { key: "online" as const, title: "在线设备", items: filtered.filter((w) => w.online) },
    { key: "offline" as const, title: "离线设备", items: filtered.filter((w) => !w.online) },
  ].filter((group) => group.items.length > 0);

  const counts: Record<DeviceFilter, number> = {
    all: workers.length,
    online: onlineCount,
    offline: offlineCount,
  };

  function openRename(worker: WorkerView) {
    setRenaming(worker);
    setDraft(worker.name);
  }

  async function saveRename() {
    if (!renaming || busy) return;
    const name = draft.trim();
    if (!name) return;
    setBusy(true);
    try {
      await renameDevice(renaming.device_id, name);
      notify(`已重命名为 ${name}`, "ok");
      setRenaming(null);
      await onChanged();
    } catch (err) {
      notify(errorText(err), "danger");
    } finally {
      setBusy(false);
    }
  }

  async function confirmRemove() {
    if (!removing || busy) return;
    setBusy(true);
    try {
      await removeDevice(removing.device_id);
      notify(`已移除 ${removing.name}`, "ok");
      if (expanded === removing.device_id) setExpanded(null);
      setRemoving(null);
      await onChanged();
    } catch (err) {
      notify(errorText(err), "danger");
    } finally {
      setBusy(false);
    }
  }

  function renderDevice(worker: WorkerView) {
    const open = expanded === worker.device_id;
    const meta = deviceMeta(worker);
    const lastSeen = relativeTime(worker.last_seen);

    return (
      <article
        key={worker.device_id}
        className={`device-item ${worker.online ? "online" : "offline"} ${open ? "open" : ""}`}
      >
        <div className="device-item-main">
          <span
            className={`device-dot ${worker.online ? "ok" : "off"}`}
            title={worker.online ? "在线" : "离线"}
          />
          <span className="device-avatar">
            <Icon name={worker.platform === "pc" ? "server" : "phone"} size={17} />
          </span>

          <div className="device-item-title">
            <div className="device-name-row">
              <h3>{worker.name}</h3>
              <span className={`status-pill ${worker.online ? "ok" : "off"}`}>
                {worker.online ? "在线" : "离线"}
              </span>
              {!worker.paired && <span className="badge accent">未配对</span>}
            </div>
            <div className="device-item-sub">
              <span className="mono">{worker.device_id}</span>
              {meta.length > 0 && <span>· {meta.join(" · ")}</span>}
              {worker.online && (
                <span className="device-item-active" title={worker.active_model ?? "未加载模型"}>
                  · {worker.active_model ?? "未加载模型"}
                </span>
              )}
              {worker.online && !worker.active_model && worker.default_model && (
                <span title="手机默认模型">· 默认 {worker.default_model}</span>
              )}
              {!worker.online && lastSeen && <span>· 上次在线 {lastSeen}</span>}
              {!worker.online && worker.last_addr && <span>· {worker.last_addr}</span>}
            </div>
          </div>

          {worker.online && (
            <div className="device-quick">
              <span title="电量">
                <Icon name="battery" size={13} />
                {worker.battery_percent}%
              </span>
              <span title="温度">
                <Icon name="thermometer" size={13} />
                {worker.temp_c.toFixed(0)}°C
              </span>
              <span title="队列">
                <Icon name="layers" size={13} />
                {worker.queue_depth}
              </span>
              <span title="生成速度">
                <Icon name="gauge" size={13} />
                {worker.tokens_per_sec.toFixed(1)} t/s
              </span>
            </div>
          )}

          <div className="device-item-actions">
            {worker.online && (
              <button
                className={`ghost small ${open ? "on" : ""}`}
                onClick={() => setExpanded(open ? null : worker.device_id)}
              >
                <Icon
                  name="chevronDown"
                  size={13}
                  className={`chevron ${open ? "open" : ""}`}
                />
                {open ? "收起" : "管理"}
              </button>
            )}
            {worker.paired && (
              <>
                <button
                  className="icon-btn"
                  title="重命名"
                  onClick={() => openRename(worker)}
                >
                  <Icon name="edit" size={14} />
                </button>
                <button
                  className="icon-btn danger"
                  title="移除配对"
                  onClick={() => setRemoving(worker)}
                >
                  <Icon name="trash" size={14} />
                </button>
              </>
            )}
          </div>
        </div>

        {open && worker.online && (
          <DevicePanel worker={worker} models={models} onChanged={onChanged} />
        )}
      </article>
    );
  }

  return (
    <div className="devices-page">
      <section className="device-browser">
          <header className="device-browser-head">
            <div className="device-browser-title">
              <h2>设备列表</h2>
              <span className="muted">
                在线 {onlineCount} · 离线 {offlineCount} · 共 {workers.length} 台
              </span>
            </div>
            <div className="device-head-actions">
              <button className="small" onClick={() => setPairingOpen(true)}>
                <Icon name="phone" size={13} />
                配对手机
              </button>
              <div className="device-counts">
                <span className="count-pill ok">
                  <span className="dot ok" />
                  {onlineCount} 在线
                </span>
                <span className="count-pill">
                  <span className="dot off" />
                  {offlineCount} 离线
                </span>
              </div>
            </div>
          </header>

          <div className="device-toolbar">
            <div className="search-field">
              <Icon name="search" size={15} />
              <input
                className="filter"
                placeholder="搜索设备名称、ID 或模型…"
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
              {FILTERS.map((item) => (
                <button
                  key={item.key}
                  className={filter === item.key ? "on" : ""}
                  onClick={() => setFilter(item.key)}
                >
                  {item.label}
                  <span className="seg-count">{counts[item.key]}</span>
                </button>
              ))}
            </div>
          </div>

          {groups.length === 0 ? (
            <div className="devices-empty">
              <span className="empty-icon">
                <Icon name={workers.length === 0 ? "phone" : "search"} size={24} />
              </span>
              <h2>{workers.length === 0 ? "还没有配对设备" : "没有匹配的设备"}</h2>
              <p className="muted">
                {workers.length === 0
                  ? "用配对二维码添加第一台手机，之后它会一直出现在这里。"
                  : "换个关键词或筛选条件试试。"}
              </p>
              {workers.length === 0 && (
                <button className="small" onClick={() => setPairingOpen(true)}>
                  <Icon name="phone" size={13} />
                  配对手机
                </button>
              )}
            </div>
          ) : (
            <div className="device-groups">
              {groups.map((group) => (
                <section className="device-group" key={group.key}>
                  <header className="device-group-head">
                    <span className={`dot ${group.key === "online" ? "ok" : "off"}`} />
                    <span>{group.title}</span>
                    <span className="device-group-count">{group.items.length}</span>
                  </header>
                  <div className="device-items">{group.items.map(renderDevice)}</div>
                </section>
              ))}
            </div>
          )}
      </section>

      {pairingOpen && (
        <Modal title="配对手机" onClose={() => setPairingOpen(false)}>
          <PairingCard />
        </Modal>
      )}

      {renaming && (
        <Modal title="重命名设备" onClose={() => (!busy ? setRenaming(null) : undefined)}>
          <label className="field">
            <span>设备名称</span>
            <input
              autoFocus
              value={draft}
              maxLength={NAME_MAX}
              onChange={(event) => setDraft(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter") void saveRename();
              }}
            />
          </label>
          <p className="modal-note muted">
            名称保存在 PC 端；手机重新连接时不会被它上报的名称覆盖。
          </p>
          <div className="modal-actions">
            <button className="ghost" disabled={busy} onClick={() => setRenaming(null)}>
              取消
            </button>
            <button disabled={busy || !draft.trim()} onClick={() => void saveRename()}>
              {busy ? "保存中…" : "保存"}
            </button>
          </div>
        </Modal>
      )}

      {removing && (
        <Modal title="移除配对设备" onClose={() => (!busy ? setRemoving(null) : undefined)}>
          <p className="modal-note">
            确定移除 <strong>{removing.name}</strong>（
            <span className="mono">{removing.device_id}</span>）吗？
          </p>
          <p className="modal-note muted">
            移除后该设备会立即断开，必须重新扫码才能再次接入。手机上的模型文件不会被删除。
          </p>
          <div className="modal-actions">
            <button className="ghost" disabled={busy} onClick={() => setRemoving(null)}>
              取消
            </button>
            <button className="danger" disabled={busy} onClick={() => void confirmRemove()}>
              {busy ? "移除中…" : "移除"}
            </button>
          </div>
        </Modal>
      )}
    </div>
  );
}
