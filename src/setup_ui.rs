//! Native Windows Interactive Setup, Microphone & Full-PC-Control GUI Wizard (`fastuse.exe` double-click / `fastuse setup-ui`).
//!
//! Uses pure Win32 (`user32`, `gdi32`, `winmm`, `shell32`) with crisp High-DPI `Segoe UI` typography
//! and the FastUse `#2F6BFF` wing icon — zero WebViews, zero heavy GUI crates, and zero terminal window
//! when launched directly from Windows Explorer or the Start Menu.

#![allow(dead_code)]

use std::sync::Arc;

use crate::permissions::{PermissionManager, UiPermissionMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupWizardOutcome {
    LaunchCompanion,
    CloseOnly,
}

#[derive(Clone, Debug)]
pub struct MicProbeResult {
    pub device_count: u32,
    pub default_device_name: Option<String>,
    pub access_ok: bool,
    pub detail: String,
}

/// Probe Windows microphone devices and test whether Windows Privacy allows opening `waveIn`.
#[cfg(windows)]
pub fn probe_windows_microphone() -> MicProbeResult {
    use std::ffi::c_void;

    #[repr(C)]
    struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[repr(C)]
    struct WaveInCapsW {
        w_mid: u16,
        w_pid: u16,
        v_driver_version: u32,
        sz_pname: [u16; 32],
        dw_formats: u32,
        w_channels: u16,
        w_reserved1: u16,
    }

    #[link(name = "winmm")]
    extern "system" {
        fn waveInGetNumDevs() -> u32;
        fn waveInGetDevCapsW(u_device_id: usize, pwic: *mut WaveInCapsW, cbwic: u32) -> u32;
        fn waveInOpen(
            phwi: *mut *mut c_void,
            u_device_id: u32,
            pwfx: *const WaveFormatEx,
            dw_callback: usize,
            dw_instance: usize,
            fdw_open: u32,
        ) -> u32;
        fn waveInClose(hwi: *mut c_void) -> u32;
    }

    const WAVE_MAPPER: u32 = 0xFFFF_FFFF;

    unsafe {
        let count = waveInGetNumDevs();
        if count == 0 {
            return MicProbeResult {
                device_count: 0,
                default_device_name: None,
                access_ok: false,
                detail: "No microphone detected — connect a mic or check Windows Sound settings."
                    .into(),
            };
        }
        let mut caps = std::mem::zeroed::<WaveInCapsW>();
        let dev_name =
            if waveInGetDevCapsW(0, &mut caps, std::mem::size_of::<WaveInCapsW>() as u32) == 0 {
                let len = caps.sz_pname.iter().position(|&c| c == 0).unwrap_or(32);
                let s = String::from_utf16_lossy(&caps.sz_pname[..len])
                    .trim()
                    .to_string();
                if s.is_empty() {
                    None
                } else {
                    Some(s)
                }
            } else {
                None
            };

        let fmt = WaveFormatEx {
            w_format_tag: 1,
            n_channels: 1,
            n_samples_per_sec: 16_000,
            n_avg_bytes_per_sec: 32_000,
            n_block_align: 2,
            w_bits_per_sample: 16,
            cb_size: 0,
        };
        let mut hwi: *mut c_void = std::ptr::null_mut();
        let rc = waveInOpen(&mut hwi, WAVE_MAPPER, &fmt, 0, 0, 0);
        if rc == 0 && !hwi.is_null() {
            let _ = waveInClose(hwi);
            let label = dev_name.as_deref().unwrap_or("Default Microphone");
            MicProbeResult {
                device_count: count,
                default_device_name: dev_name.clone(),
                access_ok: true,
                detail: format!("Microphone Ready ({count} device(s)): {label}"),
            }
        } else {
            let label = dev_name.as_deref().unwrap_or("Default Microphone");
            MicProbeResult {
                device_count: count,
                default_device_name: dev_name.clone(),
                access_ok: false,
                detail: format!(
                    "Microphone blocked or busy ({label}, MMRESULT {rc}) — open Windows Mic Privacy."
                ),
            }
        }
    }
}

#[cfg(not(windows))]
pub fn probe_windows_microphone() -> MicProbeResult {
    MicProbeResult {
        device_count: 0,
        default_device_name: None,
        access_ok: false,
        detail: "Windows microphone probe is only available on Windows.".into(),
    }
}

/// Detect whether `fastuse.exe` was launched interactively with no arguments (Windows Explorer
/// double-click, Start Menu shortcut, or bare terminal launch) rather than by an MCP host over
/// stdio pipes (`Antigravity`, `Claude`, `Codex`, `Cursor`, test harnesses).
///
/// Uses `IsTerminal` (`GetConsoleMode(STD_INPUT_HANDLE)` on Windows), which works identically on
/// both Windows 11 Windows Terminal (`OpenConsole.exe`) and legacy `conhost.exe`, while always
/// returning `false` for piped MCP stdio transports.
#[cfg(windows)]
pub fn launched_from_explorer(argv: &[String]) -> bool {
    use std::io::IsTerminal;
    argv.len() == 1 && std::io::stdin().is_terminal()
}

#[cfg(not(windows))]
pub fn launched_from_explorer(_argv: &[String]) -> bool {
    false
}

/// Re-spawn `fastuse.exe setup-ui` as a detached GUI process (`CREATE_NO_WINDOW`) and exit the
/// console process immediately so Windows 11 Windows Terminal / conhost auto-closes its tab.
#[cfg(windows)]
pub fn spawn_detached_setup_ui_or_run_inline() -> ! {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    if let Ok(exe) = std::env::current_exe() {
        if std::process::Command::new(exe)
            .arg("setup-ui")
            .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
            .spawn()
            .is_ok()
        {
            std::process::exit(0);
        }
    }
    detach_explorer_console();
    let pm = Arc::new(PermissionManager::load_default());
    match run_windows_setup_wizard(pm.clone(), None) {
        Ok(SetupWizardOutcome::LaunchCompanion) => {
            let tasks = Arc::new(crate::control::TaskRegistry::default());
            let code = crate::companion::run_windows_companion(tasks, pm, None).unwrap_or(0);
            std::process::exit(code);
        }
        Ok(SetupWizardOutcome::CloseOnly) => std::process::exit(0),
        Err(_) => std::process::exit(1),
    }
}

#[cfg(not(windows))]
pub fn spawn_detached_setup_ui_or_run_inline() -> ! {
    std::process::exit(0)
}

/// Hide and detach the empty console window when running inline GUI mode.
#[cfg(windows)]
pub fn detach_explorer_console() {
    use std::ffi::c_void;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};

    #[link(name = "kernel32")]
    extern "system" {
        fn GetConsoleWindow() -> *mut c_void;
        fn FreeConsole() -> i32;
    }

    unsafe {
        let cw = GetConsoleWindow();
        if !cw.is_null() {
            let _ = ShowWindow(HWND(cw), SW_HIDE);
        }
        let _ = FreeConsole();
    }
}

#[cfg(not(windows))]
pub fn detach_explorer_console() {}

/// Open a Windows Settings URI (`ms-settings:privacy-microphone`, `ms-settings:privacy`, etc.).
#[cfg(windows)]
fn open_windows_uri(uri: &str) {
    use std::ffi::c_void;

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut c_void,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    let op: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = uri.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        );
    }
}

/// Self-install `fastuse.exe` into `%LOCALAPPDATA%\Programs\fastuse`, register browsers + MCP clients,
/// update User PATH, and create a Start Menu `FastUse` shortcut — all without admin rights.
#[cfg(windows)]
pub fn run_gui_self_install() -> Result<String, String> {
    use std::path::PathBuf;

    let local_app = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or("LOCALAPPDATA environment variable not set")?;
    let install_dir = local_app.join("Programs").join("fastuse");
    std::fs::create_dir_all(&install_dir).map_err(|e| format!("create install dir failed: {e}"))?;
    let target_exe = install_dir.join("fastuse.exe");
    let current_exe =
        std::env::current_exe().map_err(|e| format!("resolve current exe failed: {e}"))?;

    let same_file = std::fs::canonicalize(&current_exe)
        .ok()
        .zip(std::fs::canonicalize(&target_exe).ok())
        .is_some_and(|(a, b)| a == b);

    if !same_file {
        let backup = install_dir.join("fastuse.exe.old");
        let _ = std::fs::remove_file(&backup);
        if target_exe.exists() {
            let _ = std::fs::rename(&target_exe, &backup);
        }
        std::fs::copy(&current_exe, &target_exe)
            .map_err(|e| format!("copy binary to {}: {e}", target_exe.display()))?;
    }

    // Register browsers (Chrome/Brave/Edge), unpack MV3 extension, and wire AI clients.
    let setup_summary = crate::setup::run(false)?;

    // Ensure User PATH + Start Menu shortcut (`FastUse.lnk`) via non-interactive PowerShell.
    let ps_script = format!(
        "$dir = '{}'; \
         $p = [Environment]::GetEnvironmentVariable('Path', 'User'); \
         $segs = @(); if ($p) {{ $segs = $p -split ';' | Where-Object {{ $_ -ne '' }} }}; \
         if ($segs -notcontains $dir) {{ [Environment]::SetEnvironmentVariable('Path', ((@($dir) + $segs) -join ';'), 'User') }}; \
         $sm = Join-Path $env:APPDATA 'Microsoft\\Windows\\Start Menu\\Programs\\FastUse.lnk'; \
         $ws = New-Object -ComObject WScript.Shell; \
         $sc = $ws.CreateShortcut($sm); \
         $sc.TargetPath = (Join-Path $dir 'fastuse.exe'); \
         $sc.Arguments = 'companion'; \
         $sc.WorkingDirectory = $dir; \
         $sc.Description = 'FastUse Parallel Computer-Use Companion'; \
         $sc.Save()",
        install_dir.display().to_string().replace('\'', "''")
    );
    let _ = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &ps_script,
        ])
        .status();

    Ok(format!(
        "Installed to {} | Browsers & Start Menu shortcut ready ({} chars setup log)",
        target_exe.display(),
        setup_summary.len()
    ))
}

#[cfg(not(windows))]
pub fn run_gui_self_install() -> Result<String, String> {
    crate::setup::run(false)
}

/// Launch the interactive native Windows Setup, Microphone & Full-PC-Control GUI Wizard.
#[cfg(windows)]
pub fn run_windows_setup_wizard(
    pm: Arc<PermissionManager>,
    max_duration_ms: Option<u64>,
) -> Result<SetupWizardOutcome, String> {
    use std::ffi::c_void;
    use std::sync::Mutex;
    use std::time::Instant;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CreateBitmap, CreateDIBSection, CreateFontW, CreateSolidBrush, DeleteObject, GetDC,
        SetBkColor, SetBkMode, SetTextColor, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS,
        FF_SWISS, HDC, HFONT, OUT_DEFAULT_PRECIS, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    use windows::Win32::UI::WindowsAndMessaging::*;

    const IDC_BTN_INSTALL: usize = 2001;
    const IDC_BTN_TEST_MIC: usize = 2002;
    const IDC_BTN_MIC_SETTINGS: usize = 2003;
    const IDC_RADIO_ALWAYS: usize = 2004;
    const IDC_RADIO_SESSION: usize = 2005;
    const IDC_BTN_WIN_PRIVACY: usize = 2006;
    const IDC_BTN_OPEN_BROWSER: usize = 2007;
    const IDC_BTN_LAUNCH: usize = 2008;
    const IDC_BTN_CLOSE: usize = 2009;
    const IDC_LBL_INSTALL_STATUS: usize = 2101;
    const IDC_LBL_MIC_STATUS: usize = 2102;
    const IDC_LBL_PERM_STATUS: usize = 2103;

    const BM_GETCHECK: u32 = 0x00F0;
    const BM_SETCHECK: u32 = 0x00F1;
    const BST_CHECKED: usize = 1;
    const BS_AUTORADIOBUTTON: u32 = 0x0000_0009;
    const BS_DEFPUSHBUTTON: u32 = 0x0000_0001;
    const BS_PUSHBUTTON: u32 = 0x0000_0000;
    const BS_GROUPBOX: u32 = 0x0000_0007;

    struct WizardState {
        pm: Arc<PermissionManager>,
        outcome: SetupWizardOutcome,
        done: bool,
        selected_mode: UiPermissionMode,
        bg_brush: isize,
        lbl_install: isize,
        lbl_mic: isize,
        lbl_perm: isize,
        radio_always: isize,
        radio_session: isize,
    }

    static WIZ_STATE: std::sync::OnceLock<Mutex<Option<WizardState>>> = std::sync::OnceLock::new();
    fn wiz_lock() -> &'static Mutex<Option<WizardState>> {
        WIZ_STATE.get_or_init(|| Mutex::new(None))
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    unsafe fn set_text(hwnd_raw: isize, text: &str) {
        if hwnd_raw != 0 {
            let w = wide(text);
            let _ = SetWindowTextW(HWND(hwnd_raw as *mut c_void), PCWSTR(w.as_ptr()));
        }
    }

    unsafe extern "system" fn wiz_wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        match m {
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                let hdc = HDC(w.0 as *mut c_void);
                SetTextColor(hdc, COLORREF(0x00F2_E8E2)); // crisp light text (BGR)
                SetBkColor(hdc, COLORREF(0x001B_120E)); // #0E121B dark navy (BGR)
                SetBkMode(hdc, TRANSPARENT);
                let br = wiz_lock()
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|s| s.bg_brush))
                    .unwrap_or(0);
                if br != 0 {
                    return LRESULT(br);
                }
                DefWindowProcW(h, m, w, l)
            }
            WM_COMMAND => {
                let id = w.0 & 0xFFFF;
                match id {
                    IDC_BTN_INSTALL => {
                        if let Ok(g) = wiz_lock().lock() {
                            if let Some(st) = g.as_ref() {
                                set_text(
                                    st.lbl_install,
                                    "Installing FastUse, browser extension & shortcuts...",
                                );
                            }
                        }
                        let msg = match run_gui_self_install() {
                            Ok(_) => "Status: Installed to %LOCALAPPDATA%\\Programs\\fastuse | Browsers & Start Menu ready!".to_string(),
                            Err(e) => format!("Install error: {e}"),
                        };
                        if let Ok(g) = wiz_lock().lock() {
                            if let Some(st) = g.as_ref() {
                                set_text(st.lbl_install, &msg);
                            }
                        }
                    }
                    IDC_BTN_TEST_MIC => {
                        let probe = probe_windows_microphone();
                        if let Ok(g) = wiz_lock().lock() {
                            if let Some(st) = g.as_ref() {
                                set_text(st.lbl_mic, &probe.detail);
                            }
                        }
                    }
                    IDC_BTN_MIC_SETTINGS => {
                        open_windows_uri("ms-settings:privacy-microphone");
                    }
                    IDC_BTN_WIN_PRIVACY => {
                        open_windows_uri("ms-settings:privacy");
                    }
                    IDC_BTN_OPEN_BROWSER => {
                        let _ = crate::browser::open_browser(None, false, false);
                    }
                    IDC_RADIO_ALWAYS => {
                        if let Ok(mut g) = wiz_lock().lock() {
                            if let Some(st) = g.as_mut() {
                                st.selected_mode = UiPermissionMode::AlwaysAllowUi;
                                set_text(
                                    st.lbl_perm,
                                    "Selected: Always Allow Full Routine UI Control (sensitive ops stay gated).",
                                );
                            }
                        }
                    }
                    IDC_RADIO_SESSION => {
                        if let Ok(mut g) = wiz_lock().lock() {
                            if let Some(st) = g.as_mut() {
                                st.selected_mode = UiPermissionMode::AskEachSession;
                                set_text(
                                    st.lbl_perm,
                                    "Selected: Ask Each Session before routine UI automation.",
                                );
                            }
                        }
                    }
                    IDC_BTN_LAUNCH | IDC_BTN_CLOSE => {
                        if let Ok(mut g) = wiz_lock().lock() {
                            if let Some(st) = g.as_mut() {
                                let alw_checked = SendMessageW(
                                    HWND(st.radio_always as *mut c_void),
                                    BM_GETCHECK,
                                    Some(WPARAM(0)),
                                    Some(LPARAM(0)),
                                )
                                .0 as usize
                                    == BST_CHECKED;
                                st.selected_mode = if alw_checked {
                                    UiPermissionMode::AlwaysAllowUi
                                } else {
                                    UiPermissionMode::AskEachSession
                                };
                                let _ = st.pm.set_mode(st.selected_mode);
                                st.outcome = if id == IDC_BTN_LAUNCH {
                                    SetupWizardOutcome::LaunchCompanion
                                } else {
                                    SetupWizardOutcome::CloseOnly
                                };
                                st.done = true;
                            }
                        }
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                if let Ok(mut g) = wiz_lock().lock() {
                    if let Some(st) = g.as_mut() {
                        st.outcome = SetupWizardOutcome::CloseOnly;
                        st.done = true;
                    }
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(h, m, w, l),
        }
    }

    unsafe {
        let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let bg_brush = CreateSolidBrush(COLORREF(0x001B_120E)); // #0E121B dark navy

        let wc = WNDCLASSW {
            lpfnWndProc: Some(wiz_wndproc),
            hInstance: hinst.into(),
            lpszClassName: w!("FastuseSetupWizard"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: bg_brush,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let scale = (GetDpiForSystem() as f32 / 96.0).max(1.0);
        let sc = |v: i32| ((v as f32) * scale).round() as i32;
        let win_w = sc(580);
        let win_h = sc(575);
        let sx = (GetSystemMetrics(SM_CXSCREEN) - win_w).max(40) / 2;
        let sy = (GetSystemMetrics(SM_CYSCREEN) - win_h).max(40) / 2;

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("FastuseSetupWizard"),
            w!("FastUse — Setup, Microphone & PC Access"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            sx,
            sy,
            win_w,
            win_h,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .map_err(|e| format!("CreateWindowExW setup wizard failed: {e}"))?;

        // Set FastUse Cobalt Wing HICON on the title bar & taskbar
        let icon_px = crate::companion::render_wing_icon(32);
        let screen_dc = GetDC(None);
        let bi_icon = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 32,
                biHeight: -32,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ibits: *mut c_void = std::ptr::null_mut();
        let hicon = if let Ok(hbm_color) = CreateDIBSection(
            Some(screen_dc),
            &bi_icon,
            DIB_RGB_COLORS,
            &mut ibits,
            None,
            0,
        ) {
            std::ptr::copy_nonoverlapping(icon_px.as_ptr(), ibits as *mut u32, 32 * 32);
            let mask_bytes = [0u8; 32 * 4];
            let hbm_mask = CreateBitmap(32, 32, 1, 1, Some(mask_bytes.as_ptr() as *const c_void));
            let ii = ICONINFO {
                fIcon: true.into(),
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: hbm_mask,
                hbmColor: hbm_color,
            };
            let ic = CreateIconIndirect(&ii).unwrap_or_default();
            let _ = DeleteObject(hbm_color.into());
            let _ = DeleteObject(hbm_mask.into());
            ic
        } else {
            HICON::default()
        };
        if !hicon.0.is_null() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(0)),
                Some(LPARAM(hicon.0 as isize)),
            );
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(1)),
                Some(LPARAM(hicon.0 as isize)),
            );
        }

        let font_title: HFONT = CreateFontW(
            -sc(20),
            0,
            0,
            0,
            700,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            w!("Segoe UI"),
        );
        let font_body: HFONT = CreateFontW(
            -sc(14),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            w!("Segoe UI"),
        );

        let add_ctrl = |class: PCWSTR,
                        text: &str,
                        style: u32,
                        x: i32,
                        y: i32,
                        w_: i32,
                        h_: i32,
                        id: usize,
                        font: HFONT|
         -> HWND {
            let tw = wide(text);
            let ch = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                PCWSTR(tw.as_ptr()),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | style),
                sc(x),
                sc(y),
                sc(w_),
                sc(h_),
                Some(hwnd),
                Some(HMENU(id as *mut c_void)),
                Some(hinst.into()),
                None,
            )
            .unwrap_or_default();
            if !ch.0.is_null() {
                let _ = SendMessageW(
                    ch,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
            ch
        };

        let hw = crate::hardware::HardwareProfile::detect();
        let gpu_label = hw
            .primary_gpu()
            .map(|g| format!("{} ({} MiB VRAM)", g.name, g.dedicated_vram_mib))
            .unwrap_or_else(|| format!("{} CPU threads", hw.logical_cpus));

        add_ctrl(
            w!("STATIC"),
            "FastUse v0.2 — Windows Setup & Permissions",
            0,
            20,
            16,
            520,
            28,
            0,
            font_title,
        );
        add_ctrl(
            w!("STATIC"),
            &format!("Hardware: {gpu_label}  |  Emergency Stop: Ctrl+Alt+Shift+X"),
            0,
            20,
            46,
            530,
            20,
            0,
            font_body,
        );

        // --- SECTION 1: Install & Browser Integration ---
        add_ctrl(
            w!("BUTTON"),
            " 1. Installation, Browser Extension & Start Menu ",
            BS_GROUPBOX,
            18,
            74,
            530,
            106,
            0,
            font_body,
        );
        let installed_exe = std::env::var_os("LOCALAPPDATA")
            .map(|d| std::path::PathBuf::from(d).join("Programs\\fastuse\\fastuse.exe"))
            .is_some_and(|p| p.exists());
        let install_txt = if installed_exe {
            "Status: Installed in %LOCALAPPDATA%\\Programs\\fastuse (click below to repair/update)."
        } else {
            "Status: Not yet installed to User PATH / Start Menu (click below to install, no admin needed)."
        };
        let lbl_install = add_ctrl(
            w!("STATIC"),
            install_txt,
            0,
            32,
            100,
            500,
            26,
            IDC_LBL_INSTALL_STATUS,
            font_body,
        );
        add_ctrl(
            w!("BUTTON"),
            "Install / Repair FastUse + Register Browsers & Shortcuts",
            BS_PUSHBUTTON,
            32,
            134,
            345,
            32,
            IDC_BTN_INSTALL,
            font_body,
        );
        add_ctrl(
            w!("BUTTON"),
            "Open Connected Browser",
            BS_PUSHBUTTON,
            386,
            134,
            148,
            32,
            IDC_BTN_OPEN_BROWSER,
            font_body,
        );

        // --- SECTION 2: Microphone & Voice Permission ---
        add_ctrl(
            w!("BUTTON"),
            " 2. Microphone & Live Voice Access ",
            BS_GROUPBOX,
            18,
            190,
            530,
            102,
            0,
            font_body,
        );
        let mic_probe = probe_windows_microphone();
        let lbl_mic = add_ctrl(
            w!("STATIC"),
            &mic_probe.detail,
            0,
            32,
            216,
            500,
            26,
            IDC_LBL_MIC_STATUS,
            font_body,
        );
        add_ctrl(
            w!("BUTTON"),
            "Test & Verify Microphone Access",
            BS_PUSHBUTTON,
            32,
            248,
            230,
            32,
            IDC_BTN_TEST_MIC,
            font_body,
        );
        add_ctrl(
            w!("BUTTON"),
            "Open Windows Mic Privacy Settings",
            BS_PUSHBUTTON,
            272,
            248,
            262,
            32,
            IDC_BTN_MIC_SETTINGS,
            font_body,
        );

        // --- SECTION 3: PC Control & Automation Permissions ---
        add_ctrl(
            w!("BUTTON"),
            " 3. PC Control & Automation Permissions ",
            BS_GROUPBOX,
            18,
            302,
            530,
            168,
            0,
            font_body,
        );
        let cur_mode = pm.mode();
        let default_always = !matches!(cur_mode, UiPermissionMode::AskEachSession);
        let radio_always = add_ctrl(
            w!("BUTTON"),
            "Always Allow Full Routine PC & Browser UI Control (Recommended)",
            BS_AUTORADIOBUTTON | WS_GROUP.0,
            32,
            328,
            495,
            24,
            IDC_RADIO_ALWAYS,
            font_body,
        );
        let radio_session = add_ctrl(
            w!("BUTTON"),
            "Ask Each Session before clicks, typing, scrolling, or window control",
            BS_AUTORADIOBUTTON,
            32,
            356,
            495,
            24,
            IDC_RADIO_SESSION,
            font_body,
        );
        let _ = SendMessageW(
            if default_always {
                radio_always
            } else {
                radio_session
            },
            BM_SETCHECK,
            Some(WPARAM(BST_CHECKED)),
            Some(LPARAM(0)),
        );
        let lbl_perm = add_ctrl(
            w!("STATIC"),
            "Protected Always: shell writes, overwrites, credentials, payments, publishing & tainted pages.",
            0,
            32,
            388,
            500,
            34,
            IDC_LBL_PERM_STATUS,
            font_body,
        );
        add_ctrl(
            w!("BUTTON"),
            "Open Windows Privacy & Accessibility Settings",
            BS_PUSHBUTTON,
            32,
            426,
            290,
            30,
            IDC_BTN_WIN_PRIVACY,
            font_body,
        );

        // --- FOOTER ACTIONS ---
        add_ctrl(
            w!("BUTTON"),
            "Save & Launch FastUse Companion",
            BS_DEFPUSHBUTTON,
            18,
            484,
            350,
            40,
            IDC_BTN_LAUNCH,
            font_body,
        );
        add_ctrl(
            w!("BUTTON"),
            "Save & Close",
            BS_PUSHBUTTON,
            380,
            484,
            168,
            40,
            IDC_BTN_CLOSE,
            font_body,
        );

        if let Ok(mut g) = wiz_lock().lock() {
            *g = Some(WizardState {
                pm: pm.clone(),
                outcome: SetupWizardOutcome::CloseOnly,
                done: false,
                selected_mode: if default_always {
                    UiPermissionMode::AlwaysAllowUi
                } else {
                    UiPermissionMode::AskEachSession
                },
                bg_brush: bg_brush.0 as isize,
                lbl_install: lbl_install.0 as isize,
                lbl_mic: lbl_mic.0 as isize,
                lbl_perm: lbl_perm.0 as isize,
                radio_always: radio_always.0 as isize,
                radio_session: radio_session.0 as isize,
            });
        }

        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(hwnd);

        let started = Instant::now();
        loop {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let finished = wiz_lock()
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|s| s.done))
                .unwrap_or(true)
                || max_duration_ms.is_some_and(|lim| started.elapsed().as_millis() as u64 >= lim);
            if finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(16));
        }

        let outcome = wiz_lock()
            .lock()
            .ok()
            .and_then(|mut g| g.take().map(|s| s.outcome))
            .unwrap_or(SetupWizardOutcome::CloseOnly);

        let _ = DestroyWindow(hwnd);
        if !hicon.0.is_null() {
            let _ = DestroyIcon(hicon);
        }
        let _ = DeleteObject(font_title.into());
        let _ = DeleteObject(font_body.into());
        let _ = DeleteObject(bg_brush.into());
        Ok(outcome)
    }
}

#[cfg(not(windows))]
pub fn run_windows_setup_wizard(
    _pm: Arc<PermissionManager>,
    _max_duration_ms: Option<u64>,
) -> Result<SetupWizardOutcome, String> {
    Err("Native Win32 setup wizard is Windows-only".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_mic_probe_runs_cleanly_without_panicking() {
        let res = probe_windows_microphone();
        assert!(!res.detail.is_empty());
    }

    #[test]
    fn explorer_launch_detection_returns_false_when_subcommand_present() {
        let args = vec!["fastuse.exe".into(), "doctor".into()];
        assert!(!launched_from_explorer(&args));
    }
}
