import { useCallback, useEffect, useState } from "react";
import type { CSSProperties } from "react";

import {
  addKbDocument,
  createKbCollection,
  deleteKbCollection,
  deleteKbDocument,
  fetchKbCollections,
  fetchKbDocuments,
  searchKb,
} from "../api";
import type { KbChunkHit, KbCollection, KbDocument } from "../types";
import { Icon } from "./Icon";

const card: CSSProperties = {
  border: "1px solid rgba(127,127,127,.25)",
  borderRadius: 10,
  padding: 14,
};
const row: CSSProperties = {
  display: "flex",
  gap: 8,
  alignItems: "center",
  flexWrap: "wrap",
};
const input: CSSProperties = {
  padding: "6px 8px",
  borderRadius: 6,
  border: "1px solid rgba(127,127,127,.35)",
  background: "transparent",
  color: "inherit",
  flex: 1,
  minWidth: 140,
};
const button: CSSProperties = {
  display: "inline-flex",
  gap: 6,
  alignItems: "center",
  padding: "6px 10px",
  borderRadius: 6,
  border: "1px solid rgba(127,127,127,.35)",
  background: "transparent",
  color: "inherit",
  cursor: "pointer",
};
const muted: CSSProperties = { opacity: 0.65, fontSize: 12 };
const errorStyle: CSSProperties = { color: "#e5484d", fontSize: 13, marginTop: 8 };

function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

export function Knowledge({ models }: { models: string[] }) {
  const [collections, setCollections] = useState<KbCollection[]>([]);
  const [selected, setSelected] = useState<KbCollection | null>(null);
  const [documents, setDocuments] = useState<KbDocument[]>([]);
  const [name, setName] = useState("");
  const [embeddingModel, setEmbeddingModel] = useState(models[0] ?? "");
  const [docName, setDocName] = useState("");
  const [docContent, setDocContent] = useState("");
  const [query, setQuery] = useState("");
  const [hits, setHits] = useState<KbChunkHit[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const refreshCollections = useCallback(async () => {
    try {
      setCollections(await fetchKbCollections());
    } catch (err) {
      setError(errorText(err));
    }
  }, []);

  useEffect(() => {
    void refreshCollections();
  }, [refreshCollections]);

  useEffect(() => {
    if (!embeddingModel && models.length > 0) setEmbeddingModel(models[0]);
  }, [models, embeddingModel]);

  const loadDocuments = useCallback(async (collection: KbCollection) => {
    setSelected(collection);
    setHits([]);
    setQuery("");
    try {
      setDocuments(await fetchKbDocuments(collection.id));
    } catch (err) {
      setError(errorText(err));
    }
  }, []);

  const run = async (action: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try {
      await action();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  const createCollection = () =>
    run(async () => {
      if (!name.trim() || !embeddingModel.trim()) return;
      const created = await createKbCollection(name.trim(), embeddingModel.trim());
      setName("");
      await refreshCollections();
      await loadDocuments(created);
    });

  const upload = () =>
    run(async () => {
      if (!selected || !docName.trim() || !docContent.trim()) return;
      await addKbDocument(selected.id, docName.trim(), docContent);
      setDocName("");
      setDocContent("");
      await loadDocuments(selected);
      await refreshCollections();
    });

  const search = () =>
    run(async () => {
      if (!selected || !query.trim()) return;
      setHits((await searchKb(selected.id, query)).hits);
    });

  return (
    <div
      style={{
        display: "grid",
        gridTemplateColumns: "minmax(240px, 1fr) 2fr",
        gap: 16,
        alignItems: "start",
      }}
    >
      <section style={card}>
        <div style={row}>
          <strong>集合</strong>
          <span style={{ ...muted, marginLeft: "auto" }}>{collections.length}</span>
        </div>
        {collections.map((collection) => (
          <div
            key={collection.id}
            style={{
              ...row,
              padding: "8px 0",
              borderTop: "1px solid rgba(127,127,127,.15)",
              cursor: "pointer",
              fontWeight: selected?.id === collection.id ? 600 : 400,
            }}
            onClick={() => void loadDocuments(collection)}
          >
            <span style={{ flex: 1 }}>{collection.name}</span>
            <span style={muted}>
              {collection.document_count} 文档 / {collection.chunk_count} 块
            </span>
            <button
              style={button}
              title="删除集合"
              onClick={(event) => {
                event.stopPropagation();
                if (!confirm(`删除集合「${collection.name}」及其全部文档？`)) return;
                void run(async () => {
                  await deleteKbCollection(collection.id);
                  if (selected?.id === collection.id) {
                    setSelected(null);
                    setDocuments([]);
                    setHits([]);
                  }
                  await refreshCollections();
                });
              }}
            >
              <Icon name="trash" size={14} />
            </button>
          </div>
        ))}
        {collections.length === 0 && <p style={muted}>还没有集合，先创建一个。</p>}

        <div style={{ ...row, marginTop: 10 }}>
          <input
            style={input}
            placeholder="集合名称，如 员工手册"
            value={name}
            onChange={(event) => setName(event.target.value)}
          />
        </div>
        <div style={{ ...row, marginTop: 8 }}>
          <input
            style={input}
            placeholder="嵌入模型 id"
            value={embeddingModel}
            list="kb-embedding-models"
            onChange={(event) => setEmbeddingModel(event.target.value)}
          />
          <datalist id="kb-embedding-models">
            {models.map((model) => (
              <option key={model} value={model} />
            ))}
          </datalist>
          <button style={button} disabled={busy} onClick={() => void createCollection()}>
            <Icon name="plus" size={14} /> 创建
          </button>
        </div>
      </section>

      <section style={card}>
        {selected ? (
          <>
            <div style={row}>
              <strong>{selected.name}</strong>
              <span style={muted}>{selected.embedding_model}</span>
            </div>

            <div style={{ marginTop: 10 }}>
              {documents.map((document) => (
                <div key={document.id} style={{ ...row, padding: "5px 0" }}>
                  <span style={{ flex: 1 }}>{document.name}</span>
                  <span style={muted}>{document.chunk_count} 块</span>
                  <button
                    style={button}
                    title="删除文档"
                    onClick={() =>
                      void run(async () => {
                        if (!confirm(`删除文档「${document.name}」？`)) return;
                        await deleteKbDocument(document.id);
                        await loadDocuments(selected);
                        await refreshCollections();
                      })
                    }
                  >
                    <Icon name="trash" size={14} />
                  </button>
                </div>
              ))}
              {documents.length === 0 && <p style={muted}>这个集合还没有文档。</p>}
            </div>

            <div style={{ marginTop: 12 }}>
              <div style={{ ...row, marginBottom: 6 }}>
                <input
                  style={input}
                  placeholder="文档名，如 员工手册.md"
                  value={docName}
                  onChange={(event) => setDocName(event.target.value)}
                />
                <button style={button} disabled={busy} onClick={() => void upload()}>
                  <Icon name="plus" size={14} /> 入库
                </button>
              </div>
              <textarea
                style={{ ...input, width: "100%", minHeight: 90, resize: "vertical" }}
                placeholder="粘贴纯文本或 Markdown 内容…"
                value={docContent}
                onChange={(event) => setDocContent(event.target.value)}
              />
            </div>

            <div style={{ ...row, marginTop: 12 }}>
              <input
                style={input}
                placeholder="检索预览：输入一个问题"
                value={query}
                onChange={(event) => setQuery(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key === "Enter") void search();
                }}
              />
              <button style={button} disabled={busy} onClick={() => void search()}>
                <Icon name="search" size={14} /> 检索
              </button>
            </div>
            <div style={{ marginTop: 8 }}>
              {hits.map((hit, index) => (
                <div
                  key={hit.chunk_id}
                  style={{
                    borderTop: "1px solid rgba(127,127,127,.15)",
                    padding: "8px 0",
                  }}
                >
                  <div style={{ ...muted, marginBottom: 4 }}>
                    [{index + 1}] {hit.document_name} · 片段 {hit.chunk_index} · score{" "}
                    {hit.score.toFixed(3)}
                  </div>
                  <div style={{ whiteSpace: "pre-wrap", fontSize: 13 }}>{hit.text}</div>
                </div>
              ))}
            </div>
          </>
        ) : (
          <p style={muted}>选择左侧集合后管理文档、预览检索结果。</p>
        )}
        {error && <p style={errorStyle}>{error}</p>}
      </section>
    </div>
  );
}
