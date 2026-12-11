mod hud;
mod picker;
mod record;
mod util;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow;

use crate::cli::{Args, Cmd, Pick};
use record::{Config, Target};

pub fn console() {
    util::attach_console();
}

pub fn run(args: Args) -> Result<(), String> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    match args.cmd {
        Cmd::Gui => {
            gui(args.fps);
            Ok(())
        }
        Cmd::Stop => {
            println!("stopped another recording: {}", hud::stop_other_instance());
            Ok(())
        }
        Cmd::PickerShot { path, x, y, from } => {
            println!("{}", picker::shot(&path, x, y, from));
            Ok(())
        }
        Cmd::HudShot { path } => {
            hud::shot(&path);
            Ok(())
        }
        Cmd::Record { pick, seconds, hud } => record_cli(pick, seconds, hud, args.fps, args.out),
    }
}

fn gui(fps: u32) {
    // Launching again while recording = stop.
    if hud::stop_other_instance() {
        return;
    }
    let Some(target) = picker::pick() else { return };
    if let Target::Window { hwnd } = target {
        unsafe {
            let _ = SetForegroundWindow(HWND(hwnd as *mut _));
        }
    }
    let out = match util::default_output() {
        Ok(p) => p,
        Err(e) => return util::msgbox(&e),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let rec = match record::start(Config { target, out, fps, max_seconds: None }, stop.clone()) {
        Ok(r) => r,
        Err(e) => return util::msgbox(&format!("Could not start recording.\n\n{e}")),
    };
    let rect = target.screen_rect();
    hud::run(rect, matches!(target, Target::Region { .. }), stop, rec.finished.clone());
    match rec.join() {
        Ok(s) if s.frames > 0 => {
            util::copy_file_to_clipboard(&s.path);
            util::reveal(&s.path);
        }
        Ok(s) => {
            let _ = std::fs::remove_file(&s.path);
        }
        Err(e) => util::msgbox(&format!("Recording failed.\n\n{e}")),
    }
}

fn record_cli(pick: Pick, seconds: f64, with_hud: bool, fps: u32, out: Option<std::path::PathBuf>) -> Result<(), String> {
    let target = match pick {
        Pick::Region(x, y, w, h) => Target::region(RECT { left: x, top: y, right: x + w, bottom: y + h }),
        Pick::Window(t) => {
            let h = util::find_window(&t).ok_or_else(|| format!("no window titled like {t:?}"))?;
            println!("window: {:?} {:?}", util::window_title(h), util::window_rect(h));
            Target::window(h)
        }
        Pick::Screen => Target::monitor(&util::monitors().into_iter().next().ok_or("no monitor")?),
    };
    let out = match out {
        Some(p) => p,
        None => util::default_output()?,
    };
    let stop = Arc::new(AtomicBool::new(false));
    let t = std::time::Instant::now();
    let max_seconds = if with_hud { None } else { Some(seconds) };
    let rec = record::start(Config { target, out, fps, max_seconds }, stop.clone())?;
    if with_hud {
        // Same as the GUI after picking: pill + frame until Stop / --stop / Ctrl+Alt+R.
        hud::run(target.screen_rect(), matches!(target, Target::Region { .. }), stop, rec.finished.clone());
    }
    let s = rec.join()?;
    println!(
        "{} : {}x{} {} frames ({} new from compositor) {:.2}s video, {:.2}s wall",
        s.path.display(),
        s.width,
        s.height,
        s.frames,
        s.new_frames,
        s.seconds,
        t.elapsed().as_secs_f64()
    );
    Ok(())
}
