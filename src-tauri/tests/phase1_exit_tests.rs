use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

use sector_recon_lib::arena::{
    ExtensionTable, FlatTreeArena, PreparedChildBatch, ScannerEngineKind, EXT_NONE, EXT_OTHER,
    NODE_FLAG_HARDLINK_DUP, NODE_FLAG_NAME_LOSSY, NODE_FLAG_REPARSE,
};
use sector_recon_lib::error::ScanError;
use sector_recon_lib::scanner::{
    execute_hybrid_scan, ScanModePreference, ScanProgressCounters,
};
use sector_recon_lib::state::{AppState, ScanSnapshot};

use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateHardLinkW, RemoveDirectoryW, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{
    FSCTL_SET_COMPRESSION, FSCTL_SET_REPARSE_POINT, FSCTL_SET_SPARSE,
};

struct TempTestDir {
    base: PathBuf,
}

impl TempTestDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("rts_test_{prefix}_{pid}_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self { base: dir }
    }

    fn extended_wide(&self, rel_segments: &[&[u16]]) -> Vec<u16> {
        let mut out: Vec<u16> = OsStr::new("\\\\?\\").encode_wide().collect();
        out.extend(self.base.as_os_str().encode_wide());
        for seg in rel_segments {
            if out.last().copied() != Some(b'\\' as u16) {
                out.push(b'\\' as u16);
            }
            out.extend_from_slice(seg);
        }
        out
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        remove_all_extended(&self.extended_wide(&[]));
    }
}

fn remove_all_extended(ext_wide: &[u16]) {
    let os = OsString::from_wide(ext_wide);
    let path = Path::new(&os);
    if let Ok(meta) = fs::symlink_metadata(path) {
        let attrs = std::os::windows::fs::MetadataExt::file_attributes(&meta);
        let is_dir = (attrs & 0x10) != 0;
        let is_reparse = (attrs & 0x400) != 0;
        if is_dir && is_reparse {
            let mut nul = ext_wide.to_vec();
            nul.push(0);
            unsafe {
                let _ = RemoveDirectoryW(PCWSTR(nul.as_ptr()));
            }
            return;
        }
        if is_dir {
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    let name_w: Vec<u16> = entry.file_name().encode_wide().collect();
                    let mut child = ext_wide.to_vec();
                    if child.last().copied() != Some(b'\\' as u16) {
                        child.push(b'\\' as u16);
                    }
                    child.extend_from_slice(&name_w);
                    remove_all_extended(&child);
                }
            }
            let mut nul = ext_wide.to_vec();
            nul.push(0);
            unsafe {
                let _ = RemoveDirectoryW(PCWSTR(nul.as_ptr()));
            }
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

/// Exit Test 1: Path > 260 characters AND filenames ending in a dot or space, reopened via `full_path_extended()`.
#[test]
fn exit_test_1_long_paths_and_trailing_dot_space() {
    let tmp = TempTestDir::new("longpath");
    let seg_a: Vec<u16> = "a".repeat(110).encode_utf16().collect();
    let seg_b: Vec<u16> = "b".repeat(110).encode_utf16().collect();
    let seg_c: Vec<u16> = "c".repeat(110).encode_utf16().collect();

    for chain in [
        &[seg_a.as_slice()][..],
        &[&seg_a, &seg_b],
        &[&seg_a, &seg_b, &seg_c],
    ] {
        let mut dir_w = tmp.extended_wide(chain);
        dir_w.push(0);
        unsafe {
            CreateDirectoryW(PCWSTR(dir_w.as_ptr()), None).expect("create deep directory");
        }
    }

    let trailing_dot: Vec<u16> = "trailing_dot.".encode_utf16().collect();
    let trailing_space: Vec<u16> = "trailing_space ".encode_utf16().collect();

    for (special_name, byte_val) in [(&trailing_dot[..], 0xABu8), (&trailing_space[..], 0xCDu8)] {
        let file_w = tmp.extended_wide(&[&seg_a, &seg_b, &seg_c, special_name]);
        assert!(file_w.len() > 330, "Path must exceed MAX_PATH (260)");
        let os_path = OsString::from_wide(&file_w);
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .open(Path::new(&os_path))
            .expect("create special file via \\\\?\\");
        f.write_all(&vec![byte_val; 8192]).unwrap();
    }

    let cancel = AtomicBool::new(false);
    let progress = ScanProgressCounters::default();
    let arena = execute_hybrid_scan(
        tmp.base.as_os_str(),
        ScanModePreference::Walker,
        &cancel,
        &progress,
    )
    .expect("scan long path tree");

    let root = arena.node(0).unwrap();
    assert_eq!(root.file_count, 2);
    assert_eq!(root.dir_count, 3);
    assert_eq!(root.logical, 16_384);
    assert_eq!(arena.error_count, 0, "clean tree must report no read errors");

    let mut reopened_dot = false;
    let mut reopened_space = false;
    for id in 1..(arena.node_count() as u32) {
        let name = arena.node_name(id);
        if name == "trailing_dot." {
            let ext_path = arena.full_path_extended(id).expect("extended path");
            let data = fs::read(Path::new(&ext_path)).expect("reopen trailing_dot. via \\\\?\\");
            assert_eq!(data.len(), 8192);
            assert!(data.iter().all(|&b| b == 0xAB));
            reopened_dot = true;
        } else if name == "trailing_space " {
            let ext_path = arena.full_path_extended(id).expect("extended path");
            let data = fs::read(Path::new(&ext_path)).expect("reopen trailing_space via \\\\?\\");
            assert_eq!(data.len(), 8192);
            assert!(data.iter().all(|&b| b == 0xCD));
            reopened_space = true;
        }
    }
    assert!(
        reopened_dot && reopened_space,
        "Both trailing-dot and trailing-space files reopened successfully"
    );
}

/// Exit Test 2: Unpaired-surrogate UTF-16 filename round-trips through `full_path()` and opens.
#[test]
fn exit_test_2_unpaired_surrogate_roundtrip() {
    let tmp = TempTestDir::new("surrogate");
    let bad_name: Vec<u16> = vec![
        b'b' as u16,
        b'a' as u16,
        b'd' as u16,
        b'_' as u16,
        0xD800,
        b'_' as u16,
        b'f' as u16,
        b'.' as u16,
        b'b' as u16,
        b'i' as u16,
        b'n' as u16,
    ];

    let ext_file = tmp.extended_wide(&[&bad_name]);
    let create_path = OsString::from_wide(&ext_file);
    let payload = b"exact-unpaired-surrogate-payload-12345";
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .open(Path::new(&create_path))
            .expect("create unpaired surrogate file on NTFS");
        f.write_all(payload).unwrap();
    }

    let cancel = AtomicBool::new(false);
    let progress = ScanProgressCounters::default();
    let arena = execute_hybrid_scan(
        tmp.base.as_os_str(),
        ScanModePreference::Walker,
        &cancel,
        &progress,
    )
    .expect("scan surrogate dir");

    assert_eq!(arena.node_count(), 2);
    let file_node = arena.node(1).unwrap();
    assert!(
        (file_node.flags & NODE_FLAG_NAME_LOSSY) != 0,
        "Unpaired surrogate must flag NODE_FLAG_NAME_LOSSY"
    );

    let rebuilt: OsString = arena.full_path(1).expect("reconstruct exact OsString");
    let read_back = fs::read(Path::new(&rebuilt)).expect("open and read rebuilt OsString path");
    assert_eq!(read_back.as_slice(), payload);
}

/// Exit Test 3 & 8: Three hard links to one file: `allocated` is counted ONLY ONCE,
/// and root's `allocated` strictly equals the sum over non-duplicate files.
#[test]
fn exit_test_3_and_8_hardlinks_counted_once_and_root_sum_exact() {
    let tmp = TempTestDir::new("hardlinks");
    let sub1 = tmp.base.join("dir_one");
    let sub2 = tmp.base.join("dir_two");
    fs::create_dir_all(&sub1).unwrap();
    fs::create_dir_all(&sub2).unwrap();

    let orig = sub1.join("shared_64k.dat");
    fs::write(&orig, vec![0x5A; 65_536]).unwrap();

    let link2 = sub1.join("shared_link2.dat");
    let link3 = sub2.join("shared_link3.dat");

    for link in [&link2, &link3] {
        let mut link_w: Vec<u16> = link.as_os_str().encode_wide().collect();
        link_w.push(0);
        let mut orig_w: Vec<u16> = orig.as_os_str().encode_wide().collect();
        orig_w.push(0);
        unsafe {
            CreateHardLinkW(PCWSTR(link_w.as_ptr()), PCWSTR(orig_w.as_ptr()), None)
                .expect("create NTFS hard link");
        }
    }

    let extra = sub2.join("unique_32k.dat");
    fs::write(&extra, vec![0x33; 32_768]).unwrap();

    let cancel = AtomicBool::new(false);
    let progress = ScanProgressCounters::default();
    let arena = execute_hybrid_scan(
        tmp.base.as_os_str(),
        ScanModePreference::Walker,
        &cancel,
        &progress,
    )
    .expect("scan hardlink tree");

    let mut dup_count = 0usize;
    let mut non_dup_allocated_sum = 0u64;
    for id in 1..(arena.node_count() as u32) {
        let n = arena.node(id).unwrap();
        if !n.is_dir() {
            if (n.flags & NODE_FLAG_HARDLINK_DUP) != 0 {
                dup_count += 1;
                assert_eq!(n.allocated, 0, "Duplicate hardlink must contribute 0 allocated");
                assert_eq!(n.logical, 65_536, "Duplicate hardlink preserves logical size");
            } else {
                non_dup_allocated_sum += n.allocated;
            }
        }
    }

    assert_eq!(dup_count, 2, "2 of the 3 hardlinks must be marked HARDLINK_DUP");
    let root = arena.node(0).unwrap();
    assert_eq!(root.allocated, 65_536 + 32_768);
    assert_eq!(root.logical, 65_536 + 32_768);
    assert_eq!(
        root.allocated, non_dup_allocated_sum,
        "Exit Test 8: root allocated must equal sum over non-duplicate files"
    );
}

/// Exit Test 4: A junction pointing to its own ancestor terminates without infinite loop.
#[test]
fn exit_test_4_self_ancestor_junction_terminates() {
    let tmp = TempTestDir::new("junction_loop");
    let child = tmp.base.join("nested");
    fs::create_dir_all(&child).unwrap();
    fs::write(child.join("payload.bin"), vec![0x11; 16_384]).unwrap();

    let loop_dir = child.join("loop_to_root");
    fs::create_dir_all(&loop_dir).unwrap();
    set_ntfs_junction(&loop_dir, &tmp.base);

    let cancel = AtomicBool::new(false);
    let progress = ScanProgressCounters::default();
    let arena = execute_hybrid_scan(
        tmp.base.as_os_str(),
        ScanModePreference::Walker,
        &cancel,
        &progress,
    )
    .expect("scan directory containing ancestor junction cycle");

    let root = arena.node(0).unwrap();
    assert_eq!(root.file_count, 1, "Must not re-traverse ancestor through junction");

    let mut saw_reparse = false;
    for id in 1..(arena.node_count() as u32) {
        let n = arena.node(id).unwrap();
        if arena.node_name(id) == "loop_to_root" {
            saw_reparse = (n.flags & NODE_FLAG_REPARSE) != 0;
        }
    }
    assert!(saw_reparse, "Junction node must carry NODE_FLAG_REPARSE");
}

fn set_ntfs_junction(junction_dir: &Path, target_dir: &Path) {
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    let subst_str = format!("\\??\\{}", target_dir.display());
    let subst_u16: Vec<u16> = subst_str.encode_utf16().collect();
    let print_u16: Vec<u16> = target_dir.as_os_str().encode_wide().collect();

    let subst_bytes = subst_u16.len() * 2;
    let print_bytes = print_u16.len() * 2;
    let path_buf_bytes = subst_bytes + 2 + print_bytes + 2;
    let data_length = (8 + path_buf_bytes) as u16;
    let total_size = 8 + usize::from(data_length);

    let mut raw = Vec::with_capacity(total_size);
    raw.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    raw.extend_from_slice(&data_length.to_le_bytes());
    raw.extend_from_slice(&0u16.to_le_bytes());
    raw.extend_from_slice(&0u16.to_le_bytes());
    raw.extend_from_slice(&(subst_bytes as u16).to_le_bytes());
    raw.extend_from_slice(&((subst_bytes + 2) as u16).to_le_bytes());
    raw.extend_from_slice(&(print_bytes as u16).to_le_bytes());
    for u in &subst_u16 {
        raw.extend_from_slice(&u.to_le_bytes());
    }
    raw.extend_from_slice(&0u16.to_le_bytes());
    for u in &print_u16 {
        raw.extend_from_slice(&u.to_le_bytes());
    }
    raw.extend_from_slice(&0u16.to_le_bytes());

    let f = OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(junction_dir)
        .expect("open junction dir for FSCTL_SET_REPARSE_POINT");

    let mut ret = 0u32;
    unsafe {
        DeviceIoControl(
            HANDLE(f.as_raw_handle()),
            FSCTL_SET_REPARSE_POINT,
            Some(raw.as_ptr().cast()),
            raw.len() as u32,
            None,
            0,
            Some(&mut ret),
            None,
        )
        .expect("FSCTL_SET_REPARSE_POINT mount point");
    }
}

/// Exit Test 5: Sparse, NTFS-compressed, `compact /exe:lzx`, and 100-byte resident files (#1, #4, #5).
#[test]
fn exit_test_5_sparse_compressed_wof_and_resident_sizes() {
    let tmp = TempTestDir::new("alloc_semantics");

    // 1) 100-byte resident file on NTFS -> normalized allocated == 0
    let resident_path = tmp.base.join("resident_100b.txt");
    fs::write(&resident_path, vec![b'R'; 100]).unwrap();

    // 2) 1 MiB sparse file with zero physical data written -> logical = 1 MiB, allocated == 0
    let sparse_path = tmp.base.join("sparse_1m.bin");
    {
        let f = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&sparse_path)
            .unwrap();
        let mut ret = 0u32;
        unsafe {
            DeviceIoControl(
                HANDLE(f.as_raw_handle()),
                FSCTL_SET_SPARSE,
                None,
                0,
                None,
                0,
                Some(&mut ret),
                None,
            )
            .expect("FSCTL_SET_SPARSE");
        }
        f.set_len(1024 * 1024).unwrap();
        f.sync_all().unwrap();
    }

    // 3) Highly compressible 256 KiB NTFS-compressed file (`COMPRESSION_FORMAT_DEFAULT == 1`)
    let ntfs_comp_path = tmp.base.join("ntfs_compressed.bin");
    {
        let mut f = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&ntfs_comp_path)
            .unwrap();
        let fmt: u16 = 1;
        let mut ret = 0u32;
        unsafe {
            DeviceIoControl(
                HANDLE(f.as_raw_handle()),
                FSCTL_SET_COMPRESSION,
                Some((&fmt as *const u16).cast()),
                core::mem::size_of::<u16>() as u32,
                None,
                0,
                Some(&mut ret),
                None,
            )
            .expect("FSCTL_SET_COMPRESSION");
        }
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(&vec![0x41; 256 * 1024]).unwrap();
        f.sync_all().unwrap();
    }

    // 4) WOF LZX compressed file (`compact.exe /c /f /exe:lzx`)
    let wof_path = tmp.base.join("wof_lzx.bin");
    fs::write(&wof_path, vec![0x42; 256 * 1024]).unwrap();
    let compact_out = Command::new("compact.exe")
        .args(["/c", "/f", "/exe:lzx"])
        .arg(&wof_path)
        .output()
        .expect("execute compact.exe");
    assert!(
        compact_out.status.success(),
        "compact.exe /exe:lzx failed: {}",
        String::from_utf8_lossy(&compact_out.stdout)
    );

    let cancel = AtomicBool::new(false);
    let progress = ScanProgressCounters::default();
    let arena = execute_hybrid_scan(
        tmp.base.as_os_str(),
        ScanModePreference::Walker,
        &cancel,
        &progress,
    )
    .expect("scan special allocation files");

    let mut seen_mask = 0u8;
    for id in 1..(arena.node_count() as u32) {
        let n = arena.node(id).unwrap();
        match arena.node_name(id) {
            "resident_100b.txt" => {
                seen_mask |= 1 << 0;
                assert_eq!(n.logical, 100);
                assert_eq!(n.allocated, 0, "100-byte NTFS resident file normalized to 0");
            }
            "sparse_1m.bin" => {
                seen_mask |= 1 << 1;
                assert_eq!(n.logical, 1024 * 1024);
                assert_eq!(n.allocated, 0, "Pure sparse hole file occupies 0 bytes on disk");
            }
            "ntfs_compressed.bin" => {
                seen_mask |= 1 << 2;
                assert_eq!(n.logical, 256 * 1024);
                assert!(
                    n.allocated > 0 && n.allocated < 64 * 1024,
                    "NTFS compressed 256KB file allocated ({}) must be in (0, 64KB)",
                    n.allocated
                );
            }
            "wof_lzx.bin" => {
                seen_mask |= 1 << 3;
                assert_eq!(n.logical, 256 * 1024);
                assert!(
                    n.allocated > 0 && n.allocated < 64 * 1024,
                    "WOF LZX compressed 256KB file allocated ({}) must be in (0, 64KB)",
                    n.allocated
                );
            }
            other => panic!("Unexpected file {other}"),
        }
    }
    assert_eq!(seen_mask, 0b1111, "All 4 allocation test files must be visited");
}

/// Exit Test 6: Pre-cancelled token aborts immediately, generation guard alone rejects stale publish,
/// and async drop handles > 4,096 nodes cleanly.
#[test]
fn exit_test_6_cancel_generation_guard_and_async_drop() {
    let tmp = TempTestDir::new("cancel_gen");
    fs::write(tmp.base.join("one.bin"), vec![1u8; 8192]).unwrap();

    // 1) Pre-cancelled token must abort with ScanError::Cancelled
    let pre_cancelled = AtomicBool::new(true);
    let pre_res = execute_hybrid_scan(
        tmp.base.as_os_str(),
        ScanModePreference::Walker,
        &pre_cancelled,
        &ScanProgressCounters::default(),
    );
    assert!(matches!(pre_res, Err(ScanError::Cancelled)));

    // 2) Generation check isolated from cancel flag
    let state = AppState::new();
    let (gen1, cancel1) = state.begin_scan();
    let (gen2, cancel2) = state.begin_scan();
    assert_eq!(gen1, 1);
    assert_eq!(gen2, 2);
    assert!(cancel1.load(std::sync::atomic::Ordering::Acquire));

    let progress = ScanProgressCounters::default();
    let arena_new = execute_hybrid_scan(
        tmp.base.as_os_str(),
        ScanModePreference::Walker,
        &cancel2,
        &progress,
    )
    .unwrap();
    let arena_stale = execute_hybrid_scan(
        tmp.base.as_os_str(),
        ScanModePreference::Walker,
        &AtomicBool::new(false),
        &progress,
    )
    .unwrap();

    let snap2 = state.try_publish(gen2, &cancel2, arena_new).expect("gen2 publishes");
    assert_eq!(snap2.snapshot_id, 2);

    // Even with a fresh `false` cancel token, stale generation 1 MUST be rejected!
    let fresh_unflagged = AtomicBool::new(false);
    let stale_res = state.try_publish(gen1, &fresh_unflagged, arena_stale);
    assert!(matches!(stale_res, Err(ScanError::Cancelled)));
    assert_eq!(state.latest_snapshot().unwrap().snapshot_id, 2);
    assert!(matches!(
        state.require_snapshot(1),
        Err(ScanError::StaleSnapshot {
            requested: 1,
            current: 2
        })
    ));

    // 3) Async Drop test with > 4,096 nodes
    let mut big_arena = FlatTreeArena::with_capacity(
        OsString::from("C:\\Test"),
        OsStr::new("\\\\?\\C:\\Test").encode_wide().collect(),
        ScannerEngineKind::ParallelWalker,
        5_500,
    )
    .unwrap();
    let mut batch = PreparedChildBatch::with_capacity(5_000);
    for i in 0..5_000u32 {
        let w: Vec<u16> = format!("file_{i}.dat").encode_utf16().collect();
        batch.push_entry(&w, 4096, 4096, 0, 0).unwrap();
    }
    big_arena.append_prepared_batch(0, &batch).unwrap();
    assert!(big_arena.node_count() > 4_096);
    let big_snap = ScanSnapshot::new(99, big_arena);
    drop(big_snap);
}

/// Exit Test 7: > 65,536 unique extensions overflow gracefully to `EXT_OTHER`, preserving prior IDs.
#[test]
fn exit_test_7_extension_table_overflow_and_edge_names() {
    let mut table = ExtensionTable::new();
    assert_eq!(table.intern_from_utf8(".gitignore", false), EXT_NONE);
    assert_eq!(table.intern_from_utf8("foo.", false), EXT_NONE);
    assert_eq!(table.intern_from_utf8("folder.name", true), EXT_NONE);

    let gz_id = table.intern_from_utf8("archive.tar.gz", false);
    assert!(gz_id >= 2);
    assert_eq!(table.name(gz_id), "gz");

    assert_eq!(
        table.intern_from_utf8("file.averylongextensionover16chars", false),
        EXT_OTHER
    );

    let mut saw_overflow_to_other = false;
    for i in 0..70_000u32 {
        let name = format!("f.e{i:05x}");
        let id = table.intern_from_utf8(&name, false);
        if id == EXT_OTHER {
            saw_overflow_to_other = true;
        }
    }
    assert!(
        saw_overflow_to_other,
        "Extensions beyond u16 capacity must map cleanly to EXT_OTHER"
    );
    assert_eq!(
        table.intern_from_utf8("another.tar.gz", false),
        gz_id,
        "Existing interned extensions must retain their original ID after overflow"
    );
}
