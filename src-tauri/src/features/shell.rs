//! Windows shell actions on one item. Deleting always goes to the Recycle Bin.

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use serde::Serialize;
use windows::core::{implement, w, Interface, BSTR, HRESULT, PCWSTR, VARIANT};
use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Storage::FileSystem::{
    GetFinalPathNameByHandleW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_NAME_NORMALIZED,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IDispatch, IServiceProvider, CLSCTX_ALL,
    CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    FileOperation, IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Impl,
    ILCreateFromPathW, ILFree, IShellBrowser, IShellDispatch2,
    IShellFolderViewDual, IShellItem, IShellWindows, SHCreateItemFromParsingName,
    SHOpenFolderAndSelectItems, SID_STopLevelBrowser, ShellExecuteExW, ShellWindows,
    CSIDL_DESKTOP, FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_WANTNUKEWARNING,
    SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW, SVGIO_BACKGROUND, SWC_DESKTOP, SWFO_NEEDDISPATCH,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use super::guard::{blocked_reason, is_in_onedrive, protected_folders, Protected};
use crate::arena::{FlatTreeArena, NODE_FLAG_NAME_LOSSY, NO_NODE};
use crate::error::ScanError;
use crate::scanner::to_wide_nul;

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const TAG_NAME_SURROGATE_BIT: u32 = 0x2000_0000;
const CREATE_NEW_CONSOLE: u32 = 0x10;
pub const MAX_DELETE_ITEMS: usize = 1_000;

fn shell_error(e: windows::core::Error) -> ScanError {
    ScanError::Io(e.message())
}

/// Runs `f` on this thread with COM set up for shell calls.
fn with_com<T>(f: impl FnOnce() -> Result<T, ScanError>) -> Result<T, ScanError> {
    unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = f();
        if com.is_ok() {
            CoUninitialize();
        }
        result
    }
}

/// The item's path for shell calls, if the item is still part of the scan.
pub fn item_path(arena: &FlatTreeArena, id: u32) -> Result<PathBuf, ScanError> {
    if arena.is_removed(id) {
        return Err(ScanError::InvalidNodeId(id));
    }
    arena
        .full_path(id)
        .map(PathBuf::from)
        .ok_or(ScanError::InvalidNodeId(id))
}

pub fn show_in_explorer(path: &Path) -> Result<(), ScanError> {
    let wide = to_wide_nul(path.as_os_str());
    with_com(|| unsafe {
        let item = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
        if item.is_null() {
            return Err(ScanError::Io("Explorer cannot find this item".into()));
        }
        let result = SHOpenFolderAndSelectItems(item, None, 0).map_err(shell_error);
        ILFree(Some(item));
        result
    })
}

/// Asks the desktop's Explorer to start a program. Explorer runs with the user's normal rights, so
/// the program does too, even when this app runs as administrator.
pub fn run_with_normal_rights(program: &str, args: &str, folder: &Path) -> Result<(), ScanError> {
    let folder = folder
        .to_str()
        .ok_or_else(|| ScanError::Io("This folder name cannot be passed on".into()))?;
    with_com(|| unsafe {
        let run = || -> windows::core::Result<()> {
            let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
            let mut hwnd = 0;
            let desktop = windows.FindWindowSW(
                &VARIANT::from(CSIDL_DESKTOP as i32),
                &VARIANT::default(),
                SWC_DESKTOP,
                &mut hwnd,
                SWFO_NEEDDISPATCH,
            )?;
            let provider: IServiceProvider = desktop.cast()?;
            let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser)?;
            let background: IDispatch =
                browser.QueryActiveShellView()?.GetItemObject(SVGIO_BACKGROUND)?;
            let view: IShellFolderViewDual = background.cast()?;
            let shell: IShellDispatch2 = view.Application()?.cast()?;
            shell.ShellExecute(
                &BSTR::from(program),
                &VARIANT::from(args),
                &VARIANT::from(folder),
                &VARIANT::from("open"),
                &VARIANT::from(SW_SHOWNORMAL.0),
            )
        };
        run().map_err(shell_error)
    })
}

fn has_windows_terminal() -> bool {
    std::env::var_os("LOCALAPPDATA").is_some_and(|base| {
        exists(Path::new(&base).join(r"Microsoft\WindowsApps\wt.exe").as_os_str())
    })
}

/// Opens a terminal in "folder", never as administrator. The folder is passed as the working
/// directory, not as text on a command line, so its name cannot be read as commands.
pub fn open_terminal(folder: &Path, elevated: bool) -> Result<(), ScanError> {
    let (program, args) = if has_windows_terminal() {
        ("wt.exe", "-d .")
    } else {
        ("powershell.exe", "")
    };
    if elevated {
        return run_with_normal_rights(program, args, folder);
    }
    Command::new(program)
        .args(args.split_whitespace())
        .current_dir(folder)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()?;
    Ok(())
}

/// Must run on the main thread: the properties window needs its message loop.
pub fn show_properties(path: &Path) -> Result<(), ScanError> {
    let wide = to_wide_nul(path.as_os_str());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST,
        lpVerb: w!("properties"),
        lpFile: PCWSTR(wide.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(shell_error)
}

#[derive(Clone, Debug, Serialize)]
pub struct DeleteCheck {
    pub node_id: u32,
    pub path: String,
    pub is_dir: bool,
    pub allocated_bytes: u64,
    pub file_count: u32,
    /// Set when the item must not be deleted.
    pub blocked: Option<String>,
    pub in_onedrive: bool,
}

/// Where the item really is, after resolving mapped drives and links in the folders above it.
fn resolved_path(path: &Path) -> Result<PathBuf, ScanError> {
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let mut buf = vec![0u16; 1024];
    let len = unsafe {
        GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), &mut buf, FILE_NAME_NORMALIZED)
    } as usize;
    if len == 0 || len >= buf.len() {
        return Err(ScanError::Io("Cannot resolve this path".into()));
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..len])))
}

/// Checks the item on disk as well as its path, because the scan may be out of date.
pub fn path_blocked(path: &Path, is_dir: bool) -> Option<String> {
    path_blocked_by(path, is_dir, &protected_folders())
}

fn path_blocked_by(path: &Path, is_dir: bool, protected: &[Protected]) -> Option<String> {
    if let Some(reason) = blocked_reason(path, protected) {
        return Some(reason.into());
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Some("It no longer exists or cannot be opened.".into());
    };
    let attrs = meta.file_attributes();
    if (attrs & FILE_ATTRIBUTE_DIRECTORY != 0) != is_dir {
        return Some("It has changed since the scan. Scan again first.".into());
    }
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 && is_link(path) {
        return Some("It is a link to another place. Delete it in Explorer if you are sure.".into());
    }
    match resolved_path(path) {
        Ok(real) => {
            // The resolved form of a long but valid path only gains the \\?\ prefix.
            let real = real.to_string_lossy().into_owned();
            let real = match real.strip_prefix(r"\\?\UNC\") {
                Some(share) => format!(r"\\{share}"),
                None => real.strip_prefix(r"\\?\").unwrap_or(&real).to_string(),
            };
            blocked_reason(Path::new(&real), protected).map(Into::into)
        }
        Err(_) => Some("Its real location cannot be checked.".into()),
    }
}

/// Symlink, junction or mount point. OneDrive folders are reparse points too, but not links.
fn is_link(path: &Path) -> bool {
    use windows::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};
    let wide = to_wide_nul(path.as_os_str());
    let mut data = WIN32_FIND_DATAW::default();
    unsafe {
        match FindFirstFileW(PCWSTR(wide.as_ptr()), &mut data) {
            Ok(handle) => {
                let _ = FindClose(handle);
                data.dwReserved0 & TAG_NAME_SURROGATE_BIT != 0
            }
            Err(_) => true,
        }
    }
}

/// The given items without duplicates, removed ones, and those inside another given item.
fn outermost(arena: &FlatTreeArena, ids: &[u32]) -> Vec<u32> {
    let given: HashSet<u32> = ids.iter().copied().collect();
    let mut kept: Vec<u32> = given
        .iter()
        .copied()
        .filter(|&id| {
            if arena.is_removed(id) {
                return false;
            }
            let mut parent = arena.nodes[id as usize].parent;
            while parent != NO_NODE && !given.contains(&parent) {
                parent = arena.node(parent).map_or(NO_NODE, |n| n.parent);
            }
            parent == NO_NODE
        })
        .collect();
    kept.sort_unstable_by_key(|&id| (Reverse(arena.nodes[id as usize].allocated), id));
    kept
}

/// What deleting these items would do, largest first.
pub fn check_delete(arena: &FlatTreeArena, ids: &[u32]) -> Result<Vec<DeleteCheck>, ScanError> {
    if ids.len() > MAX_DELETE_ITEMS {
        return Err(ScanError::CapacityExceeded(format!(
            "Select at most {MAX_DELETE_ITEMS} items at a time"
        )));
    }
    let protected = protected_folders();
    outermost(arena, ids)
        .into_iter()
        .map(|id| {
            let path = item_path(arena, id)?;
            let node = arena.node(id).ok_or(ScanError::InvalidNodeId(id))?;
            let blocked = if id == 0 {
                Some("It is the folder you scanned.".into())
            } else if node.flags & NODE_FLAG_NAME_LOSSY != 0 {
                Some("Its name has characters Windows cannot display.".into())
            } else {
                path_blocked_by(&path, node.is_dir(), &protected)
            };
            Ok(DeleteCheck {
                node_id: id,
                path: path.to_string_lossy().into_owned(),
                is_dir: node.is_dir(),
                allocated_bytes: node.allocated,
                file_count: node.file_count,
                blocked,
                in_onedrive: is_in_onedrive(&path),
            })
        })
        .collect()
}

/// Remembers whether the last item that Windows deleted went to the Recycle Bin.
#[implement(IFileOperationProgressSink)]
struct DeleteWatch(Rc<Cell<Option<bool>>>);

#[allow(non_snake_case)]
impl IFileOperationProgressSink_Impl for DeleteWatch_Impl {
    fn PostDeleteItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: HRESULT,
        new_place: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        self.0.set(Some(new_place.is_some()));
        Ok(())
    }
    fn StartOperations(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, _: HRESULT) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreRenameItem(&self, _: u32, _: Option<&IShellItem>, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostRenameItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreMoveItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: Option<&IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostMoveItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: Option<&IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreCopyItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: Option<&IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostCopyItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: Option<&IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreDeleteItem(&self, _: u32, _: Option<&IShellItem>) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreNewItem(&self, _: u32, _: Option<&IShellItem>, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostNewItem(
        &self,
        _: u32,
        _: Option<&IShellItem>,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        _: HRESULT,
        _: Option<&IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct Recycled {
    /// Items that Windows erased for good, after the user agreed to that.
    pub erased: usize,
    pub error: Option<String>,
}

/// Moves items to the Recycle Bin. Windows itself asks first if something cannot be recycled and
/// would be erased instead. It asks that for a whole operation at once, so each item gets its own:
/// one item that is too big must not take the others with it. When the user says no or cancels,
/// the remaining items are left alone. The caller must have checked them with "check_delete".
/// Items that have vanished meanwhile are skipped.
pub fn recycle(paths: &[PathBuf], owner: HWND) -> Result<Recycled, ScanError> {
    with_com(|| {
        let mut outcome = Recycled::default();
        for path in paths {
            let attempt = unsafe { recycle_one(path, owner) };
            let gone = !exists(path.as_os_str());
            match attempt {
                Ok(attempt) => {
                    if gone && attempt.in_recycle_bin == Some(false) {
                        outcome.erased += 1;
                    }
                    if attempt.cancelled && !gone {
                        outcome.error = Some("Cancelled.".into());
                        break;
                    }
                    if let Some(error) = attempt.error {
                        outcome.error = Some(error);
                    }
                }
                Err(e) => outcome.error = Some(e.message()),
            }
        }
        Ok(outcome)
    })
}

#[derive(Default)]
struct Attempt {
    /// None when Windows did not get as far as deleting it.
    in_recycle_bin: Option<bool>,
    cancelled: bool,
    error: Option<String>,
}

unsafe fn recycle_one(path: &Path, owner: HWND) -> windows::core::Result<Attempt> {
    let wide = to_wide_nul(path.as_os_str());
    let item: windows::core::Result<IShellItem> =
        SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None);
    let Ok(item) = item else {
        return Ok(Attempt::default());
    };
    let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
    operation.SetOperationFlags(
        FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING,
    )?;
    if !owner.is_invalid() {
        operation.SetOwnerWindow(owner)?;
    }
    let last = Rc::new(Cell::new(None));
    let watch: IFileOperationProgressSink = DeleteWatch(Rc::clone(&last)).into();
    operation.DeleteItem(&item, &watch)?;
    let result = operation.PerformOperations();
    Ok(Attempt {
        in_recycle_bin: last.get(),
        cancelled: operation.GetAnyOperationsAborted().is_ok_and(|a| a.as_bool()),
        error: result.err().map(|e| e.message()),
    })
}

/// An item that cannot be read still counts as existing.
pub fn exists(path: &OsStr) -> bool {
    !matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == ErrorKind::NotFound)
}
