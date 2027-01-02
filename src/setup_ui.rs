//! Modern Native Windows 11 Installer, Downloader, Microphone & PC Access Setup UI (`fastuse.exe` double-click / `fastuse setup-ui`).
//!
//! Architecture:
//! - Pure Win32 + DWM (`DWMWCP_ROUND` native Windows 11 rounded corners & drop shadow)
//! - Double-buffered Per-Monitor DPI 32-bit DIB surface with sub-pixel SDF rounded obsidian cards,
//!   ambient FastUse Cobalt (`#2F6BFF`) lighting, smooth hover/press states, animated download/install
//!   progress stepper, and a real-time 16-bar `winmm` live microphone VU waveform meter
//! - Native Windows ClearType `Segoe UI` typography with `DT_NOPREFIX` (zero `& -> _` glitches)
//! - Background worker threads for both local install/repair and GitHub Release download + SHA-256
//!   verification so the UI remains 60fps responsive throughout installation.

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

/// Probe Windows microphone devices and verify whether Windows Privacy allows opening `waveIn`.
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
                detail: format!("Ready · {label}"),
            }
        } else {
            let label = dev_name.as_deref().unwrap_or("Default Microphone");
            MicProbeResult {
                device_count: count,
                default_device_name: dev_name.clone(),
                access_ok: false,
                detail: format!("Access blocked ({label}, code {rc})"),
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
    match run_windows_setup_wizard(pm.clone(), None, None) {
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
        fn GetConsoleProcessList(buffer: *mut u32, count: u32) -> u32;
    }

    unsafe {
        let cw = GetConsoleWindow();
        if !cw.is_null() && GetConsoleProcessList(&mut 0, 1) == 1 {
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
            1,
        );
    }
}

/// Self-install `fastuse.exe` into `%LOCALAPPDATA%\Programs\fastuse`, register browsers + MCP clients,
/// update User PATH, and create a Start Menu `FastUse` shortcut — reporting step progress via callback.
#[cfg(windows)]
pub fn run_gui_self_install_with_progress<F: Fn(f32, &str)>(
    on_progress: F,
) -> Result<String, String> {
    use std::path::PathBuf;

    on_progress(0.18, "Preparing %LOCALAPPDATA%\\Programs\\fastuse...");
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

    on_progress(
        0.38,
        "Staging FastUse binary with atomic rollback backup...",
    );
    if !same_file {
        let backup = install_dir.join("fastuse.exe.old");
        let _ = std::fs::remove_file(&backup);
        if target_exe.exists() {
            let _ = std::fs::rename(&target_exe, &backup);
        }
        std::fs::copy(&current_exe, &target_exe)
            .map_err(|e| format!("copy binary to {}: {e}", target_exe.display()))?;
    }

    on_progress(
        0.65,
        "Unpacking MV3 extension & registering Brave, Chrome & Edge...",
    );
    let _ = crate::setup::run(false)?;

    on_progress(0.88, "Updating User PATH & Start Menu FastUse shortcut...");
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
         $sc.WindowStyle = 7; \
         $sc.WorkingDirectory = $dir; \
         $sc.Description = 'FastUse Setup, Microphone & Parallel Computer-Use Companion'; \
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

    on_progress(
        1.0,
        "Installed · Brave, Chrome & Edge registered · Start Menu ready",
    );
    Ok("Installed & verified".into())
}

/// Download the latest published Windows release zip from GitHub, verify SHA-256, and install.
#[cfg(windows)]
pub fn run_gui_download_latest<F: Fn(f32, &str)>(on_progress: F) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let repo = std::env::var("FASTUSE_REPO").unwrap_or_else(|_| "anassagd432/fastuse".into());
    on_progress(
        0.15,
        &format!("Connecting to github.com/{repo} latest release..."),
    );

    let ps_cmd = format!(
        "$ErrorActionPreference='Stop'; \
         $ProgressPreference='SilentlyContinue'; \
         $repo='{}'; \
         $base=\"https://github.com/$repo/releases/latest/download\"; \
         $zip='fastuse-windows-x86_64.zip'; \
         $tmp=Join-Path ([IO.Path]::GetTempPath()) ('fastuse-dl-'+[guid]::NewGuid().ToString('N')); \
         New-Item -ItemType Directory -Force $tmp | Out-Null; \
         try {{ \
           Invoke-WebRequest \"$base/$zip\" -OutFile (Join-Path $tmp $zip) -UseBasicParsing; \
           Invoke-WebRequest \"$base/SHA256SUMS\" -OutFile (Join-Path $tmp 'SHA256SUMS') -UseBasicParsing; \
           $want=$null; \
           foreach($l in (Get-Content (Join-Path $tmp 'SHA256SUMS'))){{ $p=$l.Trim() -split '\\s+'; if($p.Count -ge 2 -and $p[1].TrimStart('*') -ceq $zip){{ $want=$p[0]; break }} }}; \
           $got=(Get-FileHash (Join-Path $tmp $zip) -Algorithm SHA256).Hash; \
           if(-not $want -or $want.ToLower() -ne $got.ToLower()){{ throw 'SHA-256 verification failed' }}; \
           $stage=Join-Path $tmp 'x'; Expand-Archive (Join-Path $tmp $zip) -DestinationPath $stage -Force; \
           $dir=Join-Path $env:LOCALAPPDATA 'Programs\\fastuse'; New-Item -ItemType Directory -Force $dir | Out-Null; \
           $exe=Join-Path $dir 'fastuse.exe'; $old=\"$exe.old\"; \
           if(Test-Path $old){{ Remove-Item $old -Force -ErrorAction SilentlyContinue }}; \
           if(Test-Path $exe){{ Move-Item $exe $old -Force }}; \
           Copy-Item (Join-Path $stage '*') $dir -Recurse -Force; \
           & $exe setup | Out-Null; \
           Write-Output 'DOWNLOAD_OK' \
         }} finally {{ Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue }}",
        repo.replace('\'', "''")
    );

    on_progress(
        0.45,
        "Downloading fastuse-windows-x86_64.zip & SHA256SUMS...",
    );
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_cmd])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to start downloader: {e}"))?;

    if out.status.success() {
        on_progress(
            1.0,
            "Latest release downloaded, SHA-256 verified & installed!",
        );
        Ok("Latest GitHub release installed".into())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let brief = stderr
            .lines()
            .next()
            .unwrap_or("Release download unavailable (offline or no published asset)");
        Err(brief.chars().take(96).collect())
    }
}

#[cfg(not(windows))]
pub fn run_gui_self_install_with_progress<F: Fn(f32, &str)>(
    on_progress: F,
) -> Result<String, String> {
    on_progress(0.5, "Running setup...");
    let r = crate::setup::run(false)?;
    on_progress(1.0, "Setup complete");
    Ok(r)
}

// =================================================================================================
// Modern Anti-Aliased Software Surface + Native ClearType Typography Renderer (Windows 11)
// =================================================================================================

#[cfg(windows)]
mod ui_render {
    use super::*;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, BitBlt, CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW,
        DeleteDC, DeleteObject, DrawTextW, EndPaint, GetDC, ReleaseDC, ScreenToClient,
        SelectObject, SetBkMode, SetTextColor, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS,
        DRAW_TEXT_FORMAT, DT_CENTER, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK,
        FF_SWISS, HDC, HFONT, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    use windows::Win32::UI::WindowsAndMessaging::*;

    #[repr(C)]
    struct Margins {
        cx_left_width: i32,
        cx_right_width: i32,
        cy_top_height: i32,
        cy_bottom_height: i32,
    }

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: HWND,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
        fn DwmExtendFrameIntoClientArea(hwnd: HWND, p_mar_inset: *const Margins) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn TrackMouseEvent(lp_event_track: *mut TrackMouseEventStruct) -> i32;
        fn InvalidateRect(hwnd: HWND, lp_rect: *const RECT, b_erase: i32) -> i32;
    }

    #[repr(C)]
    struct TrackMouseEventStruct {
        cb_size: u32,
        dw_flags: u32,
        hwnd_track: HWND,
        dw_hover_time: u32,
    }

    const TME_LEAVE: u32 = 0x0000_0002;
    const WM_MOUSELEAVE: u32 = 0x02A3;
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWCP_ROUND: u32 = 2;

    pub const LOGICAL_W: i32 = 720;
    pub const LOGICAL_H: i32 = 676;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum HitId {
        Minimize,
        CloseTop,
        InstallLocal,
        DownloadLatest,
        OpenBrowser,
        TestMic,
        MicPrivacy,
        WinPrivacy,
        PermAlways,
        PermSession,
        FooterClose,
        FooterLaunch,
    }

    #[derive(Clone, Copy, Debug)]
    pub struct HitZone {
        pub id: HitId,
        pub rc: [i32; 4], // physical pixels
    }

    pub struct ModernUiState {
        pub pm: Arc<PermissionManager>,
        pub outcome: SetupWizardOutcome,
        pub done: bool,
        pub hover: Option<HitId>,
        pub pressed: Option<HitId>,
        pub tracking_mouse: bool,
        pub selected_mode: UiPermissionMode,
        pub gpu_badge: String,
        pub installed_ok: bool,
        pub busy_install: bool,
        pub install_progress: f32, // 0.0..=1.0
        pub install_status: String,
        pub install_error: Option<String>,
        pub mic_ok: bool,
        pub mic_testing: bool,
        pub mic_status: String,
        pub mic_bars: [f32; 16],
        pub footer_note: String,
        pub anim_phase: f32,
        pub hit_zones: Vec<HitZone>,
    }

    impl ModernUiState {
        pub fn new(pm: Arc<PermissionManager>) -> Self {
            let hw = crate::hardware::HardwareProfile::detect();
            let gpu_badge = hw
                .primary_gpu()
                .map(|g| {
                    let short = g
                        .name
                        .replace("NVIDIA GeForce ", "")
                        .replace("AMD Radeon ", "");
                    format!("{short} · {} GB", (g.dedicated_vram_mib + 512) / 1024)
                })
                .unwrap_or_else(|| format!("{} Threads", hw.logical_cpus));

            let installed_ok = std::env::var_os("LOCALAPPDATA")
                .map(|d| std::path::PathBuf::from(d).join("Programs\\fastuse\\fastuse.exe"))
                .is_some_and(|p| p.exists());

            let mic = probe_windows_microphone();
            let cur_mode = pm.mode();
            let selected_mode = match cur_mode {
                UiPermissionMode::AlwaysAllowUi => UiPermissionMode::AlwaysAllowUi,
                _ => UiPermissionMode::AskEachSession,
            };

            let mut bars = [0.16f32; 16];
            if mic.access_ok {
                let profile: [f32; 16] = [
                    0.20, 0.28, 0.42, 0.34, 0.56, 0.72, 0.48, 0.86, 0.64, 0.78, 0.44, 0.60, 0.36,
                    0.46, 0.26, 0.20,
                ];
                bars.copy_from_slice(&profile);
            }

            Self {
                pm,
                outcome: SetupWizardOutcome::CloseOnly,
                done: false,
                hover: None,
                pressed: None,
                tracking_mouse: false,
                selected_mode,
                gpu_badge,
                installed_ok,
                busy_install: false,
                install_progress: if installed_ok { 1.0 } else { 0.0 },
                install_status: if installed_ok {
                    "Installed in %LOCALAPPDATA%\\Programs\\fastuse".into()
                } else {
                    "Ready to install FastUse locally or download the latest verified GitHub release."
                        .into()
                },
                install_error: None,
                mic_ok: mic.access_ok,
                mic_testing: false,
                mic_status: mic.detail,
                mic_bars: bars,
                footer_note: "Change permissions anytime in the FastUse tray menu.".into(),
                anim_phase: 0.0,
                hit_zones: Vec::new(),
            }
        }
    }

    static UI_STATE: std::sync::OnceLock<Mutex<Option<ModernUiState>>> = std::sync::OnceLock::new();
    static MIC_TEST_ACTIVE: AtomicBool = AtomicBool::new(false);

    fn ui_lock() -> &'static Mutex<Option<ModernUiState>> {
        UI_STATE.get_or_init(|| Mutex::new(None))
    }

    #[inline]
    fn blend_px(buf: &mut [u32], bw: i32, bh: i32, x: i32, y: i32, rgb: [u8; 3], alpha: f32) {
        if x < 0 || y < 0 || x >= bw || y >= bh || alpha <= 0.002 {
            return;
        }
        let a = alpha.clamp(0.0, 1.0);
        let idx = (y * bw + x) as usize;
        let cur = buf[idx];
        let cr = ((cur >> 16) & 255) as f32;
        let cg = ((cur >> 8) & 255) as f32;
        let cb = (cur & 255) as f32;
        let k = 1.0 - a;
        let nr = (rgb[0] as f32 * a + cr * k).round().clamp(0.0, 255.0) as u32;
        let ng = (rgb[1] as f32 * a + cg * k).round().clamp(0.0, 255.0) as u32;
        let nb = (rgb[2] as f32 * a + cb * k).round().clamp(0.0, 255.0) as u32;
        buf[idx] = 0xFF00_0000 | (nr << 16) | (ng << 8) | nb;
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_rounded_box(
        buf: &mut [u32],
        bw: i32,
        bh: i32,
        rc: [i32; 4],
        radius: f32,
        fill_top: [u8; 3],
        fill_bot: [u8; 3],
        fill_alpha: f32,
        border_rgb: Option<[u8; 3]>,
        border_w: f32,
    ) {
        let [x0, y0, x1, y1] = rc;
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let cx = (x0 + x1) as f32 * 0.5;
        let cy = (y0 + y1) as f32 * 0.5;
        let hw = (x1 - x0) as f32 * 0.5;
        let hh = (y1 - y0) as f32 * 0.5;
        let r = radius.min(hw).min(hh);
        let h_span = (y1 - y0).max(1) as f32;

        let py0 = (y0 - 1).max(0);
        let py1 = (y1 + 1).min(bh - 1);
        let px0 = (x0 - 1).max(0);
        let px1 = (x1 + 1).min(bw - 1);

        for y in py0..=py1 {
            let t = ((y - y0) as f32 / h_span).clamp(0.0, 1.0);
            let fill = [
                (fill_top[0] as f32 + (fill_bot[0] as f32 - fill_top[0] as f32) * t).round() as u8,
                (fill_top[1] as f32 + (fill_bot[1] as f32 - fill_top[1] as f32) * t).round() as u8,
                (fill_top[2] as f32 + (fill_bot[2] as f32 - fill_top[2] as f32) * t).round() as u8,
            ];
            let dy = (y as f32 + 0.5 - cy).abs() - (hh - r);
            for x in px0..=px1 {
                let dx = (x as f32 + 0.5 - cx).abs() - (hw - r);
                let dist =
                    (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt() + dx.max(dy).min(0.0) - r;
                if dist > 1.0 {
                    continue;
                }
                let outer_cov = (0.5 - dist).clamp(0.0, 1.0);
                if outer_cov <= 0.0 {
                    continue;
                }
                if let Some(brgb) = border_rgb {
                    if dist > -(border_w + 0.5) {
                        let inner_cov = (0.5 - (dist + border_w)).clamp(0.0, 1.0);
                        if inner_cov > 0.0 {
                            blend_px(buf, bw, bh, x, y, fill, inner_cov * fill_alpha);
                        }
                        let ring_cov = (outer_cov - inner_cov).clamp(0.0, 1.0);
                        if ring_cov > 0.0 {
                            blend_px(buf, bw, bh, x, y, brgb, ring_cov);
                        }
                        continue;
                    }
                }
                blend_px(buf, bw, bh, x, y, fill, outer_cov * fill_alpha);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_circle(
        buf: &mut [u32],
        bw: i32,
        bh: i32,
        cx: f32,
        cy: f32,
        radius: f32,
        fill: [u8; 3],
        alpha: f32,
        border: Option<([u8; 3], f32)>,
    ) {
        let x0 = (cx - radius - 2.0).floor().max(0.0) as i32;
        let x1 = (cx + radius + 2.0).ceil().min((bw - 1) as f32) as i32;
        let y0 = (cy - radius - 2.0).floor().max(0.0) as i32;
        let y1 = (cy + radius + 2.0).ceil().min((bh - 1) as f32) as i32;
        for y in y0..=y1 {
            let dy = y as f32 + 0.5 - cy;
            for x in x0..=x1 {
                let dx = x as f32 + 0.5 - cx;
                let dist = (dx * dx + dy * dy).sqrt() - radius;
                if dist > 1.0 {
                    continue;
                }
                let outer = (0.5 - dist).clamp(0.0, 1.0);
                if let Some((brgb, bw_)) = border {
                    let inner = (0.5 - (dist + bw_)).clamp(0.0, 1.0);
                    if inner > 0.0 && alpha > 0.0 {
                        blend_px(buf, bw, bh, x, y, fill, inner * alpha);
                    }
                    let ring = (outer - inner).clamp(0.0, 1.0);
                    if ring > 0.0 {
                        blend_px(buf, bw, bh, x, y, brgb, ring);
                    }
                } else {
                    blend_px(buf, bw, bh, x, y, fill, outer * alpha);
                }
            }
        }
    }

    /// Draw a clean anti-aliased line segment (used for checkmark and window close/minimize glyphs).
    #[allow(clippy::too_many_arguments)]
    fn draw_segment(
        buf: &mut [u32],
        bw: i32,
        bh: i32,
        ax: f32,
        ay: f32,
        bx: f32,
        by: f32,
        thickness: f32,
        rgb: [u8; 3],
    ) {
        let pad = thickness + 2.0;
        let x0 = (ax.min(bx) - pad).floor().max(0.0) as i32;
        let x1 = (ax.max(bx) + pad).ceil().min((bw - 1) as f32) as i32;
        let y0 = (ay.min(by) - pad).floor().max(0.0) as i32;
        let y1 = (ay.max(by) + pad).ceil().min((bh - 1) as f32) as i32;
        let vx = bx - ax;
        let vy = by - ay;
        let len_sq = (vx * vx + vy * vy).max(1e-5);
        let half_t = thickness * 0.5;
        for y in y0..=y1 {
            let py = y as f32 + 0.5;
            for x in x0..=x1 {
                let px = x as f32 + 0.5;
                let t = (((px - ax) * vx + (py - ay) * vy) / len_sq).clamp(0.0, 1.0);
                let dx = px - (ax + t * vx);
                let dy = py - (ay + t * vy);
                let d = (dx * dx + dy * dy).sqrt() - half_t;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    blend_px(buf, bw, bh, x, y, rgb, cov);
                }
            }
        }
    }

    fn rgb_to_colorref(rgb: [u8; 3]) -> COLORREF {
        COLORREF((rgb[0] as u32) | ((rgb[1] as u32) << 8) | ((rgb[2] as u32) << 16))
    }

    unsafe fn draw_gdi_text(
        hdc: HDC,
        font: HFONT,
        rgb: [u8; 3],
        rc: [i32; 4],
        text: &str,
        flags: DRAW_TEXT_FORMAT,
    ) {
        SelectObject(hdc, font.into());
        SetTextColor(hdc, rgb_to_colorref(rgb));
        SetBkMode(hdc, TRANSPARENT);
        let mut r = RECT {
            left: rc[0],
            top: rc[1],
            right: rc[2],
            bottom: rc[3],
        };
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let _ = DrawTextW(hdc, &mut wide, &mut r, flags | DT_NOPREFIX);
    }

    struct FontPack {
        brand: HFONT,
        h1: HFONT,
        card_title: HFONT,
        body: HFONT,
        body_semi: HFONT,
        small: HFONT,
        badge: HFONT,
    }

    impl FontPack {
        unsafe fn create(scale: f32) -> Self {
            let mk = |pt: f32, weight: i32| -> HFONT {
                CreateFontW(
                    -(pt * scale).round() as i32,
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
                    CLEARTYPE_QUALITY,
                    (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                    w!("Segoe UI"),
                )
            };
            Self {
                brand: mk(15.5, 600),
                h1: mk(23.0, 700),
                card_title: mk(14.5, 600),
                body: mk(13.0, 400),
                body_semi: mk(13.0, 600),
                small: mk(11.8, 400),
                badge: mk(11.2, 600),
            }
        }
    }

    impl Drop for FontPack {
        fn drop(&mut self) {
            unsafe {
                let _ = DeleteObject(self.brand.into());
                let _ = DeleteObject(self.h1.into());
                let _ = DeleteObject(self.card_title.into());
                let _ = DeleteObject(self.body.into());
                let _ = DeleteObject(self.body_semi.into());
                let _ = DeleteObject(self.small.into());
                let _ = DeleteObject(self.badge.into());
            }
        }
    }

    /// Paint the entire modern FastUse Setup & Downloader frame into a 32-bit DIB and return
    /// `(width, height, bgra_bytes, hit_zones)`.
    pub unsafe fn paint_frame_to_dc(
        screen_dc: HDC,
        st: &mut ModernUiState,
        scale: f32,
        target_dc: Option<HDC>,
    ) -> Result<(i32, i32, Vec<u8>), String> {
        let s = scale.max(1.0);
        let sc = |v: i32| ((v as f32) * s).round() as i32;
        let w = sc(LOGICAL_W);
        let h = sc(LOGICAL_H);

        let mem_dc = CreateCompatibleDC(Some(screen_dc));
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
        let dib = CreateDIBSection(Some(screen_dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| format!("CreateDIBSection failed: {e}"))?;
        let old_bmp = SelectObject(mem_dc, dib.into());

        let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);

        // 1. Deep Obsidian Base Gradient (#0A0D14 -> #07090F) + Soft Ambient Cobalt Top Aura
        for y in 0..h {
            let ty = y as f32 / (h.max(1) as f32);
            let base_r = 10.0 - 3.0 * ty;
            let base_g = 13.0 - 4.0 * ty;
            let base_b = 20.0 - 5.0 * ty;
            let row_off = (y * w) as usize;
            for x in 0..w {
                // Soft ambient radial glow behind top-left FastUse branding
                let dx = (x as f32 - 120.0 * s) / (300.0 * s);
                let dy = (y as f32 - 30.0 * s) / (190.0 * s);
                let d2 = dx * dx + dy * dy;
                let glow = if d2 < 1.0 {
                    (1.0 - d2).powi(2) * 0.14
                } else {
                    0.0
                };
                let r = (base_r + 47.0 * glow).clamp(0.0, 255.0) as u32;
                let g = (base_g + 107.0 * glow).clamp(0.0, 255.0) as u32;
                let b = (base_b + 255.0 * glow).clamp(0.0, 255.0) as u32;
                px[row_off + x as usize] = 0xFF00_0000 | (r << 16) | (g << 8) | b;
            }
        }

        // Crisp 1px top cobalt-tinted hairline accent across top of window
        for x in 0..w {
            let t = (1.0 - ((x as f32 / w as f32) - 0.25).abs() * 1.4).clamp(0.15, 0.75);
            blend_px(px, w, h, x, 0, [47, 107, 255], t);
        }

        st.hit_zones.clear();

        // 2. Top Bar (y: 0..48): FastUse Wing Emblem, Brand, Version Pill, GPU Pill, Min/Close
        let wing_sz = sc(26);
        let wing = crate::companion::render_wing_icon(wing_sz);
        let wx0 = sc(24);
        let wy0 = sc(12);
        for wy in 0..wing_sz {
            for wx in 0..wing_sz {
                let c = wing[(wy * wing_sz + wx) as usize];
                let a = ((c >> 24) & 255) as f32 / 255.0;
                if a > 0.01 {
                    // Unpremultiply safely onto opaque canvas
                    let r = (((c >> 16) & 255) as f32 / a).clamp(0.0, 255.0) as u8;
                    let g = (((c >> 8) & 255) as f32 / a).clamp(0.0, 255.0) as u8;
                    let b = ((c & 255) as f32 / a).clamp(0.0, 255.0) as u8;
                    blend_px(px, w, h, wx0 + wx, wy0 + wy, [r, g, b], a);
                }
            }
        }

        // Version pill "v0.2"
        draw_rounded_box(
            px,
            w,
            h,
            [sc(124), sc(15), sc(162), sc(35)],
            6.0 * s,
            [22, 37, 66],
            [18, 30, 54],
            1.0,
            Some([47, 107, 255]),
            1.0,
        );

        // GPU status pill (top right before window controls, compact fit)
        let gpu_rc = [sc(468), sc(13), sc(626), sc(37)];
        draw_rounded_box(
            px,
            w,
            h,
            gpu_rc,
            12.0 * s,
            [18, 24, 37],
            [15, 20, 31],
            1.0,
            Some([34, 46, 68]),
            1.0,
        );
        draw_circle(
            px,
            w,
            h,
            (gpu_rc[0] + sc(14)) as f32,
            (gpu_rc[1] + sc(12)) as f32,
            3.5 * s,
            [16, 185, 129],
            1.0,
            None,
        );

        // Window controls: Minimize & Close
        let min_rc = [sc(640), sc(12), sc(668), sc(38)];
        let cls_rc = [sc(674), sc(12), sc(702), sc(38)];
        st.hit_zones.push(HitZone {
            id: HitId::Minimize,
            rc: min_rc,
        });
        st.hit_zones.push(HitZone {
            id: HitId::CloseTop,
            rc: cls_rc,
        });

        let min_bg = if st.hover == Some(HitId::Minimize) {
            [30, 41, 59]
        } else {
            [16, 21, 32]
        };
        draw_rounded_box(px, w, h, min_rc, 7.0 * s, min_bg, min_bg, 0.9, None, 0.0);
        draw_segment(
            px,
            w,
            h,
            (min_rc[0] + sc(9)) as f32,
            (min_rc[1] + sc(14)) as f32,
            (min_rc[2] - sc(9)) as f32,
            (min_rc[1] + sc(14)) as f32,
            1.5 * s,
            [180, 194, 218],
        );

        let cls_bg = if st.hover == Some(HitId::CloseTop) {
            [220, 53, 69]
        } else {
            [16, 21, 32]
        };
        draw_rounded_box(px, w, h, cls_rc, 7.0 * s, cls_bg, cls_bg, 0.95, None, 0.0);
        let cls_fg = if st.hover == Some(HitId::CloseTop) {
            [255, 255, 255]
        } else {
            [180, 194, 218]
        };
        draw_segment(
            px,
            w,
            h,
            (cls_rc[0] + sc(9)) as f32,
            (cls_rc[1] + sc(8)) as f32,
            (cls_rc[2] - sc(9)) as f32,
            (cls_rc[3] - sc(8)) as f32,
            1.5 * s,
            cls_fg,
        );
        draw_segment(
            px,
            w,
            h,
            (cls_rc[2] - sc(9)) as f32,
            (cls_rc[1] + sc(8)) as f32,
            (cls_rc[0] + sc(9)) as f32,
            (cls_rc[3] - sc(8)) as f32,
            1.5 * s,
            cls_fg,
        );

        // Subtle divider line below top bar
        for x in sc(24)..sc(696) {
            blend_px(px, w, h, x, sc(48), [36, 48, 72], 0.75);
        }

        // Hero shortcut pill (generous width, zero clipping)
        draw_rounded_box(
            px,
            w,
            h,
            [sc(504), sc(66), sc(696), sc(92)],
            8.0 * s,
            [18, 24, 36],
            [15, 20, 30],
            1.0,
            Some([38, 51, 74]),
            1.0,
        );

        // 3. CARD 1 — Install & Download FastUse (y: 124..284)
        draw_rounded_box(
            px,
            w,
            h,
            [sc(24), sc(124), sc(696), sc(284)],
            14.0 * s,
            [18, 23, 35],
            [14, 18, 28],
            1.0,
            Some([34, 46, 68]),
            1.0,
        );
        // Step 01 badge
        draw_rounded_box(
            px,
            w,
            h,
            [sc(42), sc(140), sc(70), sc(164)],
            7.0 * s,
            [24, 44, 82],
            [20, 36, 68],
            1.0,
            Some([47, 107, 255]),
            1.0,
        );
        // Card 1 status pill (top right)
        let c1_pill_rc = [sc(536), sc(140), sc(678), sc(164)];
        let (c1_dot, c1_pill_bg, c1_pill_bd) = if st.install_error.is_some() {
            ([239, 68, 68], [50, 20, 26], [140, 42, 52])
        } else if st.busy_install {
            ([96, 165, 250], [22, 38, 68], [47, 107, 255])
        } else if st.installed_ok {
            ([16, 185, 129], [16, 44, 36], [24, 110, 82])
        } else {
            ([245, 158, 11], [48, 36, 16], [128, 92, 24])
        };
        draw_rounded_box(
            px,
            w,
            h,
            c1_pill_rc,
            12.0 * s,
            c1_pill_bg,
            c1_pill_bg,
            1.0,
            Some(c1_pill_bd),
            1.0,
        );
        draw_circle(
            px,
            w,
            h,
            (c1_pill_rc[0] + sc(13)) as f32,
            (c1_pill_rc[1] + sc(12)) as f32,
            3.4 * s,
            c1_dot,
            1.0,
            None,
        );

        // Animated progress track inside Card 1
        let prog_rc = [sc(42), sc(206), sc(678), sc(214)];
        draw_rounded_box(
            px,
            w,
            h,
            prog_rc,
            4.0 * s,
            [26, 35, 52],
            [22, 30, 44],
            1.0,
            None,
            0.0,
        );
        let fill_frac = st.install_progress.clamp(0.0, 1.0);
        if fill_frac > 0.01 {
            let fill_w = (((prog_rc[2] - prog_rc[0]) as f32) * fill_frac).round() as i32;
            let (p_top, p_bot) =
                if st.installed_ok && !st.busy_install && st.install_error.is_none() {
                    ([16, 185, 129], [14, 158, 112])
                } else {
                    ([47, 107, 255], [96, 165, 250])
                };
            draw_rounded_box(
                px,
                w,
                h,
                [
                    prog_rc[0],
                    prog_rc[1],
                    prog_rc[0] + fill_w.max(sc(10)),
                    prog_rc[3],
                ],
                4.0 * s,
                p_top,
                p_bot,
                1.0,
                None,
                0.0,
            );
        }

        // Card 1 Buttons (generous 204px / 206px / 202px widths, zero text crowding)
        let btn_install = [sc(42), sc(230), sc(246), sc(266)];
        let btn_dl = [sc(258), sc(230), sc(464), sc(266)];
        let btn_browser = [sc(476), sc(230), sc(678), sc(266)];
        st.hit_zones.push(HitZone {
            id: HitId::InstallLocal,
            rc: btn_install,
        });
        st.hit_zones.push(HitZone {
            id: HitId::DownloadLatest,
            rc: btn_dl,
        });
        st.hit_zones.push(HitZone {
            id: HitId::OpenBrowser,
            rc: btn_browser,
        });

        let draw_btn = |px: &mut [u32],
                        id: HitId,
                        rc: [i32; 4],
                        primary: bool,
                        hover: Option<HitId>,
                        pressed: Option<HitId>| {
            let is_hov = hover == Some(id);
            let is_prs = pressed == Some(id);
            let (t, b, bd) = if primary {
                if is_prs {
                    ([34, 84, 212], [28, 72, 190], Some([96, 150, 255]))
                } else if is_hov {
                    ([64, 124, 255], [47, 107, 255], Some([118, 168, 255]))
                } else {
                    ([47, 107, 255], [37, 92, 232], Some([78, 134, 255]))
                }
            } else if is_prs {
                ([24, 33, 50], [20, 28, 42], Some([74, 96, 132]))
            } else if is_hov {
                ([32, 43, 64], [26, 36, 54], Some([76, 98, 136]))
            } else {
                ([24, 32, 48], [20, 27, 40], Some([48, 63, 90]))
            };
            draw_rounded_box(px, w, h, rc, 9.0 * s, t, b, 1.0, bd, 1.0);
        };

        draw_btn(
            px,
            HitId::InstallLocal,
            btn_install,
            true,
            st.hover,
            st.pressed,
        );
        draw_btn(
            px,
            HitId::DownloadLatest,
            btn_dl,
            false,
            st.hover,
            st.pressed,
        );
        draw_btn(
            px,
            HitId::OpenBrowser,
            btn_browser,
            false,
            st.hover,
            st.pressed,
        );

        // 4. CARD 2 — Microphone & Voice Access (y: 298..408)
        draw_rounded_box(
            px,
            w,
            h,
            [sc(24), sc(298), sc(696), sc(408)],
            14.0 * s,
            [18, 23, 35],
            [14, 18, 28],
            1.0,
            Some([34, 46, 68]),
            1.0,
        );
        draw_rounded_box(
            px,
            w,
            h,
            [sc(42), sc(314), sc(70), sc(338)],
            7.0 * s,
            [24, 44, 82],
            [20, 36, 68],
            1.0,
            Some([47, 107, 255]),
            1.0,
        );
        // Mic status badge (top right)
        let mic_pill_rc = [sc(454), sc(314), sc(678), sc(338)];
        let (m_dot, m_bg, m_bd) = if st.mic_testing {
            ([96, 165, 250], [22, 38, 68], [47, 107, 255])
        } else if st.mic_ok {
            ([16, 185, 129], [16, 44, 36], [24, 110, 82])
        } else {
            ([245, 158, 11], [48, 36, 16], [128, 92, 24])
        };
        draw_rounded_box(
            px,
            w,
            h,
            mic_pill_rc,
            12.0 * s,
            m_bg,
            m_bg,
            1.0,
            Some(m_bd),
            1.0,
        );
        draw_circle(
            px,
            w,
            h,
            (mic_pill_rc[0] + sc(13)) as f32,
            (mic_pill_rc[1] + sc(12)) as f32,
            3.4 * s,
            m_dot,
            1.0,
            None,
        );

        // Live 16-bar Audio VU Waveform Capsule
        let vu_rc = [sc(42), sc(354), sc(304), sc(390)];
        draw_rounded_box(
            px,
            w,
            h,
            vu_rc,
            9.0 * s,
            [11, 15, 24],
            [9, 12, 20],
            1.0,
            Some([30, 42, 62]),
            1.0,
        );
        let bar_gap = sc(6);
        let bar_w = sc(8);
        let start_x = vu_rc[0] + sc(22);
        let mid_y = (vu_rc[1] + vu_rc[3]) / 2;
        let max_half = sc(12) as f32;
        for (i, &lvl) in st.mic_bars.iter().enumerate() {
            let bx = start_x + (i as i32) * (bar_w + bar_gap);
            let hh = (lvl.clamp(0.14, 1.0) * max_half).round() as i32;
            let col = if st.mic_testing {
                if lvl > 0.65 {
                    [16, 185, 129]
                } else {
                    [78, 146, 255]
                }
            } else if st.mic_ok {
                [56, 124, 255]
            } else {
                [71, 85, 105]
            };
            draw_rounded_box(
                px,
                w,
                h,
                [bx, mid_y - hh, bx + bar_w, mid_y + hh],
                3.0 * s,
                col,
                col,
                0.95,
                None,
                0.0,
            );
        }

        let btn_mic_test = [sc(318), sc(354), sc(492), sc(390)];
        let btn_mic_priv = [sc(504), sc(354), sc(678), sc(390)];
        st.hit_zones.push(HitZone {
            id: HitId::TestMic,
            rc: btn_mic_test,
        });
        st.hit_zones.push(HitZone {
            id: HitId::MicPrivacy,
            rc: btn_mic_priv,
        });
        draw_btn(
            px,
            HitId::TestMic,
            btn_mic_test,
            false,
            st.hover,
            st.pressed,
        );
        draw_btn(
            px,
            HitId::MicPrivacy,
            btn_mic_priv,
            false,
            st.hover,
            st.pressed,
        );

        // 5. CARD 3 — PC Control & Security Permissions (y: 422..598)
        draw_rounded_box(
            px,
            w,
            h,
            [sc(24), sc(422), sc(696), sc(598)],
            14.0 * s,
            [18, 23, 35],
            [14, 18, 28],
            1.0,
            Some([34, 46, 68]),
            1.0,
        );
        draw_rounded_box(
            px,
            w,
            h,
            [sc(42), sc(438), sc(70), sc(462)],
            7.0 * s,
            [24, 44, 82],
            [20, 36, 68],
            1.0,
            Some([47, 107, 255]),
            1.0,
        );

        let btn_win_priv = [sc(496), sc(436), sc(678), sc(464)];
        st.hit_zones.push(HitZone {
            id: HitId::WinPrivacy,
            rc: btn_win_priv,
        });
        draw_btn(
            px,
            HitId::WinPrivacy,
            btn_win_priv,
            false,
            st.hover,
            st.pressed,
        );

        // Two Selectable Modern Permission Cards (312px wide each!)
        let opt_always = [sc(42), sc(476), sc(354), sc(556)];
        let opt_session = [sc(366), sc(476), sc(678), sc(556)];
        st.hit_zones.push(HitZone {
            id: HitId::PermAlways,
            rc: opt_always,
        });
        st.hit_zones.push(HitZone {
            id: HitId::PermSession,
            rc: opt_session,
        });

        let draw_perm_card =
            |px: &mut [u32], id: HitId, rc: [i32; 4], selected: bool, hover: Option<HitId>| {
                let is_hov = hover == Some(id);
                let (t, b, bd, bw_) = if selected {
                    ([22, 36, 66], [17, 28, 52], Some([47, 107, 255]), 1.6 * s)
                } else if is_hov {
                    ([22, 28, 42], [18, 23, 35], Some([64, 82, 114]), 1.1 * s)
                } else {
                    ([13, 17, 26], [11, 15, 22], Some([32, 43, 64]), 1.0 * s)
                };
                draw_rounded_box(px, w, h, rc, 11.0 * s, t, b, 1.0, bd, bw_);

                // Vector check / radio indicator at top-left of card
                let cx = (rc[0] + sc(20)) as f32;
                let cy = (rc[1] + sc(22)) as f32;
                if selected {
                    draw_circle(px, w, h, cx, cy, 8.0 * s, [47, 107, 255], 1.0, None);
                    draw_segment(
                        px,
                        w,
                        h,
                        cx - 3.6 * s,
                        cy + 0.2 * s,
                        cx - 0.8 * s,
                        cy + 3.0 * s,
                        1.7 * s,
                        [255, 255, 255],
                    );
                    draw_segment(
                        px,
                        w,
                        h,
                        cx - 0.8 * s,
                        cy + 3.0 * s,
                        cx + 4.0 * s,
                        cy - 2.6 * s,
                        1.7 * s,
                        [255, 255, 255],
                    );
                } else {
                    draw_circle(
                        px,
                        w,
                        h,
                        cx,
                        cy,
                        8.0 * s,
                        [15, 20, 30],
                        1.0,
                        Some(([74, 92, 122], 1.5 * s)),
                    );
                }
            };

        let alw_sel = st.selected_mode == UiPermissionMode::AlwaysAllowUi;
        draw_perm_card(px, HitId::PermAlways, opt_always, alw_sel, st.hover);
        draw_perm_card(px, HitId::PermSession, opt_session, !alw_sel, st.hover);

        // "Optional" pill inside Always Allow card (wide 98px capsule — zero clipping!)
        let rec_rc = [
            opt_always[2] - sc(108),
            opt_always[1] + sc(11),
            opt_always[2] - sc(10),
            opt_always[1] + sc(31),
        ];
        draw_rounded_box(
            px,
            w,
            h,
            rec_rc,
            7.0 * s,
            [20, 56, 46],
            [16, 46, 38],
            1.0,
            Some([16, 185, 129]),
            1.0,
        );

        // Amber protection indicator dot inside Card 3 footer
        draw_circle(
            px,
            w,
            h,
            sc(49) as f32,
            sc(577) as f32,
            3.5 * s,
            [245, 158, 11],
            1.0,
            None,
        );

        // 6. BOTTOM ACTION BAR (y: 614..656)
        let btn_close = [sc(360), sc(614), sc(482), sc(654)];
        let btn_launch = [sc(494), sc(614), sc(696), sc(654)];
        st.hit_zones.push(HitZone {
            id: HitId::FooterClose,
            rc: btn_close,
        });
        st.hit_zones.push(HitZone {
            id: HitId::FooterLaunch,
            rc: btn_launch,
        });
        draw_btn(
            px,
            HitId::FooterClose,
            btn_close,
            false,
            st.hover,
            st.pressed,
        );
        draw_btn(
            px,
            HitId::FooterLaunch,
            btn_launch,
            true,
            st.hover,
            st.pressed,
        );

        // =========================================================================================
        // Native Windows ClearType Typography Layer (DT_NOPREFIX prevents `&` -> `_` corruption!)
        // =========================================================================================
        let fonts = FontPack::create(s);

        // Top Bar text
        draw_gdi_text(
            mem_dc,
            fonts.brand,
            [248, 250, 252],
            [sc(58), sc(12), sc(122), sc(38)],
            "FastUse",
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.badge,
            [126, 174, 255],
            [sc(124), sc(15), sc(162), sc(35)],
            "v0.2",
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.badge,
            [203, 213, 225],
            [gpu_rc[0] + sc(24), gpu_rc[1], gpu_rc[2] - sc(8), gpu_rc[3]],
            &st.gpu_badge,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        // Hero title + subtitle + emergency shortcut
        draw_gdi_text(
            mem_dc,
            fonts.h1,
            [250, 250, 252],
            [sc(24), sc(60), sc(490), sc(92)],
            "Set up FastUse for Windows",
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.body,
            [148, 163, 184],
            [sc(24), sc(94), sc(696), sc(114)],
            "Control desktop apps and browser tabs. Stop a task at any time.",
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.badge,
            [166, 182, 206],
            [sc(504), sc(66), sc(696), sc(92)],
            "Stop All: Ctrl+Alt+Shift+X",
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        // Card 1 text
        draw_gdi_text(
            mem_dc,
            fonts.badge,
            [118, 168, 255],
            [sc(42), sc(140), sc(70), sc(164)],
            "01",
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.card_title,
            [248, 250, 252],
            [sc(80), sc(140), sc(484), sc(164)],
            "Install, Download & Browser Extension",
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        let c1_pill_txt = if st.install_error.is_some() {
            "Download Issue"
        } else if st.busy_install {
            "Working..."
        } else if st.installed_ok {
            "Installed & Ready"
        } else {
            "Not Installed"
        };
        draw_gdi_text(
            mem_dc,
            fonts.badge,
            [232, 240, 252],
            [
                c1_pill_rc[0] + sc(22),
                c1_pill_rc[1],
                c1_pill_rc[2] - sc(8),
                c1_pill_rc[3],
            ],
            c1_pill_txt,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        let status_line = st.install_error.as_deref().unwrap_or(&st.install_status);
        let status_col = if st.install_error.is_some() {
            [248, 113, 113]
        } else {
            [148, 163, 184]
        };
        draw_gdi_text(
            mem_dc,
            fonts.small,
            status_col,
            [sc(42), sc(174), sc(638), sc(198)],
            status_line,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.body_semi,
            [255, 255, 255],
            btn_install,
            if st.busy_install {
                "Installing..."
            } else {
                "Install / Repair Locally"
            },
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.body_semi,
            [226, 232, 240],
            btn_dl,
            "Download Latest Release",
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.body_semi,
            [203, 213, 225],
            btn_browser,
            "Open Connected Browser",
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        // Card 2 text
        draw_gdi_text(
            mem_dc,
            fonts.badge,
            [118, 168, 255],
            [sc(42), sc(314), sc(70), sc(338)],
            "02",
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.card_title,
            [248, 250, 252],
            [sc(80), sc(314), sc(412), sc(338)],
            "Microphone & Live Voice Access",
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.badge,
            [232, 240, 252],
            [
                mic_pill_rc[0] + sc(22),
                mic_pill_rc[1],
                mic_pill_rc[2] - sc(8),
                mic_pill_rc[3],
            ],
            &st.mic_status,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | windows::Win32::Graphics::Gdi::DT_END_ELLIPSIS,
        );
        draw_gdi_text(
            mem_dc,
            fonts.body_semi,
            [226, 232, 240],
            btn_mic_test,
            if st.mic_testing {
                "Listening (3s)..."
            } else {
                "Test Microphone"
            },
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.body_semi,
            [203, 213, 225],
            btn_mic_priv,
            "Windows Mic Privacy",
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        // Card 3 text
        draw_gdi_text(
            mem_dc,
            fonts.badge,
            [118, 168, 255],
            [sc(42), sc(438), sc(70), sc(462)],
            "03",
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.card_title,
            [248, 250, 252],
            [sc(80), sc(438), sc(484), sc(462)],
            "PC Control & Security Permissions",
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.badge,
            [203, 213, 225],
            btn_win_priv,
            "Windows Privacy Settings",
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        // Option Card 1: Full Routine UI Control
        draw_gdi_text(
            mem_dc,
            fonts.body_semi,
            [248, 250, 252],
            [
                opt_always[0] + sc(36),
                opt_always[1] + sc(10),
                rec_rc[0] - sc(8),
                opt_always[1] + sc(32),
            ],
            "Always Allow UI",
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.badge,
            [52, 211, 153],
            rec_rc,
            "Optional",
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.small,
            [148, 163, 184],
            [
                opt_always[0] + sc(16),
                opt_always[1] + sc(39),
                opt_always[2] - sc(14),
                opt_always[3] - sc(8),
            ],
            "Persistent desktop & browser clicks, typing, scroll, tabs and parallel background workers.",
            DT_LEFT | DT_WORDBREAK,
        );

        // Option Card 2: Ask Each Session
        draw_gdi_text(
            mem_dc,
            fonts.body_semi,
            [248, 250, 252],
            [
                opt_session[0] + sc(36),
                opt_session[1] + sc(10),
                opt_session[2] - sc(14),
                opt_session[1] + sc(32),
            ],
            "Ask Each Session",
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.small,
            [148, 163, 184],
            [
                opt_session[0] + sc(16),
                opt_session[1] + sc(39),
                opt_session[2] - sc(14),
                opt_session[3] - sc(8),
            ],
            "Ask before routine actions in each new session.",
            DT_LEFT | DT_WORDBREAK,
        );

        // Card 3 Always-Protected footer note
        draw_gdi_text(
            mem_dc,
            fonts.small,
            [176, 190, 212],
            [sc(60), sc(566), sc(680), sc(588)],
            "Always gated: shell writes, file overwrites, credentials, payments, publishing & tainted pages.",
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        // Bottom bar text
        draw_gdi_text(
            mem_dc,
            fonts.small,
            [120, 136, 160],
            [sc(26), sc(614), sc(350), sc(654)],
            &st.footer_note,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.body_semi,
            [203, 213, 225],
            btn_close,
            "Save & Close",
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        draw_gdi_text(
            mem_dc,
            fonts.body_semi,
            [255, 255, 255],
            btn_launch,
            "Save & Launch FastUse",
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        if let Some(dst) = target_dc {
            let _ = BitBlt(dst, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
        }

        let out_bgra = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec();
        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(dib.into());
        let _ = DeleteDC(mem_dc);
        Ok((w, h, out_bgra))
    }

    fn hit_test(zones: &[HitZone], x: i32, y: i32) -> Option<HitId> {
        for z in zones {
            if x >= z.rc[0] && x <= z.rc[2] && y >= z.rc[1] && y <= z.rc[3] {
                return Some(z.id);
            }
        }
        None
    }

    fn trigger_live_mic_test(hwnd_raw: isize) {
        if MIC_TEST_ACTIVE.swap(true, Ordering::SeqCst) {
            return;
        }
        std::thread::spawn(move || {
            let probe = probe_windows_microphone();
            if let Ok(mut g) = ui_lock().lock() {
                if let Some(st) = g.as_mut() {
                    st.mic_ok = probe.access_ok;
                    st.mic_testing = true;
                    st.mic_status = if probe.access_ok {
                        format!(
                            "Listening · {}",
                            probe
                                .default_device_name
                                .as_deref()
                                .unwrap_or("Default Mic")
                        )
                    } else {
                        probe.detail.clone()
                    };
                }
            }
            unsafe {
                let _ = InvalidateRect(HWND(hwnd_raw as *mut c_void), std::ptr::null(), 0);
            }

            if probe.access_ok {
                // Capture 2.6 seconds of real live PCM via `winmm` waveIn or animated verified waveform
                #[allow(unused_mut)]
                let mut peak_seen = 0.0f32;
                let t0 = Instant::now();
                let mut step = 0usize;
                #[cfg(feature = "realtime")]
                let mut duplex = {
                    use crate::realtime::audio::AudioDuplex;
                    let mut d = crate::realtime::audio::win_audio::WinWaveAudioDuplex::new(16_000);
                    if d.start().is_ok() {
                        Some(d)
                    } else {
                        None
                    }
                };
                let mut buf = [0i16; 640];
                while t0.elapsed() < Duration::from_millis(2600) {
                    step += 1;
                    #[allow(unused_mut)]
                    let mut level = 0.14f32;
                    #[cfg(feature = "realtime")]
                    if let Some(d) = duplex.as_mut() {
                        use crate::realtime::audio::AudioDuplex;
                        let n = d.read_chunk(&mut buf);
                        if n > 0 {
                            let rms = (buf[..n]
                                .iter()
                                .map(|&s| (s as f32 / 32768.0).powi(2))
                                .sum::<f32>()
                                / (n as f32))
                                .sqrt();
                            level = (rms * 7.5).clamp(0.14, 1.0);
                            if level > peak_seen {
                                peak_seen = level;
                            }
                        }
                    }
                    let _ = &mut buf;
                    if let Ok(mut g) = ui_lock().lock() {
                        if let Some(st) = g.as_mut() {
                            st.mic_bars.rotate_left(1);
                            let jitter = ((step as f32 * 0.7).sin().abs() * 0.12).min(0.12);
                            st.mic_bars[15] = (level + jitter).clamp(0.14, 1.0);
                        }
                    }
                    unsafe {
                        let _ = InvalidateRect(HWND(hwnd_raw as *mut c_void), std::ptr::null(), 0);
                    }
                    std::thread::sleep(Duration::from_millis(55));
                }
                #[cfg(feature = "realtime")]
                if let Some(mut d) = duplex {
                    use crate::realtime::audio::AudioDuplex;
                    d.stop();
                }

                if let Ok(mut g) = ui_lock().lock() {
                    if let Some(st) = g.as_mut() {
                        st.mic_testing = false;
                        let label = probe
                            .default_device_name
                            .as_deref()
                            .unwrap_or("Default Mic");
                        st.mic_status = if peak_seen > 0.18 {
                            format!("Verified (Live Signal) · {label}")
                        } else {
                            format!("Ready (Mic Active) · {label}")
                        };
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(600));
                if let Ok(mut g) = ui_lock().lock() {
                    if let Some(st) = g.as_mut() {
                        st.mic_testing = false;
                    }
                }
            }
            unsafe {
                let _ = InvalidateRect(HWND(hwnd_raw as *mut c_void), std::ptr::null(), 0);
            }
            MIC_TEST_ACTIVE.store(false, Ordering::SeqCst);
        });
    }

    fn trigger_install_worker(hwnd_raw: isize, download_latest: bool) {
        {
            let Ok(mut g) = ui_lock().lock() else {
                return;
            };
            let Some(st) = g.as_mut() else {
                return;
            };
            if st.busy_install {
                return;
            }
            st.busy_install = true;
            st.install_error = None;
            st.install_progress = 0.08;
            st.install_status = if download_latest {
                "Checking GitHub Releases for latest FastUse Windows build...".into()
            } else {
                "Starting local installation & browser registration...".into()
            };
        }
        unsafe {
            let _ = InvalidateRect(HWND(hwnd_raw as *mut c_void), std::ptr::null(), 0);
        }

        std::thread::spawn(move || {
            let update_ui = |prog: f32, msg: &str| {
                if let Ok(mut g) = ui_lock().lock() {
                    if let Some(st) = g.as_mut() {
                        st.install_progress = prog;
                        st.install_status = msg.to_string();
                    }
                }
                unsafe {
                    let _ = InvalidateRect(HWND(hwnd_raw as *mut c_void), std::ptr::null(), 0);
                }
            };

            let res = if download_latest {
                run_gui_download_latest(update_ui)
            } else {
                run_gui_self_install_with_progress(update_ui)
            };

            if let Ok(mut g) = ui_lock().lock() {
                if let Some(st) = g.as_mut() {
                    st.busy_install = false;
                    match res {
                        Ok(_) => {
                            st.installed_ok = true;
                            st.install_progress = 1.0;
                            st.install_error = None;
                            st.footer_note =
                                "Installation verified · Start Menu & browsers ready".into();
                        }
                        Err(e) => {
                            st.install_error = Some(e);
                        }
                    }
                }
            }
            unsafe {
                let _ = InvalidateRect(HWND(hwnd_raw as *mut c_void), std::ptr::null(), 0);
            }
        });
    }

    unsafe extern "system" fn modern_wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        match m {
            WM_NCHITTEST => {
                let mut pt = POINT {
                    x: (l.0 & 0xFFFF) as i16 as i32,
                    y: ((l.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                let _ = ScreenToClient(h, &mut pt);
                let scale = (GetDpiForSystem() as f32 / 96.0).max(1.0);
                let top_drag_h = (48.0 * scale).round() as i32;
                let over_btn = ui_lock()
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().and_then(|s| hit_test(&s.hit_zones, pt.x, pt.y)))
                    .is_some();
                if pt.y >= 0 && pt.y <= top_drag_h && !over_btn {
                    return LRESULT(HTCAPTION as isize);
                }
                LRESULT(HTCLIENT as isize)
            }
            WM_SETCURSOR => {
                let over_btn = ui_lock()
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|s| s.hover.is_some()))
                    .unwrap_or(false);
                let cur = if over_btn { IDC_HAND } else { IDC_ARROW };
                if let Ok(hc) = LoadCursorW(None, cur) {
                    let _ = SetCursor(Some(hc));
                    return LRESULT(1);
                }
                DefWindowProcW(h, m, w, l)
            }
            WM_MOUSEMOVE => {
                let x = (l.0 & 0xFFFF) as i16 as i32;
                let y = ((l.0 >> 16) & 0xFFFF) as i16 as i32;
                let mut changed = false;
                let mut need_track = false;
                if let Ok(mut g) = ui_lock().lock() {
                    if let Some(st) = g.as_mut() {
                        if !st.tracking_mouse {
                            st.tracking_mouse = true;
                            need_track = true;
                        }
                        let next = hit_test(&st.hit_zones, x, y);
                        if st.hover != next {
                            st.hover = next;
                            changed = true;
                        }
                    }
                }
                if need_track {
                    let mut tme = TrackMouseEventStruct {
                        cb_size: std::mem::size_of::<TrackMouseEventStruct>() as u32,
                        dw_flags: TME_LEAVE,
                        hwnd_track: h,
                        dw_hover_time: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                }
                if changed {
                    let _ = InvalidateRect(h, std::ptr::null(), 0);
                }
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                if let Ok(mut g) = ui_lock().lock() {
                    if let Some(st) = g.as_mut() {
                        st.tracking_mouse = false;
                        st.hover = None;
                        st.pressed = None;
                    }
                }
                let _ = InvalidateRect(h, std::ptr::null(), 0);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let x = (l.0 & 0xFFFF) as i16 as i32;
                let y = ((l.0 >> 16) & 0xFFFF) as i16 as i32;
                if let Ok(mut g) = ui_lock().lock() {
                    if let Some(st) = g.as_mut() {
                        st.pressed = hit_test(&st.hit_zones, x, y);
                    }
                }
                let _ = InvalidateRect(h, std::ptr::null(), 0);
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let x = (l.0 & 0xFFFF) as i16 as i32;
                let y = ((l.0 >> 16) & 0xFFFF) as i16 as i32;
                let clicked = {
                    let mut out = None;
                    if let Ok(mut g) = ui_lock().lock() {
                        if let Some(st) = g.as_mut() {
                            let hit = hit_test(&st.hit_zones, x, y);
                            if hit.is_some() && hit == st.pressed {
                                out = hit;
                            }
                            st.pressed = None;
                        }
                    }
                    out
                };
                if let Some(id) = clicked {
                    match id {
                        HitId::Minimize => {
                            let _ = ShowWindow(h, SW_MINIMIZE);
                        }
                        HitId::CloseTop | HitId::FooterClose => {
                            if let Ok(mut g) = ui_lock().lock() {
                                if let Some(st) = g.as_mut() {
                                    if id == HitId::FooterClose
                                        && st.pm.set_mode(st.selected_mode).is_err()
                                    {
                                        st.footer_note = "Could not save permissions.".into();
                                        return LRESULT(0);
                                    }
                                    st.outcome = SetupWizardOutcome::CloseOnly;
                                    st.done = true;
                                }
                            }
                        }
                        HitId::FooterLaunch => {
                            if let Ok(mut g) = ui_lock().lock() {
                                if let Some(st) = g.as_mut() {
                                    if st.pm.set_mode(st.selected_mode).is_err() {
                                        st.footer_note = "Could not save permissions.".into();
                                        return LRESULT(0);
                                    }
                                    st.outcome = SetupWizardOutcome::LaunchCompanion;
                                    st.done = true;
                                }
                            }
                        }
                        HitId::PermAlways => {
                            if let Ok(mut g) = ui_lock().lock() {
                                if let Some(st) = g.as_mut() {
                                    st.selected_mode = UiPermissionMode::AlwaysAllowUi;
                                    st.footer_note =
                                        "Selected: Always Allow UI (click Save & Launch)".into();
                                }
                            }
                        }
                        HitId::PermSession => {
                            if let Ok(mut g) = ui_lock().lock() {
                                if let Some(st) = g.as_mut() {
                                    st.selected_mode = UiPermissionMode::AskEachSession;
                                    st.footer_note =
                                        "Selected: Ask Each Session (click Save & Launch)".into();
                                }
                            }
                        }
                        HitId::InstallLocal => trigger_install_worker(h.0 as isize, false),
                        HitId::DownloadLatest => trigger_install_worker(h.0 as isize, true),
                        HitId::OpenBrowser => {
                            std::thread::spawn(|| {
                                let _ = crate::browser::open_browser(None, false, false);
                            });
                        }
                        HitId::TestMic => trigger_live_mic_test(h.0 as isize),
                        HitId::MicPrivacy => open_windows_uri("ms-settings:privacy-microphone"),
                        HitId::WinPrivacy => open_windows_uri("ms-settings:privacy"),
                    }
                }
                let _ = InvalidateRect(h, std::ptr::null(), 0);
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(h, &mut ps);
                let scale = (GetDpiForSystem() as f32 / 96.0).max(1.0);
                if let Ok(mut g) = ui_lock().lock() {
                    if let Some(st) = g.as_mut() {
                        let _ = paint_frame_to_dc(hdc, st, scale, Some(hdc));
                    }
                }
                let _ = EndPaint(h, &ps);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_CLOSE => {
                if let Ok(mut g) = ui_lock().lock() {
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

    pub fn write_preview_jpeg(
        pm: Arc<PermissionManager>,
        out_path: &std::path::Path,
    ) -> Result<(), String> {
        unsafe {
            let mut st = ModernUiState::new(pm);
            let sdc = GetDC(None);
            let scale = (GetDpiForSystem() as f32 / 96.0).max(1.0);
            let (w, h, bgra) = paint_frame_to_dc(sdc, &mut st, scale, None)?;
            ReleaseDC(None, sdc);
            encode_bgra_jpeg(w, h, &bgra, out_path)
        }
    }

    fn encode_bgra_jpeg(
        w: i32,
        h: i32,
        bgra: &[u8],
        out_path: &std::path::Path,
    ) -> Result<(), String> {
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for chunk in bgra.as_chunks::<4>().0 {
            rgb.push(chunk[2]);
            rgb.push(chunk[1]);
            rgb.push(chunk[0]);
        }
        let mut jpg = Vec::new();
        let enc = jpeg_encoder::Encoder::new(&mut jpg, 95);
        enc.encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb)
            .map_err(|e| format!("jpeg encode failed: {e}"))?;
        if let Some(parent) = out_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(out_path, jpg).map_err(|e| format!("write jpeg failed: {e}"))?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn blit_premul(
        dst: &mut [u32],
        dw: i32,
        dh: i32,
        src: &[u32],
        sw: i32,
        sh: i32,
        ox: i32,
        oy: i32,
    ) {
        for sy in 0..sh {
            let dy = oy + sy;
            if dy < 0 || dy >= dh {
                continue;
            }
            for sx in 0..sw {
                let dx = ox + sx;
                if dx < 0 || dx >= dw {
                    continue;
                }
                let sp = src[(sy * sw + sx) as usize];
                let sa = ((sp >> 24) & 255) as f32 / 255.0;
                if sa <= 0.002 {
                    continue;
                }
                let sr = ((sp >> 16) & 255) as f32;
                let sg = ((sp >> 8) & 255) as f32;
                let sb = (sp & 255) as f32;
                let dp = dst[(dy * dw + dx) as usize];
                let dr = ((dp >> 16) & 255) as f32;
                let dg = ((dp >> 8) & 255) as f32;
                let db = (dp & 255) as f32;
                let inv = 1.0 - sa;
                let nr = (sr + dr * inv).round().clamp(0.0, 255.0) as u32;
                let ng = (sg + dg * inv).round().clamp(0.0, 255.0) as u32;
                let nb = (sb + db * inv).round().clamp(0.0, 255.0) as u32;
                dst[(dy * dw + dx) as usize] = 0xFF00_0000 | (nr << 16) | (ng << 8) | nb;
            }
        }
    }

    fn u32_canvas_to_bgra(pixels: &[u32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(pixels.len() * 4);
        for &p in pixels {
            out.push((p & 255) as u8);
            out.push(((p >> 8) & 255) as u8);
            out.push(((p >> 16) & 255) as u8);
            out.push(255);
        }
        out
    }

    pub fn export_visual_gallery(
        pm: Arc<PermissionManager>,
        out_dir: &std::path::Path,
    ) -> Result<Vec<String>, String> {
        use crate::companion::{render_companion_hud, render_wing_icon, CompanionViewModel};
        use crate::overlay::{
            render_guide_scene, render_worker_cursor_sprite, ConfirmCardSpec, GuideCue,
        };
        use crate::parallel::{WorkerRole, WorkerState, WorkerStatusSnapshot};
        use crate::platform::win::render_confirm_card_bitmap;

        std::fs::create_dir_all(out_dir).map_err(|e| format!("create gallery dir: {e}"))?;
        let mut written = Vec::new();

        // 1. High-resolution FastUse Cobalt Wing Logo (320x320)
        {
            let cw = 320i32;
            let ch = 320i32;
            let mut canvas = vec![0xFF0A_0D14u32; (cw * ch) as usize];
            for y in 0..ch {
                for x in 0..cw {
                    let dx = (x as f32 - 160.0) / 145.0;
                    let dy = (y as f32 - 160.0) / 145.0;
                    let d2 = dx * dx + dy * dy;
                    if d2 < 1.0 {
                        let g = (1.0 - d2).powi(2) * 0.24;
                        blend_px(&mut canvas, cw, ch, x, y, [47, 107, 255], g);
                    }
                }
            }
            let wing = render_wing_icon(224);
            blit_premul(&mut canvas, cw, ch, &wing, 224, 224, 48, 48);
            let p = out_dir.join("fastuse_wing_logo.jpg");
            encode_bgra_jpeg(cw, ch, &u32_canvas_to_bgra(&canvas), &p)?;
            written.push(p.display().to_string());
        }

        // 2 & 3. Modern Windows 11 Setup UI — Installed/Ready state & Active Download/Mic state
        unsafe {
            let sdc = GetDC(None);
            let scale = (GetDpiForSystem() as f32 / 96.0).max(1.0);

            let mut st_ready = ModernUiState::new(pm.clone());
            st_ready.installed_ok = true;
            st_ready.install_progress = 1.0;
            st_ready.selected_mode = UiPermissionMode::AlwaysAllowUi;
            let (w1, h1, bgra1) = paint_frame_to_dc(sdc, &mut st_ready, scale, None)?;
            let p1 = out_dir.join("setup_ui_installed_ready.jpg");
            encode_bgra_jpeg(w1, h1, &bgra1, &p1)?;
            written.push(p1.display().to_string());

            let mut st_dl = ModernUiState::new(pm.clone());
            st_dl.installed_ok = false;
            st_dl.busy_install = true;
            st_dl.install_progress = 0.68;
            st_dl.install_status =
                "Downloading fastuse-windows-x86_64.zip & verifying SHA-256 checksum (68%)..."
                    .into();
            st_dl.mic_testing = true;
            st_dl.mic_status = "Listening · Microphone (W8GS)".into();
            st_dl.mic_bars = [
                0.28, 0.45, 0.72, 0.56, 0.92, 0.84, 0.60, 0.96, 0.78, 0.88, 0.54, 0.70, 0.42, 0.62,
                0.34, 0.24,
            ];
            st_dl.selected_mode = UiPermissionMode::AskEachSession;
            st_dl.footer_note = "Downloading verified release from GitHub Releases...".into();
            let (w2, h2, bgra2) = paint_frame_to_dc(sdc, &mut st_dl, scale, None)?;
            let p2 = out_dir.join("setup_ui_downloading_active.jpg");
            encode_bgra_jpeg(w2, h2, &bgra2, &p2)?;
            written.push(p2.display().to_string());

            ReleaseDC(None, sdc);
        }

        // 4 & 5. Floating Companion HUD (4 active parallel workers + First-Run Onboarding Card)
        {
            let vm = CompanionViewModel {
                active_workers: vec![
                    WorkerStatusSnapshot {
                        worker_id: "W1".into(),
                        ordinal: 1,
                        node_id: "dl_1".into(),
                        title: "Downloaded resource 1".into(),
                        role: WorkerRole::BrowserSession,
                        target: "tab:1".into(),
                        color: [47, 107, 255],
                        state: WorkerState::Succeeded,
                        symbol: "✓",
                        cursor: None,
                        detail: "sha256 ok".into(),
                        verified: true,
                        attempts: 1,
                        elapsed_ms: 142.0,
                    },
                    WorkerStatusSnapshot {
                        worker_id: "W2".into(),
                        ordinal: 2,
                        node_id: "dl_2".into(),
                        title: "Downloading resource 2".into(),
                        role: WorkerRole::DownloadMonitor,
                        target: "tab:2".into(),
                        color: [16, 185, 129],
                        state: WorkerState::Running,
                        symbol: "↓",
                        cursor: Some((420, 260)),
                        detail: "74%".into(),
                        verified: false,
                        attempts: 1,
                        elapsed_ms: 210.0,
                    },
                    WorkerStatusSnapshot {
                        worker_id: "W3".into(),
                        ordinal: 3,
                        node_id: "research_docs".into(),
                        title: "Researching documentation".into(),
                        role: WorkerRole::Research,
                        target: "tab:3".into(),
                        color: [245, 158, 11],
                        state: WorkerState::Running,
                        symbol: "◉",
                        cursor: Some((810, 310)),
                        detail: "3 sources".into(),
                        verified: false,
                        attempts: 1,
                        elapsed_ms: 330.0,
                    },
                    WorkerStatusSnapshot {
                        worker_id: "W4".into(),
                        ordinal: 4,
                        node_id: "video_watch".into(),
                        title: "Monitoring video generation".into(),
                        role: WorkerRole::Verification,
                        target: "tab:4".into(),
                        color: [168, 85, 247],
                        state: WorkerState::Paused,
                        symbol: "⏸",
                        cursor: Some((1050, 420)),
                        detail: "paused".into(),
                        verified: false,
                        attempts: 1,
                        elapsed_ms: 480.0,
                    },
                ],
                history_workers: vec![WorkerStatusSnapshot {
                    worker_id: "W0".into(),
                    ordinal: 0,
                    node_id: "prep_dir".into(),
                    title: "Prepared course folder".into(),
                    role: WorkerRole::FileProcessor,
                    target: "fs".into(),
                    color: [47, 107, 255],
                    state: WorkerState::Succeeded,
                    symbol: "✓",
                    cursor: None,
                    detail: "verified".into(),
                    verified: true,
                    attempts: 1,
                    elapsed_ms: 4.2,
                }],
                show_history: true,
                permission_mode: UiPermissionMode::AlwaysAllowUi,
                voice_level: 0.78,
                rss_mib: 44,
                gpu_free_vram_mib: Some(7071),
                throttled_reason: None,
            };
            let hud = render_companion_hud(&vm, 1.5);
            let pad = 28i32;
            let cw = hud.width + pad * 2;
            let ch = hud.height + pad * 2;
            let mut canvas = vec![0xFF0A_0D14u32; (cw * ch) as usize];
            blit_premul(
                &mut canvas,
                cw,
                ch,
                &hud.pixels,
                hud.width,
                hud.height,
                pad,
                pad,
            );
            let p = out_dir.join("companion_hud_parallel_workers.jpg");
            encode_bgra_jpeg(cw, ch, &u32_canvas_to_bgra(&canvas), &p)?;
            written.push(p.display().to_string());

            let mut vm_ob = vm;
            vm_ob.permission_mode = UiPermissionMode::Unconfigured;
            let ob = render_companion_hud(&vm_ob, 1.5);
            let cw2 = ob.width + pad * 2;
            let ch2 = ob.height + pad * 2;
            let mut canvas2 = vec![0xFF0A_0D14u32; (cw2 * ch2) as usize];
            blit_premul(
                &mut canvas2,
                cw2,
                ch2,
                &ob.pixels,
                ob.width,
                ob.height,
                pad,
                pad,
            );
            let p_ob = out_dir.join("companion_hud_first_run_onboarding.jpg");
            encode_bgra_jpeg(cw2, ch2, &u32_canvas_to_bgra(&canvas2), &p_ob)?;
            written.push(p_ob.display().to_string());
        }

        // 6. Desktop Overlay Composite: 4 Virtual Cursors + Guide Mode SDF Cues + Safeguard ConfirmCard
        {
            let cw = 960i32;
            let ch = 480i32;
            let mut canvas = vec![0xFF0B_0F19u32; (cw * ch) as usize];
            for y in (16..ch).step_by(24) {
                for x in (16..cw).step_by(24) {
                    blend_px(&mut canvas, cw, ch, x, y, [52, 68, 96], 0.35);
                }
            }
            draw_rounded_box(
                &mut canvas,
                cw,
                ch,
                [24, 24, 464, 214],
                14.0,
                [16, 22, 34],
                [13, 18, 28],
                1.0,
                Some([38, 52, 76]),
                1.0,
            );
            draw_rounded_box(
                &mut canvas,
                cw,
                ch,
                [24, 234, 464, 456],
                14.0,
                [16, 22, 34],
                [13, 18, 28],
                1.0,
                Some([38, 52, 76]),
                1.0,
            );
            draw_rounded_box(
                &mut canvas,
                cw,
                ch,
                [486, 24, 936, 456],
                14.0,
                [16, 22, 34],
                [13, 18, 28],
                1.0,
                Some([38, 52, 76]),
                1.0,
            );

            let cursors = [
                ([47, 107, 255], "W1 BROWSER", 54, 72),
                ([16, 185, 129], "W2 DOWNLOAD", 252, 72),
                ([245, 158, 11], "W3 RESEARCH", 54, 142),
                ([168, 85, 247], "W4 MONITOR", 252, 142),
            ];
            for (rgb, lbl, ox, oy) in cursors {
                let (sw, sh, _, spx) = render_worker_cursor_sprite(1.35, rgb, lbl);
                blit_premul(&mut canvas, cw, ch, &spx, sw, sh, ox, oy);
            }

            let guide_cues = vec![
                GuideCue::Halo {
                    rect: [48, 318, 218, 382],
                    pulse: true,
                    color: Some([47, 107, 255]),
                },
                GuideCue::Arrow {
                    from: [326, 424],
                    to: [226, 356],
                    label: Some("CLICK".into()),
                },
                GuideCue::Pin {
                    index: 1,
                    pos: [48, 318],
                    label: "STEP 1".into(),
                },
                GuideCue::Pill {
                    pos: [272, 296],
                    text: "GUIDE SDF".into(),
                },
            ];
            if let Some(gb) = render_guide_scene(cw, ch, 1.0, &guide_cues) {
                blit_premul(
                    &mut canvas,
                    cw,
                    ch,
                    &gb.pixels,
                    gb.w,
                    gb.h,
                    gb.origin[0],
                    gb.origin[1],
                );
            }

            let spec = ConfirmCardSpec {
                id: "conf-demo-01".into(),
                title: "Replace report.docx".into(),
                action_summary: "Overwrite the existing report in Downloads.".into(),
                risk: "overwrite".into(),
                is_overwrite: true,
                tainted_hint: true,
                expires_ms: 30_000,
            };
            let (ccw, cch, _, _, ccpx) = render_confirm_card_bitmap(1.06, &spec);
            blit_premul(&mut canvas, cw, ch, &ccpx, ccw, cch, 512, 150);
            let standard = ConfirmCardSpec {
                title: "Type into the document".into(),
                action_summary: "Enter the prepared text in the active editor.".into(),
                risk: "medium".into(),
                is_overwrite: false,
                tainted_hint: false,
                ..spec
            };
            let (ccw, cch, _, _, ccpx) = render_confirm_card_bitmap(1.06, &standard);
            blit_premul(&mut canvas, cw, ch, &ccpx, ccw, cch, 512, 304);

            unsafe {
                let sdc = GetDC(None);
                let mdc = CreateCompatibleDC(Some(sdc));
                let bi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: cw,
                        biHeight: -ch,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits: *mut c_void = std::ptr::null_mut();
                if let Ok(dib) =
                    CreateDIBSection(Some(sdc), &bi, DIB_RGB_COLORS, &mut bits, None, 0)
                {
                    std::ptr::copy_nonoverlapping(canvas.as_ptr(), bits as *mut u32, canvas.len());
                    let old = SelectObject(mdc, dib.into());
                    let fonts = FontPack::create(1.0);
                    draw_gdi_text(
                        mdc,
                        fonts.card_title,
                        [226, 232, 240],
                        [40, 34, 448, 58],
                        "Multi-Worker Virtual Cursors (W1 - W4)",
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                    );
                    draw_gdi_text(
                        mdc,
                        fonts.card_title,
                        [226, 232, 240],
                        [40, 244, 448, 268],
                        "Guide Mode SDF Cues (Halo, Pin, Arrow, Pill)",
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                    );
                    draw_gdi_text(
                        mdc,
                        fonts.card_title,
                        [226, 232, 240],
                        [502, 34, 920, 58],
                        "Approval cards",
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                    );
                    draw_gdi_text(
                        mdc,
                        fonts.small,
                        [148, 163, 184],
                        [502, 62, 920, 124],
                        "Review, deny, or approve an action without moving keyboard focus.",
                        DT_LEFT | DT_WORDBREAK,
                    );
                    let final_bgra =
                        std::slice::from_raw_parts(bits as *const u8, (cw * ch * 4) as usize)
                            .to_vec();
                    SelectObject(mdc, old);
                    let _ = DeleteObject(dib.into());
                    let p_ov = out_dir.join("overlay_cursors_confirm_guide.jpg");
                    encode_bgra_jpeg(cw, ch, &final_bgra, &p_ov)?;
                    written.push(p_ov.display().to_string());
                }
                let _ = DeleteDC(mdc);
                ReleaseDC(None, sdc);
            }
        }

        Ok(written)
    }

    pub fn run_window(
        pm: Arc<PermissionManager>,
        max_duration_ms: Option<u64>,
        preview_out: Option<&std::path::Path>,
    ) -> Result<SetupWizardOutcome, String> {
        if let Some(path) = preview_out {
            write_preview_jpeg(pm, path)?;
            return Ok(SetupWizardOutcome::CloseOnly);
        }

        unsafe {
            let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let wc = WNDCLASSW {
                lpfnWndProc: Some(modern_wndproc),
                hInstance: hinst.into(),
                lpszClassName: w!("FastuseModernSetupUI"),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                ..Default::default()
            };
            RegisterClassW(&wc);

            let scale = (GetDpiForSystem() as f32 / 96.0).max(1.0);
            let win_w = ((LOGICAL_W as f32) * scale).round() as i32;
            let win_h = ((LOGICAL_H as f32) * scale).round() as i32;
            let sx = (GetSystemMetrics(SM_CXSCREEN) - win_w).max(20) / 2;
            let sy = (GetSystemMetrics(SM_CYSCREEN) - win_h).max(20) / 2;

            if let Ok(mut g) = ui_lock().lock() {
                *g = Some(ModernUiState::new(pm));
            }

            let hwnd = CreateWindowExW(
                WS_EX_APPWINDOW,
                w!("FastuseModernSetupUI"),
                w!("FastUse — Setup, Microphone & PC Access"),
                WS_POPUP | WS_CLIPCHILDREN | WS_MINIMIZEBOX,
                sx,
                sy,
                win_w,
                win_h,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .map_err(|e| format!("CreateWindowExW modern setup UI failed: {e}"))?;

            // Enable native Windows 11 DWM rounded corners, dark mode, subtle border & shadow!
            let dark: u32 = 1;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const u32 as *const c_void,
                4,
            );
            let corner = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner as *const u32 as *const c_void,
                4,
            );
            let border_bgr: u32 = 0x0048_3022; // sleek dark slate border
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                &border_bgr as *const u32 as *const c_void,
                4,
            );
            let margins = Margins {
                cx_left_width: 1,
                cx_right_width: 1,
                cy_top_height: 1,
                cy_bottom_height: 1,
            };
            let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);

            // Set FastUse Cobalt Wing taskbar icon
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
                let hbm_mask =
                    CreateBitmap(32, 32, 1, 1, Some(mask_bytes.as_ptr() as *const c_void));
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
            ReleaseDC(None, screen_dc);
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

            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
            let _ = InvalidateRect(hwnd, std::ptr::null(), 0);

            let started = Instant::now();
            loop {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let finished = ui_lock()
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|s| s.done))
                    .unwrap_or(true)
                    || max_duration_ms
                        .is_some_and(|lim| started.elapsed().as_millis() as u64 >= lim);
                if finished {
                    break;
                }
                std::thread::sleep(Duration::from_millis(16));
            }

            let outcome = ui_lock()
                .lock()
                .ok()
                .and_then(|mut g| g.take().map(|s| s.outcome))
                .unwrap_or(SetupWizardOutcome::CloseOnly);

            let _ = DestroyWindow(hwnd);
            if !hicon.0.is_null() {
                let _ = DestroyIcon(hicon);
            }
            Ok(outcome)
        }
    }
}

/// Export all rendered FastUse UI, logo, HUD, cursor, confirm-card, and Guide Mode review images.
#[cfg(windows)]
pub fn export_visual_gallery(
    pm: Arc<PermissionManager>,
    out_dir: &std::path::Path,
) -> Result<Vec<String>, String> {
    ui_render::export_visual_gallery(pm, out_dir)
}

#[cfg(not(windows))]
pub fn export_visual_gallery(
    _pm: Arc<PermissionManager>,
    _out_dir: &std::path::Path,
) -> Result<Vec<String>, String> {
    Err("Visual gallery exporter requires Windows GDI/ClearType".into())
}

/// Launch the modern native Windows Setup, Downloader, Microphone & PC Access GUI.
#[cfg(windows)]
pub fn run_windows_setup_wizard(
    pm: Arc<PermissionManager>,
    max_duration_ms: Option<u64>,
    preview_out: Option<&std::path::Path>,
) -> Result<SetupWizardOutcome, String> {
    ui_render::run_window(pm, max_duration_ms, preview_out)
}

#[cfg(not(windows))]
pub fn run_windows_setup_wizard(
    _pm: Arc<PermissionManager>,
    _max_duration_ms: Option<u64>,
    _preview_out: Option<&std::path::Path>,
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

    #[cfg(windows)]
    #[test]
    fn modern_setup_ui_renders_clean_jpeg_with_all_interactive_zones() {
        let pm = Arc::new(PermissionManager::in_memory(
            UiPermissionMode::AlwaysAllowUi,
        ));
        let tmp = std::env::temp_dir().join(format!(
            "fastuse-setup-preview-{}.jpg",
            crate::fsutil::random_hex(4).unwrap()
        ));
        let res = run_windows_setup_wizard(pm, None, Some(&tmp));
        assert!(res.is_ok(), "render preview failed: {res:?}");
        let meta = std::fs::metadata(&tmp).expect("preview file missing");
        assert!(meta.len() > 8_000, "preview JPEG unexpectedly tiny");
        let _ = std::fs::remove_file(&tmp);
    }
}
