export interface RouterInfo {
  id: string;
  name: string;
  protocol_version: number;
}

export interface WorkerView {
  device_id: string;
  name: string;
  platform: string | null;
  model: string | null;
  os_version: string | null;
  online: boolean;
  active_model: string | null;
  installed_models: string[];
  battery_percent: number;
  temp_c: number;
  queue_depth: number;
  tokens_per_sec: number;
  backend: string;
  runtime_state: string;
  /** Context size of the resident model (0 when unloaded). */
  n_ctx: number;
  /** Resolved inference parameters of the resident model, when reported. */
  engine_params: {
    n_ctx: number;
    n_threads: number;
    n_threads_batch: number;
    kv_type: string;
    load_mode: string;
    n_gpu_layers: number;
    n_batch: number;
    n_ubatch: number;
    auto_tune: boolean;
  } | null;
  last_addr: string | null;
  /** The device is in the paired-device registry (rename/remove allowed). */
  paired: boolean;
  /** Last registration time, unix seconds as reported by the worker. */
  last_seen: string | null;
  /** Worker app version reported at registration. */
  app_version: string | null;
  /** Model the phone runs by default (reported even while unloaded). */
  default_model: string | null;
  /** Default sampling parameters reported proactively on connect. */
  default_sampling: {
    temperature: number;
    top_p: number;
    top_k: number;
    repeat_penalty: number;
    max_tokens: number;
    /** 0 means a fresh random seed per request. */
    seed: number;
  } | null;
  /** Router-side default sampling parameters for this device (edited on device page). */
  sampling_overrides: GenerationSettings | null;
}

export interface ModelView {
  id: string;
  display_name: string;
  /** Catalog model kind: chat/generation vs text embedding. */
  model_type: "chat" | "embedding";
  family: string | null;
  quant: string | null;
  params_b: number | null;
  size_bytes: number;
  n_ctx_max: number;
  n_ctx_default: number | null;
  /** Builtin badge key or image URL, when the manifest sets one. */
  logo: string | null;
  /** The GGUF file is present in the repository. */
  downloaded: boolean;
  /** Download addresses from the manifest, in priority order. */
  sources: ModelSource[];
}

/** Where a model file can be fetched from. */
export type ModelSourceKind = "lan" | "hf" | "local";

export interface ModelSource {
  kind: ModelSourceKind;
  url: string;
  /** Lower is tried first. */
  priority: number;
}

/** Result of checking one download source from the PC's network. */
export interface SourceProbe {
  kind: ModelSourceKind;
  url: string;
  priority: number;
  reachable: boolean;
  /** HTTP status, when the source answered at all. */
  status: number | null;
  latency_ms: number;
  error: string | null;
}

export interface SourceProbeReport {
  model_id: string;
  results: SourceProbe[];
}

/** Optional per-turn sampling overrides; unset fields use the device's reported defaults. */
export interface GenerationSettings {
  temperature?: number;
  top_p?: number;
  top_k?: number;
  max_tokens?: number;
  repeat_penalty?: number;
  seed?: number;
}

export type DownloadState =
  | "queued"
  | "downloading"
  | "verifying"
  | "done"
  | "failed"
  | "cancelled";

export interface DownloadSnapshot {
  model_id: string;
  state: DownloadState;
  source: string | null;
  received_bytes: number;
  total_bytes: number;
  error: string | null;
  updated_at_unix: number;
}

export interface DownloadList {
  downloads: DownloadSnapshot[];
  usage_bytes: number;
  max_bytes: number;
}

export interface SyncView {
  model_id: string;
  phase: "downloading" | "verifying" | "done" | "failed" | "unknown";
  received_bytes: number;
  total_bytes: number;
  error: string;
  evicted_models: string[];
  /** URL the phone downloads from (router file server or mirror). */
  url: string;
}

export interface SwitchOutcome {
  device_id: string;
  model_id: string;
  state: string;
  phase: string;
  error: string;
}

export interface Overview {
  router: RouterInfo;
  workers: WorkerView[];
  models: ModelView[];
}

export interface ControlOutcome {
  device_id: string;
  model_id: string;
  state: string;
  error: string;
}

export interface PairingInfo {
  router_id: string;
  router_name: string;
  host: string;
  port: number;
  endpoint: string;
  secret: string;
  expires_unix: number;
  now_unix: number;
  payload: string;
  pair_url: string;
  qr_svg: string;
  fingerprint: string | null;
}

/** A phone waiting for the console to approve its pairing. */
export interface PairingRequest {
  id: string;
  device_id: string;
  name: string;
  platform: string;
  model: string;
  app_version: string;
  peer: string;
  requested_at_unix: number;
}

export interface ChatMessage {
  role: "system" | "user" | "assistant";
  content: string;
}

/** One persisted conversation, as returned by `/control/sessions`. */
export interface SessionSummary {
  id: string;
  title: string;
  model_id: string;
  /** Workspace subdirectory for `@` files and tools ("" = root). */
  workspace: string;
  /** Agent profile of this session; `null` means the default profile. */
  agent_id: string | null;
  created_at: number;
  updated_at: number;
  message_count: number;
}

/** A reusable agent profile: prompt, model preference, tool policy, budget. */
export interface AgentProfile {
  id: string;
  name: string;
  description: string;
  system_prompt: string;
  model_id: string | null;
  allowed_tools: string[];
  denied_tools: string[];
  max_tool_rounds: number;
  created_at: number;
  updated_at: number;
}

/** Partial profile body for create/update requests. */
export interface AgentInput {
  id?: string;
  name?: string;
  description?: string;
  system_prompt?: string;
  model_id?: string;
  allowed_tools?: string[];
  denied_tools?: string[];
  max_tool_rounds?: number;
}

export interface SessionPage {
  sessions: SessionSummary[];
  next_cursor: string | null;
}

export type MessageStatus = "complete" | "partial" | "error";

/** One step of an agent tool chain (live or persisted in `StoredMessage.tool_trace`). */
export interface ToolTraceItem {
  name: string;
  arguments?: unknown;
  /** `undefined` while the tool is still running. */
  ok?: boolean;
  output?: string;
}

/** One persisted message with the metadata of the turn that produced it. */
export interface StoredMessage {
  id: number;
  role: string;
  content: string;
  status: MessageStatus;
  model_id: string | null;
  device_id: string | null;
  prompt_tokens: number | null;
  completion_tokens: number | null;
  finish_reason: string | null;
  error: string | null;
  created_at: number;
  /** JSON-encoded array of `ToolTraceItem`, `null` when no tools ran. */
  tool_trace: string | null;
}

export interface MessagePage {
  messages: StoredMessage[];
  next_before: number | null;
}

export interface SessionDetail {
  session: SessionSummary;
  messages: MessagePage;
}

/** Coarse permission a client API key may carry. */
export type ApiScope = "inference" | "conversations" | "files";

/** One client key as listed by `/control/api-keys`; never includes the secret. */
export interface ApiKeyView {
  id: string;
  name: string;
  /** Leading characters of the secret, for recognizing it. */
  prefix: string;
  created_at: number;
  last_used_at?: number;
  expires_at?: number;
  /** Empty means every scope is allowed. */
  scopes: string[];
  enabled: boolean;
}

/** A freshly minted key: the secret is returned exactly once. */
export interface CreatedApiKey extends ApiKeyView {
  secret: string;
}

export interface CreateApiKeyRequest {
  name?: string;
  scopes?: ApiScope[];
  expires_at?: number;
}

export interface UpdateApiKeyRequest {
  name?: string;
  scopes?: ApiScope[];
  enabled?: boolean;
  /** `null` clears the expiry; omitting it leaves the value untouched. */
  expires_at?: number | null;
}

/** One line of the router's rolling log file. */
export interface LogLine {
  /** Timestamp as written by tracing, e.g. `2026-12-20T04:50:32.379042Z`. */
  ts: string;
  /** `TRACE`, `DEBUG`, `INFO`, `WARN`, `ERROR` or `OTHER`. */
  level: string;
  message: string;
}

/** Tail of the newest rolling log file, as returned by `/control/logs`. */
export interface LogPage {
  file: string | null;
  lines: LogLine[];
  /** The file held more matching lines than were returned. */
  truncated: boolean;
}

/** Frames of the native `/control/sessions/{id}/messages` SSE stream. */
export type SessionStreamEvent =
  | {
      type: "started";
      request_id: string;
      device_id: string;
      model_id: string;
      prompt_tokens: number;
      kv_reused: boolean;
    }
  | { type: "token"; text: string }
  | {
      type: "tool_call";
      name: string;
      arguments: unknown;
    }
  | {
      type: "tool_result";
      name: string;
      ok: boolean;
      output: string;
    }
  | {
      type: "retrying";
      retry: number;
      max_retries: number;
      delay_ms: number;
      reason: string;
    }
  | {
      type: "escalating";
      from_model: string;
      to_model: string;
      reason: string;
    }
  | {
      type: "finished";
      prompt_tokens: number;
      completion_tokens: number;
      finish_reason: string;
    }
  | { type: "error"; code: number; message: string }
  | {
      type: "saved";
      user_message_id: number | null;
      assistant_message_id: number | null;
    };

// ---------------------------------------------------------------- knowledge

export interface KbCollection {
  id: string;
  name: string;
  embedding_model: string;
  created_at: number;
  document_count: number;
  chunk_count: number;
}

export interface KbDocument {
  id: string;
  collection_id: string;
  name: string;
  chunk_count: number;
  created_at: number;
}

export interface KbChunkHit {
  chunk_id: number;
  document_id: string;
  document_name: string;
  chunk_index: number;
  text: string;
  score: number;
}

// ---------------------------------------------------------------- workspace

/** One file under the router's workspace directory. */
export interface WorkspaceFile {
  /** Path relative to the workspace root, `/`-separated. */
  path: string;
  size: number;
}

export interface WorkspaceListing {
  files: WorkspaceFile[];
  /** The walk hit its limit; narrow the query to see the rest. */
  truncated: boolean;
}

export interface WorkspaceFileContent {
  path: string;
  content: string;
  /** The file exceeded the router's 256 KiB cap and was cut. */
  truncated: boolean;
}

/** One stored chunk of a document, without its vector. */
export interface KbChunk {
  id: number;
  document_id: string;
  chunk_index: number;
  text: string;
  dims: number;
}

/** One retrieved source backing a knowledge-base answer. */
export interface KbCitation {
  index: number;
  chunk_id: number;
  document_id: string;
  document_name: string;
  chunk_index: number;
  score: number;
  text: string;
}

export interface KbQueryResponse {
  answer: string;
  citations: KbCitation[];
  usage: { prompt_tokens: number; completion_tokens: number; total_tokens: number } | null;
  model: string;
}

/** One selectable workspace directory in the composer picker. */
export interface WorkspaceDir {
  /** Stored on the session: `""`, a relative subdirectory, or an absolute path. */
  value: string;
  label: string;
  group: string;
}

export interface WorkspaceBrowse {
  parent: string;
  directories: { path: string; name: string }[];
  exact: string | null;
}
