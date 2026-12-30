//! Decides what this app must never delete. When in doubt the answer is no: the user can still
//! delete in Explorer, which has its own checks.

use std::path::{Path, PathBuf};

use windows::core::GUID;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_LocalAppData,
    FOLDERID_LocalAppDataLow, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Profile,
    FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, FOLDERID_RoamingAppData,
    FOLDERID_SkyDrive, FOLDERID_UserProfiles, FOLDERID_Videos, FOLDERID_Windows,
    SHGetKnownFolderPath, KF_FLAG_DEFAULT,
};

const MAX_SHELL_PATH: usize = 259;

const SYSTEM: &str = "It belongs to Windows or an installed program. Uninstall programs in Settings instead.";
const PERSONAL: &str = "It is one of your main folders. You can delete items inside it.";
const DRIVE: &str = "It is a whole drive.";
const UNSUPPORTED: &str = "Windows cannot address this name safely. Delete it another way.";
const OWN: &str = "SectorRecon is running from here.";

/// Top-level names that are off limits, with everything in them, on every drive.
const SYSTEM_ROOTS: [&str; 12] = [
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "system volume information",
    "recovery",
    "boot",
    "efi",
    "config.msi",
    "msocache",
    "perflogs",
    "documents and settings",
];
const SYSTEM_ROOT_FILES: [&str; 6] = [
    "pagefile.sys",
    "hiberfil.sys",
    "swapfile.sys",
    "bootmgr",
    "bootnxt",
    "dumpstack.log.tmp",
];
/// Folders inside a user profile that must stay, although their contents may go.
const PROFILE_FOLDERS: [&str; 13] = [
    "appdata",
    "desktop",
    "documents",
    "downloads",
    "pictures",
    "music",
    "videos",
    "favorites",
    "contacts",
    "links",
    "saved games",
    "searches",
    "onedrive",
];

/// A folder that must stay on this computer.
#[derive(Clone, Debug)]
pub struct Protected {
    pub path: PathBuf,
    /// Also protects everything inside it.
    pub with_contents: bool,
    pub reason: &'static str,
}

/// Lower-case components below the drive or share, or None if the path is not of that form.
fn components(path: &str) -> Option<Vec<String>> {
    let unprefixed = match path.get(..8) {
        Some(p) if p.eq_ignore_ascii_case(r"\\?\UNC\") => format!(r"\\{}", &path[8..]),
        _ => path.strip_prefix(r"\\?\").unwrap_or(path).to_string(),
    };
    let rest = if let Some(share) = unprefixed.strip_prefix(r"\\") {
        let mut parts = share.splitn(3, '\\');
        let (server, name) = (parts.next()?, parts.next()?);
        if server.is_empty() || name.is_empty() || server == "." || server == "?" {
            return None;
        }
        parts.next().unwrap_or("").to_string()
    } else {
        let bytes = unprefixed.as_bytes();
        if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || &bytes[1..3] != br":\" {
            return None;
        }
        unprefixed[3..].to_string()
    };
    Some(
        rest.split('\\')
            .filter(|c| !c.is_empty())
            .map(str::to_lowercase)
            .collect(),
    )
}

/// Same volume and same components, or `inner` lies below `outer`.
fn is_same_or_inside(inner: &str, outer: &str) -> bool {
    let clean = |p: &str| {
        let p = p.strip_prefix(r"\\?\").unwrap_or(p).to_lowercase();
        format!("{}\\", p.trim_end_matches('\\'))
    };
    clean(inner).starts_with(&clean(outer))
}

/// Why `path` must not be deleted, or None if it may go to the Recycle Bin.
pub fn blocked_reason(path: &Path, protected: &[Protected]) -> Option<&'static str> {
    let Some(text) = path.to_str() else {
        return Some(UNSUPPORTED);
    };
    let Some(parts) = components(text) else {
        return Some(UNSUPPORTED);
    };
    let Some(first) = parts.first() else {
        return Some(DRIVE);
    };
    // The shell drops trailing dots and spaces, so it would delete a different item.
    let odd = |c: &String| c.ends_with('.') || c.ends_with(' ') || c.contains(['/', ':', '*', '?']);
    if parts.iter().any(odd) || text.encode_utf16().count() > MAX_SHELL_PATH {
        return Some(UNSUPPORTED);
    }

    if first.starts_with('$') || SYSTEM_ROOTS.contains(&first.as_str()) {
        return Some(SYSTEM);
    }
    if parts.len() == 1 && SYSTEM_ROOT_FILES.contains(&first.as_str()) {
        return Some(SYSTEM);
    }
    if first == "users" {
        let inside: Vec<&str> = parts.iter().skip(2).map(String::as_str).collect();
        match inside.as_slice() {
            [] => return Some(PERSONAL),
            [name] if PROFILE_FOLDERS.contains(name) => return Some(PERSONAL),
            [name] if name.starts_with("ntuser.") => return Some(SYSTEM),
            ["appdata", "local" | "locallow" | "roaming"] => return Some(SYSTEM),
            ["appdata", "local" | "roaming", "microsoft"] => return Some(SYSTEM),
            ["appdata", "local", "programs" | "packages", ..] => return Some(SYSTEM),
            ["appdata", "local", "temp"] => return Some(SYSTEM),
            _ => {}
        }
    }

    protected
        .iter()
        .find(|p| {
            p.path.to_str().is_some_and(|known| {
                // Deleting an ancestor would delete the protected folder too.
                is_same_or_inside(known, text)
                    || (p.with_contents && is_same_or_inside(text, known))
            })
        })
        .map(|p| p.reason)
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let raw = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, HANDLE::default()).ok()?;
        let path = raw.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(raw.0.cast()));
        path.filter(|p| !p.as_os_str().is_empty())
    }
}

/// This computer's real locations, which may have been moved to another drive or to OneDrive.
pub fn protected_folders() -> Vec<Protected> {
    let system = [
        FOLDERID_Windows,
        FOLDERID_ProgramFiles,
        FOLDERID_ProgramFilesX86,
        FOLDERID_ProgramData,
    ];
    let personal = [
        FOLDERID_UserProfiles,
        FOLDERID_Profile,
        FOLDERID_LocalAppData,
        FOLDERID_LocalAppDataLow,
        FOLDERID_RoamingAppData,
        FOLDERID_Desktop,
        FOLDERID_Documents,
        FOLDERID_Downloads,
        FOLDERID_Pictures,
        FOLDERID_Music,
        FOLDERID_Videos,
        FOLDERID_SkyDrive,
    ];
    let entry = |with_contents, reason| {
        move |path| Protected {
            path,
            with_contents,
            reason,
        }
    };
    let mut all: Vec<Protected> = system
        .iter()
        .filter_map(known_folder)
        .map(entry(true, SYSTEM))
        .collect();
    all.extend(personal.iter().filter_map(known_folder).map(entry(false, PERSONAL)));
    all.extend(std::env::current_exe().ok().map(entry(false, OWN)));
    all
}

/// OneDrive also deletes the cloud copy, on every device.
pub fn is_in_onedrive(path: &Path) -> bool {
    let Some(text) = path.to_str() else {
        return false;
    };
    ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .chain(known_folder(&FOLDERID_SkyDrive).and_then(|p| p.to_str().map(str::to_string)))
        .any(|root| !root.is_empty() && is_same_or_inside(text, &root))
}
