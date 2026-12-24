import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

import {
  addWorkspaceRoot,
  browseWorkspaceDirs,
  createSession,
  createWorkspaceDir,
  deleteSession,
  fetchAgents,
  fetchSession,
  fetchSessions,
  fetchWorkspaceDirs,
  fetchWorkspaceFile,
  fetchWorkspaceFiles,
  stopSessionMessage,
  streamSessionMessage,
  updateSession,
} from "../api";
import type {
  AgentProfile,
  ModelView,
  SessionSummary,
  StoredMessage,
  ToolTraceItem,
  WorkerView,
  WorkspaceBrowse,
  WorkspaceDir,
  WorkspaceFile,
} from "../types";
import { AgentTrace, parseToolTrace } from "./chat/AgentTrace";
import { Markdown } from "./chat/Markdown";
import {
  formatFileBlock,
  parseUserContent,
  shortPathLabel,
  type AttachedFileContent,
} from "./chat/messageContent";
import { Icon } from "./Icon";
import { ModelLogo } from "./ModelLogo";

const SESSION_PAGE = 50;
const SEARCH_DEBOUNCE_MS = 300;

function formatTime(ms: number): string {
  const delta = Date.now() - ms;
  if (delta < 60_000) return "刚刚";
  if (delta < 3_600_000) return `${Math.floor(delta / 60_000)} 分钟前`;
  if (delta < 86_400_000) return `${Math.floor(delta / 3_600_000)} 小时前`;
  if (delta < 2 * 86_400_000) return "昨天";
  const date = new Date(ms);
  const sameYear = date.getFullYear() === new Date().getFullYear();
  return date.toLocaleDateString(
    [],
    sameYear ? { month: "2-digit", day: "2-digit" } : { year: "2-digit", month: "2-digit", day: "2-digit" },
  );
}

/** Recency bucket for a session, in the style of ChatGPT's history list. */
function sessionGroup(ms: number): string {
  const now = new Date();
  const startOfToday = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
  if (ms >= startOfToday) return "今天";
  if (ms >= startOfToday - 86_400_000) return "昨天";
  if (ms >= startOfToday - 7 * 86_400_000) return "近 7 天";
  const date = new Date(ms);
  return date.getFullYear() === now.getFullYear() ? "更早" : `${date.getFullYear()} 年`;
}

/** Sessions arrive newest-first; keep that order and bucket them by recency. */
function groupSessions(sessions: SessionSummary[]): [string, SessionSummary[]][] {
  const order: string[] = [];
  const map = new Map<string, SessionSummary[]>();
  for (const session of sessions) {
    const label = sessionGroup(session.updated_at);
    const list = map.get(label);
    if (list) list.push(session);
    else {
      map.set(label, [session]);
      order.push(label);
    }
  }
  return order.map((label) => [label, map.get(label) ?? []]);
}

function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

interface UserTurnView {
  files: AttachedFileContent[];
  text: string;
}

/** User bubble: attachment chips + typed text, never raw file dumps. */
function UserTurnBody({
  turn,
  turnKey,
  openFile,
  onToggleFile,
}: {
  turn: UserTurnView;
  turnKey: string;
  openFile: string | null;
  onToggleFile: (key: string) => void;
}) {
  return (
    <>
      {turn.files.length > 0 && (
        <div className="msg-files">
          {turn.files.map((file, index) => {
            const key = `${turnKey}:${index}`;
            const open = openFile === key;
            return (
              <button
                type="button"
                key={key}
                className={`msg-file-chip ${open ? "on" : ""}`}
                title={`查看随消息注入的 ${file.path} 内容`}
                onClick={() => onToggleFile(key)}
              >
                <Icon name="file" size={12} />
                <span className="msg-file-name">{file.path}</span>
                <span className="msg-file-lines">{file.content.split("\n").length} 行</span>
                <Icon name={open ? "chevronDown" : "chevronRight"} size={11} />
              </button>
            );
          })}
        </div>
      )}
      {turn.files.map((file, index) => {
        const key = `${turnKey}:${index}`;
        if (openFile !== key) return null;
        return (
          <div className="msg-file-view" key={`view-${key}`}>
            <div className="msg-file-view-head">
              <span className="mono">{file.path}</span>
              <span className="muted tiny">已注入模型上下文</span>
            </div>
            <pre>{file.content}</pre>
          </div>
        );
      })}
      {turn.text.trim() && <div className="msg-user-text">{turn.text}</div>}
    </>
  );
}

function errorInfo(raw: string, partial: boolean): { title: string; hint: string } {
  const lower = raw.toLowerCase();
  if (lower.includes("did not answer in time") || lower.includes("timeout")) {
    return {
      title: partial ? "回复中断：推理响应超时" : "推理响应超时",
      hint: "推理未在限定时间内返回（常见于长上下文预填充、多轮工具调用、刚切换模型或设备繁忙/休眠）。下方保留了已完成的工具执行链路，确认模型在线后可直接重试。",
    };
  }
  if (lower.includes("worker_disconnected") || lower.includes("disconnected")) {
    return {
      title: partial ? "回复中断：设备连接断开" : "设备连接已断开",
      hint: "手机与路由端的会话中断。确认手机在线且推理服务正常运行后，可直接重试此条。",
    };
  }
  return {
    title: partial ? "回复未完整生成" : "本轮生成失败",
    hint: "请重试，或在下方切换其他在线模型。",
  };
}

function formatTranscript(title: string, items: StoredMessage[], modelName: (id: string | null) => string): string {
  const lines = [`# ${title}`, ""];
  for (const m of items) {
    if (m.role === "user") {
      const turn = parseUserContent(m.content);
      const files = turn.files.map((f) => `@${f.path}`).join(" ");
      lines.push(`## 我 ${files}`, "", turn.text || files, "");
    } else {
      lines.push(`## ${modelName(m.model_id)}`, "", m.content || m.error || "", "");
    }
  }
  return lines.join("\n");
}

/** Router-assigned model sentinel (backend resolves `model_id: "auto"`). */
const AUTO_MODEL = "auto";

/** Chat page only offers text-generation models, never embedding encoders. */
function isChatModel(m: {
  id: string;
  display_name: string;
  family: string | null;
  model_type?: string;
}): boolean {
  if (m.model_type) return m.model_type === "chat";
  if (m.family === "minilm") return false;
  return !/embed|minilm|bge-/i.test(`${m.id} ${m.display_name}`);
}

/** True when `@workspace` filter text is a filesystem path rather than a preset keyword. */
function looksLikeWorkspacePath(text: string): boolean {
  return (
    text.startsWith("/") ||
    text.startsWith("~") ||
    text.startsWith("./") ||
    text.startsWith("../") ||
    /^[A-Za-z]:[\\/]/.test(text) ||
    text.includes("/") ||
    text.includes("\\")
  );
}

function isAbsoluteFsPath(text: string): boolean {
  return text.startsWith("/") || text.startsWith("~") || /^[A-Za-z]:[\\/]/.test(text);
}

type WorkspaceMentionItem = {
  key: string;
  kind: "dir" | "browse";
  value: string;
  label: string;
  hint: string;
  title: string;
};

/** Stage-aware waiting hint that avoids internal token/protocol jargon. */
function waitingText(hasPlacement: boolean, tools: ToolTraceItem[]): string {
  const running = tools.find((tool) => tool.ok === undefined);
  if (running) return `正在执行 ${running.name} 工具，请稍候…`;
  const last = tools[tools.length - 1];
  if (last?.name === "自动重试") return "模型响应出现波动，正在自动重试…";
  if (tools.length > 0) return "已获取工具结果，正在继续生成回复…";
  if (hasPlacement) return "模型正在理解上下文，准备生成回复…";
  return "正在连接推理服务并分配模型…";
}

async function copyText(text: string): Promise<void> {
  if (navigator.clipboard?.writeText) {
    await navigator.clipboard.writeText(text);
    return;
  }
  const area = document.createElement("textarea");
  area.value = text;
  area.style.position = "fixed";
  area.style.opacity = "0";
  document.body.appendChild(area);
  area.select();
  document.execCommand("copy");
  area.remove();
}

export function Chat({ models, workers }: { models: ModelView[]; workers: WorkerView[] }) {
  const [sessions, setSessions] = useState<SessionSummary[]>([]);
  const [selected, setSelected] = useState<string | null>(null);
  const [messages, setMessages] = useState<StoredMessage[]>([]);
  const [model, setModel] = useState<string>(AUTO_MODEL);
  const [input, setInput] = useState("");
  const [streaming, setStreaming] = useState(false);
  const [draft, setDraft] = useState("");
  const [pendingUser, setPendingUser] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [renaming, setRenaming] = useState<string | null>(null);
  const [renameText, setRenameText] = useState("");
  const [query, setQuery] = useState("");
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [nextBefore, setNextBefore] = useState<number | null>(null);
  const [atBottom, setAtBottom] = useState(true);
  const [copied, setCopied] = useState<number | null>(null);
  /** Device and model the router placed the running turn on. */
  const [placement, setPlacement] = useState<{ device: string; model: string } | null>(null);
  /** Open `@` picker: token span in the input, filter text and highlighted row. */
  const [mention, setMention] = useState<{
    kind: "file" | "workspace";
    start: number;
    end: number;
    query: string;
    index: number;
  } | null>(null);
  const [workspaceFiles, setWorkspaceFiles] = useState<WorkspaceFile[] | null>(null);
  const [mentionLoading, setMentionLoading] = useState(false);
  /** Files locked to this composer; their content is added on send. */
  const [attachments, setAttachments] = useState<WorkspaceFile[]>([]);
  /** Selectable workspace directories and the draft session's choice. */
  const [workspaceDirs, setWorkspaceDirs] = useState<WorkspaceDir[]>([]);
  const [pathBrowse, setPathBrowse] = useState<WorkspaceBrowse | null>(null);
  const [pathBrowseLoading, setPathBrowseLoading] = useState(false);
  const pathBrowseSeq = useRef(0);
  const [draftWorkspace, setDraftWorkspace] = useState("");
  const [workspaceMenu, setWorkspaceMenu] = useState(false);
  const [pickingWorkspace, setPickingWorkspace] = useState(false);
  /** Agent profiles and the draft session's choice ("" = default profile). */
  const [agents, setAgents] = useState<AgentProfile[]>([]);
  const [draftAgent, setDraftAgent] = useState("");
  /** Tool activity of the running turn, newest last. */
  const [toolFeed, setToolFeed] = useState<ToolTraceItem[]>([]);
  const [railOpen, setRailOpen] = useState(true);
  const [openFileView, setOpenFileView] = useState<string | null>(null);
  const [copiedAll, setCopiedAll] = useState(false);
  const [elapsedSec, setElapsedSec] = useState(0);

  const workspaceAddRef = useRef<HTMLDivElement>(null);

  const abortRef = useRef<AbortController | null>(null);
  const activeSessionRef = useRef<string | null>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const composerRef = useRef<HTMLTextAreaElement>(null);
  const booted = useRef(false);
  const skipScroll = useRef(false);
  const stick = useRef(true);
  const drafts = useRef(new Map<string, string>());
  /** Locked files per session, saved/restored with the drafts. */
  const attachmentDrafts = useRef(new Map<string, WorkspaceFile[]>());
  const inputRef = useRef(input);
  const attachmentsRef = useRef(attachments);
  const selectedRef = useRef<string | null>(selected);
  const queryRef = useRef(query);
  const searchSeq = useRef(0);
  const copiedTimer = useRef<number | null>(null);
  const firstSearch = useRef(true);
  const workspaceLoaded = useRef(false);

  inputRef.current = input;
  selectedRef.current = selected;
  queryRef.current = query;
  attachmentsRef.current = attachments;

  // -------------------------------------------------------------- derived

  const onlineWorkers = useMemo(() => workers.filter((w) => w.online), [workers]);

  /** Workspace directory of the open session (or of the draft). */
  const workspace =
    sessions.find((session) => session.id === selected)?.workspace ?? draftWorkspace;
  /** Agent profile of the open session (or of the draft); "" = default. */
  const agentId =
    sessions.find((session) => session.id === selected)?.agent_id ?? draftAgent;
  const workspaceGroups = useMemo(() => {
    const groups = new Map<string, WorkspaceDir[]>();
    for (const dir of workspaceDirs) {
      const list = groups.get(dir.group);
      if (list) list.push(dir);
      else groups.set(dir.group, [dir]);
    }
    return [...groups.entries()];
  }, [workspaceDirs]);

  /**
   * Every model the user can reach right now, folded across online devices:
   * `loadedOn` are devices serving it, `installedOn` devices that have it on
   * disk (the router loads it on demand when a request arrives).
   */
  const availability = useMemo(() => {
    const map = new Map<
      string,
      { id: string; name: string; loadedOn: string[]; installedOn: string[] }
    >();
    const entry = (id: string) => {
      let item = map.get(id);
      if (!item) {
        item = {
          id,
          name: models.find((m) => m.id === id)?.display_name ?? id,
          loadedOn: [],
          installedOn: [],
        };
        map.set(id, item);
      }
      return item;
    };
    for (const worker of onlineWorkers) {
      if (worker.active_model) {
        const item = entry(worker.active_model);
        item.loadedOn.push(worker.name);
        if (!item.installedOn.includes(worker.name)) item.installedOn.push(worker.name);
      }
      for (const id of worker.installed_models) {
        const item = entry(id);
        if (!item.installedOn.includes(worker.name)) item.installedOn.push(worker.name);
      }
    }
    // Loaded first, then everything the phones can load, then by name.
    return [...map.values()]
      .filter((item) => {
        const meta = models.find((m) => m.id === item.id);
        return isChatModel(
          meta ?? { id: item.id, display_name: item.name, family: null },
        );
      })
      .sort(
        (a, b) =>
          Number(b.loadedOn.length > 0) - Number(a.loadedOn.length > 0) ||
          a.name.localeCompare(b.name, "zh-CN"),
      );
  }, [onlineWorkers, models]);

  /** Flat model list by display name; device placement is left to the router. */
  const modelOptions = useMemo(() => {
    const byId = new Map<string, string>();
    for (const m of models) {
      if (isChatModel(m)) byId.set(m.id, m.display_name || m.id);
    }
    for (const item of availability) {
      if (!byId.has(item.id)) byId.set(item.id, item.name);
    }
    return [...byId.entries()]
      .map(([id, name]) => ({ id, name }))
      .sort((a, b) => a.name.localeCompare(b.name, "zh-CN"));
  }, [models, availability]);

  const currentModel = models.find((m) => m.id === model) ?? null;
  /** `auto` needs only an online worker; a concrete model must be servable. */
  const serving =
    model === AUTO_MODEL
      ? onlineWorkers.length > 0
      : availability.some((m) => m.id === model);

  const mentionMatches = useMemo(() => {
    if (!mention || mention.kind !== "file" || !workspaceFiles) return [];
    const needle = mention.query.trim().toLowerCase();
    return workspaceFiles
      .filter((file) => !needle || file.path.toLowerCase().includes(needle))
      .slice(0, 8);
  }, [mention, workspaceFiles]);

  const workspaceMatches = useMemo(() => {
    if (!mention || mention.kind !== "workspace") return [];
    const needle = mention.query.trim().toLowerCase();
    if (looksLikeWorkspacePath(needle)) return [];
    return workspaceDirs
      .filter((dir) => {
        if (!needle) return true;
        return (
          dir.label.toLowerCase().includes(needle) ||
          dir.value.toLowerCase().includes(needle) ||
          dir.group.toLowerCase().includes(needle)
        );
      })
      .slice(0, 12);
  }, [mention, workspaceDirs]);

  const pathBrowseQuery =
    mention?.kind === "workspace" && looksLikeWorkspacePath(mention.query.trim())
      ? mention.query.trim()
      : null;

  useEffect(() => {
    if (!pathBrowseQuery) {
      setPathBrowse(null);
      setPathBrowseLoading(false);
      return;
    }
    const seq = ++pathBrowseSeq.current;
    setPathBrowseLoading(true);
    const timer = window.setTimeout(() => {
      browseWorkspaceDirs(pathBrowseQuery)
        .then((res) => {
          if (pathBrowseSeq.current === seq) setPathBrowse(res);
        })
        .catch(() => {
          if (pathBrowseSeq.current === seq) setPathBrowse(null);
        })
        .finally(() => {
          if (pathBrowseSeq.current === seq) setPathBrowseLoading(false);
        });
    }, 120);
    return () => window.clearTimeout(timer);
  }, [pathBrowseQuery]);

  const workspaceItems = useMemo<WorkspaceMentionItem[]>(() => {
    if (!mention || mention.kind !== "workspace") return [];
    const items: WorkspaceMentionItem[] = [];
    if (pathBrowseQuery) {
      const exact = pathBrowse?.exact ?? null;
      if (exact && !pathBrowseQuery.endsWith("/")) {
        items.push({
          key: `exact:${exact}`,
          kind: "dir",
          value: exact,
          label: exact,
          hint: "使用此目录",
          title: exact,
        });
      }
      for (const entry of (pathBrowse?.directories ?? []).slice(0, 14)) {
        if (entry.path === exact) continue;
        items.push({
          key: `sub:${entry.path}`,
          kind: "dir",
          value: entry.path,
          label: entry.name,
          hint: shortPathLabel(entry.path),
          title: entry.path,
        });
      }
    } else {
      for (const dir of workspaceMatches) {
        items.push({
          key: `${dir.value}::${dir.label}`,
          kind: "dir",
          value: dir.value,
          label: dir.label,
          hint: dir.value === workspace ? "当前" : dir.group || shortPathLabel(dir.value),
          title: dir.value || dir.label,
        });
      }
    }
    items.push({
      key: "__browse__",
      kind: "browse",
      value: "",
      label: "浏览本机其他目录…",
      hint: "选择任意文件夹",
      title: "打开系统目录选择器选择工作目录",
    });
    return items;
  }, [mention, pathBrowseQuery, pathBrowse, workspaceMatches, workspace]);

  /** In file mode, offer `@workspace` as a command row while query still prefixes it. */
  const workspaceCommandVisible = Boolean(
    mention &&
      mention.kind === "file" &&
      "workspace".startsWith(mention.query.trim().toLowerCase()),
  );
  const activeMentionCount =
    mention?.kind === "workspace"
      ? workspaceItems.length
      : mentionMatches.length + (workspaceCommandVisible ? 1 : 0);
  const mentionActive = Math.min(
    mention?.index ?? 0,
    Math.max(activeMentionCount - 1, 0),
  );

  const selectedSession = useMemo(
    () => sessions.find((session) => session.id === selected) ?? null,
    [sessions, selected],
  );
  const selectedTitle = selectedSession?.title ?? "新对话";
  const modelDisplayName = useCallback(
    (id: string | null) =>
      id ? models.find((m) => m.id === id)?.display_name ?? id : currentModel?.display_name ?? "Bicycle",
    [models, currentModel],
  );

  const retryPrompts = useMemo(() => {
    const map = new Map<number, string>();
    let lastUser: string | null = null;
    for (const m of messages) {
      if (m.role === "user") lastUser = m.content;
      else if (m.status !== "complete" && lastUser) map.set(m.id, lastUser);
    }
    return map;
  }, [messages]);

  useEffect(() => {
    if (!streaming) return;
    const startedAt = Date.now();
    setElapsedSec(0);
    const timer = window.setInterval(
      () => setElapsedSec(Math.floor((Date.now() - startedAt) / 1000)),
      1000,
    );
    return () => window.clearInterval(timer);
  }, [streaming]);

  const draftModelPicked = useRef(false);

  // New-chat drafts default to `auto` so the router assigns both model and
  // device. Manual picks in the dropdown are respected for the draft. An
  // open session keeps its saved setting unless it points at an embedding
  // model (never valid for chat).
  useEffect(() => {
    if (!selected) {
      if (draftModelPicked.current && model) return;
      if (model !== AUTO_MODEL) setModel(AUTO_MODEL);
      return;
    }

    if (model === AUTO_MODEL) return;
    const currentIsChat = currentModel
      ? isChatModel(currentModel)
      : !/embed|minilm|bge-/i.test(model);
    if (!currentIsChat) setModel(AUTO_MODEL);
  }, [selected, model, currentModel]);

  // -------------------------------------------------------------- sessions

  const refreshSessions = useCallback(async (text?: string) => {
    const seq = ++searchSeq.current;
    try {
      const page = await fetchSessions(
        SESSION_PAGE,
        null,
        (text ?? queryRef.current).trim() || undefined,
      );
      if (seq === searchSeq.current) {
        setSessions(page.sessions);
        setNextCursor(page.next_cursor);
      }
      return page.sessions;
    } catch (err) {
      if (seq === searchSeq.current) setError(errorText(err));
      return [];
    }
  }, []);

  const openSession = useCallback(async (id: string) => {
    // Remember the composer content of the session we are leaving.
    if (selectedRef.current) {
      drafts.current.set(selectedRef.current, inputRef.current);
      attachmentDrafts.current.set(selectedRef.current, attachmentsRef.current);
    }
    try {
      const detail = await fetchSession(id);
      setSelected(id);
      setMessages(detail.messages.messages);
      setNextBefore(detail.messages.next_before);
      setModel(detail.session.model_id);
      setInput(drafts.current.get(id) ?? "");
      setAttachments(attachmentDrafts.current.get(id) ?? []);
      setPendingUser(null);
      setError(null);
      skipScroll.current = false;
      stick.current = true;
      setAtBottom(true);
    } catch (err) {
      setError(errorText(err));
    }
  }, []);

  // Initial load: list sessions and open the most recent one.
  useEffect(() => {
    if (booted.current) return;
    booted.current = true;
    void (async () => {
      const list = await refreshSessions();
      if (list.length > 0) await openSession(list[0].id);
    })();
  }, [refreshSessions, openSession]);

  // Debounced search: typing filters the list; pressing Enter skips the wait.
  useEffect(() => {
    if (firstSearch.current) {
      firstSearch.current = false;
      return;
    }
    const timer = window.setTimeout(() => void refreshSessions(query), SEARCH_DEBOUNCE_MS);
    return () => window.clearTimeout(timer);
  }, [query, refreshSessions]);

  // Auto-scroll only while the reader stays at the bottom.
  useEffect(() => {
    if (skipScroll.current) {
      skipScroll.current = false;
      return;
    }
    if (!stick.current) return;
    const list = listRef.current;
    if (list) list.scrollTop = list.scrollHeight;
  }, [messages, draft, pendingUser]);

  // Grow the composer with its content, up to a cap.
  useEffect(() => {
    const el = composerRef.current;
    if (!el) return;
    el.style.height = "auto";
    el.style.height = `${Math.min(200, el.scrollHeight)}px`;
  }, [input]);

  useEffect(() => {
    fetchWorkspaceDirs()
      .then((value) => setWorkspaceDirs(value.directories))
      .catch((err) => setError(errorText(err)));
  }, []);

  useEffect(() => {
    fetchAgents()
      .then(setAgents)
      .catch((err) => setError(errorText(err)));
  }, []);

  // Changing the workspace invalidates the cached @ file list.
  useEffect(() => {
    setWorkspaceFiles(null);
    workspaceLoaded.current = false;
  }, [workspace]);

  useEffect(
    () => () => {
      if (copiedTimer.current) window.clearTimeout(copiedTimer.current);
    },
    [],
  );

  // Close the workspace `+` menu on outside click or Escape.
  useEffect(() => {
    if (!workspaceMenu) return;
    const onMouseDown = (event: MouseEvent) => {
      if (!workspaceAddRef.current?.contains(event.target as Node)) {
        setWorkspaceMenu(false);
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setWorkspaceMenu(false);
    };
    document.addEventListener("mousedown", onMouseDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onMouseDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [workspaceMenu]);

  // -------------------------------------------------------------- actions

  async function changeWorkspace(next: string) {
    if (!selected) {
      setDraftWorkspace(next);
      return;
    }
    try {
      const updated = await updateSession(selected, { workspace: next });
      setSessions((prev) =>
        prev.map((session) => (session.id === updated.id ? updated : session)),
      );
    } catch (err) {
      setError(errorText(err));
    }
  }

  /** Bind the open session (or the next one) to an agent profile. */
  async function changeAgent(next: string) {
    if (!selected) {
      setDraftAgent(next);
      return;
    }
    try {
      const updated = await updateSession(selected, { agent_id: next });
      setSessions((prev) =>
        prev.map((session) => (session.id === updated.id ? updated : session)),
      );
    } catch (err) {
      setError(errorText(err));
    }
  }

  async function newWorkspaceDir() {
    setWorkspaceMenu(false);
    if (workspace.startsWith("/")) return;
    const name = window.prompt("新子目录名（相对当前工作区）");
    if (!name?.trim()) return;
    const path = workspace ? `${workspace}/${name.trim()}` : name.trim();
    try {
      const created = await createWorkspaceDir(path);
      const dirs = await fetchWorkspaceDirs();
      setWorkspaceDirs(dirs.directories);
      await changeWorkspace(created.created);
    } catch (err) {
      setError(errorText(err));
    }
  }

  /** Pick a local folder (native dialog in Tauri), authorize it and select it. */
  async function pickWorkspaceDir() {
    setWorkspaceMenu(false);
    if (streaming || pickingWorkspace) return;
    setPickingWorkspace(true);
    setError(null);
    try {
      let picked: string | null = null;
      if ("__TAURI_INTERNALS__" in window) {
        picked = await invoke<string | null>("pick_directory");
      } else {
        // Plain browser dev session without the Tauri shell.
        picked = window.prompt("输入本机工作目录的绝对路径");
      }
      if (!picked?.trim()) return;
      const added = await addWorkspaceRoot(picked.trim());
      setWorkspaceDirs(added.directories);
      await changeWorkspace(added.root);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setPickingWorkspace(false);
    }
  }

  async function loadWorkspaceFiles() {
    setMentionLoading(true);
    try {
      const listing = await fetchWorkspaceFiles(undefined, workspace);
      setWorkspaceFiles(listing.files);
    } catch (err) {
      setError(errorText(err));
      workspaceLoaded.current = false;
    } finally {
      setMentionLoading(false);
    }
  }

  /** Open/refresh the `@` picker from the caret position (`@file` or `@workspace`). */
  function detectMention(value: string, caret: number) {
    const before = value.slice(0, caret);
    const at = before.lastIndexOf("@");
    // Only at a word boundary, and never across a line break.
    if (at < 0 || (at > 0 && !/\s/.test(before[at - 1]))) {
      setMention(null);
      return;
    }
    const query = before.slice(at + 1);
    if (query.includes("\n")) {
      setMention(null);
      return;
    }
    // `@workspace` (optionally `@workspace <关键词>`) opens the working-directory picker.
    const workspaceCmd = /^workspace(?:\s+(.*))?$/i.exec(query);
    if (workspaceCmd) {
      setMention({
        kind: "workspace",
        start: at,
        end: caret,
        query: workspaceCmd[1] ?? "",
        index: 0,
      });
      return;
    }
    setMention({ kind: "file", start: at, end: caret, query, index: 0 });
    if (!workspaceLoaded.current) {
      workspaceLoaded.current = true;
      void loadWorkspaceFiles();
    }
  }

  /** Strip the `@workspace …` token from the composer without sending it. */
  function stripMentionToken(token: { start: number; end: number } | null) {
    if (!token) return;
    setInput(input.slice(0, token.start) + input.slice(token.end));
  }

  /** Authorize a local directory (idempotent) and bind it to the session/draft. */
  async function applyExternalWorkspace(path: string) {
    const added = await addWorkspaceRoot(path);
    setWorkspaceDirs(added.directories);
    await changeWorkspace(added.root);
  }

  /** Select an item from the `@workspace` popup (preset dir, typed path or browse). */
  function pickWorkspaceMentionItem(item: WorkspaceMentionItem) {
    const token = mention;
    setMention(null);
    if (item.kind === "browse") {
      stripMentionToken(token);
      void browseAndSelectWorkspace();
      return;
    }
    if (isAbsoluteFsPath(item.value)) {
      stripMentionToken(token);
      void (async () => {
        try {
          await applyExternalWorkspace(item.value);
        } catch (err) {
          setError(errorText(err));
        }
      })();
    } else {
      stripMentionToken(token);
      void changeWorkspace(item.value);
    }
    const caret = token?.start ?? 0;
    window.requestAnimationFrame(() => {
      const el = composerRef.current;
      if (el) {
        el.focus();
        el.setSelectionRange(caret, caret);
      }
    });
  }

  /** Open the native directory dialog from the `@workspace` popup. */
  async function browseAndSelectWorkspace() {
    if (streaming || pickingWorkspace) return;
    setPickingWorkspace(true);
    setError(null);
    try {
      let picked: string | null = null;
      if ("__TAURI_INTERNALS__" in window) {
        picked = await invoke<string | null>("pick_directory");
      } else {
        picked = window.prompt("输入本机工作目录的绝对路径");
      }
      if (!picked?.trim()) return;
      await applyExternalWorkspace(picked.trim());
    } catch (err) {
      setError(errorText(err));
    } finally {
      setPickingWorkspace(false);
    }
  }

  /** Turn `@` / `@work` into `@workspace ` and switch the popup to directory mode. */
  function chooseWorkspaceCommand() {
    const token = mention;
    if (!token) return;
    const command = "@workspace ";
    const next = input.slice(0, token.start) + command + input.slice(token.end);
    const caret = token.start + command.length;
    setInput(next);
    setMention({ kind: "workspace", start: token.start, end: caret, query: "", index: 0 });
    window.requestAnimationFrame(() => {
      const el = composerRef.current;
      if (el) {
        el.focus();
        el.setSelectionRange(caret, caret);
      }
    });
  }

  /** Confirm the highlighted row in whichever mode the `@` popup is in. */
  function activateMention(index: number) {
    if (!mention) return;
    if (mention.kind === "workspace") {
      const target = workspaceItems[index] ?? workspaceItems[0];
      if (target) pickWorkspaceMentionItem(target);
      return;
    }
    if (workspaceCommandVisible && index === 0) {
      chooseWorkspaceCommand();
      return;
    }
    const fileIndex = index - (workspaceCommandVisible ? 1 : 0);
    const target = mentionMatches[fileIndex] ?? mentionMatches[0];
    if (target) void pickFile(target);
  }

  /** Lock a picked file to the composer and drop its `@query` text. */
  function pickFile(file: WorkspaceFile) {
    const token = mention;
    if (!token) return;
    setAttachments((prev) =>
      prev.some((item) => item.path === file.path) ? prev : [...prev, file],
    );
    setInput(input.slice(0, token.start) + input.slice(token.end));
    setMention(null);
    const caret = token.start;
    window.requestAnimationFrame(() => {
      const el = composerRef.current;
      if (el) {
        el.focus();
        el.setSelectionRange(caret, caret);
      }
    });
  }

  /** Expand locked files into the text the model receives. */
  async function composeMessage(text: string, files: WorkspaceFile[]): Promise<string> {
    if (files.length === 0) return text;
    const blocks = await Promise.all(
      files.map(async (file) => {
        const loaded = await fetchWorkspaceFile(file.path, workspace);
        return formatFileBlock(file.path, loaded.content);
      }),
    );
    const blockPart = blocks.join("\n");
    const trimmed = text.trim();
    if (!blockPart) return trimmed;
    return trimmed ? `${blockPart}\n${trimmed}` : blockPart;
  }

  function onListScroll() {
    const list = listRef.current;
    if (!list) return;
    const near = list.scrollHeight - list.scrollTop - list.clientHeight < 80;
    stick.current = near;
    setAtBottom(near);
  }

  function scrollToBottom() {
    const list = listRef.current;
    if (list) list.scrollTo({ top: list.scrollHeight, behavior: "smooth" });
    stick.current = true;
    setAtBottom(true);
  }

  async function newSession() {
    if (streaming) return;
    if (selected) {
      drafts.current.set(selected, input);
      attachmentDrafts.current.set(selected, attachments);
    }
    try {
      // New sessions always start on router-assigned `auto`.
      draftModelPicked.current = false;
      const session = await createSession(AUTO_MODEL, undefined, workspace, agentId);
      setModel(AUTO_MODEL);
      setSessions((prev) => [session, ...prev]);
      setSelected(session.id);
      setMessages([]);
      setNextBefore(null);
      setInput("");
      setAttachments([]);
      setPendingUser(null);
      setError(null);
      stick.current = true;
      setAtBottom(true);
    } catch (err) {
      setError(errorText(err));
    }
  }

  async function loadMoreSessions() {
    if (!nextCursor) return;
    const seq = ++searchSeq.current;
    try {
      const page = await fetchSessions(
        SESSION_PAGE,
        nextCursor,
        queryRef.current.trim() || undefined,
      );
      if (seq !== searchSeq.current) return;
      setSessions((prev) => [...prev, ...page.sessions]);
      setNextCursor(page.next_cursor);
    } catch (err) {
      setError(errorText(err));
    }
  }

  async function loadOlder() {
    if (!selected || nextBefore == null || streaming) return;
    const list = listRef.current;
    const heightBefore = list?.scrollHeight ?? 0;
    try {
      const detail = await fetchSession(selected, nextBefore);
      const older = detail.messages.messages;
      if (older.length > 0) {
        skipScroll.current = true;
        setMessages((prev) => [...older, ...prev]);
        window.requestAnimationFrame(() => {
          if (list) list.scrollTop += list.scrollHeight - heightBefore;
        });
      }
      setNextBefore(detail.messages.next_before);
    } catch (err) {
      setError(errorText(err));
    }
  }

  async function changeModel(next: string) {
    draftModelPicked.current = true;
    setModel(next);
    if (!selected) return;
    try {
      const updated = await updateSession(selected, { model_id: next });
      setSessions((prev) => prev.map((s) => (s.id === updated.id ? updated : s)));
    } catch (err) {
      setError(errorText(err));
    }
  }

  async function send() {
    const text = input.trim();
    const files = attachments;
    if ((!text && files.length === 0) || streaming || !model) return;

    let outgoing: string;
    try {
      outgoing = await composeMessage(text, files);
    } catch (err) {
      setError(errorText(err));
      return;
    }
    await executeTurn(outgoing, text || files[0]?.path);
  }

  /** Resends a stored raw user payload (already expanded with file blocks). */
  async function retryTurn(rawContent: string) {
    if (streaming || !model || !selected) return;
    await executeTurn(rawContent);
  }

  async function executeTurn(outgoing: string, titleHint?: string) {
    if (streaming || !model || !outgoing.trim()) return;

    let sessionId = selected;
    if (!sessionId) {
      try {
        const session = await createSession(
          model,
          titleHint?.slice(0, 40) || outgoing.slice(0, 40),
          workspace,
          agentId,
        );
        setSessions((prev) => [session, ...prev]);
        setSelected(session.id);
        sessionId = session.id;
      } catch (err) {
        setError(errorText(err));
        return;
      }
    }
    if (!sessionId) return;

    setInput("");
    drafts.current.delete(sessionId);
    attachmentDrafts.current.delete(sessionId);
    setAttachments([]);
    setMention(null);
    setOpenFileView(null);
    setPendingUser(outgoing);
    setDraft("");
    setPlacement(null);
    setToolFeed([]);
    setError(null);
    setStreaming(true);
    stick.current = true;
    setAtBottom(true);

    const controller = new AbortController();
    abortRef.current = controller;
    activeSessionRef.current = sessionId;
    const maxKnownId = messages.reduce((max, m) => Math.max(max, m.id), 0);
    let turnError: string | null = null;
    let settled = false;
    try {
      // Only the new message: the router replays the stored history.
      await streamSessionMessage(
        sessionId,
        outgoing,
        (event) => {
          switch (event.type) {
            case "started":
              setPlacement({
                device: workers.find((w) => w.device_id === event.device_id)?.name ??
                  event.device_id,
                model: models.find((m) => m.id === event.model_id)?.display_name ??
                  event.model_id,
              });
              break;
            case "token":
              setDraft((prev) => prev + event.text);
              break;
            case "tool_call":
              setToolFeed((prev) => [
                ...prev,
                { name: event.name, arguments: event.arguments },
              ]);
              break;
            case "tool_result":
              setToolFeed((prev) => {
                const next = [...prev];
                const index = next.findIndex(
                  (tool) => tool.name === event.name && tool.ok === undefined,
                );
                const entry: ToolTraceItem = {
                  name: event.name,
                  arguments: index >= 0 ? next[index].arguments : undefined,
                  ok: event.ok,
                  output: event.output,
                };
                if (index >= 0) next[index] = entry;
                else next.push(entry);
                return next;
              });
              break;
            case "retrying":
              setToolFeed((prev) => [
                ...prev,
                {
                  name: "自动重试",
                  arguments: {
                    retry: event.retry,
                    max_retries: event.max_retries,
                    delay_ms: event.delay_ms,
                  },
                  ok: true,
                  output: event.reason,
                },
              ]);
              break;
            case "escalating":
              setToolFeed((prev) => [
                ...prev,
                {
                  name: "模型升级",
                  arguments: {
                    from_model: event.from_model,
                    to_model: event.to_model,
                  },
                  ok: true,
                  output: event.reason,
                },
              ]);
              break;
            case "finished":
            case "saved":
              settled = true;
              break;
            case "error":
              settled = true;
              turnError = event.message;
              setError(event.message);
              break;
            default:
              break;
          }
        },
        controller.signal,
        model,
      );
    } catch (err) {
      if (!controller.signal.aborted) {
        turnError = errorText(err);
        setError(turnError);
      }
    } finally {
      setDraft("");
      setPlacement(null);
      // Reload persisted messages (including the tool trace). When the SSE
      // stream dropped before finishing, the router keeps running the turn in
      // the background: poll until the assistant row is persisted so the final
      // answer replaces the partial overlay without manual refresh.
      const applyDetail = async (): Promise<StoredMessage[] | null> => {
        try {
          const detail = await fetchSession(sessionId);
          if (selectedRef.current === sessionId) {
            setMessages(detail.messages.messages);
            setNextBefore(detail.messages.next_before);
            setModel(detail.session.model_id);
          }
          return detail.messages.messages;
        } catch {
          return null;
        }
      };

      await refreshSessions();
      if (controller.signal.aborted) {
        await new Promise<void>((resolve) => setTimeout(() => resolve(), 300));
      }
      const persistedBeforeStream = await applyDetail();
      const hasNewAssistant = (list: StoredMessage[] | null) =>
        !!list?.some((m) => m.role === "assistant" && m.id > maxKnownId);

      if (!settled && !hasNewAssistant(persistedBeforeStream)) {
        const maxAttempts = controller.signal.aborted ? 20 : 90;
        const intervalMs = controller.signal.aborted ? 500 : 2000;
        for (let attempt = 0; attempt < maxAttempts; attempt += 1) {
          if (selectedRef.current !== sessionId) break;
          await new Promise<void>((resolve) =>
            window.setTimeout(resolve, intervalMs),
          );
          const list = await applyDetail();
          if (hasNewAssistant(list)) break;
        }
        await refreshSessions();
      }

      setStreaming(false);
      abortRef.current = null;
      activeSessionRef.current = null;
      setPendingUser(null);
      setDraft("");
      setPlacement(null);
      setToolFeed([]);
      setError(turnError);
    }
  }

  async function copyTranscript() {
    if (messages.length === 0) return;
    try {
      await copyText(formatTranscript(selectedTitle, messages, modelDisplayName));
      setCopiedAll(true);
      window.setTimeout(() => setCopiedAll(false), 1400);
    } catch (err) {
      setError(errorText(err));
    }
  }

  function stop() {
    const sessionId = activeSessionRef.current ?? selected;
    if (sessionId) {
      void stopSessionMessage(sessionId).catch(() => undefined);
    }
    abortRef.current?.abort();
  }

  function startRename(session: SessionSummary) {
    setRenaming(session.id);
    setRenameText(session.title);
  }

  async function commitRename() {
    if (!renaming) return;
    const title = renameText.trim();
    const id = renaming;
    setRenaming(null);
    if (!title) return;
    try {
      const updated = await updateSession(id, { title });
      setSessions((prev) => prev.map((s) => (s.id === updated.id ? updated : s)));
    } catch (err) {
      setError(errorText(err));
    }
  }

  async function removeSession(id: string) {
    if (streaming) return;
    if (!window.confirm("删除这个会话及其全部消息？")) return;
    try {
      await deleteSession(id);
      drafts.current.delete(id);
      attachmentDrafts.current.delete(id);
      const next = sessions.filter((session) => session.id !== id);
      setSessions(next);
      if (selected === id) {
        if (next.length > 0) {
          await openSession(next[0].id);
        } else {
          draftModelPicked.current = false;
          setSelected(null);
          setMessages([]);
          setNextBefore(null);
        }
      }
    } catch (err) {
      setError(errorText(err));
    }
  }

  async function copyMessage(id: number, text: string) {
    try {
      await copyText(text);
      setCopied(id);
      if (copiedTimer.current) window.clearTimeout(copiedTimer.current);
      copiedTimer.current = window.setTimeout(() => setCopied(null), 1200);
    } catch (err) {
      setError(errorText(err));
    }
  }

  // -------------------------------------------------------------- render

  const composerDisabled = streaming || !model;

  return (
    <div className={`chat-layout ${railOpen ? "" : "rail-collapsed"}`}>
      {railOpen && (
        <aside className="session-rail">
          <div className="rail-head">
            <div className="rail-title">
              会话记录
              <span className="rail-count">{sessions.length}</span>
            </div>
            <button
              type="button"
              className="icon-btn"
              title="收起会话栏"
              onClick={() => setRailOpen(false)}
            >
              <Icon name="panel" size={14} />
            </button>
          </div>

          <button
            className="ghost rail-new"
            onClick={() => void newSession()}
            disabled={!model || streaming}
          >
            <Icon name="plus" size={15} />
            新对话
          </button>

          {(sessions.length > 0 || query) && (
            <div className="search-field">
              <Icon name="search" size={14} />
              <input
                className="filter session-search"
                value={query}
                placeholder="搜索会话标题…"
                onChange={(event) => setQuery(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key === "Enter") void refreshSessions(query);
                }}
              />
              {query && (
                <button className="icon-btn search-clear" onClick={() => setQuery("")} title="清除">
                  <Icon name="x" size={12} />
                </button>
              )}
            </div>
          )}

          <div className="session-items">
            {sessions.length === 0 && (
              <p className="muted session-empty">{query ? "没有匹配的会话" : "还没有会话"}</p>
            )}
            {groupSessions(sessions).map(([label, items]) => (
              <div className="session-group" key={label}>
                <div className="session-group-label">{label}</div>
                {items.map((session) => (
                  <div
                    key={session.id}
                    className={`session-item ${session.id === selected ? "on" : ""}`}
                    title={`${session.title} · ${formatTime(session.updated_at)}`}
                    onClick={() => {
                      if (!streaming && session.id !== selected) void openSession(session.id);
                    }}
                  >
                    {renaming === session.id ? (
                      <input
                        className="session-rename"
                        value={renameText}
                        autoFocus
                        onClick={(event) => event.stopPropagation()}
                        onChange={(event) => setRenameText(event.target.value)}
                        onBlur={() => void commitRename()}
                        onKeyDown={(event) => {
                          if (event.key === "Enter") event.currentTarget.blur();
                          if (event.key === "Escape") setRenaming(null);
                        }}
                      />
                    ) : (
                      <>
                        <span className="session-title">{session.title}</span>
                        <span className="session-time">{formatTime(session.updated_at)}</span>
                        <span className="session-item-actions">
                          <button
                            className="icon-btn"
                            title="改名"
                            onClick={(event) => {
                              event.stopPropagation();
                              startRename(session);
                            }}
                          >
                            <Icon name="edit" size={13} />
                          </button>
                          <button
                            className="icon-btn danger"
                            title="删除"
                            onClick={(event) => {
                              event.stopPropagation();
                              void removeSession(session.id);
                            }}
                          >
                            <Icon name="trash" size={13} />
                          </button>
                        </span>
                      </>
                    )}
                  </div>
                ))}
              </div>
            ))}
            {nextCursor && (
              <button className="ghost small load-more" onClick={() => void loadMoreSessions()}>
                加载更多会话
              </button>
            )}
          </div>
        </aside>
      )}

      <section className="chat-pane">
        <header className="chat-head">
          <div className="chat-head-left">
            {!railOpen && (
              <button
                type="button"
                className="icon-btn"
                title="展开会话栏"
                onClick={() => setRailOpen(true)}
              >
                <Icon name="panel" size={15} />
              </button>
            )}
            <span className="chat-head-icon">
              <Icon name="chat" size={15} />
            </span>
            <div className="chat-head-text">
              <strong title={selectedTitle}>{selectedTitle}</strong>
              <span className="muted tiny">
                {streaming
                  ? `正在生成回复 · ${elapsedSec}s`
                  : selectedSession
                    ? `${selectedSession.message_count} 条消息 · ${formatTime(selectedSession.updated_at)}`
                    : "请求经 PC 路由到手机推理，历史保存在本机"}
              </span>
            </div>
          </div>
          <div className="chat-head-actions">
            <button
              type="button"
              className="ghost small"
              disabled={messages.length === 0}
              onClick={() => void copyTranscript()}
              title="复制 Markdown 格式的完整对话"
            >
              <Icon name={copiedAll ? "check" : "copy"} size={13} />
              {copiedAll ? "已复制全文" : "复制全文"}
            </button>
            <button
              type="button"
              className="ghost small"
              onClick={() => void newSession()}
              disabled={!model || streaming}
              title="新建对话"
            >
              <Icon name="plus" size={13} />
              新对话
            </button>
          </div>
        </header>

        <div className="chat-list-wrap">
          <div className="chat-list" ref={listRef} onScroll={onListScroll}>
            <div className="chat-list-inner">
              {nextBefore != null && (
                <button
                  className="ghost small load-older"
                  onClick={() => void loadOlder()}
                  disabled={streaming}
                >
                  加载更早的消息
                </button>
              )}

              {messages.length === 0 && !pendingUser && !draft && !streaming && (
                <div className="chat-empty">
                  <span className="chat-empty-icon">
                    <Icon name="sparkles" size={22} />
                  </span>
                  <h2>开始一段对话</h2>
                  <p className="muted">
                    默认由路由自动分配模型；输入 <code>@</code> 引用文件、<code>@workspace</code> 切换工作目录，请求会经 PC 路由到在线设备执行。
                  </p>
                  {availability.length > 0 && (
                    <div className="chat-starter-row">
                      {["用一句话介绍你自己", "帮我分析当前项目结构", "检查工作区里的 README"].map(
                        (prompt) => (
                          <button
                            type="button"
                            key={prompt}
                            className="ghost small chat-starter"
                            onClick={() => {
                              setInput(prompt);
                              window.requestAnimationFrame(() => composerRef.current?.focus());
                            }}
                          >
                            {prompt}
                          </button>
                        ),
                      )}
                    </div>
                  )}
                </div>
              )}

              {messages.map((message) => {
                if (message.role === "user") {
                  const turn = parseUserContent(message.content);
                  return (
                    <div key={message.id} className={`msg user ${message.status}`}>
                      <div className="msg-body">
                        <UserTurnBody
                          turn={turn}
                          turnKey={`m${message.id}`}
                          openFile={openFileView}
                          onToggleFile={(key) =>
                            setOpenFileView((current) => (current === key ? null : key))
                          }
                        />
                      </div>
                      <div className="msg-tools">
                        <span className="msg-time muted tiny">{formatTime(message.created_at)}</span>
                        <button
                          type="button"
                          className="link msg-copy"
                          onClick={() => void copyMessage(message.id, turn.text || message.content)}
                        >
                          {copied === message.id ? "已复制" : "复制"}
                        </button>
                      </div>
                    </div>
                  );
                }

                const failed = message.status === "error" || !message.content;
                const partial = message.status === "partial";
                const info = errorInfo(message.error || "", partial);
                const retryRaw = retryPrompts.get(message.id);
                const modelObj = models.find((m) => m.id === message.model_id);
                const traceItems = parseToolTrace(message.tool_trace);

                return (
                  <div key={message.id} className={`msg assistant ${message.status}`}>
                    {modelObj ? (
                      <ModelLogo model={modelObj} size={30} />
                    ) : (
                      <span className="msg-avatar"><Icon name="sparkles" size={15} /></span>
                    )}
                    <div className="msg-main">
                      <div className="msg-head">
                        <strong>{modelDisplayName(message.model_id)}</strong>
                        <span className="muted tiny">{formatTime(message.created_at)}</span>
                        {(message.prompt_tokens != null || message.completion_tokens != null) && (
                          <span className="msg-tokens mono tiny muted">
                            {message.prompt_tokens ?? "–"} 入 / {message.completion_tokens ?? "–"} 出
                          </span>
                        )}
                        {message.status !== "complete" && (
                          <span className={`badge ${failed ? "danger" : "accent"}`}>
                            {failed ? "失败" : "部分回复"}
                          </span>
                        )}
                      </div>

                      {traceItems.length > 0 && (
                        <AgentTrace
                          items={traceItems}
                          defaultOpen={message.status !== "complete"}
                        />
                      )}

                      {failed && (message.error || message.status !== "complete") ? (
                        <div className={`msg-card msg-error-card ${failed ? "error" : "partial"}`}>
                          <div className="msg-error-title">
                            <Icon name="alert" size={15} />
                            <strong>{info.title}</strong>
                          </div>
                          <p className="msg-error-hint">{info.hint}</p>
                          {message.error && <code className="msg-error-raw">{message.error}</code>}
                          <div className="msg-error-actions">
                            {retryRaw && (
                              <button
                                type="button"
                                className="small"
                                disabled={streaming || !model}
                                onClick={() => void retryTurn(retryRaw)}
                              >
                                <Icon name="refresh" size={13} />
                                重试此轮
                              </button>
                            )}
                            {message.content && (
                              <button
                                type="button"
                                className="ghost small"
                                onClick={() => void copyMessage(message.id, message.content)}
                              >
                                <Icon name="copy" size={12} />
                                复制已生成内容
                              </button>
                            )}
                          </div>
                          {message.content && (
                            <div className="msg-partial-body">
                              <Markdown text={message.content} />
                            </div>
                          )}
                        </div>
                      ) : (
                        <div className="msg-card">
                          <Markdown text={message.content} />
                        </div>
                      )}

                      <div className="msg-tools">
                        <button
                          type="button"
                          className="ghost small msg-tool-btn"
                          onClick={() =>
                            void copyMessage(message.id, message.content || message.error || "")
                          }
                        >
                          <Icon name={copied === message.id ? "check" : "copy"} size={12} />
                          {copied === message.id ? "已复制" : "复制"}
                        </button>
                        {retryRaw && !failed && (
                          <button
                            type="button"
                            className="ghost small msg-tool-btn"
                            disabled={streaming || !model}
                            onClick={() => void retryTurn(retryRaw)}
                            title="以上一次的提问和模型重新生成"
                          >
                            <Icon name="refresh" size={12} />
                            重试
                          </button>
                        )}
                      </div>
                    </div>
                  </div>
                );
              })}

              {pendingUser && (
                <div className="msg user pending">
                  <div className="msg-body">
                    <UserTurnBody
                      turn={parseUserContent(pendingUser)}
                      turnKey="pending"
                      openFile={openFileView}
                      onToggleFile={(key) =>
                        setOpenFileView((current) => (current === key ? null : key))
                      }
                    />
                  </div>
                </div>
              )}

              {streaming && (
                <div className="msg assistant streaming">
                  <span className="msg-avatar"><Icon name="sparkles" size={15} /></span>
                  <div className="msg-main">
                    <div className="msg-head">
                      <strong>
                        {placement
                          ? modelDisplayName(placement.model)
                          : model === AUTO_MODEL
                            ? "路由自动分配"
                            : currentModel?.display_name ?? "Bicycle"}
                      </strong>
                      <span className="msg-stream-status">
                        <span className="dot ok" />
                        {placement ? `推理中 · ${elapsedSec}s` : `正在路由分配 · ${elapsedSec}s`}
                      </span>
                    </div>
                    {toolFeed.length > 0 && (
                      <AgentTrace items={toolFeed} defaultOpen={true} />
                    )}
                    <div className="msg-card">
                      {draft ? (
                        <div className="stream-md">
                          <Markdown text={draft} />
                          <span className="caret" />
                        </div>
                      ) : (
                        <div className="typing-block">
                          <span className="typing-dots"><i /><i /><i /></span>
                          <span className="muted">
                            {waitingText(Boolean(placement), toolFeed)}
                          </span>
                        </div>
                      )}
                    </div>
                  </div>
                </div>
              )}
            </div>
          </div>
          {!atBottom && (
            <button className="scroll-bottom ghost small" onClick={scrollToBottom}>
              <Icon name="arrowDown" size={14} />
              回到底部
            </button>
          )}
        </div>

        {error && (
          <div className="banner error chat-banner">
            <Icon name="alert" size={14} />
            <span>{error}</span>
            <button
              type="button"
              className="icon-btn chat-banner-close"
              title="关闭提示"
              onClick={() => setError(null)}
            >
              <Icon name="x" size={12} />
            </button>
          </div>
        )}

        <div className="composer-card">
          {mention && mention.kind === "file" && (
            <div className="mention-pop">
              <div className="mention-head muted tiny">
                @ 引用文件 · @workspace 切换工作目录 · Enter 确认 · Esc 关闭
              </div>
              {workspaceCommandVisible && (
                <>
                  <button
                    type="button"
                    className={`mention-item ${mentionActive === 0 ? "on" : ""}`}
                    onMouseDown={(event) => {
                      event.preventDefault();
                      chooseWorkspaceCommand();
                    }}
                  >
                    <Icon name="folder" size={13} />
                    <span className="mention-path">@workspace</span>
                    <span className="mention-size muted tiny">选择 / 切换工作目录</span>
                  </button>
                  <div className="mention-head muted tiny">工作区文件</div>
                </>
              )}
              {mentionLoading ? (
                <div className="mention-empty muted">加载文件…</div>
              ) : mentionMatches.length === 0 ? (
                <div className="mention-empty muted">
                  {workspaceFiles && workspaceFiles.length === 0
                    ? "当前工作区没有可引用的文件，可通过右侧 + 添加目录"
                    : "没有匹配的文件"}
                </div>
              ) : (
                mentionMatches.map((file, index) => (
                  <button
                    type="button"
                    key={file.path}
                    className={`mention-item ${
                      index + (workspaceCommandVisible ? 1 : 0) === mentionActive
                        ? "on"
                        : ""
                    }`}
                    onMouseDown={(event) => {
                      event.preventDefault();
                      activateMention(index + (workspaceCommandVisible ? 1 : 0));
                    }}
                  >
                    <Icon name="file" size={13} />
                    <span className="mention-path">{file.path}</span>
                    <span className="mention-size muted tiny">{formatBytes(file.size)}</span>
                  </button>
                ))
              )}
            </div>
          )}

          {mention && mention.kind === "workspace" && (
            <div className="mention-pop">
              <div className="mention-head muted tiny">
                选择工作目录 · 可输入任意路径（如 /Users/… 或 ~/…）补全 · Enter 确认 · Esc 关闭
              </div>
              {pathBrowseQuery && pathBrowseLoading && workspaceItems.length <= 1 ? (
                <div className="mention-empty muted">查找目录…</div>
              ) : workspaceItems.length <= 1 ? (
                <div className="mention-empty muted">
                  {pathBrowseQuery
                    ? "没有匹配的子目录，可检查路径或点击下方浏览"
                    : mention.query.trim()
                      ? "没有匹配的已配置目录；输入 / 或 ~ 开头的路径可直接选择任意本机目录"
                      : "暂无已配置目录；输入路径或点击下方浏览本机目录"}
                </div>
              ) : null}
              {workspaceItems.map((item, index) => (
                <button
                  type="button"
                  key={item.key}
                  className={`mention-item ${index === mentionActive ? "on" : ""}`}
                  title={item.title}
                  onMouseDown={(event) => {
                    event.preventDefault();
                    activateMention(index);
                  }}
                >
                  <Icon name={item.kind === "browse" ? "plus" : "folder"} size={13} />
                  <span className="mention-path">{item.label}</span>
                  <span className="mention-size muted tiny">{item.hint}</span>
                </button>
              ))}
            </div>
          )}

          {attachments.length > 0 && (
            <div className="attachment-row">
              {attachments.map((file) => (
                <span className="attachment-chip" key={file.path} title={file.path}>
                  <Icon name="file" size={12} />
                  <span className="attachment-path">{file.path}</span>
                  <button
                    type="button"
                    className="attachment-remove"
                    title="移除文件"
                    onClick={() =>
                      setAttachments((prev) =>
                        prev.filter((item) => item.path !== file.path),
                      )
                    }
                  >
                    <Icon name="x" size={10} />
                  </button>
                </span>
              ))}
            </div>
          )}

          <textarea
            className="composer-input"
            ref={composerRef}
            value={input}
            placeholder={
              model
                ? "给 Bicycle 发送消息…（输入 @ 引用文件，@workspace 切换工作目录，Enter 发送）"
                : "请先选择可用模型…"
            }
            rows={1}
            onChange={(event) => {
              const value = event.target.value;
              setInput(value);
              detectMention(value, event.target.selectionStart ?? value.length);
            }}
            onKeyDown={(event) => {
              if (mention) {
                if (event.key === "ArrowDown" || event.key === "ArrowUp") {
                  event.preventDefault();
                  const step = event.key === "ArrowDown" ? 1 : -1;
                  setMention((current) =>
                    current
                      ? {
                          ...current,
                          index: Math.max(
                            0,
                            Math.min(current.index + step, activeMentionCount - 1),
                          ),
                        }
                      : current,
                  );
                  return;
                }
                if (event.key === "Escape") {
                  event.preventDefault();
                  setMention(null);
                  return;
                }
                if (
                  (event.key === "Enter" || event.key === "Tab") &&
                  !event.nativeEvent.isComposing
                ) {
                  event.preventDefault();
                  if (activeMentionCount > 0) activateMention(mentionActive);
                  else if (event.key === "Tab") setMention(null);
                  return;
                }
              }
              if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) {
                event.preventDefault();
                void send();
              }
            }}
            onBlur={() => setMention(null)}
            disabled={composerDisabled}
          />

          <div className="composer-foot">
            <div className="composer-left">
              <label className="composer-model" title="默认自动由路由端分配模型，也可手动指定模型名">
                <span className={`dot ${serving ? "ok" : "warn"}`} />
                <select
                  value={model}
                  onChange={(event) => void changeModel(event.target.value)}
                  disabled={streaming}
                  title="默认自动由路由端分配模型，也可手动指定模型名"
                >
                  <option value={AUTO_MODEL}>自动（路由分配）</option>
                  {modelOptions.map((m) => (
                    <option key={m.id} value={m.id}>
                      {m.name}
                    </option>
                  ))}
                  {model !== AUTO_MODEL && !modelOptions.some((m) => m.id === model) && (
                    <option value={model}>{currentModel?.display_name ?? model}</option>
                  )}
                </select>
              </label>

              <div className="workspace-pill" title="工作目录：@ 引用文件与 read_file 工具都限定在此目录内">
                <Icon name="folder" size={12} />
                <select
                  value={workspace}
                  title={workspace.startsWith("/") ? workspace : workspace || "默认工作区"}
                  onChange={(event) => void changeWorkspace(event.target.value)}
                  onFocus={() => {
                    void fetchWorkspaceDirs()
                      .then((value) => setWorkspaceDirs(value.directories))
                      .catch((err) => setError(errorText(err)));
                  }}
                  disabled={streaming}
                >
                  {workspaceGroups.map(([group, dirs]) => (
                    <optgroup key={group} label={group}>
                      {dirs.map((dir) => (
                        <option key={dir.value} value={dir.value}>
                          {dir.value.startsWith("/") ? shortPathLabel(dir.value) : dir.label}
                        </option>
                      ))}
                    </optgroup>
                  ))}
                  {workspace &&
                    !workspaceDirs.some((dir) => dir.value === workspace) && (
                      <option value={workspace}>{shortPathLabel(workspace)}</option>
                    )}
                </select>
                <div className="workspace-add" ref={workspaceAddRef}>
                  <button
                    type="button"
                    className={`icon-btn ${workspaceMenu ? "on" : ""}`}
                    title="添加工作目录"
                    onClick={() => setWorkspaceMenu((open) => !open)}
                    disabled={streaming || pickingWorkspace}
                  >
                    <Icon name="plus" size={12} />
                  </button>
                  {workspaceMenu && (
                    <div className="workspace-menu">
                      <button
                        type="button"
                        className="workspace-menu-item"
                        onClick={() => void pickWorkspaceDir()}
                        disabled={pickingWorkspace}
                      >
                        <Icon name="folder" size={13} />
                        <span>{pickingWorkspace ? "选择中…" : "选择本机工作目录…"}</span>
                      </button>
                      <button
                        type="button"
                        className="workspace-menu-item"
                        onClick={() => void newWorkspaceDir()}
                        disabled={workspace.startsWith("/")}
                        title={
                          workspace.startsWith("/")
                            ? "外部目录的子目录请在文件系统中管理"
                            : "在当前工作区下新建子目录"
                        }
                      >
                        <Icon name="plus" size={13} />
                        <span>新建子目录</span>
                      </button>
                    </div>
                  )}
                </div>
              </div>

              <div
                className="workspace-pill agent-pill"
                title="Agent 档案：系统提示词、模型偏好与可用工具"
              >
                <Icon name="sparkles" size={12} />
                <select
                  value={agentId}
                  onChange={(event) => void changeAgent(event.target.value)}
                  disabled={streaming}
                >
                  <option value="">默认助手</option>
                  {agents.map((profile) => (
                    <option key={profile.id} value={profile.id}>
                      {profile.name}
                    </option>
                  ))}
                  {agentId && !agents.some((profile) => profile.id === agentId) && (
                    <option value={agentId}>{agentId}（已删除）</option>
                  )}
                </select>
              </div>
            </div>

            {streaming ? (
              <button type="button" className="danger small" onClick={stop}>
                <Icon name="stop" size={13} />
                停止
              </button>
            ) : (
              <button
                type="button"
                className="small composer-send"
                onClick={() => void send()}
                disabled={(!input.trim() && attachments.length === 0) || !model || !serving}
                title={!serving && model ? "当前模型未在任何在线设备上就绪" : "发送消息 (Enter)"}
              >
                <Icon name="send" size={13} />
                发送
              </button>
            )}
          </div>

          {model && !serving && !streaming && (
            <p className="composer-hint muted tiny">
              <Icon name="alert" size={11} />
              {onlineWorkers.length === 0
                ? "没有在线设备：请先在「设备」页启动并连接手机。"
                : "当前模型不在任何在线设备上：请先在「设备」页加载或同步它。"}
            </p>
          )}
        </div>
      </section>
    </div>
  );
}
