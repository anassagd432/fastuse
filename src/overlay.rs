//! What the user sees while the agent works: its own cursor, a colored glow around the screen edge
//! and a small "controlled by fastuse" banner at the top. Shared by every platform.
//!
//! This file owns the look (pure pixel math, no OS calls) and the motion (the glide, the click
//! ripple, fade in/out, the slow breathing of the glow). A platform only supplies a `Surface`:
//! a few primitives to show pixels in click-through, always-on-top windows.
//!
//! FASTUSE_CURSOR=0       disable the whole overlay
//! FASTUSE_GUIDE=0        disable Guide Mode cues (separate from FASTUSE_CURSOR)
//! FASTUSE_GLOW=0         no screen-edge glow and banner, cursor only
//! FASTUSE_COLOR=#RRGGBB  brand color (default blue #2F6BFF)
//! FASTUSE_BANNER=text    banner text ("0" hides the banner)
//! FASTUSE_RECORDABLE=1   let screen captures see the glow and banner (default: hidden from them,
//!                        so the model's screenshots show the real screen); use it to record demos
//! FASTUSE_CURSOR_SYNC=1  make each action wait (max ~0.8 s) until the cursor arrives, so every
//!                        stop is visible; default is async so the overlay never slows an action

use std::collections::VecDeque;
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Logical size of the cursor sprite canvas and the offset of the arrow tip inside it.
pub const CANVAS: f32 = 64.0;
pub const TIP: f32 = 20.0;
pub const RIPPLE_FRAMES: usize = 7;
/// Default auto-expiry TTL for Guide Mode cues when not renewed.
pub const DEFAULT_GUIDE_TTL: Duration = Duration::from_secs(15);
/// Hard cap on Guide Mode rendered bitmap memory (<= 24 MB Retina budget).
pub const MAX_GUIDE_BYTES: usize = 20 * 1024 * 1024;
const DEFAULT_CARD_TTL: Duration = Duration::from_secs(30);
const K: f32 = 1.12; // arrow scale (logical): about the size of the macOS pointer
const CURSOR_IDLE: Duration = Duration::from_secs(8);
const DEFAULT_COLOR: (f32, f32, f32) = (47.0, 107.0, 255.0);

pub fn parse_hex(s: &str) -> Option<(f32, f32, f32)> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    let n = u32::from_str_radix(s, 16).ok()?;
    Some((
        ((n >> 16) & 255) as f32,
        ((n >> 8) & 255) as f32,
        (n & 255) as f32,
    ))
}

pub fn color() -> (f32, f32, f32) {
    static C: OnceLock<(f32, f32, f32)> = OnceLock::new();
    *C.get_or_init(|| {
        std::env::var("FASTUSE_COLOR")
            .ok()
            .and_then(|v| parse_hex(&v))
            .unwrap_or(DEFAULT_COLOR)
    })
}

fn env_off(name: &str) -> bool {
    std::env::var(name).map(|v| v == "0").unwrap_or(false)
}

/// True unless `FASTUSE_GUIDE=0` is set (independent of `FASTUSE_CURSOR=0`).
pub fn guide_enabled() -> bool {
    !env_off("FASTUSE_GUIDE")
}

pub fn banner_text() -> Option<String> {
    match std::env::var("FASTUSE_BANNER") {
        Ok(v) if v == "0" => None,
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => Some("This computer is being controlled by fastuse".into()),
    }
}

/// Banner size in pixels for `text` at scale `s` (platforms with real text metrics may measure instead).
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub fn banner_size(text: &str, s: f32) -> (i32, i32) {
    let w = (text.chars().count() as f32 * 7.4 + 52.0) * s;
    (w.ceil() as i32, (34.0 * s).ceil() as i32)
}

// ---------------------------------------------------------------------------------------------
// Guide Mode & Safeguard Confirmation Card types
// ---------------------------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuideCue {
    Halo {
        rect: [i32; 4],
        pulse: bool,
        color: Option<[u8; 3]>,
    },
    Arrow {
        from: [i32; 2],
        to: [i32; 2],
        label: Option<String>,
    },
    Pin {
        index: u32,
        pos: [i32; 2],
        label: String,
    },
    Path {
        points: Vec<[i32; 2]>,
    },
    Pill {
        pos: [i32; 2],
        text: String,
    },
}

/// Specification for a color-coded independent worker virtual cursor on the desktop overlay.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerCursorSpec {
    pub worker_id: String,
    pub label: String,
    pub color: [u8; 3],
    pub x: i32,
    pub y: i32,
    pub active: bool,
}

/// Specification for a non-focus-stealing pre-action confirmation card.
/// `expires_ms`: Unix epoch milliseconds (>= 1e12) or relative TTL milliseconds (< 1e12); 0 defaults to 30 s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmCardSpec {
    pub id: String,
    pub title: String,
    pub action_summary: String,
    pub risk: String,
    pub is_overwrite: bool,
    pub tainted_hint: bool,
    pub expires_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmCardDecision {
    Approve,
    Deny,
    Expired,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmCardReply {
    pub id: String,
    pub decision: ConfirmCardDecision,
}

/// Rendered Guide Mode bitmap tightly cropped to the union bounding box of active cues.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct GuideBitmap {
    /// Logical top-left offset in screen coordinates (points on macOS, pixels on Windows).
    pub origin: [i32; 2],
    /// Display size in logical units (may differ from `w / scale` if downscaled to stay <= 24 MB).
    pub logical_w: f32,
    pub logical_h: f32,
    /// Pixel dimensions of `pixels`.
    pub w: i32,
    pub h: i32,
    /// Premultiplied `0xAARRGGBB` pixel buffer, row-major, top-left origin.
    pub pixels: Vec<u32>,
}

// ---------------------------------------------------------------------------------------------
// Pixels. All buffers are premultiplied 0xAARRGGBB, row-major, top-left origin.
// ---------------------------------------------------------------------------------------------

/// Premultiplied "over": paint `c` with coverage `a` on top of `dst` (r, g, b, a all 0..255 premultiplied).
fn over(dst: &mut [f32; 4], c: (f32, f32, f32), a: f32) {
    let a = a.clamp(0.0, 1.0);
    let k = 1.0 - a;
    dst[0] = c.0 * a + dst[0] * k;
    dst[1] = c.1 * a + dst[1] * k;
    dst[2] = c.2 * a + dst[2] * k;
    dst[3] = 255.0 * a + dst[3] * k;
}

fn pack(p: &[f32; 4]) -> u32 {
    let a = p[3].round().clamp(0.0, 255.0) as u32;
    let r = p[0].round().clamp(0.0, a as f32) as u32;
    let g = p[1].round().clamp(0.0, a as f32) as u32;
    let b = p[2].round().clamp(0.0, a as f32) as u32;
    (a << 24) | (r << 16) | (g << 8) | b
}

fn blend_px(buf: &mut [u32], bw: i32, bh: i32, x: i32, y: i32, c: (f32, f32, f32), a: f32) {
    if a <= 0.001 || x < 0 || y < 0 || x >= bw || y >= bh {
        return;
    }
    let idx = (y * bw + x) as usize;
    let cur = buf[idx];
    let mut p = [
        ((cur >> 16) & 255) as f32,
        ((cur >> 8) & 255) as f32,
        (cur & 255) as f32,
        (cur >> 24) as f32,
    ];
    over(&mut p, c, a);
    buf[idx] = pack(&p);
}

fn mix(a: (f32, f32, f32), b: (f32, f32, f32), t: f32) -> (f32, f32, f32) {
    (
        a.0 + (b.0 - a.0) * t,
        a.1 + (b.1 - a.1) * t,
        a.2 + (b.2 - a.2) * t,
    )
}

/// 0xAARRGGBB pixels -> R,G,B,A bytes (what CoreGraphics / AppKit bitmaps expect).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn to_rgba_bytes(px: &[u32]) -> Vec<u8> {
    let mut v = Vec::with_capacity(px.len() * 4);
    for p in px {
        v.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, *p as u8, (p >> 24) as u8]);
    }
    v
}

const ARROW: [(f32, f32); 7] = [
    (0.0, 0.0),
    (0.0, 17.0),
    (4.0, 13.0),
    (7.0, 20.0),
    (10.0, 19.0),
    (7.0, 12.0),
    (12.0, 12.0),
];

fn pts(s: f32) -> [(f32, f32); 7] {
    let mut o = [(0.0, 0.0); 7];
    for (i, p) in ARROW.iter().enumerate() {
        o[i] = (TIP * s + p.0 * K * s, TIP * s + p.1 * K * s);
    }
    o
}

fn inside(poly: &[(f32, f32); 7], px: f32, py: f32) -> bool {
    let mut c = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        if (yi > py) != (yj > py) && px < (xj - xi) * (py - yi) / (yj - yi) + xi {
            c = !c;
        }
        j = i;
    }
    c
}

fn seg_dist(ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32) -> f32 {
    let (dx, dy) = (bx - ax, by - ay);
    let len_sq = dx * dx + dy * dy;
    if len_sq <= 1e-6 {
        return ((px - ax).powi(2) + (py - ay).powi(2)).sqrt();
    }
    let t = (((px - ax) * dx + (py - ay) * dy) / len_sq).clamp(0.0, 1.0);
    let (qx, qy) = (ax + t * dx, ay + t * dy);
    ((px - qx).powi(2) + (py - qy).powi(2)).sqrt()
}

fn edge_dist(poly: &[(f32, f32); 7], px: f32, py: f32) -> f32 {
    let mut best = f32::MAX;
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        best = best.min(seg_dist(a.0, a.1, b.0, b.1, px, py));
    }
    best
}

/// The cursor sprite, `size`x`size` pixels at scale `s` (pixels per logical unit): a macOS-style
/// arrow with a graded brand fill, white outline, a soft brand-colored halo and a drop shadow.
/// `ring` = (radius in logical units, alpha) adds a click ripple around the tip.
pub fn render_cursor(size: i32, s: f32, ring: Option<(f32, f32)>) -> Vec<u32> {
    render_cursor_colored(size, s, color(), ring)
}

/// Color-parameterized cursor sprite renderer used by both the primary cursor and color-coded parallel workers.
pub fn render_cursor_colored(
    size: i32,
    s: f32,
    col: (f32, f32, f32),
    ring: Option<(f32, f32)>,
) -> Vec<u32> {
    let top = mix(col, (255.0, 255.0, 255.0), 0.15);
    let bottom = (col.0 * 0.93, col.1 * 0.93, col.2 * 0.93);
    let poly = pts(s);
    let rf = 0.8 * s; // grows the fill a little, which rounds the corners
    let ow = 1.15 * s; // white outline width
    let halo = 6.5 * s; // brand-colored glow around the arrow
    let tip = TIP * s;
    let height = 20.0 * K * s;
    let (shx, shy, sblur) = (0.8 * s, 1.7 * s, 3.2 * s);
    let sdf = |px: f32, py: f32| {
        let d = edge_dist(&poly, px, py);
        if inside(&poly, px, py) {
            -d
        } else {
            d
        }
    };
    let mut out = vec![0u32; (size * size) as usize];
    for y in 0..size {
        for x in 0..size {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let mut p = [0f32; 4];
            let d = sdf(px, py) - rf;
            // soft drop shadow
            let sd = sdf(px - shx, py - shy) - rf;
            let t = (sd / sblur).clamp(0.0, 1.0);
            over(&mut p, (0.0, 0.0, 0.0), 0.28 * (1.0 - t) * (1.0 - t));
            // brand halo
            if d > 0.0 {
                let t = (d / halo).clamp(0.0, 1.0);
                over(&mut p, col, 0.60 * (1.0 - t) * (1.0 - t));
            }
            // click ripple
            if let Some((r, a)) = ring {
                let rr = ((px - tip).powi(2) + (py - tip).powi(2)).sqrt();
                let e = (1.0 - ((rr - r * s).abs() / (1.6 * s)).min(1.0)).max(0.0);
                if e > 0.0 {
                    over(&mut p, col, a * e);
                }
            }
            // white outline, then the graded fill, both analytically anti-aliased
            over(
                &mut p,
                (255.0, 255.0, 255.0),
                (0.5 - (d - ow)).clamp(0.0, 1.0),
            );
            let g = ((py - tip) / height).clamp(0.0, 1.0);
            over(&mut p, mix(top, bottom, g), (0.5 - d).clamp(0.0, 1.0));
            out[(y * size + x) as usize] = pack(&p);
        }
    }
    out
}

/// The screen-edge glow for a `w`x`h` pixel screen: a crisp light stroke on the very edge and a
/// soft brand-colored falloff towards the middle (rounded corners). The middle stays transparent.
pub fn render_glow(w: i32, h: i32, s: f32) -> Vec<u32> {
    let col = color();
    let stroke_col = mix(col, (255.0, 255.0, 255.0), 0.35);
    let band = (48.0 * s).ceil() as i32; // how far the glow reaches into the screen
    let sw = 2.4 * s; // stroke width
    let radius = 14.0 * s;
    let (wf, hf) = (w as f32, h as f32);
    // alpha profile by depth from the edge, one entry per 1/4 pixel
    let lut: Vec<[f32; 4]> = (0..=(band * 4))
        .map(|i| {
            let d = i as f32 / 4.0;
            let mut p = [0f32; 4];
            let t = (d / band as f32).clamp(0.0, 1.0);
            over(&mut p, col, 0.62 * (1.0 - t).powf(2.4));
            over(&mut p, stroke_col, (sw - d + 0.5).clamp(0.0, 1.0) * 0.95);
            p
        })
        .collect();
    let depth = |x: i32, y: i32| -> f32 {
        let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
        let (dx, dy) = (px.min(wf - px), py.min(hf - py));
        if dx < radius && dy < radius {
            (radius - ((radius - dx).powi(2) + (radius - dy).powi(2)).sqrt()).max(0.0)
        } else {
            dx.min(dy)
        }
    };
    let mut out = vec![0u32; (w * h) as usize];
    let mut put = |x: i32, y: i32| {
        let d = depth(x, y);
        if d < band as f32 {
            let p = lut[((d * 4.0) as usize).min(lut.len() - 1)];
            out[(y * w + x) as usize] = pack(&p);
        }
    };
    for y in 0..h {
        if y < band || y >= h - band {
            for x in 0..w {
                put(x, y);
            }
        } else {
            for x in 0..band.min(w) {
                put(x, y);
            }
            for x in (w - band).max(band)..w {
                put(x, y);
            }
        }
    }
    out
}

/// The banner pill: brand-colored, fully rounded, with a faint light border. Text is composited
/// on top by the platform (`composite_text`).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn render_pill(w: i32, h: i32, s: f32) -> Vec<u32> {
    let col = color();
    let fill = (col.0 * 0.62, col.1 * 0.62, col.2 * 0.62);
    let border = mix(col, (255.0, 255.0, 255.0), 0.45);
    let r = h as f32 / 2.0;
    let mut out = vec![0u32; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            // distance to the capsule's core segment, minus its radius: negative inside
            let cx = px.clamp(r, w as f32 - r);
            let d = ((px - cx).powi(2) + (py - r).powi(2)).sqrt() - r;
            let mut p = [0f32; 4];
            over(&mut p, border, (0.5 - d).clamp(0.0, 1.0) * 0.9);
            over(&mut p, fill, (0.5 - (d + 1.2 * s)).clamp(0.0, 1.0) * 0.94);
            out[(y * w + x) as usize] = pack(&p);
        }
    }
    out
}

/// Paint white text on the pill from a coverage mask (0..255 per pixel, same size as the pill).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn composite_text(pill: &mut [u32], coverage: &[u8]) {
    for (px, cov) in pill.iter_mut().zip(coverage) {
        if *cov == 0 {
            continue;
        }
        let mut p = [
            ((*px >> 16) & 255) as f32,
            ((*px >> 8) & 255) as f32,
            (*px & 255) as f32,
            (*px >> 24) as f32,
        ];
        over(&mut p, (255.0, 255.0, 255.0), *cov as f32 / 255.0);
        *px = pack(&p);
    }
}

/// Scoped target annotation box: crisp brand border and faint interior tint around a target rect.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub fn render_target_box(w: i32, h: i32, s: f32) -> Vec<u32> {
    let col = color();
    let border = mix(col, (255.0, 255.0, 255.0), 0.25);
    let sw = (2.5 * s).max(2.0);
    let r = (6.0 * s).min(w as f32 / 2.0).min(h as f32 / 2.0);
    let (wf, hf) = (w as f32, h as f32);
    let mut out = vec![0u32; (w.max(1) * h.max(1)) as usize];
    for y in 0..h.max(1) {
        for x in 0..w.max(1) {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let cx = px.clamp(r, (wf - r).max(r));
            let cy = py.clamp(r, (hf - r).max(r));
            let d = if (px < r || px > wf - r) && (py < r || py > hf - r) {
                ((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - r
            } else {
                let dx = px.min(wf - px);
                let dy = py.min(hf - py);
                -dx.min(dy)
            };
            let mut p = [0f32; 4];
            if d <= 0.5 {
                over(&mut p, col, 0.12);
                let edge_cov = (0.5 - (d + sw).abs()).clamp(0.0, 1.0);
                let stroke_cov = if -d <= sw {
                    (0.5 - d).clamp(0.0, 1.0)
                } else {
                    edge_cov
                };
                over(&mut p, border, stroke_cov * 0.95);
            }
            out[(y * w + x) as usize] = pack(&p);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Guide Mode built-in 5x7 bitmap font & SDF cue renderers (pure Rust, premultiplied 0xAARRGGBB)
// ---------------------------------------------------------------------------------------------

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '"' => [0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00],
        '#' => [0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00],
        '$' => [0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04],
        '%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        '&' => [0x0C, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0D],
        '\'' => [0x04, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '*' => [0x00, 0x04, 0x15, 0x0E, 0x15, 0x04, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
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
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        ';' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x04, 0x08],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        '>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        '?' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
        '@' => [0x0E, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0E],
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
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        '\\' => [0x10, 0x10, 0x08, 0x04, 0x02, 0x01, 0x01],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        '^' => [0x04, 0x0A, 0x11, 0x00, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        _ => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
    }
}

fn text_logical_size(text: &str, px_step: f32) -> (f32, f32) {
    let n = text.chars().count().min(64);
    if n == 0 {
        return (0.0, 0.0);
    }
    ((n as f32 * 6.0 - 1.0) * px_step, 7.0 * px_step)
}

#[allow(clippy::too_many_arguments)]
fn draw_text_5x7(
    buf: &mut [u32],
    bw: i32,
    bh: i32,
    x0: f32,
    y0: f32,
    text: &str,
    cell: f32,
    rgb: (f32, f32, f32),
    alpha: f32,
) {
    let cell_px = cell.max(1.0).round() as i32;
    let mut cx = x0.round() as i32;
    let cy = y0.round() as i32;
    for ch in text.chars().take(64) {
        let rows = glyph_5x7(ch);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits & (1 << (4 - rx))) != 0 {
                    for dy in 0..cell_px {
                        for dx in 0..cell_px {
                            blend_px(
                                buf,
                                bw,
                                bh,
                                cx + rx * cell_px + dx,
                                cy + ry as i32 * cell_px + dy,
                                rgb,
                                alpha,
                            );
                        }
                    }
                }
            }
        }
        cx += 6 * cell_px;
    }
}

/// Logical size `(w, h)` of a pill label before rendering.
fn pill_logical_dims(text: &str) -> (f32, f32) {
    let (tw, th) = text_logical_size(text, 1.5);
    ((tw + 16.0).max(28.0), (th + 10.0).max(20.0))
}

/// Draw a glowing rounded-rectangle target ring / halo into `buf` (premultiplied `0xAARRGGBB`).
#[allow(clippy::too_many_arguments)]
pub fn render_ring(
    buf: &mut [u32],
    bw: i32,
    bh: i32,
    ox: f32,
    oy: f32,
    s: f32,
    rect: [i32; 4],
    pulse: bool,
    rgb: Option<[u8; 3]>,
) {
    let base = rgb
        .map(|c| (c[0] as f32, c[1] as f32, c[2] as f32))
        .unwrap_or_else(color);
    let stroke = mix(base, (255.0, 255.0, 255.0), 0.30);
    let [l, t, r, b] = rect;
    let (rl, rt, rr, rb) = (
        l.min(r) as f32,
        t.min(b) as f32,
        l.max(r) as f32,
        t.max(b) as f32,
    );
    let pad = if pulse { 10.0 } else { 7.0 };
    let sw = if pulse { 3.2 } else { 2.4 } * s;
    let glow_w = (if pulse { 8.0 } else { 5.0 }) * s;
    let rad = (8.0 * s)
        .min(((rr - rl).max(4.0) * s) / 2.0)
        .min(((rb - rt).max(4.0) * s) / 2.0);
    let (lx0, ly0) = ((rl - ox) * s, (rt - oy) * s);
    let (lx1, ly1) = ((rr - ox) * s, (rb - oy) * s);
    let (cx0, cy0) = ((lx0 + lx1) * 0.5, (ly0 + ly1) * 0.5);
    let (hw, hh) = ((lx1 - lx0).max(2.0) * 0.5, (ly1 - ly0).max(2.0) * 0.5);

    let px0 = ((rl - pad - ox) * s).floor().max(0.0) as i32;
    let py0 = ((rt - pad - oy) * s).floor().max(0.0) as i32;
    let px1 = ((rr + pad - ox) * s).ceil().min(bw as f32) as i32;
    let py1 = ((rb + pad - oy) * s).ceil().min(bh as f32) as i32;
    for y in py0..py1 {
        for x in px0..px1 {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let qx = (px - cx0).abs() - (hw - rad).max(0.0);
            let qy = (py - cy0).abs() - (hh - rad).max(0.0);
            let d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - rad;
            if d < 0.0 && d > -sw * 2.0 {
                blend_px(buf, bw, bh, x, y, base, 0.14);
            } else if d >= 0.0 && d < glow_w {
                let k = 1.0 - (d / glow_w);
                blend_px(
                    buf,
                    bw,
                    bh,
                    x,
                    y,
                    base,
                    (if pulse { 0.52 } else { 0.36 }) * k * k,
                );
            }
            let ring_cov = (0.5 - (d.abs() - sw * 0.5)).clamp(0.0, 1.0);
            if ring_cov > 0.0 {
                blend_px(buf, bw, bh, x, y, stroke, ring_cov * 0.96);
            }
        }
    }
}

/// Draw a rounded pill label centered at logical `pos` into `buf` (premultiplied `0xAARRGGBB`).
#[allow(clippy::too_many_arguments)]
pub fn render_pill_label(
    buf: &mut [u32],
    bw: i32,
    bh: i32,
    ox: f32,
    oy: f32,
    s: f32,
    pos: [i32; 2],
    text: &str,
) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let col = color();
    let fill = (col.0 * 0.32, col.1 * 0.32, col.2 * 0.32);
    let border = mix(col, (255.0, 255.0, 255.0), 0.45);
    let (lw, lh) = pill_logical_dims(trimmed);
    let wpx = (lw * s).ceil();
    let hpx = (lh * s).ceil();
    let x_left = (pos[0] as f32 - lw * 0.5 - ox) * s;
    let y_top = (pos[1] as f32 - lh * 0.5 - oy) * s;
    let r = hpx * 0.5;
    let px0 = (x_left - 2.0 * s).floor().max(0.0) as i32;
    let py0 = (y_top - 2.0 * s).floor().max(0.0) as i32;
    let px1 = (x_left + wpx + 2.0 * s).ceil().min(bw as f32) as i32;
    let py1 = (y_top + hpx + 2.0 * s).ceil().min(bh as f32) as i32;
    for y in py0..py1 {
        for x in px0..px1 {
            let (px, py) = (x as f32 + 0.5 - x_left, y as f32 + 0.5 - y_top);
            let cx = px.clamp(r, (wpx - r).max(r));
            let d = ((px - cx).powi(2) + (py - r).powi(2)).sqrt() - r;
            let sh = ((px - 1.0 * s - cx).powi(2) + (py - 1.5 * s - r).powi(2)).sqrt() - r;
            if sh < 2.0 * s && d > 0.0 {
                let k = (1.0 - (sh.max(0.0) / (2.0 * s))).clamp(0.0, 1.0);
                blend_px(buf, bw, bh, x, y, (0.0, 0.0, 0.0), 0.26 * k * k);
            }
            let edge = (0.5 - d).clamp(0.0, 1.0);
            if edge > 0.0 {
                blend_px(buf, bw, bh, x, y, border, edge * 0.92);
            }
            let inner = (0.5 - (d + 1.2 * s)).clamp(0.0, 1.0);
            if inner > 0.0 {
                blend_px(buf, bw, bh, x, y, fill, inner * 0.95);
            }
        }
    }
    let (tw, th) = text_logical_size(trimmed, 1.5 * s);
    let tx = x_left + (wpx - tw) * 0.5;
    let ty = y_top + (hpx - th) * 0.5;
    draw_text_5x7(
        buf,
        bw,
        bh,
        tx,
        ty,
        trimmed,
        1.5 * s,
        (255.0, 255.0, 255.0),
        1.0,
    );
}

/// Draw an anti-aliased arrow from `from` to `to` (with optional centered pill label).
#[allow(clippy::too_many_arguments)]
pub fn render_arrow(
    buf: &mut [u32],
    bw: i32,
    bh: i32,
    ox: f32,
    oy: f32,
    s: f32,
    from: [i32; 2],
    to: [i32; 2],
    label: Option<&str>,
) {
    let col = color();
    let bright = mix(col, (255.0, 255.0, 255.0), 0.28);
    let (fx, fy) = ((from[0] as f32 - ox) * s, (from[1] as f32 - oy) * s);
    let (tx, ty) = ((to[0] as f32 - ox) * s, (to[1] as f32 - oy) * s);
    let (dx, dy) = (tx - fx, ty - fy);
    let len = (dx * dx + dy * dy).sqrt().max(1.0);
    let (ux, uy) = (dx / len, dy / len);
    let (nx, ny) = (-uy, ux);
    let head_len = (14.0 * s).min(len * 0.45);
    let head_w = 7.0 * s;
    let shaft_end_x = tx - ux * head_len * 0.72;
    let shaft_end_y = ty - uy * head_len * 0.72;
    let base_x = tx - ux * head_len;
    let base_y = ty - uy * head_len;
    let (h1x, h1y) = (base_x + nx * head_w, base_y + ny * head_w);
    let (h2x, h2y) = (base_x - nx * head_w, base_y - ny * head_w);
    let r_shaft = 1.9 * s;
    let outline = 1.2 * s;

    let min_x = (fx.min(tx).min(h1x).min(h2x) - 6.0 * s).floor().max(0.0) as i32;
    let max_x = (fx.max(tx).max(h1x).max(h2x) + 6.0 * s)
        .ceil()
        .min(bw as f32) as i32;
    let min_y = (fy.min(ty).min(h1y).min(h2y) - 6.0 * s).floor().max(0.0) as i32;
    let max_y = (fy.max(ty).max(h1y).max(h2y) + 6.0 * s)
        .ceil()
        .min(bh as f32) as i32;

    let point_in_tri = |px: f32, py: f32| -> bool {
        let s1 = (px - h1x) * (ty - h1y) - (tx - h1x) * (py - h1y);
        let s2 = (px - h2x) * (h1y - h2y) - (h1x - h2x) * (py - h2y);
        let s3 = (px - tx) * (h2y - ty) - (h2x - tx) * (py - ty);
        let has_neg = s1 < 0.0 || s2 < 0.0 || s3 < 0.0;
        let has_pos = s1 > 0.0 || s2 > 0.0 || s3 > 0.0;
        !(has_neg && has_pos)
    };

    for y in min_y..max_y {
        for x in min_x..max_x {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let ds = seg_dist(fx, fy, shaft_end_x, shaft_end_y, px, py) - r_shaft;
            let dt_edge = seg_dist(tx, ty, h1x, h1y, px, py)
                .min(seg_dist(h1x, h1y, h2x, h2y, px, py))
                .min(seg_dist(h2x, h2y, tx, ty, px, py));
            let dt = if point_in_tri(px, py) {
                -dt_edge
            } else {
                dt_edge
            };
            let d = ds.min(dt);
            let out_cov = (0.5 - (d - outline)).clamp(0.0, 1.0);
            if out_cov > 0.0 {
                blend_px(buf, bw, bh, x, y, (255.0, 255.0, 255.0), out_cov * 0.92);
            }
            let fill_cov = (0.5 - d).clamp(0.0, 1.0);
            if fill_cov > 0.0 {
                blend_px(buf, bw, bh, x, y, bright, fill_cov * 0.98);
            }
        }
    }
    if let Some(txt) = label.filter(|l| !l.trim().is_empty()) {
        let mid = [(from[0] + to[0]) / 2, (from[1] + to[1]) / 2 - 14];
        render_pill_label(buf, bw, bh, ox, oy, s, mid, txt);
    }
}

/// Draw a numbered callout pin at `pos` with optional side label pill.
#[allow(clippy::too_many_arguments)]
pub fn render_pin(
    buf: &mut [u32],
    bw: i32,
    bh: i32,
    ox: f32,
    oy: f32,
    s: f32,
    index: u32,
    pos: [i32; 2],
    label: &str,
) {
    let col = color();
    let rad = 12.0 * s;
    let cx = (pos[0] as f32 - ox) * s;
    let cy = (pos[1] as f32 - oy) * s;
    let min_x = (cx - rad - 5.0 * s).floor().max(0.0) as i32;
    let max_x = (cx + rad + 5.0 * s).ceil().min(bw as f32) as i32;
    let min_y = (cy - rad - 5.0 * s).floor().max(0.0) as i32;
    let max_y = (cy + rad + 5.0 * s).ceil().min(bh as f32) as i32;
    for y in min_y..max_y {
        for x in min_x..max_x {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - rad;
            let sh = ((px - cx - 0.8 * s).powi(2) + (py - cy - 1.6 * s).powi(2)).sqrt() - rad;
            if sh < 3.0 * s && d > 0.0 {
                let k = (1.0 - sh.max(0.0) / (3.0 * s)).clamp(0.0, 1.0);
                blend_px(buf, bw, bh, x, y, (0.0, 0.0, 0.0), 0.30 * k * k);
            }
            let ring = (0.5 - (d - 1.6 * s)).clamp(0.0, 1.0);
            if ring > 0.0 {
                blend_px(buf, bw, bh, x, y, (255.0, 255.0, 255.0), ring * 0.96);
            }
            let fill = (0.5 - d).clamp(0.0, 1.0);
            if fill > 0.0 {
                blend_px(buf, bw, bh, x, y, col, fill * 0.98);
            }
        }
    }
    let idx_txt = index.to_string();
    let (tw, th) = text_logical_size(&idx_txt, 1.5 * s);
    draw_text_5x7(
        buf,
        bw,
        bh,
        cx - tw * 0.5,
        cy - th * 0.5,
        &idx_txt,
        1.5 * s,
        (255.0, 255.0, 255.0),
        1.0,
    );
    if !label.trim().is_empty() {
        let (lw, _) = pill_logical_dims(label);
        let lp = [pos[0] + 18 + (lw * 0.5).ceil() as i32, pos[1]];
        render_pill_label(buf, bw, bh, ox, oy, s, lp, label);
    }
}

/// Draw a smooth stroked polyline path through `points`.
pub fn render_path(
    buf: &mut [u32],
    bw: i32,
    bh: i32,
    ox: f32,
    oy: f32,
    s: f32,
    points: &[[i32; 2]],
) {
    if points.len() < 2 {
        return;
    }
    let col = color();
    let stroke = mix(col, (255.0, 255.0, 255.0), 0.25);
    let r = 2.0 * s;
    let outline = 1.1 * s;
    for win in points.windows(2) {
        let (ax, ay) = ((win[0][0] as f32 - ox) * s, (win[0][1] as f32 - oy) * s);
        let (bx, by) = ((win[1][0] as f32 - ox) * s, (win[1][1] as f32 - oy) * s);
        let min_x = (ax.min(bx) - r - outline - 2.0 * s).floor().max(0.0) as i32;
        let max_x = (ax.max(bx) + r + outline + 2.0 * s).ceil().min(bw as f32) as i32;
        let min_y = (ay.min(by) - r - outline - 2.0 * s).floor().max(0.0) as i32;
        let max_y = (ay.max(by) + r + outline + 2.0 * s).ceil().min(bh as f32) as i32;
        for y in min_y..max_y {
            for x in min_x..max_x {
                let d = seg_dist(ax, ay, bx, by, x as f32 + 0.5, y as f32 + 0.5) - r;
                let o = (0.5 - (d - outline)).clamp(0.0, 1.0);
                if o > 0.0 {
                    blend_px(buf, bw, bh, x, y, (255.0, 255.0, 255.0), o * 0.85);
                }
                let f = (0.5 - d).clamp(0.0, 1.0);
                if f > 0.0 {
                    blend_px(buf, bw, bh, x, y, stroke, f * 0.96);
                }
            }
        }
    }
}

/// Render all Guide Mode cues into the smallest clamped bounding bitmap (zero alloc when empty;
/// automatically downscales if needed so buffer memory never exceeds `MAX_GUIDE_BYTES` <= 24 MB).
pub fn render_guide_scene(w: i32, h: i32, scale: f32, cues: &[GuideCue]) -> Option<GuideBitmap> {
    if cues.is_empty() || w <= 0 || h <= 0 {
        return None;
    }
    let scale = scale.max(0.5);
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    let mut expand = |x0: f32, y0: f32, x1: f32, y1: f32| {
        min_x = min_x.min(x0.min(x1));
        min_y = min_y.min(y0.min(y1));
        max_x = max_x.max(x0.max(x1));
        max_y = max_y.max(y0.max(y1));
    };

    for cue in cues {
        match cue {
            GuideCue::Halo {
                rect: [l, t, r, b],
                pulse,
                ..
            } => {
                let p = if *pulse { 14.0 } else { 10.0 };
                expand(*l as f32 - p, *t as f32 - p, *r as f32 + p, *b as f32 + p);
            }
            GuideCue::Arrow { from, to, label } => {
                expand(
                    from[0] as f32 - 18.0,
                    from[1] as f32 - 18.0,
                    from[0] as f32 + 18.0,
                    from[1] as f32 + 18.0,
                );
                expand(
                    to[0] as f32 - 18.0,
                    to[1] as f32 - 18.0,
                    to[0] as f32 + 18.0,
                    to[1] as f32 + 18.0,
                );
                if let Some(txt) = label.as_deref().filter(|t| !t.trim().is_empty()) {
                    let (lw, lh) = pill_logical_dims(txt);
                    let mx = ((from[0] + to[0]) / 2) as f32;
                    let my = ((from[1] + to[1]) / 2 - 14) as f32;
                    expand(
                        mx - lw * 0.5 - 4.0,
                        my - lh * 0.5 - 4.0,
                        mx + lw * 0.5 + 4.0,
                        my + lh * 0.5 + 4.0,
                    );
                }
            }
            GuideCue::Pin { pos, label, .. } => {
                expand(
                    pos[0] as f32 - 18.0,
                    pos[1] as f32 - 18.0,
                    pos[0] as f32 + 18.0,
                    pos[1] as f32 + 18.0,
                );
                if !label.trim().is_empty() {
                    let (lw, lh) = pill_logical_dims(label);
                    let lx = pos[0] as f32 + 18.0;
                    expand(
                        lx - 4.0,
                        pos[1] as f32 - lh * 0.5 - 4.0,
                        lx + lw + 6.0,
                        pos[1] as f32 + lh * 0.5 + 4.0,
                    );
                }
            }
            GuideCue::Path { points } => {
                for pt in points {
                    expand(
                        pt[0] as f32 - 8.0,
                        pt[1] as f32 - 8.0,
                        pt[0] as f32 + 8.0,
                        pt[1] as f32 + 8.0,
                    );
                }
            }
            GuideCue::Pill { pos, text } => {
                if !text.trim().is_empty() {
                    let (lw, lh) = pill_logical_dims(text);
                    expand(
                        pos[0] as f32 - lw * 0.5 - 4.0,
                        pos[1] as f32 - lh * 0.5 - 4.0,
                        pos[0] as f32 + lw * 0.5 + 4.0,
                        pos[1] as f32 + lh * 0.5 + 4.0,
                    );
                }
            }
        }
    }

    if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return None;
    }
    let ox = min_x.floor().clamp(0.0, w as f32) as i32;
    let oy = min_y.floor().clamp(0.0, h as f32) as i32;
    let rx = max_x.ceil().clamp(0.0, w as f32) as i32;
    let ry = max_y.ceil().clamp(0.0, h as f32) as i32;
    let lw = rx - ox;
    let lh = ry - oy;
    if lw <= 0 || lh <= 0 {
        return None;
    }

    let raw_bytes = (lw as f64 * scale as f64).ceil() * (lh as f64 * scale as f64).ceil() * 4.0;
    let eff_scale = if raw_bytes > MAX_GUIDE_BYTES as f64 {
        (scale as f64 * (MAX_GUIDE_BYTES as f64 / raw_bytes).sqrt()).max(0.25) as f32
    } else {
        scale
    };
    let mut bw = (lw as f32 * eff_scale).ceil().max(1.0) as i32;
    let mut bh = (lh as f32 * eff_scale).ceil().max(1.0) as i32;
    while (bw as usize).saturating_mul(bh as usize).saturating_mul(4) > MAX_GUIDE_BYTES
        && (bw > 1 || bh > 1)
    {
        bw = (bw * 9 / 10).max(1);
        bh = (bh * 9 / 10).max(1);
    }
    let draw_scale = (bw as f32 / lw as f32).min(bh as f32 / lh as f32);
    let mut pixels = vec![0u32; (bw as usize) * (bh as usize)];
    let (oxf, oyf) = (ox as f32, oy as f32);

    // Layer order: paths -> halos -> arrows -> pins -> pills
    for cue in cues {
        if let GuideCue::Path { points } = cue {
            render_path(&mut pixels, bw, bh, oxf, oyf, draw_scale, points);
        }
    }
    for cue in cues {
        if let GuideCue::Halo { rect, pulse, color } = cue {
            render_ring(
                &mut pixels,
                bw,
                bh,
                oxf,
                oyf,
                draw_scale,
                *rect,
                *pulse,
                *color,
            );
        }
    }
    for cue in cues {
        if let GuideCue::Arrow { from, to, label } = cue {
            render_arrow(
                &mut pixels,
                bw,
                bh,
                oxf,
                oyf,
                draw_scale,
                *from,
                *to,
                label.as_deref(),
            );
        }
    }
    for cue in cues {
        if let GuideCue::Pin { index, pos, label } = cue {
            render_pin(
                &mut pixels,
                bw,
                bh,
                oxf,
                oyf,
                draw_scale,
                *index,
                *pos,
                label,
            );
        }
    }
    for cue in cues {
        if let GuideCue::Pill { pos, text } = cue {
            render_pill_label(&mut pixels, bw, bh, oxf, oyf, draw_scale, *pos, text);
        }
    }

    Some(GuideBitmap {
        origin: [ox, oy],
        logical_w: lw as f32,
        logical_h: lh as f32,
        w: bw,
        h: bh,
        pixels,
    })
}

/// Render a color-coded worker cursor + compact worker ID pill into a premultiplied `0xAARRGGBB` sprite.
/// Returns `(width_px, height_px, tip_offset_px, pixels)`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn render_worker_cursor_sprite(s: f32, rgb: [u8; 3], label: &str) -> (i32, i32, i32, Vec<u32>) {
    let s = s.max(1.0);
    let arrow_sz = (CANVAS * s).ceil() as i32;
    let tip_px = (TIP * s) as i32;
    let col = (rgb[0] as f32, rgb[1] as f32, rgb[2] as f32);
    let arrow = render_cursor_colored(arrow_sz, s, col, None);

    let tag: String = label.trim().chars().take(18).collect();
    if tag.is_empty() {
        return (arrow_sz, arrow_sz, tip_px, arrow);
    }
    let (pw, ph) = pill_logical_dims(&tag);
    let extra_w = ((pw + 12.0) * s).ceil() as i32;
    let total_w = arrow_sz + extra_w;
    let total_h = arrow_sz.max(((TIP + 26.0 + ph) * s).ceil() as i32);
    let mut buf = vec![0u32; (total_w * total_h) as usize];

    for y in 0..arrow_sz {
        let src_row = (y * arrow_sz) as usize;
        let dst_row = (y * total_w) as usize;
        buf[dst_row..dst_row + arrow_sz as usize]
            .copy_from_slice(&arrow[src_row..src_row + arrow_sz as usize]);
    }

    // Draw colored badge pill at the lower-right tail of the arrow.
    let fill = (col.0 * 0.40, col.1 * 0.40, col.2 * 0.40);
    let border = mix(col, (255.0, 255.0, 255.0), 0.42);
    let wpx = (pw * s).ceil();
    let hpx = (ph * s).ceil();
    let x_left = (TIP + 15.0) * s;
    let y_top = (TIP + 16.0) * s;
    let r = hpx * 0.5;
    let px0 = (x_left - 2.0 * s).floor().max(0.0) as i32;
    let py0 = (y_top - 2.0 * s).floor().max(0.0) as i32;
    let px1 = (x_left + wpx + 2.0 * s).ceil().min(total_w as f32) as i32;
    let py1 = (y_top + hpx + 2.0 * s).ceil().min(total_h as f32) as i32;
    for y in py0..py1 {
        for x in px0..px1 {
            let (px, py) = (x as f32 + 0.5 - x_left, y as f32 + 0.5 - y_top);
            let cx = px.clamp(r, (wpx - r).max(r));
            let d = ((px - cx).powi(2) + (py - r).powi(2)).sqrt() - r;
            let edge = (0.5 - d).clamp(0.0, 1.0);
            if edge > 0.0 {
                blend_px(&mut buf, total_w, total_h, x, y, border, edge * 0.95);
            }
            let inner = (0.5 - (d + 1.2 * s)).clamp(0.0, 1.0);
            if inner > 0.0 {
                blend_px(&mut buf, total_w, total_h, x, y, fill, inner * 0.95);
            }
        }
    }
    let (tw, th) = text_logical_size(&tag, 1.5 * s);
    draw_text_5x7(
        &mut buf,
        total_w,
        total_h,
        x_left + (wpx - tw) * 0.5,
        y_top + (hpx - th) * 0.5,
        &tag,
        1.5 * s,
        (255.0, 255.0, 255.0),
        1.0,
    );
    (total_w, total_h, tip_px, buf)
}

/// Render a non-focus-stealing Safeguard `ConfirmCard` into premultiplied `0xAARRGGBB` pixels,
/// returning `(width_px, height_px, approve_rect_px, deny_rect_px, pixels)`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn render_confirm_card_bitmap(
    s: f32,
    spec: &ConfirmCardSpec,
) -> (i32, i32, [i32; 4], [i32; 4], Vec<u32>) {
    let s = s.max(1.0);
    let w = (376.0 * s).ceil() as i32;
    let h = (if spec.tainted_hint { 168.0 } else { 146.0 } * s).ceil() as i32;
    let mut buf = vec![0u32; (w * h) as usize];

    let fill_rounded = |buf: &mut [u32],
                        rect: [f32; 4],
                        rad: f32,
                        fill: (f32, f32, f32),
                        fill_a: f32,
                        border: Option<((f32, f32, f32), f32)>| {
        let [x0, y0, x1, y1] = rect;
        let rw = (x1 - x0).max(2.0);
        let rh = (y1 - y0).max(2.0);
        let r = rad.min(rw * 0.5).min(rh * 0.5);
        let (cx0, cy0) = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
        let (hw, hh) = (rw * 0.5, rh * 0.5);
        let px0 = (x0 - 3.0 * s).floor().max(0.0) as i32;
        let py0 = (y0 - 3.0 * s).floor().max(0.0) as i32;
        let px1 = (x1 + 3.0 * s).ceil().min(w as f32) as i32;
        let py1 = (y1 + 3.0 * s).ceil().min(h as f32) as i32;
        for y in py0..py1 {
            for x in px0..px1 {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                let qx = (px - cx0).abs() - (hw - r).max(0.0);
                let qy = (py - cy0).abs() - (hh - r).max(0.0);
                let d =
                    (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r;
                if let Some((bc, bw_px)) = border {
                    let bcov = (0.5 - d).clamp(0.0, 1.0);
                    if bcov > 0.0 {
                        blend_px(buf, w, h, x, y, bc, bcov * fill_a);
                    }
                    let icov = (0.5 - (d + bw_px)).clamp(0.0, 1.0);
                    if icov > 0.0 {
                        blend_px(buf, w, h, x, y, fill, icov * fill_a);
                    }
                } else {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        blend_px(buf, w, h, x, y, fill, cov * fill_a);
                    }
                }
            }
        }
    };

    let pad = 6.0 * s;
    let accent = if spec.is_overwrite {
        (229.0, 72.0, 77.0) // crimson overwrite gate
    } else {
        color()
    };
    // Card background + border
    fill_rounded(
        &mut buf,
        [pad, pad + 2.0 * s, w as f32 - pad, h as f32 - pad + 2.0 * s],
        12.0 * s,
        (0.0, 0.0, 0.0),
        0.38,
        None,
    );
    fill_rounded(
        &mut buf,
        [pad, pad, w as f32 - pad, h as f32 - pad],
        12.0 * s,
        (17.0, 20.0, 28.0),
        0.97,
        Some((mix(accent, (255.0, 255.0, 255.0), 0.25), 1.4 * s)),
    );

    // Header badge + title
    let badge_txt = if spec.is_overwrite {
        "OVERWRITE"
    } else {
        "APPROVAL REQUIRED"
    };
    let (btw, _) = text_logical_size(badge_txt, 1.3 * s);
    let badge_w = btw + 12.0 * s;
    let badge_h = 18.0 * s;
    let bx0 = pad + 12.0 * s;
    let by0 = pad + 12.0 * s;
    fill_rounded(
        &mut buf,
        [bx0, by0, bx0 + badge_w, by0 + badge_h],
        5.0 * s,
        accent,
        0.95,
        None,
    );
    draw_text_5x7(
        &mut buf,
        w,
        h,
        bx0 + 6.0 * s,
        by0 + 4.5 * s,
        badge_txt,
        1.3 * s,
        (255.0, 255.0, 255.0),
        1.0,
    );

    let title_clean: String = spec.title.trim().chars().take(30).collect();
    draw_text_5x7(
        &mut buf,
        w,
        h,
        bx0 + badge_w + 10.0 * s,
        by0 + 4.0 * s,
        &title_clean,
        1.4 * s,
        (240.0, 244.0, 255.0),
        1.0,
    );

    let mut cursor_y = by0 + badge_h + 10.0 * s;
    if spec.tainted_hint {
        let tw0 = bx0;
        let tw1 = w as f32 - pad - 12.0 * s;
        fill_rounded(
            &mut buf,
            [tw0, cursor_y, tw1, cursor_y + 20.0 * s],
            5.0 * s,
            (180.0, 110.0, 12.0),
            0.92,
            None,
        );
        draw_text_5x7(
            &mut buf,
            w,
            h,
            tw0 + 8.0 * s,
            cursor_y + 5.5 * s,
            "TAINTED UNTRUSTED PAGE CONTENT",
            1.25 * s,
            (255.0, 250.0, 235.0),
            1.0,
        );
        cursor_y += 26.0 * s;
    }

    // Action summary (up to two lines of crisp text)
    let summary = spec.action_summary.trim();
    let chars: Vec<char> = summary.chars().collect();
    let line1: String = chars.iter().take(42).collect();
    draw_text_5x7(
        &mut buf,
        w,
        h,
        bx0,
        cursor_y + 2.0 * s,
        &line1,
        1.35 * s,
        (198.0, 206.0, 224.0),
        1.0,
    );
    if chars.len() > 42 {
        let line2: String = chars.iter().skip(42).take(42).collect();
        draw_text_5x7(
            &mut buf,
            w,
            h,
            bx0,
            cursor_y + 16.0 * s,
            &line2,
            1.35 * s,
            (170.0, 180.0, 200.0),
            1.0,
        );
    }

    // Deny & Approve buttons along bottom-right
    let btn_h = 30.0 * s;
    let btn_w = 104.0 * s;
    let btn_y0 = h as f32 - pad - 12.0 * s - btn_h;
    let btn_y1 = btn_y0 + btn_h;
    let app_x1 = w as f32 - pad - 12.0 * s;
    let app_x0 = app_x1 - btn_w;
    let deny_x1 = app_x0 - 10.0 * s;
    let deny_x0 = deny_x1 - btn_w;

    fill_rounded(
        &mut buf,
        [deny_x0, btn_y0, deny_x1, btn_y1],
        7.0 * s,
        (44.0, 50.0, 64.0),
        0.96,
        Some(((90.0, 98.0, 118.0), 1.0 * s)),
    );
    let (dtw, dth) = text_logical_size("DENY", 1.45 * s);
    draw_text_5x7(
        &mut buf,
        w,
        h,
        deny_x0 + (btn_w - dtw) * 0.5,
        btn_y0 + (btn_h - dth) * 0.5,
        "DENY",
        1.45 * s,
        (235.0, 239.0, 248.0),
        1.0,
    );

    fill_rounded(
        &mut buf,
        [app_x0, btn_y0, app_x1, btn_y1],
        7.0 * s,
        accent,
        0.98,
        Some((mix(accent, (255.0, 255.0, 255.0), 0.35), 1.0 * s)),
    );
    let (atw, ath) = text_logical_size("APPROVE", 1.45 * s);
    draw_text_5x7(
        &mut buf,
        w,
        h,
        app_x0 + (btn_w - atw) * 0.5,
        btn_y0 + (btn_h - ath) * 0.5,
        "APPROVE",
        1.45 * s,
        (255.0, 255.0, 255.0),
        1.0,
    );

    let approve_rect = [
        app_x0.floor() as i32,
        btn_y0.floor() as i32,
        app_x1.ceil() as i32,
        btn_y1.ceil() as i32,
    ];
    let deny_rect = [
        deny_x0.floor() as i32,
        btn_y0.floor() as i32,
        deny_x1.ceil() as i32,
        btn_y1.ceil() as i32,
    ];
    (w, h, approve_rect, deny_rect, buf)
}

// ---------------------------------------------------------------------------------------------
// Motion
// ---------------------------------------------------------------------------------------------

/// What a platform has to provide: click-through, always-on-top, non-activating windows.
/// All calls happen on the overlay thread. Cursor coordinates are screen coordinates in the
/// platform's own unit (pixels on Windows, points on macOS); `scale()` converts logical units.
pub trait Surface {
    fn scale(&self) -> f32;
    /// Show sprite `frame` (0 = plain arrow, 1..=RIPPLE_FRAMES = ripple) at opacity 0..255.
    fn cursor_frame(&mut self, frame: usize, alpha: u8);
    /// Put the arrow tip at (x, y).
    fn cursor_place(&mut self, x: f32, y: f32);
    fn cursor_visible(&mut self, on: bool);
    /// Show or hide the screen-edge glow and the banner.
    fn frame_visible(&mut self, on: bool);
    /// Opacity 0..1 of the glow and of the banner.
    fn frame_alpha(&mut self, glow: f32, banner: f32);
    /// Show or clear a scoped target bounding highlight (screen pixels/points `[l, t, r, b]`).
    fn annotate(&mut self, _rect: Option<[i32; 4]>, _label: Option<&str>) {}
    /// Temporarily override the banner text (None restores the default banner text).
    fn set_banner_text(&mut self, _text: Option<&str>) {}
    /// Show or clear Guide Mode cues (empty slice clears and frees overlay bitmaps).
    fn set_guide(&mut self, _cues: &[GuideCue]) {}
    /// Show or clear a non-focus-stealing safeguard confirmation card.
    fn show_confirm_card(&mut self, _card: Option<&ConfirmCardSpec>) {}
    /// Poll whether the user clicked Approve or Deny on the active confirmation card.
    fn poll_card_reply(&mut self) -> Option<ConfirmCardReply> {
        None
    }
    /// Update independent color-coded virtual cursors for concurrent parallel workers.
    fn set_worker_cursors(&mut self, _cursors: &[WorkerCursorSpec]) {}
    /// Let the OS deliver window messages (Windows needs this; elsewhere nothing to do).
    fn pump(&mut self) {}
}

enum Msg {
    Glide {
        x: i32,
        y: i32,
        click: bool,
        ack: Option<mpsc::Sender<()>>,
    },
    Active {
        on: bool,
        ack: Option<mpsc::Sender<()>>,
    },
    Annotate {
        rect: Option<[i32; 4]>,
        label: Option<String>,
    },
    #[cfg_attr(not(any(feature = "runner", feature = "realtime")), allow(dead_code))]
    Banner(Option<String>),
    Guide(Vec<GuideCue>),
    ConfirmCard {
        card: Option<ConfirmCardSpec>,
    },
    #[allow(dead_code)]
    WorkerCursors(Vec<WorkerCursorSpec>),
    ClearAll {
        ack: Option<mpsc::Sender<()>>,
    },
}

static TX: OnceLock<mpsc::Sender<Msg>> = OnceLock::new();
static SYNC: OnceLock<bool> = OnceLock::new();
static CARD_REPLIES: OnceLock<Mutex<VecDeque<ConfirmCardReply>>> = OnceLock::new();

fn card_replies() -> &'static Mutex<VecDeque<ConfirmCardReply>> {
    CARD_REPLIES.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn push_card_reply(reply: ConfirmCardReply) {
    if let Ok(mut q) = card_replies().lock() {
        q.push_back(reply);
    }
}

fn deadline_from_expires_ms(expires_ms: u64) -> Instant {
    if expires_ms == 0 {
        return Instant::now() + DEFAULT_CARD_TTL;
    }
    if expires_ms >= 1_000_000_000_000 {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Instant::now() + Duration::from_millis(expires_ms.saturating_sub(now_ms))
    } else {
        Instant::now() + Duration::from_millis(expires_ms)
    }
}

/// Start the overlay thread. `make` builds the platform surface on that thread.
pub fn init<S, F>(make: F)
where
    S: Surface,
    F: FnOnce() -> Option<S> + Send + 'static,
{
    if env_off("FASTUSE_CURSOR") {
        return;
    }
    let _ = SYNC.set(
        std::env::var("FASTUSE_CURSOR_SYNC")
            .map(|v| v == "1")
            .unwrap_or(false),
    );
    let (tx, rx) = mpsc::channel();
    if TX.set(tx).is_ok() {
        std::thread::spawn(move || {
            if let Some(s) = make() {
                run(rx, s);
            }
        });
    }
}

/// Glide the agent cursor to screen point (x, y); `click` adds a ripple. In sync mode this waits
/// until the cursor has arrived (bounded), otherwise it returns immediately.
pub fn go(x: i32, y: i32, click: bool) {
    let Some(tx) = TX.get() else { return };
    if SYNC.get().copied().unwrap_or(false) {
        let (atx, arx) = mpsc::channel();
        if tx
            .send(Msg::Glide {
                x,
                y,
                click,
                ack: Some(atx),
            })
            .is_ok()
        {
            let _ = arx.recv_timeout(Duration::from_millis(800));
        }
    } else {
        let _ = tx.send(Msg::Glide {
            x,
            y,
            click,
            ack: None,
        });
    }
}

/// Keep the screen-edge glow and banner alive while FastUse is delivering foreground input.
pub fn set_active(active: bool) {
    if let Some(tx) = TX.get() {
        let _ = tx.send(Msg::Active {
            on: active,
            ack: None,
        });
    }
}

/// Dismiss the foreground frame synchronously and return the observed dismissal time in ms.
pub fn dismiss_frame() -> Option<f64> {
    let tx = TX.get()?;
    let t0 = Instant::now();
    let (atx, arx) = mpsc::channel();
    if tx
        .send(Msg::Active {
            on: false,
            ack: Some(atx),
        })
        .is_err()
    {
        return None;
    }
    let _ = arx.recv_timeout(Duration::from_millis(450));
    Some(t0.elapsed().as_secs_f64() * 1000.0)
}

/// Show or clear a scoped target annotation box on the desktop overlay.
pub fn annotate(rect: Option<[i32; 4]>, label: Option<String>) {
    if let Some(tx) = TX.get() {
        let _ = tx.send(Msg::Annotate { rect, label });
    }
}

/// Temporarily set custom banner text (e.g., push-to-talk listening indicator) or restore default.
#[cfg_attr(not(any(feature = "runner", feature = "realtime")), allow(dead_code))]
pub fn set_banner_override(text: Option<String>) {
    if let Some(tx) = TX.get() {
        let _ = tx.send(Msg::Banner(text));
    }
}

/// Show or clear Guide Mode cues on the desktop overlay (no-op if `FASTUSE_GUIDE=0`).
#[allow(dead_code)]
pub fn set_guide(cues: Vec<GuideCue>) {
    if !guide_enabled() && !cues.is_empty() {
        return;
    }
    if let Some(tx) = TX.get() {
        let _ = tx.send(Msg::Guide(cues));
    }
}

/// Show or clear a non-focus-stealing safeguard confirmation card.
#[allow(dead_code)]
pub fn show_confirm_card(card: Option<ConfirmCardSpec>) {
    if let Some(tx) = TX.get() {
        let _ = tx.send(Msg::ConfirmCard { card });
    }
}

/// Pop the next user decision (`Approve`, `Deny`, or `Expired`) from the confirmation card.
#[allow(dead_code)]
pub fn poll_card_reply() -> Option<ConfirmCardReply> {
    card_replies().lock().ok().and_then(|mut q| q.pop_front())
}

/// Update color-coded virtual cursors representing live parallel workers on the desktop overlay.
#[allow(dead_code)]
pub fn set_worker_cursors(cursors: Vec<WorkerCursorSpec>) {
    if let Some(tx) = TX.get() {
        let _ = tx.send(Msg::WorkerCursors(cursors));
    }
}

/// Show a non-focus-stealing `ConfirmCard` on the desktop overlay and wait up to `timeout`
/// for the user to click Approve or Deny without stealing foreground window focus.
#[allow(dead_code)]
pub fn request_confirm_card_blocking(
    spec: ConfirmCardSpec,
    timeout: Duration,
) -> ConfirmCardDecision {
    let Some(tx) = TX.get() else {
        return ConfirmCardDecision::Deny;
    };
    let card_id = spec.id.clone();
    if tx.send(Msg::ConfirmCard { card: Some(spec) }).is_err() {
        return ConfirmCardDecision::Deny;
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(mut q) = card_replies().lock() {
            if let Some(pos) = q.iter().position(|r| r.id == card_id) {
                if let Some(reply) = q.remove(pos) {
                    return reply.decision;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = tx.send(Msg::ConfirmCard { card: None });
    ConfirmCardDecision::Expired
}

/// Synchronously clear frame, annotation, guide cues, confirmation card, and banner override.
/// Safe to call from panic hooks, signal handlers' watcher threads, or exit paths.
/// Returns `true` if the overlay was inactive or acknowledged within `timeout_ms`.
pub fn clear_all_sync(timeout_ms: u64) -> bool {
    let Some(tx) = TX.get() else { return true };
    let (atx, arx) = mpsc::channel();
    if tx.send(Msg::ClearAll { ack: Some(atx) }).is_err() {
        return false;
    }
    arx.recv_timeout(Duration::from_millis(timeout_ms.max(1)))
        .is_ok()
}

/// True when the overlay thread was started (it is skipped when FASTUSE_CURSOR=0).
pub fn enabled() -> bool {
    TX.get().is_some()
}

/// Opacity of (glow, banner) `since` the frame appeared and `t` seconds into the run:
/// a quick fade in, then the glow slowly breathes.
fn frame_levels(since: Duration, t: f32) -> (f32, f32) {
    let f = (since.as_secs_f32() / 0.35).min(1.0);
    let fade = f * f * (3.0 - 2.0 * f);
    let breath = 0.84 + 0.16 * (t * std::f32::consts::TAU / 2.8).sin();
    (fade * breath, fade)
}

fn run<S: Surface>(rx: mpsc::Receiver<Msg>, sf: S) {
    run_with_guide_ttl(rx, sf, DEFAULT_GUIDE_TTL);
}

fn run_with_guide_ttl<S: Surface>(rx: mpsc::Receiver<Msg>, mut sf: S, guide_ttl: Duration) {
    let sc = sf.scale();
    let glow = !env_off("FASTUSE_GLOW");
    let t0 = Instant::now();
    let mut pos = (0f32, 0f32);
    let mut cursor_on = false;
    let mut frame_on = false;
    let mut frame_since = Instant::now();
    let mut last = Instant::now();
    let mut last_frame = Instant::now();
    let mut active = false;
    let mut guide_deadline: Option<Instant> = None;
    let mut active_card: Option<(String, Instant)> = None;

    macro_rules! tick_frame {
        () => {
            if frame_on {
                let (g, b) = frame_levels(
                    frame_since.elapsed().max(Duration::from_millis(250)),
                    t0.elapsed().as_secs_f32(),
                );
                sf.frame_alpha(g, b);
                last_frame = Instant::now();
            }
        };
    }

    macro_rules! apply_active {
        ($on:expr, $ack:expr) => {{
            active = $on;
            if $on && glow && !frame_on {
                frame_since = Instant::now();
                frame_on = true;
                sf.frame_alpha(0.84, 1.0);
                sf.frame_visible(true);
            }
            if !$on && frame_on {
                sf.frame_visible(false);
                frame_on = false;
            }
            tick_frame!();
            if let Some(a) = $ack {
                let _ = a.send(());
            }
        }};
    }

    macro_rules! apply_guide {
        ($cues:expr) => {{
            if !guide_enabled() || $cues.is_empty() {
                guide_deadline = None;
                sf.set_guide(&[]);
            } else {
                guide_deadline = Some(Instant::now() + guide_ttl);
                sf.set_guide(&$cues);
            }
        }};
    }

    macro_rules! apply_card {
        ($card:expr) => {{
            match $card {
                Some(spec) => {
                    let dl = deadline_from_expires_ms(spec.expires_ms);
                    active_card = Some((spec.id.clone(), dl));
                    sf.show_confirm_card(Some(&spec));
                }
                None => {
                    active_card = None;
                    sf.show_confirm_card(None);
                }
            }
        }};
    }

    macro_rules! apply_clear_all {
        ($ack:expr) => {{
            active = false;
            if frame_on {
                sf.frame_visible(false);
                frame_on = false;
            }
            sf.annotate(None, None);
            guide_deadline = None;
            sf.set_guide(&[]);
            active_card = None;
            sf.show_confirm_card(None);
            sf.set_worker_cursors(&[]);
            sf.set_banner_text(None);
            if let Some(a) = $ack {
                let _ = a.send(());
            }
        }};
    }

    macro_rules! check_housekeeping {
        () => {{
            if let Some(dl) = guide_deadline {
                if Instant::now() >= dl {
                    guide_deadline = None;
                    sf.set_guide(&[]);
                }
            }
            if let Some(reply) = sf.poll_card_reply() {
                if active_card
                    .as_ref()
                    .map(|(id, _)| id == &reply.id)
                    .unwrap_or(false)
                {
                    active_card = None;
                    sf.show_confirm_card(None);
                }
                push_card_reply(reply);
            } else if let Some((id, dl)) = active_card.as_ref() {
                if Instant::now() >= *dl {
                    let expired_id = id.clone();
                    active_card = None;
                    sf.show_confirm_card(None);
                    push_card_reply(ConfirmCardReply {
                        id: expired_id,
                        decision: ConfirmCardDecision::Expired,
                    });
                }
            }
        }};
    }

    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(first) => {
                let mut current = Some(first);
                while let Some(msg) = current.take() {
                    match msg {
                        Msg::Active { on, ack } => {
                            apply_active!(on, ack);
                            last = Instant::now();
                        }
                        Msg::Annotate { rect, label } => {
                            sf.annotate(rect, label.as_deref());
                        }
                        Msg::Banner(text) => {
                            sf.set_banner_text(text.as_deref());
                        }
                        Msg::Guide(cues) => {
                            apply_guide!(cues);
                        }
                        Msg::ConfirmCard { card } => {
                            apply_card!(card);
                        }
                        Msg::WorkerCursors(cursors) => {
                            sf.set_worker_cursors(&cursors);
                        }
                        Msg::ClearAll { ack } => {
                            apply_clear_all!(ack);
                            last = Instant::now();
                        }
                        Msg::Glide { x, y, click, ack } => {
                            let (mut tx_, mut ty_, mut click_) = (x, y, click);
                            let mut acks: Vec<mpsc::Sender<()>> = ack.into_iter().collect();
                            let mut aborted_motion = false;
                            while let Ok(next) = rx.try_recv() {
                                match next {
                                    Msg::Glide {
                                        x: nx,
                                        y: ny,
                                        click: nc,
                                        ack: na,
                                    } => {
                                        tx_ = nx;
                                        ty_ = ny;
                                        click_ |= nc;
                                        acks.extend(na);
                                    }
                                    Msg::Active { on: false, ack } => {
                                        apply_active!(false, ack);
                                        aborted_motion = true;
                                    }
                                    Msg::Active { on: true, ack } => apply_active!(true, ack),
                                    Msg::ClearAll { ack } => {
                                        apply_clear_all!(ack);
                                        aborted_motion = true;
                                    }
                                    other => {
                                        current = Some(other);
                                        break;
                                    }
                                }
                            }
                            let (tx_, ty_) = (tx_ as f32, ty_ as f32);
                            if !cursor_on && !aborted_motion {
                                pos = (tx_ - 90.0 * sc, ty_ - 60.0 * sc); // glide in from up-left
                                sf.cursor_frame(0, 255);
                                sf.cursor_place(pos.0, pos.1);
                                sf.cursor_visible(true);
                                cursor_on = true;
                            } else if !aborted_motion {
                                sf.cursor_frame(0, 255); // undo a fade in progress
                            }
                            // curved glide: quadratic bezier bowed sideways, eased
                            let (dx, dy) = (tx_ - pos.0, ty_ - pos.1);
                            let dist = (dx * dx + dy * dy).sqrt();
                            let ms = (160.0 + dist / sc * 0.45).clamp(180.0, 420.0);
                            let steps = (ms / 14.0) as i32;
                            let (cx, cy) = (
                                (pos.0 + tx_) / 2.0 - dy * 0.18,
                                (pos.1 + ty_) / 2.0 + dx * 0.18,
                            );
                            if !aborted_motion {
                                for i in 1..=steps {
                                    while let Ok(urgent) = rx.try_recv() {
                                        match urgent {
                                            Msg::Active { on: false, ack } => {
                                                apply_active!(false, ack);
                                                aborted_motion = true;
                                            }
                                            Msg::Active { on: true, ack } => {
                                                apply_active!(true, ack)
                                            }
                                            Msg::Annotate { rect, label } => {
                                                sf.annotate(rect, label.as_deref())
                                            }
                                            Msg::Banner(text) => {
                                                sf.set_banner_text(text.as_deref())
                                            }
                                            Msg::Guide(cues) => apply_guide!(cues),
                                            Msg::ConfirmCard { card } => apply_card!(card),
                                            Msg::WorkerCursors(cursors) => {
                                                sf.set_worker_cursors(&cursors)
                                            }
                                            Msg::ClearAll { ack } => {
                                                apply_clear_all!(ack);
                                                aborted_motion = true;
                                            }
                                            g @ Msg::Glide { .. } => {
                                                if current.is_none() {
                                                    current = Some(g);
                                                }
                                            }
                                        }
                                    }
                                    if aborted_motion {
                                        break;
                                    }
                                    let t = i as f32 / steps as f32;
                                    let e = t * t * t * (t * (t * 6.0 - 15.0) + 10.0); // smootherstep: soft start and stop
                                    let u = 1.0 - e;
                                    sf.cursor_place(
                                        u * u * pos.0 + 2.0 * u * e * cx + e * e * tx_,
                                        u * u * pos.1 + 2.0 * u * e * cy + e * e * ty_,
                                    );
                                    if last_frame.elapsed() >= Duration::from_millis(50) {
                                        tick_frame!();
                                    }
                                    std::thread::sleep(Duration::from_millis(14));
                                }
                            }
                            if !aborted_motion {
                                sf.cursor_place(tx_, ty_);
                                pos = (tx_, ty_);
                            }
                            for a in acks {
                                let _ = a.send(());
                            }
                            if click_ && !aborted_motion {
                                for f in 1..=RIPPLE_FRAMES {
                                    while let Ok(urgent) = rx.try_recv() {
                                        match urgent {
                                            Msg::Active { on: false, ack } => {
                                                apply_active!(false, ack);
                                                aborted_motion = true;
                                            }
                                            Msg::ClearAll { ack } => {
                                                apply_clear_all!(ack);
                                                aborted_motion = true;
                                            }
                                            Msg::Guide(cues) => apply_guide!(cues),
                                            Msg::ConfirmCard { card } => apply_card!(card),
                                            Msg::WorkerCursors(cursors) => {
                                                sf.set_worker_cursors(&cursors)
                                            }
                                            other => {
                                                if current.is_none() {
                                                    current = Some(other);
                                                }
                                            }
                                        }
                                    }
                                    if aborted_motion {
                                        break;
                                    }
                                    sf.cursor_frame(f, 255);
                                    tick_frame!();
                                    std::thread::sleep(Duration::from_millis(28));
                                }
                                if !aborted_motion {
                                    sf.cursor_frame(0, 255);
                                }
                            }
                            tick_frame!();
                            last = Instant::now();
                        }
                    }
                    check_housekeeping!();
                    if current.is_none() {
                        if let Ok(n) = rx.try_recv() {
                            current = Some(n);
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                check_housekeeping!();
                if active {
                    last = Instant::now();
                    tick_frame!();
                } else if cursor_on && last.elapsed() > CURSOR_IDLE {
                    for a in (0..=8).rev() {
                        sf.cursor_frame(0, (a * 31) as u8);
                        std::thread::sleep(Duration::from_millis(30));
                    }
                    sf.cursor_visible(false);
                    cursor_on = false;
                }
            }
            Err(_) => return,
        }
        sf.pump();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingSurface {
        frames: mpsc::Sender<bool>,
        annotations: mpsc::Sender<Option<[i32; 4]>>,
        guides: mpsc::Sender<Vec<GuideCue>>,
        cards: mpsc::Sender<Option<String>>,
        banners: mpsc::Sender<Option<String>>,
        next_reply: std::sync::Arc<Mutex<Option<ConfirmCardReply>>>,
    }

    impl Surface for RecordingSurface {
        fn scale(&self) -> f32 {
            1.0
        }
        fn cursor_frame(&mut self, _: usize, _: u8) {}
        fn cursor_place(&mut self, _: f32, _: f32) {}
        fn cursor_visible(&mut self, _: bool) {}
        fn frame_visible(&mut self, on: bool) {
            let _ = self.frames.send(on);
        }
        fn frame_alpha(&mut self, _: f32, _: f32) {}
        fn annotate(&mut self, rect: Option<[i32; 4]>, _: Option<&str>) {
            let _ = self.annotations.send(rect);
        }
        fn set_banner_text(&mut self, text: Option<&str>) {
            let _ = self.banners.send(text.map(String::from));
        }
        fn set_guide(&mut self, cues: &[GuideCue]) {
            let _ = self.guides.send(cues.to_vec());
        }
        fn show_confirm_card(&mut self, card: Option<&ConfirmCardSpec>) {
            let _ = self.cards.send(card.map(|c| c.id.clone()));
        }
        fn poll_card_reply(&mut self) -> Option<ConfirmCardReply> {
            self.next_reply.lock().ok().and_then(|mut r| r.take())
        }
    }

    type RecordingBundle = (
        RecordingSurface,
        mpsc::Receiver<bool>,
        mpsc::Receiver<Option<[i32; 4]>>,
        mpsc::Receiver<Vec<GuideCue>>,
        mpsc::Receiver<Option<String>>,
        mpsc::Receiver<Option<String>>,
        std::sync::Arc<Mutex<Option<ConfirmCardReply>>>,
    );

    fn make_recording() -> RecordingBundle {
        let (frames, updates) = mpsc::channel();
        let (ann_tx, ann_rx) = mpsc::channel();
        let (g_tx, g_rx) = mpsc::channel();
        let (c_tx, c_rx) = mpsc::channel();
        let (b_tx, b_rx) = mpsc::channel();
        let reply = std::sync::Arc::new(Mutex::new(None));
        (
            RecordingSurface {
                frames,
                annotations: ann_tx,
                guides: g_tx,
                cards: c_tx,
                banners: b_tx,
                next_reply: reply.clone(),
            },
            updates,
            ann_rx,
            g_rx,
            c_rx,
            b_rx,
            reply,
        )
    }

    #[test]
    fn cursor_motion_does_not_show_the_foreground_frame_and_dismisses_fast() {
        if env_off("FASTUSE_GLOW") {
            return;
        }
        let (sf, updates, ann_rx, _g_rx, _c_rx, _b_rx, _reply) = make_recording();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || run(rx, sf));
        let (ack, arrived) = mpsc::channel();
        tx.send(Msg::Glide {
            x: 100,
            y: 100,
            click: false,
            ack: Some(ack),
        })
        .unwrap();
        arrived.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(updates.try_recv().is_err());

        tx.send(Msg::Active {
            on: true,
            ack: None,
        })
        .unwrap();
        assert!(updates.recv_timeout(Duration::from_secs(1)).unwrap());

        // Start a long glide and immediately dismiss the frame; dismissal must happen well under 500ms.
        tx.send(Msg::Glide {
            x: 900,
            y: 700,
            click: true,
            ack: None,
        })
        .unwrap();
        let t_dismiss = Instant::now();
        let (d_tx, d_rx) = mpsc::channel();
        tx.send(Msg::Active {
            on: false,
            ack: Some(d_tx),
        })
        .unwrap();
        d_rx.recv_timeout(Duration::from_millis(250)).unwrap();
        assert!(!updates.recv_timeout(Duration::from_millis(250)).unwrap());
        assert!(t_dismiss.elapsed() < Duration::from_millis(300));

        // Scoped annotation renders and clears cleanly.
        tx.send(Msg::Annotate {
            rect: Some([10, 20, 110, 70]),
            label: Some("Go".into()),
        })
        .unwrap();
        assert_eq!(
            ann_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            Some([10, 20, 110, 70])
        );
        tx.send(Msg::Annotate {
            rect: None,
            label: None,
        })
        .unwrap();
        assert_eq!(ann_rx.recv_timeout(Duration::from_secs(1)).unwrap(), None);

        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn guide_ttl_card_expiry_and_clear_all() {
        let (sf, updates, ann_rx, g_rx, c_rx, b_rx, _reply) = make_recording();
        let (tx, rx) = mpsc::channel();
        let worker =
            std::thread::spawn(move || run_with_guide_ttl(rx, sf, Duration::from_millis(120)));

        // Guide cues show then auto-expire after TTL.
        if guide_enabled() {
            tx.send(Msg::Guide(vec![GuideCue::Pin {
                index: 1,
                pos: [40, 40],
                label: "Step 1".into(),
            }]))
            .unwrap();
            assert_eq!(g_rx.recv_timeout(Duration::from_secs(1)).unwrap().len(), 1);
            assert!(g_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .is_empty());
        }

        // ConfirmCard expires and emits Expired reply.
        let card = ConfirmCardSpec {
            id: "card-exp-1".into(),
            title: "Overwrite file".into(),
            action_summary: "Replace notes.txt".into(),
            risk: "overwrite".into(),
            is_overwrite: true,
            tainted_hint: false,
            expires_ms: 80,
        };
        tx.send(Msg::ConfirmCard { card: Some(card) }).unwrap();
        assert_eq!(
            c_rx.recv_timeout(Duration::from_secs(1))
                .unwrap()
                .as_deref(),
            Some("card-exp-1")
        );
        assert_eq!(c_rx.recv_timeout(Duration::from_secs(1)).unwrap(), None);
        let mut saw_expired = false;
        for _ in 0..20 {
            if let Some(r) = poll_card_reply() {
                if r.id == "card-exp-1" {
                    assert_eq!(r.decision, ConfirmCardDecision::Expired);
                    saw_expired = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_expired, "expected Expired reply from confirm card");

        // ClearAll resets frame, annotation, guide, card, and banner override synchronously.
        if !env_off("FASTUSE_GLOW") {
            tx.send(Msg::Active {
                on: true,
                ack: None,
            })
            .unwrap();
            assert!(updates.recv_timeout(Duration::from_secs(1)).unwrap());
        }
        let (ack_tx, ack_rx) = mpsc::channel();
        tx.send(Msg::ClearAll { ack: Some(ack_tx) }).unwrap();
        ack_rx.recv_timeout(Duration::from_millis(300)).unwrap();
        assert_eq!(
            ann_rx.recv_timeout(Duration::from_millis(200)).unwrap(),
            None
        );
        assert!(g_rx
            .recv_timeout(Duration::from_millis(200))
            .unwrap()
            .is_empty());
        assert_eq!(c_rx.recv_timeout(Duration::from_millis(200)).unwrap(), None);
        assert_eq!(b_rx.recv_timeout(Duration::from_millis(200)).unwrap(), None);
        if !env_off("FASTUSE_GLOW") {
            assert!(!updates.recv_timeout(Duration::from_millis(200)).unwrap());
        }

        drop(tx);
        worker.join().unwrap();
    }

    fn alpha(p: u32) -> u32 {
        p >> 24
    }

    fn assert_premultiplied(px: &[u32]) {
        for p in px {
            let a = alpha(*p);
            assert!(
                ((p >> 16) & 255) <= a && ((p >> 8) & 255) <= a && (p & 255) <= a,
                "pixel 0x{p:08x} is not premultiplied"
            );
        }
    }

    #[test]
    fn hex_colors() {
        assert_eq!(parse_hex("#2F6BFF"), Some((47.0, 107.0, 255.0)));
        assert_eq!(parse_hex("ff7a00"), Some((255.0, 122.0, 0.0)));
        assert_eq!(parse_hex("blue"), None);
        assert_eq!(parse_hex("#fff"), None);
    }

    #[test]
    fn cursor_is_visible_and_premultiplied() {
        let s = 2.0;
        let size = (CANVAS * s) as i32;
        let px = render_cursor(size, s, None);
        let tip = (TIP * s) as i32;
        // a point just inside the arrow is opaque, the far corner is empty
        assert!(alpha(px[((tip + 10) * size + tip + 4) as usize]) > 240);
        assert_eq!(alpha(px[0]), 0);
        assert_premultiplied(&px);
        // the ripple frame draws something the plain one does not
        assert_ne!(px, render_cursor(size, s, Some((10.0, 0.7))));
    }

    #[test]
    fn glow_hugs_the_edge_and_leaves_the_middle_clear() {
        let (w, h) = (400, 300);
        let g = render_glow(w, h, 1.0);
        let at = |x: i32, y: i32| alpha(g[(y * w + x) as usize]);
        assert!(at(200, 0) > 200); // crisp stroke on the edge
        assert!(at(200, 20) > 0 && at(200, 20) < at(200, 2)); // falls off inwards
        assert_eq!(at(200, 150), 0); // center is untouched
        assert_eq!(at(w / 2, h - 1), at(w / 2, 0)); // symmetric
    }

    #[test]
    fn pill_is_rounded() {
        let (w, h) = banner_size("hello", 1.0);
        let p = render_pill(w, h, 1.0);
        assert_eq!(alpha(p[0]), 0); // corner is cut
        assert!(alpha(p[((h / 2) * w + w / 2) as usize]) > 200);
    }

    #[test]
    fn rgba_bytes_order() {
        assert_eq!(
            to_rgba_bytes(&[0x80_10_20_30]),
            vec![0x10, 0x20, 0x30, 0x80]
        );
    }

    #[test]
    fn guide_scene_empty_zero_alloc_and_cues_clamped_premultiplied() {
        assert!(render_guide_scene(1440, 900, 2.0, &[]).is_none());

        let cues = vec![
            GuideCue::Halo {
                rect: [100, 120, 220, 160],
                pulse: true,
                color: Some([255, 120, 40]),
            },
            GuideCue::Arrow {
                from: [60, 80],
                to: [140, 140],
                label: Some("CLICK".into()),
            },
            GuideCue::Pin {
                index: 1,
                pos: [200, 120],
                label: "SUBMIT".into(),
            },
            GuideCue::Path {
                points: vec![[50, 50], [90, 80], [130, 120]],
            },
            GuideCue::Pill {
                pos: [160, 210],
                text: "STEP 1".into(),
            },
        ];
        let bmp = render_guide_scene(1440, 900, 2.0, &cues).expect("guide bitmap");
        assert!(bmp.w > 0 && bmp.h > 0);
        assert!(bmp.pixels.len() * 4 <= MAX_GUIDE_BYTES);
        assert!(
            bmp.logical_w < 1440.0 && bmp.logical_h < 900.0,
            "bounding box should crop tightly"
        );
        assert!(bmp.pixels.iter().any(|&p| alpha(p) > 200));
        assert_premultiplied(&bmp.pixels);
    }

    #[test]
    fn guide_scene_caps_huge_retina_bbox_under_24mb() {
        let cues = vec![
            GuideCue::Pin {
                index: 1,
                pos: [10, 10],
                label: "A".into(),
            },
            GuideCue::Pin {
                index: 2,
                pos: [5100, 2860],
                label: "B".into(),
            },
        ];
        let bmp = render_guide_scene(5120, 2880, 2.0, &cues).expect("clamped bitmap");
        assert!(bmp.pixels.len() * 4 <= 24 * 1024 * 1024);
        assert!(bmp.pixels.len() * 4 <= MAX_GUIDE_BYTES);
        assert!(bmp.logical_w > 4000.0 && bmp.logical_h > 2000.0);
    }

    #[test]
    fn worker_cursor_and_confirm_card_bitmaps_are_premultiplied_with_valid_hit_rects() {
        let (ww, wh, tip, wpx) = render_worker_cursor_sprite(1.5, [46, 204, 113], "W2-DL");
        assert!(ww > (CANVAS * 1.5) as i32 && wh >= (CANVAS * 1.5) as i32);
        assert!(tip > 0);
        assert_premultiplied(&wpx);

        let spec = ConfirmCardSpec {
            id: "apr-99".into(),
            title: "Overwrite target".into(),
            action_summary: "Replace report.pdf in Downloads folder".into(),
            risk: "overwrite".into(),
            is_overwrite: true,
            tainted_hint: true,
            expires_ms: 15_000,
        };
        let (cw, ch, approve_rc, deny_rc, cpx) = render_confirm_card_bitmap(1.25, &spec);
        assert!(cw > 350 && ch > 150);
        assert!(approve_rc[2] > approve_rc[0] && approve_rc[3] > approve_rc[1]);
        assert!(deny_rc[2] > deny_rc[0] && deny_rc[3] > deny_rc[1]);
        assert!(
            deny_rc[2] <= approve_rc[0],
            "Deny and Approve rects must not overlap"
        );
        assert_premultiplied(&cpx);
    }
}
