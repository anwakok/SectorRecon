import { useEffect, useRef, useState } from "react";
import { formatBytes, formatCount } from "../lib/format";
import { checkDelete, DeleteCheck, DeleteResult, describeError, recycleNodes } from "../lib/ipc";

const SHOWN_ITEMS = 100;

interface Props {
  snapshotId: number;
  nodeIds: number[];
  onClose: () => void;
  onDone: (result: DeleteResult) => void;
}

function ItemList({ items }: { items: DeleteCheck[] }) {
  return (
    <ul className="mt-2 max-h-52 space-y-1 overflow-auto rounded bg-slate-950 px-3 py-2 text-xs">
      {items.slice(0, SHOWN_ITEMS).map((item) => (
        <li key={item.node_id} className="flex gap-3">
          <span className="min-w-0 flex-1 break-all text-slate-300">{item.path}</span>
          <span className="shrink-0 text-slate-400 tabular-nums">
            {formatBytes(item.allocated_bytes)}
          </span>
        </li>
      ))}
      {items.length > SHOWN_ITEMS && (
        <li className="text-slate-500">and {formatCount(items.length - SHOWN_ITEMS)} more</li>
      )}
    </ul>
  );
}

export function DeleteDialog({ snapshotId, nodeIds, onClose, onDone }: Props) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [checks, setChecks] = useState<DeleteCheck[] | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    dialog.current?.showModal();
    let active = true;
    checkDelete(snapshotId, nodeIds)
      .then((found) => {
        if (active) setChecks(found);
      })
      .catch((err) => {
        if (active) setError(describeError(err));
      });
    return () => {
      active = false;
    };
  }, [snapshotId, nodeIds]);

  const allowed = checks?.filter((c) => c.blocked === null) ?? [];
  const blocked = checks?.filter((c) => c.blocked !== null) ?? [];
  const refused = checks !== null && allowed.length === 0;

  const confirm = async () => {
    setBusy(true);
    setError("");
    try {
      onDone(await recycleNodes(snapshotId, allowed.map((c) => c.node_id)));
    } catch (err) {
      setError(describeError(err));
      setBusy(false);
    }
  };

  const bytes = allowed.reduce((sum, c) => sum + c.allocated_bytes, 0);
  const files = allowed.reduce((sum, c) => sum + (c.is_dir ? c.file_count : 1), 0);
  const title = refused
    ? blocked.length > 1
      ? "These items cannot be deleted here"
      : "This item cannot be deleted here"
    : allowed.length > 1
      ? `Move ${formatCount(allowed.length)} items to the Recycle Bin?`
      : "Move to the Recycle Bin?";

  return (
    <dialog
      ref={dialog}
      aria-labelledby="delete-title"
      onCancel={(e) => {
        e.preventDefault();
        if (!busy) onClose();
      }}
      className="m-auto w-[36rem] max-w-[90vw] rounded-lg border border-slate-700 bg-slate-900 p-5 text-sm text-slate-200 shadow-2xl backdrop:bg-black/60"
    >
      <h2 id="delete-title" className="text-base font-semibold text-slate-100">
        {title}
      </h2>
      {allowed.length > 0 && (
        <>
          <ItemList items={allowed} />
          <p className="mt-2 text-slate-300">
            {formatBytes(bytes)} in {formatCount(files)} {files === 1 ? "file" : "files"}
          </p>
          {allowed.some((c) => c.in_onedrive) && (
            <p className="mt-2 text-amber-300">
              {allowed.length > 1 ? "Some of this is" : "This is"} in OneDrive, so it will also be
              removed from the cloud and your other devices.
            </p>
          )}
          <p className="mt-2 text-xs text-slate-400">
            The space is freed once you empty the Recycle Bin. If something is too big for it, Windows
            asks before deleting that permanently.
          </p>
        </>
      )}
      {blocked.length > 0 && (
        <>
          {!refused && (
            <p className="mt-3 text-amber-300">
              {formatCount(blocked.length)} protected {blocked.length === 1 ? "item" : "items"} will
              be kept:
            </p>
          )}
          <ItemList items={blocked} />
          {[...new Set(blocked.map((c) => c.blocked))].map((reason) => (
            <p key={reason} className="mt-2 text-amber-300">
              {reason}
            </p>
          ))}
        </>
      )}
      {checks?.length === 0 && <p className="mt-3 text-slate-300">Nothing left to delete.</p>}
      {error && (
        <p role="alert" className="mt-3 text-rose-300">
          {error}
        </p>
      )}
      <div className="mt-5 flex justify-end gap-2">
        <button
          autoFocus
          disabled={busy}
          onClick={onClose}
          className="rounded-md border border-slate-600 px-3 py-1.5 hover:bg-slate-800 disabled:opacity-50"
        >
          {refused ? "Close" : "Cancel"}
        </button>
        {!refused && (
          <button
            disabled={!checks || busy}
            onClick={() => void confirm()}
            className="rounded-md bg-rose-600 px-3 py-1.5 font-medium text-white hover:bg-rose-500 disabled:opacity-50"
          >
            {busy ? "Moving…" : "Move to Recycle Bin"}
          </button>
        )}
      </div>
    </dialog>
  );
}
