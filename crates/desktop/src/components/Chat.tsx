import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

import {
  addWorkspaceRoot,
  createSession,
  createWorkspaceDir,
  deleteSession,
  fetchSession,
  fetchSessions,
  fetchWorkspaceDirs,
  fetchWorkspaceFile,
  fetchWorkspaceFiles,
  streamSessionMessage,
  updateSession,
} from "../api";
import type {
  GenerationSettings,
  ModelView,
  SessionSummary,
  StoredMessage,
  WorkerView,
  WorkspaceDir,
  WorkspaceFile,
} from "../types";
import { GenerationPanel } from "./chat/GenerationPanel";
import { Markdown } from "./chat/Markdown";
import { Icon } from "./Icon";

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
  const [model, setModel] = useState(models[0]?.id ?? "");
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
  /** Per-turn sampling overrides; empty fields use the device-reported defaults. */
  const [generation, setGeneration] = useState<GenerationSettings>({});
  const [showGeneration, setShowGeneration] = useState(false);
  /** Open `@` picker: token span in the input, filter text and highlighted row. */
  const [mention, setMention] = useState<{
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
  const [draftWorkspace, setDraftWorkspace] = useState("");
  const [workspaceMenu, setWorkspaceMenu] = useState(false);
  const [pickingWorkspace, setPickingWorkspace] = useState(false);

  const workspaceAddRef = useRef<HTMLDivElement>(null);

  const abortRef = useRef<AbortController | null>(null);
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

  /** Default sampling reported by the device most likely to serve this turn. */
  const targetSamplingDefaults = useMemo(() => {
    const withDefaults = onlineWorkers.filter((w) => w.default_sampling !== null);
    const capable = withDefaults.filter(
      (w) => !model || w.active_model === model || w.installed_models.includes(model)
    );
    const pool = capable.length > 0 ? capable : withDefaults;
    const preferred =
      pool.find((w) => placement && w.device_id === placement.device) ??
      pool.find((w) => model && w.active_model === model) ??
      pool[0];
    return preferred?.default_sampling ?? undefined;
  }, [onlineWorkers, model, placement]);

  /** Workspace directory of the open session (or of the draft). */
  const workspace =
    sessions.find((session) => session.id === selected)?.workspace ?? draftWorkspace;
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
    return [...map.values()].sort(
      (a, b) =>
        Number(b.loadedOn.length > 0) - Number(a.loadedOn.length > 0) ||
        a.name.localeCompare(b.name, "zh-CN"),
    );
  }, [onlineWorkers, models]);

  const loadedOptions = availability.filter((m) => m.loadedOn.length > 0);
  const loadableOptions = availability.filter((m) => m.loadedOn.length === 0);
  // In the PC repository but on no phone: selectable, but a send cannot be
  // served until it is synced.
  const notSynced = useMemo(
    () => models.filter((m) => m.downloaded && !availability.some((a) => a.id === m.id)),
    [models, availability],
  );
  const currentModel = models.find((m) => m.id === model) ?? null;
  const modelKnown =
    availability.some((m) => m.id === model) || notSynced.some((m) => m.id === model);
  /** The selected model is loaded or installed on an online device. */
  const serving = availability.some((m) => m.id === model);

  const mentionMatches = useMemo(() => {
    if (!mention || !workspaceFiles) return [];
    const needle = mention.query.trim().toLowerCase();
    return workspaceFiles
      .filter((file) => !needle || file.path.toLowerCase().includes(needle))
      .slice(0, 8);
  }, [mention, workspaceFiles]);
  const mentionActive = Math.min(
    mention?.index ?? 0,
    Math.max(mentionMatches.length - 1, 0),
  );

  // Default to a model some device can actually run; an open session keeps
  // its own model even when nothing serves it yet.
  useEffect(() => {
    if (selected || modelKnown) return;
    // Prefer a loaded model, then whatever a phone reports as its default,
    // then any installed model, then anything in the repository.
    const preferred = onlineWorkers
      .map((worker) => worker.default_model)
      .find(
        (id): id is string => Boolean(id) && availability.some((option) => option.id === id),
      );
    const next =
      availability.find((option) => option.loadedOn.length > 0)?.id ??
      preferred ??
      availability[0]?.id ??
      models[0]?.id ??
      "";
    if (next && next !== model) setModel(next);
  }, [selected, modelKnown, availability, models, model, onlineWorkers]);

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

  /** Open/refresh the `@` picker from the caret position. */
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
    setMention({ start: at, end: caret, query, index: 0 });
    if (!workspaceLoaded.current) {
      workspaceLoaded.current = true;
      void loadWorkspaceFiles();
    }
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
        return `【文件：${file.path}】\n\`\`\`\n${loaded.content}\n\`\`\`\n`;
      }),
    );
    return blocks.join("\n") + (text.trim() ? `\n${text}` : "");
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
    if (!model || streaming) return;
    if (selected) {
      drafts.current.set(selected, input);
      attachmentDrafts.current.set(selected, attachments);
    }
    try {
      const session = await createSession(model, undefined, workspace);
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

    let sessionId = selected;
    if (!sessionId) {
      try {
        const session = await createSession(model, text || files[0]?.path, workspace);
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
    setPendingUser([text, ...files.map((file) => `@${file.path}`)]
      .filter(Boolean)
      .join("\n"));
    setDraft("");
    setPlacement(null);
    setError(null);
    setStreaming(true);

    const controller = new AbortController();
    abortRef.current = controller;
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
            case "error":
              setError(event.message);
              break;
            default:
              // Usage and persistence ids are not shown in the simplified
              // chat view.
              break;
          }
        },
        controller.signal,
        model,
        generation,
      );
    } catch (err) {
      if (!controller.signal.aborted) setError(errorText(err));
    } finally {
      setStreaming(false);
      abortRef.current = null;
      setPendingUser(null);
      setDraft("");
      setPlacement(null);
      if (controller.signal.aborted) {
        // Give the router a moment to persist the partial reply.
        await new Promise<void>((resolve) => setTimeout(() => resolve(), 300));
      }
      await refreshSessions();
      await openSession(sessionId);
    }
  }

  function stop() {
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

  return (
    <div className="chat-layout">
      <aside className="session-rail">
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
              placeholder="搜索会话"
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
                  title={formatTime(session.updated_at)}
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

      <section className="chat-pane">
        <div className="chat-list-wrap">
          <div className="chat-list" ref={listRef} onScroll={onListScroll}>
            {nextBefore != null && (
              <button
                className="ghost small load-older"
                onClick={() => void loadOlder()}
                disabled={streaming}
              >
                加载更早的消息
              </button>
            )}
            {messages.length === 0 && !pendingUser && !draft && (
              <div className="chat-empty">
                <span className="chat-empty-icon">
                  <Icon name="sparkles" size={22} />
                </span>
                <h2>开始一段对话</h2>
                <p className="muted">请求会经 PC 路由到手机，历史保存在 PC 端。</p>
              </div>
            )}

            {messages.map((message) => (
              <div key={message.id} className={`msg ${message.role} ${message.status}`}>
                <div className="msg-body">
                  {message.content ? (
                    <Markdown text={message.content} />
                  ) : (
                    <span className="muted">{message.error ?? ""}</span>
                  )}
                </div>
                <div className="msg-tools">
                  {message.status !== "complete" && (
                    <span className={`badge ${message.status === "error" ? "danger" : "accent"}`}>
                      {message.status === "error" ? "失败" : "部分"}
                    </span>
                  )}
                  <button
                    className="link msg-copy"
                    onClick={() =>
                      void copyMessage(message.id, message.content || message.error || "")
                    }
                  >
                    {copied === message.id ? "已复制" : "复制"}
                  </button>
                </div>
              </div>
            ))}

            {pendingUser && (
              <div className="msg user pending">
                <div className="msg-body">{pendingUser}</div>
              </div>
            )}

            {streaming && (
              <div className="msg assistant streaming">
                {placement && (
                  <div className="msg-meta muted tiny">
                    <Icon name="phone" size={11} />
                    {placement.device} · {placement.model}
                  </div>
                )}
                <div className="msg-body">
                  {draft ? <Markdown text={draft} /> : <span className="typing">…</span>}
                  <span className="caret" />
                </div>
              </div>
            )}
          </div>
          {!atBottom && (
            <button className="scroll-bottom ghost small" onClick={scrollToBottom}>
              <Icon name="arrowDown" size={14} />
              回到底部
            </button>
          )}
        </div>

        {error && (
          <div className="banner error">
            <Icon name="alert" size={15} />
            <span>{error}</span>
          </div>
        )}

        <div className="composer-card">
          {mention && (
            <div className="mention-pop">
              {mentionLoading ? (
                <div className="mention-empty muted">加载文件…</div>
              ) : mentionMatches.length === 0 ? (
                <div className="mention-empty muted">
                  {workspaceFiles && workspaceFiles.length === 0
                    ? "工作区为空：把文件放进路由端数据目录的 workspace/"
                    : "没有匹配的文件"}
                </div>
              ) : (
                mentionMatches.map((file, index) => (
                  <button
                    type="button"
                    key={file.path}
                    className={`mention-item ${index === mentionActive ? "on" : ""}`}
                    onMouseDown={(event) => {
                      event.preventDefault();
                      void pickFile(file);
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
            placeholder="给 Bicycle 发送消息…（输入 @ 选择工作区文件）"
            rows={2}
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
                            Math.min(current.index + step, mentionMatches.length - 1),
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
                  mentionMatches.length > 0
                ) {
                  event.preventDefault();
                  void pickFile(mentionMatches[mentionActive] ?? mentionMatches[0]);
                  return;
                }
              }
              if (event.key === "Enter" && !event.shiftKey) {
                event.preventDefault();
                void send();
              }
            }}
            onBlur={() => setMention(null)}
            disabled={streaming || !model}
          />
          {showGeneration && !streaming && (
            <GenerationPanel
              settings={generation}
              defaults={targetSamplingDefaults}
              onChange={setGeneration}
            />
          )}
          <div className="composer-foot">
            <div className="composer-left">
              <label className="composer-model" title="选择模型">
                <select
                value={model}
                onChange={(event) => void changeModel(event.target.value)}
                disabled={streaming}
              >
                {loadedOptions.length === 0 && loadableOptions.length === 0 && (
                  <option value="">没有可用的模型</option>
                )}
                {loadedOptions.length > 0 && (
                  <optgroup label="运行中">
                    {loadedOptions.map((m) => (
                      <option key={m.id} value={m.id} title={m.loadedOn.join("、")}>
                        {m.name} · {m.loadedOn.join("、")}
                      </option>
                    ))}
                  </optgroup>
                )}
                {loadableOptions.length > 0 && (
                  <optgroup label="可加载（手机已安装）">
                    {loadableOptions.map((m) => (
                      <option key={m.id} value={m.id} title={m.installedOn.join("、")}>
                        {m.name} · {m.installedOn.join("、")}
                      </option>
                    ))}
                  </optgroup>
                )}
                {notSynced.length > 0 && (
                  <optgroup label="仅 PC 仓库（需同步到手机）">
                    {notSynced.map((m) => (
                      <option key={m.id} value={m.id}>
                        {m.display_name} · 未同步
                      </option>
                    ))}
                  </optgroup>
                )}
                {model && !modelKnown && (
                  <option value={model}>{currentModel?.display_name ?? model}（不在线）</option>
                )}
              </select>
              </label>
              <label
                className="composer-model composer-workspace"
                title="工作区目录：@ 文件与 read_file 工具都限定在这里"
              >
                <Icon name="folder" size={12} />
                <select
                  value={workspace}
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
                          {dir.label}
                        </option>
                      ))}
                    </optgroup>
                  ))}
                  {workspace &&
                    !workspaceDirs.some((dir) => dir.value === workspace) && (
                      <option value={workspace}>{workspace}</option>
                    )}
                </select>
              </label>
              <div className="workspace-add" ref={workspaceAddRef}>
                <button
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
                      <span>{pickingWorkspace ? "选择中…" : "选择工作目录…"}</span>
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
              <button
                className={`ghost small composer-settings ${Object.keys(generation).length > 0 ? "on" : ""}`}
                onClick={() => setShowGeneration((value) => !value)}
                disabled={streaming}
                title="生成参数：温度、max tokens 等（留空使用设备上报的默认值）"
              >
                <Icon name="gauge" size={13} />
                参数
              </button>
            </div>
            {streaming ? (
              <button className="danger small" onClick={stop}>
                <Icon name="stop" size={13} />
                停止
              </button>
            ) : (
              <button
                className="small"
                onClick={() => void send()}
                disabled={(!input.trim() && attachments.length === 0) || !model || !serving}
              >
                <Icon name="send" size={13} />
                发送
              </button>
            )}
          </div>
          {model && !serving && (
            <p className="composer-hint muted tiny">
              {onlineWorkers.length === 0
                ? "没有在线设备：请先在「设备」页连接手机。"
                : "当前模型不在任何在线设备上：请先在「设备」页同步或加载它。"}
            </p>
          )}
        </div>
      </section>
    </div>
  );
}
