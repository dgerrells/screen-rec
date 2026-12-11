//! One transparent overlay window per screen over the live desktop: dims everything,
//! the hovered window (or dragged area) shows through with a blue border and its size.

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_core_foundation::{CFRetained, CFString, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGWindowListCopyWindowInfo, CGWindowListOption};
use objc2_core_graphics::{kCGWindowBounds, kCGWindowLayer, kCGWindowName, kCGWindowNumber, kCGWindowOwnerName, kCGWindowOwnerPID};
use objc2_foundation::*;

use super::Target;

pub struct ScreenInfo {
    pub display: u32,
    /// Global top-left-origin points.
    pub quartz: CGRect,
    pub scale: f64,
}

pub struct WinInfo {
    pub id: u32,
    pub rect: CGRect,
    pub name: String,
}

pub fn contains(r: &CGRect, p: CGPoint) -> bool {
    p.x >= r.origin.x && p.y >= r.origin.y && p.x < r.origin.x + r.size.width && p.y < r.origin.y + r.size.height
}

fn intersect(a: &CGRect, b: &CGRect) -> CGRect {
    let x0 = a.origin.x.max(b.origin.x);
    let y0 = a.origin.y.max(b.origin.y);
    let x1 = (a.origin.x + a.size.width).min(b.origin.x + b.size.width);
    let y1 = (a.origin.y + a.size.height).min(b.origin.y + b.size.height);
    CGRect::new(CGPoint::new(x0, y0), CGSize::new((x1 - x0).max(0.0), (y1 - y0).max(0.0)))
}

fn primary_height(mtm: MainThreadMarker) -> f64 {
    NSScreen::screens(mtm).firstObject().map(|s| s.frame().size.height).unwrap_or(0.0)
}

pub fn screens(mtm: MainThreadMarker) -> Vec<ScreenInfo> {
    let ph = primary_height(mtm);
    NSScreen::screens(mtm)
        .iter()
        .map(|s| {
            let f = s.frame();
            let display = s
                .deviceDescription()
                .objectForKey(ns_string!("NSScreenNumber"))
                .and_then(|v| v.downcast::<NSNumber>().ok())
                .map(|n| n.unsignedIntValue())
                .unwrap_or(0);
            ScreenInfo {
                display,
                quartz: CGRect::new(CGPoint::new(f.origin.x, ph - f.origin.y - f.size.height), f.size),
                scale: s.backingScaleFactor(),
            }
        })
        .collect()
}

fn ns(k: &CFString) -> &NSString {
    unsafe { &*(k as *const CFString as *const NSString) }
}

/// Normal app windows on screen, front to back, excluding our own.
pub fn windows() -> Vec<WinInfo> {
    let opts = CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let Some(arr) = CGWindowListCopyWindowInfo(opts, 0) else { return Vec::new() };
    let arr: &NSArray<NSDictionary<NSString, AnyObject>> = unsafe { &*(CFRetained::as_ptr(&arr).as_ptr() as *const _) };
    let me = std::process::id() as isize;
    let mut out = Vec::new();
    for d in arr.iter() {
        let get = |k: &CFString| d.objectForKey(ns(k));
        let int = |k: &CFString| get(k).and_then(|v| v.downcast::<NSNumber>().ok()).map(|n| n.integerValue());
        let text = |k: &CFString| get(k).and_then(|v| v.downcast::<NSString>().ok()).map(|s| s.to_string()).unwrap_or_default();
        unsafe {
            if int(kCGWindowLayer) != Some(0) || int(kCGWindowOwnerPID) == Some(me) {
                continue;
            }
            let Some(b) = get(kCGWindowBounds).and_then(|v| v.downcast::<NSDictionary>().ok()) else { continue };
            let b: Retained<NSDictionary<NSString, AnyObject>> = Retained::cast_unchecked(b);
            let f = |k: &NSString| b.objectForKey(k).and_then(|v| v.downcast::<NSNumber>().ok()).map(|n| n.doubleValue()).unwrap_or(0.0);
            let rect = CGRect::new(
                CGPoint::new(f(ns_string!("X")), f(ns_string!("Y"))),
                CGSize::new(f(ns_string!("Width")), f(ns_string!("Height"))),
            );
            if rect.size.width < 8.0 || rect.size.height < 8.0 {
                continue;
            }
            let title = text(kCGWindowName);
            let owner = text(kCGWindowOwnerName);
            let name = if title.is_empty() { owner } else if owner.is_empty() { title } else { format!("{owner} — {title}") };
            out.push(WinInfo { id: int(kCGWindowNumber).unwrap_or(0) as u32, rect, name });
        }
    }
    out
}

pub fn region_target(screens: &[ScreenInfo], r: CGRect) -> Option<Target> {
    let c = CGPoint::new(r.origin.x + r.size.width / 2.0, r.origin.y + r.size.height / 2.0);
    let s = screens.iter().find(|s| contains(&s.quartz, c))?;
    Some(Target::Region { display: s.display, rect: intersect(&r, &s.quartz) })
}

struct Pick {
    screens: Vec<ScreenInfo>,
    wins: Vec<WinInfo>,
    cursor: CGPoint,
    down: Option<CGPoint>,
    dragging: bool,
    windows: Vec<Retained<NSWindow>>,
    views: Vec<Retained<PickView>>,
    done: Option<Box<dyn FnOnce(Option<Target>)>>,
}

thread_local! {
    static PICK: RefCell<Option<Pick>> = const { RefCell::new(None) };
}

impl Pick {
    fn screen_at(&self, p: CGPoint) -> Option<&ScreenInfo> {
        self.screens.iter().find(|s| contains(&s.quartz, p)).or(self.screens.first())
    }

    fn hover(&self, p: CGPoint) -> Option<Target> {
        if let Some(w) = self.wins.iter().find(|w| contains(&w.rect, p)) {
            return Some(Target::Window { id: w.id, rect: w.rect });
        }
        self.screen_at(p).map(|s| Target::Display { display: s.display, rect: s.quartz })
    }

    fn drag_rect(&self) -> Option<CGRect> {
        let d = self.down?;
        if !self.dragging {
            return None;
        }
        let c = self.cursor;
        Some(CGRect::new(
            CGPoint::new(d.x.min(c.x), d.y.min(c.y)),
            CGSize::new((d.x - c.x).abs(), (d.y - c.y).abs()),
        ))
    }

    fn selection(&self) -> Option<(CGRect, String)> {
        let scale = self.screen_at(self.cursor).map(|s| s.scale).unwrap_or(1.0);
        let px = |r: &CGRect| format!("{} × {}", (r.size.width * scale).round(), (r.size.height * scale).round());
        if let Some(r) = self.drag_rect() {
            return Some((r, px(&r)));
        }
        match self.hover(self.cursor)? {
            Target::Window { id, rect } => {
                let mut name = self.wins.iter().find(|w| w.id == id).map(|w| w.name.clone()).unwrap_or_default();
                if name.chars().count() > 48 {
                    name = name.chars().take(47).collect::<String>() + "…";
                }
                Some((rect, format!("{name}    {}", px(&rect))))
            }
            Target::Display { rect, .. } => Some((rect, format!("Screen    {}", px(&rect)))),
            Target::Region { rect, .. } => Some((rect, px(&rect))),
        }
    }
}

pub struct ViewIvars {
    screen: usize,
}

define_class!(
    #[unsafe(super(NSWindow))]
    #[thread_kind = MainThreadOnly]
    #[name = "SRPickWindow"]
    struct PickWindow;

    impl PickWindow {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool {
            true
        }
    }
);

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "SRPickView"]
    #[ivars = ViewIvars]
    struct PickView;

    impl PickView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _e: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let idx = self.ivars().screen;
            PICK.with(|p| {
                if let Ok(p) = p.try_borrow() {
                    if let Some(p) = p.as_ref() {
                        draw(self, p, idx);
                    }
                }
            });
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, _e: &NSEvent) {
            moved(self.mtm());
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, _e: &NSEvent) {
            moved(self.mtm());
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _e: &NSEvent) {
            let mtm = self.mtm();
            with(|p| {
                p.cursor = mouse(mtm);
                p.down = Some(p.cursor);
                p.dragging = false;
            });
            redraw();
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _e: &NSEvent) {
            let mtm = self.mtm();
            let res = with(|p| {
                p.cursor = mouse(mtm);
                p.down?;
                if let Some(r) = p.drag_rect() {
                    if r.size.width >= 8.0 && r.size.height >= 8.0 {
                        return Some(region_target(&p.screens, r));
                    }
                    p.down = None;
                    p.dragging = false;
                    return None;
                }
                Some(p.hover(p.cursor))
            })
            .flatten();
            match res {
                Some(t) => finish(t),
                None => redraw(),
            }
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, _e: &NSEvent) {
            cancel_or_quit();
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, e: &NSEvent) {
            match e.keyCode() {
                53 => cancel_or_quit(),
                36 | 49 | 76 => {
                    let t = with(|p| p.screen_at(p.cursor).map(|s| Target::Display { display: s.display, rect: s.quartz })).flatten();
                    finish(t);
                }
                _ => {}
            }
        }
    }
);

impl PickView {
    fn new(mtm: MainThreadMarker, frame: NSRect, screen: usize) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ViewIvars { screen });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

fn with<R>(f: impl FnOnce(&mut Pick) -> R) -> Option<R> {
    PICK.with(|p| p.try_borrow_mut().ok().and_then(|mut p| p.as_mut().map(f)))
}

fn redraw() {
    PICK.with(|p| {
        if let Ok(p) = p.try_borrow() {
            if let Some(p) = p.as_ref() {
                for v in &p.views {
                    v.setNeedsDisplay(true);
                }
            }
        }
    });
}

/// Mouse position in global top-left-origin points.
fn mouse(mtm: MainThreadMarker) -> CGPoint {
    let m = NSEvent::mouseLocation();
    CGPoint::new(m.x, primary_height(mtm) - m.y)
}

fn moved(mtm: MainThreadMarker) {
    with(|p| {
        p.cursor = mouse(mtm);
        if let Some(d) = p.down {
            if (d.x - p.cursor.x).abs() > 3.0 || (d.y - p.cursor.y).abs() > 3.0 {
                p.dragging = true;
            }
        }
    });
    NSCursor::crosshairCursor().set();
    redraw();
}

fn cancel_or_quit() {
    let was_dragging = with(|p| {
        let d = p.dragging;
        p.down = None;
        p.dragging = false;
        d
    })
    .unwrap_or(false);
    if was_dragging {
        redraw();
    } else {
        finish(None);
    }
}

fn finish(t: Option<Target>) {
    let Some(p) = PICK.with(|p| p.borrow_mut().take()) else { return };
    for w in &p.windows {
        w.orderOut(None);
    }
    NSCursor::arrowCursor().set();
    if let Some(done) = p.done {
        done(t);
    }
}

/// Quartz-global rect -> the view's own coordinates (origin bottom-left).
fn to_view(r: &CGRect, s: &ScreenInfo) -> NSRect {
    NSRect::new(
        NSPoint::new(r.origin.x - s.quartz.origin.x, s.quartz.size.height - (r.origin.y - s.quartz.origin.y) - r.size.height),
        r.size,
    )
}

fn pill(text: &str, x: f64, y_top: f64, bounds: NSRect, below: bool) {
    unsafe {
        let font = NSFont::systemFontOfSize_weight(13.0, NSFontWeightSemibold);
        let attrs = NSDictionary::<NSAttributedStringKey, AnyObject>::from_retained_objects(
            &[NSFontAttributeName, NSForegroundColorAttributeName],
            &[font.into(), NSColor::colorWithWhite_alpha(0.98, 1.0).into()],
        );
        let s = NSString::from_str(text);
        let size = s.sizeWithAttributes(Some(&attrs));
        let (pw, ph) = (size.width + 20.0, size.height + 10.0);
        let x = x.clamp(bounds.origin.x + 4.0, (bounds.size.width - pw - 4.0).max(4.0));
        // y_top is a view y (bottom-left origin) where the pill's top (below=true) or bottom goes.
        let mut y = if below { y_top - ph } else { y_top };
        y = y.clamp(4.0, (bounds.size.height - ph - 4.0).max(4.0));
        let r = NSRect::new(NSPoint::new(x, y), NSSize::new(pw, ph));
        NSColor::colorWithSRGBRed_green_blue_alpha(0.094, 0.094, 0.106, 0.96).setFill();
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(r, 7.0, 7.0).fill();
        s.drawAtPoint_withAttributes(NSPoint::new(x + 10.0, y + 5.0), Some(&attrs));
    }
}

fn draw(view: &PickView, p: &Pick, idx: usize) {
    let Some(s) = p.screens.get(idx) else { return };
    let bounds = view.bounds();
    NSColor::colorWithWhite_alpha(0.0, 0.45).setFill();
    NSRectFillUsingOperation(bounds, NSCompositingOperation::Copy);
    if let Some((sel, label)) = p.selection() {
        let vis = intersect(&sel, &s.quartz);
        if vis.size.width > 0.0 && vis.size.height > 0.0 {
            let r = to_view(&vis, s);
            NSRectFillUsingOperation(r, NSCompositingOperation::Clear);
            NSColor::colorWithSRGBRed_green_blue_alpha(0.30, 0.60, 1.0, 1.0).setStroke();
            let path = NSBezierPath::bezierPathWithRect(NSRect::new(
                NSPoint::new(r.origin.x + 1.0, r.origin.y + 1.0),
                NSSize::new(r.size.width - 2.0, r.size.height - 2.0),
            ));
            path.setLineWidth(2.0);
            path.stroke();
            // Label under the selection on the screen holding its bottom-left corner, else inside.
            let corner = CGPoint::new(sel.origin.x.max(s.quartz.origin.x), sel.origin.y + sel.size.height - 1.0);
            if contains(&s.quartz, corner) || p.screens.len() == 1 {
                let full = to_view(&sel, s);
                if full.origin.y - 40.0 > 0.0 {
                    pill(&label, full.origin.x, full.origin.y - 8.0, bounds, true);
                } else {
                    pill(&label, full.origin.x + 8.0, full.origin.y + 8.0, bounds, false);
                }
            }
        }
    }
    let on_this = p.screen_at(p.cursor).map(|c| c.display == s.display).unwrap_or(false);
    if !p.dragging && on_this {
        let hint = "Drag an area   ·   Click a window or screen   ·   Esc";
        let w_est = 380.0;
        pill(hint, bounds.size.width / 2.0 - w_est / 2.0, bounds.size.height - 36.0, bounds, true);
    }
}

/// Shows the overlay; `done` gets the pick (None = cancelled).
pub fn show(mtm: MainThreadMarker, done: Box<dyn FnOnce(Option<Target>)>) {
    let infos = screens(mtm);
    let wins = windows();
    let ph = primary_height(mtm);
    let mut windows_v = Vec::new();
    let mut views = Vec::new();
    for (i, s) in infos.iter().enumerate() {
        let frame = NSRect::new(NSPoint::new(s.quartz.origin.x, ph - s.quartz.origin.y - s.quartz.size.height), s.quartz.size);
        let w: Retained<PickWindow> = unsafe {
            msg_send![
                PickWindow::alloc(mtm),
                initWithContentRect: frame,
                styleMask: NSWindowStyleMask::Borderless,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
        let w: Retained<NSWindow> = Retained::into_super(w);
        unsafe { w.setReleasedWhenClosed(false) };
        w.setLevel(NSScreenSaverWindowLevel);
        w.setOpaque(false);
        w.setBackgroundColor(Some(&NSColor::clearColor()));
        w.setHasShadow(false);
        w.setIgnoresMouseEvents(false);
        w.setAcceptsMouseMovedEvents(true);
        w.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary,
        );
        w.setFrame_display(frame, false);
        let v = PickView::new(mtm, NSRect::new(NSPoint::new(0.0, 0.0), frame.size), i);
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::new(NSPoint::new(0.0, 0.0), frame.size),
                NSTrackingAreaOptions::MouseMoved | NSTrackingAreaOptions::ActiveAlways | NSTrackingAreaOptions::InVisibleRect,
                Some(&v),
                None,
            )
        };
        v.addTrackingArea(&area);
        w.setContentView(Some(&v));
        w.makeFirstResponder(Some(&v));
        windows_v.push(w);
        views.push(v);
    }
    let cursor = mouse(mtm);
    PICK.with(|p| {
        *p.borrow_mut() = Some(Pick { screens: infos, wins, cursor, down: None, dragging: false, windows: windows_v, views, done: Some(done) })
    });
    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    PICK.with(|p| {
        if let Some(p) = p.borrow().as_ref() {
            for w in &p.windows {
                w.orderFrontRegardless();
            }
            // Keyboard goes to the screen under the mouse.
            let i = p.screens.iter().position(|s| contains(&s.quartz, p.cursor)).unwrap_or(0);
            if let Some(w) = p.windows.get(i) {
                w.makeKeyAndOrderFront(None);
            }
        }
    });
    NSCursor::crosshairCursor().set();
}
