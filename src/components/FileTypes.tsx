import { formatBytes, formatCount, formatPercent } from "../lib/format";
import { Insights } from "../lib/ipc";
import { ExtensionColor, OTHER_COLOR } from "../lib/treemap";

const COLUMNS = "minmax(160px,1fr) 104px 104px minmax(160px,2fr) 104px";

interface Props {
  insights: Insights;
  colors: Map<number, ExtensionColor>;
  totalAllocated: number;
  /** Runs a search such as `*.mp4`. */
  onSearch: (query: string) => void;
}

export function FileTypes({ insights, colors, totalAllocated, onSearch }: Props) {
  const { extensions, extension_total } = insights;
  return (
    <>
      <div className="border-b border-slate-800 px-4 py-1.5 text-xs text-slate-400">
        <strong className="text-slate-100">{formatCount(extension_total)}</strong> file types
        {extension_total > extensions.length &&
          ` — showing the ${formatCount(extensions.length)} largest`}{" "}
        · click a type to list its files
      </div>
      <div className="min-h-0 flex-1 overflow-auto text-[13px]">
        <div
          className="sticky top-0 z-10 grid h-7 items-center border-b border-slate-700 bg-slate-900 text-xs text-slate-400"
          style={{ gridTemplateColumns: COLUMNS }}
        >
          <span className="px-2">Type</span>
          <span className="px-2 text-right">Allocated</span>
          <span className="px-2 text-right">Size</span>
          <span className="px-2">% of scan</span>
          <span className="px-2 text-right">Files</span>
        </div>
        {extensions.map((e) => {
          const percent = totalAllocated > 0 ? (e.allocated_bytes * 100) / totalAllocated : 0;
          return (
            <button
              key={e.ext_id}
              // "(no extension)" and "(other)" are groups, not something a name search can find.
              disabled={!e.extension.startsWith(".")}
              onClick={() => onSearch(`*${e.extension}`)}
              className="grid h-[26px] w-full items-center text-left tabular-nums enabled:hover:bg-slate-800/60"
              style={{ gridTemplateColumns: COLUMNS }}
            >
              <span className="flex min-w-0 items-center gap-2 px-2">
                <span
                  className="h-2.5 w-2.5 shrink-0 rounded-sm"
                  style={{ background: colors.get(e.ext_id)?.color ?? OTHER_COLOR }}
                />
                <span className="truncate">{e.extension}</span>
              </span>
              <span className="px-2 text-right">{formatBytes(e.allocated_bytes)}</span>
              <span className="px-2 text-right text-slate-400">{formatBytes(e.logical_bytes)}</span>
              <span className="flex items-center gap-2 px-2">
                <span className="h-2 flex-1 overflow-hidden rounded-sm bg-slate-800">
                  <span className="block h-full bg-sky-500" style={{ width: `${percent}%` }} />
                </span>
                <span className="w-11 text-right text-xs text-slate-300">
                  {formatPercent(percent)}
                </span>
              </span>
              <span className="px-2 text-right text-slate-400">{formatCount(e.file_count)}</span>
            </button>
          );
        })}
      </div>
    </>
  );
}
