import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { fetchDownloads, fetchOverview, loadModel } from "./api";
import { ApiAccess } from "./components/ApiAccess";
import { ApiKeys } from "./components/ApiKeys";
import { Chat } from "./components/Chat";
import { CommandPalette, type Command } from "./components/CommandPalette";
import { Devices } from "./components/Devices";
import { BrandMark, Icon, type IconName } from "./components/Icon";
import { Logs } from "./components/Logs";
import { Models } from "./components/Models";
import { Knowledge } from "./components/Knowledge";
import { OnlineDevices } from "./components/OnlineDevices";
import { PairingApproval } from "./components/PairingApproval";
import { ToastProvider, useToast } from "./components/Toast";
import type { ModelView, Overview, WorkerView } from "./types";

type Tab = "overview" | "devices" | "chat" | "logs" | "models" | "knowledge" | "api-keys" | "api-access";

interface NavItem {
  key: Tab;
  label: string;
  icon: IconName;
  group: string;
  subtitle: string;
}

const NAV: NavItem[] = [
  { key: "overview", label: "概览", icon: "overview", group: "控制台", subtitle: "设备、配对与运行状态" },
  { key: "devices", label: "设备", icon: "phone", group: "控制台", subtitle: "已配对设备、在线状态与模型管理" },
  { key: "chat", label: "对话", icon: "chat", group: "控制台", subtitle: "经 PC 路由到手机的推理对话" },
  { key: "logs", label: "日志", icon: "activity", group: "控制台", subtitle: "路由端运行日志" },
  { key: "models", label: "模型仓库", icon: "models", group: "资源", subtitle: "下载与管理 GGUF 模型" },
  { key: "knowledge", label: "知识库", icon: "layers", group: "资源", subtitle: "文档入库、检索预览与引用来源" },
  { key: "api-keys", label: "API 密钥", icon: "key", group: "接入", subtitle: "客户端访问凭据" },
  { key: "api-access", label: "API 接入", icon: "terminal", group: "接入", subtitle: "OpenAI 兼容接口与文档" },
];

const NAV_GROUPS = ["控制台", "资源", "接入"];

const POLL_MS = 3000;
const MAX_BACKOFF_MS = 30_000;
const SIDEBAR_KEY = "bicycle.sidebar.collapsed";

type Conn = "connecting" | "online" | "retrying";

function loadCollapsed(): boolean {
  try {
    return localStorage.getItem(SIDEBAR_KEY) === "1";
  } catch {
    return false;
  }
}

function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function Stat({
  icon,
  value,
  label,
  sub,
  tone,
}: {
  icon: IconName;
  value: string;
  label: string;
  sub?: string;
  tone?: "ok" | "accent" | "warn";
}) {
  return (
    <div className={`stat ${tone ?? ""}`}>
      <span className="stat-icon">
        <Icon name={icon} size={18} />
      </span>
      <div className="stat-text">
        <div className="stat-value">{value}</div>
        <div className="stat-label">{label}</div>
        {sub && <div className="stat-sub">{sub}</div>}
      </div>
    </div>
  );
}

/**
 * One online device on the overview: a summary line that opens the devices
 * page, plus a quick model load while the phone is idle (nothing loaded).
 */
function OnlineCard({
  worker,
  models,
  onOpen,
  onChanged,
}: {
  worker: WorkerView;
  models: ModelView[];
  onOpen: () => void;
  onChanged: () => Promise<void>;
}) {
  const installed = worker.installed_models;
  const preferred = worker.active_model ?? worker.default_model ?? installed[0] ?? "";
  const [pick, setPick] = useState(preferred);
  const [busy, setBusy] = useState(false);
  const notify = useToast();

  // The phone's model list changes after a sync or an eviction.
  useEffect(() => {
    if (!installed.includes(pick)) {
      setPick(worker.active_model ?? worker.default_model ?? installed[0] ?? "");
    }
  }, [installed, pick, worker.active_model, worker.default_model]);

  const displayName = (id: string) =>
    models.find((model) => model.id === id)?.display_name ?? id;

  async function load() {
    if (!pick || busy) return;
    setBusy(true);
    try {
      const outcome = await loadModel(worker.device_id, pick);
      if (outcome.state === "ready") {
        notify(`已在 ${worker.name} 上加载 ${displayName(outcome.model_id || pick)}`, "ok");
      } else {
        notify(outcome.error || `在 ${worker.name} 上加载失败`, "danger");
      }
      await onChanged();
    } catch (err) {
      notify(errorText(err), "danger");
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="online-card">
      <button className="online-card-main" onClick={onOpen}>
        <span className="online-card-top">
          <span className="dot ok" />
          <span className="online-card-name">{worker.name}</span>
          <span className="badge ok">在线</span>
        </span>
        <span className="online-card-model mono">
          {worker.active_model ??
            (installed.length > 0
              ? `未加载 · 已安装 ${installed.length} 个模型`
              : "未加载模型")}
        </span>
        <span className="online-card-metrics">
          <span>
            <Icon name="battery" size={13} />
            {worker.battery_percent}%
          </span>
          <span>
            <Icon name="thermometer" size={13} />
            {worker.temp_c.toFixed(0)}°C
          </span>
          <span>
            <Icon name="gauge" size={13} />
            {worker.tokens_per_sec.toFixed(1)} tok/s
          </span>
        </span>
      </button>
      {!worker.active_model && installed.length > 0 && (
        <div className="online-card-load">
          <select
            value={pick}
            onChange={(event) => setPick(event.target.value)}
            disabled={busy}
            title="选择手机已安装的模型"
          >
            {installed.map((id) => (
              <option key={id} value={id}>
                {displayName(id)}
              </option>
            ))}
          </select>
          <button className="small" onClick={() => void load()} disabled={busy || !pick}>
            <Icon name="power" size={13} />
            {busy ? "加载中…" : "加载"}
          </button>
        </div>
      )}
    </div>
  );
}

function AppShell() {
  const [tab, setTab] = useState<Tab>("overview");
  const [overview, setOverview] = useState<Overview | null>(null);

  const [activeDownloads, setActiveDownloads] = useState(0);
  useEffect(() => {
    let dead = false;
    const load = async () => {
      try {
        const list = await fetchDownloads();
        if (dead) return;
        const active = list.downloads.filter((job) =>
          ["queued", "downloading", "verifying"].includes(job.state),
        ).length;
        setActiveDownloads(active);
      } catch {
        // ignore: overview/models pages show their own errors
      }
    };
    void load();
    const timer = window.setInterval(() => void load(), 10000);
    return () => {
      dead = true;
      window.clearInterval(timer);
    };
  }, []);
  const [error, setError] = useState<string | null>(null);
  const [conn, setConn] = useState<Conn>("connecting");
  const [collapsed, setCollapsed] = useState(loadCollapsed);
  const [paletteOpen, setPaletteOpen] = useState(false);

  const backoff = useRef(POLL_MS);

  const refresh = useCallback(async () => {
    try {
      const data = await fetchOverview();
      setOverview(data);
      setError(null);
      setConn("online");
      backoff.current = POLL_MS;
    } catch (err) {
      setError(errorText(err));
      setConn("retrying");
      // Slow the poll down while the router is unreachable, but keep trying.
      backoff.current = Math.min(backoff.current * 2, MAX_BACKOFF_MS);
    }
  }, []);

  const refreshNow = useCallback(() => {
    backoff.current = POLL_MS;
    void refresh();
  }, [refresh]);

  // Poll while visible, back off on failures, and refresh immediately when
  // the window comes back into focus.
  useEffect(() => {
    let alive = true;
    let busy = false;
    let timer: number | undefined;

    const schedule = (delay: number) => {
      window.clearTimeout(timer);
      timer = window.setTimeout(() => void tick(), delay);
    };

    const tick = async () => {
      if (!alive || busy) return;
      if (document.hidden) {
        schedule(POLL_MS);
        return;
      }
      busy = true;
      await refresh();
      busy = false;
      if (alive) schedule(backoff.current);
    };

    void tick();
    const onVisible = () => {
      if (!document.hidden && !busy) {
        window.clearTimeout(timer);
        void tick();
      }
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      alive = false;
      window.clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [refresh]);

  const toggleSidebar = useCallback(() => {
    setCollapsed((value) => {
      const next = !value;
      try {
        localStorage.setItem(SIDEBAR_KEY, next ? "1" : "0");
      } catch {
        // Storage may be unavailable; the layout still toggles for this run.
      }
      return next;
    });
  }, []);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      const mod = event.ctrlKey || event.metaKey;
      if (mod && event.key.toLowerCase() === "k") {
        event.preventDefault();
        setPaletteOpen((value) => !value);
      } else if (mod && event.key.toLowerCase() === "b") {
        event.preventDefault();
        toggleSidebar();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [toggleSidebar]);

  const commands = useMemo<Command[]>(() => {
    const nav: Command[] = NAV.map((item) => ({
      id: `nav-${item.key}`,
      label: item.label,
      hint: item.subtitle,
      group: "前往",
      icon: item.icon,
      run: () => setTab(item.key),
    }));
    return [
      ...nav,
      {
        id: "refresh",
        label: "刷新路由端数据",
        hint: "重新拉取设备与模型状态",
        group: "操作",
        icon: "refresh",
        run: refreshNow,
      },
      {
        id: "sidebar",
        label: collapsed ? "展开侧边栏" : "收起侧边栏",
        group: "操作",
        icon: "panel",
        run: toggleSidebar,
      },
    ];
  }, [collapsed, refreshNow, toggleSidebar]);

  const workers = overview?.workers ?? [];
  const online = workers.filter((worker) => worker.online);
  const downloaded = (overview?.models ?? []).filter((model) => model.downloaded).length;
  const loadedModels = new Set(online.map((worker) => worker.active_model).filter(Boolean)).size;
  const queueDepth = online.reduce((sum, worker) => sum + worker.queue_depth, 0);
  const current = NAV.find((item) => item.key === tab) ?? NAV[0];

  const connLabel =
    conn === "online" ? "已连接" : conn === "connecting" ? "连接中…" : "重连中…";

  return (
    <div className={`app ${collapsed ? "collapsed" : ""}`}>
      <aside className="sidebar">
        <div className="brand">
          <span className="brand-mark">
            <BrandMark size={19} />
          </span>
          <div className="brand-text">
            <span className="brand-name">Bicycle</span>
            <span className="brand-sub">PC 控制台</span>
          </div>
        </div>

        <nav className="nav">
          {NAV_GROUPS.map((group) => (
            <div className="nav-group" key={group}>
              <div className="nav-group-label">{group}</div>
              {NAV.filter((item) => item.group === group).map((item) => (
                <button
                  key={item.key}
                  className={`nav-item ${tab === item.key ? "active" : ""}`}
                  onClick={() => setTab(item.key)}
                  title={collapsed ? item.label : undefined}
                >
                  <Icon name={item.icon} size={17} />
                  <span className="nav-item-label">{item.label}</span>
                  {item.key === "devices" && online.length > 0 && (
                    <span className="nav-item-count">{online.length}</span>
                  )}
                  {item.key === "models" && activeDownloads > 0 && (
                    <span className="nav-item-count">{activeDownloads}</span>
                  )}
                </button>
              ))}
            </div>
          ))}
        </nav>

        <OnlineDevices workers={online} onOpen={() => setTab("devices")} />

        <div className="sidebar-foot">
          <div className="router-status" title={overview?.router.id}>
            <span className={`dot ${conn === "online" ? "ok" : conn === "retrying" ? "warn" : ""}`} />
            <div className="router-status-text">
              <span className="router-status-name">{overview?.router.name ?? "Bicycle Router"}</span>
              <span className="router-status-meta">
                {overview ? `协议 v${overview.router.protocol_version}` : "等待路由端…"}
              </span>
            </div>
          </div>
          <button
            className="icon-btn sidebar-toggle"
            onClick={toggleSidebar}
            title={collapsed ? "展开侧边栏 (Ctrl+B)" : "收起侧边栏 (Ctrl+B)"}
          >
            <Icon name="panel" />
          </button>
        </div>
      </aside>

      <main className="main">
        <header className="topbar">
          <div className="topbar-title">
            <h1>{current.label}</h1>
            <span className="topbar-sub">{current.subtitle}</span>
          </div>
          <div className="topbar-actions">
            <button className="cmd-trigger" onClick={() => setPaletteOpen(true)}>
              <Icon name="search" size={15} />
              <span>快速跳转</span>
              <kbd>Ctrl K</kbd>
            </button>
            <button
              className={`conn-pill ${conn}`}
              onClick={refreshNow}
              title={error ?? "点击立即刷新"}
            >
              <span className="conn-dot" />
              {connLabel}
            </button>
            <button className="icon-btn" onClick={refreshNow} title="刷新">
              <Icon name="refresh" />
            </button>
          </div>
        </header>

        {error && (
          <div className="banner error">
            <Icon name="alert" size={15} />
            <span>{error}</span>
            <button className="ghost small" onClick={refreshNow}>
              重试
            </button>
          </div>
        )}

        <section className={tab === "chat" ? "content chat-content" : "content"} key={tab}>
          {tab === "overview" && (
            <div className="overview">
              <div className="stat-grid">
                <Stat
                  icon="phone"
                  value={overview ? `${online.length}/${workers.length}` : "–"}
                  label="设备在线"
                  sub={workers.length === 0 ? "等待手机配对" : "局域网内的手机"}
                  tone={online.length > 0 ? "ok" : undefined}
                />
                <Stat
                  icon="models"
                  value={overview ? `${downloaded}` : "–"}
                  label="已下载模型"
                  sub={overview ? `仓库共 ${overview.models.length} 个` : undefined}
                />
                <Stat
                  icon="gauge"
                  value={overview ? `${loadedModels}` : "–"}
                  label="已加载模型"
                  sub="在线设备上正在服务"
                  tone={loadedModels > 0 ? "accent" : undefined}
                />
                <Stat
                  icon="layers"
                  value={overview ? `${queueDepth}` : "–"}
                  label="推理队列"
                  sub="待处理的请求"
                  tone={queueDepth > 0 ? "warn" : undefined}
                />
              </div>

              <section className="online-panel card">
                <header className="section-head">
                  <div>
                    <h2>在线设备</h2>
                    <span className="muted">
                      {online.length > 0
                        ? `${online.length} 台设备正在提供服务`
                        : "还没有设备在线"}
                    </span>
                  </div>
                  <button className="ghost small" onClick={() => setTab("devices")}>
                    <Icon name="phone" size={14} />
                    管理设备
                    <Icon name="chevronRight" size={13} />
                  </button>
                </header>

                {online.length === 0 ? (
                  <div className="online-empty">
                    <span className="online-empty-icon">
                      <Icon name="wifi" size={18} />
                    </span>
                    <div className="online-empty-text">
                      <p>没有在线的手机</p>
                      <span className="muted tiny">
                        在「设备」页配对手机后，它们会出现在这里。
                      </span>
                    </div>
                    <button className="ghost small" onClick={() => setTab("devices")}>
                      去配对
                    </button>
                  </div>
                ) : (
                  <div className="online-grid">
                    {online.map((worker) => (
                      <OnlineCard
                        key={worker.device_id}
                        worker={worker}
                        models={overview?.models ?? []}
                        onOpen={() => setTab("devices")}
                        onChanged={refresh}
                      />
                    ))}
                  </div>
                )}
              </section>
            </div>
          )}

          {tab === "devices" && (
            <Devices
              workers={overview?.workers ?? []}
              models={overview?.models ?? []}
              onChanged={refresh}
            />
          )}

          {tab === "models" && <Models models={overview?.models ?? []} onChanged={refresh} />}

          {tab === "knowledge" && (
            <Knowledge
              models={(overview?.models ?? [])
                .filter((model) => model.model_type !== "embedding")
                .map((model) => model.id)}
              embeddingModels={(overview?.models ?? [])
                .filter((model) => model.model_type === "embedding")
                .map((model) => model.id)}
            />
          )}

          {tab === "logs" && <Logs />}

          {tab === "chat" && (
            <Chat models={overview?.models ?? []} workers={overview?.workers ?? []} />
          )}

          {tab === "api-keys" && <ApiKeys />}

          {tab === "api-access" && <ApiAccess />}
        </section>
      </main>

      {paletteOpen && (
        <CommandPalette commands={commands} onClose={() => setPaletteOpen(false)} />
      )}

      <PairingApproval />
    </div>
  );
}

export default function App() {
  return (
    <ToastProvider>
      <AppShell />
    </ToastProvider>
  );
}
