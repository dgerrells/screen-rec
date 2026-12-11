//! X11: root screenshots, EWMH window list, RandR monitors, and the capture loop
//! (MIT-SHM GetImage when available, cursor composited from XFixes).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

use super::encode::{EncoderThread, Frame, Stats};
use super::{Rect, Target, WinInfo};

pub fn connect() -> Result<(RustConnection, Window, i32, i32), String> {
    let (conn, n) = x11rb::connect(None).map_err(|e| format!("X11: {e}"))?;
    let s = &conn.setup().roots[n];
    let (root, w, h) = (s.root, s.width_in_pixels as i32, s.height_in_pixels as i32);
    Ok((conn, root, w, h))
}

fn atom(c: &RustConnection, name: &str) -> Atom {
    c.intern_atom(false, name.as_bytes()).ok().and_then(|r| r.reply().ok()).map(|r| r.atom).unwrap_or(0)
}

fn prop32(c: &RustConnection, w: Window, a: Atom) -> Vec<u32> {
    c.get_property(false, w, a, AtomEnum::ANY, 0, 4096)
        .ok()
        .and_then(|r| r.reply().ok())
        .and_then(|r| r.value32().map(|v| v.collect()))
        .unwrap_or_default()
}

fn title(c: &RustConnection, w: Window) -> String {
    for name in ["_NET_WM_NAME", "WM_NAME"] {
        let a = atom(c, name);
        if let Some(r) = c.get_property(false, w, a, AtomEnum::ANY, 0, 1024).ok().and_then(|r| r.reply().ok()) {
            if !r.value.is_empty() {
                return String::from_utf8_lossy(&r.value).to_string();
            }
        }
    }
    String::new()
}

/// Window's on-screen rect including its WM frame.
pub fn window_rect(c: &RustConnection, root: Window, w: Window) -> Option<Rect> {
    let g = c.get_geometry(w).ok()?.reply().ok()?;
    let t = c.translate_coordinates(w, root, 0, 0).ok()?.reply().ok()?;
    let ext = prop32(c, w, atom(c, "_NET_FRAME_EXTENTS"));
    let (l, r, top, b) = if ext.len() == 4 { (ext[0] as i32, ext[1] as i32, ext[2] as i32, ext[3] as i32) } else { (0, 0, 0, 0) };
    Some(Rect { x: t.dst_x as i32 - l, y: t.dst_y as i32 - top, w: g.width as i32 + l + r, h: g.height as i32 + top + b })
}

/// Visible top-level windows, front to back.
pub fn windows(c: &RustConnection, root: Window) -> Vec<WinInfo> {
    let mut list = prop32(c, root, atom(c, "_NET_CLIENT_LIST_STACKING"));
    if list.is_empty() {
        list = c.query_tree(root).ok().and_then(|r| r.reply().ok()).map(|r| r.children).unwrap_or_default();
    }
    let wtype = atom(c, "_NET_WM_WINDOW_TYPE");
    let skip: Vec<Atom> = ["_NET_WM_WINDOW_TYPE_DOCK", "_NET_WM_WINDOW_TYPE_DESKTOP"].iter().map(|n| atom(c, n)).collect();
    let state = atom(c, "_NET_WM_STATE");
    let hidden = atom(c, "_NET_WM_STATE_HIDDEN");
    let mut out = Vec::new();
    for &w in list.iter().rev() {
        let Some(a) = c.get_window_attributes(w).ok().and_then(|r| r.reply().ok()) else { continue };
        if a.map_state != MapState::VIEWABLE || a.override_redirect {
            continue;
        }
        if prop32(c, w, wtype).iter().any(|t| skip.contains(t)) || prop32(c, w, state).contains(&hidden) {
            continue;
        }
        let Some(rect) = window_rect(c, root, w) else { continue };
        if rect.w < 8 || rect.h < 8 {
            continue;
        }
        out.push(WinInfo { id: w, rect, title: title(c, w) });
    }
    out
}

pub fn monitors(c: &RustConnection, root: Window, rw: i32, rh: i32) -> Vec<Rect> {
    let mons: Vec<Rect> = c
        .randr_get_monitors(root, true)
        .ok()
        .and_then(|r| r.reply().ok())
        .map(|r| r.monitors.iter().map(|m| Rect { x: m.x as i32, y: m.y as i32, w: m.width as i32, h: m.height as i32 }).collect())
        .unwrap_or_default();
    if mons.is_empty() {
        vec![Rect { x: 0, y: 0, w: rw, h: rh }]
    } else {
        mons
    }
}

/// Grabs a rect of the root window as BGRA (alpha forced to 255). Parts off-screen are black.
pub struct Grabber {
    root: Window,
    rw: i32,
    rh: i32,
    shm: Option<(u32, *mut u8, usize)>,
    cursor: bool,
}

impl Grabber {
    pub fn new(c: &RustConnection, root: Window, rw: i32, rh: i32, max_bytes: usize) -> Grabber {
        let cursor = c.xfixes_query_version(5, 0).ok().and_then(|r| r.reply().ok()).is_some();
        let shm = (|| unsafe {
            c.shm_query_version().ok()?.reply().ok()?;
            let id = libc::shmget(libc::IPC_PRIVATE, max_bytes, libc::IPC_CREAT | 0o600);
            if id < 0 {
                return None;
            }
            let p = libc::shmat(id, std::ptr::null(), 0);
            libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut());
            if p as isize == -1 {
                return None;
            }
            let seg = c.generate_id().ok()?;
            c.shm_attach(seg, id as u32, false).ok()?.check().ok()?;
            Some((seg, p as *mut u8, max_bytes))
        })();
        Grabber { root, rw, rh, shm, cursor }
    }

    pub fn grab(&self, c: &RustConnection, want: Rect, out: &mut [u8]) -> Result<(), String> {
        out.fill(0);
        let r = want.intersect(&Rect { x: 0, y: 0, w: self.rw, h: self.rh });
        if r.w <= 0 || r.h <= 0 {
            return Ok(());
        }
        let (ox, oy) = ((r.x - want.x) as usize, (r.y - want.y) as usize);
        let dst_stride = want.w as usize * 4;
        let row = r.w as usize * 4;
        let copy = |src: &[u8], out: &mut [u8]| {
            for y in 0..r.h as usize {
                let d = (oy + y) * dst_stride + ox * 4;
                out[d..d + row].copy_from_slice(&src[y * row..(y + 1) * row]);
            }
        };
        match self.shm {
            Some((seg, p, size)) if r.w as usize * r.h as usize * 4 <= size => {
                c.shm_get_image(self.root, r.x as i16, r.y as i16, r.w as u16, r.h as u16, !0, ImageFormat::Z_PIXMAP.into(), seg, 0)
                    .map_err(|e| e.to_string())?
                    .reply()
                    .map_err(|e| format!("XShmGetImage: {e}"))?;
                let src = unsafe { std::slice::from_raw_parts(p, r.w as usize * r.h as usize * 4) };
                copy(src, out);
            }
            _ => {
                let img = c
                    .get_image(ImageFormat::Z_PIXMAP, self.root, r.x as i16, r.y as i16, r.w as u16, r.h as u16, !0)
                    .map_err(|e| e.to_string())?
                    .reply()
                    .map_err(|e| format!("GetImage: {e}"))?;
                if img.data.len() < r.w as usize * r.h as usize * 4 {
                    return Err(format!("unsupported X visual (depth {})", img.depth));
                }
                copy(&img.data, out);
            }
        }
        for a in out.iter_mut().skip(3).step_by(4) {
            *a = 255;
        }
        if self.cursor {
            self.draw_cursor(c, want, out);
        }
        Ok(())
    }

    fn draw_cursor(&self, c: &RustConnection, at: Rect, out: &mut [u8]) {
        let Some(ci) = c.xfixes_get_cursor_image().ok().and_then(|r| r.reply().ok()) else { return };
        let (cx, cy) = (ci.x as i32 - ci.xhot as i32 - at.x, ci.y as i32 - ci.yhot as i32 - at.y);
        for y in 0..ci.height as i32 {
            let py = cy + y;
            if py < 0 || py >= at.h {
                continue;
            }
            for x in 0..ci.width as i32 {
                let px = cx + x;
                if px < 0 || px >= at.w {
                    continue;
                }
                let s = ci.cursor_image[(y * ci.width as i32 + x) as usize];
                let a = s >> 24;
                if a == 0 {
                    continue;
                }
                let i = ((py * at.w + px) * 4) as usize;
                // Premultiplied ARGB over BGRA.
                for (k, sh) in [(0usize, 0u32), (1, 8), (2, 16)] {
                    let sc = (s >> sh) & 0xff;
                    out[i + k] = (sc + out[i + k] as u32 * (255 - a) / 255).min(255) as u8;
                }
            }
        }
    }
}

/// Whole-root screenshot as 0x00RRGGBB.
pub fn screenshot(c: &RustConnection, root: Window, rw: i32, rh: i32) -> Result<Vec<u32>, String> {
    let g = Grabber { root, rw, rh, shm: None, cursor: false };
    let mut buf = vec![0u8; (rw * rh * 4) as usize];
    g.grab(c, Rect { x: 0, y: 0, w: rw, h: rh }, &mut buf)?;
    Ok(buf.chunks_exact(4).map(|p| (p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32).collect())
}

/// Records until `stop` (or `max_seconds`, or the window goes away).
pub fn record(target: Target, fps: u32, out: std::path::PathBuf, stop: &AtomicBool, max_seconds: Option<f64>, ready: impl FnOnce()) -> Result<Stats, String> {
    let (c, root, rw, rh) = connect()?;
    let start_rect = match &target {
        Target::Region(r) | Target::Screen(r) => *r,
        Target::Window { rect, .. } => *rect,
    };
    let w = (start_rect.w.max(2) & !1) as u32;
    let h = (start_rect.h.max(2) & !1) as u32;
    let grab = Grabber::new(&c, root, rw, rh, (w * h * 4) as usize);
    let mut enc = EncoderThread::spawn(out, w, h, fps);
    ready();

    let dur = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
    let t0 = Instant::now();
    let mut n: u32 = 0;
    let mut err = None;
    loop {
        let rect = match &target {
            Target::Window { id, .. } => match window_rect(&c, root, *id) {
                Some(r) => Rect { x: r.x, y: r.y, w: w as i32, h: h as i32 },
                None => break,
            },
            _ => Rect { x: start_rect.x, y: start_rect.y, w: w as i32, h: h as i32 },
        };
        let mut buf = vec![0u8; (w * h * 4) as usize];
        if let Err(e) = grab.grab(&c, rect, &mut buf) {
            err = Some(e);
            break;
        }
        if !enc.push(Frame { bgra: buf, t: t0.elapsed() }) {
            break;
        }
        if stop.load(Ordering::SeqCst) || max_seconds.is_some_and(|m| t0.elapsed().as_secs_f64() >= m) {
            break;
        }
        n += 1;
        let deadline = t0 + dur * n;
        let now = Instant::now();
        if deadline > now {
            std::thread::sleep(deadline - now);
        } else if now - deadline > dur * 2 {
            n = ((now - t0).as_secs_f64() / dur.as_secs_f64()) as u32;
        }
    }
    let stats = enc.finish();
    if let Some(e) = err {
        return Err(e);
    }
    stats
}
