import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { copyText } from "../../clipboard";
import { Icon } from "../Icon";

// Lightweight, XSS-safe Markdown block/inline renderer for chat & KB answers:
// fenced code (``` or ~~~, any fence length), headings, lists, tables,
// blockquotes, hr, inline code, bold, italic, strikethrough and links.
const FENCE_OPEN = /^\s*(`{3,}|~{3,})([^\n`]*)$/;
const HEADING = /^(#{1,4})\s+(.+?)\s*$/;
const HR = /^\s{0,3}([-*_])(?:\s*\1){2,}\s*$/;
const UL = /^\s*[-+*]\s+(.+)$/;
const OL = /^\s*\d+[.)]\s+(.+)$/;
const QUOTE = /^\s*>\s?(.*)$/;
const TABLE_SEP = /^\s*\|?[\s:|-]*-[\s:|-]*$/;
const INLINE = /(\*\*[^*]+\*\*|\*[^*\n]+\*|`[^`\n]+`|~~[^~\n]+~~|\[[^\]\n]+\]\([^)\s]+\))/g;

function safeHref(url: string): string | null {
  try {
    const parsed = new URL(url, window.location.href);
    return ["http:", "https:", "mailto:"].includes(parsed.protocol) ? url : null;
  } catch {
    return null;
  }
}

function inline(text: string, keyPrefix: string): ReactNode[] {
  const nodes: ReactNode[] = [];
  let last = 0;
  let index = 0;
  for (const match of text.matchAll(INLINE)) {
    const start = match.index ?? 0;
    if (start > last) nodes.push(text.slice(last, start));
    const token = match[0];
    const key = `${keyPrefix}-i${index++}`;
    if (token.startsWith("**")) {
      nodes.push(<strong key={key}>{token.slice(2, -2)}</strong>);
    } else if (token.startsWith("`")) {
      nodes.push(<code key={key}>{token.slice(1, -1)}</code>);
    } else if (token.startsWith("~~")) {
      nodes.push(<del key={key}>{token.slice(2, -2)}</del>);
    } else if (token.startsWith("[")) {
      const link = /^\[([^\]]+)\]\(([^)]+)\)$/.exec(token);
      const href = link ? safeHref(link[2]) : null;
      nodes.push(
        link && href ? (
          <a key={key} href={href} target="_blank" rel="noreferrer">
            {link[1]}
          </a>
        ) : (
          token
        ),
      );
    } else {
      nodes.push(<em key={key}>{token.slice(1, -1)}</em>);
    }
    last = start + token.length;
  }
  if (last < text.length) nodes.push(text.slice(last));
  return nodes;
}

function splitTableRow(line: string): string[] {
  let s = line.trim();
  if (s.startsWith("|")) s = s.slice(1);
  if (s.endsWith("|") && !s.endsWith("\\|")) s = s.slice(0, -1);

  const cells: string[] = [];
  let current = "";
  let inCode = false;
  for (let i = 0; i < s.length; i++) {
    const ch = s[i];
    if (ch === "\\" && s[i + 1] === "|") {
      current += "|";
      i++;
    } else if (ch === "`") {
      inCode = !inCode;
      current += ch;
    } else if (ch === "|" && !inCode) {
      cells.push(current.trim());
      current = "";
    } else {
      current += ch;
    }
  }
  cells.push(current.trim());
  return cells;
}

function isTableStart(lines: string[], i: number): boolean {
  const next = lines[i + 1] ?? "";
  return (
    lines[i].includes("|") &&
    next.includes("-") &&
    TABLE_SEP.test(next) &&
    splitTableRow(next).every((cell) => /^:?-+:?$/.test(cell.replace(/\s/g, "")))
  );
}

function isSpecialStart(lines: string[], i: number): boolean {
  const line = lines[i];
  if (line.trim() === "") return true;
  return (
    FENCE_OPEN.test(line) ||
    HEADING.test(line) ||
    HR.test(line) ||
    UL.test(line) ||
    OL.test(line) ||
    QUOTE.test(line) ||
    isTableStart(lines, i)
  );
}

function CodeBlock({ lang, code, k }: { lang: string; code: string; k: string }) {
  const [copied, setCopied] = useState(false);
  const timer = useRef<number | null>(null);

  useEffect(
    () => () => {
      if (timer.current) window.clearTimeout(timer.current);
    },
    [],
  );

  async function copy() {
    try {
      await copyText(code);
      setCopied(true);
      if (timer.current) window.clearTimeout(timer.current);
      timer.current = window.setTimeout(() => setCopied(false), 1200);
    } catch {
      // Clipboard denied: leave label unchanged.
    }
  }

  return (
    <div className="md-code-box" data-key={k}>
      <div className="md-code-head">
        <span className="md-lang">{lang || "text"}</span>
        <button type="button" className="md-code-copy" onClick={() => void copy()}>
          <Icon name={copied ? "check" : "copy"} size={11} />
          {copied ? "已复制" : "复制"}
        </button>
      </div>
      <pre className="md-code">
        <code>{code}</code>
      </pre>
    </div>
  );
}

function blocks(text: string, prefix: string): ReactNode[] {
  const lines = text.replace(/\r\n/g, "\n").split("\n");
  const nodes: ReactNode[] = [];
  let i = 0;
  let keyIndex = 0;
  const nextKey = () => `${prefix}-b${keyIndex++}`;

  while (i < lines.length) {
    if (lines[i].trim() === "") {
      i++;
      continue;
    }

    const fence = FENCE_OPEN.exec(lines[i]);
    if (fence) {
      const run = fence[1];
      const char = run[0];
      const closeRe = new RegExp(`^\\s*${char === "`" ? "`" : "~"}{${run.length},}\\s*$`);
      let end = i + 1;
      while (end < lines.length && !closeRe.test(lines[end])) end++;
      const closed = end < lines.length;
      const code = lines.slice(i + 1, end).join("\n");
      nodes.push(<CodeBlock key={nextKey()} lang={fence[2].trim().split(/\s+/)[0] ?? ""} code={code} k={nextKey()} />);
      i = closed ? end + 1 : lines.length;
      continue;
    }

    const heading = HEADING.exec(lines[i]);
    if (heading) {
      const level = heading[1].length;
      nodes.push(
        <div key={nextKey()} className={`md-heading md-h${level}`} role="heading" aria-level={Math.min(level + 2, 6)}>
          {inline(heading[2], `${prefix}-h${keyIndex}`)}
        </div>,
      );
      i++;
      continue;
    }

    if (HR.test(lines[i])) {
      nodes.push(<hr key={nextKey()} className="md-hr" />);
      i++;
      continue;
    }

    if (QUOTE.test(lines[i])) {
      const innerLines: string[] = [];
      while (i < lines.length) {
        const m = QUOTE.exec(lines[i]);
        if (!m) break;
        innerLines.push(m[1]);
        i++;
      }
      nodes.push(
        <blockquote key={nextKey()} className="md-quote">
          {blocks(innerLines.join("\n"), `${prefix}-q${keyIndex}`)}
        </blockquote>,
      );
      continue;
    }

    if (isTableStart(lines, i)) {
      const headers = splitTableRow(lines[i]);
      const aligns = splitTableRow(lines[i + 1]).map((cell) => {
        const clean = cell.replace(/\s/g, "");
        if (clean.startsWith(":") && clean.endsWith(":")) return "center";
        if (clean.endsWith(":")) return "right";
        return "left";
      });
      i += 2;
      const rows: string[][] = [];
      while (i < lines.length && lines[i].trim() !== "" && lines[i].includes("|")) {
        rows.push(splitTableRow(lines[i]));
        i++;
      }
      const tableKey = nextKey();
      nodes.push(
        <div key={tableKey} className="md-table-wrap">
          <table className="md-table">
            <thead>
              <tr>
                {headers.map((cell, ci) => (
                  <th key={ci} style={{ textAlign: aligns[ci] as "left" | "center" | "right" }}>
                    {inline(cell, `${tableKey}-th${ci}`)}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {rows.map((row, ri) => (
                <tr key={ri}>
                  {headers.map((_, ci) => (
                    <td key={ci} style={{ textAlign: aligns[ci] as "left" | "center" | "right" }}>
                      {inline(row[ci] ?? "", `${tableKey}-r${ri}c${ci}`)}
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>,
      );
      continue;
    }

    const listMatch = UL.exec(lines[i]) ? UL : OL.exec(lines[i]) ? OL : null;
    if (listMatch) {
      const ordered = listMatch === OL;
      const items: string[] = [];
      while (i < lines.length) {
        const m = listMatch.exec(lines[i]);
        if (m) {
          items.push(m[1]);
          i++;
        } else if (
          items.length > 0 &&
          /^\s{2,}\S/.test(lines[i]) &&
          !listMatch.test(lines[i]) &&
          !isSpecialStart(lines, i)
        ) {
          items[items.length - 1] += ` ${lines[i].trim()}`;
          i++;
        } else {
          break;
        }
      }
      const listKey = nextKey();
      const children = items.map((item, li) => <li key={li}>{inline(item, `${listKey}-li${li}`)}</li>);
      nodes.push(ordered ? <ol key={listKey} className="md-list">{children}</ol> : <ul key={listKey} className="md-list">{children}</ul>);
      continue;
    }

    const paragraphLines: string[] = [];
    while (i < lines.length && lines[i].trim() !== "") {
      if (paragraphLines.length > 0 && isSpecialStart(lines, i)) break;
      paragraphLines.push(lines[i]);
      i++;
    }
    nodes.push(
      <p key={nextKey()} className="md-p">
        {paragraphLines.map((line, li) => (
          <span key={li}>
            {li > 0 && <br />}
            {inline(line, `${prefix}-p${keyIndex}-${li}`)}
          </span>
        ))}
      </p>,
    );
  }

  return nodes;
}

export function Markdown({ text }: { text: string }) {
  const nodes = useMemo(() => blocks(text, "md"), [text]);
  return <div className="md">{nodes}</div>;
}
