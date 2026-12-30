//! Saved folder sizes of earlier scans, and what changed since. Only folders are stored.
//!
//! File layout: magic, header length (u32), JSON header, then zstd-compressed records of
//! `parent: u32, allocated: u64, name_bytes: u16, name`. Parents come first.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::arena::{FlatTreeArena, ScannerEngineKind, NO_NODE};
use crate::error::ScanError;

const MAGIC: &[u8; 8] = b"RTSCAN1\n";
const EXTENSION: &str = "rtscan";
const COMPRESSION_LEVEL: i32 = 5;
const MAX_HEADER_BYTES: u32 = 64 * 1024;
const MAX_FOLDERS: u32 = 50_000_000;
pub const MAX_CHANGES: usize = 500;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedScan {
    /// Milliseconds since 1970; also the file name.
    pub saved_at: u64,
    pub root_path: String,
    pub engine: ScannerEngineKind,
    pub allocated_bytes: u64,
    pub file_count: u32,
    pub folder_count: u32,
    pub error_count: u64,
}

struct SavedFolder {
    parent: u32,
    allocated: u64,
    name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// The whole folder is new.
    Added,
    /// The whole folder is gone.
    Removed,
    /// Files directly in the folder changed; its subfolders are listed on their own.
    Changed,
}

#[derive(Clone, Debug, Serialize)]
pub struct FolderChange {
    pub kind: ChangeKind,
    pub path: String,
    /// Missing for removed folders.
    pub node_id: Option<u32>,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub delta_bytes: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Comparison {
    pub before: SavedScan,
    pub after_bytes: u64,
    pub delta_bytes: i64,
    pub total_changes: usize,
    /// Largest differences first; their deltas add up to `delta_bytes` when none are cut off.
    pub changes: Vec<FolderChange>,
}

pub fn storage_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("SectorRecon")
        .join("Scans")
}

fn file_path(dir: &Path, saved_at: u64) -> PathBuf {
    dir.join(format!("{saved_at}.{EXTENSION}"))
}

pub fn save(arena: &FlatTreeArena, dir: &Path) -> Result<SavedScan, ScanError> {
    let root = arena.node(0).ok_or(ScanError::NoSnapshot)?;
    let saved_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let mut header = SavedScan {
        saved_at,
        root_path: arena.root_display.clone(),
        engine: arena.engine,
        allocated_bytes: root.allocated,
        file_count: root.file_count,
        folder_count: 0,
        error_count: arena.error_count,
    };

    let mut index = vec![NO_NODE; arena.node_count()];
    let mut folders = Vec::new();
    for id in 0..arena.node_count() as u32 {
        if arena.nodes[id as usize].is_dir() && !arena.is_removed(id) {
            index[id as usize] = folders.len() as u32;
            folders.push(id);
        }
    }
    header.folder_count = folders.len() as u32;
    let json = serde_json::to_vec(&header).map_err(|e| ScanError::Internal(e.to_string()))?;

    fs::create_dir_all(dir)?;
    let target = file_path(dir, saved_at);
    let partial = target.with_extension("partial");
    let write = || -> io::Result<()> {
        let mut file = BufWriter::new(File::create(&partial)?);
        file.write_all(MAGIC)?;
        file.write_all(&(json.len() as u32).to_le_bytes())?;
        file.write_all(&json)?;
        let mut body = zstd::Encoder::new(file, COMPRESSION_LEVEL)?;
        for &id in &folders {
            let node = &arena.nodes[id as usize];
            let parent = index.get(node.parent as usize).copied().unwrap_or(NO_NODE);
            let name = if id == 0 { "" } else { arena.node_name(id) };
            body.write_all(&parent.to_le_bytes())?;
            body.write_all(&node.allocated.to_le_bytes())?;
            body.write_all(&(name.len() as u16).to_le_bytes())?;
            body.write_all(name.as_bytes())?;
        }
        body.finish()?.into_inner()?.sync_all()?;
        fs::rename(&partial, &target)
    };
    if let Err(e) = write() {
        let _ = fs::remove_file(&partial);
        return Err(e.into());
    }
    Ok(header)
}

fn read_header(file: &mut impl Read) -> io::Result<SavedScan> {
    let bad = || io::Error::new(ErrorKind::InvalidData, "Not a saved scan");
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)?;
    let len = read_u32(file)?;
    if &magic != MAGIC || len > MAX_HEADER_BYTES {
        return Err(bad());
    }
    let mut json = vec![0u8; len as usize];
    file.read_exact(&mut json)?;
    serde_json::from_slice(&json).map_err(|_| bad())
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn load(path: &Path) -> io::Result<(SavedScan, Vec<SavedFolder>)> {
    let bad = |what| io::Error::new(ErrorKind::InvalidData, what);
    let mut file = BufReader::new(File::open(path)?);
    let header = read_header(&mut file)?;
    if header.folder_count == 0 || header.folder_count > MAX_FOLDERS {
        return Err(bad("Damaged saved scan"));
    }
    let mut body = BufReader::new(zstd::Decoder::new(file)?);
    // Not reserved from the header: a damaged count must not allocate gigabytes.
    let mut folders = Vec::new();
    for i in 0..header.folder_count {
        let parent = read_u32(&mut body)?;
        let mut allocated = [0u8; 8];
        body.read_exact(&mut allocated)?;
        let mut len = [0u8; 2];
        body.read_exact(&mut len)?;
        let mut name = vec![0u8; usize::from(u16::from_le_bytes(len))];
        body.read_exact(&mut name)?;
        if (i == 0) != (parent == NO_NODE) || (i > 0 && parent >= i) {
            return Err(bad("Damaged saved scan"));
        }
        folders.push(SavedFolder {
            parent,
            allocated: u64::from_le_bytes(allocated),
            name: String::from_utf8(name).map_err(|_| bad("Damaged saved scan"))?,
        });
    }
    Ok((header, folders))
}

/// Saved scans of the same folder, newest first. Unreadable files are skipped.
pub fn list(dir: &Path, root_path: &str) -> Vec<SavedScan> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut scans: Vec<SavedScan> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == EXTENSION))
        .filter_map(|e| {
            let header = read_header(&mut BufReader::new(File::open(e.path()).ok()?)).ok()?;
            // The name is used to find the file again, so it must agree with the header.
            (e.path() == file_path(dir, header.saved_at)).then_some(header)
        })
        .filter(|s| s.root_path.eq_ignore_ascii_case(root_path))
        .collect();
    scans.sort_unstable_by_key(|s| Reverse(s.saved_at));
    scans
}

pub fn remove(dir: &Path, saved_at: u64) -> Result<(), ScanError> {
    Ok(fs::remove_file(file_path(dir, saved_at))?)
}

pub fn compare(arena: &FlatTreeArena, dir: &Path, saved_at: u64) -> Result<Comparison, ScanError> {
    let (before, saved) = load(&file_path(dir, saved_at))?;
    let after_bytes = arena.node(0).map_or(0, |n| n.allocated);

    let mut saved_children: Vec<Vec<u32>> = vec![Vec::new(); saved.len()];
    for (i, folder) in saved.iter().enumerate().skip(1) {
        saved_children[folder.parent as usize].push(i as u32);
    }

    enum Found {
        Node(u32),
        Saved(u32),
    }
    let mut found: Vec<(ChangeKind, Found, u64, u64)> = Vec::new();
    let mut pending = vec![(0u32, 0u32)];
    while let Some((node_id, saved_id)) = pending.pop() {
        let mut old: HashMap<&str, u32> = saved_children[saved_id as usize]
            .iter()
            .map(|&i| (saved[i as usize].name.as_str(), i))
            .collect();
        // What is left after subtracting subfolders are the files directly in this folder.
        let mut files_now = arena.nodes[node_id as usize].allocated;
        let mut files_before = saved[saved_id as usize].allocated;
        for &i in &saved_children[saved_id as usize] {
            files_before = files_before.saturating_sub(saved[i as usize].allocated);
        }
        for child in arena.children_ids(node_id) {
            let node = &arena.nodes[child as usize];
            if !node.is_dir() {
                continue;
            }
            files_now = files_now.saturating_sub(node.allocated);
            match old.remove(arena.node_name(child)) {
                Some(i) => pending.push((child, i)),
                None if node.allocated > 0 => {
                    found.push((ChangeKind::Added, Found::Node(child), 0, node.allocated));
                }
                None => {}
            }
        }
        for i in old.into_values() {
            let size = saved[i as usize].allocated;
            if size > 0 {
                found.push((ChangeKind::Removed, Found::Saved(i), size, 0));
            }
        }
        if files_now != files_before {
            let node = Found::Node(node_id);
            found.push((ChangeKind::Changed, node, files_before, files_now));
        }
    }

    let delta = |before: u64, after: u64| after as i64 - before as i64;
    found.sort_by_key(|&(_, _, b, a)| Reverse(delta(b, a).unsigned_abs()));
    let total_changes = found.len();
    let changes = found
        .into_iter()
        .take(MAX_CHANGES)
        .map(|(kind, at, before_bytes, after_bytes)| {
            let (path, node_id) = match at {
                Found::Node(id) => {
                    let path = arena.full_path(id).unwrap_or_else(OsString::new);
                    (path.to_string_lossy().into_owned(), Some(id))
                }
                Found::Saved(i) => (saved_path(&before.root_path, &saved, i), None),
            };
            FolderChange {
                kind,
                path,
                node_id,
                before_bytes,
                after_bytes,
                delta_bytes: delta(before_bytes, after_bytes),
            }
        })
        .collect();

    Ok(Comparison {
        delta_bytes: delta(before.allocated_bytes, after_bytes),
        before,
        after_bytes,
        total_changes,
        changes,
    })
}

fn saved_path(root: &str, saved: &[SavedFolder], id: u32) -> String {
    let mut names = Vec::new();
    let mut current = id;
    while let Some(folder) = saved.get(current as usize).filter(|f| f.parent != NO_NODE) {
        names.push(folder.name.as_str());
        current = folder.parent;
    }
    names.reverse();
    format!("{}\\{}", root.trim_end_matches('\\'), names.join("\\"))
}
