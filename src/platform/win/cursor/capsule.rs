//! Windows interaction surface. All HWND/GDI work stays on the owning thread.
use super::{draw_overlay_text, push, query_monitor_scale, text_coverage, Sprite};
use crate::{
    companion::{apply_hud_action, render_wing_icon, HudAction},
    control::TaskRegistry,
    permissions::{PermissionManager, UiPermissionMode},
};
use std::{
    os::windows::process::CommandExt,
    sync::{
        atomic::{AtomicBool, AtomicIsize, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};
include!("tray.rs");

const TRAY: u32 = WM_APP + 10;
const SUMMON: u32 = WM_APP + 11;
static OWNER: AtomicIsize = AtomicIsize::new(0);
static HELD: AtomicBool = AtomicBool::new(false);
static FALLBACK: AtomicBool = AtomicBool::new(false);
static TEXT: AtomicBool = AtomicBool::new(false);
static EVENTS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
#[cfg(feature = "realtime")]
pub(crate) mod voice;
fn event(n: u32) {
    EVENTS.lock().unwrap().push(n)
}
fn key(space: bool, down: bool, right: bool, other: bool, held: &AtomicBool) -> (bool, bool) {
    if !space {
        return (false, false);
    }
    if !down {
        return (held.swap(false, Ordering::Relaxed), false);
    }
    if held.load(Ordering::Relaxed) {
        return (true, false);
    }
    if !right || other {
        return (false, false);
    }
    held.store(true, Ordering::Relaxed);
    (true, true)
}
// AltGr may generate a left-Control down with the same timestamp as right Alt.
// A distinct held Control belongs to a different chord.
static CONTROL_DOWN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static ALTGR_CONTROL: AtomicBool = AtomicBool::new(false);
fn paired_control(control: u32, alt: u32) -> bool {
    control != 0 && alt.wrapping_sub(control) <= 1
}
unsafe extern "system" fn keyboard(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == 0 {
        let k = &*(l.0 as *const KBDLLHOOKSTRUCT);
        let down = !k.flags.contains(LLKHF_UP);
        if k.vkCode == u32::from(VK_LCONTROL.0) {
            CONTROL_DOWN.store(if down { k.time } else { 0 }, Ordering::Relaxed);
            if !down {
                ALTGR_CONTROL.store(false, Ordering::Relaxed);
            }
        }
        if k.vkCode == u32::from(VK_RMENU.0) {
            ALTGR_CONTROL.store(
                down && paired_control(CONTROL_DOWN.load(Ordering::Relaxed), k.time),
                Ordering::Relaxed,
            );
        }
        if k.vkCode == 32 && !k.flags.contains(LLKHF_INJECTED) {
            let pressed = |vk: VIRTUAL_KEY| GetAsyncKeyState(vk.0 as i32) < 0;
            let (eat, toggle) = key(
                true,
                !k.flags.contains(LLKHF_UP),
                pressed(VK_RMENU) && !FALLBACK.load(Ordering::Relaxed),
                (pressed(VK_LCONTROL) && !ALTGR_CONTROL.load(Ordering::Relaxed))
                    || [VK_LMENU, VK_SHIFT, VK_RCONTROL, VK_LWIN, VK_RWIN]
                        .into_iter()
                        .any(pressed),
                &HELD,
            );
            if toggle {
                let _ = PostMessageW(
                    Some(HWND(OWNER.load(Ordering::Relaxed) as _)),
                    SUMMON,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            if eat {
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(None, code, w, l)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Hidden,
    Idle,
    #[cfg_attr(not(feature = "realtime"), allow(dead_code))]
    Connecting,
    Active,
    OrbListening,
    Paused,
}
impl Phase {
    fn dimensions(self) -> (i32, i32) {
        match self {
            Self::Idle => (310, 44),
            Self::Connecting => (232, 44),
            Self::Active => (412, 46),
            Self::OrbListening => (164, 40),
            Self::Paused => (306, 44),
            Self::Hidden => (0, 0),
        }
    }
    fn title(self) -> &'static str {
        match self {
            Self::Hidden => "FastUse",
            Self::Idle => "Control computer",
            Self::Connecting => "Starting voice…",
            Self::Active => "Talk or type",
            Self::Paused => "Paused",
            Self::OrbListening => "Listening",
        }
    }
    fn place(self, r: RECT, s: f32) -> (i32, i32) {
        let (w, h) = self.dimensions();
        if matches!(self, Self::Idle | Self::Connecting) {
            (
                (r.left + r.right - (w as f32 * s).round() as i32) / 2,
                r.top + (12. * s).round() as i32,
            )
        } else {
            (
                r.right - ((w + 14) as f32 * s).round() as i32,
                r.bottom - ((h + 14) as f32 * s).round() as i32,
            )
        }
    }
}
pub(super) fn pointer(size: i32, s: f32, ring: Option<(f32, f32)>) -> Vec<u32> {
    let mut px = vec![0; (size * size) as usize];
    let n = (30. * s).round() as i32;
    let img = render_wing_icon(n);
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - 20. * s;
            let dy = y as f32 - 20. * s;
            let i = (y * size + x) as usize;
            if let Some((r, a)) = ring {
                if (dx.hypot(dy) - r * s).abs() < s {
                    px[i] = premul(0x439fff, (a * 180.) as u32);
                }
            }
            let u = (0.888 * n as f32 - (dx + dy) * std::f32::consts::FRAC_1_SQRT_2).round() as i32;
            let v = (0.5 * n as f32 + (dx - dy) * std::f32::consts::FRAC_1_SQRT_2).round() as i32;
            if (0..n).contains(&u) && (0..n).contains(&v) {
                let c = img[(v * n + u) as usize];
                if c >> 24 > 0 {
                    px[i] = c;
                }
            }
        }
    }
    px
}
fn premul(rgb: u32, a: u32) -> u32 {
    let c = |shift: u32| ((rgb >> shift) & 255) * a / 255;
    a << 24 | c(16) << 16 | c(8) << 8 | c(0)
}
struct Canvas {
    w: i32,
    h: i32,
    s: f32,
    px: Vec<u32>,
}
impl Canvas {
    fn new(w: i32, h: i32, s: f32) -> Self {
        let w = (w as f32 * s).round() as i32;
        let h = (h as f32 * s).round() as i32;
        Self {
            w,
            h,
            s,
            px: vec![0; (w * h) as usize],
        }
    }
    fn rect(&mut self, [x, y, w, h]: [i32; 4], radius: f32, rgb: u32, alpha: u32) {
        let s = self.s;
        let r = radius * s;
        for j in ((y as f32 * s) as i32).max(0)..(((y + h) as f32 * s).ceil() as i32).min(self.h) {
            for i in
                ((x as f32 * s) as i32).max(0)..(((x + w) as f32 * s).ceil() as i32).min(self.w)
            {
                let dx = (i as f32 + 0.5 - (x as f32 + w as f32 * 0.5) * s).abs()
                    - w as f32 * s * 0.5
                    + r;
                let dy = (j as f32 + 0.5 - (y as f32 + h as f32 * 0.5) * s).abs()
                    - h as f32 * s * 0.5
                    + r;
                let d = dx.max(0.).hypot(dy.max(0.)) + dx.max(dy).min(0.) - r;
                if d < 0.5 {
                    let p = &mut self.px[(j * self.w + i) as usize];
                    *p = premul(rgb, (alpha as f32 * (0.5 - d).min(1.)) as u32).max(if d > 0.0 {
                        *p
                    } else {
                        0
                    });
                }
            }
        }
    }
    fn label(&mut self, rc: [i32; 4], txt: &str, sz: f32, flags: DRAW_TEXT_FORMAT) {
        let s = self.s;
        let mask = unsafe {
            text_coverage(self.w, self.h, |dc| {
                draw_overlay_text(
                    dc,
                    rc.map(|x| (x as f32 * s).round() as i32),
                    txt,
                    sz * s,
                    500,
                    flags,
                )
            })
        };
        for (p, a) in self.px.iter_mut().zip(mask) {
            if a != 0 {
                let c = |i: u32| (((*p >> i) & 255) * (255 - a as u32) / 255 + a as u32) << i;
                *p = c(24) | c(16) | c(8) | c(0)
            }
        }
    }
    fn wing(&mut self, n: i32) {
        let n = (n as f32 * self.s).round() as i32;
        let img = render_wing_icon(n);
        for y in 0..n {
            for x in 0..n {
                self.px[((y + (self.h - n) / 2) * self.w + x + (self.w - n) / 2) as usize] =
                    img[(y * n + x) as usize];
            }
        }
    }
    unsafe fn present(&self, h: HWND, x: i32, y: i32) {
        let sprite = Sprite::new(HDC::default(), self.w, self.h, &self.px);
        push(h, sprite.dc, self.w, self.h, Some((x, y)), 255);
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
    }
}
const LABEL: DRAW_TEXT_FORMAT =
    DRAW_TEXT_FORMAT(DT_SINGLELINE.0 | DT_VCENTER.0 | DT_END_ELLIPSIS.0);
fn render(phase: Phase, s: f32, t: f32, hc: bool) -> Canvas {
    let (w, h) = phase.dimensions();
    let mut b = Canvas::new(w, h, s);
    let blue = if hc { 0x0052ab } else { 0x147bf3 };
    b.rect(
        [0, 0, w, h],
        h as f32 / 2.,
        0xffffff,
        if hc { 255 } else { 75 },
    );
    b.rect(
        [1, 1, w - 2, h - 2],
        h as f32 / 2. - 1.,
        if hc { 0 } else { 0x0e141b },
        if hc { 255 } else { 224 },
    );
    let start = if phase == Phase::Active { 42 } else { 32 };
    b.label([start, 0, w - 48, h], phase.title(), 13.5, LABEL);
    match phase {
        Phase::Idle | Phase::Paused => {
            b.rect([14, 18, 8, 8], 4., 0x3c9bff, 255);
            let (bw, txt) = if phase == Phase::Idle {
                (54, "Mic")
            } else {
                (88, "Continue")
            };
            b.rect([w - bw - 10, 8, bw, 28], 14., blue, 255);
            b.label([w - bw - 10, 8, w - 10, 36], txt, 13., LABEL | DT_CENTER);
        }
        Phase::Active | Phase::OrbListening => {
            if phase == Phase::Active {
                b.label([10, 0, 34, h], "×", 21., LABEL | DT_CENTER);
                for i in 0..3 {
                    let y = 21 + (3. * (t * 5. + i as f32).sin()).round() as i32;
                    b.rect([335 + i * 8, y, 4, 4], 2., 0x52afff, 255);
                }
            } else {
                b.rect([14, 16, 8, 8], 4., blue, 255)
            }
            let d = if h == 46 { 30 } else { 26 };
            b.rect(
                [w - d - 10, (h - d) / 2, d, d],
                d as f32 / 2.,
                0xffffff,
                255,
            );
            b.rect([w - 15 - d / 2, h / 2 - 5, 10, 10], 2., 0x11151c, 255);
        }
        Phase::Connecting => {
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::FRAC_PI_4 + t * 4.;
                b.rect(
                    [16 + (6. * a.cos()) as i32, 21 + (6. * a.sin()) as i32, 3, 3],
                    1.5,
                    0x52afff,
                    80 + i * 24,
                );
            }
        }
        Phase::Hidden => {}
    }
    b
}

static RESTART: AtomicIsize = AtomicIsize::new(0);
unsafe extern "system" fn wnd(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let id = GetWindowLongPtrW(h, GWLP_USERDATA) as u32;
    match m {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as _),
        WM_NCHITTEST if id >= 20 => {
            let mut r = RECT::default();
            let _ = GetWindowRect(h, &mut r);
            let x = (l.0 as i16) as i32;
            return LRESULT(if x < r.right - (r.bottom - r.top).min(36) {
                HTTRANSPARENT
            } else {
                HTCLIENT as i32
            } as _);
        }
        WM_LBUTTONUP => {
            if id >= 20 {
                event(id)
            } else {
                event(1000 + (l.0 as u16) as u32)
            }
        }
        TRAY if matches!(
            l.0 as u32,
            WM_LBUTTONUP | WM_RBUTTONUP | WM_CONTEXTMENU | 0x400 | 0x401
        ) =>
        {
            event(99)
        }
        WM_HOTKEY => event(if w.0 == 2 { 1 } else { 4 }),
        WM_CLOSE => event(10),
        WM_POWERBROADCAST => {
            HELD.store(false, Ordering::Relaxed);
            CONTROL_DOWN.store(0, Ordering::Relaxed);
            ALTGR_CONTROL.store(false, Ordering::Relaxed);
            event(15);
        }
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_DPICHANGED => event(15),
        SUMMON => event(1),
        n if n == SUMMON + 1 => event(35),
        _ if m == RESTART.load(Ordering::Relaxed) as u32 => event(16),
        _ => return DefWindowProcW(h, m, w, l),
    }
    LRESULT(0)
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
unsafe fn menu(h: HWND, phase: Phase, provider: &str, take: bool, pm: &PermissionManager) -> u32 {
    let Ok(menu) = CreatePopupMenu() else {
        return 0;
    };
    pm.reload_from_disk();
    let add = |id: usize, label: &str, checked: bool| {
        let flags = if id == 0 {
            MF_SEPARATOR
        } else if checked {
            MF_CHECKED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(menu, flags, id, PCWSTR(wide(label).as_ptr()));
    };
    add(
        1,
        if phase == Phase::Hidden {
            "Show FastUse"
        } else {
            "Hide FastUse"
        },
        false,
    );
    add(2, "Microphone", {
        #[cfg(feature = "realtime")]
        {
            voice::mic() && voice::running()
        }
        #[cfg(not(feature = "realtime"))]
        {
            false
        }
    });
    add(5, "Type a message…", false);
    add(6, "Text Only Replies", TEXT.load(Ordering::Relaxed));
    add(0, "", false);
    add(11, "Provider · Auto", provider == "auto");
    add(12, "Provider · OpenAI", provider == "openai");
    add(13, "Provider · Gemini", provider == "gemini");
    add(14, "Guide", !take);
    add(17, "Takeover", take);
    add(0, "", false);
    add(
        7,
        "Ask Each Session",
        pm.mode() != UiPermissionMode::AlwaysAllowUi,
    );
    add(
        8,
        "Always Allow UI",
        pm.mode() == UiPermissionMode::AlwaysAllowUi,
    );
    add(9, "Revoke UI permissions", false);
    add(
        18,
        "Use Ctrl+Shift+Space instead of AltGr+Space",
        FALLBACK.load(Ordering::Relaxed),
    );
    add(19, "Settings…", false);
    add(0, "", false);
    for worker in crate::parallel::global_dashboard().snapshots() {
        add(
            100 + worker.ordinal,
            &format!("Stop W{} · {}", worker.ordinal, worker.state.as_str()),
            false,
        );
    }
    add(
        3,
        if phase == Phase::Paused {
            "Continue"
        } else {
            "Pause"
        },
        false,
    );
    add(4, "Stop all\tCtrl+Alt+Shift+X", false);
    add(10, "Quit FastUse", false);
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(h);
    let id = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        Some(0),
        h,
        None,
    );
    let _ = PostMessageW(Some(h), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
    id.0 as u32
}
fn preference() -> std::path::PathBuf {
    crate::browser::data_dir().join("capsule.json")
}
fn save(provider: &str, take: bool) -> Result<(), String> {
    let p = preference();
    crate::fsutil::private_dir(p.parent().unwrap())?;
    crate::fsutil::atomic_write(&p,serde_json::json!({"text":TEXT.load(Ordering::Relaxed),"fallback":FALLBACK.load(Ordering::Relaxed),"provider":provider,"takeover":take}).to_string().as_bytes(),true)
}
fn note(notes: &mut Vec<String>, txt: &str) {
    let clean: String = crate::fsutil::sanitize_bidi(txt.trim())
        .chars()
        .take(240)
        .collect();
    if !clean.is_empty() && !notes.contains(&clean) {
        notes.insert(0, clean);
        notes.truncate(6);
    }
}
unsafe fn display() -> (RECT, f32, bool, bool) {
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as _,
        ..Default::default()
    };
    let _ = GetMonitorInfoW(mon, &mut mi);
    let mut motion = windows::core::BOOL(0);
    let _ = SystemParametersInfoW(
        SPI_GETCLIENTAREAANIMATION,
        0,
        Some((&mut motion as *mut windows::core::BOOL).cast()),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    );
    let mut hc = [0u32; 4];
    hc[0] = 16;
    let _ = SystemParametersInfoW(
        SPI_GETHIGHCONTRAST,
        16,
        Some(hc.as_mut_ptr().cast()),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    );
    (
        mi.rcWork,
        query_monitor_scale(mon),
        motion.as_bool(),
        hc[1] & 1 != 0,
    )
}
unsafe fn create(id: u32) -> Result<HWND, String> {
    let mut style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE;
    if id == 2 {
        style |= WS_EX_TRANSPARENT
    }
    let h = CreateWindowExW(
        style,
        w!("FastUseCapsule"),
        w!("FastUse"),
        WS_POPUP,
        0,
        0,
        1,
        1,
        None,
        None,
        None,
        None,
    )
    .map_err(|e| e.to_string())?;
    super::hide_from_capture(h);
    SetWindowLongPtrW(h, GWLP_USERDATA, id as _);
    Ok(h)
}
unsafe fn name(h: HWND, s: &str) {
    let _ = SetWindowTextW(h, PCWSTR(wide(s).as_ptr()));
}
unsafe fn hide(h: HWND) {
    let _ = ShowWindow(h, SW_HIDE);
}
unsafe fn fallback(on: bool) -> bool {
    if on && RegisterHotKey(None, 2, MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT, 32).is_err() {
        return false;
    }
    if !on {
        let _ = UnregisterHotKey(None, 2);
    }
    FALLBACK.store(on, Ordering::Relaxed);
    true
}
fn command(n: u32, phase: Phase, s: f32) -> u32 {
    if n < 1000 {
        return n;
    }
    if n >= 2000 {
        return n;
    }
    let x = ((n - 1000) as f32 / s) as i32;
    match phase {
        Phase::Idle => {
            if x >= 246 {
                2
            } else {
                5
            }
        }
        Phase::Active => {
            if !(36..368).contains(&x) {
                4
            } else {
                5
            }
        }
        Phase::Connecting => 4,
        Phase::Paused => 3,
        Phase::OrbListening => {
            if x > 120 {
                4
            } else {
                30
            }
        }
        _ => 0,
    }
}
pub fn run_windows_companion(
    tasks: Arc<TaskRegistry>,
    pm: Arc<PermissionManager>,
    max_duration_ms: Option<u64>,
) -> Result<i32, String> {
    unsafe { run(tasks, pm, max_duration_ms) }
}
unsafe fn run(
    tasks: Arc<TaskRegistry>,
    pm: Arc<PermissionManager>,
    limit: Option<u64>,
) -> Result<i32, String> {
    use windows::Win32::System::Threading::CreateMutexW;
    use Phase::*;
    let mutex = CreateMutexW(None, false, w!("Local\\FastUseCapsuleSingleton"))
        .map_err(|e| e.to_string())?;
    if GetLastError() == ERROR_ALREADY_EXISTS {
        let _ = CloseHandle(mutex);
        if let Ok(other) = FindWindowW(w!("FastUseCapsule"), None) {
            let _ = PostMessageW(Some(other), SUMMON + 1, WPARAM(0), LPARAM(0));
        }
        return Ok(0);
    }
    let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd),
        hInstance: hinst.into(),
        lpszClassName: w!("FastUseCapsule"),
        hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
        ..Default::default()
    };
    RegisterClassW(&wc);
    RESTART.store(
        RegisterWindowMessageW(w!("TaskbarCreated")) as _,
        Ordering::Relaxed,
    );
    let h = create(1)?;
    let orb = create(2)?;
    let pills = (20..26)
        .map(|id| create(id))
        .collect::<Result<Vec<_>, _>>()?;
    let edit = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        w!("EDIT"),
        None,
        WS_POPUP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as _),
        0,
        0,
        320,
        36,
        None,
        None,
        None,
        None,
    )
    .map_err(|e| e.to_string())?;
    SendMessageW(
        edit,
        WM_SETFONT,
        Some(WPARAM(GetStockObject(DEFAULT_GUI_FONT).0 as _)),
        Some(LPARAM(0)),
    );
    SendMessageW(edit, 0x00c5, Some(WPARAM(2048)), None);
    super::hide_from_capture(edit);
    let mut icon: NotifyIconDataW = std::mem::zeroed();
    icon.cb_size = std::mem::size_of::<NotifyIconDataW>() as _;
    icon.hwnd = h;
    icon.u_id = 1;
    icon.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    icon.u_callback_message = TRAY;
    icon.h_icon = LoadIconW(Some(hinst.into()), PCWSTR(std::ptr::without_provenance(1)))
        .or_else(|_| LoadIconW(None, IDI_APPLICATION))
        .unwrap_or_default();
    write_utf16_fixed(&mut icon.sz_tip, "FastUse");
    let mut registered = Shell_NotifyIconW(NIM_ADD, &icon) != 0;
    OWNER.store(h.0 as _, Ordering::Relaxed);
    let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), Some(hinst.into()), 0);
    let stop = RegisterHotKey(
        Some(h),
        1,
        MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
        88,
    );
    let mut notes = Vec::new();
    let cfg: serde_json::Value = std::fs::read(preference())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    TEXT.store(cfg["text"] == true, Ordering::Relaxed);
    let mut provider = match cfg["provider"].as_str() {
        Some("openai") => "openai",
        Some("gemini") => "gemini",
        _ => "auto",
    };
    let mut take = cfg["takeover"] == true;
    if (cfg["fallback"] == true || hook.is_err()) && !fallback(true) {
        note(
            &mut notes,
            "Shortcut unavailable. Use the FastUse tray icon.",
        )
    }
    if stop.is_err() {
        note(
            &mut notes,
            "Stop shortcut unavailable. Use Stop all in the tray.",
        )
    }
    let start = Instant::now();
    let mut phase = Idle;
    let mut screen = display();
    let mut dirty = true;
    let mut last = Instant::now();
    let mut retry = Instant::now();
    let mut focus_time = Instant::now();
    let mut active = false;
    let mut paused = false;
    let timer = SetTimer(Some(h), 1, 32, None);
    let mut msg = MSG::default();
    'pump: while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
        if limit.is_some_and(|ms| start.elapsed().as_millis() >= ms as u128) {
            break;
        }
        if msg.hwnd == edit && msg.message == WM_KEYDOWN && matches!(msg.wParam.0, 13 | 27) {
            if msg.wParam.0 == 13 {
                let mut buf = [0u16; 2049];
                let len = GetWindowTextW(edit, &mut buf);
                let text = String::from_utf16_lossy(&buf[..len as usize]);
                if !text.trim().is_empty() {
                    #[cfg(feature = "realtime")]
                    voice::submit(text);
                    if !active {
                        event(33)
                    }
                }
            }
            name(edit, "");
            hide(edit);
        } else if msg.message == WM_HOTKEY && msg.wParam.0 == 2 {
            event(1)
        } else {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if !registered && retry.elapsed().as_secs() >= 2 {
            registered = Shell_NotifyIconW(NIM_ADD, &icon) != 0;
            retry = Instant::now();
        }
        if IsWindowVisible(edit).as_bool() && GetForegroundWindow() != edit {
            hide(edit);
        }
        #[cfg(feature = "realtime")]
        if voice::drain(&mut notes) {
            dirty = true
        }
        let cmds = std::mem::take(&mut *EVENTS.lock().unwrap());
        for cmd in cmds {
            let mut cmd = command(cmd, phase, screen.1);
            if cmd == 99 {
                cmd = menu(h, if paused { Paused } else { phase }, provider, take, &pm)
            }
            dirty = true;
            if cmd == 1 && active && phase != Hidden {
                cmd = 34;
            }
            if cmd == 2 && active {
                cmd = 4
            }
            if matches!(cmd, 4 | 7..=14 | 17 | 31 | 32 | 34) || (cmd == 3 && !paused) {
                #[cfg(feature = "realtime")]
                voice::stop();
                active = false;
                if phase != Hidden {
                    phase = Idle
                }
                hide(edit);
            }
            match cmd {
                35 if phase == Hidden => {
                    screen = display();
                    phase = if paused { Paused } else { Idle };
                }
                34 => phase = Hidden,
                1 => {
                    hide(edit);
                    phase = if phase == Hidden {
                        screen = display();
                        if paused {
                            Paused
                        } else if active {
                            Active
                        } else {
                            Idle
                        }
                    } else {
                        Hidden
                    };
                }
                2 | 33 if paused => {
                    phase = Paused;
                    note(&mut notes, "Choose Continue before starting a session.");
                }
                2 | 33 => {
                    #[cfg(feature = "realtime")]
                    if !voice::configured(provider) {
                        voice::typed();
                        phase = Idle;
                        note(&mut notes,"Set OPENAI_API_KEY or GEMINI_API_KEY for your selected provider, then restart FastUse.");
                        continue;
                    }
                    #[cfg(feature = "realtime")]
                    if voice::start(provider, take, cmd == 2) {
                        active = true;
                        phase = Connecting;
                    } else {
                        note(&mut notes, "Voice is stopping. Try again shortly.")
                    }
                    #[cfg(not(feature = "realtime"))]
                    note(&mut notes, "Voice requires the realtime build.");
                }
                3 => {
                    let resume = paused;
                    paused = !paused;
                    apply_hud_action(
                        if resume {
                            &HudAction::ResumeAll
                        } else {
                            &HudAction::PauseAll
                        },
                        &tasks,
                        &pm,
                        &mut false,
                    );
                    phase = if resume { Idle } else { Paused };
                }
                4 | 10 => {
                    paused = false;
                    apply_hud_action(&HudAction::StopAll, &tasks, &pm, &mut false);
                    if cmd == 10 {
                        break 'pump;
                    }
                }
                5 if paused => {
                    phase = Paused;
                }
                5 => {
                    if phase == Hidden {
                        phase = Idle;
                        screen = display()
                    }
                    let (x, y) = phase.place(screen.0, screen.1);
                    let top = if phase == Idle {
                        y + (50. * screen.1) as i32
                    } else {
                        y - (42. * screen.1) as i32
                    };
                    let _ = SetWindowPos(
                        edit,
                        Some(HWND_TOPMOST),
                        x,
                        top,
                        (310. * screen.1) as i32,
                        (34. * screen.1) as i32,
                        SWP_SHOWWINDOW,
                    );
                    let _ = SetForegroundWindow(edit);
                    let _ = SetFocus(Some(edit));
                }
                6 => {
                    TEXT.fetch_xor(true, Ordering::Relaxed);
                }
                7..=9 => {
                    let result = match cmd {
                        7 => pm.set_mode(UiPermissionMode::AskEachSession),
                        8 => pm.set_mode(UiPermissionMode::AlwaysAllowUi),
                        _ => pm.revoke_all(),
                    };
                    if result.is_err() {
                        note(&mut notes, "Could not save permissions.")
                    }
                }
                11 => provider = "auto",
                12 => provider = "openai",
                13 => provider = "gemini",
                14 => take = false,
                17 => take = true,
                15 => screen = display(),
                16 => registered = Shell_NotifyIconW(NIM_ADD, &icon) != 0,
                18 => {
                    if !fallback(!FALLBACK.load(Ordering::Relaxed)) {
                        note(&mut notes, "Shortcut already in use.")
                    }
                }
                19 => {
                    if let Ok(exe) = std::env::current_exe() {
                        let _ = std::process::Command::new(exe)
                            .arg("setup-ui")
                            .creation_flags(0x08000000)
                            .spawn();
                    }
                }
                20..=25 => {
                    let i = (cmd - 20) as usize;
                    if i < notes.len() {
                        notes.remove(i);
                    }
                }
                30 if active => {
                    if phase != Hidden {
                        phase = Active
                    }
                    focus_time = Instant::now();
                }
                31 => note(
                    &mut notes,
                    "Voice unavailable. Check your provider key and Windows microphone access.",
                ),
                32 => {}
                n if n >= 100 => {
                    crate::parallel::global_dashboard()
                        .cancel_ordinal((n - 100) as _, "Stopped in tray");
                }
                _ => {}
            }
            if matches!(cmd, 6 | 11..=14 | 17 | 18) && save(provider, take).is_err() {
                note(&mut notes, "Could not save FastUse settings.")
            }
        }
        let (r, s, motion, hc) = screen;
        if phase == Active
            && focus_time.elapsed().as_secs() >= 8
            && crate::parallel::global_dashboard().snapshots().is_empty()
            && !IsWindowVisible(edit).as_bool()
        {
            phase = OrbListening;
            dirty = true
        }
        let animated = motion && matches!(phase, Connecting | Active | OrbListening);
        if dirty || animated && last.elapsed().as_millis() >= 60 {
            let t = if motion {
                start.elapsed().as_secs_f32()
            } else {
                0.
            };
            if phase == Hidden {
                hide(h);
                hide(orb);
                for &p in &pills {
                    hide(p)
                }
            } else {
                let (x, y) = phase.place(r, s);
                let b = render(phase, s, t, hc);
                b.present(h, x, y);
                if phase == OrbListening {
                    let mut o = Canvas::new(96, 96, s);
                    o.wing(96);
                    o.present(
                        orb,
                        x - o.w - (8. * s) as i32,
                        y + b.h - o.h - (t.sin() * 3. * s) as i32 - (3. * s) as i32,
                    );
                } else {
                    hide(orb)
                }
                if dirty {
                    name(h, &format!("FastUse · {}", phase.title()));
                    let below = matches!(phase, Idle | Connecting);
                    let mut edge = if below {
                        y + b.h + (10. * s) as i32
                    } else {
                        y - (10. * s) as i32
                    };
                    for (i, &p) in pills.iter().enumerate() {
                        let Some(txt) = notes.get(i) else {
                            hide(p);
                            continue;
                        };
                        let w = 520.min(((r.right - r.left) as f32 / s) as i32 - 32);
                        let mut lines = 0;
                        text_coverage(1, 1, |dc| {
                            let mut rc = RECT {
                                right: ((w - 52) as f32 * s) as i32,
                                ..Default::default()
                            };
                            let font = CreateFontW(
                                -(14. * s) as i32,
                                0,
                                0,
                                0,
                                500,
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
                            let old = SelectObject(dc, font.into());
                            lines = DrawTextW(
                                dc,
                                &mut txt.encode_utf16().collect::<Vec<_>>(),
                                &mut rc,
                                DT_WORDBREAK | DT_CALCRECT | DT_NOPREFIX,
                            );
                            SelectObject(dc, old);
                            let _ = DeleteObject(font.into());
                        });
                        let ph = 16 + ((lines as f32 / s).ceil() as i32).clamp(18, 88);
                        let mut pill = Canvas::new(w, ph, s);
                        pill.rect([0, 0, w, ph], 16., 0x101821, if hc { 255 } else { 238 });
                        pill.label(
                            [14, 8, w - 36, ph - 6],
                            txt,
                            14.,
                            DT_WORDBREAK | DT_END_ELLIPSIS | DT_EDITCONTROL,
                        );
                        pill.label([w - 34, 0, w, ph], "×", 18., LABEL | DT_CENTER);
                        let py = if below { edge } else { edge - pill.h };
                        if py < r.top || py + pill.h > r.bottom {
                            hide(p);
                            continue;
                        }
                        name(p, &format!("Dismiss · {txt}"));
                        pill.present(
                            p,
                            if below {
                                (r.left + r.right - pill.w) / 2
                            } else {
                                x + b.w - pill.w
                            },
                            py,
                        );
                        edge = if below {
                            py + pill.h + (6. * s) as i32
                        } else {
                            py - (6. * s) as i32
                        };
                    }
                }
            }
            dirty = false;
            last = Instant::now();
        }
    }
    #[cfg(feature = "realtime")]
    voice::stop();
    let _ = KillTimer(Some(h), timer);
    if let Ok(k) = hook {
        let _ = UnhookWindowsHookEx(k);
    }
    if stop.is_ok() {
        let _ = UnregisterHotKey(Some(h), 1);
    }
    fallback(false);
    Shell_NotifyIconW(NIM_DELETE, &icon);
    for p in pills.into_iter().chain([edit, orb, h]) {
        let _ = DestroyWindow(p);
    }
    let _ = CloseHandle(mutex);
    Ok(0)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn altgr_repeat_release_and_collisions() {
        assert!(paired_control(8, 8));
        assert!(!paired_control(1, 16));
        assert!(!paired_control(0, 0));
        let h = AtomicBool::new(false);
        for (space, right, other) in [
            (true, false, false),
            (true, true, true),
            (false, true, false),
        ] {
            assert_eq!(key(space, true, right, other, &h), (false, false));
        }
        assert_eq!(key(true, true, true, false, &h), (true, true));
        assert_eq!(key(true, true, true, false, &h), (true, false));
        assert_eq!(key(true, false, false, false, &h), (true, false));
        assert_eq!(key(true, false, false, false, &h), (false, false));
    }
    #[test]
    fn four_scales_and_negative_origin() {
        let work = RECT {
            left: -2560,
            right: 0,
            top: -600,
            bottom: 840,
        };
        for s in [1., 1.25, 1.5, 2.] {
            for p in [
                Phase::Idle,
                Phase::Active,
                Phase::OrbListening,
                Phase::Connecting,
                Phase::Paused,
            ] {
                let b = render(p, s, 0., false);
                let (x, y) = p.place(work, s);
                assert!(x >= work.left && x + b.w <= 0 && y >= work.top && y + b.h <= work.bottom);
                // GDI antialiasing can leave every glyph pixel slightly translucent.
                let label =
                    b.px.chunks_exact(b.w as usize)
                        .skip((7. * s) as usize)
                        .take((22. * s) as usize);
                let bright = label
                    .flat_map(|r| &r[(42. * s) as usize..(112. * s) as usize])
                    .filter(|&&c| (c >> 16) & 255 > 160 && (c >> 8) & 255 > 160 && c & 255 > 160)
                    .count();
                assert!(bright > 8, "{p:?} at {s}× has no readable label ({bright})");
            }
        }
    }
}
