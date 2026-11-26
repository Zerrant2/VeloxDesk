//! Windows fallback backend: Win32 GDI `BitBlt` into a top-down 32-bit BGRA DIB section.
//!
//! Used automatically when DXGI Desktop Duplication fails (for example on the
//! `WinSta0\Winlogon` login/lock desktop, UAC secure desktop, or basic display drivers).

use std::ffi::c_void;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use windows::core::PCWSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayDevicesW, EnumDisplaySettingsW,
    GetDC, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DEVMODEW, DIB_RGB_COLORS,
    DISPLAY_DEVICEW, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_MIRRORING_DRIVER, ENUM_CURRENT_SETTINGS,
    HBITMAP, HDC, HGDIOBJ, ROP_CODE, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorInfo, CURSORINFO, CURSOR_SHOWING};

use veloxdesk_core_traits::video::{
    CaptureCaps, CaptureConfig, CapturedFrame, ColorRange, ColorSpace, CursorState, Display, DisplayId, Frame,
    FrameCapture, FrameData, PixelFormat, Plane,
};
use veloxdesk_core_traits::{CoreError, Result, Timestamp};

const MAX_CPU_POOL: usize = 4;

fn wide_to_string(w: &[u16]) -> String {
    let n = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..n])
}

/// Enumerate attached desktop monitors via Win32 GDI (`EnumDisplayDevicesW` +
/// `EnumDisplaySettingsW`). Works on `WinSta0\Winlogon` and basic display drivers
/// even when `CreateDXGIFactory1` fails or enumerates zero outputs.
pub(crate) fn list_displays() -> Result<Vec<Display>> {
    let mut out = Vec::new();
    let mut dev_num = 0u32;
    loop {
        let mut dd = DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
        // SAFETY: valid struct with `cb` initialized; null adapter enumerates display devices.
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), dev_num, &mut dd, 0) }.as_bool() {
            break;
        }
        dev_num += 1;
        let flags = dd.StateFlags;
        if (flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP).0 == 0 || (flags & DISPLAY_DEVICE_MIRRORING_DRIVER).0 != 0 {
            continue;
        }
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        let name_ptr = PCWSTR(dd.DeviceName.as_ptr());
        // SAFETY: `dd.DeviceName` is NUL-terminated UTF-16 and `dm.dmSize` is set.
        if !unsafe { EnumDisplaySettingsW(name_ptr, ENUM_CURRENT_SETTINGS, &mut dm) }.as_bool() {
            continue;
        }
        if dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
            continue;
        }
        // SAFETY: display `DEVMODEW` union variant populated by `EnumDisplaySettingsW`.
        let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
        let dev_name = wide_to_string(&dd.DeviceName);
        let friendly = wide_to_string(&dd.DeviceString);
        let short = dev_name.trim_start_matches(r"\\.\").to_string();
        let name = if friendly.is_empty() { short } else { format!("{friendly} ({short})") };
        let index = out.len() as u32;
        out.push(Display {
            id: DisplayId(dev_name),
            index,
            name,
            x: pos.x,
            y: pos.y,
            width: dm.dmPelsWidth,
            height: dm.dmPelsHeight,
            refresh_hz: dm.dmDisplayFrequency.max(1),
            scale_factor: 1.0,
            primary: pos.x == 0 && pos.y == 0,
            hdr: false,
        });
    }
    Ok(out)
}

struct ScreenDcGuard(HDC);

impl ScreenDcGuard {
    fn acquire() -> Result<Self> {
        // SAFETY: `GetDC(None)` acquires a DC for the entire virtual screen of the calling thread's desktop.
        let dc = unsafe { GetDC(Option::<HWND>::None) };
        if dc.is_invalid() {
            return Err(CoreError::reinit("GDI GetDC(None) failed (desktop switched?)"));
        }
        Ok(Self(dc))
    }
}

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was obtained from `GetDC(None)` and has not been released yet.
        unsafe {
            let _ = ReleaseDC(Option::<HWND>::None, self.0);
        }
    }
}

struct DibSession {
    mem_dc: HDC,
    dib: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
    min_interval: Duration,
}

impl DibSession {
    fn new(origin_x: i32, origin_y: i32, width: u32, height: u32, min_interval: Duration) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(CoreError::invalid("GDI capture dimensions must be non-zero"));
        }
        // SAFETY: `CreateCompatibleDC(None)` creates a memory DC compatible with the current screen.
        let mem_dc = unsafe { CreateCompatibleDC(None) };
        if mem_dc.is_invalid() {
            return Err(CoreError::reinit("CreateCompatibleDC failed"));
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        // SAFETY: valid memory DC, `BITMAPINFO`, and out-pointer `bits`.
        let dib = match unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) } {
            Ok(hbmp) if !hbmp.is_invalid() && !bits.is_null() => hbmp,
            Ok(hbmp) => {
                if !hbmp.is_invalid() {
                    unsafe {
                        let _ = DeleteObject(HGDIOBJ::from(hbmp));
                    }
                }
                unsafe {
                    let _ = DeleteDC(mem_dc);
                }
                return Err(CoreError::platform("CreateDIBSection returned null bits"));
            }
            Err(e) => {
                unsafe {
                    let _ = DeleteDC(mem_dc);
                }
                return Err(CoreError::platform(format!("CreateDIBSection: {e}")));
            }
        };
        // SAFETY: `mem_dc` and `dib` are valid GDI handles; save `old_obj` to restore before deletion.
        let old_obj = unsafe { SelectObject(mem_dc, HGDIOBJ::from(dib)) };
        Ok(Self { mem_dc, dib, old_obj, bits: bits.cast::<u8>(), origin_x, origin_y, width, height, min_interval })
    }
}

impl Drop for DibSession {
    fn drop(&mut self) {
        // SAFETY: restore original stock bitmap before deleting the DIB section and memory DC.
        unsafe {
            if !self.old_obj.is_invalid() {
                let _ = SelectObject(self.mem_dc, self.old_obj);
            }
            let _ = DeleteObject(HGDIOBJ::from(self.dib));
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

/// Win32 GDI `BitBlt` screen capture (`caps().backend == "gdi-bitblt"`).
pub struct GdiCapture {
    session: Option<DibSession>,
    cpu_pool: Vec<Bytes>,
    last_delivery: Option<Instant>,
}

// SAFETY: `GdiCapture` owns its private memory DC and DIB section and is accessed from a
// single capture thread at a time (`FrameCapture: Send`, not `Sync`).
unsafe impl Send for GdiCapture {}

impl GdiCapture {
    pub fn new() -> Result<Self> {
        let displays = list_displays()?;
        if displays.is_empty() {
            return Err(CoreError::unsupported("no GDI displays attached to the desktop"));
        }
        Ok(Self::empty())
    }

    fn empty() -> Self {
        Self { session: None, cpu_pool: Vec::new(), last_delivery: None }
    }

    fn take_cpu_buffer(&mut self, len: usize) -> BytesMut {
        let mut found = None;
        for b in std::mem::take(&mut self.cpu_pool) {
            if found.is_none() {
                match b.try_into_mut() {
                    Ok(mut m) if m.capacity() >= len => {
                        m.clear();
                        found = Some(m);
                    }
                    Ok(_) => {}
                    Err(b) => self.cpu_pool.push(b),
                }
            } else {
                self.cpu_pool.push(b);
            }
        }
        found.unwrap_or_else(|| BytesMut::with_capacity(len))
    }

    fn read_cursor(origin_x: i32, origin_y: i32, width: u32, height: u32) -> Option<CursorState> {
        let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
        // SAFETY: `cbSize` is initialized before calling `GetCursorInfo`.
        unsafe { GetCursorInfo(&mut ci) }.ok()?;
        let x = ci.ptScreenPos.x - origin_x;
        let y = ci.ptScreenPos.y - origin_y;
        let in_bounds = x >= 0 && y >= 0 && x < width as i32 && y < height as i32;
        let visible = (ci.flags.0 & CURSOR_SHOWING.0) != 0 && in_bounds;
        Some(CursorState { x, y, visible, shape: None })
    }
}

impl FrameCapture for GdiCapture {
    fn caps(&self) -> CaptureCaps {
        CaptureCaps {
            backend: "gdi-bitblt",
            gpu_frames: false,
            dirty_rects: false,
            separate_cursor: true,
            hdr: false,
            formats: vec![PixelFormat::Bgra8],
        }
    }

    fn displays(&self) -> Result<Vec<Display>> {
        list_displays()
    }

    fn start(&mut self, cfg: &CaptureConfig) -> Result<()> {
        self.stop();
        let displays = list_displays()?;
        let out = if cfg.display.0.is_empty() {
            displays.iter().find(|d| d.primary).or_else(|| displays.first())
        } else {
            displays.iter().find(|d| d.id == cfg.display)
        }
        .ok_or_else(|| CoreError::invalid(format!("display {:?} not found", cfg.display.0)))?;

        let fps = cfg.max_fps.clamp(1, 60);
        let min_interval = Duration::from_micros(1_000_000 / fps as u64);
        let sess = DibSession::new(out.x, out.y, out.width, out.height, min_interval)?;
        tracing::info!(
            display = %out.name, width = out.width, height = out.height, fps,
            "GDI BitBlt capture started"
        );
        self.session = Some(sess);
        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        let Some(sess) = &self.session else {
            return Err(CoreError::reinit("GDI capture not started"));
        };
        let (mem_dc, bits, origin_x, origin_y, w, h, min_interval) =
            (sess.mem_dc, sess.bits, sess.origin_x, sess.origin_y, sess.width, sess.height, sess.min_interval);

        if let Some(last) = self.last_delivery {
            let next = last + min_interval;
            let now = Instant::now();
            if next > now {
                let wait = next - now;
                if wait > timeout {
                    std::thread::sleep(timeout);
                    return Ok(None);
                }
                std::thread::sleep(wait);
            }
        }

        let t0 = Instant::now();
        let screen_dc = match ScreenDcGuard::acquire() {
            Ok(dc) => dc,
            Err(e) => {
                self.stop();
                return Err(e);
            }
        };
        let rop = ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0);
        // SAFETY: `mem_dc` has a `w x h` 32bpp DIB selected; `screen_dc` is a valid screen DC.
        let blt_res = unsafe { BitBlt(mem_dc, 0, 0, w as i32, h as i32, Some(screen_dc.0), origin_x, origin_y, rop) };
        drop(screen_dc);
        if blt_res.is_err() {
            self.stop();
            return Err(CoreError::reinit("GDI BitBlt failed (desktop switched?)"));
        }

        let byte_len = w as usize * h as usize * 4;
        let mut buf = self.take_cpu_buffer(byte_len);
        // SAFETY: `CreateDIBSection` allocated at least `w * h * 4` contiguous bytes at `bits`.
        unsafe {
            buf.extend_from_slice(std::slice::from_raw_parts(bits, byte_len));
        }
        let data = buf.freeze();
        if self.cpu_pool.len() < MAX_CPU_POOL {
            self.cpu_pool.push(data.clone());
        }
        let capture_us = t0.elapsed().as_micros().min(u32::MAX as u128) as u32;
        self.last_delivery = Some(Instant::now());
        let cursor = Self::read_cursor(origin_x, origin_y, w, h);
        let frame = Frame {
            width: w,
            height: h,
            format: PixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            color_range: ColorRange::Full,
            data: FrameData::Cpu(vec![Plane { data, stride: w as usize * 4 }]),
            capture_ts: Timestamp::now(),
        };
        Ok(Some(CapturedFrame { frame, dirty_rects: Vec::new(), cursor, capture_us, convert_us: 0 }))
    }

    fn stop(&mut self) {
        self.session = None;
        self.last_delivery = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdi_caps_contract() {
        let cap = GdiCapture::empty();
        let caps = cap.caps();
        assert_eq!(caps.backend, "gdi-bitblt");
        assert!(!caps.gpu_frames);
        assert!(!caps.dirty_rects);
        assert!(caps.separate_cursor);
        assert!(!caps.hdr);
        assert_eq!(caps.formats, vec![PixelFormat::Bgra8]);
    }

    #[test]
    fn dib_session_alloc_and_drop() {
        assert!(DibSession::new(0, 0, 0, 100, Duration::from_millis(16)).is_err());
        assert!(DibSession::new(0, 0, 100, 0, Duration::from_millis(16)).is_err());
        let sess = DibSession::new(0, 0, 64, 48, Duration::from_millis(16)).expect("DIB section");
        assert!(!sess.bits.is_null());
        // Write and read back sentinel pixel in top-down DIB memory before dropping.
        unsafe {
            let slice = std::slice::from_raw_parts_mut(sess.bits, 64 * 48 * 4);
            slice[0..4].copy_from_slice(&[0x11, 0x22, 0x33, 0xFF]);
            assert_eq!(&slice[0..4], &[0x11, 0x22, 0x33, 0xFF]);
        }
        drop(sess);
    }

    #[test]
    fn cpu_buffer_pool_reuses_released_buffers() {
        let mut cap = GdiCapture::empty();
        let mut b1 = cap.take_cpu_buffer(256);
        b1.resize(256, 0xAB);
        let frozen1 = b1.freeze();
        let ptr1 = frozen1.as_ptr();
        cap.cpu_pool.push(frozen1.clone());

        // While `frozen1` is still held by caller, a new allocation must be returned.
        let mut b2 = cap.take_cpu_buffer(256);
        b2.resize(256, 0xCD);
        let frozen2 = b2.freeze();
        assert_ne!(frozen2.as_ptr(), ptr1);

        // Once caller drops `frozen1`, its buffer is reclaimed in place.
        drop(frozen1);
        let mut b3 = cap.take_cpu_buffer(256);
        b3.resize(256, 0xEF);
        let frozen3 = b3.freeze();
        assert_eq!(frozen3.as_ptr(), ptr1);
    }

    #[test]
    fn gdi_list_displays_and_optional_frame() {
        let displays = list_displays().expect("GDI list_displays");
        if displays.is_empty() {
            return;
        }
        let mut cap = GdiCapture::new().expect("GdiCapture::new");
        let cfg = CaptureConfig {
            display: DisplayId(String::new()),
            max_fps: 30,
            preferred_format: PixelFormat::Bgra8,
            prefer_gpu: false,
            draw_cursor: false,
            hdr: false,
        };
        cap.start(&cfg).expect("GdiCapture::start");
        if let Ok(Some(cf)) = cap.next_frame(Duration::from_millis(50)) {
            assert_eq!(cf.frame.format, PixelFormat::Bgra8);
            assert!(!cf.frame.is_gpu());
            let FrameData::Cpu(planes) = &cf.frame.data else { panic!("expected CPU frame") };
            assert_eq!(planes.len(), 1);
            assert_eq!(planes[0].stride, cf.frame.width as usize * 4);
            assert_eq!(planes[0].data.len(), (cf.frame.width * cf.frame.height * 4) as usize);
        }
        cap.stop();
    }
}
