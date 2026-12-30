use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::{MappedRwLockReadGuard, Mutex, MutexGuard, RwLock, RwLockReadGuard};
use serde::Serialize;

use crate::arena::{FlatTreeArena, ScannerEngineKind};
use crate::error::ScanError;
use crate::features::changes::ChangeTracker;

const ASYNC_DROP_NODE_THRESHOLD: usize = 4_096;

/// A published scan. Readers share it; edits (deleted or changed files) take turns.
/// Drops large arenas on a background thread when the final reference is released, preventing
/// deallocation pauses on Tauri IPC reader threads or the UI thread.
pub struct ScanSnapshot {
    pub snapshot_id: u64,
    arena: RwLock<Option<FlatTreeArena>>,
    editing: Mutex<()>,
    tracker: OnceLock<ChangeTracker>,
}

impl ScanSnapshot {
    pub fn new(snapshot_id: u64, arena: FlatTreeArena) -> Self {
        Self {
            snapshot_id,
            arena: RwLock::new(Some(arena)),
            editing: Mutex::new(()),
            tracker: OnceLock::new(),
        }
    }

    /// Do not call this again while holding the returned guard: a waiting edit would block both.
    pub fn arena(&self) -> MappedRwLockReadGuard<'_, FlatTreeArena> {
        RwLockReadGuard::map(self.arena.read(), |a| {
            a.as_ref().expect("ScanSnapshot arena present until Drop")
        })
    }

    /// Held for the whole of an edit, including the disk reads that lead up to it.
    pub fn begin_edit(&self) -> MutexGuard<'_, ()> {
        self.editing.lock()
    }

    /// Changes the tree and recomputes all totals.
    pub fn edit<R>(&self, change: impl FnOnce(&mut FlatTreeArena) -> R) -> R {
        let mut guard = self.arena.write();
        let arena = guard.as_mut().expect("ScanSnapshot arena present until Drop");
        let result = change(arena);
        arena.finalize_aggregation();
        result
    }

    pub fn attach_tracker(&self, tracker: ChangeTracker) {
        let _ = self.tracker.set(tracker);
    }

    pub fn tracker(&self) -> Option<&ChangeTracker> {
        self.tracker.get()
    }
}

impl Drop for ScanSnapshot {
    fn drop(&mut self) {
        if let Some(arena) = self.arena.get_mut().take() {
            if arena.node_count() > ASYNC_DROP_NODE_THRESHOLD {
                let _ = std::thread::Builder::new()
                    .name("rts-arena-drop".into())
                    .spawn(move || drop(arena));
            }
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SnapshotSummary {
    pub snapshot_id: u64,
    pub root_path: String,
    pub engine: ScannerEngineKind,
    pub total_nodes: usize,
    pub total_files: u32,
    pub total_dirs: u32,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub scan_duration_ms: u64,
    pub error_count: u64,
    pub fallback_reason: Option<String>,
}

impl SnapshotSummary {
    pub fn from_snapshot(snap: &ScanSnapshot) -> Self {
        let arena = snap.arena();
        let root_node = arena.node(0).copied();
        Self {
            snapshot_id: snap.snapshot_id,
            root_path: arena.root_display.clone(),
            engine: arena.engine,
            total_nodes: arena.node_count(),
            total_files: root_node.map(|n| n.file_count).unwrap_or(0),
            total_dirs: root_node.map(|n| n.dir_count).unwrap_or(0),
            logical_bytes: root_node.map(|n| n.logical).unwrap_or(0),
            allocated_bytes: root_node.map(|n| n.allocated).unwrap_or(0),
            scan_duration_ms: arena.scan_duration_ms,
            error_count: arena.error_count,
            fallback_reason: arena.fallback_reason.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScanProgressEvent {
    Started {
        generation: u64,
        root_path: String,
    },
    Progress {
        generation: u64,
        files_scanned: u64,
        dirs_scanned: u64,
        logical_bytes: u64,
        allocated_bytes: u64,
        error_count: u64,
        elapsed_ms: u64,
    },
    Done {
        summary: SnapshotSummary,
    },
    Cancelled {
        generation: u64,
    },
    Failed {
        generation: u64,
        error: ScanError,
    },
}

struct StateSlots {
    active_generation: u64,
    active_cancel: Option<Arc<AtomicBool>>,
    published: Option<Arc<ScanSnapshot>>,
}

pub struct AppState {
    slots: Mutex<StateSlots>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    pub fn new() -> Self {
        Self {
            slots: Mutex::new(StateSlots {
                active_generation: 0,
                active_cancel: None,
                published: None,
            }),
        }
    }

    /// Cancels any currently running scan and reserves a strictly monotonic `generation` + cancel token.
    pub fn begin_scan(&self) -> (u64, Arc<AtomicBool>) {
        let mut slots = self.slots.lock();
        if let Some(prev_cancel) = slots.active_cancel.take() {
            prev_cancel.store(true, Ordering::Release);
        }
        slots.active_generation = slots.active_generation.saturating_add(1);
        let gen_id = slots.active_generation;
        let cancel = Arc::new(AtomicBool::new(false));
        slots.active_cancel = Some(Arc::clone(&cancel));
        (gen_id, cancel)
    }

    /// Cancels the active scan (if any) without starting a replacement scan.
    pub fn cancel_active_scan(&self) {
        let mut slots = self.slots.lock();
        if let Some(prev_cancel) = slots.active_cancel.take() {
            prev_cancel.store(true, Ordering::Release);
        }
    }

    /// Publishes `arena` ONLY if `generation` is still the active generation and not cancelled.
    /// Swaps under the lock and drops any displaced `Arc<ScanSnapshot>` outside the lock.
    pub fn try_publish(
        &self,
        generation: u64,
        cancel: &AtomicBool,
        arena: FlatTreeArena,
    ) -> Result<Arc<ScanSnapshot>, ScanError> {
        let new_snap = Arc::new(ScanSnapshot::new(generation, arena));
        let displaced;
        {
            let mut slots = self.slots.lock();
            if slots.active_generation != generation || cancel.load(Ordering::Acquire) {
                drop(slots);
                drop(new_snap);
                return Err(ScanError::Cancelled);
            }
            slots.active_cancel = None;
            displaced = slots.published.replace(Arc::clone(&new_snap));
        }
        // Drop old snapshot reference outside state lock (Async Drop handles large arena if last ref)
        drop(displaced);
        Ok(new_snap)
    }

    /// Returns a cloned `Arc<ScanSnapshot>` only if `snapshot_id` matches the published snapshot.
    pub fn require_snapshot(&self, snapshot_id: u64) -> Result<Arc<ScanSnapshot>, ScanError> {
        let slots = self.slots.lock();
        let Some(ref snap) = slots.published else {
            return Err(ScanError::NoSnapshot);
        };
        if snap.snapshot_id != snapshot_id {
            return Err(ScanError::StaleSnapshot {
                requested: snapshot_id,
                current: snap.snapshot_id,
            });
        }
        Ok(Arc::clone(snap))
    }

    pub fn latest_snapshot(&self) -> Option<Arc<ScanSnapshot>> {
        self.slots.lock().published.clone()
    }
}
