import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { copyText } from "../clipboard";
import {
  addKbDocument,
  createKbCollection,
  deleteKbCollection,
  deleteKbDocument,
  fetchKbChunks,
  fetchKbCollections,
  fetchKbDocuments,
  queryKb,
  searchKb,
} from "../api";
import type {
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

/** One document waiting to be embedded and stored. */
interface PendingDoc {
  id: string;
  name: string;
  content: string;
  status: "pending" | "uploading" | "done" | "error";
  error?: string;
}

function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function formatTime(ms: number): string {
  return ms ? new Date(ms).toLocaleString() : "—";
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
  const [documents, setDocuments] = useState<KbDocument[]>([]);
  const [filter, setFilter] = useState("");
  const [name, setName] = useState("");
  const [embeddingModel, setEmbeddingModel] = useState(embeddingModels[0] ?? "");
  const [docName, setDocName] = useState("");
  const [docContent, setDocContent] = useState("");
  /** Documents queued for ingestion, uploaded one by one. */
  const [queue, setQueue] = useState<PendingDoc[]>([]);
  const [uploading, setUploading] = useState(false);
  const queueSeq = useRef(0);
  const [query, setQuery] = useState("");
  const [hits, setHits] = useState<KbChunkHit[]>([]);
  /** Query behind the current hits; `null` before the first search. */
  const [searched, setSearched] = useState<string | null>(null);
  const [topK, setTopK] = useState(4);
  /** Citation-backed Q&A over the selected collection. */
  const [askModel, setAskModel] = useState(models[0] ?? "");
  const [question, setQuestion] = useState("");
  const [answer, setAnswer] = useState<KbQueryResponse | null>(null);
  const [asking, setAsking] = useState(false);
  const [askMs, setAskMs] = useState<number | null>(null);
  const [openCitation, setOpenCitation] = useState<number | null>(null);
  /** Document whose stored chunks are expanded, and those chunks. */
  const [openDoc, setOpenDoc] = useState<string | null>(null);
  const [chunks, setChunks] = useState<KbChunk[]>([]);
  const [chunksLoading, setChunksLoading] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const notify = useToast();
  const fileRef = useRef<HTMLInputElement>(null);
  const restoredSelection = useRef(false);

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

  useEffect(() => {
    void refreshCollections();
  }, [refreshCollections]);

  // A new collection resets the search preview and loads its documents.
  useEffect(() => {
    if (selectedId) void loadDocuments(selectedId);
    else setDocuments([]);
    setHits([]);
    setSearched(null);
    setAnswer(null);
    setQuestion("");
    setAskMs(null);
    setOpenCitation(null);
  }, [selectedId, loadDocuments]);

  useEffect(() => {
    if (!embeddingModels.includes(embeddingModel)) {
      setEmbeddingModel(embeddingModels[0] ?? "");
    }
  }, [embeddingModels, embeddingModel]);

  useEffect(() => {
    if (!askModel && models.length > 0) setAskModel(models[0]);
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

  // Collapsing or switching collections closes the chunk viewer.
  useEffect(() => {
    setOpenDoc(null);
    setChunks([]);
  }, [selectedId]);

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
      if (!name.trim() || !embeddingModel.trim()) return;
      const created = await createKbCollection(name.trim(), embeddingModel.trim());
      setName("");
      await refreshCollections();
      setSelectedId(created.id);
      notify(`集合「${created.name}」已创建`, "ok");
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

  function enqueue(name: string, content: string) {
    if (!name.trim() || !content.trim()) return;
    queueSeq.current += 1;
    setQueue((prev) => [
      ...prev,
      {
        id: `q${queueSeq.current}`,
        name: name.trim(),
        content,
        status: "pending",
      },
    ]);
  }

  async function enqueueFiles(files: FileList | null) {
    if (!files || files.length === 0) return;
    for (const file of Array.from(files)) {
      try {
        enqueue(file.name, await file.text());
      } catch (err) {
        setError(errorText(err));
      }
    }
  }

  async function uploadQueue() {
    if (!selected || uploading) return;
    const collectionId = selected.id;
    const pending = queue.filter(
      (doc) => doc.status === "pending" || doc.status === "error",
    );
    if (pending.length === 0) return;
    setUploading(true);
    setBusy("upload");
    setError(null);
    let done = 0;
    let failed = 0;
    for (const doc of pending) {
      setQueue((prev) =>
        prev.map((item) =>
          item.id === doc.id
            ? { ...item, status: "uploading", error: undefined }
            : item,
        ),
      );
      try {
        await addKbDocument(collectionId, doc.name, doc.content);
        done += 1;
        setQueue((prev) =>
          prev.map((item) =>
            item.id === doc.id ? { ...item, status: "done" } : item,
          ),
        );
      } catch (err) {
        failed += 1;
        const message = errorText(err);
        setQueue((prev) =>
          prev.map((item) =>
            item.id === doc.id
              ? { ...item, status: "error", error: message }
              : item,
          ),
        );
      }
    }
    await loadDocuments(collectionId);
    await refreshCollections();
    // Successful rows leave the queue; failures stay for a retry.
    setQueue((prev) => prev.filter((item) => item.status !== "done"));
    setUploading(false);
    setBusy(null);
    notify(
      failed === 0 ? `${done} 个文档已入库` : `${done} 个成功，${failed} 个失败`,
      failed === 0 ? "ok" : "warn",
    );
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
      setOpenDoc(null);
      setChunks([]);
      return;
    }
    setOpenDoc(document.id);
    setChunksLoading(true);
    try {
      setChunks(await fetchKbChunks(document.id));
    } catch (err) {
      setError(errorText(err));
      setChunks([]);
    } finally {
      setChunksLoading(false);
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

  const search = () =>
    run("search", async () => {
      if (!selected || !query.trim()) return;
      const result = await searchKb(selected.id, query.trim(), topK);
      setHits(result.hits);
      setSearched(query.trim());
    });

  async function ask() {
    if (!selected || !question.trim() || !askModel) return;
    setAsking(true);
    setError(null);
    setOpenCitation(null);
    const started = performance.now();
    try {
      setAnswer(await queryKb(selected.id, askModel, question.trim(), topK));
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

  return (
    <div className="kb-page">
      <div className="page-head">
        <div>
          <h3>知识库</h3>
          <p className="muted">
            文档在 PC 端切块、由手机嵌入；检索后带引用回答。集合、文档与向量都保存在本机。
          </p>
        </div>
        <button
          className="ghost small"
          onClick={() => void refreshCollections()}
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
                {collections.length === 0 ? "还没有集合，先创建一个。" : "没有匹配的集合。"}
              </p>
            ) : (
              filteredCollections.map((collection) => (
                <div
                  key={collection.id}
                  className={`kb-row ${selectedId === collection.id ? "on" : ""}`}
                  onClick={() => setSelectedId(collection.id)}
                >
                  <div className="kb-row-main">
                    <span className="kb-row-name">{collection.name}</span>
                    <span className="muted tiny">{collection.embedding_model}</span>
                  </div>
                  <span className="badge">
                    {collection.document_count} 文档 · {collection.chunk_count} 块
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
                {embeddingModels.length === 0 && (
                  <option value="">没有可用嵌入模型</option>
                )}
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
              disabled={busy !== null || !name.trim() || !embeddingModel.trim()}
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

            <div className="kb-section">
              <div className="kb-section-head">
                <strong>问答</strong>
                <span className="muted tiny">只依据该集合的检索结果回答，并给出引用</span>
              </div>
              <div className="kb-ask">
                <select
                  value={askModel}
                  onChange={(event) => setAskModel(event.target.value)}
                  title="回答使用的聊天模型"
                >
                  {models.length === 0 && <option value="">没有可用模型</option>}
                  {models.map((model) => (
                    <option key={model} value={model}>
                      {model}
                    </option>
                  ))}
                </select>
                <input
                  placeholder="针对这个集合提问，如：年假有几天？"
                  value={question}
                  onChange={(event) => setQuestion(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") void ask();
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
              {answer && (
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
                    <div className="kb-citations">
                      {answer.citations.map((citation) => (
                        <div
                          key={`${citation.index}-${citation.chunk_id}`}
                          className="kb-citation"
                        >
                          <button
                            className="kb-citation-head"
                            onClick={() =>
                              setOpenCitation(
                                openCitation === citation.index ? null : citation.index,
                              )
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
                              name={
                                openCitation === citation.index
                                  ? "chevronDown"
                                  : "chevronRight"
                              }
                              size={12}
                            />
                          </button>
                          {openCitation === citation.index && (
                            <div className="kb-hit-text">{citation.text}</div>
                          )}
                        </div>
                      ))}
                    </div>
                  )}
                </div>
              )}
            </div>

            <div className="kb-section">
              <div className="kb-section-head">
                <strong>文档</strong>
                <span className="muted tiny">按入库时间倒序</span>
              </div>
              {documents.length === 0 ? (
                <p className="muted">这个集合还没有文档。</p>
              ) : (
                <div className="kb-list">
                  {documents.map((document) => (
                    <div key={document.id}>
                      <div className="kb-row" onClick={() => void toggleChunks(document)}>
                        <span className="kb-caret">
                          <Icon
                            name={openDoc === document.id ? "chevronDown" : "chevronRight"}
                            size={12}
                          />
                        </span>
                        <div className="kb-row-main">
                          <span className="kb-row-name">{document.name}</span>
                          <span className="muted tiny">{formatTime(document.created_at)}</span>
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
                            chunks.map((chunk) => (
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
                            ))
                          )}
                        </div>
                      )}
                    </div>
                  ))}
                </div>
              )}
            </div>

            <div className="kb-section">
              <div className="kb-section-head">
                <strong>入库文档</strong>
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
              <div className="kb-upload">
                <input
                  placeholder="文档名，如 员工手册.md"
                  value={docName}
                  onChange={(event) => setDocName(event.target.value)}
                />
                <textarea
                  placeholder="粘贴文本 / Markdown，或把文件拖到这里（可多选）…"
                  value={docContent}
                  onChange={(event) => setDocContent(event.target.value)}
                  onDragOver={(event) => event.preventDefault()}
                  onDrop={(event) => {
                    event.preventDefault();
                    void enqueueFiles(event.dataTransfer.files);
                  }}
                />
                <div className="kb-upload-foot">
                  <span className="muted tiny">{docContent.length} 字符</span>
                  <button
                    className="small"
                    onClick={() => {
                      enqueue(docName, docContent);
                      setDocName("");
                      setDocContent("");
                    }}
                    disabled={uploading || !docName.trim() || !docContent.trim()}
                  >
                    <Icon name="plus" size={13} /> 加入队列
                  </button>
                </div>
              </div>

              {queue.length > 0 && (
                <div className="kb-queue">
                  {queue.map((doc) => (
                    <div key={doc.id} className={`kb-queue-row ${doc.status}`}>
                      <Icon name="file" size={12} />
                      <span className="kb-queue-name" title={doc.name}>
                        {doc.name}
                      </span>
                      <span className="muted tiny">{doc.content.length} 字符</span>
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
                            ? "入库中"
                            : doc.status === "done"
                              ? "已完成"
                              : "失败"}
                      </span>
                      <button
                        className="icon-btn"
                        title="移除"
                        disabled={doc.status === "uploading"}
                        onClick={() =>
                          setQueue((prev) => prev.filter((item) => item.id !== doc.id))
                        }
                      >
                        <Icon name="x" size={11} />
                      </button>
                      {doc.error && (
                        <span className="kb-queue-error tiny">{doc.error}</span>
                      )}
                    </div>
                  ))}
                  <div className="kb-queue-foot">
                    <span className="muted tiny">
                      {
                        queue.filter(
                          (doc) => doc.status === "pending" || doc.status === "error",
                        ).length
                      }{" "}
                      个待入库
                    </span>
                    <button
                      className="ghost small"
                      onClick={() => setQueue([])}
                      disabled={uploading}
                    >
                      清空
                    </button>
                    <button
                      className="small"
                      onClick={() => void uploadQueue()}
                      disabled={
                        uploading ||
                        !queue.some(
                          (doc) => doc.status === "pending" || doc.status === "error",
                        )
                      }
                    >
                      <Icon name="plus" size={13} />
                      {uploading ? "入库中…" : "全部入库"}
                    </button>
                  </div>
                </div>
              )}
            </div>

            <div className="kb-section">
              <div className="kb-section-head">
                <strong>检索预览</strong>
                <span className="muted tiny">混合检索 + 短语重排</span>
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
                  disabled={busy !== null || !query.trim()}
                >
                  <Icon name="search" size={13} /> 检索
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
                    <div className="kb-hit-text">{hit.text}</div>
                  </div>
                ))}
                {searched !== null && hits.length === 0 && (
                  <p className="muted">「{searched}」没有召回到片段。</p>
                )}
              </div>
            </div>
          </section>
        ) : (
          <section className="card empty">
            <span className="empty-icon">
              <Icon name="models" size={20} />
            </span>
            <h2>选择一个知识库集合</h2>
            <p className="muted">左侧选择集合后，可以管理文档、入库新文档并预览检索结果。</p>
          </section>
        )}
      </div>
    </div>
  );
}
