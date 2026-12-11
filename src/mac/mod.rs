//! macOS: translucent picker overlay, ScreenCaptureKit -> AVAssetWriter (hardware H.264),
//! a floating Stop pill plus a menu-bar Stop item.

mod capture;
mod hud;
mod picker;

use std::cell::RefCell;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::time::Instant;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_foundation::*;

use crate::cli::{self, Args, Cmd, Pick};
use crate::unix_stop;

/// Rects are in global "Quartz" points: origin top-left of the main display, y down.
#[derive(Clone, Copy, Debug)]
pub enum Target {
    Region { display: u32, rect: CGRect },
    Window { id: u32, rect: CGRect },
    Display { display: u32, rect: CGRect },
}

impl Target {
    pub fn rect(&self) -> CGRect {
        match *self {
            Target::Region { rect, .. } | Target::Window { rect, .. } | Target::Display { rect, .. } => rect,
        }
    }
}

enum Mode {
    Gui,
    Cli { pick: Pick, seconds: f64, hud: bool },
}

struct App {
    mode: Mode,
    fps: u32,
    out: PathBuf,
    started: Option<Instant>,
    stopping: bool,
    hud: Option<hud::Hud>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

pub fn console() {}

pub fn run(args: Args) -> Result<(), String> {
    let mode = match args.cmd {
        Cmd::Stop => {
            println!("stopped another recording: {}", unix_stop::signal_running());
            return Ok(());
        }
        Cmd::PickerShot { .. } | Cmd::HudShot { .. } => return Err("not available on macOS".into()),
        Cmd::Gui => {
            // Launching again while recording = stop.
            if unix_stop::signal_running() {
                return Ok(());
            }
            Mode::Gui
        }
        Cmd::Record { pick, seconds, hud } => Mode::Cli { pick, seconds, hud },
    };
    let out = match args.out {
        Some(p) => p,
        None => {
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
            cli::unique_mp4(&home.join("Movies").join("Recordings"), &cli::timestamp())?
        }
    };
    let mtm = MainThreadMarker::new().ok_or("must run on the main thread")?;
    APP.with(|a| *a.borrow_mut() = Some(App { mode, fps: args.fps, out, started: None, stopping: false, hud: None }));

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let delegate = AppDelegate::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    app.run();
    Ok(())
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "SRAppDelegate"]
    struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _n: &NSNotification) {
            begin(self.mtm());
        }

        /// The .app was opened again (Dock, Finder, Spotlight) while recording: stop.
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_reopen(&self, _app: &NSApplication, _visible: bool) -> bool {
            unix_stop::request();
            false
        }
    }
);

impl AppDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![Self::alloc(mtm), init] }
    }
}

fn is_gui() -> bool {
    APP.with(|a| matches!(a.borrow().as_ref().map(|a| &a.mode), Some(Mode::Gui)))
}

/// Ends the process: message box in the GUI, stderr on the command line.
fn fail(mtm: MainThreadMarker, msg: &str) -> ! {
    if is_gui() {
        alert(mtm, "ScreenRec", msg);
    } else {
        eprintln!("error: {msg}");
    }
    unix_stop::release();
    std::process::exit(1);
}

fn alert(mtm: MainThreadMarker, title: &str, text: &str) {
    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let a = NSAlert::new(mtm);
    a.setMessageText(&NSString::from_str(title));
    a.setInformativeText(&NSString::from_str(text));
    a.runModal();
}

fn begin(mtm: MainThreadMarker) {
    if !CGPreflightScreenCaptureAccess() {
        CGRequestScreenCaptureAccess();
        fail(
            mtm,
            "ScreenRec needs Screen Recording permission.\n\nTurn it on in System Settings › Privacy & Security › Screen Recording, then open ScreenRec again.",
        );
    }
    let pick = APP.with(|a| match &a.borrow().as_ref().unwrap().mode {
        Mode::Gui => None,
        Mode::Cli { pick, .. } => Some(pick.clone()),
    });
    match pick {
        None => picker::show(mtm, Box::new(move |t| match t {
            Some(t) => start_recording(mtm, t),
            None => std::process::exit(0),
        })),
        Some(p) => match cli_target(mtm, &p) {
            Ok(t) => start_recording(mtm, t),
            Err(e) => fail(mtm, &e),
        },
    }
}

fn cli_target(mtm: MainThreadMarker, p: &Pick) -> Result<Target, String> {
    let screens = picker::screens(mtm);
    let main = screens.first().ok_or("no display")?;
    Ok(match p {
        Pick::Screen => Target::Display { display: main.display, rect: main.quartz },
        Pick::Region(x, y, w, h) => {
            let r = CGRect::new(CGPoint::new(*x as f64, *y as f64), CGSize::new(*w as f64, *h as f64));
            picker::region_target(&screens, r).ok_or("region is not on a display")?
        }
        Pick::Window(t) => {
            let needle = t.to_lowercase();
            let w = picker::windows()
                .into_iter()
                .find(|w| w.name.to_lowercase().contains(&needle))
                .ok_or_else(|| format!("no window titled like {t:?}"))?;
            println!("window: {:?} {:?}", w.name, w.rect);
            Target::Window { id: w.id, rect: w.rect }
        }
    })
}

fn start_recording(mtm: MainThreadMarker, target: Target) {
    unix_stop::claim();
    let screens = picker::screens(mtm);
    let r = target.rect();
    let centre = CGPoint::new(r.origin.x + r.size.width / 2.0, r.origin.y + r.size.height / 2.0);
    let scale = screens
        .iter()
        .find(|s| picker::contains(&s.quartz, centre))
        .or(screens.first())
        .map(|s| s.scale)
        .unwrap_or(2.0);
    let (fps, out, show_hud) = APP.with(|a| {
        let a = a.borrow();
        let a = a.as_ref().unwrap();
        let hud = match a.mode {
            Mode::Gui => true,
            Mode::Cli { hud, .. } => hud,
        };
        (a.fps, a.out.clone(), hud)
    });
    capture::start(target, out, fps, scale);
    let h = if show_hud { Some(hud::Hud::show(mtm, target)) } else { None };
    APP.with(|a| {
        let mut a = a.borrow_mut();
        let a = a.as_mut().unwrap();
        a.started = Some(Instant::now());
        a.hud = h;
    });
    let block = RcBlock::new(move |_t: NonNull<NSTimer>| tick(mtm));
    unsafe {
        NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.1, true, &block);
    }
}

static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn tick(mtm: MainThreadMarker) {
    if DONE.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let st = capture::status();
    if let Some(e) = st.error {
        fail(mtm, &format!("Recording failed.\n\n{e}"));
    }
    if st.finished {
        DONE.store(true, std::sync::atomic::Ordering::SeqCst);
        finish(mtm, st);
        return;
    }
    let stop_now = APP.with(|a| {
        let mut a = a.borrow_mut();
        let a = a.as_mut().unwrap();
        if a.stopping {
            return false;
        }
        if let Some(h) = &a.hud {
            h.tick();
        }
        let over = match (&a.mode, a.started) {
            (Mode::Cli { seconds, hud: false, .. }, Some(s)) => s.elapsed().as_secs_f64() >= *seconds,
            _ => false,
        };
        if over || unix_stop::requested() || hud::clicked() || st.stream_stopped {
            a.stopping = true;
            if let Some(h) = a.hud.take() {
                h.close();
            }
            true
        } else {
            false
        }
    });
    if stop_now {
        capture::stop();
    }
}

fn finish(_mtm: MainThreadMarker, st: capture::Status) {
    unix_stop::release();
    let (gui, out, started) = APP.with(|a| {
        let a = a.borrow();
        let a = a.as_ref().unwrap();
        (matches!(a.mode, Mode::Gui), a.out.clone(), a.started)
    });
    if st.frames == 0 {
        let _ = std::fs::remove_file(&out);
        if !gui {
            eprintln!("error: no frames were captured");
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    if gui {
        let url = NSURL::fileURLWithPath(&NSString::from_str(&out.to_string_lossy()));
        let pb = NSPasteboard::generalPasteboard();
        pb.clearContents();
        let item: Retained<ProtocolObject<dyn NSPasteboardWriting>> = ProtocolObject::from_retained(url.clone());
        pb.writeObjects(&NSArray::from_retained_slice(&[item]));
        NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
        // Give Finder and the pasteboard a moment before the process goes away.
        let bye = RcBlock::new(|_t: NonNull<NSTimer>| std::process::exit(0));
        unsafe {
            NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.6, false, &bye);
        }
        return;
    } else {
        println!(
            "{} : {}x{} {} frames, {:.2}s wall",
            out.display(),
            st.width,
            st.height,
            st.frames,
            started.map(|s| s.elapsed().as_secs_f64()).unwrap_or(0.0)
        );
    }
    std::process::exit(0);
}
