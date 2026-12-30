import { KeyboardEvent, MouseEvent, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import { ChevronDown, ChevronRight, ChevronUp } from "lucide-react";
import { formatBytes, formatCount, formatMtime, formatPercent } from "../lib/format";
import { ItemRef, NODE_FLAG_ACCESS_DENIED, NodeRowDto, SortColumn } from "../lib/ipc";
import { TreeStore } from "../lib/treeStore";
import { FileIcon } from "./FileIcon";

const ROW_HEIGHT = 26;
const INDENT = 16;
const COLUMNS = "minmax(260px,1fr) 104px 104px 150px 84px 84px 150px";

const HEADERS: { label: string; sort?: SortColumn; right?: boolean }[] = [
  { label: "Name", sort: "name" },
  { label: "Allocated", sort: "allocated", right: true },
  { label: "Size", sort: "logical", right: true },
  { label: "% of parent" },
  { label: "Files", sort: "files", right: true },
  { label: "Folders", right: true },
  { label: "Modified", sort: "modified", right: true },
];

interface Props {
  store: TreeStore;
  /** Set to a new object to expand down to a node, scroll to it and select it. */
  reveal: { id: number } | null;
  /** Called once a reveal is done, so remounting the grid does not repeat it. */
  onRevealed: () => void;
  onMenu: (item: ItemRef, x: number, y: number) => void;
  onDelete: (ids: number[]) => void;
  /** Items picked with Ctrl or Shift. Empty while only one row is selected. */
  marked: ReadonlySet<number>;
  onMarked: (ids: ReadonlySet<number>) => void;
}

const toItem = (row: NodeRowDto): ItemRef => ({
  id: row.node_id,
  name: row.name,
  isDir: row.is_dir,
});

export function VirtualTreeGrid({
  store,
  reveal,
  onRevealed,
  onMenu,
  onDelete,
  marked,
  onMarked,
}: Props) {
  // The virtualizer returns the same mutable object on every render, which the React Compiler
  // would memoize into a frozen list.
  "use no memo";

  useSyncExternalStore(store.subscribe, store.getVersion);
  const scroller = useRef<HTMLDivElement>(null);
  const [selected, setSelected] = useState<number | null>(null);
  const items = store.items;

  const virtualizer = useVirtualizer({
    count: items.length,
    getScrollElement: () => scroller.current,
    estimateSize: () => ROW_HEIGHT,
    overscan: 12,
    initialOffset: store.scrollOffset,
  });
  const visible = virtualizer.getVirtualItems();

  useEffect(() => {
    for (const v of visible) {
      const item = items[v.index];
      // Does nothing for pages that are already here, but refetches them after a refresh.
      if (item) void store.load(item.parent, item.index);
    }
  });

  useEffect(() => {
    if (!reveal) return;
    let active = true;
    void store.reveal(reveal.id).then((index) => {
      if (!active) return;
      onRevealed();
      if (index < 0) return;
      setSelected(reveal.id);
      // Wait for the grown list to be laid out before scrolling into it.
      requestAnimationFrame(() => virtualizer.scrollToIndex(index, { align: "center" }));
      scroller.current?.focus();
    });
    return () => {
      active = false;
    };
  }, [reveal, store, virtualizer, onRevealed]);

  const toggle = (row: NodeRowDto) => {
    if (row.has_children) store.setExpanded(row.node_id, !store.isExpanded(row.node_id));
  };

  const pick = (e: MouseEvent, id: number, index: number) => {
    if (e.ctrlKey) {
      const next = new Set(marked);
      if (next.size === 0 && selected !== null) next.add(selected);
      if (!next.delete(id)) next.add(id);
      onMarked(next);
      setSelected(id);
      return;
    }
    const anchor = items.findIndex((item) => item.row?.node_id === selected);
    if (e.shiftKey && anchor >= 0) {
      const range = items.slice(Math.min(anchor, index), Math.max(anchor, index) + 1);
      onMarked(new Set(range.flatMap((item) => (item.row ? [item.row.node_id] : []))));
      return;
    }
    setSelected(id);
    if (marked.size > 0) onMarked(new Set());
  };

  const onKeyDown = (e: KeyboardEvent) => {
    const at = items.findIndex((item) => item.row?.node_id === selected);
    const item = items[at];
    const page = Math.max(1, Math.floor((scroller.current?.clientHeight ?? 0) / ROW_HEIGHT) - 2);
    let target = at;
    switch (e.key) {
      case "ArrowDown":
        target = at + 1;
        break;
      case "ArrowUp":
        target = at - 1;
        break;
      case "PageDown":
        target = at + page;
        break;
      case "PageUp":
        target = at - page;
        break;
      case "Home":
        target = 0;
        break;
      case "End":
        target = items.length - 1;
        break;
      case "Enter":
      case " ":
        if (item?.row) toggle(item.row);
        break;
      case "Delete":
        if (marked.size > 0) onDelete([...marked]);
        else if (item?.row) onDelete([item.row.node_id]);
        break;
      case "Escape":
        onMarked(new Set());
        break;
      case "ContextMenu": {
        const line = scroller.current?.querySelector('[aria-selected="true"]');
        if (item?.row && line) {
          const { left, bottom } = line.getBoundingClientRect();
          onMenu(toItem(item.row), left + 40, bottom);
        }
        break;
      }
      case "ArrowRight":
        if (item?.row?.has_children) {
          if (store.isExpanded(item.row.node_id)) target = at + 1;
          else toggle(item.row);
        }
        break;
      case "ArrowLeft":
        if (item?.row?.has_children && store.isExpanded(item.row.node_id)) toggle(item.row);
        else if (item) {
          const parent = items.findIndex((i) => i.row?.node_id === item.parent);
          if (parent >= 0) target = parent;
        }
        break;
      default:
        return;
    }
    e.preventDefault();
    target = Math.min(Math.max(target, 0), items.length - 1);
    const next = items[target];
    if (target === at || !next) return;
    virtualizer.scrollToIndex(target);
    if (next.row) setSelected(next.row.node_id);
    else {
      // Jumped past the loaded pages: select the row once it is here.
      void store.load(next.parent, next.index).then(() => {
        const row = store.items[target]?.row;
        if (row) setSelected(row.node_id);
      });
    }
  };

  return (
    <div
      ref={scroller}
      role="treegrid"
      aria-label="Folders and files"
      aria-multiselectable
      tabIndex={0}
      onKeyDown={onKeyDown}
      onScroll={(e) => {
        store.scrollOffset = e.currentTarget.scrollTop;
      }}
      className="min-h-0 flex-1 overflow-auto text-[13px] outline-none"
    >
      <div
        role="row"
        className="sticky top-0 z-10 grid border-b border-slate-700 bg-slate-900 text-xs text-slate-400"
        style={{ gridTemplateColumns: COLUMNS }}
      >
        {HEADERS.map(({ label, sort, right }) => (
          <div
            key={label}
            role="columnheader"
            aria-sort={
              sort && sort === store.sort ? (store.descending ? "descending" : "ascending") : undefined
            }
          >
            {sort ? (
              <button
                onClick={() => store.sortBy(sort)}
                className={`flex h-7 w-full items-center gap-1 px-2 hover:bg-slate-800 hover:text-slate-100 ${right ? "justify-end" : ""} ${sort === store.sort ? "text-sky-300" : ""}`}
              >
                {label}
                {sort === store.sort &&
                  (store.descending ? (
                    <ChevronDown className="h-3 w-3" />
                  ) : (
                    <ChevronUp className="h-3 w-3" />
                  ))}
              </button>
            ) : (
              <div className={`flex h-7 items-center px-2 ${right ? "justify-end" : ""}`}>{label}</div>
            )}
          </div>
        ))}
      </div>

      <div className="relative" style={{ height: virtualizer.getTotalSize() }}>
        {visible.map((v) => {
          const item = items[v.index];
          if (!item) return null;
          const { row, depth } = item;
          const position = {
            gridTemplateColumns: COLUMNS,
            height: ROW_HEIGHT,
            transform: `translateY(${v.start}px)`,
          };
          if (!row) {
            return (
              <div
                key={v.key}
                className="absolute inset-x-0 top-0 grid items-center text-slate-600"
                style={position}
              >
                <span style={{ paddingLeft: depth * INDENT + 32 }}>Loading…</span>
              </div>
            );
          }
          const open = store.isExpanded(row.node_id);
          const isPicked = marked.size > 0 ? marked.has(row.node_id) : row.node_id === selected;
          return (
            <div
              key={v.key}
              role="row"
              aria-level={depth + 1}
              aria-expanded={row.has_children ? open : undefined}
              aria-selected={isPicked}
              onClick={(e) => pick(e, row.node_id, v.index)}
              onDoubleClick={() => toggle(row)}
              onContextMenu={(e) => {
                if (!marked.has(row.node_id)) {
                  setSelected(row.node_id);
                  if (marked.size > 0) onMarked(new Set());
                }
                onMenu(toItem(row), e.clientX, e.clientY);
              }}
              className={`absolute inset-x-0 top-0 grid items-center tabular-nums ${
                isPicked ? "bg-sky-500/25" : "hover:bg-slate-800/60"
              }`}
              style={position}
            >
              <div
                role="gridcell"
                title={row.name}
                className="flex min-w-0 items-center gap-1.5 pr-2"
                style={{ paddingLeft: depth * INDENT + 6 }}
              >
                {row.has_children ? (
                  <button
                    tabIndex={-1}
                    aria-label={open ? "Collapse" : "Expand"}
                    onClick={(e) => {
                      e.stopPropagation();
                      toggle(row);
                    }}
                    onDoubleClick={(e) => e.stopPropagation()}
                    className="grid h-5 w-5 shrink-0 place-items-center rounded text-slate-400 hover:bg-slate-700 hover:text-white"
                  >
                    {open ? <ChevronDown className="h-3.5 w-3.5" /> : <ChevronRight className="h-3.5 w-3.5" />}
                  </button>
                ) : (
                  <span className="w-5 shrink-0" />
                )}
                <FileIcon extension={row.extension} isDir={row.is_dir} />
                <span className="truncate">{row.name}</span>
                {(row.flags & NODE_FLAG_ACCESS_DENIED) !== 0 && (
                  <span className="shrink-0 text-xs text-amber-300">⚠ not fully readable</span>
                )}
              </div>
              <div role="gridcell" className="px-2 text-right">
                {formatBytes(row.allocated_bytes)}
              </div>
              <div role="gridcell" className="px-2 text-right text-slate-400">
                {formatBytes(row.logical_bytes)}
              </div>
              <div role="gridcell" className="flex items-center gap-2 px-2">
                <div className="h-2 flex-1 overflow-hidden rounded-sm bg-slate-800">
                  <div className="h-full bg-sky-500" style={{ width: `${row.percent_of_parent}%` }} />
                </div>
                <span className="w-11 text-right text-xs text-slate-300">
                  {formatPercent(row.percent_of_parent)}
                </span>
              </div>
              <div role="gridcell" className="px-2 text-right text-slate-400">
                {row.is_dir ? formatCount(row.file_count) : ""}
              </div>
              <div role="gridcell" className="px-2 text-right text-slate-400">
                {row.is_dir ? formatCount(row.dir_count) : ""}
              </div>
              <div role="gridcell" className="truncate px-2 text-right text-xs text-slate-400">
                {formatMtime(row.mtime)}
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}
