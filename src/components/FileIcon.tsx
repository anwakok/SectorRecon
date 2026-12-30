import { useEffect, useSyncExternalStore } from "react";
import { getFileIcon } from "../lib/ipc";

const FOLDER_KEY = "/";
/** Extension -> data URL. An empty string means Windows has no icon for it. */
const icons = new Map<string, string>();
const requested = new Set<string>();
const listeners = new Set<() => void>();

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

function toDataUrl(pixels: Uint8ClampedArray<ArrayBuffer>): string {
  const side = Math.sqrt(pixels.length / 4);
  if (side < 1 || !Number.isInteger(side)) return "";
  const canvas = document.createElement("canvas");
  canvas.width = side;
  canvas.height = side;
  canvas.getContext("2d")?.putImageData(new ImageData(pixels, side, side), 0, 0);
  return canvas.toDataURL();
}

async function request(key: string) {
  if (requested.has(key)) return;
  requested.add(key);
  let url = "";
  try {
    const isDir = key === FOLDER_KEY;
    url = toDataUrl(new Uint8ClampedArray(await getFileIcon(isDir ? "" : key, isDir)));
  } catch (err) {
    console.warn("icon lookup failed", key, err);
  }
  icons.set(key, url);
  for (const listener of listeners) listener();
}

export function FileIcon({ extension, isDir }: { extension: string; isDir: boolean }) {
  const key = isDir ? FOLDER_KEY : extension;
  const url = useSyncExternalStore(subscribe, () => icons.get(key));
  useEffect(() => {
    void request(key);
  }, [key]);

  return url ? (
    <img src={url} alt="" draggable={false} className="h-4 w-4 shrink-0" />
  ) : (
    <span className="h-4 w-4 shrink-0" />
  );
}
