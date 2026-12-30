pub mod arena;
pub mod error;
pub mod features;
pub mod scanner;
pub mod state;

use std::ffi::OsStr;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use mimalloc::MiMalloc;
use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{Manager, State};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Diagnostics::Debug::{SetErrorMode, SEM_FAILCRITICALERRORS};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use arena::aggregate::ExtensionStat;
use arena::FlatTreeArena;
use error::ScanError;
use features::changes::{self, ChangeStatus, ChangeTracker};
use features::history::{self, Comparison, SavedScan};
use features::rows::{
    self, ChildrenPage, LocatedRow, NodeInfo, PathStep, SortColumn, UnreadableFolders,
};
use features::search::{self, SearchResult};
use features::shell::{self, DeleteCheck};
use features::{icons, treemap};
use scanner::{
    execute_hybrid_scan, is_process_elevated, list_system_drives, DriveInfo, ScanModePreference,
    ScanProgressCounters,
};
use state::{AppState, ScanProgressEvent, ScanSnapshot, SnapshotSummary};

#[global_allocator]
static GLOBAL_ALLOCATOR: MiMalloc = MiMalloc;

#[derive(Clone, Debug, Serialize)]
pub struct SystemOverview {
    pub is_elevated: bool,
    pub drives: Vec<DriveInfo>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DevCacheDto {
    #[serde(flatten)]
    pub row: LocatedRow,
    pub kind: String,
}

/// Extensions beyond this rank are only counted, to keep the reply small.
const MAX_EXTENSION_ROWS: usize = 300;

#[derive(Clone, Debug, Serialize)]
pub struct InsightsDto {
    pub top_files: Vec<LocatedRow>,
    pub extensions: Vec<ExtensionStat>,
    pub extension_total: usize,
    pub dev_caches: Vec<DevCacheDto>,
}

pub fn suppress_critical_error_dialogs() {
    unsafe {
        let _ = SetErrorMode(SEM_FAILCRITICALERRORS);
    }
}

fn resolve_webview2_data_dir(elevated: bool) -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let profile_slot = if elevated { "elevated" } else { "user" };
    base.join("SectorRecon").join("WebView2").join(profile_slot)
}

#[tauri::command]
async fn get_system_overview() -> Result<SystemOverview, ScanError> {
    tauri::async_runtime::spawn_blocking(|| SystemOverview {
        is_elevated: is_process_elevated(),
        drives: list_system_drives(),
    })
    .await
    .map_err(|e| ScanError::Internal(format!("Join error: {e}")))
}

/// Starts an elevated copy of this app through the UAC prompt, then closes this one.
#[tauri::command]
async fn relaunch_as_admin(app: tauri::AppHandle) -> Result<(), ScanError> {
    let exe = std::env::current_exe()?;
    let started = tauri::async_runtime::spawn_blocking(move || {
        let file = scanner::to_wide_nul(exe.as_os_str());
        let result = unsafe {
            ShellExecuteW(
                HWND::default(),
                w!("runas"),
                PCWSTR(file.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecuteW reports success as any value above 32.
        result.0 as isize > 32
    })
    .await
    .map_err(|e| ScanError::Internal(format!("Join error: {e}")))?;

    if !started {
        return Err(ScanError::PrivilegeRequired);
    }
    app.exit(0);
    Ok(())
}

#[tauri::command]
async fn cancel_scan(state: State<'_, Arc<AppState>>) -> Result<(), ScanError> {
    state.cancel_active_scan();
    Ok(())
}

#[tauri::command]
async fn start_scan(
    state: State<'_, Arc<AppState>>,
    path: String,
    mode: Option<ScanModePreference>,
    on_event: Channel<ScanProgressEvent>,
) -> Result<u64, ScanError> {
    let app_state = Arc::clone(&state);
    let (generation, cancel) = app_state.begin_scan();
    let mode_pref = mode.unwrap_or(ScanModePreference::Auto);

    let _ = on_event.send(ScanProgressEvent::Started {
        generation,
        root_path: path.clone(),
    });

    let counters = Arc::new(ScanProgressCounters::default());
    let (done_tx, done_rx) = mpsc::channel::<()>();

    // Single ~30 Hz ticker thread sending throttled atomic progress updates
    let ticker_counters = Arc::clone(&counters);
    let ticker_channel = on_event.clone();
    let ticker_cancel = Arc::clone(&cancel);
    let scan_started = Instant::now();

    let ticker_handle = std::thread::Builder::new()
        .name(format!("rts-ticker-{generation}"))
        .spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                done_rx.recv_timeout(Duration::from_millis(33))
            {
                if ticker_cancel.load(Ordering::Relaxed) {
                    break;
                }
                let _ = ticker_channel.send(ScanProgressEvent::Progress {
                    generation,
                    files_scanned: ticker_counters.files_scanned.load(Ordering::Relaxed),
                    dirs_scanned: ticker_counters.dirs_scanned.load(Ordering::Relaxed),
                    logical_bytes: ticker_counters.logical_bytes.load(Ordering::Relaxed),
                    allocated_bytes: ticker_counters.allocated_bytes.load(Ordering::Relaxed),
                    error_count: ticker_counters.error_count.load(Ordering::Relaxed),
                    elapsed_ms: u64::try_from(scan_started.elapsed().as_millis())
                        .unwrap_or(u64::MAX),
                });
            }
        })
        .map_err(|e| ScanError::Internal(format!("Failed to spawn progress ticker: {e}")))?;

    // Worker orchestration thread with catch_unwind guaranteeing a terminal event
    std::thread::Builder::new()
        .name(format!("rts-scan-{generation}"))
        .spawn(move || {
            // Started first, so changes made during the scan are not missed.
            let tracker = scanner::normalize_scan_root(OsStr::new(&path))
                .and_then(|root| ChangeTracker::start(&root))
                .ok();
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                execute_hybrid_scan(OsStr::new(&path), mode_pref, &cancel, &counters)
            }));

            // Signal and join ticker BEFORE sending terminal event so no late Progress arrives after Done
            let _ = done_tx.send(());
            let _ = ticker_handle.join();

            match outcome {
                Ok(Ok(arena)) => match app_state.try_publish(generation, &cancel, arena) {
                    Ok(snap) => {
                        if let Some(tracker) = tracker {
                            snap.attach_tracker(tracker);
                        }
                        let summary = SnapshotSummary::from_snapshot(&snap);
                        let _ = on_event.send(ScanProgressEvent::Done { summary });
                    }
                    Err(ScanError::Cancelled) => {
                        let _ = on_event.send(ScanProgressEvent::Cancelled { generation });
                    }
                    Err(error) => {
                        let _ = on_event.send(ScanProgressEvent::Failed { generation, error });
                    }
                },
                Ok(Err(ScanError::Cancelled)) => {
                    let _ = on_event.send(ScanProgressEvent::Cancelled { generation });
                }
                Ok(Err(error)) => {
                    let _ = on_event.send(ScanProgressEvent::Failed { generation, error });
                }
                Err(_) => {
                    let _ = on_event.send(ScanProgressEvent::Failed {
                        generation,
                        error: ScanError::Internal("Scanner worker thread panicked".into()),
                    });
                }
            }
        })
        .map_err(|e| ScanError::Internal(format!("Failed to spawn scanner thread: {e}")))?;

    Ok(generation)
}

/// Runs a read-only query against a published snapshot off the async runtime.
async fn query<T: Send + 'static>(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
    f: impl FnOnce(&FlatTreeArena) -> Result<T, ScanError> + Send + 'static,
) -> Result<T, ScanError> {
    let snap = state.require_snapshot(snapshot_id)?;
    tauri::async_runtime::spawn_blocking(move || f(&snap.arena()))
        .await
        .map_err(|e| ScanError::Internal(format!("Join error: {e}")))?
}

/// Like query, for work that changes the snapshot or must not hold its read lock.
async fn with_snapshot<T: Send + 'static>(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
    f: impl FnOnce(&ScanSnapshot) -> Result<T, ScanError> + Send + 'static,
) -> Result<T, ScanError> {
    let snap = state.require_snapshot(snapshot_id)?;
    tauri::async_runtime::spawn_blocking(move || f(&snap))
        .await
        .map_err(|e| ScanError::Internal(format!("Join error: {e}")))?
}

const MAX_UNREADABLE_ROWS: usize = 2_000;

#[tauri::command]
async fn get_unreadable(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
) -> Result<UnreadableFolders, ScanError> {
    query(state, snapshot_id, |arena| {
        Ok(rows::unreadable(arena, MAX_UNREADABLE_ROWS))
    })
    .await
}

#[tauri::command]
async fn show_in_explorer(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
    node_id: u32,
) -> Result<(), ScanError> {
    with_snapshot(state, snapshot_id, move |snap| {
        let path = shell::item_path(&snap.arena(), node_id)?;
        shell::show_in_explorer(&path)
    })
    .await
}

/// Opens a terminal in the folder, or in the folder that contains the file.
#[tauri::command]
async fn open_terminal(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
    node_id: u32,
) -> Result<(), ScanError> {
    with_snapshot(state, snapshot_id, move |snap| {
        let folder = {
            let arena = snap.arena();
            let node = arena.node(node_id).ok_or(ScanError::InvalidNodeId(node_id))?;
            shell::item_path(&arena, if node.is_dir() { node_id } else { node.parent })?
        };
        shell::open_terminal(&folder, is_process_elevated())
    })
    .await
}

#[tauri::command]
async fn show_properties(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
    node_id: u32,
) -> Result<(), ScanError> {
    with_snapshot(state, snapshot_id, move |snap| {
        let path = shell::item_path(&snap.arena(), node_id)?;
        let (tx, rx) = mpsc::channel();
        app.run_on_main_thread(move || {
            let _ = tx.send(shell::show_properties(&path));
        })
        .map_err(|e| ScanError::Internal(e.to_string()))?;
        rx.recv().map_err(|e| ScanError::Internal(e.to_string()))?
    })
    .await
}

#[tauri::command]
async fn check_delete(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
    node_ids: Vec<u32>,
) -> Result<Vec<DeleteCheck>, ScanError> {
    query(state, snapshot_id, move |arena| shell::check_delete(arena, &node_ids)).await
}

#[derive(Clone, Debug, Serialize)]
pub struct DeleteResult {
    pub deleted: usize,
    /// How many of the deleted items are not in the Recycle Bin but gone for good.
    pub erased: usize,
    /// Items that are still there, because they are protected, in use or the user cancelled.
    pub kept: usize,
    pub message: Option<String>,
    pub summary: SnapshotSummary,
}

/// Moves items to the Recycle Bin. All checks run again here, whatever the UI showed; protected
/// items are left alone and the rest is moved.
#[tauri::command]
async fn recycle_nodes(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
    node_ids: Vec<u32>,
) -> Result<DeleteResult, ScanError> {
    let owner = app
        .get_webview_window("main")
        .and_then(|w| w.hwnd().ok())
        .map_or(0, |h| h.0 as isize);
    with_snapshot(state, snapshot_id, move |snap| {
        let (blocked, items) = {
            let arena = snap.arena();
            let checks = shell::check_delete(&arena, &node_ids)?;
            let blocked: Vec<String> = checks.iter().filter_map(|c| c.blocked.clone()).collect();
            let items = checks
                .iter()
                .filter(|c| c.blocked.is_none())
                .map(|c| Ok((c.node_id, shell::item_path(&arena, c.node_id)?)))
                .collect::<Result<Vec<_>, ScanError>>()?;
            (blocked, items)
        };
        if items.is_empty() {
            let reason = blocked.into_iter().next();
            return Err(ScanError::BlockedSystemPath(
                reason.unwrap_or_else(|| "It is no longer part of the scan.".into()),
            ));
        }
        let paths: Vec<PathBuf> = items.iter().map(|(_, path)| path.clone()).collect();
        let outcome = shell::recycle(&paths, HWND(owner as *mut _))?;
        let states: Vec<(u32, bool)> = items
            .iter()
            .map(|(id, path)| (*id, shell::exists(path.as_os_str())))
            .collect();
        changes::sync_after_delete(snap, &states)?;
        let still_there = states.iter().filter(|(_, exists)| *exists).count();
        Ok(DeleteResult {
            deleted: states.len() - still_there,
            kept: still_there + blocked.len(),
            erased: outcome.erased,
            message: (still_there > 0).then(|| {
                outcome
                    .error
                    .unwrap_or_else(|| "Windows kept some items, or parts of them.".into())
            }),
            summary: SnapshotSummary::from_snapshot(snap),
        })
    })
    .await
}

#[tauri::command]
async fn get_change_status(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
) -> Result<ChangeStatus, ScanError> {
    let snap = state.require_snapshot(snapshot_id)?;
    Ok(snap.tracker().map_or(
        ChangeStatus {
            tracking: false,
            pending: 0,
            overflowed: false,
        },
        ChangeTracker::status,
    ))
}

/// Re-reads the folders that changed. Returns None when nothing was different.
#[tauri::command]
async fn apply_changes(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
) -> Result<Option<SnapshotSummary>, ScanError> {
    with_snapshot(state, snapshot_id, |snap| {
        let Some(tracker) = snap.tracker() else {
            return Ok(None);
        };
        if snap.arena().removed_count > changes::MAX_REMOVED_NODES {
            tracker.give_up();
            return Ok(None);
        }
        let changed = changes::apply_folders(snap, &tracker.take())?;
        Ok((changed > 0).then(|| SnapshotSummary::from_snapshot(snap)))
    })
    .await
}

#[tauri::command]
async fn save_scan(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
) -> Result<SavedScan, ScanError> {
    query(state, snapshot_id, |arena| {
        history::save(arena, &history::storage_dir())
    })
    .await
}

#[tauri::command]
async fn list_saved_scans(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
) -> Result<Vec<SavedScan>, ScanError> {
    query(state, snapshot_id, |arena| {
        Ok(history::list(&history::storage_dir(), &arena.root_display))
    })
    .await
}

#[tauri::command]
async fn delete_saved_scan(saved_at: u64) -> Result<(), ScanError> {
    history::remove(&history::storage_dir(), saved_at)
}

#[tauri::command]
async fn compare_saved_scan(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
    saved_at: u64,
) -> Result<Comparison, ScanError> {
    query(state, snapshot_id, move |arena| {
        history::compare(arena, &history::storage_dir(), saved_at)
    })
    .await
}

#[tauri::command]
async fn get_children(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
    parent_id: u32,
    sort_by: SortColumn,
    descending: bool,
    offset: usize,
    limit: usize,
) -> Result<ChildrenPage, ScanError> {
    query(state, snapshot_id, move |arena| {
        rows::children_page(arena, parent_id, sort_by, descending, offset, limit)
    })
    .await
}

#[tauri::command]
async fn locate_node(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
    node_id: u32,
    sort_by: SortColumn,
    descending: bool,
) -> Result<Vec<PathStep>, ScanError> {
    query(state, snapshot_id, move |arena| {
        rows::locate(arena, node_id, sort_by, descending)
    })
    .await
}

#[tauri::command]
async fn search_names(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
    text: String,
    limit: usize,
) -> Result<SearchResult, ScanError> {
    query(state, snapshot_id, move |arena| {
        Ok(search::search_names(arena, &text, limit))
    })
    .await
}

/// Raw RGBA pixels of the shell icon for an extension; empty when Windows has none.
#[tauri::command]
async fn get_file_icon(extension: String, is_dir: bool) -> Result<tauri::ipc::Response, ScanError> {
    tauri::async_runtime::spawn_blocking(move || icons::icon_rgba(&extension, is_dir))
        .await
        .map(|pixels| tauri::ipc::Response::new(pixels.unwrap_or_default()))
        .map_err(|e| ScanError::Internal(format!("Join error: {e}")))
}

#[tauri::command]
async fn get_node_info(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
    node_id: u32,
) -> Result<NodeInfo, ScanError> {
    query(state, snapshot_id, move |arena| rows::node_info(arena, node_id)).await
}

/// Binary treemap boxes for one folder; see features::treemap::encode for the format.
#[tauri::command]
async fn get_treemap(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
    node_id: u32,
    width: f32,
    height: f32,
) -> Result<tauri::ipc::Response, ScanError> {
    query(state, snapshot_id, move |arena| {
        let rects = treemap::layout(arena, node_id, width, height)?;
        Ok(tauri::ipc::Response::new(treemap::encode(arena, &rects)))
    })
    .await
}

#[tauri::command]
async fn get_insights(
    state: State<'_, Arc<AppState>>,
    snapshot_id: u64,
) -> Result<InsightsDto, ScanError> {
    query(state, snapshot_id, |arena| {
        Ok(InsightsDto {
            top_files: arena
                .top_files
                .iter()
                .filter_map(|f| rows::located_row(arena, f.node_id))
                .collect(),
            extensions: arena
                .ext_stats
                .iter()
                .take(MAX_EXTENSION_ROWS)
                .cloned()
                .collect(),
            extension_total: arena.ext_stats.len(),
            dev_caches: arena
                .dev_caches
                .iter()
                .filter_map(|c| {
                    Some(DevCacheDto {
                        row: rows::located_row(arena, c.node_id)?,
                        kind: c.kind.clone(),
                    })
                })
                .collect(),
        })
    })
    .await
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    suppress_critical_error_dialogs();

    tauri::Builder::default()
        .manage(Arc::new(AppState::new()))
        .setup(|app| {
            let elevated = is_process_elevated();
            let webview_dir = resolve_webview2_data_dir(elevated);
            let _ = std::fs::create_dir_all(&webview_dir);

            let title = if elevated {
                "SectorRecon [Administrator]"
            } else {
                "SectorRecon"
            };

            let _main_window = tauri::WebviewWindowBuilder::new(
                app,
                "main",
                tauri::WebviewUrl::App("index.html".into()),
            )
            .title(title)
            .inner_size(1380.0, 860.0)
            .min_inner_size(960.0, 600.0)
            .data_directory(webview_dir)
            .build()?;

            if app.get_webview_window("main").is_none() {
                return Err("Failed to initialize main WebView2 window".into());
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_system_overview,
            relaunch_as_admin,
            start_scan,
            cancel_scan,
            get_children,
            locate_node,
            search_names,
            get_file_icon,
            get_node_info,
            get_treemap,
            get_insights,
            get_unreadable,
            show_in_explorer,
            open_terminal,
            show_properties,
            check_delete,
            recycle_nodes,
            get_change_status,
            apply_changes,
            save_scan,
            list_saved_scans,
            delete_saved_scan,
            compare_saved_scan,
        ])
        .run(tauri::generate_context!())
        .expect("error while running SectorRecon Tauri application");
}
