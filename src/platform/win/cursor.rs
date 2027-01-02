//! Windows surface for the agent overlay (see crate::overlay for the look and the motion):
//! click-through, topmost, non-activating layered windows for the cursor, independent parallel
//! worker virtual cursors, Guide Mode cue layers, a non-focus-stealing clickable Safeguard
//! `ConfirmCard`, a glow around each monitor edge (with Per-Monitor DPI scaling), and a banner
//! at the top. None of them ever steals the real mouse pointer or keyboard focus; overlay cues
//! are excluded from screen capture by default so screenshots stay clean.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use windows::core::{s, w};
use windows::Win32::Foundation::{
    FreeLibrary, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
    EnumDisplayMonitors, GdiFlush, GetDC, GetMonitorInfoW, MonitorFromRect, SelectObject,
    SetBkMode, SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DIB_RGB_COLORS,
    DRAW_TEXT_FORMAT, DT_CENTER, DT_EDITCONTROL, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE,
    DT_VCENTER, DT_WORDBREAK, HBITMAP, HDC, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::overlay::{
    self, ConfirmCardDecision, ConfirmCardLayout, ConfirmCardReply, ConfirmCardSpec, GuideCue,
    Surface, WorkerCursorSpec, CANVAS, CONFIRM_CARD_INSET, RIPPLE_FRAMES, TIP,
};

pub(crate) mod capsule;

pub fn init() {
    overlay::init(|| unsafe { WinSurface::new() });
}

pub fn go(x: i32, y: i32, click: bool) {
    overlay::go(x, y, click);
}

pub fn set_active(active: bool) {
    overlay::set_active(active);
}

pub fn dismiss_frame() -> Option<f64> {
    overlay::dismiss_frame()
}

pub fn annotate(rect: Option<[i32; 4]>, label: Option<String>) {
    overlay::annotate(rect, label);
}

#[allow(dead_code)]
pub fn set_banner_override(text: Option<String>) {
    overlay::set_banner_override(text);
}

pub fn enabled() -> bool {
    overlay::enabled()
}

/// Shared hit-testing state for the interactive non-activating `ConfirmCard` window.
struct CardHitState {
    card_id: String,
    approve_rect: [i32; 4],
    deny_rect: [i32; 4],
    pending_reply: Option<ConfirmCardReply>,
    armed: bool,
}

static CARD_HIT_STATE: OnceLock<Mutex<Option<CardHitState>>> = OnceLock::new();

fn card_state() -> &'static Mutex<Option<CardHitState>> {
    CARD_HIT_STATE.get_or_init(|| Mutex::new(None))
}

fn pt_in_rect(x: i32, y: i32, r: [i32; 4]) -> bool {
    x >= r[0] && x <= r[2] && y >= r[1] && y <= r[3]
}

/// A 32-bit premultiplied bitmap selected into a memory DC.
struct Sprite {
    dc: HDC,
    bmp: Option<HBITMAP>,
}

impl Sprite {
    unsafe fn new(screen: HDC, w: i32, h: i32, px: &[u32]) -> Sprite {
        let dc = CreateCompatibleDC(Some(screen));
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(screen), &bi, DIB_RGB_COLORS, &mut bits, None, 0).ok();
        if let Some(b) = bmp {
            std::ptr::copy_nonoverlapping(
                px.as_ptr(),
                bits as *mut u32,
                px.len().min((w * h) as usize),
            );
            SelectObject(dc, b.into());
        }
        Sprite { dc, bmp }
    }
}

impl Drop for Sprite {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc);
            if let Some(b) = self.bmp {
                let _ = DeleteObject(b.into());
            }
        }
    }
}

/// Render `text` in white on black into a temporary bitmap and return its coverage mask.
unsafe fn text_coverage(w: i32, h: i32, draw: impl FnOnce(HDC)) -> Vec<u8> {
    let dc = CreateCompatibleDC(None);
    let bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let mut out = vec![0u8; (w * h) as usize];
    if let Ok(bmp) = CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
        let old_bitmap = SelectObject(dc, bmp.into());
        std::ptr::write_bytes(bits.cast::<u32>(), 0, out.len());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00FF_FFFF));
        draw(dc);
        let _ = GdiFlush();
        let px = std::slice::from_raw_parts(bits as *const u32, (w * h) as usize);
        for (o, p) in out.iter_mut().zip(px) {
            *o = (*p & 0xFF) as u8;
        }
        SelectObject(dc, old_bitmap);
        let _ = DeleteObject(bmp.into());
    }
    let _ = DeleteDC(dc);
    out
}

unsafe fn draw_overlay_text(
    dc: HDC,
    [left, top, right, bottom]: [i32; 4],
    text: &str,
    size: f32,
    weight: i32,
    format: DRAW_TEXT_FORMAT,
) {
    let font = CreateFontW(
        -(size.round() as i32),
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        ANTIALIASED_QUALITY,
        0,
        w!("Segoe UI"),
    );
    let old_font = SelectObject(dc, font.into());
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut rect = RECT {
        left,
        top,
        right,
        bottom,
    };
    DrawTextW(dc, &mut wide, &mut rect, format | DT_NOPREFIX);
    SelectObject(dc, old_font);
    let _ = DeleteObject(font.into());
}

const CENTERED_LABEL: DRAW_TEXT_FORMAT =
    DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_END_ELLIPSIS.0);

pub(crate) fn render_confirm_card_bitmap(
    s: f32,
    spec: &ConfirmCardSpec,
) -> (i32, i32, [i32; 4], [i32; 4], Vec<u32>) {
    let layout = ConfirmCardLayout::new(s, spec);
    let (w, h) = (layout.width, layout.height);
    let mut pixels = overlay::render_confirm_card_background(s, spec, &layout);
    let risk = if spec.is_overwrite {
        "OVERWRITE".to_owned()
    } else {
        spec.risk.to_ascii_uppercase()
    };
    let approve = if spec.is_overwrite {
        "Overwrite"
    } else {
        "Approve"
    };
    let coverage = unsafe {
        text_coverage(w, h, |dc| {
            if let Some(warning) = layout.warning {
                draw_overlay_text(
                    dc,
                    warning,
                    "TAINTED — untrusted page/UI content detected",
                    10.5 * s,
                    700,
                    CENTERED_LABEL,
                );
            }
            draw_overlay_text(
                dc,
                layout.title,
                &spec.title,
                13.0 * s,
                700,
                DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
            );
            draw_overlay_text(dc, layout.badge, &risk, 10.0 * s, 700, CENTERED_LABEL);
            draw_overlay_text(
                dc,
                layout.summary,
                &spec.action_summary,
                11.5 * s,
                400,
                DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS,
            );
            draw_overlay_text(dc, layout.deny, "Deny", 12.0 * s, 500, CENTERED_LABEL);
            draw_overlay_text(dc, layout.approve, approve, 12.0 * s, 600, CENTERED_LABEL);
        })
    };
    overlay::composite_text(&mut pixels, &coverage);
    (w, h, layout.approve, layout.deny, pixels)
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    DefWindowProcW(h, m, w, l)
}

unsafe extern "system" fn card_wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    const WM_MOUSEACTIVATE_MSG: u32 = 0x0021;
    const MA_NOACTIVATE_VAL: isize = 3;
    const WM_LBUTTONUP_MSG: u32 = 0x0202;

    match m {
        WM_MOUSEACTIVATE_MSG => LRESULT(MA_NOACTIVATE_VAL),
        WM_LBUTTONDOWN => {
            if let Ok(mut guard) = card_state().lock() {
                if let Some(st) = guard.as_mut() {
                    st.armed = pt_in_rect(
                        l.0 as i16 as i32,
                        (l.0 >> 16) as i16 as i32,
                        st.approve_rect,
                    );
                }
            }
            LRESULT(0)
        }
        WM_CANCELMODE | WM_CAPTURECHANGED => {
            if let Ok(mut guard) = card_state().lock() {
                if let Some(st) = guard.as_mut() {
                    st.armed = false;
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP_MSG => {
            let x = (l.0 & 0xFFFF) as i16 as i32;
            let y = ((l.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut decided = false;
            if let Ok(mut guard) = card_state().lock() {
                if let Some(st) = guard.as_mut() {
                    if std::mem::take(&mut st.armed) && pt_in_rect(x, y, st.approve_rect) {
                        st.pending_reply = Some(ConfirmCardReply {
                            id: st.card_id.clone(),
                            decision: ConfirmCardDecision::Approve,
                        });
                        decided = true;
                    } else if pt_in_rect(x, y, st.deny_rect) {
                        st.pending_reply = Some(ConfirmCardReply {
                            id: st.card_id.clone(),
                            decision: ConfirmCardDecision::Deny,
                        });
                        decided = true;
                    }
                }
            }
            if decided {
                let _ = ShowWindow(h, SW_HIDE);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(h, m, w, l),
    }
}

/// Push a premultiplied sprite into a layered window. `pos` also moves the window.
unsafe fn push(hwnd: HWND, dc: HDC, w: i32, h: i32, pos: Option<(i32, i32)>, alpha: u8) {
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: alpha,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let sz = SIZE { cx: w, cy: h };
    let src = POINT { x: 0, y: 0 };
    let dst = pos.map(|(x, y)| POINT { x, y });
    let dstp = dst.as_ref().map(|p| p as *const POINT);
    let _ = UpdateLayeredWindow(
        hwnd,
        None,
        dstp,
        Some(&sz),
        Some(dc),
        Some(&src),
        COLORREF(0),
        Some(&blend),
        ULW_ALPHA,
    );
}

/// Keep overlay elements out of screenshots (so the model sees the real screen), unless
/// FASTUSE_RECORDABLE=1 asks for them to show up, e.g. when you screen-record a demo.
unsafe fn hide_from_capture(hwnd: HWND) {
    if std::env::var("FASTUSE_RECORDABLE")
        .map(|v| v != "1")
        .unwrap_or(true)
    {
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    }
}

unsafe fn overlay_window(x: i32, y: i32, w: i32, h: i32) -> Option<HWND> {
    let hinst = GetModuleHandleW(None).ok()?;
    CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
        w!("FastuseOverlay"),
        w!(""),
        WS_POPUP,
        x,
        y,
        w,
        h,
        None,
        None,
        Some(hinst.into()),
        None,
    )
    .ok()
}

/// Non-activating clickable window (no `WS_EX_TRANSPARENT`) for the Safeguard `ConfirmCard`.
unsafe fn interactive_card_window(x: i32, y: i32, w: i32, h: i32) -> Option<HWND> {
    let hinst = GetModuleHandleW(None).ok()?;
    CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
        w!("FastuseConfirmCard"),
        w!("FastUse Approval"),
        WS_POPUP,
        x,
        y,
        w,
        h,
        None,
        None,
        Some(hinst.into()),
        None,
    )
    .ok()
}

/// Query Per-Monitor v2 effective DPI scale via `shcore.dll!GetDpiForMonitor`, falling back
/// cleanly to `GetDpiForSystem()`.
unsafe fn query_monitor_scale(hmon: HMONITOR) -> f32 {
    type GetDpiForMonitorFn = unsafe extern "system" fn(HMONITOR, i32, *mut u32, *mut u32) -> i32;
    static FN_CACHE: OnceLock<Option<usize>> = OnceLock::new();
    let ptr_opt = *FN_CACHE.get_or_init(|| {
        let lib = LoadLibraryW(w!("shcore.dll")).ok()?;
        let proc = GetProcAddress(lib, s!("GetDpiForMonitor"));
        if proc.is_none() {
            let _ = FreeLibrary(lib);
        }
        proc.map(|f| f as usize)
    });
    if let Some(addr) = ptr_opt {
        let f: GetDpiForMonitorFn = std::mem::transmute(addr);
        let mut dx = 96u32;
        let mut dy = 96u32;
        if f(hmon, 0 /* MDT_EFFECTIVE_DPI */, &mut dx, &mut dy) == 0 && dx > 0 {
            return (dx as f32 / 96.0).max(1.0);
        }
    }
    (GetDpiForSystem() as f32 / 96.0).max(1.0)
}

#[derive(Clone)]
struct Mon {
    rect: [i32; 4],
    work: [i32; 4],
    scale: f32,
    primary: bool,
}

unsafe extern "system" fn mon_cb(
    m: HMONITOR,
    _: HDC,
    _: *mut RECT,
    l: LPARAM,
) -> windows::core::BOOL {
    let v = &mut *(l.0 as *mut Vec<Mon>);
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(m, &mut mi).as_bool() {
        let (r, k) = (mi.rcMonitor, mi.rcWork);
        let scale = query_monitor_scale(m);
        v.push(Mon {
            rect: [r.left, r.top, r.right, r.bottom],
            work: [k.left, k.top, k.right, k.bottom],
            scale,
            primary: mi.dwFlags & 1 != 0,
        });
    }
    true.into()
}

fn monitors() -> Vec<Mon> {
    let mut v: Vec<Mon> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(mon_cb),
            LPARAM(&mut v as *mut Vec<Mon> as isize),
        );
    }
    v
}

struct Layer {
    hwnd: HWND,
    sprite: Sprite,
    rect: [i32; 4], // x, y, w, h
}

impl Layer {
    unsafe fn push(&self, alpha: u8, move_to: bool) {
        let [x, y, w, h] = self.rect;
        push(
            self.hwnd,
            self.sprite.dc,
            w,
            h,
            if move_to { Some((x, y)) } else { None },
            alpha,
        );
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

struct WorkerCursorLayer {
    layer: Layer,
    tip_offset: i32,
    color: [u8; 3],
    label: String,
}

pub struct WinSurface {
    s: f32,
    size: i32,
    tip: i32,
    screen: HDC,
    cursor: HWND,
    normal: Sprite,
    ripple: Vec<Sprite>,
    monitors: Vec<[i32; 4]>,
    cached_mons: Vec<Mon>,
    glow: Vec<Layer>,
    banner: Option<Layer>,
    banner_rendered_text: Option<String>,
    annotation: Option<Layer>,
    guide: Option<Layer>,
    confirm_card: Option<Layer>,
    worker_cursors: HashMap<String, WorkerCursorLayer>,
    banner_override: Option<String>,
}

impl WinSurface {
    unsafe fn new() -> Option<WinSurface> {
        let hinst = GetModuleHandleW(None).ok()?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: w!("FastuseOverlay"),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let card_wc = WNDCLASSW {
            lpfnWndProc: Some(card_wndproc),
            hInstance: hinst.into(),
            lpszClassName: w!("FastuseConfirmCard"),
            hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&card_wc);

        let mons = monitors();
        let s = mons
            .iter()
            .find(|m| m.primary)
            .or_else(|| mons.first())
            .map(|m| m.scale)
            .unwrap_or_else(|| (GetDpiForSystem() as f32 / 96.0).max(1.0));
        let size = (CANVAS * s).ceil() as i32;
        let cursor = overlay_window(0, 0, size, size)?;
        hide_from_capture(cursor);
        let screen = GetDC(None);
        let normal = Sprite::new(screen, size, size, &capsule::pointer(size, s, None));
        let ripple = (0..RIPPLE_FRAMES)
            .map(|i| {
                let f = i as f32 / (RIPPLE_FRAMES - 1) as f32;
                Sprite::new(
                    screen,
                    size,
                    size,
                    &capsule::pointer(size, s, Some((4.0 + 15.0 * f, 0.75 * (1.0 - f)))),
                )
            })
            .collect();
        Some(WinSurface {
            s,
            size,
            tip: (TIP * s) as i32,
            screen,
            cursor,
            normal,
            ripple,
            monitors: Vec::new(),
            cached_mons: mons,
            glow: Vec::new(),
            banner: None,
            banner_rendered_text: None,
            annotation: None,
            guide: None,
            confirm_card: None,
            worker_cursors: HashMap::new(),
            banner_override: None,
        })
    }

    unsafe fn rebuild_banner(&mut self, mons: &[Mon]) {
        let desired = self.banner_override.clone().or_else(overlay::banner_text);
        if desired == self.banner_rendered_text && self.banner.is_some() {
            return;
        }
        self.banner = None;
        self.banner_rendered_text = desired.clone();
        if let (Some(text), Some(m)) = (desired, mons.iter().find(|m| m.primary).or(mons.first())) {
            let ms = m.scale.max(1.0);
            let (bw, bh) = overlay::banner_size(&text, ms);
            let x = (m.work[0] + m.work[2] - bw) / 2;
            let y = m.work[1] + (10.0 * ms) as i32;
            let mut px = overlay::render_pill(bw, bh, ms);
            let coverage = text_coverage(bw, bh, |dc| {
                draw_overlay_text(dc, [0, 0, bw, bh], &text, 13.0 * ms, 700, CENTERED_LABEL);
            });
            overlay::composite_text(&mut px, &coverage);
            if let Some(hwnd) = overlay_window(x, y, bw, bh) {
                hide_from_capture(hwnd);
                self.banner = Some(Layer {
                    hwnd,
                    sprite: Sprite::new(self.screen, bw, bh, &px),
                    rect: [x, y, bw, bh],
                });
            }
        }
    }

    /// (Re)build the per-monitor glow and the banner when the monitor layout changed.
    unsafe fn build_frame(&mut self) {
        let mons = monitors();
        let rects: Vec<[i32; 4]> = mons.iter().map(|m| m.rect).collect();
        if rects == self.monitors && !self.glow.is_empty() {
            return;
        }
        self.glow.clear();
        for m in &mons {
            let (x, y, w, h) = (
                m.rect[0],
                m.rect[1],
                m.rect[2] - m.rect[0],
                m.rect[3] - m.rect[1],
            );
            let ms = m.scale.max(1.0);
            if let Some(hwnd) = overlay_window(x, y, w, h) {
                hide_from_capture(hwnd);
                let sprite = Sprite::new(self.screen, w, h, &overlay::render_glow(w, h, ms));
                self.glow.push(Layer {
                    hwnd,
                    sprite,
                    rect: [x, y, w, h],
                });
            }
        }
        self.banner_rendered_text = None;
        self.rebuild_banner(&mons);
        self.cached_mons = mons;
        self.monitors = rects;
    }

    fn virtual_screen_bounds(&mut self) -> (i32, i32, i32, i32) {
        if self.cached_mons.is_empty() {
            self.cached_mons = monitors();
        }
        if self.cached_mons.is_empty() {
            return (0, 0, 1920, 1080);
        }
        let mut min_x = i32::MAX;
        let mut min_y = i32::MAX;
        let mut max_x = i32::MIN;
        let mut max_y = i32::MIN;
        for m in &self.cached_mons {
            min_x = min_x.min(m.rect[0]);
            min_y = min_y.min(m.rect[1]);
            max_x = max_x.max(m.rect[2]);
            max_y = max_y.max(m.rect[3]);
        }
        (min_x, min_y, (max_x - min_x).max(1), (max_y - min_y).max(1))
    }
}

fn shift_cue(cue: &GuideCue, dx: i32, dy: i32) -> GuideCue {
    match cue {
        GuideCue::Halo { rect, pulse, color } => GuideCue::Halo {
            rect: [rect[0] + dx, rect[1] + dy, rect[2] + dx, rect[3] + dy],
            pulse: *pulse,
            color: *color,
        },
        GuideCue::Arrow { from, to, label } => GuideCue::Arrow {
            from: [from[0] + dx, from[1] + dy],
            to: [to[0] + dx, to[1] + dy],
            label: label.clone(),
        },
        GuideCue::Pin { index, pos, label } => GuideCue::Pin {
            index: *index,
            pos: [pos[0] + dx, pos[1] + dy],
            label: label.clone(),
        },
        GuideCue::Path { points } => GuideCue::Path {
            points: points.iter().map(|p| [p[0] + dx, p[1] + dy]).collect(),
        },
        GuideCue::Pill { pos, text } => GuideCue::Pill {
            pos: [pos[0] + dx, pos[1] + dy],
            text: text.clone(),
        },
    }
}

impl Surface for WinSurface {
    fn scale(&self) -> f32 {
        self.s
    }

    fn cursor_frame(&mut self, frame: usize, alpha: u8) {
        let sp = if frame == 0 {
            &self.normal
        } else {
            &self.ripple[(frame - 1).min(self.ripple.len() - 1)]
        };
        unsafe { push(self.cursor, sp.dc, self.size, self.size, None, alpha) };
    }

    fn cursor_place(&mut self, x: f32, y: f32) {
        unsafe {
            let _ = SetWindowPos(
                self.cursor,
                None,
                x as i32 - self.tip,
                y as i32 - self.tip,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
    }

    fn cursor_visible(&mut self, on: bool) {
        unsafe {
            let _ = ShowWindow(self.cursor, if on { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
    }

    fn frame_visible(&mut self, on: bool) {
        unsafe {
            if on {
                self.build_frame();
                for l in self.glow.iter().chain(self.banner.iter()) {
                    l.push(0, true);
                    let _ = ShowWindow(l.hwnd, SW_SHOWNOACTIVATE);
                }
                let _ = SetWindowPos(
                    self.cursor,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            } else {
                for l in self.glow.iter().chain(self.banner.iter()) {
                    let _ = ShowWindow(l.hwnd, SW_HIDE);
                }
            }
        }
    }

    fn frame_alpha(&mut self, glow: f32, banner: f32) {
        unsafe {
            for l in &self.glow {
                l.push((glow.clamp(0.0, 1.0) * 255.0) as u8, false);
            }
            if let Some(b) = &self.banner {
                b.push((banner.clamp(0.0, 1.0) * 255.0) as u8, false);
            }
        }
    }

    fn annotate(&mut self, rect: Option<[i32; 4]>, label: Option<&str>) {
        self.annotation = None;
        let Some([l, t, r, b]) = rect else { return };
        let target = RECT {
            left: l,
            top: t,
            right: r,
            bottom: b,
        };
        let monitor = unsafe { MonitorFromRect(&target, MONITOR_DEFAULTTONEAREST) };
        let scale = unsafe { query_monitor_scale(monitor) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let monitor_rect = unsafe { GetMonitorInfoW(monitor, &mut info) }
            .as_bool()
            .then_some(info.rcMonitor);
        let px = |n: f32| (n * scale).round() as i32;
        let pad = px(4.0);
        let box_x = l - pad;
        let box_y = t - pad;
        let box_w = ((r - l).max(8) + pad * 2).clamp(12, 2400);
        let box_h = ((b - t).max(8) + pad * 2).clamp(12, 1600);

        let label = label.map(str::trim).filter(|text| !text.is_empty());
        let pill_h = px(20.0);
        let gap = px(2.0);
        let pill_w = label.map_or(0, |text| {
            px((text.chars().count() as f32 * 7.2 + 18.0).clamp(40.0, 360.0))
        });
        let (pill_x, pill_y) = if let Some(bounds) = monitor_rect {
            let x = box_x.clamp(bounds.left, (bounds.right - pill_w).max(bounds.left));
            let y = if box_y - pill_h - gap >= bounds.top {
                box_y - pill_h - gap
            } else {
                box_y + box_h + gap
            };
            (x, y)
        } else {
            (box_x, box_y - pill_h - gap)
        };

        let (mut x, mut y, mut right, mut bottom) = (box_x, box_y, box_x + box_w, box_y + box_h);
        if label.is_some() {
            x = x.min(pill_x);
            y = y.min(pill_y);
            right = right.max(pill_x + pill_w);
            bottom = bottom.max(pill_y + pill_h);
        }
        let (w, h) = (right - x, bottom - y);
        let mut pixels = vec![0; (w * h) as usize];
        let mut blit = |sprite: &[u32], sx: i32, sy: i32, sw: i32| {
            for (row, source) in sprite.chunks_exact(sw as usize).enumerate() {
                let start = (sy - y + row as i32) as usize * w as usize + (sx - x) as usize;
                pixels[start..start + source.len()].copy_from_slice(source);
            }
        };
        blit(
            &overlay::render_target_box(box_w, box_h, scale),
            box_x,
            box_y,
            box_w,
        );
        unsafe {
            if let Some(text) = label {
                let mut pill = overlay::render_annotation_pill(pill_w, pill_h, scale);
                let coverage = text_coverage(pill_w, pill_h, |dc| {
                    draw_overlay_text(
                        dc,
                        [px(4.0), 0, pill_w - px(4.0), pill_h],
                        text,
                        11.0 * scale,
                        700,
                        CENTERED_LABEL,
                    );
                });
                overlay::composite_text(&mut pill, &coverage);
                blit(&pill, pill_x, pill_y, pill_w);
            }
            if let Some(hwnd) = overlay_window(x, y, w, h) {
                hide_from_capture(hwnd);
                let layer = Layer {
                    hwnd,
                    sprite: Sprite::new(self.screen, w, h, &pixels),
                    rect: [x, y, w, h],
                };
                layer.push(255, true);
                let _ = ShowWindow(layer.hwnd, SW_SHOWNOACTIVATE);
                self.annotation = Some(layer);
            }
        }
    }

    fn set_banner_text(&mut self, text: Option<&str>) {
        let next = text.map(String::from);
        if next == self.banner_override {
            return;
        }
        self.banner_override = next;
        if self.cached_mons.is_empty() {
            self.cached_mons = monitors();
        }
        let mons = self.cached_mons.clone();
        unsafe {
            self.rebuild_banner(&mons);
            if let Some(b) = &self.banner {
                if self.banner_override.is_some() {
                    b.push(255, true);
                    let _ = ShowWindow(b.hwnd, SW_SHOWNOACTIVATE);
                }
            }
        }
    }

    fn set_guide(&mut self, cues: &[GuideCue]) {
        self.guide = None;
        if cues.is_empty() {
            return;
        }
        let (vx, vy, vw, vh) = self.virtual_screen_bounds();
        let shifted: Vec<GuideCue> = cues.iter().map(|c| shift_cue(c, -vx, -vy)).collect();
        // render_guide_scene takes logical coords; on Windows pixels == logical coords so pass scale=1.0
        let Some(bmp) = overlay::render_guide_scene(vw, vh, 1.0, &shifted) else {
            return;
        };
        let gx = vx + bmp.origin[0];
        let gy = vy + bmp.origin[1];
        unsafe {
            if let Some(hwnd) = overlay_window(gx, gy, bmp.w, bmp.h) {
                hide_from_capture(hwnd);
                let layer = Layer {
                    hwnd,
                    sprite: Sprite::new(self.screen, bmp.w, bmp.h, &bmp.pixels),
                    rect: [gx, gy, bmp.w, bmp.h],
                };
                layer.push(255, true);
                let _ = ShowWindow(layer.hwnd, SW_SHOWNOACTIVATE);
                self.guide = Some(layer);
            }
        }
    }

    fn show_confirm_card(&mut self, card: Option<&ConfirmCardSpec>) {
        self.confirm_card = None;
        let Some(spec) = card else {
            if let Ok(mut g) = card_state().lock() {
                *g = None;
            }
            return;
        };
        if self.cached_mons.is_empty() {
            self.cached_mons = monitors();
        }
        let mon = self
            .cached_mons
            .iter()
            .find(|m| m.primary)
            .or_else(|| self.cached_mons.first())
            .cloned()
            .unwrap_or(Mon {
                rect: [0, 0, 1920, 1080],
                work: [0, 0, 1920, 1040],
                scale: self.s,
                primary: true,
            });
        let ms = mon.scale.max(1.0);
        let (cw, ch, approve_rect, deny_rect, px) = render_confirm_card_bitmap(ms, spec);
        let [inset_x, inset_y] = CONFIRM_CARD_INSET.map(|n| (n as f32 * ms).round() as i32);
        let cx = mon.rect[2] - cw - inset_x;
        let cy = mon.work[1] + inset_y;
        if let Ok(mut g) = card_state().lock() {
            *g = Some(CardHitState {
                card_id: spec.id.clone(),
                approve_rect,
                deny_rect,
                pending_reply: None,
                armed: false,
            });
        }
        unsafe {
            if let Some(hwnd) = interactive_card_window(cx, cy, cw, ch) {
                hide_from_capture(hwnd);
                let layer = Layer {
                    hwnd,
                    sprite: Sprite::new(self.screen, cw, ch, &px),
                    rect: [cx, cy, cw, ch],
                };
                layer.push(255, true);
                let _ = ShowWindow(layer.hwnd, SW_SHOWNOACTIVATE);
                self.confirm_card = Some(layer);
            }
        }
    }

    fn poll_card_reply(&mut self) -> Option<ConfirmCardReply> {
        if let Ok(mut g) = card_state().lock() {
            if let Some(st) = g.as_mut() {
                if let Some(reply) = st.pending_reply.take() {
                    return Some(reply);
                }
            }
        }
        None
    }

    fn set_worker_cursors(&mut self, cursors: &[WorkerCursorSpec]) {
        if cursors.is_empty() {
            self.worker_cursors.clear();
            return;
        }
        self.worker_cursors
            .retain(|id, _| cursors.iter().any(|c| c.active && &c.worker_id == id));
        unsafe {
            for spec in cursors.iter().filter(|c| c.active) {
                let needs_rebuild = match self.worker_cursors.get(&spec.worker_id) {
                    Some(existing) => existing.color != spec.color || existing.label != spec.label,
                    None => true,
                };
                if needs_rebuild {
                    self.worker_cursors.remove(&spec.worker_id);
                    let (w, h, tip_off, px) =
                        overlay::render_worker_cursor_sprite(self.s, spec.color, &spec.label);
                    let wx = spec.x - tip_off;
                    let wy = spec.y - tip_off;
                    if let Some(hwnd) = overlay_window(wx, wy, w, h) {
                        hide_from_capture(hwnd);
                        let layer = Layer {
                            hwnd,
                            sprite: Sprite::new(self.screen, w, h, &px),
                            rect: [wx, wy, w, h],
                        };
                        layer.push(245, true);
                        let _ = ShowWindow(layer.hwnd, SW_SHOWNOACTIVATE);
                        self.worker_cursors.insert(
                            spec.worker_id.clone(),
                            WorkerCursorLayer {
                                layer,
                                tip_offset: tip_off,
                                color: spec.color,
                                label: spec.label.clone(),
                            },
                        );
                    }
                } else if let Some(entry) = self.worker_cursors.get_mut(&spec.worker_id) {
                    let wx = spec.x - entry.tip_offset;
                    let wy = spec.y - entry.tip_offset;
                    entry.layer.rect[0] = wx;
                    entry.layer.rect[1] = wy;
                    let _ = SetWindowPos(
                        entry.layer.hwnd,
                        None,
                        wx,
                        wy,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
            }
        }
    }

    fn pump(&mut self) {
        unsafe {
            let mut m = MSG::default();
            while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        }
    }
}
