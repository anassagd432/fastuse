//! Windows backend: UI Automation for the tree and actions, window messages and SendInput for
//! input, PrintWindow/GDI for capture, a layered window for the agent cursor.

mod capture;
mod cursor;
pub(crate) use cursor::capsule;
mod enumerate;
pub(crate) mod input;
pub(crate) mod ocr;
mod uia;

pub(crate) use cursor::render_confirm_card_bitmap;

use crate::imaging::Frame;
use crate::platform::{
    Capabilities, CaptureTarget, ClickKind, Platform, TakeoverSnapshot, TreeRead, WindowInfo,
    WindowQuery,
};

pub fn list_visible_exe_names() -> Vec<String> {
    let mut names = Vec::new();
    for w in enumerate::list() {
        let exe = enumerate::exe_name(w.pid);
        if !exe.is_empty() && !names.contains(&exe) {
            names.push(exe);
        }
    }
    names
}

pub struct WinPlatform {
    uia: uia::Uia,
}

impl WinPlatform {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
                windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );
        }
        cursor::init();
        let uia = uia::Uia::new().map_err(|e| format!("UI Automation init failed: {e}"))?;
        Ok(Self { uia })
    }
}

impl Platform for WinPlatform {
    fn name(&self) -> &'static str {
        "Windows"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            background_input: true,
            foreground_input: true,
            window_capture: true,
            desktop_capture: true,
            overlay_cursor: cursor::enabled(),
        }
    }

    fn list_windows(&self) -> Vec<WindowInfo> {
        enumerate::list()
    }

    fn exe_name(&self, pid: u32) -> String {
        enumerate::exe_name(pid)
    }

    fn find_window(&self, q: &WindowQuery) -> Option<WindowInfo> {
        enumerate::find(q)
    }

    fn read_tree(
        &mut self,
        w: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
    ) -> Result<TreeRead, String> {
        self.uia.read(w.id as isize, max_elements, max_depth)
    }

    fn element_count(&self) -> usize {
        self.uia.element_count()
    }

    fn resolve_target(&self, target: &str) -> Result<usize, String> {
        self.uia.resolve_target(target)
    }

    fn element_center(&self, i: usize) -> Option<(i32, i32)> {
        self.uia.center_of(i)
    }

    fn element_rect(&self, i: usize) -> Option<[i32; 4]> {
        self.uia.rect_of(i)
    }

    fn element_value(&self, i: usize) -> Option<String> {
        self.uia.value_of(i)
    }

    fn click_element(&mut self, i: usize) -> Result<String, String> {
        let center = self.uia.center_of(i);
        let el = self
            .uia
            .element(i)
            .ok_or_else(|| format!("no element [{i}] in snapshot"))?;
        let res = match input::invoke(el) {
            Ok(how) => Ok(how.to_string()),
            Err(e) => {
                if let Some((cx, cy)) = center {
                    if cx <= -30000 || cy <= -30000 {
                        return Err("target window appears minimized/offscreen; retry with delivery_mode:\"foreground\" to restore and click it".into());
                    }
                    if let Ok(how) = input::click_screen_bg(cx, cy) {
                        Ok(format!("{how} (UIA fallback)"))
                    } else {
                        Err(e)
                    }
                } else {
                    Err(e)
                }
            }
        };
        if res.is_ok() {
            self.uia.mark_all_mutated();
        }
        res
    }

    fn set_value(&mut self, i: usize, value: &str) -> Result<(), String> {
        let el = self
            .uia
            .element(i)
            .ok_or_else(|| format!("no element [{i}] in snapshot"))?;
        let res = input::set_value(el, value);
        if res.is_ok() {
            self.uia.mark_all_mutated();
        }
        res
    }

    fn type_text(
        &mut self,
        w: Option<&WindowInfo>,
        el: Option<usize>,
        text: &str,
        foreground: bool,
    ) -> Result<String, String> {
        if let Some(u) = el.and_then(|i| self.uia.element(i)) {
            unsafe {
                let _ = u.SetFocus();
            }
        }
        if let Some(w) = w {
            self.uia.mark_mutated(w.id as isize);
        } else {
            self.uia.mark_all_mutated();
        }
        if foreground {
            let w = w.ok_or("foreground typing needs a window")?;
            if !input::raise(w.id as isize) {
                return Err("could not bring the window to the foreground; text not sent".into());
            }
            let n = input::send_text_foreground(text);
            return Ok(format!("type_text {n} chars via SendInput (foreground)"));
        }
        let target = el
            .and_then(|i| self.uia.element(i))
            .and_then(input::element_hwnd)
            .or_else(|| w.map(|w| input::focus_target(w.id as isize)))
            .ok_or("type_text needs a window (window or window_id) when the element has no window of its own")?;
        let n = input::post_text(target, text);
        Ok(format!("type_text {n} chars via WM_CHAR (background)"))
    }

    fn press_key(&mut self, w: &WindowInfo, key: &str) -> Result<String, String> {
        self.uia.mark_mutated(w.id as isize);
        let vk = input::vk(key).ok_or_else(|| format!("unknown key '{key}'"))?;
        input::post_key(input::focus_target(w.id as isize), vk);
        Ok(format!(
            "press_key {key} via WM_KEYDOWN/UP (background, no modifiers)"
        ))
    }

    fn hotkey(&mut self, w: &WindowInfo, keys: &str) -> Result<String, String> {
        self.uia.mark_mutated(w.id as isize);
        input::hotkey(w.id as isize, keys)?;
        Ok(format!("hotkey {keys} via SendInput (foreground)"))
    }

    fn click_point(
        &mut self,
        w: &WindowInfo,
        x: i32,
        y: i32,
        kind: ClickKind,
        foreground: bool,
    ) -> Result<String, String> {
        self.uia.mark_mutated(w.id as isize);
        input::click_xy(
            w.id as isize,
            w.rect.left,
            w.rect.top,
            x,
            y,
            kind == ClickKind::Double,
            kind == ClickKind::Right,
            foreground,
        )
    }

    fn scroll(
        &mut self,
        w: &WindowInfo,
        el: Option<usize>,
        direction: &str,
        amount: i32,
    ) -> Result<String, String> {
        self.uia.mark_mutated(w.id as isize);
        // Layer 2: Try UIA ScrollPattern directly on target element if it exposes one.
        if let Some(u) = el.and_then(|i| self.uia.element(i)) {
            if let Ok(msg) = input::scroll_uia_verified(u, direction, amount) {
                return Ok(msg);
            }
        }
        let (sx, sy) = el.and_then(|i| self.uia.center_of(i)).unwrap_or((
            (w.rect.left + w.rect.right) / 2,
            (w.rect.top + w.rect.bottom) / 2,
        ));
        input::scroll_xy(w.id as isize, sx, sy, direction, amount)
    }

    fn scroll_region(
        &mut self,
        w: &WindowInfo,
        region: &str,
        direction: &str,
        amount: i32,
    ) -> Result<String, String> {
        self.uia.mark_mutated(w.id as isize);
        let win_rc = [w.rect.left, w.rect.top, w.rect.right, w.rect.bottom];
        if let Some((container, rc)) =
            self.uia
                .find_scrollable_in_region(w.id as isize, win_rc, Some(region))
        {
            let cx = (rc[0] + rc[2]) / 2;
            let cy = (rc[1] + rc[3]) / 2;
            cursor::go(cx, cy, false);
            if let Ok(msg) = input::scroll_uia_verified(&container, direction, amount) {
                return Ok(format!("{msg} [region={region}]"));
            }
            return input::scroll_xy(w.id as isize, cx, cy, direction, amount)
                .map(|m| format!("{m} [region={region} container fallback]"));
        }
        // Spatial geometric fallback within window bounds (`left`=20%, `right`=80%, `main`=58%).
        let ww = (w.rect.right - w.rect.left).max(1);
        let wh = (w.rect.bottom - w.rect.top).max(1);
        let x_ratio = match region.to_ascii_lowercase().as_str() {
            "left" | "sidebar" => 0.20,
            "right" => 0.80,
            "main" => 0.58,
            _ => 0.50,
        };
        let sx = w.rect.left + (ww as f32 * x_ratio).round() as i32;
        let sy = w.rect.top + (wh as f32 * 0.52).round() as i32;
        cursor::go(sx, sy, false);
        input::scroll_xy(w.id as isize, sx, sy, direction, amount)
            .map(|m| format!("{m} [region={region} spatial]"))
    }

    fn resolve_ocr_target(
        &mut self,
        w: &WindowInfo,
        needle: &str,
    ) -> Result<((i32, i32), [i32; 4]), String> {
        let frame = capture::grab(CaptureTarget::Window(w.id), false)?;
        let scan = ocr::recognize_frame(&frame, w.rect.left, w.rect.top)?;
        scan.find_target(needle).ok_or_else(|| {
            format!(
                "OCR scanned {:.1}ms ({} lines) in \"{}\" but did not find '{}'",
                scan.elapsed_ms,
                scan.lines.len(),
                w.title,
                needle
            )
        })
    }

    fn grab(&mut self, t: CaptureTarget, screen_mode: bool) -> Result<Frame, String> {
        capture::grab(t, screen_mode)
    }

    fn move_cursor(&self, x: i32, y: i32, click: bool) {
        cursor::go(x, y, click);
    }

    fn ping_overlay(&self, active: bool) {
        cursor::set_active(active);
    }

    fn dismiss_overlay(&self) -> Option<f64> {
        cursor::dismiss_frame()
    }

    fn annotate_target(&self, rect: Option<[i32; 4]>, label: Option<String>) {
        cursor::annotate(rect, label);
    }

    fn takeover_snapshot(&self, expected_fg_window: Option<i64>) -> TakeoverSnapshot {
        input::clear_escape_latch();
        TakeoverSnapshot {
            input_tick: input::last_input_tick().max(input::last_self_input_tick()),
            fg_window: expected_fg_window.map(|id| id as isize),
        }
    }

    fn mark_self_input(&self, snapshot: &mut TakeoverSnapshot) {
        input::mark_self_input();
        snapshot.input_tick = input::last_input_tick().max(input::last_self_input_tick());
    }

    fn check_takeover(&self, snapshot: &TakeoverSnapshot, check_escape: bool) -> Option<String> {
        if check_escape && input::escape_pressed() {
            return Some("desktop task cancelled: Escape key pressed by user".into());
        }
        if let Some(expected) = snapshot.fg_window {
            let cur = input::foreground_hwnd();
            if cur != 0 && cur != expected {
                return Some("desktop task cancelled: user switched foreground window".into());
            }
        }
        let now_tick = input::last_input_tick();
        let baseline = snapshot.input_tick.max(input::last_self_input_tick());
        if snapshot.input_tick != 0 && now_tick > baseline.saturating_add(35) {
            return Some("desktop task cancelled: user input detected".into());
        }
        None
    }

    fn invalidate_cache(&mut self, window_id: i64) {
        self.uia.invalidate(window_id as isize);
    }

    fn doctor(&self) -> String {
        let win_count = enumerate::list().len();
        let overlay = if cursor::enabled() {
            "ready"
        } else {
            "disabled"
        };
        let ocr_st = if ocr::probe_ocr_available() {
            "WinRT OCR ready"
        } else {
            "WinRT OCR unavailable (no language pack)"
        };
        let cap_st = if capture::dxgi_available() {
            "DXGI D3D11 capture active"
        } else {
            "GDI PrintWindow capture"
        };
        if win_count > 0 {
            format!(
                "Windows: UI Automation OK, {ocr_st}, {cap_st}, Per-Monitor v2 HiDPI aware, background input OK, overlay {overlay} ({win_count} visible windows)."
            )
        } else {
            format!(
                "Windows: UI Automation OK, {ocr_st}, {cap_st}, Per-Monitor v2 HiDPI aware, background input OK, overlay {overlay}."
            )
        }
    }
}
