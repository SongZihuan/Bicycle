import type { WorkerView } from "../types";

/**
 * Compact live list of connected workers under the sidebar navigation.
 * Clicking an entry opens the devices page.
 */
export function OnlineDevices({
  workers,
  onOpen,
}: {
  workers: WorkerView[];
  onOpen: () => void;
}) {
  return (
    <div className="sidebar-online">
      <div className="sidebar-online-head">
        <span className="sidebar-online-title">在线设备</span>
        <span className="sidebar-online-count">{workers.length}</span>
      </div>
      {workers.length === 0 ? (
        <p className="sidebar-online-empty">暂无在线设备</p>
      ) : (
        <div className="sidebar-online-list">
          {workers.map((worker) => (
            <button
              key={worker.device_id}
              className="online-item"
              onClick={onOpen}
              title={`${worker.name}${worker.active_model ? ` · ${worker.active_model}` : ""}`}
            >
              <span className="dot ok" />
              <span className="online-item-text">
                <span className="online-item-name">{worker.name}</span>
                <span className="online-item-meta">
                  {worker.active_model ??
                    (worker.installed_models.length > 0
                      ? `${worker.installed_models.length} 个模型 · 未加载`
                      : worker.runtime_state)}
                </span>
              </span>
              {worker.queue_depth > 0 && (
                <span className="online-item-queue">{worker.queue_depth}</span>
              )}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}
