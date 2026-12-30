use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sector_recon_lib::arena::{FlatTreeArena, NODE_FLAG_HARDLINK_DUP};
use sector_recon_lib::features::changes::{
    apply_folders, changed_folders, sync_after_delete, ChangeTracker,
};
use sector_recon_lib::features::guard::{blocked_reason, protected_folders, Protected};
use sector_recon_lib::features::history::{self, ChangeKind};
use sector_recon_lib::features::search::search_names;
use sector_recon_lib::features::shell;
use sector_recon_lib::scanner::{
    execute_hybrid_scan, normalize_scan_root, ScanModePreference, ScanProgressCounters,
};
use sector_recon_lib::state::ScanSnapshot;
use windows::Win32::Foundation::HWND;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("rts_p5_{name}_{}_{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scan(root: &Path) -> FlatTreeArena {
    execute_hybrid_scan(
        root.as_os_str(),
        ScanModePreference::Walker,
        &AtomicBool::new(false),
        &ScanProgressCounters::default(),
    )
    .expect("scan")
}

/// Path -> (is folder, logical, allocated, files) for everything in the tree.
fn contents(arena: &FlatTreeArena) -> BTreeMap<OsString, (bool, u64, u64, u32)> {
    let mut out = BTreeMap::new();
    let mut pending = vec![0u32];
    while let Some(id) = pending.pop() {
        let n = arena.node(id).unwrap();
        out.insert(
            arena.full_path(id).unwrap(),
            (n.is_dir(), n.logical, n.allocated, n.file_count),
        );
        pending.extend(arena.children_ids(id));
    }
    out
}

#[test]
fn system_and_main_folders_are_never_deletable() {
    let blocked = |p: &str| blocked_reason(Path::new(p), &[]).is_some();
    for path in [
        r"C:\",
        r"D:\",
        r"C:\Windows",
        r"c:\WINDOWS\System32\drivers\etc\hosts",
        r"\\?\C:\Windows\Temp",
        r"C:\Program Files",
        r"C:\Program Files (x86)\Steam\steam.exe",
        r"C:\ProgramData\x",
        r"C:\$Recycle.Bin\x",
        r"C:\$MFT",
        r"C:\System Volume Information",
        r"C:\pagefile.sys",
        r"C:\Users",
        r"C:\Users\me",
        r"C:\Users\me\Desktop",
        r"C:\Users\me\AppData",
        r"C:\Users\me\AppData\Local",
        r"C:\Users\me\AppData\Local\Programs\Code\app.exe",
        r"C:\Users\me\NTUSER.DAT",
        r"\\localhost\C$\Windows\System32",
        r"\\?\UNC\localhost\C$\Users",
        r"\\server\share",
        // The shell would drop the trailing dot or space and delete a neighbour.
        r"C:\work\notes.",
        r"C:\work\notes ",
        r"C:\work\..\Windows",
        r"C:\work\file:stream",
        // Not absolute, or a device.
        r"work\x",
        r"C:work",
        r"\\.\PhysicalDrive0",
        r"\\?\Volume{0}\x",
        "",
    ] {
        assert!(blocked(path), "must be blocked: {path}");
    }
    let long = format!(r"C:\work\{}", "a".repeat(260));
    assert!(blocked(&long));

    for path in [
        r"C:\work\old build",
        r"C:\Users\me\Desktop\game",
        r"C:\Users\me\AppData\Local\Temp\junk.txt",
        r"C:\Users\me\project\windows\build",
        r"C:\Windows.old.txt",
        r"\\server\share\folder",
        r"D:\ข้อมูล\ภาพ.png",
    ] {
        assert!(!blocked(path), "should be allowed: {path}");
    }
}

#[test]
fn moved_folders_and_their_parents_are_protected() {
    let list = [
        Protected { path: r"D:\Me\Docs".into(), with_contents: false, reason: "main" },
        Protected { path: r"E:\Apps".into(), with_contents: true, reason: "apps" },
    ];
    let blocked = |p: &str| blocked_reason(Path::new(p), &list).is_some();
    for path in [r"D:\Me\Docs", r"d:\me", r"\\?\D:\Me\Docs", r"E:\Apps", r"E:\Apps\x\y"] {
        assert!(blocked(path), "{path}");
    }
    for path in [r"D:\Me\Docs\a.txt", r"D:\Me\Docs2", r"D:\Me2", r"E:\Apps2"] {
        assert!(!blocked(path), "{path}");
    }

    // The real folders of this computer.
    let real = protected_folders();
    assert!(real.len() > 10, "found only {}", real.len());
    for folder in &real {
        assert!(blocked_reason(&folder.path, &real).is_some(), "{folder:?}");
    }
    let windows = std::env::var("SystemRoot").unwrap();
    assert!(blocked_reason(&Path::new(&windows).join("notepad.exe"), &real).is_some());
}

#[test]
fn links_and_stale_items_are_refused() {
    let tmp = TempDir::new("links");
    let folder = tmp.0.join("folder");
    let file = tmp.0.join("file.txt");
    fs::create_dir(&folder).unwrap();
    fs::write(&file, "x").unwrap();
    assert_eq!(shell::path_blocked(&folder, true), None);
    assert_eq!(shell::path_blocked(&file, false), None);
    assert!(shell::path_blocked(&file, true).is_some(), "kind changed");
    assert!(shell::path_blocked(&tmp.0.join("gone"), false).is_some());

    // A junction to Windows, and an item reached through it.
    let link = tmp.0.join("link");
    let windows = std::env::var("SystemRoot").unwrap();
    let made = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(&link)
        .arg(&windows)
        .output()
        .unwrap();
    assert!(made.status.success());
    let direct = shell::path_blocked(&link, true);
    let through = shell::path_blocked(&link.join("System32"), true);
    fs::remove_dir(&link).unwrap(); // removes only the link
    assert!(direct.is_some(), "the junction itself");
    assert!(through.is_some(), "a system folder behind a junction");
    assert!(Path::new(&windows).join("System32").exists());
}

#[test]
fn notification_buffers_are_parsed_defensively() {
    let record = |next: u32, name: &str| {
        let wide: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut r = Vec::new();
        r.extend(next.to_le_bytes());
        r.extend(1u32.to_le_bytes());
        r.extend((wide.len() as u32).to_le_bytes());
        r.extend(wide);
        r
    };
    let mut buf = record(0, r"a\b\new.txt");
    while buf.len() % 4 != 0 {
        buf.push(0);
    }
    let next = buf.len() as u32;
    buf[..4].copy_from_slice(&next.to_le_bytes());
    buf.extend(record(0, "top.txt"));
    assert_eq!(changed_folders(&buf), [OsString::from(r"a\b"), OsString::new()]);
    for cut in 0..buf.len() {
        let _ = changed_folders(&buf[..cut]);
    }
    let mut hostile = buf.clone();
    hostile[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(changed_folders(&hostile).is_empty());
}

/// After random edits on disk, updating the old scan must equal a completely new scan.
#[test]
fn tracked_changes_give_the_same_tree_as_a_new_scan() {
    let tmp = TempDir::new("track");
    let mut state = 0x1234_5678_9ABC_DEFFu64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 9) as usize
    };
    let mut folders = vec![tmp.0.clone()];
    for i in 0..30 {
        let parent = folders[next() % folders.len()].clone();
        let dir = parent.join(format!("โฟลเดอร์ {i}"));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("a.bin"), vec![1; next() % 20_000]).unwrap();
        folders.push(dir);
    }

    let root = normalize_scan_root(tmp.0.as_os_str()).unwrap();
    let tracker = ChangeTracker::start(&root).expect("watch");
    let snap = ScanSnapshot::new(1, scan(&tmp.0));

    for round in 0..6 {
        for i in 0..25 {
            let dir = folders[next() % folders.len()].clone();
            if !dir.exists() {
                continue;
            }
            match next() % 6 {
                0 => fs::write(dir.join(format!("new{round}_{i}.dat")), vec![2; next() % 50_000]).unwrap(),
                1 => fs::write(dir.join("a.bin"), vec![3; next() % 90_000]).unwrap(),
                2 => {
                    let _ = fs::remove_file(dir.join("a.bin"));
                }
                3 => {
                    let deep = dir.join(format!("d{round}_{i}")).join("x").join("y");
                    fs::create_dir_all(&deep).unwrap();
                    fs::write(deep.join("z.bin"), vec![4; 9_000]).unwrap();
                    folders.push(deep);
                }
                4 if dir != tmp.0 => {
                    let _ = fs::rename(&dir, dir.with_file_name(format!("moved{round}_{i}")));
                }
                5 if dir != tmp.0 && next() % 3 == 0 => fs::remove_dir_all(&dir).unwrap(),
                _ => {}
            }
        }
        // Notifications arrive shortly after the change; stop once updates settle on the truth.
        let expected = contents(&scan(&tmp.0));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            apply_folders(&snap, &tracker.take()).unwrap();
            let current = contents(&snap.arena());
            if current == expected {
                break;
            }
            assert!(Instant::now() < deadline, "round {round}: trees differ");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    assert!(!tracker.status().overflowed);
}

#[test]
fn removed_items_leave_totals_search_and_lists() {
    let tmp = TempDir::new("remove");
    let dir = tmp.0.join("big");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("needle.bin"), vec![1; 100_000]).unwrap();
    fs::write(tmp.0.join("keep.bin"), vec![1; 8_192]).unwrap();
    let snap = ScanSnapshot::new(1, scan(&tmp.0));
    let (big, needle) = {
        let arena = snap.arena();
        let id = |name: &str| (1..arena.node_count() as u32).find(|&i| arena.node_name(i) == name);
        (id("big").unwrap(), id("needle.bin").unwrap())
    };
    fs::remove_dir_all(&dir).unwrap();
    sync_after_delete(&snap, &[(big, false)]).unwrap();

    let arena = snap.arena();
    let root = arena.node(0).unwrap();
    assert_eq!((root.allocated, root.file_count, root.dir_count), (8_192, 1, 0));
    assert_eq!(search_names(&arena, "needle", 10).total, 0);
    assert!(arena.top_files.iter().all(|f| f.node_id != needle));
    assert!(shell::item_path(&arena, needle).is_err());
    assert!(arena.children_ids(big).is_empty());
    assert_eq!(arena.removed_count, 2);
}

#[test]
fn a_selection_is_reduced_to_its_outermost_items() {
    let tmp = TempDir::new("select");
    fs::create_dir_all(tmp.0.join(r"a\b")).unwrap();
    fs::write(tmp.0.join(r"a\b\deep.bin"), vec![1; 50_000]).unwrap();
    fs::write(tmp.0.join("big.bin"), vec![1; 90_000]).unwrap();
    let snap = ScanSnapshot::new(1, scan(&tmp.0));
    let (a, b, deep, big) = {
        let arena = snap.arena();
        let id = |name: &str| {
            (1..arena.node_count() as u32).find(|&i| arena.node_name(i) == name).unwrap()
        };
        (id("a"), id("b"), id("deep.bin"), id("big.bin"))
    };
    let names = |ids: &[u32]| -> Vec<u32> {
        let checks = shell::check_delete(&snap.arena(), ids).unwrap();
        assert!(checks.iter().all(|c| c.blocked.is_none()));
        checks.iter().map(|c| c.node_id).collect()
    };
    assert_eq!(names(&[deep, a, b, big, a]), [big, a]);
    assert_eq!(names(&[deep, b]), [b]);
    assert!(shell::check_delete(&snap.arena(), &[0]).unwrap()[0].blocked.is_some());
    assert!(shell::check_delete(&snap.arena(), &vec![a; 1_001]).is_err());

    // One gone, one still there with changed contents.
    fs::remove_file(tmp.0.join("big.bin")).unwrap();
    fs::remove_file(tmp.0.join(r"a\b\deep.bin")).unwrap();
    sync_after_delete(&snap, &[(big, false), (a, true)]).unwrap();
    assert_eq!(names(&[big, deep]), Vec::<u32>::new());
    assert_eq!(contents(&snap.arena()), contents(&scan(&tmp.0)));
}

#[test]
fn unreadable_folders_can_be_listed() {
    let tmp = TempDir::new("denied");
    let secret = tmp.0.join("secret");
    fs::create_dir(&secret).unwrap();
    fs::create_dir(tmp.0.join("open")).unwrap();
    let icacls = |rule: &[&str]| {
        let done = std::process::Command::new("icacls").arg(&secret).args(rule).output().unwrap();
        assert!(done.status.success());
    };
    icacls(&["/deny", "*S-1-1-0:(RD)"]);
    let arena = scan(&tmp.0);
    icacls(&["/remove:d", "*S-1-1-0"]);
    let found = sector_recon_lib::features::rows::unreadable(&arena, 10);
    assert_eq!((found.total, arena.error_count), (1, 1));
    assert_eq!(found.rows[0].row.name, "secret");
}

/// Must pass both in a normal and in an administrator terminal.
#[test]
#[ignore = "starts a program through Explorer"]
fn programs_started_through_explorer_have_normal_rights() {
    let tmp = TempDir::new("rights & more");
    shell::run_with_normal_rights("cmd.exe", "/c whoami /groups > out.txt & move out.txt done.txt", &tmp.0)
        .unwrap();
    let done = tmp.0.join("done.txt");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(200));
    let groups = String::from_utf8_lossy(&fs::read(done).expect("program ran in the folder")).into_owned();
    println!("this process is elevated: {}", sector_recon_lib::scanner::is_process_elevated());
    // Integrity levels: 8192 is normal, 12288 is administrator.
    assert!(groups.contains("S-1-16-8192"), "{groups}");
    assert!(!groups.contains("S-1-16-12288"));
}

#[test]
fn hard_link_space_is_charged_to_the_same_link_every_time() {
    let tmp = TempDir::new("links_stable");
    for i in 0..40 {
        let first = tmp.0.join(format!("z{i}"));
        let second = tmp.0.join(format!("a{i}"));
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        fs::write(first.join("f.bin"), vec![1; 20_000]).unwrap();
        fs::hard_link(first.join("f.bin"), second.join("f.bin")).unwrap();
    }
    for _ in 0..5 {
        let arena = scan(&tmp.0);
        assert_eq!(arena.node(0).unwrap().allocated, 40 * 20_480);
        for id in 1..arena.node_count() as u32 {
            let n = arena.node(id).unwrap();
            if !n.is_dir() {
                let in_a = arena.node_name(n.parent).starts_with('a');
                assert_eq!(n.flags & NODE_FLAG_HARDLINK_DUP == 0, in_a);
                assert_eq!(n.allocated, if in_a { 20_480 } else { 0 });
            }
        }
    }
}

#[test]
fn saved_scans_show_where_space_went() {
    let tmp = TempDir::new("history");
    let store = TempDir::new("history_store");
    let write = |path: &str, size: usize| {
        let path = tmp.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![1; size]).unwrap();
    };
    write(r"same\s.bin", 4_096);
    write(r"grows\deep\g.bin", 4_096);
    write(r"gone\inner\x.bin", 40_960);
    let saved = history::save(&scan(&tmp.0), &store.0).unwrap();

    write(r"grows\deep\g2.bin", 81_920);
    write(r"added\inner\n.bin", 12_288);
    fs::remove_dir_all(tmp.0.join("gone")).unwrap();
    let now = scan(&tmp.0);

    let listed = history::list(&store.0, &now.root_display);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].saved_at, saved.saved_at);
    assert!(history::list(&store.0, r"X:\other").is_empty());

    let result = history::compare(&now, &store.0, saved.saved_at).unwrap();
    let rows: Vec<_> = result
        .changes
        .iter()
        .map(|c| {
            let name = Path::new(&c.path).strip_prefix(&tmp.0).unwrap();
            (c.kind, name.to_str().unwrap().to_string(), c.delta_bytes)
        })
        .collect();
    assert_eq!(
        rows,
        [
            (ChangeKind::Changed, r"grows\deep".to_string(), 81_920),
            (ChangeKind::Removed, "gone".to_string(), -40_960),
            (ChangeKind::Added, "added".to_string(), 12_288),
        ]
    );
    assert_eq!(result.delta_bytes, 81_920 - 40_960 + 12_288);

    // Damaged files give an error, never a panic or a huge allocation.
    let file = store.0.join(format!("{}.rtscan", saved.saved_at));
    let good = fs::read(&file).unwrap();
    for i in 0..good.len() {
        let mut bad = good.clone();
        bad[i] ^= 0x55;
        fs::write(&file, &bad).unwrap();
        let _ = history::compare(&now, &store.0, saved.saved_at);
        fs::write(&file, &good[..i]).unwrap();
        assert!(history::compare(&now, &store.0, saved.saved_at).is_err());
    }
    history::remove(&store.0, saved.saved_at).unwrap();
    assert!(history::list(&store.0, &now.root_display).is_empty());
}

/// Puts one small folder in the real Recycle Bin:
/// `cargo test --test phase5_tests recycle -- --ignored`
#[test]
#[ignore = "uses the real Recycle Bin"]
fn recycle_moves_a_folder_out_of_the_way() {
    let tmp = TempDir::new("recycle");
    let folder = tmp.0.join("rts recycle ทดสอบ; & echo");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("inside.txt"), "test").unwrap();
    assert_eq!(shell::path_blocked(&folder, true), None);
    let file = tmp.0.join("second.txt");
    fs::write(&file, "test").unwrap();
    let vanished = tmp.0.join("vanished.txt");
    let result = shell::recycle(&[folder.clone(), vanished, file.clone()], HWND::default()).unwrap();
    assert_eq!((result.erased, result.error), (0, None));
    assert!(!shell::exists(folder.as_os_str()) && !shell::exists(file.as_os_str()));
}

/// `cargo test --release --test phase5_tests real_drive -- --ignored --nocapture`
#[test]
#[ignore = "scans a whole real drive twice"]
fn real_drive_update_and_history_speed() {
    let root = normalize_scan_root(OsStr::new("C:\\")).unwrap();
    let tracker = ChangeTracker::start(&root).unwrap();
    let t = Instant::now();
    let snap = ScanSnapshot::new(1, scan(Path::new("C:\\")));
    println!("scan {:?}", t.elapsed());
    for _ in 0..3 {
        std::thread::sleep(Duration::from_secs(3));
        let folders: HashSet<_> = tracker.take();
        let t = Instant::now();
        let changed = apply_folders(&snap, &folders).unwrap();
        println!("{} folders reported, {changed} differed, {:?}", folders.len(), t.elapsed());
    }
    let store = TempDir::new("speed");
    let t = Instant::now();
    let saved = history::save(&snap.arena(), &store.0).unwrap();
    let size = fs::metadata(store.0.join(format!("{}.rtscan", saved.saved_at))).unwrap().len();
    println!("save {:?}, {} folders, {size} bytes", t.elapsed(), saved.folder_count);
    let again = scan(Path::new("C:\\"));
    let t = Instant::now();
    let result = history::compare(&again, &store.0, saved.saved_at).unwrap();
    println!(
        "compare {:?}: delta {} in {} folders",
        t.elapsed(),
        result.delta_bytes,
        result.total_changes
    );
    for c in result.changes.iter().take(5) {
        println!("  {:?} {} {}", c.kind, c.delta_bytes, c.path);
    }
}
