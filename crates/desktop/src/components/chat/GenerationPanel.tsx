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
  { key: "top_p", label: "Top P", hint: "0–1", step: "0.05", min: 0, max: 1 },
  { key: "top_k", label: "Top K", hint: "整数", step: "1", min: 0 },
  { key: "max_tokens", label: "Max Tokens", hint: "每轮上限", step: "1", min: 1 },
  { key: "repeat_penalty", label: "Repeat Penalty", hint: "≥ 1", step: "0.05", min: 0 },
  { key: "seed", label: "Seed", hint: "0 = 随机", step: "1", min: 0 },
];

/**
 * Per-turn sampling overrides. Empty inputs are omitted from the request, so
 * the target device's reported defaults (or router defaults) apply to them.
 */
export function GenerationPanel({
  settings,
  defaults,
  onChange,
}: {
  settings: GenerationSettings;
  /** Device-reported defaults shown as input placeholders when present. */
  defaults?: GenerationSettings;
  onChange: (next: GenerationSettings) => void;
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
        <span className="muted">
          {defaults
            ? "留空使用设备上报的默认参数（若调度到其他设备则按其默认值），只作用于之后的生成。"
            : "留空使用路由端默认值，只作用于之后的生成。"}
        </span>
        {modified && (
          <button className="ghost small" onClick={() => onChange({})}>
            恢复默认
          </button>
        )}
      </div>
    </div>
  );
}
