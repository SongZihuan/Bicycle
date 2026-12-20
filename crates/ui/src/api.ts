import { invoke } from "@tauri-apps/api/core";

import type {
  ApiKeyView,
  ChatMessage,
  ControlOutcome,
  CreateApiKeyRequest,
  CreatedApiKey,
  DownloadList,
  DownloadSnapshot,
  GenerationSettings,
  LogPage,
  Overview,
  PairingInfo,
  SessionDetail,
  SessionPage,
  SessionStreamEvent,
  SessionSummary,
  SwitchOutcome,
  SyncView,
  UpdateApiKeyRequest,
} from "./types";

interface Access {
  endpoint: string;
  token: string;
}

let cached: Access | null = null;

/**
 * Where the router API lives and the pairing token that guards `/ui/*`.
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

async function uiFetch<T>(path: string, init?: RequestInit): Promise<T> {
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

export const fetchOverview = () => uiFetch<Overview>("/ui/overview");

export const fetchLogs = (limit = 300, level?: string) => {
  const params = new URLSearchParams({ limit: String(limit) });
  if (level) params.set("level", level);
  return uiFetch<LogPage>(`/ui/logs?${params}`);
};

export const fetchPairing = () => uiFetch<PairingInfo>("/ui/pairing");

export const rotatePairing = () =>
  uiFetch<PairingInfo>("/ui/pairing/rotate", { method: "POST" });

// --------------------------------------------------------------- api keys

export const fetchApiKeys = () => uiFetch<ApiKeyView[]>("/ui/api-keys");

export const createApiKey = (request: CreateApiKeyRequest) =>
  uiFetch<CreatedApiKey>("/ui/api-keys", {
    method: "POST",
    body: JSON.stringify(request),
  });

export const updateApiKey = (id: string, request: UpdateApiKeyRequest) =>
  uiFetch<ApiKeyView>(`/ui/api-keys/${encodeURIComponent(id)}`, {
    method: "PATCH",
    body: JSON.stringify(request),
  });

export const deleteApiKey = (id: string) =>
  uiFetch<{ deleted: string }>(`/ui/api-keys/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });

export const rotateApiKey = (id: string) =>
  uiFetch<CreatedApiKey>(`/ui/api-keys/${encodeURIComponent(id)}/rotate`, {
    method: "POST",
  });

export const loadModel = (deviceId: string, modelId: string, nCtx?: number) =>
  uiFetch<ControlOutcome>(`/ui/workers/${encodeURIComponent(deviceId)}/load`, {
    method: "POST",
    body: JSON.stringify({ model_id: modelId, n_ctx: nCtx }),
  });

export const unloadModel = (deviceId: string) =>
  uiFetch<ControlOutcome>(`/ui/workers/${encodeURIComponent(deviceId)}/unload`, {
    method: "POST",
  });

export const fetchDownloads = () => uiFetch<DownloadList>("/ui/downloads");

export const clearDownloads = () =>
  uiFetch<{ cleared: number }>("/ui/downloads", { method: "DELETE" });

export const startDownload = (modelId: string) =>
  uiFetch<DownloadSnapshot>(`/ui/downloads/${encodeURIComponent(modelId)}`, {
    method: "POST",
  });

export const cancelDownload = (modelId: string) =>
  uiFetch<DownloadSnapshot>(`/ui/downloads/${encodeURIComponent(modelId)}/cancel`, {
    method: "POST",
  });

export const deleteModel = (modelId: string) =>
  uiFetch<{ deleted: string }>(`/ui/models/${encodeURIComponent(modelId)}`, {
    method: "DELETE",
  });

export const switchModel = (
  deviceId: string,
  modelId: string,
  onBusy: "drain" | "cancel" | "queue" = "drain",
) =>
  uiFetch<SwitchOutcome>(`/ui/workers/${encodeURIComponent(deviceId)}/switch`, {
    method: "POST",
    body: JSON.stringify({ model_id: modelId, on_busy: onBusy }),
  });

export const deleteWorkerModel = (deviceId: string, modelId: string) =>
  uiFetch<ControlOutcome>(
    `/ui/workers/${encodeURIComponent(deviceId)}/delete-model`,
    { method: "POST", body: JSON.stringify({ model_id: modelId }) },
  );

// ------------------------------------------------------------------ devices

export const renameDevice = (deviceId: string, name: string) =>
  uiFetch<{ device_id: string; name: string }>(
    `/ui/devices/${encodeURIComponent(deviceId)}`,
    { method: "PATCH", body: JSON.stringify({ name }) },
  );

export const removeDevice = (deviceId: string) =>
  uiFetch<{ removed: string }>(`/ui/devices/${encodeURIComponent(deviceId)}`, {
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
    `${endpoint}/ui/workers/${encodeURIComponent(deviceId)}/sync`,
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
  return uiFetch<SessionPage>(`/ui/sessions?${params}`);
};

export const createSession = (modelId: string, title?: string) =>
  uiFetch<SessionSummary>("/ui/sessions", {
    method: "POST",
    body: JSON.stringify({ model_id: modelId, title }),
  });

export const fetchSession = (id: string, before?: number | null, limit = 100) => {
  const params = new URLSearchParams({ limit: String(limit) });
  if (before != null) params.set("before", String(before));
  return uiFetch<SessionDetail>(
    `/ui/sessions/${encodeURIComponent(id)}?${params}`,
  );
};

export const updateSession = (
  id: string,
  body: { title?: string; model_id?: string },
) =>
  uiFetch<SessionSummary>(`/ui/sessions/${encodeURIComponent(id)}`, {
    method: "PATCH",
    body: JSON.stringify(body),
  });

export const deleteSession = (id: string) =>
  uiFetch<{ deleted: string }>(`/ui/sessions/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });

/**
 * Stream one turn of a stored session. `onEvent` receives placement, tokens,
 * usage and persistence ids; aborting the signal stops the generation (the
 * router forwards a Stop to the worker).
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
    `${endpoint}/ui/sessions/${encodeURIComponent(sessionId)}/messages`,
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
