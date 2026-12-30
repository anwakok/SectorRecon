import { ReactNode, useRef } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import { formatBytes, formatMtime } from "../lib/format";
import { ItemRef, LocatedRow } from "../lib/ipc";
import { FileIcon } from "./FileIcon";

const ROW_HEIGHT = 26;

interface Props<T extends LocatedRow> {
  rows: T[];
  /** Line above the table. */
  caption: ReactNode;
  onOpen: (id: number) => void;
  onMenu: (item: ItemRef, x: number, y: number) => void;
  extra?: { label: string; value: (row: T) => string };
  marked: ReadonlySet<number>;
  onMarked: (ids: ReadonlySet<number>) => void;
}

/** Flat list of files or folders from anywhere in the scan. */
export function LocatedList<T extends LocatedRow>({
  rows,
  caption,
  onOpen,
  onMenu,
  extra,
  marked,
  onMarked,
}: Props<T>) {
  "use no memo"; // Same reason as in VirtualTreeGrid.

  const scroller = useRef<HTMLDivElement>(null);
  const virtualizer = useVirtualizer({
    count: rows.length,
    getScrollElement: () => scroller.current,
    estimateSize: () => ROW_HEIGHT,
    overscan: 12,
  });
  const gridTemplateColumns = `minmax(220px,2fr) minmax(220px,3fr) ${extra ? "190px " : ""}104px 104px 150px`;

  const allMarked = rows.length > 0 && rows.every((row) => marked.has(row.node_id));
  const toggle = (id: number) => {
    const next = new Set(marked);
    if (!next.delete(id)) next.add(id);
    onMarked(next);
  };

  return (
    <>
      <div className="border-b border-slate-800 px-4 py-1.5 text-xs text-slate-400">{caption}</div>
      <div ref={scroller} className="min-h-0 flex-1 overflow-auto text-[13px]">
        <div className="sticky top-0 z-10 flex h-7 items-center border-b border-slate-700 bg-slate-900 text-xs text-slate-400">
          <input
            type="checkbox"
            aria-label="Select all"
            checked={allMarked}
            onChange={() => onMarked(new Set(allMarked ? [] : rows.map((row) => row.node_id)))}
            className="mr-1 ml-3 accent-sky-500"
          />
          <div className="grid flex-1 items-center" style={{ gridTemplateColumns }}>
            <span className="px-2">Name</span>
            <span className="px-2">Folder</span>
            {extra && <span className="px-2">{extra.label}</span>}
            <span className="px-2 text-right">Allocated</span>
            <span className="px-2 text-right">Size</span>
            <span className="px-2 text-right">Modified</span>
          </div>
        </div>
        <div className="relative" style={{ height: virtualizer.getTotalSize() }}>
          {virtualizer.getVirtualItems().map((v) => {
            const row = rows[v.index];
            if (!row) return null;
            return (
              <div
                key={v.key}
                className={`absolute inset-x-0 top-0 flex items-center ${
                  marked.has(row.node_id) ? "bg-sky-500/25" : "hover:bg-slate-800/60"
                }`}
                style={{ height: ROW_HEIGHT, transform: `translateY(${v.start}px)` }}
              >
                <input
                  type="checkbox"
                  aria-label={`Select ${row.name}`}
                  checked={marked.has(row.node_id)}
                  onChange={() => toggle(row.node_id)}
                  className="mr-1 ml-3 accent-sky-500"
                />
                <button
                  onClick={() => onOpen(row.node_id)}
                  onContextMenu={(e) =>
                    onMenu(
                      { id: row.node_id, name: row.name, isDir: row.is_dir },
                      e.clientX,
                      e.clientY,
                    )
                  }
                  className="grid h-full min-w-0 flex-1 items-center text-left tabular-nums"
                  style={{ gridTemplateColumns }}
                >
                  <span className="flex min-w-0 items-center gap-1.5 px-2" title={row.name}>
                    <FileIcon extension={row.extension} isDir={row.is_dir} />
                    <span className="truncate">{row.name}</span>
                  </span>
                  <span className="truncate px-2 text-slate-400" title={row.folder}>
                    {row.folder}
                  </span>
                  {extra && (
                    <span className="truncate px-2 text-slate-400">{extra.value(row)}</span>
                  )}
                  <span className="px-2 text-right">{formatBytes(row.allocated_bytes)}</span>
                  <span className="px-2 text-right text-slate-400">
                    {formatBytes(row.logical_bytes)}
                  </span>
                  <span className="truncate px-2 text-right text-xs text-slate-400">
                    {formatMtime(row.mtime)}
                  </span>
                </button>
              </div>
            );
          })}
        </div>
      </div>
    </>
  );
}
