import { useEffect, useRef, useState } from "react";

import { deleteWorkerModel, setWorkerSampling, streamSync, switchModel, unloadModel } from "../api";
import { GenerationPanel } from "./chat/GenerationPanel";
import { Icon } from "./Icon";
import { useToast } from "./Toast";
import type { GenerationSettings, ModelView, SyncView, WorkerView } from "../types";

const GB = 1024 ** 3;

function formatBytes(bytes: number): string {
  if (bytes >= GB) return `${(bytes / GB).toFixed(2)} GB`;
  return `${(bytes / 1024 ** 2).toFixed(1)} MB`;
}

function percent(received: number, total: number): number {
  if (total === 0) return 0;
  return Math.min(100, Math.round((received / total) * 100));
}

const PHASE_LABEL: Record<string, string> = {
  downloading: "下载中",
  verifying: "校验中",
  done: "完成",
  failed: "失败",
};

/**
 * Model management for one connected device: load/switch/unload, delete from
 * the phone and push a model from the PC repository. Lives inside the
 * expandable device row on the devices page.
 */
export function DevicePanel({
  worker,
  models,
  onChanged,
}: {
  worker: WorkerView;
  models: ModelView[];
  onChanged: () => Promise<void>;
}) {
  const [selected, setSelected] = useState(worker.installed_models[0] ?? "");
  const [syncTarget, setSyncTarget] = useState("");
  const [busy, setBusy] = useState<"switch" | "unload" | "delete" | null>(null);
  const [sampling, setSampling] = useState<GenerationSettings>(() => ({
    ...(worker.sampling_overrides ?? {}),
  }));
  const [samplingDirty, setSamplingDirty] = useState(false);
  const [savingSampling, setSavingSampling] = useState(false);
  const [sync, setSync] = useState<SyncView | null>(null);
  const [error, setError] = useState<string | null>(null);
  const syncAbort = useRef<AbortController | null>(null);
  const notify = useToast();

  // Reset the editor only when switching to another device item; polling
  // refreshes of `worker` must not clobber values being typed.
  useEffect(() => {
    setSampling({ ...(worker.sampling_overrides ?? {}) });
    setSamplingDirty(false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [worker.device_id]);

  async function saveSampling(reset = false) {
    setSavingSampling(true);
    setError(null);
    try {
      const payload = reset ? {} : sampling;
      await setWorkerSampling(worker.device_id, payload);
      setSampling({ ...payload });
      setSamplingDirty(false);
      notify(
        reset
          ? `已恢复 ${worker.name} 的设备默认采样参数`
          : `已保存 ${worker.name} 的默认采样参数`,
        "ok",
      );
      await onChanged();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setSavingSampling(false);
    }
  }

  const available = models.filter((model) => !worker.installed_models.includes(model.id));

  useEffect(() => {
    if (!worker.installed_models.includes(selected)) {
      setSelected(worker.installed_models[0] ?? "");
    }
  }, [worker.installed_models, selected]);

  useEffect(() => {
    if (!available.some((model) => model.id === syncTarget)) {
      setSyncTarget(available[0]?.id ?? "");
    }
  }, [available, syncTarget]);

  async function run(action: "switch" | "unload" | "delete") {
    setBusy(action);
    setError(null);
    try {
      const outcome =
        action === "switch"
          ? await switchModel(worker.device_id, selected)
          : action === "unload"
            ? await unloadModel(worker.device_id)
            : await deleteWorkerModel(worker.device_id, selected);
      if (outcome.state === "failed") {
        setError(outcome.error || "操作失败");
      } else {
        notify(
          action === "switch"
            ? `已在 ${worker.name} 上加载 ${selected}`
            : action === "unload"
              ? `已卸载 ${worker.name} 上的模型`
              : `已从 ${worker.name} 删除 ${selected}`,
          "ok",
        );
      }
      await onChanged();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(null);
    }
  }

  async function startSync() {
    if (!syncTarget) return;
    const controller = new AbortController();
    syncAbort.current = controller;
    setError(null);
    setSync({
      model_id: syncTarget,
      phase: "downloading",
      received_bytes: 0,
      total_bytes: 0,
      error: "",
      evicted_models: [],
      url: "",
    });
    try {
      await streamSync(
        worker.device_id,
        syncTarget,
        (view) => {
          setSync(view);
          if (view.phase === "failed") setError(view.error || "同步失败");
          if (view.phase === "done") notify(`模型已同步到 ${worker.name}`, "ok");
        },
        controller.signal,
      );
    } catch (err) {
      if (!controller.signal.aborted) {
        setError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      syncAbort.current = null;
      // A dropped stream or an aborted request leaves the last view at
      // "downloading"; reset it so the buttons are usable again.
      setSync((current) =>
        current && (current.phase === "downloading" || current.phase === "verifying")
          ? { ...current, phase: "failed", error: controller.signal.aborted ? "已取消" : current.error }
          : current,
      );
      await onChanged();
    }
  }

  const syncing = sync !== null && (sync.phase === "downloading" || sync.phase === "verifying");

  return (
    <div className="device-panel">
      <div className="device-panel-grid">
        <div className="device-block">
          <div className="device-block-head">
            <span className="device-block-title">当前模型</span>
            <span className="device-model">{worker.active_model ?? "未加载"}</span>
            {worker.active_model && (
              <button
                className="ghost small"
                disabled={busy !== null}
                onClick={() => void run("unload")}
              >
                <Icon name="power" size={13} />
                {busy === "unload" ? "卸载中…" : "卸载"}
              </button>
            )}
          </div>
          {worker.active_model && (
            <div className="device-params">
              {worker.engine_params ? (
                <>
                  <span>ctx {worker.engine_params.n_ctx || worker.n_ctx}</span>
                  <span>
                    线程 {worker.engine_params.n_threads} / 批{" "}
                    {worker.engine_params.n_threads_batch}
                  </span>
                  {worker.engine_params.kv_type && (
                    <span>KV {worker.engine_params.kv_type}</span>
                  )}
                  {worker.engine_params.load_mode && (
                    <span>{worker.engine_params.load_mode}</span>
                  )}
                  <span>
                    batch {worker.engine_params.n_batch}/
                    {worker.engine_params.n_ubatch}
                  </span>
                  {worker.engine_params.n_gpu_layers > 0 && (
                    <span>GPU {worker.engine_params.n_gpu_layers} 层</span>
                  )}
                  <span>
                    {worker.engine_params.auto_tune ? "自动调优" : "手动参数"}
                  </span>
                </>
              ) : (
                <span>设备尚未上报启动参数（需更新手机端版本）</span>
              )}
            </div>
          )}
          <div className="device-row">
            <select
              value={selected}
              onChange={(event) => setSelected(event.target.value)}
              disabled={busy !== null || worker.installed_models.length === 0}
            >
              {worker.installed_models.length === 0 && <option value="">手机上暂无模型</option>}
              {worker.installed_models.map((model) => (
                <option key={model} value={model}>
                  {model}
                </option>
              ))}
            </select>
            <button
              className="small"
              disabled={busy !== null || !selected || worker.active_model === selected}
              onClick={() => void run("switch")}
            >
              <Icon name="swap" size={13} />
              {busy === "switch" ? "切换中…" : "切换"}
            </button>
            <button
              className="ghost small danger-ghost"
              disabled={busy !== null || !selected || worker.active_model === selected}
              onClick={() => void run("delete")}
            >
              <Icon name="trash" size={13} />
              {busy === "delete" ? "删除中…" : "删除"}
            </button>
          </div>
        </div>

        <div className="device-block">
          <div className="device-block-head">
            <span className="device-block-title">从 PC 同步模型</span>
            <span className="muted tiny">把仓库里的模型推到手机</span>
          </div>
          <div className="device-row">
            <select
              value={syncTarget}
              onChange={(event) => setSyncTarget(event.target.value)}
              disabled={syncing || available.length === 0}
            >
              {available.length === 0 && <option value="">PC 上没有未同步的模型</option>}
              {available.map((model) => (
                <option key={model.id} value={model.id}>
                  {model.display_name}
                </option>
              ))}
            </select>
            <button className="small" disabled={syncing || !syncTarget} onClick={() => void startSync()}>
              <Icon name="download" size={13} />
              {syncing ? "同步中…" : "同步"}
            </button>
          </div>

          {sync && (
            <div className="sync-job">
              <div className="progress">
                <div
                  className="progress-fill"
                  style={{ width: `${percent(sync.received_bytes, sync.total_bytes)}%` }}
                />
              </div>
              <div className="sync-job-meta">
                <span className="muted mono">
                  {PHASE_LABEL[sync.phase] ?? sync.phase} ·{" "}
                  {percent(sync.received_bytes, sync.total_bytes)}% ·{" "}
                  {formatBytes(sync.received_bytes)} / {formatBytes(sync.total_bytes)}
                </span>
                {syncing && (
                  <button className="link" onClick={() => syncAbort.current?.abort()}>
                    取消
                  </button>
                )}
              </div>
              {sync.url && (
                <div className="muted mono tiny sync-job-url" title={sync.url}>
                  {sync.url}
                </div>
              )}
            </div>
          )}
        </div>
      </div>

      <div className="device-sampling-block">
        <div className="device-block-head">
          <span className="device-block-title">默认采样参数</span>
          <span className="muted tiny">由路由端保存并自动填入该设备的推理请求</span>
        </div>
        <GenerationPanel
          settings={sampling}
          defaults={worker.default_sampling ?? undefined}
          onChange={(next) => {
            setSampling(next);
            setSamplingDirty(true);
          }}
          hideResetButton
          footerHint="留空项使用手机上报的默认参数；API 显式传参优先于此处默认值。"
        />
        <div className="device-sampling-actions">
          <button
            className="ghost small"
            disabled={savingSampling || (Object.keys(sampling).length === 0 && !samplingDirty)}
            onClick={() => void saveSampling(true)}
          >
            恢复默认
          </button>
          <button
            className="small"
            disabled={savingSampling || !samplingDirty}
            onClick={() => void saveSampling(false)}
          >
            {savingSampling ? "保存中…" : "保存参数"}
          </button>
        </div>
      </div>

      {error && <p className="inline-error">{error}</p>}
    </div>
  );
}
