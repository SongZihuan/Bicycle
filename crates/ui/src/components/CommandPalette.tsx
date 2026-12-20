import { useEffect, useMemo, useRef, useState } from "react";

import { Icon, type IconName } from "./Icon";

export interface Command {
  id: string;
  label: string;
  hint?: string;
  group: string;
  icon: IconName;
  run: () => void;
}

/**
 * A Ctrl+K launcher: type to filter, arrows to move, Enter to run.
 * Commands are grouped by their `group` label.
 */
export function CommandPalette({
  commands,
  onClose,
}: {
  commands: Command[];
  onClose: () => void;
}) {
  const [query, setQuery] = useState("");
  const [index, setIndex] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  const filtered = useMemo(() => {
    const needle = query.trim().toLowerCase();
    if (!needle) return commands;
    return commands.filter(
      (cmd) =>
        cmd.label.toLowerCase().includes(needle) ||
        (cmd.hint ?? "").toLowerCase().includes(needle) ||
        cmd.group.toLowerCase().includes(needle),
    );
  }, [commands, query]);

  useEffect(() => {
    setIndex(0);
  }, [query]);

  useEffect(() => {
    listRef.current
      ?.querySelector<HTMLElement>(`[data-index="${index}"]`)
      ?.scrollIntoView({ block: "nearest" });
  }, [index]);

  const groups = useMemo(() => {
    const map = new Map<string, { cmd: Command; flat: number }[]>();
    filtered.forEach((cmd, flat) => {
      const list = map.get(cmd.group) ?? [];
      list.push({ cmd, flat });
      map.set(cmd.group, list);
    });
    return [...map.entries()];
  }, [filtered]);

  function run(cmd: Command | undefined) {
    if (!cmd) return;
    onClose();
    cmd.run();
  }

  function onKeyDown(event: React.KeyboardEvent<HTMLInputElement>) {
    if (event.key === "ArrowDown") {
      event.preventDefault();
      setIndex((value) => (filtered.length === 0 ? 0 : (value + 1) % filtered.length));
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      setIndex((value) =>
        filtered.length === 0 ? 0 : (value - 1 + filtered.length) % filtered.length,
      );
    } else if (event.key === "Enter") {
      event.preventDefault();
      run(filtered[index]);
    } else if (event.key === "Escape") {
      onClose();
    }
  }

  return (
    <div
      className="palette-backdrop"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div className="palette" role="dialog" aria-modal="true" aria-label="快速跳转">
        <div className="palette-input">
          <Icon name="search" size={17} />
          <input
            ref={inputRef}
            value={query}
            placeholder="跳转到页面或执行操作…"
            onChange={(event) => setQuery(event.target.value)}
            onKeyDown={onKeyDown}
          />
          <kbd>Esc</kbd>
        </div>
        <div className="palette-list" ref={listRef}>
          {groups.length === 0 && <div className="palette-empty">没有匹配的命令</div>}
          {groups.map(([group, items]) => (
            <div className="palette-group" key={group}>
              <div className="palette-group-label">{group}</div>
              {items.map(({ cmd, flat }) => (
                <button
                  key={cmd.id}
                  data-index={flat}
                  className={`palette-item ${flat === index ? "on" : ""}`}
                  onMouseEnter={() => setIndex(flat)}
                  onClick={() => run(cmd)}
                >
                  <span className="palette-item-icon">
                    <Icon name={cmd.icon} size={16} />
                  </span>
                  <span className="palette-item-label">{cmd.label}</span>
                  {cmd.hint && <span className="palette-item-hint">{cmd.hint}</span>}
                </button>
              ))}
            </div>
          ))}
        </div>
        <div className="palette-foot">
          <span>
            <kbd>↑</kbd>
            <kbd>↓</kbd> 选择
          </span>
          <span>
            <kbd>Enter</kbd> 执行
          </span>
        </div>
      </div>
    </div>
  );
}
