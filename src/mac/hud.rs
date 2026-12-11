//! While recording: a floating "● 0:12 | ■ Stop" pill near the target, a red frame around
//! regions, and a "■ 0:12" item in the menu bar. Our windows are excluded from the capture.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_core_foundation::CGRect;
use objc2_foundation::*;

use super::Target;

static CLICKED: AtomicBool = AtomicBool::new(false);

pub fn clicked() -> bool {
    CLICKED.load(Ordering::SeqCst)
}

pub struct DrawIvars {
    /// 0 = pill, 1 = region frame.
    kind: u8,
    start: Instant,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "SRHudView"]
    #[ivars = DrawIvars]
    struct HudView;

    impl HudView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _e: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _e: &NSEvent) {
            if self.ivars().kind == 0 {
                CLICKED.store(true, Ordering::SeqCst);
            }
        }

        #[unsafe(method(stopClicked:))]
        fn stop_clicked(&self, _sender: Option<&AnyObject>) {
            CLICKED.store(true, Ordering::SeqCst);
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let b = self.bounds();
            if self.ivars().kind == 1 {
                NSColor::colorWithSRGBRed_green_blue_alpha(0.94, 0.27, 0.27, 1.0).setStroke();
                let p = NSBezierPath::bezierPathWithRect(NSRect::new(
                    NSPoint::new(1.0, 1.0),
                    NSSize::new(b.size.width - 2.0, b.size.height - 2.0),
                ));
                p.setLineWidth(2.0);
                p.stroke();
                return;
            }
            draw_pill(b, self.ivars().start);
        }
    }
);

impl HudView {
    fn new(mtm: MainThreadMarker, frame: NSRect, kind: u8, start: Instant) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DrawIvars { kind, start });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

fn elapsed(start: Instant) -> String {
    let s = start.elapsed().as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

fn draw_pill(b: NSRect, start: Instant) {
    unsafe {
        NSColor::colorWithSRGBRed_green_blue_alpha(0.094, 0.094, 0.106, 0.97).setFill();
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(b, b.size.height / 2.0, b.size.height / 2.0).fill();
        let cy = b.size.height / 2.0;
        NSColor::colorWithSRGBRed_green_blue_alpha(0.94, 0.27, 0.27, 1.0).setFill();
        NSBezierPath::bezierPathWithOvalInRect(NSRect::new(NSPoint::new(12.0, cy - 5.0), NSSize::new(10.0, 10.0))).fill();
        let font = NSFont::monospacedDigitSystemFontOfSize_weight(13.0, NSFontWeightSemibold);
        let attrs = NSDictionary::<NSAttributedStringKey, AnyObject>::from_retained_objects(
            &[NSFontAttributeName, NSForegroundColorAttributeName],
            &[font.into(), NSColor::colorWithWhite_alpha(0.98, 1.0).into()],
        );
        let t = NSString::from_str(&elapsed(start));
        let th = t.sizeWithAttributes(Some(&attrs)).height;
        t.drawAtPoint_withAttributes(NSPoint::new(30.0, cy - th / 2.0), Some(&attrs));
        NSColor::colorWithWhite_alpha(0.3, 1.0).setFill();
        NSRectFill(NSRect::new(NSPoint::new(80.0, 8.0), NSSize::new(1.0, b.size.height - 16.0)));
        NSColor::colorWithWhite_alpha(0.98, 1.0).setFill();
        NSRectFill(NSRect::new(NSPoint::new(92.0, cy - 4.0), NSSize::new(8.0, 8.0)));
        let s = NSString::from_str("Stop");
        s.drawAtPoint_withAttributes(NSPoint::new(106.0, cy - th / 2.0), Some(&attrs));
    }
}

pub struct Hud {
    pill: Retained<NSPanel>,
    view: Retained<HudView>,
    frame: Option<Retained<NSWindow>>,
    status: Retained<NSStatusItem>,
    start: Instant,
    mtm: MainThreadMarker,
}

fn floating_window(mtm: MainThreadMarker, frame: NSRect, mask: NSWindowStyleMask) -> Retained<NSPanel> {
    let w: Retained<NSPanel> = unsafe {
        msg_send![
            NSPanel::alloc(mtm),
            initWithContentRect: frame,
            styleMask: mask,
            backing: NSBackingStoreType::Buffered,
            defer: false
        ]
    };
    unsafe { w.setReleasedWhenClosed(false) };
    w.setLevel(NSStatusWindowLevel);
    w.setOpaque(false);
    w.setBackgroundColor(Some(&NSColor::clearColor()));
    w.setHasShadow(false);
    w.setCollectionBehavior(NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::FullScreenAuxiliary);
    w.setSharingType(NSWindowSharingType::None);
    w
}

impl Hud {
    pub fn show(mtm: MainThreadMarker, target: Target) -> Hud {
        let start = Instant::now();
        let screens = NSScreen::screens(mtm);
        let ph = screens.firstObject().map(|s| s.frame().size.height).unwrap_or(0.0);
        let q: CGRect = target.rect();
        // Target in Cocoa coordinates (bottom-left origin).
        let t = NSRect::new(NSPoint::new(q.origin.x, ph - q.origin.y - q.size.height), q.size);
        let centre = NSPoint::new(t.origin.x + t.size.width / 2.0, t.origin.y + t.size.height / 2.0);
        let vis = screens
            .iter()
            .find(|s| {
                let f = s.frame();
                centre.x >= f.origin.x && centre.x < f.origin.x + f.size.width && centre.y >= f.origin.y && centre.y < f.origin.y + f.size.height
            })
            .or_else(|| screens.firstObject())
            .map(|s| s.visibleFrame())
            .unwrap_or(t);

        let (w, h, gap) = (150.0, 32.0, 10.0);
        let x = (centre.x - w / 2.0).clamp(vis.origin.x + 4.0, vis.origin.x + vis.size.width - w - 4.0);
        let y = if t.origin.y - gap - h >= vis.origin.y {
            t.origin.y - gap - h
        } else if t.origin.y + t.size.height + gap + h <= vis.origin.y + vis.size.height {
            t.origin.y + t.size.height + gap
        } else {
            (t.origin.y + t.size.height - gap - h).min(vis.origin.y + vis.size.height - h - gap)
        };
        let pf = NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
        let pill = floating_window(mtm, pf, NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel);
        let view = HudView::new(mtm, NSRect::new(NSPoint::new(0.0, 0.0), pf.size), 0, start);
        pill.setContentView(Some(&view));
        pill.orderFrontRegardless();

        let frame = if matches!(target, Target::Region { .. }) {
            let fr = NSRect::new(NSPoint::new(t.origin.x - 3.0, t.origin.y - 3.0), NSSize::new(t.size.width + 6.0, t.size.height + 6.0));
            let fw = floating_window(mtm, fr, NSWindowStyleMask::Borderless);
            fw.setIgnoresMouseEvents(true);
            let fv = HudView::new(mtm, NSRect::new(NSPoint::new(0.0, 0.0), fr.size), 1, start);
            fw.setContentView(Some(&fv));
            fw.orderFrontRegardless();
            Some(Retained::into_super(fw))
        } else {
            None
        };

        let status = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(b) = status.button(mtm) {
            b.setTitle(&NSString::from_str("■ 0:00"));
            unsafe {
                b.setTarget(Some(&view));
                b.setAction(Some(sel!(stopClicked:)));
            }
        }
        Hud { pill, view, frame, status, start, mtm }
    }

    pub fn tick(&self) {
        self.view.setNeedsDisplay(true);
        if let Some(b) = self.status.button(self.mtm) {
            b.setTitle(&NSString::from_str(&format!("■ {}", elapsed(self.start))));
        }
    }

    pub fn close(self) {
        self.pill.orderOut(None);
        if let Some(f) = &self.frame {
            f.orderOut(None);
        }
        NSStatusBar::systemStatusBar().removeStatusItem(&self.status);
    }
}
