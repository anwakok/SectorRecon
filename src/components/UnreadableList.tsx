import { useEffect, useState } from "react";
import { formatCount } from "../lib/format";
import { describeError, getUnreadable, ItemRef, UnreadableFolders } from "../lib/ipc";
import { LocatedList } from "./LocatedList";

interface Props {
  snapshotId: number;
  /** Changes when the scan was updated. */
  revision: number;
  isElevated: boolean;
  onOpen: (id: number) => void;
  onMenu: (item: ItemRef, x: number, y: number) => void;
  onError: (message: string) => void;
  marked: ReadonlySet<number>;
  onMarked: (ids: ReadonlySet<number>) => void;
}

export function UnreadableList({ snapshotId, revision, isElevated, onError, ...list }: Props) {
  const [found, setFound] = useState<UnreadableFolders | null>(null);

  useEffect(() => {
    let active = true;
    getUnreadable(snapshotId)
      .then((result) => {
        if (active) setFound(result);
      })
      .catch((err) => onError(`Failed to list unreadable folders: ${describeError(err)}`));
    return () => {
      active = false;
    };
  }, [snapshotId, revision, onError]);

  if (!found) return null;
  return (
    <LocatedList
      {...list}
      rows={found.rows}
      caption={
        found.total === 0 ? (
          "No folder is marked as unreadable. The scan met damaged or just-deleted entries instead."
        ) : (
          <>
            <strong className="text-slate-100">{formatCount(found.total)}</strong> folders could not
            be fully read
            {found.total > found.rows.length && ` — showing ${formatCount(found.rows.length)}`}
            {isElevated ? "." : ". Scanning as administrator can read most of them."}
          </>
        )
      }
    />
  );
}
