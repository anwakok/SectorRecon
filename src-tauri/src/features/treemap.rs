//! Squarified treemap (Bruls, Huizing, van Wijk) of one folder, packed as binary for the canvas.

use crate::arena::FlatTreeArena;
use crate::error::ScanError;

pub const MAX_SIDE: f32 = 8_192.0;
/// Boxes below this area (px²) are left as folder background. Children are laid out largest
/// first, so the first one that is too small ends its folder.
const MIN_AREA: f64 = 12.0;
const MIN_FOLDER_SIDE: f32 = 6.0;
pub const HEADER_HEIGHT: f32 = 18.0;
const LABEL_MIN_WIDTH: f32 = 44.0;
const LABEL_MIN_HEIGHT: f32 = 15.0;
const MAX_DEPTH: u8 = 128;

pub const FLAG_DIR: u8 = 1;
/// The folder box has a title bar of `HEADER_HEIGHT` above its contents.
pub const FLAG_HEADER: u8 = 2;

pub const HEADER_BYTES: usize = 8;
pub const RECT_BYTES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct TreemapRect {
    pub area: Area,
    pub node_id: u32,
    pub depth: u8,
    pub flags: u8,
}

/// Lays out everything below `root` that is large enough to see. Parents come before children.
pub fn layout(
    arena: &FlatTreeArena,
    root: u32,
    width: f32,
    height: f32,
) -> Result<Vec<TreemapRect>, ScanError> {
    if !arena.node(root).is_some_and(|n| n.is_dir()) {
        return Err(ScanError::InvalidNodeId(root));
    }
    let mut rects = Vec::new();
    if !(width >= 1.0 && height >= 1.0) {
        return Ok(rects);
    }
    let full = Area {
        x: 0.0,
        y: 0.0,
        w: width.min(MAX_SIDE),
        h: height.min(MAX_SIDE),
    };

    let mut pending = vec![(root, full, 0u8)];
    let mut children: Vec<(u64, u32)> = Vec::new();
    while let Some((folder, inner, depth)) = pending.pop() {
        children.clear();
        children.extend(
            arena
                .children_ids(folder)
                .into_iter()
                .map(|id| (arena.nodes[id as usize].allocated, id))
                .filter(|&(size, _)| size > 0),
        );
        children.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        squarify(&children, inner, |id, area| {
            let is_dir = arena.nodes[id as usize].is_dir();
            let mut flags = 0;
            if is_dir {
                flags |= FLAG_DIR;
                if area.w >= LABEL_MIN_WIDTH && area.h >= HEADER_HEIGHT * 2.0 {
                    flags |= FLAG_HEADER;
                }
                if area.w.min(area.h) >= MIN_FOLDER_SIDE && depth < MAX_DEPTH {
                    pending.push((id, contents(area, flags), depth + 1));
                }
            }
            rects.push(TreemapRect {
                area,
                node_id: id,
                depth,
                flags,
            });
        });
    }
    Ok(rects)
}

/// Space left for children inside a folder's frame and title bar.
fn contents(area: Area, flags: u8) -> Area {
    let (pad, top) = if flags & FLAG_HEADER != 0 {
        (2.0, HEADER_HEIGHT)
    } else {
        (1.0, 1.0)
    };
    Area {
        x: area.x + pad,
        y: area.y + top,
        w: area.w - 2.0 * pad,
        h: area.h - top - pad,
    }
}

/// `children` must be sorted by size, largest first, with no zero sizes.
fn squarify(children: &[(u64, u32)], area: Area, mut place: impl FnMut(u32, Area)) {
    let total: f64 = children.iter().map(|&(size, _)| size as f64).sum();
    let (mut x, mut y) = (f64::from(area.x), f64::from(area.y));
    let (mut w, mut h) = (f64::from(area.w), f64::from(area.h));
    if total <= 0.0 || w <= 0.0 || h <= 0.0 {
        return;
    }
    let scale = w * h / total;

    let mut i = 0;
    while i < children.len() {
        let largest = children[i].0 as f64 * scale;
        let side = w.min(h);
        if largest < MIN_AREA || side <= 0.0 {
            return;
        }
        // Grow the strip while its worst aspect ratio keeps improving.
        let (mut strip, mut worst, mut end) = (0.0, f64::INFINITY, i);
        while end < children.len() {
            let a = children[end].0 as f64 * scale;
            let s = strip + a;
            let ratio = (side * side * largest / (s * s)).max(s * s / (side * side * a));
            if ratio > worst {
                break;
            }
            (strip, worst) = (s, ratio);
            end += 1;
        }

        let thickness = strip / side;
        let mut along = 0.0;
        for &(size, id) in &children[i..end] {
            let length = size as f64 * scale / thickness;
            let (bx, by, bw, bh) = if w >= h {
                (x, y + along, thickness, length)
            } else {
                (x + along, y, length, thickness)
            };
            along += length;
            if bw >= 1.0 && bh >= 1.0 {
                place(
                    id,
                    Area {
                        x: bx as f32,
                        y: by as f32,
                        w: bw as f32,
                        h: bh as f32,
                    },
                );
            }
        }
        if w >= h {
            x += thickness;
            w -= thickness;
        } else {
            y += thickness;
            h -= thickness;
        }
        i = end;
    }
}

/// Little-endian layout, decoded by `src/lib/treemap.ts`:
/// `count: u32, reserved: u32`, then per box
/// `x, y, w, h: f32, node_id: u32, ext_id: u16, depth: u8, flags: u8, name_offset: u32,
/// name_bytes: u32`, then all names as UTF-8. Only boxes with room for a label carry a name.
pub fn encode(arena: &FlatTreeArena, rects: &[TreemapRect]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_BYTES + rects.len() * RECT_BYTES);
    let mut names: Vec<u8> = Vec::new();
    out.extend((rects.len() as u32).to_le_bytes());
    out.extend(0u32.to_le_bytes());
    for r in rects {
        let a = r.area;
        for v in [a.x, a.y, a.w, a.h] {
            out.extend(v.to_le_bytes());
        }
        // Folders without a title bar get no label: their children would be painted over it.
        let has_label = r.flags & FLAG_HEADER != 0
            || (r.flags & FLAG_DIR == 0 && a.w >= LABEL_MIN_WIDTH && a.h >= LABEL_MIN_HEIGHT);
        let name = if has_label { arena.node_name(r.node_id) } else { "" };
        out.extend(r.node_id.to_le_bytes());
        out.extend(arena.nodes[r.node_id as usize].ext_id.to_le_bytes());
        out.extend([r.depth, r.flags]);
        out.extend((names.len() as u32).to_le_bytes());
        out.extend((name.len() as u32).to_le_bytes());
        names.extend_from_slice(name.as_bytes());
    }
    out.extend_from_slice(&names);
    out
}
