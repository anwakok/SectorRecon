use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use sector_recon_lib::arena::{
    FlatTreeArena, PreparedChildBatch, ScannerEngineKind, NODE_FLAG_IS_DIR,
};
use sector_recon_lib::features::icons::icon_rgba;
use sector_recon_lib::features::rows::{children_page, locate, SortColumn};
use sector_recon_lib::features::search::search_names;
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

#[test]
fn pages_join_into_one_stable_sorted_list() {
    let mut arena = new_arena();
    let mut next = rng(7);
    // Few distinct sizes, so that ordering must rely on the tie-breakers.
    let items: Vec<_> = (0..2_345)
        .map(|i| (format!("f{:04}.dat", (i * 7919) % 2_345), i % 10 == 0, (next() % 5) as u64))
        .collect();
    add(&mut arena, 0, &items);
    arena.finalize_aggregation();

    for sort in [
        SortColumn::Allocated,
        SortColumn::Logical,
        SortColumn::Name,
        SortColumn::Files,
        SortColumn::Modified,
    ] {
        for desc in [true, false] {
            let mut seen = Vec::new();
            for offset in (0..).step_by(500) {
                let page = children_page(&arena, 0, sort, desc, offset, 500).unwrap();
                assert_eq!(page.total, 2_345);
                if page.rows.is_empty() {
                    break;
                }
                seen.extend(page.rows);
            }
            let mut ids: Vec<u32> = seen.iter().map(|r| r.node_id).collect();
            for (i, id) in ids.iter().enumerate().step_by(371) {
                let steps = locate(&arena, *id, sort, desc).unwrap();
                assert_eq!((steps.len(), steps[0].index), (1, i));
            }
            ids.sort_unstable();
            ids.dedup();
            assert_eq!(ids.len(), 2_345, "no row lost or repeated across pages");
            if matches!(sort, SortColumn::Allocated) {
                assert!(seen.windows(2).all(|w| if desc {
                    w[0].allocated_bytes >= w[1].allocated_bytes
                } else {
                    w[0].allocated_bytes <= w[1].allocated_bytes
                }));
            }
        }
    }
    assert!(children_page(&arena, 99_999, SortColumn::Name, true, 0, 10).is_err());
}

#[test]
fn locate_returns_every_step_from_the_root() {
    let mut arena = new_arena();
    let a = add(&mut arena, 0, &[("a".into(), true, 0), ("z.bin".into(), false, 10)]);
    let b = add(&mut arena, a, &[("small".into(), false, 1), ("b".into(), true, 0)]) + 1;
    let c = add(&mut arena, b, &[("deep.txt".into(), false, 500)]);
    arena.finalize_aggregation();

    let steps = locate(&arena, c, SortColumn::Allocated, true).unwrap();
    let ids: Vec<_> = steps.iter().map(|s| (s.node_id, s.parent_id, s.index)).collect();
    assert_eq!(ids, vec![(a, 0, 0), (b, a, 0), (c, b, 0)]);
    assert!(locate(&arena, 12_345, SortColumn::Name, true).is_err());
}

/// Compares the SIMD search with a naive scan, across chunk borders and neighbouring names.
#[test]
fn search_agrees_with_a_naive_scan() {
    let mut arena = new_arena();
    let mut next = rng(42);
    let parts = ["ab", "Ab", "b", "a", ".", "รังสิต", "ภาพ", "É", "é", "x1", "MP4", "mp4", " "];
    let items: Vec<_> = (0..70_000)
        .map(|_| {
            let name: String = (0..1 + next() % 4).map(|_| parts[next() % parts.len()]).collect();
            (name, next() % 9 == 0, (next() % 1_000) as u64)
        })
        .collect();
    add(&mut arena, 0, &items);
    arena.finalize_aggregation();

    for query in ["ab", "AB", "bab", "a", "รังสิต", "ภาพ", "é", "x1mp4", "*.mp4", "*.MP4", "zzz", "."] {
        let lowered = query.to_ascii_lowercase();
        let expected = items
            .iter()
            .filter(|(name, is_dir, _)| {
                let name = name.to_ascii_lowercase();
                match lowered.strip_prefix('*') {
                    Some(suffix) => !is_dir && name.ends_with(suffix),
                    None => name.contains(&lowered),
                }
            })
            .count() as u64;
        let result = search_names(&arena, query, 300);
        assert_eq!(result.total, expected, "{query}");
        assert_eq!(result.hits.len() as u64, expected.min(300), "{query}");
        assert!(result
            .hits
            .windows(2)
            .all(|w| w[0].row.allocated_bytes >= w[1].row.allocated_bytes));
    }
    assert_eq!(search_names(&arena, "  ", 10).total, 0);
}

#[test]
fn shell_icons_are_square_and_visible() {
    for (ext, is_dir) in [("", true), ("txt", false), ("exe", false), ("", false), ("a/b", false)] {
        let px = icon_rgba(ext, is_dir).expect("icon");
        let side = ((px.len() / 4) as f64).sqrt() as usize;
        assert_eq!(side * side * 4, px.len());
        assert!(px.chunks_exact(4).any(|p| p[3] > 0), "{ext} fully transparent");
    }
}

/// `cargo test --release --test phase3_query_tests real_drive -- --ignored --nocapture`
#[test]
#[ignore = "scans a whole real drive"]
fn real_drive_query_speed() {
    let arena = execute_hybrid_scan(
        OsStr::new("C:\\"),
        ScanModePreference::Walker,
        &AtomicBool::new(false),
        &ScanProgressCounters::default(),
    )
    .expect("scan");
    println!("nodes={} pool={}", arena.node_count(), arena.string_pool.len());
    for query in ["treesize", "*.mp4", ".dll", "e", "รังสิต", "no_such_name_zz"] {
        let runs: Vec<_> = (0..5).map(|_| search_names(&arena, query, 500)).collect();
        let times: Vec<_> = runs.iter().map(|r| r.elapsed_us).collect();
        println!("search {query:?}: total={} us={times:?}", runs[0].total);
    }
    let widest = (0..arena.node_count() as u32)
        .max_by_key(|&id| arena.children_ids(id).len())
        .unwrap();
    for sort in [SortColumn::Allocated, SortColumn::Name] {
        let t = Instant::now();
        let page = children_page(&arena, widest, sort, true, 0, 500).unwrap();
        println!("widest folder: {} children, {sort:?} page in {:?}", page.total, t.elapsed());
    }
}
