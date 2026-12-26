//! Adaptive hybrid delta streamer: semantic AX/DOM tree diffs (0 tokens when unchanged)
//! plus event-gated visual fallback (`<=768 px`, JPEG `q=50`, `<=0.5 fps`) with 16x16 luma MAE gate.

use std::collections::HashSet;
use std::time::{Duration, Instant};

pub const MAX_VISUAL_DIM: usize = 768;
pub const VISUAL_JPEG_QUALITY: u8 = 50;
pub const MIN_VISUAL_INTERVAL: Duration = Duration::from_millis(2000); // <= 0.5 fps
pub const LUMA_MEAN_THRESHOLD: f32 = 0.03; // > 3% mean delta
pub const LUMA_TILE_THRESHOLD: f32 = 0.03;
pub const LUMA_CHANGED_TILES_THRESHOLD: usize = 8; // > 8 of 256 tiles

#[derive(Clone, Debug, PartialEq)]
pub struct ContextDelta {
    pub tree_delta: Option<String>,
    pub image_jpeg: Option<Vec<u8>>,
    pub image_dims: Option<(usize, usize)>,
    pub visual_mean_mae: Option<f32>,
    pub visual_changed_tiles: Option<usize>,
}

/// Compute a pure-Rust 16x16 grid of BT.601 normalized luma averages (`0.0..=1.0`) from BGRA.
pub fn luma_grid_16x16(bgra: &[u8], w: usize, h: usize) -> [f32; 256] {
    let mut grid = [0.0f32; 256];
    if w == 0 || h == 0 || bgra.len() < w * h * 4 {
        return grid;
    }
    for gy in 0..16 {
        let y0 = (gy * h) / 16;
        let y1 = (((gy + 1) * h) / 16).max(y0 + 1).min(h);
        for gx in 0..16 {
            let x0 = (gx * w) / 16;
            let x1 = (((gx + 1) * w) / 16).max(x0 + 1).min(w);
            let mut sum = 0.0f64;
            let mut cnt = 0u64;
            for y in y0..y1 {
                let row = y * w * 4;
                for x in x0..x1 {
                    let i = row + x * 4;
                    let b = bgra[i] as f64 / 255.0;
                    let g = bgra[i + 1] as f64 / 255.0;
                    let r = bgra[i + 2] as f64 / 255.0;
                    sum += 0.299 * r + 0.587 * g + 0.114 * b;
                    cnt += 1;
                }
            }
            if cnt > 0 {
                grid[gy * 16 + gx] = (sum / cnt as f64) as f32;
            }
        }
    }
    grid
}

/// Compare two 16x16 luma grids; returns `(triggered, mean_mae, changed_tiles)`.
pub fn frame_diff_exceeds(prev: &[f32; 256], next: &[f32; 256]) -> (bool, f32, usize) {
    let mut sum = 0.0f32;
    let mut changed = 0usize;
    for (&a, &b) in prev.iter().zip(next.iter()) {
        let d = (a - b).abs();
        sum += d;
        if d > LUMA_TILE_THRESHOLD {
            changed += 1;
        }
    }
    let mean = sum / 256.0;
    let trigger = mean > LUMA_MEAN_THRESHOLD || changed > LUMA_CHANGED_TILES_THRESHOLD;
    (trigger, mean, changed)
}

/// Semantic AX/DOM tree diff returning `None` (0 tokens) when unchanged.
pub fn diff_tree(prev: &str, next: &str) -> Option<String> {
    let p_norm = prev.trim();
    let n_norm = next.trim();
    if p_norm == n_norm {
        return None;
    }
    if p_norm.is_empty() {
        return Some(truncate_chars(n_norm, 6000));
    }
    let p_lines: Vec<&str> = p_norm.lines().collect();
    let n_lines: Vec<&str> = n_norm.lines().collect();
    let p_set: HashSet<&str> = p_lines.iter().copied().collect();
    let n_set: HashSet<&str> = n_lines.iter().copied().collect();

    let mut delta = Vec::new();
    for line in &p_lines {
        if !n_set.contains(line) {
            delta.push(format!("- {line}"));
        }
    }
    for line in &n_lines {
        if !p_set.contains(line) {
            delta.push(format!("+ {line}"));
        }
    }
    if delta.is_empty() {
        // Same line multiset but reordered: send compact snapshot marker.
        return Some(truncate_chars(n_norm, 6000));
    }
    let total = p_lines.len().max(n_lines.len()).max(1);
    if delta.len() > total.saturating_mul(2) {
        return Some(truncate_chars(n_norm, 6000));
    }
    Some(truncate_chars(&delta.join("\n"), 6000))
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push_str("\n...[truncated]");
    out
}

/// Downscale BGRA to `<= MAX_VISUAL_DIM` (768 px) and encode JPEG at `q=50`.
pub fn encode_visual_jpeg(
    bgra: &[u8],
    w: usize,
    h: usize,
) -> Result<(Vec<u8>, usize, usize), String> {
    if w == 0 || h == 0 || bgra.len() < w * h * 4 {
        return Err("invalid BGRA frame dimensions".into());
    }
    let big = w.max(h);
    let (ow, oh) = if big > MAX_VISUAL_DIM {
        let s = MAX_VISUAL_DIM as f32 / big as f32;
        (
            ((w as f32 * s) as usize).max(1),
            ((h as f32 * s) as usize).max(1),
        )
    } else {
        (w, h)
    };
    let buf = if ow == w && oh == h {
        bgra[..w * h * 4].to_vec()
    } else {
        let mut out = vec![0u8; ow * oh * 4];
        let x_map: Vec<usize> = (0..ow).map(|ox| (ox * w / ow) * 4).collect();
        for oy in 0..oh {
            let sy = oy * h / oh;
            let srow = sy * w * 4;
            let drow = oy * ow * 4;
            for (ox, &sx) in x_map.iter().enumerate() {
                let s = srow + sx;
                let d = drow + ox * 4;
                out[d..d + 4].copy_from_slice(&bgra[s..s + 4]);
            }
        }
        out
    };
    let mut jpeg = Vec::with_capacity(ow * oh / 8);
    jpeg_encoder::Encoder::new(&mut jpeg, VISUAL_JPEG_QUALITY)
        .encode(&buf, ow as u16, oh as u16, jpeg_encoder::ColorType::Bgra)
        .map_err(|e| format!("jpeg encode failed: {e}"))?;
    Ok((jpeg, ow, oh))
}

#[derive(Default)]
pub struct HybridStreamer {
    last_tree: String,
    last_grid: Option<[f32; 256]>,
    last_visual_at: Option<Instant>,
}

impl HybridStreamer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next_delta(
        &mut self,
        tree: &str,
        frame: Option<(&[u8], usize, usize)>,
        visual_event_needed: bool,
        now: Instant,
    ) -> Result<Option<ContextDelta>, String> {
        let tree_delta = diff_tree(&self.last_tree, tree);
        if tree_delta.is_some() {
            self.last_tree = tree.trim().to_string();
        }

        let mut image_jpeg = None;
        let mut image_dims = None;
        let mut visual_mean_mae = None;
        let mut visual_changed_tiles = None;

        if visual_event_needed {
            let interval_ok = self
                .last_visual_at
                .map(|t| now.saturating_duration_since(t) >= MIN_VISUAL_INTERVAL)
                .unwrap_or(true);
            if interval_ok {
                if let Some((bgra, w, h)) = frame {
                    let grid = luma_grid_16x16(bgra, w, h);
                    let (send, mean, tiles) = match &self.last_grid {
                        Some(prev) => frame_diff_exceeds(prev, &grid),
                        None => (true, 1.0, 256),
                    };
                    if send {
                        let (jpeg, ow, oh) = encode_visual_jpeg(bgra, w, h)?;
                        self.last_grid = Some(grid);
                        self.last_visual_at = Some(now);
                        image_jpeg = Some(jpeg);
                        image_dims = Some((ow, oh));
                        visual_mean_mae = Some(mean);
                        visual_changed_tiles = Some(tiles);
                    }
                }
            }
        }

        if tree_delta.is_none() && image_jpeg.is_none() {
            return Ok(None);
        }
        Ok(Some(ContextDelta {
            tree_delta,
            image_jpeg,
            image_dims,
            visual_mean_mae,
            visual_changed_tiles,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_bgra(w: usize, h: usize, b: u8, g: u8, r: u8) -> Vec<u8> {
        let mut buf = Vec::with_capacity(w * h * 4);
        for _ in 0..(w * h) {
            buf.extend_from_slice(&[b, g, r, 255]);
        }
        buf
    }

    #[test]
    fn unchanged_ax_tree_emits_zero_tokens() {
        let mut st = HybridStreamer::new();
        let t0 = Instant::now();
        let d1 = st
            .next_delta("[1] Button: Save\n[2] Text: Ready", None, false, t0)
            .unwrap()
            .unwrap();
        assert!(d1.tree_delta.is_some());
        assert!(d1.image_jpeg.is_none());

        let d2 = st
            .next_delta(
                "[1] Button: Save\n[2] Text: Ready",
                None,
                false,
                t0 + Duration::from_secs(5),
            )
            .unwrap();
        assert!(d2.is_none());

        let d3 = st
            .next_delta(
                "[1] Button: Save\n[2] Text: Saved!",
                None,
                false,
                t0 + Duration::from_secs(6),
            )
            .unwrap()
            .unwrap();
        let txt = d3.tree_delta.unwrap();
        assert!(txt.contains("- [2] Text: Ready"));
        assert!(txt.contains("+ [2] Text: Saved!"));
    }

    #[test]
    fn luma_grid_mae_and_tile_gate() {
        let w = 64;
        let h = 64;
        let base = solid_bgra(w, h, 40, 40, 40);
        let g0 = luma_grid_16x16(&base, w, h);

        // Tiny jitter (< 3%) suppressed.
        let jitter = solid_bgra(w, h, 44, 44, 44);
        let g1 = luma_grid_16x16(&jitter, w, h);
        let (trig, mean, tiles) = frame_diff_exceeds(&g0, &g1);
        assert!(!trig && mean < LUMA_MEAN_THRESHOLD && tiles == 0);

        // Global >3% brightness shift triggers.
        let bright = solid_bgra(w, h, 80, 80, 80);
        let g2 = luma_grid_16x16(&bright, w, h);
        let (trig2, mean2, _) = frame_diff_exceeds(&g0, &g2);
        assert!(trig2 && mean2 > LUMA_MEAN_THRESHOLD);

        // Localized >8 tiles changed (12 tiles = 3x4 region flipped) triggers even if mean small.
        let mut local = base.clone();
        for y in 0..12 {
            for x in 0..16 {
                let i = (y * w + x) * 4;
                local[i] = 180;
                local[i + 1] = 180;
                local[i + 2] = 180;
            }
        }
        let g3 = luma_grid_16x16(&local, w, h);
        let (trig3, _, tiles3) = frame_diff_exceeds(&g0, &g3);
        assert!(trig3 && tiles3 > LUMA_CHANGED_TILES_THRESHOLD);
    }

    #[test]
    fn visual_fallback_respects_768px_cap_and_05_fps_throttle() {
        let mut st = HybridStreamer::new();
        let t0 = Instant::now();
        let f1 = solid_bgra(1600, 1000, 30, 30, 30);
        let d1 = st
            .next_delta("root", Some((&f1, 1600, 1000)), true, t0)
            .unwrap()
            .unwrap();
        let (ow, oh) = d1.image_dims.unwrap();
        assert!(ow <= MAX_VISUAL_DIM && oh <= MAX_VISUAL_DIM);
        assert_eq!(&d1.image_jpeg.unwrap()[..2], &[0xFF, 0xD8]);

        // Second frame 1 s later is throttled (<= 0.5 fps).
        let f2 = solid_bgra(1600, 1000, 220, 220, 220);
        let d2 = st
            .next_delta(
                "root",
                Some((&f2, 1600, 1000)),
                true,
                t0 + Duration::from_millis(1000),
            )
            .unwrap();
        assert!(d2.is_none());

        // Identical frame after 2 s is suppressed by MAE gate.
        let d3 = st
            .next_delta(
                "root",
                Some((&f1, 1600, 1000)),
                true,
                t0 + Duration::from_millis(2500),
            )
            .unwrap();
        assert!(d3.is_none());

        // Changed frame after 2.5 s fires.
        let d4 = st
            .next_delta(
                "root",
                Some((&f2, 1600, 1000)),
                true,
                t0 + Duration::from_millis(2500),
            )
            .unwrap()
            .unwrap();
        assert!(d4.image_jpeg.is_some());
    }
}
