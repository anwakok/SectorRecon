use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use sector_recon_lib::arena::{
    FlatTreeArena, PreparedChildBatch, ScannerEngineKind, NODE_FLAG_IS_DIR,
};
use sector_recon_lib::features::rows::node_info;
use sector_recon_lib::features::treemap::{
    encode, layout, Area, FLAG_DIR, HEADER_BYTES, RECT_BYTES,
};
use sector_recon_lib::scanner::{execute_hybrid_scan, ScanModePreference, ScanProgressCounters};

fn new_arena() -> FlatTreeArena {
    FlatTreeArena::with_capacity(
        OsString::from("C:\\T"),
        OsStr::new("\\\\?\\C:\\T").encode_wide().collect(),
        ScannerEngineKind::ParallelWalker,
        64,
    )
    .unwrap()
}

fn add(arena: &mut FlatTreeArena, parent: u32, items: &[(String, bool, u64)]) -> u32 {
    let mut batch = PreparedChildBatch::with_capacity(items.len());
    for (name, is_dir, size) in items {
        let wide: Vec<u16> = name.encode_utf16().collect();
        let flags = if *is_dir { NODE_FLAG_IS_DIR } else { 0 };
        batch.push_entry(&wide, *size, *size, 0, flags).unwrap();
    }
    arena.append_prepared_batch(parent, &batch).unwrap()
}

fn rng(seed: u64) -> impl FnMut() -> usize {
    let mut s = seed;
    move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s >> 8) as usize
    }
}

fn random_tree(seed: u64) -> FlatTreeArena {
    let mut arena = new_arena();
    let mut next = rng(seed);
    let mut folders = vec![0u32];
    for _ in 0..60 {
        let parent = folders.swap_remove(next() % folders.len());
        let items: Vec<_> = (0..1 + next() % 40)
            .map(|i| {
                // Sizes span many orders of magnitude, as on a real drive.
                let size = (next() as u64 % 1_000) << (next() % 30);
                (format!("n{i}.x{}", next() % 5), next() % 4 == 0, size)
            })
            .collect();
        let base = add(&mut arena, parent, &items);
        folders.extend(
            items
                .iter()
                .enumerate()
                .filter(|(_, item)| item.1)
                .map(|(i, _)| base + i as u32),
        );
        if folders.is_empty() {
            break;
        }
    }
    arena.finalize_aggregation();
    arena
}

fn overlap(a: Area, b: Area) -> f32 {
    let w = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
    let h = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
    w.min(h)
}

#[test]
fn boxes_stay_inside_their_folder_and_never_overlap() {
    const EPS: f32 = 0.02;
    for seed in 1..=60 {
        let arena = random_tree(seed);
        let (w, h) = (300.0 + seed as f32 * 17.0, 900.0 - seed as f32 * 11.0);
        let rects = layout(&arena, 0, w, h).unwrap();
        let mut seen: HashMap<u32, Area> = HashMap::from([(0, Area { x: 0.0, y: 0.0, w, h })]);
        let mut siblings: HashMap<u32, Vec<(u32, Area)>> = HashMap::new();
        for r in &rects {
            let a = r.area;
            let node = arena.node(r.node_id).unwrap();
            let outer = seen[&node.parent]; // also proves parents come first
            assert!(
                a.x >= outer.x - EPS
                    && a.y >= outer.y - EPS
                    && a.x + a.w <= outer.x + outer.w + EPS
                    && a.y + a.h <= outer.y + outer.h + EPS,
                "seed {seed}: {a:?} leaves {outer:?}"
            );
            assert!(a.w >= 1.0 && a.h >= 1.0);
            assert_eq!(r.flags & FLAG_DIR != 0, node.is_dir());
            assert!(seen.insert(r.node_id, a).is_none(), "drawn twice");
            siblings.entry(node.parent).or_default().push((r.node_id, a));
        }
        for group in siblings.values() {
            for (i, &(id_a, a)) in group.iter().enumerate() {
                for &(id_b, b) in &group[i + 1..] {
                    assert!(overlap(a, b) <= EPS, "seed {seed}: {id_a} overlaps {id_b}");
                    // Area is proportional to size within one folder.
                    let (sa, sb) = (
                        arena.node(id_a).unwrap().allocated as f64,
                        arena.node(id_b).unwrap().allocated as f64,
                    );
                    let (ka, kb) = (f64::from(a.w * a.h) / sa, f64::from(b.w * b.h) / sb);
                    assert!((ka / kb - 1.0).abs() < 0.02, "seed {seed}: {ka} vs {kb}");
                }
            }
        }
    }
}

#[test]
fn odd_inputs_are_handled() {
    let mut arena = new_arena();
    let base = add(
        &mut arena,
        0,
        &[("empty".into(), true, 0), ("only.bin".into(), false, 7)],
    );
    arena.finalize_aggregation();
    let only = layout(&arena, 0, 100.0, 50.0).unwrap();
    assert_eq!(only.len(), 1);
    assert_eq!(only[0].area, Area { x: 0.0, y: 0.0, w: 100.0, h: 50.0 });

    assert!(layout(&arena, base, 100.0, 50.0).unwrap().is_empty(), "empty folder");
    assert!(layout(&arena, base + 1, 100.0, 50.0).is_err(), "a file has no treemap");
    assert!(layout(&arena, 9_999, 100.0, 50.0).is_err());
    for (w, h) in [(0.0, 10.0), (-5.0, 10.0), (f32::NAN, 10.0)] {
        assert!(layout(&arena, 0, w, h).unwrap().is_empty());
    }
    assert!(layout(&arena, 0, f32::INFINITY, 10.0).unwrap()[0].area.w <= 8_192.0);
}

#[test]
fn encoded_boxes_decode_to_the_same_values() {
    let arena = random_tree(5);
    let rects = layout(&arena, 0, 1200.0, 700.0).unwrap();
    let bytes = encode(&arena, &rects);
    let u32_at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
    assert_eq!(u32_at(0) as usize, rects.len());
    let names = HEADER_BYTES + rects.len() * RECT_BYTES;
    let mut labelled = 0;
    for (i, r) in rects.iter().enumerate() {
        let o = HEADER_BYTES + i * RECT_BYTES;
        assert_eq!(f32::from_bits(u32_at(o)), r.area.x);
        assert_eq!(f32::from_bits(u32_at(o + 12)), r.area.h);
        assert_eq!(u32_at(o + 16), r.node_id);
        assert_eq!((bytes[o + 22], bytes[o + 23]), (r.depth, r.flags));
        let (start, len) = (names + u32_at(o + 24) as usize, u32_at(o + 28) as usize);
        if len > 0 {
            labelled += 1;
            assert_eq!(&bytes[start..start + len], arena.node_name(r.node_id).as_bytes());
        }
    }
    assert!(labelled > 0);
}

#[test]
fn node_info_lists_ancestors_from_the_root() {
    let mut arena = new_arena();
    let a = add(&mut arena, 0, &[("a".into(), true, 0)]);
    let f = add(&mut arena, a, &[("f.txt".into(), false, 9)]);
    arena.finalize_aggregation();
    let info = node_info(&arena, f).unwrap();
    assert_eq!(info.path, "C:\\T\\a\\f.txt");
    let ids: Vec<u32> = info.ancestors.iter().map(|c| c.node_id).collect();
    assert_eq!(ids, vec![0, a, f]);
    let root = node_info(&arena, 0).unwrap();
    assert_eq!((root.name.as_str(), root.ancestors.len()), ("C:\\T", 1));
    assert!(node_info(&arena, 999).is_err());
}

/// `cargo test --release --test phase4_treemap_tests real_drive -- --ignored --nocapture`
#[test]
#[ignore = "scans a whole real drive"]
fn real_drive_treemap_speed() {
    let arena = execute_hybrid_scan(
        OsStr::new("C:\\"),
        ScanModePreference::Walker,
        &AtomicBool::new(false),
        &ScanProgressCounters::default(),
    )
    .expect("scan");
    for (w, h) in [(1380.0, 760.0), (2560.0, 1300.0)] {
        let t = Instant::now();
        let rects = layout(&arena, 0, w, h).unwrap();
        let bytes = encode(&arena, &rects);
        println!("{w}x{h}: {} boxes, {} bytes in {:?}", rects.len(), bytes.len(), t.elapsed());
    }
}
