use std::path::{Path, PathBuf};

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Console::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

pub fn rw(r: &RECT) -> i32 {
    r.right - r.left
}
pub fn rh(r: &RECT) -> i32 {
    r.bottom - r.top
}
pub fn contains(r: &RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}
pub fn intersect(a: &RECT, b: &RECT) -> RECT {
    RECT {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    }
}

pub fn msgbox(text: &str) {
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("Screen Rec"), MB_OK | MB_ICONERROR);
    }
}

/// Visible bounds of a top-level window (without the invisible resize border).
pub fn window_rect(hwnd: HWND) -> RECT {
    unsafe {
        let mut r = RECT::default();
        let ok = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        );
        if ok.is_err() || rw(&r) <= 0 {
            let _ = GetWindowRect(hwnd, &mut r);
        }
        r
    }
}

pub struct Monitor {
    pub handle: HMONITOR,
    pub rect: RECT,
    pub work: RECT,
}

pub fn monitor_of_rect(r: &RECT) -> Monitor {
    unsafe {
        let h = MonitorFromRect(r, MONITOR_DEFAULTTONEAREST);
        monitor_info(h)
    }
}

pub fn monitor_info(h: HMONITOR) -> Monitor {
    unsafe {
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(h, &mut mi);
        Monitor { handle: h, rect: mi.rcMonitor, work: mi.rcWork }
    }
}

pub fn dpi_scale(h: HMONITOR) -> f32 {
    unsafe {
        let (mut x, mut y) = (96u32, 96u32);
        if GetDpiForMonitor(h, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_err() {
            return 1.0;
        }
        x as f32 / 96.0
    }
}

pub fn window_title(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
}

pub fn class_name(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let n = GetClassNameW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
}

/// Top-level windows a person would call "a window", front to back.
pub fn pickable_windows() -> Vec<(HWND, RECT)> {
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        let out = &mut *(lp.0 as *mut Vec<(HWND, RECT)>);
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return true.into();
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
        if cloaked != 0 {
            return true.into();
        }
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TRANSPARENT.0 != 0 || ex & WS_EX_TOOLWINDOW.0 != 0 {
            return true.into();
        }
        if GetWindowTextLengthW(hwnd) == 0 {
            return true.into();
        }
        let class = class_name(hwnd);
        if matches!(
            class.as_str(),
            "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Progman" | "WorkerW"
        ) {
            return true.into();
        }
        let r = window_rect(hwnd);
        if rw(&r) < 8 || rh(&r) < 8 {
            return true.into();
        }
        out.push((hwnd, r));
        true.into()
    }
    let mut v: Vec<(HWND, RECT)> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

pub fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn cb(h: HMONITOR, _: HDC, _: *mut RECT, lp: LPARAM) -> BOOL {
        let out = &mut *(lp.0 as *mut Vec<Monitor>);
        out.push(monitor_info(h));
        true.into()
    }
    let mut v: Vec<Monitor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

pub fn find_window(needle: &str) -> Option<HWND> {
    let needle = needle.to_lowercase();
    pickable_windows()
        .into_iter()
        .map(|(h, _)| h)
        .find(|h| window_title(*h).to_lowercase().contains(&needle))
}

pub fn default_output() -> std::result::Result<PathBuf, String> {
    let videos = unsafe {
        match SHGetKnownFolderPath(&FOLDERID_Videos, KNOWN_FOLDER_FLAG(0), None) {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                PathBuf::from(s)
            }
            Err(_) => PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join("Videos"),
        }
    };
    let dir = videos.join("Recordings");
    std::fs::create_dir_all(&dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    let t = unsafe { GetLocalTime() };
    let base = format!(
        "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    );
    let mut p = dir.join(format!("{base}.mp4"));
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{base} ({n}).mp4"));
        n += 1;
    }
    Ok(p)
}

/// Puts the file on the clipboard the way Explorer's Copy does, so it pastes into chats and folders.
pub fn copy_file_to_clipboard(path: &Path) {
    unsafe {
        let wpath: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain([0, 0]).collect();
        let head = std::mem::size_of::<DROPFILES>();
        let size = head + wpath.len() * 2;
        let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size) else { return };
        let p = GlobalLock(hg) as *mut u8;
        if p.is_null() {
            return;
        }
        let df = p as *mut DROPFILES;
        (*df).pFiles = head as u32;
        (*df).fWide = true.into();
        std::ptr::copy_nonoverlapping(wpath.as_ptr() as *const u8, p.add(head), wpath.len() * 2);
        let _ = GlobalUnlock(hg);
        if OpenClipboard(None).is_ok() {
            let _ = EmptyClipboard();
            let _ = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(hg.0)));
            let _ = CloseClipboard();
        }
    }
}

pub fn reveal(path: &Path) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let w = wide(&path.to_string_lossy());
        let pidl = ILCreateFromPathW(PCWSTR(w.as_ptr()));
        if !pidl.is_null() {
            let _ = SHOpenFolderAndSelectItems(pidl, None, 0);
            ILFree(Some(pidl));
        }
    }
}

pub fn attach_console() {
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}
