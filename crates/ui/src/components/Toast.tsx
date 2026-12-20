import {
  createContext,
  useCallback,
  useContext,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";

import { Icon, type IconName } from "./Icon";

export type ToastTone = "default" | "ok" | "warn" | "danger";

interface ToastItem {
  id: number;
  message: string;
  tone: ToastTone;
}

const TONE_ICON: Record<ToastTone, IconName> = {
  default: "sparkles",
  ok: "check",
  warn: "alert",
  danger: "alert",
};

const ToastContext = createContext<(message: string, tone?: ToastTone) => void>(() => {});

/** Fire a short-lived notification from anywhere inside the provider. */
export function useToast() {
  return useContext(ToastContext);
}

const LIFETIME_MS = 3400;

export function ToastProvider({ children }: { children: ReactNode }) {
  const [items, setItems] = useState<ToastItem[]>([]);
  const seq = useRef(0);

  const notify = useCallback((message: string, tone: ToastTone = "default") => {
    const id = ++seq.current;
    // Keep the stack short so it never covers the app for long.
    setItems((prev) => [...prev.slice(-3), { id, message, tone }]);
    window.setTimeout(() => {
      setItems((prev) => prev.filter((item) => item.id !== id));
    }, LIFETIME_MS);
  }, []);

  const value = useMemo(() => notify, [notify]);

  return (
    <ToastContext.Provider value={value}>
      {children}
      <div className="toast-stack" role="status" aria-live="polite">
        {items.map((item) => (
          <div key={item.id} className={`toast ${item.tone}`}>
            <Icon name={TONE_ICON[item.tone]} size={15} />
            <span>{item.message}</span>
          </div>
        ))}
      </div>
    </ToastContext.Provider>
  );
}
