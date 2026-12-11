#![cfg_attr(windows, windows_subsystem = "windows")]

mod cli;
#[cfg(unix)]
mod unix_stop;

#[cfg(windows)]
mod win;
#[cfg(windows)]
use win as platform;

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac as platform;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    // macOS passes -psn_... when launched from Finder on old systems.
    let raw: Vec<String> = raw.into_iter().filter(|a| !a.starts_with("-psn_")).collect();
    let args = match cli::parse(&raw) {
        Ok(a) => a,
        Err(e) => {
            platform::console();
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    if !matches!(args.cmd, cli::Cmd::Gui) {
        platform::console();
    }
    if let Err(e) = platform::run(args) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
