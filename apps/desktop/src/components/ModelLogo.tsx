import { useState } from "react";

import { routerEndpoint } from "../api";
import type { ModelView } from "../types";

/**
 * Fallback badges if the router's builtin mark cannot be loaded. A manifest
 * may also set an http(s) image URL, which is rendered directly.
 */
const BADGES: Record<string, { glyph: string; hue: number }> = {
  qwen: { glyph: "Q", hue: 265 },
  llama: { glyph: "L", hue: 205 },
  gemma: { glyph: "G", hue: 145 },
  phi: { glyph: "Φ", hue: 190 },
  deepseek: { glyph: "D", hue: 220 },
  minicpm: { glyph: "C", hue: 25 },
  minilm: { glyph: "M", hue: 12 },
  bge: { glyph: "B", hue: 330 },
  nomic: { glyph: "N", hue: 50 },
};

function fallback(seed: string): { glyph: string; hue: number } {
  const text = seed.trim() || "?";
  let hue = 0;
  for (const ch of text) hue = (hue * 31 + ch.charCodeAt(0)) % 360;
  return { glyph: text[0].toUpperCase(), hue };
}

export function ModelLogo({
  model,
  size = 30,
}: {
  model: Pick<ModelView, "id" | "display_name" | "family" | "logo">;
  size?: number;
}) {
  const [broken, setBroken] = useState(false);
  const logo = model.logo ?? "";

  // External URLs are used as-is; badges and local image files are served by
  // the router (builtin family mark or the model's own file).
  const src = /^https?:\/\//.test(logo)
    ? logo
    : `${routerEndpoint()}/model-logos/${encodeURIComponent(model.id)}`;
  if (!broken) {
    return (
      <img
        className="model-logo"
        src={src}
        alt=""
        width={size}
        height={size}
        loading="lazy"
        onError={() => setBroken(true)}
      />
    );
  }

  const badge =
    BADGES[logo] ?? fallback(model.family || model.display_name || model.id);
  return (
    <span
      className="model-logo"
      aria-hidden="true"
      style={{
        width: size,
        height: size,
        fontSize: Math.round(size * 0.44),
        background: `hsl(${badge.hue} 70% 45% / 0.16)`,
        color: `hsl(${badge.hue} 75% 62%)`,
        boxShadow: `inset 0 0 0 1px hsl(${badge.hue} 70% 50% / 0.35)`,
      }}
    >
      {badge.glyph}
    </span>
  );
}
