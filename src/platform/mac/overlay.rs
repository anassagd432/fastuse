//! macOS surface for the agent overlay (see crate::overlay for the look and the motion).
//!
//! AppKit only works on the main thread, so `run_app` (mod.rs) gives the main thread to
//! `NSApplication.run()` and runs the MCP server on a worker. The overlay thread computes
//! positions and pixels, and sends every window change to the main queue. The windows are
//! borderless, transparent, click-through, above everything and on every Space; the app is an
//! "accessory" (no Dock icon), so nothing here can take keyboard focus from the user.
//!
//! Window levels: glow=1000, banner=1001, annotation=1001, cursor=1002, guide=1003,
//! safeguard ConfirmCard=1004 (non-activating NSPanel).
//!
//! Units: the agent works in points (what the Accessibility API reports). Sprites are rendered
//! at the display's backing scale so they stay sharp on Retina screens.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, sel, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSBezelStyle, NSBitmapImageRep, NSBox, NSBoxType, NSButton, NSButtonType,
    NSColor, NSDeviceRGBColorSpace, NSFont, NSImage, NSImageView, NSPanel, NSScreen,
    NSTextAlignment, NSTextField, NSTitlePosition, NSWindow, NSWindowCollectionBehavior,
    NSWindowSharingType, NSWindowStyleMask,
};
use objc2_foundation::{NSObject, NSPoint, NSRect, NSSize, NSString, NSThread};

use crate::overlay::{
    self, ConfirmCardDecision, ConfirmCardReply, ConfirmCardSpec, GuideCue, Surface, CANVAS,
    RIPPLE_FRAMES, TIP,
};

const CARD_W: f64 = 360.0;
const CARD_H: f64 = 140.0;

// ---- running things on the main thread -------------------------------------------------------

extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

extern "C" fn trampoline<F: FnOnce()>(ctx: *mut c_void) {
    // SAFETY: `ctx` is the Box<F> leaked by `on_main`, and libdispatch calls this exactly once.
    let f = unsafe { Box::from_raw(ctx as *mut F) };
    f();
}

/// Queue `f` on the main thread and return immediately. Order is preserved.
fn on_main<F: FnOnce() + Send + 'static>(f: F) {
    let ctx = Box::into_raw(Box::new(f)) as *mut c_void;
    // SAFETY: the main queue outlives the process; `trampoline::<F>` frees `ctx`.
    unsafe { dispatch_async_f(&raw const _dispatch_main_q, ctx, trampoline::<F>) };
}

/// Run `f` on the main thread and wait up to `timeout` (runs inline if already on main thread).
fn on_main_sync_timeout<R: Send + 'static, F: FnOnce() -> R + Send + 'static>(
    f: F,
    timeout: Duration,
) -> Option<R> {
    if NSThread::isMainThread_class() {
        return Some(f());
    }
    let (tx, rx) = mpsc::channel();
    on_main(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(timeout).ok()
}

/// Run `f` on the main thread and wait for its result (None if the main loop is not running).
fn on_main_sync<R: Send + 'static, F: FnOnce() -> R + Send + 'static>(f: F) -> Option<R> {
    on_main_sync_timeout(f, Duration::from_secs(3))
}

// ---- ConfirmCard button target ---------------------------------------------------------------

struct CardTargetIvars {
    card_id: RefCell<String>,
    panel: RefCell<Option<Retained<NSPanel>>>,
    reply: Arc<Mutex<Option<ConfirmCardReply>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "FastuseCardActionTarget"]
    #[ivars = CardTargetIvars]
    struct CardActionTarget;

    impl CardActionTarget {
        #[unsafe(method(onApprove:))]
        fn on_approve(&self, _sender: Option<&AnyObject>) {
            self.finish(ConfirmCardDecision::Approve);
        }

        #[unsafe(method(onDeny:))]
        fn on_deny(&self, _sender: Option<&AnyObject>) {
            self.finish(ConfirmCardDecision::Deny);
        }
    }
);

impl CardActionTarget {
    fn new(
        mtm: MainThreadMarker,
        card_id: String,
        panel: Retained<NSPanel>,
        reply: Arc<Mutex<Option<ConfirmCardReply>>>,
    ) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(CardTargetIvars {
            card_id: RefCell::new(card_id),
            panel: RefCell::new(Some(panel)),
            reply,
        });
        unsafe { objc2::msg_send![super(this), init] }
    }

    fn finish(&self, decision: ConfirmCardDecision) {
        let id = self
            .ivars()
            .card_id
            .borrow_mut()
            .drain(..)
            .collect::<String>();
        if id.is_empty() {
            return;
        }
        if let Ok(mut slot) = self.ivars().reply.lock() {
            *slot = Some(ConfirmCardReply { id, decision });
        }
        if let Some(p) = self.ivars().panel.borrow().as_ref() {
            p.orderOut(None);
        }
    }

    fn disarm(&self) {
        self.ivars().card_id.borrow_mut().clear();
        self.ivars().panel.borrow_mut().take();
    }
}

// ---- main-thread UI state --------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
struct ScreenInfo {
    /// Cocoa frame in points (origin bottom-left of the primary screen)
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    /// top edge of the usable area (below the menu bar and notch)
    top: f64,
    backing: f64,
}

struct Ui {
    mtm: MainThreadMarker,
    primary_h: f64,
    recordable: bool,
    frame_shown: bool,
    cursor: Retained<NSWindow>,
    cursor_view: Retained<NSImageView>,
    sprites: Vec<Retained<NSImage>>,
    glow: Vec<Retained<NSWindow>>,
    banner: Option<Retained<NSWindow>>,
    banner_box: Option<Retained<NSBox>>,
    banner_label: Option<Retained<NSTextField>>,
    banner_override: Option<String>,
    annotation: Option<Retained<NSWindow>>,
    guide: Option<Retained<NSWindow>>,
    card_panel: Option<Retained<NSPanel>>,
    card_target: Option<Retained<CardActionTarget>>,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| {
        let mut u = u.borrow_mut();
        if u.is_none() {
            *u = Ui::new();
        }
        u.as_mut().map(f)
    })
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

fn ns_color(c: (f32, f32, f32), k: f32, a: f64) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(
        (c.0 * k / 255.0) as f64,
        (c.1 * k / 255.0) as f64,
        (c.2 * k / 255.0) as f64,
        a,
    )
}

/// A bitmap of premultiplied 0xAARRGGBB pixels shown at `lw`x`lh` points.
/// Note: `objc2-app-kit` `NSColorSpace` feature is not enabled in Cargo.toml, so we keep `NSDeviceRGBColorSpace`.
fn make_image(wpx: i32, hpx: i32, lw: f64, lh: f64, px: &[u32]) -> Option<Retained<NSImage>> {
    let rgba = overlay::to_rgba_bytes(px);
    // SAFETY: plain bitmap allocation; the buffer is copied into the rep's own storage below.
    unsafe {
        let rep = NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            wpx as isize,
            hpx as isize,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            (wpx * 4) as isize,
            32,
        )?;
        let dst = rep.bitmapData();
        if dst.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(rgba.as_ptr(), dst, rgba.len().min((wpx * hpx * 4) as usize));
        rep.setSize(NSSize::new(lw, lh));
        let img = NSImage::initWithSize(NSImage::alloc(), NSSize::new(lw, lh));
        img.addRepresentation(&rep);
        Some(img)
    }
}

impl Ui {
    fn new() -> Option<Ui> {
        let mtm = MainThreadMarker::new()?;
        let screens = NSScreen::screens(mtm);
        let primary = screens.firstObject()?;
        let backing = primary.backingScaleFactor();
        let primary_h = primary.frame().size.height;
        let recordable = std::env::var("FASTUSE_RECORDABLE")
            .map(|v| v == "1")
            .unwrap_or(false);

        let cursor = overlay_window(
            mtm,
            rect(0.0, 0.0, CANVAS as f64, CANVAS as f64),
            1002,
            recordable,
            true,
        );
        let cursor_view =
            NSImageView::initWithFrame(mtm.alloc(), rect(0.0, 0.0, CANVAS as f64, CANVAS as f64));
        cursor.setContentView(Some(&cursor_view));
        let size = (CANVAS as f64 * backing).ceil() as i32;
        let s = backing as f32;
        let mut sprites = Vec::new();
        let mut add = |ring: Option<(f32, f32)>| {
            if let Some(i) = make_image(
                size,
                size,
                CANVAS as f64,
                CANVAS as f64,
                &overlay::render_cursor(size, s, ring),
            ) {
                sprites.push(i);
            }
        };
        add(None);
        for i in 0..RIPPLE_FRAMES {
            let f = i as f32 / (RIPPLE_FRAMES - 1) as f32;
            add(Some((4.0 + 15.0 * f, 0.75 * (1.0 - f))));
        }
        if sprites.len() != RIPPLE_FRAMES + 1 {
            return None;
        }
        Some(Ui {
            mtm,
            primary_h,
            recordable,
            frame_shown: false,
            cursor,
            cursor_view,
            sprites,
            glow: Vec::new(),
            banner: None,
            banner_box: None,
            banner_label: None,
            banner_override: None,
            annotation: None,
            guide: None,
            card_panel: None,
            card_target: None,
        })
    }

    fn screens(&self) -> Vec<ScreenInfo> {
        let screens = NSScreen::screens(self.mtm);
        (0..screens.count())
            .map(|i| {
                let s = screens.objectAtIndex(i);
                let (f, v) = (s.frame(), s.visibleFrame());
                ScreenInfo {
                    x: f.origin.x,
                    y: f.origin.y,
                    w: f.size.width,
                    h: f.size.height,
                    top: v.origin.y + v.size.height,
                    backing: s.backingScaleFactor(),
                }
            })
            .collect()
    }

    fn primary_screen(&self) -> Option<ScreenInfo> {
        self.screens().into_iter().next()
    }

    fn ensure_banner(&mut self, text: &str, p: ScreenInfo) {
        let (bw, bh) = overlay::banner_size(text, 1.0);
        let (bw, bh) = (bw as f64, bh as f64);
        let frame = rect(p.x + (p.w - bw) / 2.0, p.top - bh - 10.0, bw, bh);
        if let (Some(win), Some(pill), Some(label)) =
            (&self.banner, &self.banner_box, &self.banner_label)
        {
            win.setFrame_display(frame, true);
            pill.setFrame(rect(0.0, 0.0, bw, bh));
            pill.setCornerRadius(bh / 2.0);
            label.setStringValue(&NSString::from_str(text));
            label.setFrame(rect(0.0, (bh - 17.0) / 2.0 - 1.0, bw - 2.0, 17.0));
            return;
        }
        let win = overlay_window(self.mtm, frame, 1001, self.recordable, false);
        let pill = NSBox::initWithFrame(self.mtm.alloc(), rect(0.0, 0.0, bw, bh));
        pill.setBoxType(NSBoxType::Custom);
        pill.setTitlePosition(NSTitlePosition::NoTitle);
        pill.setBorderWidth(1.0);
        pill.setCornerRadius(bh / 2.0);
        pill.setContentViewMargins(NSSize::new(0.0, 0.0));
        let col = overlay::color();
        pill.setFillColor(&ns_color(col, 0.62, 0.94));
        pill.setBorderColor(&ns_color((255.0, 255.0, 255.0), 0.85, 0.35));
        let label = NSTextField::labelWithString(&NSString::from_str(text), self.mtm);
        label.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
        label.setTextColor(Some(&NSColor::whiteColor()));
        label.setAlignment(NSTextAlignment::Center);
        label.setFrame(rect(0.0, (bh - 17.0) / 2.0 - 1.0, bw - 2.0, 17.0));
        if let Some(content) = pill.contentView() {
            content.addSubview(&label);
        }
        win.setContentView(Some(&pill));
        self.banner_box = Some(pill);
        self.banner_label = Some(label);
        self.banner = Some(win);
    }

    /// (Re)build the glow windows and the banner for `screens`; `glow` holds one pixel buffer per screen.
    fn build_frame(&mut self, screens: &[ScreenInfo], glow: Vec<Vec<u32>>) {
        for w in self.glow.drain(..) {
            w.orderOut(None);
        }
        if let Some(b) = self.banner.take() {
            b.orderOut(None);
        }
        self.banner_box = None;
        self.banner_label = None;
        self.primary_h = screens.first().map(|s| s.h).unwrap_or(self.primary_h);
        for (s, px) in screens.iter().zip(glow) {
            let (wpx, hpx) = ((s.w * s.backing) as i32, (s.h * s.backing) as i32);
            let Some(img) = make_image(wpx, hpx, s.w, s.h, &px) else {
                continue;
            };
            let win = overlay_window(
                self.mtm,
                rect(s.x, s.y, s.w, s.h),
                1000,
                self.recordable,
                false,
            );
            let view = NSImageView::imageViewWithImage(&img, self.mtm);
            view.setFrame(rect(0.0, 0.0, s.w, s.h));
            win.setContentView(Some(&view));
            self.glow.push(win);
        }
        if let (Some(text), Some(p)) = (
            self.banner_override.clone().or_else(overlay::banner_text),
            screens.first().copied(),
        ) {
            self.ensure_banner(&text, p);
        }
    }

    fn set_banner_override(&mut self, text: Option<String>) {
        self.banner_override = text;
        let eff = self.banner_override.clone().or_else(overlay::banner_text);
        let Some(p) = self.primary_screen() else {
            return;
        };
        self.primary_h = p.h;
        match eff {
            Some(t) => {
                self.ensure_banner(&t, p);
                if let Some(b) = &self.banner {
                    if self.banner_override.is_some() || self.frame_shown {
                        b.setAlphaValue(1.0);
                        b.orderFrontRegardless();
                    } else {
                        b.orderOut(None);
                    }
                }
            }
            None => {
                if let Some(b) = &self.banner {
                    b.orderOut(None);
                }
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn show_annotation(
        &mut self,
        target: Option<([i32; 4], Option<String>, Vec<u32>, i32, i32, f64, f64)>,
    ) {
        if let Some(old) = self.annotation.take() {
            old.orderOut(None);
        }
        let Some(([l, t, r, b], label, px, wpx, hpx, bw, bh)) = target else {
            return;
        };
        let Some(p) = self.primary_screen() else {
            return;
        };
        self.primary_h = p.h;
        let label_h = if label
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            24.0
        } else {
            0.0
        };
        let above = t as f64 >= label_h + 6.0;
        let total_h = bh + label_h;
        let label_w = label
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| (s.chars().count() as f64 * 7.2 + 18.0).clamp(40.0, 360.0))
            .unwrap_or(0.0);
        let win_w = bw.max(label_w);
        let win_x = (l as f64 - 4.0).clamp(p.x, (p.x + p.w - win_w).max(p.x));
        let top_y = if above {
            t as f64 - 4.0 - label_h
        } else {
            t as f64 - 4.0
        };
        let cocoa_y = p.h - (top_y + total_h);
        let win = overlay_window(
            self.mtm,
            rect(win_x, cocoa_y, win_w, total_h),
            1001,
            self.recordable,
            false,
        );

        let container = NSBox::initWithFrame(self.mtm.alloc(), rect(0.0, 0.0, win_w, total_h));
        container.setBoxType(NSBoxType::Custom);
        container.setTitlePosition(NSTitlePosition::NoTitle);
        container.setBorderWidth(0.0);
        container.setFillColor(&NSColor::clearColor());
        container.setContentViewMargins(NSSize::new(0.0, 0.0));

        if let Some(img) = make_image(wpx, hpx, bw, bh, &px) {
            let iv = NSImageView::imageViewWithImage(&img, self.mtm);
            let box_y = if above { 0.0 } else { label_h };
            iv.setFrame(rect(0.0, box_y, bw, bh));
            if let Some(c) = container.contentView() {
                c.addSubview(&iv);
            }
        }
        if let Some(txt) = label.as_deref().filter(|s| !s.trim().is_empty()) {
            let pill_h = 20.0;
            let pill_y = if above { bh + 2.0 } else { 2.0 };
            let pill = NSBox::initWithFrame(self.mtm.alloc(), rect(0.0, pill_y, label_w, pill_h));
            pill.setBoxType(NSBoxType::Custom);
            pill.setTitlePosition(NSTitlePosition::NoTitle);
            pill.setBorderWidth(1.0);
            pill.setCornerRadius(pill_h / 2.0);
            pill.setContentViewMargins(NSSize::new(0.0, 0.0));
            let col = overlay::color();
            pill.setFillColor(&ns_color(col, 0.45, 0.94));
            pill.setBorderColor(&ns_color((255.0, 255.0, 255.0), 0.9, 0.4));
            let tf = NSTextField::labelWithString(&NSString::from_str(txt), self.mtm);
            tf.setFont(Some(&NSFont::boldSystemFontOfSize(11.0)));
            tf.setTextColor(Some(&NSColor::whiteColor()));
            tf.setAlignment(NSTextAlignment::Center);
            tf.setFrame(rect(4.0, 2.0, (label_w - 8.0).max(8.0), 15.0));
            if let Some(pc) = pill.contentView() {
                pc.addSubview(&tf);
            }
            if let Some(c) = container.contentView() {
                c.addSubview(&pill);
            }
        }
        let _ = (r, b);
        win.setContentView(Some(&container));
        win.orderFrontRegardless();
        self.annotation = Some(win);
    }

    fn show_guide_bitmap(&mut self, bmp: Option<overlay::GuideBitmap>, primary_h: f64) {
        if let Some(old) = self.guide.take() {
            old.orderOut(None);
        }
        let Some(bmp) = bmp else { return };
        self.primary_h = primary_h;
        let Some(img) = make_image(
            bmp.w,
            bmp.h,
            bmp.logical_w as f64,
            bmp.logical_h as f64,
            &bmp.pixels,
        ) else {
            return;
        };
        let cocoa_x = bmp.origin[0] as f64;
        let cocoa_y = primary_h - (bmp.origin[1] as f64 + bmp.logical_h as f64);
        let frame = rect(cocoa_x, cocoa_y, bmp.logical_w as f64, bmp.logical_h as f64);
        let win = overlay_window(self.mtm, frame, 1003, self.recordable, false);
        let view = NSImageView::imageViewWithImage(&img, self.mtm);
        view.setFrame(rect(0.0, 0.0, bmp.logical_w as f64, bmp.logical_h as f64));
        win.setContentView(Some(&view));
        win.orderFrontRegardless();
        self.guide = Some(win);
    }

    fn show_confirm_card(
        &mut self,
        card: Option<ConfirmCardSpec>,
        reply: Arc<Mutex<Option<ConfirmCardReply>>>,
    ) {
        if let Some(t) = self.card_target.take() {
            t.disarm();
        }
        if let Some(old) = self.card_panel.take() {
            old.orderOut(None);
        }
        let Some(card) = card else { return };
        let Some(p) = self.primary_screen() else {
            return;
        };
        self.primary_h = p.h;
        let px = p.x + p.w - CARD_W - 14.0;
        let py = p.top - CARD_H - 12.0;
        let frame = rect(px, py, CARD_W, CARD_H);

        let panel = unsafe {
            let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
                self.mtm.alloc(),
                frame,
                NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
                NSBackingStoreType::Buffered,
                false,
            );
            panel.setReleasedWhenClosed(false);
            panel.setFloatingPanel(true);
            panel.setBecomesKeyOnlyIfNeeded(true);
            panel.setHidesOnDeactivate(false);
            panel.setOpaque(false);
            panel.setBackgroundColor(Some(&NSColor::clearColor()));
            panel.setHasShadow(true);
            panel.setIgnoresMouseEvents(false);
            panel.setLevel(1004);
            panel.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::Stationary
                    | NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::IgnoresCycle,
            );
            if !self.recordable {
                panel.setSharingType(NSWindowSharingType::None);
            }
            panel
        };

        let bg = NSBox::initWithFrame(self.mtm.alloc(), rect(0.0, 0.0, CARD_W, CARD_H));
        bg.setBoxType(NSBoxType::Custom);
        bg.setTitlePosition(NSTitlePosition::NoTitle);
        bg.setBorderWidth(1.5);
        bg.setCornerRadius(12.0);
        bg.setContentViewMargins(NSSize::new(0.0, 0.0));
        bg.setFillColor(&ns_color((24.0, 27.0, 36.0), 1.0, 0.96));
        let border_col = if card.is_overwrite {
            ns_color((235.0, 72.0, 68.0), 1.0, 0.95)
        } else if card.tainted_hint {
            ns_color((245.0, 158.0, 11.0), 1.0, 0.95)
        } else {
            ns_color(overlay::color(), 1.0, 0.85)
        };
        bg.setBorderColor(&border_col);

        if let Some(content) = bg.contentView() {
            if card.tainted_hint {
                let warn = NSBox::initWithFrame(
                    self.mtm.alloc(),
                    rect(10.0, CARD_H - 26.0, CARD_W - 20.0, 18.0),
                );
                warn.setBoxType(NSBoxType::Custom);
                warn.setTitlePosition(NSTitlePosition::NoTitle);
                warn.setBorderWidth(0.0);
                warn.setCornerRadius(4.0);
                warn.setContentViewMargins(NSSize::new(0.0, 0.0));
                warn.setFillColor(&ns_color((217.0, 119.0, 6.0), 1.0, 0.95));
                let wt = NSTextField::labelWithString(
                    &NSString::from_str("TAINTED — untrusted page/UI content detected"),
                    self.mtm,
                );
                wt.setFont(Some(&NSFont::boldSystemFontOfSize(10.5)));
                wt.setTextColor(Some(&NSColor::whiteColor()));
                wt.setAlignment(NSTextAlignment::Center);
                wt.setFrame(rect(4.0, 2.0, CARD_W - 28.0, 14.0));
                if let Some(wc) = warn.contentView() {
                    wc.addSubview(&wt);
                }
                content.addSubview(&warn);
            }

            let title_y = if card.tainted_hint {
                CARD_H - 50.0
            } else {
                CARD_H - 30.0
            };
            let badge_w = if card.is_overwrite { 84.0 } else { 72.0 };
            let title_lbl =
                NSTextField::labelWithString(&NSString::from_str(&card.title), self.mtm);
            title_lbl.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
            title_lbl.setTextColor(Some(&NSColor::whiteColor()));
            title_lbl.setFrame(rect(12.0, title_y, CARD_W - badge_w - 30.0, 18.0));
            content.addSubview(&title_lbl);

            let badge_text = if card.is_overwrite {
                "OVERWRITE".to_string()
            } else {
                card.risk.to_ascii_uppercase()
            };
            let badge = NSBox::initWithFrame(
                self.mtm.alloc(),
                rect(CARD_W - badge_w - 12.0, title_y - 1.0, badge_w, 19.0),
            );
            badge.setBoxType(NSBoxType::Custom);
            badge.setTitlePosition(NSTitlePosition::NoTitle);
            badge.setBorderWidth(0.0);
            badge.setCornerRadius(9.5);
            badge.setContentViewMargins(NSSize::new(0.0, 0.0));
            let badge_fill = if card.is_overwrite {
                NSColor::systemRedColor()
            } else {
                NSColor::systemOrangeColor()
            };
            badge.setFillColor(&badge_fill);
            let bl = NSTextField::labelWithString(&NSString::from_str(&badge_text), self.mtm);
            bl.setFont(Some(&NSFont::boldSystemFontOfSize(10.0)));
            bl.setTextColor(Some(&NSColor::whiteColor()));
            bl.setAlignment(NSTextAlignment::Center);
            bl.setFrame(rect(2.0, 2.5, badge_w - 4.0, 14.0));
            if let Some(bc) = badge.contentView() {
                bc.addSubview(&bl);
            }
            content.addSubview(&badge);

            let summary_y = 42.0;
            let summary_h = (title_y - summary_y - 4.0).max(28.0);
            let summary = NSTextField::wrappingLabelWithString(
                &NSString::from_str(&card.action_summary),
                self.mtm,
            );
            summary.setEditable(false);
            summary.setUsesSingleLineMode(false);
            summary.setMaximumNumberOfLines(3);
            summary.setFont(Some(&NSFont::systemFontOfSize(11.5)));
            summary.setTextColor(Some(&ns_color((226.0, 232.0, 240.0), 1.0, 1.0)));
            summary.setFrame(rect(12.0, summary_y, CARD_W - 24.0, summary_h));
            content.addSubview(&summary);

            let target = CardActionTarget::new(self.mtm, card.id.clone(), panel.clone(), reply);

            let deny_btn =
                NSButton::initWithFrame(self.mtm.alloc(), rect(CARD_W - 196.0, 10.0, 86.0, 26.0));
            deny_btn.setTitle(&NSString::from_str("Deny"));
            deny_btn.setButtonType(NSButtonType::MomentaryLight);
            deny_btn.setBezelStyle(NSBezelStyle::Push);
            unsafe {
                deny_btn.setTarget(Some(&target));
                deny_btn.setAction(Some(sel!(onDeny:)));
            }
            content.addSubview(&deny_btn);

            let approve_btn =
                NSButton::initWithFrame(self.mtm.alloc(), rect(CARD_W - 102.0, 10.0, 90.0, 26.0));
            approve_btn.setTitle(&NSString::from_str(if card.is_overwrite {
                "Overwrite"
            } else {
                "Approve"
            }));
            approve_btn.setButtonType(NSButtonType::MomentaryLight);
            approve_btn.setBezelStyle(NSBezelStyle::Push);
            let approve_col = if card.is_overwrite {
                NSColor::systemRedColor()
            } else {
                NSColor::systemGreenColor()
            };
            approve_btn.setBezelColor(Some(&approve_col));
            unsafe {
                approve_btn.setTarget(Some(&target));
                approve_btn.setAction(Some(sel!(onApprove:)));
            }
            content.addSubview(&approve_btn);

            self.card_target = Some(target);
        }

        panel.setContentView(Some(&bg));
        panel.orderFrontRegardless();
        self.card_panel = Some(panel);
    }
}

/// A transparent, click-through window above everything, on every Space, that never takes focus.
fn overlay_window(
    mtm: MainThreadMarker,
    frame: NSRect,
    level: isize,
    recordable: bool,
    keep_in_capture: bool,
) -> Retained<NSWindow> {
    // SAFETY: standard NSWindow construction on the main thread; the window is kept alive by `Retained`.
    unsafe {
        let w = NSWindow::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            frame,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        );
        w.setReleasedWhenClosed(false);
        w.setOpaque(false);
        w.setBackgroundColor(Some(&NSColor::clearColor()));
        w.setHasShadow(false);
        w.setIgnoresMouseEvents(true);
        w.setLevel(level);
        w.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        // the glow, banner, annotation, guide & card stay out of screenshots unless recording a demo
        if !recordable && !keep_in_capture {
            w.setSharingType(NSWindowSharingType::None);
        }
        w
    }
}

// ---- the Surface -----------------------------------------------------------------------------

pub struct MacSurface {
    shown: Vec<ScreenInfo>,
    card_reply: Arc<Mutex<Option<ConfirmCardReply>>>,
}

impl MacSurface {
    pub fn new() -> Option<MacSurface> {
        // make sure AppKit is up and the sprites render before the first action needs them
        on_main_sync(|| with_ui(|_| ()))??;
        Some(MacSurface {
            shown: Vec::new(),
            card_reply: Arc::new(Mutex::new(None)),
        })
    }
}

impl Surface for MacSurface {
    /// Positions are points, so one logical unit is one point.
    fn scale(&self) -> f32 {
        1.0
    }

    fn cursor_frame(&mut self, frame: usize, alpha: u8) {
        on_main(move || {
            with_ui(|ui| {
                if let Some(img) = ui.sprites.get(frame) {
                    ui.cursor_view.setImage(Some(img));
                }
                ui.cursor.setAlphaValue(alpha as f64 / 255.0);
            });
        });
    }

    fn cursor_place(&mut self, x: f32, y: f32) {
        // Accessibility/CoreGraphics points have their origin top-left; Cocoa's is bottom-left.
        on_main(move || {
            with_ui(|ui| {
                ui.cursor.setFrameOrigin(NSPoint::new(
                    x as f64 - TIP as f64,
                    ui.primary_h - y as f64 - (CANVAS - TIP) as f64,
                ));
            });
        });
    }

    fn cursor_visible(&mut self, on: bool) {
        on_main(move || {
            with_ui(|ui| {
                if on {
                    ui.cursor.orderFrontRegardless();
                } else {
                    ui.cursor.orderOut(None);
                }
            });
        });
    }

    fn frame_visible(&mut self, on: bool) {
        if !on {
            // Bounded sync hide (inline if already on main thread) so dismissal latency is measured accurately.
            let _ = on_main_sync_timeout(
                || {
                    with_ui(|ui| {
                        ui.frame_shown = false;
                        for w in &ui.glow {
                            w.orderOut(None);
                        }
                        if ui.banner_override.is_none() {
                            if let Some(b) = &ui.banner {
                                b.orderOut(None);
                            }
                        }
                    });
                },
                Duration::from_millis(400),
            );
            return;
        }
        let Some(screens) = on_main_sync(|| with_ui(|ui| ui.screens())).flatten() else {
            return;
        };
        if screens == self.shown {
            on_main(|| {
                with_ui(|ui| {
                    ui.frame_shown = true;
                    for w in ui.glow.iter().chain(ui.banner.iter()) {
                        w.orderFrontRegardless();
                    }
                    ui.cursor.orderFrontRegardless();
                });
            });
            return;
        }
        // new or changed screens: render the glow here (off the main thread), then build the windows
        let px: Vec<Vec<u32>> = screens
            .iter()
            .map(|s| {
                overlay::render_glow(
                    (s.w * s.backing) as i32,
                    (s.h * s.backing) as i32,
                    s.backing as f32,
                )
            })
            .collect();
        let layout = screens.clone();
        on_main(move || {
            with_ui(|ui| {
                ui.frame_shown = true;
                ui.build_frame(&layout, px);
                for w in ui.glow.iter().chain(ui.banner.iter()) {
                    w.setAlphaValue(0.0);
                    w.orderFrontRegardless();
                }
                ui.cursor.orderFrontRegardless();
            });
        });
        self.shown = screens;
    }

    fn frame_alpha(&mut self, glow: f32, banner: f32) {
        on_main(move || {
            with_ui(|ui| {
                for w in &ui.glow {
                    w.setAlphaValue(glow.clamp(0.0, 1.0) as f64);
                }
                if let Some(b) = &ui.banner {
                    let alpha = if ui.banner_override.is_some() {
                        1.0
                    } else {
                        banner.clamp(0.0, 1.0) as f64
                    };
                    b.setAlphaValue(alpha);
                }
            });
        });
    }

    fn annotate(&mut self, rect: Option<[i32; 4]>, label: Option<&str>) {
        let Some(r) = rect else {
            on_main(|| {
                with_ui(|ui| ui.show_annotation(None));
            });
            return;
        };
        let backing = self
            .shown
            .first()
            .map(|s| s.backing)
            .or_else(|| {
                on_main_sync(|| with_ui(|ui| ui.primary_screen().map(|s| s.backing)))
                    .flatten()
                    .flatten()
            })
            .unwrap_or(2.0);
        let pad = 4.0;
        let bw = ((r[2] - r[0]).max(8) as f64 + pad * 2.0).clamp(12.0, 2400.0);
        let bh = ((r[3] - r[1]).max(8) as f64 + pad * 2.0).clamp(12.0, 1600.0);
        let wpx = (bw * backing).ceil() as i32;
        let hpx = (bh * backing).ceil() as i32;
        let px = overlay::render_target_box(wpx, hpx, backing as f32);
        let lbl = label.map(String::from);
        on_main(move || {
            with_ui(|ui| ui.show_annotation(Some((r, lbl, px, wpx, hpx, bw, bh))));
        });
    }

    fn set_banner_text(&mut self, text: Option<&str>) {
        let owned = text.map(String::from);
        on_main(move || {
            with_ui(|ui| ui.set_banner_override(owned));
        });
    }

    fn set_guide(&mut self, cues: &[GuideCue]) {
        if cues.is_empty() {
            on_main(|| {
                with_ui(|ui| ui.show_guide_bitmap(None, ui.primary_h));
            });
            return;
        }
        let primary = if let Some(p) = self.shown.first().copied() {
            p
        } else if let Some(p) = on_main_sync(|| with_ui(|ui| ui.primary_screen()))
            .flatten()
            .flatten()
        {
            p
        } else {
            return;
        };
        let bmp = overlay::render_guide_scene(
            primary.w as i32,
            primary.h as i32,
            primary.backing as f32,
            cues,
        );
        let primary_h = primary.h;
        on_main(move || {
            with_ui(|ui| ui.show_guide_bitmap(bmp, primary_h));
        });
    }

    fn show_confirm_card(&mut self, card: Option<&ConfirmCardSpec>) {
        let owned = card.cloned();
        let reply = self.card_reply.clone();
        on_main(move || {
            with_ui(|ui| ui.show_confirm_card(owned, reply));
        });
    }

    fn poll_card_reply(&mut self) -> Option<ConfirmCardReply> {
        self.card_reply.lock().ok().and_then(|mut g| g.take())
    }
}
