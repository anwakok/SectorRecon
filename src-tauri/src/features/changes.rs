//! Keeps a finished scan up to date: remembers which folders changed on disk, and re-reads only
//! those folders when asked to.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use parking_lot::Mutex;
use rayon::prelude::*;
use serde::Serialize;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_SIZE,
};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::arena::{
    FlatTreeArena, PreparedChildBatch, ScannerEngineKind, TreeNode, NODE_FLAG_HARDLINK_DUP,
};
use crate::error::ScanError;
use crate::scanner::walker::list_tree;
use crate::scanner::{detect_volume_profile, NormalizedScanRoot};
use crate::state::ScanSnapshot;

/// 64 KB is the most a network drive accepts.
const BUFFER_BYTES: usize = 64 * 1024;
const STOP_CHECK_MS: u32 = 250;
/// Beyond this a fresh scan is quicker than re-reading folder by folder.
const MAX_DIRTY_FOLDERS: usize = 20_000;
/// Removed items keep about 80 bytes each until the next scan. Updating stops at this many, so a
/// scan left running for days cannot use more and more memory.
pub const MAX_REMOVED_NODES: usize = 300_000;

#[derive(Default)]
struct Dirty {
    folders: HashSet<OsString>,
    /// Windows dropped notifications, so the list above is incomplete.
    overflowed: bool,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ChangeStatus {
    pub tracking: bool,
    pub pending: usize,
    pub overflowed: bool,
}

/// Watches a folder tree until dropped.
pub struct ChangeTracker {
    dirty: Arc<Mutex<Dirty>>,
    stop: Arc<AtomicBool>,
}

impl Drop for ChangeTracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl ChangeTracker {
    /// Returns once Windows has started recording, so nothing after this call is missed.
    pub fn start(root: &NormalizedScanRoot) -> Result<Self, ScanError> {
        let folder = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY.0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OVERLAPPED.0)
            .open(OsString::from_wide(&root.extended_wide))?;
        let tracker = Self {
            dirty: Arc::default(),
            stop: Arc::default(),
        };
        let (dirty, stop) = (Arc::clone(&tracker.dirty), Arc::clone(&tracker.stop));
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("rts-watch".into())
            .spawn(move || watch(folder, &dirty, &stop, &ready_tx))?;
        match ready_rx.recv() {
            Ok(true) => Ok(tracker),
            _ => Err(ScanError::Io("This drive does not report changes".into())),
        }
    }

    pub fn status(&self) -> ChangeStatus {
        let dirty = self.dirty.lock();
        ChangeStatus {
            tracking: true,
            pending: dirty.folders.len(),
            overflowed: dirty.overflowed,
        }
    }

    /// From here on only a new scan is exact.
    pub fn give_up(&self) {
        self.dirty.lock().overflowed = true;
    }

    pub fn take(&self) -> HashSet<OsString> {
        std::mem::take(&mut self.dirty.lock().folders)
    }
}

fn watch(
    folder: std::fs::File,
    dirty: &Mutex<Dirty>,
    stop: &AtomicBool,
    ready: &mpsc::Sender<bool>,
) {
    let handle = HANDLE(folder.as_raw_handle());
    let Ok(event) = (unsafe { CreateEventW(None, true, false, None) }) else {
        let _ = ready.send(false);
        return;
    };
    // u32 elements give the alignment that the notification records need.
    let mut buf = vec![0u32; BUFFER_BYTES / 4];
    loop {
        let mut request = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let started = unsafe {
            let _ = ResetEvent(event);
            ReadDirectoryChangesW(
                handle,
                buf.as_mut_ptr().cast(),
                BUFFER_BYTES as u32,
                true,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_SIZE,
                None,
                Some(&mut request),
                None,
            )
            .is_ok()
        };
        let _ = ready.send(started);
        if !started {
            dirty.lock().overflowed = true;
            break;
        }
        let mut stopping = false;
        while unsafe { WaitForSingleObject(event, STOP_CHECK_MS) } != WAIT_OBJECT_0 {
            if stop.load(Ordering::Acquire) {
                stopping = true;
                let _ = unsafe { CancelIoEx(handle, Some(&request)) };
                break;
            }
        }
        // Always wait for the request to end: until then Windows may still write to `buf`.
        let mut bytes = 0u32;
        let finished =
            unsafe { GetOverlappedResult(handle, &request, &mut bytes, true).is_ok() };
        if stopping || stop.load(Ordering::Acquire) {
            break;
        }
        if !finished || bytes == 0 {
            dirty.lock().overflowed = true;
            continue;
        }
        let raw: Vec<u8> = buf
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .take(bytes as usize)
            .collect();
        let changed = changed_folders(&raw);
        let mut state = dirty.lock();
        state.folders.extend(changed);
        if state.folders.len() > MAX_DIRTY_FOLDERS {
            state.folders.clear();
            state.overflowed = true;
        }
    }
    let _ = unsafe { CloseHandle(event) };
}

/// Folders (relative to the watched root) that contain the reported items.
pub fn changed_folders(buf: &[u8]) -> Vec<OsString> {
    let u32_at = |o: usize| {
        buf.get(o..o + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    };
    let mut out = Vec::new();
    let mut offset = 0usize;
    while let (Some(next), Some(len)) = (u32_at(offset), u32_at(offset + 8)) {
        let Some(name) = buf.get(offset + 12..offset + 12 + len) else {
            break;
        };
        let wide: Vec<u16> = name
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let parent_len = wide.iter().rposition(|&c| c == u16::from(b'\\')).unwrap_or(0);
        out.push(OsString::from_wide(&wide[..parent_len]));
        if next == 0 {
            break;
        }
        offset += next;
    }
    out
}

/// The deepest folder of `relative` that the scan knows. A new folder resolves to its parent, whose
/// listing then shows it as new.
fn resolve(arena: &FlatTreeArena, relative: &OsString) -> u32 {
    let mut current = 0;
    let wide: Vec<u16> = relative.encode_wide().collect();
    for part in wide.split(|&c| c == u16::from(b'\\')).filter(|p| !p.is_empty()) {
        let name = String::from_utf16_lossy(part);
        let children = arena.children_ids(current);
        let found = children
            .iter()
            .find(|&&id| arena.node_name(id) == name)
            .or_else(|| {
                children
                    .iter()
                    .find(|&&id| arena.node_name(id).eq_ignore_ascii_case(&name))
            });
        match found {
            Some(&id) if arena.nodes[id as usize].is_dir() => current = id,
            _ => break,
        }
    }
    current
}

struct NewItem {
    name: Vec<u16>,
    node: TreeNode,
    contents: Option<FlatTreeArena>,
}

struct FolderUpdate {
    folder: u32,
    gone: Vec<u32>,
    changed: Vec<(u32, TreeNode)>,
    new: Vec<NewItem>,
}

/// Compares a fresh listing with what the scan has for one folder.
fn compare(arena: &FlatTreeArena, folder: u32, listing: &FlatTreeArena) -> FolderUpdate {
    let mut known: HashMap<Vec<u16>, u32> = arena
        .children_ids(folder)
        .into_iter()
        .map(|id| (arena.wide_name(id), id))
        .collect();
    let mut update = FolderUpdate {
        folder,
        gone: Vec::new(),
        changed: Vec::new(),
        new: Vec::new(),
    };
    for fresh_id in listing.children_ids(0) {
        let fresh = listing.nodes[fresh_id as usize];
        let name = listing.wide_name(fresh_id);
        if let Some(id) = known.remove(&name) {
            let old = &arena.nodes[id as usize];
            if old.is_dir() == fresh.is_dir() {
                let same = old.logical == fresh.logical && old.mtime == fresh.mtime;
                // A listing cannot tell that this link's space is already charged elsewhere.
                let known_link = old.flags & NODE_FLAG_HARDLINK_DUP != 0 && same;
                if !fresh.is_dir() && !known_link && (!same || old.allocated != fresh.allocated) {
                    update.changed.push((id, fresh));
                }
                continue;
            }
            update.gone.push(id);
        }
        update.new.push(NewItem {
            name,
            node: fresh,
            contents: None,
        });
    }
    // The MFT engine also lists NTFS metadata files such as $MFT, which no listing shows.
    let mft_root = folder == 0 && arena.engine == ScannerEngineKind::NtfsMft;
    update.gone.extend(
        known
            .into_values()
            .filter(|&id| !(mft_root && arena.node_name(id).starts_with('$'))),
    );
    update
}

fn apply(arena: &mut FlatTreeArena, update: FolderUpdate) -> Result<(), ScanError> {
    if arena.is_removed(update.folder) {
        return Ok(());
    }
    for id in update.gone {
        arena.remove_subtree(id);
    }
    for (id, fresh) in update.changed {
        let node = &mut arena.nodes[id as usize];
        node.logical = fresh.logical;
        node.allocated = fresh.allocated;
        node.mtime = fresh.mtime;
        node.flags = fresh.flags;
    }
    if update.new.is_empty() {
        return Ok(());
    }
    let mut batch = PreparedChildBatch::with_capacity(update.new.len());
    for item in &update.new {
        let n = &item.node;
        batch.push_entry(&item.name, n.logical, n.allocated, n.mtime, n.flags)?;
    }
    let base = arena.append_prepared_batch(update.folder, &batch)?;
    for (i, item) in update.new.iter().enumerate() {
        if let Some(contents) = &item.contents {
            arena.graft_children(base + i as u32, contents)?;
        }
    }
    Ok(())
}

/// Re-reads the given folders and updates the scan. Returns how many folders differed. Hard links
/// created since the scan are counted as separate files; only a new scan can tell.
pub fn apply_folders(
    snap: &ScanSnapshot,
    folders: &HashSet<OsString>,
) -> Result<usize, ScanError> {
    let _editing = snap.begin_edit();
    let (root, targets) = {
        let arena = snap.arena();
        let targets: BTreeMap<u32, Vec<u16>> = folders
            .iter()
            .filter_map(|relative| {
                let id = resolve(&arena, relative);
                Some((id, arena.full_path_extended(id)?.encode_wide().collect()))
            })
            .collect();
        let root = NormalizedScanRoot {
            display_path: arena.root_path.clone(),
            extended_wide: arena.root_extended_wide.clone(),
        };
        (root, targets)
    };
    let profile = detect_volume_profile(&root);

    let updates: Vec<FolderUpdate> = targets
        .into_par_iter()
        .filter_map(|(id, path)| {
            // A folder that cannot be listed is left as it was. If it is gone, its parent changed too.
            let listing = list_tree(&path, &profile, false)?;
            let mut update = compare(&snap.arena(), id, &listing);
            for item in update.new.iter_mut().filter(|i| i.node.is_dir()) {
                let mut child = path.clone();
                if child.last() != Some(&u16::from(b'\\')) {
                    child.push(u16::from(b'\\'));
                }
                child.extend_from_slice(&item.name);
                item.contents = list_tree(&child, &profile, true);
            }
            let same = update.gone.is_empty() && update.changed.is_empty() && update.new.is_empty();
            (!same).then_some(update)
        })
        .collect();

    let count = updates.len();
    if count > 0 {
        snap.edit(|arena| {
            for update in updates {
                apply(arena, update)?;
            }
            Ok::<(), ScanError>(())
        })?;
    }
    Ok(count)
}

/// Updates the scan after an attempt to delete some items. Each comes with whether it still exists.
pub fn sync_after_delete(snap: &ScanSnapshot, items: &[(u32, bool)]) -> Result<(), ScanError> {
    let _editing = snap.begin_edit();
    // Still there: cancelled, or only partly deleted because something in it was in use.
    let (root, kept): (_, Vec<(u32, Vec<u16>)>) = {
        let arena = snap.arena();
        let kept = items
            .iter()
            .filter(|&&(id, exists)| exists && arena.node(id).is_some_and(|n| n.is_dir()))
            .filter_map(|&(id, _)| Some((id, arena.full_path_extended(id)?.encode_wide().collect())))
            .collect();
        let root = NormalizedScanRoot {
            display_path: arena.root_path.clone(),
            extended_wide: arena.root_extended_wide.clone(),
        };
        (root, kept)
    };
    let profile = detect_volume_profile(&root);
    let fresh: Vec<(u32, FlatTreeArena)> = kept
        .into_iter()
        .filter_map(|(id, path)| Some((id, list_tree(&path, &profile, true)?)))
        .collect();

    snap.edit(|arena| {
        for &(id, exists) in items {
            if !exists {
                arena.remove_subtree(id);
            }
        }
        for (id, contents) in &fresh {
            arena.remove_children(*id);
            arena.graft_children(*id, contents)?;
        }
        Ok(())
    })
}
