import { useCallback, useEffect, useRef, useState } from "react";
import {
  Boxes,
  ChartBar,
  FileStack,
  FolderTree,
  GitCompare,
  HardDrive,
  LayoutGrid,
  Play,
  Search,
  ShieldAlert,
  ShieldCheck,
  Square,
  X,
} from "lucide-react";
import {
  applyChanges,
  cancelScan,
  ChangeStatus,
  DeleteResult,
  describeError,
  DriveInfo,
  formatScanError,
  getChangeStatus,
  getInsights,
  getNodeInfo,
  getSystemOverview,
  Insights,
  ItemRef,
  openTerminal,
  relaunchAsAdmin,
  ScanProgressEvent,
  searchNames,
  SearchResult,
  showInExplorer,
  showProperties,
  SnapshotSummary,
  startScan,
} from "./lib/ipc";
import { formatBytes, formatCount } from "./lib/format";
import { ExtensionColor, extensionColors } from "./lib/treemap";
import { TreeStore } from "./lib/treeStore";
import { CompareView } from "./components/CompareView";
import { ContextMenu } from "./components/ContextMenu";
import { DeleteDialog } from "./components/DeleteDialog";
import { FileTypes } from "./components/FileTypes";
import { LocatedList } from "./components/LocatedList";
import { TreemapView } from "./components/TreemapView";
import { UnreadableList } from "./components/UnreadableList";
import { VirtualTreeGrid } from "./components/VirtualTreeGrid";

const SEARCH_DELAY_MS = 60;
const SEARCH_LIMIT = 500;
const CHANGE_CHECK_MS = 2000;
const NOTHING: ReadonlySet<number> = new Set();

/** "unreadable" has no tab: it opens from the warning next to the totals. */
type View = "unreadable" | "tree" | "treemap" | "files" | "types" | "caches" | "compare";

const VIEWS: { id: View; label: string; icon: typeof FolderTree }[] = [
  { id: "tree", label: "Folders", icon: FolderTree },
  { id: "treemap", label: "Treemap", icon: LayoutGrid },
  { id: "files", label: "Largest files", icon: FileStack },
  { id: "types", label: "File types", icon: ChartBar },
  { id: "caches", label: "Dev caches", icon: Boxes },
  { id: "compare", label: "Compare", icon: GitCompare },
];

export default function App() {
  const [isElevated, setIsElevated] = useState(false);
  const [drives, setDrives] = useState<DriveInfo[]>([]);
  const [targetPath, setTargetPath] = useState("C:\\");
  const [scanning, setScanning] = useState(false);
  const [status, setStatus] = useState("Ready");
  const [summary, setSummary] = useState<SnapshotSummary | null>(null);
  const [store, setStore] = useState<TreeStore | null>(null);
  const [query, setQuery] = useState("");
  const [result, setResult] = useState<SearchResult | null>(null);
  const [reveal, setReveal] = useState<{ id: number } | null>(null);
  const [view, setView] = useState<View>("tree");
  const [zoomId, setZoomId] = useState(0);
  const [insights, setInsights] = useState<Insights | null>(null);
  const [colors, setColors] = useState<Map<number, ExtensionColor>>(new Map());
  /** Counts updates of the current scan (deleted or changed files). */
  const [revision, setRevision] = useState(0);
  const [changes, setChanges] = useState<ChangeStatus | null>(null);
  const [live, setLive] = useState(false);
  const [menu, setMenu] = useState<{ item: ItemRef; x: number; y: number } | null>(null);
  const [deleting, setDeleting] = useState<number[] | null>(null);
  /** Several items picked for deleting. */
  const [marked, setMarked] = useState<ReadonlySet<number>>(NOTHING);
  const searchBox = useRef<HTMLInputElement>(null);

  useEffect(() => {
    getSystemOverview()
      .then((info) => {
        setIsElevated(info.is_elevated);
        setDrives(info.drives);
        const first = info.drives[0];
        // Keep what the user may have typed while the drives were loading.
        const known = info.drives.some((d) => d.root === "C:\\");
        if (first && !known) setTargetPath((path) => (path === "C:\\" ? first.root : path));
      })
      .catch((err) => setStatus(`Failed to load drives: ${describeError(err)}`));
  }, []);

  useEffect(() => {
    const onKey = (e: globalThis.KeyboardEvent) => {
      if (e.ctrlKey && e.key.toLowerCase() === "f") {
        e.preventDefault();
        searchBox.current?.select();
      }
    };
    const noBrowserMenu = (e: MouseEvent) => {
      if (!(e.target instanceof HTMLInputElement)) e.preventDefault();
    };
    window.addEventListener("keydown", onKey);
    window.addEventListener("contextmenu", noBrowserMenu);
    return () => {
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("contextmenu", noBrowserMenu);
    };
  }, []);

  const snapshotId = store?.snapshotId;
  const text = query.trim();
  useEffect(() => {
    if (snapshotId === undefined) return;
    let active = true;
    getInsights(snapshotId)
      .then((found) => {
        if (!active) return;
        setInsights(found);
        // Kept for the whole scan, so colors do not jump when sizes change.
        setColors((current) => (current.size > 0 ? current : extensionColors(found.extensions)));
      })
      .catch((err) => {
        if (active) setStatus(`Failed to load details: ${describeError(err)}`);
      });
    return () => {
      active = false;
    };
  }, [snapshotId, revision]);

  const showUpdate = useCallback(
    (updated: SnapshotSummary) => {
      setSummary(updated);
      setRevision((r) => r + 1);
      store?.refresh();
    },
    [store],
  );

  const updating = useRef(false);
  const update = useCallback(async () => {
    if (snapshotId === undefined || updating.current) return;
    updating.current = true;
    try {
      const updated = await applyChanges(snapshotId);
      if (updated) showUpdate(updated);
      setChanges(await getChangeStatus(snapshotId));
    } catch (err) {
      setStatus(`Update failed: ${describeError(err)}`);
    } finally {
      updating.current = false;
    }
  }, [snapshotId, showUpdate]);

  // A selection belongs to the list it was made in.
  useEffect(() => setMarked(NOTHING), [snapshotId, view, text]);

  // Rows must not move under an open menu or dialog.
  const paused = menu !== null || deleting !== null;
  useEffect(() => {
    if (snapshotId === undefined) return;
    let active = true;
    const check = () => {
      if (document.hidden) return;
      getChangeStatus(snapshotId)
        .then((found) => {
          if (!active) return;
          setChanges(found);
          if (live && !paused && !found.overflowed && found.pending > 0) void update();
        })
        .catch(() => {}); // A newer scan has replaced this one.
    };
    check();
    const timer = setInterval(check, CHANGE_CHECK_MS);
    return () => {
      active = false;
      clearInterval(timer);
    };
  }, [snapshotId, live, paused, update]);

  useEffect(() => {
    if (snapshotId === undefined || text === "") {
      setResult(null);
      return;
    }
    let active = true;
    const timer = setTimeout(() => {
      searchNames(snapshotId, text, SEARCH_LIMIT)
        .then((found) => {
          if (active) setResult(found);
        })
        .catch((err) => {
          if (active) setStatus(`Search failed: ${describeError(err)}`);
        });
    }, SEARCH_DELAY_MS);
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [snapshotId, text, revision]);

  const handleScan = async () => {
    setScanning(true);
    setSummary(null);
    setStore(null);
    setReveal(null);
    setInsights(null);
    setColors(new Map());
    setChanges(null);
    setRevision(0);
    setZoomId(0);
    setQuery("");
    setStatus(`Scanning ${targetPath}...`);

    try {
      await startScan(targetPath, "auto", (ev: ScanProgressEvent) => {
        if (ev.kind === "progress") {
          setStatus(
            `Files: ${formatCount(ev.files_scanned)} | Folders: ${formatCount(ev.dirs_scanned)} | Allocated: ${formatBytes(ev.allocated_bytes)} (${(ev.elapsed_ms / 1000).toFixed(1)}s)`,
          );
        } else if (ev.kind === "done") {
          setScanning(false);
          setSummary(ev.summary);
          setStore(new TreeStore(ev.summary.snapshot_id, setStatus));
          setStatus(
            `Done in ${(ev.summary.scan_duration_ms / 1000).toFixed(2)}s (${ev.summary.engine === "ntfs_mft" ? "NTFS MFT" : "folder walk"})`,
          );
        } else if (ev.kind === "cancelled") {
          setScanning(false);
          setStatus("Scan cancelled");
        } else if (ev.kind === "failed") {
          setScanning(false);
          setStatus(`Scan error: ${formatScanError(ev.error)}`);
        }
      });
    } catch (err) {
      setScanning(false);
      setStatus(`Scan error: ${describeError(err)}`);
    }
  };

  const showInTree = (id: number) => {
    setQuery("");
    setResult(null);
    setView("tree");
    setReveal({ id });
  };

  const openMenu = useCallback((item: ItemRef, x: number, y: number) => setMenu({ item, x, y }), []);
  const closeMenu = useCallback(() => setMenu(null), []);

  const run = (action: string, work: Promise<unknown>) => {
    work.catch((err) => setStatus(`${action} failed: ${describeError(err)}`));
  };

  const copyPath = async (id: number, nodeId: number) => {
    const { path } = await getNodeInfo(id, nodeId);
    await navigator.clipboard.writeText(path);
    setStatus(`Copied ${path}`);
  };

  const onDeleted = (outcome: DeleteResult) => {
    setDeleting(null);
    setMarked(NOTHING);
    showUpdate(outcome.summary);
    const { deleted, erased, kept, message } = outcome;
    const moved = deleted - erased;
    const items = (n: number) => `${formatCount(n)} ${n === 1 ? "item" : "items"}`;
    const parts = [
      moved > 0 && `Moved ${items(moved)} to the Recycle Bin`,
      erased > 0 && `${moved > 0 ? "permanently" : "Permanently"} deleted ${items(erased)}`,
      deleted === 0 && "Nothing was deleted",
      kept > 0 && `${formatCount(kept)} kept`,
    ];
    setStatus(
      parts.filter(Boolean).join(", ") +
        (message ? `: ${message}` : ""),
    );
  };

  const clearReveal = useCallback(() => setReveal(null), []);

  const isDriveRoot = drives.some((d) => d.root === targetPath);

  return (
    <div className="flex h-screen w-screen flex-col bg-slate-950 text-slate-100">
      <header className="flex items-center gap-2 border-b border-slate-800 bg-slate-900/80 px-3 py-2">
        <HardDrive className="h-5 w-5 shrink-0 text-sky-400" />
        <select
          aria-label="Drive"
          value={isDriveRoot ? targetPath : ""}
          onChange={(e) => setTargetPath(e.target.value)}
          className="max-w-72 rounded-md border border-slate-700 bg-slate-800 px-2 py-1 text-sm text-slate-100"
        >
          {!isDriveRoot && <option value="">Custom folder</option>}
          {drives.map((d) => (
            <option key={d.root} value={d.root}>
              {d.root} {d.label ? `(${d.label})` : ""} — {d.fs_name} ({formatBytes(d.used_bytes)} /{" "}
              {formatBytes(d.total_bytes)})
            </option>
          ))}
        </select>
        <input
          aria-label="Folder to scan"
          value={targetPath}
          onChange={(e) => setTargetPath(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !scanning) void handleScan();
          }}
          className="w-56 rounded-md border border-slate-700 bg-slate-900 px-2 py-1 text-sm text-slate-100"
          placeholder="Drive or folder path"
        />
        {!scanning ? (
          <button
            onClick={() => void handleScan()}
            className="flex items-center gap-1.5 rounded-md bg-sky-600 px-3 py-1 text-sm font-medium text-white hover:bg-sky-500"
          >
            <Play className="h-4 w-4" /> Scan
          </button>
        ) : (
          <button
            onClick={() => void cancelScan()}
            className="flex items-center gap-1.5 rounded-md bg-rose-600 px-3 py-1 text-sm font-medium text-white hover:bg-rose-500"
          >
            <Square className="h-4 w-4" /> Stop
          </button>
        )}

        <div className="relative ml-2 min-w-40 flex-1">
          <Search className="pointer-events-none absolute left-2 top-1.5 h-4 w-4 text-slate-500" />
          <input
            ref={searchBox}
            aria-label="Search names"
            value={query}
            disabled={!store}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") setQuery("");
            }}
            placeholder={store ? "Search names, or *.mp4  (Ctrl+F)" : "Scan first to search"}
            className="w-full rounded-md border border-slate-700 bg-slate-900 py-1 pl-8 pr-7 text-sm text-slate-100 disabled:opacity-50"
          />
          {query !== "" && (
            <button
              aria-label="Clear search"
              onClick={() => setQuery("")}
              className="absolute right-1.5 top-1.5 text-slate-500 hover:text-slate-200"
            >
              <X className="h-4 w-4" />
            </button>
          )}
        </div>

        {isElevated ? (
          <span className="flex shrink-0 items-center gap-1 rounded-full bg-emerald-500/15 px-2.5 py-1 text-xs text-emerald-300">
            <ShieldCheck className="h-3.5 w-3.5" /> Administrator
          </span>
        ) : (
          <button
            onClick={() =>
              relaunchAsAdmin().catch((err) =>
                setStatus(`Could not restart as administrator: ${describeError(err)}`),
              )
            }
            disabled={scanning}
            title="Whole-drive NTFS scans are much faster as administrator"
            className="flex shrink-0 items-center gap-1 rounded-full bg-amber-500/15 px-2.5 py-1 text-xs text-amber-300 hover:bg-amber-500/25 disabled:opacity-50"
          >
            <ShieldAlert className="h-3.5 w-3.5" /> Restart as administrator
          </button>
        )}
      </header>

      <div className="flex items-center border-b border-slate-800 bg-slate-900/40 px-4 py-1 text-xs text-slate-300">
        <span className="truncate py-0.5" title={status}>
          {status}
        </span>
        {summary && (
          <span className="ml-4 shrink-0 text-slate-400">
            Allocated: <strong className="text-slate-100">{formatBytes(summary.allocated_bytes)}</strong> |
            Size: <strong className="text-slate-100">{formatBytes(summary.logical_bytes)}</strong> |
            Files: {formatCount(summary.total_files)} | Folders: {formatCount(summary.total_dirs)}
            {summary.error_count > 0 && (
              <button
                onClick={() => {
                  setQuery("");
                  setView("unreadable");
                }}
                title="Show which ones"
                className="ml-2 text-amber-300 underline decoration-amber-300/40 hover:decoration-amber-300"
              >
                ⚠ {formatCount(summary.error_count)} items could not be fully read — totals are incomplete
              </button>
            )}
            {summary.fallback_reason && (
              <span className="ml-2 text-amber-300" title={summary.fallback_reason}>
                ⚠ Fast scan not available, used the folder walk
              </span>
            )}
          </span>
        )}
        {store && changes?.tracking && (
          <span className="ml-auto flex shrink-0 items-center gap-2 pl-4">
            {changes.overflowed ? (
              <span className="text-amber-300">Many files changed — scan again for exact sizes</span>
            ) : (
              !live &&
              changes.pending > 0 && (
                <button
                  onClick={() => void update()}
                  className="rounded px-2 py-0.5 text-sky-300 hover:bg-slate-800"
                >
                  {formatCount(changes.pending)} folders changed · Update
                </button>
              )
            )}
            <label
              title="Keep the sizes up to date while files change"
              className="flex cursor-pointer items-center gap-1.5 text-slate-300"
            >
              <input
                type="checkbox"
                checked={live}
                onChange={(e) => setLive(e.target.checked)}
                className="accent-sky-500"
              />
              Live
            </label>
          </span>
        )}
      </div>

      {store && (
        <div role="tablist" className="flex gap-1 border-b border-slate-800 px-2 text-xs">
          {VIEWS.map(({ id, label, icon: Icon }) => (
            <button
              key={id}
              role="tab"
              aria-selected={view === id && text === ""}
              onClick={() => {
                setQuery("");
                setView(id);
              }}
              className={`flex items-center gap-1.5 border-b-2 px-2.5 py-1.5 ${
                view === id && text === ""
                  ? "border-sky-400 text-slate-100"
                  : "border-transparent text-slate-400 hover:text-slate-100"
              }`}
            >
              <Icon className="h-3.5 w-3.5" /> {label}
            </button>
          ))}
        </div>
      )}

      <main className="flex min-h-0 flex-1 flex-col">
        {!store ? (
          <div className="grid flex-1 place-items-center text-sm text-slate-500">
            {scanning ? "Scanning…" : "Choose a drive or folder, then press Scan."}
          </div>
        ) : text !== "" && result ? (
          <LocatedList
            key={text}
            rows={result.hits}
            marked={marked}
            onMarked={setMarked}
            onOpen={showInTree}
            onMenu={openMenu}
            caption={
              <>
                <strong className="text-slate-100">{formatCount(result.total)}</strong> matches in{" "}
                {(result.elapsed_us / 1000).toFixed(1)} ms
                {result.total > result.hits.length &&
                  ` — showing the ${formatCount(result.hits.length)} largest`}
                {result.hits.length > 0 && " · click a result to show it in the tree"}
              </>
            }
          />
        ) : view === "tree" ? (
          <VirtualTreeGrid
            key={store.snapshotId}
            store={store}
            reveal={reveal}
            onRevealed={clearReveal}
            marked={marked}
            onMarked={setMarked}
            onMenu={openMenu}
            onDelete={setDeleting}
          />
        ) : view === "unreadable" ? (
          <UnreadableList
            snapshotId={store.snapshotId}
            revision={revision}
            isElevated={isElevated}
            onOpen={showInTree}
            onMenu={openMenu}
            onError={setStatus}
            marked={marked}
            onMarked={setMarked}
          />
        ) : !insights ? (
          <div className="grid flex-1 place-items-center text-sm text-slate-500">Loading…</div>
        ) : view === "treemap" ? (
          <TreemapView
            snapshotId={store.snapshotId}
            zoomId={zoomId}
            onZoom={setZoomId}
            colors={colors}
            revision={revision}
            onShowInTree={showInTree}
            onMenu={openMenu}
            onError={setStatus}
          />
        ) : view === "files" ? (
          <LocatedList
            rows={insights.top_files}
            marked={marked}
            onMarked={setMarked}
            onOpen={showInTree}
            onMenu={openMenu}
            caption={`The ${insights.top_files.length} largest files · click one to show it in the tree`}
          />
        ) : view === "types" ? (
          <FileTypes
            insights={insights}
            colors={colors}
            totalAllocated={summary?.allocated_bytes ?? 0}
            onSearch={setQuery}
          />
        ) : view === "compare" ? (
          summary && (
            <CompareView
              key={summary.snapshot_id}
              summary={summary}
              revision={revision}
              onOpen={showInTree}
              onError={setStatus}
            />
          )
        ) : (
          <LocatedList
            rows={insights.dev_caches}
            marked={marked}
            onMarked={setMarked}
            onOpen={showInTree}
            onMenu={openMenu}
            extra={{ label: "Kind", value: (row) => row.kind }}
            caption={
              <>
                <strong className="text-slate-100">
                  {formatBytes(insights.dev_caches.reduce((sum, c) => sum + c.allocated_bytes, 0))}
                </strong>{" "}
                in the {insights.dev_caches.length} largest folders that developer tools can usually
                rebuild · click one to show it in the tree
              </>
            }
          />
        )}
      </main>

      {marked.size > 0 && (
        <div className="flex items-center gap-3 border-t border-slate-700 bg-slate-900 px-4 py-2 text-sm">
          <span>
            <strong>{formatCount(marked.size)}</strong> selected
          </span>
          <button
            onClick={() => setDeleting([...marked])}
            className="rounded-md bg-rose-600 px-3 py-1 font-medium text-white hover:bg-rose-500"
          >
            Move to Recycle Bin…
          </button>
          <button
            onClick={() => setMarked(NOTHING)}
            className="rounded-md px-3 py-1 text-slate-300 hover:bg-slate-800"
          >
            Clear selection
          </button>
        </div>
      )}

      {menu && store && marked.size > 1 && marked.has(menu.item.id) && (
        <ContextMenu
          x={menu.x}
          y={menu.y}
          title={`${formatCount(marked.size)} items`}
          onClose={closeMenu}
          items={[
            {
              label: `Move ${formatCount(marked.size)} items to Recycle Bin…`,
              danger: true,
              onSelect: () => setDeleting([...marked]),
            },
          ]}
        />
      )}
      {menu && store && !(marked.size > 1 && marked.has(menu.item.id)) && (
        <ContextMenu
          key={menu.item.id}
          x={menu.x}
          y={menu.y}
          title={menu.item.name}
          onClose={closeMenu}
          items={[
            {
              label: "Show in Explorer",
              onSelect: () => run("Explorer", showInExplorer(store.snapshotId, menu.item.id)),
            },
            {
              label: menu.item.isDir ? "Open terminal here" : "Open terminal in its folder",
              onSelect: () => run("Terminal", openTerminal(store.snapshotId, menu.item.id)),
            },
            {
              label: "Copy path",
              onSelect: () => run("Copy", copyPath(store.snapshotId, menu.item.id)),
            },
            {
              label: "Properties",
              onSelect: () => run("Properties", showProperties(store.snapshotId, menu.item.id)),
            },
            {
              label: "Move to Recycle Bin…",
              danger: true,
              separated: true,
              onSelect: () => setDeleting([menu.item.id]),
            },
          ]}
        />
      )}
      {deleting !== null && store && (
        <DeleteDialog
          snapshotId={store.snapshotId}
          nodeIds={deleting}
          onClose={() => setDeleting(null)}
          onDone={onDeleted}
        />
      )}
    </div>
  );
}
