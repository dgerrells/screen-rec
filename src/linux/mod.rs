//! Linux: X11 (direct capture, our own picker with window hover) or Wayland (the desktop's
//! screen-share dialog, then our area picker on a frozen frame). OpenH264 -> MP4 either way.

mod draw;
mod encode;
mod ui;
mod wayland;
mod x11;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use crate::cli::{self, Args, Cmd, Pick};
use crate::unix_stop;
use encode::Stats;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn intersect(&self, o: &Rect) -> Rect {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = (self.x + self.w).min(o.x + o.w);
        let y1 = (self.y + self.h).min(o.y + o.h);
        Rect { x: x0, y: y0, w: (x1 - x0).max(0), h: (y1 - y0).max(0) }
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

#[derive(Clone, Debug)]
pub struct WinInfo {
    pub id: u32,
    pub rect: Rect,
    pub title: String,
}

#[derive(Clone, Debug)]
pub enum Target {
    Region(Rect),
    Window { id: u32, rect: Rect, title: String },
    Screen(Rect),
}

impl Target {
    pub fn rect(&self) -> Rect {
        match self {
            Target::Region(r) | Target::Screen(r) => *r,
            Target::Window { rect, .. } => *rect,
        }
    }
}

// ---------------------------------------------------------------- picker scene

/// A frozen screenshot plus what can be picked on it, in the screenshot's pixel coordinates.
pub struct Scene {
    pub w: i32,
    pub h: i32,
    bright: Vec<u32>,
    dim: Vec<u32>,
    wins: Vec<WinInfo>,
    pub mons: Vec<Rect>,
    pub scale: f32,
    font: Option<draw::Font>,
}

#[derive(Default, Clone, Copy)]
pub struct PickState {
    pub cursor: (i32, i32),
    pub down: Option<(i32, i32)>,
    pub dragging: bool,
}

impl Scene {
    pub fn new(bright: Vec<u32>, w: i32, h: i32, wins: Vec<WinInfo>, mons: Vec<Rect>, scale: f32) -> Scene {
        let dim = bright
            .iter()
            .map(|p| {
                let d = |s: u32| (((p >> s) & 0xff) * 92 / 256) << s;
                d(16) | d(8) | d(0)
            })
            .collect();
        Scene { w, h, bright, dim, wins, mons, scale, font: draw::Font::load() }
    }

    fn monitor_at(&self, x: i32, y: i32) -> Rect {
        self.mons.iter().copied().find(|m| m.contains(x, y)).or(self.mons.first().copied()).unwrap_or(Rect { x: 0, y: 0, w: self.w, h: self.h })
    }

    pub fn hover(&self, st: &PickState) -> Target {
        let (x, y) = st.cursor;
        match self.wins.iter().find(|w| w.rect.contains(x, y)) {
            Some(w) => Target::Window { id: w.id, rect: w.rect, title: w.title.clone() },
            None => Target::Screen(self.monitor_at(x, y)),
        }
    }

    pub fn screen_at_cursor(&self, st: &PickState) -> Target {
        Target::Screen(self.monitor_at(st.cursor.0, st.cursor.1))
    }

    pub fn drag_rect(&self, st: &PickState) -> Option<Rect> {
        let (dx, dy) = st.down?;
        if !st.dragging {
            return None;
        }
        let (cx, cy) = st.cursor;
        Some(Rect { x: dx.min(cx), y: dy.min(cy), w: (dx - cx).abs() + 1, h: (dy - cy).abs() + 1 })
    }

    /// What releasing the mouse now would pick (None = drag too small).
    pub fn release(&self, st: &PickState) -> Option<Target> {
        match self.drag_rect(st) {
            Some(r) if r.w >= 16 && r.h >= 16 => {
                let m = self.monitor_at(r.x + r.w / 2, r.y + r.h / 2);
                Some(Target::Region(r.intersect(&m)))
            }
            Some(_) => None,
            None => Some(self.hover(st)),
        }
    }

    pub fn render(&self, st: &PickState, out: &mut [u32]) {
        out.copy_from_slice(&self.dim);
        let mut cv = draw::Canvas { px: out, w: self.w, h: self.h };
        let s = self.scale;
        let cur_mon = self.monitor_at(st.cursor.0, st.cursor.1);
        let sel = match self.drag_rect(st) {
            Some(r) => Some((r, format!("{} × {}", r.w, r.h))),
            None => Some(match self.hover(st) {
                Target::Window { rect, title, .. } => {
                    let mut t = title;
                    if t.chars().count() > 48 {
                        t = t.chars().take(47).collect::<String>() + "…";
                    }
                    (rect, if t.is_empty() { format!("{} × {}", rect.w, rect.h) } else { format!("{t}    {} × {}", rect.w, rect.h) })
                }
                Target::Screen(r) => (r, format!("Screen    {} × {}", r.w, r.h)),
                Target::Region(r) => (r, String::new()),
            }),
        };
        if let Some((r, label)) = sel {
            cv.copy_from(&self.bright, r);
            cv.frame(r.intersect(&Rect { x: 0, y: 0, w: self.w, h: self.h }), (2.0 * s).round().max(2.0) as i32, draw::ACCENT);
            let gap = (8.0 * s) as i32;
            let lm = self.monitor_at(r.x.max(cur_mon.x), r.y + r.h - 1);
            if r.y + r.h + gap + (40.0 * s) as i32 <= lm.y + lm.h {
                draw::pill(&mut cv, self.font.as_ref(), &label, r.x, r.y + r.h + gap, true, lm, s);
            } else {
                draw::pill(&mut cv, self.font.as_ref(), &label, r.x + gap, r.y + r.h - gap, false, lm, s);
            }
        }
        if !st.dragging {
            let hint = if self.wins.is_empty() {
                "Drag an area   ·   Click for the whole screen   ·   Esc"
            } else {
                "Drag an area   ·   Click a window or screen   ·   Esc"
            };
            let tw = self.font.as_ref().map(|f| f.measure(hint, 14.0 * s).0).unwrap_or(400);
            let x = cur_mon.x + cur_mon.w / 2 - tw / 2 - (10.0 * s) as i32;
            draw::pill(&mut cv, self.font.as_ref(), hint, x, cur_mon.y + (16.0 * s) as i32, true, cur_mon, s);
        }
    }
}

// ---------------------------------------------------------------- recording handle

pub struct Recording {
    pub stop: Arc<AtomicBool>,
    pub finished: Arc<AtomicBool>,
    join: Box<dyn FnOnce() -> Result<Stats, String> + Send>,
}

impl Recording {
    pub fn join(self) -> Result<Stats, String> {
        (self.join)()
    }
}

fn even(v: i32) -> u32 {
    (v.max(2) & !1) as u32
}

fn start_x11(target: Target, fps: u32, out: PathBuf, max_seconds: Option<f64>) -> Result<Recording, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<()>();
    let (s2, f2) = (stop.clone(), finished.clone());
    let h = std::thread::spawn(move || {
        let r = x11::record(target, fps, out, &s2, max_seconds, move || {
            let _ = tx.send(());
        });
        f2.store(true, Ordering::SeqCst);
        r
    });
    if rx.recv().is_err() {
        return Err(h.join().map_err(|_| "recorder crashed".to_string())?.err().unwrap_or_else(|| "recorder stopped".into()));
    }
    Ok(Recording { stop, finished, join: Box::new(move || h.join().map_err(|_| "recorder crashed".to_string())?) })
}

/// Starts encoding the PipeWire stream already running into `shared`.
fn start_wayland(shared: Arc<wayland::Shared>, pw: std::thread::JoinHandle<()>, crop: Rect, fps: u32, out: PathBuf) -> Recording {
    let enc = encode::EncoderThread::spawn(out, even(crop.w), even(crop.h), fps);
    *shared.sink.lock().unwrap() = Some(wayland::Sink { enc, crop, t0: std::time::Instant::now() });
    let stop = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    // Forward our stop flag to the PipeWire loop and report when it ends.
    let (s2, f2, sh2) = (stop.clone(), finished.clone(), shared.clone());
    std::thread::spawn(move || {
        while !s2.load(Ordering::SeqCst) && !sh2.ended.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        sh2.stop.store(true, Ordering::SeqCst);
        f2.store(true, Ordering::SeqCst);
    });
    let join = Box::new(move || {
        shared.stop.store(true, Ordering::SeqCst);
        let _ = pw.join();
        let sink = shared.sink.lock().unwrap().take();
        if let Some(e) = shared.error.lock().unwrap().take() {
            if let Some(s) = sink {
                let _ = s.enc.finish();
            }
            return Err(e);
        }
        sink.ok_or("no recording")?.enc.finish()
    });
    Recording { stop, finished, join }
}

// ---------------------------------------------------------------- entry

pub fn console() {}

fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var("XDG_SESSION_TYPE").map(|s| s == "wayland").unwrap_or(false)
}

fn default_out() -> Result<PathBuf, String> {
    let videos = std::process::Command::new("xdg-user-dir")
        .arg("VIDEOS")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty() && Path::new(s).is_dir())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())).join("Videos"));
    cli::unique_mp4(&videos.join("Recordings"), &cli::timestamp())
}

pub fn run(args: Args) -> Result<(), String> {
    let fps = args.fps;
    match args.cmd {
        Cmd::Stop => {
            println!("stopped another recording: {}", unix_stop::signal_running());
            Ok(())
        }
        Cmd::HudShot { path } => {
            let s = 1.5;
            let (w, h) = ((156.0 * s) as i32, (34.0 * s) as i32);
            let mut px = vec![0u32; (w * h) as usize];
            let font = draw::Font::load();
            draw::hud(&mut draw::Canvas { px: &mut px, w, h }, font.as_ref(), 72, s as f32);
            draw::save_png(&path, &px, w, h)
        }
        Cmd::PickerShot { path, x, y, from } => {
            let (c, root, rw, rh) = x11::connect()?;
            let shot = x11::screenshot(&c, root, rw, rh)?;
            let wins = x11::windows(&c, root);
            let mons = x11::monitors(&c, root, rw, rh);
            let n = (wins.len(), mons.len());
            let scene = Scene::new(shot, rw, rh, wins, mons, 1.0);
            let st = PickState { cursor: (x, y), down: from, dragging: from.is_some() };
            let mut px = vec![0u32; (rw * rh) as usize];
            scene.render(&st, &mut px);
            draw::save_png(&path, &px, rw, rh)?;
            println!("{} windows, {} monitors, {}x{}; pick = {:?}", n.0, n.1, rw, rh, scene.release(&st));
            Ok(())
        }
        Cmd::Gui => {
            if unix_stop::signal_running() {
                return Ok(());
            }
            let out = match args.out {
                Some(p) => p,
                None => default_out()?,
            };
            let r = if is_wayland() { gui_wayland(fps, out) } else { gui_x11(fps, out) };
            match r {
                Ok(Some(s)) if s.frames > 0 => {
                    reveal(&s.path);
                    Ok(())
                }
                Ok(Some(s)) => {
                    let _ = std::fs::remove_file(&s.path);
                    Ok(())
                }
                Ok(None) => Ok(()),
                Err(e) => {
                    notify_error(&e);
                    Err(e)
                }
            }
        }
        Cmd::Record { pick, seconds, hud } => {
            let out = match args.out {
                Some(p) => p,
                None => default_out()?,
            };
            let t = std::time::Instant::now();
            let s = if is_wayland() { cli_wayland(pick, seconds, hud, fps, out)? } else { cli_x11(pick, seconds, hud, fps, out)? };
            let Some(s) = s else { return Ok(()) };
            println!(
                "{} : {}x{} {} frames ({} dropped) {:.2}s video, {:.2}s wall",
                s.path.display(),
                s.width,
                s.height,
                s.frames,
                s.dropped,
                s.seconds,
                t.elapsed().as_secs_f64()
            );
            Ok(())
        }
    }
}

fn x11_scene() -> Result<Scene, String> {
    let (c, root, rw, rh) = x11::connect()?;
    let shot = x11::screenshot(&c, root, rw, rh)?;
    let wins = x11::windows(&c, root);
    let mons = x11::monitors(&c, root, rw, rh);
    Ok(Scene::new(shot, rw, rh, wins, mons, 1.0))
}

fn gui_x11(fps: u32, out: PathBuf) -> Result<Option<Stats>, String> {
    let scene = x11_scene()?;
    let mons = scene.mons.clone();
    unix_stop::claim();
    let r = ui::run(ui::Config {
        scene: Some(scene),
        target: None,
        x11: true,
        mons,
        screen_pos: None,
        start: Box::new(move |t| start_x11(t, fps, out.clone(), None)),
    });
    unix_stop::release();
    r
}

fn gui_wayland(fps: u32, out: PathBuf) -> Result<Option<Stats>, String> {
    let Some(portal) = wayland::open_portal()? else { return Ok(None) };
    let shared = Arc::new(wayland::Shared::default());
    let (fd, node, monitor, screen_pos) = (portal.fd.try_clone().map_err(|e| e.to_string())?, portal.node, portal.monitor, portal.position);
    let sh = shared.clone();
    let pw = std::thread::spawn(move || wayland::run_stream(fd, node, fps, sh));
    // Wait for the first frame.
    let t0 = std::time::Instant::now();
    let first = loop {
        if let Some(img) = shared.latest.lock().unwrap().take() {
            break img;
        }
        if let Some(e) = shared.error.lock().unwrap().take() {
            return Err(e);
        }
        if t0.elapsed().as_secs() > 5 {
            return Err("no frames came from the screen-share stream".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let full = Rect { x: 0, y: 0, w: first.w, h: first.h };
    let scene = if monitor {
        let px = first.bgra.chunks_exact(4).map(|p| (p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32).collect();
        Some(Scene::new(px, first.w, first.h, Vec::new(), vec![full], 1.0))
    } else {
        None
    };
    unix_stop::claim();
    let mut pw = Some(pw);
    let r = ui::run(ui::Config {
        scene,
        target: if monitor { None } else { Some(Target::Screen(full)) },
        x11: false,
        mons: vec![],
        screen_pos,
        start: Box::new(move |t| {
            let crop = t.rect().intersect(&full);
            Ok(start_wayland(shared.clone(), pw.take().ok_or("already started")?, crop, fps, out.clone()))
        }),
    });
    unix_stop::release();
    drop(portal);
    r
}

fn cli_x11(pick: Pick, seconds: f64, hud: bool, fps: u32, out: PathBuf) -> Result<Option<Stats>, String> {
    let (c, root, rw, rh) = x11::connect()?;
    let mons = x11::monitors(&c, root, rw, rh);
    let target = match pick {
        Pick::Region(x, y, w, h) => Target::Region(Rect { x, y, w, h }.intersect(&Rect { x: 0, y: 0, w: rw, h: rh })),
        Pick::Screen => Target::Screen(mons[0]),
        Pick::Window(t) => {
            let needle = t.to_lowercase();
            let w = x11::windows(&c, root)
                .into_iter()
                .find(|w| w.title.to_lowercase().contains(&needle))
                .ok_or_else(|| format!("no window titled like {t:?}"))?;
            println!("window: {:?} {:?}", w.title, w.rect);
            Target::Window { id: w.id, rect: w.rect, title: w.title }
        }
    };
    if !hud {
        unix_stop::claim();
        let rec = start_x11(target, fps, out, Some(seconds))?;
        // Ctrl+C / --stop end it early.
        while !rec.finished.load(Ordering::SeqCst) {
            if unix_stop::requested() {
                rec.stop.store(true, Ordering::SeqCst);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        unix_stop::release();
        return rec.join().map(Some);
    }
    unix_stop::claim();
    let r = ui::run(ui::Config { scene: None, target: Some(target), x11: true, mons, screen_pos: None, start: Box::new(move |t| start_x11(t, fps, out.clone(), None)) });
    unix_stop::release();
    r
}

fn cli_wayland(pick: Pick, seconds: f64, hud: bool, fps: u32, out: PathBuf) -> Result<Option<Stats>, String> {
    if let Pick::Window(_) = pick {
        return Err("on Wayland, windows are chosen in the system dialog: use --screen and pick the window there".into());
    }
    let Some(portal) = wayland::open_portal()? else { return Ok(None) };
    let shared = Arc::new(wayland::Shared::default());
    let fd = portal.fd.try_clone().map_err(|e| e.to_string())?;
    let sh = shared.clone();
    let pw = std::thread::spawn(move || wayland::run_stream(fd, portal.node, fps, sh));
    let t0 = std::time::Instant::now();
    let (w, h) = loop {
        if let Some(img) = shared.latest.lock().unwrap().as_ref() {
            break (img.w, img.h);
        }
        if let Some(e) = shared.error.lock().unwrap().take() {
            return Err(e);
        }
        if t0.elapsed().as_secs() > 5 {
            return Err("no frames came from the screen-share stream".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let full = Rect { x: 0, y: 0, w, h };
    let crop = match pick {
        Pick::Region(x, y, rw, rh) => Rect { x, y, w: rw, h: rh }.intersect(&full),
        _ => full,
    };
    unix_stop::claim();
    let rec = start_wayland(shared, pw, crop, fps, out);
    let t = std::time::Instant::now();
    if hud {
        let mut rec = Some(rec);
        let r = ui::run(ui::Config { scene: None, target: Some(Target::Screen(full)), x11: false, mons: vec![], screen_pos: None, start: Box::new(move |_| rec.take().ok_or("already started".into())) });
        unix_stop::release();
        return r;
    }
    while !rec.finished.load(Ordering::SeqCst) && t.elapsed().as_secs_f64() < seconds {
        if unix_stop::requested() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    rec.stop.store(true, Ordering::SeqCst);
    unix_stop::release();
    rec.join().map(Some)
}

// ---------------------------------------------------------------- after recording

fn file_uri(p: &Path) -> String {
    let mut s = String::from("file://");
    for b in p.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => s.push(b as char),
            _ => s.push_str(&format!("%{b:02X}")),
        }
    }
    s
}

fn have(cmd: &str) -> bool {
    std::process::Command::new("sh").args(["-c", &format!("command -v {cmd}")]).output().map(|o| o.status.success()).unwrap_or(false)
}

/// Shows the file selected in the file manager and puts it on the clipboard where possible.
fn reveal(path: &Path) {
    use std::process::{Command, Stdio};
    let uri = file_uri(path);
    if is_wayland() && have("wl-copy") {
        let _ = Command::new("wl-copy").args(["-t", "text/uri-list", &uri]).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    } else if have("xclip") {
        if let Ok(mut c) = Command::new("xclip").args(["-selection", "clipboard", "-t", "text/uri-list"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
            use std::io::Write;
            if let Some(mut i) = c.stdin.take() {
                let _ = i.write_all(uri.as_bytes());
            }
        }
    }
    let shown = Command::new("dbus-send")
        .args([
            "--session",
            "--dest=org.freedesktop.FileManager1",
            "--type=method_call",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1.ShowItems",
            &format!("array:string:{uri}"),
            "string:",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !shown {
        if let Some(dir) = path.parent() {
            let _ = Command::new("xdg-open").arg(dir).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        }
    }
}

fn notify_error(e: &str) {
    let _ = std::process::Command::new("notify-send").args(["ScreenRec", e]).status();
}
