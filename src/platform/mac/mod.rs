//! macOS backend (Accessibility + CoreGraphics + AppKit agent overlay).
//!
//! Working: window list and capture (CoreGraphics / `screencapture`), UI tree and element actions
//! (Accessibility API), background/foreground keyboard & mouse input (CGEvent), agent cursor /
//! screen-edge glow / banner / target annotation / Guide Mode / non-activating ConfirmCard (AppKit),
//! takeover detection (HID idle + frontmost app PID + Escape key state), and `fastuse doctor`.

mod ax;
mod cg;
mod overlay;

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

use crate::imaging::Frame;
use crate::platform::{
    center_in, pick_window, resolve_in, Capabilities, CaptureTarget, ClickKind, ElementMeta,
    Platform, TakeoverSnapshot, TreeRead, WindowInfo, WindowQuery,
};

const SELF_INPUT_GRACE_MS: u64 = 250;

pub struct MacPlatform {
    elements: Vec<ax::Owned>,
    meta: Vec<ElementMeta>,
    last_pid: u32,
    started_at: Instant,
    last_self_input_ms: AtomicU32,
}

impl MacPlatform {
    pub fn new() -> Result<Self, String> {
        crate::overlay::init(overlay::MacSurface::new);
        Ok(Self {
            elements: Vec::new(),
            meta: Vec::new(),
            last_pid: 0,
            started_at: Instant::now(),
            last_self_input_ms: AtomicU32::new(0),
        })
    }

    fn elapsed_ms(&self) -> u32 {
        self.started_at.elapsed().as_millis().min(u32::MAX as u128) as u32
    }
}

fn raise_pid(pid: u32) -> bool {
    ax::raise_app(pid as i32)
}

impl Platform for MacPlatform {
    fn name(&self) -> &'static str {
        "macOS"
    }

    fn capabilities(&self) -> Capabilities {
        let sr = unsafe { cg::CGPreflightScreenCaptureAccess() };
        Capabilities {
            background_input: true,
            foreground_input: true,
            window_capture: sr,
            desktop_capture: sr,
            overlay_cursor: crate::overlay::enabled(),
        }
    }

    fn list_windows(&self) -> Vec<WindowInfo> {
        cg::list(std::process::id())
            .into_iter()
            .map(|w| w.info)
            .collect()
    }

    fn exe_name(&self, pid: u32) -> String {
        cg::list(std::process::id())
            .into_iter()
            .find(|w| w.info.pid == pid)
            .map(|w| w.owner)
            .unwrap_or_default()
    }

    fn find_window(&self, q: &WindowQuery) -> Option<WindowInfo> {
        pick_window(self.list_windows(), q)
    }

    fn read_tree(
        &mut self,
        w: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
    ) -> Result<TreeRead, String> {
        let t0 = Instant::now();
        let win = ax::find_window(w.pid as i32, w.rect)?;
        let build_us = t0.elapsed().as_micros();
        let t1 = Instant::now();
        let walk = ax::walk_window(&win, max_elements, max_depth);
        self.elements = walk.elements;
        self.meta = walk.meta;
        self.last_pid = w.pid;
        Ok(TreeRead {
            text: walk.text,
            count: walk.count,
            truncated: walk.truncated,
            build_us,
            walk_us: t1.elapsed().as_micros(),
            incremental: false,
            reused_nodes: 0,
        })
    }

    fn element_count(&self) -> usize {
        self.elements.len()
    }

    fn resolve_target(&self, target: &str) -> Result<usize, String> {
        resolve_in(&self.meta, target)
    }

    fn element_center(&self, i: usize) -> Option<(i32, i32)> {
        center_in(&self.meta, i)
    }

    fn element_rect(&self, i: usize) -> Option<[i32; 4]> {
        self.meta.get(i).map(|m| m.rect)
    }

    fn element_value(&self, i: usize) -> Option<String> {
        self.elements.get(i).and_then(ax::value_of)
    }

    fn click_element(&mut self, i: usize) -> Result<String, String> {
        let center = self.element_center(i);
        let pid = self.last_pid;
        let el = self
            .elements
            .get(i)
            .ok_or_else(|| format!("no element [{i}] in snapshot"))?;
        match ax::press(el) {
            Ok(how) => Ok(how.to_string()),
            Err(e) => {
                if pid != 0 {
                    if let Some((cx, cy)) = center {
                        if let Ok(how) =
                            cg::click_point(pid as i32, cx, cy, ClickKind::Single, false)
                        {
                            return Ok(format!("{how} (AX fallback)"));
                        }
                    }
                }
                Err(e)
            }
        }
    }

    fn set_value(&mut self, i: usize, value: &str) -> Result<(), String> {
        let el = self
            .elements
            .get(i)
            .ok_or_else(|| format!("no element [{i}] in snapshot"))?;
        ax::set_value(el, value)
    }

    fn type_text(
        &mut self,
        w: Option<&WindowInfo>,
        el: Option<usize>,
        text: &str,
        foreground: bool,
    ) -> Result<String, String> {
        if let Some(e) = el.and_then(|i| self.elements.get(i)) {
            ax::focus(e);
        }
        let pid = w
            .map(|w| w.pid)
            .or(if self.last_pid != 0 {
                Some(self.last_pid)
            } else {
                None
            })
            .ok_or("type_text needs a window")?;
        if foreground && !raise_pid(pid) {
            return Err("could not activate the target app for foreground typing".into());
        }
        let n = cg::type_text(pid as i32, text, foreground);
        Ok(format!(
            "type_text {n} chars via CGEvent ({})",
            if foreground {
                "foreground"
            } else {
                "background"
            }
        ))
    }

    fn press_key(&mut self, w: &WindowInfo, key: &str) -> Result<String, String> {
        let k = cg::vk(key).ok_or_else(|| format!("unknown key '{key}'"))?;
        cg::post_key(w.pid as i32, k, 0, false);
        Ok(format!("press_key {key} via CGEventPostToPid (background)"))
    }

    fn hotkey(&mut self, w: &WindowInfo, keys: &str) -> Result<String, String> {
        let fg = raise_pid(w.pid);
        cg::hotkey(w.pid as i32, keys, fg)?;
        Ok(format!(
            "hotkey {keys} via CGEvent ({})",
            if fg { "foreground" } else { "background" }
        ))
    }

    fn click_point(
        &mut self,
        w: &WindowInfo,
        x: i32,
        y: i32,
        kind: ClickKind,
        foreground: bool,
    ) -> Result<String, String> {
        if foreground && !raise_pid(w.pid) {
            return Err("could not activate the target app for foreground click".into());
        }
        cg::click_point(
            w.pid as i32,
            w.rect.left + x,
            w.rect.top + y,
            kind,
            foreground,
        )
    }

    fn scroll(
        &mut self,
        w: &WindowInfo,
        _el: Option<usize>,
        direction: &str,
        amount: i32,
    ) -> Result<String, String> {
        cg::scroll(w.pid as i32, direction, amount)
    }

    fn grab(&mut self, t: CaptureTarget, screen_mode: bool) -> Result<Frame, String> {
        cg::grab(t, screen_mode)
    }

    fn move_cursor(&self, x: i32, y: i32, click: bool) {
        crate::overlay::go(x, y, click);
    }

    fn ping_overlay(&self, active: bool) {
        crate::overlay::set_active(active);
    }

    fn dismiss_overlay(&self) -> Option<f64> {
        crate::overlay::dismiss_frame()
    }

    fn annotate_target(&self, rect: Option<[i32; 4]>, label: Option<String>) {
        crate::overlay::annotate(rect, label);
    }

    fn takeover_snapshot(&self, expected_fg_window: Option<i64>) -> TakeoverSnapshot {
        let fg_pid = expected_fg_window
            .and_then(|wid| {
                cg::list(std::process::id())
                    .into_iter()
                    .find(|w| w.info.id == wid)
                    .map(|w| w.info.pid as isize)
            })
            .or_else(|| expected_fg_window.and_then(|_| cg::frontmost_pid().map(|p| p as isize)));
        TakeoverSnapshot {
            input_tick: self.elapsed_ms().max(1),
            fg_window: fg_pid,
        }
    }

    fn mark_self_input(&self, snapshot: &mut TakeoverSnapshot) {
        let now = self.elapsed_ms().max(1);
        self.last_self_input_ms.store(now, Ordering::Relaxed);
        snapshot.input_tick = now;
    }

    fn check_takeover(&self, snapshot: &TakeoverSnapshot, check_escape: bool) -> Option<String> {
        if check_escape && cg::escape_down() {
            return Some("desktop task cancelled: Escape key pressed by user".into());
        }
        if let Some(expected_pid) = snapshot.fg_window {
            if let Some(cur_pid) = cg::frontmost_pid() {
                if cur_pid as isize != expected_pid {
                    return Some("desktop task cancelled: user switched foreground app".into());
                }
            }
        }
        if snapshot.input_tick != 0 {
            let idle_s = cg::seconds_since_last_user_input();
            if idle_s.is_finite() && idle_s >= 0.0 {
                let idle_ms = (idle_s * 1000.0) as u64;
                let now_ms = self.elapsed_ms() as u64;
                let last_event_ms = now_ms.saturating_sub(idle_ms);
                let last_self = self.last_self_input_ms.load(Ordering::Relaxed) as u64;
                let min_event_ms = if last_self > 0 {
                    (snapshot.input_tick as u64).max(last_self.saturating_add(SELF_INPUT_GRACE_MS))
                } else {
                    (snapshot.input_tick as u64).saturating_add(35)
                };
                if last_event_ms > min_event_ms {
                    return Some("desktop task cancelled: user input detected".into());
                }
            }
        }
        None
    }

    fn doctor(&self) -> String {
        let ax_ok = ax::trusted();
        let sr_ok = unsafe { cg::CGPreflightScreenCaptureAccess() };
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "?".into());
        let wins = cg::list(std::process::id());
        let titled = wins.iter().filter(|w| w.info.title.contains(" — ")).count();
        let mut s = String::new();
        s += &format!(
            "fastuse {} on macOS\nbinary: {exe}\n\n",
            env!("CARGO_PKG_VERSION")
        );
        s += &format!(
            "Accessibility:    {}\n",
            if ax_ok {
                "granted"
            } else {
                "NOT granted: needed to read and press elements"
            }
        );
        s += &format!(
            "Screen Recording: {}\n",
            if sr_ok {
                "granted"
            } else {
                "NOT granted: window titles stay hidden (app names still work); screenshots need it"
            }
        );
        s += &format!(
            "Visible windows:  {} ({} with titles)\n\n",
            wins.len(),
            titled
        );
        if !ax_ok || !sr_ok {
            s += "macOS attaches these permissions to the app that LAUNCHED fastuse (Terminal, iTerm,\n";
            s += "Antigravity, or agy's host app), not to fastuse itself. Open System Settings > Privacy &\n";
            s += "Security > Accessibility (and Screen Recording), add that app, turn it on, then QUIT AND\n";
            s += "REOPEN that app: a running process does not pick up a new grant.\n";
        } else {
            s += "Permissions look good.\n";
        }
        s
    }
}

/// AppKit must own the main thread: it runs the application loop (which serves the overlay
/// windows) while the MCP server runs on a worker thread and exits the process when it is done.
/// The app is an "accessory": no Dock icon, no menu bar, and it never takes keyboard focus.
pub fn run_app<F>(f: F) -> i32
where
    F: FnOnce(Box<dyn Platform>) -> i32 + Send + 'static,
{
    let Some(mtm) = MainThreadMarker::new() else {
        eprintln!("fastuse: must start on the main thread");
        return 1;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    std::thread::spawn(move || {
        let code = match MacPlatform::new() {
            Ok(p) => f(Box::new(p)),
            Err(e) => {
                eprintln!("fastuse: {e}");
                1
            }
        };
        let _ = crate::overlay::clear_all_sync(250);
        std::process::exit(code);
    });
    app.run();
    0
}
