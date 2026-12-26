import { invoke } from "@tauri-apps/api/core";

import type {
  AgentInput,
  AgentProfile,
  ApiKeyView,
  ChatMessage,
  ControlOutcome,
  CreateApiKeyRequest,
  CreatedApiKey,
  DownloadList,
  DownloadSnapshot,
  GenerationSettings,
  KbChunk,
  KbChunkHit,
  KbCollection,
  KbDocument,
  KbQueryResponse,
  LogPage,
  Overview,
  PairingInfo,
  PairingRequest,
  SessionDetail,
  SessionPage,
  SessionStreamEvent,
  SessionSummary,
  SourceProbeReport,
  SwitchOutcome,
  SyncView,
  UpdateApiKeyRequest,
  WorkspaceBrowse,
  WorkspaceDir,
  WorkspaceFileContent,
  WorkspaceListing,
} from "./types";

interface Access {
  endpoint: string;
  token: string;
}

let cached: Access | null = null;

/**
 * Last known router endpoint, for non-fetch consumers such as `<img>` URLs.
 *
 * `getAccess` fills the cache on the first API call (the UI always loads the
 * overview before rendering models); the localStorage fallback covers a
 * browser-only dev session.
 */
export function routerEndpoint(): string {
  return (
    cached?.endpoint ??
    localStorage.getItem("bicycle.endpoint") ??
    "http://127.0.0.1:8443"
  );
}

/**
 * Where the router API lives and the pairing token that guards `/control/*`.
 *
 * Inside the Tauri shell the Rust side hands both over; in a plain browser
 * (Vite dev without Tauri) fall back to localStorage so the UI can still be
 * developed against a running router.
 */
export async function getAccess(): Promise<Access> {
  if (cached) return cached;
  try {
    cached = await invoke<Access>("router_access");
  } catch {
    cached = {
      endpoint: localStorage.getItem("bicycle.endpoint") ?? "http://127.0.0.1:8443",
      token: localStorage.getItem("bicycle.token") ?? "",
    };
  }
  return cached;
}

async function controlFetch<T>(path: string, init?: RequestInit): Promise<T> {
  const { endpoint, token } = await getAccess();
  const res = await fetch(`${endpoint}${path}`, {
    ...init,
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${token}`,
      ...(init?.headers ?? {}),
    },
  });
  if (!res.ok) {
    let message = `${res.status} ${res.statusText}`;
    try {
      const body = (await res.json()) as {
        error?: string | { message?: string };
      };
      if (typeof body.error === "string") message = body.error;
      else if (body.error?.message) message = body.error.message;
    } catch {
      // Keep the status line.
    }
    throw new Error(message);
  }
  return (await res.json()) as T;
}

export const fetchOverview = () => controlFetch<Overview>("/control/overview");

export const fetchLogs = (limit = 300, level?: string) => {
  const params = new URLSearchParams({ limit: String(limit) });
  if (level) params.set("level", level);
  return controlFetch<LogPage>(`/control/logs?${params}`);
};

export const fetchPairing = () => controlFetch<PairingInfo>("/control/pairing");

export const rotatePairing = () =>
  controlFetch<PairingInfo>("/control/pairing/rotate", { method: "POST" });

export const fetchPairingRequests = () =>
  controlFetch<PairingRequest[]>("/control/pairing/requests");

export const decidePairingRequest = (id: string, approve: boolean) =>
  controlFetch<{ id: string; approved: boolean }>(
    `/control/pairing/requests/${encodeURIComponent(id)}`,
    { method: "POST", body: JSON.stringify({ approve }) },
  );

// --------------------------------------------------------------- api keys

export const fetchApiKeys = () => controlFetch<ApiKeyView[]>("/control/api-keys");

export const createApiKey = (request: CreateApiKeyRequest) =>
  controlFetch<CreatedApiKey>("/control/api-keys", {
    method: "POST",
    body: JSON.stringify(request),
  });

export const updateApiKey = (id: string, request: UpdateApiKeyRequest) =>
  controlFetch<ApiKeyView>(`/control/api-keys/${encodeURIComponent(id)}`, {
    method: "PATCH",
    body: JSON.stringify(request),
  });

export const deleteApiKey = (id: string) =>
  controlFetch<{ deleted: string }>(`/control/api-keys/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });

export const rotateApiKey = (id: string) =>
  controlFetch<CreatedApiKey>(`/control/api-keys/${encodeURIComponent(id)}/rotate`, {
    method: "POST",
  });

export const loadModel = (deviceId: string, modelId: string, nCtx?: number) =>
  controlFetch<ControlOutcome>(`/control/workers/${encodeURIComponent(deviceId)}/load`, {
    method: "POST",
    body: JSON.stringify({ model_id: modelId, n_ctx: nCtx }),
  });

export const unloadModel = (deviceId: string) =>
  controlFetch<ControlOutcome>(`/control/workers/${encodeURIComponent(deviceId)}/unload`, {
    method: "POST",
  });

export const fetchDownloads = () => controlFetch<DownloadList>("/control/downloads");

export async function subscribeDownloads(
  onSnapshot: (snapshot: DownloadSnapshot) => void,
  onError?: () => void,
): Promise<() => void> {
  const { endpoint, token } = await getAccess();
  const controller = new AbortController();
  const res = await fetch(`${endpoint}/control/downloads/events`, {
    headers: { Authorization: `Bearer ${token}` },
    signal: controller.signal,
  });
  if (!res.ok || !res.body) {
    controller.abort();
    throw new Error(`${res.status} ${res.statusText}`);
  }
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  void (async () => {
    try {
      while (true) {
        const { value, done } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        let sep: number;
        while ((sep = buffer.indexOf("\n\n")) !== -1) {
          const chunk = buffer.slice(0, sep);
          buffer = buffer.slice(sep + 2);
          for (const line of chunk.split(/\r?\n/)) {
            if (!line.startsWith("data:")) continue;
            const data = line.slice(5).trimStart();
            if (!data) continue;
            try {
              onSnapshot(JSON.parse(data) as DownloadSnapshot);
            } catch {
              // Ignore malformed events; next poll/SSE event will resync.
            }
          }
        }
      }
      if (!controller.signal.aborted) onError?.();
    } catch {
      if (!controller.signal.aborted) onError?.();
    }
  })();
  return () => controller.abort();
}

export const clearDownloads = () =>
  controlFetch<{ cleared: number }>("/control/downloads", { method: "DELETE" });

export const startDownload = (modelId: string, source?: string) =>
  controlFetch<DownloadSnapshot>(`/control/downloads/${encodeURIComponent(modelId)}`, {
    method: "POST",
    ...(source ? { body: JSON.stringify({ source }) } : {}),
  });

/** Check every download source of a model from this PC's network. */
export const probeModelSources = (modelId: string) =>
  controlFetch<SourceProbeReport>(
    `/control/models/${encodeURIComponent(modelId)}/sources/probe`,
    { method: "POST" },
  );

export const cancelDownload = (modelId: string) =>
  controlFetch<DownloadSnapshot>(`/control/downloads/${encodeURIComponent(modelId)}/cancel`, {
    method: "POST",
  });

export const deleteModel = (modelId: string) =>
  controlFetch<{ deleted: string }>(`/control/models/${encodeURIComponent(modelId)}`, {
    method: "DELETE",
  });

export const switchModel = (
  deviceId: string,
  modelId: string,
  onBusy: "drain" | "cancel" | "queue" = "drain",
) =>
  controlFetch<SwitchOutcome>(`/control/workers/${encodeURIComponent(deviceId)}/switch`, {
    method: "POST",
    body: JSON.stringify({ model_id: modelId, on_busy: onBusy }),
  });

export const deleteWorkerModel = (deviceId: string, modelId: string) =>
  controlFetch<ControlOutcome>(
    `/control/workers/${encodeURIComponent(deviceId)}/delete-model`,
    { method: "POST", body: JSON.stringify({ model_id: modelId }) },
  );

export const setWorkerSampling = (deviceId: string, settings: GenerationSettings) =>
  controlFetch<{ saved: boolean }>(
    `/control/workers/${encodeURIComponent(deviceId)}/sampling`,
    { method: "PUT", body: JSON.stringify(settings) },
  );

// ------------------------------------------------------------------ devices

export const renameDevice = (deviceId: string, name: string) =>
  controlFetch<{ device_id: string; name: string }>(
    `/control/devices/${encodeURIComponent(deviceId)}`,
    { method: "PATCH", body: JSON.stringify({ name }) },
  );

export const removeDevice = (deviceId: string) =>
  controlFetch<{ removed: string }>(`/control/devices/${encodeURIComponent(deviceId)}`, {
    method: "DELETE",
  });

/**
 * Pull a model from the PC to the phone. Progress arrives as an SSE stream;
 * aborting the signal cancels the sync on the worker.
 */
export async function streamSync(
  deviceId: string,
  modelId: string,
  onProgress: (view: SyncView) => void,
  signal: AbortSignal,
): Promise<void> {
  const { endpoint, token } = await getAccess();
  const res = await fetch(
    `${endpoint}/control/workers/${encodeURIComponent(deviceId)}/sync`,
    {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({ model_id: modelId }),
      signal,
    },
  );
  if (!res.ok) {
    let message = `${res.status} ${res.statusText}`;
    try {
      const body = (await res.json()) as { error?: string };
      if (body.error) message = body.error;
    } catch {
      // Keep the status line.
    }
    throw new Error(message);
  }
  if (!res.body) throw new Error("the router returned an empty stream");

  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  for (;;) {
    const { value, done } = await reader.read();
    if (done) return;
    buffer += decoder.decode(value, { stream: true });
    let newline;
    while ((newline = buffer.indexOf("\n")) >= 0) {
      const line = buffer.slice(0, newline).trimEnd();
      buffer = buffer.slice(newline + 1);
      if (!line.startsWith("data:")) continue;
      const data = line.slice(5).trim();
      if (!data) continue;
      const view = JSON.parse(data) as SyncView;
      onProgress(view);
      if (view.phase === "done" || view.phase === "failed") return;
    }
  }
}

// ------------------------------------------------------------------ sessions

export const fetchSessions = (limit = 50, cursor?: string | null, q?: string) => {
  const params = new URLSearchParams({ limit: String(limit) });
  if (cursor) params.set("cursor", cursor);
  if (q) params.set("q", q);
  return controlFetch<SessionPage>(`/control/sessions?${params}`);
};

export const createSession = (
  modelId: string,
  title?: string,
  workspace?: string,
  agentId?: string,
) =>
  controlFetch<SessionSummary>("/control/sessions", {
    method: "POST",
    body: JSON.stringify({
      model_id: modelId,
      title,
      workspace,
      agent_id: agentId || undefined,
    }),
  });

export const fetchSession = (id: string, before?: number | null, limit = 100) => {
  const params = new URLSearchParams({ limit: String(limit) });
  if (before != null) params.set("before", String(before));
  return controlFetch<SessionDetail>(
    `/control/sessions/${encodeURIComponent(id)}?${params}`,
  );
};

export const updateSession = (
  id: string,
  body: { title?: string; model_id?: string; workspace?: string; agent_id?: string },
) =>
  controlFetch<SessionSummary>(`/control/sessions/${encodeURIComponent(id)}`, {
    method: "PATCH",
    body: JSON.stringify(body),
  });

/** Explicitly stop the running turn of a session on the router. */
export const stopSessionMessage = (id: string) =>
  controlFetch<{ stopped: boolean }>(
    `/control/sessions/${encodeURIComponent(id)}/stop`,
    { method: "POST" },
  );

// ---------------------------------------------------------------- agents

export const fetchAgents = () => controlFetch<AgentProfile[]>("/control/agents");

export const fetchAgent = (id: string) =>
  controlFetch<AgentProfile>(`/control/agents/${encodeURIComponent(id)}`);

export const createAgent = (body: AgentInput) =>
  controlFetch<AgentProfile>("/control/agents", {
    method: "POST",
    body: JSON.stringify(body),
  });

export const updateAgent = (id: string, body: AgentInput) =>
  controlFetch<AgentProfile>(`/control/agents/${encodeURIComponent(id)}`, {
    method: "PATCH",
    body: JSON.stringify(body),
  });

export const deleteAgent = (id: string) =>
  controlFetch<{ deleted: string }>(`/control/agents/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });

export const deleteSession = (id: string) =>
  controlFetch<{ deleted: string }>(`/control/sessions/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });

/**
 * Stream one turn of a stored session. `onEvent` receives placement, tokens,
 * usage and persistence ids. Aborting `signal` only closes this client's
 * stream: the router keeps running the turn to completion and persists the
 * full reply (re-fetch the session to pick it up). Use `stopSessionMessage`
 * to explicitly cancel the turn on the router.
 */
export async function streamSessionMessage(
  sessionId: string,
  content: string,
  onEvent: (event: SessionStreamEvent) => void,
  signal: AbortSignal,
  modelId?: string,
  settings?: GenerationSettings,
): Promise<void> {
  const { endpoint, token } = await getAccess();
  const res = await fetch(
    `${endpoint}/control/sessions/${encodeURIComponent(sessionId)}/messages`,
    {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${token}`,
      },
      // Unset settings are dropped by JSON.stringify so the router keeps
      // its own defaults for them.
      body: JSON.stringify({ content, model_id: modelId, ...settings }),
      signal,
    },
  );
  if (!res.ok) {
    let message = `${res.status} ${res.statusText}`;
    try {
      const body = (await res.json()) as { error?: string };
      if (body.error) message = body.error;
    } catch {
      // Keep the status line.
    }
    throw new Error(message);
  }
  if (!res.body) throw new Error("the router returned an empty stream");

  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  for (;;) {
    const { value, done } = await reader.read();
    if (done) return;
    buffer += decoder.decode(value, { stream: true });
    let newline;
    while ((newline = buffer.indexOf("\n")) >= 0) {
      const line = buffer.slice(0, newline).trimEnd();
      buffer = buffer.slice(newline + 1);
      if (!line.startsWith("data:")) continue;
      const data = line.slice(5).trim();
      if (!data) continue;
      if (data === "[DONE]") return;
      onEvent(JSON.parse(data) as SessionStreamEvent);
    }
  }
}

/**
 * Stream one chat completion. `onDelta` receives incremental text; aborting
 * the signal stops the generation (the router forwards a Stop to the worker).
 *
 * Only the new user message is sent: the router replays the stored history for
 * `sessionId` and persists the turn when it finishes.
 */
export async function streamChat(
  model: string,
  messages: ChatMessage[],
  onDelta: (text: string) => void,
  signal: AbortSignal,
  sessionId: string,
): Promise<void> {
  const { endpoint } = await getAccess();
  const res = await fetch(`${endpoint}/v1/chat/completions`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ model, messages, stream: true, session_id: sessionId }),
    signal,
  });
  if (!res.ok) {
    let message = `${res.status} ${res.statusText}`;
    try {
      const body = (await res.json()) as { error?: { message?: string } };
      if (body.error?.message) message = body.error.message;
    } catch {
      // Keep the status line.
    }
    throw new Error(message);
  }
  if (!res.body) throw new Error("the router returned an empty stream");

  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";

  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    buffer += decoder.decode(value, { stream: true });

    let newline;
    while ((newline = buffer.indexOf("\n")) >= 0) {
      const line = buffer.slice(0, newline).trimEnd();
      buffer = buffer.slice(newline + 1);
      if (!line.startsWith("data:")) continue;
      const data = line.slice(5).trim();
      if (data === "[DONE]") return;
      try {
        const chunk = JSON.parse(data) as {
          choices?: { delta?: { content?: string } }[];
          error?: { message?: string };
        };
        if (chunk.error?.message) throw new Error(chunk.error.message);
        const delta = chunk.choices?.[0]?.delta?.content;
        if (delta) onDelta(delta);
      } catch (err) {
        if (err instanceof SyntaxError) continue;
        throw err;
      }
    }
  }
}

// --------------------------------------------------------------- knowledge

export const fetchKbCollections = () =>
  controlFetch<KbCollection[]>("/control/kb/collections");

export const createKbCollection = (name: string, embedding_model: string) =>
  controlFetch<KbCollection>("/control/kb/collections", {
    method: "POST",
    body: JSON.stringify({ name, embedding_model }),
  });

export const deleteKbCollection = (id: string) =>
  controlFetch<{ deleted: string }>(
    `/control/kb/collections/${encodeURIComponent(id)}`,
    { method: "DELETE" },
  );

export const fetchKbDocuments = (collectionId: string) =>
  controlFetch<KbDocument[]>(
    `/control/kb/collections/${encodeURIComponent(collectionId)}/documents`,
  );

export const addKbDocument = (
  collectionId: string,
  name: string,
  content: string,
) =>
  controlFetch<KbDocument>(
    `/control/kb/collections/${encodeURIComponent(collectionId)}/documents`,
    { method: "POST", body: JSON.stringify({ name, content }) },
  );

export const deleteKbDocument = (id: string) =>
  controlFetch<{ deleted: string }>(
    `/control/kb/documents/${encodeURIComponent(id)}`,
    { method: "DELETE" },
  );

export const searchKb = (collectionId: string, query: string, topK = 4) =>
  controlFetch<{ hits: KbChunkHit[] }>(
    `/control/kb/collections/${encodeURIComponent(collectionId)}/search`,
    { method: "POST", body: JSON.stringify({ query, top_k: topK }) },
  );

// --------------------------------------------------------------- workspace

export const fetchWorkspaceFiles = (q?: string, root?: string) => {
  const params = new URLSearchParams();
  if (q) params.set("q", q);
  if (root) params.set("root", root);
  const suffix = params.toString();
  return controlFetch<WorkspaceListing>(
    `/control/workspace${suffix ? `?${suffix}` : ""}`,
  );
};

export const fetchWorkspaceFile = (path: string, root?: string) => {
  const params = new URLSearchParams({ path });
  if (root) params.set("root", root);
  return controlFetch<WorkspaceFileContent>(
    `/control/workspace/file?${params}`,
  );
};

export const fetchWorkspaceDirs = () =>
  controlFetch<{ directories: WorkspaceDir[] }>("/control/workspace/dirs");

export const createWorkspaceDir = (path: string) =>
  controlFetch<{ created: string }>("/control/workspace/dirs", {
    method: "POST",
    body: JSON.stringify({ path }),
  });

export const addWorkspaceRoot = (path: string) =>
  controlFetch<{ root: string; directories: WorkspaceDir[] }>(
    "/control/workspace/roots",
    { method: "POST", body: JSON.stringify({ path }) },
  );

export const browseWorkspaceDirs = (path: string) =>
  controlFetch<WorkspaceBrowse>(
    `/control/workspace/browse?${new URLSearchParams({ path })}`,
  );

export const fetchKbChunks = (documentId: string, limit = 200, offset = 0) =>
  controlFetch<KbChunk[]>(
    `/control/kb/documents/${encodeURIComponent(documentId)}/chunks?limit=${limit}&offset=${offset}`,
  );

export const queryKb = (
  collectionId: string,
  model: string,
  query: string,
  topK = 4,
) =>
  controlFetch<KbQueryResponse>("/control/kb/query", {
    method: "POST",
    body: JSON.stringify({
      model,
      collection_id: collectionId,
      query,
      top_k: topK,
    }),
  });
