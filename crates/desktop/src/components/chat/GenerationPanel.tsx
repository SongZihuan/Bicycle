import type { GenerationSettings } from "../../types";

interface Field {
  key: keyof GenerationSettings;
  label: string;
  hint: string;
  step: string;
  min?: number;
  max?: number;
}

const FIELDS: Field[] = [
  { key: "temperature", label: "Temperature", hint: "0–2", step: "0.05", min: 0, max: 2 },
  { key: "top_p", label: "Top P", hint: "0–1", step: "0.05", min: 0.01, max: 1 },
  { key: "top_k", label: "Top K", hint: "≥ 1", step: "1", min: 1 },
  { key: "max_tokens", label: "Max Tokens", hint: "上限", step: "1", min: 1 },
  { key: "repeat_penalty", label: "Repeat Penalty", hint: "> 0", step: "0.05", min: 0.01 },
  { key: "seed", label: "Seed", hint: "0 = 随机", step: "1", min: 0 },
];

/**
 * Default sampling parameters. Empty inputs are omitted so the fallback
 * defaults apply to them. Used on the device card to edit per-device defaults.
 */
export function GenerationPanel({
  settings,
  defaults,
  onChange,
  footerHint = "留空项使用手机上报的默认采样参数。",
  hideResetButton = false,
}: {
  settings: GenerationSettings;
  /** Fallback defaults shown as input placeholders when present. */
  defaults?: GenerationSettings;
  onChange: (next: GenerationSettings) => void;
  footerHint?: string;
  hideResetButton?: boolean;
}) {
  function setField(key: keyof GenerationSettings, raw: string) {
    const next = { ...settings };
    if (raw.trim() === "") {
      delete next[key];
    } else {
      const value = Number(raw);
      if (!Number.isFinite(value)) return;
      next[key] = value;
    }
    onChange(next);
  }

  const modified = Object.keys(settings).length > 0;

  return (
    <div className="gen-panel">
      <div className="gen-grid">
        {FIELDS.map((field) => (
          <label key={field.key} className="gen-field">
            <span className="gen-label">
              {field.label}
              <span className="muted">{field.hint}</span>
            </span>
            <input
              type="number"
              inputMode="decimal"
              step={field.step}
              min={field.min}
              max={field.max}
              placeholder={defaults?.[field.key] !== undefined ? String(defaults[field.key]) : "默认"}
              value={settings[field.key] ?? ""}
              onChange={(event) => setField(field.key, event.target.value)}
            />
          </label>
        ))}
      </div>
      <div className="gen-foot">
        <span className="muted">{footerHint}</span>
        {modified && !hideResetButton && (
          <button className="ghost small" onClick={() => onChange({})}>
            恢复默认
          </button>
        )}
      </div>
    </div>
  );
}
