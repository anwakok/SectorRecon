import { useEffect, useState } from "react";
import { Save, Trash2 } from "lucide-react";
import { formatBytes, formatCount, formatDelta, formatMtime } from "../lib/format";
import {
  Comparison,
  compareSavedScan,
  deleteSavedScan,
  describeError,
  listSavedScans,
  SavedScan,
  saveScan,
  SnapshotSummary,
} from "../lib/ipc";

const COLUMNS = "84px minmax(260px,1fr) 110px 110px 120px";
const KIND_LABEL = { added: "New", removed: "Gone", changed: "Changed" };

interface Props {
  summary: SnapshotSummary;
  /** Changes when the scan was updated. */
  revision: number;
  onOpen: (id: number) => void;
  onError: (message: string) => void;
}

function deltaColor(delta: number) {
  return delta > 0 ? "text-rose-300" : delta < 0 ? "text-emerald-300" : "text-slate-400";
}

export function CompareView({ summary, revision, onOpen, onError }: Props) {
  const snapshotId = summary.snapshot_id;
  const [scans, setScans] = useState<SavedScan[] | null>(null);
  const [chosen, setChosen] = useState<number | null>(null);
  const [result, setResult] = useState<Comparison | null>(null);
  const [confirming, setConfirming] = useState<number | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    let active = true;
    listSavedScans(snapshotId)
      .then((found) => {
        if (!active) return;
        setScans(found);
        setChosen((current) => current ?? found[0]?.saved_at ?? null);
      })
      .catch((err) => onError(`Failed to list saved scans: ${describeError(err)}`));
    return () => {
      active = false;
    };
  }, [snapshotId, onError]);

  useEffect(() => {
    if (chosen === null) {
      setResult(null);
      return;
    }
    let active = true;
    compareSavedScan(snapshotId, chosen)
      .then((found) => {
        if (active) setResult(found);
      })
      .catch((err) => {
        if (!active) return;
        setResult(null);
        onError(`Failed to compare: ${describeError(err)}`);
      });
    return () => {
      active = false;
    };
  }, [snapshotId, chosen, revision, onError]);

  const save = async () => {
    setSaving(true);
    try {
      const saved = await saveScan(snapshotId);
      setScans((current) => [saved, ...(current ?? [])]);
      setChosen((current) => current ?? saved.saved_at);
    } catch (err) {
      onError(`Failed to save this scan: ${describeError(err)}`);
    } finally {
      setSaving(false);
    }
  };

  const remove = async (savedAt: number) => {
    setConfirming(null);
    try {
      await deleteSavedScan(savedAt);
      setScans((current) => (current ?? []).filter((s) => s.saved_at !== savedAt));
      if (chosen === savedAt) setChosen(null);
    } catch (err) {
      onError(`Failed to delete the saved scan: ${describeError(err)}`);
    }
  };

  return (
    <div className="flex min-h-0 flex-1">
      <aside className="flex w-64 shrink-0 flex-col border-r border-slate-800 text-xs">
        <button
          onClick={() => void save()}
          disabled={saving}
          className="m-2 flex items-center justify-center gap-1.5 rounded-md bg-sky-600 px-3 py-1.5 font-medium text-white hover:bg-sky-500 disabled:opacity-50"
        >
          <Save className="h-3.5 w-3.5" /> {saving ? "Saving…" : "Save this scan"}
        </button>
        <div className="min-h-0 flex-1 overflow-auto">
          {scans?.length === 0 && (
            <p className="px-3 py-2 text-slate-500">
              No saved scans of {summary.root_path} yet. Save this one, then compare it with a later
              scan to see where space went.
            </p>
          )}
          {scans?.map((s) => (
            <div
              key={s.saved_at}
              className={`flex items-center gap-1 px-1 ${s.saved_at === chosen ? "bg-sky-500/20" : "hover:bg-slate-800/60"}`}
            >
              <button
                aria-pressed={s.saved_at === chosen}
                onClick={() => setChosen(s.saved_at)}
                className="min-w-0 flex-1 px-2 py-1.5 text-left"
              >
                <div className="text-slate-100">{formatMtime(s.saved_at)}</div>
                <div className="text-slate-400">
                  {formatBytes(s.allocated_bytes)} · {formatCount(s.file_count)} files
                </div>
              </button>
              {confirming === s.saved_at ? (
                <button
                  autoFocus
                  onClick={() => void remove(s.saved_at)}
                  onBlur={() => setConfirming(null)}
                  className="rounded bg-rose-600 px-2 py-1 text-white hover:bg-rose-500"
                >
                  Delete
                </button>
              ) : (
                <button
                  aria-label={`Delete saved scan of ${formatMtime(s.saved_at)}`}
                  onClick={() => setConfirming(s.saved_at)}
                  className="rounded p-1.5 text-slate-500 hover:bg-slate-700 hover:text-slate-100"
                >
                  <Trash2 className="h-3.5 w-3.5" />
                </button>
              )}
            </div>
          ))}
        </div>
      </aside>

      <section className="flex min-w-0 flex-1 flex-col">
        {!result ? (
          <div className="grid flex-1 place-items-center text-sm text-slate-500">
            {chosen === null ? "Choose a saved scan to compare with." : "Comparing…"}
          </div>
        ) : (
          <>
            <div className="border-b border-slate-800 px-4 py-1.5 text-xs text-slate-400">
              Since {formatMtime(result.before.saved_at)}:{" "}
              <strong className={deltaColor(result.delta_bytes)}>
                {formatDelta(result.delta_bytes)}
              </strong>{" "}
              ({formatBytes(result.before.allocated_bytes)} → {formatBytes(result.after_bytes)}) in{" "}
              {formatCount(result.total_changes)} {result.total_changes === 1 ? "folder" : "folders"}
              {result.total_changes > result.changes.length &&
                ` — showing the ${formatCount(result.changes.length)} largest`}
              {result.before.engine !== summary.engine && (
                <span className="ml-2 text-amber-300">
                  ⚠ One scan ran as administrator and one did not, so part of the difference is only
                  what each could read
                </span>
              )}
            </div>
            <div className="min-h-0 flex-1 overflow-auto text-[13px]">
              <div
                className="sticky top-0 z-10 grid h-7 items-center border-b border-slate-700 bg-slate-900 text-xs text-slate-400"
                style={{ gridTemplateColumns: COLUMNS }}
              >
                <span className="px-2">Folder is</span>
                <span className="px-2">Path</span>
                <span className="px-2 text-right">Before</span>
                <span className="px-2 text-right">After</span>
                <span className="px-2 text-right">Difference</span>
              </div>
              {result.changes.length === 0 && (
                <p className="px-4 py-3 text-slate-500">Nothing changed.</p>
              )}
              {result.changes.map((c) => (
                <button
                  key={`${c.kind}:${c.path}`}
                  disabled={c.node_id === null}
                  onClick={() => c.node_id !== null && onOpen(c.node_id)}
                  className="grid h-[26px] w-full items-center text-left tabular-nums enabled:hover:bg-slate-800/60"
                  style={{ gridTemplateColumns: COLUMNS }}
                >
                  <span className="px-2 text-xs text-slate-400">{KIND_LABEL[c.kind]}</span>
                  <span className="truncate px-2" title={c.path}>
                    {c.path}
                  </span>
                  <span className="px-2 text-right text-slate-400">{formatBytes(c.before_bytes)}</span>
                  <span className="px-2 text-right text-slate-400">{formatBytes(c.after_bytes)}</span>
                  <span className={`px-2 text-right ${deltaColor(c.delta_bytes)}`}>
                    {formatDelta(c.delta_bytes)}
                  </span>
                </button>
              ))}
            </div>
          </>
        )}
      </section>
    </div>
  );
}
