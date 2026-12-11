#![windows_subsystem = "windows"]

mod hud;
mod picker;
mod record;
mod util;

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow;

use record::{Config, Target};

const FPS: u32 = 60;

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        gui();
    } else {
        util::attach_console();
        if let Err(e) = cli(&args) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}

fn gui() {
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
    let rec = match record::start(Config { target, out, fps: FPS, max_seconds: None }, stop.clone()) {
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

fn cli(args: &[String]) -> Result<(), String> {
    let mut target = None;
    let mut seconds = 5.0;
    let mut fps = FPS;
    let mut out: Option<PathBuf> = None;
    let mut with_hud = false;
    let mut i = 0;
    let arg = |i: usize| args.get(i).cloned().ok_or_else(|| format!("missing value after {}", args[i - 1]));
    while i < args.len() {
        match args[i].as_str() {
            "--region" => {
                i += 1;
                let v: Vec<i32> = arg(i)?.split(',').filter_map(|s| s.trim().parse().ok()).collect();
                if v.len() != 4 {
                    return Err("--region x,y,w,h".into());
                }
                target = Some(Target::region(RECT { left: v[0], top: v[1], right: v[0] + v[2], bottom: v[1] + v[3] }));
            }
            "--window" => {
                i += 1;
                let t = arg(i)?;
                let h = util::find_window(&t).ok_or_else(|| format!("no window titled like {t:?}"))?;
                println!("window: {:?} {:?}", util::window_title(h), util::window_rect(h));
                target = Some(Target::window(h));
            }
            "--screen" => {
                let m = util::monitors().into_iter().next().ok_or("no monitor")?;
                target = Some(Target::monitor(&m));
            }
            "--seconds" => {
                i += 1;
                seconds = arg(i)?.parse().map_err(|_| "bad --seconds")?;
            }
            "--fps" => {
                i += 1;
                fps = arg(i)?.parse().map_err(|_| "bad --fps")?;
            }
            "--out" => {
                i += 1;
                out = Some(PathBuf::from(arg(i)?));
            }
            "--picker-shot" => {
                // --picker-shot out.bmp x y [from_x from_y]
                let n: Vec<i32> = args[i + 2..].iter().filter_map(|s| s.parse().ok()).collect();
                let from = if n.len() >= 4 { Some((n[2], n[3])) } else { None };
                println!("{}", picker::shot(&args[i + 1], n[0], n[1], from));
                return Ok(());
            }
            "--hud-shot" => {
                hud::shot(&args[i + 1]);
                return Ok(());
            }
            "--stop" => {
                println!("stopped another recording: {}", hud::stop_other_instance());
                return Ok(());
            }
            "--hud" => with_hud = true,
            other => return Err(format!("unknown argument {other}")),
        }
        i += 1;
    }
    let target = target.ok_or("give --region, --window or --screen")?;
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
