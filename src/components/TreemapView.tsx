import { useEffect, useRef, useState } from "react";
import { ArrowUp, ListTree } from "lucide-react";
import { formatBytes } from "../lib/format";
import { describeError, getNodeInfo, getTreemap, ItemRef, NodeInfo } from "../lib/ipc";
import {
  boxAt,
  decodeTreemap,
  drawTreemap,
  ExtensionColor,
  OTHER_COLOR,
  TreemapBox,
} from "../lib/treemap";

const HOVER_DELAY_MS = 30;

interface Props {
  snapshotId: number;
  /** Folder that fills the map. */
  zoomId: number;
  onZoom: (id: number) => void;
  colors: Map<number, ExtensionColor>;
  /** Changes when the scan was updated. */
  revision: number;
  onShowInTree: (id: number) => void;
  onMenu: (item: ItemRef, x: number, y: number) => void;
  onError: (message: string) => void;
}

interface Hover {
  box: TreemapBox;
  x: number;
  y: number;
}

function Outline({ box, className }: { box: TreemapBox; className: string }) {
  return (
    <div
      className={`pointer-events-none absolute ${className}`}
      style={{ left: box.x, top: box.y, width: box.w, height: box.h }}
    />
  );
}

export function TreemapView({
  snapshotId,
  zoomId,
  onZoom,
  colors,
  revision,
  onShowInTree,
  onMenu,
  onError,
}: Props) {
  const area = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const [size, setSize] = useState({ width: 0, height: 0 });
  const [boxes, setBoxes] = useState<TreemapBox[]>([]);
  const [zoom, setZoom] = useState<NodeInfo | null>(null);
  const [hover, setHover] = useState<Hover | null>(null);
  const [hoverInfo, setHoverInfo] = useState<NodeInfo | null>(null);
  const [selected, setSelected] = useState<TreemapBox | null>(null);

  useEffect(() => {
    const element = area.current;
    if (!element) return;
    const observer = new ResizeObserver(() =>
      setSize({ width: element.clientWidth, height: element.clientHeight }),
    );
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  const { width, height } = size;
  useEffect(() => {
    if (width === 0 || height === 0) return;
    let active = true;
    Promise.all([getTreemap(snapshotId, zoomId, width, height), getNodeInfo(snapshotId, zoomId)])
      .then(([data, info]) => {
        if (!active) return;
        const next = decodeTreemap(data);
        if (canvas.current) drawTreemap(canvas.current, next, colors, width, height);
        setBoxes(next);
        setZoom(info);
        setHover(null);
        setSelected(null);
      })
      .catch((err) => {
        if (active) onError(`Failed to draw treemap: ${describeError(err)}`);
      });
    return () => {
      active = false;
    };
  }, [snapshotId, zoomId, width, height, colors, revision, onError]);

  const hoverId = hover?.box.id;
  useEffect(() => {
    if (hoverId === undefined) return;
    let active = true;
    const timer = setTimeout(() => {
      getNodeInfo(snapshotId, hoverId)
        .then((info) => {
          if (active) setHoverInfo(info);
        })
        .catch(() => {}); // The tooltip is optional; a new scan can make the id stale.
    }, HOVER_DELAY_MS);
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [snapshotId, hoverId]);

  const at = (e: React.MouseEvent, dirsOnly = false) => {
    const bounds = e.currentTarget.getBoundingClientRect();
    return boxAt(boxes, e.clientX - bounds.left, e.clientY - bounds.top, dirsOnly);
  };

  const crumbs = zoom?.ancestors ?? [];
  const parent = crumbs[crumbs.length - 2];
  const tip = hover && hoverInfo?.node_id === hover.box.id ? hoverInfo : null;

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex h-9 items-center gap-1 border-b border-slate-800 px-3 text-xs text-slate-400">
        <button
          aria-label="Up one folder"
          title="Up one folder"
          disabled={!parent}
          onClick={() => parent && onZoom(parent.node_id)}
          className="grid h-6 w-6 shrink-0 place-items-center rounded hover:bg-slate-800 hover:text-white disabled:opacity-30"
        >
          <ArrowUp className="h-3.5 w-3.5" />
        </button>
        <nav aria-label="Folder path" className="flex min-w-0 items-center overflow-hidden">
          {crumbs.map((c, i) => (
            <span key={c.node_id} className="flex min-w-0 items-center">
              {i > 0 && <span className="px-0.5 text-slate-600">›</span>}
              <button
                onClick={() => onZoom(c.node_id)}
                className={`truncate rounded px-1 py-0.5 hover:bg-slate-800 hover:text-white ${i === crumbs.length - 1 ? "text-slate-100" : ""}`}
              >
                {c.name}
              </button>
            </span>
          ))}
        </nav>
        {zoom && <span className="shrink-0 pl-1">{formatBytes(zoom.allocated_bytes)}</span>}
        <button
          disabled={!selected}
          onClick={() => selected && onShowInTree(selected.id)}
          className="ml-auto flex shrink-0 items-center gap-1 rounded px-2 py-1 hover:bg-slate-800 hover:text-white disabled:opacity-30"
        >
          <ListTree className="h-3.5 w-3.5" /> Show in tree
        </button>
      </div>

      <div ref={area} className="relative min-h-0 flex-1 overflow-hidden">
        <canvas
          ref={canvas}
          role="img"
          aria-label={`Treemap of ${zoom?.path ?? "the scan"}. The Folders tab lists the same data as a table.`}
          className="absolute inset-0 h-full w-full"
          onMouseMove={(e) => {
            const box = at(e);
            setHover(box && { box, x: e.clientX, y: e.clientY });
          }}
          onMouseLeave={() => setHover(null)}
          onClick={(e) => setSelected(at(e))}
          onContextMenu={(e) => {
            const box = at(e);
            if (!box) return;
            setSelected(box);
            const { clientX, clientY } = e;
            getNodeInfo(snapshotId, box.id)
              .then((info) => onMenu({ id: box.id, name: info.name, isDir: box.isDir }, clientX, clientY))
              .catch((err) => onError(describeError(err)));
          }}
          onDoubleClick={(e) => {
            const folder = at(e, true);
            if (folder) onZoom(folder.id);
          }}
        />
        {hover && <Outline box={hover.box} className="border border-white/80" />}
        {selected && <Outline box={selected} className="border-2 border-white" />}
        {boxes.length === 0 && zoom && (
          <div className="pointer-events-none absolute inset-0 grid place-items-center text-sm text-slate-500">
            Nothing in this folder uses disk space.
          </div>
        )}
      </div>

      <div className="flex h-8 items-center gap-3 overflow-hidden border-t border-slate-800 px-3 text-xs text-slate-300">
        {[...colors.values()].map(({ extension, color }) => (
          <span key={extension} className="flex shrink-0 items-center gap-1.5">
            <span className="h-2.5 w-2.5 rounded-sm" style={{ background: color }} />
            {extension}
          </span>
        ))}
        <span className="flex shrink-0 items-center gap-1.5">
          <span className="h-2.5 w-2.5 rounded-sm" style={{ background: OTHER_COLOR }} />
          other
        </span>
        <span className="ml-auto truncate text-slate-500">Double-click a folder to zoom in</span>
      </div>

      {hover && tip && (
        <div
          className="pointer-events-none fixed z-20 max-w-md rounded-md border border-slate-700 bg-slate-900 px-2.5 py-1.5 text-xs shadow-lg"
          style={{
            left: hover.x > window.innerWidth / 2 ? undefined : hover.x + 14,
            right: hover.x > window.innerWidth / 2 ? window.innerWidth - hover.x + 14 : undefined,
            top: hover.y > window.innerHeight / 2 ? undefined : hover.y + 14,
            bottom: hover.y > window.innerHeight / 2 ? window.innerHeight - hover.y + 14 : undefined,
          }}
        >
          <div className="font-medium break-all text-slate-100">{tip.name}</div>
          <div className="text-slate-300">{formatBytes(tip.allocated_bytes)}</div>
          <div className="break-all text-slate-500">{tip.path}</div>
        </div>
      )}
    </div>
  );
}
