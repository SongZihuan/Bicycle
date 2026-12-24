import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { copyText } from "../clipboard";
import {
  addKbDocument,
  createKbCollection,
  deleteKbCollection,
  deleteKbDocument,
  fetchDownloads,
  fetchKbChunks,
  fetchKbCollections,
  fetchKbDocuments,
  queryKb,
  searchKb,
  startDownload,
} from "../api";
import type {
  DownloadSnapshot,
  KbChunk,
  KbChunkHit,
  KbCollection,
  KbDocument,
  KbQueryResponse,
} from "../types";
import { Markdown } from "./chat/Markdown";
import { Icon } from "./Icon";
import { useToast } from "./Toast";

const ACCEPTED =
  ".md,.markdown,.txt,.json,.csv,.tsv,.toml,.yaml,.yml,.rs,.py,.ts,.tsx,.js,.jsx,.html,.xml,.log,.sql";

type DetailTab = "ask" | "docs";

/** One document waiting to be embedded and stored (bound to its collection). */
interface PendingDoc {
  id: string;
  collectionId: string;
  name: string;
  content: string;
  status: "pending" | "uploading" | "done" | "error";
  error?: string;
}

function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function formatTime(ms: number): string {
  if (!ms) return "—";
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function formatBytes(bytes: number): string {
  if (!bytes) return "0 MB";
  return `${(bytes / (1024 * 1024)).toFixed(bytes >= 100 * 1024 * 1024 ? 0 : 1)} MB`;
}

/** Estimate chunk count from char count (800-char windows with overlap). */
function estimateChunks(chars: number): number {
  if (chars <= 800) return chars > 0 ? 1 : 0;
  return Math.ceil((chars - 120) / (800 - 120));
}

/** Wrap case-insensitive query terms in `<mark>` without injecting HTML. */
function highlightText(text: string, query: string) {
  const terms = Array.from(
    new Set(
      query
        .toLowerCase()
        .split(/[\s，。？！、,.?!;；:：]+/)
        .map((t) => t.trim())
        .filter((t) => t.length >= 2),
    ),
  ).slice(0, 12);
  if (terms.length === 0) return text;
  const escaped = terms
    .sort((a, b) => b.length - a.length)
    .map((t) => t.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
  const re = new RegExp(`(${escaped.join("|")})`, "gi");
  const parts = text.split(re);
  if (parts.length <= 1) return text;
  return parts.map((part, i) =>
    i % 2 === 1 ? <mark key={i}>{part}</mark> : part,
  );
}

export function Knowledge({
  models,
  embeddingModels,
}: {
  models: string[];
  embeddingModels: string[];
}) {
  const [collections, setCollections] = useState<KbCollection[]>([]);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [detailTab, setDetailTab] = useState<DetailTab>("ask");
  const [documents, setDocuments] = useState<KbDocument[]>([]);
  const [docFilter, setDocFilter] = useState("");
  const [filter, setFilter] = useState("");
  const [name, setName] = useState("");
  // Empty string = automatic (router's pinned default embedding model).
  const [embeddingModel, setEmbeddingModel] = useState("");
  const [docName, setDocName] = useState("");
  const [docContent, setDocContent] = useState("");
  const [draggingFiles, setDraggingFiles] = useState(false);
  /** Documents queued for ingestion, uploaded serially. */
  const [queue, setQueue] = useState<PendingDoc[]>([]);
  const queueRef = useRef<PendingDoc[]>([]);
  const queueSeq = useRef(0);
  const [uploading, setUploading] = useState(false);
  const uploadingRef = useRef(false);
  const cancelUploadRef = useRef(false);
  const selectedIdRef = useRef<string | null>(null);

  const [query, setQuery] = useState("");
  const [hits, setHits] = useState<KbChunkHit[]>([]);
  /** Query behind the current hits; `null` before the first search. */
  const [searched, setSearched] = useState<string | null>(null);
  const [searching, setSearching] = useState(false);
  const [searchMs, setSearchMs] = useState<number | null>(null);
  const [topK, setTopK] = useState(4);

  /** Citation-backed Q&A over the selected collection. */
  const [askModel, setAskModel] = useState("auto");
  const [question, setQuestion] = useState("");
  const [answer, setAnswer] = useState<KbQueryResponse | null>(null);
  const [askedQuery, setAskedQuery] = useState("");
  const [asking, setAsking] = useState(false);
  const [askElapsedMs, setAskElapsedMs] = useState(0);
  const [askMs, setAskMs] = useState<number | null>(null);
  const [openCitations, setOpenCitations] = useState<Record<number, boolean>>({});

  /** Document whose stored chunks are expanded, and those chunks. */
  const [openDoc, setOpenDoc] = useState<string | null>(null);
  const [chunks, setChunks] = useState<KbChunk[]>([]);
  const [chunksLoading, setChunksLoading] = useState(false);
  const chunksReq = useRef(0);

  const [downloads, setDownloads] = useState<DownloadSnapshot[]>([]);
  const [busy, setBusy] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const notify = useToast();
  const fileRef = useRef<HTMLInputElement>(null);
  const restoredSelection = useRef(false);
  const dragDepth = useRef(0);

  const selected = useMemo(
    () => collections.find((collection) => collection.id === selectedId) ?? null,
    [collections, selectedId],
  );

  const refreshCollections = useCallback(async () => {
    try {
      const next = await fetchKbCollections();
      setCollections(next);
      setError(null);
      return next;
    } catch (err) {
      setError(errorText(err));
      return [];
    } finally {
      setLoading(false);
    }
  }, []);

  const loadDocuments = useCallback(async (collectionId: string) => {
    try {
      setDocuments(await fetchKbDocuments(collectionId));
    } catch (err) {
      setError(errorText(err));
      setDocuments([]);
    }
  }, []);

  const refreshDownloads = useCallback(async () => {
    try {
      const list = await fetchDownloads();
      setDownloads(list.downloads);
    } catch {
      // Non-critical: download progress banner is best-effort.
    }
  }, []);

  useEffect(() => {
    void refreshCollections();
  }, [refreshCollections]);

  useEffect(() => {
    void refreshDownloads();
    const timer = window.setInterval(() => void refreshDownloads(), 4000);
    return () => window.clearInterval(timer);
  }, [refreshDownloads]);

  selectedIdRef.current = selectedId;

  // Reset per-collection view state; empty collections land on document import.
  useEffect(() => {
    if (!selectedId) {
      setDocuments([]);
      setDetailTab("docs");
    } else {
      const coll = collections.find((c) => c.id === selectedId);
      setDetailTab(coll && coll.document_count === 0 ? "docs" : "ask");
      void loadDocuments(selectedId);
    }
    setDocFilter("");
    setHits([]);
    setSearched(null);
    setSearchMs(null);
    setAnswer(null);
    setAskedQuery("");
    setQuestion("");
    setQuery("");
    setAskMs(null);
    setOpenCitations({});
    setOpenDoc(null);
    setChunks([]);
    chunksReq.current += 1;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [selectedId, loadDocuments]);

  useEffect(() => {
    if (embeddingModel !== "" && !embeddingModels.includes(embeddingModel)) {
      setEmbeddingModel("");
    }
  }, [embeddingModels, embeddingModel]);

  useEffect(() => {
    if (askModel !== "auto" && !models.includes(askModel)) {
      setAskModel("auto");
    }
  }, [models, askModel]);

  // Reopen the collection from the last visit, once the list is loaded.
  useEffect(() => {
    if (restoredSelection.current || loading) return;
    restoredSelection.current = true;
    const stored = localStorage.getItem("bicycle.kb.collection");
    if (stored && collections.some((collection) => collection.id === stored)) {
      setSelectedId(stored);
    }
  }, [collections, loading]);

  useEffect(() => {
    if (selectedId) localStorage.setItem("bicycle.kb.collection", selectedId);
  }, [selectedId]);

  // Elapsed timer while the (non-streaming) answer request is in flight.
  useEffect(() => {
    if (!asking) return;
    const timer = window.setInterval(() => {
      setAskElapsedMs((ms) => ms + 250);
    }, 250);
    return () => window.clearInterval(timer);
  }, [asking]);

  function commitQueue(next: PendingDoc[]) {
    queueRef.current = next;
    setQueue(next);
  }

  async function run(id: string, action: () => Promise<void>) {
    setBusy(id);
    setError(null);
    try {
      await action();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(null);
    }
  }

  const createCollection = () =>
    run("create", async () => {
      if (!name.trim()) return;
      const created = await createKbCollection(name.trim(), embeddingModel.trim());
      setName("");
      await refreshCollections();
      setSelectedId(created.id);
      notify(`集合「${created.name}」已创建（嵌入模型 ${created.embedding_model}）`, "ok");
    });

  function removeCollection(collection: KbCollection) {
    if (!confirm(`删除集合「${collection.name}」及其全部文档？`)) return;
    void run(`collection:${collection.id}`, async () => {
      await deleteKbCollection(collection.id);
      if (selectedId === collection.id) {
        setSelectedId(null);
        localStorage.removeItem("bicycle.kb.collection");
      }
      await refreshCollections();
      notify("集合已删除");
    });
  }

  function enqueue(targetCollectionId: string, docNameRaw: string, content: string) {
    const trimmed = docNameRaw.trim();
    if (!trimmed || !content.trim()) return;
    queueSeq.current += 1;
    commitQueue([
      ...queueRef.current,
      {
        id: `q${queueSeq.current}`,
        collectionId: targetCollectionId,
        name: trimmed,
        content,
        status: "pending",
      },
    ]);
  }

  async function enqueueFiles(files: FileList | null) {
    if (!selected || !files || files.length === 0) return;
    const targetId = selected.id;
    const rejected: string[] = [];
    let added = 0;
    for (const file of Array.from(files)) {
      try {
        if (!file.size) {
          rejected.push(`${file.name}（空文件）`);
          continue;
        }
        enqueue(targetId, file.name, await file.text());
        added += 1;
      } catch (err) {
        setError(errorText(err));
      }
    }
    if (added > 0) {
      setDetailTab("docs");
      notify(`已加入 ${added} 个文件到入库队列`, "ok");
    }
    if (rejected.length > 0) {
      setError(`以下文件为空，已跳过：${rejected.join("、")}`);
    }
  }

  /** Drain pending items from the queue serially (never runs twice at once). */
  async function processQueue() {
    if (uploadingRef.current) return;
    if (!queueRef.current.some((doc) => doc.status === "pending")) return;
    uploadingRef.current = true;
    cancelUploadRef.current = false;
    setUploading(true);
    setError(null);
    let done = 0;
    let failed = 0;
    let touchedSelected = false;
    try {
      while (!cancelUploadRef.current) {
        const next = queueRef.current.find((doc) => doc.status === "pending");
        if (!next) break;
        commitQueue(
          queueRef.current.map((item) =>
            item.id === next.id ? { ...item, status: "uploading", error: undefined } : item,
          ),
        );
        try {
          await addKbDocument(next.collectionId, next.name, next.content);
          done += 1;
          if (next.collectionId === selectedIdRef.current) touchedSelected = true;
          commitQueue(
            queueRef.current.map((item) =>
              item.id === next.id ? { ...item, status: "done" } : item,
            ),
          );
        } catch (err) {
          failed += 1;
          const message = errorText(err);
          commitQueue(
            queueRef.current.map((item) =>
              item.id === next.id ? { ...item, status: "error", error: message } : item,
            ),
          );
          void refreshDownloads();
        }
      }
      const cancelled = cancelUploadRef.current;
      const pendingLeft = queueRef.current.filter(
        (doc) => doc.status === "pending" || doc.status === "error",
      ).length;
      if (touchedSelected && selectedIdRef.current) {
        await loadDocuments(selectedIdRef.current);
      }
      await refreshCollections();
      // Successful rows leave the queue; failed or cancelled items stay.
      commitQueue(queueRef.current.filter((item) => item.status !== "done"));
      void refreshDownloads();
      if (done + failed > 0 || cancelled) {
        const suffix = cancelled && pendingLeft > 0 ? `（已取消剩余，${pendingLeft} 个待入库）` : "";
        notify(
          failed === 0
            ? `${done} 个文档已入库${suffix}`
            : `${done} 个成功，${failed} 个失败${suffix}`,
          failed === 0 ? "ok" : "warn",
        );
      }
    } finally {
      uploadingRef.current = false;
      setUploading(false);
      // Pick up items enqueued right as the drain loop was finishing.
      if (
        !cancelUploadRef.current &&
        queueRef.current.some((doc) => doc.status === "pending")
      ) {
        void processQueue();
      }
    }
  }

  function startUpload() {
    void processQueue();
  }

  function retryFailed() {
    commitQueue(
      queueRef.current.map((doc) =>
        doc.status === "error" ? { ...doc, status: "pending", error: undefined } : doc,
      ),
    );
    void processQueue();
  }

  function retryOne(id: string) {
    commitQueue(
      queueRef.current.map((doc) =>
        doc.id === id && doc.status === "error"
          ? { ...doc, status: "pending", error: undefined }
          : doc,
      ),
    );
    void processQueue();
  }

  function removeDocument(document: KbDocument) {
    if (!confirm(`删除文档「${document.name}」？`)) return;
    void run(`document:${document.id}`, async () => {
      await deleteKbDocument(document.id);
      if (openDoc === document.id) {
        setOpenDoc(null);
        setChunks([]);
      }
      if (selected) await loadDocuments(selected.id);
      await refreshCollections();
      notify("文档已删除");
    });
  }

  async function toggleChunks(document: KbDocument) {
    if (openDoc === document.id) {
      chunksReq.current += 1;
      setOpenDoc(null);
      setChunks([]);
      return;
    }
    const reqId = ++chunksReq.current;
    setOpenDoc(document.id);
    setChunksLoading(true);
    try {
      // Fetch every page: a single 200-item page would silently truncate
      // documents with more than 200 chunks.
      const pageSize = 200;
      const all: KbChunk[] = [];
      while (all.length < document.chunk_count && all.length < 5000) {
        const page = await fetchKbChunks(document.id, pageSize, all.length);
        all.push(...page);
        if (page.length < pageSize) break;
      }
      if (chunksReq.current === reqId) setChunks(all);
    } catch (err) {
      if (chunksReq.current === reqId) {
        setError(errorText(err));
        setChunks([]);
      }
    } finally {
      if (chunksReq.current === reqId) setChunksLoading(false);
    }
  }

  async function copyChunk(text: string) {
    try {
      await copyText(text);
      notify("片段已复制");
    } catch (err) {
      setError(errorText(err));
    }
  }

  async function search() {
    if (!selected || !query.trim() || searching) return;
    const term = query.trim();
    setSearching(true);
    setError(null);
    const started = performance.now();
    try {
      const result = await searchKb(selected.id, term, topK);
      setHits(result.hits);
      setSearched(term);
      setSearchMs(performance.now() - started);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setSearching(false);
    }
  }

  async function ask() {
    if (!selected || !question.trim() || !askModel || asking) return;
    const q = question.trim();
    setAsking(true);
    setError(null);
    setOpenCitations({});
    setAskElapsedMs(0);
    const started = performance.now();
    try {
      const result = await queryKb(selected.id, askModel, q, topK);
      setAnswer(result);
      setAskedQuery(q);
      setAskMs(performance.now() - started);
    } catch (err) {
      setError(errorText(err));
      setAnswer(null);
    } finally {
      setAsking(false);
    }
  }

  const needle = filter.trim().toLowerCase();
  const filteredCollections = needle
    ? collections.filter((collection) => collection.name.toLowerCase().includes(needle))
    : collections;

  const docNeedle = docFilter.trim().toLowerCase();
  const filteredDocuments = docNeedle
    ? documents.filter((d) => d.name.toLowerCase().includes(docNeedle))
    : documents;

  const duplicateNames = useMemo(() => {
    const counts = new Map<string, number>();
    for (const d of documents) counts.set(d.name, (counts.get(d.name) ?? 0) + 1);
    return new Set([...counts.entries()].filter(([, n]) => n > 1).map(([name]) => name));
  }, [documents]);

  const selectedQueue = useMemo(
    () => queue.filter((d) => d.collectionId === selected?.id),
    [queue, selected],
  );
  const readyCount = selectedQueue.filter((d) => d.status === "pending").length;
  const errorCount = selectedQueue.filter((d) => d.status === "error").length;
  const activeUploadName = selectedQueue.find((d) => d.status === "uploading")?.name;
  const batchTotal = selectedQueue.length;
  const batchFinished = selectedQueue.filter(
    (d) => d.status === "done" || d.status === "error",
  ).length;

  const modelJob = selected
    ? downloads.find((d) => d.model_id === selected.embedding_model)
    : undefined;
  const jobActive =
    modelJob && ["queued", "downloading", "verifying"].includes(modelJob.state);
  const jobPercent =
    modelJob && modelJob.total_bytes > 0
      ? Math.min(100, Math.round((modelJob.received_bytes / modelJob.total_bytes) * 100))
      : 0;

  const citationAllOpen =
    answer !== null &&
    answer.citations.length > 0 &&
    answer.citations.every((c) => openCitations[c.index]);

  const renderModelDownloadNotice = () => {
    if (!modelJob || (!jobActive && modelJob.state !== "failed")) return null;
    return (
      <div className="kb-model-notice">
        <div className="kb-model-notice-head">
          <Icon name={jobActive ? "download" : "alert"} size={14} />
          <strong>
            {jobActive
              ? `嵌入模型 ${modelJob.model_id} 正在下载，完成后自动加载到本地`
              : `嵌入模型 ${modelJob.model_id} 下载失败`}
          </strong>
          {jobActive && <span className="muted tiny">{jobPercent}%</span>}
          <span className="muted tiny kb-ml-auto">
            {formatBytes(modelJob.received_bytes)} / {formatBytes(modelJob.total_bytes)}
          </span>
          {jobActive ? (
            errorCount > 0 && (
              <button className="ghost small" onClick={retryFailed} disabled={uploading}>
                重试失败项
              </button>
            )
          ) : (
            <button
              className="small"
              onClick={() => {
                void startDownload(modelJob.model_id).then(refreshDownloads);
              }}
            >
              <Icon name="refresh" size={12} /> 重试下载
            </button>
          )}
        </div>
        {jobActive ? (
          <div className={`progress ${modelJob.state}`}>
            {modelJob.state === "verifying" ? (
              <div className="progress-fill" />
            ) : (
              <div className="progress-fill" style={{ width: `${jobPercent}%` }} />
            )}
          </div>
        ) : (
          modelJob.error && <span className="inline-error">{modelJob.error}</span>
        )}
      </div>
    );
  };

  return (
    <div className="kb-page">
      <div className="page-head">
        <div>
          <h3>知识库</h3>
          <p className="muted">
            PC 本地嵌入（默认 BGE-M3）· 自动按段落与句读分块 · 向量保存在本机 SQLite
          </p>
        </div>
        <button
          className="ghost small"
          onClick={() => {
            void refreshCollections();
            void refreshDownloads();
            if (selected) void loadDocuments(selected.id);
          }}
          disabled={busy !== null}
        >
          <Icon name="refresh" size={13} /> 刷新
        </button>
      </div>

      {error && (
        <div className="banner error">
          <Icon name="alert" size={15} />
          <span>{error}</span>
          <button
            className="icon-btn"
            onClick={() => setError(null)}
            title="关闭"
            style={{ marginLeft: "auto" }}
          >
            <Icon name="x" size={12} />
          </button>
        </div>
      )}

      <div className="kb-layout">
        <section className="card kb-collections">
          <div className="card-head">
            <div>
              <h3>集合</h3>
              <p className="muted">一个集合绑定一个嵌入模型</p>
            </div>
            <span className="badge">{collections.length}</span>
          </div>

          {(collections.length > 0 || filter) && (
            <div className="search-field">
              <Icon name="search" size={14} />
              <input
                className="filter"
                placeholder="筛选集合"
                value={filter}
                onChange={(event) => setFilter(event.target.value)}
              />
              {filter && (
                <button className="icon-btn" onClick={() => setFilter("")} title="清除">
                  <Icon name="x" size={12} />
                </button>
              )}
            </div>
          )}

          <div className="kb-list">
            {loading ? (
              <p className="muted">加载中…</p>
            ) : filteredCollections.length === 0 ? (
              <p className="muted">
                {collections.length === 0 ? "还没有集合，在下方创建一个。" : "没有匹配的集合。"}
              </p>
            ) : (
              filteredCollections.map((collection) => (
                <div
                  key={collection.id}
                  className={`kb-row ${selectedId === collection.id ? "on" : ""}`}
                  role="button"
                  tabIndex={0}
                  onClick={() => setSelectedId(collection.id)}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") setSelectedId(collection.id);
                  }}
                >
                  <div className="kb-row-main">
                    <span className="kb-row-name">{collection.name}</span>
                    <span className="muted tiny">{collection.embedding_model}</span>
                  </div>
                  <span className="badge" title={`${collection.document_count} 篇文档，${collection.chunk_count} 个片段`}>
                    {collection.chunk_count} 块
                  </span>
                  <button
                    className="icon-btn danger"
                    title="删除集合"
                    disabled={busy !== null}
                    onClick={(event) => {
                      event.stopPropagation();
                      removeCollection(collection);
                    }}
                  >
                    <Icon name="trash" size={13} />
                  </button>
                </div>
              ))
            )}
          </div>

          <div className="kb-create">
            <label className="field">
              <span>集合名称</span>
              <input
                placeholder="如 员工手册"
                value={name}
                onChange={(event) => setName(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key === "Enter") void createCollection();
                }}
              />
            </label>
            <label className="field">
              <span>嵌入模型</span>
              <select
                value={embeddingModel}
                onChange={(event) => setEmbeddingModel(event.target.value)}
              >
                <option value="">自动选择（默认 BGE-M3）</option>
                {embeddingModels.map((model) => (
                  <option key={model} value={model}>
                    {model}
                  </option>
                ))}
              </select>
            </label>
            <button
              className="small"
              onClick={() => void createCollection()}
              disabled={busy !== null || !name.trim()}
            >
              <Icon name="plus" size={13} /> 创建集合
            </button>
          </div>
        </section>

        {selected ? (
          <section className="card kb-detail">
            <div className="card-head">
              <div>
                <h3>{selected.name}</h3>
                <p className="muted">
                  {selected.embedding_model} · 创建于 {formatTime(selected.created_at)}
                </p>
              </div>
              <div className="kb-stat-row">
                <span className="badge">{selected.document_count} 文档</span>
                <span className="badge">{selected.chunk_count} 块</span>
              </div>
            </div>

            <div className="kb-tabs-bar">
              <div className="seg" role="tablist" aria-label="知识库详情视图">
                <button
                  className={detailTab === "ask" ? "on" : ""}
                  onClick={() => setDetailTab("ask")}
                >
                  检索与问答
                </button>
                <button
                  className={detailTab === "docs" ? "on" : ""}
                  onClick={() => setDetailTab("docs")}
                >
                  文档与入库
                  <span className="seg-count">{selected.document_count}</span>
                </button>
              </div>
              {uploading && <span className="badge kb-uploading-pill">后台入库中…</span>}
            </div>

            {renderModelDownloadNotice()}

            {detailTab === "ask" ? (
              <>
                <div className="kb-section">
                  <div className="kb-section-head">
                    <strong>智能问答</strong>
                    <span className="muted tiny">只依据该集合的检索结果回答，并给出引用</span>
                  </div>
                  <div className="kb-ask">
                    <select
                      value={askModel}
                      onChange={(event) => setAskModel(event.target.value)}
                      title="回答使用的聊天模型"
                    >
                      <option value="auto">自动路由 (auto)</option>
                      {models.map((model) => (
                        <option key={model} value={model}>
                          {model}
                        </option>
                      ))}
                    </select>
                    <textarea
                      rows={2}
                      placeholder="针对这个集合提问，如：年假有几天？（Enter 发送，Shift+Enter 换行）"
                      value={question}
                      onChange={(event) => setQuestion(event.target.value)}
                      onKeyDown={(event) => {
                        if (event.key === "Enter" && !event.shiftKey) {
                          event.preventDefault();
                          void ask();
                        }
                      }}
                    />
                    <button
                      className="small"
                      onClick={() => void ask()}
                      disabled={asking || !question.trim() || !askModel}
                    >
                      <Icon name="send" size={13} />
                      {asking ? "回答中…" : "提问"}
                    </button>
                  </div>

                  {asking && (
                    <div className="kb-answer kb-thinking">
                      <span>正在检索「{question.trim().slice(0, 40)}」并生成回答…</span>
                      <span className="muted tiny kb-ml-auto">
                        {(askElapsedMs / 1000).toFixed(1)} s
                      </span>
                      <div className="progress indeterminate kb-thinking-bar">
                        <div className="progress-fill" />
                      </div>
                    </div>
                  )}

                  {!asking && answer && (
                    <div className="kb-answer">
                      <div className="kb-answer-head">
                        <span className="badge">{answer.model}</span>
                        {answer.usage && (
                          <span className="muted tiny">
                            {answer.usage.prompt_tokens} + {answer.usage.completion_tokens} tokens
                          </span>
                        )}
                        {askMs != null && (
                          <span className="muted tiny">{(askMs / 1000).toFixed(2)} s</span>
                        )}
                        <button
                          className="icon-btn"
                          title="复制回答"
                          style={{ marginLeft: "auto" }}
                          onClick={() => void copyChunk(answer.answer)}
                        >
                          <Icon name="copy" size={12} />
                        </button>
                      </div>
                      <div className="kb-answer-body">
                        {answer.answer.trim() ? (
                          <Markdown text={answer.answer} />
                        ) : (
                          <p className="muted">没有检索到相关内容。</p>
                        )}
                      </div>
                      {answer.citations.length > 0 && (
                        <>
                          <div className="kb-citation-tools">
                            <span className="muted tiny">引用来源 ({answer.citations.length})</span>
                            <button
                              className="link tiny-btn"
                              onClick={() => {
                                const next: Record<number, boolean> = {};
                                if (!citationAllOpen) {
                                  for (const c of answer.citations) next[c.index] = true;
                                }
                                setOpenCitations(next);
                              }}
                            >
                              {citationAllOpen ? "全部收起" : "全部展开"}
                            </button>
                          </div>
                          <div className="kb-citations">
                            {answer.citations.map((citation) => {
                              const open = !!openCitations[citation.index];
                              return (
                                <div
                                  key={`${citation.index}-${citation.chunk_id}`}
                                  className="kb-citation"
                                >
                                  <button
                                    className="kb-citation-head"
                                    onClick={() =>
                                      setOpenCitations((prev) => ({
                                        ...prev,
                                        [citation.index]: !prev[citation.index],
                                      }))
                                    }
                                  >
                                    <span className="badge">
                                      [{citation.index}] {citation.document_name} · 片段{" "}
                                      {citation.chunk_index}
                                    </span>
                                    <span className="muted tiny">
                                      score {citation.score.toFixed(3)}
                                    </span>
                                    <Icon
                                      name={open ? "chevronDown" : "chevronRight"}
                                      size={12}
                                    />
                                  </button>
                                  <div
                                    className={`kb-hit-text kb-citation-preview ${open ? "full" : ""}`}
                                  >
                                    {citation.text}
                                  </div>
                                </div>
                              );
                            })}
                          </div>
                        </>
                      )}
                    </div>
                  )}
                  {!asking && !answer && (
                    <p className="muted tiny">
                      {askedQuery ? "本次未生成回答。" : "提示：先在「文档与入库」上传文档，再回来提问。"}
                    </p>
                  )}
                </div>

                <div className="kb-section">
                  <div className="kb-section-head">
                    <strong>检索预览</strong>
                    <span className="muted tiny">混合检索 + 短语重排</span>
                    {searched !== null && (
                      <span className="muted tiny">
                        {hits.length} 个结果{searchMs != null ? ` · ${Math.round(searchMs)} ms` : ""}
                        {query.trim() !== searched && ` · 对应「${searched.slice(0, 20)}」`}
                      </span>
                    )}
                    <label className="kb-topk-field muted tiny">
                      top
                      <select
                        className="kb-topk"
                        value={topK}
                        onChange={(event) => setTopK(Number(event.target.value))}
                      >
                        {Array.from({ length: 12 }, (_, index) => index + 1).map((k) => (
                          <option key={k} value={k}>
                            {k}
                          </option>
                        ))}
                      </select>
                    </label>
                  </div>
                  <div className="kb-search">
                    <input
                      placeholder="输入一个问题，看看会召回哪些片段"
                      value={query}
                      onChange={(event) => setQuery(event.target.value)}
                      onKeyDown={(event) => {
                        if (event.key === "Enter") void search();
                      }}
                    />
                    <button
                      className="small"
                      onClick={() => void search()}
                      disabled={searching || !query.trim()}
                    >
                      <Icon name="search" size={13} /> {searching ? "检索中…" : "检索"}
                    </button>
                  </div>
                  <div className="kb-hits">
                    {hits.map((hit, index) => (
                      <div key={hit.chunk_id} className="kb-hit">
                        <div className="kb-hit-head">
                          <span className="badge">
                            [{index + 1}] {hit.document_name} · 片段 {hit.chunk_index}
                          </span>
                          <span className="kb-score">
                            <span
                              style={{
                                width: `${Math.min(Math.max(hit.score, 0), 1) * 100}%`,
                              }}
                            />
                          </span>
                          <span className="muted tiny">{hit.score.toFixed(3)}</span>
                          <button
                            className="icon-btn"
                            title="复制片段"
                            onClick={() => void copyChunk(hit.text)}
                          >
                            <Icon name="copy" size={12} />
                          </button>
                        </div>
                        <div className="kb-hit-text">
                          {searched ? highlightText(hit.text, searched) : hit.text}
                        </div>
                      </div>
                    ))}
                    {searched !== null && hits.length === 0 && !searching && (
                      <p className="muted">「{searched}」没有召回到片段。</p>
                    )}
                    {searched === null && (
                      <p className="muted tiny">输入关键词或问题做纯检索测试，不调用聊天模型。</p>
                    )}
                  </div>
                </div>
              </>
            ) : (
              <div className="kb-section">
                <div className="kb-section-head">
                  <strong>入库文档</strong>
                  <span className="muted tiny">支持拖拽文件或粘贴文本</span>
                  <button
                    className="ghost small"
                    onClick={() => fileRef.current?.click()}
                    disabled={uploading}
                  >
                    <Icon name="file" size={13} /> 选择文件
                  </button>
                  <input
                    ref={fileRef}
                    type="file"
                    hidden
                    multiple
                    accept={ACCEPTED}
                    onChange={(event) => {
                      void enqueueFiles(event.target.files);
                      event.target.value = "";
                    }}
                  />
                </div>

                <div
                  className={`kb-dropzone kb-upload ${draggingFiles ? "dragover" : ""}`}
                  onDragEnter={(event) => {
                    if (!event.dataTransfer.types.includes("Files")) return;
                    event.preventDefault();
                    dragDepth.current += 1;
                    setDraggingFiles(true);
                  }}
                  onDragOver={(event) => {
                    if (!event.dataTransfer.types.includes("Files")) return;
                    event.preventDefault();
                    event.dataTransfer.dropEffect = "copy";
                  }}
                  onDragLeave={() => {
                    dragDepth.current = Math.max(0, dragDepth.current - 1);
                    if (dragDepth.current === 0) setDraggingFiles(false);
                  }}
                  onDrop={(event) => {
                    event.preventDefault();
                    dragDepth.current = 0;
                    setDraggingFiles(false);
                    void enqueueFiles(event.dataTransfer.files);
                  }}
                >
                  {draggingFiles && (
                    <div className="kb-drop-overlay">
                      <Icon name="download" size={20} />
                      松开鼠标，把文件加入「{selected.name}」的入库队列
                    </div>
                  )}
                  <input
                    placeholder="文档名，如 员工手册.md"
                    value={docName}
                    onChange={(event) => setDocName(event.target.value)}
                  />
                  {docName.trim() && duplicateNames.has(docName.trim()) && (
                    <span className="muted tiny">
                      集合中已有同名文档，继续入库会新增一份副本。
                    </span>
                  )}
                  <textarea
                    placeholder="粘贴文本 / Markdown，或把文件拖到这块区域（可多选）…"
                    value={docContent}
                    onChange={(event) => setDocContent(event.target.value)}
                  />
                  <div className="kb-upload-foot">
                    <span className="muted tiny">
                      {docContent.length} 字符 · 预计约 {estimateChunks(docContent.length)} 个片段
                    </span>
                    <div className="kb-upload-actions">
                      <button
                        className="ghost small"
                        onClick={() => {
                          if (!selected) return;
                          enqueue(selected.id, docName, docContent);
                          setDocName("");
                          setDocContent("");
                        }}
                        disabled={!docName.trim() || !docContent.trim()}
                      >
                        <Icon name="plus" size={13} /> 加入队列
                      </button>
                      <button
                        className="small"
                        onClick={() => {
                          if (!selected || !docName.trim() || !docContent.trim()) return;
                          enqueue(selected.id, docName, docContent);
                          setDocName("");
                          setDocContent("");
                          void processQueue();
                        }}
                        disabled={!docName.trim() || !docContent.trim()}
                      >
                        <Icon name="send" size={13} /> 立即入库
                      </button>
                    </div>
                  </div>
                </div>

                {selectedQueue.length > 0 && (
                  <div className="kb-queue">
                    {uploading && batchTotal > 0 && (
                      <div className="kb-progress-line">
                        <span className="muted tiny">
                          {batchFinished}/{batchTotal} 已完成
                        </span>
                        <div className="progress">
                          <div
                            className="progress-fill"
                            style={{ width: `${(batchFinished / batchTotal) * 100}%` }}
                          />
                        </div>
                      </div>
                    )}
                    {activeUploadName && (
                      <span className="muted tiny">正在嵌入：{activeUploadName}</span>
                    )}
                    {selectedQueue.map((doc) => (
                      <div key={doc.id} className="kb-queue-item">
                        <div className={`kb-queue-row ${doc.status}`}>
                          <Icon name="file" size={12} />
                          <span className="kb-queue-name" title={doc.name}>
                            {doc.name}
                          </span>
                          <span className="muted tiny">
                            {doc.content.length} 字符 · 约 {estimateChunks(doc.content.length)} 块
                          </span>
                          <span
                            className={`badge ${
                              doc.status === "error"
                                ? "danger"
                                : doc.status === "done"
                                  ? "ok"
                                  : ""
                            }`}
                          >
                            {doc.status === "pending"
                              ? "待入库"
                              : doc.status === "uploading"
                                ? "嵌入中"
                                : doc.status === "done"
                                  ? "已完成"
                                  : "失败"}
                          </span>
                          {doc.status === "error" && (
                            <button
                              className="ghost small"
                              disabled={uploading}
                              onClick={() => retryOne(doc.id)}
                            >
                              重试
                            </button>
                          )}
                          <button
                            className="icon-btn"
                            title="移除"
                            disabled={doc.status === "uploading"}
                            onClick={() =>
                              commitQueue(
                                queueRef.current.filter((item) => item.id !== doc.id),
                              )
                            }
                          >
                            <Icon name="x" size={11} />
                          </button>
                        </div>
                        {doc.error && <div className="kb-queue-error tiny">{doc.error}</div>}
                      </div>
                    ))}
                    <div className="kb-queue-foot">
                      <span className="muted tiny">
                        {readyCount} 个待入库{errorCount > 0 ? ` · ${errorCount} 个失败` : ""}
                      </span>
                      {uploading && (
                        <button
                          className="ghost small"
                          onClick={() => {
                            cancelUploadRef.current = true;
                          }}
                        >
                          <Icon name="stop" size={12} /> 取消剩余
                        </button>
                      )}
                      <button
                        className="ghost small"
                        onClick={() => commitQueue([])}
                        disabled={uploading}
                      >
                        清空
                      </button>
                      {errorCount > 0 && !uploading && (
                        <button className="ghost small" onClick={retryFailed}>
                          重试失败 ({errorCount})
                        </button>
                      )}
                      <button
                        className="small"
                        onClick={startUpload}
                        disabled={uploading || readyCount === 0}
                      >
                        <Icon name="plus" size={13} />
                        {uploading ? "入库中…" : readyCount > 0 ? `入库队列 (${readyCount})` : "全部入库"}
                      </button>
                    </div>
                  </div>
                )}

                <div className="kb-doc-list-block">
                  <div className="kb-section-head">
                    <strong>已入库文档</strong>
                    <span className="muted tiny">按入库时间倒序</span>
                    {documents.length > 3 && (
                      <input
                        className="kb-doc-filter"
                        placeholder="筛选文档名…"
                        value={docFilter}
                        onChange={(event) => setDocFilter(event.target.value)}
                      />
                    )}
                  </div>
                  {documents.length === 0 ? (
                    <p className="muted">
                      这个集合还没有文档。选择文件或粘贴文本后，入库时会自动在本机启动嵌入模型。
                    </p>
                  ) : filteredDocuments.length === 0 ? (
                    <p className="muted">没有名称匹配的文档。</p>
                  ) : (
                    <div className="kb-list">
                      {filteredDocuments.map((document) => (
                        <div key={document.id}>
                          <div className="kb-row" onClick={() => void toggleChunks(document)}>
                            <span className="kb-caret">
                              <Icon
                                name={
                                  openDoc === document.id ? "chevronDown" : "chevronRight"
                                }
                                size={12}
                              />
                            </span>
                            <div className="kb-row-main">
                              <span className="kb-row-name">{document.name}</span>
                              <span className="muted tiny">
                                {formatTime(document.created_at)}
                                {duplicateNames.has(document.name) ? " · 存在同名文档" : ""}
                              </span>
                            </div>
                            <span className="badge">{document.chunk_count} 块</span>
                            <button
                              className="icon-btn danger"
                              title="删除文档"
                              disabled={busy !== null}
                              onClick={(event) => {
                                event.stopPropagation();
                                removeDocument(document);
                              }}
                            >
                              <Icon name="trash" size={13} />
                            </button>
                          </div>
                          {openDoc === document.id && (
                            <div className="kb-chunks">
                              {chunksLoading ? (
                                <p className="muted">加载片段…</p>
                              ) : chunks.length === 0 ? (
                                <p className="muted">没有片段。</p>
                              ) : (
                                <>
                                  {document.chunk_count > chunks.length && (
                                    <p className="muted tiny">
                                      已显示 {chunks.length} / {document.chunk_count} 个片段
                                    </p>
                                  )}
                                  {chunks.map((chunk) => (
                                    <div key={chunk.id} className="kb-chunk">
                                      <div className="kb-chunk-head">
                                        <span className="badge">片段 {chunk.chunk_index}</span>
                                        <span className="muted tiny">{chunk.dims} 维</span>
                                        <button
                                          className="icon-btn"
                                          title="复制片段"
                                          onClick={() => void copyChunk(chunk.text)}
                                        >
                                          <Icon name="copy" size={12} />
                                        </button>
                                      </div>
                                      <div className="kb-hit-text">{chunk.text}</div>
                                    </div>
                                  ))}
                                </>
                              )}
                            </div>
                          )}
                        </div>
                      ))}
                    </div>
                  )}
                </div>
              </div>
            )}
          </section>
        ) : (
          <section className="card empty">
            <span className="empty-icon">
              <Icon name="layers" size={20} />
            </span>
            <h2>选择一个知识库集合</h2>
            <p className="muted">
              左侧选择集合后可导入文档并提问；新建集合会自动绑定默认嵌入模型 BGE-M3。
            </p>
          </section>
        )}
      </div>
    </div>
  );
}
