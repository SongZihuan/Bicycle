/**
 * Encoding/decoding of `@file` context attached to a user turn.
 *
 * The wire/storage payload expands files into `【文件：path】` fenced blocks so
 * the model receives full context. The chat UI decodes that payload back into
 * compact attachment chips + the user's typed text, so bubbles never display
 * a raw 10KB file dump. New encodings pick a backtick fence longer than any run
 * inside the file, while legacy 3-backtick payloads are recovered heuristically.
 */

export interface AttachedFileContent {
  path: string;
  content: string;
}

export interface ParsedUserContent {
  files: AttachedFileContent[];
  text: string;
}

const HEADER_RE = /^【文件：([^\n】]+)】$/;

function longestBacktickRun(text: string): number {
  let best = 0;
  for (const match of text.matchAll(/`+/g)) {
    best = Math.max(best, match[0].length);
  }
  return best;
}

/** Encodes one attachment with a fence that cannot collide with its content. */
export function formatFileBlock(path: string, content: string): string {
  const fence = "`".repeat(Math.max(3, longestBacktickRun(content) + 1));
  const body = content.replace(/\s+$/g, "");
  return `【文件：${path}】\n${fence}\n${body}\n${fence}\n`;
}

function isExactFence(line: string, fence: string): boolean {
  return line.trim() === fence;
}

/**
 * Legacy messages wrapped files in plain ``` even when the file itself used ```.
 * Splitting on attachment headers isolates each file segment; within a segment
 * the outer closing fence is the last bare fence line, leaving anything after
 * the last segment's closing fence as the user's typed text.
 */
function parseLegacySegments(content: string): ParsedUserContent | null {
  const lines = content.replace(/\r\n/g, "\n").split("\n");
  if (lines.length === 0 || !HEADER_RE.test(lines[0])) return null;

  const segments: { path: string; start: number; end: number }[] = [];
  for (let i = 0; i < lines.length; i++) {
    const match = HEADER_RE.exec(lines[i].trim());
    if (match && /^`{3,}$/.test(lines[i + 1]?.trim() ?? "")) {
      segments.push({ path: match[1].trim(), start: i, end: lines.length });
    }
  }
  if (segments.length === 0) return null;

  const files: AttachedFileContent[] = [];
  let trailingStart = lines.length;

  for (let s = 0; s < segments.length; s++) {
    const seg = segments[s];
    const nextHeader = s + 1 < segments.length ? segments[s + 1].start : lines.length;
    // Previous segment's closing fence must appear before this segment's header.
    // Find the segment end first (last bare fence before the next header / EOF).
    const fenceLine = lines[seg.start + 1].trim();
    let closeIdx = -1;
    for (let j = seg.start + 2; j < nextHeader; j++) {
      if (isExactFence(lines[j], fenceLine)) closeIdx = j;
    }
    if (closeIdx < 0) return null;
    segments[s].end = closeIdx;
    // Ensure segment ordering matches actual block positions.
    if (closeIdx <= seg.start + 1) return null;

    files.push({
      path: seg.path,
      content: lines.slice(seg.start + 2, closeIdx).join("\n"),
    });
    trailingStart = closeIdx + 1;
  }

  // Reject if any header was swallowed inside an earlier file's closing fence.
  for (let s = 1; s < segments.length; s++) {
    if (segments[s].start <= segments[s - 1].end) return null;
  }

  const text = lines.slice(trailingStart).join("\n").trim();
  return { files, text };
}

/** Strict parse for fence-safe payloads (new format, unambiguous close). */
function parseStrict(content: string): ParsedUserContent | null {
  const lines = content.replace(/\r\n/g, "\n").split("\n");
  const files: AttachedFileContent[] = [];
  let pos = 0;

  while (pos < lines.length) {
    const header = HEADER_RE.exec(lines[pos].trim());
    if (!header) break;
    const fenceLine = lines[pos + 1]?.trim() ?? "";
    const fenceMatch = /^(`{3,}|~{3,})$/.exec(fenceLine);
    if (!fenceMatch) break;
    const fence = fenceMatch[1];
    const char = fence[0];
    const closeRe = new RegExp(`^${char === "`" ? "`" : "~"}{${fence.length},}$`);
    let closeIdx = -1;
    for (let j = pos + 2; j < lines.length; j++) {
      if (closeRe.test(lines[j].trim())) {
        closeIdx = j;
        break;
      }
    }
    if (closeIdx < 0) return null;
    files.push({ path: header[1].trim(), content: lines.slice(pos + 2, closeIdx).join("\n") });
    pos = closeIdx + 1;
    while (lines[pos] === "") pos++;
  }

  if (files.length === 0 || pos < lines.length) {
    // Trailing text belongs to the user only if the strict loop consumed all headers.
    if (files.length === 0) return null;
    const text = lines.slice(pos).join("\n").trim();
    // If an unparsed attachment header still sits in the remainder, fall back.
    if (text.split("\n").some((line) => HEADER_RE.test(line.trim()))) return null;
    return { files, text };
  }
  return { files, text: "" };
}

export function parseUserContent(content: string): ParsedUserContent {
  if (!content.startsWith("【文件：")) return { files: [], text: content };
  // Try legacy split first when using plain 3-backtick blocks with inner fences,
  // otherwise strict (longer fences never collide).
  const lines = content.split("\n");
  const secondLine = lines[1]?.trim() ?? "";
  const needsLegacy = secondLine === "```" && (content.match(/^```$/gm) ?? []).length > 2;
  if (needsLegacy) {
    const legacy = parseLegacySegments(content);
    if (legacy) return legacy;
  }
  const strict = parseStrict(content);
  if (strict) return strict;
  const legacy = parseLegacySegments(content);
  if (legacy) return legacy;
  return { files: [], text: content };
}

/** Compact label for a workspace or file path in narrow pills. */
export function shortPathLabel(path: string): string {
  const trimmed = path.trim();
  if (!trimmed) return "默认工作区";
  if (!trimmed.startsWith("/")) return trimmed;
  const parts = trimmed.split("/").filter(Boolean);
  if (parts.length <= 2) return trimmed;
  return `…/${parts.slice(-2).join("/")}`;
}
