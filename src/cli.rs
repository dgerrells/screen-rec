//! Command line shared by every platform. No arguments = the normal picker UI.

use std::path::PathBuf;

pub const DEFAULT_FPS: u32 = 60;

#[derive(Debug, Clone)]
pub enum Pick {
    /// x, y, w, h in screen pixels.
    Region(i32, i32, i32, i32),
    /// First window whose title contains this (case-insensitive).
    Window(String),
    Screen,
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // shot commands only exist on some platforms
pub enum Cmd {
    Gui,
    Record { pick: Pick, seconds: f64, hud: bool },
    Stop,
    PickerShot { path: String, x: i32, y: i32, from: Option<(i32, i32)> },
    HudShot { path: String },
}

#[derive(Debug, Clone)]
pub struct Args {
    pub cmd: Cmd,
    pub fps: u32,
    pub out: Option<PathBuf>,
}

pub const USAGE: &str = "\
ScreenRec                      pick an area/window/screen and record
ScreenRec --stop               stop a running recording
ScreenRec --region x,y,w,h | --window TITLE | --screen
          [--seconds 5] [--fps 60] [--out FILE.mp4] [--hud]";

pub fn parse(args: &[String]) -> Result<Args, String> {
    if args.is_empty() {
        return Ok(Args { cmd: Cmd::Gui, fps: DEFAULT_FPS, out: None });
    }
    let mut pick = None;
    let mut seconds = 5.0;
    let mut fps = DEFAULT_FPS;
    let mut out = None;
    let mut hud = false;
    let mut i = 0;
    let val = |i: usize| args.get(i).cloned().ok_or_else(|| format!("missing value after {}", args[i - 1]));
    let num = |s: Option<&String>| -> Result<i32, String> {
        s.ok_or("missing number")?.parse::<i32>().map_err(|_| "bad number".to_string())
    };
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Err(USAGE.into()),
            "--region" => {
                i += 1;
                let v: Vec<i32> = val(i)?.split(',').filter_map(|s| s.trim().parse().ok()).collect();
                if v.len() != 4 {
                    return Err("--region x,y,w,h".into());
                }
                pick = Some(Pick::Region(v[0], v[1], v[2], v[3]));
            }
            "--window" => {
                i += 1;
                pick = Some(Pick::Window(val(i)?));
            }
            "--screen" => pick = Some(Pick::Screen),
            "--seconds" => {
                i += 1;
                seconds = val(i)?.parse().map_err(|_| "bad --seconds")?;
            }
            "--fps" => {
                i += 1;
                fps = val(i)?.parse().map_err(|_| "bad --fps")?;
            }
            "--out" => {
                i += 1;
                out = Some(PathBuf::from(val(i)?));
            }
            "--hud" => hud = true,
            "--stop" => return Ok(Args { cmd: Cmd::Stop, fps, out }),
            "--picker-shot" => {
                // --picker-shot out x y [from_x from_y]
                let path = val(i + 1)?;
                let x = num(args.get(i + 2))?;
                let y = num(args.get(i + 3))?;
                let from = match (args.get(i + 4), args.get(i + 5)) {
                    (Some(a), Some(b)) => Some((num(Some(a))?, num(Some(b))?)),
                    _ => None,
                };
                return Ok(Args { cmd: Cmd::PickerShot { path, x, y, from }, fps, out });
            }
            "--hud-shot" => return Ok(Args { cmd: Cmd::HudShot { path: val(i + 1)? }, fps, out }),
            other => return Err(format!("unknown argument {other}\n\n{USAGE}")),
        }
        i += 1;
    }
    let pick = pick.ok_or_else(|| format!("give --region, --window or --screen\n\n{USAGE}"))?;
    Ok(Args { cmd: Cmd::Record { pick, seconds, hud }, fps: fps.clamp(1, 240), out })
}

/// "2026-12-10 14-03-22" in local time, for file names.
#[cfg(unix)]
pub fn timestamp() -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(
            "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

#[cfg(unix)]
/// `dir/<timestamp>.mp4`, numbered if that exists. Creates `dir`.
pub fn unique_mp4(dir: &std::path::Path, stamp: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    let mut p = dir.join(format!("{stamp}.mp4"));
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{stamp} ({n}).mp4"));
        n += 1;
    }
    Ok(p)
}
