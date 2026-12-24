import { useCallback, useEffect, useState } from "react";

import { decidePairingRequest, fetchPairingRequests } from "../api";
import type { PairingRequest } from "../types";
import { Icon } from "./Icon";
import { Modal } from "./Modal";

const POLL_MS = 1000;

/**
 * Global approval dialog: a phone that scanned the pairing QR waits until the
 * user allows or rejects it here. Only shows anything when the router has
 * `[pairing] require_approval = true` and a request is pending.
 */
export function PairingApproval() {
  const [requests, setRequests] = useState<PairingRequest[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    try {
      setRequests(await fetchPairingRequests());
      setError(null);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  }, []);

  useEffect(() => {
    void refresh();
    const timer = window.setInterval(() => {
      if (!document.hidden) void refresh();
    }, POLL_MS);
    return () => window.clearInterval(timer);
  }, [refresh]);

  const request = requests[0];
  if (!request) return null;

  const decide = async (approve: boolean) => {
    setBusy(true);
    try {
      await decidePairingRequest(request.id, approve);
      await refresh();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  const details = [request.platform, request.model, request.app_version]
    .filter(Boolean)
    .join(" · ");

  return (
    <Modal
      title="设备请求接入"
      onClose={() => {
        // Closing is a rejection: the phone must not wait forever.
        if (!busy) void decide(false);
      }}
    >
      <div className="pairing-approval">
        <div className="approval-head">
          <span className="approval-icon">
            <Icon name="phone" size={18} />
          </span>
          <div className="approval-title">
            <strong>{request.name || request.device_id}</strong>
            <span className="muted tiny">请求接入这台路由器</span>
          </div>
        </div>

        <div className="approval-meta">
          <div className="kv">
            <span className="approval-label">设备 ID</span>
            <span className="mono" title={request.device_id}>
              {request.device_id}
            </span>
          </div>
          <div className="kv">
            <span className="approval-label">设备信息</span>
            <span>{details || "-"}</span>
          </div>
          <div className="kv">
            <span className="approval-label">来源地址</span>
            <span className="mono" title={request.peer}>
              {request.peer || "-"}
            </span>
          </div>
        </div>

        <p className="muted tiny">
          只在你刚用二维码或配对链接发起配对时允许。关闭对话框视为拒绝，超时也会自动拒绝。
        </p>
        {error && <p className="inline-error">{error}</p>}
        <div className="modal-actions">
          <button className="ghost" disabled={busy} onClick={() => void decide(false)}>
            拒绝
          </button>
          <button disabled={busy} onClick={() => void decide(true)}>
            允许接入
          </button>
        </div>
      </div>
    </Modal>
  );
}
