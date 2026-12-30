pub mod mft;
pub mod walker;

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde::Serialize;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDiskFreeSpaceExW, GetDiskFreeSpaceW, GetDriveTypeW,
    GetFinalPathNameByHandleW, GetFullPathNameW, GetLogicalDrives, GetVolumeInformationW,
    GetVolumePathNameW, FILE_FLAG_BACKUP_SEMANTICS, FILE_NAME_NORMALIZED, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceSeekPenaltyProperty, DEVICE_SEEK_PENALTY_DESCRIPTOR,
    FSCTL_GET_NTFS_VOLUME_DATA, IOCTL_STORAGE_QUERY_PROPERTY, NTFS_VOLUME_DATA_BUFFER,
    STORAGE_PROPERTY_QUERY,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::arena::FlatTreeArena;
use crate::error::ScanError;

pub const FILE_SUPPORTS_HARD_LINKS_FLAG: u32 = 0x0040_0000;
const DRIVE_REMOVABLE_CONST: u32 = 2;
const DRIVE_FIXED_CONST: u32 = 3;
const DRIVE_REMOTE_CONST: u32 = 4;
const DRIVE_CDROM_CONST: u32 = 5;
const DRIVE_RAMDISK_CONST: u32 = 6;

#[derive(Clone, Debug, Serialize)]
pub struct DriveInfo {
    pub root: String,
    pub label: String,
    pub fs_name: String,
    pub drive_type: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub used_bytes: u64,
    pub is_ntfs: bool,
    pub is_ssd: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct VolumeProfile {
    pub volume_root: OsString,
    pub volume_letter: Option<char>,
    pub fs_name: String,
    pub is_ntfs: bool,
    pub is_whole_volume_root: bool,
    pub supports_hard_links: bool,
    pub cluster_size: u64,
    pub mft_record_size: u64,
    pub is_ssd: Option<bool>,
    pub recommended_threads: usize,
}

#[derive(Clone, Debug)]
pub struct NormalizedScanRoot {
    /// Clean display path (without `\\?\` for normal drive/UNC paths; kept verbatim for `\\?\Volume{...}` or trailing dot/space).
    pub display_path: OsString,
    /// Exact extended-length path (`\\?\...` or `\\?\UNC\...`) used for all Win32 file operations.
    pub extended_wide: Vec<u16>,
}

pub struct ScanProgressCounters {
    pub files_scanned: AtomicU64,
    pub dirs_scanned: AtomicU64,
    pub logical_bytes: AtomicU64,
    pub allocated_bytes: AtomicU64,
    pub error_count: AtomicU64,
}

impl Default for ScanProgressCounters {
    fn default() -> Self {
        Self {
            files_scanned: AtomicU64::new(0),
            dirs_scanned: AtomicU64::new(0),
            logical_bytes: AtomicU64::new(0),
            allocated_bytes: AtomicU64::new(0),
            error_count: AtomicU64::new(0),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanModePreference {
    Auto,
    TurboMft,
    Walker,
}

pub fn is_process_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            core::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

pub fn to_wide_nul(s: &OsStr) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_wide().collect();
    v.push(0);
    v
}

fn trim_wide_nul(buf: &[u16]) -> &[u16] {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    &buf[..len]
}

fn has_extended_prefix(wide: &[u16]) -> bool {
    wide.len() >= 4
        && wide[0] == b'\\' as u16
        && wide[1] == b'\\' as u16
        && wide[2] == b'?' as u16
        && wide[3] == b'\\' as u16
}

fn is_volume_guid_extended(wide: &[u16]) -> bool {
    // Matches `\\?\Volume{...`
    if !has_extended_prefix(wide) || wide.len() < 11 {
        return false;
    }
    let vol_tag = [
        b'V' as u16,
        b'o' as u16,
        b'l' as u16,
        b'u' as u16,
        b'm' as u16,
        b'e' as u16,
        b'{' as u16,
    ];
    wide[4..11]
        .iter()
        .zip(vol_tag.iter())
        .all(|(&a, &b)| (a as u8).eq_ignore_ascii_case(&(b as u8)))
}

/// Normalizes a user-provided root path:
/// - If input ALREADY starts with `\\?\`, skips `GetFullPathNameW` so trailing dots/spaces
///   and `\\?\Volume{GUID}\` paths are never mangled.
/// - Otherwise converts bare `C:` -> `C:\` and runs `GetFullPathNameW`.
/// - Resolves root junction/symlink targets cleanly via `GetFinalPathNameByHandleW`.
pub fn normalize_scan_root(raw_input: &OsStr) -> Result<NormalizedScanRoot, ScanError> {
    let mut raw_wide: Vec<u16> = raw_input.encode_wide().collect();
    while raw_wide.last() == Some(&0) {
        raw_wide.pop();
    }
    if raw_wide.is_empty() {
        return Err(ScanError::InvalidRoot("Empty scan path".into()));
    }

    let was_explicit_extended = has_extended_prefix(&raw_wide);

    let mut extended_wide = if was_explicit_extended {
        // Keep verbatim without passing through GetFullPathNameW
        let mut verbatim = raw_wide;
        trim_extended_trailing_slashes(&mut verbatim);
        verbatim
    } else {
        if raw_wide.len() == 2 && raw_wide[1] == b':' as u16 {
            raw_wide.push(b'\\' as u16);
        }
        let mut raw_nul = raw_wide;
        raw_nul.push(0);

        let mut full_wide = unsafe {
            let needed = GetFullPathNameW(PCWSTR(raw_nul.as_ptr()), None, None);
            if needed == 0 {
                return Err(ScanError::InvalidRoot(
                    raw_input.to_string_lossy().into_owned(),
                ));
            }
            let mut buf = vec![0u16; (needed as usize) + 2];
            let written = GetFullPathNameW(PCWSTR(raw_nul.as_ptr()), Some(&mut buf), None);
            if written == 0 || (written as usize) >= buf.len() {
                return Err(ScanError::InvalidRoot(
                    raw_input.to_string_lossy().into_owned(),
                ));
            }
            buf.truncate(written as usize);
            buf
        };
        trim_non_root_trailing_slashes(&mut full_wide);
        add_extended_prefix(&full_wide)
    };

    let open_os = OsString::from_wide(&extended_wide);
    let root_file = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(Path::new(&open_os))
        .map_err(|e| {
            ScanError::InvalidRoot(format!("{}: {e}", raw_input.to_string_lossy()))
        })?;

    let meta = root_file.metadata().map_err(|e| {
        ScanError::InvalidRoot(format!("{}: {e}", raw_input.to_string_lossy()))
    })?;
    if !meta.is_dir() {
        return Err(ScanError::InvalidRoot(format!(
            "Target is not a directory: {}",
            raw_input.to_string_lossy()
        )));
    }

    // If root itself is a junction/reparse point, resolve to its real target via GetFinalPathNameByHandleW
    let attrs = std::os::windows::fs::MetadataExt::file_attributes(&meta);
    if (attrs & 0x400) != 0 {
        unsafe {
            let handle = HANDLE(root_file.as_raw_handle());
            let needed = GetFinalPathNameByHandleW(handle, &mut [], FILE_NAME_NORMALIZED);
            if needed > 0 {
                let mut resolved = vec![0u16; (needed as usize) + 2];
                let written =
                    GetFinalPathNameByHandleW(handle, &mut resolved, FILE_NAME_NORMALIZED);
                if written > 0 && (written as usize) < resolved.len() {
                    resolved.truncate(written as usize);
                    trim_extended_trailing_slashes(&mut resolved);
                    extended_wide = resolved;
                }
            }
        }
    }

    let ends_with_dot_or_space = extended_wide
        .last()
        .is_some_and(|&c| c == b'.' as u16 || c == b' ' as u16);

    let display_wide = if is_volume_guid_extended(&extended_wide) || ends_with_dot_or_space {
        extended_wide.clone()
    } else {
        strip_extended_prefix(&extended_wide)
    };

    Ok(NormalizedScanRoot {
        display_path: OsString::from_wide(&display_wide),
        extended_wide,
    })
}

fn strip_extended_prefix(wide: &[u16]) -> Vec<u16> {
    if is_volume_guid_extended(wide) {
        return wide.to_vec();
    }
    let std_prefix: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    if wide.len() >= 8
        && wide[..4] == std_prefix
        && (wide[4] == b'U' as u16 || wide[4] == b'u' as u16)
        && (wide[5] == b'N' as u16 || wide[5] == b'n' as u16)
        && (wide[6] == b'C' as u16 || wide[6] == b'c' as u16)
        && wide[7] == b'\\' as u16
    {
        let mut out = vec![b'\\' as u16, b'\\' as u16];
        out.extend_from_slice(&wide[8..]);
        out
    } else if wide.starts_with(&std_prefix) {
        wide[4..].to_vec()
    } else {
        wide.to_vec()
    }
}

fn trim_non_root_trailing_slashes(wide: &mut Vec<u16>) {
    while wide.len() > 3
        && (wide.last() == Some(&(b'\\' as u16)) || wide.last() == Some(&(b'/' as u16)))
    {
        wide.pop();
    }
}

fn trim_extended_trailing_slashes(ext: &mut Vec<u16>) {
    if is_volume_guid_extended(ext) {
        // Keep single trailing backslash on `\\?\Volume{GUID}\` root, trim only on deeper subpaths
        let after_guid = ext.iter().skip(11).position(|&c| c == b'}' as u16);
        if let Some(rel_close) = after_guid {
            let root_len = 11 + rel_close + 2; // `\\?\Volume{...}\`
            while ext.len() > root_len && ext.last() == Some(&(b'\\' as u16)) {
                ext.pop();
            }
        }
        return;
    }
    // `\\?\C:\` has length 7; preserve trailing backslash on drive root only
    while ext.len() > 7
        && (ext.last() == Some(&(b'\\' as u16)) || ext.last() == Some(&(b'/' as u16)))
    {
        ext.pop();
    }
}

pub fn add_extended_prefix(clean_wide: &[u16]) -> Vec<u16> {
    if has_extended_prefix(clean_wide) {
        return clean_wide.to_vec();
    }
    if clean_wide.len() >= 2 && clean_wide[0] == b'\\' as u16 && clean_wide[1] == b'\\' as u16 {
        let mut out = Vec::with_capacity(clean_wide.len() + 6);
        out.extend_from_slice(&[
            b'\\' as u16,
            b'\\' as u16,
            b'?' as u16,
            b'\\' as u16,
            b'U' as u16,
            b'N' as u16,
            b'C' as u16,
            b'\\' as u16,
        ]);
        out.extend_from_slice(&clean_wide[2..]);
        out
    } else {
        let mut out = Vec::with_capacity(clean_wide.len() + 4);
        out.extend_from_slice(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]);
        out.extend_from_slice(clean_wide);
        out
    }
}

/// Queries seek penalty on `\\.\X:` (`dwDesiredAccess = 0`, works without admin).
pub fn query_drive_is_ssd(drive_letter: char) -> Option<bool> {
    let dev_path = format!("\\\\.\\{}:", drive_letter.to_ascii_uppercase());
    let wide = to_wide_nul(OsStr::new(&dev_path));

    unsafe {
        let handle = CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .ok()?;

        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceSeekPenaltyProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut desc = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
        let mut bytes_returned = 0u32;

        let ok = DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some((&query as *const STORAGE_PROPERTY_QUERY).cast()),
            core::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some((&mut desc as *mut DEVICE_SEEK_PENALTY_DESCRIPTOR).cast()),
            core::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            Some(&mut bytes_returned),
            None,
        )
        .is_ok();

        let _ = CloseHandle(handle);
        if ok && (bytes_returned as usize) >= core::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>()
        {
            Some(!desc.IncursSeekPenalty.as_bool())
        } else {
            None
        }
    }
}

fn query_ntfs_mft_record_size(drive_letter: char) -> Option<u64> {
    let dev_path = format!("\\\\.\\{}:", drive_letter.to_ascii_uppercase());
    let wide = to_wide_nul(OsStr::new(&dev_path));
    unsafe {
        let handle = CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .ok()?;

        let mut vol_data = NTFS_VOLUME_DATA_BUFFER::default();
        let mut returned = 0u32;
        let ok = DeviceIoControl(
            handle,
            FSCTL_GET_NTFS_VOLUME_DATA,
            None,
            0,
            Some((&mut vol_data as *mut NTFS_VOLUME_DATA_BUFFER).cast()),
            core::mem::size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
            Some(&mut returned),
            None,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if ok && vol_data.BytesPerFileRecordSegment > 0 {
            Some(u64::from(vol_data.BytesPerFileRecordSegment))
        } else {
            None
        }
    }
}

/// Strictly parses `X:` or `X:\` ONLY — never extracts `C` from a folder mount point like `C:\mnt\vol\`.
fn exact_drive_letter_root(clean_path: &str) -> Option<char> {
    let trimmed = clean_path.trim_end_matches(['\\', '/']);
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some((bytes[0] as char).to_ascii_uppercase())
    } else {
        None
    }
}

pub fn detect_volume_profile(root: &NormalizedScanRoot) -> VolumeProfile {
    // Pass `extended_wide` (`\\?\...`) so paths > 260 chars never fail volume lookup (#9)
    let mut ext_nul = root.extended_wide.clone();
    ext_nul.push(0);
    let mut vol_buf = vec![0u16; ext_nul.len() + 32];

    let has_vol = unsafe { GetVolumePathNameW(PCWSTR(ext_nul.as_ptr()), &mut vol_buf).is_ok() };
    let volume_wide_raw = if has_vol {
        trim_wide_nul(&vol_buf).to_vec()
    } else {
        root.extended_wide.clone()
    };

    // Ensure trailing backslash on volume root for GetVolumeInformationW / GetDiskFreeSpaceW
    let mut vol_for_win32 = volume_wide_raw.clone();
    if vol_for_win32.last().copied() != Some(b'\\' as u16) {
        vol_for_win32.push(b'\\' as u16);
    }
    let mut vol_nul = vol_for_win32.clone();
    vol_nul.push(0);

    let volume_clean_wide = strip_extended_prefix(&vol_for_win32);
    let volume_root = OsString::from_wide(&volume_clean_wide);

    let mut fs_flags = 0u32;
    let mut fs_name_buf = [0u16; 64];
    unsafe {
        let _ = GetVolumeInformationW(
            PCWSTR(vol_nul.as_ptr()),
            None,
            None,
            None,
            Some(&mut fs_flags),
            Some(&mut fs_name_buf),
        );
    }
    let fs_name = String::from_utf16_lossy(trim_wide_nul(&fs_name_buf));
    let is_ntfs = fs_name.eq_ignore_ascii_case("NTFS");
    let supports_hard_links = (fs_flags & FILE_SUPPORTS_HARD_LINKS_FLAG) != 0;

    let mut sectors_per_cluster = 0u32;
    let mut bytes_per_sector = 0u32;
    let mut free_clusters = 0u32;
    let mut total_clusters = 0u32;
    let cluster_size = unsafe {
        if GetDiskFreeSpaceW(
            PCWSTR(vol_nul.as_ptr()),
            Some(&mut sectors_per_cluster),
            Some(&mut bytes_per_sector),
            Some(&mut free_clusters),
            Some(&mut total_clusters),
        )
        .is_ok()
            && sectors_per_cluster > 0
            && bytes_per_sector > 0
        {
            u64::from(sectors_per_cluster) * u64::from(bytes_per_sector)
        } else {
            4096
        }
    };

    let drive_type = unsafe { GetDriveTypeW(PCWSTR(vol_nul.as_ptr())) };
    let vol_str = volume_root.to_string_lossy();
    let root_clean_str = OsString::from_wide(&strip_extended_prefix(&root.extended_wide))
        .to_string_lossy()
        .into_owned();

    // Only assign `volume_letter` when volume root itself is strictly `X:\` (#7)
    let volume_letter = exact_drive_letter_root(&vol_str);
    let root_letter = exact_drive_letter_root(&root_clean_str);
    let is_whole_volume_root =
        volume_letter.is_some() && volume_letter == root_letter;

    let mft_record_size = if is_ntfs {
        volume_letter
            .and_then(query_ntfs_mft_record_size)
            .unwrap_or(1024)
    } else {
        1024
    };

    let is_ssd = if drive_type == DRIVE_REMOTE_CONST {
        None
    } else {
        volume_letter.and_then(query_drive_is_ssd)
    };

    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);

    let recommended_threads = if drive_type == DRIVE_REMOTE_CONST {
        4
    } else {
        match is_ssd {
            Some(true) => (cores.saturating_mul(2)).clamp(4, 16),
            Some(false) => 2,
            None => 4,
        }
    };

    VolumeProfile {
        volume_root,
        volume_letter,
        fs_name,
        is_ntfs,
        is_whole_volume_root,
        supports_hard_links,
        cluster_size,
        mft_record_size,
        is_ssd,
        recommended_threads,
    }
}

pub fn list_system_drives() -> Vec<DriveInfo> {
    // Keep zstd linked cleanly without Cargo unused-dependency warning before Phase 5 snapshot module
    let _ = zstd::zstd_safe::version_number;

    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();

    for bit in 0..26u32 {
        if (mask & (1 << bit)) == 0 {
            continue;
        }
        let letter = (b'A' + (bit as u8)) as char;
        let root_str = format!("{letter}:\\");
        let wide_root = to_wide_nul(OsStr::new(&root_str));

        let dtype_raw = unsafe { GetDriveTypeW(PCWSTR(wide_root.as_ptr())) };
        let drive_type = match dtype_raw {
            DRIVE_REMOVABLE_CONST => "removable",
            DRIVE_FIXED_CONST => "fixed",
            DRIVE_REMOTE_CONST => "network",
            DRIVE_CDROM_CONST => "cdrom",
            DRIVE_RAMDISK_CONST => "ramdisk",
            _ => "unknown",
        }
        .to_string();

        // Avoid stalling on disconnected SMB network shares (#11)
        if dtype_raw == DRIVE_REMOTE_CONST {
            drives.push(DriveInfo {
                root: root_str,
                label: "Network Share".to_string(),
                fs_name: "SMB".to_string(),
                drive_type,
                total_bytes: 0,
                free_bytes: 0,
                used_bytes: 0,
                is_ntfs: false,
                is_ssd: None,
            });
            continue;
        }

        let mut avail = 0u64;
        let mut total = 0u64;
        let mut free = 0u64;
        let space_ok = unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(wide_root.as_ptr()),
                Some(&mut avail),
                Some(&mut total),
                Some(&mut free),
            )
            .is_ok()
        };

        let mut label_buf = [0u16; 128];
        let mut fs_buf = [0u16; 64];
        if space_ok {
            unsafe {
                let _ = GetVolumeInformationW(
                    PCWSTR(wide_root.as_ptr()),
                    Some(&mut label_buf),
                    None,
                    None,
                    None,
                    Some(&mut fs_buf),
                );
            }
        }
        let label = String::from_utf16_lossy(trim_wide_nul(&label_buf));
        let fs_name = String::from_utf16_lossy(trim_wide_nul(&fs_buf));
        let is_ntfs = fs_name.eq_ignore_ascii_case("NTFS");

        let is_ssd = if dtype_raw == DRIVE_FIXED_CONST {
            query_drive_is_ssd(letter)
        } else {
            None
        };

        drives.push(DriveInfo {
            root: root_str,
            label,
            fs_name,
            drive_type,
            total_bytes: total,
            free_bytes: free,
            used_bytes: total.saturating_sub(free),
            is_ntfs,
            is_ssd,
        });
    }

    drives
}

pub fn execute_hybrid_scan(
    raw_path: &OsStr,
    mode: ScanModePreference,
    cancel: &AtomicBool,
    progress: &ScanProgressCounters,
) -> Result<FlatTreeArena, ScanError> {
    if cancel.load(Ordering::Acquire) {
        return Err(ScanError::Cancelled);
    }

    let start = std::time::Instant::now();
    let root = normalize_scan_root(raw_path)?;
    let profile = detect_volume_profile(&root);
    let elevated = is_process_elevated();

    let mut fallback_reason = None;
    let mut arena = match mode {
        ScanModePreference::TurboMft => {
            if !elevated {
                return Err(ScanError::PrivilegeRequired);
            }
            let Some(letter) = profile.volume_letter else {
                return Err(ScanError::InvalidRoot(
                    "Raw MFT mode requires a local NTFS drive letter".into(),
                ));
            };
            if !profile.is_ntfs || !profile.is_whole_volume_root {
                return Err(ScanError::InvalidRoot(
                    "Raw MFT mode requires an entire NTFS volume root (e.g. C:\\)".into(),
                ));
            }
            mft::scan_ntfs_volume_mft(letter, &root, &profile, cancel, progress)?
        }
        ScanModePreference::Auto if elevated && profile.is_ntfs && profile.is_whole_volume_root => {
            if let Some(letter) = profile.volume_letter {
                match mft::scan_ntfs_volume_mft(letter, &root, &profile, cancel, progress) {
                    Ok(mft_arena) => mft_arena,
                    Err(ScanError::Cancelled) => return Err(ScanError::Cancelled),
                    Err(e) => {
                        fallback_reason = Some(e.to_string());
                        progress.files_scanned.store(0, Ordering::Relaxed);
                        progress.dirs_scanned.store(0, Ordering::Relaxed);
                        progress.logical_bytes.store(0, Ordering::Relaxed);
                        progress.allocated_bytes.store(0, Ordering::Relaxed);
                        progress.error_count.store(0, Ordering::Relaxed);
                        walker::scan_with_parallel_walker(&root, &profile, cancel, progress)?
                    }
                }
            } else {
                walker::scan_with_parallel_walker(&root, &profile, cancel, progress)?
            }
        }
        _ => walker::scan_with_parallel_walker(&root, &profile, cancel, progress)?,
    };

    if cancel.load(Ordering::Acquire) {
        return Err(ScanError::Cancelled);
    }

    arena.fallback_reason = fallback_reason;
    arena.finalize_aggregation();
    arena.error_count = progress.error_count.load(Ordering::Relaxed);
    arena.scan_duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(arena)
}
