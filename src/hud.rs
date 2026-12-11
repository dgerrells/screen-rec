//! While recording: a small "● 0:12 | ■ Stop" pill and, for regions, a thin red frame.
//! Both are hidden from screen capture so they never end up in the video.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::util::{self, rgb, rh, rw};

pub const HUD_CLASS: PCWSTR = w!("ScreenRecHud");
const FRAME_CLASS: PCWSTR = w!("ScreenRecFrame");
pub const WM_APP_STOP: u32 = WM_APP + 1;
const HOTKEY_ID: i32 = 1;
const KEY: COLORREF = COLORREF(0x00FF00FF);

struct Hud {
    start: Instant,
    stop: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    font: HFONT,
    scale: f32,
}

thread_local! {
    static HUD: RefCell<Option<Hud>> = const { RefCell::new(None) };
}

unsafe fn paint_hud(rc: RECT, dc: HDC, h: &Hud) {
    let s = h.scale;
    let bg = CreateSolidBrush(rgb(24, 24, 27));
    FillRect(dc, &rc, bg);
    let _ = DeleteObject(bg.into());

    let cy = rh(&rc) / 2;
    let r = (5.0 * s) as i32;
    let dx = (16.0 * s) as i32;
    let red = CreateSolidBrush(rgb(239, 68, 68));
    let ob = SelectObject(dc, red.into());
    let op = SelectObject(dc, GetStockObject(NULL_PEN));
    let _ = Ellipse(dc, dx - r, cy - r, dx + r + 1, cy + r + 1);

    SetBkMode(dc, TRANSPARENT);
    let of = SelectObject(dc, h.font.into());
    let secs = h.start.elapsed().as_secs();
    let mut t: Vec<u16> = format!("{}:{:02}", secs / 60, secs % 60).encode_utf16().collect();
    let mut tr = RECT { left: (28.0 * s) as i32, top: 0, right: (80.0 * s) as i32, bottom: rh(&rc) };
    SetTextColor(dc, rgb(250, 250, 250));
    DrawTextW(dc, &mut t, &mut tr, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);

    let sep = CreateSolidBrush(rgb(63, 63, 70));
    let sx = (82.0 * s) as i32;
    FillRect(dc, &RECT { left: sx, top: (8.0 * s) as i32, right: sx + 1, bottom: rh(&rc) - (8.0 * s) as i32 }, sep);
    let _ = DeleteObject(sep.into());

    let q = (4.0 * s) as i32;
    let qx = (98.0 * s) as i32;
    let white = CreateSolidBrush(rgb(250, 250, 250));
    FillRect(dc, &RECT { left: qx - q, top: cy - q, right: qx + q, bottom: cy + q }, white);
    let _ = DeleteObject(white.into());
    let mut st: Vec<u16> = "Stop".encode_utf16().collect();
    let mut sr = RECT { left: (108.0 * s) as i32, top: 0, right: rw(&rc), bottom: rh(&rc) };
    DrawTextW(dc, &mut st, &mut sr, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);

    SelectObject(dc, of);
    SelectObject(dc, ob);
    SelectObject(dc, op);
    let _ = DeleteObject(red.into());
}

unsafe extern "system" fn hud_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            HUD.with(|h| {
                if let Some(h) = h.borrow().as_ref() {
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    paint_hud(rc, dc, h);
                }
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            if let Ok(c) = LoadCursorW(None, IDC_HAND) {
                SetCursor(Some(c));
            }
            LRESULT(1)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONUP | WM_HOTKEY | WM_APP_STOP => {
            HUD.with(|h| {
                if let Some(h) = h.borrow().as_ref() {
                    h.stop.store(true, Ordering::SeqCst);
                }
            });
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            let done = HUD.with(|h| h.borrow().as_ref().map(|h| h.finished.load(Ordering::SeqCst)).unwrap_or(true));
            if done {
                let _ = DestroyWindow(hwnd);
            } else {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn frame_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let key = CreateSolidBrush(KEY);
            FillRect(dc, &rc, key);
            let _ = DeleteObject(key.into());
            let red = CreateSolidBrush(rgb(239, 68, 68));
            let t = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as i32;
            for s in [
                RECT { left: 0, top: 0, right: rc.right, bottom: t },
                RECT { left: 0, top: rc.bottom - t, right: rc.right, bottom: rc.bottom },
                RECT { left: 0, top: 0, right: t, bottom: rc.bottom },
                RECT { left: rc.right - t, top: 0, right: rc.right, bottom: rc.bottom },
            ] {
                FillRect(dc, &s, red);
            }
            let _ = DeleteObject(red.into());
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Runs until Stop is clicked, Ctrl+Alt+R is pressed, the app is launched again,
/// or the recorder ends by itself.
pub fn run(target: RECT, frame: bool, stop: Arc<AtomicBool>, finished: Arc<AtomicBool>) {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).map(|m| m.into()).unwrap_or_default();
        let mon = util::monitor_of_rect(&target);
        let s = util::dpi_scale(mon.handle);
        let font = CreateFontW(
            -(14.0 * s) as i32,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        HUD.with(|h| *h.borrow_mut() = Some(Hud { start: Instant::now(), stop, finished, font, scale: s }));

        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(hud_proc), hInstance: hinst, lpszClassName: HUD_CLASS, ..Default::default() });
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(frame_proc), hInstance: hinst, lpszClassName: FRAME_CLASS, ..Default::default() });

        // Pill: centred under the target if there is room, else above it, else inside its top edge.
        let (w, h) = ((156.0 * s) as i32, (34.0 * s) as i32);
        let gap = (10.0 * s) as i32;
        let work = mon.work;
        let x = ((target.left + target.right) / 2 - w / 2).clamp(work.left, work.right - w);
        let y = if target.bottom + gap + h <= work.bottom {
            target.bottom + gap
        } else if target.top - gap - h >= work.top {
            target.top - gap - h
        } else {
            (target.top + gap).max(work.top + gap)
        };

        let mut frame_hwnd = None;
        if frame {
            let t = (2.0 * s).round().max(2.0) as i32;
            if let Ok(fw) = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
                FRAME_CLASS,
                w!(""),
                WS_POPUP,
                target.left - t,
                target.top - t,
                rw(&target) + 2 * t,
                rh(&target) + 2 * t,
                None,
                None,
                Some(hinst),
                None,
            ) {
                SetWindowLongPtrW(fw, GWLP_USERDATA, t as isize);
                let _ = SetLayeredWindowAttributes(fw, KEY, 255, LWA_COLORKEY);
                let _ = SetWindowDisplayAffinity(fw, WDA_EXCLUDEFROMCAPTURE);
                let _ = ShowWindow(fw, SW_SHOWNOACTIVATE);
                frame_hwnd = Some(fw);
            }
        }

        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            HUD_CLASS,
            w!("Screen Rec"),
            WS_POPUP,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(hinst),
            None,
        ) else {
            return;
        };
        let rad = (14.0 * s) as i32;
        let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, rad, rad);
        SetWindowRgn(hwnd, Some(rgn), false);
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), 1, 250, None);
        let _ = RegisterHotKey(Some(hwnd), HOTKEY_ID, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, b'R' as u32);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID);
        if let Some(fw) = frame_hwnd {
            let _ = DestroyWindow(fw);
        }
        if let Some(h) = HUD.with(|h| h.borrow_mut().take()) {
            h.stop.store(true, Ordering::SeqCst);
            let _ = DeleteObject(h.font.into());
        }
    }
}

/// If another copy is recording, tell it to stop. Returns true if one was found.
pub fn stop_other_instance() -> bool {
    unsafe {
        match FindWindowW(HUD_CLASS, None) {
            Ok(h) if !h.is_invalid() => {
                let _ = PostMessageW(Some(h), WM_APP_STOP, WPARAM(0), LPARAM(0));
                true
            }
            _ => false,
        }
    }
}

/// Test path: the pill as it looks 1:12 into a recording, at 1.5x scale, into a BMP.
pub fn shot(path: &str) {
    unsafe {
        let s = 1.5;
        let (w, h) = ((156.0 * s) as i32, (34.0 * s) as i32);
        let surf = crate::picker::Surface::new(w, h);
        let font = CreateFontW(-(14.0 * s) as i32, 0, 0, 0, FW_SEMIBOLD.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
        let hud = Hud {
            start: Instant::now() - std::time::Duration::from_secs(72),
            stop: Arc::new(AtomicBool::new(false)),
            finished: Arc::new(AtomicBool::new(false)),
            font,
            scale: s,
        };
        paint_hud(RECT { left: 0, top: 0, right: w, bottom: h }, surf.dc, &hud);
        let _ = surf.save_bmp(path);
        let _ = DeleteObject(font.into());
    }
}
