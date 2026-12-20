import { useMemo, type ReactNode } from "react";

// A deliberately small Markdown subset for chat bubbles: fenced code blocks,
// inline code, bold, italic and links. Everything is rendered as React nodes
// (never innerHTML) and links are restricted to http(s)/mailto.
const FENCE = /```([^\n`]*)\n([\s\S]*?)(?:```|$)/g;
const INLINE = /(\*\*[^*]+\*\*|\*[^*\n]+\*|`[^`\n]+`|\[[^\]\n]+\]\([^)\s]+\))/g;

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

function blocks(text: string): ReactNode[] {
  const nodes: ReactNode[] = [];
  let last = 0;
  let index = 0;
  for (const match of text.matchAll(FENCE)) {
    const start = match.index ?? 0;
    if (start > last) {
      const key = `t${index++}`;
      nodes.push(
        <div className="md-text" key={key}>
          {inline(text.slice(last, start), key)}
        </div>,
      );
    }
    const lang = match[1].trim();
    const code = match[2].replace(/\n$/, "");
    nodes.push(
      <pre className="md-code" key={`c${index++}`}>
        {lang && <span className="md-lang">{lang}</span>}
        <code>{code}</code>
      </pre>,
    );
    last = start + match[0].length;
  }
  if (last < text.length) {
    const key = `t${index}`;
    nodes.push(
      <div className="md-text" key={key}>
        {inline(text.slice(last), key)}
      </div>,
    );
  }
  return nodes;
}

export function Markdown({ text }: { text: string }) {
  const nodes = useMemo(() => blocks(text), [text]);
  return <div className="md">{nodes}</div>;
}
