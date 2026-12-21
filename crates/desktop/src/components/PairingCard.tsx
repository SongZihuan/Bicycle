import { useCallback, useEffect, useRef, useState } from "react";

import { fetchPairing, rotatePairing } from "../api";
import { copyText } from "../clipboard";
import { Icon } from "./Icon";
import type { PairingInfo } from "../types";

/// How often the QR is re-read from the router. The secret rotates on the
/// server after a phone pairs, so polling keeps the shown code current.
const POLL_MS = 10_000;

export function PairingCard() {
  const [pairing, setPairing] = useState<PairingInfo | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  // Which field was copied last, so its button can flash a check mark.
  const [copied, setCopied] = useState<"endpoint" | "url" | null>(null);
  const [now, setNow] = useState(() => Math.floor(Date.now() / 1000));
  // Expiry value already rotated for, so a failing rotation does not retry
  // every second.
  const attemptedFor = useRef<number | null>(null);

  const rotate = useCallback(async () => {
    setBusy(true);
    try {
      setPairing(await rotatePairing());
      setError(null);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }, []);

  const refresh = useCallback(async () => {
    try {
      setPairing(await fetchPairing());
      setError(null);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  }, []);

  useEffect(() => {
    void refresh();
    const poll = window.setInterval(() => {
      if (!document.hidden) void refresh();
    }, POLL_MS);
    const clock = window.setInterval(() => setNow(Math.floor(Date.now() / 1000)), 1000);
    const onVisible = () => {
      if (!document.hidden) void refresh();
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      window.clearInterval(poll);
      window.clearInterval(clock);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [refresh]);

  // A QR that has expired while the card is open is replaced automatically.
  useEffect(() => {
    if (!pairing || pairing.expires_unix > now) return;
    if (attemptedFor.current === pairing.expires_unix) return;
    attemptedFor.current = pairing.expires_unix;
    void rotate();
  }, [now, pairing, rotate]);

  const remaining = pairing ? Math.max(0, pairing.expires_unix - now) : 0;
  const expired = pairing !== null && remaining === 0;
  const qrUrl = pairing?.qr_svg
    ? `data:image/svg+xml;charset=utf-8,${encodeURIComponent(pairing.qr_svg)}`
    : "";

  async function copyEndpoint() {
    if (!pairing?.endpoint) return;
    try {
      await copyText(pairing.endpoint);
      setCopied("endpoint");
      window.setTimeout(() => setCopied(null), 1200);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  }

  async function copyPairUrl() {
    if (!pairing?.pair_url) return;
    try {
      await copyText(pairing.pair_url);
      setCopied("url");
      window.setTimeout(() => setCopied(null), 1200);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  }

  const badge = (
    <span className={`badge ${expired ? "danger" : pairing ? "ok" : ""}`}>
      {pairing === null
        ? "–"
        : expired
          ? busy
            ? "刷新中"
            : "已过期"
          : `${Math.floor(remaining / 60)}:${String(remaining % 60).padStart(2, "0")}`}
    </span>
  );

  return (
    <div className="pairing-body">
      <div className={`qr-frame ${expired ? "expired" : ""}`}>
        {qrUrl ? (
          <img className="qr" src={qrUrl} alt="配对二维码" />
        ) : (
          <div className="qr placeholder">二维码加载中…</div>
        )}
      </div>

      <div className="pairing-meta">
        <div className="pairing-status">
          {badge}
          <span className="muted tiny">扫码一次，之后自动重连</span>
        </div>

        <div className="pairing-endpoint">
          <span className="pairing-label">地址</span>
          <code className="mono">{pairing?.endpoint ?? "-"}</code>
          <button
            className="icon-btn"
            onClick={() => void copyEndpoint()}
            title="复制地址"
            disabled={!pairing}
          >
            <Icon name={copied === "endpoint" ? "check" : "copy"} size={14} />
          </button>
        </div>

        <div className="pairing-endpoint">
          <span className="pairing-label">配对链接</span>
          <code className="mono">{pairing?.pair_url ?? "-"}</code>
          <button
            className="icon-btn"
            onClick={() => void copyPairUrl()}
            title="复制配对链接（粘贴到手机 App）"
            disabled={!pairing}
          >
            <Icon name={copied === "url" ? "check" : "copy"} size={14} />
          </button>
        </div>

        <ol className="pairing-steps">
          <li>手机与 PC 连接同一局域网</li>
          <li>打开手机上的 Bicycle App 扫描二维码</li>
          <li>或点「配对链接」右侧的复制按钮，粘贴到 App 的配对信息输入框</li>
          <li>配对成功后密钥自动轮换，二维码自动刷新</li>
        </ol>

        <div className="pairing-actions">
          <button className="ghost small" onClick={() => void rotate()} disabled={busy}>
            <Icon name="refresh" size={14} />
            {busy ? "刷新中…" : "刷新二维码"}
          </button>
        </div>
        {error && <p className="inline-error">{error}</p>}
      </div>
    </div>
  );
}
