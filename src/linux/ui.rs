//! One winit event loop: optional picker overlay, then the recording pill until Stop.
//! X11: override-redirect windows we place ourselves (keyboard grabbed for Esc).
//! Wayland: a fullscreen window on the shared screen; the pill is a small normal window.

use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::platform::x11::WindowAttributesExtX11;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{CursorIcon, Fullscreen, Window, WindowId, WindowLevel};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, GrabStatus};
use x11rb::protocol::Event as XEvent;
use x11rb::rust_connection::RustConnection;

use super::draw;
use super::encode::Stats;
use super::{PickState, Rect, Recording, Scene, Target};
use crate::unix_stop;

pub struct Config {
    /// Picker to show first; None = go straight to recording `target`.
    pub scene: Option<Scene>,
    pub target: Option<Target>,
    pub x11: bool,
    /// X11 monitors, to keep the pill on the target's screen.
    pub mons: Vec<Rect>,
    /// Wayland: logical position of the shared screen, to put the picker on it.
    pub screen_pos: Option<(i32, i32)>,
    pub start: Box<dyn FnMut(Target) -> Result<Recording, String>>,
}

type Surf = softbuffer::Surface<Rc<Window>, Rc<Window>>;

struct Win {
    window: Rc<Window>,
    surface: Surf,
}

impl Win {
    fn new(el: &ActiveEventLoop, attrs: winit::window::WindowAttributes) -> Result<Win, String> {
        let window = Rc::new(el.create_window(attrs).map_err(|e| e.to_string())?);
        let ctx = softbuffer::Context::new(window.clone()).map_err(|e| e.to_string())?;
        let surface = softbuffer::Surface::new(&ctx, window.clone()).map_err(|e| e.to_string())?;
        Ok(Win { window, surface })
    }

    fn present(&mut self, paint: impl FnOnce(&mut [u32], i32, i32)) {
        let sz = self.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(sz.width), NonZeroU32::new(sz.height)) else { return };
        if self.surface.resize(w, h).is_err() {
            return;
        }
        if let Ok(mut buf) = self.surface.buffer_mut() {
            paint(&mut buf, sz.width as i32, sz.height as i32);
            let _ = buf.present();
        }
    }
}

/// Keyboard grab for the override-redirect picker on X11 (it never gets WM focus).
struct XGrab {
    conn: RustConnection,
    grabbed: bool,
    esc: Vec<u8>,
    enter: Vec<u8>,
}

impl XGrab {
    fn new() -> Option<XGrab> {
        let (conn, _) = x11rb::connect(None).ok()?;
        let setup = conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let map = conn.get_keyboard_mapping(min, max - min + 1).ok()?.reply().ok()?;
        let per = map.keysyms_per_keycode as usize;
        let codes = |syms: &[u32]| -> Vec<u8> {
            (0..=(max - min) as usize).filter(|i| map.keysyms[i * per..(i + 1) * per].iter().any(|s| syms.contains(s))).map(|i| min + i as u8).collect()
        };
        let esc = codes(&[0xff1b]);
        let enter = codes(&[0xff0d, 0xff8d, 0x20]);
        Some(XGrab { conn, grabbed: false, esc, enter })
    }

    fn try_grab(&mut self, w: &Window) {
        if self.grabbed {
            return;
        }
        let xid = match w.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Xlib(h)) => h.window as u32,
            Ok(RawWindowHandle::Xcb(h)) => h.window.get(),
            _ => return,
        };
        if let Ok(Ok(r)) = self.conn.grab_keyboard(true, xid, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC).map(|c| c.reply()) {
            self.grabbed = r.status == GrabStatus::SUCCESS;
        }
    }

    /// Returns Some(true) for Esc, Some(false) for Enter/Space.
    fn poll(&self) -> Option<bool> {
        let mut out = None;
        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            if let XEvent::KeyPress(k) = ev {
                if self.esc.contains(&k.detail) {
                    out = Some(true);
                } else if self.enter.contains(&k.detail) {
                    out = Some(false);
                }
            }
        }
        out
    }

    fn release(&mut self) {
        if self.grabbed {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
            let _ = self.conn.flush();
            self.grabbed = false;
        }
    }
}

enum Phase {
    Start,
    Picking { win: Win, st: PickState, grab: Option<XGrab> },
    Recording { win: Win, rec: Recording, start: Instant, stop_x: i32, scale: f32 },
    Done,
}

struct App {
    cfg: Config,
    phase: Phase,
    result: Result<Option<Stats>, String>,
    font: Option<draw::Font>,
    frame: Vec<u32>,
    last_paint: Instant,
    /// Pill: cursor x, and whether the press began on Stop.
    hud_x: f64,
    press_stop: bool,
}

pub fn run(cfg: Config) -> Result<Option<Stats>, String> {
    let el = EventLoop::new().map_err(|e| format!("display: {e}"))?;
    let mut app = App { cfg, phase: Phase::Start, result: Ok(None), font: draw::Font::load(), frame: Vec::new(), last_paint: Instant::now(), hud_x: 0.0, press_stop: false };
    el.run_app(&mut app).map_err(|e| e.to_string())?;
    app.result
}

impl App {
    fn fail(&mut self, el: &ActiveEventLoop, e: String) {
        self.result = Err(e);
        self.phase = Phase::Done;
        el.exit();
    }

    fn open_picker(&mut self, el: &ActiveEventLoop) -> Result<(), String> {
        let scene = self.cfg.scene.as_ref().unwrap();
        let mut attrs = Window::default_attributes().with_title("ScreenRec").with_decorations(false);
        if self.cfg.x11 {
            attrs = attrs
                .with_override_redirect(true)
                .with_position(PhysicalPosition::new(0, 0))
                .with_inner_size(PhysicalSize::new(scene.w as u32, scene.h as u32))
                .with_window_level(WindowLevel::AlwaysOnTop);
        } else {
            let mon = self.cfg.screen_pos.and_then(|(x, y)| {
                el.available_monitors().find(|m| {
                    let p = m.position().to_logical::<i32>(m.scale_factor());
                    p.x == x && p.y == y
                })
            });
            attrs = attrs.with_fullscreen(Some(Fullscreen::Borderless(mon)));
        }
        let win = Win::new(el, attrs)?;
        win.window.set_cursor(CursorIcon::Crosshair);
        win.window.focus_window();
        let grab = if self.cfg.x11 { XGrab::new() } else { None };
        let mut st = PickState::default();
        if self.cfg.x11 {
            if let Some(g) = &grab {
                if let Ok(Ok(p)) = g.conn.query_pointer(g.conn.setup().roots[0].root).map(|c| c.reply()) {
                    st.cursor = (p.root_x as i32, p.root_y as i32);
                }
            }
        }
        win.window.request_redraw();
        self.phase = Phase::Picking { win, st, grab };
        Ok(())
    }

    fn begin_recording(&mut self, el: &ActiveEventLoop, t: Target) {
        // Make sure the overlay is gone before the first frame is grabbed.
        if let Phase::Picking { grab: Some(g), .. } = &mut self.phase {
            g.release();
        }
        self.phase = Phase::Start;
        if self.cfg.x11 {
            std::thread::sleep(Duration::from_millis(120));
        }
        let rec = match (self.cfg.start)(t.clone()) {
            Ok(r) => r,
            Err(e) => return self.fail(el, e),
        };
        let scale = el.primary_monitor().map(|m| m.scale_factor() as f32).unwrap_or(1.0).max(1.0);
        let (w, h) = ((156.0 * scale) as u32, (34.0 * scale) as u32);
        let mut attrs = Window::default_attributes().with_title("ScreenRec").with_decorations(false).with_resizable(false);
        if self.cfg.x11 {
            let r = t.rect();
            let mon = self.cfg.mons.iter().copied().find(|m| m.contains(r.x + r.w / 2, r.y + r.h / 2)).unwrap_or(r);
            let gap = (10.0 * scale) as i32;
            let x = (r.x + r.w / 2 - w as i32 / 2).clamp(mon.x, mon.x + mon.w - w as i32);
            let y = if r.y + r.h + gap + h as i32 <= mon.y + mon.h {
                r.y + r.h + gap
            } else if r.y - gap - h as i32 >= mon.y {
                r.y - gap - h as i32
            } else {
                mon.y + mon.h - h as i32 - gap * 4
            };
            attrs = attrs
                .with_override_redirect(true)
                .with_position(PhysicalPosition::new(x, y))
                .with_inner_size(PhysicalSize::new(w, h))
                .with_window_level(WindowLevel::AlwaysOnTop);
        } else {
            attrs = attrs.with_inner_size(LogicalSize::new(156.0, 34.0)).with_window_level(WindowLevel::AlwaysOnTop);
        }
        match Win::new(el, attrs) {
            Ok(win) => {
                win.window.set_cursor(CursorIcon::Pointer);
                win.window.request_redraw();
                self.phase = Phase::Recording { win, rec, start: Instant::now(), stop_x: (84.0 * scale) as i32, scale };
            }
            Err(e) => {
                rec.stop.store(true, Ordering::SeqCst);
                let _ = rec.join();
                self.fail(el, e);
            }
        }
    }

    fn stop(&mut self, el: &ActiveEventLoop) {
        if let Phase::Recording { rec, win, .. } = std::mem::replace(&mut self.phase, Phase::Done) {
            win.window.set_visible(false);
            rec.stop.store(true, Ordering::SeqCst);
            self.result = rec.join().map(Some);
        }
        el.exit();
    }

    fn cancel(&mut self, el: &ActiveEventLoop) {
        if let Phase::Picking { grab: Some(g), .. } = &mut self.phase {
            g.release();
        }
        self.phase = Phase::Done;
        el.exit();
    }

    /// Window pixels -> scene pixels (they differ on Wayland when the frame is scaled).
    fn to_scene(&self, win: &Win, x: f64, y: f64) -> (i32, i32) {
        let scene = self.cfg.scene.as_ref().unwrap();
        let sz = win.window.inner_size();
        let sx = scene.w as f64 / sz.width.max(1) as f64;
        let sy = scene.h as f64 / sz.height.max(1) as f64;
        ((x * sx) as i32, (y * sy) as i32)
    }

    fn picked(&mut self, el: &ActiveEventLoop, t: Option<Target>) {
        match t {
            Some(t) => self.begin_recording(el, t),
            None => self.cancel(el),
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if !matches!(self.phase, Phase::Start) {
            return;
        }
        if self.cfg.scene.is_some() {
            if let Err(e) = self.open_picker(el) {
                self.fail(el, e);
            }
        } else if let Some(t) = self.cfg.target.clone() {
            self.begin_recording(el, t);
        } else {
            self.cancel(el);
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, ev: WindowEvent) {
        match ev {
            WindowEvent::CloseRequested => match self.phase {
                Phase::Recording { .. } => self.stop(el),
                _ => self.cancel(el),
            },
            WindowEvent::RedrawRequested => {
                let font = self.font.as_ref();
                match &mut self.phase {
                    Phase::Picking { win, st, .. } => {
                        let scene = self.cfg.scene.as_ref().unwrap();
                        if self.frame.len() != (scene.w * scene.h) as usize {
                            self.frame = vec![0; (scene.w * scene.h) as usize];
                        }
                        scene.render(st, &mut self.frame);
                        let (fw, fh, frame) = (scene.w, scene.h, &self.frame);
                        win.present(|buf, w, h| {
                            if w == fw && h == fh {
                                buf.copy_from_slice(frame);
                            } else {
                                for y in 0..h {
                                    let sy = (y as i64 * fh as i64 / h as i64) as i32;
                                    for x in 0..w {
                                        let sx = (x as i64 * fw as i64 / w as i64) as i32;
                                        buf[(y * w + x) as usize] = frame[(sy * fw + sx) as usize];
                                    }
                                }
                            }
                        });
                    }
                    Phase::Recording { win, start, scale, stop_x, .. } => {
                        let secs = start.elapsed().as_secs();
                        let _ = scale;
                        let mut sx = *stop_x;
                        win.present(|buf, w, h| {
                            let mut cv = draw::Canvas { px: buf, w, h };
                            sx = draw::hud(&mut cv, font, secs, h as f32 / 34.0);
                        });
                        *stop_x = sx;
                    }
                    _ => {}
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Phase::Picking { win, .. } = &self.phase {
                    let p = self.to_scene(win, position.x, position.y);
                    if let Phase::Picking { win, st, .. } = &mut self.phase {
                        st.cursor = p;
                        if let Some(d) = st.down {
                            if (d.0 - p.0).abs() > 4 || (d.1 - p.1).abs() > 4 {
                                st.dragging = true;
                            }
                        }
                        win.window.request_redraw();
                    }
                }
                if let Phase::Recording { .. } = &self.phase {
                    self.hud_x = position.x;
                }
            }
            WindowEvent::MouseInput { state, button, .. } => match (&mut self.phase, button, state) {
                (Phase::Picking { st, .. }, MouseButton::Left, ElementState::Pressed) => {
                    st.down = Some(st.cursor);
                    st.dragging = false;
                }
                (Phase::Picking { st, win, .. }, MouseButton::Left, ElementState::Released) => {
                    if st.down.is_none() {
                        return;
                    }
                    let scene = self.cfg.scene.as_ref().unwrap();
                    match scene.release(st) {
                        Some(t) => self.picked(el, Some(t)),
                        None => {
                            st.down = None;
                            st.dragging = false;
                            win.window.request_redraw();
                        }
                    }
                }
                (Phase::Picking { st, win, .. }, MouseButton::Right, ElementState::Released) => {
                    if st.dragging {
                        st.down = None;
                        st.dragging = false;
                        win.window.request_redraw();
                    } else {
                        self.cancel(el);
                    }
                }
                (Phase::Recording { win, stop_x, .. }, MouseButton::Left, ElementState::Pressed) => {
                    // The timer half drags the pill (where the desktop allows); Stop stops on release.
                    self.press_stop = self.hud_x >= *stop_x as f64 || self.cfg.x11;
                    if !self.press_stop {
                        let _ = win.window.drag_window();
                    }
                }
                (Phase::Recording { .. }, MouseButton::Left, ElementState::Released) => {
                    if self.press_stop {
                        self.stop(el);
                    }
                }
                _ => {}
            },
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                if let Phase::Picking { st, win, .. } = &mut self.phase {
                    match event.logical_key {
                        Key::Named(NamedKey::Escape) => {
                            if st.dragging {
                                st.down = None;
                                st.dragging = false;
                                win.window.request_redraw();
                            } else {
                                self.cancel(el);
                            }
                        }
                        Key::Named(NamedKey::Enter) | Key::Named(NamedKey::Space) => {
                            let t = self.cfg.scene.as_ref().unwrap().screen_at_cursor(st);
                            self.picked(el, Some(t));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        match &mut self.phase {
            Phase::Picking { win, grab: Some(g), st } => {
                g.try_grab(&win.window);
                match g.poll() {
                    Some(true) => {
                        if st.dragging {
                            st.down = None;
                            st.dragging = false;
                            win.window.request_redraw();
                        } else {
                            self.cancel(el);
                            return;
                        }
                    }
                    Some(false) => {
                        let t = self.cfg.scene.as_ref().unwrap().screen_at_cursor(st);
                        self.picked(el, Some(t));
                        return;
                    }
                    None => {}
                }
                el.set_control_flow(ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(30)));
            }
            Phase::Recording { win, rec, .. } => {
                if unix_stop::requested() || rec.finished.load(Ordering::SeqCst) {
                    self.stop(el);
                    return;
                }
                if self.last_paint.elapsed() >= Duration::from_millis(500) {
                    self.last_paint = Instant::now();
                    win.window.request_redraw();
                }
                el.set_control_flow(ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(100)));
            }
            _ => {}
        }
    }
}
