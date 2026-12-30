import { ExtensionStat } from "./ipc";

// Must match src-tauri/src/features/treemap.rs.
const HEADER_BYTES = 8;
const RECT_BYTES = 32;
export const HEADER_HEIGHT = 18;
const FLAG_DIR = 1;
const FLAG_HEADER = 2;

export interface TreemapBox {
  x: number;
  y: number;
  w: number;
  h: number;
  id: number;
  ext: number;
  depth: number;
  isDir: boolean;
  /** The folder box has a title bar. */
  hasHeader: boolean;
  /** Empty when the box has no room for a label. */
  name: string;
}

/** Parents come before their children, so drawing in order paints children on top. */
export function decodeTreemap(data: ArrayBuffer): TreemapBox[] {
  const bytes = new Uint8Array(data);
  const view = new DataView(bytes.buffer);
  const count = view.getUint32(0, true);
  const names = HEADER_BYTES + count * RECT_BYTES;
  const text = new TextDecoder();
  const boxes: TreemapBox[] = new Array(count);
  for (let i = 0; i < count; i++) {
    const o = HEADER_BYTES + i * RECT_BYTES;
    const flags = view.getUint8(o + 23);
    const start = names + view.getUint32(o + 24, true);
    const length = view.getUint32(o + 28, true);
    boxes[i] = {
      x: view.getFloat32(o, true),
      y: view.getFloat32(o + 4, true),
      w: view.getFloat32(o + 8, true),
      h: view.getFloat32(o + 12, true),
      id: view.getUint32(o + 16, true),
      ext: view.getUint16(o + 20, true),
      depth: view.getUint8(o + 22),
      isDir: (flags & FLAG_DIR) !== 0,
      hasHeader: (flags & FLAG_HEADER) !== 0,
      name: length ? text.decode(bytes.subarray(start, start + length)) : "",
    };
  }
  return boxes;
}

/** Deepest box under the point. */
export function boxAt(boxes: TreemapBox[], x: number, y: number, dirsOnly = false) {
  for (let i = boxes.length - 1; i >= 0; i--) {
    const b = boxes[i]!;
    if (x >= b.x && y >= b.y && x < b.x + b.w && y < b.y + b.h && (b.isDir || !dirsOnly)) return b;
  }
  return null;
}

/** Categorical slots for a dark surface, assigned in this order and never cycled. */
const PALETTE = [
  "#338ced",
  "#e76624",
  "#00a888",
  "#d28e05",
  "#e24d8b",
  "#0aac23",
  "#9887ef",
  "#eb6263",
];
export const OTHER_COLOR = "#4b5563";
const FIRST_REAL_EXT_ID = 2; // 0 = no extension, 1 = other

export interface ExtensionColor {
  extension: string;
  color: string;
}

/**
 * Colors for the extensions that use the most space in the whole scan. They stay the same while
 * zooming, so a color always means the same file type.
 */
export function extensionColors(extensions: ExtensionStat[]): Map<number, ExtensionColor> {
  const named = extensions.filter((e) => e.ext_id >= FIRST_REAL_EXT_ID).slice(0, PALETTE.length);
  return new Map(
    named.map((e, i) => [e.ext_id, { extension: e.extension, color: PALETTE[i] ?? OTHER_COLOR }]),
  );
}

const FONT = '11px "Segoe UI Variable Text", "Segoe UI", system-ui, sans-serif';
const FOLDER_FILLS = ["#1e293b", "#172033"];

function drawLabel(
  ctx: CanvasRenderingContext2D,
  name: string,
  x: number,
  y: number,
  maxWidth: number,
) {
  let text = name;
  if (ctx.measureText(text).width > maxWidth) {
    let lo = 0;
    let hi = name.length;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (ctx.measureText(name.slice(0, mid) + "…").width <= maxWidth) lo = mid;
      else hi = mid - 1;
    }
    if (lo < 3) return;
    text = name.slice(0, lo) + "…";
  }
  ctx.fillText(text, x, y);
}

export function drawTreemap(
  canvas: HTMLCanvasElement,
  boxes: TreemapBox[],
  colors: Map<number, ExtensionColor>,
  width: number,
  height: number,
) {
  const scale = window.devicePixelRatio || 1;
  canvas.width = Math.round(width * scale);
  canvas.height = Math.round(height * scale);
  const ctx = canvas.getContext("2d");
  if (!ctx) return;
  ctx.scale(scale, scale);
  ctx.font = FONT;
  ctx.textBaseline = "middle";

  for (const b of boxes) {
    const color = colors.get(b.ext)?.color;
    ctx.fillStyle = b.isDir
      ? FOLDER_FILLS[b.depth % FOLDER_FILLS.length]!
      : (color ?? OTHER_COLOR);
    // Half a pixel on each side leaves a 1px gap between neighbours.
    ctx.fillRect(b.x + 0.5, b.y + 0.5, Math.max(b.w - 1, 0.5), Math.max(b.h - 1, 0.5));
    if (!b.name) continue;
    if (b.hasHeader) {
      ctx.fillStyle = "#e2e8f0";
      drawLabel(ctx, b.name, b.x + 5, b.y + HEADER_HEIGHT / 2 + 0.5, b.w - 10);
    } else {
      ctx.fillStyle = color && !b.isDir ? "#0b1220" : "#f1f5f9";
      drawLabel(ctx, b.name, b.x + 4, b.y + Math.min(b.h / 2, 10), b.w - 8);
    }
  }
}
