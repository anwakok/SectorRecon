//! Runs the MFT scanner against a hand-built NTFS image, so no Administrator rights are needed.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};

use sector_recon_lib::arena::{
    FlatTreeArena, TreeNode, NODE_FLAG_HARDLINK_DUP, NODE_FLAG_NAME_LOSSY, NODE_FLAG_REPARSE,
};
use sector_recon_lib::error::ScanError;
use sector_recon_lib::scanner::mft::{scan_mft, VolumeReader};
use sector_recon_lib::scanner::{
    execute_hybrid_scan, NormalizedScanRoot, ScanModePreference, ScanProgressCounters,
};

const CLUSTER: usize = 4096;
const RECORD: usize = 1024;
const RECORDS: usize = 40;
const VOLUME_CLUSTERS: usize = 40;
/// The table is split in two extents, the second one *before* the first (negative run delta).
const EXTENTS: [(usize, usize); 2] = [(20, 4), (10, 6)];

struct MemVolume(Vec<u8>);

impl VolumeReader for MemVolume {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset).map_err(|_| io::ErrorKind::UnexpectedEof)?;
        let src = start
            .checked_add(buf.len())
            .and_then(|end| self.0.get(start..end))
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(src);
        Ok(())
    }
}

fn put(b: &mut [u8], off: usize, v: &[u8]) {
    b[off..off + v.len()].copy_from_slice(v);
}

fn pad8(v: &mut Vec<u8>) {
    v.resize(v.len().next_multiple_of(8), 0);
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn attr_header(kind: u32, name: &str, header_len: usize) -> Vec<u8> {
    let mut a = vec![0u8; header_len];
    put(&mut a, 0, &kind.to_le_bytes());
    a[9] = wide(name).len() as u8;
    put(&mut a, 0x0A, &(header_len as u16).to_le_bytes());
    for u in wide(name) {
        a.extend(u.to_le_bytes());
    }
    pad8(&mut a);
    a
}

fn finish(mut a: Vec<u8>) -> Vec<u8> {
    pad8(&mut a);
    let len = a.len() as u32;
    put(&mut a, 4, &len.to_le_bytes());
    a
}

fn resident(kind: u32, name: &str, value: &[u8]) -> Vec<u8> {
    let mut a = attr_header(kind, name, 0x18);
    let off = a.len() as u16;
    put(&mut a, 0x10, &(value.len() as u32).to_le_bytes());
    put(&mut a, 0x14, &off.to_le_bytes());
    a.extend_from_slice(value);
    finish(a)
}

struct Stream<'a> {
    name: &'a str,
    flags: u16,
    vcn: u64,
    allocated: u64,
    size: u64,
    total: u64,
    runs: &'a [u8],
}

fn stream(allocated: u64, size: u64) -> Stream<'static> {
    Stream {
        name: "",
        flags: 0,
        vcn: 0,
        allocated,
        size,
        total: 0,
        runs: &[0],
    }
}

fn non_resident(kind: u32, s: Stream) -> Vec<u8> {
    let mut a = attr_header(kind, s.name, 0x48);
    a[8] = 1;
    let off = a.len() as u16;
    put(&mut a, 0x0C, &s.flags.to_le_bytes());
    put(&mut a, 0x10, &s.vcn.to_le_bytes());
    put(&mut a, 0x20, &off.to_le_bytes());
    put(&mut a, 0x28, &s.allocated.to_le_bytes());
    put(&mut a, 0x30, &s.size.to_le_bytes());
    put(&mut a, 0x38, &s.size.to_le_bytes());
    put(&mut a, 0x40, &s.total.to_le_bytes());
    a.extend_from_slice(s.runs);
    finish(a)
}

fn reference(record: u64, seq: u16) -> u64 {
    record | (u64::from(seq) << 48)
}

fn file_name(parent: u64, name: &[u16], namespace: u8) -> Vec<u8> {
    let mut v = vec![0u8; 0x42];
    put(&mut v, 0, &parent.to_le_bytes());
    v[0x40] = name.len() as u8;
    v[0x41] = namespace;
    for u in name {
        v.extend(u.to_le_bytes());
    }
    resident(0x30, "", &v)
}

fn info(attrs: u32) -> Vec<u8> {
    let mut v = vec![0u8; 0x30];
    // 2020-01-01T00:00:00Z
    put(&mut v, 8, &132_223_104_000_000_000u64.to_le_bytes());
    put(&mut v, 0x20, &attrs.to_le_bytes());
    resident(0x10, "", &v)
}

const FILE: u16 = 1;
const DIR: u16 = 3;

fn record(seq: u16, flags: u16, base: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
    let mut r = vec![0u8; RECORD];
    put(&mut r, 0, b"FILE");
    put(&mut r, 4, &0x30u16.to_le_bytes());
    put(&mut r, 6, &3u16.to_le_bytes());
    put(&mut r, 0x10, &seq.to_le_bytes());
    put(&mut r, 0x14, &0x38u16.to_le_bytes());
    put(&mut r, 0x16, &flags.to_le_bytes());
    put(&mut r, 0x20, &base.to_le_bytes());
    let mut off = 0x38;
    for a in attrs {
        put(&mut r, off, a);
        off += a.len();
    }
    put(&mut r, off, &u32::MAX.to_le_bytes());
    put(&mut r, 0x18, &((off + 8) as u32).to_le_bytes());

    let usn = 7u16.to_le_bytes();
    put(&mut r, 0x30, &usn);
    for i in 1..=2 {
        let tail = [r[i * 512 - 2], r[i * 512 - 1]];
        put(&mut r, 0x30 + i * 2, &tail);
        put(&mut r, i * 512 - 2, &usn);
    }
    r
}

const TABLE_BYTES: u64 = (RECORDS * RECORD) as u64;

/// `split_mft`: record 0 only maps the first extent and points to record 15 for the rest.
fn build_image(split_mft: bool) -> Vec<u8> {
    let root = reference(5, 5);
    let docs = reference(16, 3);
    let mut recs: BTreeMap<usize, Vec<u8>> = BTreeMap::new();

    let first_run = [0x11, 4, 20, 0];
    let second_run = [0x11, 6, 10, 0];
    let both_runs = [0x11, 4, 20, 0x11, 6, 0xF6, 0];
    let mut mft_attrs = vec![info(0x6)];
    if split_mft {
        let mut list = Vec::new();
        for (vcn, rec) in [(0u64, reference(0, 1)), (4, reference(15, 1))] {
            let mut e = vec![0u8; 0x20];
            put(&mut e, 0, &0x80u32.to_le_bytes());
            put(&mut e, 4, &0x20u16.to_le_bytes());
            put(&mut e, 8, &vcn.to_le_bytes());
            put(&mut e, 0x10, &rec.to_le_bytes());
            list.extend(e);
        }
        mft_attrs.push(resident(0x20, "", &list));
        recs.insert(
            15,
            record(
                1,
                FILE,
                reference(0, 1),
                &[non_resident(
                    0x80,
                    Stream {
                        vcn: 4,
                        runs: &second_run,
                        ..stream(0, 0)
                    },
                )],
            ),
        );
    }
    mft_attrs.push(file_name(root, &wide("$MFT"), 3));
    mft_attrs.push(non_resident(
        0x80,
        Stream {
            runs: if split_mft { &first_run } else { &both_runs },
            ..stream(TABLE_BYTES, TABLE_BYTES)
        },
    ));
    recs.insert(0, record(1, FILE, 0, &mft_attrs));

    recs.insert(5, record(5, DIR, 0, &[info(0x6), file_name(root, &wide("."), 3)]));
    recs.insert(16, record(3, DIR, 0, &[info(0), file_name(root, &wide("docs"), 1)]));
    // Named streams must not replace the size of the main stream.
    recs.insert(
        17,
        record(
            1,
            FILE,
            0,
            &[
                info(0x20),
                file_name(docs, &wide("big.bin"), 1),
                non_resident(0x80, stream(8192, 5000)),
                resident(0x80, "Zone.Identifier", &[b'z'; 26]),
            ],
        ),
    );
    recs.insert(
        18,
        record(
            1,
            FILE,
            0,
            &[
                info(0x20),
                file_name(docs, &wide("small.txt"), 1),
                resident(0x80, "", &[b's'; 100]),
            ],
        ),
    );
    recs.insert(
        19,
        record(
            1,
            FILE,
            0,
            &[
                info(0x20),
                file_name(root, &wide("a.dll"), 1),
                file_name(root, &wide("A~1.DLL"), 2),
                file_name(docs, &wide("b.dll"), 1),
                non_resident(0x80, stream(4096, 4000)),
            ],
        ),
    );
    recs.insert(
        20,
        record(
            1,
            FILE,
            0,
            &[
                info(0x820),
                file_name(docs, &wide("packed.log"), 1),
                non_resident(
                    0x80,
                    Stream {
                        flags: 0x0001,
                        total: 8192,
                        ..stream(65_536, 65_536)
                    },
                ),
            ],
        ),
    );
    recs.insert(
        21,
        record(
            1,
            FILE,
            0,
            &[
                info(0x620),
                file_name(docs, &wide("wof.exe"), 1),
                non_resident(
                    0x80,
                    Stream {
                        flags: 0x8000,
                        ..stream(262_144, 262_144)
                    },
                ),
                non_resident(
                    0x80,
                    Stream {
                        name: "WofCompressedData",
                        ..stream(12_288, 11_000)
                    },
                ),
                resident(0xC0, "", &0x8000_0017u32.to_le_bytes()),
            ],
        ),
    );
    // A heavily fragmented file: its $DATA lives only in extension records.
    recs.insert(
        22,
        record(1, FILE, 0, &[info(0x20), file_name(docs, &wide("frag.vhd"), 1)]),
    );
    recs.insert(
        23,
        record(
            1,
            FILE,
            reference(22, 1),
            &[non_resident(0x80, stream(1 << 20, 1_000_000))],
        ),
    );
    recs.insert(
        24,
        record(
            1,
            FILE,
            reference(22, 1),
            &[non_resident(
                0x80,
                Stream {
                    vcn: 5,
                    ..stream(777, 777)
                },
            )],
        ),
    );
    let mut torn = record(
        1,
        FILE,
        0,
        &[info(0), file_name(docs, &wide("torn"), 1)],
    );
    torn[RECORD - 1] ^= 0xFF;
    recs.insert(25, torn);
    recs.insert(26, record(1, 0, 0, &[info(0), file_name(docs, &wide("deleted"), 1)]));
    recs.insert(
        27,
        record(
            1,
            FILE,
            0,
            &[info(0), file_name(reference(16, 2), &wide("stale_parent"), 1)],
        ),
    );
    recs.insert(
        28,
        record(
            1,
            DIR,
            0,
            &[
                info(0x400),
                file_name(root, &wide("junction"), 1),
                resident(0xC0, "", &0xA000_0003u32.to_le_bytes()),
            ],
        ),
    );
    recs.insert(
        29,
        record(
            1,
            FILE,
            0,
            &[
                info(0),
                file_name(docs, &[b'x' as u16, 0xD800], 1),
                resident(0x80, "", b"1"),
            ],
        ),
    );
    // Two directories that claim to contain each other must not loop or be attached.
    recs.insert(
        30,
        record(1, DIR, 0, &[info(0), file_name(reference(31, 1), &wide("ouro"), 1)]),
    );
    recs.insert(
        31,
        record(1, DIR, 0, &[info(0), file_name(reference(30, 1), &wide("boros"), 1)]),
    );

    let mut img = vec![0u8; VOLUME_CLUSTERS * CLUSTER];
    put(&mut img, 3, b"NTFS    ");
    put(&mut img, 0x0B, &512u16.to_le_bytes());
    img[0x0D] = 8;
    put(&mut img, 0x28, &((VOLUME_CLUSTERS * 8) as u64).to_le_bytes());
    put(&mut img, 0x30, &(EXTENTS[0].0 as u64).to_le_bytes());
    img[0x40] = (-10i8) as u8;

    for (number, rec) in recs {
        let mut pos = number * RECORD;
        for (lcn, clusters) in EXTENTS {
            if pos < clusters * CLUSTER {
                put(&mut img, lcn * CLUSTER + pos, &rec);
                break;
            }
            pos -= clusters * CLUSTER;
        }
    }
    img
}

fn scan(img: Vec<u8>, threads: usize) -> (Result<FlatTreeArena, ScanError>, u64) {
    let root = NormalizedScanRoot {
        display_path: OsString::from("X:\\"),
        extended_wide: OsStr::new("\\\\?\\X:\\").encode_wide().collect(),
    };
    let progress = ScanProgressCounters::default();
    let res = scan_mft(
        &MemVolume(img),
        &root,
        threads,
        &AtomicBool::new(false),
        &progress,
    )
    .map(|mut arena| {
        arena.finalize_aggregation();
        arena
    });
    (res, progress.error_count.load(Ordering::Relaxed))
}

fn find<'a>(arena: &'a FlatTreeArena, name: &str) -> &'a TreeNode {
    (1..arena.node_count() as u32)
        .find(|&id| arena.node_name(id) == name)
        .and_then(|id| arena.node(id))
        .unwrap_or_else(|| panic!("{name} missing"))
}

#[test]
fn synthetic_volume_has_exact_sizes_and_structure() {
    for split_mft in [false, true] {
        let (res, errors) = scan(build_image(split_mft), 4);
        let arena = res.expect("scan image");

        for (name, logical, allocated) in [
            ("$MFT", TABLE_BYTES, TABLE_BYTES),
            ("big.bin", 5000, 8192),
            ("small.txt", 100, 0),
            ("packed.log", 65_536, 8192),
            ("wof.exe", 262_144, 12_288),
            ("frag.vhd", 1_000_000, 1 << 20),
        ] {
            let n = find(&arena, name);
            assert_eq!((n.logical, n.allocated), (logical, allocated), "{name}");
        }
        assert_eq!(find(&arena, "big.bin").mtime, 1_577_836_800_000);

        let links = [find(&arena, "a.dll"), find(&arena, "b.dll")];
        assert_eq!(links.iter().map(|n| n.allocated).sum::<u64>(), 4096);
        assert_eq!(
            links
                .iter()
                .filter(|n| n.flags & NODE_FLAG_HARDLINK_DUP != 0)
                .count(),
            1
        );

        assert_ne!(find(&arena, "junction").flags & NODE_FLAG_REPARSE, 0);
        assert_eq!(find(&arena, "wof.exe").flags & NODE_FLAG_REPARSE, 0);
        assert_ne!(find(&arena, "x\u{FFFD}").flags & NODE_FLAG_NAME_LOSSY, 0);

        let names: Vec<&str> = (1..arena.node_count() as u32)
            .map(|id| arena.node_name(id))
            .collect();
        for absent in ["A~1.DLL", ".", "torn", "deleted", "stale_parent", "ouro", "boros"] {
            assert!(!names.contains(&absent), "{absent} must not be listed");
        }

        let root = arena.node(0).unwrap();
        assert_eq!(
            root.allocated,
            TABLE_BYTES + 8192 + 4096 + 8192 + 12_288 + (1 << 20)
        );
        assert_eq!((root.file_count, root.dir_count), (9, 2));
        // torn record + stale parent + the two self-contained directories
        assert_eq!(errors, 4);
    }
}

#[test]
fn cancelled_or_unreadable_volumes_fail_cleanly() {
    let root = NormalizedScanRoot {
        display_path: OsString::from("X:\\"),
        extended_wide: OsStr::new("\\\\?\\X:\\").encode_wide().collect(),
    };
    let res = scan_mft(
        &MemVolume(build_image(false)),
        &root,
        2,
        &AtomicBool::new(true),
        &ScanProgressCounters::default(),
    );
    assert!(matches!(res, Err(ScanError::Cancelled)));

    assert!(scan(vec![0; 8192], 1).0.is_err(), "not NTFS");
    let mut truncated = build_image(false);
    truncated.truncate(21 * CLUSTER);
    assert!(scan(truncated, 1).0.is_err(), "table cut short");
}

/// Damaged tables may give an error or a partial tree, but never a panic or a hang.
#[test]
fn random_corruption_never_panics() {
    let images = [build_image(false), build_image(true)];
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state as usize
    };
    let (mut ok, mut failed) = (0, 0);
    for i in 0..6_000 {
        let mut img = images[i % 2].clone();
        for _ in 0..1 + next() % 8 {
            let (lcn, _) = EXTENTS[next() % 2];
            // Bias towards headers and attributes, where the interesting fields are.
            let pos = lcn * CLUSTER + (next() % 16) * RECORD + next() % 400;
            img[pos] = match next() % 3 {
                0 => 0xFF,
                1 => 0,
                _ => next() as u8,
            };
        }
        match scan(img, 1).0 {
            Ok(_) => ok += 1,
            Err(_) => failed += 1,
        }
    }
    assert!(ok > 0 && failed > 0, "ok={ok} failed={failed}");
}

/// Compares both engines on a real drive. Needs an Administrator terminal:
/// `cargo test --test phase2_mft_tests real_drive -- --ignored --nocapture`
#[test]
#[ignore = "needs Administrator and scans a whole real drive"]
fn real_drive_mft_matches_walker() {
    let root = std::env::var_os("RTS_SCAN_ROOT").unwrap_or_else(|| OsString::from("C:\\"));
    let run = |mode| {
        let arena = execute_hybrid_scan(
            &root,
            mode,
            &AtomicBool::new(false),
            &ScanProgressCounters::default(),
        )
        .expect("scan");
        let n = *arena.node(0).unwrap();
        println!(
            "{:?}: ms={} files={} dirs={} allocated={} logical={} errors={}",
            arena.engine,
            arena.scan_duration_ms,
            n.file_count,
            n.dir_count,
            n.allocated,
            n.logical,
            arena.error_count
        );
        let top: BTreeMap<String, u64> = arena
            .children_ids(0)
            .into_iter()
            .map(|id| (arena.node_name(id).to_string(), arena.node(id).unwrap().allocated))
            .collect();
        (n, top)
    };
    let (_, mft) = run(ScanModePreference::TurboMft);
    let (_, walker) = run(ScanModePreference::Walker);

    println!("top-level entries that differ by more than 1 MB (MFT, walker):");
    for (name, &m) in &mft {
        let w = walker.get(name).copied().unwrap_or(0);
        if m.abs_diff(w) > 1 << 20 {
            println!("  {name}: {m} {w}");
        }
    }
    for name in ["Users", "Program Files"] {
        if let (Some(&m), Some(&w)) = (mft.get(name), walker.get(name)) {
            assert!(
                m.abs_diff(w) as f64 <= w as f64 * 0.02,
                "{name}: MFT {m} vs walker {w} differ by more than 2%"
            );
        }
    }
}
