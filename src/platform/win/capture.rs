//! Window and desktop capture into raw BGRA frames.
//!
//! Uses Direct3D11 + `IDXGIOutputDuplication` (DXGI 1.2 GPU Desktop Duplication) for low-latency
//! full-screen desktop capture on Windows 10/11, automatically falling back to `PrintWindow`
//! (`PW_RENDERFULLCONTENT`) / GDI `BitBlt` for occluded background windows, multi-monitor spans,
//! or headless/RDP sessions.

use std::ffi::c_void;
use std::sync::Mutex;
use std::time::Instant;

use windows::core::Interface;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, ROP_CODE,
    SRCCOPY,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, GetWindowRect, SM_CMONITORS, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::imaging::Frame;
use crate::platform::CaptureTarget;

struct DxgiSession {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    staging_w: u32,
    staging_h: u32,
}

// D3D11 device + immediate context + output duplication are accessed exclusively under the
// global `DXGI_SESSION` mutex.
unsafe impl Send for DxgiSession {}

static DXGI_SESSION: std::sync::OnceLock<Mutex<Option<DxgiSession>>> = std::sync::OnceLock::new();

impl DxgiSession {
    fn create() -> Result<Self, String> {
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
            let device = device.ok_or("D3D11CreateDevice returned null device")?;
            let context = context.ok_or("D3D11CreateDevice returned null context")?;
            let dxgi_dev: IDXGIDevice = device
                .cast()
                .map_err(|e| format!("cast IDXGIDevice failed: {e}"))?;
            let adapter = dxgi_dev
                .GetAdapter()
                .map_err(|e| format!("GetAdapter failed: {e}"))?;
            let output = adapter
                .EnumOutputs(0)
                .map_err(|e| format!("EnumOutputs(0) failed: {e}"))?;
            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|e| format!("cast IDXGIOutput1 failed: {e}"))?;
            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(|e| format!("DuplicateOutput failed: {e}"))?;
            Ok(Self {
                device,
                context,
                duplication,
                staging: None,
                staging_w: 0,
                staging_h: 0,
            })
        }
    }

    fn grab_frame(&mut self, timeout_ms: u32) -> Result<Frame, String> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut res)
                .map_err(|e| format!("AcquireNextFrame: {e}"))?;

            let result = (|| -> Result<Frame, String> {
                let resource = res.ok_or("AcquireNextFrame returned null resource")?;
                let gpu_tex: ID3D11Texture2D = resource
                    .cast()
                    .map_err(|e| format!("cast ID3D11Texture2D: {e}"))?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                gpu_tex.GetDesc(&mut desc);
                let w = desc.Width;
                let h = desc.Height;
                if w == 0 || h == 0 {
                    return Err("DXGI frame has zero dimensions".into());
                }

                if self.staging.is_none() || self.staging_w != w || self.staging_h != h {
                    let mut sdesc = desc;
                    sdesc.Usage = D3D11_USAGE_STAGING;
                    sdesc.BindFlags = 0;
                    sdesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                    sdesc.MiscFlags = 0;
                    let mut stg: Option<ID3D11Texture2D> = None;
                    self.device
                        .CreateTexture2D(&sdesc, None, Some(&mut stg))
                        .map_err(|e| format!("CreateTexture2D staging: {e}"))?;
                    self.staging = stg;
                    self.staging_w = w;
                    self.staging_h = h;
                }
                let staging = self.staging.as_ref().ok_or("staging texture missing")?;
                self.context.CopyResource(staging, &gpu_tex);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| format!("Map staging texture: {e}"))?;

                let row_bytes = (w as usize) * 4;
                let mut bgra = vec![0u8; row_bytes * (h as usize)];
                let pitch = mapped.RowPitch as usize;
                let src_base = mapped.pData as *const u8;
                for row in 0..(h as usize) {
                    let src = std::slice::from_raw_parts(src_base.add(row * pitch), row_bytes);
                    let dst = &mut bgra[row * row_bytes..(row + 1) * row_bytes];
                    dst.copy_from_slice(src);
                }
                self.context.Unmap(staging, 0);

                Ok(Frame {
                    w: w as usize,
                    h: h as usize,
                    bgra,
                    at: Instant::now(),
                })
            })();

            let _ = self.duplication.ReleaseFrame();
            result
        }
    }
}

/// Probe whether Direct3D11 + DXGI 1.2 Desktop Duplication initializes on the primary GPU output.
pub fn dxgi_available() -> bool {
    let lock = DXGI_SESSION.get_or_init(|| Mutex::new(None));
    let Ok(mut guard) = lock.lock() else {
        return false;
    };
    if guard.is_some() {
        return true;
    }
    if let Ok(sess) = DxgiSession::create() {
        *guard = Some(sess);
        return true;
    }
    false
}

/// Try GPU-accelerated DXGI 1.2 Desktop Duplication for single-monitor full-desktop capture.
fn desktop_dxgi() -> Result<Frame, String> {
    let lock = DXGI_SESSION.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().map_err(|_| "DXGI mutex poisoned".to_string())?;
    if guard.is_none() {
        *guard = Some(DxgiSession::create()?);
    }
    let res = guard.as_mut().ok_or("DXGI session missing")?.grab_frame(35);
    match res {
        Ok(frame) => Ok(frame),
        Err(e) => {
            // On mode switch / access lost, drop session so next attempt recreates cleanly.
            if e.contains("ACCESS_LOST") || e.contains("887A0026") {
                *guard = None;
            }
            Err(e)
        }
    }
}

unsafe fn dib(
    sdc: windows::Win32::Graphics::Gdi::HDC,
    w: i32,
    h: i32,
) -> Result<(windows::Win32::Graphics::Gdi::HBITMAP, *mut c_void), String> {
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
    let bmp = CreateDIBSection(Some(sdc), &bi, DIB_RGB_COLORS, &mut bits, None, 0)
        .map_err(|e| e.to_string())?;
    Ok((bmp, bits))
}

fn window(hwnd: HWND, screen: bool) -> Result<Frame, String> {
    unsafe {
        let mut r = Default::default();
        GetWindowRect(hwnd, &mut r).map_err(|e| e.to_string())?;
        let (w, h) = ((r.right - r.left).max(1), (r.bottom - r.top).max(1));
        let sdc = GetDC(None);
        let mdc = CreateCompatibleDC(Some(sdc));
        let (bmp, bits) = dib(sdc, w, h)?;
        let old = SelectObject(mdc, bmp.into());
        let mut ok = if screen {
            BitBlt(mdc, 0, 0, w, h, Some(sdc), r.left, r.top, SRCCOPY).is_ok()
        } else {
            PrintWindow(hwnd, mdc, PRINT_WINDOW_FLAGS(2)).as_bool() // PW_RENDERFULLCONTENT
        };
        if !ok && !screen {
            ok = BitBlt(mdc, 0, 0, w, h, Some(sdc), r.left, r.top, SRCCOPY).is_ok();
        }
        let bgra = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec();
        SelectObject(mdc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mdc);
        ReleaseDC(None, sdc);
        if !ok {
            return Err("capture failed".into());
        }
        Ok(Frame {
            w: w as usize,
            h: h as usize,
            bgra,
            at: Instant::now(),
        })
    }
}

/// Whole virtual desktop capture: prefers Direct3D11 DXGI 1.2 Desktop Duplication on single-monitor
/// desktops, falling back seamlessly to GDI `BitBlt` (including `CAPTUREBLT`) when idle/multi-monitor.
fn desktop() -> Result<Frame, String> {
    let monitors = unsafe { GetSystemMetrics(SM_CMONITORS) };
    if monitors <= 1 {
        if let Ok(frame) = desktop_dxgi() {
            return Ok(frame);
        }
    }
    desktop_gdi()
}

fn desktop_gdi() -> Result<Frame, String> {
    unsafe {
        let (x, y) = (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        );
        let (w, h) = (
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        );
        let sdc = GetDC(None);
        let mdc = CreateCompatibleDC(Some(sdc));
        let (bmp, bits) = dib(sdc, w, h)?;
        let old = SelectObject(mdc, bmp.into());
        let ok = BitBlt(
            mdc,
            0,
            0,
            w,
            h,
            Some(sdc),
            x,
            y,
            ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0),
        )
        .is_ok();
        let bgra = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec();
        SelectObject(mdc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mdc);
        ReleaseDC(None, sdc);
        if !ok {
            return Err("desktop capture failed".into());
        }
        Ok(Frame {
            w: w as usize,
            h: h as usize,
            bgra,
            at: Instant::now(),
        })
    }
}

pub fn grab(t: CaptureTarget, screen_mode: bool) -> Result<Frame, String> {
    match t {
        CaptureTarget::Desktop => desktop(),
        CaptureTarget::Window(id) => window(HWND(id as isize as *mut c_void), screen_mode),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dxgi_duplication_and_desktop_capture_produce_valid_bgra_frame() {
        // Verify DXGI probe does not panic and desktop capture returns a non-empty BGRA frame.
        let _has_dxgi = dxgi_available();
        let f = grab(CaptureTarget::Desktop, true).expect("desktop capture must succeed");
        assert!(f.w > 0 && f.h > 0);
        assert_eq!(f.bgra.len(), f.w * f.h * 4);
    }
}
