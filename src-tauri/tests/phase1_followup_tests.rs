use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sector_recon_lib::arena::{
    FlatTreeArena, PreparedChildBatch, ScannerEngineKind, NODE_FLAG_IS_DIR,
};
use sector_recon_lib::error::ScanError;
use sector_recon_lib::scanner::{
    execute_hybrid_scan, list_system_drives, ScanModePreference, ScanProgressCounters,
};

const CANCEL_BUDGET: Duration = Duration::from_millis(50);

/// Starts a scan, cancels it once `ready` is true, and returns the outcome plus stop latency.
fn cancel_when(
    root: OsString,
    ready: impl Fn(&ScanProgressCounters) -> bool,
) -> (Result<(), ScanError>, Duration, Arc<ScanProgressCounters>) {
    let cancel = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(ScanProgressCounters::default());
    let (worker_cancel, worker_progress) = (Arc::clone(&cancel), Arc::clone(&progress));
    let worker = std::thread::spawn(move || {
        let res = execute_hybrid_scan(
            &root,
            ScanModePreference::Walker,
            &worker_cancel,
            &worker_progress,
        )
        .map(|_| ());
        (res, Instant::now())
    });

    while !ready(&progress) && !worker.is_finished() {
        std::hint::spin_loop();
    }
    let cancelled_at = Instant::now();
    cancel.store(true, Ordering::Release);
    let (res, stopped_at) = worker.join().expect("scan thread");
    (
        res,
        stopped_at.saturating_duration_since(cancelled_at),
        progress,
    )
}

#[test]
fn cancel_during_active_scan_stops_within_budget() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("rts_midcancel_{}_{nanos}", std::process::id()));
    for i in 0..60 {
        for j in 0..50 {
            fs::create_dir_all(base.join(format!("d{i}")).join(format!("s{j}"))).unwrap();
        }
    }
    let total_dirs = 1 + 60 + 60 * 50;

    let (res, latency, progress) = cancel_when(base.clone().into_os_string(), |p| {
        p.dirs_scanned.load(Ordering::Relaxed) > 0
    });
    let scanned = progress.dirs_scanned.load(Ordering::Relaxed);
    let _ = fs::remove_dir_all(&base);

    assert!(matches!(res, Err(ScanError::Cancelled)), "got {res:?}");
    assert!(
        scanned > 0 && scanned < total_dirs,
        "must cancel mid-scan, scanned {scanned}/{total_dirs}"
    );
    assert!(latency < CANCEL_BUDGET, "cancel took {latency:?}");
}

fn add(arena: &mut FlatTreeArena, parent: u32, items: &[(&str, bool, u64)]) -> u32 {
    let mut batch = PreparedChildBatch::with_capacity(items.len());
    for &(name, is_dir, size) in items {
        let wide: Vec<u16> = name.encode_utf16().collect();
        let flags = if is_dir { NODE_FLAG_IS_DIR } else { 0 };
        batch.push_entry(&wide, size, size, 0, flags).unwrap();
    }
    arena.append_prepared_batch(parent, &batch).unwrap()
}

#[test]
fn dev_caches_need_project_markers_and_never_nest_or_list_git() {
    let mut arena = FlatTreeArena::with_capacity(
        OsString::from("C:\\T"),
        OsStr::new("\\\\?\\C:\\T").encode_wide().collect(),
        ScannerEngineKind::ParallelWalker,
        64,
    )
    .unwrap();

    let top = add(&mut arena, 0, &[("proj", true, 0), ("photos", true, 0)]);
    let (proj, photos) = (top, top + 1);

    let p = add(
        &mut arena,
        proj,
        &[
            ("Cargo.toml", false, 10),
            ("target", true, 0),
            (".git", true, 0),
            ("node_modules", true, 0),
            ("package.json", false, 10),
        ],
    );
    let (target, git, node_modules) = (p + 1, p + 2, p + 3);
    add(&mut arena, target, &[("app.exe", false, 5_000)]);
    add(&mut arena, git, &[("pack", false, 9_000)]);
    let inner = add(
        &mut arena,
        node_modules,
        &[("a.js", false, 1_000), ("node_modules", true, 0)],
    );
    add(&mut arena, inner + 1, &[("b.js", false, 2_000)]);

    // Same folder names without any project file next to them are ordinary user data.
    let u = add(
        &mut arena,
        photos,
        &[("build", true, 0), ("target", true, 0), ("dist", true, 0)],
    );
    for id in [u, u + 1, u + 2] {
        add(&mut arena, id, &[("photo.jpg", false, 50_000)]);
    }

    arena.finalize_aggregation();
    let found: Vec<(u32, u64)> = arena
        .dev_caches
        .iter()
        .map(|c| (c.node_id, c.allocated_bytes))
        .collect();
    assert_eq!(found, vec![(target, 5_000), (node_modules, 3_000)]);
}

#[test]
fn installed_software_is_never_listed_as_a_dev_cache() {
    let new_arena = |root: &str| {
        FlatTreeArena::with_capacity(
            OsString::from(root),
            OsStr::new(&format!("\\\\?\\{root}")).encode_wide().collect(),
            ScannerEngineKind::ParallelWalker,
            64,
        )
        .unwrap()
    };
    // Adds <parent>\package.json and <parent>\node_modules\a.js; returns the node_modules id.
    let project = |arena: &mut FlatTreeArena, parent: u32| {
        let base = add(arena, parent, &[("package.json", false, 1), ("node_modules", true, 0)]);
        add(arena, base + 1, &[("a.js", false, 4_096)]);
        base + 1
    };
    let listed = |arena: &mut FlatTreeArena| {
        arena.finalize_aggregation();
        let mut ids: Vec<u32> = arena.dev_caches.iter().map(|c| c.node_id).collect();
        ids.sort_unstable();
        ids
    };

    let mut arena = new_arena("C:\\");
    let top = add(
        &mut arena,
        0,
        &[("Program Files", true, 0), ("Windows", true, 0), ("me", true, 0)],
    );
    for system in [top, top + 1] {
        let app = add(&mut arena, system, &[("app", true, 0)]);
        project(&mut arena, app);
    }
    let me = add(
        &mut arena,
        top + 2,
        &[("AppData", true, 0), (".vscode", true, 0), ("code", true, 0), ("loose", true, 0)],
    );
    let programs = add(&mut arena, me, &[("Programs", true, 0)]);
    project(&mut arena, programs);
    let extensions = add(&mut arena, me + 1, &[("extensions", true, 0)]);
    project(&mut arena, extensions);
    // A Flutter-style "windows" folder inside a project is not C:\Windows.
    let code = add(&mut arena, me + 2, &[("windows", true, 0)]);
    let own = project(&mut arena, code);
    // Without a package.json there is nothing to rebuild it from.
    let loose = add(&mut arena, me + 3, &[("node_modules", true, 0)]);
    add(&mut arena, loose, &[("b.js", false, 4_096)]);
    assert_eq!(listed(&mut arena), vec![own]);

    // Same rule when the scan starts inside one of those folders.
    for (root, expected) in [
        ("C:\\Program Files\\app", 0),
        ("C:\\Users\\me\\AppData\\Local", 0),
        ("C:\\Users\\me\\.cache\\runtime", 0),
        ("D:\\work\\windows", 1),
    ] {
        let mut arena = new_arena(root);
        project(&mut arena, 0);
        assert_eq!(listed(&mut arena).len(), expected, "{root}");
    }
}

/// Read-only check on a real drive. Run explicitly:
/// `cargo test --test phase1_followup_tests real_drive -- --ignored --nocapture`
#[test]
#[ignore = "scans a whole real drive"]
fn real_drive_scan_and_cancel() {
    let root = std::env::var_os("RTS_SCAN_ROOT").unwrap_or_else(|| OsString::from("C:\\"));

    let (res, latency, progress) = cancel_when(root.clone(), |p| {
        p.files_scanned.load(Ordering::Relaxed) > 300_000
    });
    println!(
        "cancel after {} files: {res:?} in {latency:?}",
        progress.files_scanned.load(Ordering::Relaxed)
    );

    let progress = ScanProgressCounters::default();
    let arena = execute_hybrid_scan(
        &root,
        ScanModePreference::Walker,
        &AtomicBool::new(false),
        &progress,
    )
    .expect("scan real drive");
    let node = arena.node(0).unwrap();
    println!(
        "files={} dirs={} allocated={} logical={} errors={} ms={}",
        node.file_count,
        node.dir_count,
        node.allocated,
        node.logical,
        arena.error_count,
        arena.scan_duration_ms
    );
    let root_str = root.to_string_lossy();
    if let Some(d) = list_system_drives()
        .into_iter()
        .find(|d| d.root.eq_ignore_ascii_case(&root_str))
    {
        println!(
            "drive used={} scanned/used={:.1}%",
            d.used_bytes,
            node.allocated as f64 * 100.0 / d.used_bytes as f64
        );
    }
    assert!(matches!(res, Err(ScanError::Cancelled)));
    assert!(latency < CANCEL_BUDGET, "cancel took {latency:?}");
}
