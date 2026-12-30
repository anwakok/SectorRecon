use std::cell::RefCell;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;
use rustc_hash::FxHashSet;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    GetLastError, SetLastError, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE, NO_ERROR,
};
use windows::Win32::Storage::FileSystem::{
    FileIdBothDirectoryInfo, FileIdExtdDirectoryInfo, FindClose, FindExInfoBasic,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetCompressedFileSizeW,
    GetFileInformationByHandle, GetFileInformationByHandleEx, BY_HANDLE_FILE_INFORMATION,
    FILE_ATTRIBUTE_COMPRESSED, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SPARSE_FILE,
    FILE_ATTRIBUTE_SYSTEM, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_ID_BOTH_DIR_INFO, FILE_ID_EXTD_DIR_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
};

use crate::arena::{
    FlatTreeArena, PreparedChildBatch, ScannerEngineKind, NODE_FLAG_ACCESS_DENIED,
    NODE_FLAG_CLOUD_UNHYDRATED, NODE_FLAG_COMPRESSED, NODE_FLAG_HARDLINK_DUP, NODE_FLAG_HIDDEN,
    NODE_FLAG_IS_DIR, NODE_FLAG_REPARSE, NODE_FLAG_SPARSE, NODE_FLAG_SYSTEM, NO_NODE,
};
use crate::error::ScanError;
use super::{NormalizedScanRoot, ScanProgressCounters, VolumeProfile};

const FILE_ATTRIBUTE_RECALL_ON_OPEN_BIT: u32 = 0x0004_0000;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS_BIT: u32 = 0x0040_0000;
const IO_REPARSE_TAG_NAME_SURROGATE_BIT: u32 = 0x2000_0000;
const EPOCH_DIFF_100NS: i64 = 116_444_736_000_000_000;

/// 64 KB buffer backed by `u64` (8192 * 8 bytes) guaranteeing 8-byte alignment, reused per worker thread (#17).
const ENUM_BUF_U64_LEN: usize = 8192;

thread_local! {
    static WORKER_ENUM_BUF: RefCell<Vec<u64>> = RefCell::new(vec![0u64; ENUM_BUF_U64_LEN]);
}

struct ShardedFileIdSet {
    shards: Vec<Mutex<FxHashSet<u128>>>,
}

impl ShardedFileIdSet {
    fn new(num_shards: usize) -> Self {
        let count = num_shards.next_power_of_two().max(16);
        let mut shards = Vec::with_capacity(count);
        for _ in 0..count {
            shards.push(Mutex::new(FxHashSet::default()));
        }
        Self { shards }
    }

    #[inline]
    fn insert(&self, file_id: u128) -> bool {
        let lo = file_id as u64;
        let hi = (file_id >> 64) as u64;
        let hash = (lo ^ hi.rotate_left(29)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let idx = (hash as usize) & (self.shards.len() - 1);
        self.shards[idx].lock().insert(file_id)
    }
}

/// Zero-heap-allocation `Copy` directory entry referencing a shared `dir_wide_names: Vec<u16>` (#8).
#[derive(Clone, Copy)]
struct RawDirEntry {
    name_start: u32,
    name_len: u16,
    logical: u64,
    enumerated_alloc: Option<u64>,
    mtime_ms: u64,
    attrs: u32,
    reparse_tag: u32,
    file_id: u128,
}

enum HandleEnumOutcome {
    Supported { partial_error: bool },
    Unsupported,
}

#[inline]
pub fn filetime_100ns_to_unix_ms(ft_100ns: i64) -> u64 {
    if ft_100ns > EPOCH_DIFF_100NS {
        ((ft_100ns - EPOCH_DIFF_100NS) / 10_000) as u64
    } else {
        0
    }
}

#[inline]
fn is_dot_or_dotdot(name: &[u16]) -> bool {
    name == [b'.' as u16] || name == [b'.' as u16, b'.' as u16]
}

#[inline]
fn should_traverse_directory(attrs: u32, reparse_tag: u32) -> (bool, u16) {
    let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
    let is_recall_on_open = (attrs & FILE_ATTRIBUTE_RECALL_ON_OPEN_BIT) != 0;

    let mut extra_flags = 0u16;
    if is_reparse {
        extra_flags |= NODE_FLAG_REPARSE;
    }
    if is_recall_on_open {
        extra_flags |= NODE_FLAG_CLOUD_UNHYDRATED;
    }

    if is_recall_on_open {
        return (false, extra_flags);
    }
    if is_reparse && (reparse_tag & IO_REPARSE_TAG_NAME_SURROGATE_BIT) != 0 {
        return (false, extra_flags);
    }
    (true, extra_flags)
}

fn append_child_to_extended_path(parent_ext: &[u16], child_name: &[u16], out: &mut Vec<u16>) {
    out.clear();
    out.reserve(parent_ext.len() + child_name.len() + 2);
    out.extend_from_slice(parent_ext);
    if out.last().copied() != Some(b'\\' as u16) {
        out.push(b'\\' as u16);
    }
    out.extend_from_slice(child_name);
}

fn query_compressed_size_safe(extended_path_no_nul: &[u16], scratch: &mut Vec<u16>) -> Option<u64> {
    scratch.clear();
    scratch.reserve(extended_path_no_nul.len() + 1);
    scratch.extend_from_slice(extended_path_no_nul);
    scratch.push(0);

    unsafe {
        SetLastError(NO_ERROR);
        let mut hi = 0u32;
        let lo = GetCompressedFileSizeW(PCWSTR(scratch.as_ptr()), Some(&mut hi));
        if lo == u32::MAX && GetLastError() != NO_ERROR {
            None
        } else {
            Some((u64::from(hi) << 32) | u64::from(lo))
        }
    }
}

fn enumerate_by_handle(
    handle: HANDLE,
    aligned_buf: &mut [u64],
    cancel: &AtomicBool,
    wide_pool: &mut Vec<u16>,
    out: &mut Vec<RawDirEntry>,
) -> Result<HandleEnumOutcome, ScanError> {
    let byte_len = aligned_buf.len() * core::mem::size_of::<u64>();
    let byte_ptr = aligned_buf.as_mut_ptr().cast::<u8>();

    let first_extd = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdExtdDirectoryInfo,
            byte_ptr.cast(),
            byte_len as u32,
        )
    };

    if first_extd.is_ok() {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(ScanError::Cancelled);
            }
            let buf_bytes =
                unsafe { core::slice::from_raw_parts(byte_ptr.cast_const(), byte_len) };
            parse_extd_dir_buffer(buf_bytes, wide_pool, out)?;

            let next = unsafe {
                GetFileInformationByHandleEx(
                    handle,
                    FileIdExtdDirectoryInfo,
                    byte_ptr.cast(),
                    byte_len as u32,
                )
            };
            if next.is_err() {
                let err = unsafe { GetLastError() };
                return Ok(HandleEnumOutcome::Supported {
                    partial_error: err != ERROR_NO_MORE_FILES,
                });
            }
        }
    }

    if unsafe { GetLastError() } == ERROR_NO_MORE_FILES {
        return Ok(HandleEnumOutcome::Supported {
            partial_error: false,
        });
    }

    let first_both = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdBothDirectoryInfo,
            byte_ptr.cast(),
            byte_len as u32,
        )
    };

    if first_both.is_ok() {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(ScanError::Cancelled);
            }
            let buf_bytes =
                unsafe { core::slice::from_raw_parts(byte_ptr.cast_const(), byte_len) };
            parse_both_dir_buffer(buf_bytes, wide_pool, out)?;

            let next = unsafe {
                GetFileInformationByHandleEx(
                    handle,
                    FileIdBothDirectoryInfo,
                    byte_ptr.cast(),
                    byte_len as u32,
                )
            };
            if next.is_err() {
                let err = unsafe { GetLastError() };
                return Ok(HandleEnumOutcome::Supported {
                    partial_error: err != ERROR_NO_MORE_FILES,
                });
            }
        }
    }

    if unsafe { GetLastError() } == ERROR_NO_MORE_FILES {
        return Ok(HandleEnumOutcome::Supported {
            partial_error: false,
        });
    }

    Ok(HandleEnumOutcome::Unsupported)
}

fn push_wide_slice(
    wide_pool: &mut Vec<u16>,
    bytes: &[u8],
) -> Result<Option<(u32, u16)>, ScanError> {
    let u16_count = bytes.len() / 2;
    if u16_count == 0 {
        return Ok(None);
    }
    if u16_count == 1 && bytes == [b'.', 0] {
        return Ok(None);
    }
    if u16_count == 2 && bytes == [b'.', 0, b'.', 0] {
        return Ok(None);
    }
    let start = u32::try_from(wide_pool.len())
        .map_err(|_| ScanError::CapacityExceeded("Directory wide name pool overflow".into()))?;
    let len = u16::try_from(u16_count)
        .map_err(|_| ScanError::CapacityExceeded("Filename UTF-16 length > 65535".into()))?;
    wide_pool.reserve(u16_count);
    for chunk in bytes.chunks_exact(2) {
        wide_pool.push(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    Ok(Some((start, len)))
}

fn parse_extd_dir_buffer(
    buf: &[u8],
    wide_pool: &mut Vec<u16>,
    out: &mut Vec<RawDirEntry>,
) -> Result<(), ScanError> {
    let struct_size = core::mem::size_of::<FILE_ID_EXTD_DIR_INFO>();
    let name_offset = core::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, FileName);
    let mut offset = 0usize;

    // Strict full-struct bounds check before read_unaligned (#2)
    while offset
        .checked_add(struct_size)
        .is_some_and(|end| end <= buf.len())
    {
        let hdr = unsafe {
            core::ptr::read_unaligned(buf.as_ptr().add(offset).cast::<FILE_ID_EXTD_DIR_INFO>())
        };
        let fn_bytes = hdr.FileNameLength as usize;
        let fn_end = match offset
            .checked_add(name_offset)
            .and_then(|s| s.checked_add(fn_bytes))
        {
            Some(e) if e <= buf.len() && fn_bytes % 2 == 0 => e,
            _ => break,
        };

        let fn_start = offset + name_offset;
        if let Some((name_start, name_len)) = push_wide_slice(wide_pool, &buf[fn_start..fn_end])? {
            let file_id = u128::from_le_bytes(hdr.FileId.Identifier);
            let logical = u64::try_from(hdr.EndOfFile.max(0)).unwrap_or(0);
            let alloc = u64::try_from(hdr.AllocationSize.max(0)).unwrap_or(0);
            let reparse_tag = if (hdr.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                hdr.ReparsePointTag
            } else {
                0
            };
            out.push(RawDirEntry {
                name_start,
                name_len,
                logical,
                enumerated_alloc: Some(alloc),
                mtime_ms: filetime_100ns_to_unix_ms(hdr.LastWriteTime),
                attrs: hdr.FileAttributes,
                reparse_tag,
                file_id,
            });
        }

        let next_rel = hdr.NextEntryOffset as usize;
        if next_rel == 0 {
            break;
        }
        match offset.checked_add(next_rel) {
            Some(next_off) if next_off > offset && next_off < buf.len() => offset = next_off,
            _ => break,
        }
    }
    Ok(())
}

fn parse_both_dir_buffer(
    buf: &[u8],
    wide_pool: &mut Vec<u16>,
    out: &mut Vec<RawDirEntry>,
) -> Result<(), ScanError> {
    let struct_size = core::mem::size_of::<FILE_ID_BOTH_DIR_INFO>();
    let name_offset = core::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
    let mut offset = 0usize;

    // Strict full-struct bounds check before read_unaligned (#2)
    while offset
        .checked_add(struct_size)
        .is_some_and(|end| end <= buf.len())
    {
        let hdr = unsafe {
            core::ptr::read_unaligned(buf.as_ptr().add(offset).cast::<FILE_ID_BOTH_DIR_INFO>())
        };
        let fn_bytes = hdr.FileNameLength as usize;
        let fn_end = match offset
            .checked_add(name_offset)
            .and_then(|s| s.checked_add(fn_bytes))
        {
            Some(e) if e <= buf.len() && fn_bytes % 2 == 0 => e,
            _ => break,
        };

        let fn_start = offset + name_offset;
        if let Some((name_start, name_len)) = push_wide_slice(wide_pool, &buf[fn_start..fn_end])? {
            let file_id = u128::from(hdr.FileId as u64);
            let logical = u64::try_from(hdr.EndOfFile.max(0)).unwrap_or(0);
            let alloc = u64::try_from(hdr.AllocationSize.max(0)).unwrap_or(0);
            let reparse_tag = if (hdr.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                hdr.EaSize
            } else {
                0
            };
            out.push(RawDirEntry {
                name_start,
                name_len,
                logical,
                enumerated_alloc: Some(alloc),
                mtime_ms: filetime_100ns_to_unix_ms(hdr.LastWriteTime),
                attrs: hdr.FileAttributes,
                reparse_tag,
                file_id,
            });
        }

        let next_rel = hdr.NextEntryOffset as usize;
        if next_rel == 0 {
            break;
        }
        match offset.checked_add(next_rel) {
            Some(next_off) if next_off > offset && next_off < buf.len() => offset = next_off,
            _ => break,
        }
    }
    Ok(())
}

/// Returns `Ok(partial_error)` (#3).
fn enumerate_by_find_first_fallback(
    dir_ext_wide: &[u16],
    cancel: &AtomicBool,
    wide_pool: &mut Vec<u16>,
    out: &mut Vec<RawDirEntry>,
) -> Result<bool, ScanError> {
    let mut pattern = Vec::with_capacity(dir_ext_wide.len() + 3);
    pattern.extend_from_slice(dir_ext_wide);
    if pattern.last().copied() != Some(b'\\' as u16) {
        pattern.push(b'\\' as u16);
    }
    pattern.push(b'*' as u16);
    pattern.push(0);

    let mut data = WIN32_FIND_DATAW::default();
    let find_handle = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    let find_handle = match find_handle {
        Ok(h) => h,
        Err(_) => {
            let err = unsafe { GetLastError() };
            let clean_empty = err == ERROR_FILE_NOT_FOUND || err == ERROR_NO_MORE_FILES;
            return Ok(!clean_empty);
        }
    };

    struct FindGuard(HANDLE);
    impl Drop for FindGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = FindClose(self.0);
            }
        }
    }
    let _guard = FindGuard(find_handle);

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(ScanError::Cancelled);
        }
        let name_len = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        let name_slice = &data.cFileName[..name_len];

        if !name_slice.is_empty() && !is_dot_or_dotdot(name_slice) {
            let start = u32::try_from(wide_pool.len()).map_err(|_| {
                ScanError::CapacityExceeded("Directory wide name pool overflow".into())
            })?;
            let len = u16::try_from(name_slice.len()).map_err(|_| {
                ScanError::CapacityExceeded("Filename UTF-16 length > 65535".into())
            })?;
            wide_pool.extend_from_slice(name_slice);

            let logical = (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow);
            let ft = (i64::from(data.ftLastWriteTime.dwHighDateTime as i32) << 32)
                | (i64::from(data.ftLastWriteTime.dwLowDateTime) & 0xFFFF_FFFF);
            let reparse_tag = if (data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                data.dwReserved0
            } else {
                0
            };
            out.push(RawDirEntry {
                name_start: start,
                name_len: len,
                logical,
                enumerated_alloc: None,
                mtime_ms: filetime_100ns_to_unix_ms(ft),
                attrs: data.dwFileAttributes,
                reparse_tag,
                file_id: 0,
            });
        }

        let has_more = unsafe { FindNextFileW(find_handle, &mut data).is_ok() };
        if !has_more {
            let err = unsafe { GetLastError() };
            return Ok(err != ERROR_NO_MORE_FILES);
        }
    }
}

struct SharedWalkerCtx<'a> {
    arena: Mutex<FlatTreeArena>,
    seen_file_ids: Option<ShardedFileIdSet>,
    profile: &'a VolumeProfile,
    cancel: &'a AtomicBool,
    progress: &'a ScanProgressCounters,
    fatal_error: Mutex<Option<ScanError>>,
    /// (file id, node) of every file, to settle which hard link is charged after the scan.
    file_ids: Mutex<Vec<(u128, u32)>>,
    /// False lists only the first folder.
    deep: bool,
}

impl<'a> SharedWalkerCtx<'a> {
    fn record_fatal(&self, err: ScanError) {
        let mut slot = self.fatal_error.lock();
        if slot.is_none() {
            *slot = Some(err);
        }
    }

    fn flag_dir_error(&self, dir_node_id: u32) {
        self.progress.error_count.fetch_add(1, Ordering::Relaxed);
        let mut arena = self.arena.lock();
        if let Some(node) = arena.node_mut(dir_node_id) {
            node.flags |= NODE_FLAG_ACCESS_DENIED;
        }
    }
}

fn process_directory<'scope, 'ctx: 'scope>(
    scope: &rayon::Scope<'scope>,
    ctx: &'ctx SharedWalkerCtx<'ctx>,
    dir_node_id: u32,
    dir_ext_wide: Vec<u16>,
    is_root: bool,
) {
    if ctx.cancel.load(Ordering::Relaxed) || ctx.fatal_error.lock().is_some() {
        return;
    }

    let dir_os = OsString::from_wide(&dir_ext_wide);
    // Subdirectories open with OPEN_REPARSE_POINT so swapped junctions cannot be followed (#16)
    let custom_flags = if is_root {
        FILE_FLAG_BACKUP_SEMANTICS.0
    } else {
        FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0
    };

    let open_res = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags(custom_flags)
        .open(Path::new(&dir_os));

    let dir_file = match open_res {
        Ok(f) => f,
        Err(e) => {
            if is_root {
                // Root failure must abort rather than publishing a misleading 0-byte snapshot (#3)
                ctx.record_fatal(ScanError::Io(format!("Cannot list scan root: {e}")));
            } else {
                ctx.flag_dir_error(dir_node_id);
            }
            return;
        }
    };

    let raw_handle = HANDLE(dir_file.as_raw_handle());

    // Post-open recall-on-open check on subdirectories (#16)
    if !is_root {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(raw_handle, &mut info).is_ok() }
            && (info.dwFileAttributes & FILE_ATTRIBUTE_RECALL_ON_OPEN_BIT) != 0
        {
            let mut arena = ctx.arena.lock();
            if let Some(node) = arena.node_mut(dir_node_id) {
                node.flags |= NODE_FLAG_CLOUD_UNHYDRATED;
            }
            return;
        }
    }

    let mut dir_wide_names: Vec<u16> = Vec::with_capacity(512);
    let mut raw_entries: Vec<RawDirEntry> = Vec::with_capacity(64);

    let enum_res = WORKER_ENUM_BUF.with(|cell| {
        let mut aligned_buf = cell.borrow_mut();
        enumerate_by_handle(
            raw_handle,
            &mut aligned_buf,
            ctx.cancel,
            &mut dir_wide_names,
            &mut raw_entries,
        )
    });
    drop(dir_file);

    let had_partial_error = match enum_res {
        Ok(HandleEnumOutcome::Supported { partial_error }) => partial_error,
        Ok(HandleEnumOutcome::Unsupported) => {
            match enumerate_by_find_first_fallback(
                &dir_ext_wide,
                ctx.cancel,
                &mut dir_wide_names,
                &mut raw_entries,
            ) {
                Ok(partial_err) => partial_err,
                Err(ScanError::Cancelled) => return,
                Err(e) => {
                    ctx.record_fatal(e);
                    return;
                }
            }
        }
        Err(ScanError::Cancelled) => return,
        Err(e) => {
            ctx.record_fatal(e);
            return;
        }
    };

    if had_partial_error {
        ctx.flag_dir_error(dir_node_id);
    }

    if raw_entries.is_empty() {
        ctx.progress.dirs_scanned.fetch_add(1, Ordering::Relaxed);
        return;
    }

    // Decode UTF-16 names and compute sizes completely outside the arena lock (#8)
    let mut prepared = PreparedChildBatch::with_capacity(raw_entries.len());
    let mut subdirs_to_traverse: Vec<(usize, Vec<u16>)> = Vec::new();
    let mut child_path_scratch = Vec::with_capacity(dir_ext_wide.len() + 128);
    let mut nul_path_scratch = Vec::with_capacity(dir_ext_wide.len() + 130);

    let mut batch_files = 0u64;
    let mut batch_logical = 0u64;
    let mut batch_alloc = 0u64;
    let mut batch_ids: Vec<(u128, u32)> = Vec::new();

    for (idx, entry) in raw_entries.into_iter().enumerate() {
        if (idx & 0xFF) == 0 && ctx.cancel.load(Ordering::Relaxed) {
            return;
        }

        let w_start = entry.name_start as usize;
        let w_end = w_start + usize::from(entry.name_len);
        let wide_name = &dir_wide_names[w_start..w_end];

        let is_dir = (entry.attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
        let is_reparse = (entry.attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
        let mut flags = 0u16;

        if (entry.attrs & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
            flags |= NODE_FLAG_HIDDEN;
        }
        if (entry.attrs & FILE_ATTRIBUTE_SYSTEM.0) != 0 {
            flags |= NODE_FLAG_SYSTEM;
        }
        if (entry.attrs & FILE_ATTRIBUTE_COMPRESSED.0) != 0 {
            flags |= NODE_FLAG_COMPRESSED;
        }
        if (entry.attrs & FILE_ATTRIBUTE_SPARSE_FILE.0) != 0 {
            flags |= NODE_FLAG_SPARSE;
        }

        if is_dir {
            flags |= NODE_FLAG_IS_DIR;
            let (traverse, extra) = should_traverse_directory(entry.attrs, entry.reparse_tag);
            flags |= extra;
            let spec_idx = prepared.items.len();
            if traverse {
                let mut sub_ext = Vec::new();
                append_child_to_extended_path(&dir_ext_wide, wide_name, &mut sub_ext);
                subdirs_to_traverse.push((spec_idx, sub_ext));
            }
            if let Err(e) = prepared.push_entry(wide_name, 0, 0, entry.mtime_ms, flags) {
                ctx.record_fatal(e);
                return;
            }
        } else {
            if is_reparse {
                flags |= NODE_FLAG_REPARSE;
            }
            let is_name_surrogate =
                is_reparse && (entry.reparse_tag & IO_REPARSE_TAG_NAME_SURROGATE_BIT) != 0;

            let is_dup_hardlink = if !is_name_surrogate && entry.file_id != 0 {
                if let Some(ref set) = ctx.seen_file_ids {
                    !set.insert(entry.file_id)
                } else {
                    false
                }
            } else {
                false
            };

            let logical = if is_name_surrogate { 0 } else { entry.logical };
            let is_ntfs_resident_sized =
                ctx.profile.is_ntfs && logical < ctx.profile.mft_record_size;

            let mut allocated = if is_dup_hardlink {
                flags |= NODE_FLAG_HARDLINK_DUP;
                0
            } else if is_name_surrogate || logical == 0 {
                0
            } else {
                // Also query GetCompressedFileSizeW when enumerated_alloc < logical on non-resident
                // files, because Wof.sys hides FILE_ATTRIBUTE_REPARSE_POINT and reports 0 (#5).
                let suspiciously_smaller_alloc = entry
                    .enumerated_alloc
                    .is_some_and(|a| a < logical && !is_ntfs_resident_sized);

                let needs_compressed_query = entry.enumerated_alloc.is_none()
                    || suspiciously_smaller_alloc
                    || (entry.attrs
                        & (FILE_ATTRIBUTE_COMPRESSED.0
                            | FILE_ATTRIBUTE_SPARSE_FILE.0
                            | FILE_ATTRIBUTE_OFFLINE.0
                            | FILE_ATTRIBUTE_RECALL_ON_OPEN_BIT
                            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS_BIT))
                        != 0
                    || is_reparse;

                if needs_compressed_query {
                    append_child_to_extended_path(
                        &dir_ext_wide,
                        wide_name,
                        &mut child_path_scratch,
                    );
                    match query_compressed_size_safe(&child_path_scratch, &mut nul_path_scratch) {
                        Some(actual) => actual,
                        None => entry.enumerated_alloc.unwrap_or_else(|| {
                            let cs = ctx.profile.cluster_size.max(1);
                            logical.div_ceil(cs).saturating_mul(cs)
                        }),
                    }
                } else {
                    entry.enumerated_alloc.unwrap_or(logical)
                }
            };

            // D2 Resident File Normalization on NTFS
            if is_ntfs_resident_sized && allocated < ctx.profile.cluster_size {
                allocated = 0;
            }

            batch_files += 1;
            if !is_name_surrogate && entry.file_id != 0 && ctx.seen_file_ids.is_some() {
                batch_ids.push((entry.file_id, prepared.items.len() as u32));
            }
            if !is_dup_hardlink {
                batch_logical = batch_logical.saturating_add(logical);
                batch_alloc = batch_alloc.saturating_add(allocated);
            }

            if let Err(e) =
                prepared.push_entry(wide_name, logical, allocated, entry.mtime_ms, flags)
            {
                ctx.record_fatal(e);
                return;
            }
        }
    }

    // Lock arena ONCE per directory to append pre-decoded contiguous children
    let base_id = {
        let mut arena = ctx.arena.lock();
        match arena.append_prepared_batch(dir_node_id, &prepared) {
            Ok(id) => id,
            Err(e) => {
                ctx.record_fatal(e);
                return;
            }
        }
    };

    ctx.progress.dirs_scanned.fetch_add(1, Ordering::Relaxed);
    if batch_files > 0 {
        ctx.progress
            .files_scanned
            .fetch_add(batch_files, Ordering::Relaxed);
        ctx.progress
            .logical_bytes
            .fetch_add(batch_logical, Ordering::Relaxed);
        ctx.progress
            .allocated_bytes
            .fetch_add(batch_alloc, Ordering::Relaxed);
    }

    if base_id == NO_NODE {
        return;
    }
    if !batch_ids.is_empty() {
        ctx.file_ids
            .lock()
            .extend(batch_ids.iter().map(|&(file, offset)| (file, base_id + offset)));
    }
    if !ctx.deep {
        return;
    }

    for (spec_offset, sub_ext) in subdirs_to_traverse {
        let child_node_id = base_id + (spec_offset as u32);
        scope.spawn(move |sub_scope| {
            process_directory(sub_scope, ctx, child_node_id, sub_ext, false);
        });
    }
}

pub fn scan_with_parallel_walker(
    root: &NormalizedScanRoot,
    profile: &VolumeProfile,
    cancel: &AtomicBool,
    progress: &ScanProgressCounters,
) -> Result<FlatTreeArena, ScanError> {
    let arena = FlatTreeArena::with_capacity(
        root.display_path.clone(),
        root.extended_wide.clone(),
        ScannerEngineKind::ParallelWalker,
        8_192,
    )?;

    let seen_file_ids = if profile.supports_hard_links {
        Some(ShardedFileIdSet::new(64))
    } else {
        None
    };

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(profile.recommended_threads.max(1))
        .thread_name(|i| format!("rts-walker-{i}"))
        .build()
        .map_err(|e| ScanError::Internal(format!("Failed to build Rayon walker pool: {e}")))?;

    let ctx = SharedWalkerCtx {
        arena: Mutex::new(arena),
        seen_file_ids,
        profile,
        cancel,
        progress,
        fatal_error: Mutex::new(None),
        file_ids: Mutex::default(),
        deep: true,
    };

    let root_ext = root.extended_wide.clone();
    pool.scope(|scope| {
        process_directory(scope, &ctx, 0, root_ext, true);
    });

    if cancel.load(Ordering::Acquire) {
        return Err(ScanError::Cancelled);
    }
    if let Some(err) = ctx.fatal_error.into_inner() {
        return Err(err);
    }

    let mut arena = ctx.arena.into_inner();
    arena.canonicalize_hard_links(ctx.file_ids.into_inner());
    Ok(arena)
}

/// Reads one folder (or its whole subtree if deep) outside of a full scan. Returns None when the
/// folder itself cannot be read completely. Folder totals are not computed.
pub fn list_tree(folder_ext: &[u16], profile: &VolumeProfile, deep: bool) -> Option<FlatTreeArena> {
    let progress = ScanProgressCounters::default();
    let cancel = AtomicBool::new(false);
    let arena = FlatTreeArena::with_capacity(
        OsString::from_wide(folder_ext),
        folder_ext.to_vec(),
        ScannerEngineKind::ParallelWalker,
        64,
    )
    .ok()?;
    let ctx = SharedWalkerCtx {
        arena: Mutex::new(arena),
        seen_file_ids: profile.supports_hard_links.then(|| ShardedFileIdSet::new(1)),
        profile,
        cancel: &cancel,
        progress: &progress,
        fatal_error: Mutex::new(None),
        file_ids: Mutex::default(),
        deep,
    };
    rayon::scope(|scope| process_directory(scope, &ctx, 0, folder_ext.to_vec(), false));

    let mut arena = ctx.arena.into_inner();
    let unreadable = arena
        .node(0)
        .is_none_or(|n| n.flags & (NODE_FLAG_ACCESS_DENIED | NODE_FLAG_CLOUD_UNHYDRATED) != 0);
    if unreadable || ctx.fatal_error.into_inner().is_some() {
        return None;
    }
    arena.canonicalize_hard_links(ctx.file_ids.into_inner());
    Some(arena)
}
