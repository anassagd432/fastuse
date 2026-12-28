//! Layer 3 Native Windows WinRT OCR (`Windows.Media.Ocr.OcrEngine`) over BGRA `Frame` buffers.
//!
//! Runs 100% locally on Windows 10/11 without cloud roundtrips or heavy external C++ dependencies,
//! extracting word and line bounding boxes in screen coordinates so custom-drawn / canvas / Electron
//! / GPU-rendered controls without UIA nodes can still be targeted deterministically.
#![allow(dead_code)]

use std::time::Instant;

use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};

use crate::imaging::Frame;

#[derive(Clone, Debug)]
pub struct OcrWordHit {
    pub text: String,
    /// `[left, top, right, bottom]` in screen coordinates.
    pub rect: [i32; 4],
}

#[derive(Clone, Debug)]
pub struct OcrLineHit {
    pub text: String,
    /// `[left, top, right, bottom]` in screen coordinates.
    pub rect: [i32; 4],
    pub words: Vec<OcrWordHit>,
}

#[derive(Clone, Debug)]
pub struct OcrScanResult {
    pub text: String,
    pub lines: Vec<OcrLineHit>,
    pub elapsed_ms: f64,
}

impl OcrScanResult {
    /// Locate the screen-space center `(cx, cy)` and bounding `[l, t, r, b]` of a target phrase
    /// or word (exact match preferred over substring match).
    pub fn find_target(&self, needle: &str) -> Option<((i32, i32), [i32; 4])> {
        let want = needle.trim().to_lowercase();
        if want.is_empty() {
            return None;
        }
        let center = |r: [i32; 4]| (((r[0] + r[2]) / 2, (r[1] + r[3]) / 2), r);

        // 1. Exact single-word match.
        for line in &self.lines {
            for w in &line.words {
                if w.text.trim().to_lowercase() == want {
                    return Some(center(w.rect));
                }
            }
        }

        // 2. Exact or contiguous multi-word span within a line.
        let want_tokens: Vec<&str> = want.split_whitespace().collect();
        if want_tokens.len() > 1 {
            for line in &self.lines {
                if line.words.len() >= want_tokens.len() {
                    for win in line.words.windows(want_tokens.len()) {
                        let matched = win
                            .iter()
                            .zip(want_tokens.iter())
                            .all(|(w, t)| w.text.to_lowercase().contains(t));
                        if matched {
                            let l = win.iter().map(|w| w.rect[0]).min().unwrap_or(0);
                            let t = win.iter().map(|w| w.rect[1]).min().unwrap_or(0);
                            let r = win.iter().map(|w| w.rect[2]).max().unwrap_or(0);
                            let b = win.iter().map(|w| w.rect[3]).max().unwrap_or(0);
                            return Some(center([l, t, r, b]));
                        }
                    }
                }
            }
        }

        // 3. Substring match on word, then line.
        for line in &self.lines {
            for w in &line.words {
                if w.text.to_lowercase().contains(&want) {
                    return Some(center(w.rect));
                }
            }
            if line.text.to_lowercase().contains(&want) {
                return Some(center(line.rect));
            }
        }
        None
    }
}

/// Run native WinRT `OcrEngine` on a BGRA `Frame`, offsetting output rects by `(origin_x, origin_y)`.
pub fn recognize_frame(
    frame: &Frame,
    origin_x: i32,
    origin_y: i32,
) -> Result<OcrScanResult, String> {
    if frame.w == 0 || frame.h == 0 || frame.bgra.len() < frame.w * frame.h * 4 {
        return Err("empty or invalid BGRA frame for OCR".into());
    }
    let t0 = Instant::now();
    let engine = OcrEngine::TryCreateFromUserProfileLanguages()
        .map_err(|e| format!("WinRT OcrEngine unavailable: {e}"))?;

    let stream = InMemoryRandomAccessStream::new()
        .map_err(|e| format!("InMemoryRandomAccessStream failed: {e}"))?;
    let writer =
        DataWriter::CreateDataWriter(&stream).map_err(|e| format!("DataWriter failed: {e}"))?;
    let byte_len = frame.w * frame.h * 4;
    writer
        .WriteBytes(&frame.bgra[..byte_len])
        .map_err(|e| format!("DataWriter::WriteBytes failed: {e}"))?;
    let ibuf = writer
        .DetachBuffer()
        .map_err(|e| format!("DataWriter::DetachBuffer failed: {e}"))?;

    let bmp = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &ibuf,
        BitmapPixelFormat::Bgra8,
        frame.w as i32,
        frame.h as i32,
        BitmapAlphaMode::Ignore,
    )
    .map_err(|e| format!("SoftwareBitmap creation failed: {e}"))?;

    let ocr_res = engine
        .RecognizeAsync(&bmp)
        .map_err(|e| format!("RecognizeAsync start failed: {e}"))?
        .get()
        .map_err(|e| format!("RecognizeAsync completion failed: {e}"))?;

    let full_text = ocr_res.Text().map(|s| s.to_string()).unwrap_or_default();
    let mut lines_out = Vec::new();
    if let Ok(lines) = ocr_res.Lines() {
        let n_lines = lines.Size().unwrap_or(0);
        for li in 0..n_lines {
            let Ok(line) = lines.GetAt(li) else {
                continue;
            };
            let line_txt = line.Text().map(|s| s.to_string()).unwrap_or_default();
            let mut words_out = Vec::new();
            let (mut min_x, mut min_y, mut max_x, mut max_y) =
                (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
            if let Ok(words) = line.Words() {
                let n_words = words.Size().unwrap_or(0);
                for wi in 0..n_words {
                    let Ok(word) = words.GetAt(wi) else {
                        continue;
                    };
                    let wtxt = word.Text().map(|s| s.to_string()).unwrap_or_default();
                    if let Ok(rc) = word.BoundingRect() {
                        let l = origin_x + rc.X.floor() as i32;
                        let t = origin_y + rc.Y.floor() as i32;
                        let r = origin_x + (rc.X + rc.Width).ceil() as i32;
                        let b = origin_y + (rc.Y + rc.Height).ceil() as i32;
                        min_x = min_x.min(l);
                        min_y = min_y.min(t);
                        max_x = max_x.max(r);
                        max_y = max_y.max(b);
                        words_out.push(OcrWordHit {
                            text: wtxt,
                            rect: [l, t, r, b],
                        });
                    }
                }
            }
            let lrect = if min_x <= max_x && min_y <= max_y {
                [min_x, min_y, max_x, max_y]
            } else {
                [origin_x, origin_y, origin_x, origin_y]
            };
            lines_out.push(OcrLineHit {
                text: line_txt,
                rect: lrect,
                words: words_out,
            });
        }
    }

    Ok(OcrScanResult {
        text: full_text,
        lines: lines_out,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

pub fn probe_ocr_available() -> bool {
    OcrEngine::TryCreateFromUserProfileLanguages().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_void;
    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, RECT};
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
        GetDC, SelectObject, SetBkColor, SetBkMode, SetTextColor, ANTIALIASED_QUALITY, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_LEFT,
        DT_NOPREFIX, DT_SINGLELINE, DT_TOP, OPAQUE, OUT_DEFAULT_PRECIS,
    };

    #[test]
    fn winrt_ocr_recognizes_rendered_bgra_frame_and_locates_target_bounds() {
        if !probe_ocr_available() {
            return; // Host has no Windows OCR language pack installed.
        }
        // Render crisp black-on-white "SUBMIT" & "CANCEL" buttons via GDI into a 420x120 BGRA frame.
        let (w, h) = (420usize, 120usize);
        let mut bgra = vec![255u8; w * h * 4];
        unsafe {
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(Some(screen), &bi, DIB_RGB_COLORS, &mut bits, None, 0)
                .expect("CreateDIBSection");
            SelectObject(dc, bmp.into());
            // Fill white background
            std::ptr::write_bytes(bits as *mut u8, 0xFF, w * h * 4);
            let font = CreateFontW(
                -32,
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
                ANTIALIASED_QUALITY,
                0,
                w!("Segoe UI"),
            );
            SelectObject(dc, font.into());
            SetBkMode(dc, OPAQUE);
            SetBkColor(dc, COLORREF(0x00FF_FFFF));
            SetTextColor(dc, COLORREF(0x0000_0000));
            let mut txt: Vec<u16> = "SUBMIT   CANCEL".encode_utf16().collect();
            let mut rc = RECT {
                left: 30,
                top: 40,
                right: 400,
                bottom: 100,
            };
            DrawTextW(
                dc,
                &mut txt,
                &mut rc,
                DT_LEFT | DT_TOP | DT_SINGLELINE | DT_NOPREFIX,
            );
            std::ptr::copy_nonoverlapping(bits as *const u8, bgra.as_mut_ptr(), w * h * 4);
            let _ = DeleteObject(font.into());
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(dc);
        }

        let frame = Frame {
            w,
            h,
            bgra,
            at: Instant::now(),
        };
        let res = recognize_frame(&frame, 100, 200).expect("WinRT OCR scan");
        assert!(
            res.text.to_uppercase().contains("SUBMIT"),
            "expected SUBMIT in OCR output, got: '{}'",
            res.text
        );
        let ((cx, cy), rect) = res.find_target("submit").expect("find SUBMIT target");
        assert!(cx > 120 && cx < 300, "unexpected SUBMIT cx={cx}");
        assert!(cy > 230 && cy < 300, "unexpected SUBMIT cy={cy}");
        assert!(rect[2] > rect[0] && rect[3] > rect[1]);
    }
}
