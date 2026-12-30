//! Windows shell icons by extension. Only the extension is looked up; files are never opened.

use std::ffi::{c_void, OsStr};
use std::mem::size_of;

use parking_lot::Mutex;
use windows::core::PCWSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{
    SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_USEFILEATTRIBUTES,
};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};

use crate::scanner::to_wide_nul;

const MAX_ICON_SIDE: i32 = 256;
/// SHGetFileInfoW returns no icon at all for some callers when several threads use it at once.
static SHELL: Mutex<()> = Mutex::new(());

/// Returns the icon as square, top-down RGBA pixels (side = sqrt(len / 4)).
pub fn icon_rgba(extension: &str, is_dir: bool) -> Option<Vec<u8>> {
    let clean = !extension.is_empty() && extension.chars().all(char::is_alphanumeric);
    let (name, attributes) = if is_dir {
        ("folder".to_string(), FILE_ATTRIBUTE_DIRECTORY)
    } else if clean {
        (format!("file.{extension}"), FILE_ATTRIBUTE_NORMAL)
    } else {
        ("file".to_string(), FILE_ATTRIBUTE_NORMAL)
    };
    let wide = to_wide_nul(OsStr::new(&name));

    let _one_at_a_time = SHELL.lock();
    unsafe {
        // The shell needs COM on this thread. A failure means it is already set up differently.
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let mut info = SHFILEINFOW::default();
        let found = SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            attributes,
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON | SHGFI_USEFILEATTRIBUTES,
        );
        let pixels = if found != 0 && !info.hIcon.is_invalid() {
            let pixels = icon_pixels(info.hIcon);
            let _ = DestroyIcon(info.hIcon);
            pixels
        } else {
            None
        };
        if com.is_ok() {
            CoUninitialize();
        }
        pixels
    }
}

unsafe fn icon_pixels(icon: HICON) -> Option<Vec<u8>> {
    let mut info = ICONINFO::default();
    GetIconInfo(icon, &mut info).ok()?;
    let screen = GetDC(HWND::default());
    let pixels = color_with_alpha(screen, &info);
    ReleaseDC(HWND::default(), screen);
    let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
    let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
    pixels
}

unsafe fn color_with_alpha(screen: HDC, info: &ICONINFO) -> Option<Vec<u8>> {
    let mut bitmap = BITMAP::default();
    let read = GetObjectW(
        HGDIOBJ(info.hbmColor.0),
        size_of::<BITMAP>() as i32,
        Some((&mut bitmap as *mut BITMAP).cast::<c_void>()),
    );
    let side = bitmap.bmWidth;
    if read == 0 || side != bitmap.bmHeight || !(1..=MAX_ICON_SIDE).contains(&side) {
        return None;
    }

    let mut pixels = read_bgra(screen, info.hbmColor, side)?;
    if pixels.chunks_exact(4).all(|p| p[3] == 0) {
        // Old icons have no alpha channel: black in the mask means opaque.
        let mask = read_bgra(screen, info.hbmMask, side)?;
        for (p, m) in pixels.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
            p[3] = if m[0] == 0 { 255 } else { 0 };
        }
    }
    for p in pixels.chunks_exact_mut(4) {
        p.swap(0, 2);
    }
    Some(pixels)
}

unsafe fn read_bgra(screen: HDC, bitmap: HBITMAP, side: i32) -> Option<Vec<u8>> {
    let mut header = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: side,
            biHeight: -side, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = vec![0u8; (side * side * 4) as usize];
    let lines = GetDIBits(
        screen,
        bitmap,
        0,
        side as u32,
        Some(pixels.as_mut_ptr().cast::<c_void>()),
        &mut header,
        DIB_RGB_COLORS,
    );
    (lines == side).then_some(pixels)
}
