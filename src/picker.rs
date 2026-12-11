//! Full-desktop overlay over a frozen screenshot: drag for a region, click for a window
//! (or the whole screen when clicking empty desktop), Enter for the screen, Esc to cancel.

use std::cell::RefCell;

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::record::Target;
use crate::util::{self, rgb, rh, rw, Monitor};

pub struct Surface {
    pub dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    pub bits: *mut u8,
    pub w: i32,
    pub h: i32,
}

impl Surface {
    pub unsafe fn new(w: i32, h: i32) -> Surface {
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        ReleaseDC(None, screen);
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0).expect("CreateDIBSection");
        let old = SelectObject(dc, bmp.into());
        Surface { dc, bmp, old, bits: bits as *mut u8, w, h }
    }

    pub fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.bits, (self.w * self.h * 4) as usize) }
    }

    /// 32-bit top-down BMP; only used by the --picker-shot test path.
    pub fn save_bmp(&self, path: &str) -> std::io::Result<()> {
        let data = self.bytes();
        let mut f = Vec::with_capacity(54 + data.len());
        f.extend_from_slice(b"BM");
        f.extend_from_slice(&(54 + data.len() as u32).to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        f.extend_from_slice(&54u32.to_le_bytes());
        f.extend_from_slice(&40u32.to_le_bytes());
        f.extend_from_slice(&self.w.to_le_bytes());
        f.extend_from_slice(&(-self.h).to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&32u16.to_le_bytes());
        f.extend_from_slice(&[0u8; 24]);
        f.extend_from_slice(data);
        std::fs::write(path, f)
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

const ACCENT: (u8, u8, u8) = (76, 154, 255);

struct Pick {
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
    bright: Surface,
    dim: Surface,
    back: Surface,
    wins: Vec<(HWND, RECT)>,
    mons: Vec<Monitor>,
    cursor: POINT,
    down: Option<POINT>,
    dragging: bool,
    result: Option<Target>,
    font: HFONT,
    scale: f32,
}

impl Pick {
    unsafe fn new() -> Pick {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let wins = util::pickable_windows();
        let mons = util::monitors();

        let bright = Surface::new(vw, vh);
        let screen = GetDC(None);
        let _ = BitBlt(bright.dc, 0, 0, vw, vh, Some(screen), vx, vy, SRCCOPY | CAPTUREBLT);
        ReleaseDC(None, screen);
        let dim = Surface::new(vw, vh);
        {
            let src = bright.bytes();
            let dst = std::slice::from_raw_parts_mut(dim.bits, src.len());
            for (d, s) in dst.iter_mut().zip(src) {
                *d = ((*s as u32 * 92) >> 8) as u8;
            }
        }
        let back = Surface::new(vw, vh);

        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let mon = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let scale = util::dpi_scale(mon);
        let font = CreateFontW(
            -(14.0 * scale) as i32,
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
        Pick { vx, vy, vw, vh, bright, dim, back, wins, mons, cursor, down: None, dragging: false, result: None, font, scale }
    }

    fn monitor_at(&self, p: POINT) -> Option<&Monitor> {
        self.mons.iter().find(|m| util::contains(&m.rect, p)).or(self.mons.first())
    }

    /// What a click at `p` would pick.
    fn hover(&self, p: POINT) -> Option<Target> {
        if let Some((h, _)) = self.wins.iter().find(|(_, r)| util::contains(r, p)) {
            return Some(Target::window(*h));
        }
        self.monitor_at(p).map(Target::monitor)
    }

    fn drag_rect(&self) -> Option<RECT> {
        let d = self.down?;
        if !self.dragging {
            return None;
        }
        let c = self.cursor;
        Some(RECT { left: d.x.min(c.x), top: d.y.min(c.y), right: d.x.max(c.x) + 1, bottom: d.y.max(c.y) + 1 })
    }

    /// Highlighted rect (screen coords) and its label.
    fn selection(&self) -> Option<(RECT, String)> {
        if let Some(r) = self.drag_rect() {
            return Some((r, format!("{} × {}", rw(&r), rh(&r))));
        }
        match self.hover(self.cursor)? {
            Target::Window { hwnd } => {
                let h = HWND(hwnd as *mut _);
                let r = self.wins.iter().find(|(w, _)| *w == h).map(|(_, r)| *r)?;
                let mut t = util::window_title(h);
                if t.chars().count() > 48 {
                    t = t.chars().take(47).collect::<String>() + "…";
                }
                Some((r, format!("{t}    {} × {}", rw(&r), rh(&r))))
            }
            Target::Monitor { rect, .. } => Some((rect, format!("Screen    {} × {}", rw(&rect), rh(&rect)))),
            Target::Region { rect, .. } => Some((rect, String::new())),
        }
    }

    unsafe fn pill(&self, dc: HDC, text: &str, x: i32, y: i32, below: bool, bounds: &RECT) {
        let mut t: Vec<u16> = text.encode_utf16().collect();
        let mut m = RECT::default();
        DrawTextW(dc, &mut t, &mut m, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX);
        let (px, py) = ((10.0 * self.scale) as i32, (5.0 * self.scale) as i32);
        let (bw, bh) = (rw(&m) + 2 * px, rh(&m) + 2 * py);
        let mut x = x.clamp(bounds.left + 4, (bounds.right - bw - 4).max(bounds.left + 4));
        let mut y = if below { y } else { y - bh };
        if y + bh > bounds.bottom - 4 {
            y = bounds.bottom - 4 - bh;
        }
        y = y.max(bounds.top + 4);
        x = x.max(bounds.left);
        let brush = CreateSolidBrush(rgb(24, 24, 27));
        let old_b = SelectObject(dc, brush.into());
        let old_p = SelectObject(dc, GetStockObject(NULL_PEN));
        let rad = (12.0 * self.scale) as i32;
        let _ = RoundRect(dc, x, y, x + bw + 1, y + bh + 1, rad, rad);
        SelectObject(dc, old_b);
        SelectObject(dc, old_p);
        let _ = DeleteObject(brush.into());
        let mut r = RECT { left: x + px, top: y + py, right: x + bw - px + 2, bottom: y + bh - py + 2 };
        SetTextColor(dc, rgb(250, 250, 250));
        DrawTextW(dc, &mut t, &mut r, DT_SINGLELINE | DT_NOPREFIX);
    }

    unsafe fn render(&self) {
        let dc = self.back.dc;
        let _ = BitBlt(dc, 0, 0, self.vw, self.vh, Some(self.dim.dc), 0, 0, SRCCOPY);
        SetBkMode(dc, TRANSPARENT);
        let old_font = SelectObject(dc, self.font.into());
        let off = |r: &RECT| RECT { left: r.left - self.vx, top: r.top - self.vy, right: r.right - self.vx, bottom: r.bottom - self.vy };
        let cur_mon = self.monitor_at(self.cursor).map(|m| off(&m.rect)).unwrap_or(RECT { left: 0, top: 0, right: self.vw, bottom: self.vh });

        if let Some((sel, label)) = self.selection() {
            let r = util::intersect(&off(&sel), &RECT { left: 0, top: 0, right: self.vw, bottom: self.vh });
            let _ = BitBlt(dc, r.left, r.top, rw(&r), rh(&r), Some(self.bright.dc), r.left, r.top, SRCCOPY);
            let t = (2.0 * self.scale).round().max(2.0) as i32;
            let b = CreateSolidBrush(rgb(ACCENT.0, ACCENT.1, ACCENT.2));
            for s in [
                RECT { left: r.left, top: r.top, right: r.right, bottom: r.top + t },
                RECT { left: r.left, top: r.bottom - t, right: r.right, bottom: r.bottom },
                RECT { left: r.left, top: r.top, right: r.left + t, bottom: r.bottom },
                RECT { left: r.right - t, top: r.top, right: r.right, bottom: r.bottom },
            ] {
                FillRect(dc, &s, b);
            }
            let _ = DeleteObject(b.into());
            let gap = (8.0 * self.scale) as i32;
            let label_mon = self.monitor_at(POINT { x: sel.left.max(cur_mon.left + self.vx), y: sel.bottom - 1 }).map(|m| off(&m.rect)).unwrap_or(cur_mon);
            if r.bottom + gap + (40.0 * self.scale) as i32 <= label_mon.bottom {
                self.pill(dc, &label, r.left, r.bottom + gap, true, &label_mon);
            } else {
                self.pill(dc, &label, r.left + gap, r.bottom - gap, false, &label_mon);
            }
        }

        if !self.dragging {
            let hint = "Drag an area   ·   Click a window or screen   ·   Esc";
            let mut t: Vec<u16> = hint.encode_utf16().collect();
            let mut m = RECT::default();
            DrawTextW(dc, &mut t, &mut m, DT_CALCRECT | DT_SINGLELINE);
            let cx = (cur_mon.left + cur_mon.right) / 2 - rw(&m) / 2 - (10.0 * self.scale) as i32;
            self.pill(dc, hint, cx, cur_mon.top + (16.0 * self.scale) as i32, true, &cur_mon);
        }
        SelectObject(dc, old_font);
    }
}

impl Drop for Pick {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.font.into());
        }
    }
}

thread_local! {
    static STATE: RefCell<Option<Pick>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Pick) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok().and_then(|mut s| s.as_mut().map(f)))
}

fn lparam_point(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xffff) as u16 as i16 as i32, ((lp.0 >> 16) & 0xffff) as u16 as i16 as i32)
}

enum Act {
    None,
    Redraw,
    Capture,
    Done,
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let act = match msg {
        WM_SETCURSOR => {
            if let Ok(c) = LoadCursorW(None, IDC_CROSS) {
                SetCursor(Some(c));
            }
            return LRESULT(1);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            with(|p| {
                p.render();
                let _ = BitBlt(dc, 0, 0, p.vw, p.vh, Some(p.back.dc), 0, 0, SRCCOPY);
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_MOUSEMOVE => with(|p| {
            let (x, y) = lparam_point(lp);
            p.cursor = POINT { x: x + p.vx, y: y + p.vy };
            if let Some(d) = p.down {
                let t = (4.0 * p.scale) as i32;
                if (d.x - p.cursor.x).abs() > t || (d.y - p.cursor.y).abs() > t {
                    p.dragging = true;
                }
            }
            Act::Redraw
        })
        .unwrap_or(Act::None),
        WM_LBUTTONDOWN => with(|p| {
            let (x, y) = lparam_point(lp);
            p.cursor = POINT { x: x + p.vx, y: y + p.vy };
            p.down = Some(p.cursor);
            p.dragging = false;
            Act::Capture
        })
        .unwrap_or(Act::None),
        WM_LBUTTONUP => with(|p| {
            if p.down.is_none() {
                return Act::None;
            }
            if let Some(r) = p.drag_rect() {
                if rw(&r) >= 16 && rh(&r) >= 16 {
                    p.result = Some(Target::region(r));
                    return Act::Done;
                }
                p.down = None;
                p.dragging = false;
                return Act::Redraw;
            }
            p.result = p.hover(p.cursor);
            Act::Done
        })
        .unwrap_or(Act::None),
        WM_RBUTTONUP => with(|p| {
            if p.dragging {
                p.down = None;
                p.dragging = false;
                Act::Redraw
            } else {
                Act::Done
            }
        })
        .unwrap_or(Act::None),
        WM_KEYDOWN => {
            let vk = VIRTUAL_KEY(wp.0 as u16);
            with(|p| match vk {
                VK_ESCAPE if p.dragging => {
                    p.down = None;
                    p.dragging = false;
                    Act::Redraw
                }
                VK_ESCAPE => Act::Done,
                VK_RETURN | VK_SPACE => {
                    p.result = p.monitor_at(p.cursor).map(Target::monitor);
                    Act::Done
                }
                _ => Act::None,
            })
            .unwrap_or(Act::None)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    };
    match act {
        Act::None => {}
        Act::Redraw => {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::Capture => {
            SetCapture(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::Done => {
            let _ = ReleaseCapture();
            let _ = DestroyWindow(hwnd);
        }
    }
    LRESULT(0)
}

/// Shows the overlay and blocks until the user picks something (None = cancelled).
pub fn pick() -> Option<Target> {
    unsafe {
        let p = Pick::new();
        let (vx, vy, vw, vh) = (p.vx, p.vy, p.vw, p.vh);
        STATE.with(|s| *s.borrow_mut() = Some(p));

        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let class = w!("ScreenRecPicker");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class,
            w!("Screen Rec"),
            WS_POPUP,
            vx,
            vy,
            vw,
            vh,
            None,
            None,
            Some(hinst),
            None,
        )
        .ok()?;
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let p = STATE.with(|s| s.borrow_mut().take());
        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
        p.and_then(|p| p.result)
    }
}

/// Test path: render the overlay as it would look with the cursor at (x, y)
/// (dragging from `from` if given) into a BMP, without showing anything.
pub fn shot(path: &str, x: i32, y: i32, from: Option<(i32, i32)>) -> String {
    unsafe {
        let mut p = Pick::new();
        p.cursor = POINT { x, y };
        if let Some((fx, fy)) = from {
            p.down = Some(POINT { x: fx, y: fy });
            p.dragging = true;
        }
        p.render();
        let _ = p.back.save_bmp(path);
        let pick = match p.drag_rect() {
            Some(r) => Some(Target::region(r)),
            None => p.hover(p.cursor),
        };
        format!("{} windows, {} monitors, virtual {}x{} at {},{}; pick = {:?}", p.wins.len(), p.mons.len(), p.vw, p.vh, p.vx, p.vy, pick)
    }
}
