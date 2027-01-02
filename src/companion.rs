//! FastUse companion. The legacy dashboard renderer is kept for diagnostic exports.
#![allow(dead_code)]

use std::sync::atomic::{AtomicU32, Ordering};
#[cfg(not(windows))]
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use crate::control::TaskRegistry;
use crate::hardware::{self, HardwareProfile};
use crate::parallel::{global_dashboard, ParallelDashboard, WorkerStatusSnapshot};
use crate::permissions::{PermissionManager, UiPermissionMode};

static VOICE_LEVEL_MILLI: AtomicU32 = AtomicU32::new(0);

/// Update live voice activity visualization level (`0.0..=1.0`) shown in the Companion HUD.
pub fn set_voice_activity_level(level_0_to_1: f32) {
    let m = (level_0_to_1.clamp(0.0, 1.0) * 1000.0).round() as u32;
    VOICE_LEVEL_MILLI.store(m, Ordering::Relaxed);
}

pub fn voice_activity_level() -> f32 {
    VOICE_LEVEL_MILLI.load(Ordering::Relaxed) as f32 / 1000.0
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HudAction {
    PauseAll,
    ResumeAll,
    StopAll,
    ToggleHistory,
    CyclePermissionMode,
    SelectOnboardingMode(UiPermissionMode),
    RevokePermissions,
    ToggleWorkerPause(usize), // 1-based ordinal
    CancelWorker(usize),      // 1-based ordinal
}

#[derive(Clone, Debug)]
pub struct HudHitZone {
    pub rect: [i32; 4],
    pub action: HudAction,
}

#[derive(Clone, Debug)]
pub struct RenderedHud {
    pub width: i32,
    pub height: i32,
    /// Premultiplied `0xAARRGGBB` pixel buffer, row-major, top-left origin.
    pub pixels: Vec<u32>,
    pub hit_zones: Vec<HudHitZone>,
}

impl RenderedHud {
    pub fn hit_test(&self, x: i32, y: i32) -> Option<HudAction> {
        for z in &self.hit_zones {
            if x >= z.rect[0] && x <= z.rect[2] && y >= z.rect[1] && y <= z.rect[3] {
                return Some(z.action.clone());
            }
        }
        None
    }
}

#[cfg(windows)]
pub fn render_wing_icon(size: i32) -> Vec<u32> {
    const PIC: &[u8; 262144] = include_bytes!("../assets/windows/wing.bgra");
    let n = size.max(1) as usize;
    let mut px = vec![0; n * n];
    for (i, p) in px.iter_mut().enumerate() {
        let mut sum = [0_u32; 4];
        for y in 0..4 {
            for x in 0..4 {
                let col = ((i % n) * 8 + 2 * x + 1) * 32 / n;
                let row = ((i / n) * 8 + 2 * y + 1) * 32 / n;
                let j = 4 * (row * 256 + col);
                for k in 0..4 {
                    sum[k] += u32::from(PIC[j + k]);
                }
            }
        }
        *p = u32::from_le_bytes(sum.map(|v| ((v + 8) / 16) as u8));
    }
    px
}

#[cfg(not(windows))]
pub fn render_wing_icon(size: i32) -> Vec<u32> {
    let sz = size.max(16);
    let mut buf = vec![0u32; (sz * sz) as usize];
    let s = sz as f32 / 32.0;
    for y in 0..sz {
        for x in 0..sz {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            // Rounded dark-navy squircle tile
            let cx = (px - 16.0 * s).abs() - 10.5 * s;
            let cy = (py - 16.0 * s).abs() - 10.5 * s;
            let d_tile =
                (cx.max(0.0).powi(2) + cy.max(0.0).powi(2)).sqrt() + cx.max(cy).min(0.0) - 4.0 * s;
            if d_tile > 0.6 {
                continue;
            }
            let cov = (0.5 - d_tile).clamp(0.0, 1.0);
            let mut r = 16.0;
            let mut g = 22.0;
            let mut b = 36.0;

            // FastUse double-wing geometric chevron in #2F6BFF -> #6EA0FF
            let nx = px / (32.0 * s);
            let ny = py / (32.0 * s);
            let upper_wing = (0.24..=0.48).contains(&ny)
                && nx >= (0.22 + (0.48 - ny) * 0.55)
                && nx <= (0.82 - (ny - 0.24) * 0.35);
            let lower_wing = (0.52..=0.74).contains(&ny)
                && nx >= (0.28 + (0.74 - ny) * 0.45)
                && nx <= (0.72 - (ny - 0.52) * 0.30);
            if upper_wing || lower_wing {
                let grad = ((nx - 0.22) / 0.60).clamp(0.0, 1.0);
                r = 47.0 + grad * 55.0;
                g = 107.0 + grad * 58.0;
                b = 255.0;
            } else if d_tile > -1.3 * s {
                // Crisp cobalt border highlight
                r = 47.0;
                g = 107.0;
                b = 255.0;
            }
            let a = (248.0 * cov).round().clamp(0.0, 255.0);
            let k = a / 255.0;
            let pr = (r * k).round().clamp(0.0, a) as u32;
            let pg = (g * k).round().clamp(0.0, a) as u32;
            let pb = (b * k).round().clamp(0.0, a) as u32;
            buf[(y * sz + x) as usize] = ((a as u32) << 24) | (pr << 16) | (pg << 8) | pb;
        }
    }
    buf
}

#[derive(Clone, Debug)]
pub struct CompanionViewModel {
    pub active_workers: Vec<WorkerStatusSnapshot>,
    pub history_workers: Vec<WorkerStatusSnapshot>,
    pub show_history: bool,
    pub permission_mode: UiPermissionMode,
    pub voice_level: f32,
    pub rss_mib: u64,
    pub gpu_free_vram_mib: Option<u64>,
    pub throttled_reason: Option<String>,
}

impl CompanionViewModel {
    pub fn capture(pm: &PermissionManager, show_history: bool) -> Self {
        let dash = global_dashboard();
        let hw = HardwareProfile::detect();
        let procs = hardware::list_running_exe_names();
        let budget = hw.recommend_budget(&procs);
        let rss_mib = hardware::current_process_rss_bytes().unwrap_or(0) / (1024 * 1024);
        let gpu_free_vram_mib = hw.primary_gpu().and_then(|g| g.free_vram_mib);
        Self {
            active_workers: dash.snapshots(),
            history_workers: if show_history {
                dash.recent_history(5)
            } else {
                Vec::new()
            },
            show_history,
            permission_mode: pm.mode(),
            voice_level: voice_activity_level(),
            rss_mib,
            gpu_free_vram_mib,
            throttled_reason: budget.throttled_reason,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "active_count": self.active_workers.iter().filter(|w| !w.state.is_terminal()).count(),
            "active_workers": self.active_workers.iter().map(WorkerStatusSnapshot::to_json).collect::<Vec<_>>(),
            "history_workers": self.history_workers.iter().map(WorkerStatusSnapshot::to_json).collect::<Vec<_>>(),
            "show_history": self.show_history,
            "permission_mode": self.permission_mode.as_str(),
            "permission_label": self.permission_mode.label(),
            "voice_level": self.voice_level,
            "rss_mib": self.rss_mib,
            "gpu_free_vram_mib": self.gpu_free_vram_mib,
            "throttled_reason": self.throttled_reason,
        })
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '-' | '—' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        '(' | '[' => [0x06, 0x08, 0x08, 0x08, 0x08, 0x08, 0x06],
        ')' | ']' => [0x0C, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0C],
        '✓' => [0x00, 0x01, 0x02, 0x14, 0x08, 0x00, 0x00],
        '↓' => [0x04, 0x04, 0x04, 0x15, 0x0E, 0x04, 0x00],
        '◉' => [0x0E, 0x11, 0x15, 0x15, 0x11, 0x0E, 0x00],
        '⏸' => [0x0A, 0x0A, 0x0A, 0x0A, 0x0A, 0x0A, 0x00],
        '✕' => [0x11, 0x0A, 0x04, 0x0A, 0x11, 0x00, 0x00],
        ' ' => [0; 7],
        _ => [0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00],
    }
}

fn put_px(buf: &mut [u32], bw: i32, bh: i32, x: i32, y: i32, rgb: [u8; 3], alpha: f32) {
    if x < 0 || y < 0 || x >= bw || y >= bh || alpha <= 0.001 {
        return;
    }
    let a = alpha.clamp(0.0, 1.0);
    let idx = (y * bw + x) as usize;
    let cur = buf[idx];
    let k = 1.0 - a;
    let r = (rgb[0] as f32 * a + ((cur >> 16) & 255) as f32 * k).round();
    let g = (rgb[1] as f32 * a + ((cur >> 8) & 255) as f32 * k).round();
    let b = (rgb[2] as f32 * a + (cur & 255) as f32 * k).round();
    let na = (255.0 * a + ((cur >> 24) & 255) as f32 * k)
        .round()
        .clamp(0.0, 255.0) as u32;
    buf[idx] = (na << 24)
        | ((r.clamp(0.0, na as f32) as u32) << 16)
        | ((g.clamp(0.0, na as f32) as u32) << 8)
        | (b.clamp(0.0, na as f32) as u32);
}

fn fill_rect_rounded(
    buf: &mut [u32],
    bw: i32,
    bh: i32,
    rc: [i32; 4],
    rad: i32,
    fill: [u8; 3],
    alpha: f32,
) {
    let [x0, y0, x1, y1] = rc;
    let r = rad.max(0) as f32;
    let cx0 = (x0 + rad) as f32;
    let cx1 = (x1 - rad) as f32;
    let cy0 = (y0 + rad) as f32;
    let cy1 = (y1 - rad) as f32;
    for y in y0.max(0)..y1.min(bh) {
        for x in x0.max(0)..x1.min(bw) {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let qx = if px < cx0 {
                cx0 - px
            } else if px > cx1 {
                px - cx1
            } else {
                0.0
            };
            let qy = if py < cy0 {
                cy0 - py
            } else if py > cy1 {
                py - cy1
            } else {
                0.0
            };
            let d = (qx * qx + qy * qy).sqrt() - r;
            if d < 0.5 {
                let cov = (0.5 - d).clamp(0.0, 1.0);
                put_px(buf, bw, bh, x, y, fill, alpha * cov);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    buf: &mut [u32],
    bw: i32,
    bh: i32,
    x0: i32,
    y0: i32,
    text: &str,
    scale: i32,
    rgb: [u8; 3],
) {
    let sc = scale.max(1);
    let mut cx = x0;
    for ch in text.chars().take(48) {
        let rows = glyph_5x7(ch);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits & (1 << (4 - rx))) != 0 {
                    for dy in 0..sc {
                        for dx in 0..sc {
                            put_px(
                                buf,
                                bw,
                                bh,
                                cx + rx * sc + dx,
                                y0 + (ry as i32) * sc + dy,
                                rgb,
                                1.0,
                            );
                        }
                    }
                }
            }
        }
        cx += 6 * sc;
    }
}

/// Render the compact floating Companion HUD (or dedicated First-Run Onboarding Card when
/// `permission_mode == UiPermissionMode::Unconfigured`) into premultiplied `0xAARRGGBB` pixels.
pub fn render_companion_hud(vm: &CompanionViewModel, dpi_scale: f32) -> RenderedHud {
    let s = dpi_scale.max(1.0);
    let sc = if s >= 1.6 { 2 } else { 1 };
    let w = (368.0 * s).round() as i32;

    if vm.permission_mode == UiPermissionMode::Unconfigured {
        let h = (196.0 * s).round() as i32;
        let mut pixels = vec![0u32; (w * h) as usize];
        let mut hit_zones = Vec::new();
        fill_rect_rounded(
            &mut pixels,
            w,
            h,
            [2, 2, w - 2, h - 2],
            12,
            [47, 107, 255],
            0.92,
        );
        fill_rect_rounded(
            &mut pixels,
            w,
            h,
            [3, 4, w - 3, h - 3],
            11,
            [14, 18, 27],
            0.97,
        );
        let wing = render_wing_icon(24);
        for wy in 0..24 {
            for wx in 0..24 {
                let p = wing[(wy * 24 + wx) as usize];
                if (p >> 24) > 0 {
                    let idx = ((10 + wy) * w + (12 + wx)) as usize;
                    if idx < pixels.len() {
                        pixels[idx] = p;
                    }
                }
            }
        }
        draw_text(
            &mut pixels,
            w,
            h,
            44,
            14,
            "FASTUSE — FIRST-RUN SETUP",
            sc,
            [240, 245, 255],
        );
        draw_text(
            &mut pixels,
            w,
            h,
            44,
            27,
            "CHOOSE ROUTINE UI PERMISSION MODE",
            1,
            [142, 156, 184],
        );
        draw_text(
            &mut pixels,
            w,
            h,
            16,
            52,
            "COVERS: CLICKS, SCROLLS, TYPING, TABS",
            1,
            [205, 215, 232],
        );
        draw_text(
            &mut pixels,
            w,
            h,
            16,
            68,
            "ALWAYS GATED: SHELL, OVERWRITE, PAY,",
            1,
            [250, 188, 92],
        );
        draw_text(
            &mut pixels,
            w,
            h,
            16,
            82,
            "CREDENTIALS, PUBLISH, TAINTED PAGES.",
            1,
            [250, 188, 92],
        );
        draw_text(
            &mut pixels,
            w,
            h,
            16,
            104,
            "CHANGE OR REVOKE ANYTIME IN TRAY MENU.",
            1,
            [142, 156, 184],
        );

        let by0 = h - (62.0 * s).round() as i32;
        let by1 = h - (22.0 * s).round() as i32;
        let mid = w / 2;
        let ask_rc = [14, by0, mid - 6, by1];
        fill_rect_rounded(&mut pixels, w, h, ask_rc, 7, [38, 48, 68], 0.98);
        draw_text(
            &mut pixels,
            w,
            h,
            ask_rc[0] + 16,
            by0 + 15,
            "ASK EACH SESSION",
            1,
            [235, 242, 255],
        );
        hit_zones.push(HudHitZone {
            rect: ask_rc,
            action: HudAction::SelectOnboardingMode(UiPermissionMode::AskEachSession),
        });

        let alw_rc = [mid + 6, by0, w - 14, by1];
        fill_rect_rounded(&mut pixels, w, h, alw_rc, 7, [47, 107, 255], 0.98);
        draw_text(
            &mut pixels,
            w,
            h,
            alw_rc[0] + 18,
            by0 + 15,
            "ALWAYS ALLOW UI",
            1,
            [255, 255, 255],
        );
        hit_zones.push(HudHitZone {
            rect: alw_rc,
            action: HudAction::SelectOnboardingMode(UiPermissionMode::AlwaysAllowUi),
        });

        return RenderedHud {
            width: w,
            height: h,
            pixels,
            hit_zones,
        };
    }

    let worker_rows = vm.active_workers.len().clamp(1, 8);
    let hist_rows = if vm.show_history {
        vm.history_workers.len().min(5)
    } else {
        0
    };
    let row_h = (26.0 * s).round() as i32;
    let base_h = (118.0 * s).round() as i32;
    let hist_extra = if vm.show_history {
        (24.0 * s).round() as i32 + (hist_rows as i32) * row_h
    } else {
        0
    };
    let h = base_h + (worker_rows as i32) * row_h + hist_extra;
    let mut pixels = vec![0u32; (w * h) as usize];
    let mut hit_zones = Vec::new();

    // Outer glass-dark panel + cobalt top accent border
    fill_rect_rounded(
        &mut pixels,
        w,
        h,
        [2, 2, w - 2, h - 2],
        12,
        [47, 107, 255],
        0.85,
    );
    fill_rect_rounded(
        &mut pixels,
        w,
        h,
        [3, 4, w - 3, h - 3],
        11,
        [14, 18, 27],
        0.96,
    );

    // Wing icon badge (24x24)
    let wing = render_wing_icon(24);
    for wy in 0..24 {
        for wx in 0..24 {
            let p = wing[(wy * 24 + wx) as usize];
            if (p >> 24) > 0 {
                let idx = ((10 + wy) * w + (12 + wx)) as usize;
                if idx < pixels.len() {
                    pixels[idx] = p;
                }
            }
        }
    }

    let active_n = vm
        .active_workers
        .iter()
        .filter(|x| !x.state.is_terminal())
        .count();
    let header = format!("FASTUSE — {active_n} ACTIVE TASKS");
    draw_text(&mut pixels, w, h, 44, 14, &header, sc, [240, 245, 255]);

    // Resource + VAD indicator line
    let vram_part = match vm.gpu_free_vram_mib {
        Some(v) => format!("VRAM {}M", v),
        None => "CPU".into(),
    };
    let res_txt = format!("RAM {}M  {}", vm.rss_mib, vram_part);
    draw_text(&mut pixels, w, h, 44, 27, &res_txt, 1, [142, 156, 184]);

    // Voice activity bar (top-right)
    let vad_x0 = w - (74.0 * s).round() as i32;
    let vad_x1 = w - (14.0 * s).round() as i32;
    fill_rect_rounded(
        &mut pixels,
        w,
        h,
        [vad_x0, 14, vad_x1, 22],
        4,
        [34, 42, 58],
        0.95,
    );
    let fill_w = (((vad_x1 - vad_x0) as f32) * vm.voice_level.clamp(0.06, 1.0)).round() as i32;
    fill_rect_rounded(
        &mut pixels,
        w,
        h,
        [vad_x0, 14, (vad_x0 + fill_w).min(vad_x1), 22],
        4,
        [16, 185, 129],
        0.98,
    );

    // Worker rows
    let mut cy = (46.0 * s).round() as i32;
    if vm.active_workers.is_empty() {
        draw_text(
            &mut pixels,
            w,
            h,
            16,
            cy + 6,
            "IDLE — READY FOR VOICE OR PARALLEL TASKS",
            1,
            [130, 144, 172],
        );
        cy += row_h;
    } else {
        for wk in vm.active_workers.iter().take(8) {
            fill_rect_rounded(
                &mut pixels,
                w,
                h,
                [12, cy, w - 12, cy + row_h - 3],
                6,
                [23, 29, 42],
                0.95,
            );
            // Color-coded worker stripe
            fill_rect_rounded(
                &mut pixels,
                w,
                h,
                [12, cy, 17, cy + row_h - 3],
                3,
                wk.color,
                1.0,
            );
            let row_label: String = format!("{} {} {}", wk.symbol, wk.worker_id, wk.title)
                .chars()
                .take(31)
                .collect();
            draw_text(
                &mut pixels,
                w,
                h,
                24,
                cy + 7,
                &row_label,
                1,
                [230, 236, 248],
            );

            if !wk.state.is_terminal() {
                let p_rc = [w - 86, cy + 3, w - 48, cy + row_h - 6];
                fill_rect_rounded(&mut pixels, w, h, p_rc, 4, [42, 52, 74], 0.96);
                let p_txt = if wk.state.as_str() == "paused" {
                    "RUN"
                } else {
                    "PAUSE"
                };
                draw_text(
                    &mut pixels,
                    w,
                    h,
                    p_rc[0] + 5,
                    p_rc[1] + 5,
                    p_txt,
                    1,
                    [220, 230, 255],
                );
                hit_zones.push(HudHitZone {
                    rect: p_rc,
                    action: HudAction::ToggleWorkerPause(wk.ordinal),
                });

                let c_rc = [w - 44, cy + 3, w - 18, cy + row_h - 6];
                fill_rect_rounded(&mut pixels, w, h, c_rc, 4, [150, 42, 52], 0.96);
                draw_text(
                    &mut pixels,
                    w,
                    h,
                    c_rc[0] + 9,
                    c_rc[1] + 5,
                    "X",
                    1,
                    [255, 240, 240],
                );
                hit_zones.push(HudHitZone {
                    rect: c_rc,
                    action: HudAction::CancelWorker(wk.ordinal),
                });
            }
            cy += row_h;
        }
    }

    // Optional expandable execution history
    if vm.show_history {
        draw_text(
            &mut pixels,
            w,
            h,
            16,
            cy + 5,
            "RECENT HISTORY",
            1,
            [142, 156, 184],
        );
        cy += (20.0 * s).round() as i32;
        for hk in vm.history_workers.iter().take(5) {
            let line: String = format!(
                "{} {} {} ({})",
                hk.symbol, hk.worker_id, hk.title, hk.detail
            )
            .chars()
            .take(44)
            .collect();
            let col = if hk.state.as_str() == "failed" {
                [245, 130, 130]
            } else {
                [170, 182, 204]
            };
            draw_text(&mut pixels, w, h, 16, cy + 5, &line, 1, col);
            cy += row_h;
        }
    }

    // Footer control bar: [Pause All] [Stop All] [Perm] [Hist]
    let btn_y0 = h - (36.0 * s).round() as i32;
    let btn_y1 = h - (10.0 * s).round() as i32;

    let any_paused = vm
        .active_workers
        .iter()
        .any(|w| w.state.as_str() == "paused");
    let pause_rc = [12, btn_y0, 96, btn_y1];
    fill_rect_rounded(&mut pixels, w, h, pause_rc, 6, [38, 48, 68], 0.98);
    draw_text(
        &mut pixels,
        w,
        h,
        pause_rc[0] + 10,
        btn_y0 + 8,
        if any_paused {
            "RESUME ALL"
        } else {
            "PAUSE ALL"
        },
        1,
        [235, 240, 255],
    );
    hit_zones.push(HudHitZone {
        rect: pause_rc,
        action: if any_paused {
            HudAction::ResumeAll
        } else {
            HudAction::PauseAll
        },
    });

    let stop_rc = [102, btn_y0, 180, btn_y1];
    fill_rect_rounded(&mut pixels, w, h, stop_rc, 6, [214, 54, 62], 0.98);
    draw_text(
        &mut pixels,
        w,
        h,
        stop_rc[0] + 14,
        btn_y0 + 8,
        "STOP ALL",
        1,
        [255, 255, 255],
    );
    hit_zones.push(HudHitZone {
        rect: stop_rc,
        action: HudAction::StopAll,
    });

    let perm_rc = [186, btn_y0, 294, btn_y1];
    let perm_col = match vm.permission_mode {
        UiPermissionMode::AlwaysAllowUi => [24, 98, 72],
        UiPermissionMode::AskEachSession => [47, 107, 255],
        UiPermissionMode::Unconfigured => [120, 82, 24],
    };
    fill_rect_rounded(&mut pixels, w, h, perm_rc, 6, perm_col, 0.96);
    let perm_short = match vm.permission_mode {
        UiPermissionMode::AlwaysAllowUi => "PERM: ALWAYS UI",
        UiPermissionMode::AskEachSession => "PERM: SESSION",
        UiPermissionMode::Unconfigured => "PERM: SETUP",
    };
    draw_text(
        &mut pixels,
        w,
        h,
        perm_rc[0] + 8,
        btn_y0 + 8,
        perm_short,
        1,
        [255, 255, 255],
    );
    hit_zones.push(HudHitZone {
        rect: perm_rc,
        action: HudAction::CyclePermissionMode,
    });

    let hist_rc = [300, btn_y0, w - 12, btn_y1];
    fill_rect_rounded(&mut pixels, w, h, hist_rc, 6, [38, 48, 68], 0.98);
    draw_text(
        &mut pixels,
        w,
        h,
        hist_rc[0] + 10,
        btn_y0 + 8,
        "HIST",
        1,
        [220, 228, 245],
    );
    hit_zones.push(HudHitZone {
        rect: hist_rc,
        action: HudAction::ToggleHistory,
    });

    RenderedHud {
        width: w,
        height: h,
        pixels,
        hit_zones,
    }
}

/// Apply a `HudAction` directly against `ParallelDashboard`, `TaskRegistry`, and `PermissionManager`.
pub fn apply_hud_action(
    action: &HudAction,
    tasks: &TaskRegistry,
    pm: &PermissionManager,
    show_history: &mut bool,
) -> String {
    apply_hud_action_on_dashboard(action, global_dashboard(), tasks, pm, show_history)
}

pub fn apply_hud_action_on_dashboard(
    action: &HudAction,
    dash: &ParallelDashboard,
    tasks: &TaskRegistry,
    pm: &PermissionManager,
    show_history: &mut bool,
) -> String {
    match action {
        HudAction::PauseAll => {
            let n = dash.pause_all();
            format!("paused {n} active worker(s)")
        }
        HudAction::ResumeAll => {
            let n = dash.resume_all();
            format!("resumed {n} paused worker(s)")
        }
        HudAction::StopAll => {
            let t0 = Instant::now();
            tasks.stop_all("companion emergency stop");
            let (n, _) = dash.emergency_stop_all("companion emergency stop");
            format!(
                "emergency stop dispatched to {n} worker(s) in {:.2}ms",
                t0.elapsed().as_secs_f64() * 1000.0
            )
        }
        HudAction::ToggleHistory => {
            *show_history = !*show_history;
            format!("history_expanded={}", *show_history)
        }
        HudAction::CyclePermissionMode => {
            let next = match pm.mode() {
                UiPermissionMode::Unconfigured | UiPermissionMode::AskEachSession => {
                    UiPermissionMode::AlwaysAllowUi
                }
                UiPermissionMode::AlwaysAllowUi => UiPermissionMode::AskEachSession,
            };
            let _ = pm.set_mode(next);
            format!("permission mode -> {}", next.as_str())
        }
        HudAction::SelectOnboardingMode(mode) => {
            let _ = pm.set_mode(*mode);
            format!("onboarding saved -> {}", mode.as_str())
        }
        HudAction::RevokePermissions => {
            let _ = pm.revoke_all();
            "revoked UI permissions -> ask_each_session".into()
        }
        HudAction::ToggleWorkerPause(ord) => {
            let is_paused = dash
                .snapshots()
                .iter()
                .find(|w| w.ordinal == *ord)
                .is_some_and(|w| w.state.as_str() == "paused");
            if is_paused {
                dash.resume_ordinal(*ord);
                format!("resumed worker W{ord}")
            } else {
                dash.pause_ordinal(*ord);
                format!("paused worker W{ord}")
            }
        }
        HudAction::CancelWorker(ord) => {
            dash.cancel_ordinal(*ord, "cancelled from companion HUD");
            format!("cancelled worker W{ord}")
        }
    }
}

/// Run the live Win32 Companion HUD + System Tray + Global Emergency Stop Hotkey loop (`Ctrl+Alt+Shift+X`).
#[cfg(windows)]
pub use crate::platform::win::capsule::run_windows_companion;

#[cfg(not(windows))]
pub fn run_windows_companion(
    _tasks: Arc<TaskRegistry>,
    _pm: Arc<PermissionManager>,
    _max_duration_ms: Option<u64>,
) -> Result<i32, String> {
    Err("Win32 companion HUD is Windows-only; use macOS Menu Bar companion on macOS".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parallel::{WorkerRole, WorkerState};

    #[test]
    fn wing_icon_and_companion_hud_render_premultiplied_with_all_interactive_hit_zones() {
        let icon = render_wing_icon(32);
        assert_eq!(icon.len(), 32 * 32);
        assert!(icon.iter().any(|&p| (p >> 24) > 200));
        for &p in &icon {
            let a = (p >> 24) & 255;
            assert!(((p >> 16) & 255) <= a && ((p >> 8) & 255) <= a && (p & 255) <= a);
        }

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
                    detail: "verified".into(),
                    verified: true,
                    attempts: 1,
                    elapsed_ms: 42.0,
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
                    cursor: Some((300, 200)),
                    detail: "64%".into(),
                    verified: false,
                    attempts: 1,
                    elapsed_ms: 120.0,
                },
            ],
            history_workers: Vec::new(),
            show_history: false,
            permission_mode: UiPermissionMode::AlwaysAllowUi,
            voice_level: 0.72,
            rss_mib: 38,
            gpu_free_vram_mib: Some(6400),
            throttled_reason: None,
        };

        let hud = render_companion_hud(&vm, 1.0);
        assert!(hud.width >= 360 && hud.height >= 150);
        for &p in &hud.pixels {
            let a = (p >> 24) & 255;
            assert!(((p >> 16) & 255) <= a && ((p >> 8) & 255) <= a && (p & 255) <= a);
        }

        // Verify Pause All, Stop All, Permission Switcher, History, and W2 per-task Pause/Cancel hit zones!
        assert!(hud
            .hit_zones
            .iter()
            .any(|z| z.action == HudAction::PauseAll));
        assert!(hud.hit_zones.iter().any(|z| z.action == HudAction::StopAll));
        assert!(hud
            .hit_zones
            .iter()
            .any(|z| z.action == HudAction::CyclePermissionMode));
        assert!(hud
            .hit_zones
            .iter()
            .any(|z| z.action == HudAction::ToggleWorkerPause(2)));
        assert!(hud
            .hit_zones
            .iter()
            .any(|z| z.action == HudAction::CancelWorker(2)));

        // Hit-test Stop All center coordinate and verify emergency stop latency < 50 ms.
        let stop_zone = hud
            .hit_zones
            .iter()
            .find(|z| z.action == HudAction::StopAll)
            .unwrap();
        let cx = (stop_zone.rect[0] + stop_zone.rect[2]) / 2;
        let cy = (stop_zone.rect[1] + stop_zone.rect[3]) / 2;
        assert_eq!(hud.hit_test(cx, cy), Some(HudAction::StopAll));

        let pm = PermissionManager::in_memory(UiPermissionMode::AlwaysAllowUi);
        let tasks = TaskRegistry::default();
        let dash = ParallelDashboard::default();
        let mut hist = false;
        let t0 = Instant::now();
        let msg = apply_hud_action_on_dashboard(&HudAction::StopAll, &dash, &tasks, &pm, &mut hist);
        assert!(
            t0.elapsed().as_millis() < 50,
            "emergency stop must be < 50 ms"
        );
        assert!(msg.contains("emergency stop"));

        // Verify first-run GUI onboarding card when permission_mode == Unconfigured!
        let mut vm_unconf = vm.clone();
        vm_unconf.permission_mode = UiPermissionMode::Unconfigured;
        let onboard_hud = render_companion_hud(&vm_unconf, 1.0);
        let alw_zone = onboard_hud
            .hit_zones
            .iter()
            .find(|z| z.action == HudAction::SelectOnboardingMode(UiPermissionMode::AlwaysAllowUi))
            .expect("onboarding card must expose Always Allow UI button");
        let ask_zone = onboard_hud
            .hit_zones
            .iter()
            .find(|z| z.action == HudAction::SelectOnboardingMode(UiPermissionMode::AskEachSession))
            .expect("onboarding card must expose Ask Each Session button");
        assert_ne!(alw_zone.rect, ask_zone.rect);
        let pm_unconf = PermissionManager::in_memory(UiPermissionMode::Unconfigured);
        let ob_msg = apply_hud_action_on_dashboard(
            &HudAction::SelectOnboardingMode(UiPermissionMode::AlwaysAllowUi),
            &dash,
            &tasks,
            &pm_unconf,
            &mut hist,
        );
        assert!(ob_msg.contains("always_allow_ui"));
        assert_eq!(pm_unconf.mode(), UiPermissionMode::AlwaysAllowUi);
    }
}
